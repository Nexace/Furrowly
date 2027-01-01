# Furrowly Search

A lightweight, self-hosted web search engine that grows a private index of the web from what you and your AI agents read.

## Decisions

- Core: Rust (Tokio), SQLite FTS5, MCP over stdio. Runs on macOS, Windows and Linux; CI builds and tests all three from Phase 1.
- Desktop UI: SwiftUI on macOS (`apps/macos`) and Tauri v2 on Windows and Linux (`apps/desktop`). Both apps and the CLI talk to the Rust core over local IPC.
- No Electron, Docker, Python runtime or resident LLM in the standard install. Respect the resource budgets in the spec.

## How development runs

Development is subagent-driven. The coordinating session breaks each phase into a written plan of small, independent tasks, sends each task to a fresh subagent, and has a separate review subagent check the result before accepting it. Independent tasks run in parallel. The coordinator merges, runs tests and benchmarks, and keeps the project spec current.

Pick the worker by task difficulty:

| Task | Worker |
| --- | --- |
| Hard: architecture, cross-cutting changes, tricky debugging, security (SSRF, untrusted page content), review of complex code | Claude subagent, `opus` |
| Moderate: a well-specified feature, focused tests | Claude subagent, `sonnet` |
| Simple: mechanical edits, renames, boilerplate, docs, small tests, lookups | OpenCode or a `haiku` subagent |

- Give one small, fully specified task at a time, with the files to touch and what done looks like.
- Review every diff before accepting it, and run the tests.
- Never use an autonomous worker for security-sensitive, `unsafe` or performance-critical code.

## graphify

This project has a knowledge graph at graphify-out/ with god nodes, community structure, and cross-file relationships.

Rules:
- When graphify-out/graph.json exists, run `graphify query "<question>"` before your first grep, search or source-file read for a codebase question, and put this rule in every subagent prompt that explores code. Read raw files only for lines the graph or an earlier read already located. Use `graphify path "<A>" "<B>"` for relationships and `graphify explain "<concept>"` for focused concepts. These return a scoped subgraph, usually much smaller than GRAPH_REPORT.md or raw grep output.
- Dirty graphify-out/ files are expected after hooks or incremental updates; dirty graph files are not a reason to skip graphify. Only skip graphify if the task is about stale or incorrect graph output, or the user explicitly says not to use it.
- If graphify-out/wiki/index.md exists, use it for broad navigation instead of raw source browsing.
- Read graphify-out/GRAPH_REPORT.md only for broad architecture review or when query/path/explain do not surface enough context.
- After modifying code, run `graphify update .` to keep the graph current (AST-only, no API cost).

## Verification before done

Before calling any code work done, run the `verify-furrowly` skill (`.agents/skills/verify-furrowly/SKILL.md`, mirrored at `.claude/skills/verify-furrowly` and `.cursor/skills/verify-furrowly`) and attach its evidence (terminal output, screenshots for UI). When a change adds or alters a user-facing feature, update that skill and its feature map in the same PR.
