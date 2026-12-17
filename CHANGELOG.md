# Changelog

## [1.0.0]

First stable release. Furrowly is a local-first search engine with a private index of the web pages you and your AI agents read. It includes the `furrowly` command line, the `furrowly mcp` MCP server, a local HTTP API, and the macOS app.

### Highlights

- `furrowly fetch <url>` reads and saves a page as clean Markdown; pages read through Furrowly by AI agents are saved the same way.
- Local keyword search over the saved index, with every result marked as coming from the index or the web. Optional search providers: Tavily, SearXNG, Brave and Marginalia.
- `furrowly mcp config --client <claude|cursor|opencode|codex>` adds Furrowly to an agent as an MCP server. The local HTTP API covers the Firecrawl and Tavily endpoints listed in `docs/compat-matrix.md`.
- Monitors report when a watched page or search result changes. Datasets turn a set of pages into a table.
- No telemetry and no update checks; `docs/privacy.md` lists exactly what can leave the computer and when.
- Optional reranker (`minilm-l6-int8`) and semantic search (`minilm-l6-embed-int8`) models are downloaded separately with `furrowly models install`.

### Fixes in 1.0

- Fixed a memory leak in the MCP server.
- The crawler keeps queued pages when a site's `robots.txt` is briefly unreadable and checks `robots.txt` for redirect targets.
- The local API drops clients that stall, and browser sessions no longer leak when a request is cancelled.
- Paging a running job no longer repeats or skips results, and table extraction is bounded.
- `text/markdown` pages are read; main-content extraction falls back to a page's main container.
- Search providers' result counts and response sizes are bounded.
