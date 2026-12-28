//! Typed error definitions for `anylink-mesh`.

use anylink_core::AnyLinkError;
use anylink_docker::DockerError;
use thiserror::Error;

/// Canonical result alias for `anylink-mesh`.
pub type Result<T> = std::result::Result<T, MeshError>;

/// Errors produced by mesh topology parsing, orchestration, watching, and benchmarking.
#[derive(Debug, Error)]
pub enum MeshError {
    #[error("Mesh topology file not found: {0}")]
    TopologyNotFound(String),

    #[error("Invalid mesh topology: {0}")]
    InvalidTopology(String),

    #[error("Service error: {0}")]
    ServiceError(String),

    #[error("Watcher error: {0}")]
    Watcher(String),

    #[error("Docker error: {0}")]
    Docker(#[from] DockerError),

    #[error("Core error: {0}")]
    Core(#[from] AnyLinkError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}
