//! Settings window: General, History, Privacy and About.

use std::rc::Rc;
use std::str::FromStr;

use clipmini::constants::{DEFAULT_MAX_AGE_DAYS, DEFAULT_MAX_ENTRIES, MIB};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::UI::Shell::{
    FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog, IFileOpenDialog,
    SIGDN_FILESYSPATH,
};
use windows::core::{PCWSTR, w};
use windows_reactor::*;

use crate::config::{
    AppTheme, SCALE_MAX, SCALE_MIN, SCALE_STEP, SETTINGS_HEIGHT, SETTINGS_WIDTH, Settings,
    Shortcut, TableMode, VISIBLE_ROWS, format_excluded_file_types, parse_excluded_file_types,
    reserved_paste_shortcut,
};
use crate::platform::{
    autostart, hotkey,
    storage::HistoryOpenErrorKind,
    update::{ReleaseInfo, UpdateUiState},
};
use crate::ui::font::{self, WithUiFont};
use crate::ui::strings::Strings;

const REPO_URL: &str = "https://github.com/UnsplashZ/Clipmini";
const PAGE_MARGIN: f64 = 24.0;
const PAGE_SPACING: f64 = 20.0;
const SECTION_SPACING: f64 = 12.0;
const CONTROL_WIDTH: f64 = 280.0;

fn page(children: Vec<View>) -> View {
    StackPanel::new()
        .spacing(PAGE_SPACING)
        .margin(PAGE_MARGIN)
        .children(children)
        .into()
}

fn page_title(text: &str) -> View {
    TextBlock::new()
        .text(text)
        .font_size(20.0)
        .font_weight(FontWeight::SEMI_BOLD)
        .ui_font()
        .into()
}

fn section(title: &str, children: Vec<View>) -> View {
    let mut items = Vec::with_capacity(children.len() + 1);
    items.push(
        TextBlock::new()
            .text(title)
            .font_size(16.0)
            .font_weight(FontWeight::SEMI_BOLD)
            .ui_font()
            .into(),
    );
    items.extend(children);
    StackPanel::new()
        .spacing(SECTION_SPACING)
        .children(items)
        .into()
}

fn hint(text: impl Into<String>) -> View {
    TextBlock::new()
        .text(text.into())
        .font_size(13.0)
        .foreground(ThemeBrush::PrimaryText)
        .opacity(0.65)
        .text_wrapping(TextWrapping::Wrap)
        .ui_font()
        .into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryReason {
    ReadOnly,
    MissingSettings,
    DamagedSettings,
    Retention,
    IncompleteStorage,
    Pending,
}

impl RecoveryReason {
    fn message(self, strings: Strings) -> &'static str {
        match self {
            Self::ReadOnly => strings.t(
                "数据目录只读，请恢复写入权限后重启。",
                "Data folder is read-only. Restore write access and restart.",
            ),
            Self::MissingSettings => strings.recovery_missing(),
            Self::DamagedSettings => strings.recovery_damaged(),
            Self::Retention => strings.recovery_retention(),
            Self::IncompleteStorage => {
                strings.storage_error_kind(HistoryOpenErrorKind::IncompleteStorage)
            }
            Self::Pending => strings.recovery_protected(),
        }
    }
}

type SettingsChangeCallback = Callback<(Box<Settings>, Box<Settings>)>;

#[derive(Clone, PartialEq)]
pub struct SettingsInput {
    /// The owner supplies the isolated draft during recovery.
    pub recovery: Option<RecoveryReason>,
    pub settings_revision: u64,
    pub editable: bool,
    pub retention_busy: bool,
    pub on_reload_settings: Callback<()>,
    pub on_rebuild_history: Callback<()>,
    pub load_error: Option<String>,
    pub storage_error: Option<String>,
    pub on_retry_history: Callback<()>,
    pub inactive_shortcuts: [bool; Shortcut::ALL.len()],
    pub action_error: Option<String>,
    pub retryable: bool,
    pub on_retry: Callback<()>,
    pub on_recover: Callback<()>,
    pub settings: Settings,
    pub strings: Strings,
    pub on_event: SettingsChangeCallback,
    pub on_close: Callback<()>,
    pub on_open_dir: Callback<()>,
    pub on_clear: Callback<()>,
    pub on_cleanup_source: Callback<String>,
    pub on_check_updates: Callback<()>,
    pub on_install_update: Callback<()>,
    pub on_repair_uninstaller: Callback<()>,
    pub update_state: UpdateUiState,
    pub update_release: Option<ReleaseInfo>,
    pub legacy_uninstaller: bool,
    pub can_repair_uninstaller: bool,
    pub can_cancel_install: bool,
    pub update_status: String,
    pub usage: String,
}

impl SettingsInput {
    fn emit(&self, next: Settings) {
        self.on_event
            .call((Box::new(self.settings.clone()), Box::new(next)));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsPage {
    General,
    History,
    Privacy,
    About,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Confirmation {
    Rebuild,
}

pub struct SettingsWindow {
    settings_revision: u64,
    page: SettingsPage,
    recording: Option<Shortcut>,
    record_hint: Option<String>,
    autostart: bool,
    autostart_error: Option<String>,
    app_input: String,
    picker_error: Option<String>,
    file_types_input: String,
    file_types_dirty: bool,
    file_types_timer: Option<ComponentTimer>,
    file_types_flush_target: Option<(SettingsChangeCallback, Box<Settings>)>,
    confirmation: Option<Confirmation>,
    on_close: crate::WindowClose,
}

impl Drop for SettingsWindow {
    fn drop(&mut self) {
        self.file_types_timer = None;
        if self.file_types_dirty
            && let Some((on_event, base)) = self.file_types_flush_target.take()
        {
            self.file_types_dirty = false;
            let types = parse_excluded_file_types(&self.file_types_input);
            if types != base.excluded_file_types {
                let mut next = (*base).clone();
                next.excluded_file_types = types;
                on_event.call((base, Box::new(next)));
            }
        }
    }
}

#[derive(Clone)]
pub enum SettingsMessage {
    Close,
    SelectPage(Option<String>),
    ToggleAutostart(bool),
    Record(Shortcut),
    Key(Shortcut, KeyEventInfo),
    Registered(Shortcut, u32),
    ClearShortcut(Shortcut),
    PickApp,
    PickedApp(Result<Option<String>, String>),
    ConfirmationClosed(ContentDialogResult),
    AskRebuild,
    Retention(u64, RetentionChange),
    AppInput(String),
    FileTypesInput(u64, String),
    FileTypesFlush(u64),
    AddApp,
    RemoveApp(String),
}

impl Component for SettingsWindow {
    type Input = SettingsInput;
    type Message = SettingsMessage;

    fn create(input: &Self::Input, _: &ComponentContext<Self>) -> Self {
        Self {
            page: SettingsPage::General,
            recording: None,
            record_hint: None,
            autostart: autostart::enabled(),
            autostart_error: None,
            app_input: String::new(),
            picker_error: None,
            file_types_input: format_excluded_file_types(&input.settings.excluded_file_types),
            file_types_dirty: false,
            file_types_timer: None,
            file_types_flush_target: None,
            confirmation: None,
            settings_revision: input.settings_revision,
            on_close: crate::WindowClose::new(&input.on_close),
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _: &ComponentContext<Self>) {
        self.on_close.update(&input.on_close);
        self.sync_revision(input.settings_revision, &input.settings);
    }

    fn update(&mut self, message: SettingsMessage, context: &ComponentContext<Self>) {
        let input = context.input().clone();
        match message {
            SettingsMessage::Close => {
                self.flush_file_types(&input);
                self.on_close.notify();
            }
            SettingsMessage::SelectPage(tag) => {
                let Some(tag) = tag else { return };
                self.flush_file_types(&input);
                self.recording = None;
                self.record_hint = None;
                self.page = match tag.as_str() {
                    "history" => SettingsPage::History,
                    "privacy" => SettingsPage::Privacy,
                    "about" => SettingsPage::About,
                    _ => SettingsPage::General,
                };
            }
            SettingsMessage::ToggleAutostart(_) if input.recovery.is_some() => {}
            SettingsMessage::ToggleAutostart(value) => match autostart::set_enabled(value) {
                Ok(()) => {
                    self.autostart = value;
                    self.autostart_error = None;
                }
                Err(_) => {
                    self.autostart_error = Some(
                        input
                            .strings
                            .t(
                                "无法更改开机启动，请检查系统启动项设置",
                                "Couldn't update Start with Windows",
                            )
                            .to_owned(),
                    );
                }
            },
            SettingsMessage::Record(action) => {
                if self.recording == Some(action) {
                    self.recording = None;
                } else {
                    self.recording = Some(action);
                }
                self.record_hint = None;
            }
            SettingsMessage::Key(action, event) => {
                self.handle_key(action, event, &input);
            }
            SettingsMessage::Registered(action, id) => {
                if self.recording == Some(action) {
                    self.recording = None;
                    if input
                        .settings
                        .shortcut(action)
                        .is_none_or(|key| key.id() != id)
                    {
                        self.shortcut_conflict(input.strings);
                    }
                }
            }
            SettingsMessage::ClearShortcut(action) => self.clear_shortcut(action, &input),
            SettingsMessage::PickApp => {
                self.picker_error = None;
                let title = input
                    .strings
                    .t("选择要排除的程序", "Select an app to exclude");
                if !context.run_window(move |handle| {
                    let owner = HWND(handle.as_raw() as *mut _);
                    SettingsMessage::PickedApp(
                        pick_executable(owner, title).map_err(|error| error.to_string()),
                    )
                }) {
                    self.picker_error = Some(
                        input
                            .strings
                            .t("无法打开程序选择器", "Cannot open the app picker")
                            .into(),
                    );
                }
            }
            SettingsMessage::PickedApp(result) => match result {
                Ok(Some(path)) => {
                    if std::path::Path::new(&path)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                    {
                        self.add_app(&path, &input);
                    } else {
                        self.picker_error = Some(
                            input
                                .strings
                                .t("请选择 .exe 程序文件", "Choose an .exe file")
                                .into(),
                        );
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    let label = input.strings.t("选择程序失败", "Could not select the app");
                    self.picker_error = Some(format!("{label} · {error}"));
                }
            },
            SettingsMessage::AskRebuild => {
                if input.recovery == Some(RecoveryReason::IncompleteStorage) {
                    self.confirmation = Some(Confirmation::Rebuild);
                }
            }
            SettingsMessage::ConfirmationClosed(result) => {
                let confirmation = self.confirmation.take();
                if result == ContentDialogResult::Primary
                    && confirmation.is_some()
                    && input.recovery == Some(RecoveryReason::IncompleteStorage)
                {
                    input.on_rebuild_history.call(())
                }
            }
            SettingsMessage::Retention(revision, change) => {
                if !input.retention_busy
                    && revision == self.settings_revision
                    && let Some(next) = change.apply(&input.settings)
                {
                    input.emit(next);
                }
            }
            SettingsMessage::AppInput(value) => self.app_input = value,
            SettingsMessage::FileTypesInput(revision, value) => {
                if revision != self.settings_revision || self.file_types_input == value {
                    return;
                }
                self.file_types_input = value;
                self.file_types_dirty = true;
                self.file_types_flush_target =
                    Some((input.on_event.clone(), Box::new(input.settings.clone())));
                self.file_types_timer = Some(context.set_timeout(
                    std::time::Duration::from_millis(350),
                    SettingsMessage::FileTypesFlush(revision),
                ));
            }
            SettingsMessage::FileTypesFlush(revision) => {
                if revision == self.settings_revision {
                    self.flush_file_types(&input);
                }
            }
            SettingsMessage::AddApp => {
                let app = std::mem::take(&mut self.app_input);
                self.add_app(app.trim(), &input);
            }
            SettingsMessage::RemoveApp(app) => {
                let mut next = input.settings.clone();
                let len = next.excluded_apps.len();
                next.excluded_apps
                    .retain(|value| !value.eq_ignore_ascii_case(&app));
                if next.excluded_apps.len() != len {
                    input.emit(next);
                }
            }
        }
    }

    fn view(&self, input: &Self::Input, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        context.window_title(strings.t("Clipmini 设置", "Clipmini Settings"));
        context.window_visuals(crate::ui::with_window_icon(
            WindowVisuals::new()
                .client_size(SETTINGS_WIDTH, SETTINGS_HEIGHT)
                .backdrop(SystemBackdrop::Mica)
                .theme(crate::ui::theme::window()),
        ));

        let page = match self.page {
            SettingsPage::General => self.general_page(input, context),
            SettingsPage::History => self.history_page(input, context),
            SettingsPage::Privacy => self.privacy_page(input, context),
            SettingsPage::About => self.about_page(input),
        };

        let recording = self.recording.filter(|_| input.editable);
        let registered = recording
            .map(|action| context.callback(move |id| SettingsMessage::Registered(action, id)));
        context.use_effect("registered-shortcut", recording, move || {
            registered
                .map(|callback| Box::new(hotkey::record_registered(callback)) as Box<dyn FnOnce()>)
        });
        let key_event = context.forward();
        let key_handler = RoutedCallback::new(move |event: KeyEventInfo| {
            if let Some(action) = recording {
                key_event.call(SettingsMessage::Key(action, event));
                return true;
            }
            false
        });

        let nav = NavigationView::new()
            .pane_display_mode(NavigationViewPaneDisplayMode::Left)
            .open_pane_length(156.0)
            .is_pane_toggle_button_visible(false)
            .is_back_button_visible(NavigationViewBackButtonVisible::Collapsed)
            .is_settings_visible(false)
            .pane_title("Clipmini")
            .menu_items((
                NavigationViewItem::new()
                    .content(font::label(strings.t("通用", "General")))
                    .tag("general")
                    .is_selected(self.page == SettingsPage::General),
                NavigationViewItem::new()
                    .content(font::label(strings.t("历史", "History")))
                    .tag("history")
                    .is_selected(self.page == SettingsPage::History),
                NavigationViewItem::new()
                    .content(font::label(strings.t("隐私", "Privacy")))
                    .tag("privacy")
                    .is_selected(self.page == SettingsPage::Privacy),
                NavigationViewItem::new()
                    .content(font::label(strings.t("关于", "About")))
                    .tag("about")
                    .is_selected(self.page == SettingsPage::About),
            ))
            .content(ScrollViewer::new().content(page))
            .on_selected_tag_changed(context.callback(|tag: Option<Rc<str>>| {
                SettingsMessage::SelectPage(tag.map(|tag| tag.to_string()))
            }));

        let dialog = ContentDialog::new()
            .title(strings.rebuild_history())
            .content(
                TextBlock::new()
                    .text(strings.rebuild_warning())
                    .text_wrapping(TextWrapping::Wrap)
                    .ui_font(),
            )
            .primary_button_text(strings.t("重建历史库", "Rebuild history"))
            .close_button_text(strings.cancel())
            .default_button(ContentDialogButton::Close)
            .is_open(self.confirmation.is_some())
            .on_closed(context.callback(SettingsMessage::ConfirmationClosed));

        let footer = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .horizontal_alignment(HorizontalAlignment::Right)
            .margin(Thickness::new(0.0, 0.0, 24.0, 16.0))
            .children((Button::new()
                .content(font::label(strings.t("关闭", "Close")))
                .on_click(context.message(SettingsMessage::Close)),));

        let mut banner_items: Vec<View> = Vec::new();
        if let Some(reason) = input.recovery {
            let mut warning = reason.message(strings).to_owned();
            if reason != RecoveryReason::Pending {
                warning = format!("{} · {warning}", strings.recovery_protected());
            }
            if let Some(detail) = &input.load_error {
                warning.push_str(&format!(" {detail}"));
            }
            let action = |label, callback| -> View {
                Button::new()
                    .content(font::label(label))
                    .on_click(callback)
                    .into()
            };
            let mut actions = vec![action(strings.open_data_dir(), input.on_open_dir.clone())];
            if reason == RecoveryReason::IncompleteStorage {
                actions.push(action(
                    strings.recheck_storage(),
                    input.on_retry_history.clone(),
                ));
                actions.push(action(
                    strings.rebuild_history(),
                    context.message(SettingsMessage::AskRebuild),
                ));
            } else {
                actions.push(action(
                    strings.reload_settings(),
                    input.on_reload_settings.clone(),
                ));
                actions.push(
                    Button::new()
                        .content(font::label(strings.save_current()))
                        .is_enabled(input.editable && input.storage_error.is_none())
                        .on_click(input.on_recover.clone())
                        .into(),
                );
            }
            banner_items.push(
                StackPanel::new()
                    .margin(Thickness::new(16.0, 12.0, 16.0, 4.0))
                    .spacing(8.0)
                    .children((
                        TextBlock::new()
                            .text(warning)
                            .text_wrapping(TextWrapping::Wrap)
                            .ui_font(),
                        StackPanel::new()
                            .orientation(Orientation::Horizontal)
                            .spacing(8.0)
                            .children(actions),
                    ))
                    .into(),
            );
        }
        if let Some(error) = &input.storage_error
            && input.recovery != Some(RecoveryReason::IncompleteStorage)
        {
            banner_items.push(
                Grid::new()
                    .columns([GridLength::STAR, GridLength::Auto])
                    .column_spacing(8.0)
                    .margin(Thickness::new(16.0, 12.0, 16.0, 4.0))
                    .children((
                        TextBlock::new()
                            .text(error.clone())
                            .foreground(ThemeBrush::SystemCritical)
                            .text_wrapping(TextWrapping::Wrap)
                            .vertical_alignment(VerticalAlignment::Center)
                            .ui_font()
                            .grid_column(0),
                        Button::new()
                            .content(font::label(strings.retry_history()))
                            .on_click(input.on_retry_history.clone())
                            .grid_column(1),
                    ))
                    .into(),
            );
        }
        if let Some(error) = &input.action_error {
            let persistent = !input.retryable && error == strings.session_listener_failed();
            if persistent {
                banner_items.push(
                    TextBlock::new()
                        .text(error.clone())
                        .foreground(ThemeBrush::SystemCritical)
                        .text_wrapping(TextWrapping::Wrap)
                        .margin(Thickness::new(16.0, 12.0, 16.0, 4.0))
                        .ui_font()
                        .into(),
                );
            } else {
                let action_label = if input.retryable {
                    strings.retry()
                } else {
                    strings.t("知道了", "Dismiss")
                };
                banner_items.push(
                    Grid::new()
                        .columns([GridLength::STAR, GridLength::Auto])
                        .margin(Thickness::new(16.0, 12.0, 16.0, 4.0))
                        .children((
                            TextBlock::new()
                                .text(error.clone())
                                .foreground(ThemeBrush::SystemCritical)
                                .text_wrapping(TextWrapping::Wrap)
                                .vertical_alignment(VerticalAlignment::Center)
                                .ui_font()
                                .grid_column(0),
                            Button::new()
                                .content(font::label(action_label))
                                .on_click(input.on_retry.clone())
                                .grid_column(1),
                        ))
                        .into(),
                );
            }
        }
        let banner = StackPanel::new().children(banner_items);
        let root = Grid::new()
            .rows([GridLength::Auto, GridLength::STAR, GridLength::Auto])
            .children((banner.grid_row(0), nav.grid_row(1), footer.grid_row(2)));

        Border::new()
            .content(root)
            .on_preview_key_down(key_handler)
            .content_dialog(dialog)
    }
}

impl SettingsWindow {
    fn sync_revision(&mut self, revision: u64, settings: &Settings) {
        if revision == self.settings_revision {
            return;
        }
        self.settings_revision = revision;
        self.recording = None;
        self.record_hint = None;
        self.confirmation = None;
        self.autostart_error = None;
        self.app_input.clear();
        self.picker_error = None;
        self.file_types_input = format_excluded_file_types(&settings.excluded_file_types);
        self.file_types_dirty = false;
        self.file_types_timer = None;
        self.file_types_flush_target = None;
    }

    fn flush_file_types(&mut self, input: &SettingsInput) {
        self.file_types_timer = None;
        if !self.file_types_dirty {
            return;
        }
        self.file_types_dirty = false;
        self.file_types_flush_target = None;
        let types = parse_excluded_file_types(&self.file_types_input);
        if types != input.settings.excluded_file_types {
            let mut next = input.settings.clone();
            next.excluded_file_types = types;
            input.emit(next);
        }
    }

    fn add_app(&mut self, value: &str, input: &SettingsInput) {
        self.picker_error = None;
        if value.is_empty()
            || input
                .settings
                .excluded_apps
                .iter()
                .any(|app| app.eq_ignore_ascii_case(value))
        {
            return;
        }
        let mut next = input.settings.clone();
        next.excluded_apps.push(value.to_owned());
        input.emit(next);
    }

    fn clear_shortcut(&mut self, action: Shortcut, input: &SettingsInput) {
        self.recording = None;
        self.record_hint = None;
        if input.settings.shortcut(action).is_some() {
            let mut next = input.settings.clone();
            next.set_shortcut(action, None);
            input.emit(next);
        }
    }

    fn shortcut_conflict(&mut self, strings: Strings) {
        self.recording = None;
        self.record_hint = Some(
            strings
                .t(
                    "快捷键与另一项冲突，已保留原快捷键。",
                    "Another action uses this shortcut. Your previous shortcut was kept.",
                )
                .to_owned(),
        );
    }

    fn handle_key(&mut self, action: Shortcut, event: KeyEventInfo, input: &SettingsInput) {
        if self.recording != Some(action)
            || event.status.is_released
            || event.status.was_down
            || event.status.repeat_count > 1
        {
            return;
        }
        let strings = input.strings;
        if event.key == VirtualKey::ESCAPE {
            self.recording = None;
            self.record_hint = None;
            return;
        }
        if event.modifiers == InputModifiers::NONE
            && (event.key == VirtualKey::BACK || event.key == VirtualKey::DELETE)
        {
            self.clear_shortcut(action, input);
            return;
        }
        if is_modifier_key(event.key) {
            return;
        }
        let mut modifiers = Modifiers::empty();
        if event.modifiers.contains(InputModifiers::CONTROL) {
            modifiers |= Modifiers::CONTROL;
        }
        if event.modifiers.contains(InputModifiers::ALT) {
            modifiers |= Modifiers::ALT;
        }
        if event.modifiers.contains(InputModifiers::WINDOWS) {
            modifiers |= Modifiers::META;
        }
        if event.modifiers.contains(InputModifiers::SHIFT) {
            modifiers |= Modifiers::SHIFT;
        }
        if !modifiers.intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::META) {
            self.record_hint = Some(
                strings
                    .t("需包含 Ctrl、Alt 或 Win", "Include Ctrl, Alt or Win")
                    .to_owned(),
            );
            return;
        }
        let Some(code) = hotkey_code(event.key) else {
            self.record_hint = Some(
                strings
                    .t("这个键不能用作快捷键", "This key can't be used")
                    .to_owned(),
            );
            return;
        };
        let hotkey = HotKey::new(Some(modifiers), code);
        if reserved_paste_shortcut(&hotkey) {
            self.recording = None;
            self.record_hint = Some(
                strings
                    .t(
                        "Ctrl+V 用于粘贴，请换一个快捷键",
                        "Ctrl+V is reserved for pasting. Choose another shortcut.",
                    )
                    .to_owned(),
            );
            return;
        }
        if Shortcut::ALL
            .into_iter()
            .any(|other| other != action && input.settings.shortcut(other) == Some(hotkey))
        {
            self.shortcut_conflict(strings);
            return;
        }
        let mut next = input.settings.clone();
        next.set_shortcut(action, Some(hotkey));
        input.emit(next);
        self.recording = None;
        self.record_hint = None;
    }

    fn general_page(&self, input: &SettingsInput, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        let settings = &input.settings;

        let autostart_toggle = ToggleSwitch::new()
            .header(
                TextBlock::new()
                    .text(strings.t("开机时自动启动", "Start with Windows"))
                    .ui_font(),
            )
            .on_content(font::label(strings.t("开", "On")))
            .off_content(font::label(strings.t("关", "Off")))
            .is_enabled(input.editable && input.recovery.is_none())
            .is_on(self.autostart)
            .on_toggled(context.callback(SettingsMessage::ToggleAutostart));

        let visible_index = settings
            .visible_rows
            .clamp(*VISIBLE_ROWS.start(), *VISIBLE_ROWS.end())
            - *VISIBLE_ROWS.start();
        let visible_items: Vec<String> = VISIBLE_ROWS.map(|rows| rows.to_string()).collect();
        let visible_setting = settings.clone();
        let visible_event = input.on_event.clone();
        let visible_rows = ComboBox::new()
            .is_enabled(input.editable)
            .header(
                TextBlock::new()
                    .text(strings.t("历史面板行数", "Visible rows"))
                    .ui_font(),
            )
            .items_source(visible_items)
            .selected_index(visible_index)
            .width(CONTROL_WIDTH)
            .on_selection_changed(Callback::new(move |index: Option<usize>| {
                let Some(index) = index else { return };
                let rows = *VISIBLE_ROWS.start() + index;
                if !VISIBLE_ROWS.contains(&rows) || rows == visible_setting.visible_rows {
                    return;
                }
                let mut next = visible_setting.clone();
                next.visible_rows = rows;
                visible_event.call((Box::new(visible_setting.clone()), Box::new(next)));
            }));

        let scale = settings.panel_scale.clamp(SCALE_MIN, SCALE_MAX);
        let scale_setting = settings.clone();
        let scale_event = input.on_event.clone();
        let scale_slider = Slider::new()
            .is_enabled(input.editable)
            .header(
                TextBlock::new()
                    .text(strings.t("面板大小", "Panel size"))
                    .ui_font(),
            )
            .minimum(SCALE_MIN as f64)
            .maximum(SCALE_MAX as f64)
            .step_frequency(SCALE_STEP as f64)
            .value(scale as f64)
            .width(CONTROL_WIDTH - 60.0)
            .on_value_changed(Callback::new(move |value: f64| {
                if !value.is_finite() {
                    return;
                }
                let snapped = ((value.round() as isize + SCALE_STEP / 2) / SCALE_STEP) * SCALE_STEP;
                let snapped = snapped.clamp(SCALE_MIN, SCALE_MAX);
                if snapped == scale_setting.panel_scale {
                    return;
                }
                let mut next = scale_setting.clone();
                next.panel_scale = snapped;
                scale_event.call((Box::new(scale_setting.clone()), Box::new(next)));
            }));

        let mut startup = vec![autostart_toggle.into()];
        if let Some(error) = &self.autostart_error {
            startup.push(
                TextBlock::new()
                    .text(error.clone())
                    .foreground(ThemeBrush::SystemCritical)
                    .text_wrapping(TextWrapping::Wrap)
                    .ui_font()
                    .into(),
            );
        }
        let mut shortcuts: Vec<View> = Shortcut::ALL
            .into_iter()
            .map(|action| self.shortcut_row(action, input, context))
            .collect();
        shortcuts.push(hint(strings.t(
            "全局纯文本粘贴只读取当前剪贴板。成功后，系统剪贴板会变成纯文本。",
            "Global plain text paste uses the current clipboard. After pasting, the clipboard contains only plain text.",
        )));
        if self.recording.is_some() {
            shortcuts.push(hint(strings.t(
                "按下快捷键，按 Esc 取消，按退格键或 Delete 清除。",
                "Press a shortcut, Esc to cancel, or Backspace or Delete to clear.",
            )));
        }
        if let Some(record_hint) = &self.record_hint {
            shortcuts.push(
                TextBlock::new()
                    .text(record_hint.clone())
                    .font_size(13.0)
                    .foreground(ThemeBrush::SystemCritical)
                    .text_wrapping(TextWrapping::Wrap)
                    .ui_font()
                    .into(),
            );
        }
        let families = font::installed_families();
        let selected_family = settings
            .font_family
            .as_deref()
            .and_then(|saved| {
                families
                    .iter()
                    .position(|family| font::same_family(family, saved))
            })
            .map_or(0, |index| index + 1);
        let font_items = cached_font_items(strings, &families);
        let theme_setting = settings.clone();
        let theme_event = input.on_event.clone();
        let theme_combo = ComboBox::new()
            .is_enabled(input.editable)
            .header(
                TextBlock::new()
                    .text(strings.t("外观模式", "Appearance"))
                    .ui_font(),
            )
            .items_source([
                strings.t("跟随系统", "Use system setting"),
                strings.t("浅色", "Light"),
                strings.t("深色", "Dark"),
            ])
            .selected_index(match settings.theme {
                AppTheme::System => 0,
                AppTheme::Light => 1,
                AppTheme::Dark => 2,
            })
            .width(CONTROL_WIDTH)
            .on_selection_changed(Callback::new(move |index: Option<usize>| {
                let Some(index) = index else { return };
                let theme = match index {
                    1 => AppTheme::Light,
                    2 => AppTheme::Dark,
                    _ => AppTheme::System,
                };
                if theme == theme_setting.theme {
                    return;
                }
                let mut next = theme_setting.clone();
                next.theme = theme;
                theme_event.call((Box::new(theme_setting.clone()), Box::new(next)));
            }));
        let font_setting = settings.clone();
        let font_event = input.on_event.clone();
        let font_families = Rc::clone(&families);
        let font_combo = ComboBox::new()
            .is_enabled(input.editable)
            .header(
                TextBlock::new()
                    .text(strings.t("界面字体", "UI font"))
                    .ui_font(),
            )
            .items_source(font_items.iter().cloned())
            .selected_index(selected_family)
            .width(CONTROL_WIDTH)
            .on_selection_changed(Callback::new(move |index: Option<usize>| {
                let Some(index) = index else { return };
                let family = index
                    .checked_sub(1)
                    .and_then(|index| font_families.get(index).cloned());
                if family == font_setting.font_family {
                    return;
                }
                let mut next = font_setting.clone();
                next.font_family = family;
                font_event.call((Box::new(font_setting.clone()), Box::new(next)));
            }));
        let scale_row = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(8.0)
            .children((
                scale_slider,
                TextBlock::new()
                    .text(format!("{scale}%"))
                    .width(40.0)
                    .font_size(13.0)
                    .foreground(ThemeBrush::PrimaryText)
                    .opacity(0.65)
                    .vertical_alignment(VerticalAlignment::Center)
                    .ui_font(),
            ))
            .into();
        page(vec![
            page_title(strings.t("通用", "General")),
            section(strings.t("启动", "Startup"), startup),
            section(strings.t("全局快捷键", "Global shortcuts"), shortcuts),
            section(
                strings.t("外观", "Appearance"),
                vec![
                    theme_combo.into(),
                    font_combo.into(),
                    visible_rows.into(),
                    scale_row,
                ],
            ),
        ])
    }

    fn shortcut_row(
        &self,
        action: Shortcut,
        input: &SettingsInput,
        context: &mut ViewContext<Self>,
    ) -> View {
        let strings = input.strings;
        let label = strings.shortcut_label(action);
        let current = input.settings.shortcut(action);
        let mut value = strings.shortcut_value(&input.settings.shortcuts, action);
        let inactive = input.inactive_shortcuts[action as usize];
        if inactive {
            value = format!("{value} · {}", strings.hotkey_inactive());
        }
        let recording = self.recording == Some(action);
        let record_label = if recording {
            strings.t("取消录制", "Cancel recording")
        } else {
            strings.t("录制", "Record")
        };
        let clear = Button::new()
            .content(font::label(strings.t("清除", "Clear")))
            .is_enabled(input.editable && (current.is_some() || recording))
            .on_click(context.message(SettingsMessage::ClearShortcut(action)));
        Grid::new()
            .columns([GridLength::STAR, GridLength::Auto, GridLength::Auto])
            .children((
                StackPanel::new()
                    .children((
                        font::label(label),
                        TextBlock::new()
                            .text(value)
                            .text_wrapping(TextWrapping::Wrap)
                            .foreground(if inactive {
                                ThemeBrush::SystemCritical
                            } else {
                                ThemeBrush::PrimaryText
                            })
                            .opacity(if inactive { 1.0 } else { 0.7 })
                            .ui_font(),
                    ))
                    .grid_column(0),
                Button::new()
                    .content(font::label(record_label))
                    .is_enabled(input.editable)
                    .on_click(context.message(SettingsMessage::Record(action)))
                    .margin(Thickness::new(8.0, 0.0, 8.0, 0.0))
                    .grid_column(1),
                clear.grid_column(2),
            ))
            .into()
    }

    fn history_page(&self, input: &SettingsInput, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        let settings = &input.settings;

        let revision = input.settings_revision;
        let entries = Limit::Entries.control(input, context);
        let days = Limit::Days.control(input, context);
        let size_box = |label| {
            NumberBox::new()
                .header(font::label(label))
                .minimum(0.0)
                .small_change(1.0)
                .spin_button_placement_mode(NumberBoxSpinButtonPlacementMode::Inline)
                .width(CONTROL_WIDTH)
                .horizontal_alignment(HorizontalAlignment::Left)
                .is_enabled(input.editable && !input.retention_busy)
        };
        let max_size = size_box(strings.t(
            "单条上限 (MiB，0 为不限)",
            "Entry limit (MiB, 0 = unlimited)",
        ))
        .maximum(u32::MAX as f64)
        .value(settings.max_entry_mib as f64)
        .on_value_changed(context.callback(move |value| {
            SettingsMessage::Retention(revision, RetentionChange::Size(value))
        }));
        let capacity = size_box(strings.t(
            "历史总容量上限 (MiB，0 为不限)",
            "Total history limit (MiB, 0 = unlimited)",
        ))
        .maximum((u64::MAX / MIB) as f64)
        .value(settings.retention.max_bytes.unwrap_or(0) as f64 / MIB as f64)
        .on_value_changed(context.callback(move |value| {
            SettingsMessage::Retention(revision, RetentionChange::Capacity(value))
        }));
        let table_setting = settings.clone();
        let table_event = input.on_event.clone();
        let table_index = match settings.table_mode {
            TableMode::TextFirst => 0usize,
            TableMode::RichText => 1usize,
        };
        let table = ComboBox::new()
            .is_enabled(input.editable)
            .header(
                TextBlock::new()
                    .text(strings.t("表格来源", "Spreadsheet sources"))
                    .ui_font(),
            )
            .items_source([
                strings.t("文本优先", "Text first"),
                strings.t("保留富文本", "Keep rich text"),
            ])
            .selected_index(table_index)
            .width(CONTROL_WIDTH)
            .on_selection_changed(Callback::new(move |index: Option<usize>| {
                let Some(index) = index else { return };
                let mode = match index {
                    0 => TableMode::TextFirst,
                    1 => TableMode::RichText,
                    _ => return,
                };
                if mode == table_setting.table_mode {
                    return;
                }
                let mut next = table_setting.clone();
                next.table_mode = mode;
                table_event.call((Box::new(table_setting.clone()), Box::new(next)));
            }));

        let mut items = vec![page_title(strings.t("历史", "History"))];
        let retention = section(
            strings.t("保留规则", "Retention"),
            vec![
                entries, days, max_size.into(), capacity.into(),
                hint(strings.t(
                    "关闭条数或天数限制表示不限。总容量包含正文和摘要，优先保留较新的记录。",
                    "Turn a limit off to keep any number of entries or days. Storage includes content and summaries. Newer entries are kept first.",
                )),
            ],
        );
        items.extend([
            StackPanel::new()
                .keyed_children([keyed(revision, retention)])
                .into(),
            section(
                strings.t("表格复制", "Spreadsheet copies"),
                vec![table.into()],
            ),
            section(
                strings.t("存储", "Storage"),
                vec![
                    hint(input.usage.clone()),
                    Button::new()
                        .content(font::label(strings.t("清空历史…", "Clear history…")))
                        .is_enabled(input.editable && input.recovery.is_none())
                        .on_click(input.on_clear.clone())
                        .into(),
                ],
            ),
        ]);
        page(items)
    }

    fn privacy_page(&self, input: &SettingsInput, context: &mut ViewContext<Self>) -> View {
        let strings = input.strings;
        let settings = &input.settings;

        let mut app_children: Vec<View> = Vec::new();
        if settings.excluded_apps.is_empty() {
            app_children.push(hint(strings.t("未排除任何应用", "No excluded apps")));
        }
        for app in &settings.excluded_apps {
            app_children.push(
                StackPanel::new()
                    .orientation(Orientation::Horizontal)
                    .spacing(8.0)
                    .children((
                        TextBlock::new()
                            .text(app.clone())
                            .width(CONTROL_WIDTH - 80.0)
                            .text_wrapping(TextWrapping::Wrap)
                            .is_text_selection_enabled(true)
                            .vertical_alignment(VerticalAlignment::Center)
                            .ui_font(),
                        Button::new()
                            .content(font::label(strings.t("清理记录", "Clean history")))
                            .is_enabled(input.editable && input.recovery.is_none())
                            .on_click({
                                let cleanup = input.on_cleanup_source.clone();
                                let app = app.clone();
                                Callback::new(move |_| cleanup.call(app.clone()))
                            }),
                        Button::new()
                            .content(font::label(strings.t("移除", "Remove")))
                            .is_enabled(input.editable)
                            .on_click(context.message(SettingsMessage::RemoveApp(app.clone()))),
                    ))
                    .into(),
            );
        }

        let app_box = TextBox::new()
            .is_enabled(input.editable)
            .automation_name(strings.t("要排除的应用名或路径", "App name or path to exclude"))
            .placeholder_text(strings.t("应用名或 .exe 路径", "App name or .exe path"))
            .text(self.app_input.clone())
            .width(CONTROL_WIDTH)
            .on_text_changed(
                context.callback(|text: Rc<str>| SettingsMessage::AppInput(text.to_string())),
            );

        let capture_setting = settings.clone();
        let capture_event = input.on_event.clone();
        let capture_toggle = ToggleSwitch::new()
            .header(
                TextBlock::new()
                    .text(strings.t("启用剪贴板记录", "Enable clipboard recording"))
                    .ui_font(),
            )
            .on_content(font::label(strings.t("开", "On")))
            .off_content(font::label(strings.t("关", "Off")))
            .is_enabled(input.editable)
            .is_on(settings.capture_enabled)
            .on_toggled(Callback::new(move |value: bool| {
                if value == capture_setting.capture_enabled {
                    return;
                }
                let mut next = capture_setting.clone();
                next.capture_enabled = value;
                capture_event.call((Box::new(capture_setting.clone()), Box::new(next)));
            }));

        let revision = input.settings_revision;
        let file_box = Border::new()
            .horizontal_alignment(HorizontalAlignment::Left)
            .content(
                TextBox::new()
                    .is_enabled(input.editable)
                    .automation_name(strings.t("排除文件类型", "Excluded file types"))
                    .placeholder_text(strings.t(
                        "逗号分隔，如 png, html, pdf",
                        "Comma-separated, e.g. png, html, pdf",
                    ))
                    .text(self.file_types_input.clone())
                    .width(CONTROL_WIDTH)
                    .on_text_changed(context.callback(move |text: Rc<str>| {
                        SettingsMessage::FileTypesInput(revision, text.to_string())
                    })),
            )
            .on_lost_focus(
                context.callback(move |_: FocusEventInfo| SettingsMessage::FileTypesFlush(revision)),
            );

        let mut excluded_apps = vec![
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0)
                .children((
                    app_box,
                    Button::new()
                        .content(font::label(strings.t("添加", "Add")))
                        .is_enabled(input.editable && !self.app_input.trim().is_empty())
                        .on_click(context.message(SettingsMessage::AddApp)),
                ))
                .into(),
        ];
        excluded_apps.push(
            Button::new()
                .content(font::label(strings.t("选择程序…", "Choose an app…")))
                .is_enabled(input.editable)
                .on_click(context.message(SettingsMessage::PickApp))
                .into(),
        );
        if let Some(error) = &self.picker_error {
            excluded_apps.push(
                TextBlock::new()
                    .text(error.clone())
                    .font_size(13.0)
                    .foreground(ThemeBrush::SystemCritical)
                    .text_wrapping(TextWrapping::Wrap)
                    .ui_font()
                    .into(),
            );
        }
        excluded_apps.extend(app_children);
        let mut data_children: Vec<View> = vec![capture_toggle.into()];
        if let Some(dir) = crate::platform::storage::data_dir() {
            data_children.push(
                TextBlock::new()
                    .text(dir.display().to_string())
                    .font_size(12.0)
                    .foreground(ThemeBrush::PrimaryText)
                    .opacity(0.65)
                    .is_text_selection_enabled(true)
                    .text_wrapping(TextWrapping::Wrap)
                    .ui_font()
                    .into(),
            );
        }
        data_children.push(
            Button::new()
                .content(font::label(strings.open_data_dir()))
                .on_click(input.on_open_dir.clone())
                .into(),
        );
        data_children.push(hint(strings.t(
            "历史仅保存在本机并加密。",
            "History stays on this PC and is encrypted.",
        )));
        page(vec![
            page_title(strings.t("隐私", "Privacy")),
            section(strings.t("排除应用", "Excluded apps"), excluded_apps),
            section(
                strings.t("排除文件类型", "Excluded file types"),
                vec![file_box.into()],
            ),
            section(strings.t("数据", "Data"), data_children),
        ])
    }

    fn about_page(&self, input: &SettingsInput) -> View {
        let strings = input.strings;
        let settings = &input.settings;

        let auto_setting = settings.clone();
        let auto_event = input.on_event.clone();
        let auto_update = ToggleSwitch::new()
            .is_enabled(input.editable)
            .header(
                TextBlock::new()
                    .text(strings.t("自动检查更新", "Check for updates automatically"))
                    .ui_font(),
            )
            .on_content(font::label(strings.t("开", "On")))
            .off_content(font::label(strings.t("关", "Off")))
            .is_on(settings.auto_check_updates)
            .on_toggled(Callback::new(move |value: bool| {
                if value == auto_setting.auto_check_updates {
                    return;
                }
                let mut next = auto_setting.clone();
                next.auto_check_updates = value;
                auto_event.call((Box::new(auto_setting.clone()), Box::new(next)));
            }));

        let state = input.update_state;
        let protected = input.recovery.is_some();
        let can_check = !protected
            && !matches!(
                state,
                UpdateUiState::Checking
                    | UpdateUiState::Probing
                    | UpdateUiState::Downloading
                    | UpdateUiState::Installing
            );
        let mut buttons: Vec<View> = vec![
            Button::new()
                .content(font::label(strings.t("立即检查", "Check now")))
                .is_enabled(can_check)
                .on_click(input.on_check_updates.clone())
                .into(),
        ];
        let mut updates = vec![auto_update.into()];
        let release = input.update_release.as_ref();
        let status = if state == UpdateUiState::ManualAvailable
            && release.is_some_and(|r| r.invalid_checksums)
        {
            strings.verification_failed()
        } else {
            strings.update_state(state)
        };
        let action = UpdateAction::for_state(state, input.can_cancel_install);
        let busy = matches!(
            state,
            UpdateUiState::Checking
                | UpdateUiState::Probing
                | UpdateUiState::Downloading
                | UpdateUiState::Installing
        );
        let show_repair_button =
            input.legacy_uninstaller && input.can_repair_uninstaller && action == UpdateAction::None && !busy;
        match action {
            UpdateAction::Install | UpdateAction::Cancel => {
                let label = if action == UpdateAction::Cancel {
                    strings.t("取消更新", "Cancel update")
                } else {
                    strings.t("下载并安装", "Download and install")
                };
                buttons.push(
                    Button::new()
                        .style(ButtonStyle::Accent)
                        .content(font::label(label))
                        .is_enabled(!protected || action == UpdateAction::Cancel)
                        .on_click(input.on_install_update.clone())
                        .into(),
                );
            }
            UpdateAction::Manual => {
                // A truncated scan cannot establish that its best tag is the latest.
                let verified = release.filter(|_| state != UpdateUiState::Truncated);
                buttons.push(releases_link(strings, verified));
            }
            UpdateAction::None => {
                if show_repair_button {
                    buttons.push(
                        Button::new()
                            .style(ButtonStyle::Accent)
                            .content(font::label(strings.upgrade_uninstaller()))
                            .is_enabled(!protected)
                            .on_click(input.on_repair_uninstaller.clone())
                            .into(),
                    );
                }
            }
        }
        updates.push(
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0)
                .children(buttons)
                .into(),
        );
        if state != UpdateUiState::Idle || input.update_status.is_empty() {
            updates.push(hint(status));
        }
        if !input.update_status.is_empty()
            && input.update_status != status
            && state != UpdateUiState::Truncated
        {
            updates.push(hint(input.update_status.clone()));
        }
        if input.legacy_uninstaller {
            let legacy_hint = if action == UpdateAction::Install {
                strings.legacy_uninstaller_with_update()
            } else if show_repair_button {
                strings.legacy_uninstaller_auto()
            } else {
                strings.legacy_uninstaller()
            };
            updates.push(hint(legacy_hint));
            if action != UpdateAction::Manual {
                updates.push(releases_link(strings, release));
            }
        }

        let repo = HyperlinkButton::new()
            .navigate_uri(REPO_URL)
            .expect("valid repository URL")
            .content(font::label("github.com/UnsplashZ/Clipmini"))
            .margin(Thickness {
                left: -12.0,
                top: 0.0,
                right: 0.0,
                bottom: 0.0,
            });

        page(vec![
            page_title(strings.t("关于", "About")),
            StackPanel::new()
                .spacing(8.0)
                .children((
                    TextBlock::new()
                        .text("Clipmini")
                        .font_size(24.0)
                        .font_weight(FontWeight::SEMI_BOLD)
                        .ui_font(),
                    hint(format!(
                        "{} {}",
                        strings.t("版本", "Version"),
                        env!("CARGO_PKG_VERSION")
                    )),
                    repo,
                ))
                .into(),
            section(strings.t("更新", "Updates"), updates),
        ])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdateAction {
    None,
    Install,
    Cancel,
    Manual,
}

impl UpdateAction {
    fn for_state(state: UpdateUiState, can_cancel: bool) -> Self {
        match state {
            UpdateUiState::Installable => Self::Install,
            UpdateUiState::Downloading if can_cancel => Self::Cancel,
            UpdateUiState::ManualAvailable | UpdateUiState::Truncated => Self::Manual,
            _ => Self::None,
        }
    }
}

fn cached_font_items(strings: Strings, families: &[String]) -> Rc<[Rc<str>]> {
    use std::cell::RefCell;
    thread_local! {
        static CACHE_EN: RefCell<Option<Rc<[Rc<str>]>>> = const { RefCell::new(None) };
        static CACHE_ZH: RefCell<Option<Rc<[Rc<str>]>>> = const { RefCell::new(None) };
    }
    let cache = if strings.zh() { &CACHE_ZH } else { &CACHE_EN };
    cache.with(|slot| {
        if let Some(items) = slot.borrow().as_ref() {
            return Rc::clone(items);
        }
        let items: Rc<[Rc<str>]> =
            std::iter::once(Rc::from(strings.t("系统默认", "System default")))
                .chain(
                    families
                        .iter()
                        .map(|family| Rc::<str>::from(family.as_str())),
                )
                .collect();
        *slot.borrow_mut() = Some(Rc::clone(&items));
        items
    })
}

fn releases_url(release: Option<&ReleaseInfo>) -> String {
    release
        .and_then(ReleaseInfo::release_page_url)
        .unwrap_or_else(|| format!("{REPO_URL}/releases"))
}

fn releases_link(strings: Strings, release: Option<&ReleaseInfo>) -> View {
    HyperlinkButton::new()
        .navigate_uri(releases_url(release))
        .expect("validated GitHub release URL")
        .content(font::label(strings.release_page()))
        .into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Limit {
    Entries,
    Days,
}

impl Limit {
    fn value(self, settings: &Settings) -> usize {
        match self {
            Self::Entries => settings.retention.max_entries,
            Self::Days => settings.retention.max_age_days as usize,
        }
    }

    fn default_value(self) -> usize {
        match self {
            Self::Entries => DEFAULT_MAX_ENTRIES,
            Self::Days => DEFAULT_MAX_AGE_DAYS as usize,
        }
    }

    fn maximum(self) -> usize {
        match self {
            Self::Entries => usize::MAX,
            Self::Days => u32::MAX as usize,
        }
    }

    fn control(self, input: &SettingsInput, context: &mut ViewContext<SettingsWindow>) -> View {
        let revision = input.settings_revision;
        let value = self.value(&input.settings);
        let on = value != 0;
        let strings = input.strings;
        let label = match self {
            Self::Entries => strings.limit_entries(),
            Self::Days => strings.limit_days(),
        };
        let toggle = ToggleSwitch::new()
            .header(font::label(label))
            .on_content(font::label(strings.t("开", "On")))
            .off_content(font::label(strings.t("不限", "Unlimited")))
            .is_enabled(input.editable && !input.retention_busy)
            .is_on(on)
            .on_toggled(context.callback(move |enabled| {
                SettingsMessage::Retention(revision, RetentionChange::Toggle(self, enabled))
            }));
        let number = NumberBox::new()
            .automation_name(label)
            .minimum(1.0)
            .maximum(self.maximum() as f64)
            .small_change(1.0)
            .spin_button_placement_mode(NumberBoxSpinButtonPlacementMode::Inline)
            .value(if on { value } else { self.default_value() } as f64)
            .width(150.0)
            .is_enabled(input.editable && on && !input.retention_busy)
            .vertical_alignment(VerticalAlignment::Bottom)
            .on_value_changed(context.callback(move |v| {
                SettingsMessage::Retention(revision, RetentionChange::Number(self, v))
            }));
        StackPanel::new()
            .orientation(Orientation::Horizontal)
            .spacing(12.0)
            .children((toggle, number))
            .into()
    }
}

#[derive(Clone, Copy)]
pub enum RetentionChange {
    Toggle(Limit, bool),
    Number(Limit, Option<f64>),
    Size(Option<f64>),
    Capacity(Option<f64>),
}

impl RetentionChange {
    fn apply(self, settings: &Settings) -> Option<Settings> {
        let mut next = settings.clone();
        match self {
            Self::Toggle(limit, _) | Self::Number(limit, _) => {
                let current = limit.value(settings);
                let value = match self {
                    Self::Toggle(_, enabled) if enabled != (current != 0) => {
                        if enabled {
                            limit.default_value()
                        } else {
                            0
                        }
                    }
                    Self::Number(_, Some(n))
                        if current != 0 && n.is_finite() && n != current as f64 =>
                    {
                        n.round().clamp(1.0, limit.maximum() as f64) as usize
                    }
                    _ => return None,
                };
                match limit {
                    Limit::Entries => next.retention.max_entries = value,
                    Limit::Days => next.retention.max_age_days = value as u32,
                }
            }
            Self::Size(Some(n))
                if n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n <= u32::MAX as f64 =>
            {
                next.max_entry_mib = n as u32;
            }
            Self::Capacity(Some(0.0)) => next.retention.max_bytes = None,
            Self::Capacity(Some(n)) if n > 0.0 && n.fract() == 0.0 => {
                // Loading a byte limit into the NumberBox can lose precision.
                if settings
                    .retention
                    .max_bytes
                    .is_some_and(|bytes| bytes as f64 / MIB as f64 == n)
                {
                    return None;
                }
                next.retention.max_bytes = Some((n as u64).checked_mul(MIB)?);
            }
            _ => return None,
        }
        (next != *settings).then_some(next)
    }
}

fn pick_executable(owner: HWND, title: &str) -> windows::core::Result<Option<String>> {
    let title: Vec<u16> = title.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            dialog.GetOptions()? | FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST | FOS_DONTADDTORECENT,
        )?;
        dialog.SetTitle(PCWSTR(title.as_ptr()))?;
        dialog.SetFileName(w!("*.exe"))?;
        if let Err(error) = dialog.Show(Some(owner)) {
            if error.code() == windows::core::HRESULT::from(ERROR_CANCELLED) {
                return Ok(None);
            }
            return Err(error);
        }
        let path = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let result = path.to_string();
        CoTaskMemFree(Some(path.0 as _));
        Ok(Some(result?))
    }
}

fn is_modifier_key(key: VirtualKey) -> bool {
    matches!(key.0, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5)
}

fn hotkey_code(key: VirtualKey) -> Option<Code> {
    let name = match key.0 {
        0x41..=0x5A => format!("Key{}", char::from_u32(key.0)?),
        0x30..=0x39 => format!("Digit{}", key.0 - 0x30),
        0x70..=0x87 => format!("F{}", key.0 - 0x6F),
        0x60..=0x69 => format!("Numpad{}", key.0 - 0x60),
        0x08 => "Backspace".to_owned(),
        0x09 => "Tab".to_owned(),
        0x0D => "Enter".to_owned(),
        0x20 => "Space".to_owned(),
        0x21 => "PageUp".to_owned(),
        0x22 => "PageDown".to_owned(),
        0x23 => "End".to_owned(),
        0x24 => "Home".to_owned(),
        0x25 => "ArrowLeft".to_owned(),
        0x26 => "ArrowUp".to_owned(),
        0x27 => "ArrowRight".to_owned(),
        0x28 => "ArrowDown".to_owned(),
        0x2D => "Insert".to_owned(),
        0x2E => "Delete".to_owned(),
        0x6A => "NumpadMultiply".to_owned(),
        0x6B => "NumpadAdd".to_owned(),
        0x6D => "NumpadSubtract".to_owned(),
        0x6E => "NumpadDecimal".to_owned(),
        0x6F => "NumpadDivide".to_owned(),
        0xBA => "Semicolon".to_owned(),
        0xBB => "Equal".to_owned(),
        0xBC => "Comma".to_owned(),
        0xBD => "Minus".to_owned(),
        0xBE => "Period".to_owned(),
        0xBF => "Slash".to_owned(),
        0xC0 => "Backquote".to_owned(),
        0xDB => "BracketLeft".to_owned(),
        0xDC => "Backslash".to_owned(),
        0xDD => "BracketRight".to_owned(),
        0xDE => "Quote".to_owned(),
        0xE2 => "IntlBackslash".to_owned(),
        _ => return None,
    };
    Code::from_str(&name).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_round_trip_unlimited_and_ignore_number_box_hydration() {
        for (field, default) in [(Limit::Entries, 500), (Limit::Days, 7)] {
            let mut settings = Settings::default();
            settings.retention.max_entries = 0;
            settings.retention.max_age_days = 0;
            let toggle = |on| RetentionChange::Toggle(field, on);
            let number = |n| RetentionChange::Number(field, Some(n));
            assert!(toggle(false).apply(&settings).is_none());
            assert!(number(default as f64).apply(&settings).is_none());
            let enabled = toggle(true).apply(&settings).unwrap();
            assert_eq!(field.value(&enabled), default);
            assert!(number(default as f64).apply(&enabled).is_none());
            assert!(number(f64::NAN).apply(&enabled).is_none());
            let large = number(10_000.0).apply(&enabled).unwrap();
            assert_eq!(field.value(&large), 10_000);
            let minimum = number(0.0).apply(&enabled).unwrap();
            assert_eq!(field.value(&minimum), 1);
            assert!(toggle(true).apply(&minimum).is_none());
            assert_eq!(toggle(false).apply(&minimum).unwrap(), settings);
        }
    }

    #[test]
    fn size_limits_accept_custom_mib_and_zero_without_overflow() {
        let size = |mib| RetentionChange::Size(Some(mib));
        let capacity = |mib| RetentionChange::Capacity(Some(mib));
        let settings = size(1024.0).apply(&Settings::default()).unwrap();
        assert_eq!(settings.max_entry_bytes(), 1024 * MIB);
        let unlimited = size(0.0).apply(&settings).unwrap();
        assert_eq!(unlimited.max_entry_bytes(), u64::MAX);

        for mib in [1, 256, 2049, u64::MAX / MIB] {
            let limited = capacity(mib as f64).apply(&unlimited).unwrap();
            assert_eq!(limited.retention.max_bytes, Some(mib * MIB));
            assert!(capacity(mib as f64).apply(&limited).is_none());
            assert_eq!(capacity(0.0).apply(&limited).unwrap(), unlimited);
        }

        let mut custom = unlimited;
        let bytes = (u64::MAX / MIB) * MIB - 1;
        custom.retention.max_bytes = Some(bytes);
        assert!(capacity(bytes as f64 / MIB as f64).apply(&custom).is_none());
        for invalid in [
            -1.0,
            1.5,
            f64::NAN,
            f64::INFINITY,
            (u64::MAX / MIB + 1) as f64,
        ] {
            assert!(capacity(invalid).apply(&custom).is_none());
            assert!(size(invalid).apply(&custom).is_none());
        }
    }

    #[test]
    fn revision_resets_transient_drafts_and_file_type_edits_after_rollback() {
        let mut window = SettingsWindow {
            settings_revision: 10,
            page: SettingsPage::Privacy,
            recording: Some(Shortcut::Panel),
            record_hint: Some("conflict".into()),
            autostart: false,
            autostart_error: None,
            app_input: "draft".into(),
            picker_error: Some("error".into()),
            file_types_input: "tmp, ".into(),
            file_types_dirty: true,
            file_types_timer: None,
            file_types_flush_target: None,
            confirmation: Some(Confirmation::Rebuild),
            on_close: crate::WindowClose(None),
        };
        let settings = Settings {
            excluded_file_types: vec!["png".into(), "html".into()],
            ..Default::default()
        };
        window.sync_revision(10, &settings);
        assert_eq!(window.file_types_input, "tmp, ");
        assert!(window.file_types_dirty);
        window.sync_revision(11, &settings);
        assert_eq!(window.file_types_input, "png, html");
        assert!(!window.file_types_dirty);
        assert!(window.app_input.is_empty() && window.picker_error.is_none());
        assert!(window.recording.is_none() && window.record_hint.is_none());
        assert!(window.confirmation.is_none());
        assert!(window.page == SettingsPage::Privacy);
    }

    #[test]
    fn recovery_distinguishes_missing_settings_and_orphaned_storage() {
        for zh in [false, true] {
            let strings = Strings::new(zh);
            let missing = RecoveryReason::MissingSettings.message(strings);
            assert!(missing.contains(strings.t("排除规则", "Exclusion")));
            assert_ne!(missing, RecoveryReason::DamagedSettings.message(strings));
            assert_ne!(missing, RecoveryReason::Retention.message(strings));
            let incomplete = RecoveryReason::IncompleteStorage.message(strings);
            assert!(incomplete.contains("WAL") && incomplete.contains("history.db"));
            assert!(incomplete.contains(strings.t("备份", "backup")));
            assert_ne!(strings.rebuild_history(), strings.save_current());
        }
    }

    #[test]
    fn manual_or_partial_checks_never_install_and_only_downloads_allow_cancellation() {
        use UpdateAction::*;
        use UpdateUiState::*;
        for cancel in [false, true] {
            assert_eq!(UpdateAction::for_state(Truncated, cancel), Manual);
            assert_eq!(UpdateAction::for_state(ManualAvailable, cancel), Manual);
            assert_eq!(UpdateAction::for_state(Installable, cancel), Install);
            assert_eq!(UpdateAction::for_state(Installing, cancel), None);
            assert_eq!(
                UpdateAction::for_state(Downloading, cancel),
                if cancel { Cancel } else { None }
            );
            let strings = Strings::new(cancel);
            assert_ne!(
                strings.update_state(Truncated),
                strings.update_state(UpToDate)
            );
            assert_ne!(strings.verification_failed(), strings.update_state(Failed));
        }
    }

    #[test]
    fn release_links_require_a_matching_version_and_valid_tag() {
        let mut release = ReleaseInfo {
            version: crate::platform::update::Version::parse("1.2.3").unwrap(),
            tag: "v1.2.3".into(),
            download_name: None,
            download_url: None,
            setup_name: None,
            setup_url: None,
            checksums_url: None,
            invalid_checksums: false,
        };
        assert_eq!(
            releases_url(Some(&release)),
            format!("{REPO_URL}/releases/tag/v1.2.3")
        );
        for tag in ["v1.2.4", "../untrusted", "https://invalid.example"] {
            release.tag = tag.into();
            assert_eq!(releases_url(Some(&release)), format!("{REPO_URL}/releases"));
        }
    }
}
