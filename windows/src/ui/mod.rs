pub mod compose;
pub mod font;
pub mod hover;
pub mod ocr;
pub mod onboarding;
pub mod panel;
pub mod quicklook;
pub mod quicklook_doc;
pub mod settings;
pub mod strings;
pub mod theme;

/// Applies the application artwork to a native WinUI title bar.
pub fn with_window_icon(visuals: windows_reactor::WindowVisuals) -> windows_reactor::WindowVisuals {
    let icon = crate::icon_path();
    visuals.icon(icon.to_string_lossy().into_owned())
}
