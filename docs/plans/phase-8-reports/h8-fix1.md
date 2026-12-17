# H8 fix round 1

Status: fixed all Important except I8's excluded-domain part (deferred to after h3c merge).

## Decisions
- I3 correlation IDs: REMOVED the claim, did not build linkage. Log lines carry a per-event `event_id` (renamed from correlation_id; `job_id` dropped). Checklist row says NOT DONE; docs say so.
- I7: removed the unmeasured model_loads/model_unloads counters entirely. `retries` and `queue_depth` are Option: null in log-sourced counters (doctor prints "not recorded"). Renamed scrape_failures -> scrape_outcomes. Hard-coded "retries":0 removed from the scrape event.
- I8: scrape log records host only (no path/query/userinfo), via log_host. forget does not clear the log: documented in privacy.md and security.md (file list + not-removed list). DEFERRED: not logging excluded-domain / skipped_policy URLs (needs h3c).
- I1/I2: probe moved into core (`doctor::probe_providers`), CLI uses Fetcher::no_redirect_client(); reason uses ProviderError::public_message. CLI Cargo.toml reverted (no reqwest dep).
- I9: redact_text rewritten (key substring match, any-case URL anywhere in a word, Authorization rest-of-line, whitespace kept); object keys by substring (key_configured exempt) plus headers.
- I4: vector_backlog on pre-v9 is UNTESTED (not FAILED). I5: Brave/Tavily without key DEGRADED. I6: worker checked whenever either model is enabled. m1: browser override missing -> DEGRADED, not found -> SKIPPED.
- Minors done: m1, m2, m3 (unknown breaker state -> "unknown"), m5 (home as ~, partial file removed on write error, summary text; no separate preview mode), m6 (existing export file exits 3), m9 (log file 0600; no cross-process lock), m10 (renamed provider_breakers, documented in local-api.md; no contract fixture), m11, m12 (checklist rows now PARTIAL, MB wording).
- Minors skipped: m4 (non-index checks still skipped when index unreadable), m7 (counters scope documented, not widened), m8 (no async log writer, no local_search bench run), m9 cross-process rotation lock, m10 fixture under fixtures/v1/added.

## Failing-first
Unit tests written and run red before the fix: redaction_bypasses_are_closed (failed on Authorization: Basic). The new core tests (probe, providers key, worker, browser, v8 doctor) and CLI tests were written in the same step as the code; the CLI-level tests passed against the old CLI once core redaction was fixed, so they are guards, not proofs of the old bug. The I4 upgrade test, I5/I6 tests were not run red separately.

## Tests (CARGO_INCREMENTAL=0 not used for most; private target dir)
core lib 1075 pass; core tests doctor 22, upgrade 11, fault_matrix 7 pass; furrowly-api all pass; cli_ops 14 pass. Snapshot doctor__the_json_shape_is_stable updated (scrape_outcomes, retries/queue_depth null, model counters gone).
clippy -D warnings clean on core, api, cli (with the codec.rs:302 `drop(score_row);` deletion applied locally and reverted before commit).
Not green: furrowly-cli acceptance_phase7 `team_listener_end_to_end` fails (connection reset) on this branch both before and after my changes; not investigated, not compared with phase-8.
Not run: whole workspace, release size/RSS, local_search bench.

## Build note
Worktrees share the same cargo fingerprint hash for path crates, so using /home/user/cargo-target from several worktrees gives stale/foreign builds (my edits were not recompiled). I used a private copy /home/user/cargo-target-h8; it is deleted after this report.
