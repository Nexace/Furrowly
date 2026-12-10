#!/usr/bin/env bash
# Phase 5 offline evaluation: build the two Natural Questions subsets, index them with
# Furrowly BM25 and Tantivy BM25, run BM25, Tantivy BM25 and the reranker over every
# query, then apply the reranker gate and write the report.
#
# Usage:
#   scripts/eval.sh                     # the offline eval below (same as 'offline')
#   scripts/eval.sh offline             # the offline eval below
#   scripts/eval.sh idle                # idle RSS of `furrowly mcp`, rerank off then on
#   scripts/eval.sh research            # research budget on the first 10 live queries
#   scripts/eval.sh install-size        # release binary and model dir bytes
#   scripts/eval.sh links               # links table cost of `graph rebuild` on the live index
#   scripts/eval.sh all-extra           # idle, research, install-size, links + summary table
#   scripts/eval.sh semantic            # Phase 7 semantic systems and the semantic gate
#   MODEL_DIR=/path/to/minilm-l6-int8 scripts/eval.sh   # override the installed model
#
# `research` and `links` write into target/eval/live-data (fetched pages, rebuilt links), so run
# them AFTER `furrowly-eval live run` has produced the runs for judging, or on a copy.
#
# Only the offline mode builds and needs the model. The extra sections run an existing
# target/release/furrowly, print Markdown, and exit non-zero when a check fails; `research`
# needs network (a Tavily key file, see section_research) and the live index from
# `furrowly-eval live seed`; `links` skips without that index.
#
# Writes target/eval/{nq-1k,nq-10k} (datasets), target/eval/index/<dataset>/<system>,
# target/eval/results/<dataset>.<system>.json and target/eval/results-time/*.time.txt.
# The results directory holds nothing but the result files: `gate` and `report` read
# every .json in it. The timing files are side information only; peak RSS in a result
# comes from the rerank worker itself.
#
# `semantic` (Phase 7) builds, rebuilds both datasets and their furrowly-bm25 indexes, runs
# furrowly-bm25 (before embedding, so its disk bytes exclude vectors), then `embed` (vectors
# into that index), the furrowly-vec and furrowly-hybrid-vec runs, `vector-scan` in both 300,000-vector shapes, then `semantic-gate`. It writes
# target/eval/results-semantic/<dataset>.<system>.json, target/eval/scan/*.json,
# target/eval/embed/<dataset>.json and target/eval/report-semantic.md, and exits with the
# semantic gate's status. Needs the embed model (EMBED_MODEL_DIR, default the installed
# minilm-l6-embed-int8); max_seq_len 256 for passages and queries alike. It needs about 3 GB of
# free disk (datasets, model, indexes, the 300,000-vector scan database); it warns, not aborts.
#
# Rerank settings default to the shipped 10 candidates / 128 tokens (override with
# RERANK_CANDIDATES and RERANK_MAX_SEQ_LEN). Ends with `furrowly-eval gate`, writes
# target/eval/report.md, and exits with the gate's status: 0 pass, 1 fail, 2 tooling
# error. macOS and Linux; elsewhere the timing files are skipped and the run still happens.
set -euo pipefail

cd "$(dirname "$0")/.."

bin=target/release/furrowly
eval=target/release/furrowly-eval
datasets=(nq-1k nq-10k)
systems=(furrowly-bm25 tantivy-bm25 furrowly-rerank)
results_dir=target/eval/results
time_dir=target/eval/results-time

# --- extra sections (Task 21, Step 1) ----------------------------------------------------
# Separate modes: they never build and never run with the offline eval. Each prints its own
# Markdown and sets `<name>_verdict` to PASS, FAIL, skip or MISS. `all-extra` runs the four
# in order and prints one summary table.
mode=${1:-offline}
idle_verdict=skip
research_verdict=skip
install_verdict=skip
links_verdict=skip

case "$mode" in
  offline | semantic) ;;
  idle | research | install-size | links | all-extra)
    work=$(mktemp -d)
    trap 'rm -rf "$work"' EXIT
    if [ ! -x "$bin" ]; then
      echo "eval.sh $mode: no release binary at $bin; build it with 'cargo build --release -p furrowly-cli -p furrowly-rerank'." >&2
      exit 2
    fi
    # The temp configs set data_dir themselves, so keep FURROWLY_DATA_DIR only for locating
    # the installed model and drop it before any child starts.
    installed_data=${FURROWLY_DATA_DIR:-}
    if [ -z "$installed_data" ]; then
      case "$(uname -s)" in
        Darwin) installed_data="$HOME/Library/Application Support/dev.furrowly.furrowly" ;;
        *) installed_data="${XDG_DATA_HOME:-$HOME/.local/share}/furrowly" ;;
      esac
    fi
    unset FURROWLY_DATA_DIR
    ;;
  *)
    echo "eval.sh: unknown mode '$mode'; use offline, semantic, idle, research, install-size, links or all-extra." >&2
    exit 2
    ;;
esac

# Bytes of a SQLite file plus its -wal sidecar, where recent pages live.
sqlite_bytes() {
  local total=0 part n
  for part in "$1" "$1-wal"; do
    [ -f "$part" ] || continue
    n=$(wc -c <"$part" | tr -d ' ')
    total=$((total + n))
  done
  printf '%s\n' "$total"
}

dir_bytes() {
  python3 -c 'import os, sys; print(sum(os.path.getsize(os.path.join(r, f)) for r, _, fs in os.walk(sys.argv[1]) for f in fs))' "$1"
}

mb() {
  awk -v b="$1" 'BEGIN { printf "%.1f", b / 1048576 }'
}

# (a) idle: RSS with rerank off, then with rerank on, one search, and the unload after
# idle_unload_secs + 5 s. The worker must exit and the core must not grow by more than 5 MB.
section_idle() {
  idle_verdict=FAIL
  local model_dir
  model_dir="$installed_data/models/minilm-l6-int8"
  if [ ! -d "$model_dir" ]; then
    echo "eval.sh idle: no reranker model at $model_dir; install it with 'furrowly models install minilm-l6-int8 --yes', or set FURROWLY_DATA_DIR." >&2
    idle_verdict=MISS
    return 1
  fi
  if [ ! -x target/release/furrowly-rerank ]; then
    echo "eval.sh idle: target/release/furrowly-rerank is missing; build it with 'cargo build --release -p furrowly-rerank'." >&2
    idle_verdict=MISS
    return 1
  fi

  local off_toml="$work/idle-off.toml" on_toml="$work/idle-on.toml"
  cat >"$off_toml" <<EOT
data_dir = "$work/idle-off-data"

[rerank]
enabled = false
EOT
  cat >"$on_toml" <<EOT
data_dir = "$work/idle-on-data"

[rerank]
enabled = true
idle_unload_secs = 5
EOT
  mkdir -p "$work/idle-on-data"
  # The model is installed in the real data dir; the temp index only links to it.
  ln -s "$installed_data/models" "$work/idle-on-data/models"
  # `status` creates and migrates the schema; `seed` then writes three documents.
  if ! "$bin" --config "$on_toml" status >/dev/null; then
    echo "eval.sh idle: 'furrowly --config $on_toml status' failed; cannot create the temp index." >&2
    idle_verdict=MISS
    return 1
  fi
  python3 scripts/mcp_idle_probe.py seed --data-dir "$work/idle-on-data" || return 1
  if python3 scripts/mcp_idle_probe.py idle \
    --bin "$bin" \
    --disabled-config "$off_toml" \
    --enabled-config "$on_toml" \
    --idle-secs 5 \
    --work "$work"; then
    idle_verdict=PASS
    return 0
  fi
  sed -n '1,20p' "$work/idle-on.err" >&2 || true
  return 1
}

# (b) research: default budget on the first 10 live queries; elapsed_ms <= 46000, est_tokens
# <= 6000 and wall <= 46 s. Needs network and the live index from `furrowly-eval live seed`.
section_research() {
  research_verdict=FAIL
  if [ ! -f eval/live-queries.txt ]; then
    echo "eval.sh research: no eval/live-queries.txt" >&2
    return 1
  fi
  local cfg="$work/live.toml"
  cat >"$cfg" <<EOT
# The index comes from \`furrowly-eval live seed\`; there is no live provider (local index
# only) unless a Tavily key file exists (see below).
data_dir = "$PWD/target/eval/live-data"
EOT
  local keyfile="${FURROWLY_EVAL_TAVILY_KEY_FILE:-$HOME/.config/furrowly-eval/tavily.key}"
  if [ -s "$keyfile" ]; then
    chmod 600 "$cfg"
    # Tavily is the only provider. The key goes into this temp config (mode 600, removed by
    # the exit trap) and is never printed.
    { printf '\n[[providers]]\ntype = "tavily"\napi_key = "'; tr -d '\r\n' <"$keyfile"; printf '"\n'; } >>"$cfg"
  fi
  head -n 10 eval/live-queries.txt >"$work/queries.txt"
  printf '\n| Query | elapsed_ms | est_tokens | fetches | sources | comparisons | wall s | Result |\n'
  printf '| --- | --- | --- | --- | --- | --- | --- | --- |\n'
  local fails=0 n=0 query out err rc t0 t1 wall row
  while IFS= read -r query; do
    [ -n "$query" ] || continue
    n=$((n + 1))
    out="$work/research-$n.out"
    err="$work/research-$n.err"
    rc=0
    t0=$(python3 -c 'import time; print(time.time())')
    "$bin" --config "$cfg" research --json "$query" >"$out" 2>"$err" || rc=$?
    t1=$(python3 -c 'import time; print(time.time())')
    wall=$(awk -v a="$t0" -v b="$t1" 'BEGIN { printf "%.1f", b - a }')
    if [ "$rc" -ne 0 ]; then
      printf '| %s | - | - | - | - | - | %s | FAIL (exit %s) |\n' "$query" "$wall" "$rc"
      sed -n '1,3p' "$err" >&2
      fails=$((fails + 1))
      continue
    fi
    # The tool prints the untrusted header, a blank line, then one line of compact JSON.
    row=$(python3 - "$out" "$wall" "$query" <<'PY'
import json, sys

path, wall, query = sys.argv[1], float(sys.argv[2]), sys.argv[3]
text = open(path, encoding="utf-8", errors="replace").read()
body = text.split("\n\n", 1)[1] if "\n\n" in text else ""
try:
    data = json.loads(body)
except ValueError as err:
    print("| %s | - | - | - | - | - | %.1f | FAIL (bad JSON: %s) |" % (query, wall, err))
    sys.exit(0)
used = data.get("used") or {}
elapsed = int(used.get("elapsed_ms", -1))
tokens = int(used.get("est_tokens", -1))
fetches = int(used.get("fetches", -1))
sources = len(data.get("sources") or [])
comparisons = len(data.get("comparisons") or [])
ok = 0 <= elapsed <= 46000 and wall <= 46.0 and 0 <= tokens <= 6000
print(
    "| %s | %d | %d | %d | %d | %d | %.1f | %s |"
    % (query, elapsed, tokens, fetches, sources, comparisons, wall, "PASS" if ok else "FAIL")
)
PY
)
    printf '%s\n' "$row"
    case "$row" in *"| FAIL"*) fails=$((fails + 1)) ;; esac
  done <"$work/queries.txt"
  if [ "$n" -eq 0 ]; then
    echo "eval.sh research: no queries in eval/live-queries.txt" >&2
    return 1
  fi
  if [ "$fails" -eq 0 ]; then
    research_verdict=PASS
    return 0
  fi
  echo "eval.sh research: $fails of $n runs over budget (elapsed_ms <= 46000, est_tokens <= 6000, wall <= 46 s)" >&2
  return 1
}

# (c) install-size: bytes of the two release binaries and of the installed model dir.
section_install_size() {
  install_verdict=PASS
  local model_dir bytes
  model_dir="$installed_data/models/minilm-l6-int8"
  printf '\n| Artifact | Bytes | MB |\n| --- | --- | --- |\n'
  if [ -f "$bin" ]; then
    bytes=$(wc -c <"$bin" | tr -d ' ')
    printf '| `furrowly` (target under 18,000,000) | %s | %s |\n' "$bytes" "$(mb "$bytes")"
    if [ "$bytes" -ge 18000000 ]; then
      install_verdict=FAIL
    fi
  else
    printf '| `furrowly` | missing | - |\n'
    install_verdict=MISS
  fi
  if [ -f target/release/furrowly-rerank ]; then
    bytes=$(wc -c <target/release/furrowly-rerank | tr -d ' ')
    printf '| `furrowly-rerank` | %s | %s |\n' "$bytes" "$(mb "$bytes")"
  else
    printf '| `furrowly-rerank` | missing | - |\n'
    install_verdict=MISS
  fi
  if [ -d "$model_dir" ]; then
    bytes=$(dir_bytes "$model_dir")
    printf '| model `minilm-l6-int8` | %s | %s |\n' "$bytes" "$(mb "$bytes")"
  else
    printf '| model `minilm-l6-int8` | missing | - |\n'
    install_verdict=MISS
  fi
  [ "$install_verdict" = PASS ]
}

# (d) links: database bytes before and after `graph rebuild` on the live index, the links
# row count, and the delta as a share of the database.
section_links() {
  links_verdict=skip
  local db=target/eval/live-data/furrowly.db
  if [ ! -f "$db" ]; then
    printf '\nlinks: no live index at %s; run `target/release/furrowly-eval live seed` first (skipped)\n' "$db"
    return 0
  fi
  local cfg="$work/links.toml" before after delta rows share
  cat >"$cfg" <<EOT
data_dir = "$PWD/target/eval/live-data"
EOT
  before=$(sqlite_bytes "$db")
  "$bin" --config "$cfg" graph rebuild >/dev/null || { links_verdict=FAIL; return 1; }
  after=$(sqlite_bytes "$db")
  rows=$(python3 -c 'import sqlite3, sys; c = sqlite3.connect(sys.argv[1]); print(c.execute("SELECT count(*) FROM links").fetchone()[0]); c.close()' "$db") || { links_verdict=FAIL; return 1; }
  delta=$((after - before))
  share=$(awk -v d="$delta" -v a="$after" 'BEGIN { printf "%.2f", (a > 0) ? 100 * d / a : 0 }')
  # Links are written at ingest, so a rebuild changes nothing; the cost is the size of the table
  # and its index, from SQLite's dbstat (page bytes), when that module is compiled in.
  local tbl
  tbl=$(python3 -c '
import sqlite3, sys
c = sqlite3.connect("file:%s?mode=ro" % sys.argv[1], uri=True)
try:
    print(c.execute("SELECT coalesce(sum(pgsize), 0) FROM dbstat WHERE name IN (\x27links\x27, \x27links_dst\x27)").fetchone()[0])
except sqlite3.Error:
    print("n/a")
' "$db")
  printf '\n| links row | value |\n| --- | --- |\n'
  printf '| sqlite bytes before `graph rebuild` | %s |\n' "$before"
  printf '| sqlite bytes after `graph rebuild` | %s |\n' "$after"
  printf '| delta (links are already written at ingest) | %s bytes |\n' "$delta"
  printf '| links rows | %s |\n' "$rows"
  if [ "$tbl" != "n/a" ] && [ "$rows" -gt 0 ]; then
    printf '| links table + index bytes (dbstat) | %s |\n' "$tbl"
    printf '| bytes per link | %s |\n' "$(awk -v t="$tbl" -v r="$rows" 'BEGIN { printf "%.1f", t / r }')"
    printf '| share of the database | %s%% |\n' "$(awk -v t="$tbl" -v a="$after" 'BEGIN { printf "%.2f", (a > 0) ? 100 * t / a : 0 }')"
  fi
  links_verdict=PASS
}

# (e) semantic (Phase 7, Task 22): embed, furrowly-vec, furrowly-hybrid-vec, vector-scan and
# semantic-gate. No parameter is tuned here: RRF k 60, 50 + 50 candidates and 64 passages per
# document are fixed in code (see the design rules in the report).
section_semantic() {
  local data_dir embed_model_dir sem_results=target/eval/results-semantic scan_dir=target/eval/scan
  data_dir=${FURROWLY_DATA_DIR:-}
  if [ -z "$data_dir" ]; then
    case "$(uname -s)" in
      Darwin) data_dir="$HOME/Library/Application Support/dev.furrowly.furrowly" ;;
      *) data_dir="${XDG_DATA_HOME:-$HOME/.local/share}/furrowly" ;;
    esac
  fi
  embed_model_dir=${EMBED_MODEL_DIR:-"$data_dir/models/minilm-l6-embed-int8"}
  echo "eval.sh semantic: needs about 3 GB free disk; current free space:" >&2
  if [ -d /System/Volumes/Data ]; then
    df -h /System/Volumes/Data >&2 || true
  else
    df -h . >&2 || true
  fi
  cargo build --release -p furrowly-cli -p furrowly-rerank -p furrowly-eval
  if [ ! -d "$embed_model_dir" ]; then
    echo "eval.sh semantic: no embed model at $embed_model_dir; install it with 'furrowly models install minilm-l6-embed-int8 --yes', or set EMBED_MODEL_DIR." >&2
    return 2
  fi
  mkdir -p "$sem_results" "$scan_dir" target/eval/embed
  for f in "$sem_results"/*.json; do
    [ -e "$f" ] || continue
    case "$(basename "$f")" in
      nq-1k.*.json | nq-10k.*.json) ;;
      *)
        echo "eval.sh semantic: unexpected file in $sem_results: $f" >&2
        return 2
        ;;
    esac
  done

  local spec dataset size index_dir system
  for spec in nq-1k:1000 nq-10k:10000; do
    dataset=${spec%%:*}
    size=${spec##*:}
    index_dir="target/eval/index/$dataset/furrowly-bm25"
    "$eval" build-dataset --size "$size" --out "target/eval/$dataset"
    rm -rf "$index_dir"
    "$eval" ingest --dataset "target/eval/$dataset" --system furrowly-bm25 --index-dir "$index_dir"
    # Step: furrowly-bm25 baseline, before embedding, so its disk bytes exclude vectors.
    "$eval" run --dataset "target/eval/$dataset" --system furrowly-bm25 --index-dir "$index_dir" \
      --out "$sem_results/$dataset.furrowly-bm25.json"
    # Step: embed (records seconds, passages/s, worker peak RSS, vector and BM25 bytes).
    "$eval" embed --dataset "target/eval/$dataset" --index-dir "$index_dir" \
      --model-dir "$embed_model_dir" --max-seq-len 256 | tee "target/eval/embed/$dataset.json"
    # Steps: furrowly-vec, furrowly-hybrid-vec.
    for system in furrowly-vec furrowly-hybrid-vec; do
      "$eval" run --dataset "target/eval/$dataset" --system "$system" --index-dir "$index_dir" \
        --out "$sem_results/$dataset.$system.json" --model-dir "$embed_model_dir" --max-seq-len 256
    done
  done

  # Step: vector-scan, both shapes of 300,000 vectors; the gate reads the 300000 x 1 one.
  # The temporary scan database lives in target/eval/scan/tmp (cleared at start, removed after).
  "$eval" vector-scan --n 300000 --seed 42 --passages-per-doc 1 --tmp-dir "$scan_dir/tmp" \
    --out "$scan_dir/300000x1.json"
  "$eval" vector-scan --n 300000 --seed 42 --passages-per-doc 10 --tmp-dir "$scan_dir/tmp" \
    --out "$scan_dir/30000x10.json"

  # Step: semantic-gate. The report is written even when the gate fails.
  local status=0
  "$eval" semantic-gate --results-dir "$sem_results" --scan "$scan_dir/300000x1.json" || status=$?
  {
    "$eval" report --results-dir "$sem_results" --scan "$scan_dir/300000x1.json"
    printf '\nvector-scan 30000 x 10: %s\n' "$(cat "$scan_dir/30000x10.json")"
  } >target/eval/report-semantic.md
  echo "eval.sh semantic: wrote target/eval/report-semantic.md; semantic gate exit status $status" >&2
  return "$status"
}

case "$mode" in
  offline) ;;  # fall through to the offline eval below
  semantic)
    # Called outside `||` so `set -e` still stops on a tooling error (build, ingest, embed, run).
    section_semantic
    exit $?
    ;;
  idle)
    section_idle
    exit $?
    ;;
  research)
    section_research
    exit $?
    ;;
  install-size)
    section_install_size
    exit $?
    ;;
  links)
    section_links
    exit $?
    ;;
  all-extra)
    status=0
    section_idle || status=1
    section_research || status=1
    section_install_size || status=1
    section_links || status=1
    printf '\n| Section | Result |\n| --- | --- |\n'
    printf '| idle | %s |\n' "$idle_verdict"
    printf '| research | %s |\n' "$research_verdict"
    printf '| install-size | %s |\n' "$install_verdict"
    printf '| links | %s |\n' "$links_verdict"
    exit "$status"
    ;;
esac

# --- 1. the reranker model ---------------------------------------------------------------
# The eval binary passes this to `furrowly-rerank`. Default matches
# furrowly_core::models::models_dir (ProjectDirs "dev.furrowly.furrowly").
model_dir=${MODEL_DIR:-}
if [ -z "$model_dir" ]; then
  data_dir=${FURROWLY_DATA_DIR:-}
  if [ -z "$data_dir" ]; then
    case "$(uname -s)" in
      Darwin) data_dir="$HOME/Library/Application Support/dev.furrowly.furrowly" ;;
      *) data_dir="${XDG_DATA_HOME:-$HOME/.local/share}/furrowly" ;;
    esac
  fi
  model_dir="$data_dir/models/minilm-l6-int8"
fi

# --- 2. release build -------------------------------------------------------------------
# `run --system furrowly-rerank` launches the `furrowly-rerank` binary next to the
# eval binary.
cargo build --release -p furrowly-cli -p furrowly-rerank -p furrowly-eval

if [ ! -d "$model_dir" ]; then
  echo "eval.sh: no reranker model at $model_dir" >&2
  "$bin" models list >&2 || true
  echo "eval.sh: install it with 'furrowly models install minilm-l6-int8 --yes', or set MODEL_DIR." >&2
  exit 2
fi

# Peak RSS of one process: `-l` on macOS (bytes), `-v` on Linux (KiB). Saved per run
# for reference; the result's own peak_rss_bytes is written by the worker.
time_flag=""
if /usr/bin/time -l true >/dev/null 2>&1; then
  time_flag=-l
elif /usr/bin/time -v true >/dev/null 2>&1; then
  time_flag=-v
else
  echo "eval.sh: no /usr/bin/time RSS output on $(uname -s); skipping results-time" >&2
fi

mkdir -p "$results_dir" "$time_dir"
# A stray .json here makes `report` fail after the whole run, so check up front.
for f in "$results_dir"/*.json; do
  [ -e "$f" ] || continue
  case "$(basename "$f")" in
    nq-1k.*.json | nq-10k.*.json) ;;
    *)
      echo "eval.sh: unexpected file in $results_dir: $f" >&2
      exit 2
      ;;
  esac
done

# --- 3. datasets and indexes -------------------------------------------------------------
# Rebuilding is cheap next to the runs and keeps the manifests honest.
for spec in nq-1k:1000 nq-10k:10000; do
  dataset=${spec%%:*}
  size=${spec##*:}
  "$eval" build-dataset --size "$size" --out "target/eval/$dataset"
  for system in furrowly-bm25 tantivy-bm25; do
    # A rerun starts from an empty index: Tantivy refuses to create over an existing one.
    rm -rf "target/eval/index/$dataset/$system"
    "$eval" ingest \
      --dataset "target/eval/$dataset" \
      --system "$system" \
      --index-dir "target/eval/index/$dataset/$system"
  done
done

# --- 4. runs ----------------------------------------------------------------------------
for dataset in "${datasets[@]}"; do
  for system in "${systems[@]}"; do
    index_dir="target/eval/index/$dataset/$system"
    # The reranker re-ranks the Furrowly BM25 candidates.
    [ "$system" = furrowly-rerank ] && index_dir="target/eval/index/$dataset/furrowly-bm25"

    run_args=(
      run
      --dataset "target/eval/$dataset"
      --system "$system"
      --index-dir "$index_dir"
      --out "$results_dir/$dataset.$system.json"
    )
    if [ "$system" = furrowly-rerank ]; then
      run_args+=(--model-dir "$model_dir" --candidates "${RERANK_CANDIDATES:-10}" --max-seq-len "${RERANK_MAX_SEQ_LEN:-128}")
    fi

    if [ -n "$time_flag" ]; then
      /usr/bin/time "$time_flag" -o "$time_dir/$dataset.$system.time.txt" \
        "$eval" "${run_args[@]}"
    else
      "$eval" "${run_args[@]}"
    fi
  done
done

# --- 5. gate and report -----------------------------------------------------------------
# The report must be written even when the gate fails, so keep its status aside.
status=0
"$eval" gate --results-dir "$results_dir" || status=$?
"$eval" report --results-dir "$results_dir" >target/eval/report.md
echo "eval.sh: wrote target/eval/report.md (docs/benchmarks/phase-5.md is edited by hand from it); gate exit status $status" >&2
exit "$status"
