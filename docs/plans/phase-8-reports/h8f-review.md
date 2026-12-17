# h8f review (branch phase-8-h8f, `git diff 0e9f605..HEAD`, 5 commits)

This was a read-only review. Cargo was not run and no files were edited. graphify is not installed in this environment, so grep was used instead.

**Verdict: Spec FAIL, Quality CHANGES.**
Findings: Critical 0, Important 1, Minor 8.

## Hygiene
- The diff does not touch apps/, SwiftUI, Tauri or icons.
- There is no Cargo.toml or Cargo.lock change, and no schema or migration change.
- The doctor JSON snapshot changed in one line only: `cache_hit_ratio` from `0.0` to `null`. That change is justified.

## Items (a)-(g)

| Item | State | Evidence |
|---|---|---|
| (a) No excluded-domain URL in the observability log, docs updated | ADDRESSED (edge cases in Minor 1, 2) | scrape.rs:336-343 logs host `<refused>` when the error text contains "excluded domain". That covers the first-URL refusal (`Refused`), the redirect-hop refusal (`Fetch(Blocked)`, whose Display is "fetch error: blocked: excluded domain") and the render/final-URL refusals. `scrape_with` is the only writer of `host` to the log: the search event logs latency only. The test `exclusions.rs::a_refused_excluded_scrape_writes_no_host_or_path_to_the_log` would fail without the fix, because the old code logged `www.secret-bank.example`. privacy.md:65 and security.md:57 are updated. |
| (b) Null or empty breakers deserialize | ADDRESSED | `breakers_from_diagnostics` maps an absent or `null` field to `[]`. The old inline code produced `Value::Null`, which `deserialize_breakers` (a `Vec` deserialize) rejects, so the old logic returned `None` and the new `{}` and `null` cases would fail on it. A naming nit is in Minor 6. |
| (c) The probe test pins the no-redirect client | ADDRESSED | `probe_providers(&[..], &Fetcher)` calls `fetcher.no_redirect_client()` internally. Its only callers are the CLI (ops_cmd.rs:57) and the test, so a wrong client can no longer be passed. The test `the_probe_never_sends_a_key_to_a_redirect_target_or_prints_a_url` now fails if the function body ever switches to `client()`, because the redirect target would receive a request. |
| (d) `cache_hit_ratio` is null with no scrapes | ADDRESSED | `Option<f64>`, set at observability.rs:371. The text output shows "n/a". The unit test asserts `None` for fresh counters, and the snapshot is updated. No other consumer exists in the repo. |
| (e) Team callers get a generic excluded-domain text | PARTIAL (Important 1, Minor 3, Minor 4) | `call_tool_as` maps `ToolError::Failed` containing "excluded domain" for remote callers. `job_results` and `job_errors` map item errors through `hide_exclusions`. Both tests would fail without their fix: each asserts that the owner still sees "excluded domain", so neither is a tautology. The same team server still returns the text on the Firecrawl and Tavily compat routes, in `index_url`'s `Ok` output, and in monitor errors (details below). |
| (f) security.md's "every fetch" claim made accurate | PARTIAL (Minor 5) | The wording is narrowed to `Fetcher::fetch`, but the exception list is incomplete. |
| (g) Key-expiry sweep before webhook replay at restart | PARTIAL (Minor 7, Minor 8) | In jobs/runner.rs:431 the sweep now runs before `recover_jobs` and `unsent_final_events`. `restart_sweeps_expired_keys_before_recovering_their_jobs` would fail on the old order: `recover_jobs` fails the job with "interrupted: exceeded 3 recoveries", and `tear_down_work` only touches queued, running and interrupted jobs, so the job is never cancelled. The monitor half of the original finding (h3c-rereview1) is not done, and the replay queries still have no owner filter. |

## Specific questions

- **Job webhook payloads.** These are clean of exclusion text (verified, not just assumed):
  - Failed and skipped items emit no page event: `resolve(seq, None)` at runner.rs:1306-1319.
  - Closing events carry only the job-level `error`. That is always a fixed string: "nothing was scraped", `CAP_ERROR`, a dataset stop reason, "internal error", "invalid job request", "interrupted: exceeded 3 recoveries" or "expired".
- **Monitor webhook payloads are not clean.** See Minor 4.
- **Job status, RPC and CLI output.**
  - Job item errors reach team keys only through `job_results` and `job_errors`, and both are now mapped. The Firecrawl job routes (firecrawl/jobs.rs:429, 530) pass the team caller (`remote: true`, team/mod.rs:513/674), so they are covered.
  - Job-level errors are fixed strings.
  - The CLI and local RPC are owner-only, where the specific text is intended.
- **Monitor diffs.** They contain page content only, with no exclusion data. The monitor *error* path does leak (Minor 4).
- **Doctor and `--export`.**
  - Neither the doctor report nor the export includes the exclusion list.
  - The export does embed the last 200 log lines, which can include hosts logged before the user excluded them (Minor 2).
- **Is the sweep-before-replay ordering race-free?**
  - Within the job runner, yes in practice. The runner is single-instance (`jobs.lock`), and the sweep, recovery and replay run in sequence at start.
  - Residual window 1: a key that expires in the milliseconds between the sweep and `recover_jobs` can still have a 3-recovery job failed and replayed.
  - Residual window 2: a sweep that fails is ignored (`let _ =`). An IMMEDIATE transaction that hits SQLITE_BUSY against a crawler in another process then falls back to the old order.
  - The monitor runner is not ordered at all. `monitor/runner.rs:925` calls `replay_unsent` before its first `expire_api_keys` (927). Whether a dead key's monitor events are replayed then depends on whether the job runner task, which also disables that key's monitors through `tear_down_work`, happened to sweep first. That is an unsynchronised race between two independently spawned tasks.

## Findings

### Important

1. **crates/furrowly-http/src/firecrawl/v2.rs:60-89 (`engine_fail`), :298, :397; firecrawl/v1.rs; tavily/routes.rs:107, :521. The exclusion probe stays open on the compat routes.**
   - **Problem.**
     - The team server routes `/v1/scrape`, `/v2/scrape`, `/v2/map` and `/extract` with only **Search** scope (team/mod.rs:208-210).
     - They return `EngineError::public_message()` unmapped: "refused: excluded domain", or "fetch error: blocked: excluded domain" for a redirect hop.
     - Tavily `/extract` puts the same text in `failed[].error`.
     - A team key that can no longer probe through `fetch_page` gets the same oracle one route over, and with a lower scope. Item (e)'s purpose is therefore not met.
   - **Fix.** Do the mapping once, where all three paths can share it. Either use a `public_message_for(remote: bool)`, or make the refusal a typed `EngineError::Excluded` whose public text depends on the caller. Apply it in `engine_fail`, in the Tavily failure rows, in `call_tool_as` and in `hide_exclusions`. Add a team-router test that scrapes an excluded host on `/v2/scrape` and `/extract`.

### Minor

1. **crates/furrowly-core/src/scrape.rs:338. The `<refused>` decision keys on error text, not on the exclusion list.**
   - **Problem.**
     - A URL to an excluded host that `scrape_inner` refuses *before* the exclusion check still logs its host. Examples: `https://u:p@bank.example/` with `index` on ("the URL carries credentials"), an `is_crawlable` refusal, or a `prefs()` store error. security.md's "an excluded host never enters the log" is therefore not strictly true.
   - **Fix.** In `scrape_with`, compute the host from the parsed URL and replace it with `<refused>` whenever `prefs().is_excluded_url(parsed)` holds. Use the prefs already loaded, or `self.fetcher`'s exclusion set, regardless of the error. That also drops the string match.
2. **crates/furrowly-cli/src/ops_cmd.rs:137-164 (`write_export`). Excluded hosts can still appear in an export.**
   - **Problem.** The export copies the last 200 log lines verbatim. Hosts scraped before the user excluded them are still there, and `add_excluded_domain` does not scrub the log.
   - **Fix.** Either drop log lines whose `host` matches the current exclusion list, or say in privacy.md that excluding a domain does not remove its past log entries or keep them out of an export.
3. **crates/furrowly-core/src/engine.rs:1608, tools.rs:1938-1940, :2412. `index_url` returns the exclusion as success.**
   - **Problem.** For an excluded URL, `index_url` returns `Ok({"indexed": "skipped: excluded domain"})`. The `call_tool_as` wrapper maps only `Err(Failed)`, so remote Index-scope callers still read the exclusion. h3c-rereview1 named `index_url` explicitly.
   - **Fix.** Map the skipped reason for remote callers.
4. **crates/furrowly-core/src/monitor/runner.rs:482-516; tools.rs (`monitor_list` `last_error`, `monitor_log` `summary`, `monitor_check` `reason`). Monitor errors carry the exclusion text.**
   - **Problem.**
     - Take a team key's monitor whose URL the owner later excludes. Each check fails with "refused: excluded domain".
     - That text is stored as `last_error`, returned in the `monitor_check` reason, and written into the error event's summary ("3 checks failed in a row: refused: excluded domain").
     - The summary is **delivered to the key's monitor webhook**, and all of these fields come back in `Ok` tool outputs.
   - **Fix.** Store the generic text when the monitor has an owner, or map it on read and before delivery for owned monitors.
5. **docs/security.md:67. The (f) exception list is incomplete.**
   - **Problem.** It names only provider calls and job webhooks. These also use `client()` or `no_redirect_client()` directly, with no exclusion check:
     - monitor webhooks (monitor/runner.rs:141), which a team key can point at an excluded host just like a job webhook;
     - GitHub and Raindrop imports (engine.rs:1909, :1929);
     - model downloads (furrowly-cli models_cmd.rs:123).
   - **Fix.** Add these to the list, or phrase it as "every request other than page, robots, feed, sitemap and document fetches".
6. **crates/furrowly-cli/src/ops_cmd.rs:296-305. The test name does not match the behaviour.**
   - **Problem.** `breakers_are_read_and_a_malformed_field_reads_as_unknown` asserts `None` for a malformed field. `None` renders as "no core answered", which is false: a core did answer. The test name claims "unknown".
   - **Fix.** Rename the test. Optionally, give the doctor row a distinct "core answered, breaker field unreadable" state.
7. **crates/furrowly-core/src/monitor/runner.rs:925-927. The monitor half of h3c's restart-replay Minor is not done.**
   - **Problem.**
     - `replay_unsent` still runs before the monitor loop's first sweep.
     - Neither `unsent_events` (monitor/store.rs:817) nor `unsent_final_events` (jobs/store.rs:533) excludes `inactive_key_ids_sql(now)` owners.
     - As a result, final events of a dead key's job that completed or failed before the restart are still replayed after the sweep. The sweep does not touch terminal jobs.
   - **Fix.** Call `expire_api_keys` before `replay_unsent`, and add the inactive-owner filter to both replay queries.
8. **crates/furrowly-core/src/jobs/runner.rs:431. A failed sweep is ignored.**
   - **Problem.** The start-up sweep's error is discarded with `let _`. If its IMMEDIATE transaction gets SQLITE_BUSY, recovery and replay run in the old order. The new test does not cover this.
   - **Fix.** Retry once or log the error; the replay owner filter from Minor 7 makes this moot. Also, scrape.rs:338 is over the 100-column width, which rustfmt would flag (the base tree is not fmt-clean either).

## New-test checks (do they fail without the fix?)
- `exclusions.rs::a_refused_excluded_scrape_writes_no_host_or_path_to_the_log`: yes, the old code logged `www.secret-bank.example`.
- `ops_cmd::tests` (2): yes for the `{}` and `null` cases, because the old inline code returned `None`.
- `doctor.rs` probe test: yes, if `probe_providers` used a redirect-following client.
- `observability` `None` assertion: yes; the old value was `0.0`.
- `tools::a_remote_caller_cannot_read_that_a_domain_is_excluded`: yes. Without the wrapper the text is "refused: excluded domain", and the owner assertion rules out a tautology.
- `jobs::job_item_errors_do_not_reveal_exclusions_to_a_key`: yes; the owner sees "excluded domain".
- `jobs::restart_sweeps_expired_keys_before_recovering_their_jobs`: yes. On the old order the job ends as `failed` with "interrupted: exceeded 3 recoveries". The test's batch has no webhook, so replay itself is not exercised.
