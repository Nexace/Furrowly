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
`public_hosts` must hold the public name. Clients then use `https://team.example` (port 443, no
`:47616`); the `:47616` URLs in the client examples below are for a direct TLS listener.

Behind a proxy every client reaches Furrowly from `127.0.0.1`. Two limits are therefore shared
by the whole team, and the proxy's own limits matter:

- The per-peer failure window (10 failures in 60 seconds from one peer, then 429 for 300
  seconds) only throttles requests that fail authentication. A peer is an IPv4 address or an
  IPv6 /64. Failures are bad or missing keys, and also requests refused for a cross-origin
  `Origin` (403). A request with a valid key is always served, even while its peer is blocked;
  one client's bad keys cannot lock the others out. The block does not slow down guessing from many clients, so apply rate limits at
  the proxy.
- The cap of 32 simultaneous connections per peer (the same IPv4 address or IPv6 /64) applies to
  the proxy's address. The
  listener as a whole accepts at most 256 connections. Tune the proxy's connection pooling and
  limits to match.

The audit log records the proxy's address as the peer.

## Clients

Keys go in `Authorization: Bearer <key>`. Tavily clients may also send the key as `api_key` in
the request body; without an `Authorization` header such a body may be at most 16 KiB (more gets
413 and counts as a failed sign-in). The local API token is refused on this listener with the
same 401 as any bad key.

The examples use a direct TLS listener on port 47616. Behind a proxy, drop the port
(`https://team.example`).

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
| `GET /api/v1/ping` | none (answers `{"status":"ok"}`, without the version) |
| `GET /api/v1/tools` | `search` (lists only the tools the key's scope allows) |
| Tools `web_search`, `search_local_index`, `search_passages`, `search_docs`, `map_site`, `find_similar`, `page_changes`, `related_pages`, `research`, `index_status`, `index_inspect`, `monitor_list`, `monitor_log`, `dataset_get` | `search` (`search_docs` without `project_dir`, which is refused with 400; `index_inspect` without `last_accessed` and `access_count`; without a URL, `index_inspect` and `page_changes` leave out blocked and excluded hosts and `index_inspect` drops `rule`; `map_site` leaves them out for every caller and refuses a start URL on one) |
| Tools `fetch_page`, `extract` | `search` (pages are not stored); `index` to store |
| Tavily `POST /search`, `POST /extract` | `search` |
| Firecrawl `POST /v2/scrape`, `/v2/map`, `/v1/scrape`, `/v1/map` | `search` (pages are not stored); `index` to store. A `profile`, `actions` or a screenshot is refused with 400. The map routes leave out blocked and excluded hosts and refuse a start URL on one (400, generic policy text) |
| Tools `index_url`, `index_docs`, `monitor_add`, `monitor_remove`, `monitor_check`, `dataset_start`, `dataset_cancel` | `index` |
| Firecrawl jobs: `POST /v2/crawl`, `/v2/batch/scrape`, `/v2/extract` to start; `GET /v2/crawl/{id}`, `/v2/batch/scrape/{id}`, `/v2/extract/{id}` to read; `GET .../errors` for crawl and batch scrape; `DELETE` on a crawl or batch scrape to cancel (`/v2/extract/{id}` has no `DELETE`) | `index` |
| Firecrawl v1 crawl: `POST /v1/crawl`, `GET` and `DELETE /v1/crawl/{id}`, `GET /v1/crawl/{id}/errors` | `index` (job links in v1 responses are rewritten to `/v1`) |

`admin` includes everything `index` allows. It adds visibility, not routes: an `admin` key sees
every key's jobs, datasets and monitors (see "Ownership").

Everything else is answered 404 on the team listener, as if it did not exist, but only after
authentication: a request without a valid key gets 401 first, whatever the path. Before that,
a `Host` not in `public_hosts` gets 421 and `OPTIONS` gets 405 (not audited). When the listener is
already serving 16 requests, a request with a valid key gets 503 (not audited).
`POST /api/v1/index` is not mounted, so adding a page to the index goes through the `index_url`
tool.

Remote callers cannot use:

- admin routes (`/api/v1/admin/...`): keys and the audit log are managed with the `furrowly team`
  commands on the machine itself;
- the `browser_*` tools, or the browser in any other way: a `profile`, `actions` or a
  screenshot in scrape options (Firecrawl scrape, crawl and batch jobs) or `fetch_page` is
  refused with one 400 (`profile, actions and screenshots are not available on the team
  listener`), whatever profile it names, and every fetch a remote key causes runs with
  `render: never`, whatever it asked: a page that needs JavaScript comes back unrendered;
- `search_docs` with `project_dir` (a path on the machine itself);
- imports, history, feedback, settings and cache management;
- the HTML pages (`/`, `/search`, `/read`, `/feedback`, `/suggest`, `/opensearch.xml`,
  `/static/...`) and the form routes such as `POST /api/v1/visit`;
- the local API token.

Settings are restart-only: the core reads its configuration once at start, and nothing on the
team listener can change it.

## Scopes and cost

- A `search` key never stores pages. Scrape, fetch and extract run with indexing switched off for
  it, and an Advanced answer (`include_answer: "advanced"` on Tavily `/search` or `web_search`)
  does not index the pages it fetches. Only `index` and `admin` keys add to the shared index.
- Rate limits are per key. `search`-scope calls are limited to 60 a minute with bursts of 20; the
  key's `--rate` replaces the 60 (the burst is 20 or the rate, whichever is smaller). `index`-scope
  calls that start or change something are limited to 20 a minute with bursts of 5. A key can
  have 4 requests in flight. A request over a limit gets 429 with `Retry-After`.
- Calls that use the language model use the index bucket, not the search bucket: `research`,
  `extract`, `web_search` and Tavily `/search` with `include_answer: "advanced"`, and Firecrawl
  scrapes with the `json` format (v1 also `extract`). The cost is charged when the call is
  admitted, even if it then fails.
- Searches by a `search` key do not change the shared ranking and eviction signals: they do not
  refresh `last_accessed`, count an access, or queue results for the crawler.
- Polling a job (`GET` on a job or its errors) needs `index` scope but costs a search token, and
  only a failed poll is audited, so a polling loop does not use up the index bucket or the log.
- The whole listener serves at most 16 requests at once; further ones get 503.

## Ownership

Jobs, datasets and monitors belong to the key that created them. A `search` or `index` key sees,
reads, cancels and removes only its own; asking for another key's gets 404. `admin` keys and the
local user see all. A remote key's dataset and monitor results are private to it.

Limits on remote keys:

- At most 5 active jobs per key, and 15 together across all remote keys.
- At most 50 monitors per key, and 150 together across all remote keys (429 past either).
- Webhook targets given by a remote key must be public addresses. Private, loopback and
  operator-allow-listed (`api.webhook_allow_local`) addresses are refused; only the local user
  can use those.

Job links in Firecrawl responses (the `url` of a started job and the `next` link of a status
response) use the `Host` of the request on the team listener, so a remote client can follow
them.

## The shared index

The index is shared: every key can search everything indexed by any key, including pages an
`index` key added from private or internal sites it can reach, and everything the local user
indexed or imported before team mode was switched on. Scopes control who may write to the index,
not who may read it. Do not enable team mode on an index that holds anything you would not show
to every key holder. Ownership separates jobs, datasets and monitors, not pages.

## The audit log

The listener writes a row for every call that needs `index` or `admin` scope and for every
refused request: 401, 403, 404 and 429, and requests whose body was rejected. A row holds the
time, key id, peer address, method, the matched route template, the tool name (only for real
tools), the host of the request's `url` (when it has one) and the status. It never holds request
bodies, query text, full URLs or keys. Rows older than 90 days are deleted, once a day, and the
log keeps at most the newest 200,000 rows (trimmed daily, and as rows are written once it passes
250,000).

Refusals from clients without a valid key are written at a limited rate; a summary row
(status 0, route `N refusals suppressed`) counts the ones skipped, once a minute. A key's 404s
and 429s are each written at most once every 10 seconds. When the local API token is presented,
the row's route ends with ` (local API token)`; the client only sees the usual 401.

```sh
furrowly team audit                  # the last day
furrowly team audit --since 7d       # 30m, 24h, 7d
furrowly team audit --json
```

Without `--since`, `audit` shows the last day. It shows the newest 1000 entries of the window at
most, oldest first, and says so in its first line; older entries of a busy window are not shown.

### Known limits

Storing a page is not always an audited call. `fetch_page`, `extract`, Firecrawl scrape and
Tavily `/extract` are `search`-scope routes. When an `index`-scope key calls them and the page is
stored, no audit row is written. Those calls are rate-limited and the key's last-used time is
recorded (`team key list`), but the log cannot tell you which pages such a key added. Calls that
need `index` scope (`index_url`, crawl and batch jobs, and so on) are audited. Also not audited:
`OPTIONS` (405), 421 for a wrong `Host`, 503 when the listener is full, a successful job poll,
a key's repeated 404s or 429s within 10 seconds, and refusals the audit budget skipped (see the
summary row).

## Managing keys

```sh
furrowly team key list               # id, name, scope, rate, created, last used, revoked
furrowly team key revoke <id>
furrowly team status                 # bind, TLS, certificate path, public hosts, key count
```

`team status` reads the configuration file. It cannot know whether a core is running the
listener, so it reports the bind address as "configured". To check, request
`GET /api/v1/ping` on it.

A revoked key stops working at its next request. Revoking also disables the key's monitors and
cancels its queued and running jobs and datasets in the same step, and neither runner picks up
work of a revoked key again.

A backup holds the key rows as they were when it was made. `furrowly restore` carries revocations
over: before the restored copy moves in, under the lock it holds on the index it replaces, it
revokes again every key that was revoked in that index, revokes keys that index did not have, and
keeps an earlier expiry, so the restored index is never in place with such a key live. When there was no previous index, it
revokes nothing and prints a warning; when the previous index could not be read or updated, restore
stops with nothing changed. It always prints the ids of the keys that work afterwards. Restore also
resumes the backup's jobs and monitors at the next start and may resend webhooks (see
[backup-and-recovery.md](backup-and-recovery.md)).

The commands open the index database directly. If a running core holds it, they wait up to 5
seconds; `key add` and `key revoke` can then fail with "could not open the index store (is another
process holding it?)" while a core is writing heavily. Run the command again. `team status` still
prints the configuration and then shows `keys: unavailable`.
