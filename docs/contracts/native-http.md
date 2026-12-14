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
