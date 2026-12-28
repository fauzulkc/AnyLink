//! SQLite WAL `Idempotency-Key` store deduplicating concurrent multi-agent
//! `create`, `up`, and `teardown` calls.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Persisted lifecycle state of an idempotency record.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IdemState {
    InProgress,
    Completed,
    Failed,
}

impl IdemState {
    pub fn as_str(self) -> &'static str {
        match self {
            IdemState::InProgress => "in_progress",
            IdemState::Completed => "completed",
            IdemState::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw {
            "completed" => IdemState::Completed,
            "failed" => IdemState::Failed,
            _ => IdemState::InProgress,
        }
    }
}

/// Decision returned by [`IdemStore::begin`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdemDecision {
    /// Caller won the idempotency slot and should execute the operation.
    Begin,
    /// A prior call with the same key, operation, and payload already finished.
    Replay {
        state: IdemState,
        response_json: String,
    },
    /// Another concurrent caller is currently executing this `(key, operation)`.
    InProgress,
    /// The same `(key, operation)` was reused with a different payload hash.
    Conflict,
}

/// Thread-safe SQLite WAL store for `Idempotency-Key` deduplication.
#[derive(Clone)]
pub struct IdemStore {
    conn: Arc<Mutex<Connection>>,
}

impl IdemStore {
    /// Computes a deterministic SHA-256 hex digest for request payload verification.
    pub fn hash_payload(bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let digest = hasher.finalize();
        let mut out = String::with_capacity(digest.len() * 2);
        for b in digest {
            out.push_str(&format!("{b:02x}"));
        }
        out
    }

    /// Opens or creates a persistent SQLite database configured in WAL mode.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create idem db dir {}", parent.display()))?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open idem sqlite db {}", path.display()))?;
        Self::init(conn, true)
    }

    /// Opens an in-memory SQLite database (useful for unit tests).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("failed to open in-memory idem db")?;
        Self::init(conn, false)
    }

    fn init(conn: Connection, enable_wal: bool) -> Result<Self> {
        if enable_wal {
            let mode: String =
                conn.query_row("PRAGMA journal_mode = WAL;", [], |row| row.get(0))?;
            if !mode.eq_ignore_ascii_case("wal") {
                tracing::warn!(journal_mode = %mode, "SQLite WAL mode not active");
            }
        }
        conn.execute_batch(
            "
            PRAGMA synchronous = FULL;
            PRAGMA busy_timeout = 5000;
            CREATE TABLE IF NOT EXISTS idempotency_keys (
                key TEXT NOT NULL,
                operation TEXT NOT NULL,
                request_hash TEXT NOT NULL,
                state TEXT NOT NULL,
                response_json TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (key, operation)
            );
            CREATE INDEX IF NOT EXISTS idx_idem_updated_at
                ON idempotency_keys (updated_at);
            ",
        )?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Returns the active SQLite `journal_mode` pragma value (e.g. `"wal"`).
    pub fn journal_mode(&self) -> Result<String> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mode: String = conn.query_row("PRAGMA journal_mode;", [], |row| row.get(0))?;
        Ok(mode)
    }

    /// Atomically claims `(key, operation)` or returns a replay/conflict/in-progress decision.
    pub fn begin(&self, key: &str, operation: &str, request_hash: &str) -> Result<IdemDecision> {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT request_hash, state, response_json
                 FROM idempotency_keys
                 WHERE key = ?1 AND operation = ?2",
                params![key, operation],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;

        if let Some((stored_hash, state_raw, resp)) = existing {
            tx.commit()?;
            if stored_hash != request_hash {
                return Ok(IdemDecision::Conflict);
            }
            return match IdemState::parse(&state_raw) {
                IdemState::InProgress => Ok(IdemDecision::InProgress),
                state => Ok(IdemDecision::Replay {
                    state,
                    response_json: resp.unwrap_or_default(),
                }),
            };
        }

        let now = Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO idempotency_keys
                (key, operation, request_hash, state, response_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?5)",
            params![
                key,
                operation,
                request_hash,
                IdemState::InProgress.as_str(),
                now
            ],
        )?;
        tx.commit()?;
        Ok(IdemDecision::Begin)
    }

    /// Marks `(key, operation)` as completed and stores its JSON response for replay.
    pub fn complete(&self, key: &str, operation: &str, response_json: &str) -> Result<()> {
        self.finish(key, operation, IdemState::Completed, response_json)
    }

    /// Marks `(key, operation)` as failed and stores its JSON error envelope.
    pub fn fail(&self, key: &str, operation: &str, error_json: &str) -> Result<()> {
        self.finish(key, operation, IdemState::Failed, error_json)
    }

    fn finish(
        &self,
        key: &str,
        operation: &str,
        state: IdemState,
        response_json: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE idempotency_keys
             SET state = ?1, response_json = ?2, updated_at = ?3
             WHERE key = ?4 AND operation = ?5",
            params![state.as_str(), response_json, now, key, operation],
        )?;
        Ok(())
    }

    /// Removes entries older than `max_age`.
    pub fn prune_older_than(&self, max_age: Duration) -> Result<usize> {
        let cutoff: DateTime<Utc> = Utc::now() - max_age;
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let removed = conn.execute(
            "DELETE FROM idempotency_keys WHERE updated_at < ?1",
            params![cutoff.to_rfc3339()],
        )?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn idem_deduplicates_completed_calls() {
        let store = IdemStore::open_in_memory().unwrap();
        let hash = IdemStore::hash_payload(br#"{"name":"alpha"}"#);

        assert_eq!(
            store.begin("k-1", "create", &hash).unwrap(),
            IdemDecision::Begin
        );
        store
            .complete("k-1", "create", r#"{"status":"success","name":"alpha"}"#)
            .unwrap();

        assert_eq!(
            store.begin("k-1", "create", &hash).unwrap(),
            IdemDecision::Replay {
                state: IdemState::Completed,
                response_json: r#"{"status":"success","name":"alpha"}"#.to_string(),
            }
        );
    }

    #[test]
    fn idem_detects_in_progress_and_conflict() {
        let store = IdemStore::open_in_memory().unwrap();
        let h1 = IdemStore::hash_payload(b"payload-a");
        let h2 = IdemStore::hash_payload(b"payload-b");

        assert_eq!(store.begin("k-2", "up", &h1).unwrap(), IdemDecision::Begin);
        assert_eq!(
            store.begin("k-2", "up", &h1).unwrap(),
            IdemDecision::InProgress
        );
        assert_eq!(
            store.begin("k-2", "up", &h2).unwrap(),
            IdemDecision::Conflict
        );

        store.fail("k-2", "up", r#"{"status":"error"}"#).unwrap();
        assert_eq!(
            store.begin("k-2", "up", &h1).unwrap(),
            IdemDecision::Replay {
                state: IdemState::Failed,
                response_json: r#"{"status":"error"}"#.to_string(),
            }
        );
    }

    #[test]
    fn idem_persists_with_wal_mode() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("idem.sqlite3");
        let store = IdemStore::open(&db).unwrap();
        assert_eq!(store.journal_mode().unwrap().to_ascii_lowercase(), "wal");

        let hash = IdemStore::hash_payload(b"teardown:demo");
        assert_eq!(
            store.begin("k-wal", "teardown", &hash).unwrap(),
            IdemDecision::Begin
        );
        store
            .complete("k-wal", "teardown", r#"{"ok":true}"#)
            .unwrap();
        drop(store);

        let reopened = IdemStore::open(&db).unwrap();
        assert_eq!(
            reopened.begin("k-wal", "teardown", &hash).unwrap(),
            IdemDecision::Replay {
                state: IdemState::Completed,
                response_json: r#"{"ok":true}"#.to_string(),
            }
        );
    }

    #[test]
    fn idem_concurrent_threads_single_winner() {
        let store = IdemStore::open_in_memory().unwrap();
        let hash = IdemStore::hash_payload(b"same-request");

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let s = store.clone();
                let h = hash.clone();
                thread::spawn(move || s.begin("k-race", "create", &h).unwrap())
            })
            .collect();

        let decisions: Vec<_> = handles.into_iter().map(|t| t.join().unwrap()).collect();
        let winners = decisions
            .iter()
            .filter(|d| matches!(d, IdemDecision::Begin))
            .count();
        let waiting = decisions
            .iter()
            .filter(|d| matches!(d, IdemDecision::InProgress))
            .count();
        assert_eq!(winners, 1);
        assert_eq!(waiting, 7);
    }
}
