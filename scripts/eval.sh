#!/usr/bin/env bash
# Phase 5 offline evaluation: build the two Natural Questions subsets, index them with
# Furrowly BM25 and Tantivy BM25, run BM25, Tantivy BM25 and the reranker over every
# query, then apply the reranker gate and write the report.
#
# Usage:
#   scripts/eval.sh
#   MODEL_DIR=/path/to/minilm-l6-int8 scripts/eval.sh   # override the installed model
#
# Writes target/eval/{nq-1k,nq-10k} (datasets), target/eval/index/<dataset>/<system>,
# target/eval/results/<dataset>.<system>.json and target/eval/results-time/*.time.txt.
# The results directory holds nothing but the result files: `gate` and `report` read
# every .json in it. The timing files are side information only; peak RSS in a result
# comes from the rerank worker itself.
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
