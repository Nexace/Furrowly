# H3-C re-review 1 (branch phase-8-h3c-r, fix commit 4e8ea0d, diff de73cc7..HEAD)

**Spec: PASS. Quality: APPROVE (Minors only).**

Scope: the fix commit only (19 files, +542/-100). I did not run cargo. Every finding comes from reading the code.

Hygiene:
- No Cargo.toml or Cargo.lock change and no new dependency.
- Nothing under apps/ was touched.
- No migration or schema file changed. V10 is byte-identical to the version the first review approved, so the v9->v10 data-safety verdict stands: it is a rebuild inside the step transaction, with explicit column copies and the upgrade test.
- The team TLS tests could not run in this sandbox. I judged them by reading. The fix touches only the team scope table and its gate data, and I see no change to the TLS or listener code.

## Original Important findings

**1. Expiry stops requests but not the key's existing work: ADDRESSED.**
- A single predicate, `inactive_key_ids_sql(now)` (team/keys.rs:642), now defines an inactive key as revoked or `expires_at <= now`. It agrees with the gate: `is_live` is `e > now`.
- The predicate is used by `due_monitors` (monitor/store.rs:536), the remote monitor cap (monitor/store.rs:510), `runnable_jobs(limit, now)` (jobs/store.rs:367) and `active_remote_job_count(now)` (jobs/store.rs:405). All of these now take the engine clock rather than `unixepoch()`. The `corrupt job` update also moved to `now`.
- `Store::expire_api_keys` (keys.rs:612) applies the same `tear_down_work` as revoke: monitors are disabled, pending items skipped, and queued, running and interrupted jobs cancelled. It runs in one IMMEDIATE transaction and is idempotent.
- It is called on every pass of the job runner (runner.rs:446, before `runnable_jobs`), of the monitor loop (monitor/runner.rs:924) and of `check_due_once`.
- Running jobs: the job loop re-reads the status on every iteration (runner.rs:752-758) and stops on `Cancelled`. `set_job_status` will not overwrite a terminal status (jobs/store.rs:426). Cancelled jobs send no closing webhook.
- Races:
  - A request that passes the gate just before expiry and then creates a job or monitor gets work that is never picked up (it is filtered by `now`) and is cancelled by the next sweep. Nothing leaks.
  - A monitor check already in flight when the key expires can deliver one last event. This is the same window a revoke has, and it is acceptable.
- `team status` and settings `live_keys` now count only live keys (`ApiKeyInfo::is_live`, `Engine::live_api_key_count`).
- Tests:
  - `an_expired_keys_monitors_and_jobs_stop_at_expiry` would fail without the fix. The old `due_monitors` ignored expiry, the old count had no expiry filter, and `expire_api_keys` did not exist.
  - It checks both `exp - 1` and `exp`, that the sweep is idempotent, and that the key is left unrevoked.
  - `expired_keys_do_not_count_toward_the_remote_monitor_cap` would also fail without the fix: 3 keys x 50 monitors equals the cap of 150, and the old count included expired keys.

**2. `excluded_domains` callable by any search-scope team key: ADDRESSED.**
- `tool_decision` now returns `None` for it (team/mod.rs:226). The team gate (furrowly-http/src/team/mod.rs:483) and the native tool listing (native.rs:36) both go through `tool_scope`, so the tool is neither served nor listed remotely.
- No other HTTP route exposes the list. The extension API's 403 at api.rs:148 is local only.
- `scope_matrix` was updated, and security.md has a new "Local only" line.

**3. Recovery overwrites a dataset's saved stop reason: ADDRESSED.**
- `recover_jobs` no longer touches `error` (jobs/store.rs:387-390). No code or docs still refer to the old text.
- `recover_keeps_a_datasets_saved_stop_reason` would fail without the fix. The old code overwrote the error with the interrupt text and gave the clean job a non-NULL error.
- The test's string equals `CAP_ERROR`, so it exercises a real stop reason.

**4. Crawler builds a reqwest Client per fetch: ADDRESSED.**
- `scoped_client` and `guarded_builder_with_prefs` were removed. All three clients are built once in `Fetcher::new`, and their redirect policies share one `Exclusions(Arc<RwLock<Vec<String>>>)`.
- `fetch_inner` always uses `self.client`, so the connection pool and TLS sessions are reused again.
- There is no regression test. None is needed, because the code path is gone.

**5. Exclusions checked only on the first URL, or not at all: ADDRESSED.**
- `guarded_url` (fetch.rs:448) refuses an excluded first URL for `fetch`, `fetch_with` and `fetch_bytes`. That covers robots, feeds, docs-registry bytes, scrape and index.
- The shared redirect policy (fetch.rs:281) refuses each excluded hop before the request is sent, on `client` and `bytes_client`. `no_redirect_client` follows no redirects.
- There is a single shared `Fetcher` (engine.rs:620, with crawler deps cloned from it). It is refreshed at engine open, on add/remove, on every `Engine::prefs()` call, and at each crawl run.
- `map_site` (map.rs:143) and docs ingest `fetch_allowed` (docs/ingest.rs:452) check the start URL. `scrape` checks before auto-render (scrape.rs:588). The `Always` render path was already covered by the start-URL check at scrape.rs:324.
- Bypass check:
  - Case, IDN, trailing dot and numeric or IPv6 forms are normalised on both sides (`normalize_host` via `url`).
  - The port is never in `host_str`.
  - A subdomain needs a label boundary.
  - Redirect `Location` values are parsed by the `url` crate, so they are lowercased and punycoded before the policy sees them.
  - I found no bypass on the guarded fetch paths.
- Tests:
  - Without the fix, `shared_exclusions_guard_every_fetcher_client_and_removal_reallows` would not compile (the API is new), and in substance there was no client-level guard.
  - `index_url_never_requests_an_excluded_redirect_target` and `scrape_never_requests_an_excluded_redirect_target` would fail: the old code followed the redirect to `/final` and refused only afterwards.
  - `map_site_refuses_an_excluded_seed_without_any_request` would fail: the old `map_site` had no check and fetched robots and the seed.
  - The docs-ingest and pre-render checks have no test, as the fix report says. The redirect guard covers them in practice.

**6. `*.x` and `.x` accepted but matching nothing: ADDRESSED.**
- `normalize_domain` strips one leading `*.` or `.`, then rejects any remaining `*` and any empty label (urlpolicy.rs:85-94).
- `wildcard_and_cookie_style_exclusions_cover_apex_and_subdomains` and the extended `invalid_exclusions_are_rejected` would fail without the fix: `*.bank.example` used to be stored literally, and `*` was accepted.
- The project has no release with v10, so no stored rows need a migration.
- security.md documents the new syntax.

## New findings (from the fixes)

No new Critical or Important findings.

**Minor: crates/furrowly-core/src/monitor/runner.rs:922-924 and jobs/runner.rs:429-433. Webhook replay at start-up runs before the expiry sweep.**
- `replay_unsent` runs before the loop's first `expire_api_keys`, and `unsent_events` filters only on `m.enabled = 1`.
- So after a restart, a key that expired while the daemon was down still receives up to a day of undelivered monitor events at its webhook.
- `unsent_final_events` has no owner filter either. That part also predates the fix and applies to revoked keys too.
- The data was recorded before expiry, so the impact is low.
- Fix: call `expire_api_keys` before replay, and exclude `inactive_key_ids_sql(now)` owners from both replay queries.

**Minor: crates/furrowly-core/src/engine.rs:2289-2293 and 2316-2324, crawler.rs:305-306. The exclusion set is last-writer-wins, and a change from another process reaches a running crawler late.**
- `prefs()`, `refresh_exclusions` and the crawler's run start each do a read followed by `set_exclusions`, but the read and the set are not atomic.
- A read that started before a concurrent add commits can therefore restore the older list after the add's refresh. The newly excluded domain stays unguarded at the fetcher until the next `prefs()` call.
- The CLI's `exclude add` opens its own engine (exclude_cmd.rs:21). A running daemon's background crawler, which calls `prefs()` only at run start, keeps the old set until the daemon next calls `prefs()` or starts a crawl run.
- Paths that users trigger call `prefs()` first, so they correct themselves.
- Fix: serialise the read and the set under an async mutex, or use a generation counter so an older read cannot replace a newer one. Optionally, have the crawler refresh per batch.

**Minor: docs/security.md:66. "every fetch the core makes (the first URL and each redirect hop ...)" overclaims.**
- Requests that go directly through `client()` or `no_redirect_client()` get no first-URL exclusion check. These are job and monitor webhooks, search providers, Raindrop and GitHub API imports, and model downloads.
- These are configured endpoints rather than browsing, but a team key with index scope can point a monitor or job webhook at an excluded host.
- Fix: narrow the wording to "every page, robots, feed, sitemap and document fetch". Optionally, also check webhook hosts against exclusions when a webhook is created or delivered.

**Minor: crates/furrowly-core/src/team/keys.rs:612-636. `expire_api_keys` opens a `BEGIN IMMEDIATE` write transaction on every runner pass, even when nothing has expired.**
- The job runner runs a pass at least every 5 s and on every notify, and the monitor loop runs one on every pass. Each pass takes the write lock and can contend with crawler writes (the error is discarded with `let _`).
- Fix: run the SELECT on a plain read and open the IMMEDIATE transaction only when ids come back.

**Minor: crates/furrowly-core/src/map.rs:144, scrape.rs:325/589/607, fetch.rs:227/282. Remote callers learn which domains are on the now local-only list.**
- Team callers of `fetch_page`, `extract`, `map_site` and `index_url` get "excluded domain" as the refusal text. That makes the private list probeable, one guessed domain at a time.
- Some of this cannot be avoided, because a refused fetch is observable. Block rules already behave the same way.
- Fix: return a generic "blocked by local policy" to remote callers, so that exclusions cannot be told apart from Block rules.

**Still open from the first review (skipped by the fixer; Minors only, carried over):**
- inspect, page_changes and related_pages still return excluded documents (now documented, with `forget --domain` given as the remedy).
- `unixepoch()` is still used in `recover_jobs` and `expire_jobs`.
- The CLI `--expires-at` format, and no "expired" marker in `key list`.
- No HTTP end-to-end test for a 401 on an expired key.
- No v9 upgrade fixture.
- In the 7-day sweep, interrupted jobs are counted from `created_at`.
- Prefs are loaded twice per scrape, and matching repeats `Url::parse`. `Exclusions::contains` now also parses twice per exclusion on every fetch.
- The H4 scope still has to be recorded in the ledger, and the launch checklist has to be re-measured.

## Counts

Original Important findings: 6 ADDRESSED, 0 PARTIAL, 0 NOT ADDRESSED.
New findings: Critical 0, Important 0, Minor 5 (plus 8 Minors carried over).
