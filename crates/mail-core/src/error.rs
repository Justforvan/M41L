//! Redacted error types for `mail-core`.
//!
//! Error messages intentionally emit only structural operation names, host/port
//! identifiers, and SQLite/Win32 categories so credentials, addresses, subjects,
//! bodies, and user queries can never enter logs or panic output.

use std::fmt;

use crate::domain::AccountId;

/// Classifies local SQLite storage errors without exposing query contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageErrorKind {
    DiskFull,
    Corrupt,
    ReadOnly,
    ConstraintViolation,
    Busy,
    SchemaVersionMismatch,
    BackupFailed,
    Other(i32),
}

impl fmt::Display for StorageErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DiskFull => write!(f, "sqlite_full"),
            Self::Corrupt => write!(f, "sqlite_corrupt"),
            Self::ReadOnly => write!(f, "sqlite_readonly"),
            Self::ConstraintViolation => write!(f, "sqlite_constraint"),
            Self::Busy => write!(f, "sqlite_busy"),
            Self::SchemaVersionMismatch => write!(f, "schema_version_mismatch"),
            Self::BackupFailed => write!(f, "backup_failed"),
            Self::Other(code) => write!(f, "sqlite_code({code})"),
        }
    }
}

/// Typed core error enum whose `Display` and `Debug` representations are PII-safe.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CoreError {
    /// Local SQLite storage or migration failure.
    #[error("storage error during {op}: {kind}")]
    Storage {
        op: &'static str,
        kind: StorageErrorKind,
    },

    /// Filesystem or Windows security API failure (path details omitted for privacy).
    #[error("io error during {op}: {kind:?} (win32={win32_code:?})")]
    Io {
        op: &'static str,
        kind: std::io::ErrorKind,
        win32_code: Option<u32>,
    },

    /// Unsafe filesystem condition such as a reparse point or junction.
    #[error("path rejected during {op}: {reason}")]
    PathRejected {
        op: &'static str,
        reason: &'static str,
    },

    /// Remote authentication rejected (host/port only, never credentials).
    #[error("Auth rejected: {host}:{port}")]
    AuthRejected { host: String, port: u16 },

    /// Mandatory TLS verification or STARTTLS upgrade failed (host/port + static reason only).
    #[error("TLS error ({host}:{port}): {reason}")]
    TlsError {
        host: String,
        port: u16,
        reason: &'static str,
    },

    /// Network transport connection or protocol failure (host/port + static reason only).
    #[error("Connection failed ({host}:{port}): {reason}")]
    ConnectionFailed {
        host: String,
        port: u16,
        reason: &'static str,
    },

    /// OS credential store failure (operation + static reason only).
    #[error("Credential error ({op}): {reason}")]
    Credentials {
        op: &'static str,
        reason: &'static str,
    },

    /// Required credentials are absent from the OS keyring.
    #[error("Missing credentials for account {account_id}")]
    MissingCredentials { account_id: AccountId },

    /// On-demand message body could not be loaded while offline or unreachable.
    #[error("Offline · Reconnect to load")]
    BodyUnavailableOffline,

    /// On-demand attachment could not be downloaded while offline or unreachable.
    #[error("Offline · Reconnect to download")]
    AttachmentUnavailableOffline,

    /// Attachment extension is not on the safe-open allowlist and must be saved only.
    #[error("Attachment type is save-only and cannot be opened directly")]
    AttachmentOpenBlocked,

    /// Input or structural validation failure.
    #[error("{0}")]
    Validation(&'static str),

    /// Pure rendering or text sanitization failure.
    #[error("render error: {0}")]
    Render(#[from] mail_render::RenderError),

    /// Background actor or runtime failure.
    #[error("runtime error during {op}: {reason}")]
    Runtime {
        op: &'static str,
        reason: &'static str,
    },
}

impl CoreError {
    /// Converts a `std::io::Error` into a redacted `CoreError::Io`.
    pub fn from_io(op: &'static str, err: &std::io::Error) -> Self {
        Self::Io {
            op,
            kind: err.kind(),
            win32_code: err.raw_os_error().map(|code| code as u32),
        }
    }

    /// Converts a `rusqlite::Error` into a redacted `CoreError::Storage`.
    pub fn from_rusqlite(op: &'static str, err: &rusqlite::Error) -> Self {
        let kind = match err {
            rusqlite::Error::SqliteFailure(ffi_err, _) => match ffi_err.code {
                rusqlite::ErrorCode::DiskFull => StorageErrorKind::DiskFull,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase => {
                    StorageErrorKind::Corrupt
                }
                rusqlite::ErrorCode::ReadOnly => StorageErrorKind::ReadOnly,
                rusqlite::ErrorCode::ConstraintViolation => StorageErrorKind::ConstraintViolation,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => {
                    StorageErrorKind::Busy
                }
                _ => StorageErrorKind::Other(ffi_err.extended_code),
            },
            _ => StorageErrorKind::Other(-1),
        };
        Self::Storage { op, kind }
    }
}

#[cfg(test)]
mod tests {
    use super::{CoreError, StorageErrorKind};

    #[test]
    fn rusqlite_and_io_errors_emit_only_structural_metadata() {
        let secret = "alice@secret.example";
        let sqlite_err = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL),
            Some(format!("secret detail {secret}")),
        );
        let mapped = CoreError::from_rusqlite("write_msg", &sqlite_err);
        assert_eq!(
            mapped,
            CoreError::Storage {
                op: "write_msg",
                kind: StorageErrorKind::DiskFull
            }
        );
        assert!(!mapped.to_string().contains(secret));
        assert!(!format!("{mapped:?}").contains(secret));

        let io_err = std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("C:\\Users\\{secret}"),
        );
        let mapped_io = CoreError::from_io("open_dir", &io_err);
        assert!(!mapped_io.to_string().contains(secret));
        assert!(!format!("{mapped_io:?}").contains(secret));
    }
}
