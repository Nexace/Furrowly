#!/usr/bin/env bash
# Phase 6 benchmark: release binary size, idle RSS of `furrowly api` after 5 s, peak RSS during
# a 20-URL batch scrape, browser cold launch to first rendered page, render versus plain scrape
# wall time on 10 pages, and the browser's own RSS (an external process, reported separately).
# Prints a Markdown table. macOS and Linux only.
#
# The binary-size and idle numbers come from the real `furrowly api`. The batch and browser
# numbers come from `api_bench`, which runs the same router in-process: a release build cannot
# fetch a loopback site, so the pages are served by an in-process wiremock whose memory is
# included in the batch RSS.
set -euo pipefail

cd "$(dirname "$0")/.."

case "$(uname -s)" in
  Darwin | Linux) ;;
  *)
    echo "bench-phase6.sh: skipped on $(uname -s) (needs /usr/bin/time and ps)"
    exit 0
    ;;
esac

cargo build --release -p furrowly-cli
cargo build --release -p furrowly-http --example api_bench

bin=target/release/furrowly
example=target/release/examples/api_bench
work=$(mktemp -d)
api_pid=""
cleanup() {
  [ -n "$api_pid" ] && kill "$api_pid" 2>/dev/null
  rm -rf "$work"
}
trap cleanup EXIT
export FURROWLY_DATA_DIR="$work/data"
export FURROWLY_CONFIG_DIR="$work/config"
mkdir -p "$FURROWLY_DATA_DIR" "$FURROWLY_CONFIG_DIR"

# --- 1. binary size ----------------------------------------------------------------------
size_bytes=$(wc -c <"$bin" | tr -d ' ')
size_mb=$(awk -v bytes="$size_bytes" 'BEGIN { printf "%.1f", bytes / 1048576 }')
size_verdict=$(awk -v bytes="$size_bytes" 'BEGIN { print (bytes < 15 * 1048576) ? "pass" : "MISS" }')

# --- 2. idle RSS of `furrowly api` after 5 s ---------------------------------------------
port=$(python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
"$bin" api --port "$port" >"$work/api.out" 2>"$work/api.err" &
api_pid=$!
for _ in $(seq 1 100); do
  curl -sf "http://127.0.0.1:$port/api/v1/ping" >/dev/null && break
  sleep 0.1
done
sleep 5
idle_kib=$(ps -o rss= -p "$api_pid" | tr -d ' ')
idle_mb=$(awk -v kib="${idle_kib:-0}" 'BEGIN { printf "%.1f", kib / 1024 }')
kill "$api_pid" 2>/dev/null || true
wait "$api_pid" 2>/dev/null || true
api_pid=""

idle_verdict=$(awk -v mb="$idle_mb" 'BEGIN { print (mb <= 70) ? "pass" : "MISS" }')

# --- 3. peak RSS during a 20-URL batch scrape --------------------------------------------
# Peak RSS of one process: `-l` on macOS (bytes), `-v` on Linux (KiB).
if /usr/bin/time -l true >/dev/null 2>&1; then
  rss_cmd=(/usr/bin/time -l)
  rss_awk='/maximum resident set size/ { printf "%.1f", $1 / 1048576; exit }'
elif /usr/bin/time -v true >/dev/null 2>&1; then
  rss_cmd=(/usr/bin/time -v)
  rss_awk='/Maximum resident set size/ { printf "%.1f", $NF / 1024; exit }'
else
  rss_cmd=()
  rss_awk=''
fi
if [ -n "$rss_awk" ]; then
  "${rss_cmd[@]}" -o "$work/batch.time" "$example" batch >"$work/batch.out" 2>"$work/batch.err"
  batch_mb=$(awk "$rss_awk" "$work/batch.time")
else
  "$example" batch >"$work/batch.out" 2>"$work/batch.err"
  batch_mb="n/a"
fi
cat "$work/batch.out" >&2
batch_verdict=$(awk -v mb="$batch_mb" 'BEGIN { print (mb != "n/a" && mb <= 200) ? "pass" : "MISS" }')
batch_s=$(sed -n 's/^batch_elapsed_s //p' "$work/batch.out")
batch_done=$(sed -n 's/^batch_completed //p' "$work/batch.out")

# --- 4. browser: cold launch, render vs plain, the browser's own RSS ---------------------
"$example" render >"$work/render.out" 2>"$work/render.err" || {
  cat "$work/render.err" >&2
  echo "api_bench render failed" >&2
  exit 1
}
cat "$work/render.out" >&2
if grep -q '^render_skipped' "$work/render.out"; then
  cold="n/a (no browser)"
  render_s="n/a"
  plain_s="n/a"
  chrome="n/a"
else
  cold="$(sed -n 's/^cold_launch_to_first_render_s //p' "$work/render.out") s"
  render_s=$(sed -n 's/^render_10_s //p' "$work/render.out")
  plain_s=$(sed -n 's/^plain_10_s //p' "$work/render.out")
  chrome="$(sed -n 's/^browser_rss_mb //p' "$work/render.out") MB"
fi

cat <<EOT

| Measurement | Target | Value | Result |
| --- | --- | --- | --- |
| Release binary size | under 15 MB (Phase 2: 11.7 MB) | $size_mb MB ($size_bytes bytes) | $size_verdict |
| \`furrowly api\`, idle RSS after 5 s | 30-70 MB (spec search RAM) | $idle_mb MB | $idle_verdict |
| 20-URL batch scrape, peak RSS (in-process, includes the mock site) | 100-200 MB (Phase 2 crawl) | $batch_mb MB, ${batch_done:-?}/20 pages in ${batch_s:-n/a} s | $batch_verdict |
| Browser cold launch to first rendered page | n/a | $cold | n/a |
| 10 rendered scrapes, wall time | n/a | ${render_s:-n/a} s | n/a |
| 10 plain scrapes, wall time | n/a | ${plain_s:-n/a} s | n/a |
| Browser processes, RSS (external to \`furrowly\`) | n/a | $chrome | n/a |
EOT
