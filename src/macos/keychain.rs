//! One local, non-synchronizable keychain item holding the 32-byte history key.
//!
//! The key is created only when the database does not exist. If a database
//! exists but this key cannot be read, the caller must stop and preserve both
//! artifacts; this module never overwrites or regenerates a key.

use std::fmt;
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

type KeychainDictionary = CFDictionary<CFString, CFType>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeychainError {
    Duplicate,
    Status(i32),
    InvalidData,
}

impl fmt::Display for KeychainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Duplicate => write!(f, "keychain item already exists"),
            Self::Status(code) => write!(f, "keychain error {code}"),
            Self::InvalidData => write!(f, "keychain data is invalid"),
        }
    }
}

impl std::error::Error for KeychainError {}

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
    let mut key = [0u8; KEY_LEN];
    fill(&mut key).map_err(|_| KeychainError::Status(-2))?;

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
