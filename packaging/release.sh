#!/bin/bash
set -euo pipefail

CLIPMINI_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CLIPMINI_SIGN_IDENTITY="${CLIPMINI_SIGN_IDENTITY:-}"
CLIPMINI_NOTARY_PROFILE="${CLIPMINI_NOTARY_PROFILE:-}"

fail() {
    printf 'release: %s\n' "$*" >&2
    exit 1
}

[ -n "$CLIPMINI_SIGN_IDENTITY" ] \
    || fail "set CLIPMINI_SIGN_IDENTITY to a 'Developer ID Application: ...' identity"
case "$CLIPMINI_SIGN_IDENTITY" in
    "Developer ID Application:"*) ;;
    *) fail "CLIPMINI_SIGN_IDENTITY must name a Developer ID Application identity" ;;
esac
[ -n "$CLIPMINI_NOTARY_PROFILE" ] \
    || fail "set CLIPMINI_NOTARY_PROFILE to a notarytool keychain profile"
xcrun --find notarytool >/dev/null 2>&1 \
    || fail "notarytool is unavailable; install the Xcode command line tools"
xcrun --find stapler >/dev/null 2>&1 \
    || fail "stapler is unavailable; install the Xcode command line tools"

CLIPMINI_PROFILE=release \
    CLIPMINI_SIGN_IDENTITY="$CLIPMINI_SIGN_IDENTITY" \
    "$CLIPMINI_ROOT/packaging/build-app.sh"

CLIPMINI_APP="$CLIPMINI_ROOT/dist/Clipmini.app"
CLIPMINI_VERSION="$(/usr/libexec/PlistBuddy \
    -c 'Print :CFBundleShortVersionString' "$CLIPMINI_APP/Contents/Info.plist")"
CLIPMINI_BUILD="$(/usr/libexec/PlistBuddy \
    -c 'Print :CFBundleVersion' "$CLIPMINI_APP/Contents/Info.plist")"

if ! CLIPMINI_SIGNATURE="$(codesign --display --verbose=4 "$CLIPMINI_APP" 2>&1)"; then
    fail "could not read the app signature"
fi
case "$CLIPMINI_SIGNATURE" in
    *"Authority=Developer ID Application:"*) ;;
    *) fail "bundle is not signed by a Developer ID Application identity" ;;
esac
case "$CLIPMINI_SIGNATURE" in
    *"(runtime)"*) ;;
    *) fail "bundle is not using the hardened runtime" ;;
esac
case "$CLIPMINI_SIGNATURE" in
    *"Timestamp="*) ;;
    *) fail "bundle has no secure signing timestamp" ;;
esac
codesign --verify --strict --verbose=2 "$CLIPMINI_APP"

CLIPMINI_ARCHIVE="$CLIPMINI_ROOT/dist/Clipmini-$CLIPMINI_VERSION-$CLIPMINI_BUILD.zip"
CLIPMINI_WORK="$(mktemp -d "${TMPDIR:-/tmp}/clipmini-release.XXXXXX")"
trap 'rm -rf "$CLIPMINI_WORK"' EXIT
CLIPMINI_SUBMISSION="$CLIPMINI_WORK/Clipmini.zip"
ditto -c -k --keepParent "$CLIPMINI_APP" "$CLIPMINI_SUBMISSION"

CLIPMINI_NOTARY_LOG="$CLIPMINI_WORK/notary.log"
if ! xcrun notarytool submit "$CLIPMINI_SUBMISSION" \
    --keychain-profile "$CLIPMINI_NOTARY_PROFILE" --wait | tee "$CLIPMINI_NOTARY_LOG"; then
    fail "notarytool submission failed"
fi
grep -q 'status: Accepted' "$CLIPMINI_NOTARY_LOG" \
    || fail "notarization did not return Accepted"

xcrun stapler staple "$CLIPMINI_APP"
xcrun stapler validate "$CLIPMINI_APP"
codesign --verify --strict --verbose=2 "$CLIPMINI_APP"
/usr/sbin/spctl --assess --type execute --verbose=4 "$CLIPMINI_APP"

rm -f "$CLIPMINI_ARCHIVE"
ditto -c -k --keepParent "$CLIPMINI_APP" "$CLIPMINI_ARCHIVE"
printf '%s\n' "$CLIPMINI_ARCHIVE"
