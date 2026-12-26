# Clipmini for Windows

Native Windows clipboard history built with Rust and WinUI 3 (Windows App SDK)
through `windows-reactor`. Requires Windows 11 22H2 or later on x64. The
[shared Rust core](../src/lib.rs) handles history, encryption, tables and transforms.

## Download 0.5.14

[Per-user installer](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.14/Clipmini-0.5.14-windows-x64-setup.exe) · [Portable ZIP](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.14/Clipmini-0.5.14-windows-x64.zip) · [SHA-256 checksums](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.14/SHA256SUMS.txt) · [Release notes](https://github.com/UnsplashZ/Clipmini/releases/tag/v0.5.14)

Use a dedicated installation folder. For portable use, extract the entire ZIP
into a new folder and run `clipmini.exe`. Windows may show an unknown publisher
for these unsigned files. Recording starts after you enable it on first use.

**Upgrading** Use Settings → About to check for updates, or quit Clipmini and
run the 0.5.14 installer. This version includes the scrolling crash fix from
0.5.9. If the installer cannot verify the old folder, keep it and select an
empty folder. Portable users can extract the new ZIP separately. Both editions reuse `%LOCALAPPDATA%\Clipmini`.

## Build

```powershell
cd windows
cargo build --release --locked
```

`windows-reactor-setup` stages the Windows App Runtime next to
`target\release\clipmini.exe`. Run the executable directly or use this
command for a per-user installation.

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

`install.ps1` copies the runtime to `%LOCALAPPDATA%\Programs\Clipmini`, creates
a Start Menu shortcut, registers an uninstall entry and launches the app.
It records installed paths and SHA-256 hashes in `.clipmini-install-v2`.
Move an older unmarked installation aside before reinstalling. Extra or
modified files block replacement. Executables run directly from the Cargo
build directory require manual updates.
`uninstall.ps1` removes the app and its data. Use `-KeepData` to preserve
`%LOCALAPPDATA%\Clipmini`.

### Installer

The packaging script uses [Inno Setup 6](https://jrsoftware.org/isinfo.php)
to build `Clipmini-<version>-windows-x64-setup.exe` alongside the portable ZIP.

```powershell
powershell -ExecutionPolicy Bypass -File .\build-installer.ps1
```

The installer defaults to `%LOCALAPPDATA%\Programs\Clipmini` without administrator privileges, supports Simplified Chinese and English, offers optional desktop and sign-in tasks, and registers a native uninstaller. Its `.clipmini-install-v2` inventory covers the staged files and the generated uninstaller. In-place migration from `.clipmini-install-v1` requires matching hashes and known package or installer paths. If verification fails, keep the old folder and choose an empty dedicated directory.

The script writes the unsigned installer, portable ZIP and `windows.json` under `windows/dist` by default. For [combined release packaging](../packaging/README.md#双端发行打包), run `.\build-installer.ps1 -Release` on a clean checkout. This rebuilds the application once and packages the same files into both formats. Local builds including `-SkipBuild` use an unverified revision and cannot be combined for release.

## Use

- Choose **Enable recording** to start with the next copy. **Not now** or
  closing onboarding leaves recording off. Enable it later in Settings → Privacy.
  Existing users keep their recording and pause settings.
- `Win+Alt+V` opens history. `Win+Alt+Shift+V` pauses or resumes recording.
  Actions → Keyboard shortcuts shows active bindings and unassigned actions.
- Settings → General offers an optional global **Paste plain text** shortcut.
  It reads the current clipboard, leaves it alone when no eligible text is
  available and replaces its contents with plain text on success.
- Hover over an image to see a larger preview beside the panel. After scrolling,
  move the pointer within the row to show its preview again.
- With the search box empty, press `Space` to open Quick Look. Images fit a
  centered window covering about 88% of the work area's width and height.
  Use `Ctrl++` and `Ctrl+-` to zoom or `Ctrl+0` to return to 100% in Quick Look.
- Type to search. `#今天`/`#today`, `#昨天`/`#yesterday`, `#文本`/`#text`,
  `#富文本`/`#rich`, `#图片`/`#image`, `#表格`/`#table`, and `@app` filter
  history.
- `Enter` pastes the selected entry, `Shift+Enter` or `Ctrl+Shift+Enter` pastes
  plain text, `Ctrl+1…0` picks an entry directly, `Ctrl+Space` or `Ctrl+Y`
  opens Quick Look, `Ctrl+F` toggles filters, `Ctrl+,` opens Settings,
  and `Ctrl+K` opens Actions or merges multiple selected entries. Numbered
  shortcuts are disabled while a search is pending.
- `Shift+Delete` cuts text in the search box and deletes one entry in the list.
  Use **Undo delete** beside Filters or in the tray within five seconds of the
  last single deletion. `Ctrl+Z` stays with the search box. Undo data lives in
  memory and expires on clearing history, time-range cleanup, adding an app
  exclusion, locking the session or quitting. Restoration must fit retention limits.
- Select entries with checkboxes or `Ctrl+M`. Press `Enter` with multiple
  selections to merge. The preview reports skipped images and requires two
  text entries. Output is limited to 64 MiB including separators and transforms.
  `Ctrl+Enter` starts sequential paste. Clipmini pastes the first entry, then
  each press of the history hotkey opens a native menu to paste/copy the
  current entry, copy the next, go back, skip or stop.
- Choose **Hide previews** in Actions or the tray to mask summaries, search
  snippets and thumbnails and suppress hover previews. Open Quick Look to
  reveal an entry. With previews enabled and the search field empty, press
  Space for the hovered row. In Quick Look, use arrows to navigate and
  `Ctrl+F`, `F3` or `Ctrl+G` to search. Quick Look supports
  text selection copy/paste, table cell/column selection, transpose, find and
  image rectangle copy/OCR.
- If pasting edited OCR text fails, retry or copy it from the result window.
  Removing the original image or clearing history closes that window.
- The panel fits the monitor work area by reducing visible rows and scaling
  when needed. Escape or clicking outside dismisses the panel.
- Choose an installed font in Settings → General. The system font is the default.
- Use the tray to pause, set a timed pause, skip the next external copy or
  cancel a pending skip. Copying inside Clipmini leaves the skip armed.
  Resuming recording cancels it.

## Data and privacy

In Settings → Privacy, choose an executable or type its name or path. You
can also exclude a source from a history entry's Actions menu. Removing
matching old entries requires a separate confirmation. Format exclusions
accept full names such as `HTML Format`, `Rich Text Format`, `CF_UNICODETEXT`
and `public.png` as well as short names.

Settings → History offers an optional total limit of 256 MiB, 512 MiB or
1 GiB. The default is unlimited. Content and summaries count toward the limit.
Database file size is shown separately. If lowering the limit would remove
entries, review the estimated count before confirming. An entry that exceeds
the limit on its own is skipped. Settings and the tray offer retries for
failed saves and retention cleanup.

Both portable and installed builds store data under `%LOCALAPPDATA%\Clipmini`.
Bodies and summaries in `history.db` use AES-256-GCM. Current-user DPAPI
protects `history.key`. Source, time, type and size remain readable.
Clipmini publishes Windows history and cloud-sync opt-out formats before
writing content. A marker failure stops the content write. Actual `Win+V`
and cross-device behavior require separate desktop checks.
See [privacy details](../docs/PRIVACY.md).

## Verification

Run these commands from `windows`. The second command tests the shared library
through the root manifest with the same SQLite feature as the Windows client.

```powershell
cargo test --locked --bin clipmini
cargo test --locked --manifest-path ..\Cargo.toml --lib --features bundled-sqlite
```

Run `powershell -NoProfile -ExecutionPolicy Bypass -File .\installer\test-inventory.ps1` to exercise the PowerShell installer inventory checks in a temporary directory.

To check the actual ZIP in a temporary directory, set `CLIPMINI_TEST_ZIP` to its full path and run `cargo test --locked --bin clipmini packaged_windows_zip_matches_the_application_inventory -- --ignored` on both Chinese and English Windows with the same file. This checks extraction and the packaged inventory without launching Clipmini.

The Windows tests cover clipboard formats, preview selection, sequential paste
and update metadata. See the [acceptance matrix](../docs/WINDOWS.md) and
[recorded results](../docs/DELIVERY.md) for desktop and installation checks.

Desktop interactions, IME input, high DPI, cross-device sync, installer
migration and startup rollback still require hands-on checks. Match recorded
results to the tested revision and environment.

## Updates

Automatic checks run when enabled and due, including during long sessions.
Clipmini checks GitHub Releases if the last check is missing or 24 hours have
elapsed. The request includes the app version. Use Settings → About to check
manually and start a download.

- In-app update downloads the Windows ZIP from the trusted release asset,
  verifies `SHA256SUMS.txt`, stages it, and swaps the install directory through
  a copied `clipmini.exe --apply-update` helper. The helper verifies the install
  inventory and attempts rollback on startup failure. It checks the backup
  inventory before cleanup after the new process survives three seconds.
  Each download requires one matching SHA-256 entry for the exact ZIP name.
  The updater checks ZIP metadata directly, including paths, file types and sizes,
  then verifies the staged version and files against `Clipmini-build.json`.
  Authenticode signatures are not enforced.
- In-app replacement requires the default installation directory and a verified
  v2 inventory. For older installers, exit the app, verify the folder contains
  only Clipmini files, and run the new installer manually when available.
  For portable builds, extract the complete ZIP to a fresh directory.
  Preserve `%LOCALAPPDATA%\Clipmini`.
