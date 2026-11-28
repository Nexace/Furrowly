#!/usr/bin/env bash
# Phase 3 benchmark: peak RSS of a live `docs index` run, the size of a 10,000-document pack
# exported from a generated corpus, and the wall time, peak RSS, db_bytes and import factor of
# importing that pack into an empty data dir. Prints a Markdown table. macOS and Linux only.
set -euo pipefail

cd "$(dirname "$0")/.."

case "$(uname -s)" in
  Darwin | Linux) ;;
  *)
    echo "bench-phase3.sh: skipped on $(uname -s) (needs /usr/bin/time)"
    exit 0
    ;;
esac

cargo build --release -p furrowly-cli
cargo build --release -p furrowly-core --example docs_bench

bin=target/release/furrowly
example=target/release/examples/docs_bench
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export FURROWLY_DATA_DIR="$work/data"
export FURROWLY_CONFIG_DIR="$work/config"
mkdir -p "$FURROWLY_DATA_DIR" "$FURROWLY_CONFIG_DIR"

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

# run_timed <time file> <stdout> <stderr> <command...>
run_timed() {
  local time_file=$1 out=$2 err=$3
  shift 3
  if [ -n "$rss_awk" ]; then
    "${rss_cmd[@]}" -o "$time_file" "$@" >"$out" 2>"$err"
  else
    "$@" >"$out" 2>"$err"
  fi
}

peak_rss() {
  local value=""
  if [ -n "$rss_awk" ] && [ -f "$1" ]; then
    value=$(awk "$rss_awk" "$1")
  fi
  printf '%s' "${value:-n/a}"
}

# --- 1. live: index tokio's docs, one run ------------------------------------------------
# Offline (or a docs.rs failure) must not fail the run; the row says so instead.
index_rss="n/a"
if run_timed "$work/index.time" "$work/index.out" "$work/index.err" \
  "$bin" docs index "crates:tokio@1.47.1"; then
  index_rss=$(peak_rss "$work/index.time")
  echo "docs index: $(tail -n 1 "$work/index.out")" >&2
else
  index_rss="n/a (network)"
  echo "docs index failed; treating as a network failure:" >&2
  tail -n 3 "$work/index.err" >&2 || true
fi
case "$index_rss" in
  n/a*) index_value="$index_rss" ;;
  *) index_value="$index_rss MB" ;;
esac

# --- 2. generated corpus: seed 10,000 documents, export the pack -------------------------
seed_dir="$work/seed"
"$example" seed "$seed_dir" 10000 >"$work/seed.out" 2>"$work/seed.err"
cat "$work/seed.out" >&2
seeded=$(sed -n 's/^seeded \([0-9]*\) documents.*/\1/p' "$work/seed.out")

"$example" export "$seed_dir" "$work/docs.fpack" >"$work/export.out" 2>"$work/export.err"
cat "$work/export.out" >&2
exported=$(sed -n 's/^documents \([0-9]*\),.*/\1/p' "$work/export.out")
pack_file_bytes=$(wc -c <"$work/docs.fpack" | tr -d ' ')
pack_mb=$(awk -v bytes="$pack_file_bytes" 'BEGIN { printf "%.1f", bytes / 1048576 }')

# --- 3. import into an empty data dir ----------------------------------------------------
import_dir="$work/import"
if ! run_timed "$work/import.time" "$work/import.out" "$work/import.err" \
  "$example" import "$import_dir" "$work/docs.fpack"; then
  cat "$work/import.err" >&2
  echo "docs_bench import failed" >&2
  exit 1
fi
cat "$work/import.out" >&2
import_rss=$(peak_rss "$work/import.time")
import_wall=$(sed -n 's/^elapsed \([0-9.]*\) s.*/\1/p' "$work/import.out")
db_bytes=$(sed -n 's/^db_bytes \([0-9]*\).*/\1/p' "$work/import.out")
import_factor=$(sed -n 's/^import_factor //p' "$work/import.out")
db_mb=$(awk -v bytes="${db_bytes:-0}" 'BEGIN { printf "%.1f", bytes / 1048576 }')

# The spec's IMPORT_SIZE_FACTOR is 1.5; a measurement within 20% of it is a pass.
factor_verdict="n/a"
case "$import_factor" in
  '' | *[!0-9.]*) ;;
  *)
    if awk -v f="$import_factor" 'BEGIN { exit !(f >= 1.2 && f <= 1.8) }'; then
      factor_verdict="pass"
    else
      factor_verdict="MISS"
    fi
    ;;
esac

verdict() {
  [ "$1" = "$2" ] && echo pass || echo MISS
}

cat <<EOT

| Measurement | Target | Value | Result |
| --- | --- | --- | --- |
| \`furrowly docs index crates:tokio@1.47.1\`, peak RSS (live, one run) | n/a | $index_value | n/a |
| Seed, generated documents (2-6 KB each) | 10000 | ${seeded:-unknown} | $(verdict "${seeded:-unknown}" 10000) |
| Pack export, documents | 10000 | ${exported:-unknown} | $(verdict "${exported:-unknown}" 10000) |
| Pack file size, 10,000 documents | n/a | $pack_mb MB ($pack_file_bytes bytes) | n/a |
| Pack import into an empty data dir, wall time | n/a | ${import_wall:-n/a} s | n/a |
| Pack import, peak RSS | n/a | $import_rss MB | n/a |
| Pack import, \`db_bytes\` | n/a | $db_mb MB (${db_bytes:-0} bytes) | n/a |
| Import factor, \`db_bytes / uncompressed_bytes\` | 1.5 ± 20% | ${import_factor:-n/a} | $factor_verdict |
EOT
