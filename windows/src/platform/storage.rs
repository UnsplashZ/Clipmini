//! Windows data directory, settings persistence and DPAPI key storage.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use clipmini::History;
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS, HLOCAL, LocalFree};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};
use windows::core::{PCWSTR, w};

use crate::config::{HISTORY_DB_FILE, SETTINGS_FILE, Settings};

const KEY_MAGIC: &[u8; 8] = b"CLIPKEY1";
const KEY_LEN: usize = 32;

pub fn data_dir() -> Option<PathBuf> {
    static DATA_DIR: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    DATA_DIR.get_or_init(resolve_data_dir).clone()
}

fn resolve_data_dir() -> Option<PathBuf> {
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

pub fn database_size() -> Option<u64> {
    let dir = data_dir()?;
    let mut bytes = 0u64;
    for suffix in ["", "-wal", "-shm"] {
        match fs::metadata(dir.join(format!("{HISTORY_DB_FILE}{suffix}"))) {
            Ok(metadata) if metadata.is_file() => bytes = bytes.checked_add(metadata.len())?,
            Ok(_) => return None,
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

pub struct SettingsRead {
    pub load: SettingsLoad,
    pub capture_enabled_present: bool,
    pub retention_defaulted: bool,
}

pub fn load_settings_readonly() -> SettingsRead {
    read_settings(settings_path().as_deref())
}

#[cfg(test)]
fn load_settings_from(path: &Path) -> SettingsLoad {
    read_settings(Some(path)).load
}

pub(crate) fn read_settings(path: Option<&Path>) -> SettingsRead {
    let mut result = SettingsRead {
        load: SettingsLoad::Missing,
        capture_enabled_present: false,
        retention_defaulted: true,
    };
    result.load = match path {
        Some(path) => parse_settings(path, &mut result),
        None => SettingsLoad::Failed("Cannot locate the Clipmini data directory.".into()),
    };
    result
}

fn parse_settings(path: &Path, meta: &mut SettingsRead) -> SettingsLoad {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return SettingsLoad::Missing,
        Err(error) => return SettingsLoad::Failed(error.to_string()),
    };
    let mut settings: Settings = match serde_json::from_slice(&bytes) {
        Ok(settings) => settings,
        Err(error) => return SettingsLoad::Failed(error.to_string()),
    };
    let Ok(serde_json::Value::Object(raw)) = serde_json::from_slice(&bytes) else {
        return SettingsLoad::Failed("Expected a settings object.".into());
    };
    // Absent max_bytes means unlimited and cannot tighten retention.
    meta.retention_defaulted = raw
        .get("retention")
        .and_then(|r| r.as_object())
        .is_none_or(|r| !r.contains_key("max_entries") || !r.contains_key("max_age_days"));
    settings.excluded_file_types =
        crate::config::parse_excluded_file_types(&settings.excluded_file_types.join("\n"));
    if settings.retention.max_bytes == Some(0) {
        return SettingsLoad::Failed("Invalid history capacity.".into());
    }
    settings.visible_rows = settings.visible_rows.clamp(
        *crate::config::VISIBLE_ROWS.start(),
        *crate::config::VISIBLE_ROWS.end(),
    );
    settings.panel_scale = settings
        .panel_scale
        .clamp(crate::config::SCALE_MIN, crate::config::SCALE_MAX);
    settings.font_family = crate::ui::font::validate(settings.font_family.as_deref());
    settings.sanitize_reserved_shortcuts();
    meta.capture_enabled_present = raw.contains_key("capture_enabled");
    settings.capture_enabled &= meta.capture_enabled_present;
    SettingsLoad::Loaded(Box::new(settings))
}

pub fn save_settings(settings: &Settings) -> Result<(), String> {
    let Some(path) = settings_path() else {
        return Err("Cannot locate the Clipmini data directory.".into());
    };
    save_settings_to(&path, settings)
}

fn write_temp_file(path: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("clipmini");
    let token = getrandom::u64().map_err(std::io::Error::other)?;
    let temp = parent.join(format!(".{stem}.{token:016x}.tmp"));
    write_new_file(&temp, bytes)?;
    Ok(temp)
}

fn write_new_file(temp: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // Only clean up files we created, never another writer's file.
    let mut file = fs::File::create_new(temp)?;
    let result = file.write_all(bytes).and_then(|_| file.sync_all());
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

fn save_settings_to(path: &Path, settings: &Settings) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let bytes = serde_json::to_vec_pretty(settings).map_err(|error| error.to_string())?;
    let temp = write_temp_file(path, &bytes).map_err(|error| error.to_string())?;
    let existing = wide(temp.as_os_str());
    let replacement = wide(path.as_os_str());
    let moved = unsafe {
        MoveFileExW(
            PCWSTR(existing.as_ptr()),
            PCWSTR(replacement.as_ptr()),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if let Err(error) = moved {
        let _ = fs::remove_file(&temp);
        return Err(error.to_string());
    }
    Ok(())
}

fn wide(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().chain(Some(0)).collect()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StorageFiles {
    pub database_bytes: Option<u64>,
    pub wal: bool,
    pub shm: bool,
    pub key: bool,
    pub unreadable: bool,
}

impl StorageFiles {
    pub fn incomplete(&self) -> bool {
        self.unreadable || (self.database_bytes.unwrap_or(0) == 0 && (self.wal || self.shm))
    }

    pub fn has_data(&self) -> bool {
        self.database_bytes.is_some() || self.wal || self.shm || self.key || self.unreadable
    }
}

pub fn inspect_storage_files(dir: &Path) -> StorageFiles {
    let mut files = StorageFiles::default();
    match fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return files,
        Err(_) => files.unreadable = true,
        Ok(_) => {}
    }
    let mut inspect = |name: &str| match fs::symlink_metadata(dir.join(name)) {
        Ok(m) if m.is_file() => Some(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        _ => {
            files.unreadable = true;
            None
        }
    };
    files.database_bytes = inspect(HISTORY_DB_FILE);
    files.wal = inspect(&format!("{HISTORY_DB_FILE}-wal")).is_some();
    files.shm = inspect(&format!("{HISTORY_DB_FILE}-shm")).is_some();
    files.key = inspect("history.key").is_some();
    files
}

const RECOVERY_FILE: &str = ".recovery-pending";
const REG_KEY: PCWSTR = w!("Software\\Clipmini");
const REG_VALUE: PCWSTR = w!("RecoveryPending");

fn directory_id(dir: &Path) -> std::io::Result<Vec<u16>> {
    let path = fs::canonicalize(dir).or_else(|_| std::path::absolute(dir))?;
    let path = path.to_str().ok_or(std::io::ErrorKind::InvalidData)?;
    let path = path
        .strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('/', "\\")
        .to_lowercase();
    Ok(path
        .trim_end_matches('\\')
        .encode_utf16()
        .chain(Some(0))
        .collect())
}

fn read_registry_marker() -> std::io::Result<Option<Vec<u16>>> {
    let mut size = 0;
    unsafe {
        let result = RegGetValueW(
            HKEY_CURRENT_USER,
            REG_KEY,
            REG_VALUE,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        );
        if matches!(result, ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND) {
            return Ok(None);
        }
        if result != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(result.0 as i32));
        }
        if !(2..=65536).contains(&size) || !size.is_multiple_of(2) {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        let mut data = vec![0u16; size as usize / 2];
        let result = RegGetValueW(
            HKEY_CURRENT_USER,
            REG_KEY,
            REG_VALUE,
            RRF_RT_REG_SZ,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut size),
        );
        if result != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(result.0 as i32));
        }
        data.truncate(size as usize / 2);
        Ok(Some(data))
    }
}

fn write_registry_marker(data: Option<&[u16]>) -> std::io::Result<()> {
    let Some(data) = data else {
        let result = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, REG_KEY, REG_VALUE) };
        return match result {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()),
            _ => Err(std::io::Error::from_raw_os_error(result.0 as i32)),
        };
    };
    let result = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            REG_KEY,
            REG_VALUE,
            REG_SZ.0,
            Some(data.as_ptr().cast()),
            (data.len() * 2) as u32,
        )
    };
    if result != ERROR_SUCCESS {
        return Err(std::io::Error::from_raw_os_error(result.0 as i32));
    }
    Ok(())
}

struct RecoveryMarker<
    R = fn() -> std::io::Result<Option<Vec<u16>>>,
    W = fn(Option<&[u16]>) -> std::io::Result<()>,
> {
    read: R,
    write: W,
}

impl<R, W> RecoveryMarker<R, W>
where
    R: Fn() -> std::io::Result<Option<Vec<u16>>>,
    W: Fn(Option<&[u16]>) -> std::io::Result<()>,
{
    fn registry_pending(&self, dir: &Path) -> std::io::Result<bool> {
        let Some(marker) = (self.read)()? else {
            return Ok(false);
        };
        Ok(marker == directory_id(dir)?)
    }

    fn pending(&self, dir: &Path) -> std::io::Result<bool> {
        match dir.join(RECOVERY_FILE).try_exists() {
            Ok(true) => Ok(true),
            Ok(false) => self.registry_pending(dir),
            Err(e) => {
                if self.registry_pending(dir)? {
                    Ok(true)
                } else {
                    Err(e)
                }
            }
        }
    }

    fn mark(&self, dir: &Path) -> std::io::Result<()> {
        match write_new_file(&dir.join(RECOVERY_FILE), b"1") {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
            Err(_) => (self.write)(Some(&directory_id(dir)?)),
        }
    }

    fn clear(&self, dir: &Path) -> std::io::Result<()> {
        if self.registry_pending(dir)? {
            (self.write)(None)?;
        }
        match fs::remove_file(dir.join(RECOVERY_FILE)) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }
}

const MARKER: RecoveryMarker = RecoveryMarker {
    read: read_registry_marker,
    write: write_registry_marker,
};

pub fn recovery_pending(dir: &Path) -> std::io::Result<bool> {
    MARKER.pending(dir)
}
pub fn mark_recovery_pending(dir: &Path) -> std::io::Result<()> {
    MARKER.mark(dir)
}
pub fn clear_recovery_pending(dir: &Path) -> std::io::Result<()> {
    MARKER.clear(dir)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryOpenErrorKind {
    Worker,
    DataDirectory,
    IncompleteStorage,
    KeyMissing,
    KeyInvalid,
    KeyAccess,
    KeyCreation,
    KeyDecryption,
    Database,
}

#[derive(Debug)]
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

const INCOMPLETE: &str = "incomplete Windows history storage";

impl HistoryOpenError {
    // The legacy strings module exhaustively matches the old variants.
    #[allow(non_upper_case_globals)]
    pub const IncompleteStorage: Self = Self::Database(clipmini::Error::Corrupt(INCOMPLETE));

    pub fn kind(&self) -> HistoryOpenErrorKind {
        use HistoryOpenErrorKind as Kind;
        match self {
            Self::Worker => Kind::Worker,
            Self::DataDirectory => Kind::DataDirectory,
            Self::KeyMissing => Kind::KeyMissing,
            Self::KeyInvalid => Kind::KeyInvalid,
            Self::KeyAccess(_) => Kind::KeyAccess,
            Self::KeyCreation => Kind::KeyCreation,
            Self::KeyDecryption => Kind::KeyDecryption,
            Self::Database(clipmini::Error::Corrupt(INCOMPLETE)) => Kind::IncompleteStorage,
            Self::Database(_) => Kind::Database,
        }
    }
}

pub fn load_or_create_history() -> Result<History, HistoryOpenError> {
    let dir = data_dir().ok_or(HistoryOpenError::DataDirectory)?;
    open_in(&dir)
}

/// A rebuild is allowed only for an orphaned WAL/SHM. Move the original
/// files together (database/sidecars first, key last) so an interrupted
/// rebuild rolls back cleanly and leaves recoverable copies.
pub fn rebuild_incomplete(dir: &Path) -> std::io::Result<()> {
    let files = inspect_storage_files(dir);
    if files.unreadable || !files.incomplete() {
        return Err(std::io::Error::other(
            "Storage changed. Recheck the data directory.",
        ));
    }
    let suffix = getrandom::u64().map_err(std::io::Error::other)?;
    let backup = dir.join(format!("incomplete-{}-{suffix:016x}", clipmini::now_millis()));
    fs::create_dir(&backup)?;
    let order = [
        "history.db-wal",
        "history.db-shm",
        HISTORY_DB_FILE,
        "history.key",
    ];
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(order.len());
    for file in order {
        let source = dir.join(file);
        match source.try_exists() {
            Ok(true) => {
                let dest = backup.join(file);
                if let Err(error) = fs::rename(&source, &dest) {
                    for (orig, dst) in moved.into_iter().rev() {
                        let _ = fs::rename(dst, orig);
                    }
                    let _ = fs::remove_dir(&backup);
                    return Err(error);
                }
                moved.push((source, dest));
            }
            Ok(false) => {}
            Err(error) => {
                for (orig, dst) in moved.into_iter().rev() {
                    let _ = fs::rename(dst, orig);
                }
                let _ = fs::remove_dir(&backup);
                return Err(error);
            }
        }
    }
    Ok(())
}

fn open_in(dir: &Path) -> Result<History, HistoryOpenError> {
    let files = inspect_storage_files(dir);
    if files.incomplete() {
        return Err(HistoryOpenError::IncompleteStorage);
    }
    fs::create_dir_all(dir).map_err(|_| HistoryOpenError::DataDirectory)?;
    let path = dir.join(HISTORY_DB_FILE);
    let key = load_or_create_key(&dir.join("history.key"), files.database_bytes.is_some())?;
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
    let temp =
        write_temp_file(path, &file).map_err(|err| HistoryOpenError::KeyAccess(err.kind()))?;
    let existing = wide(temp.as_os_str());
    let replacement = wide(path.as_os_str());
    // Never overwrite an existing key file created concurrently.
    let moved = unsafe {
        MoveFileExW(
            PCWSTR(existing.as_ptr()),
            PCWSTR(replacement.as_ptr()),
            MOVEFILE_WRITE_THROUGH,
        )
    };
    if let Err(error) = moved {
        let _ = fs::remove_file(&temp);
        if error.code() == ERROR_ALREADY_EXISTS.to_hresult()
            || error.code() == ERROR_FILE_EXISTS.to_hresult()
        {
            return read_key(path);
        }
        return Err(HistoryOpenError::KeyCreation);
    }
    Ok(key)
}

fn read_key(path: &Path) -> Result<[u8; KEY_LEN], HistoryOpenError> {
    let bytes = fs::read(path).map_err(|err| HistoryOpenError::KeyAccess(err.kind()))?;
    if bytes.len() < 12 || &bytes[..8] != KEY_MAGIC {
        return Err(HistoryOpenError::KeyInvalid);
    }
    let len = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if len == 0 || len != bytes.len() - 12 {
        return Err(HistoryOpenError::KeyInvalid);
    }
    unprotect(&bytes[12..])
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
        if output.pbData.is_null() {
            return Err(HistoryOpenError::KeyCreation);
        }
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(output.pbData as _)));
        if bytes.is_empty() {
            return Err(HistoryOpenError::KeyCreation);
        }
        Ok(bytes)
    }
}

fn unprotect(data: &[u8]) -> Result<[u8; KEY_LEN], HistoryOpenError> {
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
        if output.pbData.is_null() {
            return Err(HistoryOpenError::KeyDecryption);
        }
        let slice = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        // Copy directly into the key and wipe DPAPI memory even for a bad length.
        let key = <[u8; KEY_LEN]>::try_from(&*slice).map_err(|_| HistoryOpenError::KeyInvalid);
        for byte in slice.iter_mut() {
            std::ptr::write_volatile(byte, 0);
        }
        let _ = LocalFree(Some(HLOCAL(output.pbData as _)));
        key
    }
}

fn windows_explorer_path() -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetWindowsDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    }
    let mut buf = [0u16; 260];
    let len = unsafe { GetWindowsDirectoryW(buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let dir = if len == 0 {
        return None;
    } else if len < buf.len() {
        std::ffi::OsString::from_wide(&buf[..len])
    } else {
        let mut expanded = vec![0u16; len];
        let written =
            unsafe { GetWindowsDirectoryW(expanded.as_mut_ptr(), expanded.len() as u32) } as usize;
        if written == 0 || written >= expanded.len() {
            return None;
        }
        std::ffi::OsString::from_wide(&expanded[..written])
    };
    Some(PathBuf::from(dir).join("explorer.exe"))
}

pub fn open_data_dir() {
    if let (Some(dir), Some(explorer)) = (data_dir(), windows_explorer_path()) {
        let _ = std::process::Command::new(explorer).arg(dir).spawn();
    }
}

#[cfg(test)]
mod settings_tests {
    #[test]
    fn preflight_never_repairs_orphans_or_writes_settings() {
        let dir = std::env::temp_dir().join(format!("clipmini-{}", getrandom::u64().unwrap()));
        assert!(!inspect_storage_files(&dir).has_data());
        assert!(!dir.exists());
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(".instance.lock"), []).unwrap();
        assert!(!inspect_storage_files(&dir).has_data());
        for suffix in ["-wal", "-shm"] {
            let side = dir.join(format!("{HISTORY_DB_FILE}{suffix}"));
            fs::write(&side, b"keep").unwrap();
            let db = dir.join(HISTORY_DB_FILE);
            for exists in [false, true] {
                if exists {
                    fs::write(&db, []).unwrap();
                }
                assert_eq!(
                    open_in(&dir).err().unwrap().kind(),
                    HistoryOpenErrorKind::IncompleteStorage
                );
                assert_eq!(db.exists(), exists);
                assert!(!dir.join("history.key").exists());
                assert_eq!(fs::read(&side).unwrap(), b"keep");
            }
            fs::remove_file(side).unwrap();
            fs::remove_file(db).unwrap();
        }
        let path = dir.join(SETTINGS_FILE);
        fs::write(&path, b"{}").unwrap();
        assert!(inspect_storage_files(&path).incomplete());
        let result = read_settings(Some(&path));
        assert!(!result.capture_enabled_present && result.retention_defaulted);
        assert!(matches!(result.load, SettingsLoad::Loaded(s) if !s.capture_enabled));
        let raw = br#"{
            "capture_enabled":true,"excluded_file_types":[".pdf"," .DOCX "],"max_entry_mib":1024,
            "retention":{"max_entries":10000,"max_age_days":1000,"max_bytes":123456789}
        }"#;
        fs::write(&path, raw).unwrap();
        let result = read_settings(Some(&path));
        assert!(!result.retention_defaulted && result.capture_enabled_present);
        let SettingsLoad::Loaded(settings) = result.load else {
            panic!("custom retention limits must load");
        };
        assert!(settings.capture_enabled);
        assert_eq!(settings.excluded_file_types, ["pdf", "docx"]);
        assert_eq!(settings.max_entry_mib, 1024);
        assert_eq!(settings.retention.max_entries, 10_000);
        assert_eq!(settings.retention.max_age_days, 1000);
        assert_eq!(settings.retention.max_bytes, Some(123_456_789));
        assert_eq!(fs::read(&path).unwrap(), raw);
        assert_eq!(
            directory_id(&dir).unwrap(),
            directory_id(&dir.join(".")).unwrap()
        );
        let value = std::cell::RefCell::new(None::<Vec<u16>>);
        let marker = RecoveryMarker {
            read: || Ok(value.borrow().clone()),
            write: |data: Option<&[u16]>| {
                *value.borrow_mut() = data.map(<[u16]>::to_vec);
                Ok(())
            },
        };
        marker.mark(&dir).unwrap();
        assert!(value.borrow().is_none());
        assert!(marker.pending(&dir).unwrap());
        marker.clear(&dir).unwrap();
        let unavailable = dir.join("unavailable");
        marker.mark(&unavailable).unwrap();
        assert!(marker.pending(&unavailable).unwrap());
        assert!(!marker.pending(&dir).unwrap());
        marker.clear(&dir).unwrap();
        assert!(value.borrow().is_some());
        marker.clear(&unavailable).unwrap();
        assert!(value.borrow().is_none());
        fs::remove_file(path).unwrap();
        fs::remove_file(dir.join(".instance.lock")).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    use super::*;

    #[test]
    fn temp_collision_preserves_the_existing_file() {
        let path = std::env::temp_dir().join(format!("clipmini-{}.tmp", getrandom::u64().unwrap()));
        write_new_file(&path, b"first").unwrap();
        assert_eq!(
            write_new_file(&path, b"second").unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).unwrap(), b"first");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn missing_or_corrupt_key_is_never_replaced() {
        let path = std::env::temp_dir().join(format!("clipmini-{}.key", getrandom::u64().unwrap()));
        assert!(matches!(
            load_or_create_key(&path, true),
            Err(HistoryOpenError::KeyMissing)
        ));
        for length in [0, 1, u32::MAX] {
            let bytes = [KEY_MAGIC.as_slice(), &length.to_le_bytes()].concat();
            fs::write(&path, &bytes).unwrap();
            assert!(matches!(
                load_or_create_key(&path, false),
                Err(HistoryOpenError::KeyInvalid)
            ));
            assert_eq!(fs::read(&path).unwrap(), bytes);
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn concurrent_creators_use_the_same_dpapi_key() {
        let path = std::env::temp_dir().join(format!("clipmini-{}.key", getrandom::u64().unwrap()));
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        load_or_create_key(&path, false).ok().unwrap()
                    })
                })
                .collect();
            for worker in workers {
                assert_eq!(worker.join().unwrap(), read_key(&path).ok().unwrap());
            }
        });
        fs::remove_file(path).unwrap();
    }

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
        fs::write(
            &path,
            br#"{"capture_enabled":false,"retention":{"max_bytes":0}}"#,
        )
        .unwrap();
        let damaged = read_settings(Some(&path));
        assert!(matches!(damaged.load, SettingsLoad::Failed(_)));
        assert!(!damaged.capture_enabled_present);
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
    fn reserved_paste_shortcut_is_sanitized_but_only_persisted_explicitly() {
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

        assert_eq!(fs::read(&path).unwrap(), serde_json::to_vec(&raw).unwrap());
        save_settings_to(&path, &settings).unwrap();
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
    fn windows_explorer_path_is_absolute_and_rebuild_uses_random_backup_suffix() {
        let explorer = windows_explorer_path().expect("WINDIR explorer path");
        assert!(explorer.is_absolute());
        assert!(explorer.file_name().is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe")));

        let dir = std::env::temp_dir().join(format!("clipmini-rebuild-{}", getrandom::u64().unwrap()));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("history.db-wal"), b"wal").unwrap();
        fs::write(dir.join("history.key"), b"key").unwrap();
        rebuild_incomplete(&dir).unwrap();
        assert!(!dir.join("history.db-wal").exists());
        assert!(!dir.join("history.key").exists());
        let backups: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with("incomplete-"))
            .collect();
        assert_eq!(backups.len(), 1);
        let name = backups[0].file_name().to_string_lossy().into_owned();
        let parts: Vec<_> = name.split('-').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[2].len(), 16);
        assert_eq!(fs::read(backups[0].path().join("history.db-wal")).unwrap(), b"wal");
        assert_eq!(fs::read(backups[0].path().join("history.key")).unwrap(), b"key");
        fs::remove_dir_all(dir).unwrap();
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
