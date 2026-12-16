# Contract: native HTTP — furrowly-native v1 (frozen 2026-12-11, Phase 8 H5)

Base: loopback HTTP on `127.0.0.1:<port>` (default 47615). Bearer-token guard on all API
routes (401 `{"error":"missing or invalid API token"}`; Host 421, cross-origin 403,
OPTIONS 405). Request body ceiling: 1 MiB (413) for API routes, 16 KiB for page/visit
routes. In-flight cap 16 → 503 "too many requests in flight" (never queued). Every
response carries `X-Content-Type-Options: nosniff`, `Cache-Control: no-store`,
`X-Frame-Options: DENY` and a restrictive CSP; CORS headers are stripped.

| route | purpose |
|---|---|
| GET /api/v1/ping | no auth: `{"api_version":1,"server":"furrowly/<version>"}` |
| GET /api/v1/tools | tool list (same objects as MCP; team listener filters by scope) |
| POST /api/v1/tools/{name} | call a tool; body is the arguments object |
| POST /api/v1/index | index one URL (`{"url"}`) |
| POST /api/v1/visit | browser-extension visit ingest (16 KiB ceiling) |

## Tool call semantics (frozen; identical to MCP, see mcp.md)

- Success 200: `{"content":[{"type":"text","text":…}|{"type":"image","mimeType":…,
  "data":…}],"structured":{…}}` plus header `x-furrowly-content: untrusted` on every
  result except page-free ones (`index_status`, `browser_close`).
- Unknown tool → 404 `{"error":"unknown tool: <name>"}`.
- Invalid arguments → 400 `{"error":…}`; failed tool run → 502; forbidden scope → 403;
  rate limited → 429. Invalid JSON body → 400 "request body is not valid JSON".
- Not found (D5, additive): an unknown `get_passage` ref is still 502 with the same
  `error` text, and the body adds `"kind":"not_found"`
  (`{"error":"no passage for ref doc:…","kind":"not_found"}`). The status stays 502 within v1;
  a 404 would change a frozen status. A ref of a page on a blocked or excluded host answers
  the same (F1, see mcp.md `get_passage`).
- Unknown argument fields are ignored; unsupported option values use the same errors as
  MCP (e.g. `sources` > 6 → 400). Arguments are clamped to the documented maxima.
- Deadline (D2, additive): the optional `deadline_ms` argument of `research`, `web_search`
  and `search_passages` works exactly as in mcp.md (partial result, 200, notice
  `deadline reached: partial results (budget_exhausted)`). The route itself still has its
  fixed 150 s ceiling.
- Team keys: `Scope::Search` may run search/get_passage-class tools but never indexes;
  browser tools are local-only. `tools.call` scope rules live in `team/mod.rs`.

Goldens: `crates/furrowly-http/tests/h5_contract.rs`, `native.rs`, `guard.rs`, `team.rs`.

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

On native HTTP (`POST /api/v1/tools/<name>`), which runs the MCP tools: a `fetch_page` with
no stored copy answers **502** `{"error":"<message>"}` (a failed tool run); `extract` returns
200 with that page's `error` field. Everything else is as in mcp.md.

Not judged: requests that take a screenshot, run actions or use a browser profile. Known false
positives: short honest pages (a short page with a sign-in form, a short page titled "not
found" or "404", a tiny script-built page the browser could not fill, a short page quoting a
bot-check phrase) can be judged unusable; there is no opt-out in v1.
