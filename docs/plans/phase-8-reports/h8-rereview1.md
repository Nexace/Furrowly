# H8 re-review 1 (scoped): `git diff ad54cef..HEAD` (245438b)

Worktree /home/user/wt/h8, branch phase-8-h8-r. This was a read-only review: cargo was not run and no files were edited. `graphify` is not installed in this environment, so the code was read directly.

**Verdict: Quality APPROVE (with Minors). Spec PARTIAL.**

Spec is PARTIAL because two plan items were de-scoped, not built: correlation IDs and model loads/unloads. Plan line 89 says a missed gate needs a user decision and a visible limitation. The visible limitation is in place (checklist PARTIAL, docs). The user decision still has to go into the ledger.

Counts: Critical 0, Important 0 (new), Minor 7 (new or residual).

## Hygiene

- Cargo: `git diff 589ae64..HEAD` shows no change to any Cargo.toml or Cargo.lock.
  - The CLI's runtime `reqwest` dependency is gone; the dev-dependency is restored exactly as it was.
  - `wiremock` was already a dev-dependency of core.
- Nothing under apps/, SwiftUI, Tauri or icons is touched.
- There is no schema change.
- No stale `correlation_id`, `model_loads`, `scrape_failures` or `record_model_*` remains in the code, the snapshot or the docs.

## Original Important findings

| ID | State | Evidence |
|---|---|---|
| I1 probe client | ADDRESSED | The probe moved to core: `doctor::probe_providers` (doctor.rs:44). The CLI passes `Fetcher::new(FetchLimits::default())?.no_redirect_client()` (ops_cmd.rs:64), which is the same client `build_providers` and `test_provider` use (engine.rs:586, 2476). The new wiremock test sends a Marginalia key to a 302 origin and asserts the redirect target receives no request. |
| I2 probe reason leak | ADDRESSED | The reason is now `e.public_message()`, so Network and Parse errors carry no URL. The core test asserts that neither `FAKEKEY` nor `api_key` appears in any reason. The CLI test `doctor_network_probe_hides_a_secret_in_the_provider_url` checks stdout, stderr and the export. |
| I3 correlation IDs | ADDRESSED (claim removed) | The field is renamed `event_id`, with a doc comment saying it is not a correlation ID, and `job_id` is dropped. troubleshooting.md:168 says this explicitly, and the checklist says "NOT DONE". This is honest. It is still a spec gap that needs a user decision under plan line 89. |
| I4 pre-v9 vector_backlog | ADDRESSED | A `pragma_table_info('doc_vectors')` guard returns UNTESTED with backup-then-upgrade advice. upgrade.rs `doctor_on_a_v8_index_with_semantic_search_is_not_failed` asserts not FAILED, no restore advice and `user_version` still 8. It would fail without the fix. |
| I5 keyless Brave/Tavily | ADDRESSED | doctor.rs `check_providers` returns DEGRADED with a fix hint, and Marginalia and SearXNG are exempt. The test checks DEGRADED and exit 1 without a key, and OK with one. It would fail without the fix. |
| I6 worker for embedder | ADDRESSED | The worker is checked whenever either model is enabled, behind the existing early SKIPPED when neither is. The test with semantic search alone asserts "model worker" in the reason; the old code printed no worker text in that case. The fix hint is wrong when only the worker is missing (N2). |
| I7 fake counters | ADDRESSED | `model_loads`/`model_unloads` are removed, along with the spec-build counting in engine.rs. `retries` and `queue_depth` are now `Option`. `aggregate_log` forces both to `None`, and text output renders "not recorded" plus "model loads/unloads not measured". The hard-coded `"retries":0` is gone. The aggregate test asserts `(None, None)` and the snapshot shows `null`. In-process `queue_depth` is real: `index.status` calls `engine.status()`, which sets it (engine.rs:1834), immediately before `counters_snapshot()` (dispatch.rs:516-518), and that is the only consumer. In-process `retries` is fed by `retry::run` on the scrape fetch path. |
| I8 browsing record / docs | PARTIAL (as agreed) | The scrape event logs `log_host(url)` only: the parsed host, or `<unparsed>`, never the raw input. It has a unit test with uppercase scheme, userinfo and query cases. privacy.md lists `logs/furrowly.jsonl(.1)` and says `forget` does not clear it. security.md has the same under "Not removed by forget", and privacy.md:79 no longer over-claims. **The excluded-domain part is deferred.** launch-checklist.md row 27 says "The excluded-domain log rule is deferred until h3c merges". privacy.md and security.md do not mention it. After the h3c merge, a refused excluded-domain scrape will still write that host to the log. Track this as a merge-time item. |
| I9 redaction bypasses | ADDRESSED | `redact_text` is rewritten and `is_secret_key` uses substring matching. Every listed case is closed: (a) Basic, Token and Proxy-Authorization values; (b) URLs in any case, anywhere in a word, inside quotes or brackets, and after `url=`; (c) and (d) the key variants and headers; (e) whitespace is now kept. `redaction_bypasses_are_closed` fails on the old code (implementer ran it red). The CLI test `doctor_export_redacts_secrets_already_in_the_log` seeds JSON and plain lines with secrets; it would fail on the old exact-key lists. The reachable leak is closed at its source: the scrape log no longer contains a URL. Residual non-reachable gaps are listed as N1. |

## Decisions judged

- **Correlation-ID claim removed.** Acceptable and honest: the code, troubleshooting.md and the checklist all say NOT DONE. It leaves a plan requirement unmet, so the coordinator needs the user's decision recorded in the ledger as a deferral. It must not be marked PASS.
- **Model-load counters dropped.** This is better than the previous fake count. Docs and text output say "not measured", and the JSON omits the fields rather than showing 0. Same ledger and user-decision note as above.
- **Log-sourced `retries` and `queue_depth` are now null.** Correct. Is anything still a fake green or a fake zero?
  - No fake green was found.
  - Two weak spots remain, both Minor:
    - The JSON `cache_hit_ratio` is `0.0` when there are no scrapes (N4).
    - `provider_breaker` shows a false UNTESTED, "no core answered", when a core did answer with no providers (N3, the m2 fix does not work).
  - `budget_exhausted` from the log is genuinely measured from scrape events. Its scope is documented.

## New or residual findings

- **Minor N1: crates/furrowly-core/src/observability.rs:193 (`redact_text`).** Only the first `=`/`:` in a word is judged as a key. These still pass verbatim:
  - Compact JSON whose first key is harmless: `{"a":1,"api_key":"FAKE"}`.
  - A schemeless query: `h:443/?api_key=FAKE` or `a=1&token=FAKE`.
  - A spaced assignment: `api_key = FAKE`, which is TOML style.
  - A second cookie in a header: `Cookie: a=x; b=FAKE`.

  None of these is reachable today, because `record()` writes only fixed fields: latency, status, cache_hit and host. They would become reachable as soon as a future event logs an error string, and the docs say "Keys whose name contains ... are redacted". Fix: scan every `[=:]` separator in a word, treat the `<key> = <value>` and `Cookie:` cases as rest-of-line, and add these cases to the test.
- **Minor N2: crates/furrowly-core/src/doctor.rs:960.** When only the worker binary is missing, the next step still says "Install missing models with `furrowly models install <name>`", which does not install the worker. Fix: give a separate hint for the worker, such as reinstalling or putting `furrowly-rerank` next to `furrowly`.
- **Minor N3 (m2 not actually fixed): crates/furrowly-cli/src/ops_cmd.rs:52-62.**
  - When a core answers with no live providers, `provider_breakers` is skipped, so `unwrap_or_default()` yields `Value::Null`.
  - `deserialize_with = "deserialize_breakers"` runs on an explicit `null`, and `Vec::<WireBreaker>::deserialize(Null)` errors, because `#[serde(default)]` only covers an absent field.
  - `.ok()` then gives `None`, and the row says "no core answered", which is false. This is the exact case m2 named. No test covers it.
  - Fix: `.unwrap_or_else(|| json!([]))`, or deserialize the field alone with `deserialize_breakers`. Add a unit test.
- **Minor N4: crates/furrowly-core/src/observability.rs:370.** `cache_hit_ratio` is `0.0` with zero lookups. The text output disambiguates with "(0/0)", but JSON consumers, including a future dashboard, see a measured-looking 0%. Make it `Option<f64>` (`null`) before H5 freezes the shape, or document it.
- **Minor N5: crates/furrowly-core/tests/doctor.rs (`the_probe_never_sends_a_key_to_a_redirect_target_or_prints_a_url`) and doctor.rs:44.**
  - The test passes the no-redirect client into `probe_providers` itself, so it proves the function's behaviour with a good client. It does not prove that the CLI picks that client; I1 was the CLI choosing the wrong one.
  - `probe_providers` still accepts any `&reqwest::Client`.
  - Fix: take `&Fetcher` and call `no_redirect_client()` inside, so a wrong client cannot be passed. The current test then covers the real contract.
- **Minor N6: crates/furrowly-core/src/doctor.rs:979 and 311-330 (m5 partial).** `home_relative` rewrites only `config.data_dir`. Doctor reasons in the exported report still carry absolute paths: "X found at /home/<user>/..." for a per-user browser install, and "cannot open /home/<user>/.../furrowly.db" on failure. The OS username can still appear in an export.
  - Fix: apply the same home-to-`~` rewrite to the serialized report, or to every string, before writing.
- **Minor N7: docs/privacy.md:65.** The new log bullet says a scrape's host is recorded, but does not mention the deferred exclusion caveat. Once h3c merges, add "including hosts you excluded", or implement the rule (see I8).

## Carried forward, accepted as skipped by the fix report (not re-raised)

- m4: non-index checks are skipped when the index is unreadable.
- m7: counter scope (now documented).
- m8: per-search synchronous log write; no `local_search` bench was run. The coordinator should bench this before merge, per the ledger's percent-level guard.
- m9: the cross-process rotation lock, and `create_dir_all` for `logs/` with the default mode.
- m10: the contract fixture.
- Also: `team_listener_end_to_end` fails on both the pre-fix and post-fix trees, per the fix report. The coordinator should compare against phase-8 before merging.
