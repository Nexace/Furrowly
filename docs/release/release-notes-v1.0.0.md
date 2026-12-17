# Furrowly 1.0.0

Furrowly is a small, self-hosted search engine that builds a private index of the web pages you and your AI agents read. It has a command line (`furrowly`), an MCP server for AI agents (`furrowly mcp`), a local HTTP API, and a macOS app. Everything runs on your computer; there is no telemetry and no update check ([docs/privacy.md](https://github.com/Nexace/Furrowly/blob/main/docs/privacy.md)).

This is the first release. **Read the status section below before you rely on it: several launch gates were not met or not run, and they are listed, not hidden.**

## Download

- **macOS (Apple silicon):** `furrowly-macos-arm64.tar.gz` (the command line program, with `SHA256SUMS`), and a DMG with the app when the release workflow attached one. Neither is notarized (they are signed ad hoc), so macOS blocks the first launch: follow [docs/install.md](https://github.com/Nexace/Furrowly/blob/main/docs/install.md) (right-click > Open, or Privacy & Security > Open Anyway).
- Windows and Linux: build from source (`cargo build --release -p furrowly-cli`, Rust 1.92 or newer). No Windows or Linux download is part of this release.

## Download the two models separately after install

No Furrowly download contains a model. Reranking and semantic search are off until you download the model each one needs, once, after you install:

```sh
furrowly models install minilm-l6-int8          # reranker
furrowly models install minilm-l6-embed-int8    # embeddings for semantic search
```

Each is about 24 MB and is checksum-verified. Then set `[rerank] enabled = true` and/or `[semantic] enabled = true` in `furrowly.toml`. Furrowly works without them; keyword search is the default.

## What was measured (macOS 27.2.1, Apple M5, 16 GB, 2026-12-15 to 2026-12-17)

Every row is in [docs/launch-checklist.md](https://github.com/Nexace/Furrowly/blob/main/docs/launch-checklist.md) with its numbers, commands and limits.

| Gate | Result |
| --- | --- |
| Binary size, stripped, macOS arm64, cap 18,000,000 B | **PASS**: 17,362,408 B (637,592 B under the cap), measured on the final 1.0.0 tree |
| Real models: install, checksum, worker tests, worker peak memory (about 371 MB, cap 500 MB) | **PASS** |
| 10,000-page index, warm: keyword p95 / semantic p95 (limits 30 / 50 ms) | **PASS**: 20.7 to 21.7 ms / 28.3 to 28.5 ms (3 runs, on AC power) |
| Token savings for an agent reading pages (108 runs, Sonnet 5.5) | **PASS (scoped)**: median input tokens 23% lower (cold) and 47% lower (warm) than fetching whole pages; answers correct in 92% of runs in every arm |
| Soak, 1 hour, after the memory fix | **PASS for that run**: idle memory flat at about 22 MiB, no errors |
| 100,000-page index | **PARTIAL**: measured and published (keyword p95 264 ms, semantic p95 305 ms, 287 MB database); no budget was agreed to judge it against |
| Soak, 4 hours, before the memory fix | **PARTIAL**: no errors, but idle memory rose from 14 to 30 MiB and missed the 30 MB gate at hour 4. The cause (a per-request leak in the MCP library) is fixed; the 4 hour run was not repeated |
| **Live fetch of 300 real URLs: 95% of accessible pages usable** | **FAIL: 94.3%** (299 of 317 pages) as judged by Gemini 4 Neon, which was not shown any earlier verdict. It was 88.3% before a late extraction fix. An earlier automatic check and a non-blind review of mine gave 78.7% and 95.2%; the independent judge's number is the one that counts |
| Clean install, upgrade, rollback, uninstall on macOS | **PARTIAL**: run in a throwaway home folder with one build, not on a clean machine; no DMG, Gatekeeper first-run or launch-agent step was exercised |
| Idle memory with the reranker on | **PARTIAL**: 2 of 3 runs within the margin; the baseline varies more than the margin |
| Firecrawl Local comparison | **NOT RUN** (Docker is not installed on the test Mac) |
| 24 hour soak | **NOT RUN** (a 4 hour run was chosen instead) |
| Beta cohort | **NOT RUN** |
| Windows and Linux manual checks | **NOT RUN**; CI builds and tests them, nothing was run by hand |

## Known limits

- PDFs over 300 pages and encrypted PDFs are refused by design. News and blog home pages and pages that need a script to render can still come back with part of their content.
- The macOS app and DMG are not notarized.
- Search providers (Tavily, SearXNG, Brave, Marginalia) are optional and none is configured by default.
- The app screenshots in the README use demo data.

## Changes since the last tagged work

Hardening done for this release: a memory leak in the MCP server fixed; the crawler now keeps queued URLs when a site's robots.txt is briefly unreadable and checks robots.txt for redirect targets; the local API drops clients that stall; browser sessions no longer leak when a request is cancelled; paging a running job no longer repeats or skips results; table extraction is bounded; `text/markdown` pages are read; main-content extraction falls back to the page's main container. The full list is in [docs/plans/overnight-progress.md](https://github.com/Nexace/Furrowly/blob/main/docs/plans/overnight-progress.md).
