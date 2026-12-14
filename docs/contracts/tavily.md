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
