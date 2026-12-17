# Furrowly 1.0.0

Furrowly is a small, self-hosted search engine that builds a private index of the web pages you and your AI agents read. It runs on your computer, works offline on the pages it has saved, and shows where every result came from. It has a command line (`furrowly`), an MCP server for AI agents (`furrowly mcp`), a local HTTP API, and a macOS app.

## What it does

- **Remembers what you read.** `furrowly fetch <url>` reads a page, saves it, and prints it as clean Markdown. Pages your AI agents read through Furrowly are saved the same way.
- **Searches your own index.** Keyword search over what you saved, with every result marked as coming from your index or from the web. Add a search provider (Tavily, SearXNG, Brave or Marginalia) if you also want live web results.
- **Works with your AI agents.** `furrowly mcp config --client <claude|cursor|opencode|codex>` adds Furrowly to your agent as an MCP server. A local HTTP API is compatible with the parts of the Firecrawl and Tavily APIs listed in `docs/compat-matrix.md`.
- **Keeps watch.** Monitors report when a page or a search's results change. Datasets turn a set of pages into a table.
- **Stays private.** No telemetry and no update checks. `docs/privacy.md` lists exactly what can leave your computer and when.

## Download

- **macOS (Apple silicon):** `furrowly-macos-arm64.tar.gz` holds the `furrowly` program, the optional reranker worker, licences and an uninstall script; check it against the attached `.sha256` file. The build is signed ad hoc and is not notarized, so macOS blocks the first launch: follow `docs/install.md` (right-click > Open, or Privacy & Security > Open Anyway).
- **Other systems:** build from source with `cargo build --release -p furrowly-cli` (Rust 1.92 or newer).

## The two models are downloaded separately

No Furrowly download contains a model. Reranking and semantic search are off until you download the model each one needs, once, after you install:

```sh
furrowly models install minilm-l6-int8          # reranker
furrowly models install minilm-l6-embed-int8    # embeddings for semantic search
```

Each is about 24 MB and is checksum-verified. Then set `[rerank] enabled = true` and/or `[semantic] enabled = true` in `furrowly.toml`. Furrowly works without them; keyword search is the default.

## What changed for 1.0

- The macOS app (search, index, dashboard, monitors, datasets, reader, settings) and the command line, MCP server and local API are in one release line.
- Fixes found in a review of the whole code base before release: a memory leak in the MCP server; the crawler keeps queued pages when a site's robots.txt is briefly unreadable and checks robots.txt for redirect targets; the local API drops clients that stall; browser sessions no longer leak when a request is cancelled; paging a running job no longer repeats or skips results; table extraction is bounded; `text/markdown` pages are read; main-content extraction falls back to a page's main container; search providers' result counts and response sizes are bounded.
- Version 1.0.0 across the program and the app.
