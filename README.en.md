<div align="center">
  <img src="packaging/Clipmini.png" alt="Clipmini" width="112" height="112">
  <h1>Clipmini</h1>
  <p>Local clipboard history for macOS and Windows</p>
  <p>
    <a href="#installation"><img src="https://img.shields.io/badge/macOS-27%2B-30363D?style=flat-square&amp;logo=apple&amp;logoColor=white" alt="macOS 27+ · Apple Silicon"></a>
    <a href="#installation"><img src="https://img.shields.io/badge/Windows-11%2022H2%2B-0078D4?style=flat-square" alt="Windows 11 22H2+ · x64"></a>
    <a href="docs/ARCHITECTURE.md"><img src="https://img.shields.io/badge/Core-Rust-B45332?style=flat-square&amp;logo=rust&amp;logoColor=white" alt="Rust core"></a>
    <a href="docs/ARCHITECTURE.md"><img src="https://img.shields.io/badge/UI-AppKit%20%2F%20WinUI-5865AE?style=flat-square" alt="AppKit / WinUI"></a>
    <a href="docs/ARCHITECTURE.md"><img src="https://img.shields.io/badge/Storage-SQLite-167785?style=flat-square&amp;logo=sqlite&amp;logoColor=white" alt="Local SQLite storage"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-278652?style=flat-square" alt="MIT license"></a>
    <a href="https://linux.do/"><img src="https://img.shields.io/badge/Community-LinuxDO-F6BD4B?style=flat-square" alt="Community: LinuxDO"></a>
  </p>
</div>

<p align="center"><a href="README.md">简体中文</a> · English</p>

## Features

- **Search your history** by keyword and filter by app, content type, or date.
- **Copy just what you need** from Quick Look. Select a passage, a range of cells, or part of an image.
- **Extract text from images** on your device. Select the whole image or a region, then edit the result before copying or pasting it.
- **Paste multiple items** into separate fields one at a time, or combine text entries in your preferred order with a separator of your choice.

## Installation

| System requirements | Download |
| --- | --- |
| macOS 27+ · Apple silicon | [0.5.13 App ZIP](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.13/Clipmini-0.5.13-arm64.zip) |
| Windows 11 22H2+ · x64 | [0.5.14 Installer](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.14/Clipmini-0.5.14-windows-x64-setup.exe) · [Portable ZIP](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.14/Clipmini-0.5.14-windows-x64.zip) |

[Windows 0.5.14 release notes](https://github.com/UnsplashZ/Clipmini/releases/tag/v0.5.14) · [SHA-256 checksums](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.14/SHA256SUMS.txt) · [macOS 0.5.13 release notes](https://github.com/UnsplashZ/Clipmini/releases/tag/v0.5.13) · [Changelog](CHANGELOG.md)

## Preview

<table>
  <tr>
    <td align="center" width="50%"><img src="docs/images/preview-macos.png" alt="macOS preview" width="380"></td>
    <td align="center" width="50%"><img src="docs/images/preview-windows.png" alt="Windows preview" width="380"></td>
  </tr>
  <tr>
    <td align="center">macOS</td>
    <td align="center">Windows</td>
  </tr>
</table>

## Usage

### Keyboard shortcuts

| Action | macOS | Windows |
| --- | --- | --- |
| Show or hide history | `⌘⇧V` | `Win+Alt+V` |
| Pause or resume recording | `⌃⌥⌘V` | `Win+Alt+Shift+V` |
| Select and paste | `↑` / `↓`, then `Return` | `↑` / `↓`, then `Enter` |
| Paste items 1–10 | `⌘1` through `⌘9`, then `⌘0` for item 10 | `Ctrl+1` through `Ctrl+9`, then `Ctrl+0` for item 10 |
| Paste items 1–10 as plain text | `⌘⌥1` through `⌘⌥9`, then `⌘⌥0` for item 10 | `Ctrl+Shift+1` through `Ctrl+Shift+9`, then `Ctrl+Shift+0` for item 10 |
| Paste the selected item as plain text | `⌘⇧Return` | `Ctrl+Shift+Enter` |
| Quick Look | `⌘Y` | `Ctrl+Y` or `Space` when the search box is empty |
| Filter history | `⌘F` | `Ctrl+F` |
| Open the actions menu | `⌘K` | `Ctrl+K` |
| Open settings | `⌘,` | `Ctrl+,` |

### Settings

- **General** lets you configure launch at login, font, panel scale, visible rows, and global shortcuts. Assign a shortcut to **Paste plain text** to paste directly from the current clipboard. After a successful write, only plain text remains on the system clipboard.
- **History** lets you set retention time, item count, maximum item size, and total storage limits. You can also choose how to record tables or clear your history.
- **Privacy** lets you exclude apps or formats and see where Clipmini stores your data.
- **About** shows your version and update options. Clipmini checks GitHub for stable releases by default. You can turn off automatic checks and choose when to download and install updates.

## History and privacy

- **Retention.** By default, Clipmini keeps the latest 500 items from the past 7 days, with a 64 MiB limit per item and no total size limit. Before you lower the storage limit, Clipmini estimates how many items it will remove. You can undo the most recent single-item deletion within 5 seconds.
- **Local storage.** Clipmini encrypts content, summaries, and images on your device. Metadata such as source, time, type, and size stays in plain text.
- **Privacy controls.** Use the menu bar or system tray to pause recording, skip the next copy, or hide previews. With previews hidden, you can still search and open Quick Look manually.
- **System clipboard.** Clearing history removes only Clipmini’s own records. When writing to the clipboard on Windows, Clipmini asks the system to exclude the content from clipboard history and cross-device sync. See [Privacy and permissions](docs/PRIVACY.md).

## More

- [User guide](DESIGN.md) · [Product scope](PRODUCT.md) · [Issues and feedback](https://github.com/UnsplashZ/Clipmini/issues)
- [macOS builds and signing](packaging/README.md) · [Windows builds and installation](windows/README.md) · [Architecture](docs/ARCHITECTURE.md)
- [Verification records](docs/DELIVERY.md) · [Development and acceptance criteria](docs/ITERATION.md) · [MIT license](LICENSE)
- Friends · [linux.do](https://linux.do/)
