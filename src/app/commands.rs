use super::filters::Filter;
use super::*;
use crate::ui::compose::Compose;
use clipmini::constants::MAX_TEXT_OUTPUT_BYTES;
use clipmini::transform::Transform;
use objc2_app_kit::{NSControlStateValueOn, NSMenu, NSMenuItem, NSView};
use objc2_foundation::{ns_string, NSPoint};

pub(super) enum Command {
    Filter(Filter),
    ClearFilters,
    ShortcutHelp,
    Select(i64),
    Ocr(i64),
    Transform(i64, Transform),
    Details(EntrySummary),
    Exclude(String),
    Current,
    CopyNext,
    Back,
    Skip,
    Stop,
}

pub(super) struct Menu<'a> {
    app: &'a App,
    native: Retained<NSMenu>,
    choices: Vec<Command>,
}

impl<'a> Menu<'a> {
    pub(super) fn new(app: &'a App) -> Self {
        let native = NSMenu::new(app.mtm);
        native.setAutoenablesItems(false);
        Self {
            app,
            native,
            choices: Vec::new(),
        }
    }

    pub(super) fn add(
        &mut self,
        title: &str,
        command: Command,
        enabled: bool,
        checked: bool,
    ) -> Retained<NSMenuItem> {
        let item = unsafe {
            let item = self.native.addItemWithTitle_action_keyEquivalent(
                &NSString::from_str(title),
                Some(objc2::sel!(chooseCommand:)),
                ns_string!(""),
            );
            item.setTarget(Some(&self.app.actions));
            item
        };
        item.setTag(self.choices.len() as isize);
        self.choices.push(command);
        item.setEnabled(enabled);
        if checked {
            item.setState(NSControlStateValueOn);
        }
        item
    }

    pub(super) fn separator(&self) {
        self.native
            .addItem(&NSMenuItem::separatorItem(self.app.mtm));
    }

    pub(super) fn present(self, anchor: &NSView) {
        self.app.panel().close_preview();
        let bounds = anchor.bounds();
        let point = NSPoint::new(
            0.,
            if anchor.isFlipped() {
                bounds.size.height
            } else {
                0.
            },
        );
        self.show(point, Some(anchor));
    }

    pub(super) fn show(self, point: NSPoint, anchor: Option<&NSView>) {
        self.app.commands.chosen.set(None);
        {
            let _menu = self.app.modal_guard();
            self.native
                .popUpMenuPositioningItem_atLocation_inView(None, point, anchor);
        }
        if let Some(index) = self.app.commands.chosen.take() {
            let command = self
                .choices
                .into_iter()
                .nth(index)
                .expect("menu item belongs to menu");
            self.app.execute(command);
        }
    }
}

struct Composition {
    ids: Vec<i64>,
    times: Vec<(i64, i64)>,
    transform: Option<Transform>,
    target: Option<TargetSnapshot>,
    count: i64,
    window: Option<Compose>,
}

pub(super) enum Presentation {
    Details(String),
    Sequence,
}

#[derive(Default)]
pub(super) struct Commands {
    chosen: Cell<Option<usize>>,
    pub(super) selection: RefCell<Option<Vec<i64>>>,
    pub(super) selected_entries: RefCell<HashMap<i64, EntrySummary>>,
    anchor: Cell<Option<i64>>,
    composition: RefCell<Option<Composition>>,
    details: Cell<Option<i64>>,
    pub(super) pending: RefCell<Option<Presentation>>,
    scheduled: Cell<bool>,
    transpose: RefCell<Option<Retained<NSMenuItem>>>,
    token: Cell<u64>,
}

impl Commands {
    pub(super) fn clear_selection(&self) {
        self.selection.borrow_mut().take();
        self.selected_entries.borrow_mut().clear();
        self.anchor.set(None);
    }

    pub(super) fn composition_watch(&self) -> Option<(u64, Vec<i64>)> {
        let ids = self.composition.borrow().as_ref()?.ids.clone();
        Some((self.token.get(), ids))
    }

    pub(super) fn composition_token(&self) -> u64 {
        self.token.get()
    }
}

fn select_ids(ids: &mut Vec<i64>, id: i64, anchor: Option<i64>, rows: &[i64]) {
    if let Some((start, end)) = anchor
        .and_then(|first| rows.iter().position(|&row| row == first))
        .zip(rows.iter().position(|&row| row == id))
    {
        let mut selected: HashSet<_> = ids.iter().copied().collect();
        for offset in 0..=start.abs_diff(end) {
            let index = if start < end {
                start + offset
            } else {
                start - offset
            };
            if selected.insert(rows[index]) {
                ids.push(rows[index]);
            }
        }
        return;
    }
    if let Some(index) = ids.iter().position(|item| *item == id) {
        ids.remove(index);
    } else {
        ids.push(id);
    }
}

fn load_entries(history: &History, ids: &[i64]) -> Option<Vec<(i64, String)>> {
    let mut remaining = MAX_TEXT_OUTPUT_BYTES as usize;
    ids.iter()
        .map(|&id| {
            let capture = history
                .load_first_matching(id, super::PLAIN_TEXT_UTIS)
                .ok()??;
            let rep = capture.representations.into_iter().next()?;
            let text = clipmini::model::decode_plain_text(rep);
            remaining = remaining.checked_sub(text.len())?;
            Some((id, text))
        })
        .collect()
}

fn format_size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

fn format_name(uti: &str, strings: Strings) -> &str {
    use clipmini::model::*;
    match uti {
        UTI_UTF8_PLAIN_TEXT => strings.t("纯文本（UTF-8）", "Plain text (UTF-8)"),
        UTI_UTF16_PLAIN_TEXT | UTI_UTF16_EXTERNAL_PLAIN_TEXT => {
            strings.t("纯文本（UTF-16）", "Plain text (UTF-16)")
        }
        UTI_PLAIN_TEXT | UTI_NS_STRING_PBOARD_TYPE => strings.t("纯文本", "Plain text"),
        UTI_RTF => strings.t("富文本（RTF）", "Rich text (RTF)"),
        UTI_HTML => "HTML",
        UTI_PNG => strings.t("PNG 图片", "PNG image"),
        UTI_TIFF => strings.t("TIFF 图片", "TIFF image"),
        _ => uti,
    }
}

fn details(
    history: &History,
    row: EntrySummary,
    source_name: String,
    strings: Strings,
) -> Option<String> {
    use objc2_foundation::{NSDate, NSDateFormatter, NSDateFormatterStyle};
    let capture = history.load(row.id).ok()??;
    let date = NSDate::dateWithTimeIntervalSince1970(capture.created_at as f64 / 1000.);
    let time = NSDateFormatter::localizedStringFromDate_dateStyle_timeStyle(
        &date,
        NSDateFormatterStyle::MediumStyle,
        NSDateFormatterStyle::MediumStyle,
    );
    let mut lines = vec![
        source_name,
        time.to_string(),
        strings.mode_label(row.mode, row.kind),
    ];
    let mut measured = false;
    for rep in capture.representations {
        lines.push(format!(
            "{} · {}",
            format_name(&rep.uti, strings),
            format_size(rep.data.len())
        ));
        if !measured && is_image_uti(&rep.uti) {
            if let Some((width, height)) = image::pixel_size(&rep.data) {
                let unit = strings.t("像素", "px");
                lines.push(format!("{width} × {height} {unit}"));
                measured = true;
            }
        } else if !measured && is_plain_text_uti(&rep.uti) {
            let text = clipmini::model::decode_plain_text(rep);
            let count = text.chars().count();
            let unit = match (strings.zh(), count) {
                (true, _) => "个字符",
                (false, 1) => "character",
                (false, _) => "characters",
            };
            lines.push(format!("{count} {unit}"));
            if row.mode == clipmini::SaveMode::TableText {
                if let Some(table) = clipmini::table::Table::parse(&text) {
                    let rows = table.rows();
                    let cols = table.cols();
                    lines.push(if strings.zh() {
                        format!("{rows} 行 × {cols} 列")
                    } else if rows == 1 {
                        format!("1 row × {cols} columns")
                    } else {
                        format!("{rows} rows × {cols} columns")
                    });
                }
            }
            measured = true;
        }
    }
    Some(lines.join("\n"))
}

impl App {
    pub fn choose_command(&self, index: usize) {
        self.commands.chosen.set(Some(index));
    }

    fn execute(&self, command: Command) {
        match command {
            Command::Filter(filter) => self.toggle_filter(filter),
            Command::ClearFilters => self.clear_filters(),
            Command::ShortcutHelp => self.show_shortcut_help(),
            Command::Select(id) => self.toggle_multi(id, false),
            Command::Ocr(id) => self.start_ocr(id, None),
            Command::Transform(id, transform) => self.begin_compose(vec![id], Some(transform)),
            Command::Details(row) => self.show_details(row),
            Command::Exclude(bundle) => self.exclude_application(bundle),
            Command::Current => self.send_sequence_item(false),
            Command::CopyNext => self.send_sequence_item(true),
            Command::Back => self.move_sequence(false),
            Command::Skip => self.move_sequence(true),
            Command::Stop => self.stop_sequence(),
        }
    }

    pub(super) fn shortcut_help(&self) -> String {
        let strings = self.ui.strings;
        let mut lines = Vec::new();
        for action in Shortcut::ALL {
            let title = match action {
                Shortcut::Panel => strings.t("打开历史", "Open history"),
                Shortcut::Pause => strings.t("暂停或恢复记录", "Pause or resume recording"),
                Shortcut::PlainPaste => {
                    strings.t("粘贴当前剪贴板纯文本", "Paste clipboard as plain text")
                }
            };
            let binding = &self.bindings[action as usize];
            let shortcut = match binding.key.get() {
                None => strings.hotkey_not_set().to_owned(),
                Some(key) if binding.registered.get() => hotkey::display(&key),
                Some(key) => strings.hotkey_unavailable(&hotkey::display(&key)),
            };
            lines.push(format!("{title}    {shortcut}"));
        }
        lines.push(String::new());
        lines.push(strings.t(
            "↑ / ↓    选择记录\n↩    粘贴或合并所选记录\n⇧⌘↩    粘贴所选记录的纯文本\n⌘1–9 / ⌘0    粘贴第 1–10 条\n⌥⌘1–9 / ⌥⌘0    按编号粘贴纯文本\n⌘Y    快速查看\n⌘F    筛选\n⌘K    操作\n多选时按空格    勾选或取消\n⌘⌫    删除所选记录\nEsc    返回或关闭",
            "↑ / ↓    Select entry\n↩    Paste or merge selection\n⇧⌘↩    Paste selected entry as plain text\n⌘1–9 / ⌘0    Paste entries 1–10\n⌥⌘1–9 / ⌥⌘0    Paste entries 1–10 as plain text\n⌘Y    Quick Look\n⌘F    Filters\n⌘K    Actions\nSpace in multiple selection    Toggle entry\n⌘⌫    Delete selection\nEsc    Back or close",
        ).to_owned());
        lines.join("\n")
    }

    fn show_shortcut_help(&self) {
        let alert = NSAlert::new(self.mtm);
        alert.setMessageText(&NSString::from_str(
            self.ui.strings.t("快捷键", "Keyboard Shortcuts"),
        ));
        alert.setInformativeText(&NSString::from_str(&self.shortcut_help()));
        self.run_alert(&alert);
    }

    pub fn show_actions(&self, anchor: &NSView) {
        if self.commands.selection.borrow().is_some() {
            self.merge_selected();
            return;
        }
        let strings = self.ui.strings;
        let mut menu = Menu::new(self);
        if let Some(row) = self.panel().selected().filter(|_| self.rows_current()) {
            self.add_row_actions(&mut menu, row);
            menu.separator();
        }
        menu.add(
            strings.t("快捷键…", "Keyboard Shortcuts…"),
            Command::ShortcutHelp,
            true,
            false,
        );
        menu.present(anchor);
        self.commands.transpose.take();
    }

    fn add_row_actions(&self, menu: &mut Menu<'_>, row: RowModel) {
        let strings = self.ui.strings;
        let id = row.summary.id;
        menu.add(
            strings.t("多选…", "Select Multiple…"),
            Command::Select(id),
            true,
            false,
        );
        if row.summary.kind == EntryKind::Image {
            menu.separator();
            menu.add(strings.ocr_action(), Command::Ocr(id), true, false);
        }
        if row.has_text() {
            menu.separator();
            for &transform in Transform::ALL {
                let item = menu.add(
                    transform.label(strings.zh()),
                    Command::Transform(id, transform),
                    transform != Transform::Transpose,
                    false,
                );
                if transform == Transform::Transpose {
                    self.check_table(id, item);
                }
            }
        }
        menu.separator();
        if let Some(bundle) = &row.summary.source_app {
            menu.add(
                strings.t("排除此应用…", "Exclude This App…"),
                Command::Exclude(bundle.clone()),
                true,
                false,
            );
        }
        menu.add(
            strings.t("记录详情…", "Entry Details…"),
            Command::Details(row.summary),
            true,
            false,
        );
    }

    fn check_table(&self, id: i64, item: Retained<NSMenuItem>) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        let sender = self.ui_tx.clone();
        let runtime = Arc::clone(&self.runtime);
        self.cancel_composition();
        let token = self.commands.token.get();
        self.commands.transpose.replace(Some(item));
        if thread::Builder::new()
            .name("clipmini-table-check".into())
            .spawn(move || {
                let valid = load_entries(&history, &[id])
                    .is_some_and(|entries| clipmini::table::Table::parse(&entries[0].1).is_some());
                let _ = sender.send(UiEvent::TableChecked { token, valid });
                super::wake_ui(&runtime);
            })
            .is_err()
        {
            self.history_error()
        }
    }

    pub(super) fn table_checked(&self, token: u64, valid: bool) {
        if token == self.commands.token.get() {
            if let Some(item) = self.commands.transpose.take() {
                item.setEnabled(valid);
            }
        }
    }

    pub(super) fn update_mode(&self) {
        let Some(panel) = self.ui.panel.borrow().clone() else {
            return;
        };
        let multi = self.commands.selection.borrow().as_ref().map(|ids| {
            let hidden = panel.with_rows(|rows| {
                let visible: HashSet<i64> = rows.iter().map(|row| row.summary.id).collect();
                ids.iter().filter(|id| !visible.contains(id)).count()
            });
            (ids.len(), hidden)
        });
        panel.set_mode(
            !self.filters.borrow().is_empty(),
            panel.search.stringValue().length() > 0,
            multi,
        );
    }

    pub fn toggle_multi(&self, id: i64, extend: bool) {
        self.panel().close_preview();
        let panel = self.panel();
        {
            let mut selection = self.commands.selection.borrow_mut();
            let ids = selection.get_or_insert_with(Vec::new);
            let anchor = self
                .commands
                .anchor
                .get()
                .filter(|last| extend && ids.contains(last));
            panel.with_rows(|panel_rows| {
                let rows: Vec<i64> = if anchor.is_some() {
                    panel_rows.iter().map(|row| row.summary.id).collect()
                } else {
                    Vec::new()
                };
                select_ids(ids, id, anchor, &rows);
                let selected_set: HashSet<i64> = ids.iter().copied().collect();
                let mut entries = self.commands.selected_entries.borrow_mut();
                entries.retain(|entry_id, _| selected_set.contains(entry_id));
                for row in panel_rows {
                    if selected_set.contains(&row.summary.id) {
                        entries
                            .entry(row.summary.id)
                            .or_insert_with(|| row.summary.clone());
                    }
                }
            });
            self.commands.anchor.set(Some(id));
        }
        self.update_mode();
        panel.update_checked_state(Some(&self.commands.selected_entries.borrow()));
    }

    pub fn cancel_multi(&self) {
        self.commands.clear_selection();
        self.update_mode();
        self.panel().update_checked_state(None);
        self.panel().focus_search();
    }

    pub fn merge_selected(&self) {
        let Some(ids) = self
            .commands
            .selection
            .borrow()
            .clone()
            .filter(|ids| ids.len() >= 2)
        else {
            return;
        };
        let visible_index: HashMap<i64, (usize, bool)> = self.panel().with_rows(|rows| {
            rows.iter()
                .enumerate()
                .map(|(index, row)| (row.summary.id, (index + 1, row.has_text())))
                .collect()
        });
        let selected_entries = self.commands.selected_entries.borrow();
        let fixed_history = self.fixed_history.borrow();
        let mut unsupported_visible = Vec::new();
        let mut unsupported_hidden = 0usize;
        for &id in &ids {
            if let Some(&(position, has_text)) = visible_index.get(&id) {
                if !has_text {
                    unsupported_visible.push(position.to_string());
                }
            } else {
                let has_text = selected_entries
                    .get(&id)
                    .or_else(|| fixed_history.iter().find(|row| row.id == id))
                    .is_none_or(|row| row.has_text);
                if !has_text {
                    unsupported_hidden += 1;
                }
            }
        }
        drop(selected_entries);
        drop(fixed_history);
        if !unsupported_visible.is_empty() || unsupported_hidden > 0 {
            let message = if unsupported_hidden > 0 {
                if self.ui.strings.zh() {
                    format!("已选记录含 {unsupported_hidden} 条无纯文本项（被当前搜索隐藏）")
                } else {
                    format!(
                        "Selection includes {unsupported_hidden} non-text item(s) hidden by search"
                    )
                }
            } else if self.ui.strings.zh() {
                format!(
                    "第 {} 条无纯文本，请取消勾选",
                    unsupported_visible.join("、")
                )
            } else {
                format!(
                    "Deselect #{} (no plain text)",
                    unsupported_visible.join(", #")
                )
            };
            self.show_feedback(FeedbackKind::Warning, &message);
            return;
        }
        self.begin_compose(ids, None);
    }

    fn begin_compose(&self, ids: Vec<i64>, transform: Option<Transform>) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        let Some(count) = pasteboard::change_count(&self.runtime.board()) else {
            self.handle_paste_outcome(PasteOutcome::Failed);
            return;
        };
        let selected_entries = self.commands.selected_entries.borrow();
        let fixed_history = self.fixed_history.borrow();
        let search_results = self.search_results.borrow();
        let times = ids
            .iter()
            .filter_map(|&id| {
                let created_at = selected_entries
                    .get(&id)
                    .map(|row| row.created_at)
                    .or_else(|| {
                        fixed_history
                            .iter()
                            .find(|row| row.id == id)
                            .map(|row| row.created_at)
                    })
                    .or_else(|| {
                        search_results
                            .as_deref()
                            .and_then(|rows| rows.iter().find(|row| row.summary.id == id))
                            .map(|row| row.summary.created_at)
                    })?;
                Some((id, created_at))
            })
            .collect();
        drop(selected_entries);
        drop(fixed_history);
        drop(search_results);
        self.hide_panel_only();
        self.cancel_composition();
        let token = self.commands.token.get();
        self.commands.composition.replace(Some(Composition {
            ids: ids.clone(),
            times,
            transform,
            target: self.current_target(),
            count,
            window: None,
        }));
        let sender = self.ui_tx.clone();
        let runtime = Arc::clone(&self.runtime);
        if thread::Builder::new()
            .name("clipmini-compose".into())
            .spawn(move || {
                let entries = load_entries(&history, &ids);
                let _ = sender.send(UiEvent::ComposeReady { token, entries });
                super::wake_ui(&runtime);
            })
            .is_err()
        {
            self.cancel_composition();
            self.history_error()
        }
    }

    pub(super) fn compose_ready(&self, token: u64, entries: Option<Vec<(i64, String)>>) {
        if self.commands.token.get() != token {
            return;
        }
        let Some(entries) = entries else {
            self.cancel_composition();
            self.show_feedback(
                FeedbackKind::Warning,
                self.ui.strings.t(
                    "记录无法读取或文本过长",
                    "Selection unavailable or text too long",
                ),
            );
            return;
        };
        let (transform, times) = {
            let current = self.commands.composition.borrow();
            let Some(request) = current.as_ref() else {
                return;
            };
            (request.transform, request.times.clone())
        };
        let window = Compose::new(
            self.mtm,
            self.weak.clone(),
            self.ui.strings,
            entries,
            transform,
        );
        window.set_copy_times(&times);
        if token == self.commands.token.get() {
            if let Some(request) = self.commands.composition.borrow_mut().as_mut() {
                request.window = Some(window);
                return;
            }
        }
        window.dismiss();
    }

    pub fn abandon_compose(&self) {
        self.commands.composition.take();
    }

    pub fn finish_compose(&self, result: Option<(String, bool)>) {
        let Some(request) = self.commands.composition.take() else {
            return;
        };
        if let Some((text, copy_only)) = result {
            if pasteboard::change_count(&self.runtime.board()) != Some(request.count) {
                self.handle_paste_outcome(PasteOutcome::CancelClipboardChanged);
                return;
            }
            self.dispatch_paste(
                PasteSource::Selection(request.ids, text),
                true,
                copy_only,
                request.target,
                request.count,
            );
        } else if let Some(target) = request.target {
            self.restore_target_focus_to(&target, system::frontmost_app().map(|front| front.pid));
        }
    }

    pub(super) fn cancel_composition(&self) {
        self.commands
            .token
            .set(self.commands.token.get().wrapping_add(1));
        self.commands.details.set(None);
        if matches!(
            *self.commands.pending.borrow(),
            Some(Presentation::Details(_))
        ) {
            self.commands.pending.take();
        }
        if let Some(window) = self
            .commands
            .composition
            .take()
            .and_then(|request| request.window)
        {
            if window.is_visible() {
                window.dismiss()
            }
        }
    }

    pub(super) fn reconcile_composition(&self) {
        let missing = self
            .commands
            .composition
            .borrow()
            .as_ref()
            .is_some_and(|request| {
                let snapshot = self.snapshot.borrow();
                let retained: HashSet<i64> = snapshot.iter().map(|row| row.id).collect();
                let oldest = snapshot.last().map(|row| row.id);
                let full_window = self.snapshot_full_window.get();
                request.ids.iter().any(|id| {
                    (!full_window || oldest.is_some_and(|min_id| *id >= min_id))
                        && !retained.contains(id)
                })
            });
        if missing {
            self.cancel_composition();
        }
    }

    pub(super) fn forget_ids(&self, deleted: &HashSet<i64>) {
        let disappearing = self
            .commands
            .composition
            .borrow()
            .as_ref()
            .is_some_and(|request| request.ids.iter().any(|id| deleted.contains(id)));
        if disappearing
            || self
                .commands
                .details
                .get()
                .is_some_and(|id| deleted.contains(&id))
        {
            self.cancel_composition();
        }
        if self
            .sequence
            .borrow()
            .as_ref()
            .is_some_and(|sequence| sequence.ids.iter().any(|id| deleted.contains(id)))
        {
            self.stop_sequence();
        }
        if let Some(ids) = self.commands.selection.borrow_mut().as_mut() {
            ids.retain(|id| !deleted.contains(id));
        }
        self.commands
            .selected_entries
            .borrow_mut()
            .retain(|id, _| !deleted.contains(id));
        self.update_mode();
    }

    fn show_details(&self, row: EntrySummary) {
        let Some(history) = self.runtime.history() else {
            return;
        };
        let sender = self.ui_tx.clone();
        let runtime = Arc::clone(&self.runtime);
        self.cancel_composition();
        let token = self.commands.token.get();
        self.commands.details.set(Some(row.id));
        let strings = self.ui.strings;
        let source_name = row
            .source_app
            .as_deref()
            .map(|bundle| self.app_name(bundle))
            .unwrap_or_else(|| strings.source_unknown().into());
        if thread::Builder::new()
            .name("clipmini-details".into())
            .spawn(move || {
                let details =
                    objc2::rc::autoreleasepool(|_| details(&history, row, source_name, strings));
                let _ = sender.send(UiEvent::DetailsReady { token, details });
                super::wake_ui(&runtime);
            })
            .is_err()
        {
            self.history_error()
        }
    }

    pub(super) fn details_ready(&self, token: u64, details: Option<String>) {
        if token != self.commands.token.get() || !self.panel_visible() {
            return;
        }
        let Some(details) = details else {
            self.commands.details.set(None);
            self.history_error();
            return;
        };
        // Keep the row ID until display so a queued deletion can cancel it.
        self.commands
            .pending
            .replace(Some(Presentation::Details(details)));
    }

    pub(super) fn schedule_presentation(&self) {
        if self.commands.pending.borrow().is_none() || self.commands.scheduled.replace(true) {
            return;
        }
        // A modal loop must not hold the timer's ticking guard. If this block
        // runs in another tick or a tracking loop, the next idle tick retries.
        let weak = self.weak.clone();
        let show = RcBlock::new(move || {
            let Some(app) = weak.upgrade() else { return };
            app.commands.scheduled.set(false);
            if app.ticking.get()
                || app.is_modal_or_tracking()
                || app.runtime.locked.load(Ordering::SeqCst)
                || !app.runtime.session_active.load(Ordering::SeqCst)
            {
                return;
            }
            match app.commands.pending.take() {
                Some(Presentation::Details(details)) => {
                    if app.commands.details.take().is_none() || !app.panel_visible() {
                        return;
                    }
                    let alert = NSAlert::new(app.mtm);
                    alert.setMessageText(&NSString::from_str(
                        app.ui.strings.t("记录详情", "Entry Details"),
                    ));
                    alert.setInformativeText(&NSString::from_str(&details));
                    app.run_alert(&alert);
                }
                Some(Presentation::Sequence) => {
                    app.present_sequence();
                }
                None => {}
            }
        });
        unsafe { NSRunLoop::mainRunLoop().performBlock(&show) };
    }

    pub fn preview_query(&self) -> String {
        self.search_query.borrow().clone()
    }

    pub fn use_preview_text(&self, text: String, copy_only: bool) {
        if let Some(id) = self.panel().expanded_id() {
            self.begin_paste_source(PasteSource::Selection(vec![id], text), true, copy_only);
        }
    }

    pub fn use_preview_image(&self, image: PreviewImage, ocr: bool) {
        let Some(id) = self.panel().expanded_id() else {
            return;
        };
        if ocr {
            self.start_ocr(id, Some(image))
        } else {
            self.begin_paste_source(PasteSource::Image(id, image), false, true)
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub(in crate::app) fn check_deferred_presentations(app: &App) {
        let pump = || {
            NSRunLoop::mainRunLoop().runUntilDate(
                &objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(0.05),
            );
        };
        app.panel().window.orderFront(None);
        app.commands.details.set(Some(42));
        let token = app.commands.token.get();
        app.details_ready(token, Some("private".into()));
        app.schedule_presentation();
        {
            let _tick = ActivityGuard::enter(&app.ticking);
            pump();
            assert!(!app.commands.scheduled.get());
            assert!(matches!(
                *app.commands.pending.borrow(),
                Some(Presentation::Details(_))
            ));
        }
        app.schedule_presentation();
        app.forget_ids(&HashSet::from([42]));
        assert!(app.commands.pending.borrow().is_none());
        app.details_ready(token, Some("stale".into()));
        assert!(app.commands.pending.borrow().is_none());
        pump();
        app.hide_panel_only();

        app.sequence.replace(Some(sequence::tests::fixture()));
        {
            let _tick = ActivityGuard::enter(&app.ticking);
            for _ in 0..2 {
                assert!(app.present_sequence());
                app.schedule_presentation();
            }
        }
        {
            let _menu = app.modal_guard();
            pump();
            assert!(!app.commands.scheduled.get());
            assert!(matches!(
                *app.commands.pending.borrow(),
                Some(Presentation::Sequence)
            ));
        }
        app.schedule_presentation();
        app.stop_sequence();
        assert!(app.commands.pending.borrow().is_none());
        pump();
        assert!(!app.commands.scheduled.get());
    }

    #[test]
    fn details_use_readable_formats_and_sizes() {
        assert_eq!(format_size(1023), "1023 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(1_048_576), "1.0 MB");
        assert_eq!(format_name("public.png", Strings::new(false)), "PNG image");
        assert_eq!(
            format_name("public.rtf", Strings::new(true)),
            "富文本（RTF）"
        );
    }

    #[test]
    fn range_selection_follows_click_direction_and_keeps_prior_order() {
        let rows = [11, 12, 13, 14, 15, 16];
        let mut ids = vec![16, 15];
        select_ids(&mut ids, 12, Some(15), &rows);
        assert_eq!(ids, [16, 15, 14, 13, 12]);
        select_ids(&mut ids, 11, Some(12), &rows);
        select_ids(&mut ids, 16, Some(11), &rows);
        assert_eq!(ids, [16, 15, 14, 13, 12, 11]);
    }
}
