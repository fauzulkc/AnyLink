//! Typed errors for the bi-directional manifest transpiler.

use std::path::PathBuf;
use thiserror::Error;

/// Result alias for transpiler operations.
pub type Result<T> = std::result::Result<T, TranspileError>;

/// Errors returned while parsing, normalizing, interpolating, or exporting manifests.
#[derive(Debug, Error)]
pub enum TranspileError {
    #[error("YAML error: {0}")]
    Yaml(#[from] serde_yaml_ng::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("invalid manifest: {0}")]
    InvalidManifest(String),

    #[error("invalid resource unit '{value}': {reason}")]
    InvalidUnit { value: String, reason: String },

    #[error("environment interpolation failed for '{variable}': {message}")]
    EnvInterpolation { variable: String, message: String },

    #[error("missing required env_file: {0}")]
    MissingEnvFile(PathBuf),

    #[error("invalid base64 value in secret '{secret}', key '{key}': {reason}")]
    InvalidBase64 {
        secret: String,
        key: String,
        reason: String,
    },
}

impl TranspileError {
    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}
