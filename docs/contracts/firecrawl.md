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
