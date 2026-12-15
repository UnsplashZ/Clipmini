<div align="center">
  <img src="packaging/Clipmini.png" alt="Clipmini" width="112" height="112">
  <h1>Clipmini</h1>
  <p><strong>轻量级本地加密剪贴板工具（macOS &amp; Windows 11）</strong></p>
  <p>
    <img alt="macOS 27+" src="https://img.shields.io/badge/macOS-27%2B-24292f?style=flat-square&amp;logo=apple&amp;logoColor=white">
    <img alt="Windows 11" src="https://img.shields.io/badge/Windows-11-0078d4?style=flat-square&amp;logo=windows11&amp;logoColor=white">
    <img alt="Rust" src="https://img.shields.io/badge/Rust-b7410e?style=flat-square&amp;logo=rust&amp;logoColor=white">
    <img alt="AppKit" src="https://img.shields.io/badge/AppKit-007aff?style=flat-square">
    <img alt="SQLite" src="https://img.shields.io/badge/SQLite-044a64?style=flat-square&amp;logo=sqlite&amp;logoColor=white">
    <img alt="Vision" src="https://img.shields.io/badge/Vision-5856d6?style=flat-square">
  </p>
</div>

## 关于

Clipmini 常驻系统菜单栏 / 托盘，在本地加密保存你复制过的文字、图片和表格。macOS 默认按 `⌘⇧V`、Windows 默认按 `Win+Alt+V` 打开历史，搜索后即可粘贴到当前应用。

## 0.5.6 更新内容

- **Windows 官方安装包**：新增单文件用户级 Inno Setup 安装程序（`Clipmini-0.5.6-windows-x64-setup.exe`），默认安装到 `%LOCALAPPDATA%\Programs\Clipmini`（无需管理员权限），按系统语言自动切换中/英文界面，支持开始菜单、可选桌面快捷方式与开机自启、系统「安装的应用」卸载，并内置 `.clipmini-install-v1` 清单兼容应用内自动更新；同时继续提供便携版 ZIP。
- **排除应用改为列表**：macOS「设置 → 隐私」将排除应用下拉框重构为带应用图标的原生可滚动列表，支持空列表提示、点击选中或按 `Delete`/`Backspace` 移除；Windows 端同步补齐空列表提示。

## 0.5.5 更新内容

- **更轻量的静默反馈**：双端移除独立悬浮 Toast 弹窗，面板打开时在底栏短时提示，面板关闭时保持完全静默（仅通过菜单栏图标微反馈与托盘 Tooltip 提示），不再干扰视觉焦点。
- **macOS OCR 与交互优化**：修复 OCR 窗口多余直角边框；Quick Look 支持默认整图识别与框选区域识别无缝切换，并优化 Vision 识别性能、内存释放、取消竞态与粘贴失败恢复；同步修复应用内复制误消耗“跳过一次”及搜索加载中快捷键误贴问题。
- **Windows 稳定性与安全加固**：修复失焦隐藏偶发失效及窗口白屏闪现；更新器引入专属目录清单校验与失败自动回滚；加固剪贴板写入锁、多阶段粘贴校验、配置损坏保护及后台按期清理。

## 0.5.4 更新内容

- **新增 Windows 11 原生版**：基于 Rust 与 WinUI 3（自包含 Windows App Runtime）构建，与 macOS 版功能对齐，支持托盘常驻、Acrylic 历史面板、AES-256-GCM + DPAPI 本地加密、搜索与 `@来源/#日期/#类型` 筛选、悬停预览、Quick Look（文本/表格/图片框选与查找）、Windows.Media.Ocr、多选合并/转换、逐项粘贴及应用内校验更新。
- **双端对齐与稳定性修复**：修复 Windows 锁屏监听、隐私标记过滤、UTF-16 NUL 截断、逐项粘贴菜单、搜索筛选下推、启动/改配置自动按保留规则清理，以及更新器分页、ZIP 路径校验与自删清理；同步修复 macOS 切换自定义字体时节标题粗体丢失、面板按钮字体未跟随设置及 OCR 窗口未刷新字体的问题。

## 0.5.3 更新内容

- “设置 → 通用”新增界面字体选择，默认跟随系统，也可从已安装字体家族中选取；代码与需要对齐的表格文本仍保持等宽。
- 移除 256 MiB 历史总容量上限，保留规则仅按条数与天数清理；“设置 → 历史”新增可自定义的单条大小上限（1–256 MiB，默认 64 MiB）并改为静默保存。
- “设置 → 隐私”新增文件类型黑名单，支持逗号分隔录入扩展名或 UTI，在读取剪贴板正文前排除指定格式。
- “设置 → 通用”支持通过清除按钮或录制时按 `⌫` 清除全局快捷键。
- ad hoc 签名版本改用应用数据目录下 `0600` 权限本地密钥文件（老版本首次升级自动从钥匙串平滑迁移），避免后续更新反复触发钥匙串授权弹窗。

## 0.5.2 更新内容

- 检查更新改为仅关注正式版；移除独立的“关于”窗口和菜单栏冗余的“检查更新…”“关于 Clipmini”入口，将版本信息与更新功能完整融合进“设置 → 关于”标签页。
- 菜单栏在发现新正式版时自动提示“设置…（新版本 vX.Y.Z）”，点击直达更新页。
- 全面精简并统一了中英文界面文案、提示标点与设置页排版。

## 0.5.1 更新内容

- 新增自动检查更新与应用内下载安装：默认每 24 小时静默检查新正式版并在菜单栏提示；关于页支持直接下载、SHA-256 与签名校验及重启替换，本机开发签名版本可自动重签以保留原有权限与钥匙串授权。
- 补齐标准 Edit 菜单（`⌘A/C/V/X/Z`）、修复浏览器右键“复制图片”保留原图、Retina 悬停预览 2× 放大、点击列表行搜索框失焦、OCR 浮窗复制及多项键盘与多选交互细节。
- 设置历史页移除“保存设置”按钮，改为失焦/回车/切换选项自动保存；菜单栏下拉菜单按语义重排；优化搜索预过滤、大表格流式渲染、后台休眠与主线程空闲唤醒。

## 0.5.0 功能亮点

- 通栏搜索会高亮命中片段。用筛选按钮或 `⌘F` 按来源、类型和日期缩小范围。输入 `@wps 订单` 或 `#昨天 合同` 后按 `Tab` 应用筛选，保留关键词。
- 悬停查看摘要，按空格放大，搜索时用 `⌘Y`。预览中 `⌘F` 查找，`⌘G` 和 `⌘⇧G` 前后定位。可复制或粘贴选区，也能框选图片局部复制或在本机识别文字。
- Excel、Numbers 和可识别的 WPS 单元格默认保存表格文本。快速查看中可切换到表格视图，选行列区域、预览转置结果，再决定是否使用。
- `⌘1`–`⌘9`、`⌘0` 按编号粘贴。`⌘K` 打开操作菜单，可转换文本、查看详情或排除来源。`⌘` 单击多选，按选择顺序或复制时间合并，再预览输出。
- 逐项粘贴每次只处理一条。移动到同一窗口的下一个输入框后，再按历史快捷键选择粘贴、返回、跳过或退出。没有辅助功能权限时只复制，需手动前进。
- 历史在本机加密保存。支持限时暂停、跳过下一次复制和按时间清理。仅在关于页主动确认检查版本后请求 GitHub 的公开发行信息。

## 安装

支持 **Apple 芯片 · macOS 27+**。[下载 Clipmini 0.5.6 (macOS)](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.6/Clipmini-0.5.6-arm64.zip) · [发行说明和 SHA-256 校验文件](https://github.com/UnsplashZ/Clipmini/releases/tag/v0.5.6)

**从 0.1.x 升级前**，请先退出 Clipmini，备份 `~/Library/Application Support/Clipmini/` 整个目录并保留原钥匙串条目。首次启动 0.5.x 会升级历史库，旧版无法直接打开升级后的数据库。

下载包使用 ad hoc 签名，**未经 Apple 公证**。解压后将 `Clipmini.app` 放入“应用程序”，更新时完整替换旧应用。macOS 可能阻止首次打开，确认下载来源和校验值后可在“系统设置 → 隐私与安全性”中选择“仍要打开”。更新后可能需要重新授权。使用本机开发证书安装的用户请沿用[源码安装方式](packaging/README.md#本机安装与更新)。

首次启动时启用剪贴板记录；如需自动粘贴，再按提示授予辅助功能权限。

### Windows 11 原生版

支持 **Windows 11 22H2+（x64）**，基于 Rust 与 WinUI 3 原生构建，功能与 macOS 版对齐。[下载安装程序 (Windows x64)](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.6/Clipmini-0.5.6-windows-x64-setup.exe) · [便携版 ZIP](https://github.com/UnsplashZ/Clipmini/releases/download/v0.5.6/Clipmini-0.5.6-windows-x64.zip) · 构建、安装与使用说明见 [`windows/README.md`](windows/README.md) 与 [Windows 实现方案](docs/WINDOWS.md)。

## 帮助与反馈

[问题与建议](https://github.com/UnsplashZ/Clipmini/issues) · [安装与更新](packaging/README.md) · [隐私说明](docs/PRIVACY.md)

## 开源协议

[MIT](LICENSE)
