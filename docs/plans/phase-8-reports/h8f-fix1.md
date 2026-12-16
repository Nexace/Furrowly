# h8f fix round 1 (branch phase-8-h8f)

Answers docs/plans/phase-8-reports/h8f-review.md (Important 1, Minor 1-8). Four code/doc commits
on top of 592cb3b: 2dae71a, 2d22e54, eea41fe, f31e414. No Cargo.toml/Cargo.lock change, no
schema change, nothing under apps/.

## Changes per finding

- **Important 1 (compat routes leak the exclusion list).** One mapping in core:
  `engine::public_text_for(remote, message)` and `EngineError::public_message_for(remote)`
  (consts `EXCLUDED_TEXT`, `REMOTE_POLICY_REFUSAL` moved from tools.rs to engine.rs). Used by:
  `call_tool_as` (any `ToolError::Failed`), `jobs::spec::hide_exclusions`, Firecrawl
  `engine_fail(e, remote)` (v2/v1 scrape, v2/v1 map, json-format extract incl. the page-error
  text), Tavily `engine_error(e, remote)` (search), the Tavily answer-skipped notice and
  `/extract` `failed_results[].error`. `map_links` and both map handlers now take the caller
  (`Who`). Local `api.rs` index/visit pass `remote = false` (owner-only routes).
  Test: furrowly-http `tests/team.rs::compat_routes_do_not_reveal_exclusions_to_a_key` posts an
  excluded host to `/v2/scrape`, `/v1/scrape`, `/v2/map`, `/v1/map`, `/extract` with an Index key
  (generic text, no "exclu") and through the local router with the owner token ("excluded
  domain"). Red before the fix (`/v2/scrape: {"error":"refused: excluded domain"}`), green after.
- **Minor 3 (`index_url` skip).** `index_url` tool maps the skipped reason with
  `public_text_for`. Test: extended `tools::tests::a_remote_caller_cannot_read_that_a_domain_is_excluded`
  (key reads `skipped: the URL is refused by this server's policy`, owner reads
  `skipped: excluded domain`). Red first, green after.
- **Minor 4 (monitor errors).** `record_failure` uses `public_message_for(monitor.owner.is_some())`,
  so `last_error`, the `monitor_check` reason, the error-event summary and therefore the error
  webhook summary of a key-owned monitor carry the generic text; owner monitors unchanged.
  Test: `tests/monitors.rs::a_keys_monitor_errors_do_not_reveal_exclusions` (3 failing checks
  each, key monitor vs own monitor). Red first, green after.
- **Minor 7 + 8 (sweep ordering, replay filter, ignored sweep).** Monitor runner `main_loop` now
  calls `expire_api_keys` before `replay_unsent`. `MonitorStore::unsent_events(since, now, limit)`
  and `JobStore::unsent_final_events(now)` add `owner IS NULL OR owner NOT IN
  (inactive_key_ids_sql(now))`. Both runners log a failed start-up sweep to stderr with a fixed
  text (no key id, URL or error detail). Test: `tests/team_store.rs::replay_skips_events_of_owners_whose_keys_are_inactive`
  (expired-not-swept key and revoked key are skipped for both queries; owner and live key kept).
  Red verified by disabling the filter clause (3 ids returned instead of 2), green with it.
- **Minor 1 (`<refused>` from text).** `scrape_with` hides the host when
  `Fetcher::is_excluded(parsed URL)` holds (new 3-line pub method over the shared exclusion set),
  whatever the error; it still also hides it when the error names the exclusion (a refused
  redirect hop to an excluded host). Test:
  `tests/exclusions.rs::an_excluded_host_refused_for_another_reason_writes_no_host_to_the_log`
  (credentialed URL, refused before the exclusion check). Red first (`www.secret-bank.example`
  logged), green after.
- **Minor 2 (docs, export).** Chose the doc route, not filtering in `write_export`: privacy.md and
  security.md now say exclusion does not remove earlier log lines and the export (last 200 lines)
  can contain them.
- **Minor 5 (docs).** security.md exception list now names job and monitor webhooks, GitHub and
  Raindrop imports and model downloads; also says the SSRF guard still applies. security.md
  "Local only" bullet documents the generic text for team keys.
- **Minor 6.** `ops_cmd` test renamed to
  `breakers_are_read_and_a_malformed_field_is_not_a_breaker_list`. No behaviour change.

## Tests run (all through scripts/noproxy.sh, CARGO_TARGET_DIR=/home/user/cargo-target)

- `cargo test -p furrowly-core --lib --test exclusions --test jobs --test monitors --test team_store --test doctor`:
  lib 1081 passed (1 ignored), doctor 22, exclusions 14, jobs 37, monitors 22, team_store 24.
- `cargo test -p furrowly-http`: lib 61, extension 26, firecrawl 17, firecrawl_jobs 18,
  firecrawl_v1 11, guard 18, h5_contract 4, native 6, pages 37, session 9, tavily 16, team 53.
- `cargo test -p furrowly-cli`: all suites passed (unit 54 + 1 ignored, cli_ops 14, serve 11,
  mcp 19, acceptance 6+8, others as listed by cargo; 0 failures).
- `cargo clippy -p furrowly-core -p furrowly-http -p furrowly-cli --all-targets -- -D warnings`: clean.

## Decisions

- Kept string detection (`contains("excluded domain")`) behind one helper rather than a typed
  `EngineError::Excluded`: the text also arrives as `FetchError::Blocked` from redirect hops,
  browser refusals and stored job/monitor strings, so a typed variant would still need the
  string path for stored data.
- Key-owned monitors store the generic text, so the owner reading such a monitor also sees the
  generic text (the reviewer's first option). Owner monitors keep the reason.
- Export: documented instead of filtered (filtering needs the exclusion list in the CLI export
  path and would hide lines only by current list; documenting is accurate and cheap).

## Risks / not done

- The generic text is itself distinctive: for a plain public https URL, "the URL is refused by
  this server's policy" is only produced by the exclusion list, so a key can still infer an
  exclusion by elimination. Fixing that would mean disguising the refusal (e.g. as a fetch
  failure) or mapping every policy refusal to one text; not done, flag for the final review.
- Residual race noted by the review (a key expiring in the milliseconds between sweep and
  recovery) is now covered for replay by the query filter, but `recover_jobs` itself does not
  filter owners.
- Local-only routes (pages, api.rs index/visit) keep the specific text by design.
- rustfmt not run on the whole tree (base tree is not fmt-clean); new lines kept under 100 cols.

# Round 2 (fixes for h8f-rereview1)

## Changes per finding

- **Important 1 (`extract` tool page errors).** `extract` now takes `caller.remote` and maps each
  `pages[].error`, each page's `notices` and the response `notices` with `public_text_for`
  (new `public_texts` helper). The glob `Target::Failed` text lands in the same field and is
  covered. Test: extended `tools::tests::a_remote_caller_cannot_read_that_a_domain_is_excluded`
  with `extract` for a URL and for a glob (`.../*`): key reads the generic text, owner reads
  `excluded domain`. Red first (`refused: excluded domain`), green after.
- **Important 2 (`/v2/extract` job creation).** `start_extract` maps the `extract_urls` error
  through new `JobsError::for_caller(remote)` (`Invalid` text via `public_text_for`). Also, as
  the reviewer suggested, `call_tool_as` now maps `ToolError::InvalidArgs` the same way as
  `Failed`, so a future tool path that returns an engine message as invalid args is covered by
  default. Test: `tests/team.rs::compat_routes_do_not_reveal_exclusions_to_a_key` adds
  `POST /v2/extract {"urls":["<site>/*"],"schema":{...}}` (key: generic text; owner through the
  local router: `excluded domain`). Red first (`{"error":"refused: excluded domain"}`), green after.
- **Minor (unmapped Ok-output notices).** `web_search` takes `remote`: the answer-skipped notice
  uses `public_message_for(remote)` and the whole notices list goes through `public_texts`.
  `research` takes `remote` and maps every `SourceStatus::Failed` text
  (`hide_source_exclusions`) before the bundle is rendered or serialized. Test:
  `tools::tests::research_source_failures_hide_exclusions_from_a_remote_caller` (unit test of the
  helper; red with a no-op stub, green after). The web_search notice is not separately tested:
  `Engine::answer` turns its own failures into `Ok` notices, so the `Err` branch is effectively
  unreachable; the mapping is there for consistency.
- **Minor (one constant).** Every refusal site now builds its text from
  `engine::EXCLUDED_TEXT`: fetch.rs (3), scrape.rs (3), map.rs, engine.rs (index skip),
  monitor/runner.rs, docs/ingest.rs, tools.rs (`browser_open`, `browser_navigate`) and http
  api.rs (owner-only 403). No literal `"excluded domain"` is left in non-test code except the
  constant itself.
- **Minor (`recover_jobs` labels a dead key's job failed).** Not changed. It needs the SQL turned
  into a `format!` with `inactive_key_ids_sql("unixepoch()")` plus a test, which is more than a
  one-line change. Impact stays the terminal label only (no fetch, no webhook: the replay filter
  skips it).
- **Not changed (per coordinator):** the generic text itself; it remains distinguishable by
  elimination (accepted risk recorded by the coordinator).

## Sweep for remaining team-reachable exclusion text

Grepped every `public_message()`, `to_string()` and `"excluded"` literal in furrowly-core and
furrowly-http, and every team-reachable route (`/search`, `/extract`, `/v2|v1/scrape`,
`/v2|v1/map`, `/v2|v1/crawl[/{id}[/errors]]`, `/v2/batch/scrape[/{id}/errors]`,
`/v2/extract[/{id}]`, `/api/v1/tools/{name}`). Found and fixed in this round: the four items
above. Checked and clean:
- Job status, results and errors (`job_results`, `job_errors` via `hide_exclusions`); the extract
  job result only holds successful pages (a page error becomes an item error) and its notices
  come from successful pages.
- Job-level `error` and the final job webhook: fixed texts only (`Runner::fail`, recovery,
  expiry, size cap). Page webhooks carry successful documents only.
- Scrape notices `render failed: ...` and the stale-copy `refresh failed (...)` notice: a remote
  caller is always `render: never` (`restrict_scrape`/`restrict_render`), and an exclusion
  refusal is `SkippedPolicy`, which never takes the stale-copy path.
- Monitor add/check/list/log tools: errors go through `failed` and `call_tool_as`; stored
  key-monitor errors are generic since round 1.
- Tavily `x-furrowly-notices`: search and answer notices hold no exclusion text (search hides
  excluded hosts; advanced-answer fetch failures become a fixed "could not be fetched" notice).
- `crawler.rs` failure reasons: owner background crawl only, not reachable by a key.
- `excluded_domains` tool: unknown to a key. Pages and api.rs routes: owner only.

## Tests run (scripts/noproxy.sh, CARGO_TARGET_DIR=/home/user/cargo-target)

- `cargo test -p furrowly-core --lib --test exclusions --test jobs --test monitors --test team_store`:
  lib 1082 passed (1 ignored), exclusions 14, jobs 37, monitors 22, team_store 24.
- `cargo test -p furrowly-http --test firecrawl --test firecrawl_jobs --test firecrawl_v1
  --test tavily --test team --test native`: 17, 18, 11, 16, 53, 6, all passed.
- `cargo clippy -p furrowly-core -p furrowly-http --all-targets -- -D warnings`: clean.

## Docs

security.md "Local only" bullet now lists the extract page errors and notices, research source
failures, web_search notices and `/v2/extract` job creation among the paths that read the
generic text.
