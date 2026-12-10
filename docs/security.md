# Security model

Furrowly runs as your user on your own machine. This page says what it trusts, what it defends against, what was reviewed and what risk remains. To report a vulnerability, see [SECURITY.md](../SECURITY.md).

## Threat model

**Trusted:** you, processes running as you, your config files, and the agents you connect through MCP (they can do what the tools allow).

**Not trusted:** web pages and everything derived from them (text, links, PDFs, Office files, feeds, sitemaps), search providers' responses, web pages open in your browser, other user accounts on the same computer, and team-mode key holders (see [team-mode.md](team-mode.md)).

## Boundaries

- **Local API socket / pipe:** only your user can connect (a private 0700 directory and a 0600 socket on macOS and Linux, a user-only ACL on the Windows pipe, and both ends check the peer's identity). Frames, connections and requests are bounded.
- **HTTP listener:** binds 127.0.0.1 only, refuses foreign `Host` and `Origin` headers (DNS rebinding), strips CORS, limits bodies. `/api/v1/*` and the compat routes need the API token. The HTML pages (`/search`, `/read`, `/suggest`, forms) need a session cookie obtained by signing in once with the token.
- **Outbound fetches** (fetch, crawl, feeds, sitemaps, monitors, webhooks, model downloads) refuse private, loopback and reserved addresses at connect time and on every redirect.
- **Workers** (PDF and Office parsing, reranker, embeddings) run as child processes with an empty environment, a memory limit where the OS allows it, and lower priority. There is no OS sandbox.
- **Headless browser:** renderer sandbox on, network only through Furrowly's guarded proxy. On macOS and Linux DevTools runs over a pipe (no TCP port).
- **Models** are checked against SHA-256 values compiled into the binary, when downloaded and when loaded.
- **Page text given to agents** is labelled untrusted and stripped of control, bidi, zero-width and Unicode tag characters (MCP, native API, and the Firecrawl and Tavily compat routes).
- **No telemetry and no update check.** Every network call is caused by a user action or a setting you turned on.
- **Secrets:** `credentials.toml` is mode 0600 and refused if others can read it; `furrowly secret` reads stdin only; keys are never logged or passed on a command line. Provider keys live in `furrowly.toml` (see accepted risks).

## Reviews done

Phase 7 final review (security, untrusted input, data and concurrency, conformance), the local RPC additions, and the launch review of the local socket, HTTP listener, workers, model installer, secrets and sanitizing. Findings fixed in this release: DevTools exposed on a loopback port (Critical, Unix), HTML page routes reachable without the token, data directory and database readable by other users on Linux, API keys quoted in config parse errors, a model-install race, unsanitized compat-route text.

## Accepted risks

- **Your own account:** processes running as you can read your data and drive Furrowly. It is not a boundary against your own user.
- **Windows DevTools port:** on Windows the headless browser still uses a loopback DevTools port. Any local process, including another user's, can connect to it while a headless session runs and drive the browser (cookies of named profiles, `file://` reads). Avoid named browser profiles on shared Windows machines until the pipe transport lands.
- **Session cookie scope:** browsers send cookies to every port on 127.0.0.1, so another local web server you visit in the same browser receives the Furrowly session cookie and can read the HTML pages (history, cached pages, searches), not the API. Rotating the token ends all sessions. A malicious browser extension with access to all sites can read the pages too.
- **Search-box suggestions:** some browsers do not send cookies with suggestion requests, so omnibox suggestions may stop working until verified per browser.
- **Provider keys in `furrowly.toml`:** plain text, 0600 only when the app or API wrote the file; Furrowly warns when a file holding keys is readable by others. Windows relies on the profile folder's ACL. There is no OS credential store yet.
- **Workers have no OS sandbox.** A parser bug runs with your rights. The parsers are memory-safe Rust.
- **Old browsers** without Fetch Metadata headers (Chrome before 76, Firefox before 90, Safari before 16.4) can be made to run a search from a link on another site.
- **Compat routes** keep Firecrawl and Tavily field names; `rawHtml` loses carriage returns and zero-width joiners (the sanitizer strips them).
- **Monitors** skip robots.txt (R16). **Specialist base URLs**, the SearXNG URL and the LLM URL are trusted user config and are not checked against private addresses (R26). A source host's own subdomains pass the answer link filter.
- **The browser egress proxy** listens on 127.0.0.1 without authentication; other local processes can use it to reach public addresses from your IP.
- **Release builds are not code-signed** (macOS is ad-hoc signed, not notarized). Verify downloads against `SHA256SUMS`.

## Outbound fetch policy

What is enforced where, for every request to a URL that a page, a query, a feed or an agent supplied. Each rule has a test (`crates/furrowly-core/src/fetch.rs`, `src/urlpolicy.rs`, `tests/fetch.rs`, `tests/outbound_policy.rs`, `tests/proxy.rs`, `tests/browser.rs`).

- **One fetcher** (from reading the code; the tests cover the fetcher itself). Fetch, crawl, feeds, sitemaps, robots.txt, monitors, docs download, model download and the fixed-host imports use `Fetcher`. Webhooks use its no-redirect client.
- **Scheme:** `http` and `https` only, on the first URL and on every redirect hop. `file`, `ftp`, `gopher`, `data`, `javascript` and the like are refused. A `Location` that carries userinfo is refused; userinfo on the first URL is dropped, never sent.
- **Literal addresses:** the URL parser folds decimal, octal, hex, short and full-width IPv4 spellings first, then the address is checked: loopback, RFC 1918, link-local (including 169.254.169.254), CGNAT, multicast, reserved, documentation, IPv6 loopback, ULA (including fd00:ec2::254), link-local and site-local, IPv4-mapped, IPv4-compatible and IPv4-translated forms, NAT64 and 6to4 and Teredo forms. The host the parser reports decides, not the text before an `@`.
- **Names:** the guarded resolver drops every blocked address from a lookup and the connector dials only what is left. A mixed answer connects to the allowed addresses only; an answer with none is refused. Each new connection looks the name up again, so a name that turns private later is refused at that connect. A pooled connection keeps the address it was checked with. `*.localhost` and `*.local` style names are also refused by name where a URL is judged before fetching (crawl, webhook targets).
- **Redirects:** every hop gets the scheme, userinfo and address checks and the hop limit. Every call that carries a key, token or body (webhooks, Brave, Tavily, Marginalia, the GitHub and Raindrop imports) uses a client that follows no redirects, so a 3xx is that call's ordinary error and the key never goes to another host (the redirect test covers Marginalia and both imports; Brave and Tavily use the same client wiring but have no redirect test of their own). Specialist and LLM calls follow none either. Page fetches, feeds, robots.txt and model downloads follow guarded hops.
- **Proxy variables:** every `reqwest` client in the shipped crates is built with `.no_proxy()`, because a proxy would resolve names itself. A test scans non-test source for builders without it and for `Client::new`, `Client::default`, `ClientBuilder::new` and `reqwest::get`.
- **Browser:** all traffic goes through the egress proxy, which applies the same address check to the addresses it dials (loopback is not exempt from the proxy). Forbidden schemes and blocked literal IPs also fail in the page. Subresources, iframes, WebSockets and redirects are covered by tests that need an installed browser.
- **Local exceptions** are user config and narrow: the SearXNG base URL, the LLM base URL, `[specialists].bases` and `api.webhook_allow_local` (one exact scheme, host and port per entry). Each has its own client and is never consulted for a URL from a page, query or agent. A test shows the same hosts and ports stay refused for scraping.

Residual risks:

- `Fetcher::client()`, used for provider and import APIs at fixed or configured hosts, checks names and redirects but not a literal-IP first URL. No page, query or agent URL reaches it. Ignored test `raw_client_refuses_a_literal_private_first_url` documents the gap; closing it needs a connector layer, which means a new dependency.
- `is_crawlable` lets a literal private IP through; the fetcher refuses it at connect time, so such a URL costs a failed fetch, not a request.
- The SearXNG client follows up to five redirects unguarded, and specialist clients use the system resolver without the guard (no redirects). The first request of each goes to a configured or fixed host; the SearXNG client's redirect targets are not checked.
- No port allow-list: a public host may be fetched on any port.
- These tests ran on macOS. CI runs them on Linux and Windows too, except the browser tests, which are skipped where no browser is installed.
