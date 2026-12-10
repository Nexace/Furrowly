# furrowly
Furrowly Search — a lightweight, self-hosted web search engine that grows a private index of the web from what you and your AI agents read. Rust core, MCP server, offline search, and a source on every result.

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
- **Tavily**: needs an API key. As of 2026-12-08, tavily.com lists a free plan with 1,000 API credits a month and no card required.
- **Brave Search API**: needs an API key; see Brave's pricing for plans.
- **Marginalia** (optional, supplementary): see below.

The desktop apps and the settings API edit the same list.

### Marginalia (optional)

[Marginalia Search](https://about.marginalia-search.com/article/api/) indexes the small,
independent web. It is poor for mainstream documentation queries, so use it as a
supplementary provider after your main one, never as the default.

```toml
[[providers]]
type = "marginalia"
api_key = "your-key"   # optional
```

- A free key is available by emailing contact@marginalia-search.com.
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
`furrowly`; the model itself is not bundled. Run `furrowly models install minilm-l6-int8`
(it downloads and checksums the model) and set `[rerank] enabled = true`. On macOS the worker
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
- **Semantic search** (off by default): `furrowly models install minilm-l6-embed-int8`, `[semantic] enabled = true`, then `furrowly vectors status|build|clear` and `furrowly similar`. It was gated on an offline Natural Questions benchmark only; see [docs/benchmarks/phase-7.md](docs/benchmarks/phase-7.md).
- **Team mode**: a shared HTTPS listener with API keys; see [docs/team-mode.md](docs/team-mode.md).

## License

Furrowly is licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option. Third-party crates, models and data terms are listed in [NOTICE](NOTICE) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md). Search results from Marginalia are CC-BY-NC-SA 4.0; see the Marginalia section above before redistributing an index.

Unless you explicitly state otherwise, any contribution you intentionally submit for inclusion in Furrowly is dual licensed as above, without additional terms or conditions.
