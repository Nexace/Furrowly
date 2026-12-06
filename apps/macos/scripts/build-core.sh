#!/bin/bash
set -euo pipefail

if [ -n "${FURROWLY_CORE_BINARY:-}" ]; then
  if [ ! -x "$FURROWLY_CORE_BINARY" ]; then
    echo "error: FURROWLY_CORE_BINARY is set but is not an executable file: $FURROWLY_CORE_BINARY" >&2
    exit 1
  fi
  exit 0
fi

repo="$(git -C "${SRCROOT:-$PWD}" rev-parse --show-toplevel 2>/dev/null)" || repo="$(cd "${SRCROOT:-$PWD}/../.." && pwd)"

if ! command -v cargo >/dev/null 2>&1; then
  echo "error: cargo was not found on PATH; install Rust or set FURROWLY_CORE_BINARY to a prebuilt core" >&2
  exit 1
fi

cd "$repo"
if [ "${CONFIGURATION:-Debug}" = "Release" ]; then
  cargo build -p furrowly-cli --release
else
  cargo build -p furrowly-cli
fi
