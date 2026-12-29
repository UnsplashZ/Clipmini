#!/bin/bash
# Build, validate, and install the locally signed Clipmini.app into /Applications.
set -euo pipefail

CLIPMINI_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CLIPMINI_BUNDLE_ID="com.clipmini.Clipmini"
CLIPMINI_BUILT_APP="$CLIPMINI_ROOT/dist/Clipmini.app"
CLIPMINI_DESTINATION="/Applications/Clipmini.app"
CLIPMINI_WORK=""
CLIPMINI_STAGE_ROOT=""
CLIPMINI_BACKUP_ROOT=""
CLIPMINI_BACKUP_APP=""
CLIPMINI_REPLACING=0

fail() {
    printf 'install: %s\n' "$*" >&2
    exit 1
}

cleanup() {
    CLIPMINI_STATUS=$?
    if [ "$CLIPMINI_REPLACING" = 1 ] \
        && [ -n "$CLIPMINI_BACKUP_APP" ] && [ -e "$CLIPMINI_BACKUP_APP" ]; then
        rm -rf "$CLIPMINI_DESTINATION" || true
        if mv "$CLIPMINI_BACKUP_APP" "$CLIPMINI_DESTINATION"; then
            printf 'install: restored the previous /Applications/Clipmini.app\n' >&2
            rm -rf "$CLIPMINI_BACKUP_ROOT" || true
        else
            printf 'install: could not restore the previous app; it remains at %s\n' \
                "$CLIPMINI_BACKUP_APP" >&2
        fi
        CLIPMINI_BACKUP_ROOT=""
    fi
    if [ -n "$CLIPMINI_WORK" ]; then
        rm -rf "$CLIPMINI_WORK" || true
    fi
    if [ -n "$CLIPMINI_STAGE_ROOT" ]; then
        rm -rf "$CLIPMINI_STAGE_ROOT" || true
    fi
    if [ -n "$CLIPMINI_BACKUP_ROOT" ]; then
        rm -rf "$CLIPMINI_BACKUP_ROOT" || true
    fi
    exit "$CLIPMINI_STATUS"
}

validate_bundle() {
    CLIPMINI_APP="$1"
    if [ ! -d "$CLIPMINI_APP" ] || [ ! -f "$CLIPMINI_APP/Contents/Info.plist" ]; then
        printf 'install: not an application bundle: %s\n' "$CLIPMINI_APP" >&2
        return 1
    fi

    CLIPMINI_APP_ID=""
    if ! CLIPMINI_APP_ID="$(/usr/libexec/PlistBuddy \
        -c 'Print :CFBundleIdentifier' "$CLIPMINI_APP/Contents/Info.plist" 2>/dev/null)"; then
        printf 'install: cannot read the bundle identifier of %s\n' "$CLIPMINI_APP" >&2
        return 1
    fi
    if [ "$CLIPMINI_APP_ID" != "$CLIPMINI_BUNDLE_ID" ]; then
        printf 'install: unexpected bundle identifier %s in %s (expected %s)\n' \
            "$CLIPMINI_APP_ID" "$CLIPMINI_APP" "$CLIPMINI_BUNDLE_ID" >&2
        return 1
    fi

    if ! codesign --verify --strict --verbose=2 "$CLIPMINI_APP" >/dev/null 2>&1; then
        printf 'install: signature verification failed for %s\n' "$CLIPMINI_APP" >&2
        return 1
    fi

    CLIPMINI_SIGNATURE=""
    if ! CLIPMINI_SIGNATURE="$(codesign -dv --verbose=4 "$CLIPMINI_APP" 2>&1)"; then
        printf 'install: cannot read the signature of %s\n' "$CLIPMINI_APP" >&2
        return 1
    fi
    case "$CLIPMINI_SIGNATURE" in
        *"Signature=adhoc"*)
            printf 'install: %s is ad hoc signed; installation requires an Apple certificate\n' \
                "$CLIPMINI_APP" >&2
            return 1
            ;;
    esac
    if ! grep -qE '^Authority=(Apple Development|Developer ID Application): ' \
        <<< "$CLIPMINI_SIGNATURE"; then
        printf 'install: %s is not signed by an Apple signing certificate\n' "$CLIPMINI_APP" >&2
        return 1
    fi
    if ! grep -qE '^TeamIdentifier=[^[:space:]]+$' <<< "$CLIPMINI_SIGNATURE"; then
        printf 'install: %s has no Apple team identifier\n' "$CLIPMINI_APP" >&2
        return 1
    fi

    CLIPMINI_APP_DR=""
    if ! CLIPMINI_APP_DR="$(codesign -d -r- "$CLIPMINI_APP" 2>&1)"; then
        printf 'install: cannot read the designated requirement of %s\n' "$CLIPMINI_APP" >&2
        return 1
    fi
    if ! grep -q 'anchor apple generic' <<< "$CLIPMINI_APP_DR" \
        || ! grep -q "identifier \"$CLIPMINI_BUNDLE_ID\"" <<< "$CLIPMINI_APP_DR"; then
        printf 'install: %s does not use a standard Apple designated requirement\n' \
            "$CLIPMINI_APP" >&2
        return 1
    fi
}

[ "$#" -eq 0 ] \
    || fail "install-app.sh takes no arguments; it always installs to $CLIPMINI_DESTINATION"
if [ "${CLIPMINI_SIGN_IDENTITY:-}" = "-" ]; then
    fail "ad hoc signing is for isolated tests only; installation requires an Apple certificate"
fi
[ -d /Applications ] || fail "/Applications is missing"
[ -w /Applications ] || fail "cannot write to /Applications without additional privileges"
[ -x "$CLIPMINI_ROOT/packaging/build-app.sh" ] \
    || fail "packaging/build-app.sh is missing or not executable"

CLIPMINI_WORK="$(mktemp -d "${TMPDIR:-/tmp}/clipmini-install.XXXXXX")"
trap cleanup EXIT

"$CLIPMINI_ROOT/packaging/build-app.sh"
if ! validate_bundle "$CLIPMINI_BUILT_APP"; then
    fail "the new build failed validation; the installed app was left unchanged"
fi
if [ -L "$CLIPMINI_DESTINATION" ]; then
    fail "$CLIPMINI_DESTINATION is a symbolic link; refusing to replace it"
fi
if [ -e "$CLIPMINI_DESTINATION" ]; then
    if [ ! -d "$CLIPMINI_DESTINATION" ] \
        || [ ! -f "$CLIPMINI_DESTINATION/Contents/Info.plist" ]; then
        fail "$CLIPMINI_DESTINATION is not a regular application bundle; refusing to replace it"
    fi

    CLIPMINI_EXISTING_ID=""
    if ! CLIPMINI_EXISTING_ID="$(/usr/libexec/PlistBuddy \
        -c 'Print :CFBundleIdentifier' \
        "$CLIPMINI_DESTINATION/Contents/Info.plist" 2>/dev/null)"; then
        fail "cannot read the bundle identifier of the installed app"
    fi
    if [ "$CLIPMINI_EXISTING_ID" != "$CLIPMINI_BUNDLE_ID" ]; then
        fail "refusing to replace $CLIPMINI_DESTINATION: expected bundle identifier $CLIPMINI_BUNDLE_ID, found $CLIPMINI_EXISTING_ID"
    fi

    CLIPMINI_EXISTING_SIGNATURE=""
    if ! CLIPMINI_EXISTING_SIGNATURE="$(
        codesign -dv --verbose=4 "$CLIPMINI_DESTINATION" 2>&1
    )"; then
        fail "cannot read the installed app signature; move it aside manually"
    fi
    case "$CLIPMINI_EXISTING_SIGNATURE" in
        *"Signature=adhoc"*)
            CLIPMINI_HISTORY_DIR="$HOME/Library/Application Support/Clipmini"
            if [ -e "$CLIPMINI_HISTORY_DIR/history.db" ] && [ -e "$CLIPMINI_HISTORY_DIR/.history.key" ]; then
                fail "the ad hoc installation has history.db and .history.key. Certificate-signed builds only use Keychain. Verify and migrate the history key before replacing this app."
            fi
            printf 'install: the installed app is ad hoc signed. This is a one-time transition to a certificate-signed build; macOS may ask once for Accessibility and history-key access, and later updates will reuse the same requirement.\n' >&2
            ;;
        *)
            if ! grep -qE '^Authority=(Apple Development|Developer ID Application): ' \
                <<< "$CLIPMINI_EXISTING_SIGNATURE"; then
                fail "the installed app is not signed by an Apple certificate; move it aside manually"
            fi
            if ! codesign --verify --strict --verbose=2 \
                "$CLIPMINI_DESTINATION" >/dev/null 2>&1; then
                fail "the installed app signature is invalid; move it aside manually"
            fi
            CLIPMINI_EXISTING_DR_OUTPUT=""
            if ! CLIPMINI_EXISTING_DR_OUTPUT="$(
                codesign -d -r- "$CLIPMINI_DESTINATION" 2>&1
            )"; then
                fail "cannot read the installed app designated requirement"
            fi
            CLIPMINI_EXISTING_DR="$(
                printf '%s\n' "$CLIPMINI_EXISTING_DR_OUTPUT" \
                    | sed -n 's/^#* *designated => //p'
            )"
            if [ -z "$CLIPMINI_EXISTING_DR" ]; then
                fail "the installed app has no designated requirement; move it aside manually"
            fi
            CLIPMINI_EXISTING_REQUIREMENT="$CLIPMINI_WORK/existing-requirement.txt"
            printf '%s\n' "$CLIPMINI_EXISTING_DR" \
                > "$CLIPMINI_EXISTING_REQUIREMENT"
            if ! codesign --verify --strict --verbose=2 \
                -R "$CLIPMINI_EXISTING_REQUIREMENT" \
                "$CLIPMINI_BUILT_APP" >/dev/null 2>&1; then
                fail "the new build does not satisfy the installed app's designated requirement; the signing identity changed. Refusing to quit or replace the installed app"
            fi
            ;;
    esac
fi

CLIPMINI_STAGE_ROOT="$(mktemp -d /Applications/.Clipmini-install.XXXXXX)"
CLIPMINI_STAGE_APP="$CLIPMINI_STAGE_ROOT/Clipmini.app"
ditto "$CLIPMINI_BUILT_APP" "$CLIPMINI_STAGE_APP"
CLIPMINI_APP_PATH="$CLIPMINI_DESTINATION" swift - <<'SWIFT'
import AppKit
import Foundation

guard let targetPath = ProcessInfo.processInfo.environment["CLIPMINI_APP_PATH"] else {
    exit(2)
}
let target = URL(fileURLWithPath: targetPath)
    .resolvingSymlinksInPath().standardizedFileURL.path
let apps = NSRunningApplication
    .runningApplications(withBundleIdentifier: "com.clipmini.Clipmini")
    .filter { app in
        guard let bundleURL = app.bundleURL else { return false }
        return bundleURL.resolvingSymlinksInPath().standardizedFileURL.path == target
    }
if apps.isEmpty {
    exit(0)
}

FileHandle.standardError.write(
    Data("install: quitting the installed Clipmini app\n".utf8))
let exited = DispatchGroup()
let watchers = apps.map { app in
    exited.enter()
    let lock = NSLock()
    var left = false
    let finish = {
        lock.lock()
        let shouldLeave = !left
        left = true
        lock.unlock()
        if shouldLeave {
            exited.leave()
        }
    }
    let watcher = DispatchSource.makeProcessSource(
        identifier: app.processIdentifier,
        eventMask: .exit,
        queue: .global()
    )
    watcher.setEventHandler { finish() }
    watcher.activate()
    if app.isTerminated || kill(app.processIdentifier, 0) != 0 {
        finish()
    }
    return watcher
}
for app in apps where !app.isTerminated {
    if !app.terminate() {
        FileHandle.standardError.write(
            Data("install: could not ask Clipmini (pid \(app.processIdentifier)) to quit\n".utf8))
        exit(1)
    }
}
let result = exited.wait(timeout: .now() + 15)
watchers.forEach { $0.cancel() }
if result == .timedOut {
    FileHandle.standardError.write(
        Data("install: Clipmini did not quit within 15 seconds; quit it manually and rerun\n".utf8))
    exit(1)
}
SWIFT

if [ -e "$CLIPMINI_DESTINATION" ]; then
    CLIPMINI_BACKUP_ROOT="$(mktemp -d /Applications/.Clipmini-backup.XXXXXX)"
    CLIPMINI_BACKUP_APP="$CLIPMINI_BACKUP_ROOT/Clipmini.app"
    mv "$CLIPMINI_DESTINATION" "$CLIPMINI_BACKUP_APP"
    CLIPMINI_REPLACING=1
fi
mv "$CLIPMINI_STAGE_APP" "$CLIPMINI_DESTINATION"
if ! validate_bundle "$CLIPMINI_DESTINATION"; then
    fail "the installed bundle failed validation"
fi
CLIPMINI_REPLACING=0
if [ -n "$CLIPMINI_BACKUP_ROOT" ]; then
    rm -rf "$CLIPMINI_BACKUP_ROOT"
    CLIPMINI_BACKUP_ROOT=""
    CLIPMINI_BACKUP_APP=""
fi

/usr/bin/open "$CLIPMINI_DESTINATION" \
    || fail "installed $CLIPMINI_DESTINATION but could not launch it"
printf 'install: installed %s\n' "$CLIPMINI_DESTINATION"
