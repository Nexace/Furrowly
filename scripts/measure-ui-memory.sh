#!/usr/bin/env bash
# Measure the Tauri spike's memory on Linux and print a Markdown table.
# Usage: scripts/measure-ui-memory.sh [--no-gpu] [path-to-spike-binary]
# Needs a display (CI: xvfb-run -a scripts/measure-ui-memory.sh) and xdotool.
# PSS is summed from /proc/<pid>/smaps_rollup over the app and its descendants.
# Gate (UI budget = 100 MB total - 30 MB idle core): PASS <= 70, SOFT 70-100, HARD FAIL > 100.
set -euo pipefail

cd "$(dirname "$0")/.."

bin=furrowly-tauri-spike/src-tauri/target/release/furrowly-tauri-spike
no_gpu=0
for a in "$@"; do
  case $a in
    --no-gpu) no_gpu=1 ;;
    *) bin=$a ;;
  esac
done

if [ "$(uname -s)" != Linux ]; then
  echo "measure-ui-memory.sh: Linux only (macOS baseline is recorded in docs/benchmarks/tauri-memory.md)." >&2
  exit 2
fi
[ -x "$bin" ] || { echo "measure-ui-memory.sh: $bin not found; run 'cargo tauri build --no-bundle' in furrowly-tauri-spike first." >&2; exit 2; }
command -v xdotool >/dev/null || { echo "measure-ui-memory.sh: xdotool is required." >&2; exit 2; }
[ -n "${DISPLAY:-}" ] || { echo "measure-ui-memory.sh: no DISPLAY; wrap in xvfb-run -a." >&2; exit 2; }

runs=3
wait_s=10
[ "$no_gpu" -eq 1 ] && export WEBKIT_DISABLE_COMPOSITING_MODE=1
# The bubblewrap sandbox makes the web-view children non-dumpable, so a normal user cannot read their
# /proc/<pid>/smaps_rollup and they were silently skipped (web content read 0.0 MB). Measure unsandboxed.
if [ "${GITHUB_ACTIONS:-}" = true ]; then
  # Every CI run failed after the sandbox was disabled here. Keep the normal sandbox in CI
  # and read protected PSS files with passwordless sudo.
  unset WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS
else
  export WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS=1
fi

descendants() {
  local c
  echo "$1"
  for c in $(pgrep -P "$1" || true); do descendants "$c"; done
}

# Include processes in the app's own process group, such as WebKit helpers that were reparented.
app_pids() {
  {
    descendants "$app_pid"
    ps -eo pid=,pgid= | awk -v g="$app_pid" '$2 == g {print $1}'
  } | awk '!seen[$0]++'
}

app_pid=
app_log=$(mktemp)
cleanup() {
  local rc=$?
  if [ "$rc" -ne 0 ]; then
    echo "measure-ui-memory.sh: process tree at failure:" >&2
    ps -eo pid,ppid,pgid,stat,comm --forest >&2 2>/dev/null || true
    echo "measure-ui-memory.sh: app stderr:" >&2
    tail -n 40 "$app_log" >&2 || true
  fi
  if [ -n "$app_pid" ]; then
    kill -- "-$app_pid" 2>/dev/null || true
    kill "$app_pid" 2>/dev/null || true
  fi
  rm -f "$app_log"
}
trap cleanup EXIT

# Prints "total app web gpu net other" in MB for the running app tree.
sample() {
  local pid comm kb
  local total=0 app=0 web=0 gpu=0 net=0 other=0
  for pid in $(app_pids); do
    comm=$(cat "/proc/$pid/comm" 2>/dev/null) || continue
    kb=$(awk '/^Pss:/ {print $2}' "/proc/$pid/smaps_rollup" 2>/dev/null) || kb=
    if [ -z "$kb" ] && [ "${GITHUB_ACTIONS:-}" = true ]; then
      kb=$(sudo -n awk '/^Pss:/ {print $2}' "/proc/$pid/smaps_rollup" 2>/dev/null) || kb=
    fi
    if [ -z "$kb" ]; then echo "measure-ui-memory.sh: cannot read PSS of $comm ($pid); skipped" >&2; continue; fi
    total=$((total + kb))
    if [ "$pid" = "$app_pid" ]; then app=$((app + kb))
    else
      case $comm in
        WebKitWeb*) web=$((web + kb)) ;;
        WebKitGPU*) gpu=$((gpu + kb)) ;;
        WebKitNetwork*) net=$((net + kb)) ;;
        *) other=$((other + kb)) ;;
      esac
    fi
  done
  awk -v a="$total" -v b="$app" -v c="$web" -v d="$gpu" -v e="$net" -v f="$other" \
    'BEGIN {printf "%.1f %.1f %.1f %.1f %.1f %.1f\n", a/1024, b/1024, c/1024, d/1024, e/1024, f/1024}'
}

results=()
for i in $(seq "$runs"); do
  echo "run $i/$runs: launching" >&2
  set -m
  "$bin" >/dev/null 2>> "$app_log" &
  app_pid=$!
  set +m
  sleep "$wait_s"
  kill -0 "$app_pid" 2>/dev/null || { echo "measure-ui-memory.sh: app exited early." >&2; exit 1; }
  wid=$(xdotool search --onlyvisible --pid "$app_pid" 2>/dev/null | head -1 || true)
  if [ -n "$wid" ]; then xdotool windowfocus "$wid" 2>/dev/null || true; fi
  # The spike ignores an empty query, so type one before Return.
  xdotool type --delay 50 furrowly
  xdotool key Return
  sleep "$wait_s"
  row=$(sample)
  # Give a slow runner more time to start the web process. The gate itself is unchanged.
  for _ in $(seq 1 15); do
    if awk -v w="$(echo "$row" | cut -d' ' -f3)" 'BEGIN {exit !(w > 0)}'; then break; fi
    kill -0 "$app_pid" 2>/dev/null || break
    sleep 2
    row=$(sample)
  done
  # A WebKitGTK app always has a web-content child; zero means the tree walk or /proc read failed.
  awk -v w="$(echo "$row" | cut -d' ' -f3)" 'BEGIN {exit !(w > 0)}' ||
    { echo "measure-ui-memory.sh: no WebKitWebProcess memory counted; refusing to report an undercount." >&2; exit 1; }
  results+=("$row")
  kill -- "-$app_pid" 2>/dev/null || true
  kill "$app_pid" 2>/dev/null || true
  wait "$app_pid" 2>/dev/null || true
  app_pid=
done

median() { printf '%s\n' "${results[@]}" | awk -v c="$1" '{print $c}' | sort -n | sed -n "$(((runs + 1) / 2))p"; }

read -r total app web gpu net other < <(for c in 1 2 3 4 5 6; do median "$c"; done | paste -sd' ' -)

if awk -v t="$total" 'BEGIN {exit !(t <= 70)}'; then gate=PASS
elif awk -v t="$total" 'BEGIN {exit !(t <= 100)}'; then gate=SOFT
else gate="HARD FAIL"; fi

echo "### Linux ($(uname -r)), median of $runs runs, GPU compositing $([ "$no_gpu" -eq 1 ] && echo off || echo default)"
echo
echo "| Phase | Total (MB) | App | Web content | GPU | Network | Other |"
echo "| --- | --- | --- | --- | --- | --- | --- |"
echo "| Window open after a search | $total | $app | $web | $gpu | $net | $other |"
echo "| Window destroyed (Rust shell only) | n/a | n/a | n/a | n/a | n/a | n/a |"
echo
echo "Columns are per-column medians, so they need not sum to the total. Window-destroyed row skipped: the spike has no close-window command."
echo
echo "Gate (window open, total vs 70 MB UI budget): **$gate** (PASS <= 70, SOFT 70-100, HARD FAIL > 100)"
