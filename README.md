# furrowly
Furrowly Search — a lightweight, self-hosted web search engine that grows a private index of the web from what you and your AI agents read. Rust core, MCP server, offline search, and a source on every result.

## Search providers

`providers` in `furrowly.toml` is an ordered list; the first provider with results wins.
Supported: `searxng`, `brave`, `tavily`, `duckduckgo` and `marginalia`.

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
- Without `api_key`, Furrowly uses Marginalia's shared `public` key, which is heavily rate
  limited and often returns errors; the chain then moves on to the next provider.
- Keys are provided under CC-BY-NC-SA 4.0: non-commercial use only. A paid commercial key
  exists; see the Marginalia API page.
- Marginalia cannot apply Furrowly's search filters (domain, date, language, country,
  category); they are reported as unapplied.
