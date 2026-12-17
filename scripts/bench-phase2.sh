#!/usr/bin/env bash
# Phase 2 benchmark: peak RSS of a 520-document crawl (parent + workers), and the cost of a
# background crawl when nothing is due. Prints a Markdown table. macOS and Linux only.
set -euo pipefail

cd "$(dirname "$0")/.."

case "$(uname -s)" in
  Darwin | Linux) ;;
  *)
    echo "bench-phase2.sh: skipped on $(uname -s) (needs ps, pgrep and /usr/bin/time)"
    exit 0
    ;;
esac

cargo build --release -p furrowly-cli
cargo build --release -p furrowly-core --example crawl_bench

bin=target/release/furrowly
example=target/release/examples/crawl_bench
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export FURROWLY_DATA_DIR="$work/data"
export FURROWLY_CONFIG_DIR="$work/config"
mkdir -p "$FURROWLY_DATA_DIR" "$FURROWLY_CONFIG_DIR"

# `furrowly` processes that already exist (an MCP server, say) are not ours to judge.
baseline=$(pgrep -x furrowly | sort || true)

# Total RSS in KB of a process and its direct children (the isolated workers).
tree_rss() {
  local list=$1
  local children
  children=$(pgrep -P "$1" 2>/dev/null | tr '\n' ',' || true)
  list="$list,${children%,}"
  ps -o rss= -p "${list%,}" 2>/dev/null | awk '{ sum += $1 } END { print sum + 0 }' || true
}

# --- 1. the crawl: 500 pages + 20 PDFs, workers in child processes ----------------------
"$example" "$FURROWLY_DATA_DIR" >"$work/crawl.out" 2>"$work/crawl.err" &
pid=$!
peak_kb=0
while kill -0 "$pid" 2>/dev/null; do
  kb=$(tree_rss "$pid")
  [ "$kb" -gt "$peak_kb" ] && peak_kb=$kb
  sleep 0.2
done
wait "$pid" || { cat "$work/crawl.err" >&2; echo "crawl_bench failed" >&2; exit 1; }
cat "$work/crawl.out" >&2

indexed=$(sed -n 's/.*pages indexed \([0-9]*\).*/\1/p' "$work/crawl.out")
elapsed=$(sed -n 's/^elapsed \([0-9.]*\) s.*/\1/p' "$work/crawl.out")
peak_mb=$(awk -v kb="$peak_kb" 'BEGIN { printf "%.1f", kb / 1024 }')

# --- 2. a background crawl with nothing due ------------------------------------------------
# The index above was just crawled, so every document is next due in a week.
TIMEFORMAT='%R'
time_file="$work/time.out"
if /usr/bin/time -l true >/dev/null 2>&1; then
  time_cmd=(/usr/bin/time -l -o "$time_file")
  rss_awk='/maximum resident set size/ { printf "%.1f", $1 / 1048576; exit }'
elif /usr/bin/time -v true >/dev/null 2>&1; then
  time_cmd=(/usr/bin/time -v -o "$time_file")
  rss_awk='/Maximum resident set size/ { printf "%.1f", $NF / 1024; exit }'
else
  time_cmd=()
  rss_awk=''
fi
wall=$({ time "${time_cmd[@]+"${time_cmd[@]}"}" "$bin" crawl --background --json >"$work/noop.json" 2>"$work/noop.err"; } 2>&1 | tail -n 1)
noop_rss="n/a"
if [ -n "$rss_awk" ] && [ -f "$time_file" ]; then
  noop_rss=$(awk "$rss_awk" "$time_file")
  [ -n "$noop_rss" ] || noop_rss="n/a"
fi
fetched=$(sed -n 's/.*"fetched": *\([0-9]*\).*/\1/p' "$work/noop.json" | head -n 1)
[ -n "$fetched" ] || fetched="unknown ($(head -c 200 "$work/noop.err"))"

sleep 0.5
leftover=$(comm -13 <(printf '%s\n' "$baseline") <(pgrep -x furrowly | sort || true) | tr '\n' ' ')
leftover_workers=$(pgrep -f "crawl_bench" || true)

verdict() { if awk -v v="$1" -v t="$2" 'BEGIN { exit !(v <= t) }'; then echo pass; else echo MISS; fi; }
resident=pass
[ -z "${leftover// /}" ] && [ -z "$leftover_workers" ] || resident="MISS (pids: ${leftover}${leftover_workers})"

cat <<EOT

| Measurement | Target | Value | Result |
| --- | --- | --- | --- |
| Crawl, 520 documents (500 HTML 5-50 KB, 20 PDF), pages indexed | 520 | $indexed | $([ "$indexed" = 520 ] && echo pass || echo MISS) |
| Crawl, elapsed | n/a | ${elapsed} s | n/a |
| Crawl, peak RSS, parent + workers (includes the in-process mock servers) | <= 200 MB | ${peak_mb} MB | $(verdict "$peak_mb" 200) |
| \`furrowly crawl --background\`, nothing due, wall time | < 0.5 s | ${wall} s | $(verdict "$wall" 0.499) |
| \`furrowly crawl --background\`, nothing due, peak RSS | n/a | ${noop_rss} MB | n/a |
| \`furrowly crawl --background\`, nothing due, pages fetched | 0 | ${fetched} | $([ "$fetched" = 0 ] && echo pass || echo MISS) |
| \`furrowly\` process left running afterwards | none | ${leftover:-none} | $resident |
EOT
