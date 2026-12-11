//! Small built-in English/Simplified Chinese string table. System language
//! choice is read once at launch; all UI uses these strings.

use clipmini::{EntryKind, SaveMode};

use crate::config::{
    ClipboardAccess, RETENTION_MAX_DAYS, RETENTION_MAX_ENTRIES, RETENTION_MIN_DAYS,
    RETENTION_MIN_ENTRIES,
};
use crate::macos::login::LoginStatus;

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
        self.t("没有匹配内容", "No matches")
    }

    pub fn search_failed(&self) -> &'static str {
        self.t("搜索失败，请重试", "Search failed; try again")
    }

    pub fn clipboard_access_label(&self, access: ClipboardAccess) -> &'static str {
        match access {
            ClipboardAccess::Default => {
                self.t("尚未请求剪贴板权限", "Clipboard access not requested")
            }
            ClipboardAccess::Ask => self.t("仅允许一次访问", "One-time access only"),
            ClipboardAccess::AlwaysAllow => self.t("已允许持续读取", "Continuous access allowed"),
            ClipboardAccess::AlwaysDeny => self.t("剪贴板读取已被拒绝", "Clipboard access denied"),
            ClipboardAccess::Unknown => {
                self.t("无法检查剪贴板权限", "Can't check clipboard access")
            }
        }
    }

    pub fn clipboard_guidance(&self, access: ClipboardAccess) -> &'static str {
        match access {
            ClipboardAccess::Default => self.t(
                "点“启用剪贴板记录”后，系统会询问一次；原有剪贴板内容不会被保存。",
                "Click Enable clipboard recording to ask macOS once; existing clipboard content is not saved.",
            ),
            ClipboardAccess::Ask => self.t(
                "在“系统设置 → 隐私与安全性 → 从其他App粘贴”中允许持续读取，才会自动记录。",
                "Allow continuous reading in System Settings → Privacy & Security → Paste from Other Apps to record automatically.",
            ),
            ClipboardAccess::AlwaysAllow => self.t(
                "只记录之后的新复制。可在菜单栏暂停记录。",
                "Only new copies are saved. Pause recording from the menu bar.",
            ),
            ClipboardAccess::AlwaysDeny => self.t(
                "在“系统设置 → 隐私与安全性 → 从其他App粘贴”中允许读取，才能恢复记录。",
                "Allow clipboard access in System Settings → Privacy & Security → Paste from Other Apps to resume recording.",
            ),
            ClipboardAccess::Unknown => self.t(
                "无法确认剪贴板权限；自动记录保持关闭。",
                "Clipboard permission can't be confirmed; recording stays off.",
            ),
        }
    }

    pub fn panel_help(&self) -> &'static str {
        self.t(
            "⌘1–9 / ↩ 粘贴 · ⌘⇧↩ 纯文本 · Esc 关闭",
            "⌘1–9 / ↩ Paste · ⌘⇧↩ Plain · Esc Close",
        )
    }

    pub fn empty_history(&self) -> &'static str {
        self.t("还没有复制记录", "No copies yet")
    }

    pub fn loading_history(&self) -> &'static str {
        self.t("正在载入历史…", "Loading history…")
    }

    pub fn storage_unavailable(&self) -> &'static str {
        self.t(
            "历史无法打开，请重启 Clipmini。",
            "History unavailable; restart app.",
        )
    }

    pub fn history_error(&self) -> &'static str {
        self.t(
            "历史操作未完成，请重试。",
            "History action failed; try again.",
        )
    }

    pub fn capture_too_large(&self) -> &'static str {
        self.t(
            "内容过大，未保存；仍可直接粘贴。",
            "Too large to save; paste directly.",
        )
    }

    pub fn capture_read_failed(&self) -> &'static str {
        self.t(
            "这次复制未保存；仍可直接粘贴。",
            "Copy not saved; paste directly.",
        )
    }

    pub fn paused(&self) -> &'static str {
        self.t("记录已暂停", "Recording is paused")
    }

    pub fn resumed(&self) -> &'static str {
        self.t("已恢复记录", "Recording resumed")
    }

    pub fn locked(&self) -> &'static str {
        self.t("屏幕已锁定，暂不记录", "Screen locked; not recording")
    }

    pub fn session_inactive(&self) -> &'static str {
        self.t("已切换到其他用户，暂不记录", "Another user; not recording")
    }

    pub fn secure_input(&self) -> &'static str {
        self.t(
            "安全输入已开启，暂不记录",
            "Secure input is on; not recording",
        )
    }

    pub fn reading_slow(&self) -> &'static str {
        self.t("正在读取较大的复制内容…", "Reading a large copy…")
    }

    pub fn recording_enabled(&self) -> &'static str {
        self.t("已允许自动记录。", "Automatic recording allowed.")
    }

    pub fn paste_copied(&self) -> &'static str {
        self.t("已复制；请按 ⌘V 手动粘贴。", "Copied; press ⌘V to paste.")
    }

    pub fn paste_no_text(&self) -> &'static str {
        self.t("无纯文本；按 Return 粘贴。", "No plain text; press Return.")
    }

    pub fn paste_target_changed(&self) -> &'static str {
        self.t("已取消：目标应用已变化。", "Cancelled: target app changed.")
    }

    pub fn paste_target_exited(&self) -> &'static str {
        self.t("已取消：目标应用已退出。", "Cancelled: target app quit.")
    }

    pub fn paste_clipboard_changed(&self) -> &'static str {
        self.t(
            "已取消：剪贴板内容已变化。",
            "Cancelled: clipboard changed.",
        )
    }

    pub fn paste_modifiers_held(&self) -> &'static str {
        self.t(
            "按键仍未松开，已取消；请重试。",
            "Keys held; cancelled. Try again.",
        )
    }

    pub fn paste_stale(&self) -> &'static str {
        self.t("已取消：记录或历史已变化。", "Cancelled: history changed.")
    }

    pub fn paste_failed(&self) -> &'static str {
        self.t(
            "这次粘贴或复制没有完成，请重试。",
            "Paste or copy failed; try again.",
        )
    }

    pub fn history_cleared(&self) -> &'static str {
        self.t("历史已清空", "History cleared")
    }

    pub fn clearing_history(&self) -> &'static str {
        self.t("正在清空历史…", "Clearing history…")
    }

    pub fn deleted(&self) -> &'static str {
        self.t("已删除该项", "Entry deleted")
    }

    pub fn clear_title(&self) -> &'static str {
        self.t("清空全部历史？", "Clear all history?")
    }

    pub fn clear_message(&self) -> &'static str {
        self.t(
            "本机保存的全部记录将被删除，无法撤销。",
            "All history saved on this Mac will be deleted. This cannot be undone.",
        )
    }

    pub fn clear_confirm(&self) -> &'static str {
        self.t("清空历史", "Clear History")
    }

    pub fn cancel(&self) -> &'static str {
        self.t("取消", "Cancel")
    }

    pub fn settings_saved(&self) -> &'static str {
        self.t("已保存", "Saved")
    }

    pub fn settings_invalid_numbers(&self) -> String {
        if self.zh {
            format!(
                "条数需为 {RETENTION_MIN_ENTRIES}–{RETENTION_MAX_ENTRIES}，天数需为 {RETENTION_MIN_DAYS}–{RETENTION_MAX_DAYS}。"
            )
        } else {
            format!(
                "Entries must be {RETENTION_MIN_ENTRIES}–{RETENTION_MAX_ENTRIES} and days {RETENTION_MIN_DAYS}–{RETENTION_MAX_DAYS}."
            )
        }
    }

    pub fn choose_app(&self) -> &'static str {
        self.t("选择要排除的应用", "Choose an app to exclude")
    }

    pub fn exclude_no_bundle(&self) -> &'static str {
        self.t(
            "所选项目不是可排除的应用，请重新选择。",
            "The selected item isn't an app that can be excluded; choose another.",
        )
    }

    pub fn exclude_duplicate(&self) -> &'static str {
        self.t("该应用已在排除名单中。", "This app is already excluded.")
    }

    pub fn exclude_title(&self) -> &'static str {
        self.t("排除应用？", "Exclude this app?")
    }

    pub fn exclude_message(&self, name: &str) -> String {
        if self.zh {
            format!("{name} 的新复制不会记录。是否同时删除它已保存的历史？")
        } else {
            format!("New copies from {name} will not be recorded. Also delete its saved history?")
        }
    }

    pub fn exclude_keep(&self) -> &'static str {
        self.t("排除并保留历史", "Exclude, Keep History")
    }

    pub fn exclude_delete(&self) -> &'static str {
        self.t("排除并删除历史", "Exclude and Delete History")
    }

    pub fn exclude_added(&self, name: &str) -> String {
        if self.zh {
            format!("已排除 {name}。")
        } else {
            format!("Excluded {name}.")
        }
    }

    pub fn exclude_removed(&self, name: &str) -> String {
        if self.zh {
            format!("已恢复记录 {name}。")
        } else {
            format!("Recording from {name} is allowed again.")
        }
    }

    pub fn about_text(&self, version: &str) -> String {
        if self.zh {
            format!("版本 {version}\n\n本地加密剪贴板历史。历史只保存在这台 Mac，不上传、不联网。")
        } else {
            format!(
                "Version {version}\n\nLocal encrypted clipboard history. History stays on this Mac; nothing is uploaded."
            )
        }
    }

    pub fn ok(&self) -> &'static str {
        self.t("好", "OK")
    }

    pub fn hotkey_unavailable(&self, display: &str) -> String {
        if self.zh {
            format!("{display} 已被其他应用占用；仍可从菜单栏打开历史。")
        } else {
            format!("{display} is already in use; open history from the menu bar instead.")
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
        self.t("正在识别图片中的文字…", "Recognizing text in the image…")
    }

    pub fn ocr_done(&self) -> &'static str {
        self.t(
            "识别完成。可以编辑，然后复制或粘贴。",
            "Done. Edit the text, then copy or paste it.",
        )
    }

    pub fn ocr_empty(&self) -> &'static str {
        self.t(
            "未识别到文字，请换一张更清晰的图片再试。",
            "No text was found; try a clearer image.",
        )
    }

    pub fn ocr_image_error(&self) -> &'static str {
        self.t(
            "无法读取这张图片，请重试；原图仍然保留。",
            "Couldn't read this image; try again. The original is still saved.",
        )
    }

    pub fn ocr_vision_error(&self, _detail: &str) -> String {
        self.t(
            "识别失败；原图仍然保留，请稍后重试。",
            "Recognition failed; the original is still saved. Try again.",
        )
        .to_owned()
    }

    pub fn ocr_copy(&self) -> &'static str {
        self.t("复制", "Copy")
    }

    pub fn ocr_paste(&self) -> &'static str {
        self.t("粘贴", "Paste")
    }

    pub fn ocr_close(&self) -> &'static str {
        self.t("关闭", "Close")
    }

    pub fn ocr_text_label(&self) -> &'static str {
        self.t("识别的文字", "Recognized text")
    }

    pub fn ocr_text_help(&self) -> &'static str {
        self.t(
            "可编辑、选择和复制；不会保存到历史。",
            "Editable, selectable, and copyable; it won't be saved to history.",
        )
    }

    pub fn ocr_copy_help(&self) -> &'static str {
        self.t(
            "复制文字到剪贴板，不创建历史记录。",
            "Copy the text without saving it to history.",
        )
    }

    pub fn ocr_paste_help(&self) -> &'static str {
        self.t(
            "粘贴到打开面板前的应用。",
            "Paste into the app that was active before the panel opened.",
        )
    }

    pub fn hotkey_record(&self) -> &'static str {
        self.t("录制快捷键…", "Record Shortcut…")
    }

    pub fn hotkey_stop_recording(&self) -> &'static str {
        self.t("取消录制", "Cancel Recording")
    }

    pub fn hotkey_recording(&self) -> &'static str {
        self.t(
            "请按下新的组合键；按 Esc 取消。",
            "Press a new key combination; press Esc to cancel.",
        )
    }

    pub fn hotkey_unmodified(&self) -> &'static str {
        self.t(
            "组合键需包含 ⌘、⌥ 或 ⌃。",
            "Use at least one of ⌘, ⌥, or ⌃.",
        )
    }

    pub fn hotkey_unsupported(&self) -> &'static str {
        self.t(
            "不支持这个按键；请换一个组合。",
            "That key is not supported; choose another combination.",
        )
    }

    pub fn hotkey_conflict(&self, display: &str) -> String {
        if self.zh {
            format!("无法使用 {display}，可能已被其他应用占用；仍使用原快捷键。")
        } else {
            format!(
                "Couldn't use {display}; it may be taken by another app. The previous shortcut is still active."
            )
        }
    }

    pub fn hotkey_same(&self) -> &'static str {
        self.t(
            "这已是当前快捷键。",
            "That is already the current shortcut.",
        )
    }

    pub fn hotkey_updated(&self, display: &str) -> String {
        if self.zh {
            format!("已更新为 {display}。")
        } else {
            format!("Shortcut updated to {display}.")
        }
    }

    pub fn hotkey_canceled(&self) -> &'static str {
        self.t("已取消录制。", "Shortcut recording cancelled.")
    }

    pub fn shortcut_note(&self, _display: &str) -> String {
        self.t(
            "在任何应用中打开或关闭历史面板。",
            "Open or close history from any app.",
        )
        .to_owned()
    }

    pub fn login_title(&self) -> &'static str {
        self.t("开机启动", "Launch at Login")
    }

    pub fn login_checkbox(&self) -> &'static str {
        self.t("登录时打开 Clipmini", "Open Clipmini at login")
    }

    pub fn login_status(&self, status: LoginStatus) -> &'static str {
        match status {
            LoginStatus::Disabled => {
                self.t("登录时不会自动打开。", "Clipmini does not open at login.")
            }
            LoginStatus::Enabled => self.t("已设为登录时打开。", "Clipmini opens at login."),
            LoginStatus::RequiresApproval => self.t(
                "需要在系统设置中允许后才会生效。",
                "Allow it in System Settings to finish enabling it.",
            ),
            LoginStatus::NotFound => self.t(
                "开机启动暂不可用。",
                "Launch at login is currently unavailable.",
            ),
        }
    }

    pub fn login_open_settings(&self) -> &'static str {
        self.t("系统登录项设置…", "System Login Items…")
    }

    pub fn login_error(&self, _detail: &str) -> String {
        self.t(
            "无法更改开机启动；请在系统设置的登录项中更改。",
            "Couldn't change launch at login; change it in System Settings > Login Items.",
        )
        .to_owned()
    }

    pub fn login_checkbox_help(&self) -> &'static str {
        self.t(
            "默认关闭。打开后，Clipmini 会在登录时启动。",
            "Off by default. When on, Clipmini opens at login.",
        )
    }

    pub fn search_accessibility(&self) -> &'static str {
        self.t("搜索剪贴板历史", "Search clipboard history")
    }

    pub fn search_help(&self) -> &'static str {
        self.t(
            "输入关键词搜索已保存的记录。",
            "Type to search saved history.",
        )
    }

    pub fn history_list_accessibility(&self) -> &'static str {
        self.t("剪贴板历史列表", "Clipboard history list")
    }

    pub fn open_history_help(&self, display: &str) -> String {
        if self.zh {
            format!("打开剪贴板历史（{display}）")
        } else {
            format!("Open clipboard history ({display})")
        }
    }
}
