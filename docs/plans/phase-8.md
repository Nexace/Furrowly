# Phase 8 — Launch: Design, Icon, Production Readiness and Cleanup Implementation Plan

> **Assumes Phases 1–7 are merged (all-phases + Phase 5 + Phase 7); re-check every interface and every claim in "Starting state" against the code before executing.** Phase 7 may add screens and settings this plan lists as conditional.

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship Furrowly as a product: a user-friendly, very pretty desktop UI (blue and orange-red premium palette, Liquid Glass), a designed app icon, every known production issue fixed, and a final cleanup with a sensitive-information scan.

**Architecture:** One brand system drives everything. Design tokens (colour, type, spacing, glass, motion) live in a single JSON file in `design/`, and a small generator emits Swift, CSS and TypeScript from it, so the macOS SwiftUI app and the Tauri app (Windows and Linux) look the same. The engine and API are not redesigned; the UI talks to the core through the existing local API. After UI Tasks 1–15, the engine, API and release pipeline are hardened against the mandatory [Production hardening and launch acceptance plan](phase-8-production-hardening.md), H1–H9; no unnecessary feature expansion. Three decision gates keep the user in charge of taste and policy: palette and icon direction, distribution and signing, and licence.

**Tech Stack:** SwiftUI (macOS 26 Liquid Glass APIs `glassEffect` and `GlassEffectContainer`, with `Material` fallbacks down to macOS 14), Tauri 2 with a web front end (CSS `backdrop-filter` glass, no Electron), SVG masters for the icon, Icon Composer for the macOS 26 layered icon, `cargo-deny`/`cargo-about` for licences, `gitleaks` for the secret scan. No new runtime dependency in `furrowly`.

**Spec:** the user's launch request of 2026-12-08 (below); `docs/plans/phase-4.md` Tasks 25–39 (deferred Tauri UI, release bundles, benchmarks); `docs/benchmarks/phase-5.md` and the Phase 5 and 7 ledgers (parked items); `docs/benchmarks/tauri-memory.md` (UI memory budget).

> The user's words: "a detailed UI which is user friendly and very pretty, uses blue and orangish red premium color palettes, uses liquid glass elements; a plan to design a nice icon; fix every issue to make it production ready; and a final cleanup."

## Starting state (verify first)

- macOS app: SwiftUI, `apps/macos/` (`Furrowly/Views/` Search, Reader, Index, Dashboard, Settings, Placeholders; `FurrowlyKit` view models and DTOs); deployment target **macOS 14.0**, Swift 6, bundle id `dev.furrowly.app`; basic placeholder icon set in `Assets.xcassets/AppIcon.appiconset`.
- Windows and Linux: only the Tauri **spike** (`furrowly-tauri-spike/`, fake results) and its memory measurement; Phase 4 Tasks 25–29 (shell, search, reader, settings, index/dashboard) were deferred and are folded into this phase.
- Launchers: Raycast (`apps/raycast`), PowerToys Run, KRunner, browser extension: each has its own small icon.
- Distribution pipeline exists but is unproven: `.github/workflows/release-*.yml`, `packaging/{homebrew,winget,scoop,aur,linux}`, `scripts/macos/{make-dmg,sign-notarize}.sh`. The user will **not** pay for Apple signing.
- No `LICENSE` or `NOTICE` file; the licence is undecided.
- Open items carried in: Phase 5 (CI on Windows/Linux never run before PR #11, `furrowly-rerank` not in release artifacts, `furrowly` binary 16.1 MB vs the 15 MB target, Marginalia response shape unverified, HTTP route 120 s timeout vs `research` `max_seconds`, Swift/C# DuckDuckGo-removal edits unbuilt), the Phase 4 leftovers (Windows test `oversized_post_closes_only_its_own_page`, Linux memory undercount in `scripts/measure-ui-memory.sh`), and every "later" item in the Phase 5 and Phase 7 ledgers.

## Global Constraints

- **Palette (starting values, finalised at Gate A and verified by Task 2):** Furrow Blue primary `#2F6BFF` (scale 50 `#EEF4FF`, 100 `#DCE8FF`, 300 `#8DB4FF`, 500 `#2F6BFF`, 600 `#1F54E0`, 700 `#1A43B8`, 900 `#0B1F57`); Ember orange-red accent `#FF5A36` (400 `#FF7A4D`, 500 `#FF5A36`, 600 `#E8431F`, 700 `#BC3314`); dark surfaces from deep ink-navy `#0A1230` up to `#16224D`. Blue is the structure colour; Ember marks the single primary action per screen, notifications and brand highlights, never body text.
- **Liquid Glass is the control layer only** (navigation, toolbars, sidebars, floating panels, buttons, search field), never the reading surface. Result cards, reader text and tables sit on opaque or near-opaque surfaces. Glass elements must not stack more than two deep.
- **macOS versions:** real Liquid Glass (`glassEffect`) on macOS 26 and later behind `#available`; macOS 14–25 get the same layout with `Material` backgrounds and the same tokens. The deployment target stays 14.0 unless Gate B changes it.
- **Windows and Linux:** CSS `backdrop-filter` blur with a subtle specular edge; when `prefers-reduced-transparency` is set, or the GPU path is slow, fall back to solid tokens. The Tauri UI budget stays **70 MB** (100 MB total minus the 30 MB idle core), measured with `.github/workflows/measure-ui.yml`; glass must not break it.
- **Accessibility:** WCAG 2.2 AA contrast for all text and controls in light, dark and increased-contrast modes (the accent on white must be checked: `#E8431F` is borderline); full keyboard navigation; VoiceOver, Narrator and Orca labels; honour reduce motion, reduce transparency and increased contrast; minimum hit target 28 pt (macOS) and 32 px (web).
- **Copy:** plain language, no jargon in the UI (say "search provider", not "ProviderChain"); every empty and error state says what happened and what to do next; the no-provider notice stays exactly `No search provider configured; showing local results. Configure one under [[providers]] in furrowly.toml (searxng, tavily or brave), or use --mode local.` in the engine, and the app replaces it with a "Set up search" prompt.
- **Privacy:** no telemetry, no analytics, no network call the user did not ask for (model downloads only on an explicit button; update checks off by default). API keys live in the macOS Keychain or the OS credential store, never in plain files written by the app.
- All earlier Global Constraints still apply: macOS, Windows, Linux in CI; no Electron, Docker, Python runtime, resident LLM or bundled browser; typed errors, no `unwrap` outside tests; fetched content is untrusted.
- **Disk:** one shared `CARGO_TARGET_DIR=~/projects/.cargo-target` plus copy-on-write clones for parallel worktrees; `df -h /System/Volumes/Data` before the first build of a session, stop under 15 GB; delete worktrees, clone targets, release builds and downloaded assets when the phase ends (final task).
- After every task: formatter and linter for the language touched (`cargo fmt --all`, `cargo clippy -p <crate> --all-targets -- -D warnings`, `swift test` in `FurrowlyKit`, `npm test` in the web front end), the task's tests, then `graphify update .`.
- **OpenCode tasks:** the coordinator runs `opencode run -m "opencode-go/deepseek-v4.1-flash#high"` and reviews every diff; OpenCode never commits and never touches signing, licence text or security-sensitive code.

## Decision Gates (the user decides; work stops until answered)

- **Gate A, taste (after Task 3):** approve or adjust the palette, the typography, the glass intensity, and pick one icon direction from three rendered options. Output: `design/BRAND.md` records the decision.
- **Gate B, distribution (before Task 17):** how macOS builds are shipped without paid Apple signing (ad-hoc signed `.dmg` plus Homebrew cask with the quarantine note, or a free-tier alternative), whether `furrowly-rerank` ships in release artifacts, whether to raise the macOS target to 26, and whether to re-baseline the 15 MB binary target or spend effort to meet it.
- **Gate C, licence (before Task 19):** the project licence. Third-party constraints to put in front of the user: Marginalia results are CC-BY-NC-SA, the models are Apache-2.0, `ort` and Tantivy licences, and any GPL/AGPL dependency found by `cargo-deny`.

## Review Focus

1. **A first-run user with no search provider:** sees a friendly "Set up search" path (pick Tavily with its free tier, SearXNG, Brave, Marginalia, or "local only"), not an empty window or a config-file instruction. Test: a first-run UI test with `providers = []` reaches a working local search in three clicks.
2. **A user with transparency or motion reduced, increased contrast, a very large text size, or a non-English system language:** every screen stays readable and usable; nothing is clipped. Test: UI snapshot matrix across those settings.
3. **A user upgrading from any earlier schema (v1 to v8) with a real index:** data survives, links backfill, no multi-minute stall, a clear progress state. Test: migration fixtures from each phase's DB.
4. **A user who pastes a key with stray whitespace, picks the wrong provider, or loses the network:** the app says which, and does not leave a half-saved setting. Test: settings validation and failure-injection tests.
5. **A user on a modest laptop:** glass effects do not drop scrolling below 60 fps in the result list or push UI memory over the 70 MB budget. Test: the `measure-ui` job and a scroll benchmark with 500 results.

## File Structure

- Create `design/tokens.json` (single source of truth), `design/BRAND.md`, `design/icon/` (concept SVGs, master SVG, export script), `design/generate/` (token generator, tests for contrast).
- Create `apps/macos/FurrowlyKit/Sources/FurrowlyKit/Theme/` (generated tokens, glass modifiers) and `apps/macos/Furrowly/Views/` rewrites per screen.
- Create `apps/desktop/` (Tauri 2 app: `src/` web front end, `src-tauri/`), promoted from `furrowly-tauri-spike/`; the spike is deleted in Task 28 once nothing references it.
- Modify the assets of every launcher (`apps/raycast/assets/icon.png`, `extensions/browser/icons/`, `packaging/linux/`) in Task 4.
- Create `LICENSE`, `NOTICE`, `THIRD_PARTY_LICENSES.md` (Task 19), `docs/` user guide pages (Task 25), `docs/benchmarks/phase-8.md`, `docs/launch-checklist.md`.

## Execution Order

| Wave | Tasks (parallel within a wave) |
| --- | --- |
| 0 | 1, 2, 3 then **Gate A** |
| 1 | 4, 5, 6 |
| 2 | 7, 8, 9, 10, 11 (macOS screens) alongside 12, 13, 14, 15 (Tauri screens) |
| 3A | **After UI completion:** H1–H5 from [production hardening](phase-8-production-hardening.md), coordinated with 20, 22, 24 and 26; security policy first, schema changes coordinated, API contract frozen after core fixes |
| 3B | H6–H8 alongside 16, 18, 21, 23, 24, 25, 26, then **Gate B** and **Gate C**, then 17, 19 (all existing tasks remain mandatory) |
| 3C | H9 competitive evidence, beta preparation, release-gate checklist, full three-OS CI; complete H1–H8 before RC and beta acceptance before stable |
| 4 | 27, 28, 29, 30 |

## Workers

| Task | Worker | Reviewer |
| --- | --- | --- |
| 1 Brand brief | Opus (design), user gate | Opus |
| 2 Design tokens and contrast | Sonnet | Sonnet |
| 3 Icon concepts | Opus (design) | Sonnet |
| 4 Icon production | Sonnet | Opus |
| 5, 6 Component libraries | Sonnet | Opus |
| 7–11 macOS screens | Sonnet | Sonnet (Opus for 10, keys) |
| 12–15 Tauri screens | Sonnet | Sonnet |
| 16, 17, 18, 22, 24 CI, release, size, upgrade, performance | Sonnet | Opus |
| 19 Licences | Sonnet, user gate | Opus |
| 20 Security review | Opus | Opus |
| 21, 23, 25, 26 UX audit, accessibility, docs, parked sweep | Sonnet / OpenCode for docs | Sonnet |
| 27 Cleanup and scan | Sonnet, coordinator runs | Opus |
| 28 Spike removal, 29 RC acceptance, 30 final review | coordinator / Opus | Opus |

---

### Task 1: Brand brief

**Files:** Create `design/BRAND.md`.

**Interfaces:** Produces: palette, type scale, spacing scale, radius, shadow and glass recipes, motion curves, voice and tone rules that Tasks 2–15 consume.

- [ ] **Step 1:** Write the brief from the Global Constraints: two palette options (the starting values, plus one alternative with a deeper cobalt and a warmer vermilion), light and dark variants, semantic colours (success, warning, error, info) that do not clash with Ember, type (system San Francisco on macOS, Inter or system UI stack on web, with sizes and weights), 4 pt spacing grid, 12/16/24 radii, glass recipe per elevation (blur radius, tint opacity, specular edge, border), motion (spring parameters, 150–250 ms, reduced-motion replacement), voice rules.
- [ ] **Step 2:** Render a one-page palette board (SVG) and a mock of Search, Reader and Settings in both palette options (static images in `design/mocks/`) so the user can judge taste, not specs.
- [ ] **Step 3:** Commit `docs(design): brand brief and mocks`. Do not start Task 5 or 6 until Gate A.

### Task 2: Design tokens and contrast checks

**Files:** Create `design/tokens.json`, `design/generate/` (generator), `design/generate/tests/`.

**Interfaces:** Consumes: Task 1. Produces: `Theme/Tokens.swift`, `desktop/src/styles/tokens.css`, `desktop/src/tokens.ts`, all generated; token names `color.blue.500`, `color.ember.500`, `surface.ink.900`, `space.4`, `radius.lg`, `glass.regular`, `motion.spring.standard`.

- [ ] **Step 1:** Write the failing tests: every foreground/background pair used for text, icons and focus rings meets WCAG AA in light, dark and increased-contrast sets (`contrast(color.ember.600, white) >= 4.5` fails today if the value is too light, which proves the test bites); no token is unused; generated files are byte-stable.
- [ ] **Step 2:** Run the generator tests, expect FAIL. Implement the generator (Node, no new runtime dependency in the product) and adjust token values until the contrast tests pass; record every adjustment in `design/BRAND.md`.
- [ ] **Step 3:** Run the tests, expect PASS; commit `feat(design): design tokens with contrast checks`.

### Task 3: Icon concepts

**Files:** Create `design/icon/concepts/{a,b,c}.svg`, `design/icon/concepts/board.svg`.

**Interfaces:** Produces: three directions for Gate A. Name meaning: a furrow is a plowed trench, rows converging toward a point.

- [ ] **Step 1:** Draw three directions as SVG on a 1024 grid: (A) converging furrow lines that form a search lens, blue to Ember gradient; (B) a seed sprouting from a furrow inside a glass tile; (C) an abstract "F" built from two furrow strokes. Each with a macOS 26 layered version (background, mid, foreground) and a flat version for Windows and Linux.
- [ ] **Step 2:** Check each at 1024, 256, 64, 32 and 16 px on light and dark backgrounds; drop any that stops reading at 32 px. Put the survivors on `board.svg` and show them to the user (Gate A).
- [ ] **Step 3:** Commit `docs(design): icon concepts`.

### Task 4: Icon production and launcher assets

**Files:** Create `design/icon/master.svg`, `design/icon/export.sh`; modify `apps/macos/Furrowly/Assets.xcassets/AppIcon.appiconset/`, `apps/raycast/assets/icon.png`, `extensions/browser/icons/`, `packaging/linux/`, `furrowly-tauri-spike/src-tauri/icons/` (later `apps/desktop/src-tauri/icons/`).

**Interfaces:** Consumes: Gate A decision. Produces: macOS `AppIcon.icon` (Icon Composer, layered, with the Liquid Glass specular and dark/tinted variants) and a fallback `.icns` for macOS 14–25; Windows `.ico` (16, 24, 32, 48, 64, 128, 256); Linux SVG plus 16–512 PNG; Raycast 512 px; extension 16/48/128; a monochrome menu-bar template glyph; a favicon; an `.svg` for the README.

- [ ] **Step 1:** Write a check script `design/icon/verify.sh` that fails on a missing size, a non-square image, alpha issues, or a template glyph that is not single-colour.
- [ ] **Step 2:** Build the master and the export script; run the check; open each asset once visually (macOS Dock, Finder list, Windows taskbar sizes, GNOME launcher).
- [ ] **Step 3:** Commit `feat(design): app icon and launcher assets`.

### Task 5: macOS component library

**Files:** Create `apps/macos/FurrowlyKit/Sources/FurrowlyKit/Theme/` (`Tokens.swift` generated, `Glass.swift`, `Components/`), tests in `FurrowlyKitTests`.

**Interfaces:** Consumes: Task 2 tokens, Gate A. Produces: `GlassPanel`, `GlassButton(role: .primary|.secondary)`, `GlassSearchField`, `ResultCard`, `Badge`, `Toast`, `EmptyState`, `SettingsRow`; each uses `glassEffect` under `#available(macOS 26, *)` and a `Material` fallback below, takes tokens only (no literal colours), and respects reduce transparency, reduce motion and increased contrast.

- [ ] **Step 1:** Tests: a view-model-level test per component for its states (empty, loading, error, long text, large Dynamic Type), a test that no component references a colour literal (a lint over the sources), and snapshot tests for light, dark, increased contrast, reduce transparency.
- [ ] **Step 2:** Implement; run `swift test`; commit `feat(macos): themed component library`.

### Task 6: Web component library (Tauri)

**Files:** Create `apps/desktop/` skeleton from the spike, `src/components/`, tests (Vitest, Playwright for the visual matrix).

**Interfaces:** Same component set as Task 5 with the same names and states, built on `tokens.css`; glass via `backdrop-filter` with the reduced-transparency fallback; keyboard and ARIA complete.

- [ ] **Step 1:** Tests: component state tests, axe accessibility checks on every component, a CSS test that glass uses tokens only, a bundle-size budget.
- [ ] **Step 2:** Implement; run `npm test`; verify memory with the measure-ui job on a branch push; commit `feat(desktop): themed web components`.

### Tasks 7–11: macOS screens

Each task replaces one area of `apps/macos/Furrowly/Views/` using only Task 5 components, adds view-model tests in `FurrowlyKit`, a snapshot matrix, and a short UI test; commit per task.

- **Task 7 Shell, navigation and onboarding:** glass sidebar and toolbar, first-run flow that installs nothing silently: welcome, "Set up search" (provider choice with free-tier facts, key entry stored in the Keychain, "local only" option), and an optional model step that explains size, licence and the source-build-only reranker status. Review Focus 1 test lives here.
- **Task 8 Search and Reader:** large glass search field, result cards on opaque surfaces with provenance badges, keyboard flow, reader with comfortable measure and code blocks; empty and error states per the copy rule.
- **Task 9 Index and Dashboard:** index size and budget, recent pages, pins, clear-cache with confirmation, link graph "related pages" panel if Phase 5 data exists, honest numbers from `index_status`.
- **Task 10 Settings:** providers (add, test, remove; whitespace-trimmed keys; the test button reports the real error class), reranker and (if Phase 7 shipped it) semantic search toggles with install progress, privacy panel (what leaves the machine), storage budget, advanced (config file path).
- **Task 11 Phase 7 surfaces (only for features Phase 7 shipped):** monitors list and alerts, datasets, find similar, team mode status; a feature that did not ship gets no placeholder.

### Tasks 12–15: Tauri screens (supersede Phase 4 Tasks 25–29)

Same screens and copy as Tasks 7–10 on the web components, wired to the existing local API over the same IPC the spike measured; each ends with the axe checks and a Playwright pass; Task 12 is shell, tray and onboarding; 13 search and reader; 14 settings; 15 index and dashboard. The memory budget job must pass after Task 15 (PASS ≤ 70 MB; SOFT or HARD fails the task).

### Mandatory post-UI production hardening (H1–H9)

After Tasks 1–15, execute [phase-8-production-hardening.md](phase-8-production-hardening.md). It contains implementation examples, repository starting points, failure-injection tests, benchmarking rules, acceptance thresholds and release blockers for scraping, relevance, security, durability, MCP/HTTP, resources, onboarding, diagnostics and beta testing. H tasks extend the existing Tasks 16–26; do not duplicate code or mark a gate passed without recorded evidence. Follow the existing worker/reviewer policy and Gate B/C decisions. No new core runtime dependency, external data transmission or paid benchmark without the required approval.

### Task 16: CI green on all three operating systems

**Files:** `.github/workflows/ci.yml`, whatever the failures need.

- [ ] **Step 1:** Run the full CI on a branch; list every failure by OS. Expected today: Windows `oversized_post_closes_only_its_own_page`, Linux memory script undercount, the reranker worker under the Linux `RLIMIT_AS` cap (the real-model test from Phase 5's fix wave), `ort` download-binaries network access.
- [ ] **Step 2:** Fix root causes; add a CI job that builds `furrowly-api` without its `server` feature and `furrowly-rerank` on all three OSes; require green before Task 29.

### Task 17: Release artifacts and distribution (after Gate B)

**Files:** `.github/workflows/release-*.yml`, `packaging/*`, `scripts/macos/*`.

- [ ] **Step 1:** Implement the Gate B decision: macOS `.dmg` (universal) without paid notarization if so decided, with a documented first-run override and a Homebrew cask; Windows MSI/zip plus winget and Scoop manifests; Linux AppImage, `.deb` and AUR; whether each bundle contains `furrowly-rerank` (and the `models install` check then passes without `--no-worker-check`).
- [ ] **Step 2:** Dry-run the pipeline on a pre-release tag in a fork or a draft release; install each artifact on a clean machine or VM and run the first-run flow; checksums and a `SHA256SUMS` file are published; commit.

### Task 18: Binary size

- [ ] **Step 1:** Measure `furrowly` and each bundle against the Gate B target with `cargo bloat` and `cargo tree -d`; list the top 15 contributors.
- [ ] **Step 2:** Apply the cheapest honest wins (feature trimming, `opt-level = "z"` for more crates, dropping duplicate dependency versions, `strip`), re-measure, and either meet the target or document the re-baseline; never trade away the security checks.

### Task 19: Licences (after Gate C)

- [ ] **Step 1:** Write `LICENSE` per Gate C; run `cargo about` and `cargo deny` for Rust, `license-checker` for npm, and list model and dataset licences; fail on any licence incompatible with the choice.
- [ ] **Step 2:** Generate `THIRD_PARTY_LICENSES.md` and `NOTICE` (Marginalia CC-BY-NC-SA terms, model Apache-2.0, dataset terms); add a CI job that regenerates and diffs them.

### Task 20: Security review

- [ ] **Step 1:** Threat-model and review the surfaces added or changed since Phase 4: the MCP tools, the native `/api/v1` routes, the HTTP compat routes, the local IPC socket permissions, the worker processes (limits, env, hash checks), the model installer, the team-mode listener if Phase 7 shipped it, key storage, the `sanitize` coverage of every agent-facing string. Fix Critical and Important findings in this task.
- [ ] **Step 2:** Add regression tests for each fix; record accepted risks in `docs/security.md`.

### Task 21: UX and copy audit

- [ ] **Step 1:** Walk every screen and every CLI error with a fresh-install checklist (no provider, no network, bad key, blocked site, huge page, empty index, full storage budget, model missing, worker missing); rewrite any message that names an internal concept; add a UI test per fixed state.

### Task 22: Upgrade and migration tests

- [ ] **Step 1:** Build database fixtures at each past `user_version` (1 to 8) from tagged builds; open each with the release build, run a search, `graph rebuild` and `status`, assert data and counts; time the migration on a 500 MB index and assert it shows progress and stays under the stated limit. Fix what fails.

### Task 23: Accessibility pass

- [ ] **Step 1:** VoiceOver (macOS), Narrator (Windows), Orca (Linux) walkthrough of onboarding, search, settings; keyboard-only run; Dynamic Type and 200% zoom; reduce motion, reduce transparency, increased contrast; fix findings and add UI tests.

### Task 24: Performance and memory

- [ ] **Step 1:** Budgets: cold start to first render ≤ 1.5 s, search keystroke to results ≤ 150 ms on a 10,000-page index, scroll 500 results at ≥ 60 fps with glass, idle core RSS ≤ 30 MB, UI memory ≤ 70 MB (Tauri), app bundle sizes recorded in `docs/benchmarks/phase-8.md`. Measure on the benchmark Mac and the CI runners; fix regressions and report misses plainly.

### Task 25: Documentation

- [ ] **Step 1:** README with a three-step quickstart and screenshots, provider setup guide (with verified free-tier facts and dates), privacy page, troubleshooting, a short "how it works" page, contributing and security-reporting notes; link-check in CI. Verify every command in the docs by running it.

### Task 26: Parked-minor sweep

- [ ] **Step 1:** Collect every "later" item from the Phase 5 and Phase 7 ledgers and the final-review triage tables; ship the ones that affect users (for example: link backfill progress, `search_passages` notices reaching MCP agents, cold-start timeout on slow machines, the HTTP route timeout vs `research` `max_seconds`, `retry_after` parsing, Marginalia live-shape check with a real key supplied by the user); park the rest with reasons in `docs/known-issues.md`.

### Task 27: Final cleanup and sensitive-information scan

- [ ] **Step 1:** Run `gitleaks` over the working tree and full history; grep for the user's name, email, home directory paths, internal hostnames, API-key-like strings and `tvly-`/`sk-` prefixes in tracked files and in release artifacts; rewrite or remove any finding (history rewrites need user approval).
- [ ] **Step 2:** Remove stray process files (`docs/plans/*-ledger.md`, `.superpowers/` leftovers, scratch scripts), unused assets and dead code found by `cargo udeps` and a dead-code sweep; keep `eval/` data only where a benchmark doc cites it.
- [ ] **Step 3:** Clean disk: delete worktrees, clone targets, release builds, downloaded datasets and models used in this phase, keeping what the user names; record what was removed.

### Task 28: Remove the Tauri spike

- [ ] **Step 1:** Confirm nothing references `furrowly-tauri-spike/` (workflows, docs, scripts); move anything still needed to `apps/desktop/`; delete the directory; CI green.

### Task 29: Release candidate acceptance

- [ ] **Step 1:** Fill `docs/launch-checklist.md` from a clean install of each artifact on macOS (two OS versions: 26 and 14 or 15), Windows 11 and one Linux distribution: first run, set up search, search, reader, index, upgrade from the previous build, uninstall; attach screenshots; every failure becomes a fix or a documented known issue. Attach the H1–H9 evidence matrix from the production hardening plan; do not waive data loss, critical/important security issues, broken core search/install or invalid licensing. Record PASS/FAIL/NOT RUN and any permitted user-approved waiver.

### Task 30: Final review and finish

- [ ] **Step 1:** Whole-branch review on the most capable model with the checklist, the ledger of rulings and every Gate decision; one fix wave; one scoped re-review; then `superpowers:finishing-a-development-branch`.

## Deferred, with reasons

- **A paid Apple Developer ID and notarization:** the user will not pay; Gate B documents the unsigned path and its first-run friction. Revisit if the user changes their mind.
- **Auto-update:** needs signing and a trust model for update delivery; package managers handle updates for now.
- **Localisation beyond English:** the UI is built string-table ready, but translations are not part of the launch.
- **Mobile apps and a hosted web version:** out of scope.

## Phase 8 Done When

A user on macOS, Windows or Linux can install from a published artifact, see a polished blue and orange-red Liquid Glass UI, set up search in three clicks, search and read, and upgrade without losing data; the icon appears correctly everywhere; CI is green on all three operating systems; licences and notices are in place; the security review has no open Critical or Important findings; the scans in Task 27 are clean; and `docs/benchmarks/phase-8.md` and `docs/launch-checklist.md` state every measured number and every miss plainly. All applicable H1–H8 P0 and required P1 gates pass before RC, and H9 comparative evidence and beta acceptance are complete before stable v1.0; only explicitly permitted user-approved waivers may remain.
