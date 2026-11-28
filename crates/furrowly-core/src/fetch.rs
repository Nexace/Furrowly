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
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use encoding_rs::{Encoding, UTF_8};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::CONTENT_TYPE;
use reqwest::redirect;
use url::{Host, Url};

const USER_AGENT: &str = "Furrowly/0.1";
const ALLOWED_TYPES: [&str; 3] = ["text/html", "application/xhtml+xml", "text/plain"];
const META_SNIFF_BYTES: usize = 1024;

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

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("blocked: {0}")]
    Blocked(String),
    #[error("response body exceeds the size limit")]
    TooLarge,
    #[error("request timed out")]
    Timeout,
    #[error("unsupported content type: {0}")]
    UnsupportedType(String),
    #[error("HTTP status {0}")]
    Http(u16),
    #[error("network error: {0}")]
    Network(String),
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

pub struct Fetcher {
    client: reqwest::Client,
    limits: FetchLimits,
}

impl Fetcher {
    pub fn new(limits: FetchLimits) -> Result<Fetcher, FetchError> {
        let max_redirects = limits.max_redirects;
        let allow_private = limits.allow_private;
        let policy = redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() > max_redirects {
                return attempt.error("too many redirects");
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
            .timeout(limits.timeout)
            .redirect(policy)
            .referer(false) // redirects must not leak the previous URL
            .no_proxy();
        if !allow_private {
            builder = builder.dns_resolver(Arc::new(GuardedResolver));
        }
        let client = builder
            .build()
            .map_err(|e| FetchError::Network(e.to_string()))?;
        Ok(Fetcher { client, limits })
    }

    /// The underlying client, for providers calling trusted endpoints.
    ///
    /// Partly guarded only: hostnames (via `GuardedResolver`) and redirect hops (via the
    /// redirect policy) are checked, but a literal-IP URL on the first request is NOT,
    /// and no body cap or content-type check applies. Pass only trusted URLs (fixed or
    /// user-config base URLs); anything from a page, a user query or an agent must go
    /// through [`Fetcher::fetch`].
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    pub async fn fetch(&self, url: &Url) -> Result<FetchedPage, FetchError> {
        let mut url = url.clone();
        // Never send credentials embedded in a URL (reqwest would turn them into Basic auth).
        // Both setters only fail for hostless URLs, which check_target rejects.
        let _ = url.set_username("");
        let _ = url.set_password(None);
        check_target(&url, self.limits.allow_private).map_err(|b| FetchError::Blocked(b.0))?;

        let mut resp = self.client.get(url).send().await.map_err(map_err)?;
        let status = resp.status();
        if !status.is_success() {
            return Err(FetchError::Http(status.as_u16()));
        }
        let final_url = resp.url().clone();
        let header = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let (content_type, charset) = parse_content_type(header);
        if !ALLOWED_TYPES.contains(&content_type.as_str()) {
            return Err(FetchError::UnsupportedType(content_type));
        }

        let max = self.limits.max_bytes;
        if resp.content_length().is_some_and(|n| n > max as u64) {
            return Err(FetchError::TooLarge);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(map_err)? {
            if bytes.len() + chunk.len() > max {
                return Err(FetchError::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }

        Ok(FetchedPage {
            final_url,
            status: status.as_u16(),
            content_type,
            // max_bytes caps response bytes; the decoded String can be larger (U+FFFD is
            // 3 bytes in UTF-8, so a fully malformed body can grow up to 3x).
            body: decode(&bytes, charset.as_deref()),
            fetched_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64),
        })
    }
}

fn map_err(err: reqwest::Error) -> FetchError {
    let mut source: Option<&(dyn StdError + 'static)> = Some(&err);
    while let Some(e) = source {
        if let Some(blocked) = e.downcast_ref::<Blocked>() {
            return FetchError::Blocked(blocked.0.clone());
        }
        source = e.source();
    }
    if err.is_timeout() {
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
        let host = url.host_str().unwrap_or("");
        return Err(Blocked(format!("{host} is a private or reserved address")));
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
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|addr| !is_blocked_ip(addr.ip()))
                .collect();
            if addrs.is_empty() {
                let blocked = Blocked(format!("{host} resolves only to blocked addresses"));
                return Err(Box::new(blocked) as Box<dyn StdError + Send + Sync>);
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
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
        ] {
            assert!(is_blocked_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "93.184.216.34",
            "1.1.1.1",
            "2606:4700::1111",
            "64:ff9b::808:808",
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

    #[tokio::test]
    async fn blocks_hostname_resolving_to_loopback() {
        let name = Name::from_str("localhost").unwrap();
        assert!(GuardedResolver.resolve(name).await.is_err());
    }
}
