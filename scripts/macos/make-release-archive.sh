#!/usr/bin/env bash
set -euo pipefail

if [[ ${1:-} == --self-check ]]; then
  d=$(mktemp -d)
  trap 'rm -rf "$d"' EXIT
  cp "$(command -v bash)" "$d/original"
  before=$(shasum -a 256 "$d/original")
  "$0" "$d/original" "$d/archive"
  [[ $before == "$(shasum -a 256 "$d/original")" ]]
  (cd "$d/archive" && shasum -a 256 -c SHA256SUMS)
  echo "make-release-archive self-check ok"
  exit
fi
[[ $# == 2 && -f $1 ]] || { echo "usage: $0 <binary-path> <outdir>" >&2; exit 2; }
binary=$1 out=$2
if [[ -e $out ]] && { [[ ! -d $out ]] || [[ -n $(ls -A "$out") ]]; }; then
  echo "output directory is not empty: $out" >&2; exit 2
fi
mkdir -p "$out"
cp "$binary" "$out/furrowly"
chmod u+w "$out/furrowly"
strip "$out/furrowly"
cp "$(dirname "$0")/uninstall.sh" "$out/uninstall.sh"
hasher=(shasum -a 256)
command -v shasum >/dev/null 2>&1 || hasher=(sha256sum)
(
  cd "$out"
  printf 'binary: %s\nbytes: %s\nsha256: %s\ndate: %s\n' \
    "$(basename "$binary")" "$(wc -c <furrowly | tr -d ' ')" \
    "$("${hasher[@]}" furrowly | cut -d ' ' -f 1)" "$(date -u +%Y-%m-%d)" >manifest.txt
  "${hasher[@]}" furrowly manifest.txt uninstall.sh >SHA256SUMS
)
