# Contract: Firecrawl v1/v2 compatibility — furrowly-firecrawl v1 (frozen 2026-12-11, Phase 8 H5)

Routes (`crates/furrowly-http/src/firecrawl/{v1,v2,jobs}.rs`, DTOs in `dto.rs`).
Auth: bearer token guard (401 `{"success":false,"error":"missing or invalid API token"}`).
Request body ceiling: 1 MiB (413). In-flight cap 16 (503 "too many requests in flight").
`/v1/scrape` and `/v2/scrape` answer 408 `{"success":false,"error":"Scrape timed out
(budget_exhausted)"}` when the page is not done within `timeout` (behaviour change D2, below).

| route | purpose |
|---|---|
| POST /v1/scrape, POST /v2/scrape | scrape one URL |
| POST /v1/map, POST /v2/map | list site URLs |
| POST /v1/crawl, POST /v2/crawl | start crawl job |
| GET /v1/crawl/{id}, GET /v2/crawl/{id} | job status (paginated `data`, `next` link) |
| DELETE /v1/crawl/{id}, DELETE /v2/crawl/{id} | cancel job → `{"status":"cancelled"}` |
| GET /v1/crawl/{id}/errors, GET /v2/crawl/{id}/errors | per-URL errors |
| POST /v2/batch/scrape | start batch scrape |
| GET /v2/batch/scrape/{id}, DELETE same, GET …/errors | batch status/cancel/errors |
| POST /v2/extract | start extract job |
| GET /v2/extract/{id} | extract status (`data`, `sources`) |

There is no /v1/batch/scrape or /v1/extract; unknown paths → 404
`{"success":false,"error":"Not supported by Furrowly: <path>"}`.

## Request rules

- Scrape options are camelCase (`formats`, `onlyMainContent`, `waitFor`, `timeout`,
  `maxAge`, `storeInCache`, `removeBase64Images`, `actions`, `profile`,
  `skipTlsVerification`, `includeTags`, `excludeTags`). Defaults match Firecrawl's
  (`formats:["markdown"]`, `timeout:60000`, `maxAge:172800000`).
- Behaviour change in v1 (D2, ruling R25; not additive): `timeout` is now end-to-end,
  matching upstream Firecrawl, which treats it as the whole-request timeout and answers 408.
  Because `timeout` defaults to 60000, this applies to every client, including those that
  never send it: a scrape that used to return 200 after more than `timeout` (render retries,
  slow fetches, `json` extraction) now gets 408, or 200 without `json`.
  `timeout` (ms, clamped to 1000..120000) is the end-to-end deadline of one scrape
  on `/v1/scrape` and `/v2/scrape`: page fetch or render and
  `json` extraction together. If the page itself is not done in time the scrape fails
  with 408 `{"success":false,"error":"Scrape timed out (budget_exhausted)"}`; if only the
  `json` extraction runs late, the page is returned without `json` and `data.warning`
  ends with `json extraction skipped; deadline reached: partial results (budget_exhausted)`.
  In-flight work is cancelled at the deadline. `/v2/map` keeps its own `timeout` (504).
  Crawl, batch-scrape and extract jobs are unchanged: there `timeout` still bounds browser
  renders only (jobs have their own limits and cancel).
- Unknown fields are accepted and named in `data.warning` ("ignored fields: …").
- Unsupported option values are a 400 error naming them, e.g.
  `{"success":false,"error":"Unsupported by Furrowly: summary"}` for an unknown format,
  `executeJavascript` action, or `skipTlsVerification:true`; `ignoreRobotsTxt:true` on crawl
  is likewise rejected (robots are never bypassed). `skipTlsVerification:false` is only ignored.
- `/v1/map` and `/v2/map`, F1 (N5; no shape change): `links` leaves out every URL on a host
  that is blocked by a rule or excluded, for every caller. A `url` on such a host is 400
  (`refused: the domain is blocked by a domain rule` or `refused: excluded domain` for the owner, the generic
  policy refusal for a team key).
- Crawl jobs and `/v2/extract`, F1 (N5, written down in round 4; no shape change): both read
  the site through the same map, so the same hosts are left out for every caller.
  - Crawl (`/v1/crawl`, `/v2/crawl`): sitemap seeding leaves out URLs on a blocked or excluded
    host. Links found while crawling are still followed within the crawl's own scope (a block
    rule only hides a host from search and listings and does not stop fetching; an excluded
    host is refused on every request). A crawl whose seed is on a block-ruled host reads no
    sitemap at all and is crawled from the seed page only, so with `sitemap: "only"` (v1
    `sitemapOnly: true`) it queues nothing and completes with no pages, no error entry and no
    notice: a crawl ignores a sitemap it could not read. A seed on an excluded host is refused
    by the fetcher.
  - `/v2/extract` URL globs (`https://host/path/*`) expand through the map: entries on a blocked
    or excluded host are left out, and a glob whose own host is blocked or excluded fails the
    whole request with 400 (the owner reads the refusal, a team key the generic policy text).

## Unusable pages (H1, ruling R28; v1 behaviour change, not additive)

Since Phase 8 a scrape judges the page it got. A page that arrived but cannot be used is a
failure, not a 200 with its text, and it is never stored (nor does it replace a stored copy).
Phase 7 returned such pages as 200 with whatever text they had. This applies to every client,
including those that never changed a request.

| verdict | when (HTML only, after any browser render) | `scrape_status` | message (fixed text) |
|---|---|---|---|
| empty | no extractable text | `extraction_failed` | `the page has no extractable text` |
| soft 404 | an HTML page under 600 characters with a not-found title (or "404") and a body under 400 characters or with scripts, or a body under 200 characters that holds "404" and a not-found phrase | `extraction_failed` | `the page looks like a not-found page` |
| login wall | under 400 characters with a password field and a sign-in prompt | `access_denied` | `the page is a login wall` |
| bot check | under 600 characters with a challenge phrase or widget, plus a challenge title or under 200 characters | `access_denied` | `the page is a bot check or access interstitial` |
| JavaScript shell | still a script shell after the browser step, or when the browser is not allowed (`render: never`): under 80 characters with scripts, or a "needs JavaScript" prompt, under 200 characters | `extraction_failed` | `the page needs JavaScript to show its content` |

All of them are `retryable:false`. Empty also applies to PDF, Office and text files; the
others are judged on HTML only.

What each Firecrawl route returns for one:

- `/v1/scrape` and `/v2/scrape`: **502** `{"success":false,"error":"<message>"}`, e.g.
  `{"success":false,"error":"the page is a login wall"}` (golden:
  `tests/firecrawl.rs::a_login_wall_is_a_502_with_the_documented_body`). A stored copy still
  within `maxAge` is returned as before, with no new fetch.
- Crawl and batch scrape: the item fails; the page is missing from `data` and listed by the
  job's `/errors` route with the message.
- `/v2/extract`: the page is a failed page with the message as its error and gives no data.

Not judged (returned as before): requests with a `screenshot` format, `actions` or a `profile`
(they ask for the browser's output, not the page text; such pages are never stored either).
A short page in heavy markup with scripts (`Sparse`) is only rendered when allowed, never failed.

Known false positives: honest short pages can be judged unusable, for example a short page
that holds a sign-in form, a short page titled "not found" or "404", a page of under 80
characters built by scripts that the browser could not fill in, or a short page quoting a
bot-check phrase. Such a page that returned 200 in Phase 7 now gets 502. A client that needs
the raw page can ask for a `screenshot` format or `actions` (not judged); there is no opt-out
flag in v1.

## Response shapes (frozen)

- Scrape: `{"success":true,"data":{markdown?,html?,rawHtml?,links?,screenshot?,json?,
  actions?,warning?,metadata:{title?,description?,language?,sourceURL?,url?,statusCode?,
  contentType?,error?,scrape_status?,retryable?,stale?}}}` — absent optionals are omitted.
  `scrape_status`/`retryable`/`stale` are Furrowly extensions (H1) and additive.
- Map: `{"success":true,"links":[{url,title?,description?}]}`.
- Job start: `{"success":true,"id",url?,invalidURLs?}`.
- Job status: `{"success":true,"status","total","completed","creditsUsed",expiresAt?,
  createdAt?,completedAt?,duration?,next,data?}`. Pagination: `data` is one page;
  `next` is `"<status-url>?skip=<n>"` or `null`; follow it with GET. Unknown id → 404
  `{"success":false,"error":…}`. Cancel of a finished job returns its status, not an error.
  Additive Furrowly extension (H4): crawl and batch status (v1 and v2) may carry
  `furrowly:{state,recoveries,maxRecoveries,error}` (`state` is the Furrowly job state, e.g.
  `interrupted`; `error` a short generic reason or `null`). It is present only when the job
  has been recovered at least once, has an error (including a finished dataset's stop
  reason) or is `interrupted`; a plain job's body is unchanged. Clients may ignore it.
- Extract status: `{"success":true,"status",data?,expiresAt?,sources?}`, plus the additive
  extension `furrowly:{valid,errors,notices,untrusted}` when a schema result is checked.

Goldens: `crates/furrowly-http/tests/h5_contract.rs`, `firecrawl.rs`, `firecrawl_v1.rs`,
`firecrawl_jobs.rs`, DTO unit tests in `dto.rs`. Partial SDK compatibility is **not**
claimed as complete; the official-SDK matrix is partial (see [../compat-matrix.md](../compat-matrix.md)).
