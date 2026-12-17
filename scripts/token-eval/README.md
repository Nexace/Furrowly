# H5 token-savings evaluation

Measures whether Furrowly's local index and budgeted passages cut the tokens an agent spends
answering web questions, without losing answer quality. Plan item: H5 in
`docs/plans/phase-8-production-hardening.md`. Method rules: `docs/benchmarks/phase-8-methods.md`.

## What it runs

`tasks.json` holds 12 factual questions (frozen 2026-12-16), each naming its source page(s) and
the accepted answers as regexes. Every task runs in three arms with the same model, system prompt,
turn cap (6) and output cap:

| arm | tools the model gets | data dir |
|---|---|---|
| `full` | `fetch_page` (whole page, capped at 16,000 tokens) | fresh, empty |
| `passages_cold` | `index_url`, `search_passages`, `get_passage` | fresh, empty |
| `passages_warm` | `search_passages`, `get_passage` | copy of one pre-indexed with every source |

Each (task, arm) gets its own `furrowly api` process on a throwaway data dir. The order of
(task, arm) pairs is shuffled per repeat with a fixed seed; the default is 3 repeats.

Per run it records input and output tokens (from the API's `usage`), tool-output tokens (prompt
growth between turns), tool-output bytes, request count, tool calls and errors, wall time and cost.
An answer is correct when the text after `ANSWER:` matches a task regex. Citations are correct when
every URL on the `SOURCES:` line is one of the task's sources.

`summary.md` reports medians per arm and a PARITY line for each passages arm. No token-savings
claim is allowed unless that arm is at least as correct as `full`.

## Run it (on the Mac, the same machine as the other Phase 8 runs)

```sh
cargo build -p furrowly-cli && cargo build --release -p furrowly-cli
cd scripts/token-eval
python3 run.py estimate                                  # free: expected and worst-case cost
python3 run.py selftest --bin ../../target/debug/furrowly # free: fixture site + scripted model
# The run the user chose on 2026-12-16: Sonnet 5.5 through Claude Code, signed in with their
# Claude plan (no API key; about $3.71 of usage at list prices, stops at $10 estimated):
python3 run.py selftest --via claude-code --bin ../../target/debug/furrowly
python3 run.py run --via claude-code --bin ../../target/release/furrowly --model claude-sonnet-5-5 --max-usd 10 --out out-sonnet
```

### Two ways to reach the model

- `--via claude-code` runs each task as `claude -p` with the user's Claude Code sign-in. No API
  key is needed or used (the runner drops `ANTHROPIC_API_KEY` and `ANTHROPIC_AUTH_TOKEN` from
  Claude Code's environment). Each arm's tools come from `run.py mcp-proxy`, a small stdio MCP
  server with the same tool definitions, forwarding to the same `furrowly api`; built-in tools are
  off (`--tools ""`), user settings and other MCP servers are not loaded, and the system prompt is
  the harness's own. Token counts come from the per-request `usage` in the stream-json output.
  Claude Code adds its own request scaffolding, identical for every arm, so compare arms within
  one run and never against `--via api` numbers. The cost column is Claude Code's estimate at
  list prices: under a Claude plan nothing is billed, but the runs count toward the plan's usage
  limits. If a limit stops the run, three failed runs in a row end it; rerun later.
- `--via api` (default) calls the Messages API with `ANTHROPIC_API_KEY` or
  `ANTHROPIC_AUTH_TOKEN` (for example from `ant auth login`), billed to that key.

`selftest` needs a debug build (it serves fixture pages on 127.0.0.1, which only debug builds may
fetch with `FURROWLY_TEST_ALLOW_PRIVATE=1`). It checks the plumbing, metrics and scoring; its token
counts are character estimates, not measurements.

`run` reads the key from the environment (`ANTHROPIC_AUTH_TOKEN` can come from
`ant auth print-credentials --access-token`) and never prints it. Before each paid request it
reserves the request's worst-case cost (prompt bytes plus the 16,000-token output cap) against
`--max-usd`, and refuses a request that could exceed it. Every finished response is charged to
the cap, including responses of a task that later fails. Results append to
`<out>/results.jsonl`; `<out>/summary.md` is rewritten.

## Cost estimate (prices listed 2026-11-03; check before running)

108 task runs (12 tasks x 3 arms x 3 repeats). Expected figures assume about 19K input tokens per
`full` run and 9K to 12K per passages run; they are not measurements.

| model | expected USD | worst case USD (every run hits the 6-turn cap with full tool results) |
|---|---|---|
| claude-opus-5-5 | 7.42 | 280.37 |
| claude-sonnet-5-5 | 3.71 | 140.18 |
| claude-haiku-5-5 | 0.19 | 7.01 |

`--max-usd` bounds the real spend whatever happens.

## Limits

- Live pages change; rerun all arms together and keep the binary hash (`meta.binary_sha256`).
- Tasks name their URLs, so this measures reading cost, not search-provider quality.
- One model and harness per run; compare models with separate runs.
