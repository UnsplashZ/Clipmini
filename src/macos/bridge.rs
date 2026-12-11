//! Small helpers to cross the Objective-C exception boundary and to create
//! autorelease pools around native calls made off the main thread.

use std::panic::AssertUnwindSafe;

/// Runs `f`, converting an Objective-C exception into `None`.
///
/// Objective-C exceptions must never unwind into foreign (C) frames, so every
/// pasteboard/AppKit call used from a background thread goes through here.
pub fn guard<T, F>(f: F) -> Option<T>
where
    F: FnOnce() -> T,
{
    objc2::exception::catch(AssertUnwindSafe(f)).ok()
}

/// Drains the current thread's autorelease pool immediately.
pub fn pool<T, F>(f: F) -> T
where
    F: FnOnce() -> T,
{
    objc2::rc::autoreleasepool(|_pool| f())
}
