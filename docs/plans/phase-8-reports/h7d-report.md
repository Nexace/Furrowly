# H7d report (docs only)
Changed: docs/agent-setup.md (new), docs/upgrade-and-uninstall.md (new), docs/install.md (links, no global Gatekeeper disable, NOT RUN wording), docs/launch-checklist.md (H7 row 1 stays NOT RUN with docs-written evidence; H5 note updated).
Sources: Claude Code docs fetched directly 2026-12-14; Codex, OpenCode, Cursor via Context7 (sites unreachable: network allowlist). No client versions known. Live verification NOT RUN everywhere.
Code mismatches (code not changed):
1. OpenCode: current docs use mcp.servers.<name> (and `disabled`); mcp_config.rs and uninstall.sh use flat mcp.<name>. Flat acceptance unverified.
2. uninstall.sh does not remove /Applications/Furrowly.app.
3. Pre-existing: uninstall.sh Codex inline-table form undetected (ledger minor).
Tests run: none (docs only); scripts/check-links.mjs run.
