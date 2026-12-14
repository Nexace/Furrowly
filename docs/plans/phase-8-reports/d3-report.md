# D3 report: H2-A deferred minors (vector state)

Branch `phase-8-d3` (cut from `phase-8` at c9ca8b0). Crate touched: furrowly-core only. No new dependencies, no contract changes.

## 1. `embed_skip` shrinks (commit cfa0d09)
- `Engine::embed_skip` is now `HashMap<doc_id, content_hash>`: the hash whose embedding failed.
- The backlog tick skips a document only while its listed hash equals the failed hash; a changed document is embedded again. A successful store removes the entry. `clear_vectors` empties the set (a rebuild retries failed documents).
- New `Engine::failed_count` (used by `status().vectors.failed` and by the hybrid-search pending notice) first drops entries whose document is gone, changed, or now has ready vectors (also when another process did it), through the new `Store::failures_resolved(model, &[(id, hash)])` (one indexed lookup plus `vector_state` per entry). An entry that failed again with other text meanwhile is kept. If that check errors, the set is counted as is (old behaviour).
- `vector_doc_state` reports `Failed` only when the stored failed hash equals the page's current hash; otherwise it is `Pending`.
- Docs: engine doc comment for `embed_backlog_tick`, `docs/configuration.md` description of `failed`.
- Tests (written red first, both failed before the change): `tests/semantic.rs` `a_failed_document_that_changes_is_pending_again_then_embedded` (failed 1 and no notice; after an update: Pending, failed 0, the "1 document is not embedded yet" notice is back; next tick embeds it, Ready, backlog 0, failed 0) and `a_deleted_failed_document_is_not_counted`.

## 2. Eligible-id cap (commit after cfa0d09, see git log)
- `MAX_ELIGIBLE_IDS = 1 << 20` (8 MiB of ids), carried in `ScanConfig::max_eligible` so tests can set a small cap.
- `Eligible::resolve` reads at most `cap + 1` filter-passing ids. Up to the cap, the existing path is unchanged (`Eligible::Ids`). Above it (`Eligible::Paged`), each scan range (single thread or each reader thread) walks the eligible ids in keyset pages of at most `cap` (`id BETWEEN from AND hi ORDER BY id LIMIT cap`), runs the existing `scan_range` per page and merges the pages' top-k heaps. The result equals one scan with every id. Peak memory is cap + 1 ids for the probe, then cap per thread.
- Cost above the cap: one extra filter query per page per range (about 1 per million eligible documents); below the cap nothing changes, except `LIMIT cap+1` and an `id BETWEEN` bound on the one filter query.
- Test (red first: it did not compile without the field): `semantic::codec::tests::a_capped_eligible_set_gives_the_same_result`: 60 documents, 20 eligible, file-backed store; caps 1, 2, 6, 19, 20, 21, 100 at 1 and 3 threads, with and without a skipped document, all equal the uncapped result; a filter nothing passes with cap 1 returns nothing.

## Commands and results
- `scripts/noproxy.sh cargo test -p furrowly-core --test semantic`: 55 passed, 0 failed (after part 1).
- `scripts/noproxy.sh cargo test -p furrowly-core --lib semantic::codec`: 20 passed.
- `scripts/noproxy.sh cargo test -p furrowly-core --no-fail-fast`: 1835 passed, 2 failed: exactly the two known environment failures (`fetch_bytes_respects_cap_without_content_length`, `mixed_dns_answer_uses_only_public`).
- `cargo clippy -p furrowly-core --all-targets -- -D warnings`: clean.

## Size
`cargo build --release -p furrowly-cli`, stripped copy: 22,350,064 B. That is +65,280 B over the R27 base 22,284,784 at bb85e94; with phase-8 at about +40 KB, this branch adds about +25 KB (estimate; phase-8 head not re-measured, one measurement only as asked). Above the 18,000,000 B figure in common.md, which R27 replaced with the measured Linux base.

## Decisions
- Cleared the failed set on `clear_vectors`: the brief asks for an end on generation change; model and generation are fixed for an engine's life, and clear is the rebuild path.
- Pruning runs lazily when `failed` is read (status, hybrid search with pending work), not on every write, so writes stay unchanged; cost is O(failed entries), normally a handful.

## Open risks
- `status.backlog` still uses the 30 s cached count (existing behaviour), so right after a delete the backlog can lag while `failed` is already correct.
- The paged path was tested at small caps only; no bench at the real cap (needs over a million eligible documents).
