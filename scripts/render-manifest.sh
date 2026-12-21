#!/usr/bin/env bash
# Usage: render-manifest.sh <template> <version> <sha256> > out
# Replaces @VERSION@ and @SHA256@; fails if either is left. `--self-check` runs the built-in test.
set -euo pipefail

render() {
  local tpl=$1 version=$2 sha=$3 out
  [[ -f $tpl ]] || { echo "render-manifest: no such template: $tpl" >&2; return 1; }
  [[ $version =~ ^[0-9A-Za-z.+-]+$ ]] || { echo "render-manifest: bad version: $version" >&2; return 1; }
  [[ $sha =~ ^[0-9a-fA-F]{64}$ ]] || { echo "render-manifest: bad sha256: $sha" >&2; return 1; }
  local pkgver=${version//-/_}
  out=$(sed -e "s/@VERSION@/$version/g" -e "s/@PKGVER@/$pkgver/g" -e "s/@SHA256@/$sha/g" "$tpl")
  if grep -qE '@(VERSION|PKGVER|SHA256)@' <<<"$out"; then
    echo "render-manifest: placeholder left in output" >&2
    return 1
  fi
  printf '%s\n' "$out"
}

self_check() {
  local d sha
  d=$(mktemp -d)
  trap 'rm -rf "$d"' RETURN
  sha=$(printf '%064d' 1)
  printf 'v=@VERSION@\nh=@SHA256@\nagain=@VERSION@\n' >"$d/t"
  render "$d/t" 1.2.3-rc.1 "$sha" >"$d/o"
  ! grep -q '@' "$d/o" || { echo "self-check: placeholder survived" >&2; return 1; }
  grep -q "^v=1.2.3-rc.1$" "$d/o" && grep -q "^h=$sha$" "$d/o" || { echo "self-check: wrong values" >&2; return 1; }
  printf 'v=@VERSION@\n' >"$d/bad" # invalid sha must fail
  ! render "$d/bad" 1.0.0 nothex 2>/dev/null || { echo "self-check: bad sha accepted" >&2; return 1; }
  echo "render-manifest self-check ok"
}

if [[ ${1:-} == --self-check ]]; then self_check; exit; fi
[[ $# -eq 3 ]] || { echo "usage: $0 <template> <version> <sha256>" >&2; exit 2; }
render "$@"
