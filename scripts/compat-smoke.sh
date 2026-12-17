#!/usr/bin/env bash
# Dev-only compatibility smoke test (not part of the install). Starts `furrowly api` on a free
# port with a throwaway data dir, installs PINNED firecrawl-py and tavily-python into a
# temporary venv, points each SDK at the local API with the Furrowly token and makes real calls
# against public pages. Prints one PASS/FAIL line per call; an SDK that cannot set its base URL
# is reported as UNSUPPORTED (it is not patched). Needs python3, network and a release build.
set -uo pipefail

cd "$(dirname "$0")/.."

FIRECRAWL_PY=4.59.0
TAVILY_PY=0.8.5

command -v python3 >/dev/null || { echo "compat-smoke.sh: python3 not found" >&2; exit 2; }
cargo build --release -p furrowly-cli >&2 || exit 2

bin=$PWD/target/release/furrowly
work=$(mktemp -d)
api_pid=""
cleanup() {
  [ -n "$api_pid" ] && kill "$api_pid" 2>/dev/null
  rm -rf "$work"
}
trap cleanup EXIT

export FURROWLY_DATA_DIR="$work/data"
export FURROWLY_CONFIG_DIR="$work/config"
export HOME="$work/home"
mkdir -p "$FURROWLY_DATA_DIR" "$FURROWLY_CONFIG_DIR" "$HOME"
unset FURROWLY_API_TOKEN

port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
token=$("$bin" api token)
"$bin" api --port "$port" >"$work/api.out" 2>"$work/api.err" &
api_pid=$!
for _ in $(seq 1 100); do
  curl -sf "http://127.0.0.1:$port/api/v1/ping" >/dev/null && break
  sleep 0.1
done
curl -sf "http://127.0.0.1:$port/api/v1/ping" >/dev/null || {
  echo "compat-smoke.sh: furrowly api did not start" >&2
  cat "$work/api.err" >&2
  exit 2
}

python3 -m venv "$work/venv" >&2 || exit 2
"$work/venv/bin/pip" install -q "firecrawl-py==$FIRECRAWL_PY" "tavily-python==$TAVILY_PY" >&2 || exit 2

export BASE="http://127.0.0.1:$port" TOKEN="$token"
"$work/venv/bin/python" - <<'PY'
import inspect
import os
import sys

BASE, TOKEN = os.environ["BASE"], os.environ["TOKEN"]
PAGE = "https://example.com"
failed = 0


def check(label, call):
    global failed
    try:
        detail = call()
        print(f"PASS  {label}" + (f"  ({detail})" if detail else ""))
    except Exception as error:  # a failed call is a result, not a crash
        failed += 1
        print(f"FAIL  {label}  ({type(error).__name__}: {str(error)[:160]})")


def base_url_param(cls):
    params = inspect.signature(cls.__init__).parameters
    return next((p for p in ("api_url", "api_base_url", "base_url") if p in params), None)


from firecrawl import Firecrawl
from tavily import TavilyClient

param = base_url_param(Firecrawl)
if param is None:
    print("UNSUPPORTED  firecrawl-py: no way to set the base URL")
else:
    fc = Firecrawl(api_key=TOKEN, **{param: BASE})
    def scrape():
        markdown = fc.scrape(PAGE, formats=["markdown"]).markdown or ""
        assert markdown, "empty markdown"
        return f"{len(markdown)} chars"

    check("firecrawl scrape", scrape)
    check("firecrawl map", lambda: f"{len(fc.map(PAGE).links)} links")
    check("firecrawl crawl (limit 3, wait)", lambda: f"{len(fc.crawl(PAGE, limit=3).data)} pages")
    check("firecrawl batch scrape", lambda: f"{len(fc.batch_scrape([PAGE, PAGE + '/'], formats=['markdown']).data)} pages")
    check(
        "firecrawl extract",
        lambda: fc.extract(
            urls=[PAGE],
            schema={"type": "object", "properties": {"title": {"type": "string"}}},
            prompt="the page title",
        ).data,
    )

param = base_url_param(TavilyClient)
if param is None:
    print("UNSUPPORTED  tavily-python: no way to set the base URL")
else:
    tv = TavilyClient(api_key=TOKEN, **{param: BASE})
    check("tavily search", lambda: f"{len(tv.search('rust ownership', max_results=3)['results'])} results")
    check("tavily extract", lambda: f"{len(tv.extract(urls=[PAGE])['results'])} results")

sys.exit(1 if failed else 0)
PY
