# Furrowly Search

A lightweight, self-hosted web search engine that grows a private index of the web from what you and your AI agents read. The full spec and roadmap live in the Notion page "Self-Growing Local Web Search Engine — Project Specification".

## Decisions

- Core: Rust (Tokio), SQLite FTS5, MCP over stdio. Runs on macOS, Windows and Linux; CI builds and tests all three from Phase 1.
- Desktop UI: SwiftUI on macOS, Tauri on Windows and Linux. Both talk to the Rust core over local IPC.
- No Electron, Docker, Python runtime or resident LLM in the standard install. Respect the resource budgets in the spec.

## How development runs

Development is subagent-driven. The coordinating session breaks each phase into a written plan of small, independent tasks, sends each task to a fresh subagent, and has a separate review subagent check the result before accepting it. Independent tasks run in parallel. The coordinator merges, runs tests and benchmarks, and keeps the Notion spec current.

Pick the worker by task difficulty, and set `model` and `effort` on every subagent:

| Task | Worker |
| --- | --- |
| Hard: architecture, cross-cutting changes, tricky debugging, security (SSRF, untrusted page content), review of complex code | Claude subagent, `opus` |
| Moderate: a well-specified feature, focused tests | Claude subagent, `sonnet` |
| Simple: mechanical edits, renames, boilerplate, docs, small tests, lookups | OpenCode with DeepSeek V4.1 Flash, or a `haiku` subagent |

### OpenCode for simple tasks

Run from the terminal in the repository root:

```bash
opencode run -m "opencode-go/deepseek-v4.1-flash#high" "<task>"
```

Use `#max` instead of `#high` for simple tasks that need more care.

- Give OpenCode one small, fully specified task at a time, with the files to touch and what done looks like.
- Review every OpenCode diff before accepting it, and run the tests.
- OpenCode never commits or pushes.
- Never use OpenCode for security-sensitive, `unsafe` or performance-critical code.

## graphify

This project has a knowledge graph at graphify-out/ with god nodes, community structure, and cross-file relationships.

Rules:
- When graphify-out/graph.json exists, run `graphify query "<question>"` before your first grep, search or source-file read for a codebase question, and put this rule in every subagent prompt that explores code. Read raw files only for lines the graph or an earlier read already located. Use `graphify path "<A>" "<B>"` for relationships and `graphify explain "<concept>"` for focused concepts. These return a scoped subgraph, usually much smaller than GRAPH_REPORT.md or raw grep output.
- If graphify-out/wiki/index.md exists, use it for broad navigation instead of raw source browsing.
- Read graphify-out/GRAPH_REPORT.md only for broad architecture review or when query/path/explain do not surface enough context.
- After modifying code, run `graphify update .` to keep the graph current (AST-only, no API cost).
- A committed graphify-out/graph.json is rewritten whole on every build, so a large diff to it in a pull request is expected. Do not flag it as churn or suggest skipping the graph rebuild or its hooks.
