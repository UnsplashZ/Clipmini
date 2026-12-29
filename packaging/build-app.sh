#!/bin/bash
set -euo pipefail

CLIPMINI_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CLIPMINI_INFO_PLIST="$CLIPMINI_ROOT/packaging/Info.plist"
CLIPMINI_PROFILE="${CLIPMINI_PROFILE:-release}"
CLIPMINI_SIGN_IDENTITY="${CLIPMINI_SIGN_IDENTITY:-}"
CLIPMINI_TARGET="aarch64-apple-darwin"
CLIPMINI_TARGET_DIR="${CARGO_TARGET_DIR:-$CLIPMINI_ROOT/target}"
CLIPMINI_BUNDLE_ID="com.clipmini.Clipmini"
CLIPMINI_OUTPUT_DIR="$CLIPMINI_ROOT/dist"
CLIPMINI_ISOLATED_OUTPUT=0

fail() {
    printf 'build-app: %s\n' "$*" >&2
    exit 2
}

if [ "$#" -ne 0 ]; then
    [ "$#" -eq 2 ] && [ "$1" = "--output-dir" ] && [ -n "$2" ] \
        || fail "usage: build-app.sh [--output-dir DIR]"
    case "$2" in
        /*) CLIPMINI_OUTPUT_DIR="$2" ;;
        *) CLIPMINI_OUTPUT_DIR="$PWD/$2" ;;
    esac
    CLIPMINI_ISOLATED_OUTPUT=1
fi

CLIPMINI_OUTPUT_APP="$CLIPMINI_OUTPUT_DIR/Clipmini.app"
if [ "$CLIPMINI_ISOLATED_OUTPUT" -eq 1 ] \
    && { [ -e "$CLIPMINI_OUTPUT_APP" ] || [ -L "$CLIPMINI_OUTPUT_APP" ]; }; then
    fail "isolated output already exists: $CLIPMINI_OUTPUT_APP"
fi

clipmini_signing_identities() {
    local line
    while IFS= read -r line; do
        if [[ "$line" =~ ^[[:space:]]*[0-9]+\)[[:space:]]+([0-9A-Fa-f]{40})[[:space:]]+\"(.+)\"$ ]]; then
            printf '%s\t%s\n' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}"
        fi
    done < <(/usr/bin/security find-identity -v -p codesigning 2>/dev/null)
}

case "$CLIPMINI_PROFILE" in
    release)
        CLIPMINI_CARGO_PROFILE=release
        CLIPMINI_PRODUCT_DIR=release
        ;;
    debug)
        CLIPMINI_CARGO_PROFILE=dev
        CLIPMINI_PRODUCT_DIR=debug
        ;;
    *)
        printf 'Unsupported CLIPMINI_PROFILE: %s\n' "$CLIPMINI_PROFILE" >&2
        exit 2
        ;;
esac

CLIPMINI_VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$CLIPMINI_INFO_PLIST")"
CLIPMINI_CARGO_VERSION="$(sed -n '/^\[package\]/,/^\[/p' "$CLIPMINI_ROOT/Cargo.toml" \
    | awk -F '"' '/^version[[:space:]]*=/ { print $2; exit }')"
[[ "$CLIPMINI_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] \
    || fail "Info.plist version must be numeric X.Y.Z: $CLIPMINI_VERSION"
[ "$CLIPMINI_VERSION" = "$CLIPMINI_CARGO_VERSION" ] \
    || fail "Info.plist version $CLIPMINI_VERSION differs from Cargo.toml version $CLIPMINI_CARGO_VERSION"

if [ -z "${CLIPMINI_BUILD_NUMBER:-}" ]; then
    CLIPMINI_BUILD_NUMBER="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$CLIPMINI_INFO_PLIST")"
fi
if ! [[ "$CLIPMINI_BUILD_NUMBER" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]]; then
    printf 'Invalid CLIPMINI_BUILD_NUMBER: %s\n' "$CLIPMINI_BUILD_NUMBER" >&2
    exit 2
fi

CLIPMINI_SIGN_KIND=adhoc
CLIPMINI_SIGN_HARDENED=0
CLIPMINI_SIGN_IDENTITY_NAME=""

if [ "$CLIPMINI_SIGN_IDENTITY" = "-" ]; then
    :
elif [ -z "$CLIPMINI_SIGN_IDENTITY" ]; then
    CLIPMINI_DEVELOPMENT_IDENTITIES="$(clipmini_signing_identities \
        | awk -F '\t' '$2 ~ /^Apple Development: /')"
    if [ -z "$CLIPMINI_DEVELOPMENT_IDENTITIES" ]; then
        fail "no valid 'Apple Development' codesigning identity with its private key; install the certificate and unlock the login keychain, or set CLIPMINI_SIGN_IDENTITY to a SHA-1 from 'security find-identity -v -p codesigning' (use '-' only for isolated ad hoc testing)"
    fi
    CLIPMINI_DEVELOPMENT_NAMES="$(printf '%s\n' "$CLIPMINI_DEVELOPMENT_IDENTITIES" \
        | awk -F '\t' '{ print $2 }' | LC_ALL=C sort -u)"
    if [ "$(printf '%s\n' "$CLIPMINI_DEVELOPMENT_NAMES" | awk 'END { print NR }')" -ne 1 ]; then
        {
            printf 'build-app: multiple distinct Apple Development identities; set CLIPMINI_SIGN_IDENTITY to one SHA-1:\n' >&2
            printf '%s\n' "$CLIPMINI_DEVELOPMENT_IDENTITIES" \
                | LC_ALL=C sort | awk -F '\t' '{ printf "  %s  %s\n", $1, $2 }' >&2
        }
        exit 2
    fi
    CLIPMINI_SIGN_IDENTITY="$(printf '%s\n' "$CLIPMINI_DEVELOPMENT_IDENTITIES" \
        | LC_ALL=C sort | awk -F '\t' 'NR == 1 { print $1 }')"
    CLIPMINI_SIGN_IDENTITY_NAME="$(printf '%s\n' "$CLIPMINI_DEVELOPMENT_IDENTITIES" \
        | awk -F '\t' -v hash="$CLIPMINI_SIGN_IDENTITY" '$1 == hash { print $2; exit }')"
    CLIPMINI_SIGN_KIND=certificate
    printf 'Signing with %s (%s)\n' \
        "$CLIPMINI_SIGN_IDENTITY_NAME" "$CLIPMINI_SIGN_IDENTITY" >&2
else
    if [[ "$CLIPMINI_SIGN_IDENTITY" =~ ^[0-9A-Fa-f]{40}$ ]]; then
        CLIPMINI_IDENTITY_KEY="$(printf '%s' "$CLIPMINI_SIGN_IDENTITY" | tr 'A-F' 'a-f')"
        CLIPMINI_MATCHES="$(clipmini_signing_identities \
            | awk -F '\t' -v key="$CLIPMINI_IDENTITY_KEY" 'tolower($1) == key')"
        CLIPMINI_IDENTITY_DESC="SHA-1 $CLIPMINI_SIGN_IDENTITY"
    else
        CLIPMINI_MATCHES="$(clipmini_signing_identities \
            | CLIPMINI_AWK_KEY="$CLIPMINI_SIGN_IDENTITY" awk -F '\t' '$2 == ENVIRON["CLIPMINI_AWK_KEY"]')"
        CLIPMINI_IDENTITY_DESC="common name '$CLIPMINI_SIGN_IDENTITY'"
    fi
    if [ -z "$CLIPMINI_MATCHES" ]; then
        fail "CLIPMINI_SIGN_IDENTITY ($CLIPMINI_IDENTITY_DESC) is not a valid codesigning identity with its private key; unlock the login keychain or choose a SHA-1 from 'security find-identity -v -p codesigning'"
    fi
    if [ "$(printf '%s\n' "$CLIPMINI_MATCHES" | awk 'END { print NR }')" -ne 1 ]; then
        {
            printf 'build-app: CLIPMINI_SIGN_IDENTITY (%s) matches multiple identities; use a SHA-1:\n' \
                "$CLIPMINI_IDENTITY_DESC" >&2
            printf '%s\n' "$CLIPMINI_MATCHES" \
                | LC_ALL=C sort | awk -F '\t' '{ printf "  %s  %s\n", $1, $2 }' >&2
        }
        exit 2
    fi
    CLIPMINI_SIGN_IDENTITY="$(printf '%s\n' "$CLIPMINI_MATCHES" \
        | awk -F '\t' 'NR == 1 { print $1 }')"
    CLIPMINI_SIGN_IDENTITY_NAME="$(printf '%s\n' "$CLIPMINI_MATCHES" \
        | awk -F '\t' 'NR == 1 { print $2 }')"
    CLIPMINI_SIGN_KIND=certificate
    case "$CLIPMINI_SIGN_IDENTITY_NAME" in
        "Developer ID Application:"*) CLIPMINI_SIGN_HARDENED=1 ;;
    esac
fi

CLIPMINI_MINIMUM_OS="$(/usr/libexec/PlistBuddy \
    -c 'Print :LSMinimumSystemVersion' "$CLIPMINI_INFO_PLIST")"

CLIPMINI_BUILD_KIND=development
if [ "$CLIPMINI_SIGN_HARDENED" -eq 1 ] && [ "$CLIPMINI_PROFILE" = release ]; then
    CLIPMINI_BUILD_KIND=distribution
fi
CLIPMINI_SOURCE_REVISION=unknown
if CLIPMINI_COMMIT="$(git -C "$CLIPMINI_ROOT" rev-parse --short=12 HEAD 2>/dev/null)"; then
    CLIPMINI_SOURCE_REVISION="$CLIPMINI_COMMIT"
    if [ -n "$(git --no-optional-locks -C "$CLIPMINI_ROOT" status --porcelain)" ]; then
        CLIPMINI_SOURCE_REVISION="$CLIPMINI_SOURCE_REVISION-dirty"
    fi
fi

cd "$CLIPMINI_ROOT"
if [ -n "${CLIPMINI_REMAP_FLAGS:-}" ]; then
    CLIPMINI_CARGO_CONFIG=(--config "target.$CLIPMINI_TARGET.rustflags=$CLIPMINI_REMAP_FLAGS")
fi
MACOSX_DEPLOYMENT_TARGET="$CLIPMINI_MINIMUM_OS" cargo build --locked ${CLIPMINI_CARGO_CONFIG[@]+"${CLIPMINI_CARGO_CONFIG[@]}"} \
    --manifest-path "$CLIPMINI_ROOT/Cargo.toml" \
    --target "$CLIPMINI_TARGET" --target-dir "$CLIPMINI_TARGET_DIR" \
    --profile "$CLIPMINI_CARGO_PROFILE"

CLIPMINI_BINARY="$CLIPMINI_TARGET_DIR/$CLIPMINI_TARGET/$CLIPMINI_PRODUCT_DIR/clipmini"
if [ ! -f "$CLIPMINI_BINARY" ]; then
    printf 'Expected binary not found: %s\n' "$CLIPMINI_BINARY" >&2
    exit 1
fi
CLIPMINI_ARCHS="$(/usr/bin/lipo -archs "$CLIPMINI_BINARY")"
if [ "$CLIPMINI_ARCHS" != "arm64" ]; then
    printf 'Expected an arm64-only binary, found: %s\n' "$CLIPMINI_ARCHS" >&2
    exit 1
fi

if [ "$CLIPMINI_ISOLATED_OUTPUT" -eq 0 ] && [ -L "$CLIPMINI_OUTPUT_DIR" ]; then
    fail "default output directory is a symbolic link: $CLIPMINI_OUTPUT_DIR"
fi
mkdir -p "$CLIPMINI_OUTPUT_DIR"
CLIPMINI_STAGING="$(mktemp -d "$CLIPMINI_OUTPUT_DIR/.Clipmini.XXXXXX")"
CLIPMINI_BUNDLE="$CLIPMINI_STAGING/Clipmini.app"
CLIPMINI_PREVIOUS_DIR="$CLIPMINI_STAGING/previous"
CLIPMINI_PREVIOUS_APP="$CLIPMINI_PREVIOUS_DIR/Clipmini.app"

cleanup() {
    if [ -e "$CLIPMINI_PREVIOUS_APP" ] && [ -e "$CLIPMINI_BUNDLE" ]; then
        if ! mv -n "$CLIPMINI_PREVIOUS_APP" "$CLIPMINI_OUTPUT_DIR/" \
            || [ -e "$CLIPMINI_PREVIOUS_APP" ]; then
            printf 'build-app: previous bundle remains at %s\n' "$CLIPMINI_PREVIOUS_APP" >&2
            return
        fi
    fi
    rm -rf "$CLIPMINI_STAGING"
}

trap cleanup EXIT
mkdir -p "$CLIPMINI_BUNDLE/Contents/MacOS" "$CLIPMINI_BUNDLE/Contents/Resources"

cp "$CLIPMINI_BINARY" "$CLIPMINI_BUNDLE/Contents/MacOS/clipmini"
cp "$CLIPMINI_INFO_PLIST" "$CLIPMINI_BUNDLE/Contents/Info.plist"
cp "$CLIPMINI_ROOT/LICENSE" "$CLIPMINI_BUNDLE/Contents/Resources/LICENSE"

CLIPMINI_ICONSET="$CLIPMINI_STAGING/Clipmini.iconset"
swift "$CLIPMINI_ROOT/packaging/make-icon.swift" "$CLIPMINI_ROOT/packaging/Clipmini.png" "$CLIPMINI_ICONSET"
iconutil --convert icns \
    --output "$CLIPMINI_BUNDLE/Contents/Resources/Clipmini.icns" "$CLIPMINI_ICONSET"

CLIPMINI_METADATA="$CLIPMINI_STAGING/cargo-metadata.json"
cargo metadata --locked --filter-platform "$CLIPMINI_TARGET" --format-version 1 \
    --manifest-path "$CLIPMINI_ROOT/Cargo.toml" > "$CLIPMINI_METADATA"
swift "$CLIPMINI_ROOT/packaging/make-notices.swift" \
    "$CLIPMINI_METADATA" "$CLIPMINI_BUNDLE/Contents/Resources/THIRD-PARTY-NOTICES.txt" \
    "$CLIPMINI_ROOT/packaging/licenses"

/usr/libexec/PlistBuddy \
    -c "Set :CFBundleVersion $CLIPMINI_BUILD_NUMBER" \
    -c "Set :ClipminiBuildKind $CLIPMINI_BUILD_KIND" \
    -c "Set :ClipminiSourceRevision $CLIPMINI_SOURCE_REVISION" \
    "$CLIPMINI_BUNDLE/Contents/Info.plist"
plutil -lint "$CLIPMINI_BUNDLE/Contents/Info.plist" >/dev/null

CLIPMINI_BUILT_ID="$(/usr/libexec/PlistBuddy \
    -c 'Print :CFBundleIdentifier' "$CLIPMINI_BUNDLE/Contents/Info.plist")"
if [ "$CLIPMINI_BUILT_ID" != "$CLIPMINI_BUNDLE_ID" ]; then
    printf 'Unexpected bundle identifier: %s\n' "$CLIPMINI_BUILT_ID" >&2
    exit 1
fi

CLIPMINI_SIGN_FLAGS=(--force --sign "$CLIPMINI_SIGN_IDENTITY")
if [ "$CLIPMINI_SIGN_HARDENED" -eq 1 ]; then
    CLIPMINI_SIGN_FLAGS+=(--options runtime --timestamp)
fi
codesign "${CLIPMINI_SIGN_FLAGS[@]}" "$CLIPMINI_BUNDLE"
codesign --verify --strict --verbose=2 "$CLIPMINI_BUNDLE"

if [ "$CLIPMINI_SIGN_KIND" = "certificate" ]; then
    if ! CLIPMINI_SIGNATURE="$(codesign --display --verbose=4 "$CLIPMINI_BUNDLE" 2>&1)"; then
        fail "could not read the signature from the signed bundle"
    fi
    printf '%s\n' "$CLIPMINI_SIGNATURE" | grep -Fqx "Authority=$CLIPMINI_SIGN_IDENTITY_NAME" \
        || fail "bundle signature does not name $CLIPMINI_SIGN_IDENTITY_NAME"
    case "$CLIPMINI_SIGNATURE" in
        *"TeamIdentifier=not set"*)
            fail "bundle signature has no team identifier"
            ;;
        *"TeamIdentifier="*) ;;
        *) fail "bundle signature has no team identifier" ;;
    esac

    CLIPMINI_REQUIREMENT="$(codesign --display --requirements - "$CLIPMINI_BUNDLE" 2>&1)" \
        || fail "could not read the designated requirement from the signed bundle"
    CLIPMINI_REQUIREMENT="$(printf '%s\n' "$CLIPMINI_REQUIREMENT" \
        | sed -n 's/^[[:space:]]*designated => //p')"
    case "$CLIPMINI_REQUIREMENT" in
        "") fail "bundle has no designated requirement" ;;
        *cdhash*) fail "designated requirement is cdhash-only, not certificate-backed" ;;
        *"anchor apple generic"*) ;;
        *) fail "designated requirement is not certificate-backed: $CLIPMINI_REQUIREMENT" ;;
    esac
fi

if [ -e "$CLIPMINI_OUTPUT_APP" ] || [ -L "$CLIPMINI_OUTPUT_APP" ]; then
    [ "$CLIPMINI_ISOLATED_OUTPUT" -eq 0 ] \
        || fail "isolated output already exists: $CLIPMINI_OUTPUT_APP"
    [ ! -L "$CLIPMINI_OUTPUT_APP" ] && [ -d "$CLIPMINI_OUTPUT_APP" ] \
        && [ -f "$CLIPMINI_OUTPUT_APP/Contents/Info.plist" ] \
        && [ -f "$CLIPMINI_OUTPUT_APP/Contents/MacOS/clipmini" ] \
        || fail "refusing to replace a path that is not a regular app bundle: $CLIPMINI_OUTPUT_APP"
    CLIPMINI_PREVIOUS_ID="$(/usr/libexec/PlistBuddy \
        -c 'Print :CFBundleIdentifier' "$CLIPMINI_OUTPUT_APP/Contents/Info.plist" 2>/dev/null)" \
        || fail "cannot read bundle identifier: $CLIPMINI_OUTPUT_APP"
    [ "$CLIPMINI_PREVIOUS_ID" = "$CLIPMINI_BUNDLE_ID" ] \
        || fail "refusing to replace a bundle with identifier $CLIPMINI_PREVIOUS_ID: $CLIPMINI_OUTPUT_APP"
    mkdir "$CLIPMINI_PREVIOUS_DIR"
    mv "$CLIPMINI_OUTPUT_APP" "$CLIPMINI_PREVIOUS_DIR/"
fi
if ! mv -n "$CLIPMINI_BUNDLE" "$CLIPMINI_OUTPUT_DIR/" || [ -e "$CLIPMINI_BUNDLE" ]; then
    fail "could not place the new bundle at $CLIPMINI_OUTPUT_APP"
fi
printf '%s\n' "$CLIPMINI_OUTPUT_APP"
