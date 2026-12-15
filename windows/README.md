# Clipmini for Windows

Native Windows clipboard history built with Rust and WinUI 3 (Windows App SDK)
through `windows-reactor`. The macOS target at the repository root is unchanged.

## Build

```powershell
cd windows
cargo build --release
```

The build is self-contained: `windows-reactor-setup` stages the Windows App
Runtime next to `target\release\clipmini.exe`. Run that executable, or install
per-user:

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

`install.ps1` copies the runtime to `%LOCALAPPDATA%\Programs\Clipmini`, creates
a Start Menu shortcut, registers an uninstall entry and launches the app.
It records installed paths and SHA-256 hashes in `.clipmini-install-v1`.
Move an older unmarked installation aside before reinstalling. Extra or
modified files block replacement. Cargo builds require manual updates.
`uninstall.ps1` removes the app and its data; `-KeepData` keeps
`%LOCALAPPDATA%\Clipmini`.

### Installer

To package a single-file per-user Windows installer (`Clipmini-<version>-windows-x64-setup.exe`) with [Inno Setup 6](https://jrsoftware.org/isinfo.php):

```powershell
powershell -ExecutionPolicy Bypass -File .\build-installer.ps1
```

The installer installs to `%LOCALAPPDATA%\Programs\Clipmini` without administrator privileges, supports Simplified Chinese and English automatically, offers optional desktop shortcut and sign-in launch tasks, registers a native Windows uninstaller, and writes `.clipmini-install-v1` so in-app updates work immediately after installation.

## Use

- `Win+Alt+V` opens history; `Win+Alt+Shift+V` pauses/resumes recording.
- Type to search. `#今天`/`#today`, `#昨天`/`#yesterday`, `#文本`/`#text`,
  `#富文本`/`#rich`, `#图片`/`#image`, `#表格`/`#table`, and `@app` filter
  history.
- `Enter` pastes the selected entry, `Shift+Enter` or `Ctrl+Shift+Enter` pastes
  plain text, `Ctrl+1…0` picks an entry directly, `Ctrl+Space` or `Ctrl+Y`
  opens Quick Look, `Ctrl+F` toggles filters, `Ctrl+,` opens Settings,
  `Shift+Delete` deletes.
- Checkboxes select several entries. “逐项粘贴” pastes the first entry, then
  each press of the history hotkey opens a native menu to paste/copy the
  current entry, copy the next, go back, skip or stop; “合并…” opens the
  merge/transform window.
- Hover a row for a passive preview. Space opens Quick Look for the hovered
  row; arrow keys navigate, Ctrl+F/F3/Ctrl+G search, and Quick Look supports
  text selection copy/paste, table cell/column selection, transpose, find and
  image rectangle copy/OCR.
- The panel has no title bar and no taskbar button. Escape or clicking outside
  closes it; focus returns to the window that was active before the hotkey.
- Settings → General selects any installed font family for the interface; the
  default is the system font.
- Tray menu: pause, timed pause, skip next copy, clear ranges, settings, quit.
  The executable and tray icon use the macOS Clipmini artwork.

## Data and privacy

History lives in `%LOCALAPPDATA%\Clipmini\history.db`. Clipboard bodies are
encrypted with AES-256-GCM; the 32-byte key is wrapped with Windows DPAPI
(current user). At startup, automatic checks contact GitHub Releases when enabled
and the last check is more than 24 hours old or missing. Settings also offers
a manual check. Installing an update downloads the checksum manifest and
Windows ZIP from GitHub release hosts. The project link opens in your browser.
Password-manager and
`CanIncludeInClipboardHistory=0` opt-out formats are ignored. Excluded
applications and file types are checked before reading the clipboard body.

The Windows history is independent from the macOS Application Support history.
The icon is generated from `packaging/Clipmini.png` by `make-icon.ps1`, cropped
to the artwork so it fills the Windows icon grid, and copied beside the
installed executable for the notification area.

## Requirements and verification

- Windows 11 22H2 or later, x64.
- Installed and smoke-tested locally: hotkey activation, search highlight,
  hover preview and Space-on-hover, text/image capture, Quick Look (find bar,
  navigation, zoom), replayed paste into an active application, image OCR
  (`Windows.Media.Ocr`), merge window, settings, single-instance
  handoff, and WinUI Runtime self-contained deployment.
- Unit tests: `cargo test` covers the shared core plus Quick Look grid/text/image
  mapping, clipboard UTF-16/HTML parsing, updater release selection, checksum
  and ZIP validation, and sequential paste state.

## Known limits

- In-app update downloads the Windows ZIP from the trusted release asset,
  verifies `SHA256SUMS.txt`, stages it, and swaps the install directory through
  a copied `clipmini.exe --apply-update` helper. The helper verifies the install
  inventory and retains the backup until the new process survives three seconds.
  Releases without a checksum
  manifest or trusted download are rejected; Authenticode signing is not yet
  enforced.
- Quick Look covers text/image/table previews, find, selection, zoom, transpose
  and image rectangle copy/OCR; there is no separate full-screen spreadsheet
  view.
- The clipboard monitor polls the sequence number every 250 ms instead of
  registering a clipboard-format listener.
- The foreground panel hook handles Ctrl+1…0, Ctrl+K, Ctrl+F, Ctrl+, and
  Ctrl+Y. XAML handles Ctrl+Space and defers to active IME composition.
- Search, capture and OCR run on workers. The UI thread reads history
  summaries and usage, loads entries for merge and transform, and performs
  retention cleanup and deletion.
- `windows-reactor` only exposes a font family on text controls, so native
  `TextBox`/`ComboBox`/`InfoBar` content keeps the system family; text labels,
  buttons, search results, previews, and the Settings font picker follow the
  selected family.
- `vendor/windows-reactor` pins 0.101.0 and adds `TextBox.FontSize` through
  `IControl.SetFontSize` so the search input scales with the panel size.
