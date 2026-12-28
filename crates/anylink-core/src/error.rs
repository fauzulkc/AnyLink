//! Typed errors and machine-readable JSON error envelope for AnyLink.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;

/// Canonical result alias for `anylink-core`.
pub type Result<T> = std::result::Result<T, AnyLinkError>;

/// Backwards-compatible alias matching the legacy `wsl-linker` naming.
pub type WslLinkerError = AnyLinkError;

/// Stable error classification codes for JSON output and IPC responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    Validation,
    Safety,
    NotFound,
    AlreadyExists,
    CorruptRegistry,
    PortExhausted,
    CommandFailed,
    PermissionDenied,
    Platform,
    Io,
    Json,
    Internal,
}

/// Machine-readable JSON error envelope returned by CLI `--json` and daemon IPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub status: String,
    pub code: ErrorKind,
    pub message: String,
}

impl ErrorEnvelope {
    pub fn new(code: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            status: "error".to_string(),
            code,
            message: message.into(),
        }
    }

    pub fn from_error(err: &AnyLinkError) -> Self {
        Self::new(err.kind(), err.to_string())
    }
}

/// Typed error enum across all `anylink-core` subsystems.
#[derive(Debug, Error)]
pub enum AnyLinkError {
    #[error("{0}")]
    Validation(String),

    #[error("Safety check failed: {0}")]
    Safety(String),

    #[error("Not found: {0}")]
    NotFound(String),

    #[error("Already exists: {0}")]
    AlreadyExists(String),

    #[error("Corrupt registry at '{}': {message}. Backup created at '{}'", path.display(), backup_path.display())]
    CorruptRegistry {
        path: PathBuf,
        backup_path: PathBuf,
        message: String,
    },

    #[error("No free port available in range {start}-{end}")]
    PortExhausted { start: u16, end: u16 },

    #[error("Command '{program}' failed (exit={code:?}): {stderr}")]
    CommandFailed {
        program: String,
        code: Option<i32>,
        stderr: String,
    },

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    #[error("Platform error: {0}")]
    Platform(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Internal(String),
}

impl AnyLinkError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Validation(_) => ErrorKind::Validation,
            Self::Safety(_) => ErrorKind::Safety,
            Self::NotFound(_) => ErrorKind::NotFound,
            Self::AlreadyExists(_) => ErrorKind::AlreadyExists,
            Self::CorruptRegistry { .. } => ErrorKind::CorruptRegistry,
            Self::PortExhausted { .. } => ErrorKind::PortExhausted,
            Self::CommandFailed { .. } => ErrorKind::CommandFailed,
            Self::PermissionDenied(_) => ErrorKind::PermissionDenied,
            Self::Platform(_) => ErrorKind::Platform,
            Self::Io(_) => ErrorKind::Io,
            Self::Json(_) => ErrorKind::Json,
            Self::Internal(_) => ErrorKind::Internal,
        }
    }

    pub fn to_envelope(&self) -> ErrorEnvelope {
        ErrorEnvelope::from_error(self)
    }
}

impl From<&AnyLinkError> for ErrorEnvelope {
    fn from(value: &AnyLinkError) -> Self {
        Self::from_error(value)
    }
}

impl From<AnyLinkError> for ErrorEnvelope {
    fn from(value: AnyLinkError) -> Self {
        Self::from_error(&value)
    }
}
