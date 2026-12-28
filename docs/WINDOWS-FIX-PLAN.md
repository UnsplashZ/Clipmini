# Clipmini Windows 修正方案

基线为 0.5.14（`57a5891`）。本文整合两轮排查的全部 **22 项 Windows 问题**（10 项初轮缺陷 + 6 项新增功能缺陷 + 6 项易用性改进），在保障**运行时性能与代码简洁可维护**的前提下给出统一实施顺序与验收标准（不堆砌过度防御的微秒级状态机或高频重复哈希开销）。现有数据库结构、加密格式、`settings.json` 语义（如 `0` 表示不限）、安装目录清单格式（`.clipmini-install-v2`）和 macOS 共享接口及行为均保持兼容。下文编号对应 [Windows 验收矩阵](WINDOWS.md#验收矩阵)。

## 实施顺序与协同关系

| 批次 | 优先级 | 范围 | 完成条件 |
| --- | --- | --- | --- |
| 1 | P0 | 启动保护与配置恢复、保留规则确认与后台串行写队列、全量异步清理、来源与长路径排除（#1–#5） | 配置缺失/残缺/越界、孤立 WAL、规则收紧与批量清理均不发生静默误删、配置覆盖或 UI/锁屏阻塞；隐私排除在采集、纯文本粘贴与清理中语义一致且零额外热路径开销。 |
| 2 | P1 | 采集开关授权与状态语义、同读事务快照与全量来源、NUL/BOM 写回保真、原生穿透 HUD、大文本虚拟视口与后台查找、RTF 提取（#6–#11） | 未显式授权不自动开启采集；加载重试、多词来源与写回无失真；大文本与大表格低内存精准渲染且流畅滚屏；失败或降级粘贴可即时感知。 |
| 3 | P1 | 更新全页防降级、异步安装资格探测与辅助进程校验、静态 VC 运行库、Inno 与 PowerShell 双安装/卸载安全隔离（#12–#15） | Windows 更新不被 macOS 版或分页截断遮挡且严禁静默降级；UI 零同步哈希；主程序与辅助进程不依赖外部 VC 运行库；双安装与卸载路径均不破坏用户或混放目录文件。 |
| 4 | P2 | 撤销刷新、跨搜索多选与淘汰取消、搜索原文/转义无损往返、快速查看稳定键焦点与操作统一、悬停防误清、长行定位、HTML 换行与悬停摘要（#16–#22） | 面板、搜索和快速查看在高频交互下行为可预期、结果准确，快捷键与按钮语义一致。 |

**核心原则（性能优先、务实收敛）**：
- **零 UI 线程重操作**：数据库删改/裁剪/统计、全目录 SHA-256、大文本索引/查找/选区导出、富文本/图片重编码全部移出 UI 线程。
- **短锁与无休眠临界区**：`UndoState`、`coord`、`CLIPBOARD_SECTION` 绝不跨越 SQLite 提交、大图编码或开板重试休眠；严禁在剪贴板回写热路径引入全量内容回读与重复 SHA-256。
- **简单可维护**：优先使用清晰的串行队列、代际号（generation/epoch）与只读快照校验，避免多阶段 CAS 微状态机与过度防御逻辑。

---

## 第一批（P0）　数据安全与隐私底线

### 1. 缺失/残缺/越界配置与孤立数据文件时保护已有历史（W14、W20、W24）

- **跨会话数据目录独占锁（[single_instance.rs](../windows/src/platform/single_instance.rs)）**：
  - 保留既有 `Local\Clipmini.Singleton` 与 `Clipmini.Open` 用于同会话唤醒。
  - 启动预检前按数据目录获取跨会话独占文件锁 `%LOCALAPPDATA%\Clipmini\.instance.lock`（`CreateFileW` 配合 `dwShareMode = 0`，持锁至退出）：遇共享冲突明确提示并干净退出（零写盘）；目录只读时进入只读 `StartupGate::Recovery`。同时检测其他会话中已运行的同账户 `clipmini.exe`（防止未持锁的旧版 <= 0.5.14 并发写库）。`.instance.lock` 不计入旧数据判定并纳入 #15 卸载白名单。
- **孤立存储前置检查与结构化错误（[storage.rs](../windows/src/platform/storage.rs)）**：
  - 抽取只读 `inspect_storage_files(data_dir)`，核验 `history.db`、`history.db-wal`、`history.db-shm`、`history.key`（忽略 `.instance.lock`）：当 `history.db` 缺失或 0 字节而 `-wal`/`-shm` 存在（或目录不可读）时，于 `check_for_updates`、配置写盘和 `open_history` **之前**即进入 `StartupGate::Recovery`（`HistoryOpenError::IncompleteStorage`），严禁自动创建空库或覆盖密钥。
  - 扩展 `UiEvent::StorageError { kind: HistoryOpenErrorKind, message: String }`，依据结构化错误授权专用恢复/打开目录/二次确认重建流程。
- **纯只读配置加载与启动门禁 `StartupGate::{PendingPreflight, Recovery, Ready}`**：
  - 拆分 `load_settings()` 为**纯读取/内存规范化**（移除加载期静默 `save_settings_to` 写盘副作用，同步迁移既有测试），同时记录原始 JSON 的三项元数据：`capture_enabled_present`（缺省时内存置 `false`，协同 #6）、`retention_defaulted`、`retention_clamped`（如 `max_entries: 10000` 被收紧）。
  - 统一入口 `enter_recovery(reason)` 写入 `.recovery-pending`（目录只读时回退写 `HKCU\Software\Clipmini\RecoveryPending` 绑定规范化路径）；统一出口 `exit_startup_gate_to_ready()` 在释放采集门禁前重置剪贴板基线，不补录保护期内的复制。
  - 启动判定早于自动更新与开库：(1) 存在恢复标记 → `Recovery`；(2) 孤立存储 → `Recovery(IncompleteStorage)`；(3) 无配置且无数据文件 → `Ready` 走首次引导；(4) 无配置但有旧数据文件，或配置解析失败 → `Recovery`；(5) 配置有效且有旧数据但 `retention_defaulted || retention_clamped` → `PendingPreflight`。
  - `StartupGate != Ready` 期间封锁全部 `settings.json` 写盘、自动/手动更新检查、剪贴板采集、`prune()` 与常规 `undo_delete()`。`PendingPreflight` 在 `StorageReady` 后跑只读 `prune_estimate`：失败或 `total() > 0` → `Recovery`；`total() == 0` → 同步 `History::set_max_age_days` 并经 `exit_startup_gate_to_ready()` 进入 `Ready`。
- **恢复草稿隔离与安全提交（[settings.rs](../windows/src/ui/settings.rs)）**：
  - 维护独立 `recovery_draft: Option<Settings>`，修改控件不触碰热键与运行时状态；保护期将读过滤天数设为 0 以显示真实总量。
  - 恢复横幅提供「重新读取设置」（纯只读预检）与「保存当前设置」。提交时确认预估 → 原子写 `settings.json` → 执行数据库裁剪 → DB 提交成功后更新运行时策略、清除恢复标记、注册热键、递增 `settings_revision` 同步草稿并退出 `Recovery`（任一步失败保持 `Recovery`）。新建恢复默认 `capture_enabled = false`。
- **验收**：空目录首次引导、双会话互斥、缺配置（有库/密钥/WAL）、有效配置 + 孤立 WAL（零写盘零发网）、残缺 `{}`（501 条保库、10 条不自动开启采集）、`max_entries: 10000` 触发预检、取消确认后重启仍保护、恢复提交成功同步草稿与热键。

### 2. 修改保留规则前确认，消除“0→1”误删陷阱与并发写竞态（W14、W24）

- **单串行配置提交管道与后台串行历史写队列**：
  - 引入串行配置提交协调器（带单调 `settings_commit_version`），全部设置变更按**字段增量合并到最新已提交 `Settings`**（恢复整份替换独占），杜绝后台保留提交持旧整份 `Settings` 覆盖期间的隐私开关/暂停/排除修改。
  - 建立单一后台串行历史写队列，将**单条删除、单条撤销、定时裁剪、保留规则提交与批量清理**全部移出 UI 线程：
    - 单条删除按 `id` 合并未完成重复投递，绑定 `session_epoch`，Windows 专用 `delete_with_undo_checked` 返回 `DeleteOutcome::{Deleted, AlreadyMissing}`（保留 macOS 既有 `delete_with_undo`），命中 `AlreadyMissing` 时不清空已有有效 `PendingUndo`。
    - 单条撤销入队时绑定目标 `target_undo_gen`，避免队列前序新删除导致撤销改绑错条。
- **短锁无阻塞撤销状态（[undo.rs](../src/history/undo.rs)）**：
  - 绝不跨 SQLite I/O 或 `tx.commit()` 持有 `UndoState` 锁，仅在微秒级内存切换时持锁，并提供只读原子镜像供 UI `can_undo()` 零锁查询。
  - 使用单调时钟 `expires: Instant` 替代墙钟，并在到期或 `discard_undo()` 时立即释放密文内存。
  - 恢复流程：短锁内校验未过期、未废弃且无并发恢复后取出待恢复快照并标为恢复中 → 锁外获取 `History::writer` 开启事务并插回记录 → `tx.commit()` 前再短锁复核 `discard_epoch` 未变、未超 5 秒单调窗、**保留天数上限 `entry.created_at >= age_cutoff(...)`** 与 `retention_epoch` → 满足则提交并清槽，失效则回滚并清槽；若 SQLite 发生瞬时错误提前返回，且期间未被废弃/过期，恢复槽位允许重试（兼容既有 `BEFORE INSERT` 与 macOS 撤销测试）。
  - 锁屏/会话断连/休眠监听（[session.rs](../windows/src/platform/session.rs)）触发时立即关采集门禁、递增 `session_epoch` 与 `discard_undo()`；若系统监听注册失败，关闭采集、提示异常并拒绝新撤销发布。
- **全路径策略版本化与结构化预估提交（[src/history.rs](../src/history.rs)）**：
  - `Runtime` 将 `(Retention, retention_epoch)` 置于同一短锁下原子读写。
  - 保留 macOS 既有 `History::save`/`prune`/`undo_delete` 签名，新增 Windows 专用 `save_with_policy`、`prune_with_policy`、`undo_delete_with_policy`：在获取 `History::writer` 后核验 `retention_epoch`（所有依赖保留策略的拒绝判断均在核验后执行），区分返回 `SaveOutcome::{Inserted(i64), Refreshed(i64), PolicyStale, PolicyRejected, Cancelled}`，命中 `PolicyStale` 时由采集线程按最新策略重试，不丢弃记录。
  - 新增只读 `prune_estimate(&self, retention) -> Result<PruneEstimate>`，返回候选 `ids` 及 `oversize_count`、`expired_count`、`excess_count`。凡任一保留维度收紧先确认并按分类提示（`oversize_count > 0` 明确提示可能删除最新超限单条）。
  - 后台提交协议（绝不持锁弹窗）：无锁预估并确认 → 写锁内以固定 `now_ms` 重算 `actual_plan`；若 `actual_plan.ids` 超出已确认集合则释放写锁回 UI 二次确认 → 经串行配置管道原子写 `settings.json`（失败即中止并回滚 UI） → 同一写锁按 `actual_plan.ids` 提交裁剪 → DB 提交成功后原子发布新 `(Retention, retention_epoch)` 与 `History.max_age_days`（DB 失败保留原运行时策略并报错）。
- **界面消除 `0→1` 步进陷阱与全路径回滚（[settings.rs](../windows/src/ui/settings.rs)）**：
  - 保持 JSON 中 `0 = 不限`，界面改为“限制保留条数 / 限制保留天数”开关 + 下限为 `1` 的 `NumberBox`（开启默认填 `500` 条 / `7` 天，仍走确认）。
  - 拒绝/取消/恢复/规范化均递增 `settings_revision: u64`，同步草稿（含 `file_types_input`）并用 `keyed()`/`keyed_children()` 局部重建保留控件、抑制回填二次提交。提交期间仅禁用保留控件，隐私开关可并发修改。
- **验收**：20 条开限制/手输 `1` 取消回滚、300 MiB 最新图片分类提示、放宽不限时在途大图走 `PolicyStale` 成功、确认期间新增记录触发二次确认、写盘/DB 失败零误删、后台提交同时改隐私开关不覆盖、慢撤销不阻塞 UI/锁屏、单调时钟与保留天数独立复核、双按 Delete 不误清有效撤销。

### 3. 清理覆盖全部匹配历史与零阻塞剪贴板路径（W12、W22、W28）

- **全量只读候选快照与轻量变更代际（[src/history.rs](../src/history.rs)）**：
  - 保留面板 2,000 条显示上限。新增全量只读候选快照查询（单次只读事务，不解密正文/摘要）：时间清理按闭区间查 `(id, created_at)`；来源清理全表扫 `(id, created_at, source_app)`（不带上限过滤，覆盖时钟回拨前的未来时间戳）；整库清空（含托盘与设置页）同样先取全量候选快照。
  - `History` 维护进程内逐 ID `mutation_gen`（重复复制提交后递增），候选快照记录 `(id, created_at, mutation_gen)`。
  - 新增 `delete_ids_checked(snapshot, should_proceed, expected_undo_gen)` 与 `clear_checked(snapshot, should_proceed, expected_undo_gen)`：直接获取 `self.writer`、分批（如每 128 条）复核 `should_proceed()`（锁屏/退出/取消立即回滚），仅删除 `(id, created_at, mutation_gen)` 未变的记录（`clear_checked` 仅在全表与快照一致时走全表快路径，否则按未变快照逐条删，保护确认期间新复制与重复复制）；普通取消保留有效撤销，锁屏/退出取消维持撤销已废弃，提交成功后仅在 `current_undo_gen <= expected_undo_gen` 时废弃撤销。
- **解耦 `coord`、三类清理统一撤销冻结、清理期有界暂存与快速发布路径（[runtime.rs](../windows/src/runtime.rs)、[clipboard.rs](../windows/src/platform/clipboard.rs)、[paste.rs](../windows/src/platform/paste.rs)）**：
  - 长耗时删除与 `truncate_wal` 绝不持有 `coord` 锁；将 `skip_once` 镜像至 `AtomicBool`，UI 零阻塞读取。
  - **三类清理统一准入控制**：清空历史、按时间清理、按排除来源清理（含新增规则与已有规则再次发起清理）在确认到提交/取消期间统一禁止新增单删与撤销恢复（普通取消立即解冻）。新增 `excluded_apps` 规则时，**不**递增全局 `capture_epoch` 一刀切取消无关应用的在途图片，而是对已持板快照重新核验新排除表（仅取消命中新规则的任务）。
  - **持板冻结时间戳与清理期有界 FIFO**：采集在持板读取瞬间冻结 `Capture.created_at` 并读取原始快照，后续离板图片转换不再因新复制导致 live 序列变化而丢弃；仅在清理实际执行（`clear_in_progress > 0`）期间将新采集缓冲到有界 FIFO（如 32 条 / 64 MiB），按到达顺序消费 `skip_once`，清理结束后按序排空（队列溢出给出瞬时提示）。
  - **热路径性能优化（零阻塞写板）**：
    - `CLIPBOARD_OWNER` 窗口线程初始化移至锁外，读所有者改用无锁 `AtomicIsize`。
    - PNG→DIB 转换、UTF-16 编码移出 `Runtime::writer` 与 `self_write_active` 区间；写板开板冲突时**释放 `CLIPBOARD_SECTION` 与 `Runtime::writer` 后再退避重试**，不阻塞采集读取。
    - `CloseClipboard` 后系统合成格式导致的序列复核（现有 `verified_write_sequence()`）移出 `Runtime::writer` 与 `self_write_active`（不跨休眠持 `CLIPBOARD_SECTION`），保持轻量格式/所有者核验，**不**对多 MiB 正文做二次回读 SHA-256。
  - **轻量任务取消与后台化删除后刷新**：
    - `Runtime` 维护 `cleanup_epoch: AtomicU64`，所有带来源 ID 的回放/逐项/选区/合并/OCR 任务携带 `source_ids` 与 `cancelled: Arc<AtomicBool>`，在 `forget_ids()` 与删除提交路径取消命中任务，`validate()` 核验 `cleanup_epoch` 与 `!task.cancelled`。
    - 后台删除/淘汰任务顺带返回最新 `(usage, next_expiration)`，需要全量校准的 `reconcile_history()` 也改为后台异步执行，彻底移除 UI 线程同步全库扫描；`request_details()` 记录 `details_id` 并由 `UiEvent::DetailsReady { id, token, text }` 携带，统一经 `finish_history_deletion` 失效受影响窗口、详情与悬停状态。
    - 同步迁移 `paste::Task` 移除 `Copy`（保留 `Clone`）后的调用点及 `clipboard.rs`/`runtime.rs`/`paste.rs`/`main.rs` 既有单元测试。
- **验收**：2,001/10,000 条记录时间/来源/清空（含未来时间戳、确认期新复制/重复复制保护、来源清理与清空期撤销冻结、新增排除不误杀无关在途大图、清理期连续复制图片/文本与 `skip_once` 不丢不误跳、写板重试释放 `CLIPBOARD_SECTION`、大图回放无锁编码、锁屏/退出中途回滚、后台刷新用量不卡 UI、在途 `DetailsReady` 拦截）。

### 4. 统一应用名与路径匹配（W11、W22、W26）

- 修复 [process.rs](../windows/src/platform/process.rs) `process_path()` 固定 1,024 UTF-16 缓冲：遇 `ERROR_INSUFFICIENT_BUFFER` 倍增扩容（上限 32,768），建模为 `ProcessIdentity::{Verified(FrontmostApp), NoOwner, Indeterminate}`。
- 保留首次采样所有者证据（`NoOwner | OwnerPresentUnresolved | ExternalPid(u32) | Verified(FrontmostApp)`，不将非空 HWND 的 `pid == 0` 折叠为 `NoOwner`）：首次非空外部所有者若随后销毁/退出变 `NULL`，配置排除规则时维持 `Indeterminate`（保守跳过采集 / 全局纯文本返回 `ClipboardProtected` 且不改原剪贴板），仅首次即 `NULL` 才走 `NoOwner`。
- 统一精确匹配规则：完整路径规范化精确匹配；程序名不区分大小写精确匹配文件名、去扩展名及 `APP_NAMES` 中英文别名（`code` 不匹配 `xcode.exe`）。
- 历史来源清理对完整路径精确匹配、对裸名仅匹配合法路径末段/别名或精确裸串，并在清理确认框列出本次命中的去重 `source_app` 摘要，避免误删旧版窗口标题歧义记录。
- **验收**：`Google Chrome`/`chrome.exe`/`Word`/`记事本`/>1,024 UTF-16 超长路径/不同目录同名程序/模拟权限不足/非空 HWND 查 PID 为 0 后消失保守拒绝，以及历史清理确认窗展示去重来源摘要。

### 5. 完整读取长文件路径（W11、W22、W26）

- [clipboard.rs](../windows/src/platform/clipboard.rs) 读取 `CF_HDROP` 先验句柄与总数，逐条查长度并安全分配缓冲区读取、复核长度与终止符；建模三态 `Allowed | Excluded | Indeterminate`（仅配置了文件排除规则时执行，未配置零开销）。`Indeterminate` 在采集路径按可重试读取失败保守跳过，在全局纯文本粘贴统一映射为 `PasteOutcome::ClipboardProtected` 且保持原剪贴板不变。
- 在 `load_settings()` 内存规范化与 [config.rs:379–384](../windows/src/config.rs) `excludes_file_extension()` 双向规范化 `excluded_file_types`（去空白、去前导 `.`、转小写），确保旧配置 `[".pdf", " .DOCX "]` 在采集与全局纯文本中准确生效。
- **验收**：内存 `DROPFILES` 覆盖 1,023/1,024/1,056 UTF-16 路径、多文件、中文/Emoji、末尾排除 `.pdf`、旧配置 `[".pdf", " .DOCX "]`、零项/异常 `HDROP`。

---

## 第二批（P1）　采集状态、核心可靠性、反馈与大文本性能

### 6. 统一关闭记录、暂停与跳过下一次的状态语义（W11、W20、W22）

- 状态优先级：**启动恢复保护 > 关闭记录（`!capture_enabled`） > 暂停（`paused`） > 跳过下一次（`skip_once`） > 正常记录**。
- 结合 `capture_enabled_present`：仅当配置显式含 `"capture_enabled"` 时保留其值（`capture_enabled=true` 且 `has_seen_onboarding=false` 时直接跳过矛盾的首次授权引导并持久化 `has_seen_onboarding=true`）；省略 `"capture_enabled"`（如 `{}`）强制为 `false`。
- [onboarding.rs](../windows/src/ui/onboarding.rs) 回调升级为三态 `OnboardingOutcome::{Enable, Decline, Dismissed}`，标题栏关闭（`Dismissed`）保留最新已提交 `capture_enabled`。
- `StartupGate != Ready` 或 `!capture_enabled` 时，暂停/定时暂停/跳过入口不改状态并反馈真实原因，定时暂停到期静默清空；切换 `capture_enabled` 双向清空 `skip_once` 并重置基线，从 `false` 切 `true` 同步清残留 `paused`/`pause_until_ms`；暂停态禁止新开启 `skip_once`。
- 托盘禁用不可用项（`MenuItem::disabled`），托盘提示与面板底栏反映真实优先级。
- **验收**：四类 JSON 升级、`OnboardingOutcome` 三态、关闭记录后按暂停/到期/尝试跳过再开启、托盘禁用态与底栏优先级。

### 7. 修复历史首次加载失败后重试显示空列表（W03、W08、W28）

- `Runtime` 维护单调 `history_high_water_id: AtomicI64`（`StorageReady` 时结合 `sqlite_sequence` 与 `MAX(id)` 初始化，每次 `save`/`undo` 后更新）；主程序将 `panel_max_id` 改为 `Option<i64>` 并维护独立 `sources_dirty: bool`（瞬时失败不清空已有 `self.sources`）。
- 保留开面板前短暂采集同步刷新；首次加载失败时不将 `panel_max_id` 锁定为 `0`，而是保留开面板瞬间采样的 `history_high_water_id`（首次尚未初始化时保持 `None` 由首次成功快照锁定），保证点“重试”显示上界内完整历史且不混入开面板后的新复制。
- 在 [src/history.rs](../src/history.rs) 新增单只读事务 `summaries_snapshot(limit, max_id)` 与 `search_in_snapshot(limit, max_id, refresh_sources, build_query, ...)`（保留现有接口兼容 macOS）：同一事务固定 `cutoff` 与 `bound`（`None` 时含 `sqlite_sequence`，确保删最新条重开后撤销可见）、跳过损坏摘要计满 `limit`、枚举上界内全量 `DISTINCT source_app`（突破 2,000 条显示限制），并经 Windows 共享助手 `normalize_source_candidates`（`app_name` + Unicode `.to_lowercase()` 去重）供列表与搜索解析共用。
- 若面板仍处于开面板初始加载等待态，撤销完成仅更新 `history_high_water_id` 与 `sources_dirty = true`，不提前解锁 `Ctrl+1..0`。
- **验收**：开面板前复制 B 纳入首条且开面板后复制 C 隔离、首次加载失败重试不为空且不混入新记录、删最新条重开后撤销立即可见、2,001 条含最旧完整 EXE 路径（含非 ASCII `Éditeur Pro`）多词来源搜索命中、损坏摘要跳过契约。

### 8. 修复纯文本写回剪贴板时 NUL 字符静默截断与合成文本 BOM 失真（W04、W23、W25）

- 保持 [src/transform.rs](../src/transform.rs) 不变。
- Windows 采集入库在 `Formats::read_text()` 中，对原生小端 `CF_UNICODETEXT` 以 `U+FEFF`/`U+FFFE` 开头时前置 LE BOM `[0xFF, 0xFE]`（分别记录 `native_text_len` 用于 256 KiB `LARGE_TEXT_THRESHOLD` 分类与 `stored_text_len` 用于单条预算，避免误丢 RTF）；在 [src/table.rs](../src/table.rs) 保留 `Table::parse()` 兼容 macOS，另增 `Table::parse_preserving_bom()` 统一接入 Windows 快速查看、操作菜单/合并转置与表格识别。
- `write_text()` 与富文本提取结果立即校验 `contains('\0')`，命中返回 `PasteOutcome::UnsupportedNullText`。
- [clipboard.rs](../windows/src/platform/clipboard.rs) 引入 `ReplayOrigin::{History, Synthesized, NativeClipboardUtf16}`，`prepare_content` 返回 `Result<PreparedWrite, PasteOutcome>`（所有校验早于 `EmptyClipboard()`）：`Synthesized` 直接校验并编码 UTF-16LE/ANSI（保留首字符 `U+FEFF`/`U+FFFE` 与拦截单独 `"\0"`）；`NativeClipboardUtf16` 按小端直写原生剪贴板纯文本；`History` 仅保留纯空终止符 `[0,0]` 回退并拒绝嵌入 NUL。
- [compose.rs](../windows/src/core/compose.rs) 在截断 `PREVIEW_BYTES` 之前对完整正文、自定义分隔符及完整转换结果检查 NUL，命中返回 `ComposeError::ContainsNull`；OCR 失败与合并/快速查看统一走 `paste_failure_message` 并在失败时保留 OCR 编辑文本。
- **验收**：`abc%00def`、`"\0"`、HTML `&#0;`、RTF `\u0?`、首字符 `U+FEFF`/`U+FFFE`（合成、原生全局纯文本、采集入库→摘要/快速查看/表格/转置/回放全链路，含 256 KiB + RTF 边界）、16 KiB 后 NUL、`UrlEncode` 消 NUL、OCR 含 NUL 报错、历史 `[0,0]` 混合回放回归。

### 9. 粘贴失败与降级结果的可见轻量反馈（W09、W10、W23、W26）

- 新增独立单调 `feedback_seq: u64`（早于同步检查分配，逐项粘贴每步独立领取），在 `close_panel(true)` 前保存目标显示器 `(work_area, dpi)` 快照（无目标回退光标屏）。
- 统一路由异步 `PasteOutcome`（携带 `written_sequence`）、`SequenceOutcome`（携带 `SequenceStepIntent::{ExplicitCopy, AutomaticPaste}` 区分显式复制与自动粘贴降级）、同步失败与面板关闭时的全局快捷键提示；`Pasted` 默认静默；仅未被已打开窗口内联展示时弹 HUD。
- **独立消息线程原生分层穿透 HUD（`windows/src/platform/toast.rs`）**：在独立轻量 Win32 消息泵线程中创建 `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_LAYERED` 窗口，首次显示前完成 DPI 感知离屏 ARGB 位图绘制并调用 `UpdateLayeredWindow` + `ShowWindow(SW_SHOWNOACTIVATE)`，自身挂接 `WM_TIMER` 到期自毁与 `WM_CLIPBOARDUPDATE` 序列校验（应用退出时 `WM_CLOSE` 回收；失败安全回退托盘/底栏）。
- 对“按 Ctrl+V 粘贴”手动指引维护 `toast_expected_sequence`（仅存续期间限制 `idle_interval <= 50ms`，并由 `session.rs` `WM_CLIPBOARDUPDATE` 独立唤醒 UI，非阻塞核对实时序列号），外部替换剪贴板立即撤销 HUD/底栏/托盘过期指引；进入逐项模态菜单 `TrackPopupMenuEx` 前同步隐藏 HUD 并清除托盘手动指引，返回后按实时序列决定是否恢复；`foreground_is_interactive_own()` 排除被动 HUD 与悬停窗口。
- **验收**：`feedback_seq` 排序、`SequenceStepIntent` 区分、屏幕快照、关闭采集且面板关闭下外部替换剪贴板即时撤销指引、逐项模态菜单 vs 普通托盘 `MenuFlyout` 行为，及实机第 0 帧零抢焦点/穿透与多屏/高对比度适配。

### 10. 大文本快速查看：后台低内存查找与视口局部虚拟化渲染（W07、W16、W25）

- **有界 `LatestWorker` 与紧凑 `Arc<TextDocument>`（可独立封装 `windows/src/ui/quicklook_doc.rs`）**：
  - 将 `open_quicklook()` 替换为单有界 `LatestWorker`，在读取、解密与索引/解析分块期间检查 `quicklook_token` 及时中止过期大文档任务，切条立即释放旧 `Arc`。
  - 后台构建 `Arc<TextDocument>` 与 `Arc<Option<Table>>`：有界短标题（<= 256 字符单行）；固定块长 64 行紧凑索引 `block_starts: Vec<u32>`（16 MiB 纯换行 ~1 MiB）；超过 512 字节长行建侧表与每 256 字符稀疏水平检查点。
- **全视图双模式虚拟视口（独立覆盖文本、转置输出与表格网格）**：
  - **标准模式（`logical_w <= 1_000_000 DIP && logical_h <= 1_000_000 DIP`）**：原生 `ScrollView` 内挂载视口局部过扫 `Border`（`0..2500 DIP` 局部坐标），完全保留原生滚轮、触控板与惯性。
  - **超大虚拟模式（`> 1_000_000 DIP`，如 16 MiB 纯换行、超长单行或千万列表格）**：不挂 `ScrollView`/`ScrollPresenter`，改用可聚焦纯视口 `Border` + 内部 `Canvas` + 轻量 `Border` 滚动条轨道，经 `Border::on_pointer_wheel_changed` 直接在 `f64` 逻辑坐标累加未放大步进（精确触控板逐行阅读），并支持 `PageUp`/`PageDown`/`Left`/`Right`/`Home`/`End`/`Ctrl+Home`/`Ctrl+End` 滚屏（保留 `Up`/`Down` 切条）；网格单元格、表头与指针命中全程视口局部坐标 + `f64` 偏移。
  - 两种模式共享可见行（±8 行缓冲）与有界水平切片渲染（对命中行以字节区间为锚点确保零宽前缀后命中可见）。
- **最小本地 [windows-reactor](../windows/vendor/windows-reactor) 扩展**：
  1. 补齐 `IScrollView_Vtbl::State`（`ScrollingInteractionState::{Idle, Interaction, Inertia}`），结合程序化请求目标/状态与直接滚轮/指针/按键输入计算 `ScrollViewMetrics.user_initiated: bool`；同步更新既有两项结构体字面量测试。
  2. 为 `Border` 暴露 `on_pointer_wheel_changed`（`PointerWheelEventInfo`）。
  3. 修复指针释放顺序：先派发 `PointerReleased` 再 `ReleasePointerCapture`，并为指针/取消事件携带 `pointer_id: u32`。
  4. 提供同步焦点查询（供 #19 `PreviewKeyDown` 消除快速 `Tab → Enter` 异步空窗）与 `ListView` 原生 `VerticalOffset` 变化同步回调（供 #20 消除滚轮后立刻按 `Space` 错行）。
- **后台查找、网格非阻塞化与零 UI 克隆导出**：
  - 查找（60 ms `set_local_timeout` 防抖）、表格转置、网格选区导出、大文本选区/转置复制均走后台并通过 `context.completion().complete_with(...)` 回传；表格网格加列偏移检查点与有界标签缓存。
  - **零 UI 克隆 + 发起即冻结基线**：触发选区/转置复制或粘贴瞬间，UI 线程不克隆大字符串，立即分配 `feedback_seq`、`PasteTask`（冻结剪贴板基线）与目标快照，仅传 `(Arc<TextDocument>, Range<usize>)` 或网格选区快照进后台执行。
  - 流式查找：ASCII 快路径零拷贝，非 ASCII 用 `O(query_len)` 流式大小写折叠 KMP，区分 `total_matches` 与 `indexed_matches`（上限 50,000，反向循环取模不越界）。
- **验收**：1/4/16 MiB 多行/单行 JSON/纯换行/千万列表格网格（第 `16_300_001` 与 `16_300_002` 列精准点选）、快速切多条 16 MiB 内存受控、零宽前缀命中、大选区与转置零 UI 克隆且外部复制不被覆盖、原生 `\u{FEFF}A\tB` 保真、`İ`/`ß`/`ẞ`/`K` 匹配、50,000+ 命中循环、16 MiB 查找增量内存 < 32 MiB。

### 11. 补齐纯 RTF 记录的文本提取、快速查看与合并一致性（W05、W25）

- 在 [formats.rs](../windows/src/platform/formats.rs) 新增 `RichTextExtract::{Text(String), NoText, Malformed, TooLarge}` 与 `rtf_plain_text(data, max_bytes)`：
  - 维护分组栈与 `\ucN` 跳过计数，跳过不可见目标组；解析 `\fonttbl` 字体代码页（`\fN`/`\cpgN`/`\fcharsetN`）与 `\deffN` 并在分组栈继承恢复；支持 `\upr{ansi}{\*\ud unicode}` 优先取 Unicode；跟踪 `\v`/`\deleted` 与 `\plain` 复位不输出隐藏/删除文本；安全跳过 `\binN`；按有效字体代码页→`\ansicpgN`→`1252` 经 `MultiByteToWideChar` 解码连续 `\'hh` 及 `\uN`（负码元/代理对）；限制嵌套深度与 64 MiB 输出上限（超限返回 `TooLarge` 绝不静默截断）。
- Windows `RowModel` 新增 `can_extract_text()`（`has_text() || kind == RowKind::Rich`），接入 Ctrl+K 菜单、右键纯文本粘贴、`open_transform`、`paste(text_only=true)` 与后台提取（经 `ReplayOrigin::Synthesized` 写回；原格式回放不动）。
- W25 合并预检直接读 `CheckedItem` 快照，含未确认富文本时先不关面板在后台预检，可合并文本 `< 2` 则保持面板与勾选并显示原因；快速查看对 `NoText`/`Malformed`/`TooLarge` 给清晰占位提示。
- **验收**：英文/中文 GBK/多字体 `\fcharset134` 切换/`\uN` 代理对/`\upr/\ud`/`\v`/`\deleted`/`\binN` `\pict`/畸形与超 64 MiB RTF、Ctrl+K 与右键启用态、1 文 + 1 纯图 RTF 跨搜索合并保留勾选不关面板。

---

## 第三批（P1）　安装、便携与应用内更新

### 12. Windows 更新筛选忽略不含 Windows 资产的发行版并全页防降级（W18）

- 重构 [update.rs](../windows/src/platform/update.rs)：严格区分受信任 Windows x64 ZIP 与 `Clipmini-*-windows-x64-setup.exe`（校验下载 URL 匹配 `{RELEASE_DOWNLOAD_PREFIX}{tag}/{name}` 且 `Version::parse(&tag) == Some(version)`）；跳过无 Windows x64 资产的发行版（如 macOS-only）。
- 全页扫描（移去“找到首个即 `break`”）返回 `UpdateCheckOutcome::{UpToDate, Available(ReleaseInfo), Truncated { best }, Failed { stage, message }}`（第 10 页满页不报 `UpToDate`）；最高版本无可用自动更新包或校验缺失/跨标签时绝不静默降级，引导至已校验 tag 的发布页。
- **验收**：macOS-only 遮挡、第 2 页更高版（正常与无校验均不降级）、仅 setup.exe 新版、拒绝 `x86`/`x64.zip`/跨标签校验、10 页受限、403/429 报错、draft/prerelease 跳过。

### 13. 识别安装类型，异步校验资格并拆分主程序与辅助进程校验（W18、W19）

- 拆分 [update.rs](../windows/src/platform/update.rs) 校验：
  1. `verify_install_dir_and_ancestors(install_dir)`：规范路径匹配 `%LOCALAPPDATA%\Programs\Clipmini`、目录及祖先（含 `Programs`）无重解析点/联接、与 `%LOCALAPPDATA%\Clipmini` 互不包含、含 `clipmini.exe` 与匹配 `.clipmini-install-v2`。
  2. `verify_main_process()`：仅主程序调用，校验进程位于 `install_dir` 且为 `clipmini.exe`。
  3. 辅助进程独立校验自身路径与 `staging_dir` 归属后再进入清理作用域；交换前核对目标目录版本/清单未已被第三方替换为更新版本，失败回滚前核验 `backup` 与当前目录归属（发现第三方新版保留不覆盖；若 `backup` 失配则保留原位并报错）；无论成败清理本次 `staging_dir`、尝试删除已空的 `updates` 父目录并自删除。
- 后台线程异步探测安装资格并缓存 `install_update_mode: Option<UpdateMode>`（UI 线程零同步目录哈希；实际安装前再复核）；持久化记录下载校验失败的 `failed_install`，阻止重开设置页回退 `Installable`；派生显式 `UpdateUiState`。
- **验收**：默认安装（含辅助进程升级、空 `updates` 清理、已有更高版拒绝降级、回滚）、便携/自定义目录、`Programs` 联接、跨标签校验、取消按钮、校验失败稳驻 `ManualAvailable`、打开设置页零 UI 线程目录哈希。

### 14. 去除主程序对外部 VC 运行库的依赖（W18、W19、W30）

- 在 [.cargo/config.toml](../.cargo/config.toml) 仅对 `x86_64-pc-windows-msvc` 启用 `-C target-feature=+crt-static`。
- 在 [stage.ps1](../windows/installer/stage.ps1) 增加 PE 导入表检查，扫描主程序与全部随包 DLL 直接导入表，检出未满足的外部 VC 运行库依赖立即终止打包。
- **验收**：`-Release` 构建通过、ZIP 库存测试通过、PE 导入表零外部 VC 运行库依赖；干净 Win11 实测安装/便携/更新/回滚。

### 15. 双安装路径目录隔离、卸载防误删与旧卸载器迁移（W19、W30）

- **双路径目录隔离与 Known Folder 锚定**：
  - [install.ps1](../windows/install.ps1) 与 [uninstall.ps1](../windows/uninstall.ps1) 使用 Windows Known Folder API（`[Environment]::GetFolderPath('LocalApplicationData')`）解析真实数据根目录；若 `$env:LOCALAPPDATA` 被重定向至不同物理路径，拒绝一切破坏性操作。
  - [clipmini.iss](../windows/installer/clipmini.iss)（向导页与 `PrepareToInstall`）与 `install.ps1` 均校验规范化路径与真实父目录联接，拒绝安装目录等于、位于或包含 `%LOCALAPPDATA%\Clipmini`。
- **双卸载路径跨会话拒杀与纯净白名单保护**：
  - Inno 与 PowerShell 所有破坏性安装/升级/卸载入口（含 `-KeepData`）先按 `SessionId` 枚举同账户 `clipmini` 实例，若其他 Windows 会话存在活动实例严禁跨会话 `.Kill()`，立即报错拒绝；仅停止当前会话实例。
  - `install.ps1` 注册的卸载命令默认带 `-KeepData`。显式删数据时，双卸载路径先核验 Known Folder 真实数据目录、以独占模式持锁 `.instance.lock` 至删除完成、核验目录非重解析点且无 `.clipmini-install-*`/`.exe`/`.dll` 且全条目在数据白名单（`history.db`/`-wal`/`-shm`/`history.key`/`settings.json`/`.recovery-pending`/`.prune-pending`/`.instance.lock`/`Clipmini.ico` 与非重解析点空 `updates` 目录），并在**删除第一项文件前统一预检全部现存白名单文件具备 `DELETE` 权限且非只读**（任一文件被锁立即释放句柄并保守保留全目录原文件）；确认全部删空后经 `FileDispositionInfo` 原子移除 `.instance.lock` 再删空目录，并仅在此次纯净删除成功且路径匹配时同步清理 `HKCU\Software\Clipmini\RecoveryPending`。同步更新 [test-inventory.ps1](../windows/installer/test-inventory.ps1)。
- **Inno 引擎下限、PowerShell v2 原地接管与 `ssPostInstall` 可靠收尾**：
  - `clipmini.iss` 顶部用 `#if Ver < 0x06070300` 固定最低 Inno 6.7.3，[build-installer.ps1](../windows/build-installer.ps1) 同步复核 `ISCC` 版本输出。
  - `CheckDestination(..., Upgrading=True)` 显式区分 Inno v2 升级（含 `unins000.exe/.dat`）与原生 PowerShell v2 首次接管（清单匹配、含可信摘要 `uninstall.ps1`、无 `unins000.*`、零未知文件）；`PrepareToInstall` 拒绝目标目录内带只读属性或更高版本 `unins000.exe`（遇未知残留如断电 `.tmp` 绝不通配删除，清晰提示路径由用户无损手工处理）。
  - 保留既有 `AppId`（实际卸载注册表键为 `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\{8D7E4E5A-3B4C-4F1D-9A2E-7C6B5D4E3F2A}}_is1`，注意双右花括号 `3F2A}}_is1`）。在 **`CurStepChanged(ssPostInstall)`**（维护 `FinalizationSucceeded`，`[Run]` 绑 `Check: CanLaunchPostInstall`，实现 `GetCustomSetupExitCode()` 失败返非零）顺序执行：(1) 仅在 `PsTakeover` 且旧键路径匹配 `{app}` 时退场 `uninstall.ps1`、删 `.clipmini-install-v1` 并删旧 PowerShell 卸载键（绝不在自定义目录 `Fresh` 安装时误删另一份 PowerShell 安装卸载入口）；(2) 核验落盘目标包逐项 SHA-256 与 `unins000.exe`/`unins000.dat` 存在非只读；(3) 临时文件原子替换写入 `.clipmini-install-v2`；(4) `RegWriteDWordValue` 向 `...3F2A}}_is1` 写入 `UninstallerProtected=1` 并读回验证。卸载时 `usPostUninstall` 清理该值。
  - 主程序在后台资格探测（#13）检查 `...3F2A}}_is1` 的 `UninstallerProtected=1`（及旧 `uninstall.ps1`），缺失时在「设置 → 关于」提供一次性原地升级提示与发布页链接。
- **验收**：双路径目录隔离、PowerShell 重定向 `$env:LOCALAPPDATA` 拒删、跨会话拒杀、白名单单文件被锁保守不半删、纯净卸载持锁原子删锁与清除 `RecoveryPending`、混放保留无关文件、原生 PowerShell v2 接管、自定义目录 `Fresh` 不删默认 PowerShell 卸载键、`ssPostInstall` 写入并验证 `.clipmini-install-v2` 与 `3F2A}}_is1` `UninstallerProtected=1`、关于页检出旧卸载器。

---

## 第四批（P2）　面板、搜索与快速查看交互完善

### 16. 撤销删除后立即刷新并保持快照上界一致（W03、W28）

- 复用第 2 项后台串行写队列与短锁撤销状态机、第 7 项 `panel_max_id: Option<i64>`（含 `sqlite_sequence` 上界）与 `sources_dirty`：撤销返回 `Ok(true)` 时更新 `history_high_water_id`、置 `sources_dirty = true`；面板已打开且就绪时统一按第 18 项 `has_active_query_or_filters()` 调用 `reload_rows()` 或带 `refresh_sources = true` 的同快照搜索。
- **验收**：删除最新/唯一条 → 重开面板 → 5 秒内撤销（空查询、关键词、多词来源、原文模式空输入 + 独立筛选按钮）立即可见且不混入新复制；5 秒超时、锁屏与超保留上限撤销失败。

### 17. 跨搜索保留多选状态并清晰展示不可见已选项（W08、W25）

- 多选升级为有序 `Vec<CheckedItem>`（含 `id`/`kind`/`has_text`/`summary`/`created_at`），同面板会话内切搜索/筛选不清空，第 11 项富文本预检直读该快照。
- `ListView` `DataItem` 改用稳定 `row.summary.id`；维护单调 `checked_generation`，每次提交向低级钩子发布 `PanelKeySnapshot { panel_generation, list_generation, checked_generation, rows_ready, numbered_ids, selected_id, checked_ids }`，批量按钮与钩子均冻结代际与有序 ID 快照（若执行前 `checked_generation` 变化则拒绝，绝不静默缩减集合或退回单行）；全部行级交互统一绑定 `(panel_generation, list_generation, row_id)`，过期事件丢弃。
- `start_sequence()` 前后台调用 `History::contains_all(&ids)` 核验整组存在，淘汰/删除触发 `reconcile_history()` 覆盖 `rows`、隐藏 `checked`、`sequence.ids`、`compose_entries` 与 `ocr_id` 并取消在途任务；逐项粘贴独立保存摘要与类型并实时遵守 `hide_previews`。
- 批量操作（`checked_count >= 2`）与 `can_use_rows()` 解耦，面板底栏提供独立勾选与批量校验反馈位不被“正在搜索…”遮挡；共享 `first_press(event)` `Esc` 守卫覆盖面板与快速查看（按层回退：弹层 → 查询/筛选 → 多选 → 关面板）。
- **验收**：跨搜索勾选 2 文 + 1 图及纯图 RTF 合并预检、过期行事件与 `checked_generation` 失配丢弃、淘汰取消活动序列、长按 `Esc` 逐层回退。

### 18. 搜索支持字面原文、筛选符转义与多空格保留（W08）

- [filters.rs](../windows/src/core/filters.rs) 保留现有语法并新增反斜杠转义、双引号字面短语与多空格保留，移除无条件 `trim()`，公开 `Filters::is_empty()`/`contains()`；统一 Unicode 大小写折叠 `source_eq_folded` 与词边界 `source_prefix()`（解决 `É`/`İ`/`ß` 字节长度变化切片问题）。
- 解析返回按类归组的全部区间 `FilterSpans`；`apply_filter()` 逆序移除重复区间并在删除中间标记导致 `@Google #text Chrome` 合并时自动加引号产出 `@"Google" Chrome`。
- 筛选栏提供「原文」开关（关面板重置），双向无损切换并支持 `sources_dirty == true` 时的同快照异步迁移；统一 `has_active_query_or_filters()`；原文模式空输入按 `Space` 输入前导空格；异步搜索使用不可变 `SearchRequestKey` 校验。
- **验收**：转义/引号/多空格、重复标记切换、`@Google #text Chrome` 保护、非 ASCII 多词应用名（`Éditeur Pro`）同步/异步/菜单取消/高亮一致、原文模式双向往返与空输入筛选。

### 19. 统一快速查看的复制/粘贴按钮命名与快捷键操作对象（W06、W07、W21）

- [quicklook.rs](../windows/src/ui/quicklook.rs) 主行/选区行/动态父级统一使用 `keyed_children()` 与稳定语义键；常规视图命名为「复制全部」「粘贴全部」「复制选区」「粘贴选区」，转置视图以「复制结果」「粘贴结果」为主操作、原记录为「复制原记录」「粘贴原记录」；`!input.loaded` 禁用选区。
- 按语义键 `focused_action` 跟踪焦点，并在 `PreviewKeyDown` 同步查询原生焦点语义键（消除快速 `Tab` 切到「关闭」后立刻 `Enter` 的异步空窗），内容到达插入「显示表格」不移位焦点；按钮聚焦时 `Enter`/`Space` 激活当前按钮，应用 `first_press(event)` `Esc` 守卫。
- 拖选表面按下使用同步 `RoutedCallback` 置 `pointer_drag_guard: Rc<Cell<Option<(u32, u64)>>>`（含单调 `drag_seq` 防旧排队释放误清新一轮按压），协同 Reactor 先派发 `PointerReleased` 再 `ReleasePointerCapture`；图片拖选禁用缩放，在 `PreviewKeyDown`（IME 之后、按钮放行之前）与 `CopyKey`/`PasteKey`/`Copy`/`Paste` 四入口统一复核拖选保护，严禁未释放或失捕后误贴整图。
- 焦点不在按钮且查找关闭时，`Enter` 与 `Ctrl+C` 严格对称作用于当前模式/选区；新增 `RootMsg::QuickLookPasteImage((i64, [u32; 4]))` 与 `paste::paste_image`，基于预览像素矩形调用 `crop_preview_png()` 一次裁剪并带校验回放。
- **验收**：文本/网格/转置/图片对称操作、摘要期聚焦「关闭」到达表格/图片不误贴、快速 `Tab → Enter` 聚焦「关闭」不误贴、真实 `Pressed → Moved → Released` 不因同步 `CaptureLost` 丢选区、拖选期按 `Enter`/`Space`/`Ctrl+C`/缩放均不误贴整图、4096×256 原图 / 2048×128 预览复制与粘贴逐像素一致。

### 20. 消除首次悬停 280 ms 延迟导致的空格预览错行（W06、W17、W21、W27）

- 在 [panel.rs](../windows/src/ui/panel.rs) 解耦指针当前行与 280ms/220ms 悬停视觉窗：维护同步快照 `sync_pointed_row: Rc<Cell<Option<(i64, usize, u64, u64)>>>`（含 `list_generation` 与 `scroll_generation`），行 `PointerEntered`/`Moved`/`Exited` 同步更新，Reactor 监听 `ListView` 原生 `VerticalOffset` 变化同步递增 `scroll_generation` 并立即清空快照。
- `PanelEvent::QuickLookHover` 不再依赖 `selected.is_some()`，直接携带 `(panel_generation, list_generation, sync_pointed_row_id)`，由 `RootApp` 核验代际后按顺序解析：有效同步悬停行（非隐藏预览）→ 当前键盘选中行 → 无操作。
- **验收**：280ms 内或刚 `PointerEntered` 按空格打开悬停行、`selected == None` 时悬停按空格、滚轮滚动后立刻按空格不错行、列表刷新与旧 `QuickLookHover` 同批到达丢弃、离行 220ms 内移出面板按空格改开键盘选中行、输入法与隐藏预览模式。

### 21. 长行查找命中在屏幕外时同步水平与垂直滚动定位（W07、W08、W16）

- 基于第 10 项 `Arc<TextDocument>`、全视图 `f64` 坐标与 `ScrollViewMetrics.user_initiated`：维护 `user_scroll_epoch`（每次用户滚动递增），新查找记录 `started_scroll_epoch`，仅未变时自动滚到首个命中；显式 `Next`/`Previous` 始终创建 `PendingScroll`。
- 超大虚拟模式直接更新 `f64` 逻辑偏移；标准 `ScrollView` 模式同时处理同步返回与异步回调，未就绪待首次有效视口重试，维护 `in_flight_programmatic_target`：
  1. 新命中覆盖排队旧 `ScrollTo(A)`；
  2. 在途 `ScrollTo(A)` 期间收到键盘/滚轮相对滚动时，首次从当前实际可见视口建立 `pending_user_scroll_target`，同帧连续相对增量直接累加至该目标并发绝对 `ScrollTo` 覆盖 A（防止高刷滚轮/触控板丢步或从 A 误偏移）。
  3. 真实用户滚动递增 `user_scroll_epoch` 并立即取消 `pending_find_scroll`。
- **验收**：300 字符/16 MiB 单行末尾/千万列表格右侧定位、防抖/扫描期手动滚屏不被拉回、排队 `ScrollTo(A)` 时 `PageDown`/同帧连续滚轮精准累加不丢步、快速 `Next` 回环覆盖 A、多 DPI 可见性。

### 22. 修正纯 HTML 记录转纯文本时的多余换行并补齐悬停预览摘要（W04、W05）

- [formats.rs](../windows/src/platform/formats.rs) 重构 `plain_text(data)` 为显式输出状态机（接入 `RichTextExtract` 有界上限）：移除全局 `\n\n` 压缩，区分行内流、块级换行、单元格 `\t` 与显式 `<br>`（保留 `<br><br>`）；跳过注释与 `<script>`/`<style>`/`<head>`（含 `</script >`），正确处理引号属性内 `>` 与未闭合标签；文本节点实体仅解码一次。
- 扩展 `UiEvent::HoverReady` 携带 `HoverPayload::{Image(Option<Thumbnail>), Text(Option<String>)}`：纯 HTML/RTF 初始 `summary.is_empty()` 时异步提取摘要，返回校验后同步更新 `summary`/`loaded`/`excerpt` 并重算 `hover_text_metrics()`、`hover_geometry()` 与 `hover_indicator_side()`。
- **验收**：`A<b>B</b>C` → `ABC`、`<p>` 分行、`<br><br>` 空行、表格 `\t`、`&lt;b&gt;`/`&amp;lt;`、`</script >`、属性含 `>`、纯 HTML/RTF 多行悬停异步尺寸/位置重算与快速划过取消。

---

## 验证与交付

```powershell
$ErrorActionPreference = 'Stop'
cargo test --locked --lib --features bundled-sqlite; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo test --locked --manifest-path windows/Cargo.toml --bin clipmini; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
powershell -NoProfile -ExecutionPolicy Bypass -File .\windows\installer\test-inventory.ps1; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$out = Join-Path ([IO.Path]::GetTempPath()) ("clipmini-qa-" + [guid]::NewGuid())
powershell -NoProfile -ExecutionPolicy Bypass -File .\windows\build-installer.ps1 -OutputDir $out; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$env:CLIPMINI_TEST_ZIP = (Get-ChildItem -LiteralPath $out -Filter '*-windows-x64.zip').FullName
cargo test --locked --manifest-path windows/Cargo.toml --bin clipmini packaged_windows_zip_matches_the_application_inventory -- --ignored; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
```

- 凡改动共享核心（`src/history.rs`、`src/history/undo.rs`、`src/table.rs`），发布前须在 macOS CI 通过全量 `cargo test --locked`。
- 发布前用 `-Release` 产物复核 `Clipmini-build.json` 与 PE 导入表，并在干净 Windows 11 x64 环境实测安装/卸载/应用内更新/原生分层 HUD 穿透与触控板滚屏，记录至 [验收记录](DELIVERY.md)。
