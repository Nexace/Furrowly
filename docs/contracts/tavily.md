# Contract: Tavily compatibility — furrowly-tavily v1 (frozen 2026-12-11, Phase 8 H5)

Routes (`crates/furrowly-http/src/tavily/{routes,dto}.rs`): `POST /search`, `POST /extract`.
Auth: bearer token, or legacy `api_key` field in the JSON body (Tavily routes only).
Request body ceiling: 1 MiB (413). Errors: `{"detail":{"error":"<msg>"}}`
(401 missing/invalid token, 400 invalid filters/body).

## /search request (camelCase Tavily names as sent by SDKs)

Honored: `query` (required), `max_results` (default 10), `chunks_per_source` (default 3),
`include_domains`, `exclude_domains`, `time_range`/`start_date`/`end_date`, `country`,
`language`, `topic` (`news` → news category; `general` default), `include_answer`
(true/`"basic"`/`"advanced"`), `include_raw_content`, `include_favicon`,
`include_published_date`, `exact_match`, `include_usage`, `api_key`, `timeout` (D2,
additive: seconds; a number is clamped to 1-60, never refused; a non-number is ignored and
named in `X-Furrowly-Ignored`, as before D2 when /search ignored the field).
Accepted but ignored (named in `X-Furrowly-Ignored`): unknown fields, non-basic
`search_depth`, non-general/news `topic`, and non-default values of `auto_parameters`,
`safe_search`, `max_age_hours`, `include_domains_mode`, `filter_by_published_date`,
`filter_by_language`, `include_images`, `include_image_descriptions`, unrecognized
`include_answer` values. Bad `language`/`country`/dates → 400 naming the field.

## /extract request

Honored: `urls` (string or array), `query`, `chunks_per_source` (3), `extract_depth`,
`format`, `timeout` (seconds 1-60, else 422, as before D2), `include_favicon`,
`include_usage`, `api_key`.
Ignored (header): `include_images`, `include_published_date`, unknown fields.

## Deadline (D2)

`timeout`, when given, is the whole request's deadline, counted from when the request is
read. `/search`: the provider search, local passages, `include_raw_content` fetches and the
answer all stop at it; unfinished steps are cancelled and what finished is returned (200;
results cut during the search are `[]`, `raw_content` of unfinished pages is absent, a cut
answer is absent and `include_answer` is named in `X-Furrowly-Ignored`). `/extract`:
`timeout` also bounds each page render, as before, and now the whole batch; URLs not done
by then appear in `failed_results` with `status:"budget_exhausted"`, `retryable:true`.
Either way `X-Furrowly-Notices` carries `deadline reached: partial results
(budget_exhausted)`. Without `timeout` there is no request deadline beyond the server's
fixed 150 s route ceiling.

## Unusable pages (H1, ruling R28; v1 behaviour change, not additive)

Since Phase 8 a scrape judges the page it got; a page that arrived but cannot be used is a
failure, not a success with its text, and it is never stored. Phase 7 returned such pages as
successes. The verdicts (the same on every surface; full text and the false-positive edges in
[firecrawl.md](firecrawl.md#unusable-pages-h1-ruling-r28-v1-behaviour-change-not-additive)):

| verdict | when (HTML only, after any browser render) | `scrape_status` | message (fixed text) |
|---|---|---|---|
| empty | no extractable text | `extraction_failed` | `the page has no extractable text` |
| soft 404 | an HTML page under 600 characters with a not-found title (or "404") and a body under 400 characters or with scripts, or a body under 200 characters that holds "404" and a not-found phrase | `extraction_failed` | `the page looks like a not-found page` |
| login wall | under 400 characters with a password field and a sign-in prompt | `access_denied` | `the page is a login wall` |
| bot check | under 600 characters with a challenge phrase or widget, plus a challenge title or under 200 characters | `access_denied` | `the page is a bot check or access interstitial` |
| JavaScript shell | still a script shell after the browser step, or when the browser is not allowed (`render: never`): under 80 characters with scripts, or a "needs JavaScript" prompt, under 200 characters | `extraction_failed` | `the page needs JavaScript to show its content` |

All of them are `retryable:false`. Empty also applies to PDF, Office and text files; the
others are judged on HTML only.

On Tavily routes:

- `/extract`: the URL moves from `results` to `failed_results` as
  `{"url":…,"error":"<message>","status":"access_denied"|"extraction_failed","retryable":false}`
  (the `status`/`retryable` fields are the H1 additions).
- `/search` with `include_raw_content`: that result keeps no `raw_content` (absent, as for any
  failed fetch); the result itself is still listed.

Not judged: requests that take a screenshot, run actions or use a browser profile. Known false
positives: short honest pages (a short page with a sign-in form, a short page titled "not
found" or "404", a tiny script-built page the browser could not fill, a short page quoting a
bot-check phrase) can be judged unusable; there is no opt-out in v1.

## Responses (frozen)

- Search: `{"query","images":[],"results":[{title,url,content,score,raw_content?,
  published_date?,favicon?}],"response_time","request_id",usage?,answer?}`.
- Extract: `{"results":[{url,raw_content,images[],favicon?}],
  "failed_results":[{url,error,status?,retryable?}],"response_time","request_id",usage?}`.
  `status`/`retryable` are Furrowly extensions (the H1 scrape status).
- Headers on both routes: `x-furrowly-ignored: <names>` when fields were ignored;
  `x-furrowly-notices: <text>` (≤512 printable ASCII bytes, URLs/control chars redacted)
  when a provider failed, a filter was not applied, or a page rendered badly. A provider
  failure is therefore never silent even though the Tavily body has no notices field.
- No pagination: `max_results` bounds the result list; there is no cursor.

Goldens: `crates/furrowly-http/tests/h5_contract.rs`, `tavily.rs`, DTO tests in `dto.rs`.
The official-SDK matrix is partial (see [../compat-matrix.md](../compat-matrix.md)); `/crawl` and `/map` are not routed.
