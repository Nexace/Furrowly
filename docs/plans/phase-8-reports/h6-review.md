# H6/H7 non-UI review (branch phase-8-h6-r, commit 0afb3f3)

Spec: FAIL (evidence claims overreach; archive and uninstall gaps). Quality: CHANGES.
No Cargo.toml/Cargo.lock change, no schema/migration change, no apps/ touched. I ran `uninstall.sh --self-test` and `make-release-archive.sh --self-check` on Linux: both pass. I did not run cargo.

## Findings

Important: docs/launch-checklist.md:24 (H6 RSS/size row) - marked PASS, but (a) the row's own note says the final-tree re-measure is still due; (b) the plan and R8 require release profiles across OSes and the methods file requires >=3 runs, and this is 1 run on macOS only; (c) the 20 MB stretch is passed only by redefining MB as MiB and by choosing the first pre-workload sample. 20 of 114 "idle"-leg samples exceed 20 MiB, and the overall max (21,648 KiB) is an idle-labelled sample, not a search-burst sample. - Fix: mark PARTIAL or NOT RUN for the gate (or PASS for the 30 MB gate on macOS only, with run count 1 and "final tree not re-measured"). Keep stretch as NOT MET or inconclusive. Split size and RSS into separate rows.

Important: docs/launch-checklist.md:27 (H7 row) - "Clean install, upgrade, uninstall" marked PASS while the same row says full clean-machine install NOT RUN. Upgrade was never tested (install.md only documents it). Only a temp-HOME self-test was done, and the macOS run cannot be checked from the repo. - Fix: NOT RUN, or PASS only for "uninstall script and MCP config writer, temp HOME", with install and upgrade NOT RUN.

Important: docs/benchmarks/phase-8.md (H6 table, "idle-leg RSS median") - claims a median of 19,216 KiB (18.77 MiB). The CSV gives 19,160 KiB (idle leg, n=114; 19,104 and 19,216 are the two middle values, so 19,216 is the upper one, not the median). Max 21,648 and first 14,448 do match, as does the 265 sample count. - Fix: 19,160 KiB (18.71 MiB), or state the definition used.

Important: docs/benchmarks/phase-8.md (H6 table, binary size row) - 16,881,056 B stripped is labelled "measured", but the CSV header records only the unstripped binary (24,536,096 B), so it is not backed by the CSV. The table also says "589ae64 + H6/H7 working tree (pending-commit)". The binary that was run and its sha256 (fb69e17e...) are not tied to a commit, and this wip commit adds code. The "1,118,944 B under the cap" figure is arithmetic on that unbacked number. - Fix: record the stripped size and sha256 in the CSV header (add a harness step), or label it "single manual stat, not in CSV". Pin the commit after merge.

Important: docs/benchmarks/phase-8.md - the smoke is labelled "smoke" and the soak is correctly "NOT RUN". But the table row is `measured`, with status text "Gate reading" that treats the numbers as gate results. The harness measured `furrowly mcp` and `furrowly serve`, not "core" in the sense of worker/model/browser/combined peak (the plan requires these separately and combined). Browser, rerank worker and mcp_fetch legs are `not_available` or policy-refused in the CSV. Nothing in the doc says the worker/model/browser/combined memory rows are NOT RUN. - Fix: add an explicit line: smoke only, not a gate, worker/model/browser/combined NOT RUN, Windows/Linux NOT RUN, 1 run.

Important: scripts/macos/uninstall.sh:60-75 - one `--yes` flag deletes the whole data directory (index, models) and config (provider keys), with no separate switch, no export/backup offer, and no interactive confirmation. Dry-run is the default and there is no global-security advice, so it is not reckless, but "must not delete user data without explicit flag/confirmation" is met only weakly. - Fix: keep `--yes` for launch agents, binary and MCP entries. Require a distinct `--delete-data` for data/config (print the size and the `furrowly backup` hint), otherwise keep them.

Important: scripts/macos/make-release-archive.sh:23-25 - the archive holds only furrowly, uninstall.sh, manifest and SHA256SUMS. docs/install.md:59 says every artifact carries LICENSE-MIT/APACHE/NOTICE/THIRD_PARTY_LICENSES.md (make-dmg.sh fails if they are missing). This archive violates that rule. It also omits furrowly-rerank, although install.md says releases ship it. - Fix: copy the licence files (fail if missing) and the worker if present, and add them to SHA256SUMS.

Important: scripts/macos/make-release-archive.sh:21 - `strip` runs on the copy with no re-sign. On arm64 an invalidated or absent code signature can make the binary refuse to run (killed on launch). The stripped binary is never executed by the self-check (it uses bash) or by the measurements (the unstripped binary was run). Docs say "not signed", which may be wrong in practice. - Fix: `codesign --force --sign -` after strip and run `furrowly --version` in the self-check. If you decide not to sign, say so and verify it runs.

Important: crates/furrowly-cli/src/mcp_config.rs:43-60 - the backup and the config are written with default permissions. ~/.claude.json holds account tokens; the backup (new file, default umask, typically 0644) can be more permissive than the original (0600). Neither write is atomic (`fs::write` truncates in place), so a crash or a concurrent write by the client app can corrupt or lose the file. uninstall.sh has the same permission gap. - Fix: copy the original's permissions to the backup (0600 on Unix); write a temp file in the same directory and rename.

Important: crates/furrowly-cli/src/mcp_config.rs:70-110 - key order. serde_json has no `preserve_order` (crates/furrowly-cli/Cargo.toml:22), so rewriting a big client file like ~/.claude.json re-sorts every key and reformats it. The result is a noisy diff and sibling content moves, although values are kept. The "preview" is not a diff of the file: it prints only the proposed entry and a -/+ of that one entry. The plan asked to "preview diff". - Fix: enabling preserve_order is a new feature flag on an existing dep (no new crate), so get the coordinator's approval, or emit a real line diff of old vs new text. At least say in the docs that the file is reformatted.

Minor: crates/furrowly-cli/src/mcp_config.rs:36-46,170 - the config is not Windows-aware (`HOME` only, not USERPROFILE/APPDATA). `current_exe()` can be a symlink or a cargo target path, and the written command silently points to it. Opencode config is often JSONC; it errors with a usage message rather than overwriting, which is safe, but say so in the docs.

Minor: crates/furrowly-cli/src/mcp_config.rs:211-291 - tests cover the happy path, but there is no test for invalid JSON/non-object, `mcp` key of the wrong type, missing file (parent creation), unmanaged `[mcp_servers.furrowly]` in Codex (the line 145 branch), or marker mismatch. Codex detection misses `[mcp_servers.furrowly.env]`-style sub-tables and dotted keys.

Minor: scripts/macos/uninstall.sh:76-100 - deletion of data happens before the MCP config edits are parsed. A malformed JSON (for example JSONC opencode.json) crashes with a traceback after the data is already gone, leaving a partial uninstall. Parse and validate everything first, then act. It also removes any `furrowly` key without checking it is the Furrowly entry, and it does not stop a running `furrowly serve` before deleting the DB.

Minor: scripts/macos/make-release-archive.sh - it produces a directory, not an archive file (no tar/zip, no checksum of the archive), while docs say "Extract it". Also `command -v shasum` fallback only after use in --self-check.

Minor: scripts/h6_measure.py:305-314 - `fetch()` labels every nonzero exit as `policy_refused`, so a real failure is indistinguishable. In soak mode the crawl and refresh legs therefore never index anything via the release binary (the loopback fixture is refused), and there is no monitor/dataset job, provider-failure, browser, or model cold/warm workload. The soak mode does not cover the plan's mixed workload, so docs should not call it "ready" (launch-checklist.md:25). Also `%cpu` from `ps` is a lifetime average, `lsof` fd counts include cwd/txt/mem lines, and `self.errors += 1` in burst() is unlocked while another thread runs. The "idle" leg is sampled after bursts, so it is not a true idle plateau.

Minor: docs/benchmarks/phase-8-methods.md:68,84 - still says "Status: NOT RUN" for H6, inconsistent with the new phase-8.md section; update once the labels are settled.

## Verified OK
- CSV: 265 rows, errors 0, children 0, serve_exit reaped=True orphan=False, checkpoint_ok=True, first idle 14,448 KiB, max 21,648 KiB, machine node redacted.
- Dry-run default for uninstall; paths constrained to HOME and dev.furrowly.furrowly (matches ProjectDirs); launch agent labels match service.rs; self-test asserts unrelated MCP servers kept and backups made.
- install.md Gatekeeper text avoids global disablement and makes no notarization claim (says "not signed or notarized").
- No secrets or URLs are logged by the new Rust; the config path and exe path are printed only.
- No new dependency; no schema changes.
