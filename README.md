# Clipmini

一个面向 macOS 27 的轻量剪贴板工具。Rust + AppKit 原生界面，菜单栏常驻，所有数据留在本地。

**本地开发版。** 已有 Rust/AppKit 应用；正式分发前仍需真实 Excel／Numbers 互操作、解锁会话交互及 Developer ID 签名升级验收。当前验证范围见 [交付方案](docs/DELIVERY.md)。

## 首版功能

- 默认 `⌘⇧V` 开关面板，快捷键可修改；`⌘1`—`⌘9` 直接粘贴对应项。
- 鼠标悬停可预览文本节选和图片；大表格预览不加载完整正文。
- 保存文本、图片和富文本，支持搜索、删除、清空和纯文本粘贴。
- 优先覆盖 Excel 几十列 × 几千行／几万行复制：默认表格文本优先，不额外请求富文本和图片快照，明确标注保存方式。
- 图片按需调用系统 Vision 识别文字。
- 可设置不记录哪些应用，自动跳过带敏感标记的内容。
- 引导辅助功能和剪贴板授权，正常签名升级保留权限。
- 历史保存在本地 SQLite，内容用 AES-256-GCM 加密，一把密钥存在本机钥匙串；使用时无需额外输入密码。
- 不上传数据，不接入账号、同步、遥测、插件或在线更新。

## 技术选择

一个 Rust crate，按剪贴板、历史、粘贴和界面分模块。UI 用 AppKit，存储用系统 SQLite，设置用系统偏好，OCR 用 Vision。存储只增加一层 AES-256-GCM 加解密，不做密钥派生、轮换或保险箱。无需 WebView、跨平台渲染器或额外后台服务。

默认保留 500 项、7 天、总内容 256 MiB；仅文本单条 64 MiB，图片／标准富文本合计 16 MiB。图片按需生成有界缩略图。大表格完整保存、重启后回放及采集期间的交互是第一阶段验收重点，性能数值按实测校准。超限会提示未保存，不截断内容或改动系统剪贴板。

## 方案文档

| 文档 | 内容 |
| --- | --- |
| [PRODUCT.md](PRODUCT.md) | 产品范围和默认行为 |
| [DESIGN.md](DESIGN.md) | 原生面板、快捷键、设置和首次引导 |
| [架构方案](docs/ARCHITECTURE.md) | 单 crate 结构、采集、SQLite、粘贴和 OCR |
| [隐私与权限](docs/PRIVACY.md) | 应用排除、不上传、权限与签名升级 |
| [交付方案](docs/DELIVERY.md) | 实施步骤、资源目标与验收 |
| [调研来源](docs/REFERENCES.md) | ClipboardX、Maccy、CopyQ、Kopi 和 Apple 官方资料 |

项目暂名 Clipmini。参考 Maccy 的简洁交互和 ClipboardX 的 macOS 实现经验，不继承完整跨平台架构。

## 构建与运行

需要 Apple Silicon Mac、macOS 27、Rust 和 Xcode Command Line Tools。

```sh
packaging/install-app.sh
```

本机安装与更新默认使用稳定的 Apple Development 签名，替换前检查应用身份兼容性；只生成应用包可使用 `packaging/build-app.sh`。本机开发签名不是已公证的分发包，Developer ID 签名和公证入口见 [打包说明](packaging/README.md)。首次运行从引导页启用剪贴板记录；系统控制权限只用于自动粘贴，未授权时仍可复制历史。开机启动默认关闭，在设置中启用。

开发检查：

```sh
cargo fmt -- --check
cargo check --locked --all-targets
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --release -p clipmini
```

项目采用 [MIT](LICENSE)。纯文本大表格的可复现存储／重启回放工具见 `examples/table_roundtrip.rs`；这类合成验证不代替 Excel／Numbers 的真实复制粘贴。
