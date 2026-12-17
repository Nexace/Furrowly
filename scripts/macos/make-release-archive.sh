#!/usr/bin/env bash
# Build a CLI release directory plus a .tar.gz of it from a release binary.
# Usage: make-release-archive.sh <binary> <outdir> [worker-binary]
# The worker defaults to a furrowly-rerank file next to the binary, if present.
# The binary copy is stripped and, where `codesign` exists, ad-hoc signed
# (not a Developer ID signature, and not notarized).
set -euo pipefail

repo=$(cd "$(dirname "$0")/../.." && pwd)
licences=(LICENSE-MIT LICENSE-APACHE NOTICE THIRD_PARTY_LICENSES.md)
onnx_licences=(third_party/onnxruntime-1.31.0/LICENSE third_party/onnxruntime-1.31.0/ThirdPartyNotices.txt)
onnx_names=(ONNXRUNTIME-LICENSE ONNXRUNTIME-THIRD-PARTY-NOTICES.txt)

if [[ ${1:-} == --self-check ]]; then
  d=$(mktemp -d)
  trap 'rm -rf "$d"' EXIT
  cp "$(command -v bash)" "$d/original"
  cp "$(command -v bash)" "$d/furrowly-rerank"
  before=$(cksum <"$d/original")
  "$0" "$d/original" "$d/archive"
  [[ $before == "$(cksum <"$d/original")" ]]
  [[ -f $d/archive/furrowly-rerank ]]
  for f in "${licences[@]}"; do [[ -s $d/archive/$f ]]; done
  for f in "${onnx_names[@]}"; do [[ -s $d/archive/$f ]]; done
  "$d/archive/furrowly" --version >/dev/null
  hasher=(shasum -a 256)
  command -v shasum >/dev/null 2>&1 || hasher=(sha256sum)
  (cd "$d/archive" && "${hasher[@]}" -c SHA256SUMS)
  (cd "$d" && tar -tzf archive.tar.gz >/dev/null && "${hasher[@]}" -c archive.tar.gz.sha256)
  echo "make-release-archive self-check ok"
  exit
fi
[[ $# -ge 2 && $# -le 3 && -f $1 ]] || { echo "usage: $0 <binary-path> <outdir> [worker-binary]" >&2; exit 2; }
binary=$1 out=${2%/} worker=${3:-}
[[ -n $worker || ! -f $(dirname "$binary")/furrowly-rerank ]] || worker=$(dirname "$binary")/furrowly-rerank
[[ -z $worker || -f $worker ]] || { echo "worker not found: $worker" >&2; exit 2; }
for f in "${licences[@]}"; do
  [[ -s $repo/$f ]] || { echo "missing licence file: $f" >&2; exit 2; }
done
if [[ -e $out ]] && { [[ ! -d $out ]] || [[ -n $(ls -A "$out") ]]; }; then
  echo "output directory is not empty: $out" >&2; exit 2
fi
mkdir -p "$out"
prepare() { # <src> <dest>: copy, strip, re-sign (strip invalidates the signature)
  cp "$1" "$2"
  chmod u+w "$2"
  strip "$2"
  if command -v codesign >/dev/null 2>&1; then codesign --force --sign - "$2"; fi
}
prepare "$binary" "$out/furrowly"
"$out/furrowly" --version >/dev/null || { echo "stripped binary does not run" >&2; exit 1; }
files=(furrowly)
extra=()
if [[ -n $worker ]]; then
  for f in "${onnx_licences[@]}"; do
    [[ -s $repo/$f ]] || { echo "missing licence file: $f" >&2; exit 2; }
  done
  prepare "$worker" "$out/furrowly-rerank"
  files+=(furrowly-rerank)
  for i in "${!onnx_licences[@]}"; do
    cp "$repo/${onnx_licences[i]}" "$out/${onnx_names[i]}"
    extra+=("${onnx_names[i]}")
  done
fi
cp "$(dirname "$0")/uninstall.sh" "$out/uninstall.sh"
for f in "${licences[@]}"; do cp "$repo/$f" "$out/$f"; done
hasher=(shasum -a 256)
command -v shasum >/dev/null 2>&1 || hasher=(sha256sum)
(
  cd "$out"
  printf 'binary: %s\nbytes: %s\nsha256: %s\ndate: %s\nsigning: %s\n' \
    "$(basename "$binary")" "$(wc -c <furrowly | tr -d ' ')" \
    "$("${hasher[@]}" furrowly | cut -d ' ' -f 1)" "$(date -u +%Y-%m-%d)" \
    "$(command -v codesign >/dev/null 2>&1 && echo 'ad-hoc, not notarized' || echo 'unsigned (built without codesign)')" >manifest.txt
  "${hasher[@]}" "${files[@]}" manifest.txt uninstall.sh "${licences[@]}" "${extra[@]}" >SHA256SUMS
)
parent=$(cd "$(dirname "$out")" && pwd) base=$(basename "$out")
tar -czf "$parent/$base.tar.gz" -C "$parent" "$base"
(cd "$parent" && "${hasher[@]}" "$base.tar.gz" >"$base.tar.gz.sha256")
echo "wrote $out, $parent/$base.tar.gz and its .sha256"
