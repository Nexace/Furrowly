# H5 re-review 1 (diff 1b21f3b..HEAD)
Verdict: Spec PASS-with-deferral, Quality APPROVE (no Critical/Important blockers from fixes; one Important docs inconsistency, see N1).

## Original findings
1. Important, skipped passage lost by cursor: ADDRESSED. tools.rs search_passages: `continue` replaced by `break` when passages non-empty, so next_cursor = last_taken+1 points at the unreturned passage; oversize first passage is cut (allowed = min(bytes_left, tokens_left*4)). Tests cursor_pages_through_every_passage_without_loss (asserts 2 distinct refs, no repeats, null cursor and truncated=false on last page) and oversized_first_passage_is_cut_not_skipped (next_cursor == "1") back it. Gap: neither exercises the token-budget break path (est_tokens > tokens_left with a non-empty page); only max_passages and byte cuts are covered.
2. Important, deadline: DEFERRED (not a blocker). mcp.md now says plainly "no end-to-end request deadline in contract v1; only per-tool budgets"; checklist row is PARTIAL and lists it as NOT done. Honest and sufficient for merge. Ledger deferred list not updated in this diff (Minor).
3. Important, checklist PASS: ADDRESSED. Row is PARTIAL with covered / not-done lists and the unmeasured counts flagged. See N1 for leftover stale claims.
4. Important, cursor untested: ADDRESSED. Paging test, bad-cursor InvalidArgs test ("not-a-number"), out-of-range cursor "99" gives empty and null cursor. also_from now asserts exactly one kept copy (XOR), and one also_from entry naming the dropped URL. Dedup-drops-lower-ranked is asserted only as XOR (does not pin which copy is dropped); acceptable.
Minors: truncated semantics fixed (budget cut or next_cursor only; dedup is a notice only; notice text updated); touch only on offset==0; get_passage at-least-one-char progress fixed (correct: slices first char of window); dead `seven` removed; Failed asserted exactly; units and cursor semantics documented. Skipped minors (404 class, content_hash param, also_from refs, size ceiling doc, frozen date) are acceptable deferrals.

## New findings
N1 Important (docs, small): docs/launch-checklist.md H5 row still says "cargo clippy --workspace --all-targets -D warnings clean" although the fix report says clippy fails (pre-existing semantic/codec.rs:302). It also still says "h5_budgeted 6/6" (now 10). Fix: drop or qualify the clippy claim and update the count, or mark both unmeasured.
N2 Minor: tests/h5_budgeted.rs get_passage_always_progresses_with_multibyte_text returns early (passes vacuously) if the CJK query yields no ref; the fixed branch is then unverified. Fix: assert the ref exists, or use a query that tokenizes (or seed a non-CJK multibyte string like "é" repeated).
N3 Minor: the byte_budget=1 test needs the first char wider than 1 byte; CJK qualifies, but only if N2 does not early-return.
No new Critical. Code has no new deps, no schema changes. Cargo not run (read-only).

Counts: original Important 4 -> 3 ADDRESSED, 1 DEFERRED (deadline, documented). New: Critical 0, Important 1 (N1, docs only), Minor 2.
