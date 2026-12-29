//! Small AES-256-GCM helpers.
//!
//! Each encryption uses a fresh random 96-bit nonce. The returned header is
//! `nonce || tag`; the ciphertext has the same length as the plaintext, so
//! payload buffers are transformed in place without an extra copy.

use crate::{Error, Result};
use aes_gcm::aead::{AeadInPlace, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce, Tag};

pub const KEY_LEN: usize = 32;
pub const NONCE_LEN: usize = 12;
pub const TAG_LEN: usize = 16;
pub const HEADER_LEN: usize = NONCE_LEN + TAG_LEN;

/// Overwrites a stack key buffer so the compiler cannot optimize the wipe away.
pub(crate) fn zeroize_key(key: &mut [u8; KEY_LEN]) {
    for byte in key.iter_mut() {
        // SAFETY: `byte` is a valid, aligned, uniquely borrowed mutable reference.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Ciphertext plus the small nonce/tag header that authenticates it.
pub struct Sealed {
    pub header: [u8; HEADER_LEN],
    pub ciphertext: Vec<u8>,
}

/// Reuses the expanded key across independent messages.
pub struct Cipher(Aes256Gcm);

impl Cipher {
    pub fn new(key: &[u8; KEY_LEN]) -> Self {
        Self(Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key)))
    }

    /// Encrypts `plaintext` in place, consuming and returning its buffer.
    pub fn seal(&self, aad: &[u8], plaintext: Vec<u8>) -> Result<Sealed> {
        let mut nonce_bytes = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce_bytes)?;

        let mut ciphertext = plaintext;
        let tag = self
            .0
            .encrypt_in_place_detached(Nonce::from_slice(&nonce_bytes), aad, &mut ciphertext)
            .map_err(|_| Error::Encryption)?;

        let mut header = [0u8; HEADER_LEN];
        header[..NONCE_LEN].copy_from_slice(&nonce_bytes);
        header[NONCE_LEN..].copy_from_slice(tag.as_slice());
        Ok(Sealed { header, ciphertext })
    }

    /// Verifies and decrypts `ciphertext` in place, consuming and returning its
    /// buffer. A wrong key, wrong AAD, or corrupted header/ciphertext fails.
    pub fn open(&self, aad: &[u8], header: &[u8], ciphertext: Vec<u8>) -> Result<Vec<u8>> {
        if header.len() != HEADER_LEN {
            return Err(Error::Corrupt("invalid encrypted header length"));
        }

        let nonce = Nonce::from_slice(&header[..NONCE_LEN]);
        let tag = Tag::from_slice(&header[NONCE_LEN..]);

        let mut plaintext = ciphertext;
        self.0
            .decrypt_in_place_detached(nonce, aad, &mut plaintext, tag)
            .map_err(|_| Error::Decryption)?;
        Ok(plaintext)
    }
}

/// Encrypts `plaintext` in place, consuming and returning its buffer.
pub fn seal(key: &[u8; KEY_LEN], aad: &[u8], plaintext: Vec<u8>) -> Result<Sealed> {
    Cipher::new(key).seal(aad, plaintext)
}

/// Verifies and decrypts `ciphertext` in place, consuming and returning its
/// buffer. A wrong key, wrong AAD, or corrupted header/ciphertext fails.
pub fn open(
    key: &[u8; KEY_LEN],
    aad: &[u8],
    header: &[u8],
    ciphertext: Vec<u8>,
) -> Result<Vec<u8>> {
    Cipher::new(key).open(aad, header, ciphertext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reused_cipher_is_compatible_with_single_message_helpers() {
        let key = [0x5a; KEY_LEN];
        let cipher = Cipher::new(&key);
        let first = cipher.seal(b"a", vec![42]).unwrap();
        let second = cipher.seal(b"a", vec![42]).unwrap();
        assert_ne!(first.header[..NONCE_LEN], second.header[..NONCE_LEN]);
        assert_eq!(
            open(&key, b"a", &first.header, first.ciphertext).unwrap(),
            [42]
        );
        assert!(matches!(
            cipher.open(b"b", &second.header, second.ciphertext),
            Err(Error::Decryption)
        ));
        let third = seal(&key, b"c", vec![7]).unwrap();
        assert_eq!(
            cipher.open(b"c", &third.header, third.ciphertext).unwrap(),
            [7]
        );
        assert!(matches!(
            cipher.open(b"", &[], vec![]),
            Err(Error::Corrupt(_))
        ));
    }

    #[test]
    fn rounds_trip_and_rejects_wrong_keys_and_tampering() {
        let key = [0x11; KEY_LEN];
        let other_key = [0x22; KEY_LEN];
        let aad = b"unit-test-aad";
        let plaintext = b"hello \xE4\xB8\xAD world".to_vec();

        let first = seal(&key, aad, plaintext.clone()).expect("seal");
        let second = seal(&key, aad, plaintext.clone()).expect("seal");
        assert_ne!(first.header[..NONCE_LEN], second.header[..NONCE_LEN]);
        assert_eq!(
            open(&key, aad, &first.header, first.ciphertext.clone()).expect("open"),
            plaintext
        );
        assert_eq!(
            open(&key, aad, &second.header, second.ciphertext).expect("open"),
            plaintext
        );

        let third = seal(&key, aad, plaintext.clone()).expect("seal");
        let mut tampered = third.ciphertext.clone();
        tampered[0] ^= 0x01;
        assert!(matches!(
            open(&key, aad, &third.header, tampered),
            Err(Error::Decryption)
        ));

        let fourth = seal(&key, aad, plaintext.clone()).expect("seal");
        let mut bad_header = fourth.header;
        bad_header[HEADER_LEN - 1] ^= 0x01;
        assert!(matches!(
            open(&key, aad, &bad_header, fourth.ciphertext),
            Err(Error::Decryption)
        ));

        let fifth = seal(&key, aad, plaintext).expect("seal");
        assert!(matches!(
            open(&other_key, aad, &fifth.header, fifth.ciphertext),
            Err(Error::Decryption)
        ));

        let sixth = seal(&key, aad, b"x".to_vec()).expect("seal");
        assert!(matches!(
            open(&key, b"different-aad", &sixth.header, sixth.ciphertext),
            Err(Error::Decryption)
        ));

        let empty = seal(&key, aad, Vec::new()).expect("seal");
        assert!(open(&key, aad, &empty.header, empty.ciphertext)
            .expect("open")
            .is_empty());
    }
}
