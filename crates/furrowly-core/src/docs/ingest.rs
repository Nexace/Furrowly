//! Version-aware docs indexing and search on the engine.
//!
//! `index_docs` resolves a version, downloads the package's documentation (rustdoc JSON from
//! docs.rs, a docs.rs crawl as the fallback, or an npm tarball) and stores it as ordinary
//! documents linked to a package row. Every direct request is checked against robots.txt first
//! and goes through the guarded fetcher; nothing is stored until the download has been verified
//! and parsed.

use std::io::BufReader;
use std::path::Path;

use semver::{Version, VersionReq};
use url::Url;

use super::crates_index::{latest_from_index, sparse_index_url};
use super::lockfile::detect_version;
use super::npm::{
    is_npm_doc_file, npm_documents, npm_version_url, parse_version_doc_with, verify_integrity,
};
use super::rustdoc::{RustdocDocs, rustdoc_documents, rustdoc_json_url};
use super::{DocDraft, DocsError, Ecosystem, PackageRef, PackageSpec, validate_package_name};
use crate::archive::{TarLimits, gzip_decoder, read_selected_tar_entries, zstd_decoder};
use crate::chunk::chunk;
use crate::crawler::{CrawlScope, RunMode};
use crate::engine::{Engine, EngineError, enforce_configured};
use crate::fetch::{BytesResponse, FetchError};
use crate::local::{PassageHit, search_package_passages_except};
use crate::store::{DocSource, NewDocument, PackageRow};

const MIB: usize = 1024 * 1024;
/// An npm version document, as sent.
const METADATA_MAX: usize = 5 * MIB;
/// A crate's sparse-index file, as sent: one line per release, so web-sys is 4.5 MB and growing.
const SPARSE_INDEX_MAX: usize = 16 * MIB;
/// A rustdoc JSON or an npm tarball, as sent.
const DOWNLOAD_MAX: usize = 32 * MIB;
/// Decoded rustdoc JSON.
const JSON_DECODED_MAX: u64 = 128 * MIB as u64;
/// Decoded tarball.
const TAR_DECODED_MAX: u64 = 64 * MIB as u64;
const TAR_LIMITS: TarLimits = TarLimits {
    max_entries: 20_000,
    max_file_bytes: 2 * MIB as u64,
    max_selected: 200,
    max_total_bytes: 64 * MIB as u64,
};
/// Documents written per store lock, so searches are not stalled by a big package.
const WRITE_BATCH: usize = 500;
const CRAWL_MAX_PAGES: u32 = 500;
const CRAWL_MAX_DEPTH: u8 = 4;
const CRAWL_SOURCE: &str = "docs.rs html crawl";
const NPM_SOURCE: &str = "npm registry tarball";

/// What `index_docs` did.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DocsIndexReport {
    pub package: PackageRef,
    /// Documents linked to the package once the storage budget was enforced.
    pub documents: u64,
    /// Where the documents came from (`docs.rs rustdoc-json v<format>`, `docs.rs html crawl`
    /// or `npm registry tarball`).
    pub source: String,
    /// The version was already in the index: nothing was downloaded.
    pub already_indexed: bool,
    /// The index is still over its storage budget after eviction.
    pub over_budget: bool,
}

/// Passages from one package version, with notes on how the version was chosen.
#[derive(Debug)]
pub struct DocsSearchResponse {
    /// The version searched; `None` when no indexed version matched.
    pub package: Option<PackageRow>,
    pub passages: Vec<PassageHit>,
    pub notices: Vec<String>,
}

/// How a package's documents are tied to its row.
enum Link {
    Ids(Vec<i64>),
    /// Documents under `prefix` except those under `exclude` (what the crawl itself skips).
    UrlPrefix {
        prefix: String,
        exclude: String,
    },
}

impl Engine {
    /// Downloads and indexes one version of a package's documentation. A missing or `latest`
    /// version resolves to the registry's newest stable release; any other version must be an
    /// exact `x.y.z`. A version that is already indexed is reported without any download.
    pub async fn index_docs(&self, spec: &PackageSpec) -> Result<DocsIndexReport, EngineError> {
        validate_package_name(spec.ecosystem, &spec.name)?;
        let spec = &spec.canonical();
        let wanted = match spec.version.as_deref() {
            None | Some("latest") => None,
            Some(v) => Some(Version::parse(v).map_err(|e| {
                DocsError::InvalidSpec(format!(
                    "version {v:?} is not an exact x.y.z or latest: {e}"
                ))
            })?),
        };
        match spec.ecosystem {
            Ecosystem::Crates => self.index_crate(&spec.name, wanted).await,
            Ecosystem::Npm => self.index_npm(&spec.name, wanted).await,
        }
    }

    /// Searches one indexed version of a package. Without a version the project's lockfile
    /// (when `project_dir` is given) and then the newest indexed version decide; a version that
    /// is not an exact `x.y.z` is a requirement and picks the highest indexed match. A version
    /// that is not indexed yields no passages and a notice listing the indexed ones.
    pub async fn search_docs(
        &self,
        spec: &PackageSpec,
        query: &str,
        project_dir: Option<&Path>,
        token_budget: usize,
        max_passages: usize,
    ) -> Result<DocsSearchResponse, EngineError> {
        validate_package_name(spec.ecosystem, &spec.name)?;
        let spec = &spec.canonical();
        let (eco, name) = (spec.ecosystem, spec.name.clone());
        let rows = self
            .with_store(move |s| s.packages_named(eco, &name))
            .await?;
        let mut notices = Vec::new();

        let (version, locked) = match (spec.version.as_deref(), project_dir) {
            (Some("latest"), _) => (None, false),
            (Some(v), _) => (Some(v.to_owned()), false),
            (None, Some(dir)) => {
                let locked = self.locked_version(spec, dir, &mut notices).await;
                (locked.clone(), locked.is_some())
            }
            (None, None) => (None, false),
        };
        let row = match &version {
            Some(v) => pick_version(&rows, v)?,
            None => rows.first(),
        };
        let Some(row) = row else {
            notices.push(not_indexed(spec, version.as_deref(), &rows));
            return Ok(DocsSearchResponse {
                package: None,
                passages: Vec::new(),
                notices,
            });
        };
        let chosen = &row.package.version;
        if locked {
            notices.push(format!(
                "Using {} {chosen} from {}.",
                spec.name,
                lockfile_name(spec.ecosystem)
            ));
        } else if version.is_none() {
            notices.push(format!("Using newest indexed version {chosen}."));
        }

        let (id, query) = (row.id, query.to_owned());
        // Passages of a blocked or excluded host are left out, as search leaves them out.
        let prefs = self.prefs().await?;
        let passages = self
            .with_store(move |s| {
                search_package_passages_except(s, id, &query, token_budget, max_passages, &|h| {
                    prefs.is_blocked(h)
                })
            })
            .await?;
        Ok(DocsSearchResponse {
            package: Some(row.clone()),
            passages,
            notices,
        })
    }

    /// The version the project's lockfile pins; a lockfile problem is a notice, not an error.
    async fn locked_version(
        &self,
        spec: &PackageSpec,
        dir: &Path,
        notices: &mut Vec<String>,
    ) -> Option<String> {
        let (dir, eco, name) = (dir.to_owned(), spec.ecosystem, spec.name.clone());
        match blocking(move || detect_version(&dir, eco, &name)).await {
            Ok(version) => version.map(|v| v.to_string()),
            Err(_) => {
                // The error names a local path, which notices must not carry.
                notices.push("The project's lockfile could not be read; ignoring it.".into());
                None
            }
        }
    }

    async fn index_crate(
        &self,
        name: &str,
        wanted: Option<Version>,
    ) -> Result<DocsIndexReport, EngineError> {
        let version = match wanted {
            Some(v) => v,
            None => self.latest_crate_version(name).await?,
        };
        let pkg = package_ref(Ecosystem::Crates, name, &version);
        if let Some(done) = self.indexed(&pkg).await? {
            return Ok(done);
        }
        let json_url = rustdoc_json_url(&self.docs_endpoints.docs_rs, name, &version);
        match self.rustdoc_json(&json_url, name, &version).await {
            Ok(docs) => {
                let source = format!("docs.rs rustdoc-json v{}", docs.format_version);
                self.store_package(pkg, source, json_url.as_str(), docs.drafts)
                    .await
            }
            // No JSON build, or one older than we read: crawl the HTML docs instead.
            Err(
                EngineError::Fetch(FetchError::Http(404)) | EngineError::Docs(DocsError::Parse(_)),
            ) => self.crawl_crate(pkg, &version).await,
            Err(e) => Err(e),
        }
    }

    async fn latest_crate_version(&self, name: &str) -> Result<Version, EngineError> {
        let url = sparse_index_url(&self.docs_endpoints.crates_index, name);
        let resp = match self.fetch_allowed(&url, SPARSE_INDEX_MAX).await {
            Err(EngineError::Fetch(FetchError::Http(404))) => {
                return Err(DocsError::VersionNotFound(format!(
                    "crates:{name} is not in the index"
                ))
                .into());
            }
            other => other?,
        };
        let body = String::from_utf8_lossy(&resp.body);
        latest_from_index(&body).ok_or_else(|| {
            DocsError::VersionNotFound(format!("crates:{name} has no stable release")).into()
        })
    }

    /// Fetches and parses a crate's rustdoc JSON, off the async threads.
    async fn rustdoc_json(
        &self,
        url: &Url,
        name: &str,
        version: &Version,
    ) -> Result<RustdocDocs, EngineError> {
        let resp = self.fetch_allowed(url, DOWNLOAD_MAX).await?;
        let (docs_rs, name, version) = (
            self.docs_endpoints.docs_rs.clone(),
            name.to_owned(),
            version.clone(),
        );
        blocking(move || {
            let json = zstd_decoder(&resp.body[..], JSON_DECODED_MAX)?;
            rustdoc_documents(BufReader::new(json), &docs_rs, &name, &version)
        })
        .await
    }

    /// Indexes a crate's docs.rs HTML pages with a scoped crawl (robots.txt, per-host delay and
    /// the daily allowance apply as for any crawl) and links what it stored.
    async fn crawl_crate(
        &self,
        pkg: PackageRef,
        version: &Version,
    ) -> Result<DocsIndexReport, EngineError> {
        let base = &self.docs_endpoints.docs_rs;
        let (name, version) = (pkg.name.as_str(), version.to_string());
        let crate_dir = name.replace('-', "_");
        let seed = url_below(base, &[name, &version, &crate_dir, ""]);
        let prefix = url_below(base, &[name, &version, ""]);
        let src = url_below(base, &[name, &version, "src", ""]).to_string();
        let scope = CrawlScope {
            seed: seed.clone(),
            prefix: prefix.to_string(),
            exclude: vec![src.clone()],
            max_pages: CRAWL_MAX_PAGES,
            max_depth: CRAWL_MAX_DEPTH,
        };
        let report = self.crawl(RunMode::Scoped(scope)).await?;
        if report.another_crawler_active {
            return Err(DocsError::NotAvailable("another crawl is running".into()).into());
        }
        if report.indexed == 0 && report.not_modified == 0 {
            let why = report
                .errors
                .first()
                .map_or(String::new(), |e| format!(": {e}"));
            return Err(DocsError::NotAvailable(format!(
                "the docs.rs crawl indexed no pages{why}"
            ))
            .into());
        }
        self.register(
            pkg,
            CRAWL_SOURCE.to_owned(),
            seed.as_str(),
            Link::UrlPrefix {
                prefix: prefix.to_string(),
                exclude: src,
            },
        )
        .await
    }

    async fn index_npm(
        &self,
        name: &str,
        wanted: Option<Version>,
    ) -> Result<DocsIndexReport, EngineError> {
        if let Some(version) = &wanted
            && let Some(done) = self
                .indexed(&package_ref(Ecosystem::Npm, name, version))
                .await?
        {
            return Ok(done);
        }
        let tag = wanted
            .as_ref()
            .map_or_else(|| "latest".to_owned(), Version::to_string);
        let meta_url = npm_version_url(&self.docs_endpoints.npm_registry, name, &tag)?;
        let resp = match self.fetch_allowed(&meta_url, METADATA_MAX).await {
            Err(EngineError::Fetch(FetchError::Http(404))) => {
                return Err(DocsError::VersionNotFound(format!("npm:{name}@{tag}")).into());
            }
            other => other?,
        };
        let meta = parse_version_doc_with(&resp.body, self.allow_private)?;
        if wanted.as_ref().is_some_and(|v| *v != meta.version) {
            return Err(DocsError::Parse(format!(
                "the registry answered {} for {tag}",
                meta.version
            ))
            .into());
        }
        let pkg = package_ref(Ecosystem::Npm, name, &meta.version);
        if wanted.is_none()
            && let Some(done) = self.indexed(&pkg).await?
        {
            return Ok(done);
        }

        let tarball = self.fetch_allowed(&meta.tarball, DOWNLOAD_MAX).await?;
        let (name, version, types, integrity) = (
            name.to_owned(),
            meta.version.clone(),
            meta.types,
            meta.integrity,
        );
        let drafts = blocking(move || {
            verify_integrity(&tarball.body, integrity.as_deref())?;
            let files = read_selected_tar_entries(
                gzip_decoder(&tarball.body[..], TAR_DECODED_MAX),
                &|path| is_npm_doc_file(path, types.as_deref()),
                &TAR_LIMITS,
            )?;
            Ok(npm_documents(files, &name, &version))
        })
        .await?;
        self.store_package(pkg, NPM_SOURCE.to_owned(), meta.tarball.as_str(), drafts)
            .await
    }

    /// The report for an already indexed package version, if there is one.
    async fn indexed(&self, pkg: &PackageRef) -> Result<Option<DocsIndexReport>, EngineError> {
        let key = pkg.clone();
        let row = self.with_store(move |s| s.package_row(&key)).await?;
        Ok(row.map(|row| DocsIndexReport {
            package: row.package,
            documents: row.documents,
            source: row.source,
            already_indexed: true,
            over_budget: false,
        }))
    }

    /// Writes verified, parsed drafts and registers the package.
    async fn store_package(
        &self,
        pkg: PackageRef,
        source: String,
        source_url: &str,
        drafts: Vec<DocDraft>,
    ) -> Result<DocsIndexReport, EngineError> {
        if drafts.is_empty() {
            return Err(DocsError::NotAvailable("the package has no documentation".into()).into());
        }
        // Dedup by URL within one ingest pass so duplicate entries do not trigger false changes.
        let mut seen_urls = std::collections::HashSet::with_capacity(drafts.len());
        let drafts: Vec<DocDraft> = drafts
            .into_iter()
            .filter(|d| seen_urls.insert(d.url.clone()))
            .collect();
        let fetched_at = self.clock.now();
        let mut ids = Vec::with_capacity(drafts.len());
        let mut rest = drafts.into_iter();
        loop {
            let batch: Vec<DocDraft> = rest.by_ref().take(WRITE_BATCH).collect();
            if batch.is_empty() {
                break;
            }
            ids.extend(
                self.with_store(move |store| {
                    let docs: Vec<NewDocument> = batch
                        .into_iter()
                        .map(|draft| new_document(draft, fetched_at))
                        .collect();
                    store.upsert_batch(&docs)
                })
                .await?,
            );
        }
        self.register(pkg, source, source_url, Link::Ids(ids)).await
    }

    /// Records the package, links its documents and enforces the storage budget.
    async fn register(
        &self,
        pkg: PackageRef,
        source: String,
        source_url: &str,
        link: Link,
    ) -> Result<DocsIndexReport, EngineError> {
        let budget = self.storage_budget();
        let (policy, now) = (self.evict_policy(), self.clock.now());
        let (key, recorded, source_url) = (pkg.clone(), source.clone(), source_url.to_owned());
        let (documents, over_budget) = self
            .with_store(move |store| {
                let id = store.upsert_package(&key, &recorded, &source_url)?;
                match &link {
                    Link::Ids(ids) => store.link_docs(id, ids)?,
                    Link::UrlPrefix { prefix, exclude } => {
                        store.link_docs_by_prefix(id, prefix, exclude)?;
                    }
                }
                let over_budget = enforce_configured(store, budget, policy, now)?.over_budget;
                let documents = store.package_row(&key)?.map_or(0, |row| row.documents);
                Ok((documents, over_budget))
            })
            .await?;
        // Never an empty success: nothing linked and nothing evicted means nothing was indexed.
        if documents == 0 && !over_budget {
            return Err(
                DocsError::NotAvailable("no documentation pages were indexed".into()).into(),
            );
        }
        Ok(DocsIndexReport {
            package: pkg,
            documents,
            source,
            already_indexed: false,
            over_budget,
        })
    }

    /// `fetch_bytes` after a robots.txt check of the URL and of where a redirect led.
    async fn fetch_allowed(
        &self,
        url: &Url,
        max_bytes: usize,
    ) -> Result<BytesResponse, EngineError> {
        let refused = || EngineError::Docs(DocsError::NotAvailable("robots.txt".into()));
        if self.prefs().await?.is_excluded_url(url) {
            return Err(EngineError::Refused(crate::engine::EXCLUDED_TEXT.into()));
        }
        if !self.robots.allowed(&self.fetcher, url).await {
            return Err(refused());
        }
        let resp = self.fetcher.fetch_bytes(url, max_bytes).await?;
        if resp.final_url != *url && !self.robots.allowed(&self.fetcher, &resp.final_url).await {
            return Err(refused());
        }
        Ok(resp)
    }
}

fn package_ref(ecosystem: Ecosystem, name: &str, version: &Version) -> PackageRef {
    PackageRef {
        ecosystem,
        name: name.to_owned(),
        version: version.to_string(),
    }
}

fn new_document(draft: DocDraft, fetched_at: i64) -> NewDocument {
    NewDocument {
        passages: chunk(&draft.markdown),
        text: draft.markdown.clone(),
        url: draft.url,
        title: draft.title,
        markdown: draft.markdown,
        fetched_at,
        source: DocSource::Explicit,
    }
}

/// `base` with `segments` appended (an empty last segment leaves a trailing slash).
fn url_below(base: &Url, segments: &[&str]) -> Url {
    let mut url = base.clone();
    if let Ok(mut path) = url.path_segments_mut() {
        path.pop_if_empty().extend(segments);
    }
    url
}

/// An exact `x.y.z` matches by string; anything else is a requirement and picks the highest
/// indexed match (`rows` is newest first).
fn pick_version<'a>(
    rows: &'a [PackageRow],
    wanted: &str,
) -> Result<Option<&'a PackageRow>, DocsError> {
    if Version::parse(wanted).is_ok() {
        return Ok(rows.iter().find(|r| r.package.version == wanted));
    }
    let req = VersionReq::parse(wanted).map_err(|e| {
        DocsError::InvalidSpec(format!(
            "version {wanted:?} is neither exact nor a requirement: {e}"
        ))
    })?;
    Ok(rows
        .iter()
        .find(|r| Version::parse(&r.package.version).is_ok_and(|v| req.matches(&v))))
}

fn not_indexed(spec: &PackageSpec, version: Option<&str>, rows: &[PackageRow]) -> String {
    let what = match version {
        Some(v) => format!("{}:{}@{v}", spec.ecosystem, spec.name),
        None => format!("{}:{}", spec.ecosystem, spec.name),
    };
    let have = if rows.is_empty() {
        "none".to_owned()
    } else {
        rows.iter()
            .map(|r| r.package.version.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    format!("{what} is not indexed. Indexed versions: {have}. Use index_docs to add it.")
}

fn lockfile_name(eco: Ecosystem) -> &'static str {
    match eco {
        Ecosystem::Crates => "Cargo.lock",
        Ecosystem::Npm => "package-lock.json",
    }
}

/// Runs blocking work (decompression, parsing, hashing, lockfile reads) off the async threads.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, DocsError> + Send + 'static,
) -> Result<T, EngineError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| EngineError::Join(e.to_string()))?
        .map_err(EngineError::from)
}
