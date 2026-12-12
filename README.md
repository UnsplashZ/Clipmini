<div align="center">
  <img src="packaging/Clipmini.png" alt="Clipmini" width="112" height="112">
  <h1>Clipmini</h1>
  <p><strong>为 Mac 打造的轻量级本地剪贴板工具</strong></p>
  <p>
    <img alt="macOS 27+" src="https://img.shields.io/badge/macOS-27%2B-24292f?style=flat-square&amp;logo=apple&amp;logoColor=white">
    <img alt="Rust" src="https://img.shields.io/badge/Rust-b7410e?style=flat-square&amp;logo=rust&amp;logoColor=white">
    <img alt="AppKit" src="https://img.shields.io/badge/AppKit-007aff?style=flat-square">
    <img alt="SQLite" src="https://img.shields.io/badge/SQLite-044a64?style=flat-square&amp;logo=sqlite&amp;logoColor=white">
    <img alt="Vision" src="https://img.shields.io/badge/Vision-5856d6?style=flat-square">
  </p>
</div>

## 关于

Clipmini 常驻 Mac 菜单栏，保存你复制过的文字、图片和表格。按 `⌘⇧V` 打开历史，搜索后即可粘贴到当前应用。

## 特性

- 原生液态玻璃界面，支持面板缩放和自定义快捷键。
- 悬停预览，按空格放大查看，搜索时用 `⌘Y`。
- 大表格默认以文本保存，保留行列结构，也可按需保留格式。
- `⌘1`–`⌘9`、`⌘0` 按编号粘贴，支持纯文本粘贴。
- 本地图片文字识别。
- 历史加密保存在本机，无需账号、不上传，支持暂停记录和排除应用。

## 安装

支持 **Apple 芯片 · macOS 27+**。下载 [0.1.2 测试版](https://github.com/UnsplashZ/Clipmini/releases/tag/v0.1.2)，解压后将 `Clipmini.app` 放入“应用程序”。

测试版未经过 Apple 公证。如被系统拦截，尝试打开后，到“系统设置 → 隐私与安全性”点击“仍要打开”。更新测试版时可能需要重新授权。源码安装与更新见[安装说明](packaging/README.md)。

首次启动时启用剪贴板记录；如需自动粘贴，再按提示授予辅助功能权限。

## 帮助与反馈

[问题与建议](https://github.com/UnsplashZ/Clipmini/issues) · [安装与更新](packaging/README.md) · [隐私说明](docs/PRIVACY.md)

## 开源协议

[MIT](LICENSE)
