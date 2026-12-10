#!/usr/bin/env bash
# Build the SHA256SUMS file of a release.
#
#   release-checksums.sh fetch <tag> <dir>   download every asset of the (draft) release into <dir>
#                                            (needs gh, GH_TOKEN and GH_REPO)
#   release-checksums.sh sums <dir>          write <dir>/SHA256SUMS: one sorted line per file,
#                                            skipping SHA256SUMS and the per-file *.sha256
#   release-checksums.sh --self-check
#
# Both release workflows run fetch, sums, then upload SHA256SUMS with --clobber. They are serialized
# by the shared draft-release concurrency group, so the last one to finish publishes the complete list.
set -euo pipefail

fetch() {
  local tag=$1 dir=$2 id aid name
  : "${GH_REPO:?}"
  mkdir -p "$dir"
  # `gh release download` cannot see a draft, so go through the releases API.
  id=$(TAG=$tag gh api --paginate "repos/$GH_REPO/releases" --jq '.[] | select(.tag_name == $ENV.TAG) | .id' | sed -n 1p)
  [[ -n $id ]] || { echo "release-checksums: no release for $tag" >&2; return 1; }
  gh api --paginate "repos/$GH_REPO/releases/$id/assets" --jq '.[] | "\(.id)\t\(.name)"' |
    while IFS=$'\t' read -r aid name; do
      [[ $name != */* && $name != .* ]] || { echo "release-checksums: unsafe asset name: $name" >&2; return 1; }
      gh api -H 'Accept: application/octet-stream' "repos/$GH_REPO/releases/assets/$aid" >"$dir/$name"
    done
}

sums() {
  local dir=$1 name
  local hasher=(sha256sum)
  command -v sha256sum >/dev/null 2>&1 || hasher=(shasum -a 256)
  cd "$dir"
  rm -f SHA256SUMS SHA256SUMS.tmp
  find . -maxdepth 1 -type f | sed 's|^\./||' | LC_ALL=C sort | while IFS= read -r name; do
    case $name in SHA256SUMS* | *.sha256) continue ;; esac
    "${hasher[@]}" "$name"
  done >SHA256SUMS.tmp
  [[ -s SHA256SUMS.tmp ]] || { echo "release-checksums: no files to checksum in $dir" >&2; rm -f SHA256SUMS.tmp; return 1; }
  mv SHA256SUMS.tmp SHA256SUMS
  cat SHA256SUMS
}

self_check() {
  local d
  d=$(mktemp -d)
  trap 'rm -rf "$d"' RETURN
  printf b >"$d/b.zip"
  printf a >"$d/a.msi"
  printf x >"$d/a.msi.sha256" # per-file checksums are not listed
  (sums "$d" >/dev/null)
  [[ $(wc -l <"$d/SHA256SUMS" | tr -d ' ') == 2 ]] || { echo "self-check: expected two lines" >&2; return 1; }
  [[ $(awk '{print $2}' "$d/SHA256SUMS" | tr '\n' ' ') == "a.msi b.zip " ]] || { echo "self-check: not sorted or wrong files" >&2; return 1; }
  (cd "$d" && if command -v sha256sum >/dev/null 2>&1; then sha256sum -c SHA256SUMS; else shasum -a 256 -c SHA256SUMS; fi) >/dev/null
  echo "release-checksums self-check ok"
}

case ${1:-} in
  fetch) [[ $# -eq 3 ]] || { echo "usage: $0 fetch <tag> <dir>" >&2; exit 2; }; fetch "$2" "$3" ;;
  sums) [[ $# -eq 2 ]] || { echo "usage: $0 sums <dir>" >&2; exit 2; }; sums "$2" ;;
  --self-check) self_check ;;
  *) echo "usage: $0 fetch <tag> <dir> | sums <dir> | --self-check" >&2; exit 2 ;;
esac
