use super::acrylic::{self, InactiveAcrylic};
use super::*;

pub(super) mod placement;

/// Advanced native window handle.
///
/// Clones share the native window but not the `Closed` registration. The registration belongs to
/// the handle passed to [`NativeWindow::set_closed`] and is revoked when that handle is dropped or
/// registers a replacement.
pub struct NativeWindow {
    state: Rc<NativeWindowState>,
    actual_theme_changed: Option<windows_core::EventRevoker>,
    closed: Option<windows_core::EventRevoker>,
    published_title: Option<String>,
    published_visuals: bool,
    size_changed: Option<windows_core::EventRevoker>,
    placement_changed: Option<windows_core::EventRevoker>,
    visuals: WindowVisuals,
}

pub(super) struct NativeWindowState {
    window: native::Window,
    root: ObjectId,
    root_element: native::FrameworkElement,
    surface: native::Border,
    background_style: native::Style,
    title_bar: Cell<Option<(ObjectId, WindowTitleBarHeight)>>,
    shown: Cell<bool>,
    non_activating: Cell<bool>,
    inactive_acrylic: RefCell<Option<InactiveAcrylic>>,
    backdrop: Cell<SystemBackdrop>,
    backdrop_loaded: RefCell<Option<windows_core::EventRevoker>>,
    cloaked: Cell<bool>,
    rendered: RefCell<Option<windows_core::EventRevoker>>,
    cloak_commit: RefCell<Option<windows_future::IAsyncAction>>,
    closed: Cell<bool>,
    closed_atomic: Arc<AtomicBool>,
    close_guard: RefCell<Option<windows_core::EventRevoker>>,
    maximize_on_first_show: Cell<bool>,
    placement_callback: RefCell<Option<Rc<dyn Fn(WindowPlacement)>>>,
    last_placement: Cell<Option<WindowPlacement>>,
    initial_focus: RefCell<Option<windows_core::EventRevoker>>,
}

impl NativeWindowState {
    fn initialize_focus(&self) -> windows_core::Result<()> {
        if !self.shown.get()
            || self.closed.get()
            || self.initial_focus.borrow_mut().take().is_none()
        {
            return Ok(());
        }
        let surface = self.surface.cast::<native::UIElement>()?;
        let root = surface.XamlRoot()?;
        let focused = match native::FocusManager::GetFocusedElementWithRoot(&root) {
            Ok(focused) => focused,
            Err(error) if error.code().is_ok() => {
                match native::FocusManager::FindFirstFocusableElement(&surface) {
                    Ok(focused) => focused.into(),
                    Err(error) if error.code().is_ok() => return Ok(()),
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        };
        let element = match focused.cast::<native::UIElement>() {
            Ok(element) => element,
            // Inline hyperlinks are focusable TextElements, not UIElements.
            Err(error) if error.code() == native::E_NOINTERFACE => return Ok(()),
            Err(error) => return Err(error),
        };
        // Initial activation is not keyboard navigation. Keep WinUI's target, not its keyboard cues.
        if element.FocusState()? != native::FocusState::Pointer {
            _ = element.Focus(native::FocusState::Pointer)?;
        }
        Ok(())
    }

    fn observe_placement(&self) -> windows_core::Result<()> {
        if !self.shown.get() || self.closed.get() {
            return Ok(());
        }
        let Some(callback) = self.placement_callback.borrow().clone() else {
            return Ok(());
        };
        let hwnd = unsafe {
            self.window
                .cast::<native::IWindowNative>()?
                .WindowHandle()?
        };
        if let Some(placement) = placement::read_placement(hwnd)?
            && self.last_placement.replace(Some(placement)) != Some(placement)
        {
            callback(placement);
        }
        Ok(())
    }
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        if self.placement_changed.take().is_some() {
            self.state.placement_callback.borrow_mut().take();
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindowTitleBarHeight {
    #[default]
    Standard,
    Tall,
    Collapsed,
}

impl Clone for NativeWindow {
    fn clone(&self) -> Self {
        Self {
            state: Rc::clone(&self.state),
            actual_theme_changed: None,
            closed: None,
            published_title: self.published_title.clone(),
            published_visuals: self.published_visuals,
            size_changed: None,
            placement_changed: None,
            visuals: self.visuals.clone(),
        }
    }
}

impl NativeWindow {
    pub fn raw_handle(&self) -> Result<*mut core::ffi::c_void, WinUiError> {
        let handle = unsafe {
            self.state
                .window
                .cast::<native::IWindowNative>()?
                .WindowHandle()?
        };
        Ok(handle.cast())
    }

    pub(crate) fn apply_publication(
        &mut self,
        title: Option<&str>,
        visuals: Option<&WindowVisuals>,
        initial: bool,
    ) -> Result<(), WinUiError> {
        if self.published_title.as_deref() != title {
            self.state.window.SetTitle(title.unwrap_or_default())?;
            self.published_title = title.map(str::to_owned);
        }

        if let Some(visuals) = visuals {
            if initial
                && let Some(position) = visuals
                    .initial_placement
                    .map(|placement| ScreenPoint::new(placement.x, placement.y))
                    .or(visuals.initial_position)
            {
                // Resolve the target DPI before applying DIP constraints and client sizing.
                placement::position_hidden(self.raw_handle()?.cast(), position)?;
            }
            self.apply_visuals(visuals, initial)?;
            if initial && let Some(placement) = visuals.initial_placement {
                placement::restore_hidden(self.raw_handle()?.cast(), placement)?;
                self.state.maximize_on_first_show.set(placement.maximized);
            }
            self.published_visuals = true;
        } else if self.published_visuals {
            self.apply_visuals(&WindowVisuals::default(), false)?;
            self.published_visuals = false;
        }

        Ok(())
    }

    pub(crate) fn set_size_observer(
        &mut self,
        observer: Option<Rc<dyn Fn(WindowSize)>>,
    ) -> Result<(), WinUiError> {
        self.size_changed = None;
        self.size_changed = observer
            .map(|observer| {
                let window = self
                    .state
                    .window
                    .cast::<native::IWindow2>()?
                    .AppWindow()?
                    .cast::<native::IAppWindow2>()?;
                let hwnd = self.raw_handle()?;
                self.state.root_element.SizeChanged(local::handler::<
                    _,
                    native::SizeChangedEventArgs,
                    _,
                >(move |_, args| {
                    if args.as_ref().is_none() {
                        return;
                    }
                    // Root layout can exclude a border pixel from the native client area.
                    let Ok(size) = window.ClientSize() else {
                        return;
                    };
                    let dpi = unsafe { native::GetDpiForWindow(hwnd.cast()) }.max(96);
                    let dips = 96.0 / f64::from(dpi);
                    observer(WindowSize {
                        width: f64::from(size.width) * dips,
                        height: f64::from(size.height) * dips,
                    });
                }))
            })
            .transpose()?;
        Ok(())
    }

    pub(crate) fn set_color_scheme_observer(
        &mut self,
        observer: Option<Rc<dyn Fn(ColorScheme)>>,
    ) -> Result<(), WinUiError> {
        self.actual_theme_changed = None;
        self.actual_theme_changed = observer
            .map(|observer| {
                let initial = match self.state.root_element.ActualTheme()? {
                    native::ElementTheme::Dark => ColorScheme::Dark,
                    _ => ColorScheme::Light,
                };
                let last = Cell::new(initial);
                observer(initial);
                self.state.root_element.ActualThemeChanged(local::handler::<
                    native::FrameworkElement,
                    _,
                    _,
                >(move |sender, _| {
                    let Some(sender) = sender.as_ref() else {
                        return;
                    };
                    let Ok(actual_theme) = sender.ActualTheme() else {
                        return;
                    };
                    let scheme = match actual_theme {
                        native::ElementTheme::Dark => ColorScheme::Dark,
                        _ => ColorScheme::Light,
                    };
                    if last.replace(scheme) != scheme {
                        observer(scheme);
                    }
                }))
            })
            .transpose()?;

        Ok(())
    }

    fn apply_visuals(&mut self, visuals: &WindowVisuals, initial: bool) -> Result<(), WinUiError> {
        let changes = window_visual_changes(&self.visuals, visuals);
        if !initial && !changes.any() {
            return Ok(());
        }
        let window_2 = self.state.window.cast::<native::IWindow2>()?;
        let app_window = window_2.AppWindow()?;
        let mut hwnd = None;
        let mut window_handle = || -> Result<*mut core::ffi::c_void, WinUiError> {
            if let Some(hwnd) = hwnd {
                return Ok(hwnd);
            }
            let value = self.raw_handle()?;
            hwnd = Some(value);
            Ok(value)
        };

        if changes.backdrop || changes.non_activating {
            // WinUI's backdrop falls back to an opaque solid while the window
            // is inactive, which is permanent for a non-activating preview.
            // Drive Desktop Acrylic directly so it stays active without focus.
            let non_activating_acrylic =
                visuals.backdrop == SystemBackdrop::Acrylic && visuals.non_activating;
            if non_activating_acrylic {
                window_2.SetSystemBackdrop(None::<&native::SystemBackdrop>)?;
                self.state.inactive_acrylic.replace(None);
                let created =
                    InactiveAcrylic::new(&self.state.window, acrylic_theme(visuals.theme));
                match created {
                    Ok(acrylic) => {
                        self.state.inactive_acrylic.replace(Some(acrylic));
                    }
                    Err(_) => {
                        // Keep the previous opaque fallback rather than no backdrop.
                        window_2.SetSystemBackdrop(system_backdrop(visuals.backdrop)?.as_ref())?;
                    }
                }
            } else {
                self.state.inactive_acrylic.replace(None);
                window_2.SetSystemBackdrop(system_backdrop(visuals.backdrop)?.as_ref())?;
            }
            self.state
                .surface
                .cast::<native::FrameworkElement>()?
                .SetStyle(
                    (visuals.backdrop == SystemBackdrop::None)
                        .then_some(&self.state.background_style),
                )?;
        }

        if changes.theme {
            app_window
                .TitleBar()?
                .cast::<native::IAppWindowTitleBar3>()?
                .SetPreferredTheme(match visuals.theme {
                    WindowTheme::System => native::TitleBarTheme::UseDefaultAppMode,
                    WindowTheme::Light => native::TitleBarTheme::Light,
                    WindowTheme::Dark => native::TitleBarTheme::Dark,
                })?;
            self.state
                .surface
                .cast::<native::FrameworkElement>()?
                .SetRequestedTheme(match visuals.theme {
                    WindowTheme::System => native::ElementTheme::Default,
                    WindowTheme::Light => native::ElementTheme::Light,
                    WindowTheme::Dark => native::ElementTheme::Dark,
                })?;
            if let Some(acrylic) = self.state.inactive_acrylic.borrow().as_ref() {
                acrylic.set_theme(acrylic_theme(visuals.theme));
            }
        }

        if changes.icon {
            if let Some(path) = &visuals.icon {
                app_window.SetIcon(path)?;
            } else {
                clear_window_icon(window_handle()?);
            }
        }

        if changes.always_on_top || changes.minimizable || changes.maximizable {
            let presenter = app_window
                .Presenter()?
                .cast::<native::IOverlappedPresenter>()?;
            if changes.always_on_top {
                presenter.SetIsAlwaysOnTop(visuals.always_on_top)?;
            }
            if changes.minimizable {
                presenter.SetIsMinimizable(visuals.minimizable.unwrap_or(true))?;
            }
            if changes.maximizable {
                presenter.SetIsMaximizable(visuals.maximizable.unwrap_or(true))?;
            }
        }

        if changes.constraints || initial {
            let presenter = app_window
                .Presenter()?
                .cast::<native::IOverlappedPresenter3>()?;
            let (min_width, min_height, max_width, max_height) =
                if let Some(constraints) = visuals.constraints {
                    let dpi = unsafe { native::GetDpiForWindow(window_handle()?.cast()) }.max(96);
                    let pixels = |dips: f64| (dips * f64::from(dpi) / 96.0).round() as i32;
                    let client_window = app_window.cast::<native::IAppWindow2>()?;
                    let outer = app_window.Size()?;
                    let inner = client_window.ClientSize()?;
                    let non_client_width = outer.width.saturating_sub(inner.width);
                    let non_client_height = outer.height.saturating_sub(inner.height);
                    (
                        constraints
                            .min_width
                            .map(|value| pixels(value).saturating_add(non_client_width)),
                        constraints
                            .min_height
                            .map(|value| pixels(value).saturating_add(non_client_height)),
                        constraints
                            .max_width
                            .map(|value| pixels(value).saturating_add(non_client_width)),
                        constraints
                            .max_height
                            .map(|value| pixels(value).saturating_add(non_client_height)),
                    )
                } else {
                    (None, None, None, None)
                };
            presenter.SetPreferredMinimumWidth(min_width)?;
            presenter.SetPreferredMinimumHeight(min_height)?;
            presenter.SetPreferredMaximumWidth(max_width)?;
            presenter.SetPreferredMaximumHeight(max_height)?;
        }

        if (changes.client_size || initial)
            && !(initial && visuals.initial_placement.is_some())
            && let Some((width, height)) = visuals.client_size
        {
            let dpi = unsafe { native::GetDpiForWindow(window_handle()?.cast()) }.max(96);
            let pixels = |dips: f64| (dips * f64::from(dpi) / 96.0).round() as i32;
            resize_window_client(
                &app_window,
                native::SizeInt32 {
                    width: pixels(width),
                    height: pixels(height),
                },
            )?;
        }

        self.visuals = visuals.clone();
        self.state.non_activating.set(visuals.non_activating);
        self.state.backdrop.set(visuals.backdrop);
        Ok(())
    }

    pub fn activate(&self) -> Result<(), WinUiError> {
        if self.state.maximize_on_first_show.replace(false) {
            placement::show_maximized(self.raw_handle()?.cast())?;
        }
        if self.state.non_activating.get() {
            let hwnd = self.raw_handle()?.cast();
            let previous = unsafe { native::GetForegroundWindow() };
            unsafe {
                _ = native::ShowWindow(hwnd, native::SW_SHOWNOACTIVATE);
            }
            self.state.shown.set(true);
            if !previous.is_null() && unsafe { native::GetForegroundWindow() } != previous {
                unsafe {
                    let _ = native::SetForegroundWindow(previous);
                }
            }
            self.state.observe_placement()?;
            return Ok(());
        }
        self.state.window.Activate()?;
        self.state.shown.set(true);
        if self
            .state
            .surface
            .cast::<native::IFrameworkElement>()?
            .IsLoaded()?
        {
            self.state.initialize_focus()?;
        }
        self.state.observe_placement()?;
        Ok(())
    }

    pub(crate) fn restore_and_activate(&self) -> Result<(), WinUiError> {
        let hwnd = self.raw_handle()?.cast();
        unsafe {
            if native::IsIconic(hwnd).as_bool() {
                _ = native::ShowWindow(hwnd, native::SW_RESTORE);
            }
        }
        self.activate()
    }

    pub(crate) fn set_placement_observer(
        &mut self,
        observer: Option<Rc<dyn Fn(WindowPlacement)>>,
    ) -> Result<(), WinUiError> {
        self.placement_changed = None;
        self.state.last_placement.set(None);
        *self.state.placement_callback.borrow_mut() = observer;
        if self.state.placement_callback.borrow().is_some() {
            let state = Rc::downgrade(&self.state);
            self.placement_changed = Some(
                self.state
                    .window
                    .cast::<native::IWindow2>()?
                    .AppWindow()?
                    .Changed(local::handler(move |_, _| {
                        if let Some(state) = state.upgrade() {
                            _ = state.observe_placement();
                        }
                    }))?,
            );
            self.state.observe_placement()?;
        }
        Ok(())
    }

    pub fn close(&self) -> Result<(), WinUiError> {
        self.state.closed_atomic.store(true, Ordering::Release);
        // WinUI's backdrop controller crashes when it detaches targets after the
        // window has closed. Release it while the window is still alive.
        self.state.inactive_acrylic.replace(None);
        self.state.window.Close().map_err(Into::into)
    }

    pub fn set_closed(&mut self, callback: impl Fn() + 'static) -> Result<(), WinUiError> {
        let state = Rc::downgrade(&self.state);
        self.closed = Some(self.state.window.Closed(local::handler(move |_, _| {
            if let Some(state) = state.upgrade() {
                state.mark_closed();
            }
            callback();
        }))?);
        Ok(())
    }
}

impl NativeWindowState {
    fn mark_closed(&self) {
        self.closed.set(true);
        self.closed_atomic.store(true, Ordering::Release);
        if let Ok(acrylic) = self.inactive_acrylic.try_borrow()
            && let Some(acrylic) = acrylic.as_ref()
        {
            acrylic.mark_closed();
        }
    }
}

const WM_CLOSE: u32 = 0x0010;
const WM_NCDESTROY: u32 = 0x0082;
const CLOSE_SUBCLASS_ID: usize = 0x5752_434C; // "WRCL"

type SubclassProc = Option<
    unsafe extern "system" fn(
        hwnd: native::HWND,
        msg: u32,
        wparam: usize,
        lparam: isize,
        subclass_id: usize,
        ref_data: usize,
    ) -> isize,
>;

windows_core::link!("comctl32.dll" "system" fn SetWindowSubclass(hwnd: native::HWND, subclass: SubclassProc, subclass_id: usize, ref_data: usize) -> windows_core::BOOL);
windows_core::link!("comctl32.dll" "system" fn RemoveWindowSubclass(hwnd: native::HWND, subclass: SubclassProc, subclass_id: usize) -> windows_core::BOOL);
windows_core::link!("comctl32.dll" "system" fn DefSubclassProc(hwnd: native::HWND, msg: u32, wparam: usize, lparam: isize) -> isize);

unsafe extern "system" fn close_subclass_proc(
    hwnd: native::HWND,
    msg: u32,
    wparam: usize,
    lparam: isize,
    subclass_id: usize,
    ref_data: usize,
) -> isize {
    if msg == WM_CLOSE {
        let weak = unsafe { &*(ref_data as *const Weak<NativeWindowState>) };
        if let Some(state) = weak.upgrade()
            && let Ok(mut acrylic) = state.inactive_acrylic.try_borrow_mut()
        {
            acrylic.take();
        }
    } else if msg == WM_NCDESTROY {
        let weak = unsafe { Box::from_raw(ref_data as *mut Weak<NativeWindowState>) };
        if let Some(state) = weak.upgrade() {
            state.mark_closed();
        }
        unsafe {
            _ = RemoveWindowSubclass(hwnd, Some(close_subclass_proc), subclass_id);
        }
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

fn install_close_subclass(hwnd: native::HWND, state: &Rc<NativeWindowState>) {
    let data = Box::into_raw(Box::new(Rc::downgrade(state))) as usize;
    let installed = unsafe {
        SetWindowSubclass(hwnd, Some(close_subclass_proc), CLOSE_SUBCLASS_ID, data).as_bool()
    };
    if !installed {
        unsafe {
            drop(Box::from_raw(data as *mut Weak<NativeWindowState>));
        }
    }
}

fn resize_window_client(
    window: &native::AppWindow,
    size: native::SizeInt32,
) -> windows_core::Result<()> {
    // ResizeClient includes the native caption even when XAML extends into the title bar.
    let outer = window.Size()?;
    let inner = window.cast::<native::IAppWindow2>()?.ClientSize()?;
    window.Resize(native::SizeInt32 {
        width: size
            .width
            .saturating_add(outer.width.saturating_sub(inner.width)),
        height: size
            .height
            .saturating_add(outer.height.saturating_sub(inner.height)),
    })
}

#[derive(Clone, Copy)]
pub(super) struct WindowVisualChanges {
    pub(super) backdrop: bool,
    pub(super) non_activating: bool,
    pub(super) client_size: bool,
    pub(super) constraints: bool,
    pub(super) icon: bool,
    pub(super) theme: bool,
    pub(super) always_on_top: bool,
    pub(super) minimizable: bool,
    pub(super) maximizable: bool,
}

impl WindowVisualChanges {
    pub(super) fn any(self) -> bool {
        self.backdrop
            || self.non_activating
            || self.client_size
            || self.constraints
            || self.icon
            || self.theme
            || self.always_on_top
            || self.minimizable
            || self.maximizable
    }
}

pub(super) fn window_visual_changes(
    previous: &WindowVisuals,
    next: &WindowVisuals,
) -> WindowVisualChanges {
    WindowVisualChanges {
        backdrop: previous.backdrop != next.backdrop,
        non_activating: previous.non_activating != next.non_activating,
        client_size: previous.client_size != next.client_size,
        constraints: previous.constraints != next.constraints,
        icon: previous.icon != next.icon,
        theme: previous.theme != next.theme,
        always_on_top: previous.always_on_top != next.always_on_top,
        minimizable: previous.minimizable.unwrap_or(true) != next.minimizable.unwrap_or(true),
        maximizable: previous.maximizable.unwrap_or(true) != next.maximizable.unwrap_or(true),
    }
}

fn acrylic_theme(theme: WindowTheme) -> i32 {
    match theme {
        WindowTheme::System => acrylic::theme::DEFAULT,
        WindowTheme::Light => acrylic::theme::LIGHT,
        WindowTheme::Dark => acrylic::theme::DARK,
    }
}

const DWMWA_CLOAK: u32 = 13;

/// Hides the window from DWM (but not from Win32/XAML) through its first
/// presented frame. WinUI otherwise shows an empty swapchain surface until the
/// XAML tree renders, which appears as a white (light) or black (dark) flash.
fn set_cloaked(hwnd: *mut core::ffi::c_void, cloaked: bool) -> bool {
    let value: i32 = i32::from(cloaked);
    unsafe {
        native::DwmSetWindowAttribute(
            hwnd.cast(),
            DWMWA_CLOAK,
            (&value as *const i32).cast(),
            size_of_val(&value) as u32,
        )
    }
    .is_ok()
}

fn window_hwnd(window: &native::Window) -> Option<*mut core::ffi::c_void> {
    unsafe {
        window
            .cast::<native::IWindowNative>()
            .ok()
            .and_then(|window| window.WindowHandle().ok())
            .map(|hwnd| hwnd.cast())
    }
}

fn uncloak_on_first_frame(state: &Rc<NativeWindowState>) {
    if !state.cloaked.get() {
        return;
    }
    let Some(hwnd) = window_hwnd(&state.window) else {
        return;
    };
    if !unsafe { native::IsWindowVisible(hwnd.cast()) }.as_bool() {
        return;
    }
    state.cloaked.set(false);
    let rendered = state.rendered.borrow_mut().take();
    let result = (|| -> windows_core::Result<()> {
        let compositor = state.window.cast::<native::IWindow>()?.Compositor()?;
        let action = compositor.RequestCommitAsync()?;
        let raw = hwnd as usize;
        let closed = Arc::clone(&state.closed_atomic);
        action.when(move |_| {
            if !closed.load(Ordering::Acquire) {
                set_cloaked(raw as *mut core::ffi::c_void, false);
            }
        })?;
        *state.cloak_commit.borrow_mut() = Some(action);
        Ok(())
    })();
    if result.is_err() {
        set_cloaked(hwnd, false);
    }
    drop(rendered);
}

fn clear_window_icon(hwnd: *mut core::ffi::c_void) {
    unsafe {
        _ = native::SendMessageW(
            hwnd.cast(),
            native::WM_SETICON as u32,
            native::ICON_BIG as native::WPARAM,
            0,
        );
        _ = native::SendMessageW(
            hwnd.cast(),
            native::WM_SETICON as u32,
            native::ICON_SMALL as native::WPARAM,
            0,
        );
    }
}

impl WinUiAdapter {
    pub fn create_window_with_policy(
        &self,
        root_object: ObjectId,
        policy: &WindowPolicy,
    ) -> Result<NativeWindow, WinUiError> {
        if self
            .live_windows()
            .iter()
            .any(|window| window.root == root_object)
        {
            return Err(WinUiError::DuplicateWindowRoot(root_object));
        }
        let window = native::Window::new()?;
        let root = self.ui_element(root_object)?;
        // The opaque XAML island follows the app theme, not the requested window theme.
        let surface = native::Border::new()?;
        let background_style = native::XamlReader::Load(
            "<Style xmlns='http://schemas.microsoft.com/winfx/2006/xaml/presentation' \
             TargetType='Border'><Setter Property='Background' \
             Value='{ThemeResource SystemControlBackgroundAltHighBrush}'/></Style>",
        )?
        .cast::<native::Style>()?;
        surface
            .cast::<native::FrameworkElement>()?
            .SetStyle(&background_style)?;
        surface.SetChild(&root)?;
        window.SetContent(&surface)?;
        let cloaked = window_hwnd(&window).is_some_and(|hwnd| set_cloaked(hwnd, true));
        let state = Rc::new(NativeWindowState {
            window,
            root: root_object,
            root_element: root.cast()?,
            surface,
            background_style,
            title_bar: Cell::new(None),
            shown: Cell::new(false),
            non_activating: Cell::new(false),
            inactive_acrylic: RefCell::new(None),
            backdrop: Cell::new(SystemBackdrop::None),
            backdrop_loaded: RefCell::new(None),
            cloaked: Cell::new(cloaked),
            rendered: RefCell::new(None),
            cloak_commit: RefCell::new(None),
            closed: Cell::new(false),
            closed_atomic: Arc::new(AtomicBool::new(false)),
            close_guard: RefCell::new(None),
            maximize_on_first_show: Cell::new(false),
            placement_callback: RefCell::new(None),
            last_placement: Cell::new(None),
            initial_focus: RefCell::new(None),
        });
        let weak = Rc::downgrade(&state);
        *state.close_guard.borrow_mut() = Some(state.window.Closed(local::handler(move |_, _| {
            if let Some(state) = weak.upgrade() {
                state.mark_closed();
            }
        }))?);
        if let Some(hwnd) = window_hwnd(&state.window) {
            install_close_subclass(hwnd.cast(), &state);
        }
        let weak = Rc::downgrade(&state);
        *state.initial_focus.borrow_mut() = Some(
            state
                .surface
                .cast::<native::IFrameworkElement>()?
                .Loading(local::handler(move |_, _| {
                    if let Some(state) = weak.upgrade() {
                        state.initialize_focus().unwrap();
                    }
                }))?,
        );
        let loaded_state = Rc::downgrade(&state);
        *state.backdrop_loaded.borrow_mut() = Some(
            state
                .surface
                .cast::<native::IFrameworkElement>()?
                .Loaded(local::handler(move |_, _| {
                    let Some(state) = loaded_state.upgrade() else {
                        return;
                    };
                    if let Some(hwnd) = window_hwnd(&state.window)
                        && state.backdrop.get() != SystemBackdrop::None
                        && state.inactive_acrylic.borrow().is_none()
                    {
                        // The backdrop was connected while the window was hidden,
                        // so SystemBackdropConfiguration observed IsInputActive ==
                        // false and stays in its opaque inactive fallback until an
                        // input-activation change arrives. WinUI misses the initial
                        // activation for a backdrop attached while hidden, so notify
                        // the active window synchronously, then reconnect the
                        // backdrop to pick up the active input state before the
                        // first frame is rendered and the cloak is lifted.
                        if unsafe { hwnd.cast() == native::GetForegroundWindow() } {
                            unsafe {
                                let _ = native::SendMessageW(hwnd.cast(), 0x0006, 1, 0);
                            }
                        }
                        if let Ok(window_2) = state.window.cast::<native::IWindow2>()
                            && let Ok(backdrop) = system_backdrop(state.backdrop.get())
                        {
                            let _ = window_2.SetSystemBackdrop(None::<&native::SystemBackdrop>);
                            let _ = window_2.SetSystemBackdrop(backdrop.as_ref());
                        }
                    }
                    if state.cloaked.get() && state.rendered.borrow().is_none() {
                        let rendered_state = Rc::downgrade(&state);
                        if let Ok(rendered) =
                            native::CompositionTarget::Rendered(local::handler(move |_, _| {
                                if let Some(state) = rendered_state.upgrade() {
                                    uncloak_on_first_frame(&state);
                                }
                            }))
                        {
                            *state.rendered.borrow_mut() = Some(rendered);
                        } else {
                            state.cloaked.set(false);
                            if let Some(hwnd) = window_hwnd(&state.window) {
                                set_cloaked(hwnd, false);
                            }
                        }
                    }
                }))?,
        );
        if let Some((object, height)) = self.window_title_bar
            && self.owns(state.root, object)
        {
            self.apply_title_bar_to_window(&state, object, height)?;
        }
        self.apply_window_policy(&state.window, &state.surface.cast()?, policy)?;
        self.windows.borrow_mut().push(Rc::downgrade(&state));
        Ok(NativeWindow {
            state,
            actual_theme_changed: None,
            closed: None,
            published_title: None,
            published_visuals: false,
            size_changed: None,
            placement_changed: None,
            visuals: WindowVisuals {
                client_size: policy.client_size,
                constraints: policy
                    .minimum_client_size
                    .map(|(width, height)| WindowConstraints {
                        min_width: Some(width),
                        min_height: Some(height),
                        ..Default::default()
                    }),
                theme: policy.theme,
                ..Default::default()
            },
        })
    }

    fn owns(&self, root: ObjectId, mut object: ObjectId) -> bool {
        loop {
            if object == root {
                return true;
            }
            let Some((parent, _)) = self.owners.get(&object) else {
                return false;
            };
            object = *parent;
        }
    }

    fn live_windows(&self) -> Vec<Rc<NativeWindowState>> {
        let mut windows = self.windows.borrow_mut();
        let live = windows.iter().filter_map(Weak::upgrade).collect::<Vec<_>>();
        windows.retain(|window| window.strong_count() != 0);
        live
    }

    fn apply_title_bar_to_window(
        &self,
        state: &NativeWindowState,
        object: ObjectId,
        height: WindowTitleBarHeight,
    ) -> Result<(), WinUiError> {
        if self.kind(object)? != ObjectType::TitleBar {
            return Err(WinUiError::InvalidObject(object));
        }
        let element = self.ui_element(object)?;
        element.SetIsTabStop(false)?;
        element
            .cast::<native::ITitleBar2>()?
            .SetAutoRefreshDragRegions(true)?;
        state.window.SetExtendsContentIntoTitleBar(true)?;
        state.window.SetTitleBar(&element)?;
        state
            .window
            .cast::<native::IWindow2>()?
            .AppWindow()?
            .TitleBar()?
            .cast::<native::IAppWindowTitleBar2>()?
            .SetPreferredHeightOption(match height {
                WindowTitleBarHeight::Standard => native::TitleBarHeightOption::Standard,
                WindowTitleBarHeight::Tall => native::TitleBarHeightOption::Tall,
                WindowTitleBarHeight::Collapsed => native::TitleBarHeightOption::Collapsed,
            })?;
        state.title_bar.set(Some((object, height)));
        Ok(())
    }

    fn clear_title_bar_from_window(
        state: &NativeWindowState,
        object: ObjectId,
    ) -> Result<(), WinUiError> {
        if !state
            .title_bar
            .get()
            .is_some_and(|(current, _)| current == object)
        {
            return Ok(());
        }
        state
            .window
            .cast::<native::IWindow2>()?
            .AppWindow()?
            .TitleBar()?
            .cast::<native::IAppWindowTitleBar2>()?
            .SetPreferredHeightOption(native::TitleBarHeightOption::Standard)?;
        state.window.SetTitleBar(None::<&native::UIElement>)?;
        state.window.SetExtendsContentIntoTitleBar(false)?;
        state.title_bar.set(None);
        Ok(())
    }

    pub(super) fn set_window_title_bar(
        &mut self,
        object: ObjectId,
        height: WindowTitleBarHeight,
    ) -> Result<(), WinUiError> {
        if self.kind(object)? != ObjectType::TitleBar {
            return Err(WinUiError::InvalidObject(object));
        }
        self.window_title_bar = Some((object, height));
        Ok(())
    }

    pub(super) fn clear_window_title_bar(&mut self, object: ObjectId) -> Result<(), WinUiError> {
        for window in self.live_windows() {
            Self::clear_title_bar_from_window(&window, object)?;
        }
        if self
            .window_title_bar
            .is_some_and(|(current, _)| current == object)
        {
            self.window_title_bar = None;
        }
        Ok(())
    }

    pub(super) fn sync_window_title_bars(&self) -> Result<(), WinUiError> {
        for window in self.live_windows() {
            let desired = self
                .window_title_bar
                .filter(|(object, _)| self.owns(window.root, *object));
            if window.title_bar.get() == desired {
                continue;
            }
            if let Some((object, _)) = window.title_bar.get() {
                Self::clear_title_bar_from_window(&window, object)?;
            }
            if let Some((object, height)) = desired {
                self.apply_title_bar_to_window(&window, object, height)?;
            }
        }
        Ok(())
    }

    fn apply_window_policy(
        &self,
        window: &native::Window,
        root: &native::UIElement,
        policy: &WindowPolicy,
    ) -> Result<(), WinUiError> {
        if let Some(title) = &policy.title {
            window.SetTitle(title)?;
        }

        let window_2 = window.cast::<native::IWindow2>()?;
        let app_window = window_2.AppWindow()?;
        let title_bar = app_window.TitleBar()?;
        title_bar
            .cast::<native::IAppWindowTitleBar3>()?
            .SetPreferredTheme(match policy.theme {
                WindowTheme::System => native::TitleBarTheme::UseDefaultAppMode,
                WindowTheme::Light => native::TitleBarTheme::Light,
                WindowTheme::Dark => native::TitleBarTheme::Dark,
            })?;
        root.cast::<native::FrameworkElement>()?
            .SetRequestedTheme(match policy.theme {
                WindowTheme::System => native::ElementTheme::Default,
                WindowTheme::Light => native::ElementTheme::Light,
                WindowTheme::Dark => native::ElementTheme::Dark,
            })?;

        let needs_metrics = policy.client_size.is_some() || policy.minimum_client_size.is_some();
        if needs_metrics {
            let hwnd = unsafe { window.cast::<native::IWindowNative>()?.WindowHandle()? };
            let dpi = unsafe { native::GetDpiForWindow(hwnd) }.max(96);
            let pixels = |dips: f64| (dips * f64::from(dpi) / 96.0).round() as i32;
            let client_window = app_window.cast::<native::IAppWindow2>()?;

            if let Some((width, height)) = policy.minimum_client_size {
                let outer = app_window.Size()?;
                let inner = client_window.ClientSize()?;
                let non_client_width = outer.width.saturating_sub(inner.width);
                let non_client_height = outer.height.saturating_sub(inner.height);
                let presenter = app_window
                    .Presenter()?
                    .cast::<native::IOverlappedPresenter3>()?;
                presenter.SetPreferredMinimumWidth(Some(
                    pixels(width).saturating_add(non_client_width),
                ))?;
                presenter.SetPreferredMinimumHeight(Some(
                    pixels(height).saturating_add(non_client_height),
                ))?;
            }

            if let Some((width, height)) = policy.client_size {
                resize_window_client(
                    &app_window,
                    native::SizeInt32 {
                        width: pixels(width),
                        height: pixels(height),
                    },
                )?;
            }
        }
        Ok(())
    }
}
