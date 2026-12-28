//! Core security guards, child-process supervision, registry persistence,
//! SSH helpers, and cross-platform drivers for AnyLink.

pub mod error;
pub mod guard;
pub mod job;
pub mod platform;
pub mod registry;
pub mod spawn;
pub mod ssh;

pub use error::{AnyLinkError, ErrorEnvelope, ErrorKind, Result, WslLinkerError};
