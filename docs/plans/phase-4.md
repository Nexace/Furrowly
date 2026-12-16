# Phase 4 — Desktop Applications Implementation Plan

> **Assumes Phases 1–3 are merged; re-check interfaces against the code before executing.** Phase 2 and 3 interfaces used here are listed under "Interfaces from Phases 2–3" with their owning task in `docs/plans/phase-2.md` / `phase-3.md`.

> **Phase 6 runs before this phase** (`docs/plans/phase-6.md`): it owns `crates/furrowly-http` (router, Host/Origin/token guard, port `api.port` = 47615, token `api_token` in `credentials.toml` instead of `<data_dir>/http.token`), so Task 9's loopback endpoint mounts Phase 6's `furrowly_http::router` instead of building its own, and this phase's migration step number shifts by the one step Phase 6 adds.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Everyday human search on the Furrowly core: a signed SwiftUI app on macOS, a Tauri app on Windows and Linux, a loopback search page that can be the browser's default search engine, launcher integrations and an optional browser extension, all talking to one on-demand core over a versioned local API.

**Architecture:** A new `furrowly serve` command runs the core as a per-user process started on demand (by an app, a launcher or the first browser search) that exits after 10 minutes idle; it holds one `Arc<Engine>` and serves two listeners: a versioned JSON-RPC API over a Unix domain socket (macOS, Linux) or a named pipe (Windows), used by every app and launcher, and a loopback-only HTTP server on `127.0.0.1:47615` that serves the browser search page and a token-protected endpoint for the browser extension. A new crate `furrowly-api` holds the protocol types, framing, transports, dispatcher and a Rust client; `furrowly-http` holds the HTTP server. The SwiftUI app keeps its logic in a SwiftPM package (`FurrowlyKit`) so view models are unit-tested without Xcode; the Tauri app reuses the Phase 1 spike's vanilla HTML/JS frontend and talks to the core through the Rust client.

**Tech Stack:** Rust 2024 (Tokio, serde_json, axum 0.8, askama, pulldown-cmark, zbus 5, windows-sys); Swift 6, SwiftUI, Observation, Network.framework, App Intents, ServiceManagement, XcodeGen; Tauri 2 with vanilla JS (`node --test` + happy-dom for tests); TypeScript (Raycast); C#/.NET 9 (PowerToys Run); WebExtensions MV3 (Chrome, Firefox); GitHub Actions, `notarytool`, Tauri bundler, Homebrew, winget, Scoop, AUR.

**Spec:** Notion page "Self-Growing Local Web Search Engine — Project Specification", sections 7 (UX), 9 (security) and the Phase 4 checklist in section 10. Builds on `docs/plans/phase-1.md` (crate layout, `Engine`, `SearchResult`/`Origin`, `IndexStatus`, `Config`).

## Global Constraints

**Platforms and products**
- macOS 14+ (SwiftUI, Swift 6, Xcode 16+). Windows 10 22H2+/11 x64 with WebView2 Evergreen. Linux x86_64 with WebKitGTK 4.1 (Ubuntu 22.04+, Arch). Windows/Linux arm64 are out of scope.
- Tauri never ships on macOS (the spike's WebKit web view alone used ~half the macOS budget). No Electron, Docker, Python runtime or resident LLM in any install.
- Release version `0.4.0`. Identifiers: macOS app `dev.furrowly.app` (`Furrowly.app`), core LaunchAgent label `dev.furrowly.core`, Tauri app `dev.furrowly.desktop` (binary `furrowly-desktop`), KRunner D-Bus name `dev.furrowly.KRunner`, URL scheme `furrowly://` (`furrowly://search?q=<q>`, `furrowly://read?url=<url>`), product name "Furrowly".

**Resource targets (measure, do not assume)**
- Core + native UI: 50–100 MB total. Idle core (while `serve` runs): 10–30 MB; none once it has exited. App startup (process start → search field visible) < 300 ms. Core startup (`serve` → first `hello` answered) < 300 ms.
- Memory is measured as: macOS `footprint` summed over the app and every process it spawns, plus the core; Windows Private Working Set summed over the app, its `msedgewebview2.exe` descendants and the core; Linux PSS (`/proc/<pid>/smaps_rollup`) summed over the app, `WebKitWebProcess`/`WebKitNetworkProcess` descendants and the core. Measure after 10 s idle with one result page shown.

**Core process (`furrowly serve`)**
- No always-on core and nothing started at login. `furrowly serve` is one per-user process serving the IPC socket/pipe and the loopback HTTP endpoint. A second `serve` finds the socket answering, prints `furrowly core already running` and exits 0; clients simply attach to the running instance through the socket.
- Started on demand: a client (app or launcher) that gets `Unavailable` runs `furrowly serve --detach` once per outage, then retries every 500 ms for 3 s. `--detach` asks the service manager when the core unit is installed (macOS `launchctl kickstart gui/<uid>/dev.furrowly.core`; Linux `systemctl --user start furrowly-core.service`), else spawns `furrowly serve` detached, and returns once `hello` succeeds or after 3 s.
- Browser search starts it too: on macOS the app registers the `dev.furrowly.core` LaunchAgent (Task 14) and on Linux `furrowly service install` writes `furrowly-core.socket` + `furrowly-core.service` user units (Task 7); both listen on `127.0.0.1:47615` and start `serve` on the first request, handing it the listener (`launch_activate_socket("http")` / `LISTEN_FDS`). Windows has no socket activation: the loopback endpoint answers only while `serve` runs (started by the app or a launcher).
- Idle exit: `SERVE_IDLE_TIMEOUT` = 10 minutes (600 s) with no open IPC connection, no IPC or HTTP request and no crawl tick in flight → exit 0. An open app keeps its connection, so the core lives as long as the app (or its tray icon).
- Crawling (Phase 2 single-writer rule): `serve` holds `<data_dir>/crawl.lock` for its lifetime and runs `Engine::crawl(RunMode::Background { max_runtime })` every `crawl.background_interval_mins`; the scheduled one-shot `furrowly crawl --background` (Phase 2 Task 13 units) finds the lock held and exits 0. If a one-shot run holds the lock when `serve` starts, `serve` skips ticks until `try_lock` succeeds. Scheduled units stay Phase 2's; this phase adds only the core's socket-activation units.

**Local IPC (API v1)**
- Transport: Unix domain socket on macOS/Linux, named pipe on Windows — both unreachable from the network or a web page by construction, carry OS-enforced per-user access control, and are native to Tokio, Network.framework, Node `net` and .NET.
- Socket path: macOS `<data_dir>/core.sock` (`~/Library/Application Support/dev.furrowly.furrowly/core.sock`); Linux `$XDG_RUNTIME_DIR/furrowly/core.sock`, else `<data_dir>/core.sock`; override `FURROWLY_SOCKET`. Parent dir mode `0700`, socket `0600`. Paths over 100 bytes are refused at startup with an error naming `FURROWLY_SOCKET`.
- Pipe name (Windows): `\\.\pipe\furrowly-core-<current user SID string>`. DACL grants only the current user SID; `reject_remote_clients`; `first_pipe_instance` on the first instance. Clients verify the server process's owner SID equals their own before sending anything.
- Peer check (Unix): drop any connection whose `peer_cred().uid()` differs from the server's effective uid, without a response.
- Framing: 4-byte big-endian unsigned length N, then N bytes of UTF-8 JSON. Max request frame 64 KiB (server closes after error `-32006`); max response frame 8 MiB (client treats larger as a protocol error).
- Envelope: JSON-RPC 2.0. Request `{"jsonrpc":"2.0","id":<u64>,"method":"<name>","params":{…}}`; response `{"jsonrpc":"2.0","id":<u64>,"result":…}` or `{"jsonrpc":"2.0","id":<u64>,"error":{"code":<i32>,"message":"…","data":…}}`. No notifications, no server push; clients poll.
- Error codes: `-32700` parse, `-32600` invalid request, `-32601` method not found, `-32602` invalid params, `-32603` internal, `-32001` unsupported version (`data: {"supported":[1]}`), `-32002` handshake required, `-32003` not found, `-32004` unavailable (feature not in this core), `-32005` busy, `-32006` frame too large, `-32007` upstream (network or provider failure).
- Handshake and version negotiation: the first request on a connection must be `hello {"client":"<name>/<version>","versions":[1]}`; the server answers `{"version":<highest common>,"server":"furrowly/<version>","capabilities":[…]}` or `-32001` and closes. Any other first method → `-32002` and close. Server supports `[1]`.
- Compatibility within v1: servers may add methods, optional params and result fields; clients ignore unknown fields and unknown enum values (render unknown `origin.kind` as its raw string). Removing or renaming anything requires v2.
- Concurrency: up to 8 in-flight requests per connection (9th → `-32005`), responses may arrive out of order (match by `id`), at most 16 connections, per-request timeout 30 s on both sides.
- Capabilities advertised: `pins`, `crawl_queue`, `resources_live` (Phase 2), each only when present. Apps hide UI for absent capabilities.

**Loopback HTTP**
- Bind `127.0.0.1:47615` only (port configurable as `http_port` in `furrowly.toml`, not in the UI; never any other address). If the port is taken, log, keep IPC running and report it in `resources.get`.
- Browser search engine URL template: `http://127.0.0.1:47615/search?q=%s` (Chrome/Edge/Brave/Arc); OpenSearch at `http://127.0.0.1:47615/opensearch.xml` with `template="http://127.0.0.1:47615/search?q={searchTerms}"` and suggestions `http://127.0.0.1:47615/suggest?q={searchTerms}` (Firefox).
- Host header must be exactly `127.0.0.1:<port>` or `localhost:<port>`, else `421`. Request body max 16 KiB (`413`).
- `GET /search` and `GET /read` execute only when `Sec-Fetch-Site` is `none`, `same-origin` or absent; otherwise they render a confirmation page and run nothing (no search, no history, no network).
- `/api/v1/*` requires `Authorization: Bearer <token>` (constant-time compare) and refuses any `Origin` that is `http(s)://` and not this server. Token: 32 random bytes, base64url without padding (43 chars), in `<data_dir>/http.token`, mode `0600`, rotatable. Cache-management actions are never exposed over HTTP.
- Every HTML response: `Content-Security-Policy: default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'`, `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, `Cache-Control: no-store`.

**Untrusted content**
- Page content is untrusted when rendered: no script execution anywhere. Raw HTML in Markdown is shown as text; links keep only `http`, `https`, `mailto`; images become their alt text; result and reader links carry `rel="noopener noreferrer nofollow"` (or open in the default browser natively). The readable view never triggers a fetch from a cross-site request.

**Settings defaults**
- Providers: DuckDuckGo on by default; optional SearXNG URL, Brave key, Tavily key. Chain order is fixed: SearXNG, Brave, Tavily, DuckDuckGo (each when enabled). No reordering UI.
- Storage budget options: 500 MB (default, `500_000_000`), 1 GB, 5 GB, 10 GB (decimal bytes). API accepts any value ≥ `50_000_000` (Phase 2 `Config::validate` minimum).
- `record_history = true` (search history, local only, newest 1,000 kept). `browsing_integration = false` (browser history indexing off by default). `http_enabled = true`, `http_port = 47615`.
- API keys never leave the core: `settings.get` returns `key_set: bool`, never the key. `furrowly.toml` is written atomically with mode `0600`.

**Shared UI copy** (SwiftUI, Tauri, HTTP page and launchers use the same strings)
- Modes: `hybrid` "Hybrid", `live` "Web", `local` "Local", `offline` "Offline". Default `hybrid`. Apps request `limit: 20`; launchers request `mode: "local"`, `limit: 8`, `record_history: false` while typing.
- Provenance label by `origin.kind`: `live` → `Live · <Provider>`; `local` → `Cached · <date>`; `both` → `Cached · <date> · also on <Provider>`; anything else → the raw kind. Provider names: `duckduckgo` DuckDuckGo, `searxng` SearXNG, `brave` Brave, `tavily` Tavily, else raw. Indicator badge: "Live" for `live`, "Cached" for `local`/`both`.
- `<date>` from `fetched_at` (unix seconds) vs now: < 60 s "just now"; < 1 h "N min ago"; < 24 h "N h ago"; < 7 days "N days ago" ("1 day ago" singular); else `d MMM yyyy` (e.g. "12 Mar 2026"). Missing → omit the date and its separator.
- Core unreachable: "Furrowly core isn't running." Version mismatch: "This app needs Furrowly core API v1; the running core supports v<list>."
- Dashboard polls `resources.get` every 2 s only while visible.

**Process**
- OpenCode tasks: the coordinator runs `opencode run -m "opencode-go/deepseek-v4.1-flash#max" "<the task text>"` from the repo root, reviews the diff, runs the checks below and commits. OpenCode never commits. Every task has a reviewer subagent (model in the Workers table).
- After every task, run the checks for what it touched, then `graphify update .`: Rust `cargo fmt --all && cargo clippy --all-targets -- -D warnings && cargo test --workspace`; Swift `swift test --package-path apps/macos/FurrowlyKit`; macOS app `cd apps/macos && xcodegen && xcodebuild -project Furrowly.xcodeproj -scheme Furrowly CODE_SIGNING_ALLOWED=NO build`; Tauri `cd apps/desktop && npm test && cargo clippy --manifest-path src-tauri/Cargo.toml -- -D warnings`.
- `apps/desktop/src-tauri` is excluded from the root Cargo workspace (it needs WebKitGTK/WebView2); it has its own `Cargo.lock` and a path dependency on `crates/furrowly-api`.

## Prerequisites the user supplies

- Apple Developer Program membership, a **Developer ID Application** certificate exported as `.p12` with its password, the Team ID, and an App Store Connect API key (key ID, issuer ID, `.p8`) for `notarytool`. Stored as secrets of a GitHub Environment named `release` with required reviewers: `APPLE_DEVELOPER_ID_P12_BASE64`, `APPLE_DEVELOPER_ID_P12_PASSWORD`, `APPLE_TEAM_ID`, `APPLE_NOTARY_KEY_ID`, `APPLE_NOTARY_ISSUER_ID`, `APPLE_NOTARY_KEY_P8_BASE64`. Without them Task 34 runs its unsigned dry run only.
- Optional Windows Authenticode signing (Azure Trusted Signing account: `AZURE_TENANT_ID`, `AZURE_CLIENT_ID`, `AZURE_CLIENT_SECRET`, endpoint, account and profile names). Without it Windows installers ship unsigned and SmartScreen warns.
- Publishing the GitHub Release (the release workflows create drafts), the winget-pkgs pull request, the AUR push (AUR account and SSH key), and any Raycast Store, Chrome Web Store or AMO listing. Agents prepare these; the user submits.
- A real Windows machine and a real Linux machine (or GPU-backed VMs) for the final memory measurement and install check; CI numbers are indicative only.

## Interfaces from Phases 2–3

| Interface (owning task) | Used by |
| --- | --- |
| `Engine::crawl(RunMode::Background { max_runtime })`, `CrawlReport` (Phase 2 Tasks 28–29); `crawl.lock` via `File::try_lock` (Phase 2 Task 31); `systemd_units`, `install`, `uninstall`, `status` in `crates/furrowly-cli/src/service.rs` (Phase 2 Task 13) | Task 7 |
| `ProcessSampler::new()`, `sample() -> (f64 /* CPU % */, u64 /* RSS MB */)` (Phase 2 Task 12); `Engine::crawl_status() -> CrawlSummary { frontier: FrontierStats { queued, due, leased, hosts }, .. }` (Phase 2 Task 29) | Task 7 (`resources.get`) |
| `Engine::crawl_queue(limit: usize) -> Vec<QueuedUrl { url, source, priority, added_at, leased, attempts }>` (Phase 2 Tasks 24, 29) | Task 7 (`crawl.queue`) |
| `Engine::pin(url: &str, pinned: bool) -> bool`, `Engine::pinned(limit: usize) -> Vec<DocRecord>`, `DocRecord.pinned` (Phase 2 Tasks 2, 29) | Tasks 1, 7 |
| `Engine::approved_domains() -> Vec<ApprovedDomain { domain, max_pages, max_depth }>`, `Engine::index_domain(domain, None, None)`, `Engine::remove_domain(domain) -> bool` (Phase 2 Tasks 24, 29) | Tasks 2, 3, 7 (`crawl_allowlist`) |
| `Engine::domains(limit, offset) -> Vec<DomainStats { host, documents, bytes, last_fetched, .. }>`; `Store::doc_by_url`, `markdown`, `delete_doc` (Phase 2 Tasks 2, 29) | Tasks 1, 7 |
| `apply_ranking` in `Engine::search` (Phase 2 Tasks 15, 30); `Config::validate` budget minimum `50_000_000` and `config_dir()` (Phase 2 Task 1) | Tasks 2, 3 |
| Schema chain `migrate` in `schema.rs`: Phase 2 steps 1–3, Phase 3 step 4; this phase adds step 5 | Task 3 |

Phase 3 adds no search origin (`search_docs` is a separate MCP path), so `OriginDto` has no `docs` kind; any future kind renders raw.

## Review Focus

1. **The core is not running, restarts, or dies mid-request** (socket missing, `ECONNREFUSED`, broken pipe) → apps show "Furrowly core isn't running.", keep the UI responsive, reconnect with back-off 0.5 s → 5 s, and fail in-flight calls with a visible error instead of hanging. Owned by Task 8 (`reconnects_after_server_restart`) and Task 13 (`reconnectsAfterCoreRestart`).
2. **App and core versions differ** (Homebrew core older than the app, a future core adds an `origin.kind` or fields) → unknown fields and kinds are ignored or shown raw; no common version gives the mismatch message, never a decode crash. Owned by Task 4 (`search.response.future.json` fixture), Task 12 (`decodesFutureFieldsAndUnknownOrigin`), Task 26 (`unknown_origin_shows_raw_kind`).
3. **Hostile page content in the readable view** (`<script>`, `javascript:`/`data:` links, attribute-breaking URLs, raw HTML, a 20 MB page) → nothing executes, bad links are dropped, output is capped. Owned by Task 10 (`raw_html_is_escaped`, `attribute_injection_escaped`, `output_capped`), Task 17 (`dropsJavascriptLinks`), Task 27 (`reader_never_inserts_unsanitized_html`).
4. **A web page or rebinding attack hits the loopback server** (`<img src="http://127.0.0.1:47615/search?q=…">`, `Host: evil.example`, cross-site POST) → no search runs, no history is written, no network call, API calls without the token fail. Owned by Task 9 (`rejects_foreign_host_header`, `api_rejects_web_origin_even_with_token`) and Task 11 (`cross_site_search_is_not_executed`).
5. **Port 47615 is taken, a second core starts, or a crash left a stale socket** → IPC still works and the dashboard shows the HTTP error; the second `serve` exits 0 with "already running" (so a socket-activated or client-started duplicate never fights the running one); a stale socket is replaced. Owned by Task 6 (`stale_socket_is_replaced`, `second_listener_gets_already_running`), Task 7 (`already_running_exits_zero`, `exits_after_idle`) and Task 9 (`port_in_use_reports_error_not_panic`).

---

## File Structure

```text
Cargo.toml                                   + members furrowly-api, furrowly-http, furrowly-krunner; exclude apps/desktop/src-tauri
crates/furrowly-core/src/
  engine.rs                                  + cached_page, clear_cache, feedback, history, settings (Tasks 1, 3)
  store.rs                                   + delete_documents, feedback/history queries (Tasks 1, 3)
  schema.rs                                  + migration step 5: feedback, history (Task 3)
  merge.rs                                   + SearchResult.vote, apply_feedback (Task 3)
  settings.rs                                SettingsPatch, ProviderPatch, Config::apply/save (Task 2)
  render.rs                                  markdown_to_safe_html (Task 10)
crates/furrowly-api/
  src/proto.rs                               DTOs, method names, error codes (Task 4)
  src/codec.rs, src/session.rs               framing, handshake, in-flight limits (Task 5)
  src/transport/{mod,unix,windows}.rs        listeners, peer checks, connect (Task 6)
  src/token.rs                               HTTP token file (Task 6)
  src/dispatch.rs                            method → Engine (Task 7)
  src/client.rs                              async Rust client (Task 8)
  tests/fixtures/v1/*.json                   golden request/response fixtures shared with Swift and JS tests
  tests/{contract,session,transport,client}.rs
crates/furrowly-http/
  src/lib.rs, src/guard.rs                   server, Host/Origin/Sec-Fetch-Site/token guard (Task 9)
  src/pages.rs, templates/*.html, static/style.css   search/read/opensearch/suggest/feedback (Task 11)
crates/furrowly-cli/src/serve.rs             `furrowly serve [--detach]`: IPC (Task 7) and HTTP (Task 9) listeners, idle exit, crawl ticks
crates/furrowly-cli/src/service.rs           (Phase 2 Task 13) + Linux core socket units (Task 7)
crates/furrowly-krunner/                     KRunner D-Bus runner (Task 31)
apps/macos/
  project.yml                                XcodeGen spec (Task 14)
  Furrowly/                                  App, Views, Intents, LaunchAgent plist (Tasks 14, 16, 18–22)
  FurrowlyKit/                               SwiftPM: DTOs, CoreClient, view models, MarkdownBlocks (+ Tests)
apps/desktop/                                Tauri app, moved from furrowly-tauri-spike/ (Tasks 25–29)
apps/raycast/                                Raycast extension (Task 23)
apps/powertoys/                              PowerToys Run plugin (Task 30)
extensions/browser/                          MV3 extension for Chrome and Firefox (Task 32)
packaging/{homebrew,winget,scoop,aur,linux}/ manifest templates and desktop files (Tasks 31, 36–38)
scripts/                                     measure-ui-memory.*, bench-desktop.*, macos/*.sh, render-manifest.sh
.github/workflows/                           ci.yml (+jobs), measure-ui.yml, release-macos.yml, release-desktop.yml, verify-*.yml
docs/benchmarks/{tauri-memory,phase-4}.md
```

## Execution Order

| Wave | Tasks (parallel within a wave) |
| --- | --- |
| 1 | 1, 2, 4, 10, 24 |
| 2 | 3, 5, 12 |
| 3 | 6 |
| 4 | 7, 8, 13, 23 |
| 5 | 9, 14, 15, 17, 25, 30, 31 |
| 6 | 11, 16, 18, 19, 20, 21, 22, 26, 27, 28, 29, 32 |
| 7 | 33, 34, 35 |
| 8 | 36, 37, 38, 39 |

Wave 6 Swift tasks 18 and 22 both touch `FurrowlyApp.swift`; the coordinator merges them one after the other.

**Gate:** Task 24 decides whether Tasks 25–29, 35 and 37–38 proceed on each of Windows and Linux. A HARD FAIL on a platform stops that platform's Tauri tasks and goes to the user with the numbers.

## Workers

| Task | Worker | Reviewer |
| --- | --- | --- |
| 1 Core: cached pages, cache clearing, offline | OpenCode `#max` | Sonnet |
| 2 Core: settings persistence | OpenCode `#max` | Sonnet |
| 3 Core: feedback ranking and history | Sonnet | Sonnet |
| 4 API protocol types and fixtures | OpenCode `#max` | Sonnet |
| 5 API framing and session | Opus | Opus |
| 6 API transports and client authentication | Opus | Opus |
| 7 API dispatcher and `furrowly serve` | Sonnet | Opus |
| 8 Rust API client | Sonnet | Sonnet |
| 9 Loopback HTTP server and guard | Opus | Opus |
| 10 Safe Markdown renderer | Sonnet | Opus |
| 11 Browser search pages | OpenCode `#max` | Sonnet |
| 12 FurrowlyKit DTOs | OpenCode `#max` | Haiku |
| 13 FurrowlyKit CoreClient | Sonnet | Sonnet |
| 14 macOS app scaffold | OpenCode `#max` | Sonnet |
| 15 SearchViewModel | Sonnet | Sonnet |
| 16 Search view and result card | OpenCode `#max` | Haiku |
| 17 Reader model and Markdown blocks | Sonnet | Sonnet |
| 18 Reader view | OpenCode `#max` | Haiku |
| 19 Settings (macOS) | OpenCode `#max` | Sonnet |
| 20 Index management (macOS) | OpenCode `#max` | Haiku |
| 21 Resource dashboard (macOS) | OpenCode `#max` | Haiku |
| 22 Spotlight App Intent and URL routing | OpenCode `#max` | Haiku |
| 23 Raycast extension | OpenCode `#max` | Haiku |
| 24 Tauri memory gate | OpenCode `#max` (scripts), coordinator runs | Sonnet |
| 25 Tauri app shell | Sonnet | Sonnet |
| 26 Tauri search view | OpenCode `#max` | Haiku |
| 27 Tauri reader view | OpenCode `#max` | Sonnet |
| 28 Tauri settings view | OpenCode `#max` | Haiku |
| 29 Tauri index and dashboard views | OpenCode `#max` | Haiku |
| 30 PowerToys Run plugin | OpenCode `#max` | Sonnet |
| 31 KRunner runner | OpenCode `#max` | Haiku |
| 32 Browser extension | OpenCode `#max` | Sonnet |
| 33 CI jobs for apps | OpenCode `#max` | Haiku |
| 34 macOS signing and notarization | Opus | Opus |
| 35 Windows and Linux release bundles | OpenCode `#max` | Sonnet |
| 36 Homebrew cask | OpenCode `#max` | Haiku |
| 37 winget and Scoop | OpenCode `#max` | Haiku |
| 38 AUR, AppImage and .deb verification | OpenCode `#max` | Haiku |
| 39 Phase 4 benchmarks | OpenCode `#max` (scripts), coordinator runs | Sonnet |

Totals: 39 tasks — OpenCode 27, Sonnet 8, Opus 4.

---

## Core additions

### Task 1: Cached pages, cache clearing and offline mode

**Files:**
- Modify: `crates/furrowly-core/src/store.rs`, `crates/furrowly-core/src/engine.rs`
- Test: inline store tests; `crates/furrowly-core/tests/engine.rs`

**Interfaces:**
- Consumes: `Store`, `Engine`, `canonicalize`, `FetchOutput`, `IndexOutcome` (Phase 1); `Store::doc_by_url`, `markdown`, `delete_doc`, `DocRecord.pinned`, `Engine::pin`, `Engine::domains` (Phase 2 Tasks 2, 29 — domain summaries come from `Engine::domains(limit, offset)`, not from this task).
- Produces:
  - `Mode::Offline` (new variant; `Engine::search` treats it exactly like `Local`)
  - `pub enum ClearScope { All, Domain(String) }`; `pub fn Store::delete_documents(&mut self, scope: &ClearScope) -> Result<u64, StoreError>` (returns documents removed)
  - `pub async fn Engine::cached_page(&self, url: &str) -> Result<Option<FetchOutput>, EngineError>` (canonicalize → `doc_by_url` → `markdown` → `touch`); `pub async fn Engine::clear_cache(&self, scope: ClearScope) -> Result<u64, EngineError>`

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn cached_page_by_canonical_url() { /* index https://a.com/x; cached_page("https://A.com/x?utm_source=y") → Some, title matches */ }
#[tokio::test] async fn cached_page_missing_is_none() {}
#[test] fn clear_domain_removes_only_that_host() { /* a.com docs gone with their passages and FTS rows; b.org search still finds its doc */ }
#[test] fn clear_all_empties_index() { /* status().documents == 0, passages == 0 */ }
#[test] fn clear_all_keeps_pinned_documents() { /* Phase 2 set_pinned(url, true) → doc survives clear All */ }
#[tokio::test] async fn offline_mode_makes_no_network_call() { /* wiremock DDG expects 0 calls */ }
#[tokio::test] async fn cached_page_touches_document() { /* last_accessed updated */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core store engine`. Expected: FAIL.
- [ ] **Step 3:** Implement. No schema change. `delete_documents` selects unpinned document ids (pinned documents are skipped), calls Phase 2 `delete_doc` for each in one transaction (passages, FTS rows, snapshots, frontier row), then runs `PRAGMA incremental_vacuum`. Domain match is exact host equality. Unlike Phase 2 `forget(Domain)`, clearing keeps the domain's crawl approval.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): cached pages, cache clearing and offline mode`.

### Task 2: Settings persistence

**Files:**
- Create: `crates/furrowly-core/src/settings.rs` (inline tests)
- Modify: `crates/furrowly-core/src/config.rs`, `crates/furrowly-core/src/lib.rs`

**Interfaces:**
- Consumes: `Config`, `ProviderConfig` (Phase 1); `config_dir()`, `Config::validate` (Phase 2 Task 1). The crawl allowlist is Phase 2's approved-domain table, not a config field; `Engine::update_settings` (Task 3) applies it.
- Produces:
  - New `Config` fields with `#[serde(default)]`: `record_history: bool` (true), `browsing_integration: bool` (false), `http_enabled: bool` (true), `http_port: u16` (47615)
  - `pub fn Config::default_path() -> PathBuf` (= Phase 2 `config_dir().join("furrowly.toml")`, the path `load(None)` reads); `pub fn Config::save(&self, path: &Path) -> Result<(), ConfigError>`
  - `pub struct SettingsPatch { pub providers: Option<Vec<ProviderPatch>>, pub storage_budget_bytes: Option<u64>, pub crawl_allowlist: Option<Vec<String>>, pub record_history: Option<bool>, pub browsing_integration: Option<bool>, pub http_enabled: Option<bool> }` (serde, all fields default `None`)
  - `pub enum ProviderPatch { DuckDuckGo, Searxng { base_url: String }, Brave { api_key: Option<String> }, Tavily { api_key: Option<String> } }` (`#[serde(tag = "type", rename_all = "lowercase")]`; `api_key: None` keeps the stored key)
  - `pub fn Config::apply(&self, patch: &SettingsPatch) -> Result<Config, SettingsError>` (pure; validates `crawl_allowlist` with `normalize_domain` but does not store it)
  - `pub fn normalize_domain(s: &str) -> Result<String, SettingsError>` (trim, lowercase; a scheme, path or empty string → `InvalidDomain`)
  - `pub enum SettingsError { InvalidBudget(u64), InvalidUrl(String), NoProviders, MissingKey(&'static str), InvalidDomain(String) }`
  - `pub const BUDGET_OPTIONS: [u64; 4] = [500_000_000, 1_000_000_000, 5_000_000_000, 10_000_000_000];`

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn new_defaults() { let c = Config::default(); assert!(c.record_history); assert!(!c.browsing_integration); assert!(c.http_enabled); assert_eq!(c.http_port, 47615); }
#[test] fn providers_are_ordered_searxng_brave_tavily_ddg() { /* patch lists DuckDuckGo, Tavily{key}, Searxng → stored order Searxng, Tavily, DuckDuckGo */ }
#[test] fn brave_without_key_keeps_existing_key() { /* config has Brave{"k1"}; patch Brave{api_key: None} → Brave{"k1"} */ }
#[test] fn brave_without_any_key_errors() { assert!(matches!(c.apply(&p), Err(SettingsError::MissingKey("brave")))); }
#[test] fn budget_below_50mb_rejected() { /* 49_999_999 → InvalidBudget */ }
#[test] fn searxng_url_must_be_http() { /* "ftp://x" → InvalidUrl */ }
#[test] fn empty_providers_rejected() { /* Some(vec![]) → NoProviders */ }
#[test] fn allowlist_normalized() { /* " Docs.RS " → "docs.rs"; "https://a.com/x" → InvalidDomain */ }
#[test] fn save_then_load_roundtrip() { /* tempdir; save; load → equal */ }
#[cfg(unix)] #[test] fn saved_file_is_0600() {}
#[test] fn save_is_atomic() { /* existing file + save → no "*.tmp" left behind, content replaced */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core settings`. Expected: FAIL.
- [ ] **Step 3:** Implement. `save` writes `<path>.tmp` (created with mode `0600` on Unix), fsyncs, renames over `path`, creating the parent dir if missing. `apply` clones, applies each `Some`, sorts providers into the fixed order, validates.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): settings patches and atomic config save`.

### Task 3: Feedback ranking, search history and live settings

**Files:**
- Modify: `crates/furrowly-core/src/schema.rs` (migration step 5), `crates/furrowly-core/src/store.rs` (queries), `crates/furrowly-core/src/merge.rs`, `crates/furrowly-core/src/engine.rs`
- Test: inline tests; `crates/furrowly-core/tests/engine.rs`

**Interfaces:**
- Consumes: `SettingsPatch`, `Config::apply`, `Config::save`, `normalize_domain` (Task 2); `rrf_merge`, `SearchResult`, `RRF_K` (Phase 1); `apply_ranking` (Phase 2 Task 15), `approved_domains`, `index_domain`, `remove_domain` (Phase 2 Task 29); `migrate` chain (Phase 2 Task 2, Phase 3 Task 4).
- Produces:
  - `pub enum Vote { Up, Down }` (serde lowercase); `SearchResult` gains `pub vote: Option<Vote>` (`rrf_merge` sets `None`)
  - `pub fn normalize_query(q: &str) -> String` (trim, lowercase, collapse whitespace)
  - `pub struct FeedbackVotes { pub exact: HashMap<String, i32>, pub other: HashMap<String, i32> }` (keys are canonical URL strings)
  - `Store::set_vote(&mut self, query: &str, url: &Url, vote: Option<Vote>) -> Result<(), StoreError>`; `Store::votes_for(&self, query: &str, urls: &[Url]) -> Result<FeedbackVotes, StoreError>`; `Store::reset_feedback(&mut self) -> Result<(), StoreError>`
  - `pub struct HistoryEntry { pub query: String, pub mode: String, pub at: i64 }`; `Store::record_history(&mut self, query: &str, mode: &str, at: i64)`; `Store::history(&self, prefix: &str, limit: usize) -> Result<Vec<HistoryEntry>, StoreError>`; `Store::clear_history(&mut self)`
  - `pub fn apply_feedback(results: Vec<SearchResult>, votes: &FeedbackVotes) -> Vec<SearchResult>`; constants `EXACT_VOTE_WEIGHT = 0.008`, `OTHER_VOTE_WEIGHT = 0.0004`, `OTHER_VOTE_CAP = 2`
  - `Engine`: `set_vote(&self, query: &str, url: &str, vote: Option<Vote>)`, `reset_feedback()`, `record_search(&self, query: &str, mode: Mode)` (no-op when `record_history` is off), `history(prefix: &str, limit: usize) -> Vec<HistoryEntry>`, `clear_history()`, `settings(&self) -> Config`, `update_settings(&self, patch: &SettingsPatch) -> Result<Config, EngineError>` (when `crawl_allowlist` is `Some`, newly listed domains → `index_domain(d, None, None)`, dropped ones → `remove_domain(d)`). `Engine::search` applies feedback last in every mode: `rrf_merge(.., limit * 2)` → `apply_ranking(.., limit)` (Phase 2 Task 30) → `apply_feedback`.

Migration step 5, appended to the `migrate` chain in `schema.rs` (`user_version` 4 → 5). Phase 5 Task 11 reads `feedback` with exactly these columns:

```sql
CREATE TABLE feedback (url TEXT NOT NULL, query_norm TEXT NOT NULL, vote INTEGER NOT NULL CHECK (vote IN (-1, 1)),
  at INTEGER NOT NULL, PRIMARY KEY (url, query_norm));
CREATE TABLE history (id INTEGER PRIMARY KEY, query TEXT NOT NULL, mode TEXT NOT NULL, at INTEGER NOT NULL);
PRAGMA user_version = 5;
```

Ranking (not determined by the signature):

```text
for each result at 1-based position r:
  base  = 1 / (RRF_K + r)
  adj   = EXACT_VOTE_WEIGHT * exact[url]                      // exact ∈ {-1, 0, 1}
        + OTHER_VOTE_WEIGHT * clamp(other[url], -OTHER_VOTE_CAP, OTHER_VOTE_CAP)   // net of votes under other queries
  score = base + adj
stable sort by score descending; set result.vote from exact[url]
```

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn exact_upvote_moves_to_top() { /* 20 results, exact +1 on #20 → it is first */ }
#[test] fn exact_downvote_moves_below_unvoted() { /* exact -1 on #1 of 20 → it is last */ }
#[test] fn other_query_votes_nudge_three_places() { /* other = +5 (capped to 2) on #8 → index 4 */ }
#[test] fn vote_none_clears_row() { /* set Up then None → votes_for empty */ }
#[test] fn votes_keyed_by_normalized_query() { /* vote under "  Rust  Async" counts as exact for "rust async" */ }
#[test] fn history_distinct_newest_first_by_prefix() { /* "rust", "ruby", "rust" → history("ru", 10) == ["rust", "ruby"] */ }
#[test] fn history_keeps_newest_1000() { /* 1,005 records → 1,000 rows, oldest 5 gone */ }
#[tokio::test] async fn record_search_respects_setting() { /* record_history false → history empty */ }
#[tokio::test] async fn update_settings_persists_and_rebuilds_providers() { /* patch providers [Searxng{wiremock}] → next Live search hits wiremock; config file on disk updated */ }
#[tokio::test] async fn update_settings_budget_enforces_immediately() { /* smaller budget → status().db_bytes ≤ new budget or over_budget reported */ }
#[test] fn migration_from_previous_version() { /* open a DB at user_version 4 → tables exist, user_version 5, data kept */ }
#[tokio::test] async fn update_settings_allowlist_approves_and_removes_domains() { /* [a.com] then [b.org] → approved_domains == [b.org], a.com documents kept */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core`. Expected: the new tests FAIL.
- [ ] **Step 3:** Implement the migration, store queries and `apply_feedback`. In `Engine`, hold config and the provider chain as `std::sync::RwLock<Arc<Config>>` and `RwLock<Arc<ProviderChain>>`; `update_settings` = `apply` → `save(Config::default_path())` (or the path the engine was opened with) → apply `crawl_allowlist` → swap both → `enforce_budget`. History trimming runs inside `record_history`'s transaction.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): local feedback ranking, search history and live settings`.

### Task 10: Safe Markdown → HTML renderer

**Files:**
- Create: `crates/furrowly-core/src/render.rs` (inline tests)
- Modify: `crates/furrowly-core/Cargo.toml` (`pulldown-cmark`, `pulldown-cmark-escape`)

**Interfaces:**
- Produces: `pub fn markdown_to_safe_html(md: &str) -> String`; `pub const MAX_RENDER_INPUT: usize = 2 * 1024 * 1024;`

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn raw_html_is_escaped() { let h = markdown_to_safe_html("<script>alert(1)</script>\n\n<b onclick=x>hi</b>"); assert!(!h.contains("<script")); assert!(!h.contains("<b ")); assert!(h.contains("&lt;script&gt;")); }
#[test] fn javascript_links_dropped() { let h = markdown_to_safe_html("[x](javascript:alert(1))"); assert!(!h.contains("href")); assert!(h.contains("x")); }
#[test] fn data_file_and_relative_links_dropped() { for u in ["data:text/html,x", "file:///etc/passwd", "/relative", "vbscript:x"] { assert!(!markdown_to_safe_html(&format!("[x]({u})")).contains("href")); } }
#[test] fn http_links_get_safe_rel() { assert!(markdown_to_safe_html("[a](https://a.com/)").contains(r#"<a href="https://a.com/" rel="noopener noreferrer nofollow">"#)); }
#[test] fn mailto_allowed() {}
#[test] fn images_become_alt_text() { let h = markdown_to_safe_html("![a cat](https://x/y.png)"); assert!(!h.contains("<img")); assert!(h.contains("a cat")); }
#[test] fn attribute_injection_escaped() { let h = markdown_to_safe_html(r#"[x](<https://a.com/"onmouseover="alert(1)>)"#); assert!(!h.contains(r#"" onmouseover"#)); assert!(!h.contains(r#""onmouseover"#)); }
#[test] fn tables_code_and_lists_render() { /* <table>, <pre><code>, <ul> present */ }
#[test] fn output_capped() { let h = markdown_to_safe_html(&"word ".repeat(1_000_000)); assert!(h.len() < 3 * 1024 * 1024); assert!(h.ends_with("<p><em>Truncated.</em></p>\n")); }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-core render`. Expected: FAIL.
- [ ] **Step 3:** Implement: truncate input at `MAX_RENDER_INPUT` on a char boundary; parse with tables and strikethrough; map `Html`/`InlineHtml` events to `Text`; replace images with their alt text; emit links yourself as `Html` events only for `http`/`https`/`mailto` (href through `escape_href` then `escape_html`), otherwise emit only the link text; render with `pulldown_cmark::html::push_html`; append the truncation paragraph when truncated.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(core): safe Markdown to HTML renderer for untrusted pages`.

## Local API (`furrowly-api`)

### Task 4: Protocol types and golden fixtures

**Files:**
- Create: `crates/furrowly-api/Cargo.toml`, `crates/furrowly-api/src/lib.rs`, `crates/furrowly-api/src/proto.rs`, `crates/furrowly-api/tests/contract.rs`, `crates/furrowly-api/tests/fixtures/v1/*.json`
- Modify: root `Cargo.toml` (add member)

**Interfaces:**
- Produces (all `Serialize + Deserialize`, snake_case fields, unknown fields ignored on input):
  - Envelope: `Request { jsonrpc: String, id: u64, method: String, params: Value }`, `Response { jsonrpc: String, id: u64, result: Option<Value>, error: Option<RpcError> }`, `RpcError { code: i32, message: String, data: Option<Value> }`; `pub mod code { pub const PARSE: i32 = -32700; … pub const UPSTREAM: i32 = -32007; }` with every code in Global Constraints; `pub const API_VERSIONS: &[u32] = &[1];`
  - Methods (`pub mod method` string constants) with params → result:

| Method | Params (defaults, caps) | Result |
| --- | --- | --- |
| `hello` | `HelloParams { client: String, versions: Vec<u32> }` | `HelloResult { version: u32, server: String, capabilities: Vec<String> }` |
| `search` | `SearchParams { query, mode: ApiMode = hybrid, limit: u32 = 20 (≤ 50), record_history: bool = true }` | `SearchResponseDto { results: Vec<SearchResultDto>, notices: Vec<String> }` |
| `page.get` | `PageParams { url, cache_only: bool = false, index: bool = true, format: PageFormat = markdown }` | `PageDto { url, title, markdown, html: Option<String>, fetched_at: i64, source: PageSource /* cache, live */, indexed: IndexOutcomeDto, truncated: bool }` |
| `index.add` | `UrlParams { url }` | `IndexOutcomeDto { outcome: "indexed" \| "skipped" \| "disabled", reason: Option<String> }` |
| `index.status` | `{}` | `IndexStatusDto { documents, passages, db_bytes, budget_bytes }` |
| `index.domains` | `DomainsParams { limit: u32 = 100 (≤ 1000), offset: u32 = 0 }` | `Vec<DomainDto { domain, documents, bytes, last_fetched }>` |
| `index.clear` | `ClearParams` = `{"scope":"all"}` or `{"scope":"domain","domain":"…"}` | `ClearResultDto { removed_documents: u64 }` |
| `feedback.set` | `FeedbackParams { query, url, vote: Option<Vote> }` (`null` clears) | `{}` |
| `feedback.reset` | `{}` | `{}` |
| `history.list` | `HistoryParams { prefix: String = "", limit: u32 = 10 (≤ 100) }` | `Vec<HistoryEntryDto { query, mode, at }>` |
| `history.clear` | `{}` | `{}` |
| `settings.get` | `{}` | `SettingsDto { providers: Vec<ProviderDto>, storage_budget_bytes, budget_options: Vec<u64>, crawl_allowlist, record_history, browsing_integration, http_enabled, http_port }` |
| `settings.update` | `SettingsPatchDto` (same JSON shape as Task 2's `SettingsPatch`, defined here so this task does not depend on Task 2) | `SettingsDto` |
| `http.token` / `http.rotate_token` | `{}` | `TokenDto { token }` |
| `resources.get` | `{}` | `ResourcesDto { core_rss_bytes: Option<u64>, core_cpu_percent: Option<f32>, active_workers: Option<u32>, crawl_queue_len: Option<u64>, storage_bytes, storage_budget_bytes, documents, http: HttpStatusDto { listening: bool, port: u16, error: Option<String> } }` |
| `pins.list` / `pins.add` / `pins.remove` | `{}` / `UrlParams` / `UrlParams` | `Vec<PinDto { url, title, fetched_at }>` / `{}` / `{}` |
| `crawl.queue` | `QueueParams { limit: u32 = 20 (≤ 200) }` | `Vec<QueueItemDto { url, state: "queued" \| "running" \| "failed", enqueued_at }>` |

  - `SearchResultDto { url, title, snippet, origin: OriginDto, fetched_at: Option<i64>, vote: Option<Vote> }`; `OriginDto` = `#[serde(tag = "kind", rename_all = "lowercase")] enum { Live { provider: String }, Local, Both { provider: String } }`; `ApiMode { Hybrid, Live, Local, Offline }`; `ProviderDto` = `{"type":"duckduckgo"}`, `{"type":"searxng","base_url":…}`, `{"type":"brave","key_set":true}`, `{"type":"tavily","key_set":true}`
  - No conversions from core types here (they change in Tasks 1–3 in parallel); Task 7 adds them.
  - Fixtures: for every method `<method>.request.json` and `<method>.response.json`, plus `error.unsupported_version.json`, `error.handshake_required.json` and `search.response.future.json` (extra top-level and per-result fields, `"origin":{"kind":"future","x":1}`). Swift (Task 12) and JS (Tasks 23, 26) tests read these same files.

- [ ] **Step 1: Write the failing tests** in `tests/contract.rs`

```rust
#[test] fn every_request_fixture_roundtrips() { /* for each *.request.json: Request parses; params parse into that method's params type; re-serialized params == fixture params (serde_json::Value equality after filling defaults) */ }
#[test] fn every_response_fixture_parses() { /* for each *.response.json: result parses into the method's result type */ }
#[test] fn defaults_and_caps_are_declared() { let p: SearchParams = serde_json::from_str(r#"{"query":"x"}"#).unwrap(); assert_eq!(p.limit, 20); assert_eq!(p.mode, ApiMode::Hybrid); assert!(p.record_history); }
#[test] fn provider_dto_has_no_key_field() { /* ProviderDto::Brave { key_set: true } → {"type":"brave","key_set":true} */ }
#[test] fn origin_serializes_with_kind_tag() { /* Live{duckduckgo} → {"kind":"live","provider":"duckduckgo"} */ }
#[test] fn fixture_methods_cover_method_table() { /* the set of fixture method names == the set of method constants */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-api --test contract`. Expected: FAIL.
- [ ] **Step 3:** Implement `proto.rs` and write the fixtures with realistic values (one result per origin kind in `search.response.json`).
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(api): v1 protocol types and golden fixtures`.

### Task 5: Framing codec and session handshake

**Files:**
- Create: `crates/furrowly-api/src/codec.rs`, `crates/furrowly-api/src/session.rs`, `crates/furrowly-api/tests/session.rs`

**Interfaces:**
- Consumes: envelope types and codes (Task 4).
- Produces:
  - `pub async fn read_frame<R: AsyncRead + Unpin>(r: &mut R, max: usize) -> Result<Option<Vec<u8>>, FrameError>` (`None` on clean EOF at a frame boundary); `pub async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, payload: &[u8]) -> Result<(), FrameError>`; `pub enum FrameError { TooLarge(usize), Truncated, Io(std::io::Error) }`
  - Constants: `MAX_REQUEST_FRAME = 64 * 1024`, `MAX_RESPONSE_FRAME = 8 * 1024 * 1024`, `MAX_INFLIGHT = 8`, `REQUEST_TIMEOUT = Duration::from_secs(30)`
  - `pub trait Handler: Send + Sync + 'static { fn handle(&self, method: &str, params: Value) -> impl Future<Output = Result<Value, RpcError>> + Send; fn capabilities(&self) -> Vec<String>; }`
  - `pub async fn serve_connection<S: AsyncRead + AsyncWrite + Unpin + Send + 'static, H: Handler>(stream: S, handler: Arc<H>) -> Result<(), SessionError>`

- [ ] **Step 1: Write the failing tests** (in-memory `tokio::io::duplex`, a fake `Handler` with `echo`, `sleep_ms` and `big` methods)

```rust
#[tokio::test] async fn frame_roundtrip_and_clean_eof() {}
#[tokio::test] async fn oversize_length_rejected_before_allocation() { /* header 0xFFFF_FFFF → TooLarge, no 4 GiB allocation */ }
#[tokio::test] async fn truncated_frame_is_error() {}
#[tokio::test] async fn first_call_must_be_hello() { /* echo first → error -32002, connection closed */ }
#[tokio::test] async fn hello_picks_highest_common_version() { /* versions [1, 7] → version 1, capabilities from handler */ }
#[tokio::test] async fn no_common_version_closes() { /* versions [99] → -32001, data.supported == [1], then EOF */ }
#[tokio::test] async fn second_hello_is_invalid_request() { /* -32600, connection stays open */ }
#[tokio::test] async fn malformed_json_is_parse_error_and_session_survives() { /* -32700 with id 0, next valid request answered */ }
#[tokio::test] async fn request_frame_over_64k_errors_and_closes() { /* -32006 then EOF */ }
#[tokio::test] async fn pipelined_requests_matched_by_id() { /* sleep_ms 200 (id 1), echo (id 2) → id 2 answered first */ }
#[tokio::test] async fn ninth_inflight_is_busy() { /* 8 × sleep_ms 500 then echo → echo gets -32005 */ }
#[tokio::test] async fn handler_timeout_is_internal_error() { /* sleep_ms 31_000 with paused time → -32603 "timed out" */ }
#[tokio::test] async fn response_over_8mib_becomes_internal_error() { /* big → -32603, not a giant frame */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-api --test session`. Expected: FAIL.
- [ ] **Step 3:** Implement. Check the length header against `max` before allocating. The session splits the stream (`tokio::io::split`), runs handler futures in a `JoinSet` capped at `MAX_INFLIGHT`, and serializes writes through one writer task fed by an `mpsc` channel. `hello` is handled by the session, not the handler. No `unwrap` on input-derived data.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(api): length-prefixed JSON-RPC framing and versioned handshake`.

### Task 6: Transports and OS-level client authentication

**Files:**
- Create: `crates/furrowly-api/src/transport/mod.rs`, `transport/unix.rs`, `transport/windows.rs`, `crates/furrowly-api/src/token.rs`, `crates/furrowly-api/tests/transport.rs`

**Interfaces:**
- Consumes: `serve_connection`, `Handler` (Task 5); `Config.data_dir` (Phase 1).
- Produces:
  - `#[cfg(unix)] pub fn socket_path(data_dir: &Path) -> Result<PathBuf, ListenError>` (rules from Global Constraints); `#[cfg(windows)] pub fn pipe_name() -> Result<String, ListenError>`
  - `pub struct Activity { pub open_connections: AtomicUsize, pub last_request_ms: AtomicI64 }` (`Default`; `pub fn touch(&self)`), updated by `listen` on connect, disconnect and every request, and read by `furrowly serve` for its idle exit
  - `pub async fn listen<H: Handler>(data_dir: &Path, handler: Arc<H>, activity: Arc<Activity>, shutdown: CancellationToken) -> Result<(), ListenError>`; `pub enum ListenError { AlreadyRunning, PathTooLong(PathBuf), Io(std::io::Error) }`; `pub const MAX_CONNECTIONS: usize = 16;`
  - `pub async fn connect(data_dir: &Path) -> Result<Stream, ConnectError>` where `Stream: AsyncRead + AsyncWrite + Unpin + Send`; `pub enum ConnectError { NotRunning, WrongOwner, Io(std::io::Error) }`
  - `pub(crate) fn peer_allowed(peer_uid: u32, my_uid: u32) -> bool`; `#[cfg(windows)] pub(crate) fn owner_matches(server_sid: &str, my_sid: &str) -> bool`
  - `token::token_path(data_dir: &Path) -> PathBuf` (`<data_dir>/http.token`); `token::load_or_create(path: &Path) -> io::Result<String>`; `token::rotate(path: &Path) -> io::Result<String>`

- [ ] **Step 1: Write the failing tests**

```rust
#[cfg(unix)] #[tokio::test] async fn socket_and_dir_permissions() { /* dir 0o700, socket 0o600 */ }
#[cfg(unix)] #[tokio::test] async fn stale_socket_is_replaced() { /* leftover socket file with no listener → listen succeeds */ }
#[cfg(unix)] #[tokio::test] async fn second_listener_gets_already_running() {}
#[cfg(unix)] #[test] fn path_over_100_bytes_errors() { /* FURROWLY_SOCKET = 120-byte path → PathTooLong */ }
#[cfg(target_os = "linux")] #[test] fn uses_xdg_runtime_dir() {}
#[cfg(unix)] #[test] fn peer_uid_must_match() { assert!(peer_allowed(501, 501)); assert!(!peer_allowed(0, 501)); }
#[cfg(windows)] #[tokio::test] async fn pipe_dacl_grants_only_current_user() { /* GetSecurityInfo on the pipe → one allow ACE, current user SID */ }
#[cfg(windows)] #[tokio::test] async fn second_server_gets_already_running() {}
#[cfg(windows)] #[test] fn client_rejects_other_owner() { assert!(!owner_matches("S-1-5-21-1", "S-1-5-21-2")); }
#[tokio::test] async fn connect_when_not_running_is_not_running() {}
#[tokio::test] async fn seventeenth_connection_closed() {}
#[test] fn token_is_43_chars_and_stable() { /* load_or_create twice → same value, len 43, URL-safe alphabet */ }
#[test] fn rotate_changes_token() {}
#[cfg(unix)] #[test] fn token_file_is_0600() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-api --test transport`. Expected: FAIL.
- [ ] **Step 3:** Implement Unix: create the dir with `0700` (`DirBuilderExt::mode`), probe an existing socket with a connect (success → `AlreadyRunning`; refused → unlink), bind with umask so the socket is `0600`, check `peer_cred()` per accepted stream and drop mismatches silently.
- [ ] **Step 4:** Implement Windows with `tokio::net::windows::named_pipe::ServerOptions` (`first_pipe_instance(true)` for the first instance, `reject_remote_clients(true)`) and a security descriptor built from SDDL `D:P(A;;GA;;;<SID>)` via `ConvertStringSecurityDescriptorToSecurityDescriptorW`; the client calls `GetNamedPipeServerProcessId` → `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` → `OpenProcessToken` → `GetTokenInformation(TokenUser)` and compares SIDs before returning the stream. Access-denied on first-instance creation → `AlreadyRunning`.
- [ ] **Step 5:** Implement `token.rs` with `getrandom` (32 bytes) and `base64` URL-safe no-pad; write via a `0600` temp file + rename.
- [ ] **Step 6:** Run the tests on macOS and Linux locally and on Windows in CI. Expected: PASS.
- [ ] **Step 7:** Commit `feat(api): per-user socket and named pipe transports`.

### Task 7: Dispatcher, `furrowly serve` and contract tests

**Files:**
- Create: `crates/furrowly-api/src/dispatch.rs`, `crates/furrowly-api/tests/dispatch.rs`
- Create: `crates/furrowly-cli/src/serve.rs`, `crates/furrowly-cli/tests/serve.rs`
- Modify: `crates/furrowly-cli/src/main.rs` (`serve` subcommand), `crates/furrowly-cli/src/service.rs` (Phase 2 Task 13: core socket units), `crates/furrowly-cli/Cargo.toml`

**Interfaces:**
- Consumes: Tasks 1–6; `markdown_to_safe_html` (Task 10); Phase 2 `ProcessSampler`, `crawl_status`, `crawl_queue`, `pin`, `pinned`, `domains`, `approved_domains`, `crawl(RunMode::Background)`, `service.rs` generators (see "Interfaces from Phases 2–3").
- Produces:
  - `pub struct HttpStatus { pub listening: bool, pub port: u16, pub error: Option<String> }`
  - `pub struct ServerContext { pub engine: Arc<Engine>, pub data_dir: PathBuf, pub http_status: Arc<std::sync::RwLock<HttpStatus>>, pub token: Arc<std::sync::RwLock<String>>, pub activity: Arc<Activity>, pub sampler: Arc<std::sync::Mutex<ProcessSampler>> }`
  - `pub struct Dispatcher { ctx: ServerContext }` implementing `Handler`; `pub fn Dispatcher::new(ctx: ServerContext) -> Self`
  - `pub const MAX_PAGE_MARKDOWN: usize = 2 * 1024 * 1024;`
  - Conversions: `impl From<&SearchResult> for SearchResultDto`, `SettingsDto` from `&Config` plus `approved_domains()` names as `crawl_allowlist` (never copies keys; `budget_options` = `BUDGET_OPTIONS`), `impl From<ApiMode> for Mode`, `SettingsPatchDto` → `SettingsPatch` via `serde_json::to_value`/`from_value`; `DomainStats` → `DomainDto { domain: host, documents, bytes, last_fetched }`; `DocRecord` → `PinDto { url, title, fetched_at }`; `QueuedUrl` → `QueueItemDto { url, state: "running" if leased, else "failed" if attempts > 0, else "queued", enqueued_at: added_at }`
  - `resources.get`: `core_rss_bytes` / `core_cpu_percent` from `ctx.sampler.sample()` (MB × 1,048,576); `active_workers` = `crawl_status().frontier.leased` (fetches in flight); `crawl_queue_len` = `crawl_status().frontier.queued`. `pins.*` → `pinned(200)` / `pin(url, true)` / `pin(url, false)`; `index.domains` → `domains(limit, offset)`; `crawl.queue` → `crawl_queue(limit)`.
  - `crates/furrowly-cli/src/serve.rs`: `furrowly serve [--detach]`; `pub const SERVE_IDLE_TIMEOUT: Duration = Duration::from_secs(600);` (`FURROWLY_SERVE_IDLE_SECS` overrides, for tests). `serve` builds one `ServerContext`, starts `transport::listen(Dispatcher)` (Task 9 adds the HTTP listener to the same function), takes `crawl.lock` and runs the crawl tick, and exits 0 on idle — all per "Core process" in Global Constraints. `ListenError::AlreadyRunning` prints `furrowly core already running` and exits 0. `--detach` starts the core as described there and returns.
  - `service.rs` (Phase 2 Task 13) gains `pub fn systemd_core_units(exe: &Path, http_port: u16) -> (String, String)` (`furrowly-core.socket` with `ListenStream=127.0.0.1:<port>`, `furrowly-core.service` with `ExecStart="<exe>" serve`); on Linux `install` (signature unchanged; port from `Config::load(None)`) also writes them and runs `systemctl --user enable --now furrowly-core.socket`, `uninstall` removes them. macOS gets its core agent from the app (Task 14); Windows has none.

- [ ] **Step 1: Write the failing tests** (in-process: temp data dir, `Engine::open_with` against wiremock, `Dispatcher` driven through `serve_connection` over `duplex`)

```rust
#[tokio::test] async fn hello_then_index_status() {}
#[tokio::test] async fn unknown_method_is_32601() {}
#[tokio::test] async fn invalid_params_is_32602() { /* search {"query":1} */ }
#[tokio::test] async fn limits_clamped() { /* search limit 999 → ≤ 50 results, no error */ }
#[tokio::test] async fn search_records_history_only_when_asked() { /* record_history false → history.list empty */ }
#[tokio::test] async fn page_get_cache_only_missing_is_not_found() { /* -32003, wiremock 0 calls */ }
#[tokio::test] async fn page_get_html_is_sanitized() { /* indexed page whose markdown contains "<script>" → html has "&lt;script&gt;" */ }
#[tokio::test] async fn page_get_truncates_large_markdown() { /* 3 MiB markdown → len ≤ MAX_PAGE_MARKDOWN, truncated true */ }
#[tokio::test] async fn bad_url_is_invalid_params() { /* page.get "file:///etc/passwd" → -32602 "unsupported URL" */ }
#[tokio::test] async fn provider_failure_is_upstream_or_notice() { /* live search with DDG 403 → result with notices, not an error */ }
#[tokio::test] async fn settings_get_never_returns_keys() { /* update Brave key "secret-k" → settings.get JSON lacks "secret-k", key_set true */ }
#[tokio::test] async fn settings_update_validation_is_invalid_params() { /* budget 1 → -32602, message names the budget */ }
#[tokio::test] async fn index_clear_domain_removes_only_that_domain() {}
#[tokio::test] async fn feedback_set_changes_order() {}
#[tokio::test] async fn http_token_matches_token_file_and_rotates() {}
#[tokio::test] async fn resources_reports_http_status() { /* http_status error "port in use" → resources.get.http.error */ }
#[tokio::test] async fn absent_capability_is_unavailable() { /* if a Phase 2 capability is compiled out, its method → -32004 */ }
#[tokio::test] async fn responses_match_fixture_shapes() { /* for each response fixture, the live response has every key the fixture has */ }
// crates/furrowly-cli/tests/serve.rs (assert_cmd, temp FURROWLY_DATA_DIR)
#[test] fn already_running_exits_zero() { /* spawn `furrowly serve` twice with one FURROWLY_DATA_DIR → second exits 0 with the message */ }
#[test] fn exits_after_idle() { /* FURROWLY_SERVE_IDLE_SECS=1, no client → exits 0 within 3 s; with a client connected → still running after 3 s */ }
#[test] fn serve_holds_crawl_lock() { /* while serve runs, `furrowly crawl --background` exits 0 with "already running" */ }
#[test] fn detach_starts_core_and_returns() { /* `serve --detach` → returns 0; a client hello succeeds */ }
#[test] fn systemd_core_units_snapshot() { /* insta, exe /opt/furrowly/bin/furrowly, port 47615 */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-api --test dispatch` and `cargo test -p furrowly-cli --test serve`. Expected: FAIL.
- [ ] **Step 3:** Implement the dispatcher: parse params into Task 4 types (serde error → `-32602`), clamp caps, call the engine, map `EngineError` (bad URL → `-32602`, fetch/provider failure → `-32007`, store → `-32603`, missing cached page → `-32003`). `search` calls `Engine::record_search` when `record_history` is true. `page.get` with `format: html` fills `html` from `markdown_to_safe_html`. `http.rotate_token` writes the file and replaces `ctx.token`.
- [ ] **Step 4:** Implement `serve.rs` and the core units. Load or create the token at startup.
- [ ] **Step 5:** Run the tests. Expected: PASS.
- [ ] **Step 6:** Commit `feat(api): dispatcher and on-demand furrowly serve`.

### Task 8: Rust API client

**Files:**
- Create: `crates/furrowly-api/src/client.rs`, `crates/furrowly-api/tests/client.rs`

**Interfaces:**
- Consumes: `connect` (Task 6), codec and envelope (Tasks 4–5).
- Produces:
  - `pub struct Client` (cheap to clone; one connection, reconnects lazily); `pub fn Client::new(data_dir: PathBuf, client_name: &str) -> Client`; `pub fn with_timeout(self, t: Duration) -> Client`; `pub fn with_autostart(self, furrowly_exe: PathBuf) -> Client` (on `Unavailable`, runs `<exe> serve --detach` once per outage, then reconnects)
  - `pub async fn call<P: Serialize, R: DeserializeOwned>(&self, method: &str, params: &P) -> Result<R, ClientError>`; `pub async fn call_value(&self, method: &str, params: Value) -> Result<Value, ClientError>`; `pub async fn capabilities(&self) -> Result<Vec<String>, ClientError>`
  - `pub enum ClientError { Unavailable, Incompatible { supported: Vec<u32> }, Rpc(RpcError), Timeout, Protocol(String) }`

- [ ] **Step 1: Write the failing tests** (real `listen` + `Dispatcher` on a temp dir)

```rust
#[tokio::test] async fn first_call_performs_hello() {}
#[tokio::test] async fn concurrent_calls_matched_by_id() { /* 5 parallel calls → each gets its own result */ }
#[tokio::test] async fn unavailable_when_core_down() { /* no listener → Unavailable within 1 s */ }
#[tokio::test] async fn autostart_runs_serve_detach_once() { /* with_autostart(fake exe that records calls) → one invocation per outage */ }
#[tokio::test] async fn reconnects_after_server_restart() { /* call ok; stop listener; call → Unavailable; restart; call ok */ }
#[tokio::test] async fn incompatible_server_reports_versions() { /* test server answering -32001 supported [2] → Incompatible{supported:[2]} */ }
#[tokio::test] async fn timeout_is_reported() { /* with_timeout(100 ms) against a stalled server → Timeout */ }
#[tokio::test] async fn response_over_8mib_is_protocol_error() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-api --test client`. Expected: FAIL.
- [ ] **Step 3:** Implement: `Arc<tokio::sync::Mutex<Option<Conn>>>`; a `Conn` owns a reader task that routes responses to `oneshot` senders in a `HashMap<u64, Sender>`; any I/O error drops the `Conn` and fails pending calls with `Unavailable`; the next call reconnects and repeats `hello`.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(api): reconnecting async client`.

## Loopback HTTP (`furrowly-http`)

### Task 9: HTTP server and request guard

**Files:**
- Create: `crates/furrowly-http/Cargo.toml`, `src/lib.rs`, `src/guard.rs`, `src/api.rs`, `tests/guard.rs`
- Modify: root `Cargo.toml` (member); `crates/furrowly-cli/src/serve.rs` (spawn `furrowly_http::serve` with the shared `ServerContext` when `http_enabled`, passing the socket-activation listener when one was inherited; a bind failure is logged and IPC keeps running)

**Interfaces:**
- Consumes: `ServerContext`, `HttpStatus` (Task 7); `Engine::index_url`, `Engine::settings` (Phase 1, Task 3).
- Produces:
  - `pub async fn serve(ctx: ServerContext, port: u16, inherited: Option<std::net::TcpListener>, shutdown: CancellationToken) -> Result<(), HttpError>` (uses `inherited` when given, else binds; every request calls `ctx.activity.touch()`; sets `ctx.http_status`; bind failure sets `listening: false, error: Some(..)` and returns `Err` without panicking)
  - `pub fn router(ctx: ServerContext, port: u16) -> axum::Router` (for tests and for Task 11 to extend via `pages::routes()`)
  - `pub struct UserInitiated(pub bool)` — axum extractor: true when `Sec-Fetch-Site` is `none`, `same-origin` or absent
  - `pub struct SameOrigin` — extractor that rejects with 403 unless `Origin` equals `http://<Host>` (used by Task 11's form POSTs)
  - Routes: `POST /api/v1/index {"url"}` → `IndexOutcomeDto`; `POST /api/v1/visit {"url"}` → 202 (403 `{"error":"browsing integration is off"}` when `browsing_integration` is false); `GET /api/v1/ping` → `{"api_version":1,"server":"furrowly/<v>"}`
  - `SECURITY_HEADERS` applied to every response; CSP string exactly as in Global Constraints

- [ ] **Step 1: Write the failing tests** (`tower::ServiceExt::oneshot` against `router`, plus one real bind)

```rust
#[tokio::test] async fn rejects_foreign_host_header() { /* Host: evil.example → 421 */ }
#[tokio::test] async fn rejects_ipv6_and_other_ports_in_host() { /* Host: [::1]:47615, 127.0.0.1:80 → 421 */ }
#[tokio::test] async fn accepts_ip_and_localhost_hosts() {}
#[tokio::test] async fn api_requires_token() { /* none → 401; wrong → 401; right → 200 */ }
#[tokio::test] async fn api_rejects_web_origin_even_with_token() { /* Origin: https://evil.example → 403 */ }
#[tokio::test] async fn api_accepts_extension_origins() { /* chrome-extension://abc, moz-extension://x → 200 */ }
#[tokio::test] async fn visit_refused_when_browsing_integration_off() { /* 403 */ }
#[tokio::test] async fn visit_ignores_non_http_urls() { /* file:///x → 400 */ }
#[tokio::test] async fn body_over_16k_rejected() { /* 413 */ }
#[tokio::test] async fn security_headers_present() { /* exact CSP, nosniff, no-referrer, no-store */ }
#[tokio::test] async fn user_initiated_extractor() { /* none/same-origin/absent → true; cross-site/same-site → false */ }
#[tokio::test] async fn same_origin_extractor() { /* Origin http://127.0.0.1:47615 with that Host → ok; missing or other → 403 */ }
#[tokio::test] async fn binds_loopback_only() { /* serve on port 0 → local addr 127.0.0.1 */ }
#[tokio::test] async fn port_in_use_reports_error_not_panic() { /* pre-bind a port → Err, http_status.error is Some */ }
#[tokio::test] async fn token_rotation_takes_effect_immediately() {}
```

- [ ] **Step 2:** Run `cargo test -p furrowly-http`. Expected: FAIL.
- [ ] **Step 3:** Implement with axum 0.8: `TcpListener::bind((Ipv4Addr::LOCALHOST, port))`; a `from_fn` middleware for Host check and security headers; `DefaultBodyLimit::max(16 * 1024)`; token compare with `subtle::ConstantTimeEq`; `/api/v1/visit` spawns `index_url` and returns 202 immediately.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(http): loopback server with host, origin and token guards`.

### Task 11: Browser search pages

**Files:**
- Create: `crates/furrowly-http/src/pages.rs`, `crates/furrowly-http/templates/{base,search,confirm,read,not_cached}.html`, `crates/furrowly-http/static/style.css`, `crates/furrowly-http/tests/pages.rs`
- Modify: `crates/furrowly-http/src/lib.rs` (merge `pages::routes()`)

**Interfaces:**
- Consumes: `UserInitiated`, `SameOrigin`, `router` (Task 9); `Engine::search`, `record_search`, `cached_page`, `fetch_page`, `history`, `set_vote` (Phase 1, Tasks 1, 3); `markdown_to_safe_html` (Task 10).
- Produces routes:
  - `GET /` → search form; `GET /search?q=&mode=` → results page (`mode` default `hybrid`; title `<q> — Furrowly`; `<link rel="search" type="application/opensearchdescription+xml" title="Furrowly" href="/opensearch.xml">`)
  - `GET /read?url=` → cached page rendered with `markdown_to_safe_html` (cache only); not cached → `not_cached.html` with a same-origin form `POST /read` that fetches and then redirects (303) to `GET /read?url=`
  - `POST /feedback` (form `q`, `url`, `vote` = `up|down|clear`, `SameOrigin`) → 303 to `/search?q=<q>`
  - `GET /opensearch.xml` (`application/opensearchdescription+xml`); `GET /suggest?q=` → `["<q>", [up to 8 history queries]]` (`application/x-suggestions+json`); `GET /static/style.css`

- [ ] **Step 1: Write the failing tests**

```rust
#[tokio::test] async fn search_page_escapes_query_and_results() { /* q "<b>x</b>", result title "<img src=x onerror=alert(1)>" → neither appears unescaped */ }
#[tokio::test] async fn plus_and_ampersand_survive_template() { /* /search?q=c%2B%2B%20%26%20rust → engine got "c++ & rust"; input value "c++ &amp; rust" */ }
#[tokio::test] async fn cross_site_search_is_not_executed() { /* Sec-Fetch-Site: cross-site → confirm page containing "Search Furrowly for", history empty, wiremock DDG 0 calls */ }
#[tokio::test] async fn omnibox_search_executes_and_records() { /* Sec-Fetch-Site: none → results, history has q */ }
#[tokio::test] async fn results_show_provenance_and_dates() { /* "Live · DuckDuckGo", "Cached · 3 days ago", badges "Live"/"Cached" */ }
#[tokio::test] async fn result_links_are_noreferrer() { /* every result <a> has rel="noopener noreferrer nofollow" */ }
#[tokio::test] async fn notices_rendered() { /* DDG blocked → notice text visible */ }
#[tokio::test] async fn opensearch_xml_has_templates() { /* contains template="http://127.0.0.1:47615/search?q={searchTerms}" and the suggest template */ }
#[tokio::test] async fn read_uses_cache_only_on_get() { /* not cached → "Not in your index", wiremock 0 calls */ }
#[tokio::test] async fn read_post_requires_same_origin() { /* no Origin → 403; same origin → 303 and page indexed */ }
#[tokio::test] async fn read_renders_sanitized_html() { /* cached markdown with <script> → escaped */ }
#[tokio::test] async fn feedback_requires_same_origin_and_redirects() {}
#[tokio::test] async fn suggest_returns_opensearch_json() { /* history rust, ruby → ["ru", ["rust","ruby"]] */ }
```

- [ ] **Step 2:** Run `cargo test -p furrowly-http --test pages`. Expected: FAIL.
- [ ] **Step 3:** Implement with `askama` templates (auto-escaping on; the reader body is the only `|safe` value and comes from `markdown_to_safe_html`). Page layout: search input, mode links (Hybrid / Web / Local / Offline), result cards (title link, URL, snippet, provenance label, badge, "Read" link to `/read?url=`, 👍/👎 as two tiny same-origin forms), notices. Reuse the spike's `styles.css` palette in `static/style.css`; no JavaScript anywhere. Labels and dates follow "Shared UI copy".
- [ ] **Step 4:** Run the tests. Expected: PASS. Then run `furrowly serve`, add `http://127.0.0.1:47615/search?q=%s` as a search engine in Chrome and search from the address bar.
- [ ] **Step 5:** Commit `feat(http): browser search, reader and OpenSearch pages`.

## macOS app

### Task 12: FurrowlyKit DTOs

**Files:**
- Create: `apps/macos/FurrowlyKit/Package.swift` (swift-tools 6.0, platform macOS 14, library `FurrowlyKit`, test target `FurrowlyKitTests`), `Sources/FurrowlyKit/DTOs.swift`, `Sources/FurrowlyKit/Labels.swift`, `Tests/FurrowlyKitTests/DTOTests.swift`, `Tests/FurrowlyKitTests/LabelsTests.swift`

**Interfaces:**
- Consumes: fixtures `crates/furrowly-api/tests/fixtures/v1` (read via a path built from `#filePath`, not bundled).
- Produces: `Codable, Sendable, Equatable` structs mirroring Task 4 with camelCase properties (`JSONDecoder.keyDecodingStrategy = .convertFromSnakeCase`): `SearchParams`, `SearchResponseDTO`, `SearchResultDTO`, `Origin` (`enum Origin { live(provider: String), local, both(provider: String), other(kind: String) }` with custom `Decodable`), `SearchMode: String` (`hybrid, live, local, offline`), `Vote: String`, `PageDTO`, `IndexOutcomeDTO`, `IndexStatusDTO`, `DomainDTO`, `SettingsDTO`, `ProviderDTO`, `SettingsPatch`, `ProviderPatch`, `HistoryEntryDTO`, `ResourcesDTO`, `PinDTO`, `QueueItemDTO`, `TokenDTO`, `HelloResult`, `RPCErrorDTO`; `enum Labels { static func provenance(_ o: Origin, fetchedAt: Int64?, now: Date) -> String; static func badge(_ o: Origin) -> String; static func retrieval(_ fetchedAt: Int64?, now: Date) -> String; static func modeTitle(_ m: SearchMode) -> String }`.

- [ ] **Step 1: Write the failing tests**

```swift
func testEveryResponseFixtureDecodes() throws { /* each *.response.json "result" decodes into its DTO */ }
func testDecodesFutureFieldsAndUnknownOrigin() throws { /* search.response.future.json → last origin == .other(kind: "future") */ }
func testSettingsPatchEncodesOnlySetFields() throws { /* SettingsPatch(recordHistory: false) → {"record_history":false} exactly */ }
func testProvenanceLabels() { XCTAssertEqual(Labels.provenance(.live(provider: "duckduckgo"), fetchedAt: nil, now: now), "Live · DuckDuckGo"); XCTAssertEqual(Labels.provenance(.local, fetchedAt: now - 3*86400, now: now), "Cached · 3 days ago"); XCTAssertEqual(Labels.provenance(.both(provider: "brave"), fetchedAt: now - 30, now: now), "Cached · just now · also on Brave"); XCTAssertEqual(Labels.provenance(.other(kind: "future"), fetchedAt: nil, now: now), "future") }
func testRetrievalDateBoundaries() { /* 59 s "just now", 60 s "1 min ago", 1 h "1 h ago", 1 day "1 day ago", 8 days "d MMM yyyy" with en_US_POSIX locale */ }
```

- [ ] **Step 2:** Run `swift test --package-path apps/macos/FurrowlyKit --filter DTOTests`. Expected: FAIL.
- [ ] **Step 3:** Implement. Encoder uses `.convertToSnakeCase` and omits `nil` optionals.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(macos): FurrowlyKit DTOs and shared labels`.

### Task 13: FurrowlyKit CoreClient

**Files:**
- Create: `apps/macos/FurrowlyKit/Sources/FurrowlyKit/CoreAPI.swift`, `Frame.swift`, `CoreClient.swift`, `CorePaths.swift`, `Tests/FurrowlyKitTests/FrameTests.swift`, `CoreClientIntegrationTests.swift`, `FakeCore.swift`

**Interfaces:**
- Consumes: DTOs (Task 12); a built `furrowly` binary for integration tests (`FURROWLY_BIN`).
- Produces:
  - `public protocol CoreAPI: Sendable { func call<P: Encodable & Sendable, R: Decodable & Sendable>(_ method: String, _ params: P) async throws -> R; var state: AsyncStream<ConnectionState> { get } }`
  - `public enum ConnectionState: Sendable, Equatable { case connecting, connected(capabilities: [String]), unavailable, incompatible(supported: [UInt32]) }`
  - `public enum CoreError: Error, Equatable { case unavailable, incompatible(supported: [UInt32]), rpc(code: Int, message: String), timeout, protocolError(String) }` with `userMessage: String` (copy from Global Constraints)
  - `public struct Empty: Codable, Sendable {}`
  - `public enum Frame { static func encode(_ payload: Data) -> Data; static func decode(_ buffer: inout Data, max: Int) throws -> Data? }`
  - `public actor CoreClient: CoreAPI` — `init(socketPath: String = CorePaths.socketPath(), clientName: String, starter: (@Sendable () async -> Void)? = nil)` (`starter` runs once per outage before the first reconnect; the app passes `CoreLauncher.start`)
  - `public enum CorePaths { static func socketPath() -> String }` (`FURROWLY_SOCKET`, else `~/Library/Application Support/dev.furrowly.furrowly/core.sock`)
  - Test helper `public final class FakeCore: CoreAPI` (in the test target): `responses: [String: Result<Data, CoreError>]`, `calls: [(method: String, params: Data)]`, settable `stateContinuation`

- [ ] **Step 1: Write the failing tests**

```swift
func testFrameRoundTripAndPartialBuffer() { /* encode → split into 3 chunks → decode returns nil until complete */ }
func testFrameRejectsOversize() { /* length 9 MiB with max 8 MiB → throws */ }
// Integration (XCTSkip unless FURROWLY_BIN is set): launches `$FURROWLY_BIN serve` with FURROWLY_DATA_DIR = temp dir
func testHelloAndIndexStatus() async throws {}
func testConcurrentCallsMatchedById() async throws {}
func testUnavailableWhenCoreDown() async throws { /* error == .unavailable within 1 s; state emits .unavailable */ }
func testReconnectsAfterCoreRestart() async throws { /* terminate process, relaunch → next call succeeds within 6 s; state goes unavailable → connected */ }
```

- [ ] **Step 2:** Run `cargo build -p furrowly-cli && FURROWLY_BIN=$PWD/target/debug/furrowly swift test --package-path apps/macos/FurrowlyKit --filter "FrameTests|CoreClientIntegrationTests"`. Expected: FAIL.
- [ ] **Step 3:** Implement with `NWConnection(to: .unix(path:), using: .tcp)`; `hello` with `versions: [1]` and client `furrowly-macos/<CFBundleShortVersionString or "dev">`; pending calls in `[UInt64: CheckedContinuation]`; a 30 s timeout per call; on failure, fail all pending with `.unavailable` and retry the connection with back-off 0.5, 1, 2, 4, 5, 5… s; calls while not connected throw `.unavailable` immediately (no queueing).
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(macos): Unix socket core client with reconnect`.

### Task 14: macOS app scaffold

**Files:**
- Create: `apps/macos/project.yml`, `apps/macos/Furrowly/FurrowlyApp.swift`, `AppModel.swift`, `CoreLauncher.swift`, `StartupProbe.swift`, `Views/Placeholders.swift`, `Furrowly/Info.plist`, `Furrowly/LaunchAgents/dev.furrowly.core.plist`, `Furrowly/Assets.xcassets` (icon from `furrowly-tauri-spike/src-tauri/icons/icon.png`), `apps/macos/scripts/build-core.sh`
- Modify: `.gitignore` (`apps/macos/Furrowly.xcodeproj/`, `apps/macos/build/`)

**Interfaces:**
- Consumes: `FurrowlyKit` (local package dependency), `CoreClient` and `ConnectionState` (Task 13).
- Produces:
  - XcodeGen target `Furrowly` (application, macOS 14, bundle id `dev.furrowly.app`, `ENABLE_HARDENED_RUNTIME = YES`, no App Sandbox, `CFBundleURLTypes` scheme `furrowly`); a pre-build script `scripts/build-core.sh` running `cargo build -p furrowly-cli` (release in Release config) and a copy phase placing `furrowly` in `Contents/MacOS/` and the plist in `Contents/Library/LaunchAgents/`; `FURROWLY_CORE_BINARY` env var overrides the binary path (Task 34 passes the universal binary)
  - LaunchAgent plist (socket activation only, never resident): `Label` `dev.furrowly.core`, `BundleProgram` `Contents/MacOS/furrowly`, `ProgramArguments` `["furrowly","serve"]`, `Sockets` `{http: {SockNodeName: "127.0.0.1", SockServiceName: "47615", SockType: "stream"}}`, no `RunAtLoad`, no `KeepAlive`, `ProcessType` `Background`
  - `@MainActor @Observable final class AppModel { let core: CoreClient /* Task 13 */; var connection: ConnectionState /* fed from core.state */; var pendingRoute: AppRoute? }`; `enum AppRoute: Equatable { case search(String), read(URL) }`
  - `enum CoreLauncher { static func ensureRegistered() -> LauncherStatus; static func start() async }` — `ensureRegistered` uses `SMAppService.agent(plistName: "dev.furrowly.core.plist")` (registration starts nothing); `start` runs `Contents/MacOS/furrowly serve --detach`; `.requiresApproval` → banner "Allow Furrowly in System Settings › General › Login Items" with a button calling `SMAppService.openSystemSettingsLoginItems()`
  - Scenes: `WindowGroup(id: "search")`, `WindowGroup(id: "reader", for: URL.self)`, `Window("Index", id: "index")`, `Window("Dashboard", id: "dashboard")`, `Settings`; menu commands ⌘L focus search, ⌘⇧I Index, ⌘⇧D Dashboard; placeholder views filled by Tasks 16–21
  - `StartupProbe`: when `FURROWLY_MEASURE_STARTUP=1`, the search field's first `onAppear` prints `startup_ms=<ms since process start (sysctl KERN_PROC_PID p_starttime)>` and exits 0

- [ ] **Step 1:** Write `project.yml` and the files above.
- [ ] **Step 2:** Run `cd apps/macos && xcodegen && xcodebuild -project Furrowly.xcodeproj -scheme Furrowly CODE_SIGNING_ALLOWED=NO build`. Expected: `BUILD SUCCEEDED`, and `build/…/Furrowly.app/Contents/MacOS/furrowly --version` prints the core version.
- [ ] **Step 3:** Run the built app once locally; check the core starts on demand (`ls ~/Library/Application\ Support/dev.furrowly.furrowly/core.sock`), that a browser request to `http://127.0.0.1:47615/` starts it after quitting the app and waiting out the idle exit, and `FURROWLY_MEASURE_STARTUP=1 …/Furrowly` prints `startup_ms=`.
- [ ] **Step 4:** Commit `feat(macos): app scaffold with on-demand core`.

### Task 15: SearchViewModel

**Files:**
- Create: `apps/macos/FurrowlyKit/Sources/FurrowlyKit/SearchViewModel.swift`, `Tests/FurrowlyKitTests/SearchViewModelTests.swift`

**Interfaces:**
- Consumes: `CoreAPI`, `FakeCore`, DTOs (Tasks 12–13).
- Produces: `@MainActor @Observable public final class SearchViewModel` — `init(core: any CoreAPI)`; `var query: String`; `var mode: SearchMode = .hybrid`; `private(set) var results: [SearchResultDTO]`, `notices: [String]`, `isSearching: Bool`, `errorMessage: String?`, `suggestions: [String]`; `func submit() async`; `func updateSuggestions() async`; `func vote(_ result: SearchResultDTO, _ vote: Vote?) async`

- [ ] **Step 1: Write the failing tests**

```swift
func testSubmitSendsQueryModeLimit() async { /* calls.last == ("search", {"query":"rust","mode":"hybrid","limit":20,"record_history":true}) */ }
func testEmptyOrWhitespaceQueryDoesNothing() async { /* "  " → no calls */ }
func testNewerSubmitWinsOverSlowerOlder() async { /* first search delayed 300 ms, second 10 ms → results are the second's */ }
func testOfflineModeSendsOffline() async {}
func testNoticesShown() async {}
func testCoreUnavailableSetsMessage() async { /* .unavailable → errorMessage "Furrowly core isn't running.", results unchanged */ }
func testVoteIsOptimisticAndRevertsOnError() async { /* vote up → result.vote == .up immediately; fake fails → back to nil, errorMessage set */ }
func testVoteSendsQueryUrlVote() async { /* ("feedback.set", {"query":"rust","url":"https://a.com/","vote":"up"}); clearing sends "vote":null */ }
func testSuggestionsFromHistoryPrefix() async { /* ("history.list", {"prefix":"ru","limit":8}) → suggestions ["rust","ruby"] */ }
func testSuggestionsEmptyForEmptyQuery() async {}
```

- [ ] **Step 2:** Run `swift test --package-path apps/macos/FurrowlyKit --filter SearchViewModelTests`. Expected: FAIL.
- [ ] **Step 3:** Implement. Keep a monotonically increasing request token; drop responses from older tokens; cancel the previous search `Task` on a new submit.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(macos): search view model`.

### Task 16: Search view and result card

**Files:**
- Create: `apps/macos/Furrowly/Views/SearchView.swift`, `Views/ResultCard.swift`, `Views/ConnectionBanner.swift`
- Modify: `Views/Placeholders.swift` (remove the search placeholder)

**Interfaces:**
- Consumes: `SearchViewModel` (Task 15), `Labels` (Task 12), `AppModel` (Task 14).
- Produces: `struct SearchView: View` (`init(model: SearchViewModel)`), `struct ResultCard: View` (`init(result: SearchResultDTO, now: Date, onVote: (Vote?) -> Void, onRead: () -> Void)`), `struct ConnectionBanner: View` (`init(state: ConnectionState)`).

Spec: search field at top (focused on appear and by ⌘L; Return calls `submit`; suggestions in `.searchSuggestions`), segmented mode picker with `Labels.modeTitle`, a `List` of `ResultCard`, notices in a secondary-styled footer, `ProgressView` while `isSearching`, `errorMessage` inline. Card: title (opens URL in the default browser via `openURL`), URL in secondary text (single line, middle truncation), snippet (3 lines), provenance label + badge capsule ("Live" accent tint, "Cached" gray), "Read" button (opens `reader` window for the URL), thumbs buttons `hand.thumbsup`/`hand.thumbsdown` (filled when active; tapping the active one sends `nil`) with accessibility labels "Mark result helpful" / "Mark result not helpful". Banner shows the unavailable/incompatible copy and a "Retry" button. Empty state: "No results".

- [ ] **Step 1:** Implement the views, with `#Preview`s fed by fixture-shaped sample data.
- [ ] **Step 2:** Build (Global Constraints command). Expected: `BUILD SUCCEEDED`.
- [ ] **Step 3:** Run the app against a dev core; search "rust" in each mode; check provenance labels, badges, thumbs toggling, VoiceOver labels (Accessibility Inspector), and the banner when the core is stopped.
- [ ] **Step 4:** Commit `feat(macos): search view with provenance and feedback`.

### Task 17: Reader model and Markdown blocks

**Files:**
- Create: `apps/macos/FurrowlyKit/Sources/FurrowlyKit/MarkdownBlocks.swift`, `ReaderViewModel.swift`, `Tests/FurrowlyKitTests/MarkdownBlocksTests.swift`, `ReaderViewModelTests.swift`

**Interfaces:**
- Consumes: `CoreAPI`, `PageDTO` (Tasks 12–13).
- Produces:
  - `public enum MDBlock: Equatable { case heading(level: Int, AttributedString), paragraph(AttributedString), code(String), listItem(depth: Int, ordinal: Int?, AttributedString), quote(AttributedString), rule }`
  - `public enum MarkdownBlocks { static let maxBlocks = 2000; static func parse(_ markdown: String) -> [MDBlock] }`
  - `@MainActor @Observable public final class ReaderViewModel` — `init(core: any CoreAPI, url: URL, offline: Bool)`; `private(set) var page: PageDTO?`, `blocks: [MDBlock]`, `errorMessage: String?`, `isLoading: Bool`; `func load() async`; `func exportText() -> String`; `var suggestedFilename: String`; `func copyMarkdown(to pasteboard: NSPasteboard = .general)`

- [ ] **Step 1: Write the failing tests**

```swift
func testHeadingsParagraphsAndLists() { /* "# T\n\nPara\n\n- a\n- b" → [.heading(1,"T"), .paragraph("Para"), .listItem(1,nil,"a"), .listItem(1,nil,"b")] */ }
func testCodeBlockPreservedVerbatim() {}
func testDropsJavascriptLinks() { /* "[x](javascript:alert(1))" → paragraph text "x" with no .link attribute */ }
func testKeepsHttpsAndMailtoLinks() {}
func testImagesBecomeAltText() {}
func testCapsBlocks() { /* 3,000 paragraphs → 2,001 blocks, last is .paragraph("…") */ }
func testLoadRequestsMarkdownAndIndexes() async { /* ("page.get", {"url":…,"cache_only":false,"index":true,"format":"markdown"}) */ }
func testOfflineUsesCacheOnly() async { /* cache_only true */ }
func testNotCachedOfflineMessage() async { /* rpc -32003 → "This page isn't in your index. Turn off Offline to fetch it." */ }
func testExportIncludesSourceAndDate() { /* starts "# Title\n\nSource: https://a.com/x\nRetrieved: 2026-03-12T10:00:00Z\n\n" then markdown */ }
func testSuggestedFilenameIsSafe() { /* title "A/B: C?" → "A-B- C-.md"; empty title → host + ".md" */ }
```

- [ ] **Step 2:** Run `swift test --package-path apps/macos/FurrowlyKit --filter "MarkdownBlocksTests|ReaderViewModelTests"`. Expected: FAIL.
- [ ] **Step 3:** Implement `parse` with `AttributedString(markdown:options: .init(interpretedSyntax: .full, failurePolicy: .returnPartiallyParsedIfPossible))`, grouping runs by `presentationIntent` identity into blocks; strip `.link` attributes whose scheme is not `http`/`https`/`mailto`; replace `.imageURL` runs with their text. Filename: replace `/ \ : ? * " < > |` with `-`, trim, cap 80 chars.
- [ ] **Step 4:** Run the tests. Expected: PASS.
- [ ] **Step 5:** Commit `feat(macos): reader model with safe Markdown blocks and export`.

### Task 18: Reader view

**Files:**
- Create: `apps/macos/Furrowly/Views/ReaderView.swift`, `Views/BlockView.swift`
- Modify: `FurrowlyApp.swift` (reader window builds `ReaderViewModel` with the window's URL and the search model's `mode == .offline`)

**Interfaces:**
- Consumes: `ReaderViewModel`, `MDBlock` (Task 17).
- Produces: `struct ReaderView: View` (`init(model: ReaderViewModel)`), `struct BlockView: View` (`init(block: MDBlock)`).

Spec: header with title, URL (opens in browser), provenance line "Cached · <date>" or "Live · fetched just now" from `page.source`/`fetchedAt`, "Truncated" note when `truncated`. Body: `ScrollView` + `LazyVStack(alignment: .leading)` of `BlockView` (headings `.title`/`.title2`/`.title3` by level, code in a monospaced rounded box with horizontal scroll, list items indented 16 pt per depth with "•" or "N.", quotes with a leading bar, rule as `Divider`), text selectable, max width 720 pt. Toolbar: "Copy Markdown" (⌘⇧C) and "Export…" (⌘E, `fileExporter` with `suggestedFilename`, UTType `.plainText` with `md` extension). Links open in the default browser only.

- [ ] **Step 1:** Implement with `#Preview`s.
- [ ] **Step 2:** Build. Expected: `BUILD SUCCEEDED`.
- [ ] **Step 3:** Open a cached docs page and a page with a `javascript:` link from the Phase 1 extraction fixtures (index it via `furrowly index`); check rendering, copy, export, and that the bad link is plain text.
- [ ] **Step 4:** Commit `feat(macos): readable page view with copy and export`.

### Task 19: Settings (macOS)

**Files:**
- Create: `apps/macos/FurrowlyKit/Sources/FurrowlyKit/SettingsViewModel.swift`, `Tests/FurrowlyKitTests/SettingsViewModelTests.swift`, `apps/macos/Furrowly/Views/SettingsView.swift`

**Interfaces:**
- Consumes: `CoreAPI`, `SettingsDTO`, `SettingsPatch` (Tasks 12–13).
- Produces: `@MainActor @Observable public final class SettingsViewModel` — `init(core: any CoreAPI)`; editable `ddgEnabled: Bool`, `searxngURL: String` (empty = off), `braveKey: String`, `tavilyKey: String` (write-only fields, empty = keep), `braveEnabled`, `tavilyEnabled`, `budget: UInt64`, `allowlistText: String` (one domain per line), `recordHistory`, `browsingIntegration`, `httpEnabled`; read-only `braveKeySet`, `tavilyKeySet`, `httpPort`, `token: String?`, `errorMessage`; `func load() async`; `func save() async`; `func clearHistory() async`; `func resetFeedback() async`; `func revealToken() async`; `func rotateToken() async`; `var searchEngineTemplate: String` (`"http://127.0.0.1:\(httpPort)/search?q=%s"`); `static let budgetOptions: [(UInt64, String)]` = 500 MB, 1 GB, 5 GB, 10 GB.

- [ ] **Step 1: Write the failing tests**

```swift
func testLoadMapsProviders() async { /* fixture settings → ddgEnabled true, braveKeySet true, searxngURL "" */ }
func testSaveSendsOnlyChangedFields() async { /* change budget → patch {"storage_budget_bytes":1000000000} only */ }
func testBraveKeySentOnceThenCleared() async { /* braveKey "k" → patch providers include {"type":"brave","api_key":"k"}; after save braveKey == "" and braveKeySet true */ }
func testEnabledBraveWithoutNewKeySendsNullKey() async { /* {"type":"brave"} with no api_key field */ }
func testInvalidSearxngURLRejectedLocally() async { /* "ftp://x" → errorMessage "Enter an http or https URL.", no call */ }
func testNoProvidersRejectedLocally() async { /* all off → "Turn on at least one search provider." */ }
func testServerValidationErrorShown() async { /* rpc -32602 message → errorMessage == message */ }
func testBrowsingIntegrationOffByDefaultFixture() async {}
func testTemplateUsesPort() async { /* "http://127.0.0.1:47615/search?q=%s" */ }
func testClearHistoryAndResetFeedbackCalls() async {}
```

- [ ] **Step 2:** Run `swift test --package-path apps/macos/FurrowlyKit --filter SettingsViewModelTests`. Expected: FAIL.
- [ ] **Step 3:** Implement the view model, then `SettingsView` as a `TabView` (`.formStyle(.grouped)`): **Search** (provider toggles and fields, `SecureField` for keys with "Key saved" caption when set, history toggle, "Clear history…" and "Reset feedback…" with confirmation dialogs); **Index** (budget `Picker`, allowlist `TextEditor` hidden without Phase 2 data); **Browser** (template with Copy button; steps for Chrome/Edge/Brave/Arc ("Settings › Search engine › Manage › Add") and Firefox ("visit http://127.0.0.1:47615, then right-click the address bar › Add Furrowly"); note "Safari doesn't support custom search engines."; extension token hidden until "Show token", Copy, "Rotate…" with confirmation; browsing-integration toggle with caption "Lets the browser extension send pages you visit for indexing. Off by default."; HTTP status from `resources.get`). Save on each control commit, not a Save button.
- [ ] **Step 4:** Run the tests, then build. Expected: PASS, `BUILD SUCCEEDED`.
- [ ] **Step 5:** Commit `feat(macos): settings for providers, storage, history and browser search`.

### Task 20: Index management (macOS)

**Files:**
- Create: `apps/macos/FurrowlyKit/Sources/FurrowlyKit/IndexViewModel.swift`, `Tests/FurrowlyKitTests/IndexViewModelTests.swift`, `apps/macos/Furrowly/Views/IndexView.swift`

**Interfaces:**
- Consumes: `CoreAPI` (Task 13); capability list from `ConnectionState`.
- Produces: `@MainActor @Observable public final class IndexViewModel` — `init(core: any CoreAPI, capabilities: [String])`; `private(set) var status: IndexStatusDTO?`, `domains: [DomainDTO]`, `pins: [PinDTO]`, `hasMoreDomains: Bool`, `message: String?`; `var showsPins: Bool` (capability `pins`); `func load() async`; `func loadMoreDomains() async` (pages of 100); `func clearDomain(_ d: String) async`; `func clearAll() async`; `func refresh(url: String) async` (`index.add`); `func pin(url: String) async`; `func unpin(url: String) async`.

- [ ] **Step 1: Write the failing tests**

```swift
func testLoadFetchesStatusDomainsAndPins() async {}
func testPinsHiddenWithoutCapability() async { /* no "pins" → no pins.list call */ }
func testPaginationOffsets() async { /* second page offset 100; hasMoreDomains false when < 100 returned */ }
func testClearDomainSendsScopeAndReloads() async { /* {"scope":"domain","domain":"a.com"}; message "Removed 3 pages from a.com." */ }
func testClearAllSendsScopeAll() async {}
func testRefreshReportsOutcome() async { /* skipped "robots.txt" → message "Not indexed: robots.txt" */ }
func testInvalidUrlMessage() async { /* -32602 → message from server */ }
```

- [ ] **Step 2:** Run `swift test --package-path apps/macos/FurrowlyKit --filter IndexViewModelTests`. Expected: FAIL.
- [ ] **Step 3:** Implement the view model, then `IndexView`: summary line ("1,204 pages · 212 MB of 500 MB"), `Table` of domains (Domain, Pages, Size, Last fetched) with a row context menu "Clear pages from <domain>…" (confirmation dialog), "Clear entire cache…" button (destructive confirmation "This removes every cached page except pins. It can't be undone."), "Refresh a page" URL field, Pins section with add field and remove buttons when `showsPins`.
- [ ] **Step 4:** Run the tests, then build. Expected: PASS, `BUILD SUCCEEDED`.
- [ ] **Step 5:** Commit `feat(macos): index management window`.

### Task 21: Resource dashboard (macOS)

**Files:**
- Create: `apps/macos/FurrowlyKit/Sources/FurrowlyKit/DashboardViewModel.swift`, `Tests/FurrowlyKitTests/DashboardViewModelTests.swift`, `apps/macos/Furrowly/Views/DashboardView.swift`

**Interfaces:**
- Consumes: `CoreAPI` (Task 13).
- Produces: `@MainActor @Observable public final class DashboardViewModel` — `init(core: any CoreAPI, capabilities: [String], interval: Duration = .seconds(2))`; `private(set) var resources: ResourcesDTO?`, `queue: [QueueItemDTO]`, `errorMessage: String?`; `func start()`; `func stop()`; formatted strings `memoryText`, `cpuText`, `storageText`, `workersText`, `queueText` (`"—"` when the value is `nil`).

- [ ] **Step 1: Write the failing tests**

```swift
func testPollsUntilStopped() async { /* interval 10 ms; after 55 ms ≥ 4 resources.get calls; stop; no further calls after 30 ms */ }
func testQueueOnlyWithCapability() async { /* without "crawl_queue" no crawl.queue call */ }
func testNullStatsShowDash() async { /* core_rss_bytes nil → memoryText "—" */ }
func testFormatting() async { /* 24_117_248 rss → "23 MB"; cpu 3.14 → "3.1%"; storage "212 MB of 500 MB" */ }
func testHttpErrorSurfaced() async { /* http.error "address in use" → errorMessage "Browser search is off: address in use" */ }
```

- [ ] **Step 2:** Run `swift test --package-path apps/macos/FurrowlyKit --filter DashboardViewModelTests`. Expected: FAIL.
- [ ] **Step 3:** Implement (one polling `Task`, `ByteCountFormatter` with `.memory` style for RSS and `.file` for storage), then `DashboardView`: a grid of tiles (Memory, CPU, Storage with a `Gauge`, Workers, Crawl queue), the queue list (URL, state, enqueued time) below; `onAppear` → `start()`, `onDisappear` → `stop()`.
- [ ] **Step 4:** Run the tests, then build. Expected: PASS, `BUILD SUCCEEDED`.
- [ ] **Step 5:** Commit `feat(macos): resource dashboard`.

### Task 22: Spotlight App Intent and URL routing

**Files:**
- Create: `apps/macos/Furrowly/Intents/SearchFurrowlyIntent.swift`, `apps/macos/FurrowlyKit/Sources/FurrowlyKit/AppRouteParser.swift`, `Tests/FurrowlyKitTests/AppRouteParserTests.swift`
- Modify: `apps/macos/Furrowly/FurrowlyApp.swift` (`.onOpenURL` → `AppModel.pendingRoute`)

**Interfaces:**
- Consumes: `AppModel.pendingRoute`, `AppRoute` (Task 14), `SearchViewModel` (Task 15).
- Produces: `public enum AppRouteParser { static func parse(_ url: URL) -> AppRoute? }` (`AppRoute` moves into FurrowlyKit); `struct SearchFurrowlyIntent: AppIntent` (`title: "Search Furrowly"`, `@Parameter(title: "Query") var query: String`, `openAppWhenRun = true`, `perform()` sets `pendingRoute = .search(query)`); `struct FurrowlyShortcuts: AppShortcutsProvider` with phrases "Search with \(.applicationName)" and "Search \(.applicationName)".

- [ ] **Step 1: Write the failing tests**

```swift
func testParsesSearch() { XCTAssertEqual(AppRouteParser.parse(URL(string: "furrowly://search?q=c%2B%2B%20%26%20rust")!), .search("c++ & rust")) }
func testParsesRead() { /* furrowly://read?url=https%3A%2F%2Fa.com%2Fx → .read(https://a.com/x) */ }
func testRejectsNonHttpReadTargets() { /* url=file:///etc/passwd and javascript:… → nil */ }
func testRejectsUnknownHostAndEmptyQuery() { /* furrowly://delete, furrowly://search?q= → nil */ }
```

- [ ] **Step 2:** Run `swift test --package-path apps/macos/FurrowlyKit --filter AppRouteParserTests`. Expected: FAIL.
- [ ] **Step 3:** Implement; the search window consumes `.search` by setting `query` and calling `submit()`; `.read` opens the reader window.
- [ ] **Step 4:** Run the tests, build, then check `open "furrowly://search?q=tokio"` and Spotlight ("Search with Furrowly"). Expected: the app opens with results.
- [ ] **Step 5:** Commit `feat(macos): Spotlight intent and furrowly:// routing`.

### Task 23: Raycast extension

**Files:**
- Create: `apps/raycast/package.json` (Raycast manifest: name `furrowly`, title "Furrowly", platforms `["macOS"]`, one command `search` "Search Furrowly", mode `view`; scripts `build`, `lint`, `test` = `node --experimental-strip-types --test src/*.test.ts`), `tsconfig.json`, `src/search.tsx`, `src/core.ts`, `src/frame.ts`, `src/labels.ts`, `src/frame.test.ts`, `src/labels.test.ts`, `assets/icon.png`

**Interfaces:**
- Consumes: IPC v1 (Global Constraints), fixtures `crates/furrowly-api/tests/fixtures/v1`.
- Produces: `encodeFrame(payload: Buffer): Buffer`; `class FrameDecoder { push(chunk: Buffer): Buffer[] }` (max 8 MiB); `async function call<T>(method: string, params: object): Promise<T>` (connects to `FURROWLY_SOCKET` or `~/Library/Application Support/dev.furrowly.furrowly/core.sock`, sends `hello` with client `furrowly-raycast/<version>`, one connection per command session); `provenance(origin, fetchedAt, now)`, `badge(origin)` per Shared UI copy.

Spec: `List` with `throttle`, query debounced 250 ms, `search {mode:"local", limit:8, record_history:false}` while typing; `Action` "Search the Web" (⌘↵) reruns with `mode:"hybrid", limit:20, record_history:true`. Items: title, subtitle URL host, accessories provenance + badge. Actions: Open in Browser, Read in Furrowly (`open furrowly://read?url=…`), Copy URL. Core down → `EmptyView` "Furrowly core isn't running."

- [ ] **Step 1: Write the failing tests**

```ts
test("frame round trip across chunk boundaries", ...)   // encode → split in 3 → decoder yields exactly one payload
test("decoder rejects frames over 8 MiB", ...)
test("decodes every response fixture", ...)               // JSON.parse + required keys present
test("provenance labels match shared copy", ...)          // "Live · DuckDuckGo", "Cached · 3 days ago", unknown kind → raw
```

- [ ] **Step 2:** Run `cd apps/raycast && npm install && npm test`. Expected: FAIL.
- [ ] **Step 3:** Implement with Node `net.createConnection({ path })`.
- [ ] **Step 4:** Run `npm test && npm run lint && npm run build`. Expected: PASS. Then `npm run dev` and search from Raycast against a dev core.
- [ ] **Step 5:** Commit `feat(raycast): Furrowly search command`.

## Windows and Linux app (Tauri)

### Task 24: Tauri memory measurement gate

**Files:**
- Create: `scripts/measure-ui-memory.sh` (Linux and macOS), `scripts/measure-ui-memory.ps1` (Windows), `.github/workflows/measure-ui.yml` (`workflow_dispatch`), `docs/benchmarks/tauri-memory.md`

**Interfaces:**
- Consumes: `furrowly-tauri-spike/` as-is (fake results, bare window).
- Produces: a Markdown table per OS — total, app, web content, GPU, network processes (MB) — with window open after a search, and with the window destroyed (Rust shell only); the gate decision per platform.

Gate (UI budget = 100 MB total − 30 MB idle core = **70 MB** for all app processes):
- **PASS** ≤ 70 MB with the window open → proceed.
- **SOFT** 70–100 MB → proceed with mandatory mitigations: destroy the web view when the window closes (Task 25 does this anyway) and, if it cuts ≥ 10 MB without rendering faults, disable GPU compositing (`WEBKIT_DISABLE_COMPOSITING_MODE=1` on Linux; `--disable-gpu` via `additionalBrowserArgs` on Windows). Record the open-window figure in `docs/benchmarks/phase-4.md` as a known deviation; daily use through the browser search page and launchers stays within target.
- **HARD FAIL** > 100 MB for the app alone with the window open after mitigations → stop Tauri work on that platform and bring the numbers to the user. Options to present: accept the deviation, or a native UI for that platform as a new decision.

- [ ] **Step 1:** Write the scripts. Linux: launch the release spike under the current display (CI: `xvfb-run -a`), wait 10 s, run one search by sending Return through `xdotool`, wait 10 s, sum PSS from `/proc/<pid>/smaps_rollup` over the app and descendant processes, grouped by process name. Windows: launch, wait, search via `SendKeys`, sum Private Working Set (`Get-CimInstance Win32_PerfFormattedData_PerfProc_Process` → `WorkingSetPrivate`) over the app and descendant `msedgewebview2.exe` processes found through `Win32_Process.ParentProcessId`. Both repeat 3 runs and report the median; both accept `--no-gpu` to apply the mitigation flags; both also measure after closing the window if the binary supports it (skip with a note for the spike).
- [ ] **Step 2:** Write `measure-ui.yml` with jobs on `windows-latest` and `ubuntu-22.04` (installing `libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev xvfb xdotool`, `cargo install tauri-cli --version "^2" --locked`, `cargo tauri build --no-bundle` in the spike), uploading the tables as artifacts.
- [ ] **Step 3:** The coordinator runs the workflow and, if available, the scripts on real Windows and Linux machines; writes `docs/benchmarks/tauri-memory.md` with the macOS spike baseline (80 MB: app 38, WebContent 20, GPU 16, Networking 6), the new rows, the method, and the gate decision per platform.
- [ ] **Step 4:** Commit `docs: Tauri memory measurement on Windows and Linux`.

### Task 25: Tauri app shell

**Files:**
- Move: `furrowly-tauri-spike/` → `apps/desktop/` (`git mv`)
- Modify: `apps/desktop/src-tauri/{Cargo.toml,tauri.conf.json,capabilities/default.json,src/lib.rs,src/main.rs}`, `apps/desktop/src/{index.html,main.js,styles.css}`, root `Cargo.toml` (`exclude`)
- Create: `apps/desktop/src/api.js`, `apps/desktop/src/router.js`, `apps/desktop/src/ui.js`, `apps/desktop/src/views/` (placeholders), `apps/desktop/package.json` (`"type":"module"`, script `test` = `node --test src/`, devDependency `happy-dom`), `apps/desktop/src/test-setup.js`, `apps/desktop/src/router.test.js`, `apps/desktop/src-tauri/binaries/.gitkeep`

**Interfaces:**
- Consumes: `furrowly_api::Client` with `with_autostart` (Task 8); `furrowly serve --detach` (Task 7); `furrowly service install` (Phase 2 Task 13, plus Task 7's Linux core units); gate result (Task 24).
- Produces:
  - Package `furrowly-desktop`, lib `furrowly_desktop_lib`, identifier `dev.furrowly.desktop`, productName "Furrowly", window `main` 900×680 (min 600×480); `bundle.externalBin: ["binaries/furrowly"]`; tauri feature `tray-icon`; keep `tauri-plugin-opener` scoped to `http://*`, `https://*` only
  - CSP: `default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src ipc: http://ipc.localhost; object-src 'none'; base-uri 'none'; frame-src 'none'`
  - Commands: `api(method: String, params: serde_json::Value) -> Result<Value, ApiErrorDto>` (refuses `hello`); `core_state() -> CoreStateDto { connected: bool, capabilities: Vec<String>, message: Option<String> }`; `startup_done()`; `ApiErrorDto { code: i32, message: String }` (`-1` unavailable, `-2` incompatible, else the RPC code)
  - `api.js`: `export async function call(method, params = {})` (throws `{code, message}`); `export function setInvoke(fn)` for tests
  - `ui.js`: `export function el(tag, attrs = {}, ...children)` (text children via `textContent`; never `innerHTML`)
  - `router.js`: hash routes `#/search?q=`, `#/read?url=`, `#/index`, `#/dashboard`, `#/settings`; `export function parseRoute(hash) -> {name, params}`; nav bar with those four views

Behavior: on first launch, unless `APPIMAGE` is set (its mount path is temporary, which `install` refuses), run the sidecar `furrowly service install` once (Phase 2 crawl schedule, and on Linux the core socket units). On setup, connect through `Client::with_autostart(<sidecar furrowly>)`, which runs `furrowly serve --detach` and retries every 500 ms for 3 s; failure shows the "Furrowly core isn't running." panel with Retry. Closing the main window destroys it (the web view processes exit) and the app keeps running in the tray (`RunEvent::ExitRequested` → `prevent_exit` when no exit code). Tray menu: "Open Furrowly" (recreates `main`), "Quit". `FURROWLY_MEASURE_STARTUP=1` → `startup_done` prints `startup_ms=<ms since main()>` and exits. The spike's fake `search` command is deleted.

- [ ] **Step 1: Write the failing tests**

```js
test("parseRoute reads view and params", ...)       // "#/read?url=https%3A%2F%2Fa.com" → {name:"read", params:{url:"https://a.com"}}
test("unknown route falls back to search", ...)
test("el never interprets markup", ...)              // el("p", {}, "<b>x</b>").innerHTML === "&lt;b&gt;x&lt;/b&gt;"
```
```rust
#[test] fn api_refuses_hello() {}
#[test] fn csp_in_config_matches_constant() { /* tauri.conf.json csp string equals the Global Constraints CSP */ }
```

- [ ] **Step 2:** Run `cd apps/desktop && npm install && npm test` and `cargo test --manifest-path apps/desktop/src-tauri/Cargo.toml`. Expected: FAIL.
- [ ] **Step 3:** Implement as specified. For local runs, `cp target/debug/furrowly apps/desktop/src-tauri/binaries/furrowly-$(rustc -vV | sed -n 's/host: //p')`.
- [ ] **Step 4:** Run the tests and `cargo tauri dev` in `apps/desktop` against a dev core; close the window and check the web view processes are gone; reopen from the tray. Expected: PASS and behavior as described.
- [ ] **Step 5:** Commit `feat(desktop): Tauri shell on the local API with tray and core bootstrap`.

### Task 26: Tauri search view

**Files:**
- Create: `apps/desktop/src/views/search.js`, `apps/desktop/src/labels.js`, `apps/desktop/src/views/search.test.js`, `apps/desktop/src/labels.test.js`
- Modify: `apps/desktop/src/styles.css`

**Interfaces:**
- Consumes: `call`, `el`, router (Task 25); fixtures (Task 4).
- Produces: `export function mount(root, {call, navigate, now = () => Date.now()})`; `labels.js`: `provenance(origin, fetchedAt, nowMs)`, `badge(origin)`, `modeTitle(mode)`.

Spec mirrors Task 16: input (autofocus, Enter submits), mode radio group (Hybrid/Web/Local/Offline), `<datalist>` of `history.list` suggestions (prefix, limit 8, on input), results with title link (opens through the opener plugin), URL, snippet, provenance + badge, "Read" (navigates `#/read?url=`), 👍/👎 `<button aria-pressed>` with `aria-label`s "Mark result helpful"/"Mark result not helpful" (optimistic, reverted on error), notices, error line, "No results". Newer searches win over slower older ones.

- [ ] **Step 1: Write the failing tests**

```js
test("submit sends search params", ...)                 // {query:"rust", mode:"hybrid", limit:20, record_history:true}
test("renders titles as text not html", ...)            // title "<img src=x onerror=alert(1)>" → no <img> element
test("unknown_origin_shows_raw_kind", ...)              // search.response.future.json → label "future"
test("vote is optimistic and reverts on error", ...)
test("newer search wins", ...)
test("core unavailable shows message", ...)             // call rejects {code:-1} → "Furrowly core isn't running."
test("labels match shared copy", ...)                   // same cases as Task 12
```

- [ ] **Step 2:** Run `npm test`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run `npm test`. Expected: PASS. Check visually in `cargo tauri dev`.
- [ ] **Step 5:** Commit `feat(desktop): search view`.

### Task 27: Tauri reader view

**Files:**
- Create: `apps/desktop/src/views/reader.js`, `apps/desktop/src/views/reader.test.js`
- Modify: `apps/desktop/src/styles.css`, `apps/desktop/src-tauri/src/lib.rs` (command `save_markdown(suggested_name: String, contents: String)` using a native save dialog from `tauri-plugin-dialog`)

**Interfaces:**
- Consumes: `call`, `el` (Task 25); `page.get` with `format: "html"` (Task 7).
- Produces: `export function mount(root, {call, url, offline, clipboard = navigator.clipboard, save})`; `export function exportText(page) -> string` (same format as Task 17); `export function suggestedFilename(page) -> string` (same rules as Task 17).

Spec: header (title, URL link, provenance line, "Truncated" note), body `<article>` receiving `page.html` — the only place the app assigns `innerHTML`, and only from the core's sanitizer output; toolbar "Copy Markdown" and "Export…". Offline mode sends `cache_only: true`; `-32003` shows "This page isn't in your index. Turn off Offline to fetch it."

- [ ] **Step 1: Write the failing tests**

```js
test("requests html format and index", ...)               // {url, cache_only:false, index:true, format:"html"}
test("reader_never_inserts_unsanitized_html", ...)        // page.html absent → markdown shown via textContent, no innerHTML
test("links inside article open externally", ...)         // click on <a> → opener called, default prevented
test("exportText and suggestedFilename match Task 17 cases", ...)
test("offline not cached message", ...)
```

- [ ] **Step 2:** Run `npm test`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run `npm test`. Expected: PASS.
- [ ] **Step 5:** Commit `feat(desktop): readable page view with copy and export`.

### Task 28: Tauri settings view

**Files:**
- Create: `apps/desktop/src/views/settings.js`, `apps/desktop/src/views/settings.test.js`

**Interfaces:**
- Consumes: `call`, `el` (Task 25).
- Produces: `export function mount(root, {call, clipboard = navigator.clipboard})`; `export function buildPatch(before, form) -> object` (only changed fields; same provider rules as Task 19).

Spec mirrors Task 19's sections and copy (Search, Index, Browser), with these Windows/Linux browser steps: Chrome/Edge/Brave "Settings › Search engine › Manage search engines › Add"; Firefox "open http://127.0.0.1:47615, then right-click the address bar › Add 'Furrowly'". Saves on `change` events. Destructive actions use `confirm()`.

- [ ] **Step 1: Write the failing tests** — the same cases as Task 19 (`testSaveSendsOnlyChangedFields`, `testBraveKeySentOnceThenCleared`, `testEnabledBraveWithoutNewKeySendsNullKey`, `testInvalidSearxngURLRejectedLocally`, `testNoProvidersRejectedLocally`, `testTemplateUsesPort`) as `node:test` cases against `buildPatch` and the mounted form.
- [ ] **Step 2:** Run `npm test`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run `npm test`. Expected: PASS.
- [ ] **Step 5:** Commit `feat(desktop): settings view`.

### Task 29: Tauri index management and dashboard views

**Files:**
- Create: `apps/desktop/src/views/index-manager.js`, `apps/desktop/src/views/dashboard.js`, `apps/desktop/src/format.js`, `apps/desktop/src/views/index-manager.test.js`, `apps/desktop/src/views/dashboard.test.js`

**Interfaces:**
- Consumes: `call`, `el`, `core_state` capabilities (Task 25).
- Produces: `index-manager.js` `mount(root, {call, capabilities})`; `dashboard.js` `mount(root, {call, capabilities, intervalMs = 2000}) -> {stop()}` (router calls `stop` on navigation away); `format.js` `bytes(n)` ("23 MB", decimal for storage, binary for memory as in Task 21), `percent(x)` ("3.1%"), `dash(v)` ("—" for null).

Spec mirrors Tasks 20 and 21: same calls, pagination (100), confirmation copy, capability gating (`pins`, `crawl_queue`), formatting, and HTTP error line.

- [ ] **Step 1: Write the failing tests** — the Task 20 and Task 21 cases as `node:test` cases (fake timers via `mock.timers` for polling).
- [ ] **Step 2:** Run `npm test`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run `npm test`. Expected: PASS.
- [ ] **Step 5:** Commit `feat(desktop): index management and resource dashboard`.

## Launchers and browser

### Task 30: PowerToys Run plugin

**Files:**
- Create: `apps/powertoys/Community.PowerToys.Run.Plugin.Furrowly/{Community.PowerToys.Run.Plugin.Furrowly.csproj,Main.cs,PipeClient.cs,Frame.cs,Labels.cs,plugin.json,Images/furrowly.png}`, `apps/powertoys/Furrowly.Tests/{Furrowly.Tests.csproj,FrameTests.cs,PipeClientTests.cs,MappingTests.cs}`

**Interfaces:**
- Consumes: IPC v1 on Windows (pipe name, owner check, framing) from Global Constraints; fixtures (Task 4).
- Produces: `plugin.json` (`ID` `"6F1C2E0B8D4A4C7FA1B3E5D7C9F0A2B4"`, `ActionKeyword` `"fw"`, `Name` "Furrowly", `ExecuteFileName` `Community.PowerToys.Run.Plugin.Furrowly.dll`); `public class Main : IPlugin, IDelayedExecutionPlugin`; `static class Frame { byte[] Encode(byte[]); bool TryDecode(ref ReadOnlySequence<byte>, int max, out byte[] payload) }`; `sealed class PipeClient : IDisposable { Task<T> CallAsync<T>(string method, object @params, CancellationToken ct) }`; `static List<Result> Map(SearchResponse r)`.

Spec: target `net9.0-windows`, references from NuGet `Community.PowerToys.Run.Plugin.Dependencies`. `Query(query, delayedExecution: false)` → `search {mode:"local", limit:8, record_history:false}`; `delayedExecution: true` → `{mode:"hybrid", limit:8, record_history:true}`. Result: `Title` = title, `SubTitle` = `<provenance> · <host>`, `Action` opens the URL with `Process.Start(new ProcessStartInfo(url) { UseShellExecute = true })` only for `http`/`https`. Pipe client: `NamedPipeClientStream(".", "furrowly-core-<SID>", PipeDirection.InOut, PipeOptions.Asynchronous)`, 300 ms connect timeout; before `hello`, check owner via P/Invoke `GetNamedPipeServerProcessId` → `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` → `OpenProcessToken` → `GetTokenInformation(TokenUser)` and compare with `WindowsIdentity.GetCurrent().User`; mismatch → no results and one error result "Furrowly core is owned by another user." Core down → one result "Furrowly core isn't running."

If PowerToys Run has been replaced by Command Palette at execution time, port the same client and mapping to a Command Palette extension instead and note it in the commit.

- [ ] **Step 1: Write the failing tests** (xUnit): `Frame_RoundTripsAcrossChunks`, `Frame_RejectsOver8MiB`, `PipeClient_HelloThenSearch` (in-test `NamedPipeServerStream` with the same name and a canned response), `PipeClient_RejectsOtherOwner` (owner-check delegate returns false → throws), `Map_UsesProvenanceAndSkipsNonHttp`, `Map_DecodesFutureFixture`.
- [ ] **Step 2:** Run `dotnet test apps/powertoys/Furrowly.Tests` on Windows. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run the tests. Expected: PASS. Install into `%LOCALAPPDATA%\Microsoft\PowerToys\PowerToys Run\Plugins\Furrowly`, restart PowerToys and try `fw tokio`.
- [ ] **Step 5:** Commit `feat(windows): PowerToys Run plugin`.

### Task 31: KRunner runner

**Files:**
- Create: `crates/furrowly-krunner/{Cargo.toml,src/main.rs,src/matches.rs}`, `packaging/linux/krunner/furrowly.desktop`, `packaging/linux/krunner/dev.furrowly.KRunner.service`
- Modify: root `Cargo.toml` (member)

**Interfaces:**
- Consumes: `furrowly_api::Client` (Task 8), `SearchResponseDto` (Task 4).
- Produces: binary `furrowly-krunner` serving D-Bus name `dev.furrowly.KRunner`, path `/runner`, interface `org.kde.krunner1` (zbus `#[interface]`): `Actions() -> Vec<(String, String, String)>` (empty), `Match(query: String) -> Vec<RemoteMatch>`, `Run(match_id: String, action_id: String)`; `pub fn to_matches(r: &SearchResponseDto) -> Vec<RemoteMatch>` where `RemoteMatch = (String /*id = url*/, String /*text = title*/, String /*icon "internet-web-browser"*/, i32 /*type 50 = PossibleMatch*/, f64 /*relevance*/, HashMap<String, OwnedValue> /*"subtext" = provenance · host*/)`.

Spec: `Match` returns nothing for queries under 3 characters; otherwise `search {mode:"local", limit:8, record_history:false}`; relevance `1.0 - 0.05 * index`; core down → empty list (KRunner shows nothing rather than an error). `Run` opens the URL with `xdg-open` only for `http`/`https`. `.desktop`: `X-Plasma-API=DBus`, `X-Plasma-DBusRunner-Service=dev.furrowly.KRunner`, `X-Plasma-DBusRunner-Path=/runner`, `X-KDE-PluginInfo-Name=furrowly`, `Name=Furrowly`, `Icon=furrowly`. D-Bus service file: `Name=dev.furrowly.KRunner`, `Exec=/usr/bin/furrowly-krunner`. On non-Linux, `main` prints "furrowly-krunner runs on Linux only" and exits 1.

- [ ] **Step 1: Write the failing tests:** `to_matches_maps_fixture` (from `search.response.json`: ids are URLs, relevance decreasing, subtext uses provenance), `skips_non_http_urls`, `short_query_returns_nothing`.
- [ ] **Step 2:** Run `cargo test -p furrowly-krunner`. Expected: FAIL.
- [ ] **Step 3:** Implement with `zbus` 5 (tokio feature).
- [ ] **Step 4:** Run the tests. Expected: PASS. On a KDE machine, install the two files to `~/.local/share/krunner/dbusplugins/` and `~/.local/share/dbus-1/services/`, `kquitapp6 krunner`, and search.
- [ ] **Step 5:** Commit `feat(linux): KRunner D-Bus runner`.

### Task 32: Browser extension

**Files:**
- Create: `extensions/browser/{manifest.json,background.js,popup.html,popup.js,options.html,options.js,lib/api.js,lib/filter.js,styles.css,icons/*}`, `extensions/browser/test/{api.test.js,filter.test.js}`, `extensions/browser/package.json` (script `test` = `node --test test/`, `lint` = `web-ext lint`)

**Interfaces:**
- Consumes: HTTP `/api/v1/ping`, `/api/v1/index`, `/api/v1/visit` (Task 9).
- Produces: MV3 manifest (name "Furrowly", version `0.4.0`, `permissions: ["activeTab", "storage"]`, `optional_permissions: ["webNavigation"]`, `host_permissions: ["http://127.0.0.1:47615/*"]`, `incognito: "not_allowed"`, `background: {"service_worker": "background.js", "scripts": ["background.js"], "type": "module"}`, `browser_specific_settings.gecko.id` `"furrowly@furrowly.dev"`, `action.default_popup` `popup.html`, `options_ui.page` `options.html`); `lib/api.js`: `ping(cfg)`, `indexUrl(cfg, url)`, `reportVisit(cfg, url)` with `cfg = {base: "http://127.0.0.1:47615", token}`; `lib/filter.js`: `shouldReport(url: string, incognito: boolean) -> boolean`.

Spec: Popup shows the current tab URL and a "Save & index this page" button → `indexUrl` → "Indexed", "Skipped: <reason>" or the error. Options: token field (pasted from the app's Settings › Browser; stored in `chrome.storage.local`), "Test connection" (`ping`), and the opt-in "Index pages I visit" toggle (default off) that requests the `webNavigation` permission when turned on and removes the listener and permission when turned off. Visit reporting runs on `webNavigation.onCompleted` for top frames only, sends the URL only (never page content; the core fetches the public page without cookies), and skips per `shouldReport`.

- [ ] **Step 1: Write the failing tests**

```js
test("shouldReport only http(s), not incognito, no credentials", ...)  // http://a.com ✓; file:, chrome:, about:, moz-extension: ✗; https://u:p@a.com ✗; incognito ✗; http://127.0.0.1:47615/search ✗
test("indexUrl sends bearer token and JSON", ...)                       // fetch stub sees Authorization: Bearer t, body {"url":...}
test("401 surfaces pairing message", ...)                               // "Pair the extension: paste the token from Furrowly › Settings › Browser."
test("core down surfaces running message", ...)                         // fetch rejects → "Furrowly core isn't running."
```

- [ ] **Step 2:** Run `cd extensions/browser && npm install && npm test`. Expected: FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** Run `npm test && npm run lint`. Expected: PASS. Load unpacked in Chrome and as a temporary add-on in Firefox; pair, save a page, toggle visit indexing on and check a visited page appears in `furrowly search --mode local`.
- [ ] **Step 5:** Commit `feat(extension): explicit save and opt-in visit indexing`.

## Distribution

### Task 33: CI jobs for apps and integrations

**Files:**
- Modify: `.github/workflows/ci.yml`

**Interfaces:**
- Consumes: every app above.
- Produces jobs (on push and pull_request, path-filtered with `dorny/paths-filter`): `macos-app` (`macos-15`: `cargo build -p furrowly-cli`, `FURROWLY_BIN=$PWD/target/debug/furrowly swift test --package-path apps/macos/FurrowlyKit`, `brew install xcodegen`, the xcodebuild command from Global Constraints); `desktop` (matrix `windows-latest`, `ubuntu-22.04`: Linux packages as in Task 24, Node 22, `npm ci && npm test` in `apps/desktop`, build core and copy it to `binaries/furrowly-<triple>`, `cargo clippy --manifest-path apps/desktop/src-tauri/Cargo.toml -- -D warnings`, `cargo tauri build --no-bundle`); `raycast` (`ubuntu-latest`: `npm ci && npm test && npm run lint && npm run build`); `extension` (`npm ci && npm test && npm run lint`); `powertoys` (`windows-latest`: `dotnet test apps/powertoys/Furrowly.Tests`). The existing Rust matrix already covers `furrowly-api`, `furrowly-http` and `furrowly-krunner`.

- [ ] **Step 1:** Add the jobs.
- [ ] **Step 2:** Push a branch and check every job runs and passes (`gh run watch`). Expected: all green.
- [ ] **Step 3:** Commit `ci: build and test desktop apps, launchers and extension`.

### Task 34: macOS signing and notarization pipeline

**Files:**
- Create: `scripts/macos/build-core-universal.sh`, `scripts/macos/sign-notarize.sh`, `scripts/macos/make-dmg.sh`, `.github/workflows/release-macos.yml`, `docs/release/macos-signing.md`

**Interfaces:**
- Consumes: app scaffold (Task 14), prerequisite secrets.
- Produces: on tag `v*` (and `workflow_dispatch` for dry runs), a draft GitHub Release with `Furrowly-<version>-macos-universal.dmg` and its `.sha256`.

Pipeline (decided; the worker implements and hardens it):
1. `build-core-universal.sh`: `cargo build --release -p furrowly-cli` for `aarch64-apple-darwin` and `x86_64-apple-darwin`, `lipo -create` → `target/universal/furrowly`.
2. Import the `.p12` into a temporary keychain (random password, `security set-key-partition-list -S apple-tool:,apple:`), deleted in an `always()` step.
3. Sign inside-out, never `--deep`: `codesign --force --timestamp --options runtime --identifier dev.furrowly.core --sign "Developer ID Application: … (<TEAM_ID>)" Furrowly.app/Contents/MacOS/furrowly`, then `xcodebuild archive` + `-exportArchive` with `method = developer-id`, manual signing, `DEVELOPMENT_TEAM`, `OTHER_CODE_SIGN_FLAGS="--timestamp --options runtime"`, `FURROWLY_CORE_BINARY` pointing at the signed universal core.
4. `make-dmg.sh`: `hdiutil create -format UDZO` with an `/Applications` symlink; sign the DMG.
5. Notarize the DMG: `xcrun notarytool submit --key <p8> --key-id … --issuer … --wait`; on rejection fetch `notarytool log` and fail. `xcrun stapler staple` the DMG (and the app before packaging if notarizing a zip first is chosen — pick one path and document why).
6. Verify: `codesign --verify --strict --verbose=2`, `spctl -a -t exec -vv Furrowly.app` → `source=Notarized Developer ID`, `spctl -a -t open --context context:primary-signature -vv` on the DMG, `stapler validate`.
7. Without secrets (forks, PRs, `workflow_dispatch` dry run): ad-hoc sign (`--sign -`), skip notarization and Gatekeeper checks, still run `codesign --verify --strict`, upload the DMG as a workflow artifact only.
8. Secrets live in the `release` environment (required reviewers); the job runs only for tags on `main` history; no secret is echoed; `set -euo pipefail` everywhere.

- [ ] **Step 1:** Write the scripts and workflow.
- [ ] **Step 2:** Run the dry run (`gh workflow run release-macos.yml`). Expected: artifact DMG; `codesign --verify --strict` passes on it.
- [ ] **Step 3:** After the user has added the secrets, push tag `v0.4.0-rc.1`. Expected: draft release with a notarized, stapled DMG; on a clean Mac, opening it shows no Gatekeeper warning and `spctl` reports `Notarized Developer ID`.
- [ ] **Step 4:** Write `docs/release/macos-signing.md` (secrets, how to rotate them, how to read a notarization log). Commit `ci: signed and notarized macOS release`.

### Task 35: Windows and Linux release bundles

**Files:**
- Create: `.github/workflows/release-desktop.yml`, `scripts/render-manifest.sh`
- Modify: `apps/desktop/src-tauri/tauri.conf.json` (`bundle.linux.deb.files` for the KRunner runner and its two files; `bundle.windows` WiX and NSIS settings)

**Interfaces:**
- Consumes: Tasks 25–31; gate (Task 24).
- Produces, attached to the same draft release with `.sha256` files: `Furrowly-<v>-windows-x64.msi`, `Furrowly-<v>-windows-x64-setup.exe`, `Furrowly-<v>-windows-x64.zip` (`furrowly.exe`, `furrowly-desktop.exe`, PowerToys plugin folder), `Furrowly-<v>-linux-x86_64.AppImage`, `furrowly_<v>_amd64.deb`, `furrowly-<v>-linux-x86_64.tar.gz` (`furrowly`, `furrowly-desktop`, `furrowly-krunner`, KRunner and D-Bus files, `.desktop` entry, icons); `scripts/render-manifest.sh <template> <version> <sha256> > out` (replaces `@VERSION@` and `@SHA256@`; fails if either is left).

- [ ] **Step 1:** Write the workflow: matrix `windows-latest` and `ubuntu-22.04` (older glibc for AppImage reach); build `furrowly` (and `furrowly-krunner` on Linux) in release, copy to `binaries/furrowly-<triple>`; `cargo tauri build --bundles msi,nsis` / `--bundles appimage,deb`; assemble zip/tar.gz; rename to the names above; sign Windows binaries and installers with `azure/trusted-signing-action` only when the Azure secrets exist; `softprops/action-gh-release` with `draft: true`.
- [ ] **Step 2:** Write `render-manifest.sh` with a self-check: rendering a template containing both placeholders yields neither.
- [ ] **Step 3:** Run `gh workflow run release-desktop.yml` on a branch. Expected: all six artifacts built; `dpkg-deb -c furrowly_*.deb` lists `/usr/bin/furrowly`, `/usr/bin/furrowly-krunner`, `/usr/share/krunner/dbusplugins/furrowly.desktop`.
- [ ] **Step 4:** Commit `ci: Windows and Linux release bundles`.

### Task 36: Homebrew cask

**Files:**
- Create: `packaging/homebrew/furrowly.rb.in`, `.github/workflows/verify-homebrew.yml`

**Interfaces:**
- Consumes: DMG from Task 34, `render-manifest.sh` (Task 35).
- Produces: cask template — `cask "furrowly"`, `version "@VERSION@"`, `sha256 "@SHA256@"`, `url "https://github.com/<owner>/furrowly/releases/download/v#{version}/Furrowly-#{version}-macos-universal.dmg"`, `name "Furrowly"`, `desc "Private, self-growing local web search"`, `depends_on macos: ">= :sonoma"`, `app "Furrowly.app"`, `binary "#{appdir}/Furrowly.app/Contents/MacOS/furrowly"`, `uninstall quit: "dev.furrowly.app", launchctl: "dev.furrowly.core"`, `zap trash: "~/Library/Application Support/dev.furrowly.furrowly"`. Users install with `brew tap <owner>/furrowly https://github.com/<owner>/furrowly && brew install --cask furrowly` (the coordinator commits the rendered cask to `Casks/furrowly.rb` after each release; no separate tap repo).

- [ ] **Step 1:** Write the template and `verify-homebrew.yml` (`on: release: types: [published]` and `workflow_dispatch` with a `version` input; `macos-15`): download the `.sha256`, render, `brew tap-new local/furrowly --no-git`, copy into its `Casks/`, `brew audit --cask --strict local/furrowly/furrowly`, `brew install --cask local/furrowly/furrowly`, then `furrowly --version` prints the version, `spctl -a -vv /Applications/Furrowly.app` says `Notarized Developer ID`, `brew uninstall --cask furrowly` leaves no `/Applications/Furrowly.app`.
- [ ] **Step 2:** Run it against the `v0.4.0-rc.1` release once the user publishes it. Expected: green.
- [ ] **Step 3:** Commit `build: Homebrew cask`.

### Task 37: winget and Scoop

**Files:**
- Create: `packaging/winget/Furrowly.Furrowly.yaml.in`, `Furrowly.Furrowly.installer.yaml.in`, `Furrowly.Furrowly.locale.en-US.yaml.in`, `packaging/scoop/furrowly.json.in`, `.github/workflows/verify-windows-packages.yml`

**Interfaces:**
- Consumes: MSI and zip (Task 35), `render-manifest.sh`.
- Produces: winget manifests v1.9 (`PackageIdentifier: Furrowly.Furrowly`, `InstallerType: wix`, `Scope: user`, x64, `InstallerUrl` → the MSI, `Commands: [furrowly]`); Scoop manifest (`version`, `url` → the zip, `hash`, `bin: "furrowly.exe"`, `shortcuts: [["furrowly-desktop.exe", "Furrowly"]]`, `checkver: "github"`, `autoupdate.url` with `$version`). Users install with `scoop bucket add furrowly https://github.com/<owner>/furrowly && scoop install furrowly` (rendered manifest committed to `bucket/furrowly.json`) or, after the user's winget-pkgs PR merges, `winget install Furrowly.Furrowly`.

- [ ] **Step 1:** Write the templates and the workflow (`windows-latest`, same triggers as Task 36): render both; `winget validate --manifest <dir>`; install the MSI silently (`msiexec /i … /qn`) and assert `furrowly --version` and the Start-menu shortcut exist, then uninstall; install Scoop (`irm get.scoop.sh -outfile install.ps1; .\install.ps1 -RunAsAdmin`), `scoop install .\furrowly.json`, assert `furrowly --version`, `scoop uninstall furrowly`. If `winget` is missing on the runner, the validate step installs it from the `microsoft/winget-cli` release first.
- [ ] **Step 2:** Run against the published release candidate. Expected: green.
- [ ] **Step 3:** Commit `build: winget and Scoop manifests`.

### Task 38: AUR, AppImage and .deb verification

**Files:**
- Create: `packaging/aur/PKGBUILD.in`, `packaging/aur/.SRCINFO.in`, `.github/workflows/verify-linux-packages.yml`

**Interfaces:**
- Consumes: tar.gz, AppImage, .deb (Task 35), `render-manifest.sh`.
- Produces: `furrowly-bin` PKGBUILD (`pkgver=@VERSION@`, `arch=('x86_64')`, `depends=('webkit2gtk-4.1' 'gtk3' 'libayatana-appindicator')`, `optdepends=('plasma-workspace: KRunner integration')`, `source=` the tar.gz, `sha256sums=('@SHA256@')`, `package()` installs the three binaries to `/usr/bin`, the KRunner and D-Bus files, the `.desktop` entry and icons).

- [ ] **Step 1:** Write the templates and the workflow (same triggers as Task 36): job `aur` in `archlinux:latest` (non-root build user): render, `namcap PKGBUILD`, `makepkg -si --noconfirm`, assert `furrowly --version` and `/usr/share/krunner/dbusplugins/furrowly.desktop`; job `deb` in `ubuntu:22.04` and `debian:12`: `apt-get install -y ./furrowly_*.deb`, assert `furrowly --version` and `furrowly-desktop` on `PATH`, `apt-get remove -y furrowly`; job `appimage` on `ubuntu-22.04`: `chmod +x`, `--appimage-extract`, assert `squashfs-root/usr/bin/furrowly --version`, then `xvfb-run -a env FURROWLY_MEASURE_STARTUP=1 ./Furrowly*.AppImage` prints `startup_ms=`.
- [ ] **Step 2:** Run against the published release candidate. Expected: green.
- [ ] **Step 3:** Commit `build: AUR package and Linux install checks`.

### Task 39: Phase 4 benchmarks

**Files:**
- Create: `scripts/bench-desktop.sh` (macOS, Linux), `scripts/bench-desktop.ps1` (Windows), `docs/benchmarks/phase-4.md`

**Interfaces:**
- Consumes: installed apps from Tasks 36–38; memory method from Global Constraints; `FURROWLY_MEASURE_STARTUP` (Tasks 14, 25).

- [ ] **Step 1:** Write the scripts. Each measures, median of 5: idle core memory 10 s after `serve` starts with a 1,000-page index; app + core memory after 10 s idle with one result page shown (macOS app; Tauri window open and window closed); app startup via `FURROWLY_MEASURE_STARTUP=1`; core startup as `service run` → first answered `hello` (a tiny client loop using `furrowly-api` via a hidden `furrowly service ping` command — add it if Phase 2 has none); one hybrid search round trip through IPC and through `http://127.0.0.1:47615/search`. Output a Markdown table.
- [ ] **Step 2:** Coordinator runs the scripts on macOS, Windows and Linux (real machines when available). Expected: tables printed.
- [ ] **Step 3:** Write `docs/benchmarks/phase-4.md`: machine, OS, versions, index size, each number next to its target (core + UI 50–100 MB, idle core 10–30 MB, startup < 300 ms), pass/miss column, and any SOFT-gate deviation accepted in Task 24. Report misses plainly.
- [ ] **Step 4:** Commit `docs: Phase 4 benchmark results`.

---

## Deferred spec items

- **AI toggle** — no AI feature exists through Phase 4 to gate; add the setting with the feature.
- **Safari** — Safari offers no custom default search engine and a Safari Web Extension needs its own app-extension target; Safari users search through the app, Spotlight and Raycast for now.
- **Ulauncher** — its extensions require Python, which the standard install excludes; KRunner covers Linux launchers.
- **Flatpak and an apt repository** — Flatpak's sandbox cannot install the core's socket-activation units or share its socket cleanly, and an apt repo needs hosting and a GPG key; Linux ships AppImage, `.deb` (release asset) and AUR.
- **Core Spotlight indexing of pages** — the App Intent covers Spotlight search; indexing every cached page into Spotlight is a later option.
- **arm64 Windows and Linux builds** — x86_64 only in Phase 4.

## Phase 4 Done When

On clean machines: the notarized macOS app installs with `brew install --cask furrowly` and opens without a Gatekeeper warning; the Windows app installs through Scoop (and winget once the user's PR merges) and the Linux app through AUR, the AppImage and the `.deb`; on each, the core starts as a per-user background service, Chrome or Firefox can use `http://127.0.0.1:47615/search?q=%s` as the default search engine for daily searching, the app's search, reader, settings, index and dashboard views work against the core, and the launcher integration answers queries; `docs/benchmarks/phase-4.md` shows core + UI within 50–100 MB, idle core 10–30 MB and startup under 300 ms on each OS, or a deviation the user accepted at the Task 24 gate; CI is green on macOS, Windows and Linux.
