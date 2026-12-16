# H5 fix1
Fixed: search_passages no longer skips unfit passages (break; first oversize passage cut; cursor points at next unreturned); truncated only on budget cut/next_cursor; touch only on first page; get_passage guarantees >=1 char progress; tests added (cursor paging, bad cursor, oversize cut, multibyte progress, exact also_from, Failed exact), dead test code removed; mcp.md documents cursor semantics, units, no end-to-end deadline; checklist H5 contracts row -> PARTIAL listing not-done items, unmeasured counts flagged.
Skipped minors: 404-class error for missing doc (frozen contract), content_hash expectation param, also_from refs, MCP response-size ceiling doc, "frozen" date.
Deadline: NOT implemented (documented).
Tests: h5_budgeted 10/10, furrowly-http h5_contract 4/4, core lib tools 33/33.
Clippy: fails on pre-existing semantic/codec.rs:302 drop_non_drop (not in this diff); not fixed.
