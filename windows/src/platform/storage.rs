//! Windows data directory, settings persistence and DPAPI key storage.

use std::fs;
use std::path::{Path, PathBuf};

use clipmini::History;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MoveFileExW};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};
use windows::core::PCWSTR;

use crate::config::{HISTORY_DB_FILE, SETTINGS_FILE, Settings};

const KEY_MAGIC: &[u8; 8] = b"CLIPKEY1";
const KEY_LEN: usize = 32;

pub fn data_dir() -> Option<PathBuf> {
    unsafe {
        let com_init = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let result = (|| {
            let raw =
                SHGetKnownFolderPath(&FOLDERID_LocalAppData, Default::default(), None).ok()?;
            let path = raw.to_string().ok();
            CoTaskMemFree(Some(raw.0 as _));
            Some(PathBuf::from(path?).join("Clipmini"))
        })();
        if com_init {
            CoUninitialize();
        }
        result
    }
}

pub fn ensure_data_dir() -> Option<PathBuf> {
    let dir = data_dir()?;
    fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

pub fn settings_path() -> Option<PathBuf> {
    Some(data_dir()?.join(SETTINGS_FILE))
}

pub enum SettingsLoad {
    Loaded(Box<Settings>),
    Missing,
    Failed(String),
}

pub fn load_settings() -> SettingsLoad {
    let Some(path) = settings_path() else {
        return SettingsLoad::Failed("Cannot locate the Clipmini data directory.".into());
    };
    load_settings_from(&path)
}

fn load_settings_from(path: &Path) -> SettingsLoad {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return SettingsLoad::Missing,
        Err(error) => return SettingsLoad::Failed(error.to_string()),
    };
    let mut settings: Settings = match serde_json::from_slice(&bytes) {
        Ok(settings) => settings,
        Err(error) => return SettingsLoad::Failed(error.to_string()),
    };
    settings.max_entry_mib = settings.max_entry_mib.clamp(
        crate::config::MAX_ENTRY_MIN_MIB,
        crate::config::MAX_ENTRY_MAX_MIB,
    );
    settings.retention.max_entries = settings.retention.max_entries.clamp(
        crate::config::RETENTION_MIN_ENTRIES,
        crate::config::RETENTION_MAX_ENTRIES,
    );
    settings.retention.max_age_days = settings.retention.max_age_days.clamp(
        crate::config::RETENTION_MIN_DAYS,
        crate::config::RETENTION_MAX_DAYS,
    );
    settings.visible_rows = settings.visible_rows.clamp(
        *crate::config::VISIBLE_ROWS.start(),
        *crate::config::VISIBLE_ROWS.end(),
    );
    settings.panel_scale = settings
        .panel_scale
        .clamp(crate::config::SCALE_MIN, crate::config::SCALE_MAX);
    settings.font_family = crate::ui::font::validate(settings.font_family.as_deref());
    SettingsLoad::Loaded(Box::new(settings))
}

pub fn save_settings(settings: &Settings) -> Result<(), String> {
    let Some(path) = settings_path() else {
        return Err("Cannot locate the Clipmini data directory.".into());
    };
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(settings).map_err(|error| error.to_string())?;
    let temp = path.with_extension("json.tmp");
    fs::write(&temp, bytes).map_err(|error| error.to_string())?;
    let existing = wide(temp.as_os_str());
    let replacement = wide(path.as_os_str());
    unsafe {
        MoveFileExW(
            PCWSTR(existing.as_ptr()),
            PCWSTR(replacement.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
        .map_err(|error| error.to_string())
    }
}

fn wide(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().chain(Some(0)).collect()
}

pub fn load_or_create_history() -> Result<History, String> {
    let dir = ensure_data_dir()
        .ok_or_else(|| "Cannot create the Clipmini data directory.".to_string())?;
    let path = dir.join(HISTORY_DB_FILE);
    let key = load_or_create_key(&dir.join("history.key"), path.exists())?;
    History::open(&path, key).map_err(|error| error.to_string())
}

fn load_or_create_key(path: &Path, db_exists: bool) -> Result<[u8; KEY_LEN], String> {
    if path.exists() {
        return read_key(path);
    }
    if db_exists {
        return Err(
            "The Clipmini history key file is missing; keeping the existing history database."
                .into(),
        );
    }
    let mut key = [0u8; KEY_LEN];
    getrandom::fill(&mut key).map_err(|error| error.to_string())?;
    let sealed = protect(&key)?;
    let mut file = Vec::with_capacity(KEY_MAGIC.len() + 4 + sealed.len());
    file.extend_from_slice(KEY_MAGIC);
    file.extend_from_slice(&(sealed.len() as u32).to_le_bytes());
    file.extend_from_slice(&sealed);
    let temp = path.with_extension("key.tmp");
    fs::write(&temp, file).map_err(|error| error.to_string())?;
    let existing = wide(temp.as_os_str());
    let replacement = wide(path.as_os_str());
    unsafe {
        MoveFileExW(
            PCWSTR(existing.as_ptr()),
            PCWSTR(replacement.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
        .map_err(|error| error.to_string())?;
    }
    Ok(key)
}

fn read_key(path: &Path) -> Result<[u8; KEY_LEN], String> {
    let bytes = fs::read(path).map_err(|error| error.to_string())?;
    if bytes.len() < 12 || &bytes[..8] != KEY_MAGIC {
        return Err("The Clipmini history key file is invalid.".into());
    }
    let len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if bytes.len() != 12 + len {
        return Err("The Clipmini history key file is truncated.".into());
    }
    let plain = unprotect(&bytes[12..])?;
    plain
        .try_into()
        .map_err(|_| "The Clipmini history key has an invalid length.".to_string())
}

fn protect(data: &[u8]) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .map_err(|error| error.to_string())?;
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData as _)));
        Ok(bytes)
    }
}

fn unprotect(data: &[u8]) -> Result<Vec<u8>, String> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .map_err(|_| "The Clipmini history key cannot be decrypted for this user.".to_string())?;
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData as _)));
        Ok(bytes)
    }
}

pub fn open_data_dir() {
    if let Some(dir) = data_dir() {
        let _ = std::process::Command::new("explorer.exe").arg(dir).spawn();
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    #[test]
    fn missing_and_broken_settings_are_distinct() {
        let path = std::env::temp_dir().join(format!(
            "clipmini-settings-{}.json",
            getrandom::u64().unwrap()
        ));
        assert!(matches!(load_settings_from(&path), SettingsLoad::Missing));
        fs::write(&path, b"{").unwrap();
        assert!(matches!(load_settings_from(&path), SettingsLoad::Failed(_)));
        assert_eq!(fs::read(&path).unwrap(), b"{");
        fs::remove_file(path).unwrap();
    }
}
