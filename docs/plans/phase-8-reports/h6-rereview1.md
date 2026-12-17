# H6/H7 re-review 1 (git diff 0afb3f3..HEAD)

Verdict: Spec PASS, Quality APPROVE (with Minors). 0 Critical, 0 Important new, 5 Minor.
Run: bash -n on all scripts/macos/*.sh OK; uninstall.sh --self-test OK; make-release-archive.sh --self-check OK (Linux). No cargo run.

## Original Important findings
1. Checklist H6 RSS/size PASS overreach: ADDRESSED. launch-checklist.md:21-22 split into size and RSS rows, both PARTIAL; 1 run, macOS only, not a gate; stretch "NOT MET on the maximum"; worker/model/browser/combined NOT RUN.
2. H7 clean install/upgrade PASS: ADDRESSED. Row now NOT RUN; scripts row PARTIAL (Linux self-tests only, macOS re-run/codesign NOT RUN).
3. Median: ADDRESSED. CSV recomputed: idle n=114, median 19,160 KiB (18.71 MiB), first 14,448, max 21,648 (22.17 MB), 20 of 114 above 20 MiB, 265 rows, errors 0, search-leg max 21,520, 1118,944 = 18,000,000-16,881,056. All doc numbers match.
4. Stripped size not in CSV: ADDRESSED (docs label it "single manual stat, not in the CSV"; harness now records stripped size/sha256/dirty_tree for future runs). Commit pin still "589ae64 + uncommitted tree", honestly labelled.
5. Smoke vs gate labelling: ADDRESSED. phase-8.md states smoke only, 1 run, worker/model/browser/combined, Windows/Linux NOT RUN, soak NOT RUN, mcp+serve only.
6. uninstall --yes deleting data: ADDRESSED. Needs `--yes --delete-data`; self-test asserts data kept with --yes, --delete-data alone refused, data removed with both, backup/0600/key-order, malformed config aborts with nothing deleted. Prints size and `furrowly backup` hint.
7. Archive licences/worker: ADDRESSED. Licences (fail if missing), optional furrowly-rerank, in SHA256SUMS; self-check asserts them.
8. strip without re-sign: ADDRESSED in code (strip then `codesign --force --sign -` if present; stripped `--version` run; self-check runs it). Only exercised on Linux (no codesign); docs honestly say macOS/codesign NOT RUN.
9. mcp_config permissions/atomicity: ADDRESSED. create_private (create_new, mode from original, 0600 default, set_permissions), fsync, temp+rename, symlink canonicalised, backup-name collision loop. Test json_keeps_permissions_and_leaves_no_temp asserts 0600 on all files and no temp left.
10. Key order / preview: ADDRESSED. In-place text insertion (no preserve_order, Cargo untouched); real line diff. test json_preserves_order_and_formatting asserts prefix/suffix text identical, order, parse equality, empty/missing key cases. I traced line_diff on that fixture: only "+" lines, so `!preview.contains("- ")` holds.

## New / residual (Minor)
- scripts/__pycache__/h6_measure.cpython-313.pyc is committed in this diff (46 KB binary, not in .gitignore). git rm it and ignore __pycache__.
- mcp_config.rs:305-307: dry-run with an existing differing furrowly entry prints "(no changes)" instead of a conflict warning (apply still refuses). Cosmetic.
- uninstall.sh: `pgrep -f "furrowly serve"` can match unrelated command lines (false refusal; fail-safe). uninstall rewrites client JSON with json.dumps (reformats file, unlike mcp_config); backed up and key order kept, but mention in docs.
- Codex unmanaged check does not catch inline-table form `mcp_servers = { furrowly = ... }`.
- phase-8.md says CSV was "tree dirty at the time", but the CSV header has no dirty flag (the field is only added for future runs); claim rests on the implementer's report. Wording fine, evidence soft.
- Carried over, unchanged and documented: %cpu lifetime average, lsof fd inflation, idle leg after bursts, soak lacks mixed workload, macOS-only claims by implementer not repo-checkable.

## Docs vs measurement
Nothing in phase-8.md or the touched checklist rows claims PASS without measurement; remaining PASS rows (H3 audit) are outside this diff. Pre-existing numbers (16,864,320 B at merge) match ledger line 79.
