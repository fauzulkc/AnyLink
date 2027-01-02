//! Cross-platform native `notify` watcher for the shared contract bus directory.

use crate::error::{MeshError, Result};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

/// Contract bus filesystem event classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContractEventKind {
    Created,
    Modified,
    Removed,
}

/// Typed event delivered whenever a committed contract file changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractEvent {
    pub path: PathBuf,
    pub kind: ContractEventKind,
    pub timestamp_ns: u128,
}

/// Cross-platform watcher wrapping `notify::RecommendedWatcher`.
///
/// Ignores temporary staging files inside `.tmp` directories or ending in `.tmp`
/// so atomic write-then-replace updates trigger a single committed event.
pub struct ContractBusWatcher {
    _watcher: RecommendedWatcher,
    rx: mpsc::Receiver<ContractEvent>,
}

impl ContractBusWatcher {
    /// Starts watching `dir` recursively for committed contract file events.
    pub fn watch(dir: &Path) -> Result<Self> {
        if !dir.exists() {
            std::fs::create_dir_all(dir)?;
        }
        // macOS FSEvents reports the watched folder itself (under its resolved /private path).
        let watched_root = dir.to_path_buf();
        let resolved_root = dir.canonicalize().unwrap_or_else(|_| dir.to_path_buf());
        let (tx, rx) = mpsc::channel(128);

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                let Some(kind) = classify_event_kind(event.kind) else {
                    return;
                };
                let timestamp_ns = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                for path in event.paths {
                    if path == watched_root
                        || path == resolved_root
                        || is_temp_staging_path(&path)
                    {
                        continue;
                    }
                    let _ = tx.try_send(ContractEvent {
                        path,
                        kind,
                        timestamp_ns,
                    });
                }
            }
        })
        .map_err(|e| MeshError::Watcher(e.to_string()))?;

        watcher
            .watch(dir, RecursiveMode::Recursive)
            .map_err(|e| MeshError::Watcher(e.to_string()))?;

        Ok(Self {
            _watcher: watcher,
            rx,
        })
    }

    /// Awaits the next committed contract bus event. Returns `None` if stopped.
    pub async fn next_event(&mut self) -> Option<ContractEvent> {
        self.rx.recv().await
    }

    /// Non-blocking poll for the next queued event.
    pub fn try_next_event(&mut self) -> Option<ContractEvent> {
        self.rx.try_recv().ok()
    }
}

fn classify_event_kind(kind: EventKind) -> Option<ContractEventKind> {
    match kind {
        EventKind::Create(_) => Some(ContractEventKind::Created),
        EventKind::Modify(_) => Some(ContractEventKind::Modified),
        EventKind::Remove(_) => Some(ContractEventKind::Removed),
        _ => None,
    }
}

/// Returns `true` for temporary atomic-write staging files (`.tmp` dir or `.tmp` suffix).
pub fn is_temp_staging_path(path: &Path) -> bool {
    if path.components().any(|c| c.as_os_str() == ".tmp") {
        return true;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.ends_with(".tmp") || s.contains(".tmp."))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn filters_temp_staging_paths() {
        assert!(is_temp_staging_path(Path::new(
            "/shared/contracts/.tmp/manifest.json"
        )));
        assert!(is_temp_staging_path(Path::new(
            "/shared/contracts/manifest.tmp"
        )));
        assert!(is_temp_staging_path(Path::new(
            "/shared/contracts/manifest.tmp.1234"
        )));
        assert!(!is_temp_staging_path(Path::new(
            "/shared/contracts/manifest.json"
        )));
    }

    #[tokio::test]
    async fn watcher_receives_committed_contract_updates() {
        let dir = tempfile::tempdir().unwrap();
        let mut watcher = ContractBusWatcher::watch(dir.path()).unwrap();

        let target = dir.path().join("manifest.json");
        std::fs::write(&target, r#"{"version":"2.0.0"}"#).unwrap();

        let ev = tokio::time::timeout(Duration::from_secs(5), watcher.next_event())
            .await
            .expect("timed out waiting for notify event")
            .expect("watcher channel closed");
        assert!(ev.path.ends_with("manifest.json"));
    }
}
