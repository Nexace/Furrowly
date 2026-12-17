#!/usr/bin/env bash
# Quiet gate: fmt, clippy, test. Prints at most 40 lines of a failure and one verdict line.
set -u
run() {
  local name=$1; shift
  local out
  if ! out=$("$@" 2>&1); then
    # Failing test names first: the head of a long cargo log never shows them.
    printf '%s\n' "$out" | sed 's/\x1b\[[0-9;]*m//g' | grep -E 'FAILED|panicked at|^error' | grep -v 'worker/mod.rs' | head -20
    printf '%s\n' "$out" | head -40
    echo "CHECK FAILED: $name"
    exit 1
  fi
}
run fmt cargo fmt --all
run clippy cargo clippy --all-targets -- -D warnings
run test cargo test --workspace
echo "CHECK OK"
