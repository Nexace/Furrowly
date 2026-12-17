# H3-C review (branch phase-8-h3c-r, commit de73cc7, diff phase-8...HEAD)

**Spec: FAIL. Quality: CHANGES.**

Scope reviewed: team key `expires_at` (v10, R12), browsing-domain exclusions (extension, history/bookmark import, the ledger's deferred minor), docs/security.md. The commit also carries H4 job-state recovery (`interrupted` status, `recoveries` column, a jobs/job_items rebuild in V10, fault_matrix test). The launch checklist says "H3-C+H4", so this looks intentional. It is reviewed here too.

Hygiene: no Cargo.toml or Cargo.lock change and no new dependency. Nothing under apps/ was touched. I did not run cargo (per the brief). Every finding below comes from reading the code.

## What is right

- Expiry check: `verify_api_key` (team/keys.rs:169) is the only auth gate for the team listener. It is called from the middleware at furrowly-http/src/team/mod.rs:449, which runs for every team route, so expiry covers all team HTTP, tools and compat routes. RPC and local MCP use no keys. The check `expires_at.is_none_or(|e| e > now)` runs after the constant-time compare and uses the engine clock. The boundary test (`verify_expired_key_refused`) checks both the second before and the exact expiry second, plus refusal to create an already-expired key.
- v10 migration: it uses the same rebuild pattern as V8 and runs inside the step transaction. With `foreign_keys=ON`, job_items is dropped first, so no cascade happens. Columns are copied explicitly and indexes are recreated. `upgrade_v9_to_v10_preserves_keys_and_jobs` builds a correct v9 (V9 really is only the two ALTERs) and checks that keys, jobs, items and the new table survive.
- Exclusion matching normalises case, trailing dots, ports, userinfo and IDN (punycode) on both sides. Matching is by subdomain suffix with a label boundary (`notexample.com` does not match). Exclusions reuse `is_blocked`, so every search path that already honoured Block rules (local, passages, hybrid, find_similar, frontier enqueue, crawler, poller, feeds, import) now honours exclusions too.
- History and bookmark import go through `import_one -> enqueue(prefs)` with prefs from `load_prefs`, which now includes `excluded`. The docs claim for this is backed by the code.
- The crawler's redirect policy refuses an excluded hop before sending the request. The test `redirect_to_excluded_is_refused_before_request` really proves this (the server sees only one request).
- The tests are not tautologies. No existing test was weakened: the call-site changes only add `None`, and the version bumps are mechanical.

## Findings

**Important: crates/furrowly-core/src/team/keys.rs:169 and monitor/store.rs:655-660 (plus monitor/store.rs:489, jobs/store.rs:481, 581). Expiry stops new requests but not the key's existing work.**
- Revocation disables the key's monitors and cancels its jobs (keys.rs:211-221). Expiry does neither.
- `due_monitors` filters out only `revoked_at IS NOT NULL`. So monitors owned by an expired key keep running on schedule and keep sending page diffs to that key's webhook indefinitely. The holder keeps receiving data after expiry.
- A job that is already running when the key expires runs to completion and keeps sending webhooks.
- Queued or running jobs of an expired key are skipped by `runnable_jobs` but never finished. They keep counting toward `active_remote_job_count` and the remote monitor cap (which also counts only revoked keys) for up to 7 days, which can lock out the other keys.
- `team status` (team_cmd.rs:276) and settings `live_keys` (dispatch.rs:737) count expired keys as live.
- Fix: use one "inactive key" predicate (`revoked_at IS NOT NULL OR (expires_at IS NOT NULL AND expires_at <= ?now)`, with the engine clock rather than `unixepoch()`) in `due_monitors`, the monitor cap counts, `runnable_jobs` and the job caps.
- Have the job and monitor runners refuse expired owners when they pick work up. Optionally, run a sweep that applies the revoke teardown to keys that have expired.
- Add a test: a monitor and a job owned by a key are not run after `now >= expires_at`.

**Important: crates/furrowly-core/src/team/mod.rs:202 (tool_decision). Any team key with search scope can call `excluded_domains` (coordinator lead 2, confirmed).**
- `tool_decision` puts it in the `Some(Scope::Search)` arm, and the team listener serves every tool whose `tool_scope` is `Some` (furrowly-http/src/team/mod.rs:483).
- The exclusion list is the operator's private browsing configuration, by design the sensitive sites (banking, health, employer, personal). Team mode shares the index, not the operator's browsing preferences, and no remote workflow needs this list. This leaks it to every key holder.
- The plan did not ask for an MCP tool at all. The same list is also readable by any local MCP agent, which matters less locally.
- Fix: move `excluded_domains` to the never-remote arm (`None`, like the browser tools). At most Admin, but there is no remote use case, so local-only is better.
- Update scope_matrix in tests/team_store.rs and the "Read-only on the index" line in security.md (which currently lists it as a search-scope tool).

**Important: crates/furrowly-core/src/jobs/store.rs:515-517 (recover_jobs) together with jobs/runner.rs:692, 1023-1027, 1045-1048. Recovery overwrites a dataset job's saved early-stop reason (coordinator lead 1, confirmed).**
- `recover_jobs` sets `error = 'interrupted by process exit; resumable'` on every running job, unconditionally.
- A dataset job keeps its first stop reason in `error` on purpose ("so a restarted job reports the same reason", runner.rs:1029-1031). The possible reasons are `STOP_MAX_ROWS`, `STOP_MAX_SECONDS`, `STOP_MAX_FETCHES` and `CAP_ERROR`.
- After a restart, `stop_reason(row.error)` reads the interrupt text and returns `None`, so the resumed job forgets it had stopped. It can go on fetching past its limits and/or report the wrong final outcome (runner.rs:1390-1394 picks completed or failed and the notice from `stopped`).
- `set_job_status(Running)` leaves `error` in place for non-terminal states. So `note_stop` (`WHERE error IS NULL`) can no longer save a new stop reason for the rest of that run, and a second crash loses it as well.
- Running jobs also show "interrupted ... resumable" as their error until they finish.
- Fix: do not store the interruption in `error`. The `interrupted` status and the `recoveries` count already say it. If a note is wanted, write it only `WHERE error IS NULL` and have `stop_reason`/`note_stop` treat that note as empty.
- Add a test: a dataset job with `error = STOP_MAX_ROWS` (or `CAP_ERROR`) in `running` state, `recover_jobs`, resume; it must keep and report the same reason.

**Important: crates/furrowly-core/src/fetch.rs:461-477 and 623-631. The crawler builds a new reqwest Client for every fetch.**
- `crawl_prefs` is set on every crawler fetch (crawler.rs:877), so each page builds a new client: a new TLS config and platform verifier, a new resolver, and an empty connection pool. This happens even when there are no exclusions.
- Keep-alive and TLS session reuse to the same host are lost, so each crawled page pays a full TCP and TLS handshake plus the cost of building the client. This is a CPU and latency regression on the background crawler, against the resource budgets, and it was not measured.
- Fix: build the guarded client once and have its redirect policy read a shared exclusion set, for example an `Arc<RwLock<Vec<String>>>` or `ArcSwap`-free equivalent held by `Fetcher` and updated by add/remove_excluded_domain. Alternatively, build one scoped client per crawl run, keyed on the prefs `Arc`, and only when `excluded` is non-empty.

**Important: crates/furrowly-core/src/scrape.rs:601, engine.rs:1591-1592, map.rs:131-230, docs/ingest.rs:446-457, poller.rs:479, robots.rs:169. Exclusions are checked only on the first URL (or not at all), so excluded hosts still get requests.**
- Outside the crawler, `FetchOptions` has no `crawl_prefs`, so redirects into an excluded domain are followed. `scrape` (fetch_page, extract, jobs, monitors, Firecrawl and Tavily routes) and `index_url` (the extension's `/api/v1/visit` and `/api/v1/index`, `index.add`) refuse only after the excluded host has already been fetched. A redirect from t.co or an allowed site to the bank still sends the request.
- In `scrape`'s auto-render path, the browser also renders `page.final_url` (scrape.rs:581) before the check at line 601. That is a second, full-browser visit to the excluded host.
- `map_site` (MCP `map_site`, Firecrawl `/v1/map`, callable by any search-scope team key) has no exclusion check at all. It fetches robots, sitemaps and walk pages of an excluded domain and returns its links.
- `index_docs` (docs ingest `fetch_allowed`) has no check and stores documents from excluded hosts.
- Feed polling and robots fetches follow redirects to excluded hosts unchecked.
- So security.md:554 ("apply to ... guarded fetches") and the tool description "excluded from fetching" are not backed by the code. Neither is the test name `excluded_domain_is_never_fetched_or_indexed`, which only covers the first URL.
- Fix: put the exclusion check into the shared guarded redirect policy (the shared set from the previous finding) for `client`, `bytes_client` and `no_redirect_client`, so every fetch path refuses an excluded hop before the request.
- Add an exclusion check at the start of `map_site`, at docs ingest, and in `scrape` before `render(&page.final_url)`.
- Add redirect tests for the scrape and index_url paths (and map), using the 127.0.0.1 pattern from the existing test.

**Important: crates/furrowly-core/src/urlpolicy.rs:73-86 (normalize_domain). Common exclusion syntaxes are accepted but have no effect.**
- `*` is not a forbidden host code point in WHATWG/`url`, so `*.bank.example` is stored literally and matches nothing.
- `.bank.example` (cookie style) parses with an empty leading label and is stored with the dot. `host_in_domain(host, ".bank.example")` then fails for both the apex and its subdomains, because after `strip_suffix` the remainder does not end in `.`.
- The user believes the site is excluded and it is not. This is a silent failure of a privacy control. (I could not confirm this by running it, since cargo was off-limits. It follows from the `url` crate's host rules.)
- Fix: strip a leading `*.` or `.`, reject any remaining `*`, empty labels or other non-hostname characters, and say in the CLI output that subdomains are included.
- Add these inputs to `normalize_excluded_domains` and `invalid_exclusions_are_rejected`.

**Minor: crates/furrowly-core/src/engine.rs:2161 (inspect), tools.rs:1737 (page_changes), 1844 (related_pages).**
- Documents and snapshots already indexed from an excluded domain are hidden from search but still returned by `index_inspect`, `page_changes` and `related_pages`, including to team keys. They are also not removed.
- The MCP tool description says "excluded from ... results".
- Fix: either filter these tools with `is_excluded_url`, or document that adding an exclusion hides the domain from search only and point to `forget --domain` for deletion. Optionally offer to run that when an exclusion is added.

**Minor: crates/furrowly-core/src/jobs/store.rs:481 and recover_jobs.** The expired-owner filter uses SQLite `unixepoch()`, while `verify_api_key` uses the engine `Clock`. A test clock and real time can disagree, so a key can be refused at the gate while its jobs still run, or the other way round. Pass `now` as a parameter.

**Minor: crates/furrowly-cli/src/team_cmd.rs:55-57, 187.**
- `--expires-at` takes raw Unix seconds, and `key list` shows it as a raw integer while the other columns are UTC.
- There is no marker for expired keys, and `team status` counts them as live.
- Fix: accept a duration or an RFC 3339 date (no new dependency needed, chrono is already in the tree), print `utc(e)`, and show "expired".

**Minor: crates/furrowly-http/tests/team.rs.** No end-to-end test shows that an expired key gets 401 on the team listener. The plan says "Test ... expired/revoked keys", and the revoked case has an HTTP test (`a_revoked_key_is_refused_on_its_next_request`). Add the same for expiry, with a short `expires_at` and a controllable clock, or by setting `expires_at` in the past directly in the DB.

**Minor: crates/furrowly-core/tests/upgrade.rs:343-352.** There is no `v9.sqlite` fixture and no `opens_v9_database` entry in the upgrade matrix (counts and hashes). H4 asks for upgrades from every supported schema. The hand-built v9 in the new test is correct, but it is not a real-shaped v9 index.

**Minor: crates/furrowly-core/src/jobs/store.rs:553-556.**
- `interrupted` jobs created more than 7 days ago are failed as `expired` by the stale-queued sweep. A long crawl that is interrupted after day 7 is failed instead of resumed.
- Fix: count from `updated_at` for `interrupted` jobs, or exempt them.

**Minor: crates/furrowly-core/src/scrape.rs:324, 601, engine.rs:1584.**
- Each scrape now loads the full prefs (rules, topics, exclusions) from SQLite twice through the blocking pool. Batch, extract and monitor runs pay this for every item.
- Each `is_excluded` check also runs `Url::parse` twice for every exclusion and every candidate (`host_in_domain` -> `normalize_host`).
- Fix: load prefs once per scrape, and store exclusions already normalised so matching can compare strings directly.

**Minor: docs and process.**
- The commit message and docs/security.md present H3-C only, but the commit also includes H4 job-state recovery (schema in v10, `interrupted` as a new JobStatus wire value visible in MCP `dataset_get` and in the native and compat job status). The ledger lists H4 job-state recovery as a separate later task. The coordinator should record that v10 now covers both, and that `interrupted` is a contract addition (H5).
- In docs/security.md:553, the Gaps entry "Team key expiry (closed in v10)" should say that expiry stops requests but (until the first Important finding is fixed) not the key's monitors and jobs.
- In docs/security.md:554, "guarded fetches" overclaims (see the redirect finding).
- In docs/launch-checklist.md, the H3, H4 and H6 rows report "measured (pending-commit)" results and a size of 16,914,152 B. The coordinator has to re-measure these, since the checklist may hold only measured results.

## Counts

Critical 0, Important 6, Minor 8.
