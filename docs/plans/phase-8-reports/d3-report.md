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

## Fix round 1
Review: /home/user/sdd/d3-review.md (Important 2, Minor 4).

### Important 1: filtered search walked the documents table
- Cause: the first eligible-id probe carried `id BETWEEN i64::MIN AND i64::MAX`, which steered SQLite to a rowid walk instead of the filter's index.
- Fix (`semantic/codec.rs`): the SQL now comes from `eligible_sql(only, bound, limit)`. The first probe (run on every filtered search) has **no id bound**. A page has a page only when the filter matches more ids than the cap. It keeps `id BETWEEN from AND to`, so each scan thread walks its range once by rowid. That is the same order of cost as the vector scan of that range, which streams `doc_vectors` over the range anyway. With `+id`, every page would re-read every match through the index, which costs O(matches^2 / cap) for broad filters.
- Test (red, then green): `semantic::codec::tests::the_eligible_id_query_keeps_the_filter_index` runs `EXPLAIN QUERY PLAN` on the first probe with a published_at filter and asserts that `documents_published` is used and the rowid range is not. Red on the old SQL: `SEARCH documents USING INTEGER PRIMARY KEY (rowid>? AND rowid<?)`.
- EXPLAIN QUERY PLAN after the fix (bundled SQLite, real schema, no ANALYZE, which matches production):
  - first probe: `SEARCH documents USING COVERING INDEX documents_published (published_at>? AND published_at<?); USE TEMP B-TREE FOR ORDER BY`
  - page (only above the cap): `SEARCH documents USING INTEGER PRIMARY KEY (rowid>? AND rowid<?)`, as intended.

### Important 2: unrelated rustfmt churn
I rebuilt the branch from c9ca8b0. Each original commit was re-made with only the task files (engine.rs, semantic/codec.rs, tests/semantic.rs, docs/configuration.md, this report). `git diff --stat c9ca8b0 HEAD` now lists only those files. I formatted with `rustfmt --edition 2024 --check` on the touched files only. The old history is kept on the local branch `phase-8-d3-pre-fix1`.

### Minors
- Cap test showed nothing about the cap: it now asserts that `Eligible::resolve` gives `Paged(cap)` for caps 1, 2, 6 and 19, and `Ids` (equal to the 20 eligible ids) for 20, 21 and 100.
- Memory bound: I fixed the doc comment on `MAX_ELIGIBLE_IDS`. The bound is per scan thread on the paged path (up to 4 x 8 MiB, plus the cap+1 first probe). I kept the cap as it is rather than dividing it by the thread count.
- `failed_count` on every hybrid search: it now runs only when `pending > 0`.
- Size estimate: now measured; see below.

### Commands
- `cargo clippy -q -p furrowly-core --all-targets -- -D warnings`: clean.
- `scripts/noproxy.sh cargo test -q -p furrowly-core --no-fail-fast`: 1836 passed, 2 failed. The 2 failures are the known environment ones: `fetch_bytes_respects_cap_without_content_length` and `mixed_dns_answer_uses_only_public`. The lib suite is 1094 passed, 1 ignored.

### Size (Linux x86_64, `cargo build --release -p furrowly-cli`, stripped copy, `stat -c %s`)
- phase-8 base c9ca8b0: 22,324,592 B
- this branch at a6b378d: 22,350,320 B
- delta: **+25,728 B** (measured). This replaces the earlier estimate. The macOS 18,000,000 B gate stays per R27.
