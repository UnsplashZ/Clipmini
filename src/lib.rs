//! Clipmini core: data model, AES-256-GCM content encryption, and encrypted
//! SQLite history storage.

pub mod crypto;
pub mod history;
pub mod model;
pub mod table;
pub mod transform;

pub use history::History;
pub use model::{
    constants, is_image_uti, is_plain_text_uti, is_rich_text_uti, now_millis, Capture, EntryKind,
    EntrySummary, Representation, Retention, SaveMode, UTI_HTML, UTI_NS_STRING_PBOARD_TYPE,
    UTI_PLAIN_TEXT, UTI_PNG, UTI_RTF, UTI_TIFF, UTI_UTF16_EXTERNAL_PLAIN_TEXT,
    UTI_UTF16_PLAIN_TEXT, UTI_UTF8_PLAIN_TEXT, UTI_WINDOWS_CF_HTML,
};

use std::error::Error as StdError;
use std::fmt;

/// Errors returned by the model, crypto, and history layers.
///
/// Messages never include clipboard bodies or summaries.
#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Random(getrandom::Error),
    /// Authenticated decryption failed: wrong key or corrupted ciphertext.
    Decryption,
    /// Authenticated encryption failed.
    Encryption,
    /// A valid SQLite database uses a history schema version this build does
    /// not support.
    UnsupportedSchemaVersion {
        found: i64,
    },
    /// The file is not a SQLite database.
    ForeignDatabase,
    /// The database matches the supported version but its fixed schema or a
    /// stored row is inconsistent.
    Corrupt(&'static str),
    /// The capture violates the representation or size policy.
    InvalidCapture(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "i/o error: {error}"),
            Self::Sqlite(error) => write!(f, "sqlite error: {error}"),
            Self::Random(error) => write!(f, "secure random number generator failed: {error}"),
            Self::Decryption => write!(
                f,
                "history content could not be decrypted (wrong key or corrupted content)"
            ),
            Self::Encryption => write!(f, "history content could not be encrypted"),
            Self::UnsupportedSchemaVersion { found } => {
                write!(f, "unsupported history schema version {found}")
            }
            Self::ForeignDatabase => write!(f, "file is not a Clipmini history database"),
            Self::Corrupt(reason) => write!(f, "history database is corrupt: {reason}"),
            Self::InvalidCapture(reason) => write!(f, "invalid capture: {reason}"),
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            Self::Random(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<getrandom::Error> for Error {
    fn from(error: getrandom::Error) -> Self {
        Self::Random(error)
    }
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
