# h6-fix1 report (branch phase-8-h6-r)

Fixed all Important findings and these Minors: mcp_config tests (invalid JSON, wrong type, missing file, Codex unmanaged/sub-table/marker mismatch), Windows USERPROFILE fallback, uninstall.sh validate-then-act ordering, is-ours check on the furrowly entry, refusing data deletion while `furrowly serve` runs, release archive as .tar.gz + .sha256, h6_measure fetch labelling and locked error counter, methods file status, docs on JSONC.

- mcp_config.rs: in-place text insertion (key order, formatting and sibling content kept; no preserve_order feature), real line-diff preview, backup + temp file created with original permissions (0600 default), fsync + atomic rename, symlink target resolved, backup-name collision handled.
- uninstall.sh: `--yes` keeps data/config; deleting requires `--yes --delete-data` (prints size and `furrowly backup` hint); all client configs parsed first (malformed -> nothing changed); backups and rewrites keep permissions and are atomic; self-test extended (data kept, flag required, key order, 0600, malformed aborts).
- make-release-archive.sh: licences (fail if missing), optional worker, strip then ad-hoc codesign when available, runs stripped `--version`, .tar.gz + .sha256, self-check covers all.
- h6_measure.py: header records stripped size/sha256 and dirty_tree for future runs; fetch failure labelled `failed` unless policy-like text.
- Docs: median corrected to 19,160 KiB (CSV recomputed); smoke-only/NOT RUN statements; size and RSS split to separate PARTIAL rows; 20 MB stretch NOT MET on max; H7 clean install/upgrade NOT RUN, scripts row PARTIAL; no notarization claim.

Skipped Minors: h6_measure `%cpu` lifetime average, lsof fd line inflation, idle leg sampled after bursts, soak workload gaps (documented as not covering the mixed workload, not implemented); current_exe symlink resolution; Codex dotted-key edge beyond the checked forms. The existing CSV was not regenerated (stripped-size/sha not in it; doc labels it a single manual stat).

Verification (Linux only): cargo test -p furrowly-cli mcp_config (7 pass, 4 new, new ones visible); clippy -p furrowly-cli --all-targets --no-deps -D warnings clean. Without --no-deps clippy fails on pre-existing furrowly-core codec.rs:302 drop_non_drop (untouched, also fails on the base). bash -n and both script self-tests pass; shellcheck not installed. Not run: macOS, codesign.
