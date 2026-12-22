//! Site maps: the URLs of a site from its sitemaps, the local index and a shallow walk of its
//! first pages. Nothing here is indexed, and no JavaScript runs. The seed and every discovered
//! URL go through the guarded fetcher and the robots cache like a crawl.
//!
//! This deliberately does not reuse the `RunMode::Scoped` crawl: a map must not index pages and
//! needs the discovered links, which `CrawlReport` does not return.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::engine::{Engine, EngineError};
use crate::feeds::{MAX_SITEMAP_URLS, Sitemap, parse_sitemap};
use crate::fetch::{Accept, Body, FetchError, FetchOptions, FetchOutcome, RawPage};
use crate::filters::host_matches;
use crate::prefs::Prefs;
use crate::schedule::host_delay;
use crate::urlnorm::{Url, canonicalize, host_key};
use crate::urlpolicy::{has_credentials, is_crawlable};
use crate::worker::{Job, JobOutput};

pub const MAP_MAX_LIMIT: usize = 5_000;
pub const MAP_MAX_SITEMAPS: usize = 20;

/// Distinct origins whose robots.txt one map may fetch (subdomains listed by a sitemap).
const MAX_ROBOTS_ORIGINS: usize = 20;
/// Same-host links of the seed considered as walk targets.
const MAX_WALK_CANDIDATES: usize = 200;
/// A site's `Crawl-delay` is honoured up to this long so a map stays interactive.
const MAX_MAP_DELAY: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SitemapMode {
    Include,
    Skip,
    Only,
}

#[derive(Debug, Clone)]
pub struct MapOptions {
    pub search: Option<String>,
    pub limit: usize,
    pub sitemap: SitemapMode,
    pub include_subdomains: bool,
    pub ignore_query: bool,
    /// Pages fetched for links: the seed plus up to `walk_pages - 1` of its same-host links.
    pub walk_pages: u32,
}

impl Default for MapOptions {
    fn default() -> Self {
        MapOptions {
            search: None,
            limit: 100,
            sitemap: SitemapMode::Include,
            include_subdomains: true,
            ignore_query: true,
            walk_pages: 5,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapLink {
    pub url: Url,
    pub title: Option<String>,
    pub description: Option<String>,
}

/// `from_*` count the returned links by the first source that found them.
#[derive(Debug, Clone, Default)]
pub struct MapResult {
    pub links: Vec<MapLink>,
    pub from_sitemaps: u32,
    pub from_index: u32,
    pub from_walk: u32,
    pub notices: Vec<String>,
}

#[derive(Clone, Copy)]
enum Source {
    Walk,
    Sitemap,
    Index,
}

struct Found {
    link: MapLink,
    source: Source,
}

impl Found {
    fn bare(url: Url, source: Source) -> Self {
        Found {
            link: MapLink {
                url,
                title: None,
                description: None,
            },
            source,
        }
    }
}

/// Spaces requests to one host by the politeness delay.
struct Pace {
    delay: Duration,
    last: HashMap<String, Instant>,
}

impl Pace {
    async fn wait(&mut self, url: &Url) {
        let key = host_key(url);
        if let Some(at) = self.last.get(&key) {
            tokio::time::sleep_until((*at + self.delay).into()).await;
        }
        self.last.insert(key, Instant::now());
    }
}

/// A page the walk fetched: its final URL, metadata and the links on it.
struct Walked {
    url: Url,
    title: Option<String>,
    description: Option<String>,
    links: Vec<Url>,
}

impl Engine {
    /// Lists the URLs of the site at `url`. Fetch failures become notices; only a seed that may
    /// not be fetched (credentials, not crawlable, not http/https) is an error.
    pub async fn map_site(&self, url: &str, opts: &MapOptions) -> Result<MapResult, EngineError> {
        let seed = canonicalize(url)?;
        if Url::parse(url.trim()).is_ok_and(|raw| has_credentials(&raw))
            || has_credentials(&seed)
            || !is_crawlable(&seed)
        {
            return Err(EngineError::Refused(
                "the URL carries credentials or is not crawlable".into(),
            ));
        }
        // Reading the preferences also points the fetcher at the current exclusions, which
        // then refuse every robots, sitemap and page request (and redirect hop) to them.
        let prefs = self.prefs().await?;
        if prefs.is_excluded_url(&seed) {
            return Err(EngineError::Refused(crate::engine::EXCLUDED_TEXT.into()));
        }
        // A block rule hides the host from search for every caller, so its listing is refused
        // too. This can over-refuse: the longest rule wins, so a subdomain with its own Boost
        // or Lower rule under a block-ruled seed is not hidden, and its entries would pass
        // `map_finish`, but are not listed (the owner can map that subdomain directly).
        if seed.host_str().is_some_and(|host| prefs.is_blocked(host)) {
            return Err(EngineError::Refused(crate::engine::BLOCKED_TEXT.into()));
        }
        let mut out = MapResult::default();
        let limit = opts.limit.min(MAP_MAX_LIMIT);
        if opts.limit > MAP_MAX_LIMIT {
            out.notices.push(format!("limit capped at {MAP_MAX_LIMIT}"));
        }

        let policy = self.robots.policy(&self.fetcher, &seed).await;
        let delay =
            host_delay(self.config.crawl.per_host_delay_ms, policy.crawl_delay).min(MAX_MAP_DELAY);
        let mut pace = Pace {
            delay,
            last: HashMap::new(),
        };

        let mut found: Vec<Found> = Vec::new();
        if opts.sitemap != SitemapMode::Only && opts.walk_pages > 0 {
            if policy.allowed {
                self.map_walk(&seed, opts, &mut pace, &mut found, &mut out.notices)
                    .await;
            } else if policy.unreachable {
                out.notices
                    .push("robots.txt could not be fetched; skipping crawl walk".into());
            } else {
                out.notices
                    .push("robots.txt disallows the seed page".into());
            }
        }
        if opts.sitemap != SitemapMode::Skip {
            let mut starts = policy.sitemaps.clone();
            if let Ok(default) = seed.join("/sitemap.xml") {
                starts.push(default);
            }
            self.map_sitemaps(&seed, starts, opts, &mut pace, &mut found, &mut out.notices)
                .await;
        }
        if opts.sitemap != SitemapMode::Only {
            self.map_index(&seed, opts, &mut found).await?;
        }

        let mut links = merge(found, opts.ignore_query);
        if let Some(search) = opts.search.as_deref() {
            rank(&mut links, search);
        }
        self.map_finish(links, limit, &prefs, &mut out).await;
        Ok(out)
    }

    /// Drops URLs on a blocked or excluded host (index, sitemap and walk entries alike, as
    /// search hides them; read from the preferences, not the robots cache, whose verdicts
    /// outlive a new exclusion) and robots-disallowed URLs, truncates to `limit` and fills
    /// the counters.
    async fn map_finish(
        &self,
        links: Vec<Found>,
        limit: usize,
        prefs: &Prefs,
        out: &mut MapResult,
    ) {
        let mut origins: HashSet<String> = HashSet::new();
        let mut dropped_origins = false;
        for found in links {
            if out.links.len() >= limit {
                break;
            }
            if found
                .link
                .url
                .host_str()
                .is_none_or(|host| prefs.is_blocked(host))
            {
                continue;
            }
            let origin = found.link.url.origin().ascii_serialization();
            if !origins.contains(&origin) {
                if origins.len() >= MAX_ROBOTS_ORIGINS {
                    dropped_origins = true;
                    continue;
                }
                origins.insert(origin);
            }
            if !self.robots.allowed(&self.fetcher, &found.link.url).await {
                continue;
            }
            match found.source {
                Source::Walk => out.from_walk += 1,
                Source::Sitemap => out.from_sitemaps += 1,
                Source::Index => out.from_index += 1,
            }
            out.links.push(found.link);
        }
        if dropped_origins {
            out.notices.push(format!(
                "URLs on more than {MAX_ROBOTS_ORIGINS} hosts were dropped"
            ));
        }
    }

    async fn map_get(&self, url: &Url, accept: Accept) -> Result<RawPage, String> {
        let opts = FetchOptions {
            accept,
            no_office: true,
            ..FetchOptions::default()
        };
        match self.fetcher.fetch_with(url, &opts).await {
            Ok(FetchOutcome::Fetched(page)) => Ok(page),
            Ok(FetchOutcome::NotModified { .. }) => Err("unexpected 304".into()),
            Err(err) => Err(fetch_failure(&err)),
        }
    }

    /// Sitemap files breadth-first: at most [`MAP_MAX_SITEMAPS`] files and 50,000 URLs, index
    /// children only within the seed's host (and its subdomains when allowed).
    async fn map_sitemaps(
        &self,
        seed: &Url,
        starts: Vec<Url>,
        opts: &MapOptions,
        pace: &mut Pace,
        found: &mut Vec<Found>,
        notices: &mut Vec<String>,
    ) {
        let mut seen: HashSet<String> = HashSet::new();
        let mut queue: VecDeque<Url> = starts
            .into_iter()
            .filter(|u| seen.insert(u.as_str().to_owned()))
            .collect();
        let (mut files, mut urls) = (0, 0);
        while let Some(sitemap) = queue.pop_front() {
            if files >= MAP_MAX_SITEMAPS {
                notices.push(format!("stopped after {MAP_MAX_SITEMAPS} sitemap files"));
                break;
            }
            files += 1;
            pace.wait(&sitemap).await;
            let bytes = match self.map_get(&sitemap, Accept::Feed).await {
                Ok(RawPage {
                    body: Body::Xml(bytes),
                    ..
                }) => bytes,
                Ok(_) => continue,
                // A site without a sitemap at the default place is normal.
                Err(err) if err == "HTTP status 404" => continue,
                Err(err) => {
                    notices.push(format!("a sitemap could not be fetched: {err}"));
                    continue;
                }
            };
            match parse_sitemap(&bytes) {
                Ok(Sitemap::UrlSet(entries)) => {
                    for entry in entries {
                        if urls >= MAX_SITEMAP_URLS {
                            notices.push(format!("stopped after {MAX_SITEMAP_URLS} sitemap URLs"));
                            return;
                        }
                        if in_scope(&entry.url, seed, opts.include_subdomains) {
                            urls += 1;
                            found.push(Found::bare(entry.url, Source::Sitemap));
                        }
                    }
                }
                Ok(Sitemap::Index(children)) => {
                    for child in children {
                        if in_scope(&child, seed, opts.include_subdomains)
                            && seen.insert(child.as_str().to_owned())
                        {
                            queue.push_back(child);
                        }
                    }
                }
                Err(_) => notices.push("a sitemap could not be parsed".to_owned()),
            }
        }
    }

    async fn map_index(
        &self,
        seed: &Url,
        opts: &MapOptions,
        found: &mut Vec<Found>,
    ) -> Result<(), EngineError> {
        let key = host_key(seed);
        let subdomains = opts.include_subdomains;
        let docs = self
            .with_store(move |store| store.docs_by_host(&key, subdomains, MAP_MAX_LIMIT))
            .await?;
        for doc in docs {
            let mut entry = Found::bare(doc.url, Source::Index);
            entry.link.title = Some(doc.title).filter(|t| !t.trim().is_empty());
            found.push(entry);
        }
        Ok(())
    }

    /// The seed page plus up to `walk_pages - 1` same-host links from it, fetched one at a time.
    /// Their text is extracted in the worker for links, title and description; nothing is stored.
    async fn map_walk(
        &self,
        seed: &Url,
        opts: &MapOptions,
        pace: &mut Pace,
        found: &mut Vec<Found>,
        notices: &mut Vec<String>,
    ) {
        pace.wait(seed).await;
        let first = match self.map_walk_page(seed).await {
            Ok(page) => page,
            Err(err) => {
                notices.push(format!("the page could not be read: {err}"));
                return;
            }
        };
        let mut seen: HashSet<String> = HashSet::from([seed.as_str().to_owned()]);
        let targets: Vec<Url> = first
            .links
            .iter()
            .filter(|l| host_key(l) == host_key(seed) && seen.insert(l.as_str().to_owned()))
            .take(MAX_WALK_CANDIDATES)
            .cloned()
            .collect();
        push_walked(first, found);

        let mut budget = opts.walk_pages.saturating_sub(1);
        for target in targets {
            if budget == 0 {
                break;
            }
            if !self.robots.allowed(&self.fetcher, &target).await {
                continue;
            }
            budget -= 1;
            pace.wait(&target).await;
            match self.map_walk_page(&target).await {
                Ok(page) => push_walked(page, found),
                Err(err) => notices.push(format!("a linked page could not be read: {err}")),
            }
        }
    }

    async fn map_walk_page(&self, url: &Url) -> Result<Walked, String> {
        let page = self.map_get(url, Accept::Page).await?;
        let base = canonicalize(page.final_url.as_str()).unwrap_or_else(|_| url.clone());
        let Body::Html(html) = page.body else {
            return Ok(Walked {
                url: base,
                title: None,
                description: None,
                links: Vec::new(),
            });
        };
        match self
            .workers
            .run(Job::ExtractHtml {
                html,
                base: base.clone(),
            })
            .await
        {
            Ok(JobOutput::Html { extracted, signals }) => Ok(Walked {
                url: base,
                title: Some(extracted.title).filter(|t| !t.trim().is_empty()),
                description: signals.description,
                links: signals
                    .links
                    .iter()
                    .filter_map(|l| canonicalize(l.as_str()).ok())
                    .collect(),
            }),
            Ok(JobOutput::Pdf { .. } | JobOutput::Office { .. }) => {
                Err("unexpected document result".into())
            }
            Err(_) => Err("could not parse the page".into()),
        }
    }
}

fn push_walked(page: Walked, found: &mut Vec<Found>) {
    found.push(Found {
        link: MapLink {
            url: page.url,
            title: page.title,
            description: page.description,
        },
        source: Source::Walk,
    });
    found.extend(page.links.into_iter().map(|u| Found::bare(u, Source::Walk)));
}

/// Fixed words for a failed fetch: a notice never carries a URL, a host or text a server chose.
fn fetch_failure(err: &FetchError) -> String {
    match err {
        FetchError::Interrupted { cause, .. } => fetch_failure(cause),
        FetchError::Blocked(_) => "blocked".to_owned(),
        FetchError::Http(status) => format!("HTTP status {status}"),
        FetchError::Network(_) => "network error".to_owned(),
        FetchError::Timeout => "timed out".to_owned(),
        FetchError::TooManyRedirects => "too many redirects".to_owned(),
        FetchError::TooLarge { .. } => "too large".to_owned(),
        FetchError::RateLimited { .. } => "rate limited".to_owned(),
        FetchError::UnsupportedType(_) => "unsupported content type".to_owned(),
        FetchError::AllowanceExhausted { .. } => "bandwidth allowance exhausted".to_owned(),
    }
}

/// Same host and port as the seed, or (when allowed) a subdomain of it on the same port.
fn in_scope(url: &Url, seed: &Url, subdomains: bool) -> bool {
    host_key(url) == host_key(seed)
        || (subdomains
            && url.port() == seed.port()
            && matches!((url.host_str(), seed.host_str()),
                (Some(h), Some(s)) if host_matches(h, s)))
}

/// Canonicalizes, drops uncrawlable URLs, strips queries on request and dedupes in order. A
/// duplicate only fills in the title or description the first copy lacks, so walk metadata wins.
fn merge(found: Vec<Found>, ignore_query: bool) -> Vec<Found> {
    let mut at: HashMap<String, usize> = HashMap::new();
    let mut out: Vec<Found> = Vec::new();
    for mut entry in found {
        let Ok(mut url) = canonicalize(entry.link.url.as_str()) else {
            continue;
        };
        if ignore_query {
            url.set_query(None);
        }
        if !is_crawlable(&url) {
            continue;
        }
        entry.link.url = url;
        match at.get(entry.link.url.as_str()) {
            Some(&i) => {
                let have = &mut out[i].link;
                have.title = have.title.take().or(entry.link.title);
                have.description = have.description.take().or(entry.link.description);
            }
            None => {
                at.insert(entry.link.url.as_str().to_owned(), out.len());
                out.push(entry);
            }
        }
    }
    out
}

/// Stable sort by `2 * (query terms in the title) + (query terms in the URL path tokens)`.
fn rank(links: &mut [Found], search: &str) {
    let terms: Vec<String> = search.split_whitespace().map(str::to_lowercase).collect();
    if terms.is_empty() {
        return;
    }
    let score = |link: &MapLink| -> usize {
        let title = link.title.as_deref().unwrap_or_default().to_lowercase();
        let path = link.url.path().to_lowercase();
        let tokens: Vec<&str> = path
            .split(['/', '-', '_', '.'])
            .filter(|t| !t.is_empty())
            .collect();
        terms
            .iter()
            .map(|t| 2 * usize::from(title.contains(t)) + usize::from(tokens.contains(&t.as_str())))
            .sum()
    };
    links.sort_by_cached_key(|f| std::cmp::Reverse(score(&f.link)));
}
