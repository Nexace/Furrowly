//! Safe page fetcher: the only network egress for untrusted pages.
//!
//! SSRF guard, enforced at three points so no path skips it:
//! 1. the initial URL (scheme, credentials, literal-IP host),
//! 2. every redirect hop (same checks, in the redirect policy),
//! 3. every hostname lookup (`GuardedResolver` drops blocked addresses and hands the
//!    rest to the connector, so the checked addresses are the ones dialled: no
//!    resolve-then-connect gap).
//!
//! Literal-IP hosts never reach the resolver, which is why 1 and 2 exist.

use std::error::Error as StdError;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use encoding_rs::{Encoding, UTF_8};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::CONTENT_TYPE;
use reqwest::header::{
    ACCEPT, ACCEPT_ENCODING, ETAG, HeaderValue, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED,
    RETRY_AFTER,
};
use reqwest::redirect;
use url::{Host, Url};

use crate::feeds::MAX_SITEMAP_DECOMPRESSED;
use crate::office::OfficeKind;
use crate::prefs::Prefs;
use crate::urlpolicy::{host_in_domain, is_crawlable};

const USER_AGENT: &str = "Furrowly/0.1";
const META_SNIFF_BYTES: usize = 1024;
const PDF_MAGIC: &[u8] = b"%PDF-";
/// Local file header of a zip: the first entry of any Office file.
const ZIP_MAGIC: &[u8] = b"PK\x03\x04";
const FEED_TYPES: [&str; 8] = [
    "application/rss+xml",
    "application/atom+xml",
    "application/feed+json",
    "application/json",
    "application/xml",
    "text/xml",
    "application/gzip",
    "application/x-gzip",
];

/// Cap on a PDF or Office body.
pub const PDF_MAX_BYTES: usize = 20 * 1024 * 1024;
/// A robots.txt cap at or above this cuts a longer file instead of refusing it (RFC 9309: parse 500 KiB).
const ROBOTS_PARSE_MIN: usize = 500 * 1024;
/// Cap on a feed or sitemap as sent on the wire.
pub const FEED_MAX_BYTES: usize = 10 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct FetchLimits {
    pub timeout: Duration,
    pub max_bytes: usize,
    pub max_redirects: usize,
    /// Disables the private/reserved IP checks. Tests only.
    pub allow_private: bool,
}

impl Default for FetchLimits {
    fn default() -> Self {
        FetchLimits {
            timeout: Duration::from_secs(15),
            max_bytes: 5 * 1024 * 1024,
            max_redirects: 5,
            allow_private: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchedPage {
    pub final_url: Url,
    pub status: u16,
    pub content_type: String,
    pub body: String,
    /// Unix seconds.
    pub fetched_at: i64,
}

/// Cache validators from a response (or to send back as a conditional request).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Validators {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

/// Which content types a fetch accepts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Accept {
    /// HTML, XHTML, plain text, Markdown and PDF.
    #[default]
    Page,
    /// RSS, Atom, JSON Feed, XML sitemaps (plain or gzip).
    Feed,
    /// A robots.txt: parsed as text whatever type it is served as (RFC 9309), except types that
    /// cannot hold rules (JSON, PDF, images, archives), which are `UnsupportedType`.
    Robots,
}

#[derive(Debug, Clone, Default)]
pub struct FetchOptions {
    pub accept: Accept,
    pub validators: Validators,
    /// Lowers the per-type size cap for this call (the daily bandwidth allowance).
    pub max_bytes: Option<usize>,
    /// Crawl path: the URL after redirects must be crawlable and not blocked by these
    /// preferences, checked from the response headers before any body byte is read.
    pub crawl_prefs: Option<Arc<Prefs>>,
    /// For callers that only read HTML: Office files are neither advertised nor accepted.
    pub no_office: bool,
}

#[derive(Debug, Clone)]
pub enum Body {
    Html(String),
    Text(String),
    Pdf(Vec<u8>),
    /// A zip that is (or must prove to be) a Word, Excel or PowerPoint file; not yet opened.
    Office {
        kind: OfficeKind,
        bytes: Vec<u8>,
    },
    /// Feed or sitemap bytes, still undecoded (XML, JSON Feed or gzip).
    Xml(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct RawPage {
    pub final_url: Url,
    pub status: u16,
    pub content_type: String,
    pub body: Body,
    pub validators: Validators,
    /// Unix seconds; the crawler overwrites it with its own clock.
    pub fetched_at: i64,
    /// Decoded body bytes read (after any gzip/brotli decoding).
    pub bytes_read: u64,
}

#[derive(Debug, Clone)]
pub enum FetchOutcome {
    Fetched(RawPage),
    NotModified {
        final_url: Url,
        validators: Validators,
        fetched_at: i64,
    },
}

/// A binary body from [`Fetcher::fetch_bytes`]; `content_type` is lowercased, without
/// parameters, and empty when the header is missing.
#[derive(Debug, Clone)]
pub struct BytesResponse {
    pub final_url: Url,
    pub content_type: String,
    pub body: Vec<u8>,
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("blocked: {0}")]
    Blocked(String),
    /// The body passed the type's normal size cap.
    #[error("response body exceeds the size limit")]
    TooLarge { bytes_read: u64 },
    /// The body was clipped at `FetchOptions::max_bytes`, a cap below the type's normal one
    /// that comes from the daily bandwidth allowance: defer the URL, do not count a failure.
    #[error("bandwidth allowance exhausted")]
    AllowanceExhausted { bytes_read: u64 },
    /// 429 or 503. `retry_after` is the parsed `Retry-After` header; capping it is the
    /// scheduler's job.
    #[error("rate limited")]
    RateLimited { retry_after: Option<Duration> },
    /// A failure after the response headers arrived and `bytes_read` (> 0) body bytes had
    /// been downloaded: a mid-body timeout or network error, or a rejected PDF sniff. The
    /// caller charges those bytes to the daily allowance and treats `cause` as the failure.
    /// Only `fetch_with` returns it; Phase 1 `fetch` unwraps it back to `cause`.
    #[error("{cause} after {bytes_read} bytes")]
    Interrupted {
        bytes_read: u64,
        cause: Box<FetchError>,
    },
    #[error("request timed out")]
    Timeout,
    /// A redirect loop or chain past the limit: permanent, never retried.
    #[error("too many redirects")]
    TooManyRedirects,
    #[error("unsupported content type: {0}")]
    UnsupportedType(String),
    #[error("HTTP status {0}")]
    Http(u16),
    #[error("network error: {0}")]
    Network(String),
}

impl FetchError {
    /// The text that may leave the process: `Display`, except that a network failure is a fixed
    /// phrase, because reqwest's text carries the full request URL with its query string.
    pub fn public_message(&self) -> String {
        match self {
            FetchError::Network(_) => "network error".to_owned(),
            FetchError::UnsupportedType(_) => "unsupported content type".to_owned(),
            FetchError::Interrupted { bytes_read, cause } => {
                format!("{} after {bytes_read} bytes", cause.public_message())
            }
            other => other.to_string(),
        }
    }

    /// Body bytes downloaded before this error (0 when none were, or none are known).
    pub fn bytes_read(&self) -> u64 {
        match self {
            FetchError::TooLarge { bytes_read }
            | FetchError::AllowanceExhausted { bytes_read }
            | FetchError::Interrupted { bytes_read, .. } => *bytes_read,
            _ => 0,
        }
    }

    fn after_bytes(self, bytes_read: usize) -> FetchError {
        match bytes_read {
            0 => self,
            n => FetchError::Interrupted {
                bytes_read: n as u64,
                cause: Box::new(self),
            },
        }
    }
}

/// Raised inside reqwest (resolver, redirect policy) and found again in the error
/// source chain, so it maps back to `FetchError::Blocked`.
#[derive(Debug)]
struct Blocked(String);

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "blocked: {}", self.0)
    }
}

impl StdError for Blocked {}

/// The browsing-domain exclusions every client of one [`Fetcher`] honours, shared with their
/// redirect policies so a change takes effect on the next request without rebuilding a client.
#[derive(Debug, Clone, Default)]
struct Exclusions(Arc<RwLock<Vec<String>>>);

impl Exclusions {
    fn set(&self, domains: Vec<String>) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = domains;
    }

    fn contains(&self, url: &Url) -> bool {
        let domains = self.0.read().unwrap_or_else(PoisonError::into_inner);
        url.host_str()
            .is_some_and(|host| domains.iter().any(|d| host_in_domain(host, d)))
    }
}

pub struct Fetcher {
    exclusions: Exclusions,
    client: reqwest::Client,
    /// For [`Fetcher::fetch_bytes`]: same guards, but no transport decoding and a longer
    /// total timeout.
    bytes_client: reqwest::Client,
    /// The same guard as `client`, but a redirect is returned, not followed.
    no_redirect_client: reqwest::Client,
    limits: FetchLimits,
}

/// Total time allowed for a [`Fetcher::fetch_bytes`] download (at least `FetchLimits::timeout`);
/// 32 MiB in 120 s needs about 2 Mbit/s. `FetchLimits::timeout` bounds each read instead.
const BYTES_TOTAL_TIMEOUT: Duration = Duration::from_secs(120);

impl Fetcher {
    pub fn new(limits: FetchLimits) -> Result<Fetcher, FetchError> {
        let exclusions = Exclusions::default();
        let build = |builder: reqwest::ClientBuilder| {
            builder
                .build()
                .map_err(|e| FetchError::Network(e.to_string()))
        };
        let client = build(
            guarded_builder(&limits, &exclusions)
                .gzip(true)
                .brotli(true)
                .timeout(limits.timeout),
        )?;
        // Bytes are returned as sent, so an integrity hash over the stored file still holds.
        let bytes_client = build(
            guarded_builder(&limits, &exclusions)
                .gzip(false)
                .brotli(false)
                .timeout(limits.timeout.max(BYTES_TOTAL_TIMEOUT))
                .read_timeout(limits.timeout),
        )?;
        let no_redirect_client = build(
            guarded_builder(&limits, &exclusions)
                .redirect(redirect::Policy::none())
                .timeout(limits.timeout),
        )?;
        Ok(Fetcher {
            exclusions,
            client,
            bytes_client,
            no_redirect_client,
            limits,
        })
    }

    /// Replaces the excluded browsing domains (normalized, as stored). Every request of every
    /// client, the first URL and each redirect hop, is refused as `Blocked` before it is sent
    /// when its host is one of these domains or under one. The engine refreshes this from the
    /// stored preferences each time it reads them; there is one set per fetcher.
    pub fn set_exclusions(&self, domains: Vec<String>) {
        self.exclusions.set(domains);
    }

    /// `url`'s host is on the excluded-domain list this fetcher refuses.
    pub fn is_excluded(&self, url: &Url) -> bool {
        self.exclusions.contains(url)
    }

    /// The underlying client, for trusted fixed URLs that carry no secret (model downloads follow
    /// the host's CDN redirects). A request with a key, token or body uses
    /// [`Fetcher::no_redirect_client`].
    ///
    /// Partly guarded only: hostnames (via `GuardedResolver`) and redirect hops (via the
    /// redirect policy) are checked, but a literal-IP URL on the first request is NOT,
    /// and no body cap or content-type check applies. Pass only trusted URLs (fixed or
    /// user-config base URLs); anything from a page, a user query or an agent must go
    /// through [`Fetcher::fetch`].
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// A client with the guard of [`Fetcher::client`] (same resolver, same literal-IP caveat)
    /// that follows no redirects, for requests that carry a body or secret headers: a
    /// 307/308 would send them on to another host.
    pub fn no_redirect_client(&self) -> &reqwest::Client {
        &self.no_redirect_client
    }

    /// HTML, XHTML, plain text or Markdown. PDFs and feeds are rejected as `UnsupportedType`.
    pub async fn fetch(&self, url: &Url) -> Result<FetchedPage, FetchError> {
        let outcome = match self
            .fetch_inner(url, &FetchOptions::default(), false, false)
            .await
        {
            Ok(outcome) => outcome,
            Err(FetchError::Interrupted { cause, .. }) => return Err(*cause),
            Err(e) => return Err(e),
        };
        match outcome {
            FetchOutcome::Fetched(RawPage {
                final_url,
                status,
                content_type,
                body: Body::Html(body) | Body::Text(body),
                fetched_at,
                ..
            }) => Ok(FetchedPage {
                final_url,
                status,
                content_type,
                body,
                fetched_at,
            }),
            FetchOutcome::Fetched(page) => Err(FetchError::UnsupportedType(page.content_type)),
            FetchOutcome::NotModified { .. } => Err(FetchError::Http(304)),
        }
    }

    /// Conditional fetch of a page (with PDFs and Office files) or a feed, through the same guarded client.
    ///
    /// Size caps, all on decoded bytes: HTML/text `FetchLimits::max_bytes`, PDF and Office
    /// [`PDF_MAX_BYTES`], feeds [`FEED_MAX_BYTES`], each lowered by `opts.max_bytes`.
    /// A feed body that reqwest decoded from gzip/brotli (so no `Content-Length` is left to
    /// check against the wire cap) may instead reach `MAX_SITEMAP_DECOMPRESSED` (50 MiB);
    /// the read stops at that many decoded bytes, so a decompression bomb never goes past it.
    /// shortcut: an identity-encoded chunked feed, which also has no `Content-Length`, gets the
    /// same 50 MiB; upgrade by decoding bodies ourselves if the wire cap must be exact.
    pub async fn fetch_with(
        &self,
        url: &Url,
        opts: &FetchOptions,
    ) -> Result<FetchOutcome, FetchError> {
        self.fetch_inner(url, opts, true, !opts.no_office).await
    }

    /// Any body, verbatim (no content-type filter, no charset decoding, and no gzip/brotli
    /// transport decoding: `Accept-Encoding: identity` is sent and a `Content-Encoding` the
    /// server adds anyway is left in place), through the same SSRF guard and redirect policy
    /// as [`Fetcher::fetch`]; at most `max_bytes` bytes as sent, else `TooLarge`. The whole
    /// download may take 120 s (or `FetchLimits::timeout` if longer); `FetchLimits::timeout`
    /// bounds each read.
    pub async fn fetch_bytes(
        &self,
        url: &Url,
        max_bytes: usize,
    ) -> Result<BytesResponse, FetchError> {
        let url = self.guarded_url(url)?;
        let mut resp = self
            .bytes_client
            .get(url)
            .header(ACCEPT_ENCODING, "identity")
            .send()
            .await
            .map_err(map_err)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(FetchError::Http(status.as_u16()));
        }
        let final_url = resp.url().clone();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map_or_else(String::new, |h| parse_content_type(h).0);
        if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
            return Err(FetchError::TooLarge { bytes_read: 0 });
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(map_err)? {
            let total = body.len() + chunk.len();
            if total > max_bytes {
                return Err(FetchError::TooLarge {
                    bytes_read: total as u64,
                });
            }
            body.extend_from_slice(&chunk);
        }
        Ok(BytesResponse {
            final_url,
            content_type,
            body,
        })
    }

    /// `url` without embedded credentials, after the initial-URL SSRF check.
    fn guarded_url(&self, url: &Url) -> Result<Url, FetchError> {
        let mut url = url.clone();
        // Never send credentials embedded in a URL (reqwest would turn them into Basic auth).
        // Both setters only fail for hostless URLs, which check_target rejects.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        check_target(&url, self.limits.allow_private).map_err(|b| FetchError::Blocked(b.0))?;
        if self.exclusions.contains(&url) {
            return Err(FetchError::Blocked(crate::engine::EXCLUDED_TEXT.into()));
        }
        Ok(url)
    }

    async fn fetch_inner(
        &self,
        url: &Url,
        opts: &FetchOptions,
        allow_pdf: bool,
        allow_office: bool,
    ) -> Result<FetchOutcome, FetchError> {
        let mut url = url.clone();
        let mut opts = opts.clone();
        loop {
            match self
                .fetch_attempt(&url, &opts, allow_pdf, allow_office)
                .await?
            {
                FetchAttempt::Done(outcome) => return Ok(outcome),
                FetchAttempt::RetryUnconditional(target) => {
                    url = target;
                    opts.validators = Validators::default();
                }
            }
        }
    }

    async fn fetch_attempt(
        &self,
        url: &Url,
        opts: &FetchOptions,
        allow_pdf: bool,
        allow_office: bool,
    ) -> Result<FetchAttempt, FetchError> {
        let url = self.guarded_url(url)?;
        if opts
            .crawl_prefs
            .as_ref()
            .is_some_and(|prefs| prefs.is_excluded_url(&url))
        {
            return Err(FetchError::Blocked(crate::engine::EXCLUDED_TEXT.into()));
        }

        let request_origin = url.origin();
        let request_path = url.path().to_owned();
        let request_query = url.query().map(str::to_owned);
        let accept = match opts.accept {
            Accept::Page => {
                // Omit text/markdown: some hosts (e.g. react.dev) return 404 when it is requested.
                // `classify` still accepts text/markdown if a server sends it unprompted.
                let mut accept = String::from("text/html, application/xhtml+xml, text/plain");
                if allow_pdf {
                    accept.push_str(", application/pdf");
                }
                if allow_office {
                    for kind in OFFICE_KINDS {
                        accept.push_str(", ");
                        accept.push_str(kind.mime());
                    }
                }
                accept
            }
            Accept::Robots => "text/plain, text/html;q=0.5, */*;q=0.1".to_owned(),
            Accept::Feed => "application/rss+xml, application/atom+xml, application/feed+json, \
                 application/json, application/xml, text/xml, application/gzip, \
                 application/x-gzip"
                .to_owned(),
        };
        let mut req = self.client.get(url).header(ACCEPT, accept);
        let mut conditional = false;
        for (name, value) in [
            (IF_NONE_MATCH, &opts.validators.etag),
            (IF_MODIFIED_SINCE, &opts.validators.last_modified),
        ] {
            // A stored validator that is not a legal header value is simply not sent.
            if let Some(v) = value.as_deref().and_then(|v| HeaderValue::from_str(v).ok()) {
                req = req.header(name, v);
                conditional = true;
            }
        }
        let mut resp = req.send().await.map_err(map_err)?;
        let status = resp.status();
        let final_url = resp.url().clone();
        if let Some(prefs) = &opts.crawl_prefs
            && (!is_crawlable(&final_url)
                || final_url.host_str().is_some_and(|h| prefs.is_blocked(h)))
        {
            return Err(FetchError::Blocked(
                "redirect target is not crawlable".into(),
            ));
        }
        let validators = Validators {
            etag: header_string(&resp, ETAG),
            last_modified: header_string(&resp, LAST_MODIFIED),
        };
        // A 304 says nothing about this URL unless the response came from the same origin,
        // path and query (a same-origin redirect can land on a different page).
        if status == reqwest::StatusCode::NOT_MODIFIED && conditional {
            let same_page = final_url.origin() == request_origin
                && final_url.path() == request_path
                && final_url.query() == request_query.as_deref();
            if !same_page {
                return Ok(FetchAttempt::RetryUnconditional(final_url));
            }
            return Ok(FetchAttempt::Done(FetchOutcome::NotModified {
                final_url,
                validators: Validators {
                    etag: validators.etag.or_else(|| opts.validators.etag.clone()),
                    last_modified: validators
                        .last_modified
                        .or_else(|| opts.validators.last_modified.clone()),
                },
                fetched_at: now_secs(),
            }));
        }
        if matches!(status.as_u16(), 429 | 503) {
            let retry_after = header_string(&resp, RETRY_AFTER).and_then(|v| parse_retry_after(&v));
            return Err(FetchError::RateLimited { retry_after });
        }
        if !status.is_success() {
            return Err(FetchError::Http(status.as_u16()));
        }
        let header = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let (content_type, charset) = parse_content_type(header);
        // The extension of the URL served (after redirects), else of the one asked for.
        let named = [final_url.path(), request_path.as_str()]
            .into_iter()
            .find_map(OfficeKind::from_path);
        let (mut kind, mut sniff) =
            classify(opts.accept, allow_pdf, allow_office, named, &content_type)
                .ok_or_else(|| FetchError::UnsupportedType(content_type.clone()))?;

        let content_length = resp.content_length();
        let normal = match kind {
            Kind::Html | Kind::Text => self.limits.max_bytes,
            Kind::Pdf | Kind::Office(_) => PDF_MAX_BYTES,
            // No Content-Length left means reqwest decoded the body (or it is chunked).
            Kind::Feed if content_length.is_none() => MAX_SITEMAP_DECOMPRESSED,
            Kind::Feed => FEED_MAX_BYTES,
        };
        let cap = normal.min(opts.max_bytes.unwrap_or(usize::MAX));
        let allowance_limited = cap < normal;
        let too_large = |bytes_read: u64, past_normal: bool| {
            if allowance_limited && !past_normal {
                FetchError::AllowanceExhausted { bytes_read }
            } else {
                FetchError::TooLarge { bytes_read }
            }
        };
        // RFC 9309 asks a crawler to parse at least the first 500 KiB of robots.txt: a longer
        // file is cut at the cap, not refused (and not mistaken for an exhausted allowance).
        let truncate = matches!(opts.accept, Accept::Robots) && cap >= ROBOTS_PARSE_MIN;
        if let Some(n) = content_length.filter(|&n| !truncate && n > cap as u64) {
            return Err(too_large(0, n > normal as u64));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| map_err(e).after_bytes(bytes.len()))?
        {
            let total = bytes.len() + chunk.len();
            if total > cap {
                if truncate {
                    bytes.extend_from_slice(&chunk[..cap - bytes.len()]);
                    break;
                }
                return Err(too_large(total as u64, total > normal));
            }
            bytes.extend_from_slice(&chunk);
            // An untyped body must prove to be what its name says before we keep downloading it.
            if let Some(magics) = sniff
                && bytes.len() >= magics.iter().map(|m| m.len()).max().unwrap_or(0)
            {
                let Some(found) = magics.iter().find(|m| bytes.starts_with(m)) else {
                    return Err(FetchError::UnsupportedType(content_type).after_bytes(bytes.len()));
                };
                if *found == PDF_MAGIC {
                    kind = Kind::Pdf;
                }
                sniff = None;
            }
        }
        if sniff.is_some() {
            return Err(FetchError::UnsupportedType(content_type).after_bytes(bytes.len()));
        }

        let bytes_read = bytes.len() as u64;
        let body = match kind {
            // max_bytes caps response bytes; the decoded String can be larger (U+FFFD is
            // 3 bytes in UTF-8, so a fully malformed body can grow up to 3x).
            Kind::Html => Body::Html(decode(&bytes, charset.as_deref())),
            Kind::Text => Body::Text(decode(&bytes, charset.as_deref())),
            Kind::Pdf => Body::Pdf(bytes),
            Kind::Office(kind) => Body::Office { kind, bytes },
            Kind::Feed => Body::Xml(bytes),
        };
        Ok(FetchAttempt::Done(FetchOutcome::Fetched(RawPage {
            final_url,
            status: status.as_u16(),
            content_type,
            body,
            validators,
            fetched_at: now_secs(),
            bytes_read,
        })))
    }
}

enum FetchAttempt {
    Done(FetchOutcome),
    RetryUnconditional(Url),
}

/// Client settings every fetch path shares: user agent, redirect policy, no cookies or proxy
/// and the guarded resolver.
fn guarded_builder(limits: &FetchLimits, exclusions: &Exclusions) -> reqwest::ClientBuilder {
    let exclusions = exclusions.clone();
    let max_redirects = limits.max_redirects;
    let allow_private = limits.allow_private;
    let policy = redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > max_redirects {
            return attempt.error("too many redirects");
        }
        if exclusions.contains(attempt.url()) {
            return attempt.error(Blocked(crate::engine::EXCLUDED_TEXT.into()));
        }
        match check_target(attempt.url(), allow_private) {
            Ok(()) => attempt.follow(),
            Err(blocked) => attempt.error(blocked),
        }
    });
    // No cookie store (reqwest's `cookies` feature is off) and no proxy: a proxy would
    // resolve names itself and bypass the guarded resolver.
    let mut builder = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(Duration::from_secs(30))
        .redirect(policy)
        .referer(false) // redirects must not leak the previous URL
        .no_proxy();
    if !allow_private {
        builder = builder.dns_resolver(Arc::new(GuardedResolver));
    }
    builder
}

#[derive(Clone, Copy)]
enum Kind {
    Html,
    Text,
    Pdf,
    Office(OfficeKind),
    Feed,
}

const OFFICE_KINDS: [OfficeKind; 3] = [OfficeKind::Docx, OfficeKind::Xlsx, OfficeKind::Pptx];

/// Magic numbers an untyped body may start with.
type Magics = &'static [&'static [u8]];
const PDF_ONLY: Magics = &[PDF_MAGIC];
const ZIP_ONLY: Magics = &[ZIP_MAGIC];
const ZIP_OR_PDF: Magics = &[ZIP_MAGIC, PDF_MAGIC];

/// The body kind for a content type, and the magic numbers the body must still start with (for
/// a type that says nothing about the file; the one found settles PDF against Office).
/// `named` is the Office kind the URL's extension names.
fn classify(
    accept: Accept,
    allow_pdf: bool,
    allow_office: bool,
    named: Option<OfficeKind>,
    content_type: &str,
) -> Option<(Kind, Option<Magics>)> {
    if allow_office && matches!(accept, Accept::Page) {
        if let Some(kind) = OfficeKind::from_mime(content_type) {
            return Some((Kind::Office(kind), Some(ZIP_ONLY)));
        }
        let untyped = matches!(content_type, "application/octet-stream" | "application/zip");
        if let Some(kind) = named.filter(|_| untyped) {
            // A name can lie (a PDF served as report.docx): the first bytes decide.
            let magics = if allow_pdf { ZIP_OR_PDF } else { ZIP_ONLY };
            return Some((Kind::Office(kind), Some(magics)));
        }
    }
    match (accept, content_type) {
        (Accept::Page, "text/html" | "application/xhtml+xml") => Some((Kind::Html, None)),
        (Accept::Page, "text/plain" | "text/markdown") => Some((Kind::Text, None)),
        (Accept::Page, "application/pdf") if allow_pdf => Some((Kind::Pdf, None)),
        (Accept::Page, "application/octet-stream") if allow_pdf => {
            Some((Kind::Pdf, Some(PDF_ONLY)))
        }
        (Accept::Feed, t) if FEED_TYPES.contains(&t) => Some((Kind::Feed, None)),
        (Accept::Robots, t) if !cannot_hold_robots_rules(t) => Some((Kind::Text, None)),
        _ => None,
    }
}

/// Structured or binary types that are never a robots.txt (npm serves a package named
/// "robots.txt" as JSON). A missing, `application/octet-stream` or unknown type is not listed:
/// the bytes are read as rules.
fn cannot_hold_robots_rules(content_type: &str) -> bool {
    ["image/", "audio/", "video/", "font/"]
        .iter()
        .any(|prefix| content_type.starts_with(prefix))
        || matches!(
            content_type,
            "application/json"
                | "application/pdf"
                | "application/zip"
                | "application/gzip"
                | "application/x-gzip"
        )
}

fn header_string(resp: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

pub(crate) fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Longest `Retry-After` reported; the scheduler applies its own, tighter clamp too.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 3600);

/// `Retry-After`: delta-seconds or an HTTP-date (a past date means zero), at most a day.
pub(crate) fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    let wait = match value.parse::<u64>() {
        Ok(secs) => Duration::from_secs(secs),
        Err(_) => httpdate::parse_http_date(value)
            .ok()?
            .duration_since(SystemTime::now())
            .unwrap_or_default(),
    };
    Some(wait.min(MAX_RETRY_AFTER))
}

fn map_err(err: reqwest::Error) -> FetchError {
    let mut source: Option<&(dyn StdError + 'static)> = Some(&err);
    while let Some(e) = source {
        if let Some(blocked) = e.downcast_ref::<Blocked>() {
            return FetchError::Blocked(blocked.0.clone());
        }
        source = e.source();
    }
    if err.is_redirect() {
        FetchError::TooManyRedirects
    } else if err.is_timeout() {
        FetchError::Timeout
    } else {
        FetchError::Network(err.to_string())
    }
}

/// Checks applied to the initial URL and to every redirect target.
fn check_target(url: &Url, allow_private: bool) -> Result<(), Blocked> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Blocked(format!("scheme {:?} is not allowed", url.scheme())));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Blocked("credentials in URL".into()));
    }
    if !allow_private && !is_allowed_target(url) {
        // A redirect hop's host is page-chosen, and this text reaches callers: never quote it.
        return Err(Blocked("the host is a private or reserved address".into()));
    }
    Ok(())
}

/// http(s) with a host that is not a blocked literal IP. Hostnames pass here and are
/// checked by `GuardedResolver` at connect time. The `url` crate has already folded
/// decimal/hex/octal/short IPv4 forms into `Host::Ipv4` and rejects IPv6 zone ids.
pub(crate) fn is_allowed_target(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && match url.host() {
            Some(Host::Ipv4(ip)) => !is_blocked_ip(IpAddr::V4(ip)),
            Some(Host::Ipv6(ip)) => !is_blocked_ip(IpAddr::V6(ip)),
            Some(Host::Domain(_)) => true,
            None => false,
        }
}

/// Loopback, private, link-local, CGNAT, unspecified, broadcast, multicast,
/// documentation, reserved and benchmarking ranges, IPv6 ULA/link-local/site-local,
/// IPv6 discard/6to4/Teredo, and IPv6 forms that embed a blocked IPv4 address
/// (mapped, compatible, IPv4-translated, NAT64).
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_v4(v4),
        IpAddr::V6(v6) => {
            // ::a.b.c.d and ::ffff:a.b.c.d (covers ::1 and :: via 0.0.0.0/8)
            if let Some(v4) = v6.to_ipv4() {
                return is_blocked_v4(v4);
            }
            let s = v6.segments();
            let o = v6.octets();
            // NAT64 64:ff9b::/96 (the gateway dials the embedded IPv4) and
            // IPv4-translated ::ffff:0:a.b.c.d (::ffff:0:0:0/96).
            if s[..6] == [0x64, 0xff9b, 0, 0, 0, 0] || s[..6] == [0, 0, 0, 0, 0xffff, 0] {
                return is_blocked_v4(Ipv4Addr::new(o[12], o[13], o[14], o[15]));
            }
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || (s[0] & 0xffc0) == 0xfec0 // site-local fec0::/10 (deprecated)
                || (s[0], s[1]) == (0x2001, 0x0db8) // documentation
                || (s[0], s[1], s[2]) == (0x64, 0xff9b, 1) // local-use NAT64 64:ff9b:1::/48
                || s[..4] == [0x100, 0, 0, 0] // discard 100::/64
                || s[0] == 0x2002 // 6to4 2002::/16: tunnels to an embedded IPv4 via relays
                || (s[0], s[1]) == (0x2001, 0) // Teredo 2001::/32
        }
    }
}

fn is_blocked_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0 // 0.0.0.0/8 "this network"
        || (a == 100 && (b & 0xc0) == 64) // CGNAT 100.64.0.0/10
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments 192.0.0.0/24
        || (a == 192 && b == 88 && c == 99) // deprecated 6to4 relay anycast 192.88.99.0/24
        || (a == 198 && (b & 0xfe) == 18) // benchmarking 198.18.0.0/15
        || a >= 240 // reserved 240.0.0.0/4
}

/// Resolves with the system resolver and keeps only allowed addresses. The connector
/// dials exactly what this returns, so the check and the connection cannot diverge.
#[derive(Debug, Clone, Copy)]
pub(crate) struct GuardedResolver;

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let found = tokio::net::lookup_host((host.as_str(), 0)).await?;
            let addrs = guard_addrs(found, |ip| !is_blocked_ip(ip))?;
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// The answers of one lookup that `allowed` accepts (a mixed answer keeps only those), or
/// `Blocked` when none is left. The connector dials exactly what this returns.
fn guard_addrs(
    found: impl Iterator<Item = SocketAddr>,
    allowed: impl Fn(IpAddr) -> bool,
) -> Result<Vec<SocketAddr>, Box<dyn StdError + Send + Sync>> {
    let addrs: Vec<SocketAddr> = found.filter(|addr| allowed(addr.ip())).collect();
    if addrs.is_empty() {
        return Err(Box::new(Blocked(
            "the host resolves only to blocked addresses".into(),
        )));
    }
    Ok(addrs)
}

/// Lowercased MIME essence and the optional `charset` parameter.
fn parse_content_type(header: &str) -> (String, Option<String>) {
    let mut parts = header.split(';');
    let essence = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let charset = parts.find_map(|p| {
        let (key, value) = p.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case("charset")
            .then(|| value.trim().trim_matches(['"', '\'']).to_owned())
    });
    (essence, charset)
}

/// Header charset, else `<meta charset>` in the first 1,024 bytes, else UTF-8.
/// Malformed sequences become U+FFFD; a BOM overrides both labels.
fn decode(bytes: &[u8], header_charset: Option<&str>) -> String {
    let encoding = header_charset
        .and_then(|label| Encoding::for_label(label.as_bytes()))
        .or_else(|| sniff_meta_charset(&bytes[..bytes.len().min(META_SNIFF_BYTES)]))
        .unwrap_or(UTF_8);
    encoding.decode(bytes).0.into_owned()
}

/// shortcut: takes the first `charset=` after the first `<meta`, which also matches
/// `http-equiv` content values; upgrade to the full HTML prescan if mislabels show up.
fn sniff_meta_charset(head: &[u8]) -> Option<&'static Encoding> {
    let lower = head.to_ascii_lowercase();
    let meta = find(&lower, b"<meta")?;
    let start = meta + find(&lower[meta..], b"charset=")? + b"charset=".len();
    let rest = &lower[start..];
    let rest = &rest[rest
        .iter()
        .position(|b| !matches!(b, b'"' | b'\'') && !b.is_ascii_whitespace())
        .unwrap_or(rest.len())..];
    let end = rest
        .iter()
        .position(|b| matches!(b, b'"' | b'\'' | b';' | b'>' | b'/') || b.is_ascii_whitespace())
        .unwrap_or(rest.len());
    // Per HTML, a meta-declared UTF-16 means UTF-8 (output_encoding maps it).
    Encoding::for_label(&rest[..end]).map(Encoding::output_encoding)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::dns::{Name, Resolve};
    use std::str::FromStr;
    use url::Url;

    #[test]
    fn robots_accept_reads_any_type_but_structured_or_binary_ones() {
        for read in [
            "",
            "text/plain",
            "text/html",
            "application/octet-stream",
            "application/x-robots",
        ] {
            assert!(
                classify(Accept::Robots, true, false, None, read).is_some(),
                "{read:?}"
            );
        }
        for skip in [
            "application/json",
            "application/pdf",
            "image/png",
            "video/mp4",
            "application/zip",
        ] {
            assert!(
                classify(Accept::Robots, true, false, None, skip).is_none(),
                "{skip}"
            );
        }
    }

    #[test]
    fn page_markdown_type_with_parameters_is_plain_text() {
        let (essence, charset) = parse_content_type("text/markdown; charset=utf-8");
        assert_eq!(essence, "text/markdown");
        assert_eq!(charset.as_deref(), Some("utf-8"));
        assert!(matches!(
            classify(Accept::Page, true, true, None, &essence),
            Some((Kind::Text, None))
        ));
    }

    #[test]
    fn classify_office_by_type_or_extension() {
        let docx = Some(OfficeKind::Docx);
        let office = |named, t| classify(Accept::Page, true, true, named, t);
        let kind = |r: Option<(Kind, Option<Magics>)>| match r {
            Some((Kind::Office(k), Some(magics))) => Some((k, magics)),
            _ => None,
        };
        // Its own type needs no extension but still a zip signature.
        assert_eq!(
            kind(office(None, OfficeKind::Xlsx.mime())),
            Some((OfficeKind::Xlsx, ZIP_ONLY))
        );
        // A zip or untyped body needs the extension; the name can lie, so a PDF also passes.
        for t in ["application/octet-stream", "application/zip"] {
            assert_eq!(
                kind(office(docx, t)),
                Some((OfficeKind::Docx, ZIP_OR_PDF)),
                "{t}"
            );
            assert_eq!(kind(office(None, t)), None, "{t}");
        }
        assert_eq!(
            kind(classify(Accept::Page, false, true, docx, "application/zip")),
            Some((OfficeKind::Docx, ZIP_ONLY))
        );
        // Untyped without a name stays the PDF candidate; with Office off nothing changes.
        assert!(matches!(
            office(None, "application/octet-stream"),
            Some((Kind::Pdf, Some(m))) if m == PDF_ONLY
        ));
        assert!(classify(Accept::Page, true, false, docx, "application/zip").is_none());
        assert!(classify(Accept::Page, true, false, None, OfficeKind::Docx.mime()).is_none());
        assert!(classify(Accept::Feed, true, true, docx, "application/zip").is_none());
    }

    #[test]
    fn sniffs_meta_charset_forms() {
        let enc = |s: &str| sniff_meta_charset(s.as_bytes()).map(Encoding::name);
        assert_eq!(enc("<meta charset=\"windows-1252\">"), Some("windows-1252"));
        assert_eq!(enc("<META CHARSET=iso-8859-2>"), Some("ISO-8859-2"));
        assert_eq!(
            enc("<meta http-equiv=\"Content-Type\" content=\"text/html; charset=shift_jis\">"),
            Some("Shift_JIS")
        );
        assert_eq!(enc("<meta charset=\"utf-16\">"), Some("UTF-8"));
        assert_eq!(enc("<meta charset=\"bogus\">"), None);
        assert_eq!(enc("<meta charset="), None);
        assert_eq!(enc("charset=windows-1252 but no meta"), None);
    }

    #[test]
    fn decode_never_panics_on_odd_input() {
        for bytes in [
            &b""[..],
            b"<meta",
            b"<meta charset=",
            b"\xff\xfe\x00",
            b"\xef\xbb\xbf",
        ] {
            let _ = decode(bytes, None);
            let _ = decode(bytes, Some(""));
        }
    }

    #[test]
    fn parses_retry_after() {
        assert_eq!(parse_retry_after(" 120 "), Some(Duration::from_secs(120)));
        assert_eq!(
            parse_retry_after("Thu, 01 Jan 1970 00:00:01 GMT"),
            Some(Duration::ZERO)
        );
        let soon = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(300));
        let d = parse_retry_after(&soon).unwrap();
        assert!((290..=300).contains(&d.as_secs()), "{d:?}");
        assert_eq!(parse_retry_after("soon"), None);
        assert_eq!(
            parse_retry_after(&u64::MAX.to_string()),
            Some(MAX_RETRY_AFTER)
        );
        assert_eq!(
            parse_retry_after("Fri, 31 Dec 9999 23:59:59 GMT"),
            Some(MAX_RETRY_AFTER)
        );
        assert_eq!(parse_retry_after(""), None);
    }

    #[test]
    fn parses_content_type() {
        assert_eq!(
            parse_content_type("Text/HTML; Charset=\"UTF-8\""),
            ("text/html".into(), Some("UTF-8".into()))
        );
        assert_eq!(parse_content_type(""), (String::new(), None));
    }

    #[test]
    fn blocked_ranges() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            // extras: broadcast, multicast, documentation, reserved, NAT64, mapped private
            "255.255.255.255",
            "224.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "240.0.0.1",
            "ff02::1",
            "2001:db8::1",
            "64:ff9b::a00:1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::",
            // fix round 1: 6to4, Teredo, IPv4-translated, discard, 6to4 relay anycast
            "2002:808:808::1",
            "2001:0:4136:e378::1",
            "::ffff:0:7f00:1",
            "100::1",
            "192.88.99.1",
            // H3-A: range edges, cloud metadata, compatible and NAT64 wrappers of private v4
            "10.255.255.255",
            "172.31.255.255",
            "192.168.255.255",
            "169.254.0.1",
            "100.127.255.255",
            "fd00:ec2::254",
            "fdff::1",
            "fec0::1",
            "::10.0.0.1",
            "::127.0.0.1",
            "::169.254.169.254",
            "::ffff:100.64.0.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::c0a8:1",
        ] {
            assert!(is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "93.184.216.34",
            "1.1.1.1",
            "2606:4700::1111",
            "64:ff9b::808:808",
            "100.63.255.255",
            "100.128.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "169.253.255.255",
            "169.255.0.1",
            "11.0.0.1",
            "9.255.255.255",
            "::ffff:8.8.8.8",
        ] {
            assert!(!is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn blocks_redirect_to_metadata_ip() {
        assert!(!is_allowed_target(
            &Url::parse("http://169.254.169.254/latest").unwrap()
        ));
        assert!(!is_allowed_target(
            &Url::parse("http://2130706433/").unwrap()
        ));
        assert!(!is_allowed_target(&Url::parse("http://0x7f.1/").unwrap()));
        assert!(!is_allowed_target(
            &Url::parse("http://[::ffff:7f00:1]/").unwrap()
        ));
        assert!(!is_allowed_target(
            &Url::parse("ftp://example.com/").unwrap()
        ));
        assert!(is_allowed_target(
            &Url::parse("https://example.com:8443/").unwrap()
        ));
        assert!(is_allowed_target(
            &Url::parse("http://93.184.216.34/").unwrap()
        ));
    }

    #[test]
    fn the_parsed_host_decides_not_the_userinfo_text() {
        let allowed = |s: &str| is_allowed_target(&Url::parse(s).unwrap());
        assert!(!allowed("http://example.com:80@127.0.0.1/"));
        assert!(!allowed("http://example.com@169.254.169.254/"));
        assert!(!allowed("http://127.0.0.1\\@example.com:80/"));
        assert!(!allowed("http://１２７.０.０.１/"));
        assert!(allowed("http://127.0.0.1@example.com/"));
        assert!(allowed("http://example.com:80/@127.0.0.1"));
        assert!(allowed("http://example.com/?u=http://127.0.0.1/"));
    }

    #[tokio::test]
    async fn blocks_hostname_resolving_to_loopback() {
        let name = Name::from_str("localhost").unwrap();
        assert!(GuardedResolver.resolve(name).await.is_err());
    }

    // ---- outbound policy: fake DNS, so mixed answers, rebinding and redirect hops can be
    // exercised end to end. The test servers live on loopback, which the guard refuses, so the
    // names in `exempt` may reach 127.0.0.1 (standing in for a public address) and nothing else.

    struct Fake {
        /// name -> one answer set per lookup (the last repeats)
        answers: std::collections::HashMap<&'static str, Vec<Vec<IpAddr>>>,
        exempt: Vec<&'static str>,
        calls: std::sync::Mutex<std::collections::HashMap<String, usize>>,
    }

    impl Resolve for Fake {
        fn resolve(&self, name: Name) -> Resolving {
            let n = {
                let mut calls = self.calls.lock().unwrap();
                let n = calls.entry(name.as_str().to_owned()).or_default();
                *n += 1;
                *n - 1
            };
            let sets = self.answers.get(name.as_str());
            let ips = sets.and_then(|s| s.get(n.min(s.len().saturating_sub(1))).cloned());
            let exempt = self.exempt.contains(&name.as_str());
            Box::pin(async move {
                let ips = ips.ok_or("no such host")?;
                let found = ips.into_iter().map(|ip| SocketAddr::new(ip, 0));
                let addrs = guard_addrs(found, |a| {
                    (exempt && a == ip("127.0.0.1")) || !is_blocked_ip(a)
                })?;
                Ok(Box::new(addrs.into_iter()) as Addrs)
            })
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn fake_fetcher(answers: &[(&'static str, &[&[&str]])], exempt: &[&'static str]) -> Fetcher {
        let resolver = Arc::new(Fake {
            answers: answers
                .iter()
                .map(|(name, sets)| {
                    let sets = sets.iter().map(|s| s.iter().map(|a| ip(a)).collect());
                    (*name, sets.collect())
                })
                .collect(),
            exempt: exempt.to_vec(),
            calls: Default::default(),
        });
        let limits = FetchLimits::default();
        let exclusions = Exclusions::default();
        let build = |b: reqwest::ClientBuilder| {
            b.dns_resolver(resolver.clone())
                .timeout(Duration::from_secs(5))
                .build()
                .unwrap()
        };
        Fetcher {
            client: build(guarded_builder(&limits, &exclusions)),
            bytes_client: build(guarded_builder(&limits, &exclusions)),
            no_redirect_client: build(
                guarded_builder(&limits, &exclusions).redirect(redirect::Policy::none()),
            ),
            exclusions,
            limits,
        }
    }

    #[test]
    fn mixed_answer_keeps_only_allowed_addresses() {
        let found = |ips: &[&str]| {
            ips.iter()
                .map(|a| SocketAddr::new(ip(a), 0))
                .collect::<Vec<_>>()
                .into_iter()
        };
        let kept = guard_addrs(
            found(&[
                "10.0.0.1",
                "93.184.216.34",
                "127.0.0.1",
                "::ffff:10.0.0.1",
                "169.254.169.254",
                "fd00:ec2::254",
                "2606:4700::1111",
                "64:ff9b::7f00:1",
            ]),
            |ip| !is_blocked_ip(ip),
        )
        .unwrap();
        let kept: Vec<IpAddr> = kept.iter().map(SocketAddr::ip).collect();
        assert_eq!(kept, [ip("93.184.216.34"), ip("2606:4700::1111")]);
        let err = guard_addrs(found(&["10.0.0.1", "::1"]), |ip| !is_blocked_ip(ip)).unwrap_err();
        assert!(err.downcast_ref::<Blocked>().is_some());
    }

    async fn page_server() -> wiremock::MockServer {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("<html>ok</html>", "text/html")
                    // a fresh connection (so a fresh lookup) for every request
                    .insert_header("connection", "close"),
            )
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn mixed_dns_answer_is_fetched_from_the_allowed_address() {
        let server = page_server().await;
        let port = server.address().port();
        let f = fake_fetcher(
            &[(
                "mixed.test",
                &[&["10.0.0.1", "127.0.0.1", "169.254.169.254"]],
            )],
            &["mixed.test"],
        );
        let page = f
            .fetch(&Url::parse(&format!("http://mixed.test:{port}/")).unwrap())
            .await
            .unwrap();
        assert_eq!(page.status, 200);
    }

    #[tokio::test]
    async fn names_with_only_blocked_answers_never_connect() {
        let server = page_server().await;
        let port = server.address().port();
        let f = fake_fetcher(
            &[
                ("loop.test", &[&["127.0.0.1"]]),
                ("loop6.test", &[&["::1"]]),
                ("mapped.test", &[&["::ffff:127.0.0.1"]]),
                ("compat.test", &[&["::127.0.0.1"]]),
                ("nat64.test", &[&["64:ff9b::7f00:1"]]),
                ("meta.test", &[&["169.254.169.254"]]),
                ("ecs.test", &[&["fd00:ec2::254"]]),
                ("cgnat.test", &[&["100.64.0.1"]]),
                (
                    "rfc1918.test",
                    &[&["10.1.2.3", "192.168.0.1", "172.16.0.9"]],
                ),
                ("both.test", &[&["127.0.0.1", "10.0.0.1"]]),
                ("nxdomain.test", &[]),
            ],
            &[],
        );
        for name in [
            "loop", "loop6", "mapped", "compat", "nat64", "meta", "ecs", "cgnat", "rfc1918", "both",
        ] {
            let url = Url::parse(&format!("http://{name}.test:{port}/")).unwrap();
            let err = f.fetch(&url).await.unwrap_err();
            assert!(matches!(err, FetchError::Blocked(_)), "{name}: {err:?}");
            let err = f.fetch_bytes(&url, 1024).await.unwrap_err();
            assert!(matches!(err, FetchError::Blocked(_)), "{name}: {err:?}");
            let err = f.no_redirect_client().get(url).send().await.unwrap_err();
            assert!(find_blocked(&err).is_some(), "{name}: {err:?}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    fn find_blocked(err: &reqwest::Error) -> Option<&Blocked> {
        let mut source = err.source();
        while let Some(e) = source {
            if let Some(b) = e.downcast_ref::<Blocked>() {
                return Some(b);
            }
            source = e.source();
        }
        None
    }

    #[tokio::test]
    async fn rebinding_to_a_private_address_is_refused_at_the_next_connect() {
        let server = page_server().await;
        let url = Url::parse(&format!("http://rebind.test:{}/", server.address().port())).unwrap();
        // public (here: exempt loopback) first, private on every later lookup
        let f = fake_fetcher(
            &[("rebind.test", &[&["127.0.0.1"], &["10.0.0.1"]])],
            &["rebind.test"],
        );
        assert_eq!(f.fetch(&url).await.unwrap().status, 200);
        let err = f.fetch(&url).await.unwrap_err();
        assert!(matches!(err, FetchError::Blocked(_)), "{err:?}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn redirects_to_forbidden_targets_are_refused_at_every_hop() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        let port = server.address().port();
        let targets = [
            format!("http://127.0.0.1:{port}/secret"),
            format!("http://2130706433:{port}/secret"),
            format!("http://0x7f.1:{port}/secret"),
            format!("http://017700000001:{port}/secret"),
            format!("http://[::ffff:7f00:1]:{port}/secret"),
            format!("http://[::127.0.0.1]:{port}/secret"),
            format!("http://[::1]:{port}/secret"),
            format!("http://[64:ff9b::7f00:1]:{port}/secret"),
            format!("http://loop.test:{port}/secret"),
            format!("http://rfc1918.test:{port}/secret"),
            format!("http://u:pw@pub.test:{port}/secret"),
            format!("http://pub.test:80@127.0.0.1:{port}/secret"),
            "http://169.254.169.254/latest/meta-data/".to_owned(),
            "http://[fd00:ec2::254]/latest/meta-data/".to_owned(),
            "http://100.64.0.1/".to_owned(),
            "http://10.0.0.1/".to_owned(),
            "http://192.168.1.1/".to_owned(),
            "http://[fe80::1]/".to_owned(),
            "ftp://pub.test/x".to_owned(),
            "gopher://pub.test/x".to_owned(),
            "file:///etc/passwd".to_owned(),
            "data:text/plain,x".to_owned(),
            "javascript:alert(1)".to_owned(),
        ];
        for (i, target) in targets.iter().enumerate() {
            // hop 1 redirects straight to the target; hop 2 goes through a clean hop first
            Mock::given(path(format!("/h1/{i}")))
                .respond_with(ResponseTemplate::new(302).insert_header("location", target.as_str()))
                .mount(&server)
                .await;
            Mock::given(path(format!("/h2/{i}")))
                .respond_with(
                    ResponseTemplate::new(302).insert_header("location", format!("/h1/{i}")),
                )
                .mount(&server)
                .await;
        }
        Mock::given(path("/secret"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("secret", "text/html"))
            .mount(&server)
            .await;
        // pub.test is the only name allowed to reach the server
        let f = fake_fetcher(
            &[
                ("pub.test", &[&["127.0.0.1"]]),
                ("loop.test", &[&["127.0.0.1"]]),
                ("rfc1918.test", &[&["10.0.0.1", "192.168.0.1"]]),
            ],
            &["pub.test"],
        );
        for (i, target) in targets.iter().enumerate() {
            for hop in ["h1", "h2"] {
                let url = Url::parse(&format!("http://pub.test:{port}/{hop}/{i}")).unwrap();
                for result in [
                    f.fetch(&url).await.map(drop),
                    f.fetch_bytes(&url, 1024).await.map(drop),
                ] {
                    // a Location the HTTP stack cannot turn into a request comes back as the 302
                    assert!(
                        matches!(result, Err(FetchError::Blocked(_) | FetchError::Http(302))),
                        "{hop} {target}: {result:?}"
                    );
                }
            }
        }
        let seen = server.received_requests().await.unwrap();
        assert!(
            seen.iter().all(|r| r.url.path() != "/secret"),
            "a forbidden redirect target was requested"
        );
    }
}
