//! Application-wide WinUI element theme shared by every Clipmini window.

use std::sync::atomic::{AtomicU8, Ordering};

use windows_reactor::WindowTheme;

use crate::config::AppTheme;

static CURRENT: AtomicU8 = AtomicU8::new(0);

pub fn set(theme: AppTheme) {
    let value = match theme {
        AppTheme::System => 0,
        AppTheme::Light => 1,
        AppTheme::Dark => 2,
    };
    CURRENT.store(value, Ordering::SeqCst);
}

pub fn window() -> WindowTheme {
    match CURRENT.load(Ordering::SeqCst) {
        1 => WindowTheme::Light,
        2 => WindowTheme::Dark,
        _ => WindowTheme::System,
    }
}
