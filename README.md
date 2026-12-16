<div align="center">
  <img src="packaging/Clipmini.png" alt="Clipmini" width="112" height="112">
  <h1>Clipmini</h1>
  <p>macOS 和 Windows 的本地剪贴板历史工具</p>
</div>

复制文字、图片或表格后，按快捷键打开历史，输入关键词，再按回车粘贴到原来的窗口。也可以预览选区、提取图片文字，或把多条文本合并后粘贴。

## 下载 0.5.7

| 系统 | 下载 | 打开历史 | 暂停或继续记录 |
| --- | --- | --- | --- |
| macOS 27+ · Apple 芯片 | [应用 ZIP](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.7/Clipmini-0.5.7-arm64.zip) | `⌘⇧V` | `⌃⌥⌘V` |
| Windows 11 22H2+ · x64 | [安装程序](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.7/Clipmini-0.5.7-windows-x64-setup.exe) · [便携 ZIP](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.7/Clipmini-0.5.7-windows-x64.zip) | `Win+Alt+V` | `Win+Alt+Shift+V` |

[发行说明](https://github.com/UnsplashZ/Clipmini/releases/tag/v0.5.7) · [SHA-256 校验文件](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.7/SHA256SUMS.txt) · [更新日志](CHANGELOG.md)

### macOS

**从 0.1.x 升级前**，请先退出 Clipmini，备份 `~/Library/Application Support/Clipmini/` 整个目录并保留原钥匙串条目。首次启动 0.5.x 会升级历史库，旧版无法直接打开升级后的数据库。

下载包使用 ad hoc 签名，**未经 Apple 公证**。解压后将 `Clipmini.app` 放入“应用程序”，更新时完整替换旧应用。macOS 可能阻止首次打开，确认下载来源和校验值后可在“系统设置 → 隐私与安全性”中选择“仍要打开”。更新后可能需要重新授权。使用本机开发证书安装的用户请沿用[源码安装方式](packaging/README.md#本机安装与更新)。

按引导允许持续读取剪贴板。如需自动粘贴，再授予辅助功能权限。也可以只复制后手动按 `⌘V` 粘贴。

### Windows

安装程序默认安装到当前用户的 `%LOCALAPPDATA%\Programs\Clipmini`，无需管理员权限。便携版请完整解压后运行 `clipmini.exe`。两种方式都把历史保存在当前用户的本机数据目录。安装程序和 ZIP 中的应用均未签名，SmartScreen 可能显示未知发布者。受管理设备可能限制运行。

首次使用需主动启用记录。可以选择“暂不开启”，稍后再到“设置 → 隐私”开启。中文 Windows 上遇到 0.5.6 自动更新失败时，可退出应用后运行新版本安装程序。便携版请解压到新目录。[Windows 安装与迁移](docs/WINDOWS.md)

## 0.5.7 新功能

- 两端都可设置历史总容量，调低前会提示预计清理的条数。主动删除的最近一条记录可在 5 秒内撤销。
- 从菜单栏或托盘隐藏预览，主动打开快速查看时再显示内容。在面板操作菜单中可查看当前快捷键。
- 可自行绑定全局纯文本粘贴快捷键。写回成功后，当前系统剪贴板只保留纯文本。

## 常用操作

| 操作 | macOS | Windows |
| --- | --- | --- |
| 选择并粘贴 | `↑ ↓` 后按 `Return` | `↑ ↓` 后按 `Enter` |
| 粘贴第 1 至 10 条 | `⌘1` 至 `⌘9`、`⌘0` | `Ctrl+1` 至 `Ctrl+9`、`Ctrl+0` |
| 仅粘贴文字 | `⌘⇧Return` | `Ctrl+Shift+Enter` |
| 快速查看 | `⌘Y` | `Ctrl+Y` |
| 筛选来源、类型或日期 | `⌘F` | `Ctrl+F` |
| 打开操作菜单 | `⌘K` | `Ctrl+K` |

## 历史和隐私

默认保留最近 7 天内的最新 500 条，单条上限 64 MiB。正文和摘要在本机加密，来源、时间和类型等信息以明文保存。图片文字识别在本机完成。应用默认向 GitHub 检查正式版，可在“设置 → 关于”关闭。下载和安装由你发起。

Windows 版写回前会声明排除系统剪贴板历史和跨设备同步。清空 Clipmini 历史只处理应用自己的记录。详见[隐私与权限](docs/PRIVACY.md)。

## 更多资料

- [操作指南](DESIGN.md) · [产品范围](PRODUCT.md) · [问题与建议](https://github.com/UnsplashZ/Clipmini/issues)
- [macOS 构建与签名](packaging/README.md) · [Windows 构建与安装](windows/README.md) · [架构](docs/ARCHITECTURE.md)
- [验收记录](docs/DELIVERY.md) · [迭代与验收](docs/ITERATION.md) · [MIT 许可](LICENSE)
