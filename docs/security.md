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
- **Windows DevTools port:** named profiles are refused by default in headless sessions. Setting `browser.allow_devtools_port = true` permits them, but any local program or user can connect to the loopback DevTools port and control the browser, including its cookies and `file://` access. Throwaway sessions and headful login remain available without this opt-in; throwaway headless sessions still expose the port.
- **Session cookie scope:** browsers send cookies to every port on 127.0.0.1, so another local web server you visit in the same browser receives the Furrowly session cookie and can read the HTML pages (history, cached pages, searches), not the API. Rotating the token ends all sessions. A malicious browser extension with access to all sites can read the pages too.
- **Search-box suggestions:** some browsers do not send cookies with suggestion requests, so omnibox suggestions may stop working until verified per browser.
- **Provider keys in `furrowly.toml`:** plain text, 0600 only when the app or API wrote the file; Furrowly warns when a file holding keys is readable by others. Windows relies on the profile folder's ACL. There is no OS credential store yet.
- **Workers have no OS sandbox.** A parser bug runs with your rights. The parsers are memory-safe Rust.
- **Old browsers** without Fetch Metadata headers (Chrome before 76, Firefox before 90, Safari before 16.4) can be made to run a search from a link on another site.
- **Compat routes** keep Firecrawl and Tavily field names; `rawHtml` loses carriage returns and zero-width joiners (the sanitizer strips them).
- **Monitors** skip robots.txt (R16). **Specialist base URLs**, the SearXNG URL and the LLM URL are trusted user config and are not checked against private addresses (R26). A source host's own subdomains pass the answer link filter.
- **The browser egress proxy** listens on 127.0.0.1 without authentication; other local processes can use it to reach public addresses from your IP.
- **Release builds are not code-signed** (macOS is ad-hoc signed, not notarized). Verify downloads against `SHA256SUMS`.
