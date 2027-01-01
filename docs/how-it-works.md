# How it works

Furrowly is one program, `furrowly`, that keeps a private search index and offers it to you and your AI agents. This page is a short map of the parts. For the details of each, see the linked pages.

```
          you / apps / AI agents
  CLI        MCP (stdio)     local API (socket)     HTTP API (127.0.0.1)    team listener (opt-in)
   |             |                 |                        |                       |
   +-------------+--------+--------+------------------------+-----------------------+
                          v
                     the engine  (furrowly-core)
                          |
     +--------------------+---------------------+----------------------+
     v                    v                     v                      v
  search               fetch                 crawl                  jobs
  local BM25  <--- extract + chunk <--- queue and politeness    monitors, datasets
  + live results      (worker process)      robots.txt, budgets
  + optional rerank        |
  + optional vectors       v
          ^          SQLite index (furrowly.db, FTS5)
          |                |
          +----------------+
   search providers (optional): Tavily, SearXNG, Brave, Marginalia, specialist sources
```

## Fetch

Every page Furrowly reads goes through one guarded fetcher. It refuses addresses on your own machine or network, follows a small number of redirects, caps the size of what it downloads (5 MiB for a web page, 20 MiB for a PDF or Office file), and identifies itself as `Furrowly/0.1`. Background crawling reads each site's `robots.txt`, spaces requests to the same site apart and stops at a daily download allowance. Pages that need JavaScript are drawn by a Chrome, Chromium or Edge that is already installed on your computer, never one that Furrowly ships; a page can be fetched without it (`--render never`). Details: [privacy.md](privacy.md) and [configuration.md](configuration.md).

## Extract

The downloaded page is parsed in a separate worker process, so a broken or hostile file can crash or time out that process without touching the rest. HTML is reduced to its main content as Markdown (menus, scripts and ads are dropped), and PDFs and `.docx`, `.xlsx` and `.pptx` files are converted to text under size limits. Text on a page that reads like an instruction is kept as plain data and is never obeyed. The result is cut into passages of about 150 words, which is the unit that search matches.

## Index

Pages and passages go into one SQLite database, `furrowly.db`, with an FTS5 full-text index over the passages. The same database holds the crawl queue, links between pages, pins, your feedback, monitors, datasets and jobs. There is a storage budget (500 MB by default); when the index is over it, the least useful unpinned pages are deleted first. Old databases are upgraded in place when a newer version opens them.

## Search

A search runs two things and merges them:

1. **Local:** a keyword search (BM25) over your passages, adjusted by the votes you gave results and your domain rules.
2. **Live:** if you configured a provider, the same query goes to it (and to specialist sources for papers, code or news). With none configured, this half is skipped and a notice says so.

The two result lists are merged by reciprocal rank fusion, so a result that both lists agree on rises. Every result says where it came from (your index, the web, or both) and how old the stored copy is.

Two optional steps can follow, both off by default and both run by a helper program on your machine:

- **Rerank:** a small cross-encoder model reorders the top local results by how well they answer the query.
- **Semantic search:** a small embedding model turns passages into vectors, stored in the same database; a vector search is merged with the keyword results.

If a model or the helper is missing, search keeps working with keyword ranking and says so ([troubleshooting.md](troubleshooting.md)). Measured results are in [benchmarks/phase-5.md](benchmarks/phase-5.md) and [benchmarks/phase-7.md](benchmarks/phase-7.md).

The index grows from what you and your agents read: every page fetched with `furrowly fetch` or an agent's `fetch_page` is saved. If you set `crawl.discover_from_search = true`, the top live results are also queued for the background crawl (off by default).

## Ways in

All of these call the same engine:

- **CLI:** `furrowly search`, `fetch`, `index`, `crawl` and the rest. Run `furrowly --help`.
- **MCP:** `furrowly mcp` speaks the Model Context Protocol over standard input and output, so an AI agent that supports MCP starts it as a local tool. It offers tools such as `web_search`, `fetch_page`, `search_local_index` and `research`.
- **Local API:** the desktop apps and launchers connect to a socket (a named pipe on Windows) that only your user can open and send JSON-RPC calls ([local-api.md](local-api.md)).
- **HTTP API:** a listener on `127.0.0.1` with a local token, which also serves the browser extension.
- **Team mode:** an optional HTTPS listener with API keys for a small group ([team-mode.md](team-mode.md)).

`furrowly serve` runs the core that the apps and the HTTP API use: the socket, the background crawl and the monitors. It exits by itself when it has been idle.

## Where to look in the code

| Part | Crate or file |
| --- | --- |
| Engine, fetch, extraction, index, search, crawl, monitors, datasets | `crates/furrowly-core` |
| Local API (JSON-RPC) and its types | `crates/furrowly-api` |
| HTTP API and team listener | `crates/furrowly-http` |
| Command line and MCP server | `crates/furrowly-cli` |
| Reranker and embedding helper | `crates/furrowly-rerank` |
| Benchmarks and evaluation | `crates/furrowly-eval` |
| macOS app | `apps/macos` |
| Windows and Linux desktop app | `apps/desktop` |
