#!/bin/bash
# Package an app into a compressed DMG with an /Applications link, then sign it.
#
#   make-dmg.sh <Furrowly.app> <out.dmg>
#
# FURROWLY_SIGN_IDENTITY: Developer ID identity SHA-1; unset or "-" signs ad-hoc.
set -euo pipefail

app="${1:-}"
dmg="${2:-}"
[ -d "$app" ] && [ -n "$dmg" ] || { echo "usage: $0 <Furrowly.app> <out.dmg>" >&2; exit 1; }
identity="${FURROWLY_SIGN_IDENTITY:--}"

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT
ditto "$app" "$stage/$(basename "$app")"
ln -s /Applications "$stage/Applications"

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
