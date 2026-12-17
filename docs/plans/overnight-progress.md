# Phase 8 overnight run: progress and morning handover (2026-12-17, macOS arm64, Apple M5)

Branch `phase-8`, every item pushed as its own fast-forward commit. Nothing merged into `main`, nothing tagged or released, `~/projects/furrowly-wt/phase-8` untouched. Measured results live in `docs/launch-checklist.md`; this page only points at them. Rulings R19, R25, R27 and R28 were confirmed by the user on 2026-12-16 (`docs/plans/phase-8-ledger.md`).

## 1. What was implemented

- Measured runs recorded in the checklist: binary size, real models, token savings, 10K and 100K latency, 300-URL fetch (twice: harness and Gemini 4 Neon judge), 4 h soak, 1 h soak after the fix, read-only-directory tests as non-root, macOS install/upgrade/rollback/uninstall in a throwaway HOME, OpenCode config-shape check. Docker comparison NOT RUN (Docker not installed).
- `scripts/live_accept.py --save-text`, so an outside judge can read the pages; judge code and all 333 verdicts in `docs/benchmarks/phase-8-runs/h1-live-accept-gemini/`.
- `vendor/rmcp` (rmcp 2.2.0 plus a three-line patch, `[patch.crates-io]`), and `scripts/third-party-licenses.mjs` keeps vendored crates in `THIRD_PARTY_LICENSES.md`.

## 2. What was fixed

Found by the soak, then by a four-reviewer bug scan (Claude Opus, read-only, one area each); each fix has a test except the launchd one.

| Commit | Fix |
| --- | --- |
| 0f6ca6a | `furrowly mcp` leaked about 2.8 KiB per reply (rmcp never reaped finished response-send tasks): idle RSS grew 14 to 30 MiB in 4 h |
| 60a39cb | Quadratic scans: `nests_beyond`, `runs_code`; unbounded feed links per page |
| 030c806 | Unreadable robots.txt deleted the queued URL; robots.txt over 512 KiB stopped every background crawl; robots cache never shrank; redirect targets skipped the robots check |
| d2f65d5 | Settings temp file shared between writers; pacer stalled after a backwards clock step; a monitor event could be pruned by its own insert |
| ce6c00a | Loopback API: unauthenticated slow body held in-flight slots (local DoS) |
| 438c60d | `mcp config --client codex` could write invalid TOML; export kept a loose file mode; macOS `service install`/`uninstall` not idempotent (no test: needs launchctl) |
| f12fdf2 | `rrf_merge` double-counted a repeated URL; Brave/Tavily count above 20 lost all live results; provider bodies had no size cap |
| a7048fd | One HTML table could expand to about 1 GB (remote `extract`) |
| 1e2d2c7 | Paging a running job could repeat one item and skip another |
| 428cbb7 | `text/markdown` pages were refused as an unsupported content type (docs.docker.com/get-started) |
| 9ea2bf3 | Extraction: fall back to the page's marked main container when Readability kept under half of it (git-scm man pages, news home pages); 300-URL judge result 88.3% -> 94.3% |
| 596e652 | Jobs: a dead key's job is cancelled on recovery, the shutdown pause is retried, a job-item timeout counts as a deadline drop |
| d70b808 | Loopback API: header-read timeout (10 s); map-route hidden-host test; passage tie-break |
| 870c509 | A cancelled browser open or close leaked its session slot until restart (test fails without the fix, checked) |

## 3. Tests and actual results

- Clippy `-D warnings`, whole workspace, release: clean. `cargo fmt --all -- --check`: clean.
- Release workspace tests excluding `furrowly-cli`, with the real models: 2,356 passed, 0 failed, 5 ignored.
- `furrowly-cli` in a debug build: 266 passed, 0 failed, 1 ignored. **Its tests only pass in a debug build**: a release build refuses loopback fixtures and the fake worker, so `cargo test --release` shows 36 failures in 10 `furrowly-cli` test binaries (26 are "private or reserved address"). Not a product bug; CI should keep running them in debug.
- Not re-run after the fixes: the browser tests ran (25/25 with Brave), the Gemini judge and the 4 h soak did not. The 1 h soak ran on the fixed build (flat RSS).

## 4. How to launch and use

- Build: `cargo build --release -p furrowly-cli` (about 2.5 min on this Mac; set `CARGO_TARGET_DIR` and `CARGO_INCREMENTAL=0`). Binary 17,245,784 B stripped.
- Install the CLI archive: `scripts/macos/make-release-archive.sh <binary> <outdir>`, copy `furrowly` to `~/.local/bin`, `furrowly doctor`. Models are separate: `furrowly models install minilm-l6-int8 --yes`, `furrowly models install minilm-l6-embed-int8 --yes`.
- Agents: `furrowly mcp config --client <claude|cursor|opencode|codex> --dry-run`, then `--apply`.
- Uninstall: `scripts/macos/uninstall.sh --dry-run`, then `--yes` (`--delete-data` to remove the index).
- Soak: `python3 scripts/h6_measure.py soak --bin <release furrowly> --out <csv> --hours 4` (plug in, `caffeinate -i`).

## 5. Limitations and blockers

- 300-URL live fetch: Gemini 4 Neon 94.3% after the main-container fallback (88.3% before; harness 78.4%; my own non-blind review 95.2%); the 95% target is still just missed by the independent judge. The fallback parses each HTML page twice (cost not measured) and may have cost two pages (loc.gov/about, sciencedaily.com/news). Causes: man pages returned as the OPTIONS section only (git-scm), news and blog home pages without headlines, JS-rendered docs home pages, 5 failing PDFs. Still failing: 5 PDFs (over the deliberate 300-page cap, encrypted, or a timeout), cdc.gov (403), Apple SwiftUI, NASA missions and a few home pages. I tried the Readability `DomSmoothie` mode first: better on 2 of 9 pages, so it was not adopted.
- Soak: 4 h run missed the 30 MB RSS gate at hour 4 (the cause is fixed; the 4 h figure was not re-measured). The soak harness has no crawl (refused in release), browser, rerank or monitor leg. 24 h NOT RUN.
- 100K scale: no budget agreed, result published only.
- macOS install check is a throwaway HOME, not a clean machine: no DMG, Gatekeeper first run or launch agents, no older release to upgrade from.
- Windows and Linux NOT RUN on this machine.
- Bug scan limits: reviewers did not cover `poller.rs` beyond robots, worker timeouts, all of `tools.rs`, or whether the loopback server times out slow request headers. A forward wall-clock jump can still prune monitor events by age. Running-job pages now hold back results above the lowest unfinished item until it settles.
- rmcp: remove `vendor/rmcp` and the patch when moving to rmcp 3.x (3.x changes `call_tool`'s return type).

## 6. Decisions I made on my own

- Vendored rmcp 2.2.0 with a patch instead of moving to rmcp 3.x (keeps the frozen MCP wire behaviour).
- Used Gemini 4 Neon through the already signed-in Antigravity CLI (`agy`) as the independent judge, in an empty directory, plan mode, no tools, shown no earlier verdict. Used Claude Opus subagents (effort high, read-only) for the bug scan. OpenCode (`opencode-go/deepseek-v4.1-flash`, max or high, already configured) wrote the extraction fallback, the markdown content-type fix, the job fixes and the loopback header timeout, each in its own worktree; I reviewed every diff, re-ran the tests and left out its 277-line hand-written heap for `find_similar` (performance-critical, no failing test).
- Chose a running-jobs prefix rule over a schema change for job paging (a finish-order counter would need migration v11).
- Did not change the Readability mode, the `furrowly doctor` "FAILED" label on an empty install (documented, exit 3) or the frozen contracts.
- Ran `mo clean` after the user's yes (Trash included): 3.42 GB removed, free space 274.66 GB against the 315 GB target, which Mole cannot reach (biggest consumers are Applications 44 GB, home folder 41 GB, `~/Library` 35 GB, `/Library` 17 GB).

## Left for you

A 100K latency budget; a person's blind review of the 300-URL fetch (the 95% target is open); the beta cohort; Docker comparison; merging PR #15 and anything into `main`, tagging, releasing.
