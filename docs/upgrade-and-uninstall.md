# Upgrade, roll back and uninstall (macOS)

Status: **PARTIAL.** The CLI-archive path (install, backup, replace the binary, restore, `uninstall.sh`) was run on macOS 27.2.1 arm64 on 2026-12-17 in a throwaway HOME; see the H7 row in [launch-checklist.md](launch-checklist.md). Not run: the DMG, Gatekeeper first-run, launch agents, a version jump between two releases. When this page was first written nothing on it had been executed on macOS. Commands and flags were cross-checked against the code (`crates/furrowly-cli/src/main.rs`, `ops_cmd.rs`) and `scripts/macos/uninstall.sh`, whose self-test (`uninstall.sh --self-test`) was run on Linux only. A full clean-machine install, upgrade and uninstall is NOT RUN. Windows and Linux: **not verified, no steps are given here**; see [install.md](install.md) for what is intended and untested. Launch-checklist rows: [launch-checklist.md](launch-checklist.md).

What ships: an ad-hoc signed, **not notarized** DMG and CLI archive. There is **no auto-update** and no update check (see [privacy.md](privacy.md)); you upgrade by installing a newer release yourself.

## Clean install

See [install.md](install.md): verify the checksum, drag Furrowly to Applications (DMG) or copy `furrowly` to `~/.local/bin` (CLI archive), then handle Gatekeeper once. Then connect agents with [agent-setup.md](agent-setup.md). Data lives in `~/Library/Application Support/dev.furrowly.furrowly` (config in the same folder unless `FURROWLY_CONFIG_DIR` is set).

## Gatekeeper on first run

Because the build is not notarized, macOS blocks the first launch. Approve this one app: System Settings > Privacy & Security > **Open Anyway** (shown after you tried to open it once), or right-click > Open on macOS 14. For the CLI binary the same Open Anyway step applies. `xattr -dr com.apple.quarantine <path>` clears the flag for that one file and should be used only after you checked the download against `SHA256SUMS`. Do not turn Gatekeeper off globally (`spctl --master-disable`); nothing here needs it, and it removes protection for every app.

## Upgrade

1. **Back up first.** Quit apps and agents using Furrowly, then:
   ```sh
   furrowly backup create ~/furrowly-before-upgrade.backup
   furrowly backup verify ~/furrowly-before-upgrade.backup
   ```
   `create` never overwrites and writes a `.manifest.json` beside the file; keep the two together. Secrets and downloaded models are not in a backup (details: [backup-and-recovery.md](backup-and-recovery.md)). Optionally copy `furrowly.toml` too.
2. **Install the new version** over the old one: replace the app in Applications, or replace `~/.local/bin/furrowly` (and `furrowly-rerank` beside it). The uninstall script is not needed.
3. **First start migrates the index in place.** Opening an older index upgrades it (schema versions 1 to 10 exist; upgrades from 1 to 8 are tested on fixtures). Most steps take milliseconds; a large index from before schema 3 can take about a minute, and in a terminal stderr shows progress. A second process opening the index meanwhile waits 5 seconds and then reports it is being upgraded.
4. **Check:** `furrowly doctor` (add `--deep` for the full integrity check). An index older than the build reports DEGRADED until it is first opened; newer than the build is FAILED (you opened a newer index with an older binary).
5. Re-run `furrowly mcp config --client <x> --dry-run` only if the binary moved: the config stores the binary's path.

Migrations are one-way. The old binary cannot open an index that a newer binary upgraded.

## Roll back

1. Stop everything using the index: agents, apps, `furrowly serve`, `furrowly mcp` children. A core exits by itself when idle.
2. Install the **old** binary again (keep the old release download for this).
3. Restore the pre-upgrade backup with the old binary:
   ```sh
   furrowly restore ~/furrowly-before-upgrade.backup --dry-run
   furrowly restore ~/furrowly-before-upgrade.backup
   ```
   `restore` refuses a damaged or newer-schema backup, and refuses while any process holds the index. It keeps the current index as `furrowly.db.pre-restore-<timestamp>` and never deletes it; delete those files yourself later. Anything you indexed after the backup is only in that kept file.

## Uninstall

`scripts/macos/uninstall.sh` (it is also inside the CLI release archive). It previews by default.

| Command | Effect |
| --- | --- |
| `uninstall.sh` or `--dry-run` | Prints what it would remove and edit. Changes nothing. |
| `uninstall.sh --yes` | Removes the launch agents `dev.furrowly.crawl` and `dev.furrowly.core` (booted out, plists in `~/Library/LaunchAgents` deleted), `~/.local/bin/furrowly`, and the `furrowly` entries in the Claude, Cursor, OpenCode and Codex configs (each file backed up first as `<file>.furrowly-backup-<time>`, all files validated before any change). **Your index, models and provider keys are kept.** |
| `uninstall.sh --yes --delete-data` | The same, and also deletes the data and config folders (`dev.furrowly.furrowly`). This is the only way the script deletes user data. `--delete-data` without `--yes` is refused. Refuses while a `furrowly serve` process is running (a process named `furrowly` whose first argument is `serve`; other command lines that mention the words do not count). |
| `--home DIR` | Treat DIR as the home folder (testing). |

Not removed by the script: `/Applications/Furrowly.app` (drag it to the Trash yourself), a `furrowly` found elsewhere on PATH (it prints the path), unrelated client entries, and the `.furrowly-backup-*` files it made. If any client config cannot be parsed, the script stops before changing anything. Run `furrowly backup create` before `--delete-data` if you want a copy.
