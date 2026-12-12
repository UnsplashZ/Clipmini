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
- 搜索历史，悬停预览文字和图片。
- 大表格默认以文本保存，保留行列结构，也可按需保留格式。
- `⌘1`–`⌘9`、`⌘0` 按编号粘贴，支持纯文本粘贴。
- 本地图片文字识别。
- 历史加密保存在本机，无需账号、不上传，支持暂停记录和排除应用。

## 安装

支持 **Apple 芯片 · macOS 27+**。目前需从源码安装，准备好 [Rust](https://www.rust-lang.org/zh-CN/tools/install)、Xcode Command Line Tools 和 [Apple Development 签名证书](packaging/README.md#本机安装与更新)，然后运行：

```sh
git clone https://github.com/UnsplashZ/Clipmini.git
cd Clipmini
./packaging/install-app.sh
```

首次启动时启用剪贴板记录；如需自动粘贴，再按提示授予辅助功能权限。

## 帮助与反馈

[问题与建议](https://github.com/UnsplashZ/Clipmini/issues) · [安装与更新](packaging/README.md) · [隐私说明](docs/PRIVACY.md)

## 开源协议

[MIT](LICENSE)
