//! Team-signed builds use a non-synchronizable Keychain item. Ad-hoc builds
//! store the same key locally so an update can change the code identity.

use std::fmt;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::ptr::NonNull;

use getrandom::fill;
use objc2_core_foundation::{CFBoolean, CFData, CFDictionary, CFRetained, CFString, CFType};
use objc2_security::{
    errSecDuplicateItem, errSecItemNotFound, errSecSuccess, kSecAttrAccount, kSecAttrService,
    kSecAttrSynchronizable, kSecClass, kSecClassGenericPassword, kSecMatchLimit, kSecMatchLimitOne,
    kSecReturnData, kSecValueData, SecItemAdd, SecItemCopyMatching,
};

use crate::config::{KEYCHAIN_ACCOUNT, KEYCHAIN_SERVICE};

pub const KEY_LEN: usize = 32;
const KEY_FILE: &str = ".history.key";

type KeychainDictionary = CFDictionary<CFString, CFType>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainError {
    Duplicate,
    Status(i32),
    InvalidData,
    Missing,
    SigningInfoUnavailable,
    File(io::ErrorKind),
}

impl fmt::Display for KeychainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate => write!(f, "keychain item already exists"),
            Self::Status(code) => write!(f, "keychain error {code}"),
            Self::InvalidData => write!(f, "invalid history key"),
            Self::Missing => write!(f, "history key is missing"),
            Self::SigningInfoUnavailable => write!(f, "could not read the app signature"),
            Self::File(kind) => write!(f, "history key file error: {kind}"),
        }
    }
}

impl std::error::Error for KeychainError {}

impl From<io::Error> for KeychainError {
    fn from(error: io::Error) -> Self {
        Self::File(error.kind())
    }
}

fn has_team_identifier(codesign_output: &str) -> bool {
    let mut has_team = false;
    for line in codesign_output.lines().map(str::trim) {
        if line.eq_ignore_ascii_case("Signature=adhoc") {
            return false;
        }
        if let Some(team) = line.strip_prefix("TeamIdentifier=") {
            let team = team.trim();
            has_team = !team.is_empty() && !team.eq_ignore_ascii_case("not set");
        }
    }
    has_team
}

fn running_app_has_team_identifier_in_process() -> Option<bool> {
    use objc2_core_foundation::CFNumber;
    use objc2_security::{
        kSecCSSigningInformation, kSecCodeInfoFlags, kSecCodeInfoTeamIdentifier, SecCSFlags,
        SecCode, SecCodeSignatureFlags, SecStaticCode,
    };
    let mut code: *mut SecCode = std::ptr::null_mut();
    let status = unsafe {
        SecCode::copy_self(SecCSFlags::DefaultFlags, NonNull::new(&mut code)?)
    };
    if status != errSecSuccess {
        return None;
    }
    let code = unsafe { CFRetained::from_raw(NonNull::new(code)?) };
    let mut static_code: *const SecStaticCode = std::ptr::null();
    let status = unsafe {
        code.copy_static_code(SecCSFlags::DefaultFlags, NonNull::new(&mut static_code)?)
    };
    if status != errSecSuccess {
        return None;
    }
    let static_code =
        unsafe { CFRetained::from_raw(NonNull::new(static_code.cast_mut())?) };
    let mut info: *const CFDictionary = std::ptr::null();
    let status = unsafe {
        SecCode::copy_signing_information(
            &static_code,
            SecCSFlags(kSecCSSigningInformation),
            NonNull::new(&mut info)?,
        )
    };
    if status != errSecSuccess {
        return None;
    }
    let info = unsafe { CFRetained::from_raw(NonNull::new(info.cast_mut())?) };
    let typed = unsafe { info.cast_unchecked::<CFString, CFType>() };
    if let Some(flags) = typed
        .get(unsafe { kSecCodeInfoFlags })
        .and_then(|value| value.downcast::<CFNumber>().ok())
        .and_then(|number| number.as_i64())
    {
        if (flags as u32) & SecCodeSignatureFlags::Adhoc.0 != 0 {
            return Some(false);
        }
    }
    let has_team = typed
        .get(unsafe { kSecCodeInfoTeamIdentifier })
        .and_then(|value| value.downcast::<CFString>().ok())
        .is_some_and(|team| {
            let team = team.to_string();
            let team = team.trim();
            !team.is_empty() && !team.eq_ignore_ascii_case("not set")
        });
    Some(has_team)
}

fn running_app_has_team_identifier() -> Option<bool> {
    running_app_has_team_identifier_in_process().or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|exe| super::system::codesign(&["-dv", "--verbose=4"], &exe))
            .map(|details| has_team_identifier(&details))
    })
}

pub fn load_or_create_history_key(
    app_dir: &Path,
    database_exists: bool,
) -> Result<[u8; KEY_LEN], KeychainError> {
    // A failed signature query must never export a signed app's Keychain key.
    let team_signed =
        running_app_has_team_identifier().ok_or(KeychainError::SigningInfoUnavailable)?;
    load_or_create_with(
        app_dir,
        database_exists,
        team_signed,
        load_history_key,
        create_history_key,
    )
}

fn load_or_create_with(
    app_dir: &Path,
    database_exists: bool,
    use_keychain: bool,
    mut load: impl FnMut() -> Result<Option<[u8; KEY_LEN]>, KeychainError>,
    create: impl FnOnce() -> Result<[u8; KEY_LEN], KeychainError>,
) -> Result<[u8; KEY_LEN], KeychainError> {
    if use_keychain {
        return match load()? {
            Some(key) => Ok(key),
            None if database_exists => Err(KeychainError::Missing),
            None => match create() {
                Err(KeychainError::Duplicate) => load()?.ok_or(KeychainError::Missing),
                result => result,
            },
        };
    }

    // Serialize the check and rename across simultaneous app launches.
    let directory = File::open(app_dir)?;
    directory.lock()?;
    let path = app_dir.join(KEY_FILE);
    if let Some(key) = read_local_key(&path)? {
        return Ok(key);
    }
    let key = if database_exists {
        load()?.ok_or(KeychainError::Missing)?
    } else {
        random_key()?
    };
    write_local_key(&path, &key)?;
    directory.sync_all()?;
    Ok(key)
}

fn read_local_key(path: &Path) -> Result<Option<[u8; KEY_LEN]>, KeychainError> {
    // O_NOFOLLOW protects the open itself. O_NONBLOCK prevents a FIFO from
    // blocking startup before the file type can be checked.
    let mut file = match File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(KeychainError::InvalidData);
    }
    if metadata.mode() & 0o7777 != 0o600 {
        file.set_permissions(Permissions::from_mode(0o600))?;
    }
    if metadata.len() != KEY_LEN as u64 {
        return Err(KeychainError::InvalidData);
    }
    let mut key = [0; KEY_LEN];
    file.read_exact(&mut key)?;
    Ok(Some(key))
}

fn write_local_key(path: &Path, key: &[u8; KEY_LEN]) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let suffix = getrandom::u64().map_err(io::Error::other)?;
    let temporary = path.with_extension(format!("key.{suffix:016x}.tmp"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    let result = (|| {
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.write_all(key)?;
        file.sync_all()?;
        // Atomic no-clobber rename prevents replacing a key or symlink that
        // appeared while Keychain was prompting.
        let src = CString::new(temporary.as_os_str().as_bytes())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let dst = CString::new(path.as_os_str().as_bytes())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let status = unsafe { libc::renamex_np(src.as_ptr(), dst.as_ptr(), libc::RENAME_EXCL) };
        if status != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn random_key() -> Result<[u8; KEY_LEN], KeychainError> {
    let mut key = [0; KEY_LEN];
    fill(&mut key).map_err(|_| KeychainError::Status(-2))?;
    Ok(key)
}

fn load_query(service: &str, account: &str) -> CFRetained<KeychainDictionary> {
    let service = CFString::from_str(service);
    let account = CFString::from_str(account);
    let keys: [&CFString; 6] = unsafe {
        [
            kSecClass,
            kSecAttrService,
            kSecAttrAccount,
            kSecReturnData,
            kSecMatchLimit,
            kSecAttrSynchronizable,
        ]
    };
    let class_value: &CFType = unsafe { kSecClassGenericPassword };
    let return_true: &CFType = CFBoolean::new(true);
    let match_one: &CFType = unsafe { kSecMatchLimitOne };
    let service_value: &CFType = &service;
    let account_value: &CFType = &account;
    let values: [&CFType; 6] = [
        class_value,
        service_value,
        account_value,
        return_true,
        match_one,
        CFBoolean::new(false),
    ];
    CFDictionary::from_slices(&keys, &values)
}

fn create_attributes(service: &str, account: &str, key: &[u8]) -> CFRetained<KeychainDictionary> {
    let service = CFString::from_str(service);
    let account = CFString::from_str(account);
    let data = CFData::from_bytes(key);
    let keys: [&CFString; 5] = unsafe {
        [
            kSecClass,
            kSecAttrService,
            kSecAttrAccount,
            kSecValueData,
            kSecAttrSynchronizable,
        ]
    };
    let class_value: &CFType = unsafe { kSecClassGenericPassword };
    let synchronizable: &CFType = CFBoolean::new(false);
    let service_value: &CFType = &service;
    let account_value: &CFType = &account;
    let data_value: &CFType = &data;
    let values: [&CFType; 5] = [
        class_value,
        service_value,
        account_value,
        data_value,
        synchronizable,
    ];
    CFDictionary::from_slices(&keys, &values)
}

/// Reads the existing history key. Does not create or modify anything.
pub fn load_history_key() -> Result<Option<[u8; KEY_LEN]>, KeychainError> {
    let query = load_query(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT);
    let mut result: *const CFType = std::ptr::null();
    let status = unsafe { SecItemCopyMatching(query.as_opaque(), &mut result) };
    if status == errSecItemNotFound {
        return Ok(None);
    }
    if status != errSecSuccess {
        return Err(KeychainError::Status(status));
    }
    let pointer = NonNull::new(result as *mut CFType).ok_or(KeychainError::InvalidData)?;
    let object: CFRetained<CFType> = unsafe { CFRetained::from_raw(pointer) };
    let data = object
        .downcast_ref::<CFData>()
        .ok_or(KeychainError::InvalidData)?;
    let bytes = data.to_vec();
    if bytes.len() != KEY_LEN {
        return Err(KeychainError::InvalidData);
    }
    let mut key = [0u8; KEY_LEN];
    key.copy_from_slice(&bytes);
    Ok(Some(key))
}

/// Generates and stores a new key. The caller must only call this when no
/// eligible database file exists.
pub fn create_history_key() -> Result<[u8; KEY_LEN], KeychainError> {
    let key = random_key()?;

    let attributes = create_attributes(KEYCHAIN_SERVICE, KEYCHAIN_ACCOUNT, &key);
    let status = unsafe { SecItemAdd(attributes.as_opaque(), std::ptr::null_mut()) };
    if status == errSecSuccess {
        Ok(key)
    } else if status == errSecDuplicateItem {
        Err(KeychainError::Duplicate)
    } else {
        Err(KeychainError::Status(status))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HISTORY_DB_FILE;
    use std::os::unix::fs::symlink;

    fn with_app_dir(test: impl FnOnce(&Path)) {
        let dir =
            std::env::temp_dir().join(format!("clipmini-key-{:016x}", getrandom::u64().unwrap()));
        fs::create_dir(&dir).unwrap();
        test(&dir);
        fs::remove_dir_all(dir).unwrap();
    }

    fn no_load() -> Result<Option<[u8; KEY_LEN]>, KeychainError> {
        panic!("unexpected Keychain load")
    }

    fn no_create() -> Result<[u8; KEY_LEN], KeychainError> {
        panic!("unexpected Keychain create")
    }

    fn check_key_file(dir: &Path, key: &[u8; KEY_LEN]) {
        let path = dir.join(KEY_FILE);
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.is_file());
        assert_eq!(metadata.mode() & 0o7777, 0o600);
        assert_eq!(fs::read(path).unwrap(), key);
    }

    #[test]
    fn recognizes_team_signatures_and_rejects_adhoc_or_missing_teams() {
        for authority in ["Apple Development", "Developer ID Application"] {
            assert!(has_team_identifier(&format!(
                "Authority={authority}: Example (AB12345678)\nTeamIdentifier=AB12345678\n"
            )));
        }
        for output in [
            "",
            "TeamIdentifier=not set",
            "TeamIdentifier=  ",
            "Signature=adhoc\nTeamIdentifier=not set",
            "TeamIdentifier=AB12345678\nSignature=adhoc",
            "Executable=/tmp/TeamIdentifier=not-real",
        ] {
            assert!(!has_team_identifier(output));
        }
    }

    #[test]
    fn adhoc_creates_private_random_key_and_reuses_it_without_keychain() {
        with_app_dir(|dir| {
            let key = load_or_create_with(dir, false, false, no_load, no_create).unwrap();
            assert_ne!(key, [0; KEY_LEN]);
            check_key_file(dir, &key);
            assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
            fs::set_permissions(dir.join(KEY_FILE), Permissions::from_mode(0o644)).unwrap();
            for database_exists in [true, false] {
                assert_eq!(
                    load_or_create_with(dir, database_exists, false, no_load, no_create),
                    Ok(key)
                );
                check_key_file(dir, &key);
            }
        });
    }

    #[test]
    fn concurrent_adhoc_launches_share_one_key() {
        with_app_dir(|dir| {
            std::thread::scope(|scope| {
                let open = || load_or_create_with(dir, false, false, no_load, no_create).unwrap();
                let other = scope.spawn(open);
                let key = open();
                assert_eq!(key, other.join().unwrap());
                check_key_file(dir, &key);
            });
        });
    }

    #[test]
    fn adhoc_migrates_existing_history_once() {
        with_app_dir(|dir| {
            let key = [0x42; KEY_LEN];
            let db = dir.join(HISTORY_DB_FILE);
            let history = clipmini::History::open(&db, key).unwrap();
            let capture = clipmini::Capture {
                created_at: clipmini::now_millis(),
                source_app: None,
                mode: clipmini::SaveMode::TextOnly,
                representations: vec![clipmini::Representation {
                    uti: clipmini::UTI_UTF8_PLAIN_TEXT.into(),
                    data: b"before migration".to_vec(),
                }],
            };
            let id = history
                .save(
                    capture,
                    &clipmini::Retention::default(),
                    0,
                    &Default::default(),
                )
                .unwrap()
                .unwrap();
            drop(history);
            let migrated =
                load_or_create_with(dir, true, false, || Ok(Some(key)), no_create).unwrap();
            assert_eq!(migrated, key);
            check_key_file(dir, &key);
            let reopened = load_or_create_with(dir, true, false, no_load, no_create).unwrap();
            assert_eq!(reopened, key);
            let history = clipmini::History::open(&db, reopened).unwrap();
            let restored = history.load(id).unwrap().unwrap();
            assert_eq!(restored.representations[0].data, b"before migration");
        });
    }

    #[test]
    fn missing_or_denied_key_preserves_existing_history_for_both_signatures() {
        with_app_dir(|dir| {
            let db = dir.join(HISTORY_DB_FILE);
            fs::write(&db, b"existing database").unwrap();
            for signed in [true, false] {
                for (load, error) in [
                    (Ok(None), KeychainError::Missing),
                    (
                        Err(KeychainError::Status(-25293)),
                        KeychainError::Status(-25293),
                    ),
                    (Err(KeychainError::InvalidData), KeychainError::InvalidData),
                ] {
                    assert_eq!(
                        load_or_create_with(dir, true, signed, || load, no_create),
                        Err(error)
                    );
                    assert_eq!(fs::read(&db).unwrap(), b"existing database");
                    assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
                }
            }
        });
    }

    #[test]
    fn adhoc_rejects_corrupt_keys_directories_and_symlinks_without_fallback() {
        with_app_dir(|dir| {
            let path = dir.join(KEY_FILE);
            for length in [0, KEY_LEN - 1, KEY_LEN + 1] {
                let bytes = vec![1; length];
                fs::write(&path, &bytes).unwrap();
                assert_eq!(
                    load_or_create_with(dir, true, false, no_load, no_create),
                    Err(KeychainError::InvalidData)
                );
                assert_eq!(fs::read(&path).unwrap(), bytes);
            }
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            assert!(load_or_create_with(dir, false, false, no_load, no_create).is_err());
            fs::remove_dir(&path).unwrap();
            let target = dir.join("other");
            symlink(&target, &path).unwrap();
            assert!(load_or_create_with(dir, false, false, no_load, no_create).is_err());
            assert!(!target.exists());
            fs::write(&target, [8; KEY_LEN]).unwrap();
            fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
            assert!(load_or_create_with(dir, true, false, no_load, no_create).is_err());
            assert!(path.is_symlink());
            assert_eq!(fs::metadata(target).unwrap().mode() & 0o777, 0o644);
        });
    }

    #[test]
    fn a_symlink_created_during_migration_is_preserved_and_temp_file_removed() {
        with_app_dir(|dir| {
            let path = dir.join(KEY_FILE);
            let result = load_or_create_with(
                dir,
                true,
                false,
                || {
                    symlink(dir.join("missing"), &path).unwrap();
                    Ok(Some([3; KEY_LEN]))
                },
                no_create,
            );
            assert_eq!(
                result,
                Err(KeychainError::File(io::ErrorKind::AlreadyExists))
            );
            assert!(path.is_symlink());
            assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
        });
    }

    #[test]
    fn team_signed_uses_only_keychain_and_reloads_on_duplicate() {
        with_app_dir(|dir| {
            let key = [7; KEY_LEN];
            assert_eq!(
                load_or_create_with(dir, true, true, || Ok(Some(key)), no_create),
                Ok(key)
            );
            assert_eq!(
                load_or_create_with(dir, false, true, || Ok(None), || Ok(key)),
                Ok(key)
            );
            let mut loads = [None, Some(key)].into_iter();
            let result = load_or_create_with(
                dir,
                false,
                true,
                || Ok(loads.next().unwrap()),
                || Err(KeychainError::Duplicate),
            );
            assert_eq!(result, Ok(key));
            assert_eq!(
                load_or_create_with(
                    dir,
                    false,
                    true,
                    || Err(KeychainError::Status(-1)),
                    no_create
                ),
                Err(KeychainError::Status(-1))
            );
            assert_eq!(fs::read_dir(dir).unwrap().count(), 0);
        });
    }

    fn string_value(dictionary: &KeychainDictionary, key: &CFString) -> String {
        let value = dictionary.get(key).expect("dictionary value");
        value
            .downcast_ref::<CFString>()
            .expect("CFString value")
            .to_string()
    }

    fn bool_value(dictionary: &KeychainDictionary, key: &CFString) -> bool {
        let value = dictionary.get(key).expect("dictionary value");
        value
            .downcast_ref::<CFBoolean>()
            .expect("CFBoolean value")
            .value()
    }

    #[test]
    fn query_and_attributes_hold_real_cf_objects() {
        let service = "com.clipmini.tests.history";
        let account = "history-key";
        let class_key = unsafe { kSecClass };
        let service_key = unsafe { kSecAttrService };
        let account_key = unsafe { kSecAttrAccount };
        let expected_class = unsafe { kSecClassGenericPassword }.to_string();

        let query = load_query(service, account);
        assert_eq!(string_value(&query, class_key), expected_class);
        assert_eq!(string_value(&query, service_key), service);
        assert_eq!(string_value(&query, account_key), account);
        assert!(bool_value(&query, unsafe { kSecReturnData }));
        assert!(!bool_value(&query, unsafe { kSecAttrSynchronizable }));
        assert_eq!(
            string_value(&query, unsafe { kSecMatchLimit }),
            unsafe { kSecMatchLimitOne }.to_string()
        );

        let key = [0x5A; KEY_LEN];
        let attributes = create_attributes(service, account, &key);
        assert_eq!(string_value(&attributes, class_key), expected_class);
        assert_eq!(string_value(&attributes, service_key), service);
        assert_eq!(string_value(&attributes, account_key), account);
        let stored = attributes
            .get(unsafe { kSecValueData })
            .expect("key data value");
        let stored_bytes = stored.downcast_ref::<CFData>().expect("CFData").to_vec();
        assert_eq!(stored_bytes.as_slice(), key.as_slice());
        assert!(!bool_value(&attributes, unsafe { kSecAttrSynchronizable }));
    }
}
