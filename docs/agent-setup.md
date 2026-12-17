# Connecting an AI agent (MCP setup)

Furrowly serves MCP over stdio: the agent starts `furrowly mcp` as a child process and talks to it on stdin and stdout. There is no port and no network listener. The subcommand is `furrowly mcp` (with no further argument); `furrowly mcp config` is a separate helper that edits client config files (see below).

## Verification status (read this first)

**Live verification: NOT RUN.** None of Codex, Claude Code, OpenCode or Cursor is installed in the environment where this page was written, so no example here was run against a real client. What was done:

- The config entries below were checked against the code that writes them, `crates/furrowly-cli/src/mcp_config.rs`, and its unit tests (JSON and TOML shapes, `--dry-run`, backup, refusal to overwrite). Those tests ran on Linux only.
- Each client's file location and format was compared with that client's official MCP documentation on **2026-12-14**. Claude Code: the page `code.claude.com/docs/en/mcp` was fetched directly. Codex, OpenCode, Cursor: read through the Context7 index of their official docs and source (`developers.openai.com`, `opencode.ai/docs`, `cursor.com/docs/mcp`); the sites themselves could not be reached from the writing environment. No client version number could be determined, so every example is "as documented on 2026-12-14", not "tested on version X".
- **Known mismatch, OpenCode:** the OpenCode docs of 2026-12-14 show servers under `mcp.servers.<name>`, with `type`, `command` (an array) and `disabled`. `furrowly mcp config --client opencode` writes `mcp.<name>` (no `servers` level), the older flat shape. **Checked 2026-12-17 on macOS with OpenCode 2.5.1:** `opencode debug config --standalone` (run with a temporary HOME) resolves the flat file the writer produces and the nested `mcp.servers` file to the same entry, `mcp.servers.furrowly` with `type` and `command`, so this OpenCode accepts both. `opencode mcp list --standalone` printed `No MCP servers configured` for both shapes (and for a trivial `/usr/bin/true` entry in each), so it cannot tell the two apart; a live tool call from an OpenCode session was NOT RUN. After applying, run `opencode mcp list` (or start OpenCode and look for the server); if it is not listed, use the `mcp.servers` form shown below. Tracked as a code mismatch in the H7 report; the writer was not changed.

Report what differs on your machine.

## The binary path

Use the absolute path of the `furrowly` binary. GUI clients (Cursor, desktop apps) start with a minimal PATH and will not find `furrowly` by name. `furrowly mcp config` writes the path of the binary that is running it (`current_exe`), so run it with the binary you want the client to use, for example `~/.local/bin/furrowly` (see [install.md](install.md)). In the examples below, replace `/Users/YOU/.local/bin/furrowly`.

## The safe-config flow

`furrowly mcp config --client <claude|cursor|opencode|codex|generic>` never writes unless you pass `--apply`.

1. **Preview.** `furrowly mcp config --client claude --dry-run` prints the entry and a line diff of what would change. The file is not touched. (Without `--apply` it behaves the same; `--dry-run` and `--apply` cannot be combined.)
2. **Apply.** `furrowly mcp config --client claude --apply`. Before writing, the original file is copied to `<file>.furrowly-backup-<unix-seconds>` with the original permissions (0600 when unknown on macOS and Linux). The new text goes to a temporary file in the same folder and is renamed over the target. Existing content, key order and formatting are kept; only the `furrowly` entry is added.
3. **Never overwrites unrelated servers.** Other servers in the file are left as they are. If a `furrowly` entry already exists and is identical, it says `already configured`. If it exists and differs, `--apply` refuses ("existing furrowly entry differs; refusing to overwrite"), and `--dry-run` says so ("--apply would refuse to overwrite it", with the current and the proposed entry); remove or fix it by hand. A file that is not valid JSON (including JSON with comments, such as a JSONC `opencode.json`) is refused, not rewritten; add the entry by hand. For Codex, only a block between `# furrowly:begin` and `# furrowly:end` is managed; an unmanaged `furrowly` server is refused, whether it is an `[mcp_servers.furrowly]` table, a dotted key, a `furrowly = { .. }` line under `[mcp_servers]`, or a member of an inline `mcp_servers = { .. }` table.
4. **Different file.** `--config-path <file>` targets another file (a project-level config, or a test copy).
5. **Other clients.** `--client generic` prints `{"furrowly": {"command": ..., "args": ["mcp"]}}` and touches no file.

Restore from a backup by copying the `.furrowly-backup-*` file back over the config file.

## Codex

Config: `~/.codex/config.toml`, table `[mcp_servers.<name>]` with `command` and `args`.

```toml
# furrowly:begin
[mcp_servers.furrowly]
command = "/Users/YOU/.local/bin/furrowly"
args = ["mcp"]
# furrowly:end
```

The `# furrowly:` comment lines are markers the config writer and `uninstall.sh` use to find the block; they are harmless to Codex. Written by `furrowly mcp config --client codex --apply`. Codex's own command is `codex mcp add furrowly -- /Users/YOU/.local/bin/furrowly mcp` (writes the same table without the markers; `codex mcp list` shows it). Checked against: Codex CLI source and docs (`mcp_cmd.rs`, `mcp_types.rs`), 2026-12-14. Live check: NOT RUN.

## Claude Code

Config for a user-wide server: top-level `mcpServers` in `~/.claude.json` (Claude Code's scope `user`). `furrowly mcp config --client claude` edits exactly this.

```json
{"mcpServers": {"furrowly": {"command": "/Users/YOU/.local/bin/furrowly", "args": ["mcp"]}}}
```

Alternatives from the official docs: `claude mcp add --transport stdio --scope user furrowly -- /Users/YOU/.local/bin/furrowly mcp`, or a project-shared `.mcp.json` at the project root with the same `mcpServers` object (Claude Code asks for approval before using project servers). Check with `claude mcp list` or `/mcp` inside Claude Code. An entry with no `type` is read as stdio. Checked against: `code.claude.com/docs/en/mcp`, 2026-12-14. Live check: NOT RUN.

## OpenCode

Config: `~/.config/opencode/opencode.json` (global; a project `opencode.json` overrides it). The writer produces:

```json
{"mcp": {"furrowly": {"type": "local", "command": ["/Users/YOU/.local/bin/furrowly", "mcp"]}}}
```

The 2026-12-14 docs show this shape instead (see the mismatch note above):

```json
{"mcp": {"servers": {"furrowly": {"type": "local", "command": ["/Users/YOU/.local/bin/furrowly", "mcp"]}}}}
```

`command` is one array: executable first, then its arguments. Checked against: `opencode.ai/docs/mcp-servers` and `/config`, 2026-12-14, via Context7. Live check: NOT RUN.

## Cursor

Config: `~/.cursor/mcp.json` (all projects) or `.cursor/mcp.json` in a project.

```json
{"mcpServers": {"furrowly": {"command": "/Users/YOU/.local/bin/furrowly", "args": ["mcp"]}}}
```

The writer edits `~/.cursor/mcp.json`; use `--config-path .cursor/mcp.json` for a project file. Restart Cursor or reload its MCP list after a change. Checked against: `cursor.com/docs/mcp`, 2026-12-14, via Context7. Live check: NOT RUN.

## Troubleshooting

- **Stdout must carry protocol messages only.** MCP over stdio uses stdout as the channel. `furrowly mcp` writes only protocol messages there and sends diagnostics to stderr. If you wrap the command in a shell script, an `echo`, a profile line (`.zshrc` banner) or any tool that prints to stdout, the client sees garbage and reports a parse or "connection closed" error. Point `command` straight at the binary, not at a shell wrapper.
- **Server not listed or fails to start:** run `/Users/YOU/.local/bin/furrowly mcp` in a terminal. It should wait silently for input (stop it with Ctrl-D). If the shell says "command not found", the path is wrong. On macOS, a binary that Gatekeeper has not yet approved cannot start; see [install.md](install.md).
- **Index busy or upgrading:** a second process waits 5 seconds for the index lock, then reports it busy. Run `furrowly doctor` (see [backup-and-recovery.md](backup-and-recovery.md)).
- **Client config refused by `furrowly mcp config`:** invalid JSON or comments (see the safe-config flow). Edit by hand.
- More in [troubleshooting.md](troubleshooting.md).

## Uninstall the MCP entries

- One client by hand: delete the `furrowly` entry (or, for Codex, the lines from `# furrowly:begin` to `# furrowly:end`), or use the client's own command (`claude mcp remove furrowly`, `codex mcp remove furrowly`).
- All clients at once on macOS: `scripts/macos/uninstall.sh` (preview first, then `--yes`). It removes only entries named `furrowly` whose command is a `furrowly` binary, backs up each file first, validates every file before changing anything, and leaves your other servers. It handles `~/.claude.json`, `~/.cursor/mcp.json`, `~/.config/opencode/opencode.json` (flat `mcp.furrowly` only; the `mcp.servers` form is not handled) and `~/.codex/config.toml`. See [upgrade-and-uninstall.md](upgrade-and-uninstall.md).
