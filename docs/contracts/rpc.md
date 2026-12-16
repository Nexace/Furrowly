# Contract: native RPC (local IPC) — API v1 (frozen 2026-12-11, Phase 8 H5)

Transport: length-prefixed JSON frames over a local socket
(`crates/furrowly-api/src/{proto,codec,session,dispatch}.rs`). Request frame ≤ 64 KiB,
response frame ≤ 8 MiB (over → error `-32006` FRAME_TOO_LARGE). At most 8 requests in
flight per session. `hello` handshake is required before other methods
(`-32002` HANDSHAKE_REQUIRED). API versions understood: `[1]`
(`-32001` UNSUPPORTED_VERSION when no version overlaps).

## Envelope (frozen)

Request `{"jsonrpc":"2.0","id":<u64>,"method":<string>,"params":<any>}`.
Response `{"jsonrpc":"2.0","id":<u64>,"result":<any>}` **or**
`{"jsonrpc":"2.0","id":<u64>,"error":{"code":<i32>,"message":<string>,"data"?}}`
(exactly one of result/error). Codes: -32700 PARSE, -32600 INVALID_REQUEST,
-32601 METHOD_NOT_FOUND, -32602 INVALID_PARAMS, -32603 INTERNAL, -32001
UNSUPPORTED_VERSION, -32002 HANDSHAKE_REQUIRED, -32003 NOT_FOUND, -32004 UNAVAILABLE,
-32005 BUSY, -32006 FRAME_TOO_LARGE, -32007 UPSTREAM.
Unknown params fields are ignored; unknown enum values from a newer core parse as
`Other`/`Unknown` (OriginDto, PageSource, IndexOutcome, ProviderErrorClass, ModelKind).

## Methods v1 (20 base + 5 added; added need their `hello` capability)

Base: `hello, search, page.get, index.add, index.status, index.domains, index.clear,
feedback.set, feedback.reset, history.list, history.clear, settings.get,
settings.update, http.token, http.rotate_token, resources.get, pins.list, pins.add,
pins.remove, crawl.queue`.
Added (capability-gated): `tools.call` ("tools"), `providers.test` ("provider_test"),
`models.status`, `models.install` ("models"), `index.excluded_domains` ("exclusions",
Phase 8 H3-C). An older core answers added methods -32601. `hello` lists 8 capabilities:
`pins, crawl_queue, resources_live, tools, provider_test, models, settings_extended,
exclusions`. `index.excluded_domains` takes no params and returns the excluded domains as a
JSON array of strings (`[]` when none).

Pagination/limits (params, all clamped server-side): search limit default 20 max 50;
index.domains limit default 100 max 1000 + `offset`; history.list limit default 10 max 100;
crawl.queue limit default 20 max 200. No cursor: offset/limit only.
`search` result `{results:[{url,title,snippet,origin,fetched_at?,vote?}], notices[]}` —
`origin` is `{"kind":"live"|"both","provider":…}` or `{"kind":"local"}`; `notices` carry
provider failures (never silent). `page.get` result adds `truncated:bool` and
`indexed:{outcome,reason?}`. `tools.call` runs only `TOOLS_CALL_ALLOWED` (monitor_*,
dataset_*, find_similar, get_passage — H5 additive); other names are refused.
An unknown `get_passage` ref keeps the `UPSTREAM` error code and text; D5 adds
`data: {"kind":"not_found"}` to that error (additive). A ref of a page on a blocked or
excluded host answers the same (F1, see mcp.md `get_passage`).
`page.get` errors from a live fetch (page not cached, `cache_only` false) carry
`data: {"status": …, "retryable": bool, "retry_after_secs"?: n}`, the same status object as
the HTTP routes (Phase 8, additive); the `cache_only` miss (NOT_FOUND, -32003) carries no
`data`.
`index.status` adds three optional fields (Phase 8, additive; old clients ignore them):
`vectors` `{model, docs, ready, backlog, failed, state}` only while semantic search is on;
`counters` (H8: `source, cache_hits, cache_misses, cache_hit_ratio|null, scrape_outcomes{},
retries|null, budget_exhausted, queue_depth|null, search_latency_ms, scrape_latency_ms`,
each latency `{bounds_ms[8], counts[9], count}`), always sent by a Phase 8 core; and
`provider_breakers` `[{name, state: "closed"|"open"|"half_open", cooldown_remaining_secs,
auth_failed}]`, left out when no live provider is configured. See local-api.md.
`providers.test` `error_class` has three distinct sources. Before any search, a Brave or
Tavily provider with no API key (empty, or missing from a candidate) is `"not_configured"`, and a
provider URL that is not http or https with a host is `"bad_url"`; neither sends a request. When
the test search itself fails, a rejected key (`AuthFailed`) or a provider the search reports as
not set up (the search error `NotConfigured`) is `"auth"`; rate limiting `"rate_limited"`; network
`"network"`; an open circuit breaker (`CircuitOpen`), an HTTP status, a parse failure or a refused
SearXNG redirect is `"other"` (Phase 8 H8). Unknown classes from a newer core read as `Unknown`.
`settings_extended` capability gates `semantic_enabled`/`reranker_status`/`team` fields.

Golden fixtures (old-client compatibility): `crates/furrowly-api/tests/fixtures/v1/`
(request+response per method, `added/`, future-tolerant `search.response.future.json`,
error fixtures) exercised by `crates/furrowly-api/tests/contract.rs`; dispatch tests in
`tests/dispatch.rs`, session/transport in `tests/session.rs`/`transport.rs`.
