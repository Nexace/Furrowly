# Changelog

## [Unreleased]

- Linux packages now require glibc 2.39 or newer (Ubuntu 24.04+, Debian 13+). The Linux package verification workflows run on those systems, and the `.deb` and AUR packages declare this requirement.

## [1.2.1]

- Linux release builds now run on `ubuntu-24.04`. The `ubuntu-22.04` runner's glibc and libstdc++ were too old to link the prebuilt ONNX Runtime used by `furrowly-rerank`, which made the v1.2.0 Linux release build fail.
- Published downloads for this release: `Furrowly-1.2.1-macos-universal.dmg`; `Furrowly-1.2.1-windows-x64.msi`, `Furrowly-1.2.1-windows-x64-setup.exe` and `Furrowly-1.2.1-windows-x64.zip`; `Furrowly-1.2.1-linux-x86_64.AppImage`, `furrowly_1.2.1_amd64.deb` and `furrowly-1.2.1-linux-x86_64.tar.gz`; plus `SHA256SUMS` and a `.sha256` for each file.

## [1.2.0]

Windows and Linux desktop app, stronger Windows protection for stored keys, more provider and monitor test coverage, and macOS app fixes found in a code audit.

### Windows and Linux desktop app

- New Tauri v2 desktop app in `apps/desktop` for Windows and Linux. It talks to the local core over the user-scoped local socket or named pipe, reuses a running core or starts `furrowly serve` itself, and stops the core it started when you quit from the tray.
- Screens: Search (Local/All/Web/Saved), Reader (Markdown with horizontally scrollable tables and `dir="auto"` text), Index library (expandable sites with Open, Re-index, Pin/Unpin, Delete and Remove site), Monitors (add, check, remove, change log, native notifications for new alerts), Datasets, Dashboard, and Settings (Brave, Tavily, SearXNG and Marginalia with Test, HTTP token reveal/copy/rotate, MCP config snippets, history toggle/clear).
- System tray with Show and Quit; closing the window hides it to the tray. Keyboard shortcuts: `/` focuses search and `1`-`7` switch views. The window can shrink to 640 px and follows light/dark mode.
- Page-derived content is rendered with DOM APIs only (no `innerHTML`), under a strict Content Security Policy. The webview can only call an allowlisted set of core methods.
- Packaging through `Release (Windows and Linux)`: `.msi`, `-setup.exe`, `.AppImage` and `.deb`, bundling `furrowly` and `furrowly-rerank` (plus `furrowly-krunner` and its KRunner files in the `.deb`) and the license texts.

### Windows

- `credentials.toml` is now written with a protected owner-only DACL (your user and SYSTEM, inherited entries removed). Loading checks the DACL and refuses the file with an `icacls` hint if another user has read access, without printing the key. `docs/privacy.md` is updated.

### Tests

- Offline wiremock integration tests for the Brave, Tavily, SearXNG and Marginalia providers: request shape and headers, result parsing, limits, empty results, authentication failures, rate limits and server errors.
- Unit tests for monitor notification formatting on Windows and Linux, notification timeouts, and monitor check deduplication, label sanitization and muting.

### macOS app

- VoiceOver now reads the "On this device" status card in the regular-width sidebar instead of an empty label.
- The Marginalia toggle no longer saves settings while Settings is still loading.
- Saving provider settings shows an error when saving fails after editing only the SearXNG URL.
- SearXNG URL validation rejects `https://` without a host.
- Onboarding disables the Brave Test button until a key is entered or saved, and clears the previous provider error when you switch provider chips.
- Clearing a site's pages or the whole cache collapses the expanded site row instead of leaving it open with stale content.
- Pin/Unpin in an expanded site row shows a confirmation, and Re-index reloads the expanded site's pages even when the URL host differs from the site key.
- Quick Search no longer runs the same search twice after pressing Return, and clears old results when the query is emptied.
- The empty-state "Clear search" button fully resets the search, like the field's clear button.
- In debug demo mode, the Reader window uses the demo core instead of the real one.
- The core launcher clears its termination handler if starting the core fails.

## [1.1.0]

Bug-fix and polish release from end-to-end and UI testing on macOS, Linux and Windows, plus macOS app usability improvements.

### Core, CLI and local API

- When the loopback HTTP port is busy, the core keeps running jobs, datasets and monitors, and retries binding every 10 seconds instead of leaving jobs queued.
- `inspect`, `forget` and `page.get` find pages stored under the post-redirect URL (for example `www.rust-lang.org` stored as `rust-lang.org`).
- Failed index attempts report the real cause (network error, blocked private address, HTTP error) instead of `skipped: robots.txt`; `furrowly map` distinguishes an unreachable `robots.txt` from a disallow rule. `furrowly index <url>` exits 1 when indexing fails.
- `https://react.dev/` no longer returns HTTP 404 to Furrowly: `text/markdown` was removed from the outgoing `Accept` header.
- Dataset rows no longer pick up publisher or author names from JSON-LD (for example Wikipedia's "Contributors to Wikimedia projects").
- `extract` falls back to the HTML `<title>` for a `title` field; search snippets no longer keep leftover Markdown link syntax or backslash escapes.
- Wikipedia math is kept as readable formula text instead of being dropped.
- Stack Exchange specialist results are attributed to `stackexchange` instead of `github`; local ranking weighs title matches more heavily.
- Login-wall detection also checks the page `<title>`.
- Fetch JSON reports `indexed` in snake_case, and cached fetches keep `language`.
- `furrowly jobs ls` shows `partial` with failed/skipped counts when a completed crawl did not finish every item; docs indexing no longer reports duplicate pages as changed.
- `furrowly serve --detach` rejects an invalid `FURROWLY_SOCKET` immediately instead of waiting 10 seconds.
- An explicit `--config <missing file>` is an error instead of silently using defaults.
- `furrowly service` respects `$XDG_CONFIG_HOME` on Linux and reports `systemctl --user` failures.
- One-shot CLI commands shut down the browser and clean up temporary browser profiles; local CLI errors include browser detail.
- `furrowly index <url> --pin` reports why a page could not be pinned.
- Removed doubled error prefixes such as `invalid URL: invalid URL:`.
- Chrome bookmark files whose root folders omit `"type": "folder"` import correctly.
- The local socket stays open after a `Handshake required` error so the client can send `hello`.
- Crawl jobs that finish with failures are no longer reported as fully completed.
- New read-only local API methods `index.pages` and `dataset.list`, and `index.forget` to remove one page (used by the macOS app).

### Windows

- `serve --detach` and `monitor add` no longer leak the caller's stdout/stderr handles, so callers that capture output no longer hang.
- The named pipe is scoped to the data directory, like the Unix socket, so a core on another index no longer makes `doctor` or `restore` think the default index is in use.
- `furrowly.exe` embeds a `longPathAware` manifest, and `doctor` names the 260-character path limit instead of blaming permissions.
- `doctor` says "named pipe" instead of "local socket" on Windows.
- The PowerToys plugin computes the same per-index pipe name and builds without the `CS8604` warning.

### Web UI and browser extension

- Wide tables in the reader scroll horizontally instead of collapsing into narrow vertical strips.
- Search results show the `Cached`/`Live` label once; snippets are cut at word boundaries with an ellipsis.
- Arabic and other right-to-left text renders with `dir="auto"`.
- `/search` paginates past the first 20 results.
- `POST /read` returns 400 for addresses blocked by the private-address policy instead of 500.
- Signing in returns to the page that was requested.
- Pages have a proper heading hierarchy, larger touch targets, labelled row actions and consistent spacing.
- The hybrid-search notice no longer mentions the CLI flag `--mode local`.
- Tavily `/search` returns 400 for an invalid `country`, as the contract says.
- The sign-in page and extension tell users on every platform to run `furrowly api token`; the macOS Settings path is mentioned only as a macOS option.
- The extension follows dark mode, fits its 280 px popup, and lets you set a different loopback port.

### macOS app

- The Datasets tab loads existing datasets, including ones created from the CLI.
- Settings › Privacy can reveal, copy and rotate the browser/API token.
- The Index tab refreshes after adding a URL, and site rows expand into a library browser with Open, Re-index, Pin/Unpin and Delete for each saved page.
- ⌘L, ⇧⌘I and ⇧⌘D focus the existing window instead of opening duplicates.
- The search history list no longer covers the mode chips, and Escape dismisses it; submitting an empty search clears stale results.
- Quick Search clears the previous query, fits narrow windows, and returns from the Reader to its results.
- Onboarding waits for the core and shows the real model size.
- Provider settings cover Brave, Tavily, SearXNG and Marginalia; the Providers tab shows only provider settings.
- MCP snippets use the bundled `furrowly` binary path and confirm when copied.
- Dashboard names the HTTP API instead of "Browser search"; monitor alert history shows correct counts, titles and grammar.
- Removed the disabled "Manage keys" button; hid "Install model" once installed; unified Quick Search on ⌘K; tightened the result focus ring; Escape closes the Reader.
- The window can shrink to 640 px for split-screen use: the sidebar becomes a compact icon rail (with a toggle), and Settings uses a single column when narrow. The default height fits 1280×800 displays.
- Notices in the app no longer mention CLI flags or `furrowly.toml`.

### Docs and packaging

- `docs/contracts/mcp.md` lists all 37 tools.
- `docs/install.md` no longer mentions a `furrowly-desktop.exe` that is not shipped.
- Packaging templates point at `Nexace/Furrowly` instead of the `<owner>` placeholder.

## [1.0.0]

First stable release. Furrowly is a local-first search engine with a private index of the web pages you and your AI agents read. It includes the `furrowly` command line, the `furrowly mcp` MCP server, a local HTTP API, and the macOS app.

### Highlights

- `furrowly fetch <url>` reads and saves a page as clean Markdown; pages read through Furrowly by AI agents are saved the same way.
- Local keyword search over the saved index, with every result marked as coming from the index or the web. Optional search providers: Tavily, SearXNG, Brave and Marginalia.
- `furrowly mcp config --client <claude|cursor|opencode|codex>` adds Furrowly to an agent as an MCP server. The local HTTP API covers the Firecrawl and Tavily endpoints listed in `docs/compat-matrix.md`.
- Monitors report when a watched page or search result changes. Datasets turn a set of pages into a table.
- No telemetry and no update checks; `docs/privacy.md` lists exactly what can leave the computer and when.
- Optional reranker (`minilm-l6-int8`) and semantic search (`minilm-l6-embed-int8`) models are downloaded separately with `furrowly models install`.

### Fixes in 1.0

- Fixed a memory leak in the MCP server.
- The crawler keeps queued pages when a site's `robots.txt` is briefly unreadable and checks `robots.txt` for redirect targets.
- The local API drops clients that stall, and browser sessions no longer leak when a request is cancelled.
- Paging a running job no longer repeats or skips results, and table extraction is bounded.
- `text/markdown` pages are read; main-content extraction falls back to a page's main container.
- Search providers' result counts and response sizes are bounded.
