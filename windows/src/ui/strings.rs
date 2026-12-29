//! Built-in English/Simplified Chinese strings.

use clipmini::{EntryKind, SaveMode, history::PruneEstimate};

use crate::config::{Shortcut, ShortcutSettings, display_hotkey};
use crate::core::{compose::ComposeError, filters::normalize_source_candidates};
use crate::platform::{
    formats::RichTextExtract, paste::PasteOutcome, storage::HistoryOpenErrorKind,
    update::UpdateUiState,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Strings {
    zh: bool,
}

impl Strings {
    pub fn new(zh: bool) -> Self {
        Self { zh }
    }

    pub fn t(&self, zh: &'static str, en: &'static str) -> &'static str {
        if self.zh { zh } else { en }
    }

    pub fn zh(&self) -> bool {
        self.zh
    }

    pub fn mode_label(&self, mode: SaveMode, kind: EntryKind) -> String {
        match mode {
            SaveMode::TableText => self.t("表格文本", "Table text"),
            SaveMode::TextOnly => self.t("仅文本", "Text only"),
            SaveMode::Standard => match kind {
                EntryKind::RichText => self.t("富文本", "Rich text"),
                EntryKind::Text => self.t("文本", "Text"),
                EntryKind::Image => self.t("图片", "Image"),
            },
        }
        .to_owned()
    }

    pub fn source_unknown(&self) -> &'static str {
        self.t("未知来源", "Unknown source")
    }

    pub fn select_entry(&self, number: usize, description: &str) -> String {
        if self.zh {
            format!("选择第 {number} 条：{description}")
        } else {
            format!("Select entry {number}: {description}")
        }
    }

    pub fn now(&self) -> &'static str {
        self.t("刚刚", "just now")
    }

    pub fn minutes_ago(&self, minutes: i64) -> String {
        if self.zh {
            format!("{minutes} 分钟前")
        } else if minutes == 1 {
            "1 minute ago".to_owned()
        } else {
            format!("{minutes} minutes ago")
        }
    }

    pub fn hours_ago(&self, hours: i64) -> String {
        if self.zh {
            format!("{hours} 小时前")
        } else if hours == 1 {
            "1 hour ago".to_owned()
        } else {
            format!("{hours} hours ago")
        }
    }

    pub fn search_placeholder(&self) -> &'static str {
        self.t("搜索历史", "Search history")
    }

    pub fn searching(&self) -> &'static str {
        self.t("正在搜索…", "Searching…")
    }

    pub fn search_failed(&self) -> &'static str {
        self.t("搜索历史失败", "Couldn't search history")
    }

    pub fn retry(&self) -> &'static str {
        self.t("重试", "Retry")
    }

    pub fn no_search_matches(&self) -> &'static str {
        self.t("没有匹配结果", "No matches")
    }

    pub fn empty_history(&self) -> &'static str {
        self.t("暂无复制记录", "No entries yet")
    }

    pub fn paused(&self) -> &'static str {
        self.t("已暂停记录", "Recording paused")
    }

    pub fn resumed(&self) -> &'static str {
        self.t("已恢复记录", "Recording resumed")
    }

    pub fn paused_until(&self, time: &str) -> String {
        if self.zh {
            format!("暂停至 {time}")
        } else {
            format!("Paused until {time}")
        }
    }

    pub fn storage_unavailable(&self) -> &'static str {
        self.t("历史存储不可用", "History storage is unavailable")
    }

    pub fn retry_history(&self) -> &'static str {
        self.t("重试打开历史库", "Retry opening history")
    }

    pub fn storage_error_kind(&self, kind: HistoryOpenErrorKind) -> &'static str {
        use HistoryOpenErrorKind::*;
        match kind {
            Worker => self.t("无法启动加载任务", "Could not start the loader"),
            DataDirectory => self.t("无法访问数据目录", "Data directory unavailable"),
            IncompleteStorage => self.t(
                "历史文件不完整或无法读取。请先备份数据目录，检查访问权限，并从同一备份恢复 history.db、密钥和 WAL 文件后重新检测。重建历史库会丢失原有记录。",
                "History files are incomplete or unreadable. Back up the data folder, check permissions and restore history.db, the key and WAL from the same backup, then check again. Rebuilding discards existing history.",
            ),
            KeyMissing => self.t("缺少历史密钥文件", "History key file missing"),
            KeyInvalid => self.t("历史密钥文件损坏", "Invalid history key file"),
            KeyAccess => self.t("无法访问历史密钥文件", "Cannot access history key file"),
            KeyCreation => self.t("无法创建历史密钥", "Cannot create history key"),
            KeyDecryption => self.t("当前用户无法解密历史密钥", "This user cannot decrypt the history key"),
            Database => self.t("数据库初始化失败", "Database initialization failed"),
        }
    }

    pub fn storage_error(&self, error: crate::platform::storage::HistoryOpenError) -> String {
        use crate::platform::storage::HistoryOpenError::*;
        // Database diagnostics may include paths or data. Show only known
        // categories and numeric codes in the tray and settings.
        let kind = error.kind();
        let detail = match error {
            KeyAccess(code) => return format!("{} · {code:?}", self.storage_error_kind(kind)),
            _ if kind == HistoryOpenErrorKind::IncompleteStorage => self.storage_error_kind(kind),
            Database(clipmini::Error::Io(err)) => {
                return format!("{} · {:?}", self.storage_unavailable(), err.kind());
            }
            Database(clipmini::Error::Sqlite(err)) => {
                if let Some(code) = err.sqlite_error() {
                    return format!(
                        "{} · SQLite {}",
                        self.storage_unavailable(),
                        code.extended_code
                    );
                }
                self.t("数据库读取失败", "Database read failed")
            }
            Database(clipmini::Error::UnsupportedSchemaVersion { found }) => {
                return format!(
                    "{} · {found}",
                    self.t("不支持的历史库版本", "Unsupported history version")
                );
            }
            Database(clipmini::Error::Decryption) => {
                self.t("密钥不匹配或数据损坏", "Wrong key or damaged history")
            }
            Database(clipmini::Error::ForeignDatabase) => {
                self.t("历史库格式不正确", "Invalid history database format")
            }
            Database(clipmini::Error::Corrupt(_)) => {
                self.t("历史库损坏", "History database damaged")
            }
            _ => self.storage_error_kind(kind),
        };
        format!(
            "{} · {detail}",
            self.t("无法打开历史库", "Cannot open history")
        )
    }

    pub fn recovery_missing(&self) -> &'static str {
        self.t("找不到 settings.json，排除规则可能已丢失。请恢复备份或检查隐私设置后再保存。", "settings.json is missing. Exclusion rules may have been lost. Restore a backup or review Privacy before saving.")
    }

    pub fn recovery_damaged(&self) -> &'static str {
        self.t("无法读取 settings.json，排除规则可能已丢失。保存当前设置将覆盖原文件。", "Cannot read settings.json. Exclusions may have been lost. Saving the current settings replaces the file.")
    }

    pub fn recovery_retention(&self) -> &'static str {
        self.t("保留规则缺失或超出范围。请检查修正后的限制，保存后可能会删除历史记录。", "Retention limits are missing or out of range. Review the adjusted limits. Saving may delete history.")
    }

    pub fn recovery_protected(&self) -> &'static str {
        self.t(
            "恢复保护中，记录和更新检查已停用",
            "Recovery protection is active. Recording and update checks are disabled.",
        )
    }

    pub fn reload_settings(&self) -> &'static str {
        self.t("重新读取设置", "Reload settings")
    }
    pub fn save_current(&self) -> &'static str {
        self.t("保存当前设置", "Save current settings")
    }
    pub fn open_data_dir(&self) -> &'static str {
        self.t("打开数据目录", "Open data folder")
    }
    pub fn recheck_storage(&self) -> &'static str {
        self.t("重新检测", "Check again")
    }
    pub fn rebuild_history(&self) -> &'static str {
        self.t("重建历史库…", "Rebuild history…")
    }
    pub fn rebuild_warning(&self) -> &'static str {
        self.t(
            "确认已备份数据目录？重建后无法撤销，原有历史记录将丢失。",
            "Have you backed up the data folder? Rebuilding permanently discards existing history.",
        )
    }

    pub fn limit_entries(&self) -> &'static str {
        self.t("限制保留条数", "Limit entries")
    }
    pub fn limit_days(&self) -> &'static str {
        self.t("限制保留天数", "Limit days kept")
    }

    pub fn retention_confirmation(&self, plan: &PruneEstimate) -> String {
        let mut lines = vec![if self.zh {
            format!("保存后将删除 {} 条记录，无法撤销。", plan.total())
        } else {
            format!("Saving will permanently delete {} entries.", plan.total())
        }];
        for (n, label) in [
            (
                plan.oversize_count,
                self.t(
                    "单条超限（可能包含最新记录）",
                    "Oversized items (may include the newest entry)",
                ),
            ),
            (plan.expired_count, self.t("已过期", "Expired")),
            (
                plan.excess_count,
                self.t("超出条数或总容量", "Over the count or storage limit"),
            ),
        ] {
            if n > 0 {
                lines.push(format!("{label} · {n}"));
            }
        }
        lines.join("\n")
    }

    pub fn recording_disabled(&self) -> &'static str {
        self.t(
            "记录已关闭，请先在设置中启用记录",
            "Recording is off. Enable it in Settings first.",
        )
    }

    pub fn skip_while_paused(&self) -> &'static str {
        self.t(
            "记录已暂停，恢复后才能跳过下一次复制",
            "Recording is paused. Resume before skipping the next copy.",
        )
    }

    pub fn session_listener_failed(&self) -> &'static str {
        self.t(
            "无法监听会话状态，已停止记录并禁用撤销。请重启应用。",
            "Session monitoring failed. Recording and undo are disabled. Restart the app.",
        )
    }

    pub fn cleanup_queue_overflow(&self) -> &'static str {
        self.t(
            "清理期间复制过于频繁，部分内容未记录",
            "Some copies were skipped because the queue filled during cleanup.",
        )
    }

    pub fn cleanup_sources(&self, names: &[String], count: usize) -> String {
        let names = normalize_source_candidates(names);
        let n = names.len();
        let sample = names
            .iter()
            .take(3)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(self.t("、", ", "));
        let more = if n > 3 { "…" } else { "" };
        if self.zh {
            format!("将清理来自 {n} 个来源的 {count} 条记录（{sample}{more}）")
        } else {
            format!("Remove {count} entries from {n} sources ({sample}{more})")
        }
    }

    pub fn history_error(&self) -> &'static str {
        self.t("历史操作失败", "History operation failed")
    }

    pub fn capture_too_large(&self) -> &'static str {
        self.t(
            "剪贴板内容超过大小限制，未保存到历史",
            "Clipboard item exceeds the size limit and was not saved",
        )
    }

    pub fn capture_read_failed(&self) -> &'static str {
        self.t("读取剪贴板失败，未保存", "Couldn't read the clipboard")
    }

    pub fn capture_save_failed(&self) -> &'static str {
        self.t("保存剪贴板记录失败", "Couldn't save the clipboard item")
    }

    pub fn reading_slow(&self) -> &'static str {
        self.t("正在读取…", "Reading…")
    }

    pub fn copied(&self) -> &'static str {
        self.t("已复制", "Copied")
    }

    pub fn copy_failed(&self) -> &'static str {
        self.t("复制失败，请重试。", "Could not copy. Try again.")
    }

    pub fn clipboard_no_text(&self) -> &'static str {
        self.t("剪贴板中没有可用的纯文本", "Clipboard has no plain text")
    }

    pub fn target_excluded(&self) -> &'static str {
        self.t(
            "目标应用已排除，未粘贴",
            "Target app is excluded. Nothing pasted.",
        )
    }

    pub fn clipboard_protected(&self) -> &'static str {
        self.t(
            "剪贴板内容受隐私保护或已排除，未粘贴",
            "Clipboard content is protected or excluded. Nothing pasted.",
        )
    }

    pub fn paste_copied(&self) -> &'static str {
        self.t("已复制，按 Ctrl+V 粘贴", "Copied. Press Ctrl+V to paste")
    }

    pub fn paste_no_text(&self) -> &'static str {
        self.t("这条记录没有纯文本", "This entry has no plain text")
    }

    pub fn paste_target_changed(&self) -> &'static str {
        self.t("目标窗口已改变", "The target window changed")
    }

    pub fn paste_target_exited(&self) -> &'static str {
        self.t("目标应用已退出", "The target app exited")
    }

    pub fn paste_clipboard_changed(&self) -> &'static str {
        self.t("剪贴板已被其他操作改变", "The clipboard changed")
    }

    pub fn paste_modifiers_held(&self) -> &'static str {
        self.t("请先松开快捷键", "Release the shortcut keys first")
    }

    pub fn paste_stale(&self) -> &'static str {
        self.t("记录已失效", "The entry is no longer available")
    }

    pub fn paste_requires_elevation(&self) -> &'static str {
        self.t(
            "已复制。目标窗口以管理员权限运行，请按 Ctrl+V 粘贴",
            "Copied. The target runs elevated; press Ctrl+V to paste",
        )
    }

    pub fn hotkey_inactive(&self) -> &'static str {
        self.t("注册失败，未生效", "Registration failed, not active")
    }

    pub fn hotkey_unavailable(&self, display: &str) -> String {
        if self.zh {
            format!("{display} 已被占用，请在设置中更换")
        } else {
            format!("{display} is unavailable. Choose another in Settings")
        }
    }

    pub fn settings_with_update(&self, version: &str) -> String {
        if self.zh {
            format!("设置…（新版本 v{version}）")
        } else {
            format!("Settings… (New v{version})")
        }
    }

    pub fn update_available(&self, version: &str) -> String {
        if self.zh {
            format!("新版本 v{version} 可用")
        } else {
            format!("Version v{version} is available")
        }
    }

    pub fn unsupported_null_text(&self) -> &'static str {
        ComposeError::ContainsNull.message(self.zh)
    }

    pub fn rich_text_failure(&self, result: &RichTextExtract) -> Option<&'static str> {
        Some(match result {
            RichTextExtract::Text(text) if text.contains('\0') => self.unsupported_null_text(),
            RichTextExtract::Text(_) => return None,
            RichTextExtract::NoText => ComposeError::NoExtractableText.message(self.zh),
            RichTextExtract::Malformed => self.t(
                "富文本格式损坏，无法提取文字",
                "Malformed rich text. Text extraction failed.",
            ),
            RichTextExtract::TooLarge => self.t(
                "提取的文本超过 64 MiB 上限",
                "Extracted text exceeds the 64 MiB limit.",
            ),
        })
    }

    pub fn is_text_failure(&self, text: &str) -> bool {
        text == self.unsupported_null_text()
            || [
                RichTextExtract::NoText,
                RichTextExtract::Malformed,
                RichTextExtract::TooLarge,
            ]
            .iter()
            .any(|result| self.rich_text_failure(result) == Some(text))
    }

    pub fn compose_error(&self, error: ComposeError) -> &'static str {
        match error {
            ComposeError::Transform(clipmini::transform::INVALID_TABLE) => self.invalid_table(),
            _ => error.message(self.zh),
        }
    }

    pub fn paste_failed(&self) -> &'static str {
        self.t("粘贴失败", "Paste failed")
    }

    pub fn deleted(&self) -> &'static str {
        self.t("已删除", "Deleted")
    }

    pub fn history_cleared(&self) -> &'static str {
        self.t("历史已清空", "History cleared")
    }

    pub fn clear_title(&self) -> &'static str {
        self.t("清空历史？", "Clear history?")
    }

    pub fn clear_message(&self) -> &'static str {
        self.t("删除后无法恢复。", "This cannot be undone.")
    }

    pub fn cancel(&self) -> &'static str {
        self.t("取消", "Cancel")
    }

    pub fn delete(&self) -> &'static str {
        self.t("删除", "Delete")
    }

    pub fn settings(&self) -> &'static str {
        self.t("设置…", "Settings…")
    }

    pub fn open_history(&self) -> &'static str {
        self.t("打开历史", "Open History")
    }

    pub fn pause(&self) -> &'static str {
        self.t("暂停记录", "Pause Recording")
    }

    pub fn resume(&self) -> &'static str {
        self.t("恢复记录", "Resume Recording")
    }

    pub fn pause_for(&self, minutes: u64) -> String {
        if self.zh {
            format!("暂停 {minutes} 分钟")
        } else if minutes == 1 {
            "Pause for 1 minute".to_owned()
        } else {
            format!("Pause for {minutes} minutes")
        }
    }

    pub fn skip_next(&self) -> &'static str {
        self.t("跳过下一次复制", "Skip Next Copy")
    }

    pub fn skip_armed(&self) -> &'static str {
        self.t("将跳过下次复制", "Skipping the next copy")
    }

    pub fn skip_canceled(&self) -> &'static str {
        self.t("已取消跳过", "Skip canceled")
    }

    pub fn clear_hour(&self) -> &'static str {
        self.t("清理最近一小时…", "Clear Last Hour…")
    }

    pub fn clear_today(&self) -> &'static str {
        self.t("清理今天…", "Clear Today…")
    }

    pub fn clear_all(&self) -> &'static str {
        self.t("清空全部历史…", "Clear All History…")
    }

    pub fn quit(&self) -> &'static str {
        self.t("退出 Clipmini", "Quit Clipmini")
    }

    pub fn footer(&self, space_preview: bool, preview_open: bool) -> &'static str {
        if preview_open {
            self.t(
                "Space / Esc 返回 · ↑↓ 切换记录 · Enter 粘贴 · Ctrl+K 操作",
                "Space / Esc return · ↑↓ switch entry · Enter paste · Ctrl+K actions",
            )
        } else if space_preview {
            self.t(
                "Space 预览 · Enter 粘贴 · Ctrl+K 操作 · Ctrl+F 筛选 · Esc 关闭",
                "Space preview · Enter paste · Ctrl+K actions · Ctrl+F filters · Esc close",
            )
        } else {
            self.t(
                "Ctrl+Y 预览 · Enter 粘贴 · Ctrl+K 操作 · Ctrl+F 筛选 · Esc 关闭",
                "Ctrl+Y preview · Enter paste · Ctrl+K actions · Ctrl+F filters · Esc close",
            )
        }
    }

    pub fn merge_selected(&self) -> &'static str {
        self.t("合并…", "Merge…")
    }

    pub fn select_items_first(&self) -> &'static str {
        self.t("先勾选要处理的项目", "Select items first")
    }

    pub fn usage_summary(&self, entries: usize, bytes: u64) -> String {
        let mib = bytes as f64 / (1024.0 * 1024.0);
        if self.zh {
            format!("已保存 {entries} 条，占用 {mib:.1} MiB")
        } else {
            format!("{entries} entries, {mib:.1} MiB stored")
        }
    }

    pub fn checking_updates(&self) -> &'static str {
        self.t("正在检查更新…", "Checking for updates…")
    }

    pub fn update_state(&self, state: UpdateUiState) -> &'static str {
        use UpdateUiState::*;
        match state {
            Idle => self.t("尚未检查更新", "Not checked yet"),
            Checking => self.checking_updates(),
            Probing => self.t("正在检查安装位置…", "Checking installation…"),
            UpToDate => self.t("已是最新版本", "Up to date"),
            Installable => self.t("有可安装的新版本", "An update is available"),
            ManualAvailable => self.t(
                "请前往发布页手动更新",
                "Update manually from the release page.",
            ),
            Downloading => self.t("正在下载更新…", "Downloading update…"),
            Installing => self.t("正在安装更新…", "Installing update…"),
            Truncated => self.t(
                "已达到检查页数上限，无法确认最新版本。请查看发布页。",
                "Release scan limit reached. Check the releases page for the latest version.",
            ),
            Failed => self.t(
                "更新检查失败，请稍后重试",
                "Update check failed. Try again later.",
            ),
        }
    }

    pub fn verification_failed(&self) -> &'static str {
        self.t("更新包校验失败，已停止自动安装。请前往发布页手动更新。", "Package verification failed. Automatic installation stopped. Update manually from the release page.")
    }

    pub fn legacy_uninstaller(&self) -> &'static str {
        self.t("检测到旧版卸载器。请下载新版 Windows 安装程序，在原目录升级一次，以保护卸载时的数据。", "An older uninstaller was detected. Run the latest Windows installer once in the same folder to protect your data during uninstall.")
    }

    pub fn legacy_uninstaller_auto(&self) -> &'static str {
        self.t(
            "检测到旧版卸载器。点击“升级卸载器”即可自动原地升级，以保护卸载时的数据。",
            "An older uninstaller was detected. Click Upgrade uninstaller to upgrade it in place and protect your data during uninstall.",
        )
    }

    pub fn legacy_uninstaller_with_update(&self) -> &'static str {
        self.t(
            "检测到旧版卸载器。下载并安装此更新时将自动升级卸载器，以保护卸载时的数据。",
            "An older uninstaller was detected. Downloading and installing this update will automatically upgrade it to protect your data during uninstall.",
        )
    }

    pub fn upgrade_uninstaller(&self) -> &'static str {
        self.t("升级卸载器", "Upgrade uninstaller")
    }

    pub fn release_page(&self) -> &'static str {
        self.t("打开发布页", "Open releases")
    }
    pub fn literal_search(&self) -> &'static str {
        self.t("原文", "Literal")
    }
    pub fn literal_hint(&self) -> &'static str {
        self.t(
            "按原文搜索，保留空格，@ 和 # 不作为筛选符",
            "Match spaces, @ and # literally without interpreting filters.",
        )
    }

    pub fn checked_count(&self, total: usize, hidden: usize) -> String {
        match (self.zh, hidden) {
            (true, 0) => format!("已选 {total} 项"),
            (true, _) => format!("已选 {total} 项（隐藏 {hidden} 项）"),
            (false, 0) => format!("{total} selected"),
            (false, _) => format!("{total} selected ({hidden} hidden)"),
        }
    }

    pub fn selection_changed(&self) -> &'static str {
        self.t(
            "所选列表已变更，请重新选择后再试",
            "The selection changed. Review it and try again.",
        )
    }

    pub fn merge_too_few(&self) -> &'static str {
        self.t(
            "至少需要两条可提取文字的记录才能合并",
            "Select at least two items with extractable text to merge.",
        )
    }

    pub fn filters(&self) -> &'static str {
        self.t("筛选", "Filters")
    }

    pub fn shortcut_label(&self, action: Shortcut) -> &'static str {
        match action {
            Shortcut::Panel => self.open_history(),
            Shortcut::Pause => self.t("暂停或恢复记录", "Pause or resume"),
            Shortcut::PastePlain => self.t("粘贴纯文本", "Paste plain text"),
        }
    }

    pub fn shortcut_value(&self, shortcuts: &ShortcutSettings, action: Shortcut) -> String {
        shortcuts
            .get(action)
            .map(display_hotkey)
            .unwrap_or_else(|| self.t("未绑定", "Unassigned").to_owned())
    }

    pub fn shortcut_help(&self) -> &'static str {
        self.t("快捷键帮助", "Keyboard shortcuts")
    }

    pub fn shortcut_number(&self, index: usize) -> Option<String> {
        if index < 9 {
            Some(format!("Ctrl+{}", index + 1))
        } else if index == 9 {
            Some("Ctrl+0".to_owned())
        } else {
            None
        }
    }

    pub fn paste_sequence(&self) -> &'static str {
        self.t("逐项粘贴", "Sequential Paste")
    }

    pub fn actions(&self) -> &'static str {
        self.t("操作", "Actions")
    }

    pub fn preview(&self) -> &'static str {
        self.t("预览", "Preview")
    }

    pub fn close(&self) -> &'static str {
        self.t("关闭", "Close")
    }

    pub fn paste(&self) -> &'static str {
        self.t("粘贴", "Paste")
    }

    pub fn paste_plain(&self) -> &'static str {
        self.t("纯文本粘贴", "Paste as Plain Text")
    }

    pub fn copy(&self) -> &'static str {
        self.t("复制", "Copy")
    }

    pub fn entry_details(&self) -> &'static str {
        self.t("记录详情", "Entry Details")
    }

    pub fn select_multiple(&self) -> &'static str {
        self.t("多选…", "Select Multiple…")
    }

    pub fn cancel_multi(&self) -> &'static str {
        self.t("取消多选", "Cancel Selection")
    }

    pub fn exclude_app(&self) -> &'static str {
        self.t("排除此应用…", "Exclude This App…")
    }

    pub fn excluded_app(&self, name: &str) -> String {
        if self.zh {
            format!("已排除 {name}")
        } else {
            format!("Excluded {name}")
        }
    }

    pub fn transform_text(&self) -> &'static str {
        self.t("转换文本", "Transform Text")
    }

    pub fn invalid_table(&self) -> &'static str {
        self.t(
            "请使用每行列数相同的 CSV 或 TSV 表格",
            "Use CSV or TSV with the same number of columns in every row",
        )
    }

    pub fn no_transform_text(&self) -> &'static str {
        self.t(
            "这条记录没有可转换的文本",
            "This entry has no text to transform",
        )
    }

    pub fn hover_text_note(&self) -> &'static str {
        self.t("文本摘录", "Text excerpt")
    }

    pub fn hover_image_note(&self) -> &'static str {
        self.t("图片预览", "Image preview")
    }

    pub fn hover_text_title(&self) -> &'static str {
        self.t("文本预览", "Text preview")
    }

    pub fn hover_rich_title(&self) -> &'static str {
        self.t("富文本预览", "Rich text preview")
    }

    pub fn hover_table_title(&self) -> &'static str {
        self.t("表格预览", "Table preview")
    }

    pub fn hover_no_text(&self) -> &'static str {
        self.t("暂无文本预览", "No text preview")
    }

    pub fn hover_no_image(&self) -> &'static str {
        self.t("暂无图片预览", "No image preview")
    }

    pub fn hover_loading(&self) -> &'static str {
        self.t("正在读取…", "Loading…")
    }
}

/// Use the original result before a clipboard write can discard extraction details.
pub trait PasteFeedback {
    fn failure_message(self, strings: Strings) -> Option<&'static str>;
}

impl PasteFeedback for PasteOutcome {
    fn failure_message(self, strings: Strings) -> Option<&'static str> {
        Some(match self {
            Self::Pasted | Self::Copied | Self::CopiedElevation => return None,
            Self::CancelStale => strings.paste_stale(),
            Self::CancelClipboardChanged => strings.paste_clipboard_changed(),
            Self::CancelTargetChanged => strings.paste_target_changed(),
            Self::CancelTargetExited => strings.paste_target_exited(),
            Self::NoClipboardText => strings.clipboard_no_text(),
            Self::TargetExcluded => strings.target_excluded(),
            Self::ClipboardProtected => strings.clipboard_protected(),
            Self::UnsupportedNullText => strings.unsupported_null_text(),
            Self::Failed => strings.paste_failed(),
        })
    }
}

impl PasteFeedback for &RichTextExtract {
    fn failure_message(self, strings: Strings) -> Option<&'static str> {
        strings.rich_text_failure(self)
    }
}

impl PasteFeedback for ComposeError {
    fn failure_message(self, strings: Strings) -> Option<&'static str> {
        Some(strings.compose_error(self))
    }
}

pub fn paste_failure_message(strings: Strings, result: impl PasteFeedback) -> Option<&'static str> {
    result.failure_message(strings)
}

pub fn is_paste_message(strings: Strings, text: &str) -> bool {
    strings.is_text_failure(text)
        || [
            strings.paste_failed(),
            strings.copy_failed(),
            strings.paste_no_text(),
            strings.clipboard_no_text(),
            strings.clipboard_protected(),
            strings.target_excluded(),
            strings.paste_copied(),
            strings.paste_requires_elevation(),
            strings.paste_stale(),
            strings.paste_clipboard_changed(),
            strings.paste_target_changed(),
            strings.paste_target_exited(),
            strings.paste_modifiers_held(),
        ]
        .contains(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_failure_categories_are_distinct_in_both_languages() {
        for zh in [false, true] {
            let strings = Strings::new(zh);
            let errors = [
                RichTextExtract::NoText,
                RichTextExtract::Malformed,
                RichTextExtract::TooLarge,
                RichTextExtract::Text(String::from("x\0y")),
            ];
            let messages = errors
                .each_ref()
                .map(|error| paste_failure_message(strings, error).unwrap());
            assert_eq!(std::collections::HashSet::from(messages).len(), 4);
            assert!(
                messages
                    .iter()
                    .all(|message| is_paste_message(strings, message))
            );
            assert_eq!(
                messages[0],
                paste_failure_message(strings, ComposeError::NoExtractableText).unwrap()
            );
            assert_eq!(
                messages[3],
                paste_failure_message(strings, ComposeError::ContainsNull).unwrap()
            );
            assert_eq!(
                Some(messages[3]),
                paste_failure_message(strings, PasteOutcome::UnsupportedNullText)
            );
        }
    }

    #[test]
    fn retention_warning_only_mentions_newest_for_oversized_entries() {
        let mut estimate = PruneEstimate {
            ids: vec![7, 8, 9],
            oversize_count: 1,
            expired_count: 1,
            excess_count: 1,
        };
        let strings = Strings::new(false);
        let text = strings.retention_confirmation(&estimate);
        assert!(
            text.contains("newest") && text.contains("Expired") && text.contains("storage limit")
        );
        estimate.oversize_count = 0;
        assert!(!strings.retention_confirmation(&estimate).contains("newest"));
    }

    #[test]
    fn cleanup_counts_distinct_source_names_after_unicode_folding() {
        let names = ["Straße.exe", "STRASSE.exe", "Web.exe"].map(String::from);
        let summary = Strings::new(false).cleanup_sources(&names, 9);
        assert!(summary.contains("9 entries from 2 sources"));
    }

    #[test]
    fn update_available_is_distinct_from_tray_settings_label() {
        for zh in [false, true] {
            let strings = Strings::new(zh);
            let status = strings.update_available("1.2.3");
            assert!(status.contains("v1.2.3"));
            assert_ne!(status, strings.settings_with_update("1.2.3"));
        }
    }
}
