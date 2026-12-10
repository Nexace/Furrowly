# Setting up search

Furrowly can answer from your own index alone, or it can also ask a **search provider** for live results from the web. No provider is set up by default. Until you add one, `furrowly search` answers from your local index and says so:

```
notice: No search provider configured; showing local results. Configure one under [[providers]] in furrowly.toml (searxng, tavily or brave), or use --mode local.
```

You do not need a provider to fetch a page by URL (`furrowly fetch`), to read pages you have already saved, or to search them with `--mode local`.

## Pick one

| Provider | Needs | Cost (checked 2026-12-10) | Good for |
| --- | --- | --- | --- |
| Tavily | An API key | Free plan, no card | The quickest start |
| SearXNG | Your own server | Free (you run it) | Privacy, no key, no limits set by a vendor |
| Brave Search API | An API key | Monthly free credit, then paid | A general web index |
| Marginalia | Optional key | Free for non-commercial use | Small, independent sites, as a second provider |
| Local only | Nothing | Free | Searching only what you have already read |

Providers are tried in the order you list them. The first one that returns results answers; if one fails (bad key, no network, rate limit), Furrowly tries the next and reports the failure in a notice.

## Where the settings live

Providers go in `furrowly.toml`, in the Furrowly config directory (or the directory named by `FURROWLY_CONFIG_DIR`):

| System | Default config directory |
| --- | --- |
| macOS | `~/Library/Application Support/dev.furrowly.furrowly` |
| Linux | `~/.config/furrowly` (or `$XDG_CONFIG_HOME/furrowly`) |
| Windows | `%APPDATA%\furrowly\furrowly\config` |

The file is read once when the core starts. After a change, restart `furrowly serve`. `furrowly search` reads the file on every run.

There is no `furrowly` subcommand that edits providers. Use one of these:

- Edit `furrowly.toml` by hand (examples below).
- Use the desktop app's search settings, which edit the same provider list.
- Use the local API: `settings.update` saves a provider list and `providers.test` runs one small search against a provider without saving anything. See [local-api.md](local-api.md).

To check that a provider works from the command line:

```sh
furrowly search "rust async runtime" --mode live
```

A working provider prints results. A failing one prints a notice that names it, for example `notice: Tavily: provider not configured` (the key was refused; see [troubleshooting.md](troubleshooting.md)).

**Where the key is stored.** A key you put in `furrowly.toml` is stored there as plain text. When the app or the local API saves the file, it creates it readable by your user only on macOS and Linux (mode 600). A file you write by hand keeps whatever permissions you gave it, so run `chmod 600 furrowly.toml`. On Windows the file relies on the permissions of your user profile folder. Keys are trimmed of stray spaces and newlines, and are never written to the index or to logs. See [privacy.md](privacy.md).

## Tavily

A hosted search API built for AI agents. Sign up at [tavily.com](https://www.tavily.com/), copy the API key from the dashboard, and add:

```toml
[[providers]]
type = "tavily"
api_key = "tvly-..."
```

- **Free plan:** 1,000 API credits a month, no credit card required. Credits reset on the first day of each month. When they run out, requests stop until the reset or until you move to a paid plan. How many credits one search uses is described in Tavily's documentation, not on the pricing page, so check there before relying on a number.
- **Paid:** pay as you go at $0.008 a credit, or $30 a month for 4,000 credits with higher rate limits.
- Source: <https://www.tavily.com/pricing>, read on 2026-12-10. Prices change; check the page before you plan around them.

## SearXNG

A metasearch engine you run yourself. Furrowly needs your instance's address and no key.

```toml
[[providers]]
type = "searxng"
base_url = "http://localhost:8888"
```

- The instance must allow the JSON output format. In SearXNG's `settings.yml`, the `search.formats` list must include `json` (the default list is only `html`). Without it, searches fail. Source: the `search:` page of the SearXNG documentation, <https://docs.searxng.org/admin/settings/settings_search.html>, read on 2026-12-10.
- Many public instances switch JSON off or limit automated use. Use your own instance, or one whose operator allows it.
- Furrowly talks to the address you give directly (it may be on your own machine or network) with a 15 second timeout and does not follow more than five redirects.
- Cost and limits depend on you and on the engines your instance asks.

## Brave Search API

A hosted web index. Create an account in the [Brave Search API dashboard](https://api-dashboard.search.brave.com/) and make a key.

```toml
[[providers]]
type = "brave"
api_key = "..."
```

- **Price:** $5.00 per 1,000 search requests, with capacity of 50 requests a second. The plan includes a free $5 of credit every month, which covers about 1,000 requests at that price (our arithmetic, not a Brave statement).
- Source: <https://api-dashboard.search.brave.com/app/plans>, read on 2026-12-10. The page does not say whether a payment method is required to sign up; check when you create the account. Plans change; check the page.

## Marginalia

[Marginalia Search](https://about.marginalia-search.com/article/api/) indexes the small, independent web. It is poor at mainstream documentation questions, so list it **after** a main provider.

```toml
[[providers]]
type = "marginalia"
api_key = "your-key"   # optional
```

- **Without a key** Furrowly uses Marginalia's shared `public` key. Marginalia says this key cannot create custom filters and often hits a rate limit, and every user of it shares the limit. When it is limited, Furrowly moves on to the next provider.
- **Free key:** non-commercial, by email to the address on Marginalia's API page (the email step is how they prevent mass sign-ups). A paid non-commercial key and a metered commercial key also exist.
- **Terms:** non-commercial keys are provided under CC-BY-NC-SA 4.0. Furrowly stores results in your local index, so do not share an index or pack built from them except on the same terms.
- Marginalia cannot apply Furrowly's search filters (domain, date, language, country, category). Furrowly says so in a notice.
- Source: <https://about.marginalia-search.com/article/api/>, read on 2026-12-10. Furrowly's Marginalia support has been tested against a mock of the documented response, not against a live key.

## Local only

Leave `providers` out. Search with `furrowly search "words" --mode local`, or let the default mode answer from the index and show the notice above. The index grows when you run `furrowly fetch`, `furrowly index`, import bookmarks, or let an AI agent read pages through the MCP server. See [how-it-works.md](how-it-works.md).

## A removed provider

DuckDuckGo is no longer supported because it blocks automated queries. An old `type = "duckduckgo"` entry is ignored with a warning on stderr. Replace it with one of the providers above.

## Check these facts again

Every price and limit above was read from the vendor's page on the date shown, on 2026-12-10. They are not guarantees. If a page has changed, trust the page.
