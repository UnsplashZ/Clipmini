# 打包

构建产物写入仓库根目录的 `dist/`（已被 Git 忽略）。本地构建需要 Xcode 或
Command Line Tools 提供 `swift`、`iconutil`、`codesign` 和 `xcrun`；正式发布
还需要完整 Xcode 提供的 `notarytool` 和 `stapler`。

## 本机安装与更新

```sh
packaging/install-app.sh
```

默认使用钥匙串中有效的 Apple Development 证书构建，完整替换
`/Applications/Clipmini.app` 并启动。更新前检查新版是否满足已安装版本的应用身份要求；
身份不兼容时停止，不覆盖旧版，也不重置系统权限或历史密钥。

首次从 ad hoc 版本切换到证书签名版本时，需要重新授权一次。在钥匙串提示中选择
“始终允许”，让系统记住新版的应用身份；自动粘贴所需的系统控制权限也需要重新确认。
之后保留同一应用身份更新。如果系统中的 Clipmini 开关已开启，而程序仍显示未允许自动粘贴，
在“设备控制和数据访问”中移除旧的 Clipmini 条目，再通过加号添加
`/Applications/Clipmini.app` 并允许，避免旧临时身份的授权条目继续生效。
公证与本机权限保留是两件事，本机开发使用稳定的 Apple Development 签名即可；
对外分发仍使用下方的 Developer ID 发布流程。

只生成应用包、不安装：

```sh
packaging/build-app.sh
```

生成 `dist/Clipmini.app`。默认使用 release、Apple Silicon
（`aarch64-apple-darwin`）和 Apple Development 签名；版本取自 `Cargo.toml`，构建号默认取
`git rev-list --count HEAD`（仓库还没有提交时为 1）。没有可用开发证书，或存在多个不同的
开发身份时，构建会提示显式选择，不自动退回 ad hoc。同一名称存在多个有效证书时，
通过完整 SHA-1 指纹确定性地选择，避免 `codesign` 的同名歧义。

可用环境变量：

- `CLIPMINI_PROFILE=debug`：构建调试版本。
- `CLIPMINI_BUILD_NUMBER=123`：覆盖构建号，必须是 1—3 段数字。
- `CLIPMINI_SIGN_IDENTITY="CERTIFICATE_SHA1"`：显式指定钥匙串中的签名证书，也支持
  唯一匹配的 `"Apple Development: ..."` 或 `"Developer ID Application: ..."` 名称。
  可通过 `security find-identity -v -p codesigning` 查看有效证书。Developer ID 身份会
  启用 hardened runtime 并请求安全时间戳（需要网络），Apple Development 身份只做本地签名。
- `CLIPMINI_SIGN_IDENTITY=-`：生成 ad hoc 签名包，可用于未公证测试版。源码安装入口拒绝
  此类包，避免意外替换已有证书签名版本并丢失授权。
- `CARGO_TARGET_DIR=...`：Cargo 目标目录。

Bundle 固定使用 `com.clipmini.Clipmini`，包含 `Contents/MacOS/clipmini`、
`Contents/Info.plist`、`Contents/Resources/Clipmini.icns`、`LICENSE` 和
`THIRD-PARTY-NOTICES.txt`。打包时从 [Clipmini.png](Clipmini.png) 生成各尺寸的图标，
再用 `iconutil` 合成 `Clipmini.icns`。应用和“关于 Clipmini”窗口共用这份图标。
第三方许可与版权声明由 `make-notices.swift`
从按 `aarch64-apple-darwin` 过滤后的 `cargo metadata` 和已解析 crate 的许可
文件生成。发布 crate 缺许可文件时，使用 `packaging/licenses/` 中固定上游修订
的真实文本；仍无法取得则构建报错。Cargo 依赖变化后会在下次构建时自动更新。

Apple Development 签名包用于本机开发，不作为面向普通用户的正式发行包。

## 未公证测试版

```sh
CLIPMINI_SIGN_IDENTITY=- packaging/build-app.sh
ditto -c -k --keepParent dist/Clipmini.app dist/Clipmini-0.1.2-arm64.zip
```

该 ZIP 可作为 GitHub 预发布版本提供下载。用户解压后将应用移入“应用程序”；
如被系统拦截，尝试打开后，到“系统设置 → 隐私与安全性”点击“仍要打开”。
ad hoc 签名不提供 Apple 验证的开发者身份；更新时或从证书签名的开发版切换时，
可能需要重新授予系统权限、确认钥匙串访问。更新前退出应用，用新版完整替换旧的 `.app`，避免保留多个副本。

## 正式发布

正式发布需要钥匙串中的 `Developer ID Application` 证书及私钥，以及一次创建的
notarytool 钥匙串配置：

```sh
xcrun notarytool store-credentials clipmini-notary \
    --apple-id "APPLE_ID" \
    --team-id "TEAM_ID" \
    --password "APP_SPECIFIC_PASSWORD"
```

然后显式运行发布入口：

```sh
CLIPMINI_SIGN_IDENTITY="Developer ID Application: Name (TEAMID)" \
CLIPMINI_NOTARY_PROFILE=clipmini-notary \
packaging/release.sh
```

`release.sh` 会重新执行 release 构建，检查 Developer ID、hardened runtime 和
安全时间戳，在临时目录生成提交用 zip，提交 Apple 公证并等待结果，将票据
stapling 到 `.app`，运行 `stapler validate` 和 Gatekeeper 评估，最后在 `dist/`
生成包含票据的 `Clipmini-<version>-<build>.zip`。上传和公证只会在显式运行该
命令时发生。

当前开发机只有 Apple Development 身份，因此没有执行过正式公证；证书、账号和
notarytool 配置需要发布者提供。
