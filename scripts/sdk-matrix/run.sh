#!/usr/bin/env bash
# Official-SDK compatibility matrix. Installs PINNED SDKs into a temp dir (never the repo),
# starts the fixture server and a DEBUG `furrowly api` (FURROWLY_TEST_ALLOW_PRIVATE lets it
# reach loopback), runs the JS and Python legs, prints JSON results lines (one per route).
# Needs: node/npm, python3, a debug build: cargo build -p furrowly-cli
set -uo pipefail
cd "$(dirname "$0")/../.."
root=$PWD
here=$root/scripts/sdk-matrix
bin=${FURROWLY_BIN:-${CARGO_TARGET_DIR:-$root/target}/debug/furrowly}
[ -x "$bin" ] || { echo "run.sh: build first: cargo build -p furrowly-cli" >&2; exit 2; }
work=$(mktemp -d)
pids=()
cleanup() { for p in "${pids[@]}"; do kill "$p" 2>/dev/null; done; rm -rf "$work"; }
trap cleanup EXIT

export FURROWLY_DATA_DIR=$work/data FURROWLY_CONFIG_DIR=$work/config HOME=$work/home
mkdir -p "$FURROWLY_DATA_DIR" "$FURROWLY_CONFIG_DIR" "$HOME"
unset FURROWLY_API_TOKEN HTTP_PROXY HTTPS_PROXY http_proxy https_proxy ALL_PROXY
export NO_PROXY=127.0.0.1,localhost no_proxy=127.0.0.1,localhost
export FURROWLY_TEST_ALLOW_PRIVATE=1

freeport() { python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])'; }
fport=$(freeport); aport=$(freeport)
python3 "$here/fixture_server.py" "$fport" & pids+=($!)
cat > "$FURROWLY_CONFIG_DIR/furrowly.toml" <<TOML
[[providers]]
type = "searxng"
base_url = "http://127.0.0.1:$fport"
TOML
token=$("$bin" api token)
"$bin" api --port "$aport" >"$work/api.out" 2>"$work/api.err" & pids+=($!)
for _ in $(seq 1 100); do curl -sf "http://127.0.0.1:$aport/api/v1/ping" >/dev/null && break; sleep 0.1; done
curl -sf "http://127.0.0.1:$aport/api/v1/ping" >/dev/null || { cat "$work/api.err" >&2; exit 2; }

# Pinned versions (registry latest on 2026-12-14).
FC_JS=4.60.0; TV_JS=1.1.0; FC_PY=4.62.0; TV_PY=0.8.5
export BASE="http://127.0.0.1:$aport" TOKEN="$token" SITE="http://127.0.0.1:$fport"

mkdir -p "$work/js" && (cd "$work/js" && npm init -y >/dev/null && \
  npm install --silent "@mendable/firecrawl-js@$FC_JS" "@tavily/core@$TV_JS" >&2) && \
  cp "$here/matrix.mjs" "$work/js/" && (cd "$work/js" && node matrix.mjs) || echo '{"leg":"js","route":"*","status":"NOT RUN","detail":"npm install or run failed"}'

python3 -m venv "$work/venv" >&2 && "$work/venv/bin/pip" install -q "firecrawl-py==$FC_PY" "tavily-python==$TV_PY" >&2 && \
  "$work/venv/bin/python" -I "$here/matrix.py" || echo '{"leg":"py","route":"*","status":"NOT RUN","detail":"pip install or run failed"}'
