# H3-C fix 1 (commit 4e8ea0d on phase-8-h3c-r)

All 6 Important findings fixed; Critical: none. Security fixes (1, 2, 5, 6) had tests written first; the exclusion ones were run against the pre-fix source and failed (5 of 11 failed before the fix).

1. Expiry teardown: new `inactive_key_ids_sql(now)` (revoked OR expires_at <= now, engine clock) used by `due_monitors`, `runnable_jobs(limit, now)`, `active_remote_job_count(now)` and the remote monitor cap. New `Store::expire_api_keys` / `Engine::expire_api_keys` apply the revoke teardown (monitors off, jobs cancelled, running ones too) to expired keys; the job runner and monitor runner call it on every pass. Design choice: the key row stays "expired", not marked revoked. `ApiKeyInfo::is_live(now)` and `Engine::live_api_key_count` fix `team status` and settings `live_keys`. Test: `an_expired_keys_monitors_and_jobs_stop_at_expiry`, `expired_keys_do_not_count_toward_the_remote_monitor_cap`.
2. `excluded_domains` is now never-remote (None); scope_matrix and security.md updated.
3. `recover_jobs` no longer writes `error`; test `recover_keeps_a_datasets_saved_stop_reason`.
4+5. Crawler no longer builds a client per fetch. Fetcher holds a shared exclusion set read by the redirect policy of all three clients; `guarded_url` also refuses an excluded first URL (covers robots, feeds, fetch_bytes). Design choice: `Fetcher::set_exclusions` is refreshed from the DB by `Engine::prefs()`, add/remove, engine open and each crawl run, so another process's change is picked up on the next operation. A tiny race exists only between two concurrent refreshes. `map_site` and docs ingest check the start URL; scrape checks before auto-render. Tests: shared_exclusions_guard_every_fetcher_client_and_removal_reallows, index_url/scrape_never_requests_an_excluded_redirect_target, map_site_refuses_an_excluded_seed_without_any_request.
6. `normalize_domain` strips a leading `*.` or `.`, rejects `*`, empty labels. Tests in urlpolicy.rs and tests/exclusions.rs. security.md notes it.

Not tested: docs-ingest start-URL check and scrape pre-render check (need a registry mock / browser); redirect guard covers them.

## Skipped Minors
Inspect/page_changes/related_pages still return excluded docs (documented in security.md with `forget --domain`); unixepoch() in recover_jobs/expire_jobs; CLI `--expires-at` format and expired marker in `key list`; HTTP end-to-end expiry 401 test; v9 upgrade fixture; interrupted jobs counted from created_at in the 7-day sweep; double prefs load per scrape and repeated Url::parse in matching; H4 commit-scope/ledger and launch-checklist re-measure (coordinator).

## Test results
- furrowly-core all test targets: 1772 passed, 2 failed, both pre-existing on the base commit (fetch::fetch_bytes_respects_cap_without_content_length, proxy::mixed_dns_answer_uses_only_public).
- api/http/cli: team TLS tests (45 in furrowly-http team + cli acceptance_phase7::team_listener_end_to_end) fail with connection reset; the same failure occurs on the base commit (environment), so they could not verify anything here.
- clippy -D warnings clean for core/api/http/cli, except a pre-existing `drop_non_drop` in semantic/codec.rs (allowed with -A to check the rest).
