# furrowly
Furrowly Search is a small, self-hosted search engine that builds a private index of the web pages you and your AI agents read. It runs on your computer (macOS, Windows and Linux), works offline on what it has saved, and shows the source of every result. It has a command line, an MCP server for AI agents, and desktop apps.

<p align="center">
  <a href="docs/media/furrowly-launch.mp4"><img src="docs/media/furrowly-launch.gif" alt="A 40-second tour of Furrowly: the app, the command line, and adding it to an AI agent" width="860"></a>
  <br><sub>40-second tour (silent). <a href="docs/media/furrowly-launch.mp4">Open the full-quality video</a>.</sub>
</p>

## What it does

- **Remembers what you read.** `furrowly fetch <url>` reads a page, saves it, and prints it as clean Markdown. Pages your AI agents read through Furrowly are saved the same way.
- **Searches your own index, offline.** Keyword search over what you saved (SQLite full text, BM25). Add a search provider if you also want the live web; every result says whether it came from your index or the web.
- **Works with your AI agents.** `furrowly mcp` is an MCP server for Claude, Codex, Cursor, OpenCode and others, and a local HTTP API is compatible with the parts of the Firecrawl and Tavily APIs listed in [docs/compat-matrix.md](docs/compat-matrix.md), so tools built for those can point at your own machine.
- **Keeps watch.** Monitors tell you when a page or a search result set changes; datasets turn a list of pages into a table.
- **Stays private.** No telemetry and no update checks. [docs/privacy.md](docs/privacy.md) lists exactly what can leave your computer and when.
- **Small.** One program, about 17 MB stripped on macOS arm64, no Docker, no Electron, no Python.

## What it looks like

The macOS app (dark and light), shown here with demo data:

<p align="center">
  <img src="docs/media/app-search.jpg" alt="Furrowly search results in the macOS app" width="49%">
  <img src="docs/media/app-search-light.jpg" alt="The same search in light mode" width="49%">
  <img src="docs/media/app-dashboard.jpg" alt="Dashboard: documents, passages, storage, running jobs and health checks" width="49%">
  <img src="docs/media/app-index.jpg" alt="The Index screen" width="49%">
  <img src="docs/media/app-monitors.jpg" alt="Monitors" width="49%">
  <img src="docs/media/app-datasets.jpg" alt="Datasets" width="49%">
</p>

The command line and the MCP setup, real output from the real program:

<p align="center">
  <img src="docs/media/term-search.png" alt="furrowly search on a small index" width="49%">
  <img src="docs/media/term-mcp.png" alt="furrowly mcp config --client claude --dry-run" width="49%">
</p>

## Quickstart

**1. Install.** Download a release for your system and follow [docs/install.md](docs/install.md) (macOS builds are not signed by Apple, so the first launch needs one extra step, described there). To build from source you need Rust 1.92 or newer:

```sh
cargo build --release -p furrowly-cli    # the program is target/release/furrowly
target/release/furrowly --help
```

**2. Set up search.** Furrowly can search the pages it has saved without any setup. To also search the live web, add a search provider. The quickest is Tavily's free plan: put its key in `furrowly.toml` in your config directory ([where that is](docs/providers.md#where-the-settings-live)):

```toml
[[providers]]
type = "tavily"
api_key = "tvly-..."
```

SearXNG, Brave and Marginalia work the same way; see [docs/providers.md](docs/providers.md) for each one and its limits. You can skip this step and use `--mode local`.

**3. Search and read.** Read a page to save it, then search what you have saved (the commands below assume `furrowly` is on your PATH; from a source build use `target/release/furrowly`):

```sh
furrowly fetch https://example.com        # prints the page as Markdown and saves it
furrowly search "example domain"          # your saved pages, plus the web if a provider is set up
furrowly search "example domain" --mode local
```

**4. Optional: download the two models.** The release downloads do not contain any model. Reranking and semantic search each need one model, downloaded separately after you install (about 24 MB each, checksum-verified, Apache-2.0), then switched on in `furrowly.toml`:

```sh
furrowly models install minilm-l6-int8          # reranker:  [rerank] enabled = true
furrowly models install minilm-l6-embed-int8    # embeddings: [semantic] enabled = true
```

Without them Furrowly still works: keyword search is the default. Details in [Local reranker](#local-reranker-optional) and [docs/install.md](docs/install.md#the-two-models-download-after-install-and-the-worker).

Each result shows its address and where it came from (your index or the web). To let an AI agent use Furrowly, add it to your agent as an MCP server: the command is `furrowly` with the argument `mcp`.

Furrowly sends nothing anywhere you did not ask it to: no telemetry, no update checks. [docs/privacy.md](docs/privacy.md) lists exactly what can leave your computer and when.

## Documentation

- [Install](docs/install.md), [launch checklist](docs/launch-checklist.md), and [how it works](docs/how-it-works.md)
- [Set up search providers](docs/providers.md)
- [Privacy](docs/privacy.md): what stays on your machine and what leaves it
- [Troubleshooting](docs/troubleshooting.md) and [backup, recovery and `furrowly doctor`](docs/backup-and-recovery.md)
- [Configuration and features](docs/configuration.md), with a [sample `furrowly.toml`](docs/furrowly.sample.toml)
- [Team mode](docs/team-mode.md) and the [local API](docs/local-api.md)
- [Contributing](CONTRIBUTING.md) and [security reporting](SECURITY.md)
- [License](#license)

## Search providers

Live search (`--mode live`, and the live half of the default hybrid mode) asks a search provider. **None is configured by default.** Until you add one, live and hybrid searches answer from your local index only and say so in a notice. Local search (`--mode local`) and fetching a page by URL never need a provider.

Add one or more providers under `[[providers]]` in `furrowly.toml` (in the Furrowly config directory, or `FURROWLY_CONFIG_DIR`). They are tried in the order listed; the first one that returns results answers.

```toml
[[providers]]
type = "searxng"
base_url = "http://localhost:8888"  # your own instance, with the JSON output format enabled

[[providers]]
type = "tavily"
api_key = "tvly-..."

[[providers]]
type = "brave"
api_key = "..."
```

- **SearXNG**: self-hosted metasearch, no API key.
- **Tavily**: needs an API key. As of 2026-12-10, tavily.com lists a free plan with 1,000 API credits a month and no card required.
- **Brave Search API**: needs an API key; see Brave's pricing for plans.
- **Marginalia** (optional, supplementary): see below.

The desktop apps and the settings API edit the same list. A longer guide, with the free-tier facts and their dates, is in [docs/providers.md](docs/providers.md).

### Marginalia (optional)

[Marginalia Search](https://about.marginalia-search.com/article/api/) indexes the small,
independent web. It is poor for mainstream documentation queries, so use it as a
supplementary provider after your main one, never as the default.

```toml
[[providers]]
type = "marginalia"
api_key = "your-key"   # optional
```

- A free key is available from the [Marginalia API page](https://about.marginalia-search.com/article/api/) (the page gives the email address to write to).
- Without `api_key`, Furrowly uses Marginalia's shared `public` key. Marginalia describes it as
  a key for experiments, every Furrowly user shares its quota, and it is heavily rate limited;
  when a search fails the chain moves on to the next provider.
- Keys are provided under CC-BY-NC-SA 4.0: non-commercial use only, with attribution to
  Marginalia and share-alike. Furrowly stores search results in your local index, so do not
  redistribute an index or pack built from Marginalia results except on the same terms. A paid
  commercial key exists; see the Marginalia API page.
- Marginalia cannot apply Furrowly's search filters (domain, date, language, country,
  category); they are reported as unapplied.

### Migrating from DuckDuckGo

DuckDuckGo is no longer a provider: it blocks Furrowly's automated queries. An existing `type = "duckduckgo"` entry still loads, but it is ignored with a warning on stderr. Replace it with one of the providers above, or delete it to search your local index only. The `ddg_min_interval_secs` setting is ignored as well.

## Local reranker (optional)

Reranking is off by default. Release downloads ship the `furrowly-rerank` worker next to
`furrowly`; the model itself is not bundled and has to be downloaded separately after install.
Run `furrowly models install minilm-l6-int8` (it downloads and checksums the model) and set `[rerank] enabled = true`. On macOS the worker
is Apple Silicon only, because ONNX Runtime publishes no Intel Mac build.

If you build from source, build the worker next to `furrowly` yourself:

```sh
cargo build --release -p furrowly-rerank
```

`furrowly models install` refuses to download the model while the worker is missing, and
`furrowly models list` shows whether it is present. Results are in
[docs/benchmarks/phase-5.md](docs/benchmarks/phase-5.md).

## More features

Each of these is described in [docs/configuration.md](docs/configuration.md); [docs/furrowly.sample.toml](docs/furrowly.sample.toml) is a commented `furrowly.toml` with the defaults.

- **Monitors**: watch a page or a search and get a desktop notification or webhook when it changes (`furrowly monitor add|list|rm|log|check`, `[monitors]`).
- **Datasets**: build a table of entities from searches and pages, with the source of every cell, and export it as CSV or JSON (`furrowly dataset start|status|export|cancel`).
- **Office files**: `.docx`, `.xlsx` and `.pptx` pages are fetched, crawled and indexed, parsed in an isolated worker with size limits.
- **Specialist sources**: `category` `papers`, `code` or `news` also asks arXiv, OpenAlex, GitHub, Stack Exchange and Hacker News; Wikipedia needs `specialists.contact` (`[specialists]`).
- **Answers**: `furrowly search --answer` adds a cited answer from your own LLM; it needs `[llm] base_url`.
- **Semantic search** (off by default; the embedding model is not bundled, download it separately after install): `furrowly models install minilm-l6-embed-int8`, `[semantic] enabled = true`, then `furrowly vectors status|build|clear` and `furrowly similar`. It was gated on an offline Natural Questions benchmark only; see [docs/benchmarks/phase-7.md](docs/benchmarks/phase-7.md).
- **Team mode**: a shared HTTPS listener with API keys; see [docs/team-mode.md](docs/team-mode.md).

## License

Furrowly is licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option. Third-party crates, models and data terms are listed in [NOTICE](NOTICE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md). Search results from Marginalia are CC-BY-NC-SA 4.0; see the Marginalia section above before redistributing an index.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in Furrowly is dual licensed as above, without additional terms or conditions.
