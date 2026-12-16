# H5 SDK re-review 1
Spec PASS, Quality APPROVE.
- Important (cancel cells assert PASS on no-exception only): ADDRESSED. matrix.mjs v2 + v1 and matrix.py v2 assert cancel==true then a later status == "cancelled". py v1 has no cancel; docs say "no such SDK method".
- Minor UNSUPPORTED regex: ADDRESSED (JS requires "Not supported by Furrowly"; py appends response body). README line not re-checked (not in diff).
- Minor map assertions: ADDRESSED in all 4 map cells (fixture URL prefix).
- Minor v1 test: ADDRESSED (crawl checked at /v1/crawl/{id}, route exists v1.rs:24; batch skipped, no v1 route).
- Minor extract expiresAt: ADDRESSED (jobs.rs:625 default; asserted in extract_job_status_shape).
- Minor commit hash: acknowledged, now "tip of branch" (coordinator pins after merge).
New: none Critical/Important. Minor: cancel vs fast-crawl race could yield FAIL (documented in "Not covered"). Test loop `continue` is slightly clumsy.
compat-matrix: 24 PASS / 7 UNSUPPORTED / 31 calls, row counts consistent with the harness. Launch-checklist row stays PARTIAL, with an honest NOT RUN list. Tests/run results are as claimed in the report, not verified (no cargo).
