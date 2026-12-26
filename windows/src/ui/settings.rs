//! Settings window: General, History, Privacy and About.

use std::rc::Rc;
use std::str::FromStr;

use clipmini::constants::MIB;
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
    AppTheme, MAX_ENTRY_MAX_MIB, MAX_ENTRY_MIN_MIB, RETENTION_MAX_DAYS, RETENTION_MAX_ENTRIES,
    RETENTION_MIN_DAYS, RETENTION_MIN_ENTRIES, SCALE_MAX, SCALE_MIN, SCALE_STEP, SETTINGS_HEIGHT,
    SETTINGS_WIDTH, Settings, Shortcut, TableMode, VISIBLE_ROWS, format_excluded_file_types,
    parse_excluded_file_types, reserved_paste_shortcut,
};
use crate::platform::{autostart, hotkey};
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

#[derive(Clone, PartialEq)]
pub struct SettingsInput {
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
    pub on_event: Callback<Box<Settings>>,
    pub on_close: Callback<()>,
    pub on_open_dir: Callback<()>,
    pub on_clear: Callback<()>,
    pub on_check_updates: Callback<()>,
    pub on_install_update: Callback<()>,
    pub update_available: bool,
    pub update_busy: bool,
    pub can_cancel_install: bool,
    pub update_status: String,
    pub usage: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsPage {
    General,
    History,
    Privacy,
    About,
}

pub struct SettingsWindow {
    page: SettingsPage,
    recording: Option<Shortcut>,
    record_hint: Option<String>,
    autostart: bool,
    autostart_error: Option<String>,
    app_input: String,
    picker_error: Option<String>,
    file_types_input: String,
    clear_dialog_open: bool,
    on_close: crate::WindowClose,
}

#[derive(Clone)]
pub enum SettingsMessage {
    Close,
    SelectPage(Option<Rc<str>>),
    ToggleAutostart(bool),
    Record(Shortcut),
    Key(Shortcut, KeyEventInfo),
    Registered(Shortcut, u32),
    ClearShortcut(Shortcut),
    PickApp,
    PickedApp(Result<Option<String>, String>),
    ClearClosed(ContentDialogResult),
    AskClear,
    AppInput(Rc<str>),
    FileTypesInput(Rc<str>),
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
            clear_dialog_open: false,
            on_close: crate::WindowClose::new(&input.on_close),
        }
    }

    fn input_changed(&mut self, input: &Self::Input, _: &ComponentContext<Self>) {
        self.on_close.update(&input.on_close);
    }

    fn update(&mut self, message: SettingsMessage, context: &ComponentContext<Self>) {
        let input = context.input().clone();
        match message {
            SettingsMessage::Close => self.on_close.notify(),
            SettingsMessage::SelectPage(tag) => {
                let Some(tag) = tag else { return };
                self.recording = None;
                self.record_hint = None;
                self.page = match tag.as_ref() {
                    "history" => SettingsPage::History,
                    "privacy" => SettingsPage::Privacy,
                    "about" => SettingsPage::About,
                    _ => SettingsPage::General,
                };
            }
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
            SettingsMessage::AskClear => self.clear_dialog_open = true,
            SettingsMessage::ClearClosed(result) => {
                self.clear_dialog_open = false;
                if result == ContentDialogResult::Primary {
                    input.on_clear.call(());
                }
            }
            SettingsMessage::AppInput(value) => self.app_input = value.to_string(),
            SettingsMessage::FileTypesInput(value) => {
                self.file_types_input = value.to_string();
                let types = parse_excluded_file_types(&self.file_types_input);
                if types != input.settings.excluded_file_types {
                    let mut next = input.settings.clone();
                    next.excluded_file_types = types;
                    input.on_event.call(Box::new(next));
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
                    input.on_event.call(Box::new(next));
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

        let recording = self.recording;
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
            .on_selected_tag_changed(
                context.callback(|tag: Option<Rc<str>>| SettingsMessage::SelectPage(tag)),
            );

        let dialog = ContentDialog::new()
            .title(strings.clear_title())
            .content(
                TextBlock::new()
                    .text(strings.clear_message())
                    .text_wrapping(TextWrapping::Wrap)
                    .ui_font(),
            )
            .primary_button_text(strings.clear_confirm())
            .close_button_text(strings.cancel())
            .default_button(ContentDialogButton::Close)
            .is_open(self.clear_dialog_open)
            .on_closed(context.callback(SettingsMessage::ClearClosed));

        let footer = StackPanel::new()
            .orientation(Orientation::Horizontal)
            .horizontal_alignment(HorizontalAlignment::Right)
            .margin(Thickness::new(0.0, 0.0, 24.0, 16.0))
            .children((Button::new()
                .content(font::label(strings.t("关闭", "Close")))
                .on_click(context.message(SettingsMessage::Close)),));

        let mut banner_items: Vec<View> = Vec::new();
        if let Some(error) = &input.load_error {
            let warning = strings.t(
                "无法读取 settings.json。请先保存或恢复设置，再启用记录或检查更新。保存将覆盖原设置。",
                "Cannot read settings.json. Save or restore settings before enabling recording or checking updates. Saving replaces the original settings.",
            );
            banner_items.push(
                TextBlock::new()
                    .text(format!("{warning} {error}"))
                    .text_wrapping(TextWrapping::Wrap)
                    .ui_font()
                    .into(),
            );
            banner_items.push(
                Button::new()
                    .content(font::label(
                        strings.t("保存当前设置", "Save current settings"),
                    ))
                    .on_click(input.on_recover.clone())
                    .into(),
            );
        }
        if let Some(error) = &input.action_error {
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
        input.on_event.call(Box::new(next));
    }

    fn clear_shortcut(&mut self, action: Shortcut, input: &SettingsInput) {
        self.recording = None;
        self.record_hint = None;
        if input.settings.shortcut(action).is_some() {
            let mut next = input.settings.clone();
            next.set_shortcut(action, None);
            input.on_event.call(Box::new(next));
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
        if event.key == VirtualKey::BACK || event.key == VirtualKey::DELETE {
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
        input.on_event.call(Box::new(next));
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
                visible_event.call(Box::new(next));
            }));

        let scale = settings.panel_scale.clamp(SCALE_MIN, SCALE_MAX);
        let scale_setting = settings.clone();
        let scale_event = input.on_event.clone();
        let scale_slider = Slider::new()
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
                scale_event.call(Box::new(next));
            }));

        let mut startup = vec![autostart_toggle.into()];
        if let Some(error) = &self.autostart_error {
            startup.push(
                TextBlock::new()
                    .text(format!(
                        "{}: {error}",
                        strings.t("无法更新开机启动", "Couldn't update startup")
                    ))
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
        let font_items: Vec<Rc<str>> =
            std::iter::once(Rc::from(strings.t("系统默认", "System default")))
                .chain(
                    families
                        .iter()
                        .map(|family| Rc::<str>::from(family.as_str())),
                )
                .collect();
        let theme_setting = settings.clone();
        let theme_event = input.on_event.clone();
        let theme_combo = ComboBox::new()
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
                theme_event.call(Box::new(next));
            }));
        let font_setting = settings.clone();
        let font_event = input.on_event.clone();
        let font_families = Rc::clone(&families);
        let font_combo = ComboBox::new()
            .header(
                TextBlock::new()
                    .text(strings.t("界面字体", "UI font"))
                    .ui_font(),
            )
            .items_source(font_items)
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
                font_event.call(Box::new(next));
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
            .is_enabled(current.is_some() || recording)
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

        let entries_setting = settings.clone();
        let entries_event = input.on_event.clone();
        let entries = NumberBox::new()
            .header(
                TextBlock::new()
                    .text(strings.t("最多保留条数（0 为不限）", "Maximum entries (0 = unlimited)"))
                    .ui_font(),
            )
            .minimum(RETENTION_MIN_ENTRIES as f64)
            .maximum(RETENTION_MAX_ENTRIES as f64)
            .small_change(1.0)
            .spin_button_placement_mode(NumberBoxSpinButtonPlacementMode::Inline)
            .value(settings.retention.max_entries as f64)
            .width(CONTROL_WIDTH)
            .horizontal_alignment(HorizontalAlignment::Left)
            .on_value_changed(Callback::new(move |value: Option<f64>| {
                let Some(value) = value.filter(|value| value.is_finite()) else {
                    return;
                };
                let value = value
                    .round()
                    .clamp(RETENTION_MIN_ENTRIES as f64, RETENTION_MAX_ENTRIES as f64)
                    as usize;
                if value == entries_setting.retention.max_entries {
                    return;
                }
                let mut next = entries_setting.clone();
                next.retention.max_entries = value;
                entries_event.call(Box::new(next));
            }));

        let days_setting = settings.clone();
        let days_event = input.on_event.clone();
        let days = NumberBox::new()
            .header(
                TextBlock::new()
                    .text(strings.t("保留天数（0 为不限）", "Days to keep (0 = unlimited)"))
                    .ui_font(),
            )
            .minimum(RETENTION_MIN_DAYS as f64)
            .maximum(RETENTION_MAX_DAYS as f64)
            .small_change(1.0)
            .spin_button_placement_mode(NumberBoxSpinButtonPlacementMode::Inline)
            .value(settings.retention.max_age_days as f64)
            .width(CONTROL_WIDTH)
            .horizontal_alignment(HorizontalAlignment::Left)
            .on_value_changed(Callback::new(move |value: Option<f64>| {
                let Some(value) = value.filter(|value| value.is_finite()) else {
                    return;
                };
                let value = value
                    .round()
                    .clamp(RETENTION_MIN_DAYS as f64, RETENTION_MAX_DAYS as f64)
                    as u32;
                if value == days_setting.retention.max_age_days {
                    return;
                }
                let mut next = days_setting.clone();
                next.retention.max_age_days = value;
                days_event.call(Box::new(next));
            }));

        let size_setting = settings.clone();
        let size_event = input.on_event.clone();
        let max_size = NumberBox::new()
            .header(
                TextBlock::new()
                    .text(strings.t("单条上限 (MiB，0 为不限)", "Entry limit (MiB, 0 = unlimited)"))
                    .ui_font(),
            )
            .minimum(MAX_ENTRY_MIN_MIB as f64)
            .maximum(MAX_ENTRY_MAX_MIB as f64)
            .small_change(1.0)
            .spin_button_placement_mode(NumberBoxSpinButtonPlacementMode::Inline)
            .value(settings.max_entry_mib as f64)
            .width(CONTROL_WIDTH)
            .horizontal_alignment(HorizontalAlignment::Left)
            .on_value_changed(Callback::new(move |value: Option<f64>| {
                let Some(value) = value.filter(|value| value.is_finite()) else {
                    return;
                };
                let value = value
                    .round()
                    .clamp(MAX_ENTRY_MIN_MIB as f64, MAX_ENTRY_MAX_MIB as f64)
                    as u32;
                if value == size_setting.max_entry_mib {
                    return;
                }
                let mut next = size_setting.clone();
                next.max_entry_mib = value;
                size_event.call(Box::new(next));
            }));

        let capacity = capacity_picker(input);
        let table_setting = settings.clone();
        let table_event = input.on_event.clone();
        let table_index = match settings.table_mode {
            TableMode::TextFirst => 0usize,
            TableMode::RichText => 1usize,
        };
        let table = ComboBox::new()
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
                table_event.call(Box::new(next));
            }));

        let mut items = vec![page_title(strings.t("历史", "History"))];
        if let Some(error) = &input.storage_error {
            items.push(
                StackPanel::new()
                    .spacing(8.0)
                    .children((
                        TextBlock::new()
                            .text(error)
                            .foreground(ThemeBrush::SystemCritical)
                            .text_wrapping(TextWrapping::Wrap)
                            .ui_font(),
                        Button::new()
                            .content(font::label(strings.retry_history()))
                            .on_click(input.on_retry_history.clone()),
                    ))
                    .into(),
            );
        }
        items.extend([
            section(
                strings.t("保留规则", "Retention"),
                vec![
                    entries.into(), days.into(), max_size.into(), capacity,
                    hint(strings.t(
                        "保留条数、保留天数、单条上限填 0 表示无上限。总容量按正文和摘要计算，优先保留较新的记录。超过总上限的单条内容会跳过。",
                        "Enter 0 for no limit on entries, days, or item size. The total includes content and summaries. Newer entries are kept first. A single entry over the limit is skipped.",
                    )),
                ],
            ),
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
                        .on_click(context.message(SettingsMessage::AskClear))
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
                            .content(font::label(strings.t("移除", "Remove")))
                            .on_click(context.message(SettingsMessage::RemoveApp(app.clone()))),
                    ))
                    .into(),
            );
        }

        let app_box = TextBox::new()
            .automation_name(strings.t("要排除的应用名或路径", "App name or path to exclude"))
            .placeholder_text(strings.t("应用名或 .exe 路径", "App name or .exe path"))
            .text(self.app_input.clone())
            .width(CONTROL_WIDTH)
            .on_text_changed(context.callback(SettingsMessage::AppInput));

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
            .is_enabled(input.load_error.is_none())
            .is_on(settings.capture_enabled)
            .on_toggled(Callback::new(move |value: bool| {
                if value == capture_setting.capture_enabled {
                    return;
                }
                let mut next = capture_setting.clone();
                next.capture_enabled = value;
                capture_event.call(Box::new(next));
            }));

        let file_box = TextBox::new()
            .automation_name(strings.t("排除文件类型", "Excluded file types"))
            .placeholder_text(strings.t(
                "逗号分隔，如 png, html, pdf",
                "Comma-separated, e.g. png, html, pdf",
            ))
            .text(self.file_types_input.clone())
            .width(CONTROL_WIDTH)
            .horizontal_alignment(HorizontalAlignment::Left)
            .on_text_changed(context.callback(SettingsMessage::FileTypesInput));

        let mut excluded_apps = vec![
            StackPanel::new()
                .orientation(Orientation::Horizontal)
                .spacing(8.0)
                .children((
                    app_box,
                    Button::new()
                        .content(font::label(strings.t("添加", "Add")))
                        .is_enabled(!self.app_input.trim().is_empty())
                        .on_click(context.message(SettingsMessage::AddApp)),
                ))
                .into(),
        ];
        excluded_apps.push(
            Button::new()
                .content(font::label(strings.t("选择程序…", "Choose an app…")))
                .on_click(context.message(SettingsMessage::PickApp))
                .into(),
        );
        if let Some(error) = &self.picker_error {
            excluded_apps.push(hint(error.clone()));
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
                .content(font::label(strings.t("打开数据文件夹", "Open data folder")))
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
                auto_event.call(Box::new(next));
            }));

        let status = if input.update_status.is_empty() {
            strings.t("尚未检查更新", "Not checked yet").to_owned()
        } else {
            input.update_status.clone()
        };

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
            section(
                strings.t("更新", "Updates"),
                vec![
                    auto_update.into(),
                    StackPanel::new()
                        .orientation(Orientation::Horizontal)
                        .spacing(8.0)
                        .children({
                            let mut row: Vec<View> = vec![
                                Button::new()
                                    .content(font::label(strings.t("立即检查", "Check now")))
                                    .is_enabled(!input.update_busy && input.load_error.is_none())
                                    .on_click(input.on_check_updates.clone())
                                    .into(),
                            ];
                            if input.update_available {
                                row.push(
                                    Button::new()
                                        .style(ButtonStyle::Accent)
                                        .content(font::label(if input.can_cancel_install {
                                            strings.t("取消更新", "Cancel update")
                                        } else if input.update_busy {
                                            strings.t("正在更新…", "Updating…")
                                        } else {
                                            strings.t("下载并安装", "Download and install")
                                        }))
                                        .is_enabled(!input.update_busy || input.can_cancel_install)
                                        .on_click(input.on_install_update.clone())
                                        .into(),
                                );
                            }
                            row.push(
                                TextBlock::new()
                                    .text(status)
                                    .font_size(13.0)
                                    .foreground(ThemeBrush::PrimaryText)
                                    .opacity(0.65)
                                    .text_wrapping(TextWrapping::Wrap)
                                    .vertical_alignment(VerticalAlignment::Center)
                                    .ui_font()
                                    .into(),
                            );
                            row
                        })
                        .into(),
                ],
            ),
        ])
    }
}

fn capacity_picker(input: &SettingsInput) -> View {
    let strings = input.strings;
    let settings = input.settings.clone();
    let on_event = input.on_event.clone();
    let choices = [
        (None, strings.t("不限", "Unlimited")),
        (Some(256 * MIB), "256 MiB"),
        (Some(512 * MIB), "512 MiB"),
        (Some(1024 * MIB), "1 GiB"),
    ];
    let selected = settings.retention.max_bytes;
    let label = match selected {
        None => choices[0].1.to_owned(),
        Some(bytes) => choices
            .iter()
            .find(|(limit, _)| *limit == Some(bytes))
            .map(|(_, label)| (*label).to_owned())
            .unwrap_or_else(|| format!("{bytes} B")),
    };
    let items = choices
        .iter()
        .enumerate()
        .map(|(index, (_, label))| MenuItem::item(index.to_string(), *label));
    // Show the committed limit until the owner confirms the proposed cleanup.
    let menu = Menu::new(
        items,
        Callback::new(move |key: Key| {
            let Some(index) = key.as_str().and_then(|key| key.parse::<usize>().ok()) else {
                return;
            };
            let Some(&(limit, _)) = choices.get(index) else {
                return;
            };
            if selected != limit {
                let mut next = settings.clone();
                next.retention.max_bytes = limit;
                on_event.call(Box::new(next));
            }
        }),
    );
    let title = strings.t("历史总容量上限", "Total history limit");
    Button::new()
        .content(font::label(format!("{title} · {label} ▾")))
        .width(CONTROL_WIDTH)
        .menu(menu)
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
