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

## Fix round 1

Review: `/home/user/sdd/d1-review.md` (Spec PASS; Quality CHANGES: 1 Important, 4 Minor). Commit b1fc31a.

### Important: a refused redirect read as "network error" and "Offline"
- `ProviderError::is_redirect_refused()` (new, additive) matches `Network(text)` where text is one of the two fixed SearXNG constants.
- `public_message()` passes that fixed text through. It holds no URL or query. The notice now reads `SearXNG: redirect refused: set the SearXNG URL to its final scheme, host and port (redirects may not leave them)`.
- `outcome()` classes it `Unavailable` (existing class: "not usable as configured, non-transient"), not `Outage`. So the breaker does not count it, and the degraded notice says `SearXNG: unavailable`, not `outage`. Retrying cannot help, so this is the honest class. This reverses round 0's choice of Outage. D1's own chain test is renamed `searxng_cross_origin_redirect_is_unavailable_and_falls_through` and now expects `Unavailable`; that is the intended change, not a weakened test.
- Engine `offline` check excludes refused redirects: the server answered, so the search is not offline and `OFFLINE_NOTICE` is not added.
- `furrowly-api` `provider_error_class` (settings "Test" button) maps a refused redirect to `Other`, not `Network`. Existing enum values only; no contract change.
- Test first. New engine test `engine_search::a_refused_searxng_redirect_is_named_and_not_offline` was red on the old code with exactly the reported notices (`["SearXNG: network error", "Offline: showing cached results only.", "Live search degraded (SearXNG: outage); ..."]`), now green. It also asserts no `127.0.0.1` or query text in any notice and 0 requests at the target. `dispatch::tests::provider_errors_map_to_classes` gained the two texts (red, then green). The searxng unit helper now checks `is_redirect_refused`, `public_message` and `outcome` for every refused case (6 red, then green).
- `REDIRECT_REFUSED` and the new `REDIRECT_LIMIT` are now `pub` (additive) so integration tests and the api crate can name them.

### Minors
- Hop-limit text: fixed. A same-origin chain past five hops now fails with `REDIRECT_LIMIT` ("too many redirects (more than 5)"). The policy checks origin and userinfo first, then the hop count. `search_with` tells the two apart by the reqwest error's source text. The loop test asserts the new text.
- Test name: `cross_host_redirect_is_refused_before_any_request` renamed `other_port_redirect_is_refused_before_any_request`, with a doc comment naming the host-change tests.
- Userinfo on hops: fixed. A hop whose URL carries a user name or password is refused with `REDIRECT_REFUSED`, as the fetcher does. New test `same_origin_redirect_with_userinfo_is_refused` (red, then green). `docs/security.md` line 98 now scopes "every hop gets the scheme, userinfo and address checks" to guarded fetcher clients, and the SearXNG sentence lists userinfo and the new reason, class and fall-through.
- http to https upgrade: `docs/security.md` line 86 now says a SearXNG behind a redirecting proxy (http to https, or another host name) is refused and to set the URL to the final scheme, host and port. The user-facing notice says the same.
- None left open.

### Commands (all from the worktree; `CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0`)
- `scripts/noproxy.sh cargo test -p furrowly-core --no-fail-fast`: 1826 passed, 2 failed (known env: `fetch_bytes_respects_cap_without_content_length`, `mixed_dns_answer_uses_only_public`), 4 ignored.
- `scripts/noproxy.sh cargo test -p furrowly-api --features server`: 109 passed, 0 failed.
- `cargo clippy -p furrowly-core --all-targets -- -D warnings`: clean. `cargo clippy -p furrowly-api --features server --all-targets -- -D warnings`: clean.
- rustfmt `--check` on the touched files: clean. (`cargo fmt -p furrowly-core` also rewrote 10 unrelated files with this toolchain; those were reverted, not committed.)
- Size: `cargo build --release -p furrowly-cli`, copy, `strip`, `stat -c %s`: 22,286,192 B Linux x86_64 (base bb85e94: 22,284,784 B; +1,408 B for D1 in total). Over the 18,000,000 B cap on the base too; the cap is a macOS figure (see review notes). Not measured on macOS; the launch checklist is unchanged.

### Risks
- The SearXNG notice text changed from round 0. Anything matching the old literal would break; nothing in the repo did.
- Telling the hop limit from an origin refusal relies on reqwest's redirect error keeping our policy error as its source (true in reqwest 0.13.5). If that changed, a loop would show the origin text: still accurate in class and still URL-free.
- Coordinator, on merge: `phase-8-ledger.md:41` and `phase-8-handoff.md:28` still list the gap as open.
