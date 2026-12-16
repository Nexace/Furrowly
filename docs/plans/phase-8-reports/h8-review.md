# H8 review: `furrowly doctor` extension, counters, redacted logs, export

Worktree /home/user/wt/h8, branch phase-8-h8-r, commit ad54cef (one wip commit), compared against merge-base 589ae64 on phase-8.
Read-only review: cargo was not run (per brief), and no files were edited.

**Verdict: Spec FAIL, Quality CHANGES.**
Findings: Critical 0, Important 9, Minor 12.

## Scope and hygiene checks

- The diff does not touch apps/, SwiftUI, Tauri or icons.
- Cargo.lock is unchanged, so no new crate.
  - `reqwest` moved in furrowly-cli from dev-dependencies to dependencies, with the same feature set core already uses (rustls, http2, gzip, brotli). Feature unification therefore changes nothing.
  - It is still a new direct runtime dependency of the CLI, and it exists only to build the unsafe probe client described in I1. Moving the probe into core removes it.
- There is no schema or migration change, so no clash with v9 (H2-A) or v10 (H3-C).
- **Merge with phase-8.** `git merge-tree phase-8 HEAD` is clean. phase-8 has only advanced with docs since the merge-base, so doctor.rs merges cleanly on top of H4-A's doctor.
  - H8 follows H4-A's "add a fn and a table row" pattern.
  - All new rows come after the STRUCTURAL pair.
  - Existing `Options { deep, core_running }` literals in backup.rs, durability.rs, fault_matrix.rs, upgrade.rs and doctor.rs gained `..Default::default()`, because `Options` is no longer `Copy`.
- **Clash with h3c (phase-8-h3c-r, de73cc7).** Both branches edit `doctor__the_json_shape_is_stable.snap`, `fault_matrix.rs`, `upgrade.rs`, `scrape.rs`, `engine.rs`, `dispatch.rs`, `proto.rs` and `launch-checklist.md`. `git merge-tree phase-8-h3c-r HEAD` is textually clean. In the merged tree:
  - The snapshot carries both "schema version 10" (h3c) and the 9 new rows plus `counters` (h8).
  - The fault_matrix.rs `deep()` helper keeps `..Default::default()`.
  - h3c's new fault_matrix tests build `EngineOptions`, not `doctor::Options`, so no compile break.
  - h3c's exclusion check lands inside what h8 renamed `scrape_inner`. That is correct, but there is a semantic clash: see I8.
  - Whichever branch merges second must re-run `cargo test -p furrowly-core --test doctor --test fault_matrix --test upgrade` and accept nothing in insta blindly.
- **Overlap with h5.** h5 freezes `docs/contracts/rpc.md`. h8 adds `counters` and `providers` to the `index.status` result, which is additive (R4) but undocumented there and in docs/local-api.md (m10).
- **Snapshot changes.** They are justified: 9 new check rows, all deterministic with default Options, plus the `counters` object.
  - The weakening of `a_healthy_index_is_all_ok_in_both_modes` (now also accepts `UNTESTED`) is justified, because the new rows default to UNTESTED.

## Spec coverage against the plan item (H8) and R3

| Plan requirement | State |
|---|---|
| Doctor human and JSON output, stable exit codes 0/1/2/3 | Done |
| No network by default; explicit `--network` | Done, but the probe is unsafe (I1, I2) |
| Read-only | Done |
| Core and socket health | Present as a row |
| DB schema and quick_check | Inherited from H4-A |
| Index counts | Inherited from H4-A |
| Vector backlog | Present, but wrong on a pre-v9 index (I4) |
| Job queue | Present |
| Budget | Present |
| Provider configuration without keys | Present, but shows a missing key as OK (I5) |
| Worker and model availability | Partial: the embedder's worker is not checked (I6) |
| Browser | Present |
| No fake green | Violated: I5, I6, I7 (zeros presented as counters) |
| Request/job correlation IDs | **Not met** (I3): every event gets a fresh random ID, and `job_id` is always `None` |
| Cache-hit ratio, latency distributions, per-reason scrape failures | Present for `Engine::scrape_with` only. Crawler and index paths are not counted (m7) |
| Queue depth, model loads/unloads, retry counts | In-process only, and model loads/unloads measure the wrong thing (I7). The log never records them, so the log-sourced doctor view shows hard zeros (I7) |
| Budget exhaustion | Scrape status only |
| Log rotation and cap | Done: 5 MiB plus one backup |
| Redaction of secrets, URL query and body | Done for the simple cases. Several reachable bypasses (I2, I9) |
| No telemetry | Done |
| Opt-in local export, preview and redact | Done, 0600 and create_new. There is no preview step, only "review the file" (m5) |
| Tests: fixture-secret redaction, rotation, offline doctor, broken DB/provider/worker | Mostly done. Export-with-secret-logs, network-probe secret and pre-v9 doctor are untested |
| Troubleshooting docs and support workflow linking known limitations | Done. privacy.md was not updated (I8) |
| UI dashboard reads counters | Out of scope (patch list 1, NOT RUN). OK |

## Findings

### Important

- **I1 (security regression of H3-A's fix): crates/furrowly-cli/src/ops_cmd.rs:59-64.**
  - **Problem.** `doctor --network` builds its own `reqwest::Client::builder().no_proxy().timeout(..)` with the default redirect policy (follows up to 10 redirects) and no guarded resolver. It passes that client to `Provider::from_config` for Brave, Tavily and Marginalia.
    - The provider/mod.rs:141 contract says these "carry a key, so the caller passes the guarded client that follows no redirects (`Fetcher::no_redirect_client()`)".
    - Brave's `X-Subscription-Token` is not one of the headers reqwest strips on a cross-host redirect, and Tavily's key travels in the body, which a 307/308 resends.
    - This reintroduces exactly the bug H3-A was failed for.
  - **Fix.** Build `Fetcher::new(FetchLimits::default())?` and pass `fetcher.no_redirect_client().clone()`. Better still, move the probe into core next to `Engine::test_provider` (engine.rs:2496), which already does this. Then drop the CLI's direct `reqwest` dependency. Add a wiremock test in which a 302 to a second server must not receive the key.

- **I2 (secret leak in doctor output and export): crates/furrowly-cli/src/ops_cmd.rs:75 with crates/furrowly-core/src/observability.rs:177.**
  - **Problem.** The probe failure reason is `redact_text(&e.to_string())`.
    - For SearXNG, Tavily and Marginalia, `ProviderError::Network` holds `reqwest::Error::to_string()`, which reqwest 0.13.5 (error.rs:301) formats as `... for url (https://host/search?api_key=SECRET&q=...)`.
    - `redact_text` only treats a word as a URL if it *starts with* `http://` or `https://`. The word here starts with `(`, so the `?api_key=` query passes through verbatim.
    - It is then printed in the `provider_probe` reason (text and JSON) and written into `--export`.
    - The cli_ops fixture already configures a SearXNG `base_url` with `?api_key=`, but `doctor_network_probe_broken_provider_degraded` uses a key-less URL and asserts no secret.
  - **Fix.** Use `e.public_message()` (provider/mod.rs:~100), which exists for exactly this. Also make `redact_text` find URLs anywhere in a token (see I9). Add a test: `--network` against `http://127.0.0.1:9/?api_key=FAKE...` must not print FAKE in stdout, stderr or the export.

- **I3 (spec gap): crates/furrowly-core/src/scrape.rs:317, crates/furrowly-core/src/engine.rs:~1166 (`record_search_latency`), crates/furrowly-core/src/observability.rs:73.**
  - **Problem.** The plan requires "request/job correlation IDs". Each log event mints its own `new_correlation_id()`, so no two events ever share an ID, and `job_id` is passed as `None` at every call site. The ID correlates nothing: not the RPC/HTTP/MCP request, not the job, not the retry chain. The checklist row is marked PASS anyway.
  - **Fix.** Thread an ID from the entry point (RPC request id, HTTP request, MCP call, job id plus item seq) through `ScrapeOptions` or a task-local, and pass `job_id` from the job runner. Otherwise mark the item NOT DONE in the checklist with the reason.

- **I4 (false FAILED that tells the user to discard the index): crates/furrowly-core/src/doctor.rs:659-700 (`check_vector_backlog`).**
  - **Problem.** The SQL references `v.model_version` and `v.chunker_version`, which exist only from schema v9.
    - H4-A's `check_vectors` (doctor.rs:555-566) guards this explicitly ("A database from before schema 9 has no generation columns; doctor never migrates it").
    - On a pre-v9 index with semantic enabled (the normal case right after upgrading the binary, when the docs say run doctor and a backup first), the query errors with "no such column".
    - `Check::from_error` then returns FAILED with `CORRUPT_STEP` ("Restore the newest backup ... or move furrowly.db ... aside"). That is exit 2 and advice that loses data, for a healthy index.
  - **Fix.** Reuse the `pragma_table_info` guard: drop the generation terms, or return SKIPPED or DEGRADED "migration pending" when `user_version < LATEST`. Add an upgrade.rs case running doctor on the v8 fixture with `semantic_model: Some(..)`. Consider calling the same SQL as `Store::embed_backlog_count` (semantic/codec.rs:547) so the two cannot drift.

- **I5 (fake green): crates/furrowly-core/src/doctor.rs:778-793 (`check_providers`).**
  - **Problem.** A Brave or Tavily provider with an empty key is reported `OK` with detail "brave: api key missing". Every live search to it will fail with auth.
  - **Fix.** Return DEGRADED when any keyed provider has `key_configured == false` (Marginalia falls back to the public key, so it is exempt). Add a test.

- **I6 (fake green): crates/furrowly-core/src/doctor.rs:863-912 (`check_models_workers`).**
  - **Problem.** The `furrowly-rerank` worker binary is only checked when the reranker is enabled. The embedder also runs in that binary (`EmbedderSpec::from_config` in semantic/embed.rs:79 returns `WorkerMissing` without it). With semantic search on, reranking off and the worker missing, the row says OK "embedding model ... installed" while no vector can be built.
  - **Fix.** Check `worker_exe()` when either model is enabled, and name it "model worker".

- **I7 (counters presented as measured but not measured): crates/furrowly-core/src/observability.rs:371-425, crates/furrowly-core/src/scrape.rs:330-334, crates/furrowly-core/src/engine.rs:618-624, 685, 757, 784, 2475.**
  - **Problem 1: hard zeros in the log view.** Only `search` and `scrape` events are ever written to the log; a grep finds no `record(` call for `retry`, `budget_exhausted`, `model_load`, `model_unload` or `queue_depth`. In addition, the scrape event hard-codes `"retries": 0`.
    - So whenever no core answers (the common doctor case), doctor prints `counters (log): ... retries 0, ... model loads/unloads 0/0, queue depth 0`.
    - These read as measured values but are structurally always 0.
  - **Problem 2: the in-process "model loads" count measures the wrong thing.**
    - It counts `build_embedder` and `build_reranker` spec construction, which the code itself says "Never spawns: the worker starts on the first embed call".
    - Real worker spawns and idle unloads (`idle_unload_secs`) are not counted at all.
    - `model_unloads` only moves on a settings change.
  - This is the "fake green" the plan forbids. The checklist notes part of it, but the output does not.
  - **Fix.**
    - Write the missing events: per-scrape retries from `retry::run`, queue depth from status, and real worker spawn and exit from the `WorkerClient`.
    - Otherwise emit `null` (or omit the field) for counters with no source and render "not recorded".
    - Rename the current counter to e.g. `worker_specs_built`, or count in `WorkerClient`.

- **I8 (privacy, plus a semantic clash with h3c): crates/furrowly-core/src/scrape.rs:328-334; docs/privacy.md:60-66, 79; docs/security.md:56-59.**
  - **Problem 1: a new persistent browsing record.** Every scrape now appends the caller's URL (path kept, up to 100 characters, via `redact_input`) to `<data>/logs/furrowly.jsonl`, plus `furrowly.jsonl.1`.
    - Each file holds up to 5 MiB, which is tens of thousands of URL paths of browsing and agent history.
    - This includes named-profile (logged-in) pages.
    - `forget`, `forget --domain` and `--history` do not touch it.
  - **Problem 2: clash with h3c's exclusions.** After the h3c merge, a scrape of an *excluded* domain is refused, yet h8's wrapper still logs its URL with `skipped_policy`. The user's exclusion is defeated in the log.
  - **Problem 3: the docs are now wrong.**
    - privacy.md's data-folder list does not mention the new log.
    - privacy.md's "Not removed by forget" list does not mention it either.
    - privacy.md:79 says keys are not written to logs, which is undermined by I2 and I9.
  - **Fix.**
    - Log host only, or a per-run salted hash of the URL, not the path.
    - Never log the URL for `skipped_policy` or an excluded domain.
    - Make `forget --domain` and clear-history truncate the log, or document it in privacy.md and security.md "Not removed by forget".
    - Add `logs/furrowly.jsonl` to the privacy.md file list.

- **I9 (redaction bypasses; security-sensitive per the brief): crates/furrowly-core/src/observability.rs:27-53, 145-201; crates/furrowly-core/src/scrape.rs:334.**
  - **Bypasses verified by reading the code:**
    - (a) `Authorization: Basic dXNlcjpwYXNz` and `Authorization: Token abc`: the empty value after `:` sets `pending`, the next word (`Basic`) is the one replaced, and the credential that follows is emitted verbatim. Only `Bearer` is special-cased.
    - (b) URL detection is a case-sensitive `starts_with` on whitespace tokens. Each of these keeps its query and userinfo:
      - `HTTPS://h/?token=x`
      - `"https://..."`
      - `(https://...)`
      - `url=https://h/?key=x`
      - `<https://...>`
    - (c) Text keys are an exact allow-list. These pass:
      - `x-api-key: v`
      - `X-Subscription-Token: v` (Brave's header)
      - `api-key=`
      - `client_secret=`
      - `key=`
      - `session=`
      - JSON-in-a-string `{"api_key":"v"}` (the token is `{"api_key":"v"}`, whose key part is `{"api_key"`)
    - (d) Object keys are exact matches. These pass:
      - `brave_api_key`
      - `x-subscription-token`
      - `client_secret`
      - `key`
      - `headers`
      - `cookies`
    - (e) `redact_text` re-joins on single spaces, so it silently rewrites every logged string, which is lossy.
  - **Reachable leak.** (b) is reachable today: `scrape.rs:334` logs the raw caller-supplied `url`, not the canonicalized `Url`. `Url::parse` accepts `HTTPS://host/?api_key=SECRET`, so `furrowly scrape 'HTTPS://...?...'` or the MCP `fetch_page` tool writes the secret query to the log and to any export.
  - **Docs over-claim.** docs/security.md and docs/troubleshooting.md claim "URL userinfo, query and fragment are redacted by default".
  - **Fix.**
    - At the call site, log the parsed URL through `settings::redact_url` (or host only, per I8), never the raw input.
    - In `redact_text`, find `scheme://` case-insensitively anywhere in a token, and strip trailing punctuation.
    - Treat any key containing `key`, `token`, `secret`, `password`, `auth`, `cookie` or `session` (case-insensitive, substring) as secret.
    - Redact the whole remainder after an `Authorization:` or `Proxy-Authorization:` key.
    - Preserve whitespace.
    - Add fixture tests for each case above.

### Minor

- **m1: crates/furrowly-core/src/doctor.rs:914-933 (`check_browser`).** "No browser found" is reported UNTESTED, but it *was* tested.
  - It should be DEGRADED, or a neutral "UNAVAILABLE", when the user set `browser.executable` and it does not exist.
  - Plain "not found" without an override could stay non-failing, but under a correct label.

- **m2: crates/furrowly-cli/src/ops_cmd.rs:53-57.** `breaker_states` is `None` whenever the core answers but has zero providers (`providers` is skipped when empty, so the `.filter(|v| v.get("providers").is_some())` drops it), or when the full `IndexStatusDto` fails to deserialize.
  - The row then claims "no core answered", which is false.
  - Fix: pass `Some(vec![])` when a core answered, and deserialize only the `providers` field.

- **m3: crates/furrowly-api/src/proto.rs:416.** `deserialize_breakers` rejects any unknown breaker state, which fails the whole `IndexStatusDto`.
  - A newer core adding a state breaks older CLIs' doctor and status, and other clients.
  - Fix: map unknown states to `"unknown"` (contract stability ahead of H5).

- **m4: crates/furrowly-core/src/doctor.rs:244-266.** Non-index checks are lost when the index cannot be read.
  - When `open_index` fails (exit 3), or a STRUCTURAL check fails, the non-index rows (providers, probe results already fetched over the network, models, browser, budget) are dropped or SKIPPED as "index file failed an earlier check".
  - They do not depend on the index. Run them regardless.

- **m5: crates/furrowly-cli/src/ops_cmd.rs:136-187.** The export has no preview step, and it includes the absolute `data_dir` (line 157), which carries the OS username.
  - The plan says "preview/redact before sharing".
  - Fix: add `--export -` (stdout) or print a summary of the included sections, and replace the home prefix with `~`.
  - Also, a write error after `create_new` leaves a partial file.

- **m6: crates/furrowly-cli/src/ops_cmd.rs:177-184 with main.rs.** An existing export file exits 2 (UsageError), the same code doctor uses for "FAILED: index damaged".
  - Scripts cannot tell the two apart.
  - Fix: use 3 ("could not run"), or document the overlap in troubleshooting.md.

- **m7: crates/furrowly-core/src/scrape.rs:309-337.** Counters cover only `Engine::scrape_with`.
  - The crawler, background refresh and `index_url` paths (engine.rs:~1581 `fetch_raw`), and job-item retries, are not counted, so the "per-reason scrape failures" and cache ratio describe a subset.
  - Document it in the counters section, or count at `fetch_raw` as well.

- **m8: crates/furrowly-core/src/engine.rs:~1166 and crates/furrowly-core/src/observability.rs:90-141.** Every search now runs blocking file I/O on the Tokio worker under a process-global mutex: `create_dir_all`, `metadata`, `open`, `append`, `close`.
  - This adds latency to the keyword path, which the ledger guards at the percent level (the opt-level "z" change was rejected for 3.8-5%).
  - No bench was run.
  - Fix: buffer through a channel to one writer task (or `spawn_blocking`), and run `local_search` before and after.

- **m9: crates/furrowly-core/src/observability.rs:126-131.** Rotation is guarded only by an in-process mutex.
  - Two processes (serve, mcp, CLI) rotating at once can `remove_file(.1)` the log the other just rotated, losing a generation.
  - `aggregate_log` reads only the current file, so counters silently reset at each rotation; state that in the output.
  - Files are created with the default umask (the 0700 data dir protects them; `FURROWLY_DATA_DIR` may not be 0700). Use `create_private_dir` and 0600.

- **m10: crates/furrowly-api/src/proto.rs:377-397, crates/furrowly-api/src/dispatch.rs:517-520.** New `index.status` fields `counters` and `providers` (breaker states) are not documented.
  - They are not in docs/local-api.md, and not in h5's docs/contracts/rpc.md after merge.
  - There is no contract fixture under fixtures/v1/added/ as h3c did for its additions.
  - `providers` here means breaker state, while doctor's `providers` row means config summary. Rename to `provider_breakers`.
  - The field type also changes with the `server` feature (`CountersSnapshot` vs `Value`).

- **m11: crates/furrowly-cli/tests/cli_ops.rs:380-390 and :331-356.** Two tests are weaker than they look.
  - `doctor_broken_db_never_panics` checks stdout for "panic", but panics print to stderr, so the check cannot fail. Check stderr too.
  - `doctor_export_redacted_and_no_overwrite` runs with an empty log, so the export's log-redaction path is never exercised with fixture secrets. Seed `furrowly.jsonl` with secret-bearing lines (raw string lines and JSON lines) and assert they are gone.

- **m12: docs/launch-checklist.md:27-28.** Both H8 rows are marked PASS with "commit pending-commit" placeholders.
  - The size and test numbers (16,964,016 B; 2118 passed) come from the implementer and are not re-measured (R8).
  - The second row is PASS while correlation IDs (I3) and log-sourced counters (I7) are not delivered.
  - Mark both FAIL or partial until I1-I9 are fixed, then fill in the commit and coordinator-measured evidence.
  - Cosmetic: `check_storage_budget`'s reason reads "1.2 MB/500.0 MB bytes" (doctor.rs:~760); drop "bytes" when using MB. `scrape_failures` contains `success` and `unchanged` counts; rename it `scrape_outcomes` before H5 freezes the shape.

## What is good

- The exit-code logic keeps UNTESTED out of the overall status, as the docs describe.
- No-network-by-default holds; the only local I/O is socket and browser path discovery.
- The export uses `create_new` plus 0600 and refuses to overwrite, with a test.
- Provider summaries never carry keys, and SearXNG and Marginalia URLs go through `settings::redact_url`, with a unit test.
- The rotation unit test is real.
- The `breaker_states` mapping is tested, including half-open after the cooldown.
- `retry::run` counter tests assert both counted and not-counted paths.
- The troubleshooting section is clear, and links known-issues, backup-and-recovery and security.
