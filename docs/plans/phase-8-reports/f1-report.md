# F1 report: Phase 8 final-review fixes

Branch `phase-8-f1`, cut from `phase-8` at 16cbea5. Linux x86_64 (root container). Tests were run through `scripts/noproxy.sh` with `furrowly-rerank` excluded and not built. Cargo.toml and Cargo.lock are unchanged, and no UI files were touched.

## Items

| # | Finding | Status | Commit |
|---|---|---|---|
| 1 | I1: blocked/excluded hosts leak through get_passage and url-less listings | done | 9ea88e3 |
| 2 | I2: restore resurrects revoked keys | done | 17d473a (+ clippy fix bb6e5a2) |
| 3 | M4: deadline-dropped scrapes uncounted; probe lease leaks on drop | done | 69f0207 |
| 4 | I3/R28: unusable-page verdict undocumented in contracts | done | e950b01 |
| 5 | M1: rpc.md missing Phase 8 additions | done | edaba63 |
| 6 | M2: root skip of read-only checks is silent | done | 259e81d |
| 7 | M3: stale launch-checklist text | done | af000a6 |

### 1. I1 (9ea88e3)
- `Engine::get_passage` returns no hit, so the caller gets the same NotFound text as an unknown ref, when the page's host is blocked or excluded (`Prefs::is_blocked`, which covers exclusions too). This applies to every caller, the owner included.
- For remote (team-key) callers:
  - url-less `index_inspect` drops blocked/excluded hosts from the domain list and removes the `rule` field;
  - url-less `page_changes` drops pages on blocked/excluded hosts. This is stricter than the brief, which asked only for excluded hosts.
- Local callers see the lists unchanged.
- Test: `tools::tests::a_remote_caller_cannot_read_pages_of_an_excluded_domain_indexed_earlier`. It was red before the fix. It covers get_passage for the key and the owner, plus the key's and the owner's views of index_inspect and page_changes.
- Docs updated: security.md (:67, :87), team-mode.md, and mcp/native-http/rpc contracts.
- Note: the url-less lists are filtered after the SQL LIMIT, so a remote caller can get fewer rows than the limit.

### 2. I2 (17d473a)
- (Wording corrected in fix round 2.) As committed in this round, the carry ran after the swap: restore read the `api_keys` of the kept `pre-restore` file read-only, then, in one transaction on the restored index:
  - keys absent from that index are revoked;
  - its `revoked_at` is carried over, and the key's work is torn down as `keys revoke` does;
  - an earlier `expires_at` wins.
- The CLI prints the revoked ids, any carried expiry, and the ids of the team keys that work now.
- Failure paths (tested):
  - With no previous index, or one that cannot be read (not SQLite, or `-wal`/`-shm`/`-journal` sidecars present), nothing is revoked. The CLI warns and lists the live keys with a revoke hint.
  - The damaged previous index is never opened, so it stays byte-exact.
- A dry run reports `keys: None`.
- Tests:
  - `backup.rs`: `restore_carries_key_revocations_over_from_the_replaced_index` and `restore_without_a_readable_previous_index_says_keys_were_not_checked`;
  - backup 13/13, backup lib 20/20, fault_matrix 9/9.
- Docs: backup-and-recovery.md (step 5, plus a jobs/monitors/webhooks resume note), team-mode.md, and security.md.

### 3. M4 (69f0207)
- A `ProbeLease` drop guard frees the half-open probe slot only if `probe_until` still holds its own lease.
- Tests:
  - `a_dropped_probe_frees_the_half_open_slot` (red before the fix);
  - `a_settled_probe_does_not_free_a_later_claim`.
- `Engine::scrape_until` is new, and the deadline is also read from a task-local set by `status::within`. A scrape dropped before it finishes is counted and logged:
  - `budget_exhausted` when its deadline has passed;
  - otherwise `cancelled`. This new counting also covers job aborts and client disconnects.
- The Firecrawl scrape and the Tavily extract/search scrapes pass their deadline.
- R25 is kept (a late page gives 408).
- Tests:
  - `deadline.rs`: `a_scrape_dropped_by_its_deadline_is_counted_as_budget_exhausted`;
  - `firecrawl.rs`: `timeout_is_end_to_end_for_a_slow_page` now also asserts `budget_exhausted == 2`.
- Docs: local-api.md.

### 4. I3/R28 (e950b01)
- New sections in firecrawl.md and tavily.md: "Unusable pages (H1, ruling R28; v1 behaviour change, not additive)". They cover the verdict table, per-route behaviour, what is not judged, false positives, and the fact that there is no opt-out. mcp.md and native-http.md got matching sections.
- Golden test `firecrawl.rs::a_login_wall_is_a_502_with_the_documented_body`: v1 and v2 give 502 with `{"success":false,"error":"the page is a login wall"}`. It is a characterization test, so there was no red step.
- RPC `page.get` uses `fetch_page`, not the judged scrape path, so it is not listed under R28.
- The ledger was not edited.

### 5. M1 (edaba63)
rpc.md now says "20 base + 5 added". Each addition below was checked against `dispatch.rs` and `proto.rs`:
- `index.excluded_domains`: gated by the "exclusions" capability, returns a string array; `hello` lists 8 capabilities.
- `index.status`: the optional fields `vectors`, `counters` and `provider_breakers`, with their shapes.
- `page.get`: a live-fetch error carries `data {status, retryable, retry_after_secs?}`.
- `providers.test` `error_class`:
  - AuthFailed and NotConfigured map to `auth`;
  - CircuitOpen, Http, Parse and a refused redirect map to `other`.

### 6. M2 (259e81d)
- `fault_matrix.rs::a_read_only_directory_is_a_clear_error_and_leaves_the_index_alone` and `doctor.rs::a_read_only_file_is_checked_and_a_read_only_directory_is_reported` print `SKIPPED (root): ...` under `--nocapture`.
- backup-and-recovery.md and the H4 row say these checks are NOT RUN on Linux as root, so the H4 row's fault_matrix 9/9 counts one test that did not run.
- I chose a printed skip over `#[ignore]`, as the brief asked.

### 7. M3 (af000a6)
- Status legend: PARTIAL is added with its meaning, and "PASS with documented ignores" is explained.
- H8 row: the `<refused>` log rule is done (h8f), and `team_listener_end_to_end` is attributed to the sandbox proxy env (ledger).
- "(pending-commit)" is removed from the H3 and H5 rows.
- H5 SDK row: measured at 5e1552c and not re-run after D2/D5.
- No row status was changed, and nothing was marked PASS.

## Final checks (HEAD bb6e5a2, before this report)
- clippy: `cargo clippy --workspace --exclude furrowly-rerank --all-targets -- -D warnings` is clean, after bb6e5a2 fixed three `cloned_ref_to_slice_refs` lints in my backup test.
- Tests: `cargo test --workspace --exclude furrowly-rerank --no-fail-fast` ran 100 suites: 2603 passed, 2 failed, 6 ignored. The 2 failures are the known environmental ones, `fetch_bytes_respects_cap_without_content_length` and `mixed_dns_answer_uses_only_public`.
- Release size: `cargo build --release -p furrowly-cli`, then a copy, `strip` and `stat -c %s`:
  - before (16cbea5): 22,382,960 B;
  - after (bb6e5a2): 22,424,944 B (+41,984 B);
  - both are over the 18,000,000 B macOS cap, as on base (R27, Linux).
- Not run: macOS/Windows, furrowly-rerank, and the read-only checks as non-root.

## Fix round 2 (re-review /home/user/sdd/f1-rereview.md)

Commits on top of e82d664: 4d564b2 (N1), a344350 (N2), a1c8c77 (N3), 8da5885 (N4), 3b7053d (nits), then this report.

### N1 related_pages (4d564b2)
- `Engine::related` drops every `outbound`, `inbound` and `cocited` entry whose host `prefs.is_blocked` (block rule or exclusion), and a `url` on such a host answers exactly as an unknown URL (`indexed:false`, empty lists).
- Decision: this applies to every caller, the owner included, because search hides these pages from the owner too (and `get_passage` already does the same for the owner). The owner keeps `index_inspect` by URL and `excluded_domains`. Named in mcp.md.
- The cap (`LIMIT`) applies before the drop, so a list can be shorter than `limit` (documented in the method and mcp.md).
- Test: `a_remote_caller_cannot_read_pages_of_an_excluded_domain_indexed_earlier` now has five pages with links, `rebuild_links`, and checks, for a key and the owner, that `related_pages` of two public pages names no hidden host in any list, that public backlinks remain (2), and that the excluded and the blocked page by their own URL equal the unknown-URL shape. It was red before the fix (the hidden pages appeared in all three lists). The `page_changes` assertions now expect the three public pages (still nothing hidden).
- security.md :67 and R23 rewritten. Search-scope surfaces checked again: `search_local_index`, `search_passages`, `research`, `web_search` results, `search_docs` (after N2), `find_similar` results, `get_passage`, `related_pages` hide hidden hosts for everyone; url-less `index_inspect`/`page_changes` hide them for a key; `index_status` holds counts; `monitor_*`/`dataset_get` hold the key's own work. Still answering for a hidden page given its own URL (named in security.md): `index_inspect`, `page_changes`, and `find_similar`, which uses the stored page's text as the comparison source (its results still exclude hidden hosts).

### N2 search_docs (a344350)
- `Engine::search_docs` passes `prefs.is_blocked` into a new `local::search_package_passages_except`; `search_package_passages` keeps its signature (benches, tests). For every caller, as search does.
- Test: `tools::tests::search_docs_drops_passages_of_a_hidden_host` (one docs.rs page kept, an excluded and a block-ruled docs host dropped, for a key and the owner); red before the fix.

### N3 restore key carry (a1c8c77)
- Chosen: apply the carry to the staged copy before the swap, not hold `jobs.lock`/`monitors.lock`. Holding those locks would only stop a core's job and monitor runners; a core that starts in the window still serves HTTP (a runner held elsewhere is not an error in `api_cmd::start_runner`), so revoked keys would still authenticate. Staging closes the window for authentication too.
- How: `swap` takes a `stage` callback that runs right after `quiesce`, under the exclusive lock on the live index and before any rename (on Windows before the hold is released, as before). It reads the prior keys through the connection that holds the lock (or, when the index is too damaged to lock, read-only as before, only without sidecars), then writes the staged copy only when `team::carry_needed` says a key row changes; the copy is set back to journal mode DELETE and must have no `-wal`/`-shm`/`-journal`, else the swap stops before any rename with nothing changed.
- Why no D4 guarantee weakens: the live and previous index are only read (the previous file is not opened at all now); every rename, rollback and set-aside path is unchanged because the carry finishes before the first rename; a copy with no key change stays byte-exact (`a_restored_sidecar_that_cannot_be_moved_keeps_the_restored_pair_together` still compares it with the backup). The one difference: when keys do change and the restored copy then fails to open, the set-aside `restore-failed` file holds the carried keys (the backup file itself is untouched).
- `carry_key_state` no longer fails after its commit when the expiry sweep fails: `CarriedKeys::expiry_sweep_failed` and `KeyCarry::Carried.expiry_sweep_failed` carry it, and the CLI warns that the revocations stand and the runners retry the sweep. "no key was revoked" is now said only when nothing was committed.
- A carry with no row to change no longer runs the expiry sweep at restore; the runners sweep at start, and the auth gate refuses expired keys either way.
- Test: `backup::tests::the_restored_copy_is_already_carried_when_it_reaches_the_live_name` (a `PeekKeys` Fs reads the copy at the moment it is renamed over the live name: the revoked key is already revoked at its original time, and no sidecar sits next to it); red before the fix. `tests/backup.rs` asserts `expiry_sweep_failed: None`. The sweep-failure message has no test (no fault hook in the store).
- Docs: backup-and-recovery.md step 5 (now runs between steps 2 and 3), team-mode.md; the item-2 wording in this report is corrected.

### N4 probe lease (8da5885)
- `Admission::Probe(i64)` returns the lease `admit` set; `ProbeLease::held(chain, index, lease)` builds the guard from it without re-reading, so a failed probe always settles with `probe = true` (re-open with escalation) and `Drop` frees exactly its own lease.
- Test: `provider::tests::a_probe_keeps_its_lease_when_an_older_call_records_in_between` (an older call's `record` clears `probe_until` between admit and the guard; the failed probe still re-opens the breaker); did not compile before the fix, and the old behaviour admits another probe.
- Left: leases stay second-granular, so after such a race a later claim in the same second can share the value and an earlier guard's drop could free it (at worst one extra probe).

### Nits (3b7053d)
- Soft 404 row in mcp, native-http, firecrawl and tavily contracts: HTML under 600 characters (`WALL_MAX_CHARS`) with a not-found title and a body under 400 or scripted, or a body under 200 with "404" and a not-found phrase.
- rpc.md `providers.test`: `not_configured` (no key, before any request), `bad_url`, and `auth` for the search error `NotConfigured`, named as separate cases.
- local-api.md: `cancelled` also covers shutdown and a job item past its per-item timeout (which the job records as `timed out`).

### Verification (Linux x86_64, CARGO_TARGET_DIR=/home/user/cargo-target, CARGO_INCREMENTAL=0)
- `cargo clippy --workspace --exclude furrowly-rerank --all-targets -- -D warnings`: clean.
- `scripts/noproxy.sh cargo test --workspace --exclude furrowly-rerank --no-fail-fast`: 100 suites, 2606 passed, 2 failed, 6 ignored; the 2 are the known environmental ones (`fetch_bytes_respects_cap_without_content_length`, `mixed_dns_answer_uses_only_public`).
- Release size (`cargo build --release -p furrowly-cli`, copy, `strip`, `stat -c %s`): 22,430,960 B (+6,016 B over bb6e5a2); over the 18,000,000 B cap as on base (R27, Linux).
- rustfmt was checked per touched file and applied only to the new hunks; pre-existing format drift in tools.rs, keys.rs and ops_cmd.rs is left as it was.

## Fix round 3 (re-review /home/user/sdd/f1-rereview2.md)

Commits on top of c5f17a1: 131e3b7 (N5), bd70d42 (N6), a699b7d (nits), then this report.

### N5 map_site (131e3b7)
- `map_finish` (`map.rs`) drops every entry whose host `prefs.is_blocked` (block rule or exclusion) before the robots check, the origin cap and the `limit`, so index, sitemap and walk entries are all covered, for every caller (MCP tool, `/v1/map`, `/v2/map`, `extract` globs, the crawl job's sitemap seeding). It reads the preferences, not the robots cache, whose 24 h allow verdicts outlive a new exclusion.
- A start URL on a block-ruled host is refused like an excluded one: `EngineError::Refused(BLOCKED_TEXT)` (`"the domain is blocked by a domain rule"`, so the owner reads `refused: the domain is blocked by a domain rule`, HTTP 400). `public_text_for` now maps `BLOCKED_TEXT` as well as `EXCLUDED_TEXT` to the generic policy refusal for a remote caller. Every in-scope host of such a seed is a subdomain of it, so the rule usually covers them all; (corrected in fix round 4) it does not cover a subdomain with its own longer Boost or Lower rule (the longest rule wins), whose entries would pass the filter but are not listed: an over-refusal, owner-visible only, and the owner can map that subdomain directly. A crawl job ignores a failed sitemap map, as before.
- Decision: for every caller, the owner included, as search does (as N1/N2 did).
- Test: the I1 test `a_remote_caller_cannot_read_pages_of_an_excluded_domain_indexed_earlier` gains two stored pages, on `hidden.public.example` (excluded) and `blk.public.example` (block-ruled), and primes the robots cache with allow verdicts for them and the parent (new `#[cfg(test)] RobotsCache::allow_all_for_test`), so it runs inside the robots-cache window. For a key and the owner: `map_site` of `https://public.example/` lists exactly the three public pages (`from_index: 3`), and neither hidden subdomain appears anywhere in the output; a start URL on `blk.public.example` or `blocked.example` is refused, and for the key the refusal equals the excluded seed's; an `extract` glob on either subdomain is one failed entry (the generic policy text for the key) naming no stored page. Red before the fix (the map listed both hidden pages). There is no HTTP-level test of `/v1/map` and `/v2/map`; they call `Engine::map_site` and map errors through `public_message_for`, as the tool does.
- Docs: security.md :67 and R23 (:87), team-mode.md, mcp.md and firecrawl.md (no shape change).

### Audit: what a search-scope team key reaches (team/mod.rs `tool_decision`, furrowly-http `route_need`)
Question per surface: can it return a URL, title, host or text of a blocked or excluded host without the caller supplying that page's own URL? "Hidden" below means a host under a block rule or an exclusion.

| surface | how a key reaches it | answer | why |
|---|---|---|---|
| `web_search` | MCP, `/api/v1/tools/{name}` | no | local candidates and provider results filtered with `is_blocked` (`engine.rs` search pool, `prefs.rs` merge); the answer is built from those results |
| `search_local_index` | same | no | same filtered pool |
| `search_passages` | same | no | `is_blocked` filter (`engine.rs` passage search) |
| `get_passage` | same | no | hidden ref answers as a missing ref (I1) |
| `search_docs` | same | no | `search_package_passages_except` (N2) |
| `map_site` | same | no (fixed here, N5) | `map_finish` drops hidden hosts; hidden seed refused |
| `find_similar` | same | no | results filtered; given a hidden page's own URL it compares against its stored text (by URL) |
| `related_pages` | same | no | lists filtered; a hidden URL answers as unknown (N1) |
| `page_changes` | same | no | url-less list filtered for a key (I1); by URL answers for that page (by URL) |
| `index_inspect` | same | no | url-less host list filtered, no `rule`, for a key (I1); `crawl` block is counts only; by URL answers for that page (by URL) |
| `index_status` | same | no | counts and sizes only (they include hidden pages) |
| `research` | same | no | sources are filtered search results, then live `fetch_page` of those URLs (a page's own redirects are followed; every hop to an excluded host is refused) |
| `monitor_list`, `monitor_log` | same | no | the key's own monitors only, on URLs it gave |
| `dataset_get` | same | no | the key's own dataset: its seed URLs, same-host list links of those pages, and its queries' search results, filtered when the job ran |
| `fetch_page` | same (`index: false`) | by URL only | excluded: refused; block-ruled: live, or the stored copy when the live fetch fails |
| `extract` | same (`index: false`) | by URL only | URLs: as `fetch_page`; globs: through `map_site` (now filtered, hidden seed is a failed entry); `query`: filtered search results |
| `GET /api/v1/tools` | HTTP | no | static tool list |
| `POST /v1/scrape`, `/v2/scrape` | HTTP | by URL only | excluded: refused; block-ruled: live, or the stored copy within `maxAge`; `links` lists that page's own links |
| `POST /v1/map`, `/v2/map` | HTTP | no (fixed here, N5) | `Engine::map_site` |
| Tavily `POST /search` | HTTP | no | `search_with_discovery` and `search_passages_as` filtered; raw content and answer fetch the filtered result URLs live |
| Tavily `POST /extract` | HTTP | by URL only | as scrape |

Result: one further leak path, `extract` globs, which expand through `map_site`, so the N5 fix closes it; it has its own assertions in the I1 test. Nothing else returns hidden-host data that the caller did not name. The table's limits are what security.md :67 and R23 now say: by own URL, `index_inspect`, `page_changes` and `find_similar` (as comparison source) answer for any hidden page, and, because a block rule does not stop fetching, `fetch_page`, `extract`, the scrape routes and Tavily `/extract` also answer for a block-ruled page (live or from the stored copy). Live content of a page the caller named or that search returned (its text, links, redirects) is that page's own content and may name any host.
- New residual signal (documented in R23): a refused map together with a working fetch tells a key that a guessed host is block-ruled rather than excluded, one answer per guessed host.
- Not changed: the sitemap and walk steps still fetch sitemaps and pages of a block-ruled subdomain under a mapped parent (a block rule does not stop fetching); their entries are dropped. Excluded hosts are refused by the fetcher as before.

### N6 journal mode after the carry (bd70d42)
- `carry_staged` keeps the carry's result apart from the `PRAGMA journal_mode = DELETE` result, which runs only after a committed carry and must answer `delete`. A failed carry is still `Failed` ("no key was revoked", true: nothing committed). A committed carry whose copy could not be set back to journal mode DELETE (an error, or another mode) is `NotOneFile`: `stage_verdict` stops the restore before any rename with "the restored copy's team keys were updated, but it could not be set back to one file (…); nothing was changed", and the copy and its sidecars are removed as on every pre-rename error. The sidecar check is in `stage_verdict` too, unchanged.
- Test: `backup::tests::a_journal_mode_failure_after_the_carry_is_not_reported_as_nothing_revoked` (mode error and mode `wal` stop the restore with that text; `delete` gives `Carried`; a failed carry is `Failed` and the pragma is not run). It did not compile before the fix. No fault hook makes SQLite fail the pragma in a real restore, so the end-to-end path is untested.

### Nits (a699b7d)
- `key_outcome`'s `Unreadable` reason names the kept `pre-restore` path ("the index being replaced (now kept at …) could not be read"), not the live name. `tests/backup.rs::restore_without_a_readable_previous_index_says_keys_were_not_checked` asserts it (red before).
- backup-and-recovery.md, Windows note: a `team key revoke` committed between the carry's read and the rename lands in `pre-restore` and is not carried (run it again after the restore).
- backup-and-recovery.md step 5 and a comment in `stage_key_carry`: opening the copy migrates an older backup while the live index is locked (harmless, `open_index` would migrate it anyway; a large old backup holds the lock longer).

### Verification (Linux x86_64, CARGO_TARGET_DIR=/home/user/cargo-target, CARGO_INCREMENTAL=0, HEAD a699b7d)
- `cargo clippy --workspace --exclude furrowly-rerank --all-targets -- -D warnings`: clean.
- `scripts/noproxy.sh cargo test --workspace --exclude furrowly-rerank --no-fail-fast`: 100 suites, 2607 passed, 2 failed, 6 ignored; the 2 are the known environmental ones (`fetch_bytes_respects_cap_without_content_length`, `mixed_dns_answer_uses_only_public`).
- Release size (`cargo build --release -p furrowly-cli`, copy, `strip`, `stat -c %s`): 22,434,160 B (+3,200 B over fix round 2); over the 18,000,000 B cap as on base (R27, Linux).
- rustfmt was checked per touched file: map.rs, robots.rs, engine.rs, backup.rs and tests/backup.rs are clean; in tools.rs only the new hunks were formatted (pre-existing drift left as it was).

## Fix round 4 (re-review 3: N7 Important, N8 Minor, 2 nits)

The implementer finished all commits but was stopped by a usage limit before its final checks and this section; the coordinator ran the checks and wrote this section from the commits.

- N7 (b7e093c): `coverage.local_matches` leaves out documents on a blocked or excluded host, for every caller; the AND-then-OR fallback is decided on the visible count. Test extended (word only on an excluded and a block-ruled page gives 0 for a key and the owner).
- N7 sweep, same kind of side channel on hidden content:
  - 3266077: the all-words fallback, `find_similar` document frequency, the any-word row cap and the vector scan depth no longer depend on hidden pages.
  - fa0e79a: `related_pages` caps after dropping hidden pages; co-citation counts only visible citers.
  - 5e89c70: url-less `page_changes` and `index_inspect` for a key read to the engine's list cap and keep the first `limit` visible entries (the earlier "fewer rows than the limit" signal is gone).
  - feeeeb6: docs/security.md says counts and list lengths leave hidden pages out and names the remaining BM25 residual.
- N8 (099c8fb): docs/contracts/firecrawl.md documents that crawl sitemap seeding and extract globs leave out hidden hosts, a block-ruled seed is crawled from the seed page only, and `sitemap: "only"` then finds nothing; no crawl job notice exists, so it is documented, not signalled.
- Nits (fb81fbf): seed-refusal comment covers the longest-rule case; `carry_staged` notes the copy stays in WAL mode after a failed carry.
- Checks (coordinator, Linux x86_64, proxy env unset, rerank excluded): clippy `-D warnings` clean; workspace tests 96 suites, 2612 passed, 2 failed (the two environmental ones), 6 ignored.
- Release size (`cargo build --release -p furrowly-cli`, copy, `strip`, `stat -c %s`): 22,458,096 B (+23,936 B over fix round 3); over the 18,000,000 B cap as on base (R27, Linux).

## Fix round 5 (re-review /home/user/sdd/f1-rereview4.md)

Commits on top of ca28679: f034890 (N9), 25fde2a (nits 2), 7f2b65c (N10, nit 1), then this report.

### N9 any-word candidates without OFFSET pages (f034890)
- `candidates_any_term` (`local.rs`) no longer pages the OR query with `LIMIT/OFFSET`. It runs the uncapped ranked query once and steps its rows lazily through the new `ranked_each` (a row visitor that can stop; `ranked` now collects through it and lost its `page` argument), so SQLite scores and sorts the matches once per call. It stops as soon as `limit` distinct visible documents are in hand. It keeps only the first (best-ranked) row of each visible document: hidden passages and later passages of a document already taken are dropped as they are read, so memory is bounded by `limit` rows.
- Decision: option (b) of the review (lazy single pass) over pushing the hidden filter into SQL. The block check is `Prefs::is_blocked` on a parsed host (longest-rule semantics, subdomains, ports), which the SQL host column cannot reproduce without duplicating rule matching. The cost is one sort of the matches, which the uncapped search path (`ranked_hits`) already pays. With nothing hidden, the row cap of `8 * limit` is gone too: a document with many matching passages no longer hides the next documents.
- Other round-4 loops checked: this was the only OFFSET loop. The vector depth (`+ hidden.len()`, engine.rs and similar.rs) is one scan per call. `ranked_hits` (search, passages, search_docs) was already a single uncapped query. `related_visible` stops stepping at `limit`.
- Tests: new `any_term_takes_distinct_documents_past_many_passages_of_one` (30 passages of one visible document and a hidden one ranked first; `limit 2` returns the two best visible documents, distinct). It also passed on the OFFSET version, as the review predicted, since the change is in cost, not results; the cost itself has no test. `hidden_documents_decide_neither_the_fallback_nor_the_cap` and the semantic suite stay green.

### N10 key list limits (7f2b65c)
- Docs, the simpler safe choice: security.md now says the key's url-less `page_changes` and `index_inspect` host lists apply their limit after dropping hidden hosts within the first 1,000 entries (the engine's list cap), so such a list can come back shorter than its limit when more hidden entries rank ahead. No code change.

### Nits
- Nit 1 (7f2b65c): security.md lists four totals that count hidden pages; the fourth is the embedding-backlog notice on hybrid search results. The "row cap" wording now reads "the any-word query's document limit (`find_similar`'s term method)", matching N9.
- Nit 2 (25fde2a): `count_matches` takes `Option<&dyn Fn(&str) -> bool>`; `None` runs the single `count(DISTINCT doc_id)` with no join to `documents` and no host grouping. `Engine::coverage` and `find_similar`'s `ranked_terms` pass `None` when `prefs.hides_anything()` is false. A key's url-less `page_changes` reads the list up to the engine's cap only when something is hidden; otherwise it reads `limit`, as the owner does. Tests: the two `count_matches` tests now cover `None` and `Some(|_| false)` (same counts).

### Verification (Linux x86_64, CARGO_TARGET_DIR=/home/user/cargo-target, CARGO_INCREMENTAL=0)
- `cargo clippy --workspace --exclude furrowly-rerank --all-targets -- -D warnings`: clean.
- `scripts/noproxy.sh cargo test --workspace --exclude furrowly-rerank --no-fail-fast`: 100 suites, 2613 passed, 2 failed, 6 ignored; the 2 are the known environmental ones (`fetch_bytes_respects_cap_without_content_length`, `mixed_dns_answer_uses_only_public`).
- Release size (`cargo build --release -p furrowly-cli`, copy, `strip`, `stat -c %s`): 22,456,560 B (-1,536 B against fix round 4); over the 18,000,000 B cap as on base (R27, Linux).
- rustfmt (edition 2024) was checked per touched file; every diff it reported was in this round's hunks and was applied; no other drift touched.
