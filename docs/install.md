# Installing Furrowly

Downloads are on the project's GitHub Releases page. Every release has a `SHA256SUMS` file; see [Verify a download](#verify-a-download).

Status: the [v1.2.1 release](https://github.com/Nexace/Furrowly/releases/tag/v1.2.1) publishes a macOS DMG, Windows MSI, setup.exe and zip, and Linux AppImage, deb and tarball. Clean-machine installs of those files are still recorded as not run in [launch-checklist.md](launch-checklist.md). The package-manager channels (Homebrew tap, Scoop bucket, winget, AUR) are defined in `packaging/` but not necessarily published. Treat each section as the intended procedure and report what differs.

## macOS (14 or later)

Furrowly for macOS is **not signed with an Apple Developer ID and is not notarized**. The app and the DMG are ad-hoc signed, so macOS Gatekeeper blocks the first launch. This is a deliberate choice (no paid developer account); the first-run step below is required once.

1. Download `Furrowly-<version>-macos-universal.dmg` and check it (see below).
2. Open the DMG and drag Furrowly to Applications. The DMG also holds the licence files and a short "Open Furrowly first" note.
3. First launch: open Furrowly once from Applications. macOS blocks it and says it cannot verify the app. Then either:
   - Open System Settings > Privacy & Security, scroll to the message about Furrowly and click **Open Anyway** (the button only appears after you have tried to open the app once). On macOS 14 you can instead right-click (or Control-click) Furrowly in Applications, choose **Open**, then **Open** again.
   - Or, in Terminal: `xattr -dr com.apple.quarantine /Applications/Furrowly.app`. This removes the Gatekeeper check for that one app only, so use it only after you have verified the download. Nothing here turns Gatekeeper off for other apps.

Do not disable Gatekeeper for the whole system (for example with `spctl --master-disable`); approving this one app is enough. The DMG is ad-hoc signed and not notarized, there is no auto-update (download a new release to upgrade), and the steps above were not run on a real Mac for this page.

Upgrade, rollback and uninstall: [upgrade-and-uninstall.md](upgrade-and-uninstall.md). Connecting Codex, Claude Code, OpenCode or Cursor: [agent-setup.md](agent-setup.md).

After that the app opens normally. The universal build runs on Apple Silicon and Intel; the reranker worker (`furrowly-rerank`) is Apple Silicon only, so on an Intel Mac it is present but cannot run and reranking stays off.

**Homebrew.** `packaging/homebrew/furrowly.rb.in` is a cask for the same DMG. Once it is in a tap: `brew install --cask <tap>/furrowly`. Homebrew checks the DMG's sha256, and the cask prints the same first-run note as its caveats. Nothing in the cask disables quarantine.

## Windows

Windows builds are signed only if the release had signing secrets; otherwise SmartScreen may warn ("Windows protected your PC"; choose **More info**, then **Run anyway**, after verifying the download).

- **Installer:** run `Furrowly-<version>-windows-x64.msi` (or the `-setup.exe`). Both install the desktop app (`furrowly-desktop.exe`) together with `furrowly.exe` and `furrowly-rerank.exe`.
- **winget:** `winget install Furrowly.Furrowly`, once the manifest is accepted into the winget community repository.
- **Scoop:** from the project's bucket, `scoop install furrowly` (manifest: `packaging/scoop`).
- **Zip:** unzip `Furrowly-<version>-windows-x64.zip` anywhere. The `furrowly` folder holds `furrowly-desktop.exe`, `furrowly.exe`, `furrowly-rerank.exe`, the licence files and the PowerToys Run plugin.

## Linux (x86_64)

Prebuilt Linux packages (AppImage, `.deb`, AUR and tarball) require **glibc 2.39 or newer**, for example Ubuntu 24.04 or newer, Debian 13 or newer, or a current Arch Linux. Ubuntu 22.04 and Debian 12 are not supported.

- **AppImage:** `chmod +x Furrowly-<version>-linux-x86_64.AppImage && ./Furrowly-<version>-linux-x86_64.AppImage` (needs `libfuse2t64` on Ubuntu 24.04, or the equivalent `libfuse2` package). The AppImage starts the desktop app and also contains `furrowly` and `furrowly-rerank`.
- **Debian or Ubuntu:** `sudo apt install ./furrowly_<version>_amd64.deb`. The package installs `furrowly-desktop`, `furrowly`, `furrowly-rerank` and `furrowly-krunner`.
- **Arch (AUR):** the `furrowly-bin` package, built from `packaging/aur/PKGBUILD.in`.
- **Tarball:** `furrowly-<version>-linux-x86_64.tar.gz` mirrors `/usr`. Extract it and copy the contents of `usr/` to `/usr/local`, or keep it where it is and put `usr/bin` on your PATH. `usr/bin` holds `furrowly-desktop`, `furrowly`, `furrowly-rerank` and `furrowly-krunner`. Licence files are in `usr/share/licenses/furrowly/`.

## Verify a download

`SHA256SUMS` lists every release file, sorted, as `<sha256>  <file>`. Put it next to the downloads and check one file by selecting its line:

```sh
# macOS
grep ' Furrowly-<version>-macos-universal.dmg$' SHA256SUMS | shasum -a 256 -c
# Linux
grep ' Furrowly-<version>-linux-x86_64.AppImage$' SHA256SUMS | sha256sum -c
```

```powershell
# Windows: compare by eye with the matching line in SHA256SUMS
(Get-FileHash .\Furrowly-<version>-windows-x64.msi -Algorithm SHA256).Hash
```

Each file also has a single-line `<file>.sha256`. A checksum from the same release page only proves the download was not corrupted; it does not prove who built it.

## Licences

Every artifact carries `LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE` and `THIRD_PARTY_LICENSES.md` (macOS: beside the app in the DMG; Windows zip: in the `furrowly` folder; Linux tarball: `usr/share/licenses/furrowly/`; AUR: `/usr/share/licenses/furrowly-bin/`; MSI, NSIS, deb and AppImage: a `licenses/` folder in the app's resources). The ONNX Runtime 1.31.0 licence and third-party notices (`ONNXRUNTIME-LICENSE`, `ONNXRUNTIME-THIRD-PARTY-NOTICES.txt`, from `third_party/onnxruntime-1.31.0/`) sit next to them in those same places. What the v1.2.1 bundles contain is listed in [release-notes-for-desktop-bundles.md](release-notes-for-desktop-bundles.md).

## The two models (download after install) and the worker

No release download contains a model. Both optional models have to be downloaded separately after install: `minilm-l6-int8` (reranker, `[rerank] enabled = true`) and `minilm-l6-embed-int8` (embeddings for semantic search, `[semantic] enabled = true`), each with `furrowly models install <name>`. Furrowly works without them.

Release downloads ship the `furrowly-rerank` worker next to `furrowly`; the models are not bundled. Install the reranker with `furrowly models install minilm-l6-int8` (downloads and checksums the model), then set `[rerank] enabled = true`; the embedding model installs the same way (see above). Because the worker is already present, the install does not need `--no-worker-check`. `furrowly models list` shows whether the worker is found. On macOS the worker is Apple Silicon only.

## macOS CLI from the app, or a local CLI archive

The v1.2.1 GitHub release does not publish a separate macOS CLI `.tar.gz`. After you install the DMG, the command-line program is `/Applications/Furrowly.app/Contents/MacOS/furrowly` and the worker is beside it. Copy those two files to `~/.local/bin` if you want them on your PATH.

`scripts/macos/make-release-archive.sh <binary> <outdir> [worker]` still builds a local CLI directory and a `.tar.gz` (with a `.sha256` file). The directory holds `furrowly`, `furrowly-rerank` when a worker is supplied or sits next to the binary, `uninstall.sh`, `manifest.txt`, `SHA256SUMS`, and the licence files (`LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE`, `THIRD_PARTY_LICENSES.md`). Check the `.tar.gz` against its `.sha256` file, extract it, run `shasum -a 256 -c SHA256SUMS` inside, then copy `furrowly` to `~/.local/bin/furrowly` and add that directory to your PATH. The binaries are stripped and ad-hoc signed when `codesign` is available; they are not Developer ID signed and not notarized, so Gatekeeper blocks them on first run: right-click and choose **Open**, or use **Privacy & Security > Open Anyway** after the first attempt. Do not disable Gatekeeper globally.

For an upgrade, back up first with `furrowly backup create <file>` (see [upgrade-and-uninstall.md](upgrade-and-uninstall.md)), then replace the binary. You do not need the uninstall script for upgrades. The upgrade path has not been tested end to end (NOT RUN).

Run `uninstall.sh` to preview removal (it does not remove `/Applications/Furrowly.app`). `--yes` removes Furrowly's launch agents, the local binary and its MCP client entries (only entries that look like Furrowly's); MCP config files are backed up first with their original permissions, and every file is validated before anything is changed. Your data and config directory (index, models, provider keys) is kept unless you also pass `--delete-data` (which requires `--yes`); run `furrowly backup` first if you want a copy. Unrelated client entries and system-installed binaries are not removed.

### MCP clients

Per-client setup, the safe-config flow and troubleshooting are in [agent-setup.md](agent-setup.md). In brief:

GUI clients may have a minimal PATH. Use the absolute binary path. Preview with `furrowly mcp config --client claude --dry-run` (also `cursor`, `opencode`, `codex`, or `generic`); use `--apply` to merge, with a backup first. The file is edited in place: existing content, key order and formatting are kept, and the preview is a line diff. Existing conflicting entries are not overwritten. JSON with comments (for example a JSONC `opencode.json`) is refused rather than rewritten; add the entry by hand.

Claude and Cursor (`mcpServers`):
```json
{"furrowly":{"command":"/Users/YOU/.local/bin/furrowly","args":["mcp"]}}
```

OpenCode (`mcp`):
```json
{"furrowly":{"type":"local","command":["/Users/YOU/.local/bin/furrowly","mcp"]}}
```

Codex (`~/.codex/config.toml`):
```toml
# furrowly:begin
[mcp_servers.furrowly]
command = "/Users/YOU/.local/bin/furrowly"
args = ["mcp"]
# furrowly:end
```
