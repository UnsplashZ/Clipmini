# macOS 构建、安装与签名

Windows 构建和按用户安装见 [Windows README](../windows/README.md)。以下命令从仓库根目录运行。

构建产物默认写入仓库根目录的 `dist/`（已被 Git 忽略）。本地构建需要 Xcode 或
Command Line Tools 提供 `swift`、`iconutil`、`codesign` 和 `xcrun`。Apple 公证
还需要完整 Xcode 提供的 `notarytool` 和 `stapler`。

## 本机安装与更新

```sh
packaging/install-app.sh
```

默认使用钥匙串中有效的 Apple Development 证书构建，完整替换
`/Applications/Clipmini.app` 并启动。更新前检查新版是否满足已安装版本的应用身份要求；
身份不兼容时停止，不覆盖旧版，也不重置系统权限或历史密钥。

从使用数据库版本 1 的旧版升级时，首次启动会把历史库迁移到版本 2。迁移沿用原密钥，保留记录编号和密文。只支持版本 1 的旧程序无法打开升级后的历史库。需要保留回退能力时，先完全退出 Clipmini，备份 `~/Library/Application Support/Clipmini/` 整个目录，并保留原钥匙串条目。恢复旧备份会丢失备份之后的记录。

证书签名版从钥匙串读取密钥。仅有 `.history.key` 的 ad hoc 版历史无法直接切换到证书签名版。已有对应钥匙串条目时，macOS 可能再次询问钥匙串和系统控制权限。
在钥匙串提示中选择“始终允许”，让系统记住新版的应用身份。
之后保留同一应用身份更新。如果系统中的 Clipmini 开关已开启，而程序仍显示未允许自动粘贴，
在“设备控制和数据访问”中移除旧的 Clipmini 条目，再通过加号添加
`/Applications/Clipmini.app` 并允许，避免旧临时身份的授权条目继续生效。
本机开发使用稳定的 Apple Development 签名即可。需通过 Gatekeeper 发行评估的应用包使用下方的 Developer ID 发布流程。

## 构建应用包

生成 `dist/Clipmini.app` 供后续安装或验收。

```sh
packaging/build-app.sh
```

默认使用 release、Apple Silicon（`aarch64-apple-darwin`）和 Apple Development 签名。
新版签名校验成功后才替换默认路径下已有的 Clipmini 应用包。脚本核对旧包的实际目录结构
和 Bundle ID，遇到同名符号链接、普通文件或其他应用包时报错。默认 `dist` 为符号链接时也会报错。
没有可用开发证书，或存在多个不同的
开发身份时，构建会提示显式选择，不自动退回 ad hoc。同一名称存在多个有效证书时，
通过完整 SHA-1 指纹确定性地选择，避免 `codesign` 的同名歧义。

### 隔离输出

```sh
clipmini_out="$(mktemp -d "${TMPDIR:-/tmp}/clipmini-build.XXXXXX")"
packaging/build-app.sh --output-dir "$clipmini_out"
```

脚本会在指定目录内生成 `Clipmini.app` 并打印其路径。相对路径以调用脚本时的目录为基准。
指定目录可以已有其他文件。若 `Clipmini.app` 已存在，即使它是旧测试包或失效的符号链接，
脚本也会停止。安装与发布入口仍从仓库的 `dist/` 读取产物。要另外隔离 Cargo 编译产物，
可同时设置 `CARGO_TARGET_DIR`。

### 版本与构建身份

当前默认值为 **0.5.13（构建 21）**。应用版本和默认构建号来自 `packaging/Info.plist`。
脚本要求 `CFBundleShortVersionString` 与 `Cargo.toml` 中的版本一致。
`CLIPMINI_BUILD_NUMBER` 可为当次包覆盖 `CFBundleVersion`。源码修订取本地 Git 提交的
12 位短哈希，工作区有改动时追加 `-dirty`。无法读取提交时省略修订显示。

“设置 → 关于”读取正在运行的应用包信息。使用 Developer ID 签名的 release 构建显示
“发行构建”，其余打包产物显示“开发构建”。实际签名与公证状态以系统和发布流程的校验结果为准。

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
再用 `iconutil` 合成 `Clipmini.icns`。应用和设置中的关于页共用这份图标。
第三方许可与版权声明由 `make-notices.swift`
从按 `aarch64-apple-darwin` 过滤后的 `cargo metadata` 和已解析 crate 的许可
文件生成。发布 crate 缺许可文件时，使用 `packaging/licenses/` 中固定上游修订
的真实文本；仍无法取得则构建报错。Cargo 依赖变化后会在下次构建时自动更新。

Apple Development 签名包用于本机开发，不作为面向普通用户的正式发行包。

## 检查更新与升级

“设置 → 关于”支持默认每 24 小时自动检查新正式版（可在该页关闭），也可随时点击“立即检查”通过 HTTPS 向 `api.github.com` 请求公开发行信息，离线或查询失败时提示无法确认。macOS 检查仅选择包含可下载 macOS 安装包的公开正式版，跳过仅含 Windows 制品的发行版。
用户从关于页发起下载和安装。当前源码要求同一发行下的 `SHA256SUMS.txt` 恰好有一条与 ZIP 文件名完全一致且摘要匹配的记录，ad hoc 版也执行这项检查。更新器再检查应用标识、签名、目标目录和版本。新包版本须与所选发行一致且高于已安装版本。取消或校验失败时保留原应用，替换或启动命令失败时尝试回滚。
请求及访问 IP 对 GitHub 可见，历史、搜索词和设备标识留在本机。详见 [隐私与权限](../docs/PRIVACY.md)。
构建期间 Cargo 获取依赖、Developer ID 时间戳和 Apple 公证属于开发或发布流程。

## 未公证下载包

macOS 下载包使用 ad hoc 签名，未经 Apple 公证。设置中的关于页显示“开发构建”。

发布时在下载页注明签名和公证状态，并提供 ZIP 的 SHA-256 校验文件。用户解压后将应用移入“应用程序”。
如被系统拦截，确认下载来源和校验值后，到“系统设置 → 隐私与安全性”点击“仍要打开”。
ad hoc 签名不提供 Apple 验证的开发者身份；更新时或从证书签名的开发版切换时，
可能需要重新授予辅助功能权限。ad hoc 版使用数据库同目录的 `.history.key`（`0600`），仅在已有数据库且缺少该文件时从钥匙串迁移原密钥。更新前退出应用，用新版完整替换旧的 `.app`，避免保留多个副本。

## 双端发行打包

两端使用同一个干净的 Git 提交。先统一根目录和 `windows/` 下的 Cargo 版本与锁文件、`packaging/Info.plist` 版本。使用含已发布标签的检出目录，版本须高于本地已有的正式版 `vX.Y.Z` 标签。以下命令均从各自仓库根目录执行，产物保存在本地。

在 Windows 上用 Inno Setup 6 和 x64 MSVC 工具链生成未签名的安装程序、便携 ZIP 和 `windows.json`。两种包共用同一次构建的应用文件。`-Release` 会在独立目录重新编译。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\windows\build-installer.ps1 -Release -OutputDir .\dist\windows
```

把该目录中的三个文件复制到 macOS 的 `dist/windows/`。使用 Python 3 运行 [artifacts.py](artifacts.py)，为 `macos` 和 `combine` 分别指定尚未创建的输出目录。

```sh
packaging/artifacts.py macos dist/macos
packaging/artifacts.py combine dist/macos dist/windows dist/release
(cd dist/release && shasum -a 256 -c SHA256SUMS.txt)
```

`macos` 在临时目录中构建 ad hoc 应用，输出 ZIP 和 `macos.json`。`combine` 比对当前提交、两份构建记录、包内版本和修订，检查 Windows ZIP 内容，再核对三个文件的大小与摘要。命令输出可复制到发行页的文件表、签名状态和旧版手动升级步骤。仅分发 `dist/release/` 中的四个文件。

- `Clipmini-<version>-arm64.zip`
- `Clipmini-<version>-windows-x64.zip`
- `Clipmini-<version>-windows-x64-setup.exe`
- `SHA256SUMS.txt`，按上述顺序列出三个最终文件的 SHA-256 和文件名。

仅发布 Windows 热修复版（如 v0.5.9、v0.5.10）时，不运行上述 macOS 构建与 `combine` 汇总，只分发 `Clipmini-<version>-windows-x64.zip`、`Clipmini-<version>-windows-x64-setup.exe` 以及仅包含这两条摘要的 `SHA256SUMS.txt`。macOS 仍使用上一双端或 macOS 发行版及其对应的校验文件。

可用 `python3 -B packaging/test_artifacts.py` 在临时目录验证汇总和拒绝混用制品的行为。

## Developer ID 签名与 Apple 公证

发布公证包需要钥匙串中的 `Developer ID Application` 证书及私钥，以及一次创建的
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

正式公证及发行升级保权仍待验收。证书、账号和 notarytool 配置需要发布者提供。
`release.sh` 写出的 `SHA256SUMS.txt` 仅覆盖该 macOS ZIP。双端发行使用[双端发行打包](#双端发行打包)中的独立汇总入口。当前验证范围见[验收记录](../docs/DELIVERY.md)。
