# Configuring and using the Phase 7 features

`docs/furrowly.sample.toml` is a commented `furrowly.toml` with every Phase 7 section and its defaults. The file lives in the Furrowly config directory (or `FURROWLY_CONFIG_DIR`) and is read once when the core starts: restart `furrowly serve` after a change. Search providers and the reranker are in the [README](../README.md).

## Browser

`browser.allow_devtools_port` defaults to `false`. On Windows only, set it to `true` to allow headless named profiles; any local program or user can then control the browser through its loopback DevTools port.

## Monitors

A monitor watches one page, or the results of one search, and records an event when it changes. The checks run inside the core (`furrowly serve`), so keep it running.

```sh
furrowly monitor add https://example.com/pricing --every 6h --selector main
furrowly monitor add --query "rust 2027 edition" --every 1d
furrowly monitor list
furrowly monitor log --since 7d
furrowly monitor check <id>        # check one now
furrowly monitor check --due       # run every due check once and exit
furrowly monitor rm <id>
```

- `--every` takes `15m`, `1h`, `6h`, `1d` and so on. The minimum is 15 minutes and the default is 1 hour.
- `--selector CSS` limits the watch to part of a page. `--render auto|always` renders JavaScript (default `never`).
- `--webhook URL` POSTs each change. Webhook targets pass the same SSRF guard as job webhooks.
- `--no-desktop` turns the desktop notification off for one monitor.

`[monitors]`: `desktop_notifications` (default true), `max_monitors` (default and maximum 200 per data directory) and `max_concurrent_checks` (default 2, range 1 to 16).

**Noise control.** Page text is normalized before comparing: volatile dates, counters and cache-busters are masked. The first check is a baseline and the next three only collect history, so none of them alerts. A change smaller than `--min-change` characters (default 20) is ignored, as is any line matching an `--ignore` regular expression (repeatable, at most 20). A check compares against the last five versions, so a rotating ad that comes back is not reported as a new change. A monitor that keeps flipping between versions is muted for 24 hours. A failing check is retried with a growing delay and is reported as an error only after three failures in a row.

**Desktop notifications** use the system notifier: `osascript` on macOS, `notify-send` on Linux and a PowerShell toast on Windows, which Windows shows as coming from "Windows PowerShell". The Windows toast has not been verified on a real Windows machine. Page text is cleaned before it is shown.

## Datasets

A dataset turns a question into a table: Furrowly searches, reads pages, extracts the fields you name and keeps where each cell came from. It runs as a background job in the core.

```sh
furrowly dataset start "Rust web frameworks" --key name \
  --field name:string --field stars:integer --field homepage:url \
  --query "rust web frameworks" --max-rows 50 --wait
furrowly dataset status <id>
furrowly dataset export <id> --format csv --out frameworks.csv
furrowly dataset cancel <id>      # rows found so far stay readable
```

- Field types: `string`, `number`, `integer`, `boolean`, `url`. `--key` names one string field that identifies a row; duplicates are merged.
- Caps: `--max-rows` 1 to 1000 (default 100), `--max-fetches` 1 to 2000 (default 200), `--max-time` 1 minute to 1 hour (default 15 minutes). A value outside its range is refused, not clamped. Hitting a cap ends the job as completed with a "stopped" note.
- `--seed URL` starts from a page, `--query Q` from a search (at most 5). `--llm` lets a configured `[llm]` fill fields the page markup does not give.
- `export` writes CSV or JSON. `--no-sources` leaves out the per-cell source. CSV cells that start with `=`, `+`, `-` or `@` are guarded against spreadsheet formula injection. `--out` refuses to overwrite a file unless `--force` is given.

## Office files

`.docx`, `.xlsx` and `.pptx` pages are read by `furrowly fetch` and `furrowly crawl` (and the MCP and HTTP tools that fetch pages) and indexed as Markdown. Older `.doc`, `.xls` and `.ppt` files are not supported.

- Parsing runs in the isolated worker with a 30 second limit, the same rule as PDFs. Input is capped at 20 MiB and the extracted text at 2 MiB (cut with a notice).
- Archives are checked before reading: at most 10,000 entries, 64 MiB per entry, 128 MiB in all, decompressed size at most 100 times the file size, no `..` or absolute entry names, and any XML DTD is refused.
- Spreadsheets: at most 50 sheets, 10,000 rows and 200 columns per sheet and 200,000 cells in all. Presentations: at most 500 slides. A cut is reported as a notice.
- Word comments and footnotes are skipped; images and macros are ignored.

## Specialist sources

A search with a category asks specialist sources next to your provider chain: `category: papers` uses arXiv and OpenAlex, `code` uses GitHub and Stack Exchange, `news` uses Hacker News. From the CLI use `furrowly search --category papers`. In the MCP and HTTP `web_search` tool, `sources` names up to six sources directly (`arxiv`, `openalex`, `github`, `hackernews`, `wikipedia`, `stackexchange`) in place of the category's.

```toml
[specialists]
enabled = true
contact = "you@example.com"   # required for Wikipedia
wikipedia = true
stackexchange_key = "..."     # optional
```

- `enabled` is the master switch; `arxiv`, `openalex`, `github`, `hackernews`, `wikipedia` and `stackexchange` each default to true.
- `contact` is an email or URL sent in the User-Agent. Wikipedia stays off until it is set, and it is reachable only through `sources`.
- `stackexchange_key` is an optional Stack Exchange API key.
- OpenAlex takes an optional key: `pbpaste | furrowly secret set openalex`, or the environment variable `FURROWLY_OPENALEX_API_KEY`.

## Answers

`furrowly search "query" --answer` adds a short answer written by your own LLM from the top results, with citations to them. `--answer=advanced` also fetches the top pages. MCP and HTTP clients pass `include_answer: true`, `"basic"` or `"advanced"` to `web_search`.

It needs an LLM endpoint in `furrowly.toml`; without one the search returns its results with a notice instead of an answer:

```toml
[llm]
base_url = "http://localhost:11434/v1"   # https, or http on localhost only
model = "your-model"
```

The answer is derived from untrusted pages: treat it as a summary to check against the sources listed with it, not as a fact.

## Semantic search

Optional meaning-based search, off by default. It runs the `minilm-l6-embed-int8` model in the `furrowly-rerank` worker, stores int8 vectors in the index database and fuses them with keyword results.

```sh
furrowly models install minilm-l6-embed-int8   # downloads and checksums the model
# furrowly.toml: [semantic] enabled = true
furrowly serve                                  # embeds documents in the background
furrowly vectors status                         # model, vectors, ready, backlog, failed
furrowly vectors build --max-docs 500           # embed now instead of waiting for the core
furrowly vectors clear                          # delete this model's vectors
furrowly similar https://example.com/page       # look-alikes; --local sends nothing to a provider
```

`[semantic]` keys: `enabled`, `model`, `candidates` (vector hits per search, 1 to 200, default 50), `timeout_ms` (default 2000), `idle_unload_secs` (default 60) and `backlog_docs_per_tick` (default 16). `index.status` and `vectors status` report `ready` (current vectors), `backlog` (pending: new, changed, or made by another model or chunker) and `failed` (documents the reporting process gave up embedding, while their text is unchanged; a document that changes, is deleted, gets embedded, or whose vectors that process clears, leaves the count; each process counts its own, so `furrowly mcp` shows 0). `furrowly similar` also works without semantic search, from the page's distinctive terms.

**The gate and its limits.** Semantic search was switched on only after it beat keyword search offline: on Natural Questions subsets, nDCG@10 rose by +0.057 (1,000 documents) and +0.074 (10,000 documents), with the confidence interval above zero, and the added search latency was +6.7 ms at p95 through the Engine. That is an offline benchmark of natural-language questions over Wikipedia passages. No live check was run, so the gain on your own index is unmeasured. Vectors are built by the background loop in `furrowly serve`; `furrowly mcp` alone embeds each query but searches whatever vectors already exist. Details: [docs/benchmarks/phase-7.md](benchmarks/phase-7.md).

## Team mode

An HTTPS listener with per-person API keys, scopes, rate limits and an audit log, so a small group can share one index. It is off by default. See [docs/team-mode.md](team-mode.md).
