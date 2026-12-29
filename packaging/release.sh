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
    || fail "set CLIPMINI_SIGN_IDENTITY to a Developer ID Application name or SHA-1"
case "$CLIPMINI_SIGN_IDENTITY" in
    "Developer ID Application:"*) ;;
    *) [[ "$CLIPMINI_SIGN_IDENTITY" =~ ^[0-9A-Fa-f]{40}$ ]] \
        || fail "CLIPMINI_SIGN_IDENTITY must be a Developer ID Application name or SHA-1" ;;
esac
[ -n "$CLIPMINI_NOTARY_PROFILE" ] \
    || fail "set CLIPMINI_NOTARY_PROFILE to a notarytool keychain profile"
xcrun --find notarytool >/dev/null 2>&1 \
    || fail "notarytool is unavailable; install the Xcode command line tools"
xcrun --find stapler >/dev/null 2>&1 \
    || fail "stapler is unavailable; install the Xcode command line tools"
[ -z "$(git --no-optional-locks -C "$CLIPMINI_ROOT" status --porcelain --untracked-files=all)" ] \
    || fail "release requires a clean git working tree"

CLIPMINI_WORK="$(mktemp -d "${TMPDIR:-/tmp}/clipmini-release.XXXXXX")"
CLIPMINI_STAGE_DIST=""
CLIPMINI_DIST="$CLIPMINI_ROOT/dist"
CLIPMINI_PREVIOUS_APP=""
cleanup() {
    if [ -n "$CLIPMINI_PREVIOUS_APP" ] && [ -e "$CLIPMINI_PREVIOUS_APP" ] && [ ! -e "$CLIPMINI_DIST/Clipmini.app" ]; then
        mv "$CLIPMINI_PREVIOUS_APP" "$CLIPMINI_DIST/Clipmini.app" || true
    fi
    if [ -n "$CLIPMINI_STAGE_DIST" ]; then
        rm -rf "$CLIPMINI_STAGE_DIST"
    fi
    rm -rf "$CLIPMINI_WORK"
}
trap cleanup EXIT

(
    # Cargo merges target arrays from --config with the repository's ARM flags.
    unset CARGO_ENCODED_RUSTFLAGS RUSTFLAGS CARGO_TARGET_AARCH64_APPLE_DARWIN_RUSTFLAGS
    CLIPMINI_REMAP_FLAGS="$(python3 -c 'import json, os; print(json.dumps([f"--remap-path-prefix={os.path.expanduser(\"~\")}=~"], ensure_ascii=False))')"
    export CLIPMINI_REMAP_FLAGS
    CARGO_TARGET_DIR="$CLIPMINI_WORK/target" \
        CLIPMINI_PROFILE=release \
        CLIPMINI_SIGN_IDENTITY="$CLIPMINI_SIGN_IDENTITY" \
        "$CLIPMINI_ROOT/packaging/build-app.sh" --output-dir "$CLIPMINI_WORK"
)

CLIPMINI_APP="$CLIPMINI_WORK/Clipmini.app"
CLIPMINI_VERSION="$(/usr/libexec/PlistBuddy \
    -c 'Print :CFBundleShortVersionString' "$CLIPMINI_APP/Contents/Info.plist")"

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

CLIPMINI_ARCHIVE_NAME="Clipmini-$CLIPMINI_VERSION-arm64.zip"
CLIPMINI_SUBMISSION="$CLIPMINI_WORK/Clipmini-submission.zip"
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

CLIPMINI_WORK_ARCHIVE="$CLIPMINI_WORK/$CLIPMINI_ARCHIVE_NAME"
ditto -c -k --keepParent "$CLIPMINI_APP" "$CLIPMINI_WORK_ARCHIVE"
(
    cd "$CLIPMINI_WORK"
    shasum -a 256 "$CLIPMINI_ARCHIVE_NAME" > "$CLIPMINI_WORK/SHA256SUMS.txt"
)

[ ! -L "$CLIPMINI_DIST" ] || fail "dist directory is a symbolic link: $CLIPMINI_DIST"
mkdir -p "$CLIPMINI_DIST"
CLIPMINI_STAGE_DIST="$(mktemp -d "$CLIPMINI_DIST/.release.XXXXXX")"
CLIPMINI_PREVIOUS_APP="$CLIPMINI_STAGE_DIST/previous-Clipmini.app"
ditto "$CLIPMINI_APP" "$CLIPMINI_STAGE_DIST/Clipmini.app"
cp "$CLIPMINI_WORK_ARCHIVE" "$CLIPMINI_STAGE_DIST/$CLIPMINI_ARCHIVE_NAME"
cp "$CLIPMINI_WORK/SHA256SUMS.txt" "$CLIPMINI_STAGE_DIST/SHA256SUMS.txt"

CLIPMINI_ARCHIVE="$CLIPMINI_DIST/$CLIPMINI_ARCHIVE_NAME"
if [ -e "$CLIPMINI_DIST/Clipmini.app" ] || [ -L "$CLIPMINI_DIST/Clipmini.app" ]; then
    mv "$CLIPMINI_DIST/Clipmini.app" "$CLIPMINI_PREVIOUS_APP"
fi
mv "$CLIPMINI_STAGE_DIST/Clipmini.app" "$CLIPMINI_DIST/Clipmini.app"
mv -f "$CLIPMINI_STAGE_DIST/$CLIPMINI_ARCHIVE_NAME" "$CLIPMINI_ARCHIVE"
mv -f "$CLIPMINI_STAGE_DIST/SHA256SUMS.txt" "$CLIPMINI_DIST/SHA256SUMS.txt"
printf '%s\n' "$CLIPMINI_ARCHIVE"
