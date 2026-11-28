# Phase 2 — Personal Web Index Implementation Plan

> **Assumes Phase 1 is merged; re-check interfaces against the code before executing.** Every "Consumes" line below names a Phase 1 interface from `docs/plans/phase-1.md`. If the merged code differs, fix this plan first, then dispatch.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Turn the Phase 1 agent-fed index into a personal web index: first-run imports from browsers, bookmark services, GitHub stars and feeds; a polite incremental crawler that refreshes from RSS and sitemaps first and stays inside bandwidth, storage, CPU, memory and power budgets; CJK-aware search; PDF text; page snapshots with change tracking; user ranking rules and topic preferences; offline search with age and coverage; and an optional background service on macOS, Linux and Windows.

**Architecture:** Everything stays in `furrowly-core` as small modules over the one SQLite database (schema v2/v3 migrations). A SQLite-backed frontier with per-host politeness and leases feeds a `Crawler` that fetches through the Phase 1 SSRF-guarded `Fetcher` (extended with conditional requests and PDF/XML bodies) and hands untrusted HTML and PDF bytes to an isolated worker process (`furrowly __worker`) for parsing. A governor throttles concurrency by CPU, memory and power state. Background crawling is a periodic one-shot run (`furrowly crawl --background`) scheduled by launchd, a systemd user timer or Task Scheduler, so nothing stays resident between runs.

**Tech Stack:** Phase 1 stack plus pdf-extract + lopdf (PDF), feed-rs (RSS/Atom/JSON Feed), quick-xml (sitemaps, OPML), flate2 (gzip sitemaps), zstd (snapshots), similar (diffs), plist (Safari), csv (Pocket/Raindrop exports), chrono, cpu-time and memory-stats (governor), starship-battery + objc2-foundation + libproc (macOS), libc (Unix), windows-sys (Windows). reqwest gains the `gzip` and `brotli` features.

**Spec:** Notion page "Self-Growing Local Web Search Engine — Project Specification": section 10 (Phase 2 checklist), section 6 (self-growing index), section 5 (resource controls), section 9 (privacy and security). Read them alongside this plan.

## Global Constraints

- Platforms: macOS, Windows and Linux; CI builds and tests all three. OS-specific code lives only in `power.rs`, `worker/limits.rs`, `crates/furrowly-cli/src/service.rs` and the Safari importer's discovery; each `#[cfg(target_os)]` branch has a non-panicking fallback for the other OSes.
- MSRV rises to `rust-version = "1.89"` (std `File::try_lock` for the crawl lock). No other toolchain change.
- Still no Electron, Docker, Python runtime, resident LLM, AI models or bundled browser. No resident daemon: background work is a periodic one-shot `furrowly crawl --background`, so idle CPU and RAM are zero between runs. Phase 4 adds `furrowly serve`, a per-user core started on demand by the desktop apps and the loopback search endpoint that exits after 10 minutes idle. Single-writer rule for crawling: whoever holds `<data_dir>/crawl.lock` crawls. `serve` holds it for its lifetime and runs the crawl tick itself every `background_interval_mins`, so a scheduled `crawl --background` that finds the lock held exits 0 at once (Task 31); if a one-shot run holds the lock when `serve` starts, `serve` skips ticks until `try_lock` succeeds.
- Resource targets (measure, do not assume): crawl/index RAM 100–200 MB including the worker process; idle CPU 0 % (no resident process); a background run with no due work exits in under 0.5 s. Phase 1 targets still hold.
- Storage: default 500 MB (`500_000_000`); presets 1 GB, 5 GB, 10 GB (decimal: `1_000_000_000`, `5_000_000_000`, `10_000_000_000`); minimum 50 MB. Documents, passages, FTS, snapshots, frontier and every other table live in the one database and all count.
- Crawl defaults: global concurrency 4, 1 request in flight per host; per-host delay 2,000 ms, or robots.txt `Crawl-delay` when larger (honored as given); frontier lease 600 s; frontier cap 100,000 URLs total and 5,000 per host; explicit domain indexing defaults to 500 pages and link depth 3; at most 500 links taken per page; `rel=nofollow` and meta robots `noindex`/`nofollow` are obeyed.
- Fetch caps: HTML/text 5 MiB (Phase 1); PDF 20 MiB (`20 * 1024 * 1024`) and 300 pages; feeds and sitemaps 10 MiB on the wire, gzip sitemaps at most 50 MiB decompressed and 50,000 URLs; at most 1,000 entries per feed. Connection pool: 1 idle connection per host, 30 s idle timeout. Requests advertise `gzip, br`.
- Refresh: pages start at 7 days; changed → interval ÷ 2 (min 1 day); unchanged or 304 → × 2 (max 90 days; pinned pages max 30 days). Feeds start at 6 h; new entries → ÷ 2 (min 1 h); none → × 2 (max 7 days). Sitemaps every 24 h. Conditional GET (`If-None-Match`, `If-Modified-Since`) whenever validators are known.
- Failures: per-URL back-off 1 h × 4^(n−1), max 30 days; `dead` after 5 consecutive failures; `gone` after 2 consecutive 404/410. Per-host back-off on 429/503: `Retry-After` (capped at 24 h), else 5 min × 2^(n−1), max 6 h.
- Bandwidth: pacing at 512 KiB/s (`524_288` bytes/s); background daily cap 250 MB (`250_000_000`) per UTC day. Foreground runs (import, index, `crawl` without `--background`) are paced and counted but not capped. A background fetch never starts with less than 64 KiB (`65_536`) of allowance left, and its byte cap is clipped to the allowance, so the daily cap is never exceeded.
- Governor: memory target 150 MB, CPU target 25 % of one core over 10 s; worker memory limit 512 MiB; worker timeouts 10 s (HTML) and 30 s (PDF); worker recycled after 1,000 jobs; worker runs at lower priority (nice +10 / `BELOW_NORMAL_PRIORITY_CLASS`).
- Power: background runs pause on battery (`pause_on_battery = true`), on thermal state Serious or Critical, and on memory pressure Warn or Critical; checked at start and every 30 s. Foreground commands are never paused.
- Snapshots: on by default; keep the last 5 versions per page and none older than 90 days; zstd level 3; evicted before any document.
- Eviction order: retention expiry → snapshots (oldest first) → `gone`/`dead` documents → unpinned documents by ascending value. Pinned documents are never evicted; when only pinned content remains over budget, report `over_budget = true` with `pinned_bytes`.
- Ranking: domain rule boost × 2.0, lower × 0.5, block removes the domain from results and from crawling; the longest matching rule wins. Topic weights are clamped to [0.0, 3.0] and the combined multiplier to [0.25, 4.0]. Freshness 1.0 up to 30 days, falling linearly to 0.8 at 365 days. At most 3 results per host in the top 10.
- Personalization (topic preferences, access counts) is local, shown by `furrowly prefs`, cleared by `furrowly prefs reset`, and disabled by `ranking.personalize = false`. Domain rules are explicit user commands, not personalization, and stay active.
- Privacy defaults: browser history import off (`imports.allow_history = false`; 90-day window when enabled; history-sourced pages evicted after 90 days unaccessed). Discovery from search results off. No background crawling beyond approved domains, subscribed feeds and imported URLs. URLs carrying credentials or secret-looking parameters are never fetched or stored. Intranet hosts (`localhost`, single-label names, `*.local`, `*.internal`, `*.lan`, `*.home.arpa`, `*.corp`) are skipped on import. `furrowly forget` and `furrowly export` provide deletion and export.
- Secrets: API tokens live in `<config_dir>/credentials.toml`, written with mode 0600 on Unix (loading refuses a file readable by group or others) and inside the per-user config directory on Windows. `FURROWLY_RAINDROP_TOKEN` and `FURROWLY_GITHUB_TOKEN` override the file. Tokens never reach the database, logs, error messages or argv. Chosen over the OS keychain because it works headless and identically on all three OSes without a Secret Service daemon.
- Pocket was shut down by Mozilla in 2025: only its export files (CSV and HTML) are read. No code may reference `getpocket.com` (checked in Task 33).
- Untrusted content: HTML, PDF, feeds, sitemaps, bookmark files and browser databases are untrusted input. HTML and PDF parsing runs in the worker process. Diffs and snapshot text handed to agents carry the Phase 1 untrusted-content header. Every network request, API importers included, goes through the Phase 1 guarded `Fetcher` client.
- CJK tokenization: Rust-side bigram segmentation of Han, Hiragana, Katakana and Hangul runs before `unicode61`, at index and query time. Chosen over lindera (its dictionaries add 20–50 MB against the 15 MB binary budget), ICU (system dependency) and a custom FTS5 tokenizer (unsafe FFI).
- PDF: `pdf-extract` (pure Rust on lopdf, no system libraries); its panics are contained because it only runs in the worker process.
- New dependencies are limited to those in Tech Stack; anything else needs coordinator approval.
- Phase 1 rules still apply: typed errors, no `unwrap`/`expect` outside tests, no panics on network input; after every task `cargo fmt --all`, `cargo clippy --all-targets -- -D warnings`, `cargo test --workspace`, then `graphify update .`. OpenCode tasks run as `opencode run -m "opencode-go/deepseek-v4.1-flash#max" "<task text>"`; the coordinator reviews, runs the checks and commits. Parallel tasks will collide on `lib.rs` `mod` lines and `Cargo.toml` dependency lines; the coordinator merges those by hand.
- Out of scope for Phase 2: word segmentation for Thai, Lao, Khmer and Burmese; JavaScript-rendered pages; Windows thermal state (no user-mode API, reported as Nominal); OS keychain storage; a Windows service; Arc on Windows; learned personalization beyond explicit topics and access counts; importing notes and highlights; any desktop UI.

## Review Focus

1. **Bookmarks or history entries that carry credentials** (`https://user:pass@host/`, `?access_token=`, signed S3/GCS URLs, OAuth callbacks with `code` and `state`) are never fetched, stored or exported, and are counted as skipped. Owned by Task 4 (`flags_credentials`) and Task 29 (`import_skips_credential_urls`).
2. **The browser is running while we import** (Firefox `places.sqlite` with an uncheckpointed WAL, Chrome `History` held open) → the import still reads current data from a temporary copy and never modifies the browser's files. Owned by Task 21 (`reads_while_source_locked`, `source_db_is_not_modified`) and Task 22 (`includes_uncheckpointed_wal_bookmarks`).
3. **A hostile or broken PDF or HTML page** (parser panic, infinite loop, memory blow-up) → the worker is killed or restarted, that URL is marked failed, and the crawl continues. Owned by Task 19 (`panic_in_worker_returns_crashed_and_next_job_succeeds`, `hang_times_out_and_is_killed`, `memory_limit_kills_worker`) and Task 28 (`malformed_pdf_marks_failed_and_continues`).
4. **A sitemap bomb or cross-host sitemap** (gzip bomb, 10 million URLs, a sitemap index pointing at another host) → decompression and URL counts are capped and other hosts' URLs are ignored. Owned by Task 7 (`gzip_bomb_is_capped`, `url_count_capped`) and Task 27 (`sitemap_index_adds_children_same_host_only`).
5. **A crawl killed or paused midway** (lid closed, battery, Ctrl-C, OOM kill) → the next run resumes the queue without duplicate documents or lost URLs, and background runs respect power state. Owned by Task 28 (`resume_after_kill_no_duplicates`, `pauses_on_battery_in_background`).

---

## File Structure

```text
crates/furrowly-core/src/
  config.rs            (modify) Phase 2 config sections, parse_size, validate, config_dir
  schema.rs            v1→v2→v3 migrations
  store.rs             (modify) pragmas, DocSource variants, upsert_tracked, DocRecord, pin, delete
  cjk.rs               segment_for_index, fts_term
  urlpolicy.rs         has_credentials, host_in_domain, is_intranet_host, is_crawlable
  extract.rs           (modify) page_signals → PageSignals
  pdf.rs               extract_pdf
  feeds.rs             parse_feed, parse_sitemap, parse_opml
  schedule.rs          refresh/back-off math, priorities, Clock
  fetch.rs             (modify) fetch_with, Validators, Body, FetchOutcome
  local.rs             (modify) CJK-aware fts_query, count_matches
  prefs.rs             domain rules, topics, apply_ranking
  snapshots.rs         record_snapshot, diff_since, changed_since
  budget.rs            Pacer, daily bandwidth ledger
  governor.rs          PowerState, should_pause, Linux parsers, Governor, ProcessSampler
  power.rs             SystemPower (per-OS samplers)
  worker/mod.rs        WorkerPool, Job, JobOutput, serve_stdio
  worker/proto.rs      frame encoding
  worker/limits.rs     per-OS child limits
  secrets.rs           credentials.toml
  frontier.rs          queue, leases, host politeness state, approved domains
  evict.rs             value-based eviction and retention
  robots.rs            (modify) RobotsPolicy
  poller.rs            feed and sitemap polling
  crawler.rs           Crawler
  engine.rs            (modify) imports, domains, crawl, pin, forget, export, inspect, ranking, offline
  imports/mod.rs       ImportItem, detect_format, copy_db_to_temp
  imports/netscape.rs, pocket.rs, raindrop.rs, github.rs, chromium.rs, firefox.rs, safari.rs, profiles.rs
  tests/fixtures/imports/*  tests/fixtures/feeds/*  tests/crawler.rs  tests/engine_phase2.rs  tests/acceptance.rs
  examples/crawl_bench.rs
crates/furrowly-cli/src/
  main.rs              (modify) Phase 2 commands, hidden __worker
  service.rs           launchd / systemd / schtasks
  mcp.rs               (modify) page_changes, index_inspect
crates/furrowly-cli/tests/worker.rs, cli_phase2.rs, mcp_phase2.rs
scripts/bench-phase2.sh
docs/benchmarks/phase-2.md
```

### Phase 1 contract changes

- `Store::open` sets `PRAGMA foreign_keys = ON` and `PRAGMA busy_timeout = 5000` and runs migrations to v3 (Tasks 2, 14).
- `DocSource` gains variants; `touch` also increments `access_count` (Task 2).
- `Store::enforce_budget(budget)` keeps its signature and LRU behavior for equal-value documents but delegates to value-based eviction; `EvictionReport` gains fields (Task 25).
- `Fetcher::fetch` keeps its contract; `fetch_with` is added; `FetchError` gains `RateLimited` (Task 11).
- `fts_query` emits CJK bigram phrases (Task 14).
- `SearchResponse` gains `offline` and `coverage`; `Engine::open_with` keeps its signature; `Engine::open_with_options` is added; indexing goes through the worker pool (Tasks 29, 30).

## Execution Order

| Wave | Tasks (run in parallel within a wave) |
| --- | --- |
| 1 | 1, 2, 3, 4, 5, 6, 7, 8 |
| 2 | 9, 10, 11, 12, 13, 14, 15, 16, 17 |
| 3 | 18, 19, 20, 21, 22, 23, 24, 25 |
| 4 | 26, 27, 30 |
| 5 | 28 |
| 6 | 29 |
| 7 | 31, 32 |
| 8 | 33 |

## Workers

| Task | Worker | Reviewer |
| --- | --- | --- |
| 1 Config v2 | OpenCode `#max` | Haiku |
| 2 Schema v2 + tracked upsert | Sonnet | Opus |
| 3 CJK segmentation | OpenCode `#max` | Sonnet |
| 4 URL policy | OpenCode `#max` | Sonnet |
| 5 Page signals | OpenCode `#max` | Haiku |
| 6 PDF extraction | OpenCode `#max` | Sonnet |
| 7 Feed, sitemap, OPML parsers | OpenCode `#max` | Sonnet |
| 8 Schedule math + clock | OpenCode `#max` | Haiku |
| 9 Import file parsers | OpenCode `#max` | Haiku |
| 10 Browser profile discovery | OpenCode `#max` | Haiku |
| 11 Fetcher v2 | Sonnet | Opus |
| 12 Governor + pause logic | OpenCode `#max` | Haiku |
| 13 Service unit generation | OpenCode `#max` | Sonnet |
| 14 CJK search wiring | Sonnet | Sonnet |
| 15 Ranking prefs | OpenCode `#max` | Sonnet |
| 16 Snapshots | OpenCode `#max` | Sonnet |
| 17 Bandwidth budget | OpenCode `#max` | Haiku |
| 18 OS power and pressure samplers | Opus | Opus |
| 19 Worker isolation | Opus | Opus |
| 20 Secrets file | Sonnet | Opus |
| 21 Chromium-family importer | OpenCode `#max` | Haiku |
| 22 Firefox importer | OpenCode `#max` | Haiku |
| 23 Safari importer | OpenCode `#max` | Haiku |
| 24 Frontier + host state | Sonnet | Sonnet |
| 25 Value-based eviction | Sonnet | Opus |
| 26 Raindrop and GitHub API importers | OpenCode `#max` | Sonnet |
| 27 Robots policy + feed/sitemap poller | Sonnet | Sonnet |
| 28 Crawler | Opus | Opus |
| 29 Engine operations | Sonnet | Opus |
| 30 Engine search: ranking, offline, coverage | Sonnet | Sonnet |
| 31 CLI | OpenCode `#max` | Haiku |
| 32 MCP additions | Sonnet | Opus |
| 33 Acceptance + benchmarks | Sonnet (tests), OpenCode `#max` (script), coordinator runs | Sonnet |

---

### Task 1: Config v2

**Files:**
- Modify: `crates/furrowly-core/src/config.rs` (inline tests), root `Cargo.toml` (`rust-version = "1.89"`)

**Interfaces:**
- Consumes: Phase 1 `Config`, `ConfigError`.
- Produces (all `#[serde(default)]`, `Default` = values in comments):
  - `Config` gains `pub crawl: CrawlConfig, pub resources: ResourceConfig, pub imports: ImportConfig, pub snapshots: SnapshotConfig, pub retention: RetentionConfig, pub ranking: RankingConfig`; `storage_budget_bytes` accepts an integer or a size string.
  - `pub struct CrawlConfig { pub concurrency: usize /*4*/, pub per_host_delay_ms: u64 /*2000*/, pub max_frontier: u64 /*100_000*/, pub max_frontier_per_host: u64 /*5_000*/, pub domain_max_pages: u32 /*500*/, pub domain_max_depth: u8 /*3*/, pub discover_from_search: bool /*false*/, pub background_interval_mins: u32 /*30*/, pub background_max_runtime_mins: u32 /*20*/ }`
  - `pub struct ResourceConfig { pub memory_target_mb: u32 /*150*/, pub cpu_target_percent: u8 /*25*/, pub bandwidth_bytes_per_sec: u64 /*524_288*/, pub daily_bandwidth_bytes: u64 /*250_000_000*/, pub pause_on_battery: bool /*true*/, pub isolate_workers: bool /*true*/, pub worker_memory_mb: u32 /*512*/ }`
  - `pub struct ImportConfig { pub allow_history: bool /*false*/, pub history_days: u32 /*90*/ }`
  - `pub struct SnapshotConfig { pub enabled: bool /*true*/, pub keep_per_doc: u32 /*5*/, pub max_age_days: u32 /*90*/ }`
  - `pub struct RetentionConfig { pub evict_unaccessed_days: u32 /*0 = off*/, pub history_unaccessed_days: u32 /*90*/ }`
  - `pub struct RankingConfig { pub personalize: bool /*true*/ }`
  - `pub fn parse_size(s: &str) -> Result<u64, ConfigError>` (decimal `KB`/`MB`/`GB`, case-insensitive, optional space; plain integers are bytes)
  - `pub fn Config::validate(&self) -> Result<(), ConfigError>` (budget ≥ `50_000_000`, concurrency 1..=16, cpu 1..=100)
  - `pub fn config_dir() -> PathBuf` (`FURROWLY_CONFIG_DIR`, else `ProjectDirs::config_dir()`); `Config::load(None)` reads `config_dir().join("furrowly.toml")`

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn phase2_defaults_match_spec() {
    let c = Config::default();
    assert_eq!(c.crawl.concurrency, 4); assert_eq!(c.crawl.per_host_delay_ms, 2000);
    assert_eq!(c.resources.daily_bandwidth_bytes, 250_000_000);
    assert!(!c.imports.allow_history); assert!(!c.crawl.discover_from_search);
    assert_eq!(c.snapshots.keep_per_doc, 5); assert!(c.ranking.personalize);
}
#[test] fn size_presets() {
    assert_eq!(parse_size("500MB").unwrap(), 500_000_000); assert_eq!(parse_size("1GB").unwrap(), 1_000_000_000);
    assert_eq!(parse_size("10 gb").unwrap(), 10_000_000_000); assert!(parse_size("ten").is_err());
}
#[test] fn toml_budget_string_and_sections() { /* storage_budget_bytes = "5GB", [crawl] concurrency = 2 → 5_000_000_000, 2; other crawl fields default */ }
#[test] fn validate_rejects_tiny_budget_and_bad_concurrency() { /* 10_000_000 → Err; concurrency 0 → Err; 17 → Err */ }
#[test] fn config_dir_env_override() { /* FURROWLY_CONFIG_DIR=/tmp/c → config_dir() == /tmp/c */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core config`. Expected: FAIL.
- [ ] **Step 3:** Implement; `storage_budget_bytes` uses a `deserialize_with` that accepts `u64` or a string via `parse_size`. `Config::load` calls `validate`.
- [ ] **Step 4:** Run the tests. Expected: PASS (Phase 1 config tests too).
- [ ] **Step 5:** Commit `feat(core): Phase 2 configuration`.

### Task 2: Schema v2 and tracked upsert

**Files:**
- Create: `crates/furrowly-core/src/schema.rs`
- Modify: `crates/furrowly-core/src/store.rs` (inline tests), `crates/furrowly-core/src/engine.rs` (only if a `DocSource` match needs new arms)

**Interfaces:**
- Consumes: Phase 1 `Store`, `NewDocument`, `DocSource`, `content_hash`.
- Produces:
  - `pub(crate) fn migrate(conn: &mut Connection) -> Result<(), StoreError>` (runs each step whose version is above `user_version`, each in one transaction)
  - `DocSource` adds `Bookmark, History, Starred, Feed, Sitemap, Link, SearchResult`; stored strings `agent_fetch, explicit, bookmark, history, starred, feed, sitemap, link, search_result`; `pub fn as_str(&self) -> &'static str`, `impl FromStr`
  - `pub enum ContentKind { Html, Pdf, Text }` (stored `html`, `pdf`, `text`); `pub enum CrawlStatus { Ok, Gone, Dead }` (stored `ok`, `gone`, `dead`)
  - `pub struct FetchMeta { pub etag: Option<String>, pub last_modified: Option<String>, pub content_kind: ContentKind, pub refresh_interval_secs: i64, pub next_refresh_at: i64 }`
  - `pub fn upsert_tracked(&mut self, doc: &NewDocument, meta: &FetchMeta) -> Result<UpsertOutcome, StoreError>`; `pub struct UpsertOutcome { pub doc_id: i64, pub change: Change }`; `pub enum Change { New, Unchanged, Changed { prev_hash: String, prev_markdown: String, prev_fetched_at: i64 } }`. Phase 1 `upsert` becomes a wrapper using `next_refresh_at = fetched_at + 604_800`.
  - `pub fn record_not_modified(&mut self, doc_id: i64, fetched_at: i64, refresh_interval_secs: i64, next_refresh_at: i64) -> Result<(), StoreError>`
  - `pub fn record_failure(&mut self, doc_id: i64, status: CrawlStatus, fail_count: u32, next_refresh_at: i64) -> Result<(), StoreError>`
  - `pub struct DocRecord { pub id: i64, pub url: Url, pub title: String, pub source: DocSource, pub fetched_at: i64, pub last_accessed: i64, pub access_count: i64, pub pinned: bool, pub etag: Option<String>, pub last_modified: Option<String>, pub content_kind: ContentKind, pub crawl_status: CrawlStatus, pub fail_count: u32, pub refresh_interval_secs: i64, pub next_refresh_at: i64, pub changed_at: Option<i64>, pub content_hash: String, pub bytes: u64 }`
  - `pub fn doc_by_url(&self, url: &Url) -> Result<Option<DocRecord>, StoreError>`; `pub fn doc_id_by_hash(&self, hash: &str) -> Result<Option<(i64, Url)>, StoreError>`; `pub fn markdown(&self, doc_id: i64) -> Result<String, StoreError>`
  - `pub fn set_pinned(&mut self, url: &Url, pinned: bool) -> Result<bool, StoreError>` (false when the URL is not indexed); `pub fn pinned_docs(&self, limit: usize) -> Result<Vec<DocRecord>, StoreError>` (pinned documents, `last_accessed` desc)
  - `pub fn delete_doc(&mut self, doc_id: i64) -> Result<(), StoreError>` (passages, FTS rows, snapshots, frontier row)
  - `pub(crate) fn conn_mut(&mut self) -> &mut Connection`

Migration v1 → v2:

```sql
ALTER TABLE documents ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
ALTER TABLE documents ADD COLUMN access_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE documents ADD COLUMN etag TEXT;
ALTER TABLE documents ADD COLUMN last_modified TEXT;
ALTER TABLE documents ADD COLUMN content_kind TEXT NOT NULL DEFAULT 'html';
ALTER TABLE documents ADD COLUMN crawl_status TEXT NOT NULL DEFAULT 'ok';
ALTER TABLE documents ADD COLUMN fail_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE documents ADD COLUMN refresh_interval_secs INTEGER NOT NULL DEFAULT 604800;
ALTER TABLE documents ADD COLUMN next_refresh_at INTEGER NOT NULL DEFAULT 0;
ALTER TABLE documents ADD COLUMN changed_at INTEGER;
UPDATE documents SET next_refresh_at = fetched_at + 604800;
CREATE INDEX documents_refresh ON documents(next_refresh_at);
CREATE INDEX documents_hash ON documents(content_hash);
CREATE INDEX IF NOT EXISTS passages_doc ON passages(doc_id);
CREATE TABLE frontier (url TEXT PRIMARY KEY, host TEXT NOT NULL, priority INTEGER NOT NULL,
  source TEXT NOT NULL, depth INTEGER NOT NULL DEFAULT 0, not_before INTEGER NOT NULL,
  leased_until INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0,
  added_at INTEGER NOT NULL, title_hint TEXT);
CREATE INDEX frontier_due ON frontier(not_before, priority DESC);
CREATE INDEX frontier_host ON frontier(host);
CREATE TABLE hosts (host TEXT PRIMARY KEY, next_allowed_ms INTEGER NOT NULL DEFAULT 0,
  delay_ms INTEGER NOT NULL DEFAULT 2000, backoff_until INTEGER NOT NULL DEFAULT 0,
  consecutive_failures INTEGER NOT NULL DEFAULT 0);
CREATE TABLE domains (domain TEXT PRIMARY KEY, max_pages INTEGER NOT NULL,
  max_depth INTEGER NOT NULL, added_at INTEGER NOT NULL);
CREATE TABLE feeds (url TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('rss','sitemap')),
  etag TEXT, last_modified TEXT, interval_secs INTEGER NOT NULL, next_poll_at INTEGER NOT NULL,
  fail_count INTEGER NOT NULL DEFAULT 0, last_ok_at INTEGER);
CREATE TABLE snapshots (id INTEGER PRIMARY KEY,
  doc_id INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
  fetched_at INTEGER NOT NULL, content_hash TEXT NOT NULL, markdown_zstd BLOB NOT NULL);
CREATE INDEX snapshots_doc ON snapshots(doc_id, fetched_at);
CREATE TABLE domain_rules (domain TEXT PRIMARY KEY,
  action TEXT NOT NULL CHECK (action IN ('boost','lower','block')));
CREATE TABLE topics (name TEXT PRIMARY KEY, terms TEXT NOT NULL, weight REAL NOT NULL);
CREATE TABLE bandwidth (day TEXT PRIMARY KEY, bytes INTEGER NOT NULL);
PRAGMA user_version = 2;
```

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn migrates_v1_db_and_keeps_data() { /* build a v1 DB with the Phase 1 schema + 1 doc → Store::open → user_version ≥ 2, doc_by_url some, next_refresh_at == fetched_at + 604800 */ }
#[test] fn migration_is_idempotent() { /* open twice → no error */ }
#[test] fn tracked_upsert_reports_new_unchanged_changed() { /* 1st New; same text Unchanged; new text Changed { prev_markdown == old markdown }; changed_at == new fetched_at */ }
#[test] fn stores_fetch_meta() { /* etag "abc", ContentKind::Pdf → doc_by_url reflects both */ }
#[test] fn delete_doc_cascades() { /* passages, snapshots and FTS hits gone; search_docs returns nothing */ }
#[test] fn pin_unknown_url_returns_false() {}
#[test] fn pinned_docs_lists_only_pinned() {}
#[test] fn touch_increments_access_count() {}
#[test] fn doc_source_roundtrip() { /* every variant → as_str → from_str */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core store`. Expected: FAIL.
- [ ] **Step 3:** Implement. Phase 1's initial schema stays as migration step 1, so fresh and old databases take the same path.
- [ ] **Step 4:** Run the tests. Expected: PASS, Phase 1 store tests included.
- [ ] **Step 5:** Commit `feat(core): schema v2 with crawl, snapshot and preference tables`.

### Task 3: CJK segmentation

**Files:**
- Create: `crates/furrowly-core/src/cjk.rs` (inline tests)

**Interfaces:**
- Produces:
  - `pub fn is_cjk(c: char) -> bool` (Han incl. Extension A and compatibility ideographs, Hiragana, Katakana incl. half-width and U+30FC, Hangul syllables and Jamo; CJK punctuation is not CJK)
  - `pub fn segment_for_index(text: &str) -> String` — each maximal CJK run of length ≥ 2 becomes its overlapping bigrams, space-separated; a run of length 1 stays as is; runs are space-separated from neighbors; non-CJK text is unchanged.
  - `pub fn fts_term(term: &str) -> String` — one user term as an FTS5 expression: a quoted phrase of `segment_for_index(term)` with inner `"` doubled; a lone CJK character becomes the prefix query `"東"*`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn japanese_bigrams() { assert_eq!(segment_for_index("東京タワーに行く"), "東京 京タ タワ ワー ーに に行 行く"); }
#[test] fn mixed_script() { assert_eq!(segment_for_index("Rust 1.0と東京"), "Rust 1.0 と東 東京"); }
#[test] fn korean() { assert_eq!(segment_for_index("한국어 서울"), "한국 국어 서울"); }
#[test] fn single_char_run_kept() { assert_eq!(segment_for_index("a東b"), "a 東 b"); }
#[test] fn latin_unchanged() { assert_eq!(segment_for_index("Tokio runtime, café"), "Tokio runtime, café"); }
#[test] fn fts_terms() {
    assert_eq!(fts_term("東京タワー"), "\"東京 京タ タワ ワー\"");
    assert_eq!(fts_term("東"), "\"東\"*");
    assert_eq!(fts_term("tokio"), "\"tokio\"");
    assert_eq!(fts_term("say\"hi"), "\"say\"\"hi\"");
}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core cjk`. Expected: FAIL.
- [ ] **Step 3:** Implement with `char` range checks; no new dependency.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): CJK bigram segmentation`.

### Task 4: URL policy

**Files:**
- Create: `crates/furrowly-core/src/urlpolicy.rs` (inline tests)

**Interfaces:**
- Produces:
  - `pub fn has_credentials(url: &Url) -> bool` — userinfo present, or a query key (case-insensitive) in `token, access_token, id_token, refresh_token, auth, authorization, api_key, apikey, key, secret, password, passwd, pwd, session, sessionid, sid, sig, signature, x-amz-signature, x-amz-credential, x-goog-signature, x-goog-credential`, or `code` together with `state`.
  - `pub fn host_in_domain(host: &str, domain: &str) -> bool` — equal or a subdomain; case-insensitive; trailing dots ignored.
  - `pub fn is_intranet_host(host: &str) -> bool` — `localhost`, single-label names, `.local`, `.internal`, `.lan`, `.home.arpa`, `.corp`.
  - `pub fn is_crawlable(url: &Url) -> bool` — http(s), not `has_credentials`, not `is_intranet_host`, and path extension not in `SKIP_EXTENSIONS` (images, audio, video, archives, executables, fonts, `css`, `js`, `json`, `wasm`); `.pdf` is allowed.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn flags_credentials() {
    for u in ["https://u:p@a.com/", "https://a.com/?access_token=x", "https://b.s3.amazonaws.com/f?X-Amz-Signature=1",
              "https://a.com/cb?code=1&state=2", "https://a.com/?API_KEY=z"] { assert!(has_credentials(&Url::parse(u).unwrap()), "{u}"); }
    for u in ["https://a.com/?code=rust", "https://a.com/?q=token"] { assert!(!has_credentials(&Url::parse(u).unwrap()), "{u}"); }
}
#[test] fn domain_matching() { assert!(host_in_domain("docs.rs", "docs.rs")); assert!(host_in_domain("A.Docs.RS.", "docs.rs")); assert!(!host_in_domain("notdocs.rs", "docs.rs")); }
#[test] fn intranet_hosts() { for h in ["localhost","printer","nas.local","git.corp","x.home.arpa"] { assert!(is_intranet_host(h)); } assert!(!is_intranet_host("example.com")); }
#[test] fn crawlable() { /* .pdf true; .png .zip .exe false; ftp: false; credential URL false */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core urlpolicy`. Expected: FAIL.
- [ ] **Step 3:** Implement with the `url` crate's `query_pairs` and `username`/`password`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): URL crawl and privacy policy`.

### Task 5: Page signals

**Files:**
- Modify: `crates/furrowly-core/src/extract.rs`
- Test: `crates/furrowly-core/tests/extract.rs` (add), fixtures `tests/fixtures/extract/signals.html`, `noindex.html`

**Interfaces:**
- Consumes: `canonicalize` (Phase 1 Task 3).
- Produces: `pub fn page_signals(html: &str, base: &Url) -> PageSignals`; `pub struct PageSignals { pub links: Vec<Url>, pub noindex: bool, pub nofollow: bool, pub canonical: Option<Url>, pub feeds: Vec<Url> }` (`Serialize`, `Deserialize`); `pub const MAX_LINKS_PER_PAGE: usize = 500`. Also derive `Serialize, Deserialize` on Phase 1 `Extracted`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn links_resolved_canonical_deduped() { /* relative and absolute <a href>, one with utm_source, one duplicate → canonical, unique, document order */ }
#[test] fn skips_nofollow_and_non_http_links() { /* rel="nofollow", mailto:, javascript: excluded */ }
#[test] fn meta_robots_noindex_nofollow() { /* <meta name="robots" content="noindex, nofollow"> → both true, links empty */ }
#[test] fn canonical_and_feed_autodiscovery() { /* <link rel=canonical>, <link rel=alternate type=application/rss+xml> and atom+xml → found */ }
#[test] fn caps_links() { /* 600 links → 500 */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core --test extract`. Expected: FAIL.
- [ ] **Step 3:** Implement with `scraper` selectors, parsing the document once.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): links, robots meta, canonical and feed discovery`.

### Task 6: PDF extraction

**Files:**
- Create: `crates/furrowly-core/src/pdf.rs` (inline tests; fixture PDFs are built in the tests with `lopdf`)

**Interfaces:**
- Consumes: `Extracted` (Phase 1 Task 5).
- Produces: `pub fn extract_pdf(bytes: &[u8], url: &Url) -> Result<Extracted, PdfError>`; `pub enum PdfError { Encrypted, Malformed(String), NoText, TooManyPages(u32) }`; `pub const MAX_PDF_PAGES: u32 = 300`; `pub const MAX_PDF_TEXT_BYTES: usize = 2 * 1024 * 1024`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn extracts_text_and_info_title() { /* 2-page PDF, Info /Title "Spec" → title "Spec", text contains both pages' words */ }
#[test] fn title_falls_back_to_first_line_then_filename() { /* no Info title → first non-empty line (≤ 200 chars); no text lines → "report.pdf" from URL */ }
#[test] fn encrypted_is_rejected() { /* trailer with /Encrypt → Err(Encrypted) */ }
#[test] fn garbage_is_malformed_not_panic() { assert!(matches!(extract_pdf(b"%PDF-1.7 garbage", &u()), Err(PdfError::Malformed(_)))); }
#[test] fn too_many_pages() { /* 301 pages → Err(TooManyPages(301)) */ }
#[test] fn image_only_is_no_text() {}
#[test] fn text_is_capped() { /* huge text → text.len() ≤ MAX_PDF_TEXT_BYTES, cut at a char boundary */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core pdf`. Expected: FAIL.
- [ ] **Step 3:** Implement: `lopdf::Document::load_mem` for the encryption check, page count and Info title; `pdf_extract::extract_text_from_mem` for text; `markdown` = text with pages separated by blank lines.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): PDF text extraction`.

### Task 7: Feed, sitemap and OPML parsers

**Files:**
- Create: `crates/furrowly-core/src/feeds.rs` (inline tests), `crates/furrowly-core/tests/fixtures/feeds/{rss2.xml,atom.xml,feed.json,sitemap.xml,sitemap-index.xml,subs.opml}`

**Interfaces:**
- Produces:
  - `pub struct FeedEntry { pub url: Url, pub title: String, pub published: Option<i64>, pub updated: Option<i64> }`; `pub fn parse_feed(bytes: &[u8], base: &Url) -> Result<Vec<FeedEntry>, FeedError>` (`feed-rs`; relative links resolved against `base`; entries without an http(s) link skipped; at most `MAX_FEED_ENTRIES = 1_000`)
  - `pub enum Sitemap { UrlSet(Vec<SitemapUrl>), Index(Vec<Url>) }`; `pub struct SitemapUrl { pub url: Url, pub lastmod: Option<i64> }`; `pub fn parse_sitemap(bytes: &[u8]) -> Result<Sitemap, FeedError>` (`quick-xml` streaming; gzip magic `1f 8b` → `flate2` capped at `MAX_SITEMAP_DECOMPRESSED = 50 * 1024 * 1024`; at most `MAX_SITEMAP_URLS = 50_000`; `lastmod` as RFC 3339 or `YYYY-MM-DD`)
  - `pub fn parse_opml(bytes: &[u8]) -> Result<Vec<Url>, FeedError>` (every nested `outline[xmlUrl]`)
  - `pub enum FeedError { Parse(String), TooLarge }`

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn parses_rss_atom_and_json_feed() { /* each fixture → ≥ 2 entries with absolute URLs and titles */ }
#[test] fn relative_entry_links_resolved() {}
#[test] fn sitemap_urlset_with_lastmod() { /* "2025-03-01" → Some(1740787200) */ }
#[test] fn sitemap_index() { /* → Sitemap::Index of 2 URLs */ }
#[test] fn gzip_sitemap() { /* gzip of sitemap.xml → same result */ }
#[test] fn gzip_bomb_is_capped() { /* 60 MiB of zeros gzipped → Err(TooLarge), returns promptly */ }
#[test] fn url_count_capped() { /* 60,000 <url> entries → 50,000 */ }
#[test] fn opml_nested_outlines() { /* 3 feeds in 2 folders → 3 URLs */ }
#[test] fn garbage_is_parse_error() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core feeds`. Expected: FAIL.
- [ ] **Step 3:** Implement; never build a DOM for sitemaps.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): feed, sitemap and OPML parsers`.

### Task 8: Schedule math and clock

**Files:**
- Create: `crates/furrowly-core/src/schedule.rs` (inline tests)

**Interfaces:**
- Produces:
  - `pub const DAY: i64 = 86_400; pub const INITIAL_PAGE_INTERVAL: i64 = 7 * DAY; pub const INITIAL_FEED_INTERVAL: i64 = 6 * 3600; pub const SITEMAP_INTERVAL: i64 = DAY; pub const DEAD_AFTER_FAILURES: u32 = 5; pub const GONE_AFTER_404: u32 = 2; pub const LEASE_SECS: i64 = 600;`
  - `pub enum RefreshOutcome { Changed, Unchanged }`; `pub fn next_page_interval(prev_secs: i64, outcome: RefreshOutcome, pinned: bool) -> i64`
  - `pub fn next_feed_interval(prev_secs: i64, new_entries: usize) -> i64`
  - `pub fn url_failure_backoff(consecutive: u32) -> i64`; `pub fn host_backoff(consecutive: u32, retry_after: Option<Duration>) -> Duration`; `pub fn host_delay(config_ms: u64, robots_delay: Option<Duration>) -> Duration`
  - `pub mod priority { pub const EXPLICIT: i32 = 100; pub const IMPORT: i32 = 80; pub const FEED: i32 = 60; pub const SITEMAP: i32 = 50; pub const REFRESH: i32 = 40; pub const LINK: i32 = 20; pub const SEARCH: i32 = 10; }`
  - `pub trait Clock: Send + Sync { fn now_ms(&self) -> i64; fn now(&self) -> i64 { self.now_ms() / 1000 } }`; `pub struct SystemClock;` `pub struct ManualClock` with `new(now_secs: i64)`, `set(&self, secs)`, `advance(&self, secs)` (atomic, `&self`)

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn page_intervals() {
    assert_eq!(next_page_interval(7*DAY, RefreshOutcome::Changed, false), (7*DAY)/2);
    assert_eq!(next_page_interval(DAY, RefreshOutcome::Changed, false), DAY);
    assert_eq!(next_page_interval(60*DAY, RefreshOutcome::Unchanged, false), 90*DAY);
    assert_eq!(next_page_interval(20*DAY, RefreshOutcome::Unchanged, true), 30*DAY);
}
#[test] fn feed_intervals() { assert_eq!(next_feed_interval(6*3600, 3), 3*3600); assert_eq!(next_feed_interval(3600, 1), 3600); assert_eq!(next_feed_interval(5*DAY, 0), 7*DAY); }
#[test] fn url_backoff() { assert_eq!(url_failure_backoff(1), 3600); assert_eq!(url_failure_backoff(2), 14_400); assert_eq!(url_failure_backoff(9), 30*DAY); }
#[test] fn host_backoff_values() {
    assert_eq!(host_backoff(1, None), Duration::from_secs(300)); assert_eq!(host_backoff(3, None), Duration::from_secs(1200));
    assert_eq!(host_backoff(20, None), Duration::from_secs(6*3600));
    assert_eq!(host_backoff(1, Some(Duration::from_secs(90))), Duration::from_secs(90));
    assert_eq!(host_backoff(1, Some(Duration::from_secs(999_999))), Duration::from_secs(86_400));
}
#[test] fn host_delay_takes_larger() { assert_eq!(host_delay(2000, Some(Duration::from_secs(5))), Duration::from_secs(5)); assert_eq!(host_delay(2000, None), Duration::from_millis(2000)); }
#[test] fn manual_clock_advances() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core schedule`. Expected: FAIL.
- [ ] **Step 3:** Implement (saturating arithmetic; no overflow for large `consecutive`).
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): refresh and back-off schedule`.

### Task 9: Import types and file parsers

**Files:**
- Create: `crates/furrowly-core/src/imports/mod.rs`, `imports/netscape.rs`, `imports/pocket.rs`, `imports/raindrop.rs` (inline tests), fixtures `tests/fixtures/imports/{bookmarks.html,pocket_ril_export.html,pocket.csv,raindrop.csv,subs.opml}`

**Interfaces:**
- Produces:
  - `pub struct ImportItem { pub url: String, pub title: Option<String>, pub tags: Vec<String>, pub added_at: Option<i64>, pub kind: ImportKind }` (URLs stay strings; Task 29 canonicalizes and filters so skips are counted)
  - `pub enum ImportKind { Bookmark, History { visits: u32 }, Starred, Feed }`
  - `pub enum ImportError { Io(String), Parse(String), Locked(String), PermissionDenied(String), Http(u16), NotConfigured(String) }`
  - `pub fn parse_netscape_html(html: &str) -> Vec<ImportItem>` — every `a[href]`; date from `add_date` or `time_added`; tags from `tags` (comma-separated); covers browser exports, Pocket `ril_export.html` and Raindrop HTML
  - `pub fn parse_pocket_csv(bytes: &[u8]) -> Result<Vec<ImportItem>, ImportError>` — columns by header name (`title,url,time_added,tags,status`), tags `|`-separated, `status` added as a tag
  - `pub fn parse_raindrop_csv(bytes: &[u8]) -> Result<Vec<ImportItem>, ImportError>` — columns by header name; only `url` required; `tags` comma-separated; `created` ISO 8601; `folder` added as a tag
  - `pub enum FileFormat { NetscapeHtml, PocketCsv, RaindropCsv, Opml, ChromiumJson }`; `pub fn detect_format(path: &Path, bytes: &[u8]) -> Option<FileFormat>`
  - `pub fn copy_db_to_temp(src: &Path) -> Result<(tempfile::TempDir, PathBuf), ImportError>` — copies the file plus `-wal` and `-shm` siblings when present; `PermissionDenied` and `Locked` mapped from the I/O error kind (`tempfile` moves to normal dependencies)

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn netscape_nested_folders() { /* fixture: 4 links in 2 folders → 4 items, add_date parsed */ }
#[test] fn pocket_html_and_csv() { /* ril_export.html (time_added attr) and pocket.csv (tags "a|b") → same 3 URLs; tags ["a","b","unread"] */ }
#[test] fn raindrop_csv_by_header() { /* columns reordered → still parsed; created "2024-05-01T10:00:00Z" → 1714557600 */ }
#[test] fn csv_missing_url_column_is_error() {}
#[test] fn detects_formats() { /* each fixture → its FileFormat; random bytes → None */ }
#[test] fn copies_db_with_wal() { /* src + src-wal exist → both copied; source mtime unchanged */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core imports`. Expected: FAIL.
- [ ] **Step 3:** Implement with `scraper` and `csv`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): bookmark, Pocket and Raindrop export parsers`.

### Task 10: Browser profile discovery

**Files:**
- Create: `crates/furrowly-core/src/imports/profiles.rs` (inline tests with temp home dirs)

**Interfaces:**
- Produces:
  - `pub enum Browser { Chrome, Chromium, Edge, Brave, Vivaldi, Opera, Arc, Firefox, Safari }` (`clap::ValueEnum`-friendly lowercase names via `FromStr`)
  - `pub enum Os { MacOs, Windows, Linux }`; `pub fn current_os() -> Os`
  - `pub struct Profile { pub browser: Browser, pub name: String, pub dir: PathBuf }`
  - `pub fn candidate_roots(browser: Browser, os: Os, home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf>`
  - `pub fn parse_profiles_ini(ini: &str, root: &Path) -> Vec<(String, PathBuf)>` (Firefox; `IsRelative=1` paths joined to `root`)
  - `pub fn discover_profiles(os: Os, home: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<Profile>` — Chromium family: `Default` and `Profile N` dirs under each root that contain `Bookmarks` or `History` (Opera: the root itself); Firefox: `profiles.ini`; Safari (macOS only): `~/Library/Safari` when it exists.

Roots (macOS under `~/Library/Application Support/`; Windows under `%LOCALAPPDATA%` unless noted; Linux under `$XDG_CONFIG_HOME` or `~/.config`):

| Browser | macOS | Windows | Linux |
| --- | --- | --- | --- |
| Chrome | `Google/Chrome` | `Google\Chrome\User Data` | `google-chrome`, `~/.var/app/com.google.Chrome/config/google-chrome` |
| Chromium | `Chromium` | `Chromium\User Data` | `chromium`, `~/snap/chromium/common/chromium` |
| Edge | `Microsoft Edge` | `Microsoft\Edge\User Data` | `microsoft-edge` |
| Brave | `BraveSoftware/Brave-Browser` | `BraveSoftware\Brave-Browser\User Data` | `BraveSoftware/Brave-Browser` |
| Vivaldi | `Vivaldi` | `Vivaldi\User Data` | `vivaldi` |
| Opera | `com.operasoftware.Opera` | `%APPDATA%\Opera Software\Opera Stable` | `opera` |
| Arc | `Arc/User Data` | — | — |
| Firefox | `Firefox` | `%APPDATA%\Mozilla\Firefox` | `~/.mozilla/firefox`, `~/snap/firefox/common/.mozilla/firefox`, `~/.var/app/org.mozilla.firefox/.mozilla/firefox` |
| Safari | `~/Library/Safari` | — | — |

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn roots_per_os() { /* Chrome on each Os with fake env → expected paths from the table */ }
#[test] fn xdg_config_home_respected() {}
#[test] fn discovers_chromium_profiles() { /* temp home with Default/Bookmarks and "Profile 2"/History → 2 profiles */ }
#[test] fn firefox_profiles_ini_relative_and_absolute() {}
#[test] fn safari_only_on_macos() {}
#[test] fn missing_dirs_yield_nothing() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core profiles`. Expected: FAIL.
- [ ] **Step 3:** Implement as a data table plus a directory scan; no OS calls beyond `read_dir`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): browser profile discovery for macOS, Windows and Linux`.

### Task 11: Fetcher v2

**Files:**
- Modify: `crates/furrowly-core/src/fetch.rs`, `crates/furrowly-core/Cargo.toml` (reqwest `gzip`, `brotli`)
- Test: `crates/furrowly-core/tests/fetch.rs` (add)

**Interfaces:**
- Consumes: Phase 1 `Fetcher`, `FetchLimits`, `FetchError`, guard internals.
- Produces:
  - `pub struct Validators { pub etag: Option<String>, pub last_modified: Option<String> }` (`Default`, `Clone`)
  - `pub enum Accept { Page, Feed }` — Page: `text/html`, `application/xhtml+xml`, `text/plain`, `application/pdf`; Feed: `application/rss+xml`, `application/atom+xml`, `application/feed+json`, `application/json`, `application/xml`, `text/xml`, `application/gzip`, `application/x-gzip`
  - `pub struct FetchOptions { pub accept: Accept, pub validators: Validators, pub max_bytes: Option<usize> }`
  - `pub enum Body { Html(String), Text(String), Pdf(Vec<u8>), Xml(Vec<u8>) }`
  - `pub struct RawPage { pub final_url: Url, pub status: u16, pub content_type: String, pub body: Body, pub validators: Validators, pub fetched_at: i64, pub bytes_read: u64 }`
  - `pub enum FetchOutcome { Fetched(RawPage), NotModified { final_url: Url, validators: Validators, fetched_at: i64 } }`
  - `pub async fn Fetcher::fetch_with(&self, url: &Url, opts: &FetchOptions) -> Result<FetchOutcome, FetchError>`
  - `FetchError::RateLimited { retry_after: Option<Duration> }` (429, 503); `pub const PDF_MAX_BYTES: usize = 20 * 1024 * 1024; pub const FEED_MAX_BYTES: usize = 10 * 1024 * 1024;`

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn conditional_request_maps_304() { /* validators etag "abc" → request has If-None-Match "abc"; 304 → NotModified with etag "abc" */ }
#[tokio::test] async fn returns_response_validators() { /* ETag + Last-Modified headers → RawPage.validators */ }
#[tokio::test] async fn pdf_body_is_bytes() { /* application/pdf → Body::Pdf, bytes_read == len */ }
#[tokio::test] async fn sniffs_pdf_magic() { /* application/octet-stream starting "%PDF-" → Body::Pdf */ }
#[tokio::test] async fn feed_accept_returns_xml_and_page_accept_rejects_it() {}
#[tokio::test] async fn per_call_max_bytes_wins() { /* max_bytes Some(1000), 2,000-byte body → Err(TooLarge) */ }
#[tokio::test] async fn rate_limited_with_retry_after() { /* 429 Retry-After: 120 → RateLimited { Some(120 s) }; HTTP-date form also parsed */ }
#[tokio::test] async fn gzip_response_decoded() {}
#[tokio::test] async fn ssrf_guard_applies_to_fetch_with() { /* allow_private false, loopback URL → Err(Blocked(_)) */ }
#[tokio::test] async fn phase1_fetch_unchanged_for_pdf() { /* fetch() on a PDF → Err(UnsupportedType("application/pdf")) */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core --test fetch`. Expected: FAIL.
- [ ] **Step 3:** Implement on the same guarded client (resolver and redirect policy untouched); per-kind caps: Page HTML/text `max_bytes` from `FetchLimits`, PDF `PDF_MAX_BYTES`, Feed `FEED_MAX_BYTES`, each lowered by `opts.max_bytes`. Client gets `pool_max_idle_per_host(1)` and `pool_idle_timeout(30 s)`. `bytes_read` counts decoded body bytes. Phase 1 `fetch` becomes a wrapper over `fetch_with(Accept::Page)`.
- [ ] **Step 4:** Run the tests. Expected: PASS, including every Phase 1 fetch test.
- [ ] **Step 5:** Commit `feat(core): conditional fetch with PDF and feed bodies`.

### Task 12: Governor and pause logic

**Files:**
- Create: `crates/furrowly-core/src/governor.rs` (inline tests; fixtures as string literals)

**Interfaces:**
- Produces:
  - `pub struct PowerState { pub on_battery: bool, pub thermal: Thermal, pub memory_pressure: MemPressure }` (`Default` = all normal); `pub enum Thermal { Nominal, Fair, Serious, Critical }`; `pub enum MemPressure { Normal, Warn, Critical }`; `pub enum PauseReason { OnBattery, Thermal, MemoryPressure }`
  - `pub fn should_pause(state: &PowerState, pause_on_battery: bool) -> Option<PauseReason>` (memory ≥ Warn first, then thermal ≥ Serious, then battery when enabled)
  - `pub fn parse_psi_memory(s: &str) -> MemPressure` (`full avg10 ≥ 5.0` → Critical; `some avg10 ≥ 10.0` → Warn)
  - `pub struct ThermalZone { pub temp_millic: i64, pub trips: Vec<(String, i64)> }`; `pub fn linux_thermal(zones: &[ThermalZone]) -> Thermal` (≥ a `critical` trip → Critical; ≥ a `passive` or `hot` trip → Serious)
  - `pub struct PowerSupply { pub kind: String, pub online: Option<bool>, pub status: Option<String> }`; `pub fn linux_on_battery(supplies: &[PowerSupply]) -> bool` (Mains/USB supplies present and none online; or no mains info and a Battery with status `Discharging`)
  - `pub trait PowerProbe: Send + Sync { fn sample(&self) -> PowerState; }`; `pub struct FixedPower(pub PowerState);`
  - `pub struct Governor`; `pub fn Governor::new(max_concurrency: usize, cpu_target_percent: u8, memory_target_mb: u32) -> Self`; `pub fn update(&mut self, cpu_percent: f64, rss_mb: u64) -> usize`
  - `pub struct ProcessSampler`; `pub fn ProcessSampler::new() -> Self`; `pub fn sample(&mut self) -> (f64, u64)` (CPU % of one core since the last call via `cpu-time`; RSS MB via `memory-stats`)

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn pause_rules() { /* battery + flag → OnBattery; battery, flag off → None; Serious → Thermal; Warn → MemoryPressure; Fair → None */ }
#[test] fn psi_parsing() { assert_eq!(parse_psi_memory("some avg10=12.00 avg60=1.0 avg300=0.5 total=1\nfull avg10=0.00 avg60=0 avg300=0 total=0"), MemPressure::Warn); }
#[test] fn thermal_trips() {}
#[test] fn battery_detection() { /* AC online=0 + BAT → true; AC online=1 → false; desktop (no supplies) → false */ }
#[test] fn governor_steps() {
    let mut g = Governor::new(4, 25, 150);
    assert_eq!(g.update(10.0, 80), 4); assert_eq!(g.update(40.0, 80), 3); assert_eq!(g.update(40.0, 80), 2);
    assert_eq!(g.update(5.0, 80), 3); assert_eq!(g.update(5.0, 200), 1);
}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core governor`. Expected: FAIL.
- [ ] **Step 3:** Implement. Governor: RSS > target → 1; CPU > target → current − 1 (min 1); CPU < target/2 and RSS < 0.8 × target → current + 1 (max); otherwise unchanged; starts at max.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): resource governor and pause rules`.

### Task 13: Service unit generation

**Files:**
- Create: `crates/furrowly-cli/src/service.rs` (inline `insta` snapshot tests)

**Interfaces:**
- Produces:
  - `pub fn launchd_plist(exe: &Path, interval_secs: u32, log_path: &Path) -> String`
  - `pub fn systemd_units(exe: &Path, interval_mins: u32) -> (String, String)` (service, timer)
  - `pub fn schtasks_create_args(exe: &Path, interval_mins: u32) -> Vec<String>`
  - `pub fn install(interval_mins: u32, data_dir: &Path) -> anyhow::Result<String>`; `pub fn uninstall() -> anyhow::Result<String>`; `pub fn status() -> anyhow::Result<String>` (each returns a human summary of what it did)

Content to generate:
- launchd: label `dev.furrowly.crawl`; `ProgramArguments` `[exe, "crawl", "--background"]`; `StartInterval` = interval; `RunAtLoad` false; `ProcessType` `Background`; `LowPriorityIO` true; `Nice` 10; stdout/stderr to `<data_dir>/logs/crawl.log`. Path `~/Library/LaunchAgents/dev.furrowly.crawl.plist`; install = write + `launchctl bootstrap gui/<uid> <path>` (uid from `id -u`); uninstall = `launchctl bootout gui/<uid>/dev.furrowly.crawl` + remove.
- systemd: `~/.config/systemd/user/furrowly-crawl.service` with `Type=oneshot`, `ExecStart="<exe>" crawl --background`, `Nice=10`, `IOSchedulingClass=idle`, `CPUWeight=20`, `MemoryHigh=200M`, `MemoryMax=300M`; timer `furrowly-crawl.timer` with `OnBootSec=5min`, `OnUnitActiveSec=<n>min`, `[Install] WantedBy=timers.target`; install = write + `systemctl --user daemon-reload` + `systemctl --user enable --now furrowly-crawl.timer`.
- Windows: `schtasks /Create /F /SC MINUTE /MO <n> /TN "Furrowly\Crawl" /TR "conhost.exe --headless \"<exe>\" crawl --background"` (no admin; `conhost --headless` avoids a console window); uninstall `/Delete /F /TN "Furrowly\Crawl"`; status `/Query /TN "Furrowly\Crawl"`.
- `install` refuses an `exe` inside a `target/` directory or the system temp dir (prints why).

- [ ] **Step 1: Write the failing tests:** `insta::assert_snapshot!` of each generator with `exe = /opt/furrowly/bin/furrowly` (and `C:\Program Files\Furrowly\furrowly.exe` for schtasks), plus `rejects_target_dir_exe`.
- [ ] **Step 2:** Run `cargo test -p furrowly-cli service`. Expected: FAIL.
- [ ] **Step 3:** Implement; quote paths with spaces correctly in every format.
- [ ] **Step 4:** Run `cargo insta review`, check each against the content list above, accept, run the tests. Expected: PASS. Add one `#[ignore]` test `manual_install_roundtrip` (install → status → uninstall) for hand runs on each OS.
- [ ] **Step 5:** Commit `feat(cli): launchd, systemd and Task Scheduler units`.

### Task 14: CJK search wiring

**Files:**
- Modify: `crates/furrowly-core/src/store.rs`, `crates/furrowly-core/src/schema.rs`, `crates/furrowly-core/src/local.rs` (inline tests)

**Interfaces:**
- Consumes: `segment_for_index`, `fts_term` (Task 3); `migrate` (Task 2).
- Produces: every FTS insert and contentless `'delete'` writes `segment_for_index(title)` and `segment_for_index(text)` (deletes recompute it from stored `passages.text` and `documents.title`, which is deterministic); migration step 3 rebuilds `passages_fts` (`INSERT INTO passages_fts(passages_fts) VALUES('delete-all')`, then reinsert every passage) and sets `user_version = 3`; `fts_query` builds each term with `fts_term`, keeping Phase 1's AND-then-OR retry.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn japanese_substring() { /* text "東京タワーに行く" → search_docs("タワー") finds it */ }
#[test] fn chinese_words() { /* "我们在北京大学学习" → "北京" and "大学" find it; "京大" also matches (accepted bigram false positive) */ }
#[test] fn korean_word() { /* "서울특별시 여행 정보" → "서울" finds it */ }
#[test] fn single_cjk_char_prefix() { /* "京" finds the Japanese doc */ }
#[test] fn replace_with_cjk_text_leaves_no_ghost_hits() { /* upsert CJK doc, upsert again with Latin text → old CJK query returns nothing */ }
#[test] fn v2_db_rebuilt_on_open() { /* hand-build a v2 DB whose FTS rows are unsegmented → open → user_version 3, CJK query finds it */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core local store`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the tests. Expected: PASS, Phase 1 `fts_query_never_errors` included.
- [ ] **Step 5:** Commit `feat(core): CJK-aware indexing and queries`.

### Task 15: Ranking preferences

**Files:**
- Create: `crates/furrowly-core/src/prefs.rs` (inline tests)

**Interfaces:**
- Consumes: `Store::conn`/`conn_mut` and tables (Task 2); `host_in_domain` (Task 4); `SearchResult`, `RRF_K` (Phase 1 Task 11).
- Produces:
  - `pub enum RuleAction { Boost, Lower, Block }`; `pub struct DomainRule { pub domain: String, pub action: RuleAction }`; `pub struct Topic { pub name: String, pub terms: Vec<String>, pub weight: f64 }`; `pub struct Prefs { pub rules: Vec<DomainRule>, pub topics: Vec<Topic>, pub personalize: bool }` (all `Serialize`)
  - `impl Store { pub fn set_rule(&mut self, domain: &str, action: RuleAction) -> Result<(), StoreError>; pub fn remove_rule(&mut self, domain: &str) -> Result<bool, StoreError>; pub fn set_topic(&mut self, t: &Topic) -> Result<(), StoreError>; pub fn remove_topic(&mut self, name: &str) -> Result<bool, StoreError>; pub fn load_prefs(&self, personalize: bool) -> Result<Prefs, StoreError>; pub fn reset_prefs(&mut self) -> Result<(), StoreError> }` (reset deletes topics and zeroes `access_count`; domain rules stay)
  - `impl Prefs { pub fn rule_for(&self, host: &str) -> Option<RuleAction>; pub fn is_blocked(&self, host: &str) -> bool; pub fn domain_multiplier(&self, host: &str) -> f64; pub fn topic_multiplier(&self, text: &str) -> f64 }`
  - `pub fn freshness(fetched_at: Option<i64>, now: i64) -> f64`
  - `pub fn apply_ranking(results: Vec<SearchResult>, prefs: &Prefs, now: i64, limit: usize) -> Vec<SearchResult>`

Ranking algorithm: drop blocked hosts; base score of input position `i` (0-based) = `1 / (RRF_K + i + 1)`; score = base × `domain_multiplier` × `topic_multiplier(title + " " + snippet + " " + url)` (1.0 when `personalize` is false) × `freshness`; stable sort descending; then diversity: walking the sorted list, a host's 4th and later results that would land in the top 10 move to just after position 10, keeping relative order; truncate to `limit`. Topic multiplier = product of the weights of topics with any term found case-insensitively, clamped to [0.25, 4.0]; topic weights clamped to [0.0, 3.0] on save.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn block_removes_results() {}
#[test] fn boost_and_lower_reorder() { /* [a.com, b.com, c.com], c boost, a lower → [c, b, a] */ }
#[test] fn longest_rule_wins() { /* example.com lower, docs.example.com boost → docs.example.com ×2.0 */ }
#[test] fn topic_weight_and_personalize_off() { /* topic rust ×2 lifts the rust result; personalize false → order unchanged */ }
#[test] fn freshness_values() { /* None → 1.0; 0 d → 1.0; 30 d → 1.0; 197.5 d → 0.9; 365 d → 0.8; 900 d → 0.8 (±1e-9) */ }
#[test] fn diversity_three_per_host() { /* [x1..x6, y1..y4] → [x1,x2,x3,y1,y2,y3,y4,x4,x5,x6] */ }
#[test] fn prefs_persist_and_reset() { /* rules and topics survive reopen; reset clears topics and access_count, keeps rules */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core prefs`. Expected: FAIL.
- [ ] **Step 3:** Implement; topic `terms` stored as a JSON array string.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): domain rules, topic preferences and re-ranking`.

### Task 16: Snapshots and change tracking

**Files:**
- Create: `crates/furrowly-core/src/snapshots.rs` (inline tests)

**Interfaces:**
- Consumes: `Store`, `snapshots` table, `changed_at` (Task 2); `SnapshotConfig` (Task 1).
- Produces:
  - `pub fn record_snapshot(store: &mut Store, doc_id: i64, prev_markdown: &str, prev_hash: &str, prev_fetched_at: i64, cfg: &SnapshotConfig, now: i64) -> Result<(), StoreError>` (no-op when `cfg.enabled` is false; zstd level 3; then prunes that document)
  - `pub struct SnapshotInfo { pub id: i64, pub fetched_at: i64, pub content_hash: String, pub bytes: u64 }`; `pub fn list_snapshots(store: &Store, doc_id: i64) -> Result<Vec<SnapshotInfo>, StoreError>` (newest first)
  - `pub struct PageDiff { pub url: Url, pub from_fetched_at: i64, pub to_fetched_at: i64, pub unified: String, pub added_lines: usize, pub removed_lines: usize }`; `pub fn diff_since(store: &Store, url: &Url, since: Option<i64>) -> Result<Option<PageDiff>, StoreError>` (current markdown vs the newest snapshot fetched at or before `since`; `None` → newest snapshot; no snapshot → `Ok(None)`)
  - `pub struct ChangedDoc { pub url: Url, pub title: String, pub changed_at: i64, pub snapshots: u32 }`; `pub fn changed_since(store: &Store, since: i64, limit: usize) -> Result<Vec<ChangedDoc>, StoreError>` (by `changed_at` descending)
  - `pub fn prune_snapshots(store: &mut Store, cfg: &SnapshotConfig, now: i64) -> Result<u64, StoreError>` (keep newest `keep_per_doc` per document, drop older than `max_age_days`; returns rows removed)

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn snapshot_roundtrip_and_diff() { /* v1 "a\nb\n" → v2 "a\nc\n" → unified contains "-b" and "+c"; added 1, removed 1 */ }
#[test] fn keeps_only_five() { /* 8 changes → 5 snapshots */ }
#[test] fn prunes_older_than_90_days() {}
#[test] fn disabled_records_nothing() {}
#[test] fn since_picks_the_right_base() {}
#[test] fn changed_since_lists_changed_docs() {}
#[test] fn snapshots_count_toward_db_bytes() { /* 50 snapshots of 20 KB random text → status().db_bytes grows by > 500 KB */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core snapshots`. Expected: FAIL.
- [ ] **Step 3:** Implement with `zstd::encode_all`/`decode_all` and `similar::TextDiff::from_lines(..).unified_diff().context_radius(2)`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): page snapshots and change tracking`.

### Task 17: Bandwidth budget

**Files:**
- Create: `crates/furrowly-core/src/budget.rs` (inline tests)

**Interfaces:**
- Consumes: `bandwidth` table (Task 2).
- Produces:
  - `pub struct Pacer`; `pub fn Pacer::new(bytes_per_sec: u64) -> Self`; `pub fn delay_after(&mut self, bytes: u64, now: Instant) -> Duration` — `next_free = max(next_free, now) + bytes / rate`; returns `next_free − now` (idle time is not banked)
  - `pub fn utc_day(ts: i64) -> String` (`YYYY-MM-DD`)
  - `impl Store { pub fn bandwidth_used(&self, day: &str) -> Result<u64, StoreError>; pub fn add_bandwidth(&mut self, day: &str, bytes: u64) -> Result<u64, StoreError> }` (returns the new total)
  - `pub const MIN_ALLOWANCE: u64 = 65_536;` `pub fn fetch_allowance(daily_cap: u64, used: u64, per_fetch_cap: usize) -> Option<usize>` (`None` when `cap − used < MIN_ALLOWANCE`, else `min(per_fetch_cap, cap − used)`)

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn pacing_matches_rate() { /* rate 1000: 500 B → 500 ms; another 500 B at the same instant → 1000 ms */ }
#[test] fn idle_time_not_banked() { /* after 10 s idle, 500 B → 500 ms */ }
#[test] fn utc_days() { assert_eq!(utc_day(0), "1970-01-01"); assert_eq!(utc_day(1_700_000_000), "2023-11-14"); }
#[test] fn allowance() { assert_eq!(fetch_allowance(1_000_000, 900_000, 5_242_880), Some(100_000)); assert_eq!(fetch_allowance(1_000_000, 950_000, 5_242_880), None); }
#[test] fn ledger_accumulates_per_day() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core budget`. Expected: FAIL.
- [ ] **Step 3:** Implement (`chrono` for `utc_day`).
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): bandwidth pacing and daily ledger`.

### Task 18: OS power and pressure samplers

**Files:**
- Create: `crates/furrowly-core/src/power.rs` (inline tests), target-specific dependencies in `crates/furrowly-core/Cargo.toml`

**Interfaces:**
- Consumes: `PowerState`, `PowerProbe`, `parse_psi_memory`, `linux_thermal`, `linux_on_battery`, `ThermalZone`, `PowerSupply` (Task 12).
- Produces: `pub struct SystemPower;` implementing `PowerProbe` (result cached 30 s); `pub(crate) fn sample_linux(root: &Path) -> PowerState` (reads `<root>/sys/class/power_supply/*/{type,online,status}`, `<root>/proc/pressure/memory`, `<root>/sys/class/thermal/thermal_zone*/{temp,trip_point_N_type,trip_point_N_temp}`).

Per OS:
- Linux: `sample_linux("/")`.
- macOS: battery via `starship-battery` (any battery in state Discharging); thermal via `objc2-foundation` `NSProcessInfo::processInfo().thermalState()` (Nominal/Fair/Serious/Critical map 1:1); memory pressure via `sysctlbyname("kern.memorystatus_vm_pressure_level")` (1 Normal, 2 Warn, 4 Critical).
- Windows: `windows-sys` `GetSystemPowerStatus` (`ACLineStatus == 0` → battery; 255 → not on battery); `GlobalMemoryStatusEx` `dwMemoryLoad` ≥ 90 → Warn, ≥ 97 → Critical; thermal always Nominal.
- Any error yields the default (not paused) for that field and a `tracing::debug!` line; never a panic.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn linux_fake_sysfs_on_battery_and_hot() { /* temp root: AC online 0, BAT0 Discharging, zone0 temp 95000 with passive trip 90000, PSI some avg10=15 → on_battery, Serious, Warn (runs on every OS) */ }
#[test] fn linux_missing_files_default() { /* empty root → PowerState::default() */ }
#[test] fn system_sample_is_fast_and_does_not_panic() { /* SystemPower.sample() twice < 50 ms total on the host OS */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core power`. Expected: FAIL.
- [ ] **Step 3:** Implement. Keep each `unsafe` block to the single FFI call with a `// SAFETY:` line.
- [ ] **Step 4:** Run the tests locally and confirm CI passes on all three OSes. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): battery, thermal and memory pressure sampling`.

### Task 19: Worker isolation

**Files:**
- Create: `crates/furrowly-core/src/worker/mod.rs`, `worker/proto.rs`, `worker/limits.rs`
- Modify: `crates/furrowly-cli/src/main.rs` (hidden `__worker` subcommand calling `serve_stdio`)
- Test: `crates/furrowly-cli/tests/worker.rs` (uses `env!("CARGO_BIN_EXE_furrowly")`), inline proto tests

**Interfaces:**
- Consumes: `extract` (Phase 1), `page_signals`, `PageSignals` (Task 5), `extract_pdf`, `PdfError` (Task 6).
- Produces:
  - `pub enum Job { ExtractHtml { html: String, base: Url }, ExtractPdf { bytes: Vec<u8>, base: Url } }`
  - `pub enum JobOutput { Html { extracted: Extracted, signals: PageSignals }, Pdf { extracted: Extracted } }`
  - `pub enum WorkerError { Timeout, Crashed(String), Failed(String), Spawn(String) }`
  - `pub enum Isolation { InProcess, Process { program: PathBuf, args: Vec<String>, memory_mb: u32 } }`
  - `pub struct WorkerPool`; `pub fn WorkerPool::new(isolation: Isolation) -> Self`; `pub fn with_timeouts(self, html: Duration, pdf: Duration) -> Self`; `pub fn with_recycle(self, jobs: u32) -> Self`; `pub async fn run(&self, job: Job) -> Result<JobOutput, WorkerError>`; `pub fn child_pid(&self) -> Option<u32>`
  - `pub fn serve_stdio() -> std::io::Result<()>`
  - `worker::proto`: `pub const MAX_FRAME: usize = 64 * 1024 * 1024;` `pub fn write_msg(w: &mut impl Write, header: &[u8], payload: &[u8]) -> io::Result<()>`; `pub fn read_msg(r: &mut impl Read) -> io::Result<Option<(Vec<u8>, Vec<u8>)>>` (`None` on clean EOF; a length above `MAX_FRAME` is `InvalidData` before allocating); `write_msg_async` / `read_msg_async` with the same contract over `AsyncWrite` / `AsyncRead` for the parent. Phase 5 reuses these for its reranker worker.
  - `pub const HTML_TIMEOUT: Duration = Duration::from_secs(10); pub const PDF_TIMEOUT: Duration = Duration::from_secs(30); pub const RECYCLE_AFTER_JOBS: u32 = 1_000;`

Protocol: each message is `u32 LE header length | JSON header | u32 LE payload length | raw payload`. Request header `{"kind":"html"|"pdf"|"debug","base":"<url>"}` with the HTML or PDF bytes as payload; response header `{"ok":true,"output":{..}}` or `{"ok":false,"error":"..."}` with an empty payload. Frames above 64 MiB are refused. One child process, jobs serialized through a `tokio::sync::Mutex`; a crash, timeout or protocol error kills the child and the next job respawns it. The `debug` kind (`panic`, `sleep:<secs>`, `alloc:<mb>`) is honored only when the child's environment has `FURROWLY_WORKER_TEST_HOOKS=1`. `InProcess` runs the same functions in `spawn_blocking` under the same timeouts (used by core tests).

Child limits (`worker/limits.rs`), applied by the parent: Linux `pre_exec` `setpriority` +10 and `setrlimit(RLIMIT_AS, memory_mb)`; macOS `pre_exec` +10 niceness and a parent-side poll of the child's resident size with `libproc` every 500 ms, killing it above `memory_mb`; Windows `BELOW_NORMAL_PRIORITY_CLASS` and a Job Object with `JOB_OBJECT_LIMIT_PROCESS_MEMORY` = `memory_mb` and `KILL_ON_JOB_CLOSE`. stdin/stdout piped, stderr inherited, `kill_on_drop(true)`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn frame_roundtrip_and_oversize_refused() {}                           // inline, proto.rs (sync and async)
#[tokio::test] async fn extracts_html_in_child() {}
#[tokio::test] async fn extracts_pdf_in_child() {}
#[tokio::test] async fn panic_in_worker_returns_crashed_and_next_job_succeeds() { /* debug panic → Crashed; next html job Ok; child_pid changed */ }
#[tokio::test] async fn hang_times_out_and_is_killed() { /* debug sleep:60 with html timeout 500 ms → Timeout within 2 s; old pid no longer running */ }
#[tokio::test] async fn memory_limit_kills_worker() { /* memory_mb 256, debug alloc:2048 → Crashed (all three OSes) */ }
#[tokio::test] async fn recycles_after_n_jobs() { /* with_recycle(3): pid after job 4 differs from job 1 */ }
#[tokio::test] async fn debug_jobs_refused_without_env() { /* no env → Failed("debug jobs disabled") */ }
#[tokio::test] async fn in_process_matches_process_output() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-cli --test worker`. Expected: FAIL.
- [ ] **Step 3:** Implement `proto.rs`, then `WorkerPool` and `serve_stdio`, then `limits.rs`.
- [ ] **Step 4:** Run the tests locally and confirm CI passes on all three OSes. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): isolated parse worker with time and memory limits`.

### Task 20: Secrets file

**Files:**
- Create: `crates/furrowly-core/src/secrets.rs` (inline tests)

**Interfaces:**
- Consumes: `config_dir` (Task 1).
- Produces:
  - `pub enum SecretKey { Raindrop, Github }`; `pub struct Secrets { pub raindrop_token: Option<String>, pub github_token: Option<String> }` with a hand-written `Debug` printing `Some(<redacted>)`
  - `pub fn secrets_path(config_dir: &Path) -> PathBuf` → `config_dir.join("credentials.toml")`
  - `pub fn load_secrets(path: &Path) -> Result<Secrets, SecretsError>` (missing file → empty; env `FURROWLY_RAINDROP_TOKEN` / `FURROWLY_GITHUB_TOKEN` win; Unix: `mode & 0o077 != 0` → `Err(InsecurePermissions { mode })` naming the `chmod 600` fix)
  - `pub fn save_secret(path: &Path, key: SecretKey, value: &str) -> Result<(), SecretsError>` (creates the dir; Unix writes a sibling temp file opened with `OpenOptionsExt::mode(0o600)`, fsyncs, renames; Windows writes inside the per-user config dir; trims whitespace; rejects empty values)
  - `pub enum SecretsError { Io(String), InsecurePermissions { mode: u32 }, Parse(String), Empty }` — no variant ever carries a token value

- [ ] **Step 1: Write the failing tests**

```rust
#[cfg(unix)] #[test] fn save_creates_0600() {}
#[cfg(unix)] #[test] fn load_rejects_group_readable() { /* chmod 640 → InsecurePermissions { mode: 0o640 } */ }
#[test] fn env_overrides_file() {}
#[test] fn debug_redacts() { assert!(!format!("{:?}", secrets_with("tok_123")).contains("tok_123")); }
#[test] fn missing_file_is_empty() {}
#[test] fn save_keeps_other_key() { /* save raindrop then github → both present */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core secrets`. Expected: FAIL.
- [ ] **Step 3:** Implement with `toml`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): 0600 credentials file for import tokens`.

### Task 21: Chromium-family importer

**Files:**
- Create: `crates/furrowly-core/src/imports/chromium.rs` (inline tests), fixture `tests/fixtures/imports/chromium_Bookmarks.json`

**Interfaces:**
- Consumes: `ImportItem`, `ImportKind`, `ImportError`, `copy_db_to_temp` (Task 9).
- Produces: `pub fn read_chromium_bookmarks(path: &Path) -> Result<Vec<ImportItem>, ImportError>` (`roots.{bookmark_bar,other,synced}`, recursive, `type == "url"`, parent folder names as tags); `pub fn read_chromium_history(path: &Path, since: i64) -> Result<Vec<ImportItem>, ImportError>` (`SELECT url, title, visit_count, last_visit_time FROM urls WHERE hidden = 0 AND last_visit_time >= ?`, on a temp copy, opened read-only); `pub fn webkit_to_unix(us: i64) -> i64` = `us / 1_000_000 − 11_644_473_600`.

- [ ] **Step 1: Write the failing tests** (history fixtures built in-test with `rusqlite`, table `urls(id, url, title, visit_count, last_visit_time, hidden)`)

```rust
#[test] fn bookmarks_nested_with_folder_tags() {}
#[test] fn webkit_epoch() { assert_eq!(webkit_to_unix(13_350_000_000_000_000), 1_705_526_400); }
#[test] fn history_window_and_hidden_filtered() {}
#[test] fn reads_while_source_locked() { /* hold BEGIN EXCLUSIVE on the source in another connection → read still Ok */ }
#[test] fn source_db_is_not_modified() { /* blake3 of source (and -wal) identical before and after */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core chromium`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): Chrome, Edge, Brave, Vivaldi, Opera and Arc import`.

### Task 22: Firefox importer

**Files:**
- Create: `crates/furrowly-core/src/imports/firefox.rs` (inline tests; `places.sqlite` fixtures built in-test)

**Interfaces:**
- Consumes: Task 9 types and `copy_db_to_temp`.
- Produces: `pub fn read_firefox_bookmarks(profile_dir: &Path) -> Result<Vec<ImportItem>, ImportError>` (`moz_bookmarks b JOIN moz_places p ON b.fk = p.id WHERE b.type = 1 AND p.url LIKE 'http%'`; `dateAdded` µs → s; parent folder title as tag); `pub fn read_firefox_history(profile_dir: &Path, since: i64) -> Result<Vec<ImportItem>, ImportError>` (`moz_places WHERE hidden = 0 AND visit_count > 0 AND last_visit_date >= since * 1_000_000`).

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn bookmarks_with_folder_tag() {}
#[test] fn skips_place_and_javascript_urls() { /* place:, javascript: excluded */ }
#[test] fn includes_uncheckpointed_wal_bookmarks() { /* source in WAL mode with wal_autocheckpoint=0 and a bookmark only in -wal → imported */ }
#[test] fn history_window() {}
#[test] fn source_db_is_not_modified() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core firefox`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): Firefox bookmark and history import`.

### Task 23: Safari importer

**Files:**
- Create: `crates/furrowly-core/src/imports/safari.rs` (inline tests; binary plist and `History.db` fixtures built in-test)

**Interfaces:**
- Consumes: Task 9 types and `copy_db_to_temp`.
- Produces: `pub fn read_safari_bookmarks(path: &Path) -> Result<Vec<ImportItem>, ImportError>` (`Bookmarks.plist`; recursive `Children`; `WebBookmarkTypeLeaf` → `URLString` and `URIDictionary.title`; items under `com.apple.ReadingList` tagged `reading-list`); `pub fn read_safari_history(path: &Path, since: i64) -> Result<Vec<ImportItem>, ImportError>` (`history_items i JOIN history_visits v ON v.history_item = i.id`, latest `visit_time` ≥ `since − 978_307_200`, title from the latest visit); I/O `PermissionDenied` → `ImportError::PermissionDenied("Safari data needs Full Disk Access for the app running furrowly (System Settings → Privacy & Security)")`.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn bookmarks_and_reading_list() {}
#[test] fn history_core_data_epoch() { /* visit_time 700_000_000 → unix 1_678_307_200 */ }
#[cfg(unix)] #[test] fn permission_denied_is_explained() { /* chmod 000 (skip when running as root) → PermissionDenied mentioning "Full Disk Access" */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core safari`. Expected: FAIL.
- [ ] **Step 3:** Implement with `plist::Value`. The parser builds and runs on every OS; only discovery (Task 10) is macOS-only.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): Safari bookmark, Reading List and history import`.

### Task 24: Frontier and host state

**Files:**
- Create: `crates/furrowly-core/src/frontier.rs` (inline tests)

**Interfaces:**
- Consumes: tables and `DocSource` (Task 2); `is_crawlable`, `host_in_domain` (Task 4); `priority`, `LEASE_SECS` (Task 8); `Prefs` (Task 15).
- Produces:
  - `pub struct Candidate { pub url: Url, pub priority: i32, pub source: DocSource, pub depth: u8, pub not_before: i64, pub title_hint: Option<String> }`
  - `pub enum EnqueueResult { Added, Updated, Known, Skipped(SkipReason) }`; `pub enum SkipReason { Credentials, NotCrawlable, Blocked, QueueFull, HostQueueFull }`
  - `pub struct FrontierCaps { pub max_total: u64, pub max_per_host: u64 }`
  - `pub struct Lease { pub url: Url, pub host: String, pub priority: i32, pub source: DocSource, pub depth: u8, pub doc_id: Option<i64>, pub etag: Option<String>, pub last_modified: Option<String>, pub pinned: bool, pub refresh_interval_secs: Option<i64>, pub fail_count: u32 }`
  - `pub struct ApprovedDomain { pub domain: String, pub max_pages: u32, pub max_depth: u8 }`; `pub struct FrontierStats { pub queued: u64, pub due: u64, pub leased: u64, pub hosts: u64 }`
  - `impl Store`:
    - `pub fn enqueue(&mut self, c: &Candidate, prefs: &Prefs, caps: &FrontierCaps, now: i64) -> Result<EnqueueResult, StoreError>` — `Credentials` when `has_credentials`, `NotCrawlable` when `!is_crawlable`, `Blocked` when `prefs.is_blocked`; `Known` when already indexed with `next_refresh_at > now` and priority < `EXPLICIT`; an existing row takes the max priority and min `not_before` (`Updated`)
    - `pub fn enqueue_due_refreshes(&mut self, now: i64, limit: usize) -> Result<usize, StoreError>` (documents with `next_refresh_at <= now` and `crawl_status != 'dead'`, priority `REFRESH`)
    - `pub fn lease_due(&mut self, now_ms: i64, max: usize) -> Result<Vec<Lease>, StoreError>` — rows with `not_before <= now`, `leased_until <= now`, host `next_allowed_ms <= now_ms` and `backoff_until <= now`; at most one per host; by priority desc then `added_at` asc; sets `leased_until = now + LEASE_SECS` and the host's `next_allowed_ms = now_ms + delay_ms`; joins the document's validators
    - `pub fn complete(&mut self, url: &Url) -> Result<(), StoreError>`; `pub fn defer(&mut self, url: &Url, not_before: i64) -> Result<(), StoreError>` (clears the lease, `attempts += 1`)
    - `pub fn host_done(&mut self, host: &str, finished_ms: i64, ok: bool, backoff_until: Option<i64>) -> Result<u32, StoreError>` (sets `next_allowed_ms = finished_ms + delay_ms`; updates and returns `consecutive_failures`)
    - `pub fn set_host_delay(&mut self, host: &str, delay_ms: u64) -> Result<(), StoreError>`
    - `pub fn approve_domain(&mut self, d: &ApprovedDomain, now: i64) -> Result<(), StoreError>`; `pub fn remove_domain(&mut self, domain: &str) -> Result<bool, StoreError>`; `pub fn approved_domain_for(&self, host: &str) -> Result<Option<ApprovedDomain>, StoreError>`; `pub fn domain_page_count(&self, domain: &str) -> Result<u64, StoreError>` (documents + frontier rows under the domain)
    - `pub fn frontier_stats(&self, now: i64) -> Result<FrontierStats, StoreError>`; `pub fn next_due_ms(&self) -> Result<Option<i64>, StoreError>`
    - `pub struct QueuedUrl { pub url: Url, pub source: DocSource, pub priority: i32, pub added_at: i64, pub leased: bool, pub attempts: u32 }`; `pub fn frontier_list(&self, now: i64, limit: usize) -> Result<Vec<QueuedUrl>, StoreError>` (leased rows first, then priority desc, `added_at` asc)
    - `pub fn approved_domains(&self) -> Result<Vec<ApprovedDomain>, StoreError>` (by domain)

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn enqueue_dedupes_and_raises_priority() {}
#[test] fn enqueue_skips_credentials_blocked_and_uncrawlable() {}
#[test] fn caps_enforced() { /* max_per_host 2 → third Skipped(HostQueueFull); max_total 3 → Skipped(QueueFull) */ }
#[test] fn lease_one_per_host_by_priority() { /* 3 URLs on a.com, 1 on b.com → lease returns 2, a.com's highest priority */ }
#[test] fn lease_respects_host_delay_and_backoff() {}
#[test] fn expired_lease_is_released() { /* lease, advance 601 s → leasable again */ }
#[test] fn refresh_due_docs_enqueued_with_validators() { /* doc with etag "v1" due → lease.etag == Some("v1") */ }
#[test] fn known_docs_not_requeued_until_due() {}
#[test] fn frontier_list_leased_first_then_priority() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core frontier`. Expected: FAIL.
- [ ] **Step 3:** Implement. The one-per-host lease is one query: `ROW_NUMBER() OVER (PARTITION BY host ORDER BY priority DESC, added_at)` filtered to 1, joined with `hosts`, `LIMIT max`, then an `UPDATE` in the same transaction.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): crawl frontier with leases and per-host politeness`.

### Task 25: Value-based eviction and retention

**Files:**
- Create: `crates/furrowly-core/src/evict.rs` (inline tests)
- Modify: `crates/furrowly-core/src/store.rs` (`enforce_budget` delegates; `EvictionReport` fields)

**Interfaces:**
- Consumes: Task 2 columns; `Topic`, `Prefs::topic_multiplier` (Task 15); `prune_snapshots` (Task 16); `SnapshotConfig`, `RetentionConfig` (Task 1).
- Produces:
  - `pub struct EvictPolicy { pub topics: Vec<Topic>, pub personalize: bool, pub snapshots: SnapshotConfig, pub retention: RetentionConfig }` (`Default` = no topics, personalize true, config defaults)
  - `EvictionReport` gains `pub snapshots_evicted: u64, pub expired: u64, pub pinned_bytes: u64`
  - `pub fn Store::enforce_budget_with(&mut self, budget: u64, policy: &EvictPolicy, now: i64) -> Result<EvictionReport, StoreError>`; Phase 1 `enforce_budget(budget)` = `enforce_budget_with(budget, &EvictPolicy::default(), now)`
  - `pub fn doc_value(source: DocSource, last_accessed: i64, access_count: i64, topic_mult: f64, now: i64) -> f64` = `source_weight × (1 + ln(1 + access_count)) × topic_mult × 1 / (1 + days_since_access / 30)`; weights Explicit 3.0, Bookmark 2.0, Starred 2.0, AgentFetch 1.5, Feed 1.0, Sitemap 1.0, History 1.0, Link 0.5, SearchResult 0.5

Order: (1) always, budget or not: unpinned documents unaccessed for `evict_unaccessed_days` (when > 0), History documents unaccessed for `history_unaccessed_days`, then `prune_snapshots`; (2) over budget → snapshots oldest first, 100 per batch; (3) unpinned `gone`/`dead` documents; (4) unpinned documents by ascending `doc_value` (topic multiplier from the title, 1.0 when `personalize` is false), 50 per batch; (5) still over → `over_budget = true`, `pinned_bytes` = total `length(markdown)` of pinned documents. Re-measure `db_bytes` after each batch; `PRAGMA incremental_vacuum` at the end. Pinned documents are never deleted.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn pinned_never_evicted_and_reported() { /* budget 1 byte, 3 pinned + 5 unpinned → 5 evicted, 3 remain, over_budget, pinned_bytes > 0 */ }
#[test] fn snapshots_evicted_before_documents() {}
#[test] fn gone_docs_evicted_before_live() {}
#[test] fn bookmark_outlives_link_with_same_access() {}
#[test] fn topic_match_raises_value() {}
#[test] fn retention_evicts_unaccessed_even_under_budget() { /* evict_unaccessed_days 30, doc idle 31 d → expired 1 */ }
#[test] fn history_retention_90_days() {}
#[test] fn doc_value_formula() { assert!((doc_value(DocSource::Bookmark, NOW - 30*DAY, 0, 1.0, NOW) - 1.0).abs() < 1e-9); }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core evict store`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the tests. Expected: PASS, Phase 1 `enforce_budget_evicts_least_recently_accessed` and `impossible_budget_reports_over` included.
- [ ] **Step 5:** Commit `feat(core): value-based eviction with pinning and retention`.

### Task 26: Raindrop and GitHub API importers

**Files:**
- Modify: `crates/furrowly-core/src/imports/raindrop.rs`
- Create: `crates/furrowly-core/src/imports/github.rs`
- Test: wiremock tests in each file

**Interfaces:**
- Consumes: Task 9 types; `Fetcher::client()` (Phase 1); tokens from `Secrets` (Task 20), passed in by the caller.
- Produces:
  - `pub async fn fetch_raindrop(client: &reqwest::Client, base: &Url, token: &str) -> Result<Vec<ImportItem>, ImportError>` — `GET {base}/rest/v1/raindrops/0?perpage=50&page=N` (N from 0) with `Authorization: Bearer <token>`; maps `items[].{link,title,tags,created}`; stops on an empty page or after 200 pages; production base `https://api.raindrop.io`
  - `pub async fn fetch_github_stars(client: &reqwest::Client, base: &Url, user: Option<&str>, token: Option<&str>) -> Result<Vec<ImportItem>, ImportError>` — `/users/{user}/starred` when `user` is given, else `/user/starred` (no token → `NotConfigured`); `per_page=100&page=N` (N from 1) until empty or 100 pages; headers `Accept: application/vnd.github+json`, `X-GitHub-Api-Version: 2022-11-28`, `Authorization: Bearer` only when a token is given; each repo → `html_url` (kind `Starred`, title `full_name — description`, tags = `topics`) plus `homepage` as a second item when it is http(s); production base `https://api.github.com`
  - 401/403 → `NotConfigured("token rejected")`; 429, or 403 with `x-ratelimit-remaining: 0` → `Http(429)`

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn raindrop_paginates_until_empty() {}
#[tokio::test] async fn raindrop_401_is_not_configured() {}
#[tokio::test] async fn github_user_stars_without_token() { /* no Authorization header sent */ }
#[tokio::test] async fn github_homepage_becomes_second_item() {}
#[tokio::test] async fn github_self_stars_need_token() {}
#[tokio::test] async fn token_never_in_error_text() { /* every Err's Display/Debug lacks the token */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core raindrop github`. Expected: FAIL.
- [ ] **Step 3:** Implement with serde structs, modeled on the Phase 1 Brave adapter.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): Raindrop and GitHub stars import`.

### Task 27: Robots policy and feed/sitemap poller

**Files:**
- Modify: `crates/furrowly-core/src/robots.rs`
- Create: `crates/furrowly-core/src/poller.rs`
- Test: `crates/furrowly-core/tests/poller.rs` (wiremock, `allow_private: true`)

**Interfaces:**
- Consumes: `RobotsCache` (Phase 1); `fetch_with` (Task 11); `parse_feed`, `parse_sitemap` (Task 7); schedule fns (Task 8); `enqueue`, `approved_domain_for`, `domain_page_count`, `FrontierCaps` (Task 24); `Prefs` (Task 15); `doc_by_url` (Task 2); `EngineError` (Phase 1).
- Produces:
  - `pub struct RobotsPolicy { pub allowed: bool, pub crawl_delay: Option<Duration>, pub sitemaps: Vec<Url> }`; `pub async fn RobotsCache::policy(&self, fetcher: &Fetcher, url: &Url) -> RobotsPolicy` (same cache and failure rules as `allowed`; sitemaps kept only on the robots.txt host)
  - `pub enum FeedKind { Rss, Sitemap }`; `pub struct FeedRow { pub url: Url, pub kind: FeedKind, pub etag: Option<String>, pub last_modified: Option<String>, pub interval_secs: i64, pub fail_count: u32 }`
  - `impl Store { pub fn add_feed(&mut self, url: &Url, kind: FeedKind, now: i64) -> Result<bool, StoreError>; pub fn remove_feed(&mut self, url: &Url) -> Result<bool, StoreError>; pub fn due_feeds(&self, now: i64, limit: usize) -> Result<Vec<FeedRow>, StoreError>; pub fn update_feed(&mut self, url: &Url, v: &Validators, interval_secs: i64, next_poll_at: i64, ok: bool) -> Result<(), StoreError> }`
  - `pub struct PollCtx<'a> { pub store: &'a Arc<Mutex<Store>>, pub fetcher: &'a Fetcher, pub robots: &'a RobotsCache, pub prefs: &'a Prefs, pub caps: FrontierCaps, pub clock: &'a dyn Clock }`
  - `pub struct PollReport { pub polled: u32, pub enqueued: u32, pub not_modified: u32, pub failed: u32, pub bytes: u64 }`; `pub async fn poll_due_feeds(ctx: &PollCtx<'_>, max_feeds: usize) -> Result<PollReport, EngineError>`

Poll rules: RSS → conditional fetch (`Accept::Feed`); entries whose URL is unknown, or whose `updated`/`published` is newer than the document's `fetched_at`, are enqueued at `FEED` priority with source `Feed`; interval from `next_feed_interval`; 304 counts as zero new entries. Sitemap → `Index` children on the same host become `Sitemap` feeds; `UrlSet` entries on the sitemap's host that are unknown or have `lastmod` newer than `fetched_at` are enqueued at `SITEMAP` priority while `domain_page_count` < `max_pages` of the approved domain; sitemaps of unapproved hosts enqueue nothing; interval `SITEMAP_INTERVAL`. Failure → `next_poll_at = now + url_failure_backoff(fail_count)`. Robots-disallowed feeds are skipped.

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn robots_policy_returns_delay_and_sitemaps() {}
#[tokio::test] async fn rss_new_entries_enqueued() {}
#[tokio::test] async fn rss_304_doubles_interval() {}
#[tokio::test] async fn sitemap_lastmod_newer_enqueues_only_changed() {}
#[tokio::test] async fn sitemap_index_adds_children_same_host_only() {}
#[tokio::test] async fn sitemap_respects_domain_max_pages() {}
#[tokio::test] async fn feed_failure_backs_off() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core --test poller`. Expected: FAIL.
- [ ] **Step 3:** Implement. Store calls go through `spawn_blocking`, as in Phase 1's `Engine`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): robots crawl-delay and sitemaps, feed and sitemap polling`.

### Task 28: Crawler

**Files:**
- Create: `crates/furrowly-core/src/crawler.rs`
- Test: `crates/furrowly-core/tests/crawler.rs` (wiremock sites, `Isolation::InProcess`, `FixedPower`, `ManualClock` or `SystemClock` as noted)

**Interfaces:**
- Consumes: Tasks 2, 5, 6, 8, 11, 12, 15, 16, 17, 18 (via `PowerProbe`), 19, 24, 25, 27; Phase 1 `chunk`, `RobotsCache`, `EngineError`.
- Produces:
  - `pub enum RunMode { Foreground { wait_for_due: bool, max_pages: Option<u32> }, Background { max_runtime: Duration }, Scoped(CrawlScope) }`
  - `pub struct CrawlScope { pub seed: Url, pub prefix: String, pub exclude: Vec<String>, pub max_pages: u32, pub max_depth: u8 }` — a one-off URL-prefix crawl (Phase 3 docs fallback): an in-memory breadth-first queue from `seed` instead of the frontier; follows links that start with `prefix` and with no `exclude` entry while depth < `max_depth`; each URL goes through steps 3.1 and 3.3–3.8 below with source `Explicit` and waits for its host's `next_allowed_ms` first, so robots, politeness and back-off match frontier crawls; never writes `frontier` or `domains`; stops after `max_pages` indexed
  - `pub struct CrawlReport { pub fetched: u32, pub indexed: u32, pub not_modified: u32, pub changed: u32, pub failed: u32, pub skipped: u32, pub bytes: u64, pub paused: Option<PauseReason>, pub budget_exhausted: bool, pub eviction: Option<EvictionReport> }` (`Serialize`)
  - `pub struct CrawlDeps { pub store: Arc<Mutex<Store>>, pub fetcher: Arc<Fetcher>, pub robots: Arc<RobotsCache>, pub workers: Arc<WorkerPool>, pub power: Arc<dyn PowerProbe>, pub clock: Arc<dyn Clock>, pub config: Arc<Config> }`
  - `pub struct Crawler`; `pub fn Crawler::new(deps: CrawlDeps) -> Self`; `pub async fn run(&self, mode: RunMode) -> Result<CrawlReport, EngineError>`

Run loop:
1. Background only: `should_pause(power.sample(), pause_on_battery)` → return with `paused` set and nothing fetched.
2. `poll_due_feeds(max 20)`, then `enqueue_due_refreshes(now, 500)`.
3. Loop: `lease_due(now_ms, governor.allowed − in_flight)`. Nothing leased: if `wait_for_due` and `next_due_ms` is within 120 s, sleep until then; else finish. Each lease runs as its own task:
   1. `robots.policy` → disallowed: `complete`, skipped; else `set_host_delay(host_delay(per_host_delay_ms, crawl_delay))`.
   2. Background: `fetch_allowance(daily cap, used today, kind cap)`; `None` → `defer`, set `budget_exhausted`, stop leasing.
   3. `fetch_with` using the lease's validators.
   4. `NotModified` → `record_not_modified` with `next_page_interval(Unchanged)`.
   5. `Html` → worker `ExtractHtml`; `noindex` → skipped; a same-host `canonical` that differs → enqueue it and complete; empty text → skipped; `doc_id_by_hash` match under another URL → skipped ("duplicate"); else `chunk` → `upsert_tracked` (`New` → `INITIAL_PAGE_INTERVAL`; `Changed` → `record_snapshot` + `next_page_interval(Changed)`; `Unchanged` → `next_page_interval(Unchanged)`). Links: if the host is under an approved domain, `depth < max_depth`, not `nofollow` and `domain_page_count < max_pages`, enqueue at `LINK` priority with `depth + 1`. Feeds: `add_feed(Rss)` when the host is approved or the source is Bookmark, Starred or Explicit.
   6. `Pdf` → worker `ExtractPdf`, same indexing with `ContentKind::Pdf`; `Text` → `markdown = text`.
   7. `RateLimited` → `host_done(.., backoff_until = now + host_backoff(..))` and `defer` the URL to then. `Http(404 | 410)` → `fail_count + 1`, `gone` at `GONE_AFTER_404`. Other fetch errors and worker errors → `fail_count + 1`, `dead` at `DEAD_AFTER_FAILURES`, else `defer(now + url_failure_backoff(n))`. Document rows get `record_failure`.
   8. Always: `add_bandwidth(utc_day(now), bytes_read)`, `host_done`, `complete` on success, then sleep `pacer.delay_after(bytes_read)`.
4. Every 2 s update the governor from `ProcessSampler`; Background: every 30 s re-check power (on pause: stop leasing, finish in-flight work, set `paused`) and stop leasing after `max_runtime`.
5. End: `enforce_budget_with(storage_budget_bytes, policy from prefs and config, now)` → `eviction`.

Store calls go through `spawn_blocking`; at most `concurrency` fetches in flight (a `Semaphore` whose permits follow the governor).

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn crawls_queued_urls_until_idle() {}
#[tokio::test] async fn respects_per_host_delay() { /* SystemClock, delay 200 ms, 3 URLs on one host → request gaps ≥ 200 ms */ }
#[tokio::test] async fn conditional_refresh_uses_304() { /* ManualClock: crawl, advance 8 d, crawl → not_modified 1, interval 14 d */ }
#[tokio::test] async fn changed_page_creates_snapshot() {}
#[tokio::test] async fn pdf_url_indexed_via_worker() {}
#[tokio::test] async fn malformed_pdf_marks_failed_and_continues() { /* bad PDF + good page → failed 1, indexed 1 */ }
#[tokio::test] async fn links_followed_only_within_approved_domain_and_depth() {}
#[tokio::test] async fn noindex_and_nofollow_obeyed() {}
#[tokio::test] async fn duplicate_content_under_other_url_skipped() {}
#[tokio::test] async fn rate_limited_host_backs_off_others_continue() { /* 429 Retry-After 120 on host A → host A backoff_until = now + 120; host B fetched */ }
#[tokio::test] async fn pauses_on_battery_in_background() { /* FixedPower on_battery → paused Some(OnBattery), fetched 0; Foreground same state → fetches */ }
#[tokio::test] async fn daily_bandwidth_cap_never_exceeded() { /* cap 300_000, ten 100 KB pages, Background → bytes ≤ 300_000, budget_exhausted */ }
#[tokio::test] async fn resume_after_kill_no_duplicates() { /* ManualClock; page delayed 2 s; drop run() after 100 ms; advance 601 s; run again → documents 1, frontier empty */ }
#[tokio::test] async fn eviction_runs_at_end() {}
#[tokio::test] async fn scoped_run_stays_under_prefix() { /* seed /a/1.0/ linking /a/1.0/x, /a/1.0/src/y, /b/ with exclude /a/1.0/src/ → indexed 2, frontier empty */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core --test crawler`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the tests. Expected: PASS. Run them 20 times (`for i in $(seq 20); do cargo test -p furrowly-core --test crawler -q || break; done`) to catch timing flakes.
- [ ] **Step 5:** Commit `feat(core): incremental crawler with politeness, budgets and power awareness`.

### Task 29: Engine operations

**Files:**
- Modify: `crates/furrowly-core/src/engine.rs`
- Test: `crates/furrowly-core/tests/engine_phase2.rs`, fixture `tests/fixtures/imports/first_run.html` (generated from the wiremock base URL at test time)

**Interfaces:**
- Consumes: everything above; Phase 1 `Engine`, `IndexOutcome`, `FetchOutput`.
- Produces:
  - `pub struct EngineOptions { pub limits: FetchLimits, pub provider_base_override: Option<Url>, pub isolation: Isolation, pub power: Arc<dyn PowerProbe>, pub clock: Arc<dyn Clock> }`; `pub async fn Engine::open_with_options(config: Config, opts: EngineOptions) -> Result<Engine, EngineError>`. `open` uses `Isolation::Process { current_exe, ["__worker"], worker_memory_mb }` when `isolate_workers`, else `InProcess`, plus `SystemPower` and `SystemClock`. `open_with` keeps its Phase 1 signature with `InProcess`, `FixedPower(default)` and `SystemClock`.
  - `pub struct ImportReport { pub seen: u32, pub enqueued: u32, pub duplicates: u32, pub skipped_credentials: u32, pub skipped_blocked: u32, pub skipped_other: u32, pub feeds_added: u32 }` (`Serialize`); `pub async fn import(&self, items: Vec<ImportItem>) -> Result<ImportReport, EngineError>` — any `History` item while `allow_history` is false → `Err(EngineError::HistoryDisabled)` before anything is written; `Feed` → `add_feed(Rss)`; others → canonicalize → `enqueue` at `IMPORT` priority with source Bookmark / History / Starred
  - `pub struct DomainSeed { pub sitemaps: u32, pub enqueued: u32 }`; `pub async fn index_domain(&self, domain: &str, max_pages: Option<u32>, max_depth: Option<u8>) -> Result<DomainSeed, EngineError>` — `approve_domain`; robots `sitemaps` plus `https://<domain>/sitemap.xml` → `add_feed(Sitemap)`; enqueue `https://<domain>/` at `EXPLICIT`, depth 0
  - `pub async fn crawl(&self, mode: RunMode) -> Result<CrawlReport, EngineError>`
  - `pub async fn pin(&self, url: &str, pinned: bool) -> Result<bool, EngineError>` (pinning an unindexed URL indexes it first)
  - `pub enum ForgetTarget { Url(String), Domain(String), AllHistory }`; `pub async fn forget(&self, target: ForgetTarget) -> Result<u64, EngineError>` (documents with snapshots, frontier rows, feeds, and the domain approval for `Domain`; returns documents removed)
  - `pub async fn export(&self, out: &mut (dyn std::io::Write + Send)) -> Result<u64, EngineError>` (JSON Lines: `url, title, source, fetched_at, pinned, markdown`)
  - `pub struct Inspection { pub doc: DocRecord, pub snapshots: Vec<SnapshotInfo>, pub queued: bool }`; `pub async fn inspect(&self, url: &str) -> Result<Option<Inspection>, EngineError>`
  - `pub struct DomainStats { pub host: String, pub documents: u64, pub bytes: u64, pub queued: u64, pub approved: bool, pub rule: Option<RuleAction>, pub last_fetched: Option<i64> }`; `pub async fn domains(&self, limit: usize, offset: usize) -> Result<Vec<DomainStats>, EngineError>` (by bytes desc, then host)
  - `pub enum Changes { Diff(Option<PageDiff>), List(Vec<ChangedDoc>) }`; `pub async fn changes(&self, url: Option<&str>, since: Option<i64>, limit: usize) -> Result<Changes, EngineError>`
  - `pub struct CrawlSummary { pub frontier: FrontierStats, pub bandwidth_today: u64, pub daily_cap: u64, pub feeds: u64, pub snapshots: u64, pub pinned: u64 }` (named to avoid the Task 2 `CrawlStatus` enum); `pub async fn crawl_status(&self) -> Result<CrawlSummary, EngineError>`
  - Pass-throughs: `set_rule`, `remove_rule`, `set_topic`, `remove_topic`, `prefs() -> Prefs`, `reset_prefs`, `pinned(limit: usize) -> Vec<DocRecord>` (`pinned_docs`), `crawl_queue(limit: usize) -> Vec<QueuedUrl>` (`frontier_list`), `approved_domains() -> Vec<ApprovedDomain>`, `remove_domain(domain: &str) -> bool` (removes the approval only; documents stay)
  - `index_url` and `fetch_page` switch to `fetch_with` and the worker pool, so PDFs work; `index_url` uses source Explicit and `EXPLICIT` semantics.

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn import_enqueues_and_crawl_makes_searchable() { /* 3 wiremock URLs + 1 credential URL → enqueued 3, skipped_credentials 1; crawl Foreground → search(Local) finds a unique word from each page */ }
#[tokio::test] async fn import_skips_credential_urls() { /* nothing with "access_token" appears in frontier, documents or export */ }
#[tokio::test] async fn history_import_refused_when_disabled() { /* Err(HistoryDisabled), frontier empty */ }
#[tokio::test] async fn index_domain_seeds_sitemap() {}
#[tokio::test] async fn pin_then_inspect() {}
#[tokio::test] async fn domains_paginate_by_bytes() { /* 5 hosts, limit 2 offset 2 → 3rd and 4th by bytes */ }
#[tokio::test] async fn forget_domain_removes_everything() {}
#[tokio::test] async fn export_jsonl_roundtrip() {}
#[tokio::test] async fn fetch_page_pdf_returns_text() {}
#[tokio::test] async fn changes_reports_diff_after_refresh() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core --test engine_phase2`. Expected: FAIL.
- [ ] **Step 3:** Implement. Crawls through the engine share its `Fetcher`, `RobotsCache`, `WorkerPool` and store.
- [ ] **Step 4:** Run the tests. Expected: PASS, Phase 1 `tests/engine.rs` included.
- [ ] **Step 5:** Commit `feat(core): engine imports, domain indexing, crawl and index management`.

### Task 30: Engine search — ranking, offline and coverage

**Files:**
- Modify: `crates/furrowly-core/src/engine.rs`, `crates/furrowly-core/src/local.rs`
- Test: `crates/furrowly-core/tests/engine_search.rs`

**Interfaces:**
- Consumes: `apply_ranking`, `Prefs` (Task 15); `enqueue` (Task 24); Phase 1 `rrf_merge`, `ProviderError`.
- Produces:
  - `pub fn local::count_matches(store: &Store, query: &str) -> Result<u64, StoreError>` (distinct documents matching, same `fts_query` fallback)
  - `pub struct Coverage { pub local_matches: u64, pub index_documents: u64, pub newest_fetched_at: Option<i64>, pub oldest_fetched_at: Option<i64>, pub stale_results: u32 }` (`Serialize`; `stale_results` = local results past their `next_refresh_at`)
  - `SearchResponse` gains `pub offline: bool, pub coverage: Coverage`
  - `search`: `rrf_merge(.., limit * 2)` → `apply_ranking(.., limit)`. `offline = true` when live search ran and every provider error is `Network`; the notice reads exactly `Offline: showing cached results only.` When `crawl.discover_from_search` is on, the top 3 live results are enqueued at `SEARCH` priority with source `SearchResult`.

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn blocked_domain_hidden_from_live_and_local() {}
#[tokio::test] async fn boost_moves_result_up() {}
#[tokio::test] async fn offline_sets_flag_notice_and_coverage() { /* provider base = closed port → offline, notice exact, local results returned, coverage.local_matches > 0 */ }
#[tokio::test] async fn coverage_counts_and_ages() {}
#[tokio::test] async fn discover_from_search_enqueues_top3_when_enabled() {}
#[tokio::test] async fn discover_off_by_default() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core --test engine_search`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the tests. Expected: PASS, Phase 1 engine tests included.
- [ ] **Step 5:** Commit `feat(core): personalized ranking, offline mode and coverage in search`.

### Task 31: CLI

**Files:**
- Modify: `crates/furrowly-cli/src/main.rs`
- Test: `crates/furrowly-cli/tests/cli_phase2.rs` (`assert_cmd`, `FURROWLY_DATA_DIR` and `FURROWLY_CONFIG_DIR` pointing at temp dirs, no network)

**Interfaces:**
- Consumes: Engine API (Tasks 29, 30); importers (Tasks 9, 10, 21–23, 26); `secrets` (Task 20); `service` (Task 13).
- Produces:
  - `furrowly import browser [--browser <name>|all] [--profile <NAME>] [--history] [--no-crawl]` (bookmarks from every discovered profile by default; `--history` also needs `imports.allow_history = true`, otherwise exit 2 with how to enable it)
  - `furrowly import file <PATH> [--no-crawl]` (`detect_format`; OPML adds feeds), `furrowly import raindrop [--no-crawl]`, `furrowly import github [--user <NAME>] [--no-crawl]`, `furrowly import feed <URL>`
  - `furrowly secret set raindrop|github` (value read from stdin, never argv)
  - `furrowly index <URL> [--pin]`, `furrowly index --domain <DOMAIN> [--max-pages N] [--depth N]`
  - `furrowly crawl [--background] [--max-pages N] [--json]` — `--background` takes `File::try_lock` on `<data_dir>/crawl.lock` and exits 0 with `already running` on stderr when held; foreground prints progress to stderr and a partial report on Ctrl-C
  - `furrowly pin <URL>`, `furrowly unpin <URL>`, `furrowly forget <URL> | --domain <D> | --history`, `furrowly export [--out <FILE>]`
  - `furrowly inspect <URL> [--json]`, `furrowly inspect --domains [--json]`; `furrowly status` adds crawl status
  - `furrowly changes [<URL>] [--since 24h|7d|30m] [--json]`
  - `furrowly rule add <DOMAIN> boost|lower|block`, `rule rm <DOMAIN>`, `rule ls`; `furrowly topic add <NAME> --terms a,b [--weight 1.5]`, `topic rm <NAME>`, `topic ls`; `furrowly prefs [show|reset]`
  - `furrowly service install|uninstall|status`
  - Import without `--no-crawl` runs `crawl(Foreground { wait_for_due: true, max_pages: None })`, then prints the `ImportReport` and `CrawlReport`. Search output adds one coverage line: `<n> local matches · index <N> pages · newest <age> ago` plus ` · offline` when offline.

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn rule_add_ls_rm() {}
#[test] fn topic_add_ls() {}
#[test] fn import_file_no_crawl_reports_counts() { /* Netscape fixture with 1 credential URL → "skipped 1 (credentials)" */ }
#[test] fn history_flag_refused_by_default() { /* exit 2, stderr mentions "allow_history" */ }
#[test] fn secret_set_reads_stdin() { /* stdin "tok\n" → credentials.toml has the token; unix mode 0600 */ }
#[test] fn crawl_background_exits_when_locked() {}
#[test] fn export_writes_jsonl() {}
#[test] fn changes_on_empty_index() {}
#[test] fn inspect_unknown_url_exits_1() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-cli --test cli_phase2`. Expected: FAIL.
- [ ] **Step 3:** Implement with clap derive; reuse Phase 1 output helpers.
- [ ] **Step 4:** Run the tests. Expected: PASS, Phase 1 CLI tests included.
- [ ] **Step 5:** Commit `feat(cli): import, crawl, index management, preferences and service commands`.

### Task 32: MCP additions

**Files:**
- Modify: `crates/furrowly-cli/src/mcp.rs`
- Test: `crates/furrowly-cli/tests/mcp_phase2.rs` (seed the temp DB directly through `furrowly_core::Store` before spawning `furrowly mcp`)

**Interfaces:**
- Consumes: `Engine::changes`, `inspect`, `crawl_status`, `domains`, `SearchResponse.coverage` (Tasks 29, 30).
- Produces two new tools; agents get no import, rule, forget or crawl tools (those stay user-only CLI actions):

| Tool | Arguments (defaults) | Returns |
| --- | --- | --- |
| `page_changes` | `url` (optional), `since_hours` (24, max 8760), `token_budget` (2000, max 8000), `limit` (20, max 100) | with `url`: unified diff, `from_fetched_at`, `to_fetched_at`, `added_lines`, `removed_lines`, `truncated`; without: changed pages with url, title, changed_at |
| `index_inspect` | `url` (optional) | with `url`: `found`, document record, snapshot list, `queued`; without: crawl status and the top 20 domains |

`web_search` adds `offline` and `coverage`; `fetch_page` handles PDFs. Diff text starts with the Phase 1 untrusted-content header for that URL and its `to_fetched_at`.

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn lists_eight_tools() {}
#[tokio::test] async fn page_changes_diff_is_labelled_untrusted() {}
#[tokio::test] async fn page_changes_list_without_url() {}
#[tokio::test] async fn page_changes_truncates_to_budget() {}
#[tokio::test] async fn index_inspect_unknown_url_is_not_error() { /* found false, isError false */ }
#[tokio::test] async fn web_search_local_includes_coverage() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-cli --test mcp_phase2`. Expected: FAIL.
- [ ] **Step 3:** Implement with the same rmcp macros and clamping helpers as Phase 1.
- [ ] **Step 4:** Run the tests. Expected: PASS, Phase 1 MCP tests included.
- [ ] **Step 5:** Commit `feat(cli): page_changes and index_inspect MCP tools`.

### Task 33: Acceptance tests and benchmarks

**Files:**
- Create: `crates/furrowly-core/tests/acceptance.rs`, `crates/furrowly-core/examples/crawl_bench.rs`, `scripts/bench-phase2.sh`, `docs/benchmarks/phase-2.md`
- Modify: `.github/workflows/ci.yml` (Pocket guard step)

**Interfaces:**
- Consumes: Engine API; `ManualClock`, `FixedPower`.

- [ ] **Step 1: Write the acceptance tests**

```rust
#[tokio::test] async fn first_run_import_produces_searchable_index() { /* 50-link Netscape file + Chromium Bookmarks JSON over wiremock pages (per_host_delay_ms 10) → import, crawl Foreground → ≥ 48 of 50 unique page words found by search(Local) */ }
#[tokio::test] async fn offline_search_works() { /* provider base = closed port: Hybrid → offline, local results with fetched_at, coverage.local_matches > 0; Local → zero provider requests */ }
#[tokio::test] async fn refresh_stays_within_budgets_over_simulated_week() {
    /* ManualClock; 200 pages, 20 % change per day; daily_bandwidth_bytes 2_000_000, storage_budget_bytes 3_000_000;
       7 × { advance 1 day; crawl(Background { 20 min }) }:
       assert bandwidth_used(day) ≤ 2_000_000 every day; status().db_bytes ≤ 3_000_000 or report.over_budget with only pinned content left;
       snapshots exist for changed pages; unchanged pages answered 304 */
}
#[tokio::test] async fn token_never_stored_in_index() { /* save a raindrop token, import via wiremock, crawl, then read the DB, -wal and export bytes → token absent */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core --test acceptance`. Expected: PASS (fix the owning task's code if not, and record which task).
- [ ] **Step 3:** Write `examples/crawl_bench.rs`: wiremock serving 500 generated HTML pages (5–50 KB) and 20 PDFs across 10 path prefixes; `Engine` with `Isolation::Process` pointing at the example's own binary (its `main` runs `serve_stdio` when `argv[1] == "__worker"`) and `allow_private: true` (example-only; the shipped binary has no switch for it); import all URLs, crawl Foreground, print pages indexed and elapsed time.
- [ ] **Step 4:** Write `scripts/bench-phase2.sh` (OpenCode): build release; run the example while sampling `ps -o rss=` of it and its children every 200 ms → peak total RSS; time `furrowly crawl --background` on an index with no due work (wall time, RSS) and confirm no `furrowly` process remains afterwards; print a Markdown table. macOS and Linux; Windows prints "skipped".
- [ ] **Step 5:** Add a CI step on all three OSes: `! grep -rn "getpocket.com" crates/` (fails the build if any code references the dead Pocket API).
- [ ] **Step 6:** Run `scripts/bench-phase2.sh`. Expected: completes and prints numbers.
- [ ] **Step 7:** Write `docs/benchmarks/phase-2.md`: machine, OS, Rust version, page mix, each measurement next to its target (crawl RAM ≤ 200 MB, no resident process when idle, no-op background run < 0.5 s), pass/miss column. Report misses plainly.
- [ ] **Step 8:** Commit `test: Phase 2 acceptance tests and benchmark results`.

---

## Phase 2 Done When

A first-run `furrowly import` (browser bookmarks or an export file) produces a searchable index; `furrowly search --mode local` and offline hybrid search return cached results with age and coverage; `refresh_stays_within_budgets_over_simulated_week` passes; `furrowly service install` works by hand on macOS, Linux and Windows; CI is green on all three OSes; `docs/benchmarks/phase-2.md` is published.
