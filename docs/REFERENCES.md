# 调研来源与取舍

阅读日期：2026-12-11。调研是 README、官方文档及源码静态阅读，不是对任意项目的完整安全审计；没有运行这些竞品或测得其资源占用。下列外部链接可能随上游更新，应在实施关键接口前再次核实。

## 1. 开源产品比较

| 项目 | 已确认技术与许可 | 借鉴 | 不继承 |
| --- | --- | --- | --- |
| [Maccy](https://github.com/p0deje/Maccy) | Swift、AppKit NSPanel + SwiftUI NSHostingView、MIT | 菜单栏、changeCount、搜索、快捷键、数字粘贴和应用过滤 | SwiftData/UI 实现、Sparkle 在线更新 |
| [CopyQ](https://github.com/hluk/CopyQ) | C++/Qt、GPL-3.0-or-later | 官方安全边界说明、secret 类型拒绝、对剪贴板阻塞的隔离思路 | 标签、命令、脚本、插件与多平台大体系；不复制 GPL 代码后仅标 MIT |
| [Kopi](https://github.com/sprice/kopi) | Rust 2024、GPUI、SQLite、MIT | Rust/macOS 实践、本地 SQLite、正文/元数据分离 | GPUI 与 arboard 层、先读取正文再过滤的次序、长时间软删除 |
| [ClipboardX](https://github.com/GXSZone/ClipboardX) | Rust、GPUI、三端架构；manifest 标注 MIT OR Apache-2.0 | CoreGraphics、焦点、防回环、平台权限与签名经验 | 14-crate 与同步、更新器、插件 OCR、vault 等功能边界 |

### 为什么仍然新建

Maccy 已经可通过配置把打开快捷键设为 `⌘⇧V`，开启自动粘贴后用 `⌘数字` 直贴，也能保留富文本、过滤应用。若目标只是立即使用上述交互，配置 Maccy 的成本明显低于重写。

本项目仍新建的理由是用户明确要求 Rust、macOS 27 原生界面、完全本地和功能收敛，并将 Excel 几十列 × 几千行／几万行的复制性能列为首要目标。实现采用单 crate、SQLite 和一层 AES-256-GCM 内容加密，只有一把本机钥匙串密钥；Rust 本身不是大表格性能保证，文本优先策略和实际验收见架构与交付文档。

### 具体源码与官方说明

- [Maccy Clipboard.swift](https://github.com/p0deje/Maccy/blob/master/Maccy/Clipboard.swift)：changeCount、敏感类型与 frontmostApplication；来源判定仍是启发式。
- [Maccy HistoryItemAction.swift](https://github.com/p0deje/Maccy/blob/master/Maccy/HistoryItemAction.swift)：Paste automatically 启用时 Command 组合执行粘贴。
- [Maccy 应用目录](https://github.com/p0deje/Maccy/tree/master/Maccy)：FloatingPanel.swift、Storage.swift、Accessibility.swift、SoftwareUpdater.swift，以及 IgnoreApplicationsSettingsView.swift 等；支持允许/排除模式，但本项目按用户选择只设计排除模式。
- [CopyQ 官方安全说明](https://copyq.readthedocs.io/en/latest/security.html)：未加密历史、敏感内容、无网络发送的项目说明；这是项目声明和实现边界，不是本次验证结论。
- [CopyQ security.rst](https://github.com/hluk/CopyQ/blob/master/docs/security.rst)：macOS concealed 类型与 secret 默认处理。
- [Kopi README](https://github.com/sprice/kopi)：本地明文、API key/token 等无标记秘密风险、软删除与公证状态。
- [Kopi src](https://github.com/sprice/kopi/tree/main/src)：clipboard.rs、sensitive.rs、storage/db.rs；可对照哪些高频工作应该放在 changeCount 之后。

MIT 项目若直接复制或翻译实现，须保留原版权和许可；不因改成 Rust 而免除义务。ClipboardX 具体文件和资源复用前仍需核对其实际许可，不只看根 manifest。当前仓库没有直接复制任何参考项目的实现代码或图标资源。

## 2. ClipboardX 本地证据

调查时本地 HEAD：`b3fb6b29586030789ce7f13969e29440b446d20a`。行号为本次工作树静态阅读位置；未验证这个提交在远端可访问，也未审计该工作树与 HEAD 是否逐字一致。

| 路径与位置 | 事实与对新方案的影响 |
| --- | --- |
| `crates/platform/cbx-platform-macos/src/clipboard.rs:43,337` | 180 ms 轮询、50 ms 合并、启动建立基线；新方案保留增量触发，披露轮询丢中间状态的边界 |
| `crates/platform/cbx-platform-macos/src/clipboard.rs:92,101` | 原始载荷先读、敏感类型后判断；新方案必须反过来 |
| `crates/platform/cbx-platform-shared/src/clipboard/privacy_markers.rs:38` | 敏感/临时标记可作参考列表，须前置且逐项核实 |
| `crates/platform/cbx-platform-macos/src/focus.rs:428,450,460` | 来源为前台探针；目标焦点保存和归还值得借鉴，但不能保证原控件/原光标 |
| `crates/platform/cbx-platform-macos/src/input.rs:78,281` | Command 通用位与设备位、修饰键检测；新方案明确等待超时就停止 |
| `crates/platform/cbx-platform-macos/src/ffi/ax_cg.rs:216,264` | Accessibility 信任检查、系统提示、成对 CoreGraphics 事件及所有权管理 |
| `crates/platform/cbx-platform-macos/src/ffi/vision_sec.rs:163` | 系统安全输入状态可用来暂停采集 |
| `crates/platform/cbx-platform-macos/src/system.rs:93` | Default/未知等有乐观能力映射；新方案独立建模真实状态，不把未确认当允许 |
| `crates/cbx-app/src/runtime/paste_executor.rs:99,310,390` | 工作队列只串行后段，载荷已先写；新方案串行完整事务，并保留缺权时“仅复制”的明确状态 |
| `crates/platform/cbx-platform-shared/src/clipboard/gate.rs:104` | 自写序号抑制经验；新方案用实际 transaction 标记和计数，避免宽泛吞并外部变化 |
| `LESSONS.md` 第 1、2、9 条 | CoreGraphics 替代 enigo、菜单栏常驻和原生主线程限制 |

本次只读发现用于新产品设计，不代表 ClipboardX 的独立缺陷修复或完整审查结论，也不修改原仓库。

## 3. Apple 与原生 Rust 一手依据

| 来源 | 支撑的决策 |
| --- | --- |
| [macOS 27 官方页面](https://www.apple.com/os/macos/) | 当前原生视觉以系统控件与系统 Liquid Glass 为基准，不自行仿制网页皮肤 |
| [Adopting Liquid Glass](https://developer.apple.com/documentation/technologyoverviews/adopting-liquid-glass) | 系统控件随最新 SDK/系统采用外观；减少自绘背景、避免过度使用玻璃、测试辅助显示设置 |
| [NSGlassEffectView](https://developer.apple.com/documentation/appkit/nsglasseffectview) | AppKit 有原生玻璃容器，不需要为了材质引入 WebView 或完整 SwiftUI 工程 |
| [objc2-app-kit NSGlassEffectView](https://docs.rs/objc2-app-kit/latest/objc2_app_kit/struct.NSGlassEffectView.html) | 已有 Rust 类型化绑定；阅读时版本 0.3.2，实施仍需验证 SDK 与方法可用性 |
| [AppKit 新设计指南](https://developer.apple.com/videos/play/wwdc2025/310/)／[contentView](https://developer.apple.com/documentation/appkit/nsglasseffectview/contentview) | 自定义玻璃内容放进 NSGlassEffectView.contentView；不用普通模糊或同级背景替代系统材质 |
| [NSPasteboard.AccessBehavior](https://developer.apple.com/documentation/appkit/nspasteboard/accessbehavior-swift.enum)／[default](https://developer.apple.com/documentation/appkit/nspasteboard/accessbehavior-swift.enum/default) | 首次请求前应用不在相应设置列表；default／ask 不等于持续许可，alwaysAllow 后才启动自动采集 |
| [NSPasteboard currentHostOnly](https://developer.apple.com/documentation/appkit/nspasteboard/contentsoptions/currenthostonly) | 本应用写回的内容限定当前设备，避免主动扩大系统云剪贴板范围 |
| [Apple TN3127](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements) | DR 识别更新前后的同一应用；ad-hoc 签名无法提供可靠跨版本身份 |
| [CGPreflightPostEventAccess](https://developer.apple.com/documentation/coregraphics/cgpreflightposteventaccess()) | 自动粘贴前检查事件发送能力，不只相信此前的 UI 状态 |
| [Vision Recognizing Text in Images](https://developer.apple.com/documentation/vision/recognizing-text-in-images) | Apple 明确图像文字识别在用户设备上完成；支持 fast/accurate 路径及语言约束 |
| [RustCrypto aes-gcm](https://docs.rs/aes-gcm/latest/aes_gcm/) | 直接使用成熟的 AES-256-GCM 实现，不自定义加密算法 |
| [Apple Keychain 同步属性](https://developer.apple.com/documentation/security/ksecattrsynchronizable) | 本机保存单把密钥，不参与 iCloud 同步 |
| [NSPasteboard.org 约定](https://nspasteboard.org/) | concealed/transient/autogenerated/source 的含义；source 明确为信息性提示，非认证写入者身份 |
| [global-hotkey macOS 实现](https://github.com/tauri-apps/global-hotkey/blob/dev/src/platform_impl/macos/mod.rs) | 标准组合键用 RegisterEventHotKey；媒体键另有 EventTap 路径，本项目不启用媒体键需求 |
| [NSPasteboard data(forType:)](https://developer.apple.com/documentation/appkit/nspasteboard/data(fortype:)) | 源应用按需提供数据可能造成 IPC 超时；返回完整数据，保存限额不能保证读取峰值；标准文本还可能合并多个 item |
| [pasteboardItems](https://developer.apple.com/documentation/appkit/nspasteboard/pasteboarditems)／[NSPasteboardItem data(forType:)](https://developer.apple.com/documentation/appkit/nspasteboarditem/data(fortype:)) | 先检查 item 数量，再读取单 item 支持格式，不把组合内容误当一条完整记录 |
| [prepareForNewContents(with:)](https://developer.apple.com/documentation/appkit/nspasteboard/preparefornewcontents(with:)) | 写回前会移除旧内容，必须在这一步前检查任务和外部复制，不仅在发键前检查 |
| [ImageIO 缩略图最大像素](https://developer.apple.com/documentation/imageio/kcgimagesourcethumbnailmaxpixelsize) | 未设最大像素时缩略图可能与原图一样大；显式限制生成尺寸与解码缓存 |
| [canJoinAllApplications](https://developer.apple.com/documentation/appkit/nswindow/collectionbehavior-swift.struct/canjoinallapplications) | 浮动面板可加入其他应用的全屏和 Stage Manager 场景；窗口行为与焦点须真机验证 |

容量、文本优先阈值、缓存预算和性能目标是本项目初始选择，不是上述 API 保证。表格记录选项只影响 Excel／Numbers，其他来源只按文本大小选择策略。2 s 仅作慢读取提示；返回内容仍有效就保存，系统同步调用不承诺可硬取消。用户报告的既有软件卡顿作为需求输入，未测得其具体瓶颈，也没有据此断言 Rust 产品必然更快。

## 4. 仍必须实测的事项

首先实测 Excel 40 列 × 3,000 行、60 列 × 10,000 行及 60 列 × 50,000 行的文本采集与回放，记录实际字节、源应用额外延迟、处理峰值和慢 provider 返回后的处理；再验证满容量搜索、图片像素预算及文本策略的互操作。其后验证 macOS 27 首次权限、设置跳转、同格式签名升级后的权限／原密钥／历史、面板焦点、Vision 内存和无后台网络请求。实际改变存储格式时再增加迁移验证。

已在当前宿主环境读取到 macOS 27.2.1、SDK 27.2 和 Rust 1.96.0。这只是开发环境信息，不是已验证应用兼容性的证据。
