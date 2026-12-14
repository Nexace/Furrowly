# Official SDK compatibility matrix (H5)

Drives the official Firecrawl and Tavily SDKs against a debug `furrowly api` over a local fixture
site and a stub SearXNG provider. Results are in [docs/compat-matrix.md](../../docs/compat-matrix.md).

## Run

```sh
cargo build -p furrowly-cli          # debug build: only debug builds honour FURROWLY_TEST_ALLOW_PRIVATE
scripts/sdk-matrix/run.sh            # needs node/npm, python3, network for npm and PyPI
# FURROWLY_BIN=/path/to/debug/furrowly overrides the binary (default: $CARGO_TARGET_DIR or ./target, debug/furrowly)
```

`run.sh` makes a temp dir (removed on exit; nothing is installed in the repo), installs the pinned
SDKs there, starts `fixture_server.py` (the fixture site plus a SearXNG `/search` stub, both on
127.0.0.1) and `furrowly api` with a throwaway data dir and a config whose only provider is the
stub, then prints one JSON line per route (`PASS`, `FAIL` or `UNSUPPORTED`). A leg whose install
fails prints a `NOT RUN` line. An `UNSUPPORTED` result is only recorded when Furrowly answers
404 "Not supported by Furrowly"; any other error is a `FAIL`.

## Pinned versions

| SDK | Version |
| --- | --- |
| `@mendable/firecrawl-js` (npm) | 4.60.0 |
| `@tavily/core` (npm) | 1.1.0 |
| `firecrawl-py` (PyPI) | 4.62.0 |
| `tavily-python` (PyPI) | 0.8.5 |

Change them in `run.sh` (`FC_JS`, `TV_JS`, `FC_PY`, `TV_PY`) and record the new results.

## Files

- `run.sh`: orchestration. `fixture_server.py`: stdlib fixture site and search stub.
- `matrix.mjs`: JS leg. `matrix.py`: Python leg (run with `python -I`).
