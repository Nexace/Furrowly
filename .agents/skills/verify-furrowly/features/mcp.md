# MCP stdio server

`furrowly mcp` runs an MCP (Model Context Protocol) server over newline-delimited JSON-RPC on stdin/stdout, exposing Furrowly's tools to AI agents.

## Sub-features

- `initialize` handshake and `notifications/initialized`
- `tools/list` returning the documented 37 tools
- `tools/call` for `search_local_index` returning the indexed fixture page

## How to get to it (user POV)

Configure an AI client (Claude Code, Cursor, Codex, OpenCode) with `furrowly mcp config --client <name> --apply`, or launch `furrowly mcp` directly as an MCP stdio command.

## Driving it with scripts/verify.sh

Spawn `target/debug/furrowly --config "$CONFIG_FILE" mcp` with piped stdio from Python 3 and send:

1. `{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"verify-furrowly","version":"1.0.0"}}}`
2. `{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}`
3. `{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}` — assert `len(result["tools"]) == 37`
4. `{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"search_local_index","arguments":{"query":"<marker>","limit":5}}}` — assert no `error` field and fixture URL present in response JSON.

Close stdin and wait for exit (terminate only the spawned child PID on timeout).

## Gotchas

- Stdout carries protocol JSON-RPC messages only; diagnostics go to stderr.
- If the tool count intentionally changes in a future PR, update both `README.md` and the assertion in `scripts/verify.sh` / this file in the same PR.
- Tool responses label page content as untrusted web data.
