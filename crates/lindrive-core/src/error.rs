//! Error type shared by the core and mapped to POSIX errno by the platform adapters.

use std::io;

/// Category of a failure reported by a [`crate::RemoteDrive`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteErrorKind {
    /// The item does not exist (or is no longer visible) in the cloud.
    NotFound,
    /// The account lacks permission for the operation.
    PermissionDenied,
    /// Network failure, rate limit, server error: retry later.
    Transient,
    /// Storage quota exceeded.
    QuotaExceeded,
    /// Anything else; retrying will not help.
    Permanent,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not found")]
    NotFound,
    #[error("already exists")]
    Exists,
    #[error("not a directory")]
    NotDir,
    #[error("is a directory")]
    IsDir,
    #[error("directory not empty")]
    NotEmpty,
    #[error("operation not permitted")]
    NotPermitted,
    #[error("invalid name")]
    InvalidName,
    #[error("invalid argument")]
    Invalid,
    #[error("unsupported operation")]
    Unsupported,
    #[error("integrity check failed: {0}")]
    Integrity(String),
    #[error("remote error ({kind:?}): {message}")]
    Remote {
        kind: RemoteErrorKind,
        message: String,
    },
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),
}

impl Error {
    pub fn remote(kind: RemoteErrorKind, message: impl Into<String>) -> Self {
        Self::Remote {
            kind,
            message: message.into(),
        }
    }

    /// Whether retrying the same operation later may succeed.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Remote { kind, .. } => *kind == RemoteErrorKind::Transient,
            Self::Integrity(_) | Self::Io(_) => true,
            _ => false,
        }
    }

    /// POSIX errno for this error (used by FUSE and other adapters).
    pub fn errno(&self) -> i32 {
        match self {
            Self::NotFound => libc_errno::ENOENT,
            Self::Exists => libc_errno::EEXIST,
            Self::NotDir => libc_errno::ENOTDIR,
            Self::IsDir => libc_errno::EISDIR,
            Self::NotEmpty => libc_errno::ENOTEMPTY,
            Self::NotPermitted => libc_errno::EPERM,
            Self::InvalidName => libc_errno::EINVAL,
            Self::Invalid => libc_errno::EINVAL,
            Self::Unsupported => libc_errno::ENOTSUP,
            Self::Remote {
                kind: RemoteErrorKind::NotFound,
                ..
            } => libc_errno::ENOENT,
            Self::Remote {
                kind: RemoteErrorKind::PermissionDenied,
                ..
            } => libc_errno::EACCES,
            Self::Remote {
                kind: RemoteErrorKind::QuotaExceeded,
                ..
            } => libc_errno::ENOSPC,
            Self::Remote { .. } | Self::Integrity(_) | Self::Db(_) => libc_errno::EIO,
            Self::Io(e) => e.raw_os_error().unwrap_or(libc_errno::EIO),
        }
    }
}

/// The errno values we need. They are identical on Linux and macOS for these codes,
/// except `ENOTSUP`, which differs; kept here to avoid a libc dependency in the core.
mod libc_errno {
    pub const EPERM: i32 = 1;
    pub const ENOENT: i32 = 2;
    pub const EIO: i32 = 5;
    pub const EACCES: i32 = 13;
    pub const EEXIST: i32 = 17;
    pub const ENOTDIR: i32 = 20;
    pub const EISDIR: i32 = 21;
    pub const EINVAL: i32 = 22;
    pub const ENOSPC: i32 = 28;
    #[cfg(target_os = "macos")]
    pub const ENOTEMPTY: i32 = 66;
    #[cfg(not(target_os = "macos"))]
    pub const ENOTEMPTY: i32 = 39;
    #[cfg(target_os = "macos")]
    pub const ENOTSUP: i32 = 45;
    #[cfg(not(target_os = "macos"))]
    pub const ENOTSUP: i32 = 95;
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
