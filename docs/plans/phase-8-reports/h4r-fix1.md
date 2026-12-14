# H4 job-state recovery, fix round 1 (branch phase-8-h4r)

Base: 7fba8de (h4r on phase-8). Commits: f3e0014 (code + tests), 2859774 (docs), this report.
No Cargo.toml/Cargo.lock change, no schema change, nothing under apps/.

## Changes

1. Important 1 (crawl-resume test flake), `crates/furrowly-core/tests/jobs.rs`
   `a_crawl_killed_midway_resumes_the_remaining_pages_and_commits_none_twice`: exact
   `(url, id, hash, fetched_at)` equality is now asserted only for documents of pages that were
   `done` before the kill; documents of pages indexed but killed before their done step (legitimately
   re-fetched) are compared on `(id, hash)` only. New guard: every done-before page has its document
   (proves the URL sets match, so the exact check is not vacuous). Assertion messages now say
   "a page done before the kill was rewritten" / "a re-fetched page changed id or hash".

2. Important 2 / ruling R19 (clean stop is not a recovery).
   - `Store::interrupt_job(id)` (jobs/store.rs): one IMMEDIATE transaction; `running` job ->
     `interrupted` without touching `recoveries`, its `running` items -> `pending`. Returns false
     (and changes nothing) for a job not `running` (queued, interrupted, completed, failed,
     cancelled), so it cannot revive a final job.
   - Runner (jobs/runner.rs `supervise`): after a job task returns, if the shutdown token is
     cancelled the job is paused with `interrupt_job`. A job a test step hook stopped "like a crash"
     is recorded in a new `Ctx.crashed` set and skipped, so the existing crash simulations still leave
     the job `running` for the next start to recover and count.
   - `recover_jobs` unchanged: only a job still `running` at start increments; cap 3; no reset on
     progress. Doc comment updated.
   - Tests first (red observed): `a_job_stopped_cleanly_many_times_still_completes` (jobs.rs: a
     20-URL batch stopped cleanly 5 times mid-work: each time `interrupted`, recoveries 0, running 0,
     pending >= 1; then completes with 20 done, recoveries 0, no error) failed before the change with
     status `Running`, running 4. Store unit `a_requested_stop_pauses_without_counting_a_recovery`
     (5 pause cycles, recoveries stays 0, recover_jobs returns 0, second call false, cancelled job
     untouched). The "found running 4 times fails" case is the existing
     `a_job_that_keeps_getting_interrupted_fails_with_a_clear_visible_state` (4th time through the
     real runner) plus store `recovery_limit_fails_job` / `exhausted_recovery_keeps_the_stop_reason_and_counts_recoveries`; all pass unchanged.
   - Existing tests updated because they pinned clean-stop counting:
     - jobs.rs `job_resumes_after_restart_without_duplicates`: after `first.shutdown()` it now asserts
       `interrupted`, running 0, recoveries 0, pending >= 1; `recover_jobs` returns 0; recoveries 0 at
       the end (was 1 twice). The resume/no-duplicate assertions are unchanged.
     - dataset.rs `a_saved_stop_reason_survives_recovery_and_the_final_state`: after the clean stop it
       asserts `interrupted`, recoveries 0, running 0; then simulates a crash (`UPDATE status='running'`)
       so the recovery path (recoveries 1, stop reason kept) is still covered.
     - Not changed: fault_matrix (real SIGKILL child, job stays running, still counts 1), CLI/HTTP
       visibility tests (direct UPDATE + recover_jobs), the crawl kill tests (step hook crash).

3. Docs.
   - docs/backup-and-recovery.md: `running`/`interrupted` rows and "Bounded attempts" say a clean
     stop (Ctrl-C, SIGTERM, SIGHUP) pauses without counting; only a job found `running` at start
     (crash, kill, power loss) counts; no reset; a second signal during the drain counts like a crash;
     at-least-once line covers both stops.
   - docs/troubleshooting.md: recoveries count crashes only; failed-job text reworded (documents stay
     in the index; job results 24 h, then deleted; a new job fetches its pages again, no resume).
   - docs/contracts/firecrawl.md: names the additive `furrowly:{state,recoveries,maxRecoveries,error}`
     on crawl/batch status (v1, v2) with when it appears, and the existing additive extract
     `furrowly:{valid,errors,notices,untrusted}`.
   - docs/launch-checklist.md H4 row: new counts, clean-stop result, interpretation clause for
     "cancelled/retry/failed states"; removed the "clean shutdown counts" gap; added the gap that the
     clean stop is tested in-process, not by signalling a `furrowly serve` process. Still PARTIAL.

## Tests run (Linux x86_64, `CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0`, via scripts/noproxy.sh)

- `cargo test -p furrowly-core --test jobs` 39 passed, 0 failed.
- `cargo test -p furrowly-core --test dataset` 15/15; `--test monitors` 23/23; `--test fault_matrix` 9/9.
- `cargo test -p furrowly-core --lib jobs::store` 22/22.
- `cargo test -p furrowly-core --no-fail-fast` (all core targets): 1809 passed, 2 failed = the two
  known environment failures (`fetch_bytes_respects_cap_without_content_length`,
  `mixed_dns_answer_uses_only_public`); lib 1082 passed, 1 ignored.
- `cargo test -p furrowly-http -p furrowly-cli --no-fail-fast`: 536 passed, 0 failed
  (includes `firecrawl_jobs`, `cli_dataset`).
- `cargo test -p furrowly-core --test jobs a_crawl_killed_midway` run 5 times: 5/5 passed.
  `a_job_stopped_cleanly` run 3 times: 3/3 passed.
- `cargo clippy -p furrowly-core -p furrowly-http -p furrowly-cli --all-targets -- -D warnings`: clean.
- rustfmt (edition 2024) applied only to tests/jobs.rs (only my new lines changed); the other touched
  files were already formatted.

## Decisions

- R19 implemented as decided by the coordinator (no reset on progress; cap 3 for crashes).
- Clean-stop marking is per job in `supervise`, not a blanket "all running jobs" update, so it only
  touches jobs this runner ran; it is a no-op for jobs that finished, failed or were cancelled.
- Test-only `crashed` set keeps the in-process crash simulation meaningful; it is empty in production
  (only the hidden test step hook fills it).
- Ledger not edited (coordinator owns it); the decision is R19 there.

## Risks / not done

- If `interrupt_job` itself fails at shutdown (store busy/locked), the job stays `running` and the
  next start counts one recovery (old behaviour, bounded). Not retried.
- A clean-stopped job now shows the Firecrawl `furrowly` object (state `interrupted`) until it
  resumes, as documented; plain never-stopped jobs are unchanged.
- Clean stop tested in-process via the runner's shutdown token, not via a real signal to a
  `furrowly serve` child; the desktop app's quit path was not checked (UI out of scope).
- Not run: 500-page crawl, SIGKILL of a crawl child, disk full, power loss, Windows/macOS.
