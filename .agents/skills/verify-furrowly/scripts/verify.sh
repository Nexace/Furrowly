#!/usr/bin/env bash
# End-to-end verification script for Furrowly (CLI, local HTTP API, MCP stdio, doctor/backup).
# Uses isolated FURROWLY_DATA_DIR, FURROWLY_CONFIG_DIR, and HOME under a scratch directory,
# free ephemeral ports for the fixture server and `furrowly api`, and cleans up only its own PIDs.
#
# Environment variables:
#   VERIFY_EVIDENCE_DIR  Where to write transcripts and summary.txt
#                        (default: ${TMPDIR:-/tmp}/furrowly-verify-evidence/<UTC>-<pid>)
#   VERIFY_SKIP_BUILD    Set to 1 to reuse target/debug/furrowly without running cargo build.
#   VERIFY_MARKER        Override the unique marker phrase served by fixture_server.py.
#   VERIFY_PUBLIC_URL    Override the public fetch check URL (default: https://example.com).

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../../.." && pwd)"
BIN="${REPO_ROOT}/target/debug/furrowly"
FIXTURE_PY="${SCRIPT_DIR}/fixture_server.py"

MARKER="${VERIFY_MARKER:-furrowly-verify-quillback-9482}"
NO_MATCH_QUERY="furrowly-nonexistent-zxq99817263"
PUBLIC_URL="${VERIFY_PUBLIC_URL:-https://example.com}"

RUN_ID="$(date -u +%Y%m%dT%H%M%SZ)-$$"
EVIDENCE_DIR="${VERIFY_EVIDENCE_DIR:-${TMPDIR:-/tmp}/furrowly-verify-evidence/${RUN_ID}}"
mkdir -p "${EVIDENCE_DIR}"

SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/furrowly-verify-scratch.XXXXXX")"
mkdir -p "${SCRATCH}/data" "${SCRATCH}/cfg" "${SCRATCH}/home"

SUMMARY="${EVIDENCE_DIR}/summary.txt"
: > "${SUMMARY}"

FIXTURE_PID=""
API_PID=""
FAIL_COUNT=0

stop_pid() {
  local pid="$1"
  if [ -n "${pid}" ] && kill -0 "${pid}" 2>/dev/null; then
    kill "${pid}" 2>/dev/null || true
    for _ in $(seq 1 30); do
      if ! kill -0 "${pid}" 2>/dev/null; then
        break
      fi
      sleep 0.1
    done
    if kill -0 "${pid}" 2>/dev/null; then
      kill -9 "${pid}" 2>/dev/null || true
    fi
    wait "${pid}" 2>/dev/null || true
  fi
}

cleanup() {
  stop_pid "${API_PID}"
  stop_pid "${FIXTURE_PID}"
  rm -rf "${SCRATCH}"
}
trap cleanup EXIT INT TERM

record() {
  local status="$1"
  local name="$2"
  local detail="$3"
  printf '%-4s %-28s %s\n' "${status}" "${name}" "${detail}" | tee -a "${SUMMARY}"
  if [ "${status}" = "FAIL" ]; then
    FAIL_COUNT=$((FAIL_COUNT + 1))
  fi
}

run_capture() {
  local transcript="$1"
  shift
  local out_file="${SCRATCH}/step.out"
  local err_file="${SCRATCH}/step.err"
  local rc=0
  "$@" >"${out_file}" 2>"${err_file}" || rc=$?
  {
    printf 'CMD:'
    printf ' %q' "$@"
    printf '\nEXIT: %d\n--- STDOUT ---\n' "${rc}"
    cat "${out_file}"
    printf '\n--- STDERR ---\n'
    cat "${err_file}"
    printf '\n'
  } >> "${transcript}"
  return "${rc}"
}

pick_free_port() {
  python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}

# 0. Build (before overriding HOME so rustup/cargo keep the caller's toolchain).
# Debug build is required for FURROWLY_TEST_ALLOW_PRIVATE=1 loopback fixtures.
BUILD_LOG="${EVIDENCE_DIR}/00-build.txt"
if [ "${VERIFY_SKIP_BUILD:-0}" = "1" ] && [ -x "${BIN}" ]; then
  echo "SKIP build (VERIFY_SKIP_BUILD=1, reusing ${BIN})" > "${BUILD_LOG}"
  record SKIP "build" "VERIFY_SKIP_BUILD=1 (reused ${BIN})"
else
  if run_capture "${BUILD_LOG}" cargo build -p furrowly-cli --manifest-path "${REPO_ROOT}/Cargo.toml"; then
    record PASS "build" "debug binary ready (${BIN})"
  else
    record FAIL "build" "cargo build -p furrowly-cli failed (see 00-build.txt)"
    echo "Evidence: ${EVIDENCE_DIR}"
    exit 1
  fi
fi

# Isolate from the user's real index, config, and secrets.
export FURROWLY_DATA_DIR="${SCRATCH}/data"
export FURROWLY_CONFIG_DIR="${SCRATCH}/cfg"
export HOME="${SCRATCH}/home"
export USERPROFILE="${SCRATCH}/home"
unset FURROWLY_API_TOKEN FURROWLY_LLM_API_KEY FURROWLY_RAINDROP_TOKEN FURROWLY_GITHUB_TOKEN
unset XDG_CONFIG_HOME APPDATA LOCALAPPDATA

# Debug-build-only verification scaffolding so loopback fixtures bypass the SSRF guard.
export FURROWLY_TEST_ALLOW_PRIVATE=1

CONFIG_FILE="${SCRATCH}/furrowly.toml"
cat > "${CONFIG_FILE}" <<'EOF'
[crawl]
per_host_delay_ms = 0
EOF

# Record binary version and git revision.
GIT_REV="$(git -C "${REPO_ROOT}" rev-parse --short HEAD 2>/dev/null || echo unknown)"
GIT_BRANCH="$(git -C "${REPO_ROOT}" rev-parse --abbrev-ref HEAD 2>/dev/null || echo unknown)"
GIT_DIRTY="$(git -C "${REPO_ROOT}" status --porcelain 2>/dev/null | wc -l | tr -d ' ')"
BIN_VERSION="$("${BIN}" --version 2>&1 || echo unknown)"
cat > "${EVIDENCE_DIR}/version.txt" <<EOF
binary: ${BIN}
version: ${BIN_VERSION}
git_rev: ${GIT_REV}
git_branch: ${GIT_BRANCH}
git_dirty_files: ${GIT_DIRTY}
run_utc: $(date -u +%Y-%m-%dT%H:%M:%SZ)
evidence_dir: ${EVIDENCE_DIR}
furrowly_data_dir: ${FURROWLY_DATA_DIR}
furrowly_config_dir: ${FURROWLY_CONFIG_DIR}
home: ${HOME}
EOF

# 1. Doctor (initial read-only check + version on empty isolated dir).
DOC_INIT_LOG="${EVIDENCE_DIR}/01-doctor-initial.txt"
if run_capture "${DOC_INIT_LOG}" "${BIN}" --version; then
  DOC_RC=0
  run_capture "${DOC_INIT_LOG}" "${BIN}" --config "${CONFIG_FILE}" doctor || DOC_RC=$?
  if [ "${DOC_RC}" -eq 0 ]; then
    record PASS "doctor-initial" "${BIN_VERSION}, doctor exit 0 on isolated dir"
  elif [ "${DOC_RC}" -eq 3 ] && grep -q "there is no index at ${FURROWLY_DATA_DIR}/furrowly.db" "${DOC_INIT_LOG}"; then
    record PASS "doctor-initial" "${BIN_VERSION}, isolated dir confirmed (exit 3: no index yet)"
  else
    record FAIL "doctor-initial" "doctor exited ${DOC_RC} (see 01-doctor-initial.txt)"
  fi
else
  record FAIL "doctor-initial" "${BIN} --version failed (see 01-doctor-initial.txt)"
fi

# Start local deterministic fixture server on a free loopback port.
FIXTURE_LOG="${EVIDENCE_DIR}/fixture-server.log"
FIXTURE_OUT="${SCRATCH}/fixture.out"
VERIFY_MARKER="${MARKER}" python3 "${FIXTURE_PY}" 0 >"${FIXTURE_OUT}" 2>"${FIXTURE_LOG}" &
FIXTURE_PID=$!

FIXTURE_PORT=""
for _ in $(seq 1 50); do
  if [ -s "${FIXTURE_OUT}" ]; then
    FIXTURE_PORT="$(sed -n 's/^PORT=\([0-9][0-9]*\)$/\1/p' "${FIXTURE_OUT}" | head -n 1)"
    if [ -n "${FIXTURE_PORT}" ]; then
      break
    fi
  fi
  if ! kill -0 "${FIXTURE_PID}" 2>/dev/null; then
    break
  fi
  sleep 0.1
done

if [ -z "${FIXTURE_PORT}" ]; then
  record FAIL "fixture-server" "failed to start fixture_server.py (see fixture-server.log)"
  echo "Evidence: ${EVIDENCE_DIR}"
  exit 1
fi
FIXTURE_URL="http://127.0.0.1:${FIXTURE_PORT}/fixture.html"
printf 'fixture_pid: %s\nfixture_url: %s\n' "${FIXTURE_PID}" "${FIXTURE_URL}" >> "${EVIDENCE_DIR}/version.txt"

# 2a. CLI fetch + index (local loopback fixture; uses debug-only FURROWLY_TEST_ALLOW_PRIVATE=1).
FETCH_LOG="${EVIDENCE_DIR}/02-cli-fetch-fixture.txt"
if run_capture "${FETCH_LOG}" "${BIN}" --config "${CONFIG_FILE}" fetch "${FIXTURE_URL}" --format md; then
  if grep -q "${MARKER}" "${FETCH_LOG}"; then
    record PASS "cli-fetch-fixture" "fetched and indexed ${FIXTURE_URL}"
  else
    record FAIL "cli-fetch-fixture" "fetch succeeded but marker '${MARKER}' missing from output"
  fi
else
  record FAIL "cli-fetch-fixture" "fetch failed (see 02-cli-fetch-fixture.txt)"
fi

# 2b. CLI fetch public URL (https://example.com) — SKIP if offline / unreachable.
PUB_LOG="${EVIDENCE_DIR}/02b-cli-fetch-public.txt"
# Run without FURROWLY_TEST_ALLOW_PRIVATE so the real SSRF guard stays active.
if run_capture "${PUB_LOG}" env -u FURROWLY_TEST_ALLOW_PRIVATE "${BIN}" --config "${CONFIG_FILE}" fetch "${PUBLIC_URL}" --no-index --format md; then
  if grep -qi "Example Domain" "${PUB_LOG}"; then
    record PASS "cli-fetch-public" "fetched ${PUBLIC_URL} with SSRF guard active"
  else
    record FAIL "cli-fetch-public" "fetched ${PUBLIC_URL} but expected content missing"
  fi
else
  if grep -qi "resolves only to blocked addresses" "${PUB_LOG}"; then
    # Some sandboxes resolve public names to 198.18.0.0/15 (benchmarking range) and proxy egress.
    # Furrowly's SSRF guard blocks that range, so the public path cannot be proven here.
    record SKIP "cli-fetch-public" "${PUBLIC_URL} resolves to an address the SSRF guard blocks (sandbox DNS); see 02b-cli-fetch-public.txt"
  elif grep -Eqi "dns|could not resolve|connect|network|timed out|timeout|unreachable|name or service not known|failed to lookup|error sending request|tls" "${PUB_LOG}"; then
    record SKIP "cli-fetch-public" "no network / unreachable (${PUBLIC_URL}); see 02b-cli-fetch-public.txt"
  else
    record FAIL "cli-fetch-public" "public fetch failed for non-network reason (see 02b-cli-fetch-public.txt)"
  fi
fi

# 3. CLI search over the local index (hit + miss + JSON).
SEARCH_LOG="${EVIDENCE_DIR}/03-cli-search.txt"
if run_capture "${SEARCH_LOG}" "${BIN}" --config "${CONFIG_FILE}" search "${MARKER}" --mode local; then
  if grep -q "${FIXTURE_URL}" "${SEARCH_LOG}"; then
    record PASS "cli-search-hit-text" "found ${FIXTURE_URL} via --mode local"
  else
    record FAIL "cli-search-hit-text" "fixture URL missing from search output"
  fi
else
  record FAIL "cli-search-hit-text" "search command failed (see 03-cli-search.txt)"
fi

SEARCH_JSON_OUT="${SCRATCH}/search-hit.json"
SEARCH_JSON_ERR="${SCRATCH}/search-hit.err"
SEARCH_JSON_RC=0
"${BIN}" --config "${CONFIG_FILE}" search "${MARKER}" --mode local --json >"${SEARCH_JSON_OUT}" 2>"${SEARCH_JSON_ERR}" || SEARCH_JSON_RC=$?
{
  printf 'CMD: %s --config %s search %q --mode local --json\nEXIT: %d\n--- STDOUT ---\n' "${BIN}" "${CONFIG_FILE}" "${MARKER}" "${SEARCH_JSON_RC}"
  cat "${SEARCH_JSON_OUT}"
  printf '\n--- STDERR ---\n'
  cat "${SEARCH_JSON_ERR}"
  printf '\n'
} >> "${SEARCH_LOG}"

if [ "${SEARCH_JSON_RC}" -eq 0 ] && python3 - "${SEARCH_JSON_OUT}" "${FIXTURE_URL}" <<'PY'
import json, sys
data = json.load(open(sys.argv[1]))
results = data.get("results", data if isinstance(data, list) else [])
assert any(sys.argv[2] in json.dumps(r) for r in results), f"fixture url not in results: {results!r}"
PY
then
  record PASS "cli-search-hit-json" "JSON search contains ${FIXTURE_URL}"
else
  record FAIL "cli-search-hit-json" "JSON search check failed (see 03-cli-search.txt)"
fi

MISS_JSON_OUT="${SCRATCH}/search-miss.json"
MISS_JSON_ERR="${SCRATCH}/search-miss.err"
MISS_JSON_RC=0
"${BIN}" --config "${CONFIG_FILE}" search "${NO_MATCH_QUERY}" --mode local --json >"${MISS_JSON_OUT}" 2>"${MISS_JSON_ERR}" || MISS_JSON_RC=$?
{
  printf 'CMD: %s --config %s search %q --mode local --json\nEXIT: %d\n--- STDOUT ---\n' "${BIN}" "${CONFIG_FILE}" "${NO_MATCH_QUERY}" "${MISS_JSON_RC}"
  cat "${MISS_JSON_OUT}"
  printf '\n--- STDERR ---\n'
  cat "${MISS_JSON_ERR}"
  printf '\n'
} >> "${SEARCH_LOG}"

if [ "${MISS_JSON_RC}" -eq 0 ] && python3 - "${MISS_JSON_OUT}" <<'PY'
import json, sys
data = json.load(open(sys.argv[1]))
results = data.get("results", data if isinstance(data, list) else [])
assert len(results) == 0, f"expected empty results, got {results!r}"
PY
then
  record PASS "cli-search-miss-json" "no-match query returned empty results"
else
  record FAIL "cli-search-miss-json" "no-match query did not return empty results (see 03-cli-search.txt)"
fi

# 4. Local HTTP API (`furrowly api --port <free>`).
API_LOG="${EVIDENCE_DIR}/04-http-api.txt"
API_PORT="$(pick_free_port)"
API_TOKEN="$("${BIN}" --config "${CONFIG_FILE}" api token)"
"${BIN}" --config "${CONFIG_FILE}" api --port "${API_PORT}" >"${SCRATCH}/api.stdout" 2>"${SCRATCH}/api.stderr" &
API_PID=$!
printf 'api_pid: %s\napi_port: %s\n' "${API_PID}" "${API_PORT}" >> "${EVIDENCE_DIR}/version.txt"

API_READY=0
for _ in $(seq 1 100); do
  if curl -sf "http://127.0.0.1:${API_PORT}/api/v1/ping" >"${SCRATCH}/ping.json" 2>/dev/null; then
    API_READY=1
    break
  fi
  if ! kill -0 "${API_PID}" 2>/dev/null; then
    break
  fi
  sleep 0.1
done

if [ "${API_READY}" -eq 1 ]; then
  {
    printf 'CMD: curl -sf http://127.0.0.1:%s/api/v1/ping\nEXIT: 0\n--- STDOUT ---\n' "${API_PORT}"
    cat "${SCRATCH}/ping.json"
    printf '\n'
  } >> "${API_LOG}"
  if python3 - "${SCRATCH}/ping.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d.get("api_version") == 1, d
assert "furrowly/" in d.get("server", ""), d
PY
  then
    record PASS "http-api-ping" "GET /api/v1/ping returned valid payload on port ${API_PORT}"
  else
    record FAIL "http-api-ping" "unexpected ping payload (see 04-http-api.txt)"
  fi
else
  {
    printf 'API failed to become ready on port %s\n--- STDOUT ---\n' "${API_PORT}"
    cat "${SCRATCH}/api.stdout" 2>/dev/null || true
    printf '\n--- STDERR ---\n'
    cat "${SCRATCH}/api.stderr" 2>/dev/null || true
  } >> "${API_LOG}"
  record FAIL "http-api-ping" "furrowly api did not answer /api/v1/ping"
fi

if [ "${API_READY}" -eq 1 ]; then
  # Unauthenticated request must return 401.
  NOAUTH_CODE="$(curl -s -o "${SCRATCH}/noauth.body" -w '%{http_code}' -X POST "http://127.0.0.1:${API_PORT}/search" \
    -H 'Content-Type: application/json' \
    -d "{\"query\":\"${MARKER}\",\"max_results\":2}")"
  {
    printf 'CMD: POST /search (no Authorization header)\nHTTP: %s\n--- BODY ---\n' "${NOAUTH_CODE}"
    cat "${SCRATCH}/noauth.body"
    printf '\n'
  } >> "${API_LOG}"
  if [ "${NOAUTH_CODE}" = "401" ]; then
    record PASS "http-api-auth-401" "unauthenticated POST /search rejected with 401"
  else
    record FAIL "http-api-auth-401" "expected 401, got ${NOAUTH_CODE} (see 04-http-api.txt)"
  fi

  # Tavily-compatible POST /search with bearer token.
  TAVILY_CODE="$(curl -s -o "${SCRATCH}/tavily.body" -w '%{http_code}' -X POST "http://127.0.0.1:${API_PORT}/search" \
    -H "Authorization: Bearer ${API_TOKEN}" \
    -H 'Content-Type: application/json' \
    -d "{\"query\":\"${MARKER}\",\"max_results\":5}")"
  {
    printf 'CMD: POST /search (Bearer <redacted>)\nHTTP: %s\n--- BODY ---\n' "${TAVILY_CODE}"
    cat "${SCRATCH}/tavily.body"
    printf '\n'
  } >> "${API_LOG}"
  if [ "${TAVILY_CODE}" = "200" ] && python3 - "${SCRATCH}/tavily.body" "${FIXTURE_URL}" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert isinstance(d.get("results"), list), d
assert any(sys.argv[2] in json.dumps(r) for r in d["results"]), f"missing fixture url: {d}"
PY
  then
    record PASS "http-api-tavily-search" "POST /search returned 200 with indexed fixture"
  else
    record FAIL "http-api-tavily-search" "POST /search HTTP=${TAVILY_CODE} check failed (see 04-http-api.txt)"
  fi

  # Firecrawl-compatible POST /v2/scrape with bearer token.
  FC_CODE="$(curl -s -o "${SCRATCH}/firecrawl.body" -w '%{http_code}' -X POST "http://127.0.0.1:${API_PORT}/v2/scrape" \
    -H "Authorization: Bearer ${API_TOKEN}" \
    -H 'Content-Type: application/json' \
    -d "{\"url\":\"${FIXTURE_URL}\",\"formats\":[\"markdown\"]}")"
  {
    printf 'CMD: POST /v2/scrape (Bearer <redacted>)\nHTTP: %s\n--- BODY ---\n' "${FC_CODE}"
    cat "${SCRATCH}/firecrawl.body"
    printf '\n'
  } >> "${API_LOG}"
  if [ "${FC_CODE}" = "200" ] && python3 - "${SCRATCH}/firecrawl.body" "${MARKER}" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
assert d.get("success") is True, d
md = (d.get("data") or {}).get("markdown", "")
assert sys.argv[2] in md, f"marker missing from markdown: {md[:300]!r}"
PY
  then
    record PASS "http-api-firecrawl-scrape" "POST /v2/scrape returned 200 with marker markdown"
  else
    record FAIL "http-api-firecrawl-scrape" "POST /v2/scrape HTTP=${FC_CODE} check failed (see 04-http-api.txt)"
  fi

  stop_pid "${API_PID}"
  API_PID=""
fi

# 5. MCP server over stdio (`furrowly mcp`).
MCP_LOG="${EVIDENCE_DIR}/05-mcp.txt"
MCP_ERR="${SCRATCH}/mcp.stderr"
if python3 - "${BIN}" "${CONFIG_FILE}" "${MARKER}" "${FIXTURE_URL}" >"${MCP_LOG}" 2>"${MCP_ERR}" <<'PY'
import json, subprocess, sys

binary, config, marker, fixture_url = sys.argv[1:5]
proc = subprocess.Popen(
    [binary, "--config", config, "mcp"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
    bufsize=1,
)

def send(msg):
    line = json.dumps(msg)
    print(f">>> {line}")
    proc.stdin.write(line + "\n")
    proc.stdin.flush()

def recv(expect_id):
    while True:
        line = proc.stdout.readline()
        if not line:
            err = proc.stderr.read()
            raise RuntimeError(f"MCP EOF waiting for id={expect_id}; stderr={err}")
        line = line.strip()
        if not line:
            continue
        print(f"<<< {line}")
        msg = json.loads(line)
        if msg.get("id") == expect_id:
            return msg

try:
    send({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "verify-furrowly", "version": "1.0.0"},
        },
    })
    init = recv(1)
    assert "result" in init, f"init error: {init}"

    send({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}})

    send({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}})
    tools_resp = recv(2)
    tools = tools_resp["result"]["tools"]
    print(f"TOOL_COUNT={len(tools)}")
    assert len(tools) == 37, f"expected 37 tools, got {len(tools)}"

    send({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "tools/call",
        "params": {
            "name": "search_local_index",
            "arguments": {"query": marker, "limit": 5},
        },
    })
    call_resp = recv(3)
    text = json.dumps(call_resp)
    assert "error" not in call_resp, f"tool error: {call_resp}"
    assert fixture_url in text, f"fixture url missing from search_local_index result: {text}"
finally:
    try:
        proc.stdin.close()
    except Exception:
        pass
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.terminate()
        proc.wait(timeout=5)
PY
then
  TOOL_COUNT="$(sed -n 's/^TOOL_COUNT=//p' "${MCP_LOG}" | head -n 1)"
  record PASS "mcp-stdio" "initialize + tools/list (${TOOL_COUNT} tools) + search_local_index hit"
else
  {
    printf '\n--- PYTHON STDERR ---\n'
    cat "${MCP_ERR}"
  } >> "${MCP_LOG}"
  record FAIL "mcp-stdio" "MCP stdio check failed (see 05-mcp.txt)"
fi

# 6. Persistence across fresh process + healthy doctor + backup create/verify.
PERSIST_LOG="${EVIDENCE_DIR}/06-persistence-doctor-backup.txt"
if run_capture "${PERSIST_LOG}" "${BIN}" --config "${CONFIG_FILE}" search "${MARKER}" --mode local \
  && grep -q "${FIXTURE_URL}" "${PERSIST_LOG}"; then
  record PASS "persistence-search" "new process still finds ${FIXTURE_URL}"
else
  record FAIL "persistence-search" "persistence search failed (see 06-persistence-doctor-backup.txt)"
fi

if run_capture "${PERSIST_LOG}" "${BIN}" --config "${CONFIG_FILE}" doctor; then
  record PASS "doctor-healthy" "doctor exit 0 after indexing"
else
  record FAIL "doctor-healthy" "doctor non-zero after indexing (see 06-persistence-doctor-backup.txt)"
fi

BACKUP_FILE="${SCRATCH}/furrowly-backup.db"
if run_capture "${PERSIST_LOG}" "${BIN}" --config "${CONFIG_FILE}" backup create "${BACKUP_FILE}" \
  && run_capture "${PERSIST_LOG}" "${BIN}" --config "${CONFIG_FILE}" backup verify "${BACKUP_FILE}"; then
  record PASS "backup-create-verify" "backup create and verify succeeded"
else
  record FAIL "backup-create-verify" "backup create/verify failed (see 06-persistence-doctor-backup.txt)"
fi

# 7. Desktop apps cannot run headless on Linux.
record SKIP "desktop-apps" "macOS SwiftUI (apps/macos) and Tauri (apps/desktop) require a display/OS"

echo ""
echo "Evidence saved to: ${EVIDENCE_DIR}"
echo "Summary: ${SUMMARY}"
if [ "${FAIL_COUNT}" -gt 0 ]; then
  echo "FAILED: ${FAIL_COUNT} check(s) failed."
  exit 1
fi
echo "ALL EXECUTED CHECKS PASSED."
