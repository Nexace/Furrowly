# h8f report (branch phase-8-h8f)

All items (a)-(g) done. Commits: 3 on top of 0e9f605 (see `git log`).

## Changes
- (a) I8: `scrape.rs` `scrape_with`: when the result is a refusal whose text contains "excluded domain", the log `host` is `<refused>` (no host or path). Test: `tests/exclusions.rs::a_refused_excluded_scrape_writes_no_host_or_path_to_the_log` (red first, now green). privacy.md and security.md updated. Not covered: the team audit log "target host" (security.md line 57) is written by the HTTP layer; not touched.
- (b) m2: `ops_cmd.rs` new `breakers_from_diagnostics`: absent or `null` `provider_breakers` -> `Some([])`; a malformed value -> `None`. Two unit tests.
- (c) N5: `doctor::probe_providers` now takes `&Fetcher` and uses `fetcher.no_redirect_client()` inside, so no caller can pass another client. CLI and core redirect test updated (it now exercises the real contract).
- (d) `CountersSnapshot.cache_hit_ratio` is `Option<f64>`: `null` with no lookups. Doctor text shows "n/a". Snapshot `doctor__the_json_shape_is_stable.snap` updated by hand (`null`); test asserts None for fresh counters.
- (e) `tools.rs` `call_tool_as` is now a wrapper over `call_tool_inner`: for `remote` callers, a `Failed` message containing "excluded domain" becomes "the URL is refused by this server's policy". The owner (local) still sees the specific text. Test `a_remote_caller_cannot_read_that_a_domain_is_excluded` (fetch_page, map_site). Re-verified red: with the wrapper disabled the test fails ("refused: excluded domain"), green restored.
- (f) security.md: reworded "every fetch" to "every page fetch through `Fetcher::fetch`", and says provider calls and job webhook deliveries use the guarded clients directly and do not apply the exclusion list (SSRF guard still applies). No code change (providers use fixed or configured base URLs; webhooks use job-owner URLs).
- (g) `jobs/runner.rs` `main_loop`: `expire_api_keys()` now runs first, before `recover_jobs` and webhook replay. Test `tests/jobs.rs::restart_sweeps_expired_keys_before_recovering_their_jobs`: running job of an expired key with recoveries=3; red on old order (job "failed: exceeded 3 recoveries"), green now.

## Tests run (noproxy.sh)
- core lib 1081 passed; core `exclusions` 13, `doctor` 22, `team_store` 23, `jobs` 36 passed; furrowly-http 61 passed (all its suites that matched); furrowly-cli suites passed (8+14+3+8+1+14+34 incl. 2 new unit tests).
- `cargo clippy -p furrowly-core -p furrowly-cli --all-targets -- -D warnings` clean. I did not run the whole workspace or furrowly-http clippy beyond its check as a dependency.
- `cargo fmt --check` is NOT clean on the base tree (many pre-existing diffs in other files); I did not reformat. A few of my new lines may differ from rustfmt (ops_cmd.rs test assert, scrape.rs long line).

## Skipped / open
- Excluded-domain text in job item errors for team callers (job results carry `EngineError::public_message()` = "refused: excluded domain" / "blocked: excluded domain"): not changed, so (e) covers tool-call errors only. Fix would be to map it in the jobs error path for remote owners; ~20 lines, not done.
- Local-owner text unchanged on purpose.
- The `.contains("excluded domain")` matching in (a) and (e) is string-based; a typed `Excluded` refusal would be cleaner.

## Follow-up (e2), done
- `jobs/spec.rs`: `job_results` and `job_errors` pass item errors through `hide_exclusions` for remote callers: "excluded domain" becomes "the URL is refused by this server's policy". The owner still sees the reason. Test `tests/jobs.rs::job_item_errors_do_not_reveal_exclusions_to_a_key` was red first ("refused: excluded domain"), now green; jobs suite 37 passed; clippy clean.
- Still open: webhook payloads for a job (failed/page events carry item or job error text) are not sanitized; I did not check them.
