# D1 report: SearXNG redirect guard (R26 gap)

Branch `phase-8-d1` (from `phase-8` at bb85e94). Commits: 73f180e (fix + tests + docs), 9f95301 (rustfmt), plus this report.

## What changed

- `crates/furrowly-core/src/provider/searxng.rs`
  - `trusted_client()` now uses `redirect::Policy::custom`: a hop is followed only when its origin (scheme, host, port, via `Url::origin`) equals the origin of the first request in the chain, which is `endpoint(base_url, "search")`, i.e. the configured base's origin; at most `MAX_REDIRECTS` (5) hops, as before. Anything else is `attempt.error(...)`, so the hop is never sent. Also `.referer(false)`.
  - `search_with` maps a reqwest redirect error (`is_redirect()`, which covers both a refused origin and the hop limit) to `ProviderError::Network(REDIRECT_REFUSED)`, a fixed text with no URL or query (reqwest's own message carries the URL with `q=`). `Network` classifies as `ProviderOutcome::Outage`, so the breaker counts it like any other outage and the chain falls through to the next provider.
  - New `pub(crate)` consts `MAX_REDIRECTS`, `REDIRECT_REFUSED`.
- `docs/security.md`: R26 sentence (line 86), the Redirects bullet, and the residual-risk line about SearXNG now describe same-origin-only redirects.
- No dependency, Cargo, contract, apps/ changes.

### Decision: same-origin hops vs following none
Same-origin is the smallest change that stays safe and does not break real setups: SearXNG behind a reverse proxy commonly answers `/search` with a same-host 301/302 (trailing slash, `/searxng/` prefix). Following none would turn those into errors. The origin check alone closes the gap: a cross-host, private/metadata, scheme-change or port-change hop is refused before any request. The first URL stays trusted user config (R26 unchanged).

## Tests (written first; 5 of the 6 searxng tests were red against the old `limited(5)` policy)
In `provider::searxng::tests`, all using the production `trusted_client()`:
- `same_origin_redirect_is_followed` (302 to `/moved`, results parsed, both mocks hit once)
- `cross_host_redirect_is_refused_before_any_request` (target mock got 0 requests, base 1)
- `same_port_other_host_name_is_refused` (base `localhost:P`, hop to `127.0.0.1:P`; `/stolen` mock `.expect(0)`)
- `private_address_redirect_is_refused` (hop to 169.254.169.254, fixed error, base hit once)
- `scheme_change_redirect_is_refused` (http to https same host/port)
- `same_origin_redirect_loop_stops_at_the_hop_limit` (exactly 1 + 5 requests, fixed error)
In `provider::tests`: `searxng_cross_origin_redirect_is_an_outage_and_falls_through` (chain records `("searxng", Outage)`, the error text has no URL, the next provider answers, target got 0 requests).

## Commands run (CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0)
- `scripts/noproxy.sh cargo test -p furrowly-core --lib`: 1091 passed, 0 failed, 1 ignored.
- `scripts/noproxy.sh cargo test -p furrowly-core --tests --no-fail-fast`: 1824 passed, 2 failed, 4 ignored across 39 binaries; the 2 failures are the known env ones (`fetch_bytes_respects_cap_without_content_length`, `mixed_dns_answer_uses_only_public`).
- `cargo clippy -p furrowly-core --all-targets -- -D warnings`: clean.
- rustfmt on the two touched files: clean. (`cargo fmt --check` reports a pre-existing diff in `jobs/runner.rs`, not touched here.)

## Size
`cargo build --release -p furrowly-cli`, strip a copy, `stat -c %s` (Linux x86_64):
- this branch: 22,285,680 B
- base bb85e94, same method/machine: 22,284,784 B
- delta: +896 B.
The 18,000,000 B cap was measured on macOS arm64 (16,881,056 B); the Linux x86_64 build is over 18 MB on the base too, so this is not caused by D1. Not recorded in docs/launch-checklist.md (H6 row is macOS; unchanged).

## Audit: other core clients and redirects (no fix made)
Every other reqwest client either follows no redirects or follows only guarded hops:
- `fetch.rs:633` `guarded_builder`: custom policy checks hop count, exclusions and `check_target` (scheme/userinfo/address) per hop. Used by `Fetcher::client()` (fetch.rs:338; page fetches, feeds, robots, model downloads via `models.rs`, `furrowly-cli/src/models_cmd.rs:123`, `furrowly-api/src/dispatch.rs:997`) and `bytes_client`.
- `fetch.rs:304` `no_redirect_client` (`Policy::none()`): Brave, Tavily, Marginalia, test_provider (engine.rs:611, 2506, 2552), GitHub stars and Raindrop imports (engine.rs:1934, 1954), doctor (doctor.rs:49), webhooks' guarded path (jobs/runner.rs:376, monitor/runner.rs:141).
- `provider/specialist/mod.rs:145`: `Policy::none()` (system resolver, no guard; documented residual).
- `structured/llm.rs:107`: `Policy::none()`.
- `jobs/webhook.rs:194` local allow-list client: `Policy::none()`.
- `provider/searxng.rs`: was `Policy::limited(5)` unguarded; now same-origin only (this task).
No other client follows redirects without the URL-policy guard.

## Risks / notes
- The ledger (`docs/plans/phase-8-ledger.md:41`) and handoff (`phase-8-handoff.md:28`) still list the SearXNG redirect gap as open; left for the coordinator to update on merge.
- Host comparison is exact: a base of `localhost` redirecting to `127.0.0.1` (or the reverse) is refused. Intended; a user hitting this should set the base to the final host.
- The SearXNG resolver is still the system resolver (no guard): if the configured name itself resolves to a private address, that is the user's trusted config (R26).
