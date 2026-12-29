//! Installed-font selection for the UI.
//!
//! The configured family is kept in a thread-local because Reactor rebuilds
//! every view on the WinUI thread; the settings page and all later windows
//! read the same configured choice. Reactor exposes `TextBlock.FontFamily`
//! only, so native control fonts (TextBox, ComboBox, InfoBar, dialogs) keep
//! the system family.

use std::cell::RefCell;
use std::rc::Rc;

use windows::Win32::Foundation::LPARAM;
use windows::Win32::Graphics::Gdi::{
    DEFAULT_CHARSET, DEVICE_FONTTYPE, EnumFontFamiliesExW, GetDC, LOGFONTW, RASTER_FONTTYPE,
    ReleaseDC, TEXTMETRICW,
};
use windows_reactor::TextBlock;

thread_local! {
    static CONFIGURED: RefCell<Option<Rc<str>>> = const { RefCell::new(None) };
    static INSTALLED: RefCell<Option<Rc<Vec<String>>>> = const { RefCell::new(None) };
}

/// Applies the configured family to a text surface.
pub trait WithUiFont: Sized {
    fn ui_font(self) -> Self;
}

impl WithUiFont for TextBlock {
    fn ui_font(self) -> Self {
        match family() {
            Some(family) => self.font_family(family.as_ref()),
            None => self,
        }
    }
}

/// A button/navigation label that follows the configured family.
pub fn label(text: impl AsRef<str>) -> TextBlock {
    TextBlock::new().text(text.as_ref()).ui_font()
}

/// Sets the family used by views built after this call.
pub fn set_family(family: Option<String>) {
    let family = family
        .map(|family| Rc::<str>::from(family.trim()))
        .filter(|family| !family.is_empty());
    CONFIGURED.with(|slot| *slot.borrow_mut() = family);
}

/// The family configured for this thread, or `None` for the system default.
pub fn family() -> Option<Rc<str>> {
    CONFIGURED.with(|slot| slot.borrow().clone())
}

/// Returns a canonical installed family, falling back to system when unknown.
pub fn validate(saved: Option<&str>) -> Option<String> {
    let saved = saved?.trim();
    if saved.is_empty() {
        return None;
    }
    let installed = installed_families();
    validate_against(Some(saved), &installed)
}

/// Sorted, de-duplicated installed families, enumerated once per process.
pub fn installed_families() -> Rc<Vec<String>> {
    INSTALLED.with(|slot| {
        if let Some(cached) = slot.borrow().as_ref() {
            return Rc::clone(cached);
        }
        let families = Rc::new(load_installed_families());
        *slot.borrow_mut() = Some(Rc::clone(&families));
        families
    })
}

/// Pure validation used by [`validate`]; an empty or unknown name is system.
pub(crate) fn validate_against(saved: Option<&str>, installed: &[String]) -> Option<String> {
    let saved = saved?.trim();
    if saved.is_empty() {
        return None;
    }
    installed
        .iter()
        .find(|family| same_family(family, saved))
        .cloned()
}

fn load_installed_families() -> Vec<String> {
    let mut faces: Vec<(String, u32)> = Vec::new();
    unsafe {
        let dc = GetDC(None);
        if dc.is_invalid() {
            return Vec::new();
        }
        let query = LOGFONTW {
            lfCharSet: DEFAULT_CHARSET,
            ..Default::default()
        };
        let sink = LPARAM((&mut faces as *mut Vec<(String, u32)>) as isize);
        EnumFontFamiliesExW(dc, &query, Some(collect_face), sink, 0);
        ReleaseDC(None, dc);
    }
    collect_families(faces)
}

unsafe extern "system" fn collect_face(
    logfont: *const LOGFONTW,
    _metric: *const TEXTMETRICW,
    font_type: u32,
    sink: LPARAM,
) -> i32 {
    if font_type & (RASTER_FONTTYPE | DEVICE_FONTTYPE) != 0 {
        return 1;
    }
    let logfont = unsafe { &*logfont };
    if let Some(name) = face_name(&logfont.lfFaceName) {
        let faces = unsafe { &mut *(sink.0 as *mut Vec<(String, u32)>) };
        faces.push((name, font_type));
    }
    1
}

fn face_name(face: &[u16; 32]) -> Option<String> {
    let end = face.iter().position(|&unit| unit == 0)?;
    let name = String::from_utf16_lossy(&face[..end]);
    usable_family(&name).map(str::to_owned)
}

/// Drops vertical and hidden faces, de-duplicates families and sorts them.
fn collect_families(faces: Vec<(String, u32)>) -> Vec<String> {
    let mut families: Vec<String> = faces
        .into_iter()
        .filter(|(_, font_type)| font_type & (RASTER_FONTTYPE | DEVICE_FONTTYPE) == 0)
        .filter_map(|(name, _)| usable_family(&name).map(str::to_owned))
        .collect();
    families.sort_by(|left, right| folded(left).cmp(folded(right)));
    families.dedup_by(|left, right| same_family(left, right));
    families
}

fn usable_family(name: &str) -> Option<&str> {
    let name = name.trim();
    if name.is_empty()
        || name.starts_with('@')
        || name.starts_with('.')
        || name.encode_utf16().count() >= 32
    {
        return None;
    }
    Some(name)
}

fn folded(name: &str) -> impl Iterator<Item = char> + '_ {
    name.chars().flat_map(char::to_lowercase)
}

pub(crate) fn same_family(left: &str, right: &str) -> bool {
    folded(left.trim()).eq(folded(right.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_list_filters_vertical_hidden_and_raster_faces() {
        let faces = vec![
            ("Segoe UI".into(), 4),
            ("@Segoe UI".into(), 4),
            (".Hidden".into(), 4),
            ("  ".into(), 4),
            ("Arial".into(), 4),
            ("Arial".into(), 1),
            ("Arial".into(), 2),
            ("A".repeat(32), 4),
        ];
        assert_eq!(collect_families(faces), vec!["Arial", "Segoe UI"]);
    }

    #[test]
    fn face_names_end_at_the_nul_terminator() {
        let mut face = [0u16; 32];
        for (slot, unit) in face.iter_mut().zip("Segoe UI".encode_utf16()) {
            *slot = unit;
        }
        assert_eq!(face_name(&face).as_deref(), Some("Segoe UI"));

        let truncated: Vec<u16> = "A".repeat(32).encode_utf16().collect();
        face.copy_from_slice(&truncated);
        assert_eq!(face_name(&face), None);
    }

    #[test]
    fn family_list_deduplicates_case_insensitively() {
        let faces = vec![
            ("segoe ui".into(), 4),
            ("Segoe UI".into(), 4),
            ("SEGOE UI".into(), 4),
        ];
        assert_eq!(collect_families(faces), vec!["segoe ui"]);
    }

    #[test]
    fn saved_family_must_match_an_installed_one() {
        let installed = vec!["Segoe UI".to_string(), "微软雅黑".to_string()];
        assert_eq!(
            validate_against(Some("segoe ui"), &installed).as_deref(),
            Some("Segoe UI")
        );
        assert_eq!(
            validate_against(Some("微软雅黑"), &installed).as_deref(),
            Some("微软雅黑")
        );
        assert_eq!(validate_against(Some("Missing Font"), &installed), None);
        assert_eq!(validate_against(Some("  "), &installed), None);
        assert_eq!(validate_against(None, &installed), None);
    }
}
