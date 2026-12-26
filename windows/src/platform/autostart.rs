//! Per-user autostart registration.
//!
//! The entry lives in `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
//! under the value name `Clipmini` and is exactly the quoted path to the
//! running executable followed by ` --autostart`.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::HSTRING;

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE_NAME: &str = "Clipmini";
const AUTOSTART_ARG: &str = " --autostart";

/// Whether the registered command is exactly the one this executable writes.
///
/// The registry is read every time, so an entry left by an older installation
/// (a stale path) reports `false` and can be repaired with
/// [`set_enabled(true)`](set_enabled).
pub fn enabled() -> bool {
    let Some(expected) = expected_command() else {
        return false;
    };
    read_value().is_some_and(|actual| actual == expected)
}

/// Writes or removes the `Clipmini` autostart value.
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    let key = HSTRING::from(RUN_KEY);
    let value = HSTRING::from(VALUE_NAME);
    if enabled {
        let mut data = expected_command()
            .ok_or_else(|| "Cannot locate the Clipmini executable.".to_string())?;
        data.push(0);
        let result = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                &key,
                &value,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                (data.len() * 2) as u32,
            )
        };
        if result == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(registry_error("Cannot enable autostart", result))
        }
    } else {
        let result = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &key, &value) };
        if result == ERROR_SUCCESS
            || result == ERROR_FILE_NOT_FOUND
            || result == ERROR_PATH_NOT_FOUND
        {
            Ok(())
        } else {
            Err(registry_error("Cannot disable autostart", result))
        }
    }
}

/// The registry command for the current executable, without a terminator.
fn expected_command() -> Option<Vec<u16>> {
    let executable = std::env::current_exe().ok()?;
    Some(command_line(&executable))
}

fn command_line(executable: &Path) -> Vec<u16> {
    let mut line = Vec::with_capacity(executable.as_os_str().len());
    line.push(u16::from(b'"'));
    line.extend(executable.as_os_str().encode_wide());
    line.push(u16::from(b'"'));
    line.extend(AUTOSTART_ARG.encode_utf16());
    line
}

/// Reads the current `REG_SZ` value, without its trailing NUL, if present.
fn read_value() -> Option<Vec<u16>> {
    let key = HSTRING::from(RUN_KEY);
    let value = HSTRING::from(VALUE_NAME);
    let mut size = 0u32;
    unsafe {
        // A null buffer asks for the required byte count.
        let result = RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            &value,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        );
        if result != ERROR_SUCCESS || size < 2 || !size.is_multiple_of(2) {
            return None;
        }
        let mut buffer = vec![0u16; size.div_ceil(2) as usize];
        if RegGetValueW(
            HKEY_CURRENT_USER,
            &key,
            &value,
            RRF_RT_REG_SZ,
            None,
            Some(buffer.as_mut_ptr().cast()),
            Some(&mut size),
        ) != ERROR_SUCCESS
            || !size.is_multiple_of(2)
        {
            return None;
        }
        buffer.truncate(size as usize / 2);
        while buffer.last() == Some(&0) {
            buffer.pop();
        }
        Some(buffer)
    }
}

fn registry_error(context: &str, code: WIN32_ERROR) -> String {
    let message = windows::core::Error::from_hresult(code.to_hresult()).message();
    format!("{context}: {message}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn command_line_quotes_the_executable_and_appends_the_flag() {
        let line = command_line(&PathBuf::from(r"C:\Program Files\Clipmini\clipmini.exe"));
        assert_eq!(
            String::from_utf16(&line).unwrap(),
            r#""C:\Program Files\Clipmini\clipmini.exe" --autostart"#
        );
    }
}
