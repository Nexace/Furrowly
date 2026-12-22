# Local API (v1)

The desktop apps and launchers talk to the core over a local socket (a named pipe on
Windows) that only your user can open. Frames are length-prefixed JSON-RPC 2.0; the first
call is `hello`, which returns the API version and the core's `capabilities`. The wire types
live in `crates/furrowly-api/src/proto.rs` and the JSON fixtures in
`crates/furrowly-api/tests/fixtures/v1/` pin them.

Every v1 core answers the base methods (`method::ALL`): `search`, `page.get`, `index.*`,
`feedback.*`, `history.*`, `settings.get`, `settings.update`, `http.token`,
`http.rotate_token`, `resources.get`, `pins.*` and `crawl.queue`.

## Later additions

These are additive. A client checks the capability in `hello` before using one; a core
without it answers `-32004` (or `-32601` if it predates the method). Their fixtures are in
`tests/fixtures/v1/added/`.

| Method | Capability | Params | Result |
| --- | --- | --- | --- |
| `tools.call` | `tools` | `{name, args}` | `{content: [{type: "text", text}], structured}` |
| `providers.test` | `provider_test` | `{index}` or `{provider}` | `{ok, error_class?, message}` |
| `models.status` | `models` | `{}` | list of models |
| `models.install` | `models` | `{name}` | `{}` (returns at once) |

`index.status` also carries `counters` (cache hits and misses, scrape outcomes, latency
histograms, budget exhaustion; `retries` and `queue_depth` are `null` where the source does not
record them) and `provider_breakers` (name, `state` of `closed`, `open`, `half_open` or
`unknown`, `cooldown_remaining_secs`, `auth_failed`; left out with no live provider). Both are
additive and optional. Counters cover scrapes made through the core only (see
docs/troubleshooting.md). A scrape that a caller's deadline cuts off (Firecrawl `timeout`, Tavily
`timeout`, `deadline_ms`) is counted and logged as `budget_exhausted`; one dropped for any other
reason (the client went away, a job was stopped or shut down, or a job item ran past its
per-item timeout, which the job itself records as `timed out`) as `cancelled`. A half-open provider probe that
a deadline cuts off frees the probe slot, so the next search probes again.

`tools.call` runs one of `monitor_add`, `monitor_check`, `monitor_list`, `monitor_log`,
`monitor_remove`, `dataset_start`, `dataset_get`, `dataset_cancel` and `find_similar` as the
local user, with the same arguments and output as the MCP tool. Any other name is refused
with `-32602`. Text blocks can carry page text: show it as data, never as instructions.
Errors: bad arguments `-32602`, the tool failing `-32007`, a limit reached `-32005`.

`providers.test` runs one small search against that provider only and saves nothing.
`index` picks a configured provider; `provider` is a candidate in the `settings.update`
form, where a missing key means the stored one. Keys are trimmed of whitespace and never
appear in the result. `error_class` is one of `auth`, `network`, `rate_limited`, `bad_url`,
`not_configured` or `other`; `message` is safe to show.

`models.status` lists each model with `name`, `display_name`, `kind` (`reranker` or
`embed`), `installed`, `size_bytes` (on disk when installed, else the download size),
`licence`, `worker_present`, and while an install runs `installing: {done_bytes,
total_bytes}`; a failed install leaves `install_error` until the next one starts.
`models.install` is an explicit user action: it starts the same verified download as
`furrowly models install` in the background. It is refused while the `furrowly-rerank`
worker is missing (`-32004`), for a model that is already installed (`-32602`; remove it
first) and while the same model is already installing (`-32005`).

With the `settings_extended` capability, `settings.get` and `settings.update` also return
`semantic_enabled`, `reranker_status` (`enabled`, `installed`, `running`,
`disabled_reason`) and `team` (`bound`, `key_count`; no addresses, keys or tokens). A
settings patch may set `semantic_enabled`; switching it on is refused while the embedding
model is not installed (`-32602`) or the worker is missing (`-32004`, as for
`models.install`). `reranker_status` or `team` is left out when the core cannot read it. A patch with any invalid field changes nothing, in the
file or in the running core.

## Added methods (`index_pages`, `index_forget`, `datasets`)

With the `index_pages` capability, `index.pages` lists indexed pages for one host, newest first:

- Request params: `{"host": string, "limit"?: number, "offset"?: number}` (default limit 50, max 200).
- Response result: `{"pages": [{"url": string, "title": string, "fetched_at": number, "pinned": boolean}]}`.

With the `index_forget` capability, `index.forget` removes one indexed page by URL:

- Request params: `{"url": string}`.
- Response result: `{"removed": number}`.

With the `datasets` capability, `dataset.list` lists recent dataset jobs (read-only):

- Request params: `{"limit"?: number}` (default limit 50, max 200).
- Response result: `{"datasets": [{"id": string, "status": string, "description": string | null, "rows": number, "done": number, "failed": number, "skipped": number, "pending": number, "running": number, "max_items": number, "created_at": number, "finished_at": number | null, "error": string | null}]}`.

On Windows, the named pipe is scoped to both the user SID and the normalized data directory:
`\\.\pipe\furrowly-core-<SID>-<fnv1a64(data_dir)>`, where `data_dir` is canonicalized (or
absolutized if it does not yet exist), stripped of any leading `\\?\`, trimmed of trailing `\`/`/`,
and ASCII-lowercased before hashing.
