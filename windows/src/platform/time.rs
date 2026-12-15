//! Local time helpers.

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::System::Time::{
    FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime,
    TzSpecificLocalTimeToSystemTime,
};

pub fn preferred_chinese() -> bool {
    let lang = std::env::var("LANG").unwrap_or_default();
    if lang.to_ascii_lowercase().starts_with("zh") {
        return true;
    }
    // GetUserDefaultUILanguage is the authoritative system choice.
    unsafe {
        let id = windows::Win32::Globalization::GetUserDefaultUILanguage();
        (id & 0x3ff) == 0x04
    }
}

pub fn local_system_time(millis: i64) -> SYSTEMTIME {
    let ticks = (millis.max(0) as u64 + 11_644_473_600_000) * 10_000;
    let file = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    let mut local = SYSTEMTIME::default();
    unsafe {
        let _ = FileTimeToSystemTime(&file, &mut utc);
        let _ = SystemTimeToTzSpecificLocalTime(None, &utc, &mut local);
    }
    local
}

pub fn start_of_day(millis: i64) -> i64 {
    let local = local_system_time(millis);
    let midnight = SYSTEMTIME {
        wYear: local.wYear,
        wMonth: local.wMonth,
        wDayOfWeek: local.wDayOfWeek,
        wDay: local.wDay,
        ..SYSTEMTIME::default()
    };
    let mut utc = SYSTEMTIME::default();
    let mut file = FILETIME::default();
    // Resolve local midnight through the offset in effect at midnight, not the
    // offset at `millis`; subtracting the current wall-clock time would cross a
    // DST boundary on transition days.
    let converted = unsafe {
        TzSpecificLocalTimeToSystemTime(None, &midnight, &mut utc).is_ok()
            && SystemTimeToFileTime(&utc, &mut file).is_ok()
    };
    if converted {
        let ticks = (u64::from(file.dwHighDateTime) << 32) | u64::from(file.dwLowDateTime);
        return (ticks / 10_000) as i64 - 11_644_473_600_000;
    }
    let offset = (local.wHour as i64 * 3600 + local.wMinute as i64 * 60 + local.wSecond as i64)
        * 1000
        + local.wMilliseconds as i64;
    millis - offset
}

pub fn format_datetime(millis: i64) -> String {
    let local = local_system_time(millis);
    format!(
        "{:02}-{:02} {:02}:{:02}",
        local.wMonth, local.wDay, local.wHour, local.wMinute
    )
}
