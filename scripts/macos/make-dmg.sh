#!/bin/bash
# Package an app into a compressed DMG with an /Applications link, the licence files and,
# for an unsigned (ad-hoc) build, a first-run note, then sign the DMG.
#
#   make-dmg.sh <Furrowly.app> <out.dmg>
#
# FURROWLY_SIGN_IDENTITY: Developer ID identity SHA-1; unset or "-" signs ad-hoc. Ad-hoc is the
# default release path: Gatekeeper then needs the first-run override from docs/install.md.
set -euo pipefail

app="${1:-}"
dmg="${2:-}"
[ -d "$app" ] && [ -n "$dmg" ] || { echo "usage: $0 <Furrowly.app> <out.dmg>" >&2; exit 1; }
identity="${FURROWLY_SIGN_IDENTITY:--}"
repo="$(cd "$(dirname "$0")/../.." && pwd)"

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
ditto "$app" "$stage/$(basename "$app")"
ln -s /Applications "$stage/Applications"

# Licence texts travel next to the app; the signed bundle itself is not modified.
for f in LICENSE-MIT LICENSE-APACHE NOTICE THIRD_PARTY_LICENSES.md; do
  [ -f "$repo/$f" ] || { echo "error: $repo/$f is missing; every artifact must carry it" >&2; exit 1; }
  cp "$repo/$f" "$stage/$f"
done
cp "$repo/third_party/onnxruntime-1.31.0/LICENSE" "$stage/ONNXRUNTIME-LICENSE"
cp "$repo/third_party/onnxruntime-1.31.0/ThirdPartyNotices.txt" "$stage/ONNXRUNTIME-THIRD-PARTY-NOTICES.txt"

if [ "$identity" = "-" ]; then
  cat >"$stage/Open Furrowly first.txt" <<'NOTE'
Furrowly is not signed with an Apple Developer ID and is not notarized, so macOS blocks
the first launch.

1. Drag Furrowly.app to Applications.
2. Open Furrowly once. macOS blocks it. Then open System Settings > Privacy & Security and
   click "Open Anyway" next to Furrowly (the button appears only after the first attempt).
   On macOS 14 you can instead right-click Furrowly in Applications, choose Open, then Open again.
3. Or remove the quarantine flag for this app only, once, in Terminal:
     xattr -dr com.apple.quarantine /Applications/Furrowly.app

Compare the download with the SHA256SUMS file on the release page before you do this.
NOTE
fi

mkdir -p "$(dirname "$dmg")"
rm -f "$dmg"
hdiutil create -volname Furrowly -srcfolder "$stage" -fs HFS+ -format UDZO -ov "$dmg"

if [ "$identity" = "-" ]; then
  codesign --force --sign - "$dmg"
else
  codesign --force --timestamp --sign "$identity" "$dmg"
fi
codesign --verify --strict --verbose=2 "$dmg"
echo "dmg ready: $dmg"
