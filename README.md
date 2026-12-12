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

Clipmini 常驻 Mac 菜单栏，帮你找回之前复制的内容。按 `⌘⇧V` 打开历史，输入关键词，按回车就能粘贴到当前应用。

比如，填表时你先复制了收件地址，又复制了电话号码。把光标放到地址栏，按 `⌘⇧V`，再按 `⌘2`，就能填入刚才的地址。

## 特性

- 使用 macOS 原生的**液态玻璃面板**，可自定义快捷键、面板大小和每页条数。
- 保存文字、富文本、图片和表格，支持**关键词搜索**和鼠标悬停预览。
- 复制**大表格**时默认保留文字和行列结构，减少处理样式和图片的开销。也可按需保留格式。
- 用 `⌘1` 到 `⌘9` 或 `⌘0` **按编号粘贴**，也可以去掉格式，只粘贴文字。
- 在 Mac 上**识别图片中的文字**，编辑后即可复制或粘贴。
- 历史内容**仅在本机加密保存**，无需账号，不上传或同步。可随时暂停记录或排除指定应用。

## 安装

Clipmini 适用于搭载 **Apple 芯片**、运行 **macOS 27 或更高版本**的 Mac。目前需要从源码安装，尚未提供经过 Apple 公证的安装包。

安装前，请准备好 [Rust](https://www.rust-lang.org/zh-CN/tools/install)、Xcode 或 Xcode Command Line Tools，并确认登录钥匙串中有可用的 [Apple Development 签名证书](packaging/README.md#本机安装与更新)和对应私钥。然后在终端运行以下命令。

```sh
git clone https://github.com/UnsplashZ/Clipmini.git
cd Clipmini
./packaging/install-app.sh
```

安装完成后，Clipmini 会自动启动。点击屏幕右上方菜单栏里的剪贴板图标，可以打开历史、暂停记录或进入设置。Clipmini 不在程序坞中显示。

更新时，在原来的 `Clipmini` 目录中运行 `git pull --ff-only`，再运行 `./packaging/install-app.sh`。请沿用原来的签名身份，避免系统要求重新授权。

## 使用指南

### 第一次使用

1. 在欢迎窗口点击“启用剪贴板记录”。如果系统询问是否允许从其他 App 粘贴，请为 Clipmini 选择“始终允许”。从这时起，新复制的内容才会自动进入历史。
2. 如果希望选中记录后直接粘贴，在“Clipmini 设置 → 通用 → 辅助功能权限”中点击“打开系统设置…”，允许 Clipmini 控制其他应用。**这项权限可以跳过**，选中记录后再按 `⌘V` 即可手动粘贴。
3. 复制一段文字，把光标放到要粘贴的位置。按 `⌘⇧V` 打开历史，用方向键选中记录，按回车或双击该条记录。

### 常用操作

| 想做什么 | 怎么操作 |
| --- | --- |
| 显示或隐藏历史面板 | `⌘⇧V` |
| 暂停或恢复记录 | `⌃⌥⌘V` |
| 搜索历史 | 打开面板后直接输入关键词 |
| 查看内容 | 将鼠标停在记录上，预览文字节选或放大的图片 |
| 选择并粘贴 | `↑`、`↓` 选择，`Return` 粘贴 |
| 按编号粘贴 | `⌘1` 到 `⌘9` 对应前九条，`⌘0` 对应第十条 |
| 去掉文字格式再粘贴 | `⌘⇧Return`，或右键选择“纯文本粘贴” |
| 提取图片中的文字 | 右键点击图片，选择“识别文字…”，可编辑结果再复制或粘贴 |
| 删除一条记录 | 右键点击记录，选择“删除” |
| 关闭面板 | `Esc` |

编号跟随当前搜索结果。打开面板后，新复制的内容会在下次打开时出现，所以选到一半时编号不会突然变化。

<details>
<summary>自定义快捷键、面板大小和历史记录</summary>

从菜单栏打开“Clipmini 设置…”，也可以在历史面板里按 `⌘,`。

- **通用** — 开启登录时自动启动，或点击快捷键栏，按下新的组合键。按 `Esc` 可取消录制。面板默认显示 7 条，可选 4–10 条。拖动滑块或选择百分比，可在 85%–135% 之间调整整个面板的大小。屏幕放不下时，滚动即可查看其余记录。
- **历史** — 默认最多保留 500 条、7 天，内容总量上限为 256 MiB。达到任一限制时会清理较早的记录。修改保留条数、天数或表格记录方式后，点击“保存设置”。每页显示条数不影响保留数量。
- **隐私** — 把密码管理器等应用加入排除列表。添加时可以一并删除来自该应用的旧记录。

</details>

<details>
<summary>复制大表格时如何保留格式？</summary>

从 Excel 或 Numbers 复制表格时，默认的“文本优先”会保留单元格文字、列之间的制表符和行之间的换行，减少读取格式和图片的开销。需要保留样式时，在“历史 → 表格复制”中选择“保留格式”。这只影响之后复制的表格，能恢复哪些样式取决于来源和目标应用支持的格式。

每条纯文本最多保存 64 MiB，图片或标准富文本每条合计最多 16 MiB。如果看到“内容过大，未保存”，在复制其他内容前，仍可用 `⌘V` 从系统剪贴板直接粘贴原内容。

</details>

<details>
<summary>隐私与清理</summary>

Clipmini 无需账号，不上传或同步剪贴板内容。图片文字识别在 Mac 上完成。历史正文、摘要和图片保存在 `~/Library/Application Support/Clipmini/`，内容经过加密，密钥保存在本机钥匙串。复制时间、内容类型和来源应用等信息未加密。

Clipmini 会跳过带有敏感标记的内容，但有些应用会把密码当作普通文字复制。复制敏感信息前，可以按 `⌃⌥⌘V` 暂停记录，完成后再按一次恢复。暂停期间的内容不会补记。

要删除所有已保存的记录，从菜单栏选择“清空历史…”并确认。**清空后无法撤销。**

更多信息见[隐私与权限](docs/PRIVACY.md)。

</details>

## 帮助与反馈

<details>
<summary>为什么复制后没有新记录？</summary>

先检查菜单栏是否显示“恢复记录”，再查看来源应用是否在排除列表中。如果之前拒绝过剪贴板权限，打开“Clipmini 设置 → 隐私 → 从其他 App 粘贴…”，将 Clipmini 设为“始终允许”，然后重新复制。

</details>

<details>
<summary>为什么选中记录后还要手动粘贴？</summary>

先按 `⌘V` 手动粘贴。再到“Clipmini 设置 → 通用”确认辅助功能权限显示“已授权”。剪贴板读取和自动粘贴是两项独立的系统权限。

</details>

<details>
<summary>快捷键没有反应怎么办？</summary>

从菜单栏选择“打开历史”。如果可以打开，在“通用”中换一个未被其他应用占用的快捷键。

</details>

安装或更新遇到问题，请查看[安装与签名说明](packaging/README.md)。

欢迎在 [GitHub Issues](https://github.com/UnsplashZ/Clipmini/issues) 反馈问题或提出建议。报告问题时，请附上 macOS 和 Clipmini 的版本、操作步骤和实际结果。截图前请遮住剪贴板中的敏感内容。

## 开源协议

Clipmini 采用 [MIT 许可证](LICENSE)。
