# Release-candidate acceptance checklist

Record the version, machine, architecture, and any differences in Notes. Set each Result to Pass, Fail, or Not run. Log every failure below as a fix or known issue. Do not record tokens or API keys.

Install paths have not yet been tested on clean machines, and the release pipeline has not been run on a real tag. Windows and Linux desktop bundles are planned, not present in this branch; test the release artifacts actually available. See [install](install.md) and [known issues](known-issues.md).

## Maintainer pre-flight

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| Push a `v*` tag on main history; inspect the release workflow run. | Run produces a draft GitHub Release; a manual run produces only a workflow artifact. | Not run | |
| Inspect draft release assets. | Per-OS artifacts, `SHA256SUMS`, `LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE`, `THIRD_PARTY_LICENSES.md`, `ONNXRUNTIME-LICENSE`, and `ONNXRUNTIME-THIRD-PARTY-NOTICES.txt` are present where applicable. | Not run | |
| Download all assets alongside `SHA256SUMS`; run the checksum command below. | All listed files pass their checksum checks. | Not run | |

```sh
shasum -a 256 -c SHA256SUMS
```

The ONNX Runtime licence files ship in the DMG, zip, tarball, deb and AUR package (the Tauri bundles need the change in the desktop-bundles note). Treat a missing required file as a failure. Checksums from the same release page detect corruption, not who built the files. See [macOS signing](release/macos-signing.md).

## Platform checks

Use a clean machine and the draft artifact. Replace `<version>` with the release version. Run commands in backticks as terminal commands. Use `--help` on monitor and dataset subcommands for their required arguments; the available source text does not specify a full invocation. For the MCP check, connect an MCP client using `furrowly mcp` and attempt a handshake; record its response. For uninstall, record the actual removal method and remaining data without deleting user data just to make the test pass.

For model notices, before installing models, enable `[semantic] enabled = true` and `[rerank] enabled = true` in `furrowly.toml`, then search. The documented missing-model messages are:

```text
notice: semantic search unavailable (embedding model not installed; run: furrowly models install minilm-l6-embed-int8); keyword results only
Reranker enabled but model not installed; run: furrowly models install minilm-l6-int8
```

Install each model, accepting the download prompt, and check `furrowly models list`. Models are optional; macOS Intel cannot run the Apple Silicon-only worker. Restore settings after the test.

### macOS 14 or 15

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| Open `Furrowly-<version>-macos-universal.dmg`; drag Furrowly to Applications. | App installs from the verified DMG. | Not run | |
| Open Furrowly, then use System Settings > Privacy & Security > Open Anyway if blocked. | App opens after the first-run override for an ad-hoc build. | Not run | |
| `furrowly --version` | Version is displayed; compare with the candidate. | Not run | |
| `furrowly status` | Index counts and storage use appear. | Not run | |
| Configure a provider under `[[providers]]` in `furrowly.toml` (searxng, tavily or brave), or use local-only search. | Provider is configured, or a fresh default search shows `notice: No search provider configured; showing local results.` and local-only search works. | Not run | |
| `furrowly search "example domain" --mode local` | Local-only search needs no provider. | Not run | |
| `furrowly fetch https://example.com` | Page prints as Markdown and is saved. | Not run | |
| `furrowly index https://example.com/docs` | Page is saved without printing its content; `indexed` is printed. | Not run | |
| `furrowly search "example domain" --mode local` | Saved page appears with its address and source. | Not run | |
| `furrowly mcp` | MCP client can complete a handshake; record response. | Not run | |
| `furrowly serve --detach`; `furrowly api token`; open `http://127.0.0.1:47615/` and sign in. | Core answers; browser signs in with the token and uses a cookie. | Not run | |
| `furrowly monitor add --help`; `furrowly monitor check --help`; `furrowly monitor log --help` | Add and check a page monitor; inspect its log. Record outcome. | Not run | |
| `furrowly dataset start --help`; `furrowly dataset status --help`; `furrowly dataset export --help` | Start a dataset, check status and export CSV or JSON; record outcome. | Not run | |
| `furrowly search "example domain" --mode local`; `furrowly models install minilm-l6-int8`; `furrowly models install minilm-l6-embed-int8`; `furrowly models list` | Check missing-model notices before install; downloads are checked and worker availability appears in the list. | Not run | |
| Upgrade from a previous build; `furrowly status` | Saved data survives and counts match the pre-upgrade record. | Not run | |
| Uninstall the artifact. | Record what remains on disk; uninstall procedure and retained paths are not specified in the listed sources. | Not run | |

### macOS 26

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| Open `Furrowly-<version>-macos-universal.dmg`; drag Furrowly to Applications. | App installs from the verified DMG. | Not run | |
| Open Furrowly, then use System Settings > Privacy & Security > Open Anyway if blocked. | App opens after the first-run override for an ad-hoc build. | Not run | |
| `furrowly --version` | Version is displayed; compare with the candidate. | Not run | |
| `furrowly status` | Index counts and storage use appear. | Not run | |
| Configure a provider under `[[providers]]` in `furrowly.toml` (searxng, tavily or brave), or use local-only search. | Provider is configured, or a fresh default search shows `notice: No search provider configured; showing local results.` and local-only search works. | Not run | |
| `furrowly search "example domain" --mode local` | Local-only search needs no provider. | Not run | |
| `furrowly fetch https://example.com` | Page prints as Markdown and is saved. | Not run | |
| `furrowly index https://example.com/docs` | Page is saved without printing its content; `indexed` is printed. | Not run | |
| `furrowly search "example domain" --mode local` | Saved page appears with its address and source. | Not run | |
| `furrowly mcp` | MCP client can complete a handshake; record response. | Not run | |
| `furrowly serve --detach`; `furrowly api token`; open `http://127.0.0.1:47615/` and sign in. | Core answers; browser signs in with the token and uses a cookie. | Not run | |
| `furrowly monitor add --help`; `furrowly monitor check --help`; `furrowly monitor log --help` | Add and check a page monitor; inspect its log. Record outcome. | Not run | |
| `furrowly dataset start --help`; `furrowly dataset status --help`; `furrowly dataset export --help` | Start a dataset, check status and export CSV or JSON; record outcome. | Not run | |
| `furrowly search "example domain" --mode local`; `furrowly models install minilm-l6-int8`; `furrowly models install minilm-l6-embed-int8`; `furrowly models list` | Check missing-model notices before install; downloads are checked and worker availability appears in the list. | Not run | |
| Upgrade from a previous build; `furrowly status` | Saved data survives and counts match the pre-upgrade record. | Not run | |
| Uninstall the artifact. | Record what remains on disk; uninstall procedure and retained paths are not specified in the listed sources. | Not run | |

### Windows 11

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| Run `Furrowly-<version>-windows-x64.msi`. | Installer runs from the verified artifact. | Not run | |
| First-run override: macOS Open Anyway is not applicable. | If SmartScreen warns on an unsigned installer, verify the download, then choose More info and Run anyway. | Not run | |
| `furrowly --version` | Version is displayed; compare with the candidate. | Not run | |
| `furrowly status` | Index counts and storage use appear. | Not run | |
| Configure a provider under `[[providers]]` in `furrowly.toml` (searxng, tavily or brave), or use local-only search. | Provider is configured, or a fresh default search shows `notice: No search provider configured; showing local results.` and local-only search works. | Not run | |
| `furrowly search "example domain" --mode local` | Local-only search needs no provider. | Not run | |
| `furrowly fetch https://example.com` | Page prints as Markdown and is saved. | Not run | |
| `furrowly index https://example.com/docs` | Page is saved without printing its content; `indexed` is printed. | Not run | |
| `furrowly search "example domain" --mode local` | Saved page appears with its address and source. | Not run | |
| `furrowly mcp` | MCP client can complete a handshake; record response. | Not run | |
| `furrowly serve --detach`; `furrowly api token`; open `http://127.0.0.1:47615/` and sign in. | Core answers; browser signs in with the token and uses a cookie. | Not run | |
| `furrowly monitor add --help`; `furrowly monitor check --help`; `furrowly monitor log --help` | Add and check a page monitor; inspect its log. Record outcome. | Not run | |
| `furrowly dataset start --help`; `furrowly dataset status --help`; `furrowly dataset export --help` | Start a dataset, check status and export CSV or JSON; record outcome. | Not run | |
| `furrowly search "example domain" --mode local`; `furrowly models install minilm-l6-int8`; `furrowly models install minilm-l6-embed-int8`; `furrowly models list` | Check missing-model notices before install; downloads are checked and worker availability appears in the list. | Not run | |
| Upgrade from a previous build; `furrowly status` | Saved data survives and counts match the pre-upgrade record. | Not run | |
| Uninstall the artifact. | Record what remains on disk; uninstall procedure and retained paths are not specified in the listed sources. | Not run | |

### Linux: Debian or Ubuntu

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| `sudo apt install ./furrowly_<version>_amd64.deb` | Package installs from the verified artifact. | Not run | |
| First-run override: macOS Open Anyway is not applicable. | No macOS override step applies. | Not run | |
| `furrowly --version` | Version is displayed; compare with the candidate. | Not run | |
| `furrowly status` | Index counts and storage use appear. | Not run | |
| Configure a provider under `[[providers]]` in `furrowly.toml` (searxng, tavily or brave), or use local-only search. | Provider is configured, or a fresh default search shows `notice: No search provider configured; showing local results.` and local-only search works. | Not run | |
| `furrowly search "example domain" --mode local` | Local-only search needs no provider. | Not run | |
| `furrowly fetch https://example.com` | Page prints as Markdown and is saved. | Not run | |
| `furrowly index https://example.com/docs` | Page is saved without printing its content; `indexed` is printed. | Not run | |
| `furrowly search "example domain" --mode local` | Saved page appears with its address and source. | Not run | |
| `furrowly mcp` | MCP client can complete a handshake; record response. | Not run | |
| `furrowly serve --detach`; `furrowly api token`; open `http://127.0.0.1:47615/` and sign in. | Core answers; browser signs in with the token and uses a cookie. | Not run | |
| `furrowly monitor add --help`; `furrowly monitor check --help`; `furrowly monitor log --help` | Add and check a page monitor; inspect its log. Record outcome. | Not run | |
| `furrowly dataset start --help`; `furrowly dataset status --help`; `furrowly dataset export --help` | Start a dataset, check status and export CSV or JSON; record outcome. | Not run | |
| `furrowly search "example domain" --mode local`; `furrowly models install minilm-l6-int8`; `furrowly models install minilm-l6-embed-int8`; `furrowly models list` | Check missing-model notices before install; downloads are checked and worker availability appears in the list. | Not run | |
| Upgrade from a previous build; `furrowly status` | Saved data survives and counts match the pre-upgrade record. | Not run | |
| Uninstall the artifact. | Record what remains on disk; uninstall procedure and retained paths are not specified in the listed sources. | Not run | |

## Security smoke checks

The mode and HTTP status checks below are acceptance criteria; the listed source docs do not state those exact values. Socket mode and location are not specified there; record what you observe rather than assuming a value.

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| Inspect data directory and database permissions on Unix. | Data directory mode `0700`; database mode `0600`. | Not run | |
| Inspect local API socket permissions on Unix. | Record path and permissions; exact mode is not specified in the listed sources. | Not run | |
| Request the HTTP pages without a cookie. | HTTP `401` without a cookie. | Not run | |
| While a headless scrape runs, run the command below. | No listening DevTools port. Inspect any matches. | Not run | |
| Run gitleaks. | Review findings; no gitleaks command or expected output is specified in the listed sources. | Not run | |
| Check `THIRD_PARTY_LICENSES.md` and `NOTICE`. | Recheck generated third-party licences and terms; see [known issues K21](known-issues.md#park). | Not run | |

```sh
lsof -iTCP -sTCP:LISTEN -n -P | grep -i -E 'chrome|brave|edge'
```

## Failure log

For each failure, choose a fix or a known issue and link the PR or issue.

| Date | Platform | Row | Failure | Fix or known issue | Link / PR |
| --- | --- | --- | --- | --- | --- |
| | | | | | |
