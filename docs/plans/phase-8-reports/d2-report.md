# D2 report: end-to-end deadline for budgeted retrieval and research (H5 plan line 59)

Branch `phase-8-d2` (from `phase-8` bb85e94). Status: DONE.

## What changed

Core (`furrowly-core`)
- `status.rs`: `MIN_DEADLINE` 100 ms, `MAX_DEADLINE` 120 s, `deadline_from_ms` (clamps, never
  rejects), `DEADLINE_NOTICE` = `deadline reached: partial results (budget_exhausted)`, and
  `within(deadline, fut)` (timeout_at; dropping the future cancels in-flight work).
- `research/mod.rs`: `ResearchRequest.deadline: Option<Duration>`; the run stops at the
  earlier of it and `max_seconds`; the post-deadline grace is `min(500 ms, limit)`; whenever
  `Limit::Time` is hit the bundle gets `DEADLINE_NOTICE` (also for the old `max_seconds` cut).
- `tools.rs`: optional `deadline_ms` on `research`, `web_search`, `search_passages`
  (schema via the arg structs). `web_search`: search cut -> `results:[]` + notice; answer
  cut -> results kept, `answer skipped: <notice>`. `search_passages`: cut -> `passages:[]`,
  `truncated:true`, `next_cursor:null`, notice. Native HTTP gets this through
  `/api/v1/tools/{name}` unchanged.

HTTP (`furrowly-http`)
- Firecrawl `/v1/scrape` and `/v2/scrape` (`scrape_document`): `timeout` (already clamped
  1000..120000 ms) is now one deadline for page + `json` extraction. Page late -> 408
  `Scrape timed out (budget_exhausted)`; only extraction late -> page returned without `json`,
  `data.warning` names the deadline. Before, `timeout` bounded renders only.
- Tavily `/search`: new optional `timeout` (seconds, 1-60, else 422, same as `/extract`);
  provider search, local passages, `include_raw_content` fetches (JoinSet aborted) and the
  answer stop at it; partial body + `X-Furrowly-Notices`. `/extract`: `timeout` now also
  bounds the whole batch; unfinished URLs go to `failed_results` with
  `status:"budget_exhausted"`, `retryable:true`, plus the notices header.

Docs: `docs/contracts/{mcp,native-http,firecrawl,tavily}.md` (additive field, semantics,
what is not covered); H5 row in `docs/launch-checklist.md` (only what was run).

## Tests (tests first: red commits c32addf (core) and 20613ac (HTTP); green b62839c, c1c0c27)

- New `crates/furrowly-core/tests/deadline.rs` (5): research with 3 s slow page vs 500 ms
  deadline via `call_tool` (elapsed < 1.5 s, notice, `limits_hit:time`, source `timed_out`);
  web_search with 3 s slow SearXNG vs 500 ms; search_passages accepts deadline; out-of-range
  clamped; schema advertises `deadline_ms` on the three tools. Red: 2 timing tests took ~3.0 s.
- `crates/furrowly-http/tests/firecrawl.rs` +2: slow page (3 s) vs `timeout:1000` on v1 and
  v2 -> 408 in < 2 s; slow LLM (3 s) with json format -> markdown kept, no `json`, warning.
  Red: both ~3 s.
- `crates/furrowly-http/tests/tavily.rs` +3: extract 1 fast + 5 slow URLs, `timeout:1` -> 1
  result, 5 `budget_exhausted` failed, < 2 s (red: 6.0 s); search with slow provider (red 3 s);
  search with `include_raw_content` and one slow page keeps both results, fast raw content.
- `research.rs`: three `ResearchRequest` literals got `deadline: None` (no assertion changed).

Commands (Linux x86_64, CARGO_TARGET_DIR=/home/user/cargo-target, CARGO_INCREMENTAL=0):
- `scripts/noproxy.sh cargo test --no-fail-fast -p furrowly-core -p furrowly-http -p furrowly-cli`:
  82 test binaries, 2366 passed, 2 failed, 5 ignored. The 2 failures are the known
  environment ones (`fetch_bytes_respects_cap_without_content_length`,
  `mixed_dns_answer_uses_only_public`).
- `cargo clippy -p furrowly-core -p furrowly-http --all-targets -- -D warnings`: clean.
- `cargo build --release -p furrowly-cli`, stripped copy: 22,321,264 B; base at bb85e94
  22,284,784 B; delta +36,480 B. (The 18,000,000 B cap is a macOS arm64 figure, not
  comparable here.)

## Decisions

- Field names reuse what clients already send: Firecrawl `timeout` (ms), Tavily `timeout`
  (s); MCP/native get new `deadline_ms`. Server maxima: 120 s (MCP/native/Firecrawl, matching
  research `MAX_SECONDS`), 60 s (Tavily, existing `/extract` limit). The 150 s route ceiling
  stays the last stop.
- MCP/native out-of-range `deadline_ms` is clamped (tool convention); Tavily search
  `timeout` is validated like `/extract` (422) for consistency within that surface.
- Deadline cuts never fail the call except a Firecrawl single scrape whose page is not in
  (408, Firecrawl's own timeout status); everything else returns partial results + notice.
- Without the new field, MCP/native/Tavily search behaviour is unchanged.

## Skipped / not covered

- Firecrawl crawl, batch-scrape and `/v2/extract` jobs: per-page `timeout` still bounds
  renders only (jobs have their own limits/cancel). Documented in firecrawl.md.
- `search_passages` is local only: on a cut the response is immediate, but a SQLite query
  already on the blocking thread runs to completion there (result discarded). Documented.
- Stale comment on `scrape_document` ("shared by ... crawl and batch jobs") left as is; it
  is not used by jobs.
- `rustfmt` on the whole crate rewrites unrelated pre-existing code; only touched hunks were
  formatted.

## Risks

- Firecrawl scrape with a long browser render plus actions can now be cut at `timeout`
  rather than at the render budget (2x timeout + slack): this matches Firecrawl's meaning but
  a slow action script that used to succeed slightly past `timeout` now gets 408.
- Research now always adds the deadline notice when the time limit hit, including the old
  `max_seconds` path (additive text in `notices[]`).
- Timing tests use 1 s slack over the deadline; a very loaded CI box could flake them.
