//! CLI helper for `Idempotency-Key` deduplication backed by `anylink-daemon`'s
//! SQLite WAL store (using the live daemon via IPC when reachable, otherwise
//! opening the shared WAL database directly).

use anyhow::{Result, bail};
use anylink_daemon::{
    DaemonCommand, DaemonRequest, IdemDecision, IdemState, IdemStore, default_idem_db_path, ipc,
};

pub enum GuardOutcome {
    Proceed,
    Replayed(String),
}

/// Checks and claims an idempotency slot if `key` is `Some`.
pub async fn begin(key: Option<&str>, operation: &str, payload: &str) -> Result<GuardOutcome> {
    let Some(key) = key.map(str::trim).filter(|k| !k.is_empty()) else {
        return Ok(GuardOutcome::Proceed);
    };
    let hash = IdemStore::hash_payload(payload.as_bytes());
    let endpoint = ipc::default_endpoint();
    let req = DaemonRequest::new(DaemonCommand::IdemBegin {
        key: key.to_string(),
        operation: operation.to_string(),
        request_hash: hash.clone(),
    });

    if let Ok(resp) = ipc::send_request(&endpoint, &req).await {
        if !resp.ok {
            bail!(
                "{}",
                resp.error
                    .unwrap_or_else(|| "idempotency conflict".to_string())
            );
        }
        return match resp.payload.get("decision").and_then(|v| v.as_str()) {
            Some("begin") => Ok(GuardOutcome::Proceed),
            Some("replay") => {
                let body = resp
                    .payload
                    .get("response_json")
                    .and_then(|v| v.as_str())
                    .unwrap_or("{}")
                    .to_string();
                Ok(GuardOutcome::Replayed(body))
            }
            Some("in_progress") => {
                bail!("operation '{operation}' with idempotency key '{key}' is already in progress")
            }
            _ => bail!("unexpected daemon idempotency response"),
        };
    }

    let store = IdemStore::open(default_idem_db_path())?;
    match store.begin(key, operation, &hash)? {
        IdemDecision::Begin => Ok(GuardOutcome::Proceed),
        IdemDecision::Replay {
            state: IdemState::Completed | IdemState::Failed,
            response_json,
        } => Ok(GuardOutcome::Replayed(response_json)),
        IdemDecision::InProgress
        | IdemDecision::Replay {
            state: IdemState::InProgress,
            ..
        } => {
            bail!("operation '{operation}' with idempotency key '{key}' is already in progress")
        }
        IdemDecision::Conflict => {
            bail!(
                "idempotency key '{key}' was already used for '{operation}' with a different payload"
            )
        }
    }
}

/// Records a completed JSON response for `key`.
pub async fn complete(key: Option<&str>, operation: &str, response_json: &str) {
    let Some(key) = key.map(str::trim).filter(|k| !k.is_empty()) else {
        return;
    };
    let endpoint = ipc::default_endpoint();
    let req = DaemonRequest::new(DaemonCommand::IdemComplete {
        key: key.to_string(),
        operation: operation.to_string(),
        response_json: response_json.to_string(),
    });
    if ipc::send_request(&endpoint, &req).await.is_ok() {
        return;
    }
    if let Ok(store) = IdemStore::open(default_idem_db_path()) {
        let _ = store.complete(key, operation, response_json);
    }
}

/// Records a failed JSON response for `key`.
pub async fn fail(key: Option<&str>, operation: &str, error_json: &str) {
    let Some(key) = key.map(str::trim).filter(|k| !k.is_empty()) else {
        return;
    };
    let endpoint = ipc::default_endpoint();
    let req = DaemonRequest::new(DaemonCommand::IdemFail {
        key: key.to_string(),
        operation: operation.to_string(),
        error_json: error_json.to_string(),
    });
    if ipc::send_request(&endpoint, &req).await.is_ok() {
        return;
    }
    if let Ok(store) = IdemStore::open(default_idem_db_path()) {
        let _ = store.fail(key, operation, error_json);
    }
}
