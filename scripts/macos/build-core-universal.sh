#!/bin/bash
# Build the furrowly core for Apple Silicon and Intel and merge them into
# target/universal/furrowly.
#
# FURROWLY_ALLOW_MISSING_TARGETS=1 (local testing only) skips a Rust target that
# is not installed and produces a thin binary instead. Never set it in CI.
set -euo pipefail

repo="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$repo"

targets=(aarch64-apple-darwin x86_64-apple-darwin)
installed="$(rustup target list --installed 2>/dev/null || true)"
inputs=()

for t in "${targets[@]}"; do
  if ! grep -qx "$t" <<<"$installed"; then
    if [ "${FURROWLY_ALLOW_MISSING_TARGETS:-0}" = "1" ]; then
      echo "warning: Rust target $t is not installed; skipping it (FURROWLY_ALLOW_MISSING_TARGETS=1)" >&2
      continue
    fi
    echo "error: Rust target $t is not installed (rustup target add $t)" >&2
    exit 1
  fi
  cargo build --release --locked -p furrowly-cli --target "$t"
  inputs+=("target/$t/release/furrowly")
done

[ "${#inputs[@]}" -gt 0 ] || { echo "error: no Rust target was built" >&2; exit 1; }

mkdir -p target/universal
lipo -create "${inputs[@]}" -output target/universal/furrowly
echo "built target/universal/furrowly ($(lipo -archs target/universal/furrowly))"
