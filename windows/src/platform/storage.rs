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

pub fn database_size() -> Option<u64> {
    let dir = data_dir()?;
    let mut bytes = 0;
    for suffix in ["", "-wal", "-shm"] {
        match fs::metadata(dir.join(format!("{HISTORY_DB_FILE}{suffix}"))) {
            Ok(metadata) => bytes += metadata.len(),
            Err(error) if !suffix.is_empty() && error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(bytes)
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
    if let Some(limit) = settings.retention.max_bytes
        && ![256, 512, 1024]
            .into_iter()
            .any(|mib| limit == mib * 1_048_576)
    {
        return SettingsLoad::Failed("Invalid history capacity.".into());
    }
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
    if settings.sanitize_reserved_shortcuts() {
        // Persist the cleaned bindings; a write failure still leaves memory sanitized.
        let _ = save_settings_to(path, &settings);
    }
    SettingsLoad::Loaded(Box::new(settings))
}

pub fn save_settings(settings: &Settings) -> Result<(), String> {
    let Some(path) = settings_path() else {
        return Err("Cannot locate the Clipmini data directory.".into());
    };
    save_settings_to(&path, settings)
}

fn save_settings_to(path: &Path, settings: &Settings) -> Result<(), String> {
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

pub enum HistoryOpenError {
    Worker,
    DataDirectory,
    KeyMissing,
    KeyInvalid,
    KeyAccess(std::io::ErrorKind),
    KeyCreation,
    KeyDecryption,
    Database(clipmini::Error),
}

pub fn load_or_create_history() -> Result<History, HistoryOpenError> {
    let dir = ensure_data_dir().ok_or(HistoryOpenError::DataDirectory)?;
    let path = dir.join(HISTORY_DB_FILE);
    let exists = path
        .try_exists()
        .map_err(clipmini::Error::Io)
        .map_err(HistoryOpenError::Database)?;
    let key = load_or_create_key(&dir.join("history.key"), exists)?;
    History::open(&path, key).map_err(HistoryOpenError::Database)
}

fn load_or_create_key(path: &Path, db_exists: bool) -> Result<[u8; KEY_LEN], HistoryOpenError> {
    if path
        .try_exists()
        .map_err(|err| HistoryOpenError::KeyAccess(err.kind()))?
    {
        return read_key(path);
    }
    if db_exists {
        return Err(HistoryOpenError::KeyMissing);
    }
    let mut key = [0u8; KEY_LEN];
    getrandom::fill(&mut key).map_err(|_| HistoryOpenError::KeyCreation)?;
    let sealed = protect(&key)?;
    let mut file = Vec::with_capacity(KEY_MAGIC.len() + 4 + sealed.len());
    file.extend_from_slice(KEY_MAGIC);
    file.extend_from_slice(&(sealed.len() as u32).to_le_bytes());
    file.extend_from_slice(&sealed);
    let temp = path.with_extension("key.tmp");
    fs::write(&temp, file).map_err(|err| HistoryOpenError::KeyAccess(err.kind()))?;
    let existing = wide(temp.as_os_str());
    let replacement = wide(path.as_os_str());
    unsafe {
        MoveFileExW(
            PCWSTR(existing.as_ptr()),
            PCWSTR(replacement.as_ptr()),
            MOVEFILE_REPLACE_EXISTING,
        )
        .map_err(|_| HistoryOpenError::KeyCreation)?;
    }
    Ok(key)
}

fn read_key(path: &Path) -> Result<[u8; KEY_LEN], HistoryOpenError> {
    let bytes = fs::read(path).map_err(|err| HistoryOpenError::KeyAccess(err.kind()))?;
    if bytes.len() < 12 || &bytes[..8] != KEY_MAGIC {
        return Err(HistoryOpenError::KeyInvalid);
    }
    let len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if bytes.len() != 12 + len {
        return Err(HistoryOpenError::KeyInvalid);
    }
    let plain = unprotect(&bytes[12..])?;
    plain.try_into().map_err(|_| HistoryOpenError::KeyInvalid)
}

fn protect(data: &[u8]) -> Result<Vec<u8>, HistoryOpenError> {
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
        .map_err(|_| HistoryOpenError::KeyCreation)?;
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData as _)));
        Ok(bytes)
    }
}

fn unprotect(data: &[u8]) -> Result<Vec<u8>, HistoryOpenError> {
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
        .map_err(|_| HistoryOpenError::KeyDecryption)?;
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
    fn old_preferences_preserve_recording_and_invalid_capacity_fails_closed() {
        let path = std::env::temp_dir().join(format!(
            "clipmini-settings-{}.json",
            getrandom::u64().unwrap()
        ));
        fs::write(
            &path,
            br#"{"capture_enabled":false,"has_seen_onboarding":true,"paused":true}"#,
        )
        .unwrap();
        let SettingsLoad::Loaded(settings) = load_settings_from(&path) else {
            panic!("legacy preferences must load");
        };
        assert!(settings.has_seen_onboarding && settings.paused);
        assert!(!settings.capture_enabled && !settings.hide_previews);
        assert_eq!(settings.retention.max_bytes, None);
        assert!(settings.shortcuts.paste_plain.is_none());
        fs::write(&path, br#"{"retention":{"max_bytes":0}}"#).unwrap();
        assert!(matches!(load_settings_from(&path), SettingsLoad::Failed(_)));
        fs::write(
            &path,
            br#"{"max_entry_mib":0,"retention":{"max_entries":0,"max_age_days":0}}"#,
        )
        .unwrap();
        let SettingsLoad::Loaded(unlimited) = load_settings_from(&path) else {
            panic!("zero retention and item size limits must load as unlimited");
        };
        assert_eq!(unlimited.max_entry_mib, 0);
        assert_eq!(unlimited.max_entry_bytes(), u64::MAX);
        assert_eq!(unlimited.retention.max_entries, 0);
        assert_eq!(unlimited.retention.max_age_days, 0);
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn reserved_paste_shortcut_is_cleared_and_persisted_on_load() {
        use crate::config::{Shortcut, storage_hotkey};
        use global_hotkey::hotkey::{Code, HotKey, Modifiers};

        let path = std::env::temp_dir().join(format!(
            "clipmini-settings-{}.json",
            getrandom::u64().unwrap()
        ));
        let ctrl_v = storage_hotkey(HotKey::new(Some(Modifiers::CONTROL), Code::KeyV));
        let pause = HotKey::new(Some(Modifiers::ALT), Code::KeyP);
        let raw = serde_json::json!({
            "shortcuts": {
                "panel": ctrl_v.clone(),
                "pause": storage_hotkey(pause),
                "paste_plain": ctrl_v,
            }
        });
        fs::write(&path, serde_json::to_vec(&raw).unwrap()).unwrap();

        let SettingsLoad::Loaded(settings) = load_settings_from(&path) else {
            panic!("settings with reserved shortcut must load sanitized");
        };
        assert_eq!(settings.shortcuts.panel, None);
        assert_eq!(settings.shortcuts.paste_plain, None);
        assert_eq!(settings.shortcut(Shortcut::Pause), Some(pause));

        let saved: Settings = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved.shortcuts.panel, None);
        assert_eq!(saved.shortcuts.paste_plain, None);
        assert_eq!(saved.shortcut(Shortcut::Pause), Some(pause));

        let SettingsLoad::Loaded(reloaded) = load_settings_from(&path) else {
            panic!("sanitized settings must reload");
        };
        assert_eq!(reloaded.shortcuts, saved.shortcuts);
        fs::remove_file(path).unwrap();
    }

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
