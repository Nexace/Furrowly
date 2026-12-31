# Local HTTP API

`furrowly api --port <port>` serves a loopback HTTP API protected by a bearer token, exposing health ping plus partial Tavily- and Firecrawl-compatible endpoints documented in `docs/compat-matrix.md`.

## Sub-features

- `GET /api/v1/ping` (unauthenticated health check returning `api_version` and `server`)
- Bearer token retrieval (`furrowly api token`)
- Auth rejection (`401` on `POST /search` without a valid token)
- Tavily-compatible `POST /search` with `Authorization: Bearer <token>`
- Firecrawl-compatible `POST /v2/scrape` with `Authorization: Bearer <token>`

## How to get to it (user POV)

Fetch your local token with `furrowly api token`, launch `furrowly api --port 47633`, and point Tavily or Firecrawl SDKs/scripts at `http://127.0.0.1:47633` with `Authorization: Bearer <token>`.

## Driving it with scripts/verify.sh

Pick a free port, fetch the token, launch `furrowly api`, and poll `GET /api/v1/ping`:

```sh
API_TOKEN="$(target/debug/furrowly --config "$CONFIG_FILE" api token)"
target/debug/furrowly --config "$CONFIG_FILE" api --port "$API_PORT" &
API_PID=$!

curl -sf "http://127.0.0.1:${API_PORT}/api/v1/ping"
curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:${API_PORT}/search" \
  -H 'Content-Type: application/json' -d "{\"query\":\"${MARKER}\",\"max_results\":2}"
curl -sf -X POST "http://127.0.0.1:${API_PORT}/search" \
  -H "Authorization: Bearer ${API_TOKEN}" -H 'Content-Type: application/json' \
  -d "{\"query\":\"${MARKER}\",\"max_results\":5}"
curl -sf -X POST "http://127.0.0.1:${API_PORT}/v2/scrape" \
  -H "Authorization: Bearer ${API_TOKEN}" -H 'Content-Type: application/json' \
  -d "{\"url\":\"${FIXTURE_URL}\",\"formats\":[\"markdown\"]}"
```

Stop only `$API_PID` when done. Redact `$API_TOKEN` from transcripts.

## Gotchas

- `furrowly api` rejects `--port 0`; choose a free port first in Python/shell.
- `POST /v2/scrape` fetches the loopback fixture URL, so it also relies on the debug-only `FURROWLY_TEST_ALLOW_PRIVATE=1` scaffolding.
- Firecrawl `/v1/search` and `/v2/search` are intentionally unsupported (`404`); use Tavily `POST /search` instead.
- If a token is rotated via `furrowly api token --rotate`, a running `furrowly api` keeps the old token until restarted.
