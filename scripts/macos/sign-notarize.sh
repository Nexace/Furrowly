#!/bin/bash
# Sign (and, only with a Developer ID, notarize) the macOS app. Never uses `codesign --deep`:
# nested code is signed inside-out, first the core, then the app around it.
#
# Default (no FURROWLY_SIGN_IDENTITY): ad-hoc signing, the unsigned distribution path. The result
# runs after the first-run override in docs/install.md. The Developer ID and notarize paths below
# are optional and used only when the release workflow finds the Apple secrets.
#
#   sign-notarize.sh app            sign target/universal/furrowly, archive and
#                                   export target/macos/export/Furrowly.app
#   sign-notarize.sh notarize DMG   notarize, staple and Gatekeeper-check DMG
#
# Environment:
#   FURROWLY_SIGN_IDENTITY  SHA-1 of a "Developer ID Application" identity in the
#                           keychain search list; unset or "-" means ad-hoc (default)
#   FURROWLY_TEAM_ID        Apple team ID (required unless ad-hoc)
#   NOTARY_KEY_PATH, NOTARY_KEY_ID, NOTARY_ISSUER_ID
#                           App Store Connect API key (notarize only)
set -euo pipefail

repo="$(cd "$(dirname "$0")/../.." && pwd)"
out="$repo/target/macos"
identity="${FURROWLY_SIGN_IDENTITY:--}"

die() { echo "error: $*" >&2; exit 1; }

sign_app() {
  local core="$repo/target/universal/furrowly"
  [ -x "$core" ] || die "$core not found; run scripts/macos/build-core-universal.sh first"

  rm -rf "$out/Furrowly.xcarchive" "$out/export"
  mkdir -p "$out"
  local signed_core="$out/furrowly"
  cp "$core" "$signed_core"
  # The reranker worker rides next to the core (Contents/MacOS/furrowly-rerank) with its own identifier.
  local rerank="$repo/target/universal/furrowly-rerank"
  [ -x "$rerank" ] || die "$rerank not found; run scripts/macos/build-core-universal.sh first"
  local signed_rerank="$out/furrowly-rerank"
  cp "$rerank" "$signed_rerank"

  local xcode_sign
  if [ "$identity" = "-" ]; then
    echo "ad-hoc signing (unsigned distribution): Gatekeeper needs the first-run override"
    codesign --force --options runtime --identifier dev.furrowly.core --sign - "$signed_core"
    codesign --force --options runtime --identifier dev.furrowly.rerank --sign - "$signed_rerank"
    xcode_sign=(CODE_SIGN_STYLE=Manual CODE_SIGN_IDENTITY=- DEVELOPMENT_TEAM=)
  else
    [ -n "${FURROWLY_TEAM_ID:-}" ] || die "FURROWLY_TEAM_ID is required for Developer ID signing"
    codesign --force --timestamp --options runtime --identifier dev.furrowly.core \
      --sign "$identity" "$signed_core"
    codesign --force --timestamp --options runtime --identifier dev.furrowly.rerank \
      --sign "$identity" "$signed_rerank"
    xcode_sign=(CODE_SIGN_STYLE=Manual "CODE_SIGN_IDENTITY=Developer ID Application"
      "DEVELOPMENT_TEAM=$FURROWLY_TEAM_ID" "OTHER_CODE_SIGN_FLAGS=--timestamp --options runtime")
  fi
  codesign --verify --strict --verbose=2 "$signed_core"
  codesign --verify --strict --verbose=2 "$signed_rerank"

  # The .xcodeproj is generated from project.yml and not checked in.
  if command -v xcodegen >/dev/null 2>&1; then
    (cd "$repo/apps/macos" && xcodegen generate --quiet)
  fi
  [ -d "$repo/apps/macos/Furrowly.xcodeproj" ] || die "Furrowly.xcodeproj missing; install xcodegen"

  xcodebuild archive \
    -project "$repo/apps/macos/Furrowly.xcodeproj" \
    -scheme Furrowly \
    -configuration Release \
    -destination 'generic/platform=macOS' \
    -archivePath "$out/Furrowly.xcarchive" \
    ONLY_ACTIVE_ARCH=NO \
    "FURROWLY_CORE_BINARY=$signed_core" \
    "FURROWLY_RERANK_BINARY=$signed_rerank" \
    "${xcode_sign[@]}"

  mkdir -p "$out/export"
  if [ "$identity" = "-" ]; then
    # exportArchive needs a real identity; the archived app is already ad-hoc signed.
    ditto "$out/Furrowly.xcarchive/Products/Applications/Furrowly.app" "$out/export/Furrowly.app"
  else
    local opts="$out/ExportOptions.plist"
    cat >"$opts" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>method</key><string>developer-id</string>
  <key>signingStyle</key><string>manual</string>
  <key>signingCertificate</key><string>Developer ID Application</string>
  <key>teamID</key><string>${FURROWLY_TEAM_ID}</string>
</dict>
</plist>
EOF
    xcodebuild -exportArchive \
      -archivePath "$out/Furrowly.xcarchive" \
      -exportPath "$out/export" \
      -exportOptionsPlist "$opts"
  fi

  local app="$out/export/Furrowly.app"
  codesign --verify --strict --verbose=2 "$app"
  # The export must keep the core's own signature and identifier.
  local core_info
  core_info="$(codesign --display --verbose=2 "$app/Contents/MacOS/furrowly" 2>&1)"
  grep -qx "Identifier=dev.furrowly.core" <<<"$core_info" || die "bundled core lost its dev.furrowly.core signature"
  local rerank_info
  rerank_info="$(codesign --display --verbose=2 "$app/Contents/MacOS/furrowly-rerank" 2>&1)"
  grep -qx "Identifier=dev.furrowly.rerank" <<<"$rerank_info" || die "bundled furrowly-rerank lost its dev.furrowly.rerank signature"
  echo "app ready: $app"
}

notarize_dmg() {
  local dmg="${1:-}"
  [ -f "$dmg" ] || die "usage: $0 notarize <dmg>"
  [ "$identity" != "-" ] || die "an ad-hoc signed DMG cannot be notarized"
  : "${NOTARY_KEY_PATH:?}" "${NOTARY_KEY_ID:?}" "${NOTARY_ISSUER_ID:?}"
  [ -f "$NOTARY_KEY_PATH" ] || die "NOTARY_KEY_PATH does not point at a file"

  local auth=(--key "$NOTARY_KEY_PATH" --key-id "$NOTARY_KEY_ID" --issuer "$NOTARY_ISSUER_ID")
  local result="$out/notary-submit.json"
  mkdir -p "$out"

  # Exit status alone is not enough: an "Invalid" submission can still exit 0.
  xcrun notarytool submit "$dmg" "${auth[@]}" --wait --timeout 45m --output-format json >"$result" || true
  local id status
  id="$(plutil -extract id raw -o - "$result" 2>/dev/null || true)"
  status="$(plutil -extract status raw -o - "$result" 2>/dev/null || true)"
  echo "notarization submission ${id:-<none>}: ${status:-<no status>}"
  [ -n "$id" ] || die "notarytool returned no submission id"

  # Fetch the log every time: it also lists warnings on accepted submissions.
  xcrun notarytool log "$id" "${auth[@]}" "$out/notary-log.json" || true
  if [ "$status" != "Accepted" ]; then
    [ -f "$out/notary-log.json" ] && cat "$out/notary-log.json" >&2
    die "notarization was not accepted (status: ${status:-unknown})"
  fi

  xcrun stapler staple "$dmg"
  xcrun stapler validate "$dmg"
  codesign --verify --strict --verbose=2 "$dmg"
  spctl -a -t open --context context:primary-signature -vv "$dmg"

  mnt="$(mktemp -d)"
  trap 'hdiutil detach "$mnt" -quiet || true' EXIT
  hdiutil attach "$dmg" -readonly -nobrowse -mountpoint "$mnt" -quiet
  codesign --verify --strict --verbose=2 "$mnt/Furrowly.app"
  local verdict
  verdict="$(spctl -a -t exec -vv "$mnt/Furrowly.app" 2>&1)"
  echo "$verdict"
  grep -q "source=Notarized Developer ID" <<<"$verdict" || die "Gatekeeper does not report Notarized Developer ID"
}

case "${1:-}" in
  app) sign_app ;;
  notarize) notarize_dmg "${2:-}" ;;
  *) die "usage: $0 app | notarize <dmg>" ;;
esac
