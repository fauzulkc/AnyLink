//! Typed error definitions for `anylink-docker`.

use anylink_core::AnyLinkError;
use thiserror::Error;

/// Canonical result alias for `anylink-docker`.
pub type Result<T> = std::result::Result<T, DockerError>;

/// Errors produced by Docker API interactions, cgroup validation, and port guards.
#[derive(Debug, Error)]
pub enum DockerError {
    #[error("Invalid configuration: {0}")]
    Validation(String),

    #[error("Security guard violation: {0}")]
    Security(String),

    #[error("Docker resource not found: {0}")]
    NotFound(String),

    #[error("Docker resource conflict: {0}")]
    Conflict(String),

    #[error("Docker IPAM pool overlap: {0}")]
    IpamOverlap(String),

    #[error("Docker API error: {0}")]
    Api(String),

    #[error("Docker exec failed (exit={exit_code}): {stderr}")]
    ExecFailed { exit_code: i64, stderr: String },

    #[error("Core error: {0}")]
    Core(#[from] AnyLinkError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

impl DockerError {
    /// Returns `true` if this error indicates an IPAM subnet/pool overlap conflict.
    pub fn is_ipam_overlap(&self) -> bool {
        match self {
            Self::IpamOverlap(_) => true,
            Self::Api(msg) | Self::Conflict(msg) => is_ipam_overlap_message(msg),
            _ => false,
        }
    }

    /// Returns `true` if this error represents a missing container, image, volume, or network.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::NotFound(_))
    }
}

/// Checks whether a Docker daemon error message signals an overlapping IPAM address pool.
pub fn is_ipam_overlap_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("pool overlaps")
        || lower.contains("overlaps with other one")
        || lower.contains("subnet already in use")
        || lower.contains("invalid pool request")
        || lower.contains("all predefined address pools have been fully subnetted")
}

impl From<bollard::errors::Error> for DockerError {
    fn from(err: bollard::errors::Error) -> Self {
        match &err {
            bollard::errors::Error::DockerResponseServerError {
                status_code,
                message,
            } => {
                if *status_code == 404 {
                    return Self::NotFound(message.clone());
                }
                if is_ipam_overlap_message(message) {
                    return Self::IpamOverlap(message.clone());
                }
                if *status_code == 409 {
                    return Self::Conflict(message.clone());
                }
                Self::Api(format!("HTTP {status_code}: {message}"))
            }
            _ => {
                let msg = err.to_string();
                if is_ipam_overlap_message(&msg) {
                    Self::IpamOverlap(msg)
                } else {
                    Self::Api(msg)
                }
            }
        }
    }
}
