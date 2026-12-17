#!/usr/bin/env bash
# Phase 7 benchmark (macOS first; Linux works where /usr/bin/time, ps and curl do). Prints a
# Markdown table with PASS / MISS / n/a, progress and notes on stderr.
#
# Measures, on release builds:
#   - release binary sizes of `furrowly` and `furrowly-rerank` against the 18 MB target, the
#     Phase 6 size (14,744,736 B, docs/benchmarks/phase-6.md) and the Phase 5-end size;
#   - idle RSS of `furrowly serve` after 5 s: bare, with 10 monitors, with `team.bind` set (TLS);
#   - monitor check cost: CPU and wall time per check of a 20 KB page (`monitor_bench`);
#   - parse time and worker peak RSS of a generated 5 MB .xlsx and 200-page .docx
#     (`make_office_fixtures`, `office_bench`: the real isolated `furrowly __worker`);
#   - embedding throughput and backlog worker RSS, read from the files `scripts/eval.sh semantic`
#     wrote (target/eval/embed/*.json), nothing is re-embedded here for them;
#   - query latency p50/p95 through the Engine with and without semantic search
#     (`engine_semantic_latency` on target/eval/nq-10k, the owed end-to-end re-measurement);
#   - TLS handshake and first search on the team listener (curl, if present).
#
# Build order: `furrowly` is built alone (`-p furrowly-cli`), then `furrowly-rerank` in its own
# invocation, then the examples, each in a separate cargo run, so the `furrowly` size is
# comparable with the earlier baselines (features unify across the packages of one build).
#
# Safety: everything this script creates lives under target/bench/phase7 (plus cargo's own build
# output); it deletes only paths below that directory; every server it starts listens on
# 127.0.0.1 and is killed on exit; it makes no network request beyond loopback. Servers run with
# a scrubbed environment (`env -i`) and an isolated data dir, config dir, home and socket, so the
# user's own Furrowly (and its service manager) is never touched. The CLI's `monitor add` is not
# used: in a release build it would try to start a detached core through the service manager.
#
# Limits: a release binary refuses loopback fetches (SSRF guard), so the 10 monitors point at
# 127.0.0.1:9 and their checks fail at once; that measures idle memory with 10 monitors, not
# checks. Likewise the monitor check cost comes from an in-process run of the same engine call.
set -euo pipefail

cd "$(dirname "$0")/.."
root=$PWD

case "$(uname -s)" in
  Darwin | Linux) ;;
  *)
    echo "bench-phase7.sh: skipped on $(uname -s) (needs /usr/bin/time and ps)"
    exit 0
    ;;
esac

# --- baselines and targets -----------------------------------------------------------------
# The two size baselines come from different commits, so the "Phase 5" and "Phase 6" labels are
# loose: neither is a build of a tagged phase end.
P5_BYTES=16086576        # `furrowly`; docs/benchmarks/phase-5.md:85
P6_BYTES=14744736        # `furrowly`; docs/benchmarks/phase-6.md:18
TARGET_BYTES=18000000    # 18 MB (Phase 7 Part 2 re-baseline; was 15 MB, see docs/plans/phase-7-ledger.md R32)
IDLE_MAX_MB=70           # spec search RAM 30-70 MB (the Phase 6 idle target)
WORKER_MAX_MIB=512       # `resources.worker_memory_mb`
OFFICE_MAX_MS=30000      # the worker pool's Office timeout
EMBED_RSS_MAX_MB=500     # semantic gate: embedding worker peak RSS
ADDED_P95_MAX_MS=150     # semantic gate: warm p95 latency added
LOCAL_P95_MAX_MS=50      # Phase 1 local query target

bench="$root/target/bench/phase7"
target_dir=${CARGO_TARGET_DIR:-"$root/target"}
case "$target_dir" in /*) ;; *) target_dir="$root/$target_dir" ;; esac
rel="$target_dir/release"
eval_dir=${EVAL_DIR:-"$root/target/eval"}
bin="$rel/furrowly"
rerank="$rel/furrowly-rerank"
fixtures="$root/crates/furrowly-http/tests/fixtures"

serve_pid=""
cleanup() {
  if [ -n "$serve_pid" ]; then
    stop_pid "$serve_pid"
  fi
}
trap cleanup EXIT

log() { echo "bench-phase7: $*" >&2; }

# An empty directory below $bench; refuses anything else, so a bug cannot delete elsewhere.
fresh() {
  case "$1" in
    "$bench"/?*) ;;
    *)
      echo "bench-phase7: refusing to delete $1" >&2
      exit 1
      ;;
  esac
  rm -rf "$1"
  mkdir -p "$1"
}

# PASS if $1 <= $2, MISS if not, n/a if $1 is not a number.
le() {
  awk -v v="$1" -v lim="$2" 'BEGIN {
    if (v !~ /^-?[0-9]+([.][0-9]+)?$/) { print "n/a"; exit }
    print (v + 0 <= lim + 0) ? "PASS" : "MISS" }'
}

# Port nothing listens on, from the dynamic range.
free_port() {
  local p
  while :; do
    p=$((RANDOM % 16000 + 49152))
    if ! (exec 3<>"/dev/tcp/127.0.0.1/$p") 2>/dev/null; then
      echo "$p"
      return
    fi
  done
}

have_curl=0
command -v curl >/dev/null 2>&1 && have_curl=1

# --- 0. build ------------------------------------------------------------------------------
log "building release binaries and examples"
# One package per invocation: Cargo unifies features across the packages of one build, so
# `-p furrowly-cli -p furrowly-rerank` together could change what goes into `furrowly` and make
# its size incomparable with the earlier baselines. `furrowly` is built alone and first.
cargo build --release -p furrowly-cli
cargo build --release -p furrowly-rerank
mkdir -p "$bench"

# --- 1. binary sizes -----------------------------------------------------------------------
size_bytes=$(wc -c <"$bin" | tr -d ' ')
rerank_bytes=$(wc -c <"$rerank" | tr -d ' ')
size_verdict=$(le "$size_bytes" "$TARGET_BYTES")
size_delta=$(awk -v b="$size_bytes" -v p5="$P5_BYTES" -v p6="$P6_BYTES" 'BEGIN { printf "%+d B (%+.1f%%) vs Phase 6, %+d B (%+.1f%%) vs Phase 5", b - p6, (b - p6) * 100 / p6, b - p5, (b - p5) * 100 / p5 }')

# The examples (their dev-dependencies change feature unification) build only now, after the
# two release binaries are final and measured.
log "building the benchmark examples"
cargo build --release -p furrowly-cli \
  --example make_office_fixtures --example office_bench --example monitor_bench
cargo build --release -p furrowly-core --example engine_semantic_latency

# --- 2. idle RSS of `furrowly serve` -------------------------------------------------------
# fw <dir> <args>: the CLI in an isolated, scrubbed environment.
fw() {
  local d=$1
  shift
  env -i PATH="$PATH" HOME="$d/home" \
    FURROWLY_DATA_DIR="$d/data" FURROWLY_CONFIG_DIR="$d/config" \
    FURROWLY_SOCKET="$d/run/core.sock" FURROWLY_SERVE_IDLE_SECS=300 \
    "$bin" --config "$d/furrowly.toml" "$@"
}

# new_core <name> <extra toml>: an empty isolated dir with a config on a free API port. Sets
# $dir and $api_port.
new_core() {
  dir="$bench/$1"
  fresh "$dir"
  mkdir -p "$dir/home" "$dir/data" "$dir/config"
  api_port=$(free_port)
  cat >"$dir/furrowly.toml" <<EOF
[api]
port = $api_port

[crawl]
per_host_delay_ms = 0

[monitors]
desktop_notifications = false

$2
EOF
}

# start_core <port to wait for>: runs `furrowly serve` in $dir; sets $serve_pid.
start_core() {
  # Not through `fw`: backgrounding a function would make $! the subshell, not the core.
  env -i PATH="$PATH" HOME="$dir/home" \
    FURROWLY_DATA_DIR="$dir/data" FURROWLY_CONFIG_DIR="$dir/config" \
    FURROWLY_SOCKET="$dir/run/core.sock" FURROWLY_SERVE_IDLE_SECS=300 \
    "$bin" --config "$dir/furrowly.toml" serve >"$dir/serve.out" 2>"$dir/serve.err" &
  serve_pid=$!
  local i
  for i in $(seq 1 100); do
    if (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; then
      return
    fi
    if ! kill -0 "$serve_pid" 2>/dev/null; then
      echo "bench-phase7: furrowly serve exited early:" >&2
      cat "$dir/serve.err" >&2
      exit 1
    fi
    sleep 0.1
  done
  echo "bench-phase7: furrowly serve never listened on $1" >&2
  exit 1
}

# SIGTERM, up to 5 s for a clean exit, then SIGKILL; never a hang.
stop_pid() {
  local pid=$1 i
  kill "$pid" 2>/dev/null || return 0
  for i in $(seq 1 50); do
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.1
  done
  if kill -0 "$pid" 2>/dev/null; then
    kill -9 "$pid" 2>/dev/null || true
  fi
  wait "$pid" 2>/dev/null || true
}

stop_core() {
  stop_pid "$serve_pid"
  serve_pid=""
}

# idle_mb: RSS of the running core in MB (KiB / 1024, as in the Phase 6 benchmark).
idle_mb() {
  sleep 5
  ps -o rss= -p "$serve_pid" | awk '{ printf "%.1f", $1 / 1024 }'
}

log "idle RSS: bare core"
new_core idle-bare ""
start_core "$api_port"
bare_mb=$(idle_mb)
stop_core

log "idle RSS: core with 10 monitors"
mon_mb="n/a"
mon_note=""
if [ "$have_curl" = 1 ]; then
  new_core idle-monitors ""
  start_core "$api_port"
  token=$(fw "$dir" api token)
  added=0
  for i in 1 2 3 4 5 6 7 8 9 10; do
    if curl -sf -X POST "http://127.0.0.1:$api_port/api/v1/tools/monitor_add" \
      -H "Authorization: Bearer $token" -H 'Content-Type: application/json' \
      -d "{\"url\":\"http://127.0.0.1:9/bench-$i\",\"interval_secs\":3600,\"notify_desktop\":false}" >/dev/null; then
      added=$((added + 1))
    fi
  done
  mon_mb=$(idle_mb)
  mon_note="$added monitors"
  stop_core
  [ "$added" = 10 ] || log "WARNING: only $added of 10 monitors were added"
else
  log "curl not found: skipping the 10-monitor run"
fi

log "idle RSS and TLS latency: core with team.bind"
team_mb="n/a"
tls_first="n/a"
tls_median="n/a"
req_first="n/a"
req_median="n/a"
team_port=$(free_port)
new_core idle-team ""
cp "$fixtures/team-cert.pem" "$dir/team.pem"
cp "$fixtures/team-key.pem" "$dir/team.key"
chmod 600 "$dir/team.key"
cat >>"$dir/furrowly.toml" <<EOF
[team]
bind = "127.0.0.1:$team_port"
tls_cert = "$dir/team.pem"
tls_key = "$dir/team.key"
public_hosts = ["team.test"]
EOF
team_key=$(fw "$dir" team key add bench --scope search | grep '^fwk_' | head -1 | tr -d ' ' || true)
start_core "$team_port"
team_mb=$(idle_mb)
if [ "$have_curl" = 1 ] && [ -n "$team_key" ]; then
  : >"$dir/tls.times"
  tls_ok=1
  for i in 1 2 3 4 5 6 7 8 9 10; do
    # One fresh connection each: the handshake (time to the end of TLS, which includes the TCP
    # connect) and the search that follows (total minus handshake), in seconds.
    if ! curl -sS -o /dev/null --cacert "$dir/team.pem" \
      --resolve "team.test:$team_port:127.0.0.1" \
      -H "Authorization: Bearer $team_key" -H 'Content-Type: application/json' \
      -d '{"query":"bench","mode":"local"}' \
      -w '%{time_appconnect} %{time_total}\n' \
      "https://team.test:$team_port/api/v1/tools/web_search" >>"$dir/tls.times" 2>"$dir/tls.err"; then
      tls_ok=0
      break
    fi
  done
  if [ "$tls_ok" = 1 ]; then
    tls_first=$(head -1 "$dir/tls.times" | awk '{ printf "%.1f", $1 * 1000 }')
    req_first=$(head -1 "$dir/tls.times" | awk '{ printf "%.1f", ($2 - $1) * 1000 }')
    tls_median=$(awk '{ print $1 * 1000 }' "$dir/tls.times" | sort -n | awk '{ a[NR] = $1 } END { printf "%.1f", a[int((NR + 1) / 2)] }')
    req_median=$(awk '{ print ($2 - $1) * 1000 }' "$dir/tls.times" | sort -n | awk '{ a[NR] = $1 } END { printf "%.1f", a[int((NR + 1) / 2)] }')
  else
    log "WARNING: curl could not complete a TLS request: $(head -c 200 "$dir/tls.err")"
  fi
else
  log "curl or the team key is missing: skipping the TLS latency run"
fi
stop_core

# --- 3. monitor check cost -----------------------------------------------------------------
# cpu_seconds <time args...>: user + system CPU seconds of a command, from /usr/bin/time.
if /usr/bin/time -l true >/dev/null 2>&1; then
  timer=l
elif /usr/bin/time -v true >/dev/null 2>&1; then
  timer=v
else
  timer=""
fi
cpu_seconds() {
  local f="$bench/time.out" rc=0
  rm -f "$f" "$bench/time.stdout"
  case "$timer" in
    l) /usr/bin/time -l -o "$f" "$@" >"$bench/time.stdout" 2>"$bench/time.stderr" || rc=$? ;;
    v) /usr/bin/time -v -o "$f" "$@" >"$bench/time.stdout" 2>"$bench/time.stderr" || rc=$? ;;
    *) "$@" >"$bench/time.stdout" 2>"$bench/time.stderr" || rc=$? ;;
  esac
  # A failed run has no valid timing: never turn its partial output into a number.
  if [ "$rc" != 0 ]; then
    log "WARNING: $* exited with status $rc: $(head -c 200 "$bench/time.stderr")"
    rm -f "$bench/time.stdout"
    echo "n/a"
    return
  fi
  case "$timer" in
    l) awk '/ real / { print $3 + $5; found = 1; exit } END { if (!found) print "n/a" }' "$f" ;;
    v) awk '/User time/ { u = $NF; n++ } /System time/ { s = $NF; n++ } END { if (n == 2) print u + s; else print "n/a" }' "$f" ;;
    *) echo "n/a" ;;
  esac
}

log "monitor check cost"
mon_example="$rel/examples/monitor_bench"
fresh "$bench/monitor-1"
fresh "$bench/monitor-101"
cpu_one=$(cpu_seconds "$mon_example" "$bench/monitor-1" 1)
cpu_many=$(cpu_seconds "$mon_example" "$bench/monitor-101" 101)
wall_mean=$(sed -n 's/.*wall_ms_mean=//p' "$bench/time.stdout" 2>/dev/null || true)
# The two runs differ by 100 checks; everything else (start-up, the first baseline) cancels.
check_cpu_ms=$(awk -v a="$cpu_one" -v b="$cpu_many" 'BEGIN {
  if (a !~ /^[0-9.]+$/ || b !~ /^[0-9.]+$/ || b < a) { print "n/a"; exit }
  printf "%.2f", (b - a) * 10 }')

# --- 4. Office files in the isolated worker ------------------------------------------------
log "Office parse (generating fixtures)"
fresh "$bench/office"
"$rel/examples/make_office_fixtures" "$bench/office" >&2
office_rc=0
office_out=$("$rel/examples/office_bench" "$bin" "$bench/office/report-200p.docx" "$bench/office/data-5mb.xlsx") || office_rc=$?
if [ "$office_rc" != 0 ]; then
  log "WARNING: office_bench exited with status $office_rc; the rows below hold only what it printed"
fi
echo "$office_out" >&2
# office_field <file name> <key>: a key=value from office_bench's line for that file.
office_field() {
  { echo "$office_out" | grep "^file=$1 " || true; } | tr ' ' '\n' | sed -n "s/^$2=//p"
}
docx_bytes=$(office_field report-200p.docx bytes)
docx_cold=$(office_field report-200p.docx cold_parse_ms)
docx_warm=$(office_field report-200p.docx warm_parse_ms)
docx_rss=$(office_field report-200p.docx worker_peak_rss_mib)
xlsx_bytes=$(office_field data-5mb.xlsx bytes)
xlsx_cold=$(office_field data-5mb.xlsx cold_parse_ms)
xlsx_warm=$(office_field data-5mb.xlsx warm_parse_ms)
xlsx_rss=$(office_field data-5mb.xlsx worker_peak_rss_mib)
xlsx_notes=$(office_field data-5mb.xlsx notices)

# --- 5. embedding throughput and backlog RSS (from eval.sh semantic) -----------------------
# jnum <file> <key>: a number from a one-line JSON file.
jnum() { sed -n "s/.*\"$2\":\([0-9.eE+-]*\).*/\1/p" "$1" | head -1; }
embed_json="$eval_dir/embed/nq-10k.json"
embed_rate="n/a"
embed_rss="n/a"
if [ -f "$embed_json" ]; then
  embed_rate=$(jnum "$embed_json" passages_per_sec | awk '{ printf "%.1f", $1 }')
  embed_rss=$(jnum "$embed_json" worker_peak_rss_bytes | awk '{ printf "%.1f", $1 / 1000000 }')
else
  log "no $embed_json: run scripts/eval.sh semantic first for the embedding rows"
fi

# --- 6. engine query latency with and without semantic search ------------------------------
log "engine query latency (nq-10k)"
if [ -z "${EMBED_MODEL_DIR:-}" ]; then
  case "$(uname -s)" in
    Darwin) data_default="$HOME/Library/Application Support/dev.furrowly.furrowly" ;;
    *) data_default="${XDG_DATA_HOME:-$HOME/.local/share}/furrowly" ;;
  esac
  export EMBED_MODEL_DIR="${FURROWLY_DATA_DIR:-$data_default}/models/minilm-l6-embed-int8"
fi
latency_rc=0
latency_out=$("$rel/examples/engine_semantic_latency" "$eval_dir/nq-10k" "$bench/latency" "$rerank") || latency_rc=$?
if [ "$latency_rc" != 0 ]; then
  log "WARNING: engine_semantic_latency exited with status $latency_rc; the rows below hold only what it printed"
fi
echo "$latency_out" >&2
# lat <key>: a value from the example's `key value` lines, n/a when absent.
lat() {
  local v
  v=$(echo "$latency_out" | sed -n "s/^$1 //p" | head -1)
  echo "${v:-n/a}"
}
off_p50=$(lat semantic_off_p50_ms)
off_p95=$(lat semantic_off_p95_ms)
on_p50=$(lat semantic_on_p50_ms)
on_p95=$(lat semantic_on_p95_ms)
on_notices=$(lat semantic_on_notice_queries)
lat_queries=$(lat queries)
lat_docs=$(lat docs)
added_p95=$(awk -v a="$on_p95" -v b="$off_p95" 'BEGIN {
  if (a !~ /^[0-9.]+$/ || b !~ /^[0-9.]+$/) { print "n/a"; exit }
  printf "%.2f", a - b }')

# --- report --------------------------------------------------------------------------------
misses=""
row() { # row <measurement> <target> <value> <result>
  printf '| %s | %s | %s | %s |\n' "$1" "$2" "$3" "$4"
  if [ "$4" = MISS ]; then misses="$misses
- $1: $3 (target: $2)"; fi
}

echo
echo "| Measurement | Target | Value | Result |"
echo "| --- | --- | --- | --- |"
row "Release binary size, \`furrowly\`" "under 18 MB (18,000,000 B; was 15 MB before the Part 2 re-baseline); Phase 6 end 14,744,736 B; Phase 5 end 16,086,576 B" "$size_bytes B, $size_delta" "$size_verdict"
row "Release binary size, \`furrowly-rerank\` (source-build worker)" "n/a" "$rerank_bytes B" "n/a"
row "\`furrowly serve\`, idle RSS after 5 s, bare" "30-70 MB (spec search RAM)" "$bare_mb MB" "$(le "$bare_mb" "$IDLE_MAX_MB")"
row "\`furrowly serve\`, idle RSS after 5 s, 10 monitors (checks refused by the SSRF guard)" "30-70 MB" "$mon_mb MB" "$(le "$mon_mb" "$IDLE_MAX_MB")"
row "\`furrowly serve\`, idle RSS after 5 s, \`team.bind\` set (TLS)" "30-70 MB" "$team_mb MB" "$(le "$team_mb" "$IDLE_MAX_MB")"
row "Monitor check, CPU time per check (in-process, 20 KB page, parse included)" "n/a" "$check_cpu_ms ms CPU, ${wall_mean:-n/a} ms wall" "n/a"
row "Parse time, 200-page .docx (${docx_bytes:-?} bytes), cold / warm" "under 30 s (worker timeout)" "${docx_cold:-n/a} ms / ${docx_warm:-n/a} ms" "$(le "${docx_cold:-n/a}" "$OFFICE_MAX_MS")"
row "Worker peak RSS, 200-page .docx (sampled)" "under 512 MiB (worker limit)" "${docx_rss:-n/a} MiB" "$(le "${docx_rss:-n/a}" "$WORKER_MAX_MIB")"
row "Parse time, 5 MB .xlsx (${xlsx_bytes:-?} bytes, ${xlsx_notes:-0} notice), cold / warm" "under 30 s (worker timeout)" "${xlsx_cold:-n/a} ms / ${xlsx_warm:-n/a} ms" "$(le "${xlsx_cold:-n/a}" "$OFFICE_MAX_MS")"
row "Worker peak RSS, 5 MB .xlsx (sampled)" "under 512 MiB (worker limit)" "${xlsx_rss:-n/a} MiB" "$(le "${xlsx_rss:-n/a}" "$WORKER_MAX_MIB")"
row "Embedding throughput, nq-10k (from eval.sh semantic)" "n/a" "$embed_rate passages/s" "n/a"
row "Embedding backlog, worker peak RSS, nq-10k (from eval.sh semantic)" "under 500 MB" "$embed_rss MB" "$(le "$embed_rss" "$EMBED_RSS_MAX_MB")"
row "Engine local search p50, semantic off, larger of 2 runs (${lat_docs:-?} docs, ${lat_queries:-?} queries)" "n/a" "$off_p50 ms" "n/a"
row "Engine local search p95, semantic off, larger of 2 runs" "under 50 ms (Phase 1 local query target, set at 1,000 pages)" "$off_p95 ms" "$(le "$off_p95" "$LOCAL_P95_MAX_MS")"
row "Engine local search p50, semantic on" "n/a" "$on_p50 ms" "n/a"
row "Engine local search p95, semantic on (${on_notices:-n/a} queries with a notice)" "n/a (gate: added p95 <= 150 ms)" "$on_p95 ms" "n/a"
row "Added p95 latency of semantic search, end to end" "at most 150 ms (semantic gate)" "$added_p95 ms" "$(le "$added_p95" "$ADDED_P95_MAX_MS")"
row "Team listener, TLS handshake (incl. TCP connect), first / median of 10" "n/a" "$tls_first ms / $tls_median ms" "n/a"
row "Team listener, first search after the handshake, first / median of 10" "n/a" "$req_first ms / $req_median ms" "n/a"

echo
if [ -n "$misses" ]; then
  echo "Misses:$misses"
else
  echo "No misses."
fi
if [ "$size_verdict" = MISS ]; then
  echo
  echo "The \`furrowly\` binary is $((size_bytes - TARGET_BYTES)) B over the 18 MB target (Phase 6 end: $P6_BYTES B, Phase 5 end: $P5_BYTES B)."
fi
if [ -n "$mon_note" ] && [ "$mon_note" != "10 monitors" ]; then
  echo "Only $mon_note were added to the monitor run."
fi
