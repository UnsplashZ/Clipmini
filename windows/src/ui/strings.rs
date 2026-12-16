//! Built-in English/Simplified Chinese strings.

use clipmini::{EntryKind, SaveMode};

use crate::config::{Shortcut, ShortcutSettings, display_hotkey};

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

    pub fn storage_error(&self) -> &'static str {
        self.t(
            "无法打开历史库，原文件已保留",
            "Can't open history. The original file was kept",
        )
    }

    pub fn history_error(&self) -> &'static str {
        self.t("历史操作失败", "History operation failed")
    }

    pub fn capture_too_large(&self) -> &'static str {
        self.t(
            "内容过大，未保存到历史；仍可直接粘贴",
            "Too large to save; you can still paste directly",
        )
    }

    pub fn capture_read_failed(&self) -> &'static str {
        self.t("读取剪贴板失败，未保存", "Couldn't read the clipboard")
    }

    pub fn reading_slow(&self) -> &'static str {
        self.t("正在读取…", "Reading…")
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

    pub fn clear_confirm(&self) -> &'static str {
        self.t("清空", "Clear")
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
