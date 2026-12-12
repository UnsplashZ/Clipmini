#!/bin/bash
set -euo pipefail

CLIPMINI_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CLIPMINI_PROFILE="${CLIPMINI_PROFILE:-release}"
CLIPMINI_SIGN_IDENTITY="${CLIPMINI_SIGN_IDENTITY:-}"
CLIPMINI_TARGET="aarch64-apple-darwin"
CLIPMINI_TARGET_DIR="${CARGO_TARGET_DIR:-$CLIPMINI_ROOT/target}"

fail() {
    printf 'build-app: %s\n' "$*" >&2
    exit 2
}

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

CLIPMINI_VERSION="$(sed -n '/^\[package\]/,/^\[/p' "$CLIPMINI_ROOT/Cargo.toml" \
    | awk -F '"' '/^version[[:space:]]*=/ { print $2; exit }')"
if ! [[ "$CLIPMINI_VERSION" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]]; then
    printf 'Cargo package version %q is not a numeric X.Y[.Z] bundle version\n' \
        "$CLIPMINI_VERSION" >&2
    exit 2
fi

if [ -z "${CLIPMINI_BUILD_NUMBER:-}" ]; then
    if CLIPMINI_GIT_COUNT="$(git -C "$CLIPMINI_ROOT" rev-list --count HEAD 2>/dev/null)"; then
        CLIPMINI_BUILD_NUMBER="$CLIPMINI_GIT_COUNT"
    else
        CLIPMINI_BUILD_NUMBER=1
    fi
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
            | awk -F '\t' -v key="$CLIPMINI_SIGN_IDENTITY" '$2 == key')"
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
    -c 'Print :LSMinimumSystemVersion' "$CLIPMINI_ROOT/packaging/Info.plist")"

cd "$CLIPMINI_ROOT"
MACOSX_DEPLOYMENT_TARGET="$CLIPMINI_MINIMUM_OS" cargo build --locked \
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

mkdir -p "$CLIPMINI_ROOT/dist"
CLIPMINI_STAGING="$(mktemp -d "$CLIPMINI_ROOT/dist/.Clipmini.XXXXXX")"
trap 'rm -rf "$CLIPMINI_STAGING"' EXIT
CLIPMINI_BUNDLE="$CLIPMINI_STAGING/Clipmini.app"
mkdir -p "$CLIPMINI_BUNDLE/Contents/MacOS" "$CLIPMINI_BUNDLE/Contents/Resources"

cp "$CLIPMINI_BINARY" "$CLIPMINI_BUNDLE/Contents/MacOS/clipmini"
cp "$CLIPMINI_ROOT/packaging/Info.plist" "$CLIPMINI_BUNDLE/Contents/Info.plist"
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
    -c "Set :CFBundleShortVersionString $CLIPMINI_VERSION" \
    "$CLIPMINI_BUNDLE/Contents/Info.plist"
/usr/libexec/PlistBuddy \
    -c "Set :CFBundleVersion $CLIPMINI_BUILD_NUMBER" \
    "$CLIPMINI_BUNDLE/Contents/Info.plist"
plutil -lint "$CLIPMINI_BUNDLE/Contents/Info.plist" >/dev/null

CLIPMINI_BUNDLE_ID="$(/usr/libexec/PlistBuddy \
    -c 'Print :CFBundleIdentifier' "$CLIPMINI_BUNDLE/Contents/Info.plist")"
if [ "$CLIPMINI_BUNDLE_ID" != "com.clipmini.Clipmini" ]; then
    printf 'Unexpected bundle identifier: %s\n' "$CLIPMINI_BUNDLE_ID" >&2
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
    case "$CLIPMINI_SIGNATURE" in
        *"Authority=$CLIPMINI_SIGN_IDENTITY_NAME"*) ;;
        *) fail "bundle signature does not name $CLIPMINI_SIGN_IDENTITY_NAME" ;;
    esac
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

if [ -e "$CLIPMINI_ROOT/dist/Clipmini.app" ]; then
    rm -rf "$CLIPMINI_ROOT/dist/Clipmini.app"
fi
mv "$CLIPMINI_BUNDLE" "$CLIPMINI_ROOT/dist/Clipmini.app"
printf '%s\n' "$CLIPMINI_ROOT/dist/Clipmini.app"
