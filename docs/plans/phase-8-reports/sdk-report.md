# H5 SDK matrix report
Branch phase-8-sdk. Commits: e98c013 (fix + regression test), 498213b (harness, docs).
Pins: @mendable/firecrawl-js 4.60.0, @tavily/core 1.1.0, firecrawl-py 4.62.0, tavily-python 0.8.5 (temp dir, nothing committed).
Result (Linux, 2026-12-14, debug build, loopback fixture + stub SearXNG): 31 calls, 24 PASS, 7 UNSUPPORTED (Firecrawl search v1/v2; Tavily crawl/map; documented in contracts/K23), 0 FAIL after fix.
FAIL found: firecrawl-py v1 check_crawl_status ValidationError on missing expiresAt while job running. Fixed (jobs.rs, ~6 lines): expiresAt = stored or created_at+24h. Test: firecrawl_jobs::unfinished_job_status_carries_expires_at (red then green).
Tests: furrowly-http firecrawl_jobs 18/18 (incl. new), firecrawl_v1 11/11, firecrawl 17/17 (the h5_contract/lib run result was not re-read; lib not confirmed); clippy -p furrowly-http --all-targets -D warnings clean.
Search legs: Tavily JS and Python return the 3 stub fixture URLs. Firecrawl search is not routed (UNSUPPORTED).
Open/limits: py v1 client has no cancel; v1 batch/extract not claimed; macOS/Windows, auth/TLS/error paths, other formats NOT RUN. Pre-existing rustfmt diff in jobs.rs near line 611 (not mine) left alone. h5_contract and furrowly-http lib suites ran in a background job whose output I did not fully confirm.

## Review follow-up
Fixed: cancel cells now assert cancel returns true/cancelled and a later status call reports `cancelled` (js v2, js v1, py v2; py v1 SDK has no cancel). UNSUPPORTED now requires the "Not supported by Furrowly" text (py reads response body). Map cells assert fixture URLs. v1 crawl status covered in regression test; extract status also gets expiresAt default (asserted in extract_job_status_shape). Rerun: 31 calls, 24 PASS, 7 UNSUPPORTED, 0 FAIL. Tests: firecrawl_jobs 18, firecrawl_v1 11, firecrawl 17, h5_contract 4, lib 61, all pass; clippy clean.
Skipped: commit-hash note (left as "tip of branch"; coordinator to pin after merge); cancel vs fast-crawl race noted in docs.
