#!/usr/bin/env bash
# Benchmark the release build and print a Markdown table.
# macOS-first: the RSS and footprint rows are measured on macOS only and are
# reported as n/a elsewhere, with a message.
set -euo pipefail

cd "$(dirname "$0")/.."

case "$(uname -s)" in
  Darwin) is_macos=1 ;;
  *) is_macos=0 ;;
esac

if [ "$is_macos" -eq 0 ]; then
  echo "bench.sh: $(uname -s) is not macOS; skipping the RSS and footprint measurements." >&2
fi

cargo build --release

bin=target/release/furrowly
data_dir=$(mktemp -d)
trap 'rm -rf "$data_dir"' EXIT
export FURROWLY_DATA_DIR="$data_dir"

size=$(wc -c < "$bin" | awk '{ printf "%.1f MB (%d bytes)", $1 / 1048576, $1 }')

TIMEFORMAT='%R'

status_once() {
  { time "$bin" status >/dev/null 2>&1; } 2>&1
}

to_ms() {
  awk -v seconds="$1" 'BEGIN { printf "%.1f ms", seconds * 1000 }'
}

cold=$(to_ms "$(status_once)")
warm=$(for _ in {1..20}; do status_once; done | awk '
  { total += $1; runs += 1 }
  END { printf "%.1f ms (mean of %d runs)", total * 1000 / runs, runs }
')

rss="n/a (not macOS)"
if [ "$is_macos" -eq 1 ]; then
  time_file=$(mktemp)
  /usr/bin/time -l -o "$time_file" "$bin" search --mode local rust >/dev/null 2>&1 || true
  rss=$(awk '/maximum resident set size/ { printf "%.1f MB", $1 / 1048576; exit }' "$time_file")
  [ -n "$rss" ] || rss="n/a"
  rm -f "$time_file"
fi

mcp_footprint="n/a (not macOS)"
if [ "$is_macos" -eq 1 ] && command -v footprint >/dev/null 2>&1; then
  mcp_footprint="n/a"
  "$bin" mcp < <(sleep 15) >/dev/null 2>&1 &
  mcp_pid=$!
  sleep 5
  if kill -0 "$mcp_pid" 2>/dev/null; then
    report=$(footprint -p "$mcp_pid" 2>&1 || true)
    mcp_footprint=$(printf '%s\n' "$report" | awk '
      /Footprint:/ && !found {
        line = $0
        sub(/.*Footprint: */, "", line)
        split(line, parts, " ")
        value = parts[1] + 0
        unit = parts[2]
        if (unit == "KB") value /= 1024
        else if (unit == "GB") value *= 1024
        else if (unit == "B") value /= 1048576
        printf "%.1f MB", value
        found = 1
      }')
  fi
  kill "$mcp_pid" 2>/dev/null || true
  wait "$mcp_pid" 2>/dev/null || true
  [ -n "$mcp_footprint" ] || mcp_footprint="n/a"
fi

cat <<EOF

| Measurement | Value |
| --- | --- |
| Release binary size | $size |
| \`furrowly status\`, cold run | $cold |
| \`furrowly status\`, warm (mean of 20 runs) | $warm |
| \`furrowly search --mode local\`, peak RSS | $rss |
| \`furrowly mcp\`, idle footprint after 5 s | $mcp_footprint |
EOF
