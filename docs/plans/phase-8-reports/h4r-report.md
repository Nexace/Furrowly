# H4 job-state recovery (branch phase-8-h4r, commit f14b8ce)

Schema: NO migration. `jobs.recoveries` already exists (v10); it is now read into `JobRow.recoveries`.

## Inventory (what existed after the h3c merge)
- Crawl, batch_scrape, extract, dataset jobs share `jobs` + `job_items` (persisted request, per-item state pending/running/done/failed/skipped, result committed with the item). Job states: queued, running, interrupted, completed, failed, cancelled.
- Idempotent checkpoints: items marked done are never leased again; crawl stores a page's links before marking it done (existing test `crawl_links_survive_a_crash_between_the_steps`); items UNIQUE (job_id, url) over canonical URLs; documents unique by canonical URL.
- Recovery: runner start calls `recover_jobs` (running -> interrupted, leased items -> pending, recoveries+1; at 3 -> failed). Existing tests: batch SIGKILL (`kill_mid_job_recovers_without_duplicates`), `job_resumes_after_restart_without_duplicates`, dataset resume, store unit tests.
- Item attempts: transient failures 4 tries / 5 min window; browser-busy 20 tries; 180 s item timeout; store errors 3 retries; expired after 7 days.
- Monitors: no running state. A check commits result + events + next time in one CAS transaction; `fail_count`/`last_error` stored; error event at 3 failures; backoff capped at 1 h; never auto-disabled.

## Gaps found and closed
1. Crawl resume: no many-page crawl test. Added `a_crawl_killed_midway_resumes_the_remaining_pages_and_commits_none_twice` (60 pages + seed, stopped at the commit step via step hook after 25 pages with leases left `running`; asserts done/pending counts at the cut, recover -> interrupted, recoveries 1, finished docs byte-identical (id, hash, fetched_at) afterwards, finished pages' request counts unchanged, every page <= 2 requests, 61 docs, no duplicate URL in the job).
2. Dataset stop reason: survived a plain recovery already (h3c) but not recovery-limit failure (message overwrote it) and no engine-level test. Fixed: failure message now `interrupted: exceeded 3 recoveries (<saved reason>)` (unchanged text when no reason). Tests: store unit `exhausted_recovery_keeps_the_stop_reason_and_counts_recoveries`, engine `a_saved_stop_reason_survives_recovery_and_the_final_state`.
3. Monitors: added `a_check_killed_mid_fetch_is_redone_after_a_restart_and_commits_once` and `failures_in_a_row_are_counted_across_a_restart`.
4. Visibility: `JobRow.recoveries` + `jobs::MAX_RECOVERIES`; CLI `jobs status` prints `recoveries: n of 3`, an interrupted-resumes note, and the error; `--json` adds `recoveries`, `max_recoveries`; Firecrawl crawl/batch status (v1 and v2) gains additive `furrowly: {state, recoveries, maxRecoveries, error}` only when recoveries>0, an error exists or state is interrupted (a plain job body is unchanged). Before, a failed crawl over HTTP carried no reason at all. Tests: http `recovery_states_are_visible_in_the_status_body`, cli `jobs_status_shows_recovery_states`, core `a_job_that_keeps_getting_interrupted_fails_with_a_clear_visible_state`.
5. Dedup: `a_resumed_crawl_dedups_by_canonical_url_and_keeps_distinct_sources` (crash on the seed; `/a`, `/a#section`, `/a?utm_source=news` -> one fetch, one doc; `/dup1` and `/dup2` identical text -> two documents, same hash, different ids).
6. Docs: backup-and-recovery.md (fault matrix rows + "Background jobs after a restart"), troubleshooting.md (interrupted/failed jobs). Checklist row H4 -> PARTIAL with only measured items.

Red phase: the new integration tests exercise code that mostly already worked, and the store unit test and the visibility tests were written against the new field, so only the compile-level red (missing `recoveries`/`MAX_RECOVERIES`) was observed; I did not run a mutation check that the crawl test fails if a done item is re-run.

## Tests run (Linux x86_64, noproxy.sh, rerank excluded, private target dir /home/user/cargo-target-h4r)
core lib 1081 passed; core tests jobs 38, dataset 15, monitors 23, fault_matrix 9, doctor 22, backup 11, upgrade 12 all passed; furrowly-http and furrowly-api full: all passed (incl. firecrawl_jobs 18); furrowly-cli full: all passed (cli_dataset 9). `cargo clippy -p furrowly-core -p furrowly-http -p furrowly-cli --all-targets -- -D warnings` clean. The two known env failures did not fail here.

## Decisions / open risks
- Shared target dir /home/user/cargo-target is unsafe across worktrees: cargo gives path crates the same hash in every worktree, so concurrent builds overwrite each other's furrowly-core rlib (my first test builds saw another branch's lib). I used a private target dir. Coordinator should warn other implementers or give each worktree its own.
- Kept: every restart that stops a running job (clean shutdown included) counts as a recovery; 4 restarts of one long job fail it. Changing this would break existing tests asserting recoveries==1 after a clean shutdown; documented, not changed. Decide if clean shutdown should not count.
- Crawl kill test is in-process (step hook), not SIGKILL of a child; 60 pages, not 500.
- Monitors have no attempt cap by design (backoff + error event); documented.
- Not run: Windows/macOS, power loss, 500 MB fixture, Linux disk-full path.
- Not done: `graphify update .` (graphify not installed in this container). rustfmt was run only on touched files; `cargo fmt --check` shows pre-existing drift in team_cmd.rs (not mine).
- Memory: nothing read or worth saving.
