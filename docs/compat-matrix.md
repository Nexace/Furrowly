# Official SDK compatibility matrix

Measured with `scripts/sdk-matrix/run.sh` (commands, fixture and pins: [scripts/sdk-matrix/README.md](../scripts/sdk-matrix/README.md)).
This is a partial matrix over one fixture site. It does **not** claim full Firecrawl or Tavily compatibility; see the contracts in [contracts/firecrawl.md](contracts/firecrawl.md) and [contracts/tavily.md](contracts/tavily.md) for what is claimed.

- Date: 2026-12-14. OS: Linux 6.18 x86_64 (the other OSes were not run).
- Furrowly commit: the tip of branch `phase-8-sdk` at the time of the run (fix `e98c013`, extended in the follow-up commit; see `git log` for the exact hash; debug build, run with `FURROWLY_TEST_ALLOW_PRIVATE` so loopback fixtures are fetchable).
- Node v22.23.5, Python 3.13.18.
- Versions: `@mendable/firecrawl-js` 4.60.0, `@tavily/core` 1.1.0, `firecrawl-py` 4.62.0, `tavily-python` 0.8.5.
- Fixture: four-page site (one page carries JSON-LD), `robots.txt`, `sitemap.xml`, and a SearXNG `/search` stub returning three fixture pages. Search results below are those real stub hits, not an empty smoke.

## Result: 24 PASS, 7 UNSUPPORTED, 0 FAIL, 0 NOT RUN (31 calls: JS 16, Python 15)

`UNSUPPORTED` means Furrowly answers 404 "Not supported by Furrowly: <path>" and the route is documented as deferred (contracts; `docs/known-issues.md` K23). "v2" is the SDK's default client, "v1" its legacy `.v1` client.

| Route | firecrawl-js v2 | firecrawl-py v2 | firecrawl-js v1 | firecrawl-py v1 | tavily-js | tavily-python |
| --- | --- | --- | --- | --- | --- | --- |
| scrape (markdown, fixture text present) | PASS | PASS | PASS | PASS | n/a | n/a |
| search | UNSUPPORTED (`/v2/search`) | UNSUPPORTED | UNSUPPORTED (`/v1/search`) | not driven | PASS (3 stub results) | PASS (3 stub results) |
| map (all links are fixture URLs) | PASS (4 links) | PASS | PASS | PASS | UNSUPPORTED (`/map`) | UNSUPPORTED |
| crawl start + status (limit 3, 3 pages) | PASS | PASS | PASS | PASS | n/a | n/a |
| crawl via SDK waiter | PASS | PASS | not driven | not driven | n/a | n/a |
| crawl cancel (SDK returns true/cancelled and a later status call reports `cancelled`) | PASS | PASS | PASS | no such SDK method | n/a | n/a |
| batch scrape (2 URLs) | PASS | PASS | not claimed (no v1 batch route) | not driven | n/a | n/a |
| extract (schema filled from JSON-LD: `name` = "Acme Widget") | PASS | PASS | not claimed (no v1 extract route) | not driven | PASS (extract = URL content, 685 chars) | PASS |
| tavily crawl | n/a | n/a | n/a | n/a | UNSUPPORTED (`/crawl`) | UNSUPPORTED |

Tavily extract is the Tavily `/extract` route (raw content of a fixture page), not the Firecrawl schema extract. Firecrawl search is not a claimed route in the contract, so there is no Furrowly search through a Firecrawl SDK; Tavily search is the supported search path and returned the stub provider's pages.

## Failure found and fixed

Before the fix (`e98c013`), `firecrawl-py` 4.62.0 `.v1.check_crawl_status` raised a pydantic `ValidationError` (`expiresAt: Input should be a valid datetime`) while a crawl was still running, because Furrowly omitted `expiresAt` until the job finished. Real Firecrawl always sends it. Crawl, batch and extract status now report `createdAt + 24 h` until the stored expiry exists; regression test `unfinished_job_status_carries_expires_at` in `crates/furrowly-http/tests/firecrawl_jobs.rs`. The other 30 calls passed before and after.

## Not covered

- Cancel is raced against a fast fixture crawl: the cancel cells assert the status afterwards is `cancelled`, so a crawl that finished first would show as FAIL (it did not in the runs made).

- Remote or authenticated deployments, TLS, team keys; bad-token and error-path behaviour through the SDKs.
- Formats beyond markdown, `actions`, browser rendering, webhooks, pagination past one page, `crawl` options other than `limit`.
- Other SDK versions, other languages, other OSes, and a comparison against the real hosted services.
- The release build (the debug-only private-address switch is what makes the loopback fixture reachable).
