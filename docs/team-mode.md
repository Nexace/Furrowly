# Team mode

Team mode lets several people or agents on a network use one Furrowly index through an HTTPS
listener with API keys. It is off by default. Without it, the API listens on loopback only and
needs the local API token, exactly as before.

## When to use it

Use it when a small group should share one machine's index: a home server, a team box, a
shared research host. Do not use it as a public service. There is one index, no per-user
partitions, no single sign-on and no mutual TLS (see "The shared index").

## Setting it up

Team mode is configured in the `[team]` section of `furrowly.toml`. The file is read once when
the core starts, so every change needs a restart (`furrowly serve` or `furrowly api`).

```toml
[team]
bind = "0.0.0.0:47616"
tls_cert = "/etc/furrowly/team.pem"      # PEM certificate chain
tls_key = "/etc/furrowly/team.key"       # PEM private key
public_hosts = ["team.example"]          # names clients use
```

- `bind`: where the team listener listens. Unset means no team listener. The port in the
  example is only an example.
- `tls_cert`, `tls_key`: set both or neither. The key file must be private: on Unix the
  listener refuses to start if group or others can read or write it (`chmod 600`). On Windows
  the file mode is not checked; protect the file with its ACL.
- `public_hosts`: the `Host` names the listener accepts, as `host` or `host:port` (no scheme,
  no path). An entry without a port also matches with the bind port. A request with another
  `Host` gets 421.

Rules, checked at start:

- A `bind` that is not loopback needs `tls_cert`, `tls_key` and a non-empty `public_hosts`.
- Plaintext is allowed only for a loopback `bind` without a certificate (for a reverse proxy on
  the same machine, below). A loopback `bind` without `public_hosts` answers only to
  `127.0.0.1`, `localhost` and `[::1]`.
- TLS is 1.2 and 1.3 with the rustls defaults and ALPN `http/1.1`.

With `team.bind` set, `furrowly serve` does not exit when idle while the listener runs.

Create a key, then give it to the person or agent:

```sh
furrowly team key add alice --scope search
furrowly team key add ci --scope index --rate 120
furrowly team status
```

`key add` prints the key once. It is not stored (only a hash is) and cannot be shown again; if it
is lost, revoke it and create another. The key is the only secret `furrowly team` ever prints:
`key list`, `audit` and `status` never show one. Pass the key to clients in a secret store or an
environment variable, not on a command line that ends up in shell history.

## Certificates

The listener needs a certificate that clients trust, for a name in `public_hosts`.

- A LAN: [mkcert](https://github.com/FiloSottile/mkcert) creates a local certificate authority
  and certificates for names such as `team.lan` or an IP address. Install its root certificate on
  each client machine, then `mkcert team.lan 192.168.1.20` writes a certificate and key to use as
  `tls_cert` and `tls_key`.
- A real domain: take a Let's Encrypt certificate from an ACME client you already run (certbot,
  acme.sh, lego) and point `tls_cert` at the full chain and `tls_key` at the private key.
  Furrowly does not renew certificates and does not reload them while running: renew with your
  ACME client, then restart the core.
- Self-signed certificates work, but every client must be told to trust that certificate.
  Clients that skip verification expose their keys to anyone who can intercept the connection.

## Firewall

Open the `bind` port only to the networks that need it. The listener is meant to be reachable
from a LAN or a VPN; if it is reachable from the internet it will see scans, and the per-peer
failure window (below) is the only brake on guessing.

## A reverse proxy instead

A reverse proxy on the same machine can terminate TLS, so Furrowly stays on loopback without a
certificate:

```toml
[team]
bind = "127.0.0.1:47616"
public_hosts = ["team.example"]
```

```
team.example {
    reverse_proxy 127.0.0.1:47616
}
```

Caddy gets and renews the certificate itself and passes the original `Host` header through, so
`public_hosts` must hold the public name.

Behind a proxy every client reaches Furrowly from `127.0.0.1`. Two limits are therefore shared
by the whole team, and the proxy's own limits matter:

- The per-peer failure window (10 failed authentications in 60 seconds from one address, then
  429 for 300 seconds) only throttles requests that fail authentication. A request with a valid
  key is always served, even while its address is blocked; one client's bad keys cannot lock the
  others out. The block does not slow down guessing from many clients, so apply rate limits at
  the proxy.
- The cap of 32 simultaneous connections per peer address applies to the proxy's address. The
  listener as a whole accepts at most 256 connections. Tune the proxy's connection pooling and
  limits to match.

The audit log records the proxy's address as the peer.

## Clients

Keys go in `Authorization: Bearer <key>`. Tavily clients may also send the key as `api_key` in
the request body. The local API token is refused on this listener.

**firecrawl-py** (the `api_url` argument sets the server):

```python
from firecrawl import Firecrawl

app = Firecrawl(api_key="fwk_...", api_url="https://team.example:47616")
print(app.scrape("https://example.com").markdown)
```

**tavily-python** (`api_base_url` sets the prefix for all endpoints; the SDK posts to `/search`
and `/extract`, which this listener serves):

```python
from tavily import TavilyClient

client = TavilyClient(api_key="fwk_...", api_base_url="https://team.example:47616")
print(client.search("rust async runtimes"))
```

**curl or any HTTP client**, including agents that cannot speak MCP. Each tool is a `POST` of its
arguments as JSON; `GET /api/v1/tools` lists the tools the key's scope allows:

```sh
curl -sS https://team.example:47616/api/v1/tools/web_search \
  -H "Authorization: Bearer $FURROWLY_TEAM_KEY" \
  -H "Content-Type: application/json" \
  -d '{"query": "rust async runtimes", "limit": 5}'
```

Page text in responses is untrusted content from the web; treat it as data. Tool responses that
carry it have the header `x-furrowly-content: untrusted`.

## What each key can reach

| Route or tool | Scope needed |
| --- | --- |
| `GET /api/v1/ping` | none |
| `GET /api/v1/tools` | `search` (lists only the tools the key's scope allows) |
| Tools `web_search`, `search_local_index`, `search_passages`, `search_docs`, `map_site`, `find_similar`, `page_changes`, `related_pages`, `research`, `index_status`, `index_inspect`, `monitor_list`, `monitor_log`, `dataset_get` | `search` |
| Tools `fetch_page`, `extract` | `search` (pages are not stored); `index` to store |
| Tavily `POST /search`, `POST /extract` | `search` |
| Firecrawl `POST /v2/scrape`, `/v2/map`, `/v1/scrape`, `/v1/map` | `search` (pages are not stored); `index` to store |
| Tools `index_url`, `index_docs`, `monitor_add`, `monitor_remove`, `monitor_check`, `dataset_start`, `dataset_cancel` | `index` |
| Firecrawl crawl, batch scrape and extract jobs: `POST` to start, `GET` to read, `DELETE` to cancel, under `/v2/crawl`, `/v2/batch/scrape`, `/v2/extract` and `/v1/crawl` | `index` |

`admin` includes everything `index` allows. It adds visibility, not routes: an `admin` key sees
every key's jobs, datasets and monitors (see "Ownership").

Everything else is answered 404 on the team listener, as if it did not exist.
`POST /api/v1/index` is not mounted, so adding a page to the index goes through the `index_url`
tool. An unknown path needs a key first and is then answered 404.

Remote callers cannot use:

- admin routes (`/api/v1/admin/...`): keys and the audit log are managed with the `furrowly team`
  commands on the machine itself;
- the `browser_*` tools;
- imports, history, feedback, settings and cache management;
- the HTML pages (`/`, `/search`, `/read`, `/feedback`, `/suggest`, `/opensearch.xml`,
  `/static/...`) and the form routes such as `POST /api/v1/visit`;
- the local API token.

Settings are restart-only: the core reads its configuration once at start, and nothing on the
team listener can change it.

## Scopes and cost

- A `search` key never stores pages. Scrape, fetch and extract run with indexing switched off for
  it, and an Advanced answer (`include_answer: "advanced"` on Tavily `/search`) does not index the
  pages it fetches. Only `index` and `admin` keys add to the shared index.
- Rate limits are per key. `search`-scope calls are limited to 60 a minute with bursts of 20; the
  key's `--rate` replaces the 60 (the burst is 20 or the rate, whichever is smaller). `index`-scope
  calls that start or change something are limited to 20 a minute with bursts of 5. A key can
  have 4 requests in flight. A request over a limit gets 429 with `Retry-After`.
- A Tavily `/search` with an Advanced answer fetches pages and calls the language model, so it
  uses the index bucket, not the search bucket.
- Polling a job (`GET` on a job or its errors) needs `index` scope but costs a search token, and
  only a failed poll is audited, so a polling loop does not use up the index bucket or the log.
- The whole listener serves at most 16 requests at once; further ones get 503.

## Ownership

Jobs, datasets and monitors belong to the key that created them. A `search` or `index` key sees,
reads, cancels and removes only its own; asking for another key's gets 404. `admin` keys and the
local user see all. Each remote key is capped at 5 active jobs and 50 monitors.

Firecrawl responses carry job links: the `url` of a started job and the `next` link of a status
response point at the loopback port (`http://127.0.0.1:<port>/v2/...`), which a remote client
cannot reach. This is a known limitation. Remote clients must use the job ids against
`https://team.example:47616`, not the links in the response.

## The shared index

The index is shared: every key can search everything indexed by any key, including pages an
`index` key added from private or internal sites it can reach, and everything the local user
indexed or imported before team mode was switched on. Scopes control who may write to the index,
not who may read it. Do not enable team mode on an index that holds anything you would not show
to every key holder. Ownership separates jobs, datasets and monitors, not pages.

## The audit log

The listener writes a row for every `index` or `admin` call that changes something and for every
refused request (401, 403, 404 and 429). A row holds the time, key id, peer address, method, the
matched route template, the tool name (only for real tools), the host of the request's `url`
(when it has one) and the status. It never holds request bodies, query text, full URLs or keys.
Rows older than 90 days are deleted, once a day.

Refusals from clients without a valid key are written at a limited rate; a summary row
(status 0, route `N refusals suppressed`) counts the ones skipped, once a minute.

```sh
furrowly team audit                  # the last day
furrowly team audit --since 7d       # 30m, 24h, 7d
furrowly team audit --json
```

Without `--since`, `audit` shows the last day. It shows at most the first 1000 entries of the
window, oldest first; narrow `--since` for the rest.

## Managing keys

```sh
furrowly team key list               # id, name, scope, rate, created, last used, revoked
furrowly team key revoke <id>
furrowly team status                 # bind, TLS, certificate path, public hosts, key count
```

`team status` reads the configuration file. It cannot know whether a core is running the
listener, so it reports the bind address as "configured". To check, request
`GET /api/v1/ping` on it.

A revoked key stops working at its next request.
