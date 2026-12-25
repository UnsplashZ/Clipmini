//! Small built-in English/Simplified Chinese string table. System language
//! choice is read once at launch; all UI uses these strings.

use clipmini::{EntryKind, SaveMode};

use crate::config::{
    ClipboardAccess, StorageFailure, MAX_ENTRY_MAX_MIB, MAX_ENTRY_MIN_MIB, RETENTION_MAX_DAYS,
    RETENTION_MAX_ENTRIES, RETENTION_MIN_DAYS, RETENTION_MIN_ENTRIES,
};

#[derive(Clone, Copy)]
pub struct Strings {
    zh: bool,
}

impl Strings {
    pub fn new(zh: bool) -> Self {
        Self { zh }
    }

    pub fn t(&self, zh: &'static str, en: &'static str) -> &'static str {
        if self.zh {
            zh
        } else {
            en
        }
    }

    pub fn zh(&self) -> bool {
        self.zh
    }

    pub fn mode_label(&self, mode: SaveMode, kind: EntryKind) -> String {
        let label = match mode {
            SaveMode::TableText => self.t("表格文本", "Table text"),
            SaveMode::TextOnly => self.t("仅文本", "Text only"),
            SaveMode::Standard => match kind {
                EntryKind::RichText => self.t("富文本", "Rich text"),
                EntryKind::Text => self.t("文本", "Text"),
                EntryKind::Image => self.t("图片", "Image"),
            },
        };
        label.to_owned()
    }

    pub fn source_unknown(&self) -> &'static str {
        self.t("未知来源", "Unknown source")
    }

    pub fn now(&self) -> &'static str {
        self.t("刚刚", "just now")
    }

    pub fn minutes_ago(&self, minutes: u64) -> String {
        if self.zh {
            format!("{minutes} 分钟前")
        } else if minutes == 1 {
            "1 minute ago".to_owned()
        } else {
            format!("{minutes} minutes ago")
        }
    }

    pub fn hours_ago(&self, hours: u64) -> String {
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

    pub fn no_search_matches(&self) -> &'static str {
        self.t("没有匹配结果", "No matches")
    }

    pub fn search_failed(&self) -> &'static str {
        self.t(
            "搜索失败，按回车重试",
            "Search failed. Press Return to retry",
        )
    }

    pub fn clipboard_access_label(&self, access: ClipboardAccess) -> &'static str {
        match access {
            ClipboardAccess::Default => {
                self.t("尚未请求剪贴板权限", "Clipboard access not requested")
            }
            ClipboardAccess::Ask => self.t("读取剪贴板时询问", "Ask before reading the clipboard"),
            ClipboardAccess::AlwaysAllow => self.t("已允许读取剪贴板", "Clipboard access allowed"),
            ClipboardAccess::AlwaysDeny => self.t("已拒绝读取剪贴板", "Clipboard access denied"),
            ClipboardAccess::Unknown => {
                self.t("无法检查剪贴板权限", "Can't check clipboard access")
            }
        }
    }

    pub fn clipboard_action(&self, access: ClipboardAccess) -> Option<&'static str> {
        match access {
            ClipboardAccess::Default => Some(self.t("启用剪贴板记录", "Enable Recording")),
            ClipboardAccess::Ask | ClipboardAccess::AlwaysDeny => {
                Some(self.t("从其他 App 粘贴…", "Paste from Other Apps…"))
            }
            ClipboardAccess::Unknown => Some(self.t("重新检查", "Check Again")),
            ClipboardAccess::AlwaysAllow => None,
        }
    }

    pub fn clipboard_guidance(&self, access: ClipboardAccess) -> &'static str {
        match access {
            ClipboardAccess::Default => self.t(
                "允许 Clipmini 读取剪贴板，即可自动保存复制记录",
                "Allow clipboard access to save your history automatically",
            ),
            ClipboardAccess::Ask | ClipboardAccess::AlwaysDeny => self.t(
                "在“从其他 App 粘贴”中，将 Clipmini 设为“始终允许”",
                "In Paste from Other Apps, choose Always Allow for Clipmini",
            ),
            ClipboardAccess::AlwaysAllow => self.t(
                "可随时在菜单栏暂停记录",
                "Pause recording anytime from the menu bar",
            ),
            ClipboardAccess::Unknown => self.t(
                "记录已暂停，请重新检查剪贴板权限",
                "Check clipboard access again to resume recording",
            ),
        }
    }

    pub fn empty_history(&self) -> &'static str {
        self.t("暂无复制记录", "No entries yet")
    }

    pub fn loading_history(&self) -> &'static str {
        self.t("正在载入历史…", "Loading history…")
    }

    pub fn storage_unavailable(&self) -> &'static str {
        self.t(
            "历史库暂不可用，请查看历史设置",
            "History unavailable. Check History settings.",
        )
    }

    pub fn retry_storage(&self) -> &'static str {
        self.t("重试打开历史库", "Retry Opening History")
    }

    pub fn storage_failure(&self, failure: StorageFailure) -> String {
        use crate::macos::keychain::KeychainError;
        use StorageFailure::*;

        let message = match failure {
            Location(_) => self.t(
                "无法访问历史库，请检查目录权限后重试",
                "Can't access history. Check folder permissions and retry.",
            ),
            Key(KeychainError::Missing) => self.t(
                "找不到历史密钥，请恢复原密钥后重试",
                "History key missing. Restore the original key and retry.",
            ),
            Key(KeychainError::InvalidData) => self.t(
                "历史密钥无效，请恢复原密钥后重试",
                "Invalid history key. Restore the original key and retry.",
            ),
            Key(KeychainError::SigningInfoUnavailable) => self.t(
                "无法读取应用签名，请检查 Clipmini 安装",
                "Can't read the app signature. Check your Clipmini installation.",
            ),
            Key(KeychainError::File(_)) => self.t(
                "无法访问密钥文件，请检查文件权限后重试",
                "Can't access the key file. Check permissions and retry.",
            ),
            Key(KeychainError::Status(_)) => self.t(
                "无法访问历史密钥，请解锁钥匙串并允许访问后重试",
                "Unlock Keychain and allow access, then retry.",
            ),
            Key(KeychainError::Duplicate) => self.t(
                "钥匙串中已存在历史密钥，请重试",
                "History key already exists in Keychain. Retry opening history.",
            ),
            Decryption => self.t(
                "无法解密历史，请检查原密钥和数据库备份",
                "Can't decrypt history. Check the original key and database backup.",
            ),
            UnsupportedSchema(_) => self.t(
                "历史库版本不兼容，请使用支持该版本的 Clipmini",
                "Unsupported history format. Use a compatible Clipmini version.",
            ),
            InvalidDatabase => self.t(
                "历史库校验失败，请检查数据库文件和备份",
                "History validation failed. Check the database file and backup.",
            ),
            DatabaseBusy => self.t(
                "历史库被占用，请关闭占用它的程序后重试",
                "History is locked. Close other apps using it and retry.",
            ),
            Open(_) => self.t(
                "无法打开或升级历史库，请检查磁盘空间和权限后重试",
                "Can't open or upgrade history. Check disk space and permissions.",
            ),
            Prune(_) => self.t(
                "启动时清理历史失败，请检查磁盘空间和权限后重试",
                "Startup cleanup failed. Check disk space and permissions.",
            ),
            Worker(_) => self.t(
                "无法启动历史服务，请释放系统资源后重试",
                "Can't start history. Free system resources and retry.",
            ),
        };
        match failure {
            Location(kind) | Worker(kind) | Key(KeychainError::File(kind)) => format!("{message} ({kind:?})"),
            Key(KeychainError::Status(code)) => format!("{message} ({code})"),
            UnsupportedSchema(version) => format!("{message} ({version})"),
            Open(Some(code)) | Prune(Some(code)) => format!("{message} (SQLite {code})"),
            _ => message.to_owned(),
        }
    }

    pub fn history_error(&self) -> &'static str {
        self.t("操作未完成，请重试", "Action failed. Try again")
    }

    pub fn capture_too_large(&self) -> &'static str {
        self.t(
            "内容过大，未保存到历史，仍可直接粘贴",
            "Too large to save; paste directly",
        )
    }

    pub fn capture_read_failed(&self) -> &'static str {
        self.t(
            "此次复制未保存，仍可直接粘贴",
            "Copy not saved; paste directly",
        )
    }

    pub fn paused(&self) -> &'static str {
        self.t("已暂停记录", "Recording paused")
    }

    pub fn resumed(&self) -> &'static str {
        self.t("已恢复记录", "Recording resumed")
    }

    pub fn locked(&self) -> &'static str {
        self.t("屏幕已锁定，暂不记录", "Paused while screen is locked")
    }

    pub fn session_inactive(&self) -> &'static str {
        self.t("已切换用户，暂不记录", "Paused for inactive user session")
    }

    pub fn secure_input(&self) -> &'static str {
        self.t("安全输入中，暂不记录", "Paused during secure input")
    }

    pub fn reading_slow(&self) -> &'static str {
        self.t("正在读取较大内容…", "Reading large copy…")
    }

    pub fn recording_enabled(&self) -> &'static str {
        self.t("已开启自动记录", "Automatic recording enabled")
    }

    pub fn paste_copied(&self) -> &'static str {
        self.t("已复制，按 ⌘V 粘贴", "Copied. Press ⌘V to paste")
    }

    pub fn paste_no_text(&self) -> &'static str {
        self.t("无纯文本，按 ↩ 粘贴", "No plain text. Press ↩ to paste")
    }

    pub fn paste_target_changed(&self) -> &'static str {
        self.t("已取消：目标应用已切换", "Canceled: target app changed")
    }

    pub fn paste_target_exited(&self) -> &'static str {
        self.t("已取消：目标应用已退出", "Canceled: target app quit")
    }

    pub fn paste_clipboard_changed(&self) -> &'static str {
        self.t("已取消：剪贴板内容已变化", "Canceled: clipboard changed")
    }

    pub fn paste_modifiers_held(&self) -> &'static str {
        self.t("请松开按键后重试", "Release keys and try again")
    }

    pub fn paste_stale(&self) -> &'static str {
        self.t("已取消：历史记录已变化", "Canceled: history changed")
    }

    pub fn paste_failed(&self) -> &'static str {
        self.t("粘贴失败，请重试", "Paste failed. Try again")
    }

    pub fn history_cleared(&self) -> &'static str {
        self.t("历史已清空", "History cleared")
    }

    pub fn clearing_history(&self) -> &'static str {
        self.t("正在清空历史…", "Clearing history…")
    }

    pub fn deleted(&self) -> &'static str {
        self.t("已删除记录", "Entry deleted")
    }

    pub fn clear_title(&self) -> &'static str {
        self.t("清空全部历史？", "Clear all history?")
    }

    pub fn clear_message(&self) -> &'static str {
        self.t(
            "将删除 Clipmini 在这台 Mac 上保存的所有记录。此操作无法撤销。",
            "Clipmini will delete all entries saved on this Mac. This cannot be undone.",
        )
    }

    pub fn clear_confirm(&self) -> &'static str {
        self.t("清空历史", "Clear History")
    }

    pub fn cancel(&self) -> &'static str {
        self.t("取消", "Cancel")
    }

    pub fn settings_invalid_numbers(&self) -> String {
        if self.zh {
            format!(
                "保留条数 {RETENTION_MIN_ENTRIES}–{RETENTION_MAX_ENTRIES}，保留天数 {RETENTION_MIN_DAYS}–{RETENTION_MAX_DAYS}，单条上限 {MAX_ENTRY_MIN_MIB}–{MAX_ENTRY_MAX_MIB} MiB（0 为不限）"
            )
        } else {
            format!(
                "Entries {RETENTION_MIN_ENTRIES}–{RETENTION_MAX_ENTRIES}, days {RETENTION_MIN_DAYS}–{RETENTION_MAX_DAYS}, item size {MAX_ENTRY_MIN_MIB}–{MAX_ENTRY_MAX_MIB} MiB (0 = unlimited)"
            )
        }
    }

    pub fn choose_app(&self) -> &'static str {
        self.t("选择要排除的应用", "Choose an app to exclude")
    }

    pub fn exclude_no_bundle(&self) -> &'static str {
        self.t(
            "请选择有效的应用 (.app)",
            "Choose a valid application (.app)",
        )
    }

    pub fn exclude_duplicate(&self) -> &'static str {
        self.t("该应用已在排除名单中", "Already excluded")
    }

    pub fn exclude_title(&self) -> &'static str {
        self.t("排除应用？", "Exclude this app?")
    }

    pub fn exclude_message(&self, name: &str) -> String {
        if self.zh {
            format!("将停止记录从 {name} 复制的内容。要同时删除该应用的历史吗？")
        } else {
            format!("Clipmini will stop recording copies from {name}. Delete its history too?")
        }
    }

    pub fn exclude_keep(&self) -> &'static str {
        self.t("排除并保留历史", "Exclude and Keep History")
    }

    pub fn exclude_delete(&self) -> &'static str {
        self.t("排除并删除历史", "Exclude and Delete History")
    }

    pub fn deleting_source(&self) -> &'static str {
        self.t("正在删除该应用的历史…", "Deleting history for this app…")
    }

    pub fn exclude_result(&self, name: &str, deleted: bool) -> String {
        match (self.zh, deleted) {
            (true, true) => format!("已排除 {name} 并删除其历史"),
            (true, false) => format!("已排除 {name}，但删除历史失败"),
            (false, true) => format!("Excluded {name} and deleted its history"),
            (false, false) => format!("Excluded {name} but couldn't delete its history"),
        }
    }

    pub fn exclude_added(&self, name: &str) -> String {
        if self.zh {
            format!("已排除 {name}")
        } else {
            format!("Excluded {name}")
        }
    }

    pub fn exclude_removed(&self, name: &str) -> String {
        if self.zh {
            format!("已恢复记录 {name}")
        } else {
            format!("Recording restored for {name}")
        }
    }

    pub fn hotkey_unavailable(&self, display: &str) -> String {
        if self.zh {
            format!("{display} 已被占用，请在设置中更换")
        } else {
            format!("{display} is unavailable. Choose another in Settings")
        }
    }

    pub fn pause_menu(&self, paused: bool) -> &'static str {
        if paused {
            self.t("恢复记录", "Resume Recording")
        } else {
            self.t("暂停记录", "Pause Recording")
        }
    }

    pub fn ocr_action(&self) -> &'static str {
        self.t("识别文字…", "Recognize Text…")
    }

    pub fn ocr_title(&self) -> &'static str {
        self.t("识别的文字", "Recognized Text")
    }

    pub fn ocr_progress(&self) -> &'static str {
        self.t("正在识别文字…", "Recognizing text…")
    }

    pub fn ocr_done(&self) -> &'static str {
        self.t("识别完成，可编辑后复制或粘贴", "Done. Edit, copy, or paste")
    }

    pub fn ocr_empty(&self) -> &'static str {
        self.t("未识别到文字", "No text found")
    }

    pub fn ocr_image_error(&self) -> &'static str {
        self.t(
            "无法读取图片，原图已保留",
            "Couldn't read image; original kept",
        )
    }

    pub fn ocr_vision_error(&self, _detail: &str) -> String {
        self.t("文字识别失败，请重试", "Text recognition failed. Try again")
            .to_owned()
    }

    pub fn ocr_copy(&self) -> &'static str {
        self.t("复制 ⌘⇧↩", "Copy ⌘⇧↩")
    }

    pub fn ocr_paste(&self) -> &'static str {
        self.t("粘贴 ⌘↩", "Paste ⌘↩")
    }

    pub fn ocr_close(&self) -> &'static str {
        self.t("关闭", "Close")
    }

    pub fn ocr_text_label(&self) -> &'static str {
        self.t("识别的文字", "Recognized text")
    }

    pub fn ocr_text_help(&self) -> &'static str {
        self.t(
            "可编辑和复制文字，结果不会保存到历史",
            "Edit or copy the text without saving it to history",
        )
    }

    pub fn ocr_copy_help(&self) -> &'static str {
        self.t(
            "复制文字，不保存到历史",
            "Copy text without saving it to history",
        )
    }

    pub fn ocr_paste_help(&self) -> &'static str {
        self.t("粘贴到之前使用的应用", "Paste into the previous app")
    }

    pub fn plain_paste_note(&self) -> &'static str {
        self.t(
            "使用纯文本粘贴快捷键后，系统剪贴板将只保留纯文本。",
            "The plain text shortcut replaces the system clipboard with plain text.",
        )
    }

    pub fn hotkey_record(&self) -> &'static str {
        self.t("录制快捷键…", "Record Shortcut…")
    }

    pub fn hotkey_recording(&self) -> &'static str {
        self.t(
            "按下组合键，⌫ 清除，Esc 取消",
            "Press shortcut, ⌫ to clear, or Esc to cancel",
        )
    }

    pub fn hotkey_clear(&self) -> &'static str {
        self.t("清除快捷键", "Clear shortcut")
    }

    pub fn hotkey_not_set(&self) -> &'static str {
        self.t("未设置", "Not Set")
    }

    pub fn hotkey_unmodified(&self) -> &'static str {
        self.t("请至少包含 ⌘、⌥ 或 ⌃", "Include at least ⌘, ⌥, or ⌃")
    }

    pub fn hotkey_unsupported(&self) -> &'static str {
        self.t("不支持此按键，请换一个", "Key not supported. Try another")
    }

    pub fn hotkey_conflict(&self, display: &str) -> String {
        if self.zh {
            format!("{display} 不可用，请换一个组合")
        } else {
            format!("{display} is unavailable. Try another")
        }
    }

    pub fn login_title(&self) -> &'static str {
        self.t("登录时启动", "Launch at Login")
    }

    pub fn login_open_settings(&self) -> &'static str {
        self.t("系统登录项设置…", "System Login Items…")
    }

    pub fn login_error(&self, _detail: &str) -> String {
        self.t(
            "无法更改开机启动，请在系统设置中调整",
            "Couldn't update Launch at Login. Change it in System Settings",
        )
        .to_owned()
    }

    pub fn login_checkbox_help(&self) -> &'static str {
        self.t(
            "登录 macOS 时自动启动 Clipmini",
            "Start Clipmini automatically when you log in",
        )
    }

    pub fn search_accessibility(&self) -> &'static str {
        self.t("搜索剪贴板历史", "Search clipboard history")
    }

    pub fn search_help(&self) -> &'static str {
        self.t(
            "在开头输入 @来源 或 #筛选条件，按 Tab 应用。按 ⌘Y 预览所选记录。",
            "Start with @source or #filter and press Tab to apply it. Press ⌘Y to preview the selected entry.",
        )
    }

    pub fn history_list_accessibility(&self) -> &'static str {
        self.t("剪贴板历史列表", "Clipboard history list")
    }
}
