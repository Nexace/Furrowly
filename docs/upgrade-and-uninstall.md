# Upgrade, roll back and uninstall

Status: **PARTIAL.** The CLI-archive path (install, backup, replace the binary, restore, `uninstall.sh`) was run on macOS 27.2.1 arm64 on 2026-12-17 in a throwaway HOME; see the H7 row in [launch-checklist.md](launch-checklist.md). Not run: the DMG, Gatekeeper first-run, launch agents, a version jump between two releases. When this page was first written nothing on it had been executed on macOS. Commands and flags were cross-checked against the code (`crates/furrowly-cli/src/main.rs`, `ops_cmd.rs`) and `scripts/macos/uninstall.sh`, whose self-test (`uninstall.sh --self-test`) was run on Linux only. A full clean-machine install, upgrade and uninstall is NOT RUN. Windows and Linux install files now ship, but clean-machine upgrade and uninstall on those systems are still not recorded as run. Launch-checklist rows: [launch-checklist.md](launch-checklist.md).

What ships in v1.2.1: an ad-hoc signed, **not notarized** macOS DMG; Windows `.msi`, `-setup.exe` and `.zip`; Linux `.AppImage`, `.deb` and `.tar.gz`. There is **no auto-update** and no update check (see [privacy.md](privacy.md)); you upgrade by installing a newer release yourself. The macOS CLI `.tar.gz` from v1.0.0 is not published in v1.2.1.

## Clean install

See [install.md](install.md): verify the checksum, then install the file for your system. On macOS, drag Furrowly to Applications and handle Gatekeeper once. Then connect agents with [agent-setup.md](agent-setup.md). Data lives in `~/Library/Application Support/dev.furrowly.furrowly` on macOS, `~/.local/share/furrowly` on Linux, and `%APPDATA%\furrowly\furrowly\data` on Windows (config folders are listed in [privacy.md](privacy.md); `FURROWLY_CONFIG_DIR` and `FURROWLY_DATA_DIR` override them).

## Gatekeeper on first run

Because the build is not notarized, macOS blocks the first launch. Approve this one app: System Settings > Privacy & Security > **Open Anyway** (shown after you tried to open it once), or right-click > Open on macOS 14. For the CLI binary the same Open Anyway step applies. `xattr -dr com.apple.quarantine <path>` clears the flag for that one file and should be used only after you checked the download against `SHA256SUMS`. Do not turn Gatekeeper off globally (`spctl --master-disable`); nothing here needs it, and it removes protection for every app.

## Upgrade

1. **Back up first.** Quit apps and agents using Furrowly, then:
   ```sh
   furrowly backup create ~/furrowly-before-upgrade.backup
   furrowly backup verify ~/furrowly-before-upgrade.backup
   ```
   `create` never overwrites and writes a `.manifest.json` beside the file; keep the two together. Secrets and downloaded models are not in a backup (details: [backup-and-recovery.md](backup-and-recovery.md)). Optionally copy `furrowly.toml` too.
2. **Install the new version** over the old one: on macOS, replace the app in Applications, or replace `~/.local/bin/furrowly` (and `furrowly-rerank` beside it). On Windows, run the newer MSI or setup.exe, or replace the unzipped folder. On Linux, install the newer deb, replace the AppImage, or replace the files copied from the tarball. The uninstall script is not needed.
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

## Windows and Linux uninstall

These steps follow the published packages. They have not been run on a clean Windows or Linux machine here.

- **Windows MSI or setup.exe:** use Settings > Apps, or the uninstall entry the installer adds. That removes the program files. Your index and config stay unless you delete the data and config folders listed in [privacy.md](privacy.md).
- **Windows zip:** delete the unzipped `furrowly` folder. Data and config stay unless you delete those folders.
- **Linux deb:** `sudo apt remove furrowly`. Data and config stay unless you delete them.
- **Linux AppImage:** delete the AppImage file. Data and config stay unless you delete them.
- **Linux tarball:** remove the files you copied from `usr/`. Data and config stay unless you delete them.

Back up first with `furrowly backup create` if you want a copy of the index.
