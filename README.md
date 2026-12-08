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

The desktop apps and the settings API edit the same list.

### Migrating from DuckDuckGo

DuckDuckGo is no longer a provider: it blocks Furrowly's automated queries. An existing `type = "duckduckgo"` entry still loads, but it is ignored with a warning on stderr. Replace it with one of the providers above, or delete it to search your local index only. The `ddg_min_interval_secs` setting is ignored as well.
