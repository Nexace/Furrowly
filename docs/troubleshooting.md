# Troubleshooting

Each entry gives the message Furrowly prints (exact text, as of this version), what it means and what to do. Messages that begin `notice:` appear before the results of a search; the apps show the same text.

To try any command safely, point Furrowly at scratch folders so it does not touch your real index:

```sh
export FURROWLY_DATA_DIR=$(mktemp -d)
export FURROWLY_CONFIG_DIR=$(mktemp -d)
```

(On Windows PowerShell: `$env:FURROWLY_DATA_DIR = (New-Item -ItemType Directory -Path (Join-Path $env:TEMP ([guid]::NewGuid()))).FullName`, and the same for `FURROWLY_CONFIG_DIR`.)

## I have not set up search

```
notice: No search provider configured; showing local results. Configure one under [[providers]] in furrowly.toml (searxng, tavily or brave), or use --mode local.
```

Live and default searches need a search provider, and none is set up out of the box. Add one (the quickest is Tavily's free plan) with [providers.md](providers.md), or search only what you have saved with `furrowly search "words" --mode local`. Nothing is wrong; this is how a fresh install behaves.

## My search finds nothing

```
No results

0 local matches · index 0 pages · newest n/a
```

`index 0 pages` means the index is empty: Furrowly only searches pages it has read. Add some:

```sh
furrowly fetch https://example.com      # read a page and save it
furrowly index https://example.com/docs # save a page without printing it
furrowly import file bookmarks.html     # or import bookmarks
```

Then try again with `--mode local`. If the index has pages but a search still finds nothing, use fewer or different words, or set up a provider to search the web too.

## I am offline

```
notice: SearXNG: network error
notice: Offline: showing cached results only.
```

The provider could not be reached (the name is whichever provider you configured). Furrowly shows what is in the local index and marks the answer offline. Check your connection, or, for SearXNG, that your instance is running at the `base_url` in `furrowly.toml`. `--mode offline` skips the network on purpose and prints no notice.

Fetching a page while offline prints:

```
furrowly: fetch error: network error
```

## The provider says my key is wrong

```
notice: Tavily: provider not configured
```

(or `Brave:`, or `Marginalia:`.) The provider answered "unauthorized" or "forbidden", so the key is missing, mistyped, expired or for a different service. Furrowly trims spaces and line breaks from a pasted key, so look for a missing character or a key from another provider. Fix `api_key` in `furrowly.toml`, then search again. For SearXNG the same `provider not configured` message usually means something else (see the table below): with the JSON format disabled, a SearXNG instance answers 403 and Furrowly prints `SearXNG: provider not configured`. That is not a key problem — SearXNG has no `api_key` to fix. Other messages you may see from a provider:

| Message | Meaning |
| --- | --- |
| `Tavily: rate limited, retry after 60s` (shown as a duration) | You used up the plan's allowance or went too fast. Wait, or use a second provider. |
| `Tavily: HTTP status 500` | The provider had a problem. Try again later. |
| `SearXNG: provider not configured` | Your instance answered 403, most likely because the JSON output format is disabled. Add `json` to `search.formats` in the SearXNG `settings.yml` (the default list is only `html`), then restart the instance (see [providers.md](providers.md)). Do not fix this by changing `api_key` — SearXNG needs no key, and the 403 is about the format, not a key. |

When one provider fails, Furrowly tries the next one in your list.

## A site is blocked or refuses me

| Message | Meaning and what to do |
| --- | --- |
| `not indexed: robots.txt` (from `fetch`) or `skipped: robots.txt` (from `index`) | The site's `robots.txt` asks automated tools not to save this page. Furrowly respects it. For `fetch`, the page text is still printed; it is just not stored. |
| `furrowly: fetch error: HTTP status 403` | The site refused the request. Furrowly does not try to get around this. Try another source. Some sites need a signed-in browser; Furrowly does not sign in for you. |
| `furrowly: fetch error: HTTP status 404` | The address is wrong or the page is gone. |
| `furrowly: fetch error: blocked: the host is a private or reserved address` | Furrowly refuses to fetch addresses on your own machine or network (`localhost`, `192.168.x.x`, and so on) so a web page cannot use it to reach them. |
| `furrowly: refused: the URL carries credentials` (from `fetch`) or `skipped: the URL carries credentials` (from `index`) | The address contains a user name and password. Remove them. The `skipped: ...` wording is for `index` only. |
| `furrowly: fetch error: unsupported content type` | The address is an image, video or other file Furrowly cannot read. It reads web pages, plain text, PDFs and Word, Excel and PowerPoint files (`.docx`, `.xlsx`, `.pptx`). |
| `furrowly: fetch error: rate limited` | The site asked for fewer requests. Wait and try again. |
| `furrowly: fetch error: request timed out` | The site was too slow. Try again. |
| `furrowly: invalid URL: ...` | The address is not complete. Start it with `https://`. |

## A page is too big

```
furrowly: fetch error: response body exceeds the size limit
```

Furrowly reads at most 5 MiB of a web page, 20 MiB of a PDF or Office file and 10 MiB of a feed. Larger files are refused rather than cut. There is no setting to raise the limit. For a long document, look for a printable or per-chapter version of the page. A spreadsheet or presentation that is small enough but has very many rows or slides is cut, with a notice saying so.

## The index is full

`furrowly status` shows how much of the budget you have used:

```
0 MB used, 500 MB budget
```

When the index goes over `storage_budget_bytes` (500 MB by default), Furrowly deletes the least useful pages until it fits again. Pinned pages (`furrowly pin <url>`) are never deleted. If you want to keep more, raise `storage_budget_bytes` in `furrowly.toml` (the minimum is 50 MB; a lower value is refused with `invalid configuration: storage_budget_bytes must be at least 50000000, got ...`). If pinned pages alone are over the budget, unpin some or raise the budget. While over budget, background jobs such as datasets are refused with:

```
the index or the stored job results are over their storage budget; jobs are refused
```

## A model or its worker is missing

The local reranker and semantic search are optional. Each needs two things: a small helper program, `furrowly-rerank`, which comes next to `furrowly` in release downloads, and a model file that you download yourself.

```
furrowly: the furrowly-rerank worker is not installed next to furrowly (release downloads include it); on a source build run: cargo build --release -p furrowly-rerank
```

The helper program is missing. If you installed a release, reinstall it (the helper is in the same folder as `furrowly`; on a Mac it works on Apple Silicon only). If you built from source, run the `cargo build` command in the message. `furrowly models list` shows `furrowly-rerank worker: missing` or present.

```
notice: semantic search unavailable (embedding model not installed; run: furrowly models install minilm-l6-embed-int8); keyword results only
Reranker enabled but model not installed; run: furrowly models install minilm-l6-int8
```

You turned the feature on but have not downloaded the model. Run the command in the message. It asks before downloading (about 24 MB each, from `huggingface.co`) and checks the file. In a script, add `--yes`. Until then, search keeps working with keyword ranking. To switch the feature off, remove `[rerank] enabled = true` or `[semantic] enabled = true` from `furrowly.toml`.

If the helper crashes repeatedly it is turned off until the core restarts and you will see `Reranker unavailable (...); showing keyword ranking.` Results are still correct, just not reordered.

## `furrowly.toml` will not load

```
furrowly: failed to parse config file /path/furrowly.toml: TOML parse error at line 1, column 13
```

There is a typing mistake in the file at the line shown, often a missing bracket or quote. Fix it or move the file aside; Furrowly then uses defaults. Furrowly only reads the file when it starts, so restart `furrowly serve` after a fix.

## The index may be damaged

Run `furrowly doctor` (add `--deep` for the full check). It is read-only and says what is wrong and what to do; exit code 2 means damage. Restore a backup with `furrowly restore <file>`, or see [backup-and-recovery.md](backup-and-recovery.md) for every step and exit code.

## A background job says `interrupted` or failed after a restart

`furrowly jobs status <id>` shows the state and how many times a crash interrupted the job (`recoveries: 1 of 3`). A clean stop of the core (Ctrl-C, SIGTERM or SIGHUP to `furrowly serve`) is not counted.

- `interrupted`: the core stopped while the job ran. It resumes by itself the next time a core runs (`furrowly serve` or an app) and only fetches the pages it had not finished. Nothing to do.
- `failed` with `interrupted: exceeded 3 recoveries`: the core crashed or was killed while the job ran, more than three times. The pages it finished stay in the index, and search still finds them. The job's results stay readable for 24 hours, then the failed job is deleted. A new job does not resume the failed one: it fetches its pages again.
- `failed` with `expired`: it was still `queued` or `interrupted` 7 days after it was created, because no core ran it to the end in that time. Clean stops do not count as crashes, but they do not stop this clock.

See [backup-and-recovery.md](backup-and-recovery.md#background-jobs-after-a-restart) for every state and what is guaranteed.

## Doctor, logs and support diagnostics

Run doctor for a healthy baseline, when results or background jobs look suspicious, or when the index or a feature stops working. It checks without repairing anything and does not use the network unless you request it.

```sh
furrowly doctor                        # readable report
furrowly doctor --json                 # JSON report
furrowly doctor --deep                 # deeper index and foreign-key checks
furrowly doctor --network              # also probe providers over the network
furrowly doctor --export diagnostics.json  # write a local support file
```

Each check has a name, status, reason and `next_step`. Exit code **0** means OK, **1** degraded, **2** failed and **3** doctor could not run. `SKIPPED` means a check was not applicable or not run. `UNTESTED` means it was not probed: for example, a provider without `--network`, breaker state when no core answers, or a browser not probed. It is deliberately not green and does not change the exit code.

| Check | What it tells you |
|---|---|
| `schema_version`, `integrity` | Whether the index schema matches and the database is sound. |
| `index_counts`, `fts_consistency` | Stored index counts and whether full-text rows match passages. |
| `foreign_keys` | Foreign-key problems, checked with `--deep`. |
| `passages_have_documents`, `vectors_have_documents`, `links_have_documents` | Whether passages, vectors and links refer to documents. |
| `jobs_have_runner`, `core_socket` | Whether running jobs have a runner and the core socket answers. |
| `vector_backlog` | Standing and backlog of vectors when semantic search is enabled; `UNTESTED` on an index older than schema 9 until it is upgraded. |
| `job_queue` | Counts of queued jobs. |
| `storage_budget` | Index bytes compared with the storage budget. |
| `providers` | Configured provider names and details, never keys. `DEGRADED` when Brave or Tavily has no key. |
| `provider_probe` | Provider probe results, only with `--network`. |
| `provider_breaker` | Breaker state from a running core, or `UNTESTED` when none answers. |
| `models_workers` | Installed embedding and reranker models and the model worker binary (needed by both), when either is enabled. |
| `browser` | Whether a Chromium-family browser was found. `DEGRADED` if `browser.executable` points at nothing, `SKIPPED` if none is installed, `UNTESTED` if not probed. |

Structured logs are in `<data_dir>/logs/furrowly.jsonl`, one JSON object per line, with `ts`, `event_id`, `event` and event fields. Two events are written: `search` (latency) and `scrape` (outcome, cache hit, latency and the page's **host only**, never its path or query). `event_id` is unique per line; it is **not** a request or job correlation id, and nothing links a search or scrape to the job or request behind it (not built). At 5 MiB the file rotates to `furrowly.jsonl.1`; one backup is kept, for about 10 MiB total, and counters rebuilt from the log start over at each rotation. Keys whose name contains `key`, `token`, `secret`, `password`, `auth`, `cookie` or `session`, `Authorization` values, and URL userinfo, query and fragment are redacted, and bodies are never logged. This is pattern matching on a best-effort log, not a guarantee: read an export before you share it. The log is not touched by `forget`; see [privacy.md](privacy.md).

Doctor shows a counters summary and includes `counters` in JSON. Counters cover cache hits, misses and hit ratio; scrape outcomes by status (`scrape_outcomes`, `success` and `unchanged` included); budget exhaustion; and search and scrape latency buckets (1, 5, 10, 25, 50, 100, 500 and 1000 ms, plus overflow). They count only scrapes made through the core (`scrape`, `fetch_page` and the like); the background crawler, refresh and `index` paths are not counted. `retries` and `queue_depth` are measured only by a running core (`source: in_process`); counters rebuilt from the log (`source: log`) show them as `null` / "not recorded", never as 0. Model loads and unloads are not measured at all. `furrowly status --json` also exposes `counters` and `provider_breakers` when a core answers; otherwise counters are aggregated from logs.

The export contains the doctor report, redacted config summary, counters and the last 200 redacted structured-log lines. It creates one local JSON file with mode 0600, refuses to overwrite an existing file (exit 3) and sends nothing anywhere. Your home directory shows as `~`. There is no separate preview step: the file is the preview, so open it and read it before sharing. Redaction is not a substitute for your review.

### Support workflow

1. Run `furrowly doctor` and read each `next_step`. Use `--deep` or opt in to `--network` when needed.
2. Run `furrowly doctor --export diagnostics.json`, choosing a new file name if it already exists.
3. Open the file yourself and search for anything you recognize or do not want to share. Remove sensitive details before sharing.
4. Share only that reviewed file. Never share `furrowly.toml`, the database or raw `logs/furrowly.jsonl`.
5. See [known-issues.md](known-issues.md) for limitations, [backup-and-recovery.md](backup-and-recovery.md) for damage and repair, and [security.md](security.md#logging-redaction-and-retention) for logging, redaction and retention.

## The background crawl

`furrowly service install` sets up a repeating background crawl; `furrowly service status` says whether it is loaded and `furrowly service uninstall` removes it. That scheduled job is not the only background crawl: `furrowly serve` (started by the apps) also crawls every `crawl.background_interval_mins` while it runs, whether or not you installed the service.

- **macOS:** a launchd agent named `dev.furrowly.crawl`, with its plist in `~/Library/LaunchAgents`. Its output goes to `logs/crawl.log` in the data folder. `furrowly service status` prints `launchd job dev.furrowly.crawl is not loaded (...)` when it is off. The first time you open the app, macOS may refuse it because it is not signed with an Apple Developer ID. On macOS 15 and later, after you have tried to open it once, go to System Settings > Privacy & Security > Open Anyway and click Open Anyway for Furrowly (see [install.md](install.md)).
- **Linux:** a systemd user timer, `furrowly-crawl.timer`, with units in `~/.config/systemd/user`. If `systemctl --user` fails, you may be in a session without a user systemd (some containers and SSH sessions). Check with `systemctl --user status furrowly-crawl.timer` and `journalctl --user -u furrowly-crawl.service`. To keep it running when you are logged out, use `loginctl enable-linger $USER`. The installer also sets up a socket unit, `furrowly-core.socket`, that starts the core when the apps connect.
- **Windows:** a Task Scheduler task named `Furrowly\Crawl`, run on the crawl interval (every 30 minutes by default, `crawl.background_interval_mins`) through `conhost.exe --headless` so no console window appears. Open Task Scheduler to see its last result. Windows may show a SmartScreen warning the first time you run an unsigned installer: choose **More info**, then **Run anyway**, after checking the download as described in [install.md](install.md).

A crawl fetches pages you queued, domains you approved with `furrowly index --domain`, and feeds you followed — and more. Every crawl re-queues due pages (up to 500 per run), so every indexed page is re-fetched in the background about weekly (the first interval is 7 days), including pages saved by a one-off `furrowly fetch` or the browser extension. A crawl can therefore still fetch pages even if you have not queued, approved or followed anything new.

## The app cannot reach the core

The apps talk to a local process started with `furrowly serve`. If an app says it cannot connect, run `furrowly serve --detach` in a terminal; it returns once the core answers. If it prints that a path is over 100 bytes, set `FURROWLY_SOCKET` to a shorter absolute path. The core stops by itself when it has been idle.

## The browser pages ask me to sign in

The pages at `http://127.0.0.1:47615/` show your searches and saved pages, so each browser signs in once. Paste the token that `furrowly api token` prints. The macOS app and the Windows and Linux desktop app can also reveal, copy and rotate that token in Settings. After `furrowly api token --rotate` or a rotate in Settings, sign in again. Links from other sites to these pages show the sign-in page, because the cookie is not sent across sites; open the page from the address bar instead. If address-bar suggestions from Furrowly stop appearing, your browser does not send the cookie with suggestion requests; searching still works.

## A named browser profile will not open on Windows

> named browser profiles are disabled on Windows because DevTools would listen on a local port; set browser.allow_devtools_port = true to allow it (any program on this PC could then control the browser)

Set `browser.allow_devtools_port = true` in `furrowly.toml` and restart the core to opt in. Any local program or user can then control the browser through its loopback DevTools port. Alternatively, use an unnamed profile or headful login without opting in.

## Still stuck

Run the command that fails with `--help`, and check the matching section of [configuration.md](configuration.md). If you report a bug, leave out API keys and the contents of `credentials.toml` and `furrowly.toml`.
