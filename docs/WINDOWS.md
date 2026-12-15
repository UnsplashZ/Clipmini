# Clipmini Windows 版实现方案

状态：Windows 原生版已实现并安装验证。本文保留完整设计方案；实现差异与已知限制见文末“实现状态”。

## 1. 结论

| 项目 | 选择 |
| --- | --- |
| 语言 | Rust 2024，沿用现有 `clipmini` 库 |
| UI | WinUI 3（Windows App SDK 2.6）+ Fluent 2 原生控件 |
| Rust UI 绑定 | `windows-reactor 0.101`，只为官方预览版，锁定版本 |
| 系统 API | `windows 0.101`（Win32、COM、WinRT、WIC、WinHTTP） |
| 界面形态 | 托盘常驻、无主窗口、WinUI 3 历史面板、原生设置窗口 |
| 系统材质 | 面板 Acrylic，设置/预览 Mica，原生圆角、阴影、强调色 |
| 历史 | 沿用 SQLite + AES-256-GCM，密钥用 DPAPI 保护 |
| 打包 | 自包含 Windows App Runtime，提供便携 ZIP 与按用户安装包 |
| 最低系统 | Windows 11 22H2 及以上（x64；arm64 同代码，后续出包） |

不采用 Electron、Tauri、Qt、egui、Slint 等跨平台 UI，也不自绘一套 Win32 控件。界面全部使用 WinUI 3 原生控件；只有 WinUI 3 没有等价能力的窗口样式、剪贴板、热键、粘贴、托盘等，才下沉到 `windows`/Win32。

已在本机核实：

- `windows-reactor 0.101` 可编译并启动 WinUI 3 窗口；
- 本机已安装 Windows App Runtime 2.6.4，框架依赖模式可运行；
- `windows-reactor-setup` 自包含构建成功，输出约 65 MB 的运行时文件；
- 所需的 Win32 剪贴板、热键、DWM、DPAPI、WIC、WinHTTP、WTS 和 WinRT OCR API 均能通过 `windows 0.101` 的类型检查。

## 2. 目标与范围

Windows 版不是“能复制文本”的最小移植，而是与 macOS 0.5.3 对齐的完整产品：

- 托盘常驻，`Win+Alt+V` 打开历史；
- 数字快捷键、搜索、来源/类型/日期筛选；
- 文本、RTF、HTML、PNG 的采集、加密保存与原格式回放；
- Excel、WPS 表格来源识别与“文本优先”策略；
- 图片缩略图、悬停预览、快速查看、查找、缩放；
- 表格视图、框选、转置、合并、文本转换；
- 多选、逐项粘贴、暂停/跳过/限时暂停/按时间清理；
- 设置四页、开机启动、应用排除、文件类型排除、快捷键录制；
- 本地 OCR、版本检查、应用内更新；
- 中文/英文、深浅色、高对比度、减少透明度/动画、多显示器、IME。

首版不做：账号、同步、云 OCR、AI、插件、文件历史、标签、收藏、富文本编辑器、密码保险箱、跨平台历史库合并。

Windows 与 macOS 历史库格式相同但**目录独立、不互通**。不尝试读取 `~/Library/Application Support/Clipmini`。

## 3. 总体架构

```mermaid
flowchart LR
    HOTKEY[全局热键<br/>RegisterHotKey] --> BUS[事件总线<br/>mpsc Sender&lt;UiEvent&gt;]
    TRAY[托盘菜单] --> BUS
    WATCH[剪贴板监视<br/>WM_CLIPBOARDUPDATE] --> QUEUE[采集队列<br/>单在途 + 最新槽]
    QUEUE --> CAP[采集线程<br/>Win32 + WIC]
    CAP --> DB[(SQLite<br/>AES-256-GCM)]
    CAP --> BUS
    BUS --> APP[WinUI 3 根组件]
    APP --> PANEL[历史面板]
    APP --> SETTINGS[设置]
    APP --> QL[快速查看]
    APP --> OCRWIN[OCR]
    APP --> SEARCH[搜索线程]
    SEARCH --> DB
    APP --> THUMB[缩略图线程]
    THUMB --> DB
    APP --> PASTE[粘贴线程]
    PASTE --> CLIP[Win32 剪贴板]
    PASTE --> INPUT[SendInput]
    PASTE --> BUS
```

线程与职责：

| 线程 | 职责 | 约束 |
| --- | --- | --- |
| UI 线程 | WinUI 3 窗口、输入、渲染、状态机 | 同步读取摘要和用量，加载合并与转换内容，执行删除和过期清理 |
| 剪贴板监视线程 | 消息窗口，接收 `WM_CLIPBOARDUPDATE`；250 ms 兜底轮询 | 只取序列号，不读正文 |
| 采集线程 | 单在途读取、格式选择、DIB→PNG、入库 | 与历史粘贴不共用线程 |
| 存储线程 | 串行写连接、清理、事务 | 唯一写入者 |
| 搜索线程 | 独立读连接、解密、最新查询代次 | 只保留一个在途查询和一个最新待处理 |
| 缩略图线程 | WIC 有界缩略图 | 解码缓存 8 MiB |
| OCR 线程 | Windows.Media.Ocr，一次一张图 | 输入最长边 2048 px |
| 粘贴线程 | 解密、等待修饰键、写剪贴板、发键 | 任务有代次，写前/发键前双重检查 |
| 更新线程 | WinHTTP 检查、下载、校验 | 不阻塞 UI |

UI 线程通过 Reactor 的定时器（20–50 ms）排空 `Receiver<UiEvent>`。后台线程只持 `std::sync::mpsc::Sender`，不碰 UI 对象。这样保留现有 macOS 版的事件总线结构，不把 WinUI 对象跨线程传递。

## 4. 代码结构

在仓库根目录新增独立包 `windows/`，不改动现有 macOS 目标。Windows 构建入口：

```sh
cd windows
cargo build --release
```

```text
Clipmini/
├── Cargo.toml                     # 现有 macOS 包；新增 bundled-sqlite feature
├── src/                           # 现有 macOS 实现，保持可构建
│   ├── lib.rs                     # 共享核心：model/history/crypto
│   ├── table.rs                   # 提升为共享核心（见 4.1）
│   └── transform.rs               # 提升为共享核心（见 4.1）
├── windows/
│   ├── Cargo.toml                 # package clipmini-windows
│   ├── build.rs                   # windows-reactor-setup + 版本/图标资源
│   ├── app.manifest               # PerMonitorV2、UTF-8、asInvoker
│   ├── src/
│   │   ├── main.rs                # App::run_application::<RootApp>
│   │   ├── config.rs              # Settings、Shortcut、常量、RowModel
│   │   ├── events.rs              # UiEvent、PasteOutcome、CaptureProblem
│   │   ├── runtime.rs             # Runtime、ClipboardCoord、队列
│   │   ├── app.rs                 # 根组件：状态机、窗口组合
│   │   ├── core/
│   │   │   ├── capture.rs         # 采集策略（格式选择、表格来源）
│   │   │   ├── filters.rs         # @来源/#日期、类型、来源过滤
│   │   │   ├── commands.rs        # 转换、合并、详情、排除来源
│   │   │   ├── sequence.rs        # 逐项粘贴状态机
│   │   │   └── search.rs          # 搜索请求代次与结果发布
│   │   ├── platform/
│   │   │   ├── clipboard.rs       # OpenClipboard/EnumClipboardFormats/写回
│   │   │   ├── formats.rs         # CF_* 映射、CF_HTML 解析与构造
│   │   │   ├── hotkey.rs          # RegisterHotKey、录制、显示、冲突
│   │   │   ├── paste.rs           # 目标窗口、焦点、SendInput、UIPI
│   │   │   ├── windows.rs         # 窗口枚举、显示器、焦点、DWM
│   │   │   ├── session.rs         # 锁屏/唤醒/远程会话
│   │   │   ├── storage.rs         # 路径、DPAPI 密钥、History 初始化
│   │   │   ├── image.rs           # WIC：解码、缩略图、DIB/PNG
│   │   │   ├── ocr.rs             # Windows.Media.Ocr
│   │   │   ├── update.rs          # WinHTTP + Windows.Data.Json
│   │   │   ├── notify.rs          # 托盘、InfoBar、系统通知
│   │   │   ├── single_instance.rs # 命名互斥量 + 隐藏消息窗口
│   │   │   └── interop.rs         # AppWindow/DWM/Win32 样式隔离层
│   │   └── ui/
│   │       ├── mod.rs             # 根视图：托盘 + 条件窗口
│   │       ├── panel.rs           # 历史面板
│   │       ├── rows.rs            # 行模型、缩略图、高亮
│   │       ├── preview.rs         # 悬停 Flyout
│   │       ├── quicklook.rs       # 快速查看（文本/图片/表格）
│   │       ├── settings.rs        # 四页设置
│   │       ├── onboarding.rs      # 首次使用
│   │       ├── ocr.rs             # OCR 结果页
│   │       ├── compose.rs         # 合并/转换预览
│   │       ├── menus.rs           # 筛选、操作、逐项菜单
│   │       ├── strings.rs         # 中英文文案
│   │       ├── theme.rs           # 材质、颜色、缩放、辅助功能
│   │       └── time.rs            # 相对时间
│   │   ├── Cargo.toml
│   │   └── src/main.rs
│   ├── packaging/
│   │   ├── build.ps1              # 构建、自包含暂存、ZIP、哈希
│   │   ├── Clipmini.iss           # Inno Setup 按用户安装
│   │   ├── Clipmini.ico           # 多尺寸图标
│   │   └── README.md
│   └── tests/                     # 集成测试与夹具
└── docs/WINDOWS.md
```

### 4.1 共享核心

直接复用现有 `clipmini` 库，不复制数据层：

- `model.rs`：`Capture`、`Representation`、`EntryKind`、`SaveMode`、`Retention`、摘要解码。
- `history.rs`：SQLite 模式、WAL、事务、加密、搜索、清理、迁移。
- `crypto.rs`：AES-256-GCM。
- `table.rs`、`transform.rs`：提升到库，macOS 与 Windows 共用。

核心只做两处增量修改：

1. 根 `Cargo.toml` 增加 `bundled-sqlite` feature，Windows 包启用它，避免依赖系统 SQLite：

   ```toml
   [features]
   default = []
   bundled-sqlite = ["rusqlite/bundled"]
   ```

2. `model.rs` 增加 Windows 格式标识与识别：

   ```rust
   /// Windows CF_HTML 原始字节（含 CF_HTML 头）。
   pub const FORMAT_WIN_HTML: &str = "windows.cf-html";
   ```

   文本沿用 `public.utf16-plain-text`（Windows 为小端，正好等于 CF_UNICODETEXT 的本机字节序）；RTF 沿用 `public.rtf`；图片统一存 `public.png`。

   `is_rich_text_uti`（或新增 `is_rich_text_format`）识别 `windows.cf-html`。`decode_plain_text`/摘要规则不变。

   CF_HTML 的头部解析、正文提取和回写构造只在 Windows 包内做，核心只当不透明富文本保存。

### 4.2 为什么提升 `table`/`transform`

现有 `src/table.rs` 和 `src/transform.rs` 是二进制模块，Windows 包无法依赖。两者是纯逻辑（约 800 行），复制会造成双份维护。提升到库后，macOS 侧只改模块引用；行为、测试和上限不变。`transform` 的标签文案改为由调用方传入的文案函数，避免把 AppKit 字符串表带进核心。

### 4.3 不共享的部分

`app.rs`、`ui/*`、`macos/*` 与 AppKit 强耦合，不抽象成“跨平台 UI 层”。Windows 包按其职责重写编排层，但复用其中的状态机设计、文案语义、测试用例和性能边界。试图把 164 KB 的 `app.rs` 抽成平台无关层，风险高于收益。

## 5. Windows 平台层

### 5.1 剪贴板采集

触发：

- 专用消息窗口调用 `AddClipboardFormatListener`，收到 `WM_CLIPBOARDUPDATE` 后读 `GetClipboardSequenceNumber()`。
- 250 ms 兜底轮询序列号，防止消息丢失。
- 序列号与现有 `changeCount` 同义；会话/暂停/排除变化时重置基线，不补采。

采集策略按现有产品规则执行：

1. 读取格式列表，不读正文。
2. 先检查来源应用排除、文件类型排除、剪贴板隐私标记和记录开关。
3. 单条合计上限默认 64 MiB（1–256 MiB 可调）；每读一份后检查序列号、采集代次和允许条件。
4. 首版只接受单个剪贴板内容；`CF_HDROP` 文件列表跳过，但先用扩展名做整次排除。

格式映射：

| Windows 剪贴板格式 | 存库格式 | 处理 |
| --- | --- | --- |
| `CF_UNICODETEXT` | `public.utf16-plain-text` | 去掉末尾 NUL，保留原始 UTF-16LE 字节 |
| `Rich Text Format` | `public.rtf` | 原字节；写回时补 NUL |
| `HTML Format` | `windows.cf-html` | 保留完整 CF_HTML 头与正文，便于精确回放 |
| 注册格式 `PNG` | `public.png` | 原字节 |
| `CF_DIB` / `CF_DIBV5` | `public.png` | WIC 转 PNG，保留 alpha |
| `CF_TIFF` | `public.tiff` | 可选；默认优先 PNG |
| `CF_HDROP` | 不保存 | 检查扩展名；文件历史不在首版范围 |

策略：

| 情况 | 行为 |
| --- | --- |
| Excel（`excel.exe`）或 WPS 表格（`et.exe`）且提供纯文本 | 文本优先：只存纯文本，标记“表格文本” |
| WPS 同时声明 `WPS Spreadsheets 6.0 Format` 与 `XML Spreadsheet` | 同上，识别为 WPS 表格 |
| 其他来源纯文本超过 256 KiB | 只存纯文本，标记“仅文本” |
| 普通小文本/富文本 | 先读纯文本，再读 RTF/HTML；不同时存等价图片 |
| 无纯文本的富文本 | 保存声明的 RTF/HTML，不渲染 |
| 独立图片 | 只存 PNG（CF_DIB 转 PNG），不重复存 TIFF |

隐私标记：读取正文前检查标准退出格式：

- `ExcludeClipboardContentFromMonitorProcessing`
- `CanIncludeInClipboardHistory`（DWORD 0 时跳过）
- `CanUploadToCloudClipboard`（DWORD 0 时跳过）
- 常见密码管理器格式（1Password、Bitwarden、KeePass 等已知名称）

读剪贴板用 `OpenClipboard` 重试（5 次、每次 10 ms），`GetClipboardData` 后复制到 Rust `Vec<u8>`，立即 `GlobalUnlock`、`CloseClipboard`。对延迟渲染格式只读一次，失败不自动重试。

自写抑制：粘贴线程写完后记录新的序列号为 `self_write`；监视线程看到该序列号时丢弃。写回与采集共用 `ClipboardCoord` 互斥状态，避免中间状态被采集。

### 5.2 全局热键

使用 `global-hotkey 0.11`（现有 macOS 版已用它注册全局快捷键；Windows 后端为 `RegisterHotKey`）。默认值：

| 动作 | 默认 |
| --- | --- |
| 打开/关闭历史 | `Win+Alt+V` |
| 暂停/恢复记录 | `Win+Alt+Shift+V` |

选择理由：`Win+V` 已被系统剪贴板占用；`Ctrl+Shift+V` 在浏览器、编辑器里普遍表示“无格式粘贴”，全局抢占会破坏用户习惯；`Win+Shift+V`、`Win+Shift+C`、`Win+Shift+X` 在本机 Windows 11 上被系统保留，`RegisterHotKey` 直接返回失败。`Win+Alt+V` 实测可注册，语义上也靠近剪贴板。

设置页可录制、清除、改绑。录制规则：

- 必须包含 Ctrl/Alt/Win 中至少一个修饰键；Shift 单独不够。
- 拒绝媒体键、单修饰键和无法注册的组合。
- 注册失败（冲突）保留旧绑定，内联提示。
- 按键显示用 `Win`、`Ctrl`、`Alt`、`Shift` 顺序，与 Windows 习惯一致。
- 允许 `Win` 组合，但不默认使用会触发系统功能的组合；注册失败即提示。

### 5.3 托盘与单实例

- `NotifyIcon`：多尺寸 `.ico`，左键打开/关闭面板，右键原生菜单。
- 托盘菜单：打开历史、暂停/恢复、限时暂停（5/15/60 分钟）、跳过下一次复制、设置、按时间清理、退出。
- 暂停时图标加角标或切换灰态，tooltip 显示“已暂停”。
- 单实例：`CreateMutexW("Local\\Clipmini.Singleton")`；第二个实例向隐藏消息窗口发送 `RegisterWindowMessage("Clipmini.Open")`，然后退出。隐藏窗口由 UI 线程或专用消息线程持有。
- 开机启动：`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`，值为带引号的 exe 路径加 `--autostart`。设置页切换时写入/删除；启动时以注册表实际状态为准。
- 不申请管理员权限；清单 `asInvoker`。

### 5.4 目标窗口与自动粘贴

打开面板前记录目标：

```text
Target {
    hwnd, pid, tid, exe_path, aumid, window_rect, monitor, integrity_level
}
```

通过 `GetForegroundWindow`、`GetWindowThreadProcessId`、`QueryFullProcessImageNameW`、`GetApplicationUserModelId`（可用时）取得。AUMID 位于 `Win32::Storage::Packaging::Appx`。

粘贴顺序：

1. 固定任务代次、采集代次、条目 ID、打开面板时的剪贴板序列号。
2. 异步解密/读取所选格式；目标退出或用户明确切走则取消。
3. 等待 Ctrl/Shift/Alt/Win 松开，上限 1 秒；`GetAsyncKeyState` 每 20 ms 检查。
4. 隐藏面板，`SetForegroundWindow(target.hwnd)`；必要时用 `AttachThreadInput` 短暂附加目标线程后设置前台，再分离。用 `GetForegroundWindow`/`GetGUIThreadInfo` 复核。
5. 再检查目标存活、序列号未变、自身仍是前台/目标仍是前台。
6. 写剪贴板（见 5.5），记录新序列号为自写。
7. 若允许自动粘贴：
   - 目标不是更高完整性级别（UIPI 会拦截 `SendInput`）；
   - `SendInput` 发送 Ctrl+V 的 keydown/keyup，检查返回事件数；
   - 发送前 20 ms 让目标完成剪贴板格式读取的准备。
8. 否则只复制并提示“已复制，按 Ctrl+V 粘贴”。

自动粘贴不要求辅助功能权限；Windows 没有 macOS 的 Accessibility 授权。若目标以管理员运行而 Clipmini 不是，则降级为仅复制，绝不自动提权。

焦点归还：关闭面板而未粘贴时，同样 `SetForegroundWindow(target.hwnd)`；失败不抢焦点，只记录状态。

逐项粘贴：多选后先粘贴第一项；之后在鼠标位置弹出**原生 Win32 弹出菜单**（`TrackPopupMenuEx`），项为“粘贴当前项 / 复制下一项 / 返回上一项 / 跳过此项 / 停止逐项粘贴”。每次由用户点击触发，沿用同一目标校验和序列号校验。这样不需要全局键盘钩子，也不抢占目标应用的输入焦点。

### 5.5 剪贴板写回

`WriteRepresentations`：

1. `OpenClipboard(owner_hwnd)` 重试；`EmptyClipboard()`。
2. 按条目实际保存的格式写：
   - 文本：`CF_UNICODETEXT`（UTF-16LE，双 NUL 结尾）。
   - RTF：`Rich Text Format`（NUL 结尾）。
   - HTML：`HTML Format`（原 CF_HTML 字节；头部无效时重新构造）。
   - 图片：注册格式 `PNG` + `CF_DIB`，兼容不支持 PNG 的应用。
3. 每个 `SetClipboardData` 分配 `HGLOBAL`，失败则清理并不报告成功。
4. `CloseClipboard()` 后读序列号，登记自写。

写回全程持有 `ClipboardCoord` 锁：`EmptyClipboard`、各 `SetClipboardData`、`CloseClipboard` 完成后立即写入 `self_write`，再释放。监视线程取得同一把锁后才比较序列号，避免把自写的中间序列号排入采集队列。

文本优先/仅文本模式只写 `CF_UNICODETEXT`，不写富文本。纯文本粘贴快捷键只写文本。

CF_HTML：

- 保存原始 CF_HTML 的字节，回放时原样写入，保证 StartHTML/EndHTML/StartFragment/EndFragment 偏移不变。
- 预览时解析头部，只显示 fragment 的纯文本；不渲染网页、不加载远程图片。
- 对没有有效头的 HTML 数据，构造标准头；对损坏数据回退为纯文本。

### 5.6 存储与加密

路径：

```text
%LOCALAPPDATA%\Clipmini\
├── history.db
├── history.db-wal
├── history.db-shm
├── history.key
└── settings.json
```

- 使用 `SHGetKnownFolderPath(FOLDERID_LocalAppData)`，不硬编码用户名。
- `history.key` 内容为 DPAPI 保护的 32 字节随机密钥：

  ```rust
  CryptProtectData(&blob, Some("Clipmini history key"), None, None, None, 0)?;
  ```

  当前用户绑定；复制到其他用户或机器无法解密。文件落在用户目录，继承仅当前用户可访问的 ACL；创建时再显式设置 DACL 为当前用户，去掉继承的宽权限。
- 首次启动生成随机密钥；已有数据库但密钥缺失/损坏时报错并保留原库，**不重新生成覆盖**。
- 数据库沿用版本 2、WAL、AES-256-GCM、摘要和正文加密；正文只存一份。
- 历史按 `Retention { max_entries, max_age_days, max_bytes: None }`；默认 500 条 / 7 天，只按条数和天数清理。
- 单条上限默认 64 MiB，可设 1–256 MiB。
- 清理、清空、删除与保存走同一串行写连接；写前复查代次。
- 数据库打不开、磁盘满、解密失败：提示错误，保留原文件，不自动删库。

### 5.7 设置

`%LOCALAPPDATA%\Clipmini\settings.json`，JSON、带版本号、原子写（同目录临时文件 + `ReplaceFile`/`MoveFileEx(MOVEFILE_REPLACE_EXISTING)`）：

```json
{
  "version": 1,
  "captureEnabled": true,
  "excludedApps": ["C:\\Program Files\\...\\KeePass.exe"],
  "excludedFileTypes": ["pdf", "html"],
  "maxEntryMiB": 64,
  "retention": { "maxEntries": 500, "maxAgeDays": 7 },
  "tableMode": "textFirst",
  "visibleRows": 7,
  "panelScale": 100,
  "shortcuts": { "panel": "Win+Alt+V", "pause": "Win+Alt+Shift+V" },
  "hasSeenOnboarding": false,
  "autoCheckUpdates": true,
  "lastUpdateCheckMs": 0,
  "paused": false,
  "pauseUntilMs": 0
}
```

- 损坏的设置文件不覆盖，使用默认值并在设置页提示；用户修改后再写新文件。
- 语言跟随系统：任何 `zh-*` 用简体中文，其余英文；首版不提供语言切换。
- 隐藏设置不写入注册表，便于备份、测试和便携分发。
- 应用排除按完整 exe 路径匹配（不区分大小写），AUMID 可用时同时匹配。UI 用系统文件选择器选 `.exe`；也支持从历史记录“排除此应用”。
- 排除文件类型：逗号/分号/换行分隔，自动去重、小写；同时匹配扩展名和注册剪贴板格式名。

### 5.8 图片与 WIC

- `CoInitializeEx(COINIT_MULTITHREADED)` 在采集/缩略图/OCR 线程初始化 COM。
- `IWICImagingFactory` 单线程创建；通过 `SHCreateMemStream` 从内存解码 PNG，避免临时文件。
- 采集 `CF_DIB`：读取 `BITMAPINFOHEADER`，构造 `IWICBitmap` 或直接 `CreateBitmapFromMemory`，再编码 PNG。
- 缩略图：WIC `IWICBitmapScaler` 最长边 160 px，编码 PNG 给 WinUI `Image::source_data`；缓存按解码后估算字节限 8 MiB。
- 全图预览：超过 100 MP 不解码，只保留原始字节；显示“图片过大，无法预览”。
- 写回图片：PNG + `CF_DIB`。CF_DIB 由 WIC 解码后 `CopyPixels` 到 `BITMAPINFOHEADER` + 32bpp BGRA 缓冲，避免 GDI 句柄泄漏。
- 文档和 UI 不把 TIFF 作为 Windows 默认保存格式；遇到 `CF_TIFF` 可选转 PNG。

### 5.9 OCR

使用 Windows 原生 `Windows.Media.Ocr`（WinRT，离线，设备本地）：

- `OcrEngine::TryCreateFromUserProfileLanguages()`；不可用时列出已安装语言包并提示。
- 输入：WIC 解码，最长边不超过 2048 px；保持原图比例。
- 输出：按行拼接，行内单词按原顺序以空格连接；保留换行。
- 用户主动触发；整图或图片选区。选区由 WIC `IWICBitmapClipper` 裁剪后编码 PNG。
- 任务带代次；关闭结果页、删除原项、清空历史后丢弃迟到结果。
- 结果页可复制/粘贴；失败保留原图，不插入空记录。
- 不自动识别全部历史，不建立 OCR 索引。

### 5.10 会话、锁屏与电源

- `WTSRegisterSessionNotification` 监听 `WM_WTSSESSION_CHANGE`：锁屏、注销、远程断开时暂停采集并使旧代次失效；解锁/恢复时重置序列号基线，不补采。
- `RegisterPowerSettingNotification` 或 `WM_POWERBROADCAST`：睡眠/恢复同样处理。
- 暂停、清空、排除变更、记录策略变更、锁屏都会递增采集代次；后台读取返回后和数据库提交前都检查。
- “跳过下一次复制”只对下一次外部序列号变化生效，自身写回不消耗。

### 5.11 版本检查与更新

- 启动时若已开启自动检查，且距上次检查超过 24 小时或从未检查，应用会请求 GitHub Releases。设置页也支持手动检查。用户选择安装后才下载校验清单和 ZIP。仓库链接由浏览器打开。
- 通过 WinHTTP 请求更新，使用 serde_json 解析响应。
- 只接受 `https://api.github.com/repos/UnsplashZ/Clipmini/releases`、`github.com`、`objects.githubusercontent.com` 等允许域；拒绝重定向到其他主机。
- 分页上限 10 页、每页 8 MiB；ZIP 和解压内容各限 512 MiB；校验文件上限 1 MiB。
- 版本比较沿用现有 `Version` 规则（三段数字、预发布排序），只提示高于当前版本的正式版。
- 下载到 `%LOCALAPPDATA%\Clipmini\updates\<version>-<pid>\`，用 `SHA256SUMS.txt` 校验 ZIP。
- 安装脚本为专用目录生成文件清单和 SHA-256 摘要。应用和更新助手分别校验清单，遇到 Cargo 构建目录、缺少清单或文件不匹配时提示手动替换。新进程存活 3 秒后才清理旧备份。
- 不在后台自动下载；下载和安装均由用户确认。

## 6. UI 方案

### 6.1 原生控件映射

| macOS | Windows 原生 |
| --- | --- |
| `NSPanel` + `NSGlassEffectView` | WinUI 3 `Window` + Acrylic backdrop + `AppWindow` 无边框 |
| `NSSearchField` | `AutoSuggestBox`（查询图标、清除按钮） |
| `NSTableView` | `ListView`（虚拟化行） |
| `NSPopover` | `Flyout` |
| `NSMenu` | `MenuFlyout` / 原生 `TrackPopupMenuEx` |
| `NSStatusItem` | Reactor `NotifyIcon` |
| `NSAlert` | `ContentDialog` |
| `NSOpenPanel` | 系统文件选择器（`IFileOpenDialog`） |
| `NSUserDefaults` | JSON 设置文件 |
| 钥匙串 / `.history.key` | DPAPI + `history.key` |
| ImageIO / CGImage | WIC |
| Vision | `Windows.Media.Ocr` |
| `NSURLSession` | `WinHTTP` |
| `⌘V` | `SendInput` Ctrl+V |
| VoiceOver | UI Automation + AutomationProperties |

### 6.2 历史面板

尺寸与布局（DIP）：

```text
┌──────────────────────────────────────────────┐
│  🔍 搜索历史                         [筛选]  │  搜索区 56
├──────────────────────────────────────────────┤
│ [图标] 第一行摘要                  Ctrl+1   │
│        来源 · 时间 · 格式                   │  行 64
├──────────────────────────────────────────────┤
│ ...                                          │
├──────────────────────────────────────────────┤
│ 状态/筛选              空格 预览 · Enter 粘贴 │  底栏 32
└──────────────────────────────────────────────┘
```

- 宽 480 DIP；高度 = 搜索 56 + 行数×64 + 底栏 32，默认 7 行，可选 4–10 行，限制在工作区内。
- 位置：目标窗口所在显示器的水平居中、工作区顶部约 15%；目标不可用时用光标所在显示器。Reactor 的 `ScreenPoint` 使用物理像素，按 `GetDpiForWindow` 把 DIP 换算后再定位。
- 使用 Acrylic 材质（瞬时表面，符合 Fluent 指导），圆角 12 px，1 px 卡片描边，系统阴影。
- 窗口：无标题栏、无边框、不可缩放、`WS_EX_TOOLWINDOW`、不显示在任务栏/Alt-Tab；置顶但不抢焦点以外的窗口。
- 打开时搜索框自动聚焦；`Esc` 先清空筛选/搜索，再关闭面板。
- 行：32 px 类型图标或缩略图；标题 14 px Semibold；副标题 12 px 次要色；右侧 `Ctrl+1..0` 快捷键徽标；选中行左侧 3 px 强调色条 + 轻强调底色。
- 选择：`ListView` 只承担虚拟化和键盘游标，`selected_index` 用于 `ScrollIntoView`；多选顺序、范围选择和勾选状态由根状态单独维护，行内自绘强调条与勾选圈，不使用 `ListView` 自带多选，避免选择顺序丢失。
- 生命周期：面板窗口首次创建后常驻并隐藏，由 Win32 `ShowWindow(SW_HIDE/SW_SHOW)` 控制显隐；打开时重新定位、激活并聚焦搜索框。若 Reactor 升级后强制重新显示，则退回“按需创建窗口”，功能不变但热打开延迟会增加。
- 搜索命中：命中片段用 `RichTextBlock` 高亮（强调色加粗/底色），不是整行变色。
- 多选：行前显示勾选圈；底栏显示“已选 N 项 · 合并 · 逐项粘贴 · 取消”；隐藏数字徽标。
- 空态/加载/暂停/权限不可用：各一句明确文案，不堆技术术语。
- 悬停 250 ms 显示 `Flyout` 预览；鼠标可移入预览滚动；离开行/预览、滚动列表或搜索时关闭。
- 状态提示使用底部 `InfoBar`，3 秒后自动消失；不弹阻塞对话框、不抢焦点。

### 6.3 设置

独立窗口，640×620 DIP，Mica，标准标题栏，`NavigationView` 左侧四页：

| 页面 | 控件 |
| --- | --- |
| 通用 | 开机启动 `ToggleSwitch`；打开历史/暂停快捷键录制按钮 + 清除；每页条数 `ComboBox`；面板缩放 `Slider` 85–135%（5% 步进） |
| 历史 | 保留条数 `NumberBox` 10–2000；保留天数 1–365；单条上限 1–256 MiB；当前占用；表格记录方式 `ComboBox`；清空历史按钮 + `ContentDialog` |
| 隐私 | 排除应用列表 + 添加/移除；排除文件类型 `TextBox`；数据目录 + “打开文件夹”；本地加密说明；“启用剪贴板记录”开关 |
| 关于 | 版本、构建号、仓库链接、自动检查更新开关、立即检查、更新状态/进度、开源许可 |

- 修改即保存（300 ms 防抖），无“保存”按钮；失焦/回车/切页/关窗时落盘。
- 输入无效只在该字段附近显示错误，重新编辑即清除。
- 快捷键录制：窗口内捕获 `KeyDown`，显示组合；`Esc` 取消，`Backspace`/`Delete` 清除。
- 设置窗口 `Ctrl+W`/`Alt+F4` 只关闭窗口，不退出应用。
- 重复打开保留当前页和输入。

### 6.4 快速查看、合并、OCR

- 快速查看：720×560 DIP，居中，Mica；文本可选中，`Ctrl+F` 查找、`F3`/`Shift+F3` 跳转；图片支持缩放、框选复制、局部 OCR；表格支持框选、整列选择、转置预览；`Enter` 粘贴整条，`Esc` 关闭。
- 表格只构建视口内的控件：`ListView` 虚拟化行，水平滚动时按列偏移重建可见列文本，固定单元格池复用；不为几万行 × 几十列建立完整控件树。
- 合并/转换：560×520 DIP；排序方式、分隔符、预览、字节/字符数、复制/粘贴/取消。源记录不变。
- OCR：480×380 DIP；只读文本框、复制/粘贴/关闭；进度和错误 `InfoBar`。
- 所有临时窗口关闭时释放解密正文、缩略图和选区数据。

### 6.5 键盘

| 操作 | 快捷键 |
| --- | --- |
| 打开/关闭面板（全局） | `Win+Alt+V`（可改） |
| 暂停/恢复（全局） | `Win+Alt+Shift+V`（可改） |
| 粘贴第 1–9 条 | `Ctrl+1`–`Ctrl+9` |
| 粘贴第 10 条 | `Ctrl+0` |
| 粘贴当前项 | `Enter` |
| 纯文本粘贴 | `Shift+Enter` / `Ctrl+Shift+Enter` |
| 上下选择 | `↑` / `↓`，`PageUp`/`PageDown`，`Home`/`End` |
| 快速查看 | `Space`（悬停行或搜索框为空时）、`Ctrl+Space` / `Ctrl+Y` |
| 操作菜单 | `Ctrl+K` / `Shift+F10` / 右键 |
| 筛选 | `Ctrl+F` / `Tab` 确认 `@来源`、`#日期` |
| 多选 | `Ctrl` 单击 / `Shift` 连选 |
| 设置 | `Ctrl+,` |
| 关闭 | `Esc` / `Alt+F4` |
| 删除 | `Shift+Delete`（或右键菜单） |
| 复制当前项 | `Ctrl+C` |
| 预览内查找 | `Ctrl+F`，`F3` / `Shift+F3` |
| 图片缩放 | `Ctrl++` / `Ctrl+-` / `Ctrl+0` |

输入法：单行搜索框由 WinUI/TSF 管理；方向键、Return、Esc 在组合输入期间先由 IME 消费。对 `Esc`/`Enter` 额外用 `ImmGetContext` + `ImmGetCompositionStringW` 检测组合态，避免误关面板或误粘贴。

### 6.6 视觉与系统设置

- 字体：Segoe UI Variable；中文由系统回退到 Microsoft YaHei UI。字号 14/12/11，标题 15 Semibold。
- 颜色：优先使用 WinUI 主题资源（`TextFillColorPrimary/Secondary`、`CardBackgroundFillColorDefault`、`ControlStrokeColorDefault`、`AccentFillColorDefault`），不硬编码整套配色；只做强调色轻染和自定义材质。
- 深浅色：跟随系统；`on_color_scheme` 更新；窗口 `WindowTheme::System`。
- 高对比度：使用系统颜色，关闭自定义强调色底、半透明材质和阴影。
- 减少透明度：检测系统透明效果关闭时，回退为不透明 `SolidBackground`。
- 减少动画：关闭入场/悬停过渡。
- DPI：清单 PerMonitorV2；所有尺寸用 DIP；面板在显示器变化后重新定位。
- 多显示器：目标窗口所在显示器；窗口移除后回退到主显示器/光标显示器。
- 辅助功能：行设置 `AutomationProperties.Name`（摘要 + 来源 + 时间）与 HelpText；所有操作可键盘完成；粘贴结果用 `AutomationNotification` 或 InfoBar 的 live setting 播报。

## 7. 采集、存储、粘贴的状态一致性

沿用现有代次设计：

```text
capture_epoch     用户暂停、清空、排除变更、锁屏、策略变更时递增
baseline_generation  重置剪贴板基线时递增
paste_serial      每次粘贴任务递增；旧任务结果不得覆盖新状态
search_generation 每次查询递增；旧结果不得覆盖新结果
```

- 采集任务携带 `sequence`, `epoch`, `source`。读取每个格式后、入库前检查：
  - 序列号仍是任务的序列号；
  - 采集代次未变；
  - 未暂停、未锁屏、仍在允许名单；
  - 累计字节未超限。
- 清空/删除/保留清理提交后递增历史版本；旧搜索、缩略图、OCR、预览结果按版本丢弃。
- 粘贴任务携带 `task_generation`、`capture_epoch`、`expected_sequence`、`target`。写回前和发键前各检查一次；外部复制、目标退出、用户切走、超时都取消。
- Windows 剪贴板序列号不提供跨进程原子 compare-and-swap；检查与写入之间仍可能有竞争。产品文案和验收不宣称绝对无竞态。

## 8. 隐私与安全

- 历史只在本机；内容、摘要、图片、富文本加密；密钥 DPAPI 保护。
- 不记录剪贴板正文、搜索词、OCR 文字到日志；release 不输出调试日志。
- 排除应用、文件类型、隐私标记、锁屏/会话断开在读正文前生效；在途任务在提交前复查。
- 不申请管理员权限，不读取其他应用窗口内容；仅在历史面板处于前台时通过低级键盘钩子响应面板内 `Ctrl` 快捷键，不拦截也不记录其他应用的输入。
- 全局热键只注册两个组合；自动粘贴仅由用户选择记录触发。
- 目标 UIPI 更高时只复制，不尝试绕过或提权。
- 自动和手动检查访问 GitHub API。安装时从允许的 GitHub 发布域名下载校验清单和 ZIP，校验 SHA-256。
- 单实例互斥量和 IPC 消息只限当前用户会话（`Local\` 命名空间）。
- 退出、锁屏、清理时等待已接收的写入；数据库失败保留原文件。

## 9. 打包与发布

### 9.1 构建

- `windows/Cargo.toml`：

  ```toml
  [package]
  name = "clipmini-windows"
  version = "0.5.6"
  edition = "2024"

  [dependencies]
  clipmini = { path = "..", features = ["bundled-sqlite"] }
  windows-reactor = "=0.101.0"
  windows = { version = "0.101", features = [...] }
  global-hotkey = "0.11"
  serde = { version = "1", features = ["derive"] }
  serde_json = "1"
  sha2 = "0.10"

  [build-dependencies]
  windows-reactor-setup = "=0.101.0"
  winres = "0.1"
  ```

- `build.rs` 调用 `as_self_contained()`，并嵌入图标、版本信息、`app.manifest`。
- 首次构建需要网络与系统 `curl.exe`、`tar.exe`；运行时会暂存到 Cargo 输出目录。
- 自包含产物把 exe 与运行时 DLL/子目录一起分发，不能只拷 exe。
- 更新助手使用临时复制的 `clipmini.exe --apply-update`，由系统 `tar.exe` 解压 ZIP。

### 9.2 产物

| 产物 | 用途 |
| --- | --- |
| `Clipmini-<ver>-x64.zip` | 自包含便携版，解压即用；约 65–80 MB |
| `Clipmini-<ver>-x64-setup.exe` | Inno Setup 按用户安装到 `%LOCALAPPDATA%\Programs\Clipmini`，含卸载项 |
| `SHA256SUMS.txt` | 校验文件 |
| 签名（可选） | 当前应用内更新仅校验 SHA-256，尚未强制验证 Authenticode |

- 安装包不请求管理员权限；提供“开机启动”复选项，写入 HKCU Run。
- 图标由 `packaging/Clipmini.png` 生成多尺寸 `.ico`。
- 版本信息、产品名、版权写入 exe 资源。
- 开发构建可使用框架依赖模式（本机已有 Windows App Runtime 2.6.4）；发布构建默认自包含，避免用户额外安装运行时。

### 9.3 发布检查

- 在干净的 Windows 11 虚拟机（未装 Windows App Runtime）解压 ZIP 启动。
- 验证便携版和安装版都能写入 `%LOCALAPPDATA%\Clipmini`、开机启动、卸载。
- 安装包与 exe 的 Authenticode 签名有效；更新包 SHA-256 与签名校验通过。
- 不把 `target/`、临时数据库、密钥、设置文件打入发行包。

## 10. 实施阶段

| 阶段 | 交付 | 关键验收 |
| --- | --- | --- |
| 0. 脚手架 | `windows/` 包、Reactor 根组件、托盘、空白面板、自包含构建 | 干净 Win11 启动；托盘存在；无控制台窗口 |
| 1. 核心与存储 | 共享库提取、bundled SQLite、DPAPI 密钥、设置、历史打开/清理 | 重启后加密历史可读；错误密钥拒绝；设置原子保存 |
| 2. 采集与面板 | 剪贴板监视、格式映射、文本/富文本/图片采集、搜索、列表、复制/粘贴 | 文本/HTML/RTF/PNG 往返；热键 100 ms 级打开；旧查询不覆盖新结果 |
| 3. 完整历史体验 | 悬停预览、快速查看、图片、表格、筛选、多选、合并、转换、逐项粘贴 | 大表格保存/回放；数字快捷键对应正确；逐项菜单不误贴 |
| 4. 设置与隐私 | 四页设置、排除应用/文件类型、暂停/锁屏/会话、开机启动、OCR | 排除在读正文前生效；锁屏不补采；中文/英文、深浅色、高对比度 |
| 5. 打包与发布 | 图标/清单/Inno 安装包/ZIP/更新器、性能与兼容性验收 | 干净机运行；升级保留历史；CLI/UI 检查全绿 |

预计工程量：单人 2–3 周完成 0–5；大表格与真实应用互操作、更新器和签名另计。阶段 2 是主路径，必须先做；OCR、更新不能提前挤占采集与面板。

## 11. 验收

### 11.1 功能矩阵

| ID | 场景 | 期望 |
| --- | --- | --- |
| W01 | 冷启动/托盘 | 无控制台、无主窗口、托盘可用；单实例 |
| W02 | `Win+Alt+V` | 打开/关闭；长按不反复切换；冲突提示 |
| W03 | `Ctrl+1..0` | 对应当前列表第 1–10 条；搜索后仍正确 |
| W04 | 文本 | 中文、Emoji、多行、制表符、空行完整回放 |
| W05 | 富文本 | RTF/HTML 原格式回放；纯文本回退 |
| W06 | 图片 | PNG/DIB 采集；缩略图；PNG+DIB 写回；超 100 MP 不预览 |
| W07 | 表格 | Excel/WPS 文本优先；大表格保存、重启、回放；行列边界正确 |
| W08 | 搜索/筛选 | 来源、类型、日期、`@`/`#`；高亮片段；旧结果不覆盖 |
| W09 | 粘贴目标 | Notepad、Word、Excel、WPS、Chrome/Edge、VS Code、Terminal 各一次 |
| W10 | 权限/提权 | 目标提权时只复制并提示；不自动提权 |
| W11 | 隐私 | 排除应用、文件类型、隐私标记、锁屏、暂停、跳过下一次 |
| W12 | 清理 | 最近一小时、今天、全部；写入与清空竞争；旧结果消失 |
| W13 | 加密 | 重启可读；错密钥/损坏拒绝；数据库/WAL 无明文标记 |
| W14 | 设置 | 自动保存、校验、快捷键录制/清除、开机启动 |
| W15 | OCR | 中文/英文、无文字、断网、关闭结果页、删除原图 |
| W16 | 显示 | 深/浅色、高对比度、减少透明度/动画、125%/150%/200% DPI、双屏 |
| W17 | 输入法 | 中文/日文组合输入时方向键/Enter/Esc 不误触发 |
| W18 | 更新 | 自动与手动检查，用户触发下载，允许域与 SHA-256 校验，目录归属校验及启动失败回滚 |
| W19 | 安装 | 干净机自包含 ZIP；按用户安装/卸载；升级保留历史与密钥 |

### 11.2 大表格性能

沿用 macOS 的样本与口径：

| 样本 | 验证 |
| --- | --- |
| 40 列 × 3,000 行 | 日常大范围复制、采集、面板响应 |
| 60 列 × 10,000 行 | 中文/Emoji/空值/多行完整保存与回放 |
| 60 列 × 50,000 行（纯文本 ≤64 MiB） | 完整入库、重启、回放 |
| 相同行列、不同单元格长度 | 按实际字节计费；超限不截断 |

记录：源应用响应、原生读取、WIC/加密、入库、解密/回放、面板可交互时间、峰值/常驻内存。初始目标：热打开 100 ms 内可交互；隐藏后常驻 80 MiB 量级；采集期间已有历史可操作。数值以 release 实测校准。

### 11.3 开发检查

```sh
cd windows
cargo fmt -- --check
cargo clippy --all-targets -- -D warnings
cargo test --release
```

共享核心：

```sh
cargo test --release --lib --features bundled-sqlite
```

macOS 侧在提升 `table`/`transform` 后至少运行一次 `cargo check --all-targets` 和 `cargo test --lib`；无法在 Windows 验证的 AppKit 部分由 macOS 环境补跑。

## 12. 风险与取舍

| 风险 | 应对 |
| --- | --- |
| `windows-reactor` 仍是预览版 | 锁定 `=0.101.0`；所有窗口/AppWindow/DWM 技巧隔离在 `platform/interop.rs`；升级前跑 UI 冒烟 |
| WinUI 3 自包含体积约 65–80 MB | 接受；提供框架依赖开发构建；安装包可用运行时引导降低体积（后续优化） |
| 无边框 WinUI 窗口需要 Win32 补丁 | 用 `WindowHandle::as_raw` 获取 HWND，`AppWindow.SetBorderAndTitleBar(false,false)` + `WS_EX_TOOLWINDOW` + DWM 圆角；冒烟覆盖 |
| `Ctrl+Shift+V` 与浏览器无格式粘贴冲突 | 默认改用 `Win+Alt+V`，可改绑 |
| `SendInput` 受 UIPI 限制 | 目标提权时只复制并提示；不绕过 |
| Windows 剪贴板被其他进程占用 | `OpenClipboard` 有界重试；失败提示，不无限重试 |
| 大 DIB 转 PNG 内存峰值 | WIC 流式解码/编码，单条上限检查，100 MP 保护；性能样本实测 |
| CF_HTML 头不一致 | 保存原始字节；预览解析 fragment；回写前验证偏移，无效时重建 |
| DPAPI 密钥随用户/机器绑定 | 文档说明；数据库存在但密钥不可用时保留原库并报错，不重建 |
| `table`/`transform` 提升影响 macOS | 纯逻辑移动，先跑 macOS 检查；不改变解析、输出上限和文案 |

## 13. 默认决策

以下选择已在方案中定稿；实现时不再逐项询问：

- UI 框架：WinUI 3 + windows-reactor，不用 Win32 自绘控件。
- 面板材质：Acrylic；设置/快速查看：Mica；高对比度/关闭透明时回退不透明。
- 默认热键：`Win+Alt+V` 打开，`Win+Alt+Shift+V` 暂停。
- 数据格式：沿用 UTI 风格标识；仅新增 `windows.cf-html`，文本沿用 `public.utf16-plain-text`。
- 密钥：DPAPI 当前用户，不引入密码、Hello、Credential Manager 或多用户密钥。
- 设置：`%LOCALAPPDATA%\Clipmini\settings.json`，不写注册表。
- 发行：自包含 ZIP + 按用户 Inno Setup 安装包；x64 首发，arm64 后续。
- 不做跨平台历史同步，不读 macOS 数据目录。


## 实现状态

已落地：WinUI 3 历史面板（搜索命中高亮、悬停预览与指向标记、空格预览悬停行）、搜索与 `@来源/#日期/#类型` 筛选、文本/RTF/HTML/PNG/DIB/TIFF 采集与加密存储、图片缩略图、Quick Look（文本选区与查找高亮、表格网格/框选/转置/查找、图片选区复制与 OCR 裁剪、缩放）、Windows.Media.Ocr、合并/转换窗口、多选与交互式逐项粘贴（原生弹出菜单）、设置四页（含剪贴板记录开关与字体选择）、托盘菜单、全局热键录制/清除与冲突回退、多实例唤醒、会话锁定暂停、开机启动、DPAPI 密钥、更新检查、应用内下载校验与替换安装、首次使用页和自包含按用户安装脚本。

与设计稿的差异：
- 通用设置新增已安装字体家族选择，默认系统字体；Reactor 只暴露文本控件的字体家族，原生 `TextBox`/`ComboBox`/`InfoBar` 内容仍用系统字体，标签、按钮、列表、预览和字体选择器跟随设置。
- 历史面板为工具窗口并移除任务栏按钮；exe 与通知区域图标由 `packaging/Clipmini.png` 生成，安装时复制到 exe 旁。
- 剪贴板监视采用 250 ms 序列号轮询（配合自写序列号抑制），未注册 `WM_CLIPBOARDUPDATE` 监听器。
- 图片解码、DIB/TIFF 转换、缩略图生成与框选裁剪由 Rust `image` crate 完成，未使用 WIC；GitHub Releases JSON 由 `serde_json` 解析，未使用 WinRT `Windows.Data.Json`。
- 面板内 `Ctrl+1…0`、`Ctrl+K`、`Ctrl+F`、`Ctrl+,`、`Ctrl+Y` 快捷键由仅在历史面板为前台窗口时生效的 `WH_KEYBOARD_LL` 钩子处理（`platform/panel_keys.rs`），不拦截其他应用输入。 `Ctrl+Space` 由 XAML 路由按键处理，输入法组词时交给输入法。
- 设置文件 `%LOCALAPPDATA%\Clipmini\settings.json` 字段使用 `snake_case` 命名。
- 提供 Inno Setup 单文件用户级安装包（`windows/installer/clipmini.iss` + `windows/build-installer.ps1`，默认安装到 `%LOCALAPPDATA%\Programs\Clipmini` 并写入 `.clipmini-install-v1` 清单），源码安装仍保留 `windows/install.ps1` / `windows/uninstall.ps1`；应用内更新下载 Windows ZIP、校验 `SHA256SUMS.txt`（拒绝重复条目与不可信下载地址），校验 ZIP 路径安全后通过复制的 `clipmini.exe --apply-update` 助手目录替换并重启（保留安装版卸载器文件，尚无独立 `clipmini-updater.exe`，尚未强制校验 Authenticode 签名）。
- 悬停预览已移植；Quick Look 使用无边框 Acrylic 窗口，覆盖文本/图片/表格网格与选区，无独立全屏表格视图。
- 搜索/缩略图线程、OCR、回贴、采集均通过 `mpsc` 事件回到 WinUI UI 线程。UI 线程同步读取历史摘要、用量及合并与转换所需条目，执行删除和过期清理。
- 面板、悬停预览与 Quick Look 为无标题栏窗口；设置、合并和 OCR 使用原生 WinUI 标题栏。状态提示改为面板底栏 1.5 秒轻提示与托盘 Tooltip 静默反馈，不再弹出独立 Toast 窗口。

构建、安装和验证命令见 [`windows/README.md`](../windows/README.md)。
