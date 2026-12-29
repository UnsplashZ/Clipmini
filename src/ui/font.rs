//! User-selectable font family for native interface text.
//!
//! The system font stays the default. A chosen family is resolved once to its
//! regular and bold face names, then reused at each call site's own point size.
//! A family that is missing, or that has no usable face, falls back to the
//! system font instead of failing.

use std::cell::RefCell;

use objc2::rc::Retained;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSFont, NSFontManager, NSFontTraitMask};
use objc2_foundation::NSString;

use crate::macos::defaults;

/// AppKit's own private families are reachable through the system default.
const HIDDEN_PREFIX: char = '.';
/// `NSFontManager` weighs faces on a 0-15 scale around 5 regular and 9 bold.
const REGULAR_WEIGHT: isize = 5;
const BOLD_WEIGHT: isize = 9;

struct Faces {
    regular: Retained<NSString>,
    bold: Retained<NSString>,
}

thread_local! {
    /// Saved family; the outer `None` means defaults have not been read yet.
    static FAMILY: RefCell<Option<Option<String>>> = const { RefCell::new(None) };
    /// `None` until resolved; the inner `None` keeps the system font.
    static FACES: RefCell<Option<Option<Faces>>> = const { RefCell::new(None) };
}

pub(crate) fn current_family() -> Option<String> {
    FAMILY.with(|slot| {
        slot.borrow_mut()
            .get_or_insert_with(defaults::font_family)
            .clone()
    })
}

/// Adopts the saved choice; the next font request resolves the new family.
pub(crate) fn set_family(family: Option<&str>) {
    FAMILY.with(|slot| *slot.borrow_mut() = Some(family.map(str::to_owned)));
    FACES.with(|slot| *slot.borrow_mut() = None);
}

pub(crate) fn regular(size: f64) -> Retained<NSFont> {
    face(size, false)
}

pub(crate) fn bold(size: f64) -> Retained<NSFont> {
    face(size, true)
}

/// Fixed-pitch text whose alignment and tab stops must not move.
pub(crate) fn monospaced(size: f64) -> Retained<NSFont> {
    NSFont::monospacedSystemFontOfSize_weight(size, 0.0)
}

/// Shortcut digits that must line up between rows.
pub(crate) fn monospaced_digit(size: f64) -> Retained<NSFont> {
    // SAFETY: AppKit exposes its font weights as immutable globals.
    NSFont::monospacedDigitSystemFontOfSize_weight(size, unsafe {
        objc2_app_kit::NSFontWeightRegular
    })
}

pub(crate) fn available_families() -> Vec<String> {
    let Some(mtm) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let families = NSFontManager::sharedFontManager(mtm).availableFontFamilies();
    let mut names = Vec::with_capacity(families.count());
    for index in 0..families.count() {
        let name = families.objectAtIndex(index).to_string();
        if !name.starts_with(HIDDEN_PREFIX) {
            names.push(name);
        }
    }
    names.sort_by_cached_key(|name| name.to_lowercase());
    names
}

fn face(size: f64, bold: bool) -> Retained<NSFont> {
    let resolved = with_faces(|faces| {
        let name = faces.map(|faces| if bold { &*faces.bold } else { &*faces.regular });
        name.and_then(|name| NSFont::fontWithName_size(name, size))
    });
    resolved.unwrap_or_else(|| {
        if bold {
            NSFont::boldSystemFontOfSize(size)
        } else {
            NSFont::systemFontOfSize(size)
        }
    })
}

fn with_faces<T>(request: impl FnOnce(Option<&Faces>) -> T) -> T {
    FACES.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_none() {
            *slot = Some(current_family().as_deref().and_then(faces_for));
        }
        request(slot.as_ref().and_then(Option::as_ref))
    })
}

fn faces_for(family: &str) -> Option<Faces> {
    let manager = NSFontManager::sharedFontManager(MainThreadMarker::new()?);
    let family = NSString::from_str(family);
    // A renamed or uninstalled family keeps the system font instead of a guess.
    if !manager.availableFontFamilies().containsObject(&family) {
        return None;
    }
    let regular = manager
        .fontWithFamily_traits_weight_size(&family, NSFontTraitMask::empty(), REGULAR_WEIGHT, 13.0)
        .or_else(|| {
            manager
                .availableMembersOfFontFamily(&family)?
                .firstObject()?
                .firstObject()?
                .downcast::<NSString>()
                .ok()
                .and_then(|name| NSFont::fontWithName_size(&name, 13.0))
        })?;
    let bold = manager
        .fontWithFamily_traits_weight_size(
            &family,
            NSFontTraitMask::BoldFontMask,
            BOLD_WEIGHT,
            13.0,
        )
        .unwrap_or_else(|| regular.clone());
    Some(Faces {
        regular: regular.fontName(),
        bold: bold.fontName(),
    })
}
