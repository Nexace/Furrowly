# Privacy

Furrowly keeps its index on your computer. This page says what stays there, what can leave it and when, and where everything is stored. It describes the code as of this version; if you find a difference, that is a bug, so please report it.

**Short version:** there is no telemetry, no analytics, no crash reporting and no automatic update check. Furrowly makes a network request only because you, a setting you turned on, or an AI agent you connected asked for one. The one standing exception is background refresh: while `furrowly serve` is running, Furrowly re-fetches pages it has already indexed, about weekly. See below.

## What stays on your machine

- The index: every page you or your agents have read, as text, with its title, address, date and the passages used for search.
- Your searches against the index (`--mode local`) and everything derived from it: ranking preferences, pins, domain rules, topics, vote feedback, monitors, datasets and their results.
- Your **query history**, if you search through the apps or the local API: the last 1,000 queries are kept so the search box can suggest them. In the HTTP API, only the HTML search page records history; the Tavily and native JSON routes do not. `furrowly search` on the command line and MCP searches do not record history. Turn it off with `record_history = false` in `furrowly.toml`; the local API method `history.clear` deletes it.
- Your API keys and tokens (see "Keys" below).
- The local reranker and the semantic search model, once you install them. Reranking and embedding run on your machine; no page or query text is sent anywhere to do them.

## What leaves your machine, and when

| What | Where it goes | When |
| --- | --- | --- |
| Your search words | The search provider you configured (Tavily, Brave, SearXNG, Marginalia) | `furrowly search` in `hybrid` (the default) or `live` mode, and the same searches from the apps, MCP and the HTTP API. Not in `--mode local` or `--mode offline`. With no provider configured, nothing is sent. |
| Your search words, plus the filters you set (language, country, date, category) | The same provider | Same as above. |
| A request for a page | The website that hosts the page | `furrowly fetch`, `furrowly index`, a crawl of a domain you approved, a monitor you added, a feed or bookmark import you ran, and the same actions by an agent through MCP. Some fetches happen without you naming the page: `research` can fetch 8 to 25 pages from its search results, `--answer=advanced` fetches the top 3 results, and with `crawl.discover_from_search` on, a search queues its result pages for fetching. A monitor can be a search, which sends your words to your provider on a schedule each time it runs. Background refresh is not tied to `furrowly service install`: while `furrowly serve` is running (the apps start it), Furrowly crawls every `background_interval_mins`, and every crawl re-queues due pages, up to 500 per run. So every indexed page is re-fetched in the background about weekly (the first interval is 7 days), including pages saved by a one-off `fetch` or the browser extension. The site sees your IP address and the user agent `Furrowly/0.1`. Furrowly reads `robots.txt` before indexing a page and before background crawling. |
| Your search words | Specialist sources: arXiv, OpenAlex, GitHub, Stack Exchange, Hacker News, Wikipedia | Only when the search names a category (`papers`, `code`, `news`) or sources directly, and `[specialists]` is enabled. Wikipedia also needs `specialists.contact` set. That contact (an email or URL you choose) goes only to Wikipedia, in its user agent — not to the other specialist sources. |
| A few distinctive words from a page | The configured search provider | Web results are the default: `find_similar` includes the web unless you set `include_web` to false (its default is true), and `furrowly similar` includes the web unless you pass `--local`. Only words that also appear in at least one other page in your index are sent, so a name or code that occurs only in the page you are comparing never leaves. `--local` (and `include_web = false`) sends nothing. |
| Your question and the top results' text | The LLM at `llm.base_url` that you set | Only when you ask for an answer (`--answer`, `include_answer`) or use LLM extraction. Without `llm.base_url` nothing is sent. For an answer, at most five sources, each cut to about 1,500 tokens, go with the question — that 1,500-token limit is for answers. LLM extraction instead sends page text up to `llm.max_input_tokens` tokens (24,000 by default). The endpoint must be `https`, or `http` on your own machine. |
| A model file download | `huggingface.co` | Only when you run `furrowly models install` (and confirm), or press the install button in the app. Nothing is downloaded silently. The files are checked against a stored checksum. |
| Package documentation | docs.rs, the crates.io index, the npm registry | Only when you run `furrowly docs` to index a package's documentation. |
| Bookmarks and stars | Raindrop.io, GitHub | Only when you run `furrowly import raindrop` or `furrowly import github`, using a token you stored yourself. |
| Page text or a change notice | A webhook address you set | Only for a monitor or job that you gave `--webhook`. |
| Visited page addresses | Nowhere. Furrowly fetches the page itself | Only if you turn on `browsing_integration` and install the browser extension. It is off by default. The extension tells the local core which page you opened and the core then fetches that page from its site — a second request to the site for a page your browser already loaded, so the site sees another visit from your IP address, with Furrowly's user agent. The extension does not report pages from private windows, sign-in or token URLs (one-time links and secret-looking parameters), or private or local hosts. A `furrowly import browser --history` run, and the crawl it queues unless you pass `--no-crawl`, also fetch pages from their sites. |
| Index content, queries, an audit log | The people with a key | Only if you turn on team mode. See below. |

Things Furrowly does **not** do: it does not send your index, your history or your keys to the project or to anyone else; it does not phone home; it does not check for updates; it does not use a hosted LLM unless you point `llm.base_url` at one; it does not bundle or download a browser (JavaScript rendering uses a Chrome, Chromium or Edge you already have installed, with downloads refused and traffic going through Furrowly's own guarded proxy).

### Search providers see your queries

When you use a provider, its operator receives your query and your IP address and treats them under its own policy. Furrowly cannot change that. SearXNG on your own machine keeps the first hop local, but your instance still asks other search engines. For a fully local setup, use `--mode local` and add no provider.

### Fetched content is untrusted

Pages are treated as data. Scripts are not run, and text on a page that reads like an instruction is stored as ordinary text. Fetching refuses private, loopback and reserved addresses, so a page cannot make Furrowly read your local network.

### Team mode

Team mode is off by default. When you turn it on, the people you give a key to can search and read your index through an HTTPS listener, and what they search goes out through your providers. Requests are logged (time, key, address of the peer, method, tool and target host) in your local database. See [team-mode.md](team-mode.md) for the details, including what it does not protect against.

## What is stored locally, and where

There are two folders. Each can be moved with an environment variable.

| Folder | Moved by | macOS | Linux | Windows |
| --- | --- | --- | --- | --- |
| Config | `FURROWLY_CONFIG_DIR` | `~/Library/Application Support/dev.furrowly.furrowly` | `~/.config/furrowly` (or `$XDG_CONFIG_HOME/furrowly`) | `%APPDATA%\furrowly\furrowly\config` |
| Data | `FURROWLY_DATA_DIR` (or `data_dir` in `furrowly.toml`) | the same folder as config | `~/.local/share/furrowly` (or `$XDG_DATA_HOME/furrowly`) | `%APPDATA%\furrowly\furrowly\data` |

**In the config folder**

- `furrowly.toml`: your settings, including provider keys if you set them there.
- `credentials.toml`: tokens set with `furrowly secret set` (Raindrop, GitHub, LLM, OpenAlex) and the local API token. Created readable by your user only (mode 600) on macOS and Linux; Furrowly refuses to read it if other users can read it.

**In the data folder**

- `furrowly.db`: the index and everything about it (pages, passages, links, history, feedback, monitors, datasets, jobs, the team key hashes and audit log). It is one SQLite database; the `-wal` and `-shm` files next to it are normal.
- `models/`: models you installed.
- `browser/`: scratch profiles for JavaScript rendering, if used.
- `logs/furrowly.jsonl` (and `furrowly.jsonl.1`): a local log, capped at about 10 MiB, of search and scrape events: when, how long, the outcome, and for a scrape the page's host (never its path or query; a scrape of a URL whose domain is excluded is logged as `<refused>`, with no host, whatever the reason it was refused). It is never sent anywhere. `forget` does not remove it; delete it yourself if you want those hosts gone. Excluding a domain does not remove log lines written before you excluded it, and the diagnostics export (`furrowly doctor --export`), which copies the last 200 log lines, can still contain them; delete the log first if that matters.
- `logs/crawl.log`: on macOS, the output of the background crawl job.
- `core.sock`: the local socket the apps use (on Linux it is `$XDG_RUNTIME_DIR/furrowly/core.sock` when that is set; `FURROWLY_SOCKET` overrides it). Only your user can open it. On Windows a named pipe is used instead.
- `crawl.lock`, `monitors.lock`, `vectors.lock`: lock files.

The HTTP API listens on `127.0.0.1` only (port 47615 by default) and needs the local API token, which `furrowly api token` prints. The browser pages at `http://127.0.0.1:47615/` (search, reader, suggestions) need it too: the first visit shows a sign-in page where you paste the token once, and the browser then keeps a sign-in cookie for 400 days (`HttpOnly`, `SameSite=Strict`). The cookie holds a value derived from the token, not the token, and stops working when you rotate the token. Only the stylesheet and the OpenSearch description are open without it. Cookies are not separated by port, so other web servers on `127.0.0.1` that you open in the same browser also receive it; anyone who gets the cookie can use the pages (search, read saved pages, see your search history) until you rotate the token, but not the rest of the API.

**Size.** The index is limited by `storage_budget_bytes` (500 MB by default, at least 50 MB). When it is over, Furrowly deletes the least useful pages first. Pinned pages are never deleted.

**Deleting your data.** `furrowly forget <url>` removes a page, `furrowly forget --domain example.com` a site, `furrowly forget --history` everything that came from browser history. `forget` does not remove monitors on that site or the change text they have stored; remove those with `furrowly monitor rm`. To remove everything, delete the data folder (and the config folder if you also want your settings and keys gone).

## Keys

- Provider keys (Tavily, Brave, Marginalia) and the optional `[specialists] stackexchange_key` live in `furrowly.toml` as plain text. When the app or API writes the file on macOS or Linux, mode 0600 applies (readable only by your user); Windows has no equivalent, so the file relies on the permissions of your user profile folder. If you edit the file by hand on macOS or Linux, keep it at mode 0600 (`chmod 600 furrowly.toml`); Furrowly prints a one-time warning on start when it holds a key and other users can read it. The data directory is created with mode 0700 and the database files (`furrowly.db`, `-wal`, `-shm`) with mode 0600. They are not stored in the macOS Keychain, the Windows credential store or the Linux secret service in this version.
- Other tokens live in `credentials.toml`, set by reading from standard input (`pbpaste | furrowly secret set raindrop`) so they never appear in your shell history or in a process list. They can also come from environment variables such as `FURROWLY_GITHUB_TOKEN`.
- Keys and tokens are not written to the index, error messages or the command line, and are shown as `<redacted>` in debug output. Logs redact by pattern (key-like names, Authorization values, URL userinfo and query) and record hosts, not full URLs; that is best effort, so read a diagnostics export before you share it.
- Do not commit `furrowly.toml` or `credentials.toml` to a repository or put them in a backup you share.

## Questions or concerns

If you think Furrowly sends something this page does not list, open an issue. If it is a security problem, follow [SECURITY.md](../SECURITY.md).
