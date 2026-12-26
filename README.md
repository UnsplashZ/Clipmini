<div align="center">
  <img src="packaging/Clipmini.png" alt="Clipmini" width="112" height="112">
  <h1>Clipmini</h1>
  <p>macOS 和 Windows 的本地剪贴板历史工具</p>
  <p>
    <a href="#安装"><img src="https://img.shields.io/badge/macOS-27%2B-30363D?style=flat-square&amp;logo=apple&amp;logoColor=white" alt="macOS 27+ · Apple Silicon"></a>
    <a href="#安装"><img src="https://img.shields.io/badge/Windows-11%2022H2%2B-0078D4?style=flat-square" alt="Windows 11 22H2+ · x64"></a>
    <a href="docs/ARCHITECTURE.md"><img src="https://img.shields.io/badge/Core-Rust-B45332?style=flat-square&amp;logo=rust&amp;logoColor=white" alt="Rust 核心"></a>
    <a href="docs/ARCHITECTURE.md"><img src="https://img.shields.io/badge/UI-AppKit%20%2F%20WinUI-5865AE?style=flat-square" alt="AppKit / WinUI"></a>
    <a href="docs/ARCHITECTURE.md"><img src="https://img.shields.io/badge/Storage-SQLite-167785?style=flat-square&amp;logo=sqlite&amp;logoColor=white" alt="SQLite 本地存储"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-278652?style=flat-square" alt="MIT 许可"></a>
    <a href="https://linux.do/"><img src="https://img.shields.io/badge/Community-LinuxDO-F6BD4B?style=flat-square" alt="LinuxDO 社区"></a>
  </p>
</div>

<p align="center">简体中文 · <a href="README.en.md">English</a></p>

## 特性

- **搜索历史**：输入关键词查找记录，按来源应用、内容类型或日期筛选。
- **选取部分内容**：在快速查看中选取一段文字、框选表格单元格或截取图片局部。
- **提取图片文字**：在本机识别整张图片或选区中的文字，编辑后再复制或粘贴。
- **批量粘贴**：按指定顺序和分隔符合并多条文本，或在多个输入框中逐项粘贴。

## 安装

| 系统要求 | 下载 |
| --- | --- |
| macOS 27+ · Apple 芯片 | [0.5.13 应用 ZIP](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.13/Clipmini-0.5.13-arm64.zip) |
| Windows 11 22H2+ · x64 | [0.5.14 安装程序](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.14/Clipmini-0.5.14-windows-x64-setup.exe) · [便携 ZIP](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.14/Clipmini-0.5.14-windows-x64.zip) |

[Windows 0.5.14 发行说明](https://github.com/UnsplashZ/Clipmini/releases/tag/v0.5.14) · [SHA-256 校验文件](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.14/SHA256SUMS.txt) · [macOS 0.5.13 发行说明](https://github.com/UnsplashZ/Clipmini/releases/tag/v0.5.13) · [更新日志](CHANGELOG.md)

## 预览

<table>
  <tr>
    <td align="center" width="50%"><img src="docs/images/preview-macos.png" alt="macOS 预览" width="380"></td>
    <td align="center" width="50%"><img src="docs/images/preview-windows.png" alt="Windows 预览" width="380"></td>
  </tr>
  <tr>
    <td align="center">macOS</td>
    <td align="center">Windows</td>
  </tr>
</table>

## 说明

### 常用快捷键

| 操作 | macOS | Windows |
| --- | --- | --- |
| 打开或关闭历史 | `⌘⇧V` | `Win+Alt+V` |
| 暂停或继续记录 | `⌃⌥⌘V` | `Win+Alt+Shift+V` |
| 选择并粘贴 | `↑` / `↓` 后按 `Return` | `↑` / `↓` 后按 `Enter` |
| 粘贴第 1 至 10 条 | `⌘1` 至 `⌘9`、`⌘0` | `Ctrl+1` 至 `Ctrl+9`、`Ctrl+0` |
| 按编号粘贴纯文本 | `⌘⌥1` 至 `⌘⌥9`、`⌘⌥0` | `Ctrl+Shift+1` 至 `Ctrl+Shift+9`、`Ctrl+Shift+0` |
| 仅粘贴所选记录的文字 | `⌘⇧Return` | `Ctrl+Shift+Enter` |
| 快速查看 | `⌘Y` | `Ctrl+Y`，搜索框为空时也可按空格 |
| 筛选记录 | `⌘F` | `Ctrl+F` |
| 打开操作菜单 | `⌘K` | `Ctrl+K` |
| 打开设置 | `⌘,` | `Ctrl+,` |

### 功能设置

- **通用**：设置开机启动、字体、面板缩放、显示行数和全局快捷键。可单独绑定“粘贴纯文本”，直接粘贴当前剪贴板的文字。成功写回后，系统剪贴板只保留纯文本。
- **历史**：调整保留天数、条数、单条大小和总容量，选择表格记录方式或清空历史。
- **隐私**：排除指定应用或内容格式，查看本机数据位置。
- **关于**：查看版本、管理自动检查或手动安装更新。Clipmini 默认向 GitHub 检查正式版，由你决定何时下载和安装。

## 历史与隐私

- **保留与清理**：默认保留最近 7 天内的最新 500 条，每条最多 64 MiB，总容量默认不限。调低容量上限时，应用会提示预计清理条数。手动删除单条记录后，5 秒内可撤销最近一次删除。
- **本机存储**：正文、摘要和图片在本机加密保存。来源、时间、类型和大小等信息以明文保存。
- **临时控制**：从菜单栏或系统托盘暂停记录、跳过下一次复制或隐藏预览。隐藏预览后仍可搜索，也可主动打开快速查看。
- **系统剪贴板**：清空历史只删除 Clipmini 的记录。Windows 版写回时会请求系统将内容排除在剪贴板历史和跨设备同步之外。详见[隐私与权限](docs/PRIVACY.md)。

## 更多

- [操作指南](DESIGN.md) · [产品范围](PRODUCT.md) · [问题与建议](https://github.com/UnsplashZ/Clipmini/issues)
- [macOS 构建与签名](packaging/README.md) · [Windows 构建与安装](windows/README.md) · [架构](docs/ARCHITECTURE.md)
- [验收记录](docs/DELIVERY.md) · [迭代与验收](docs/ITERATION.md) · [MIT 许可](LICENSE)
- 友情链接 · [linux.do](https://linux.do/)
