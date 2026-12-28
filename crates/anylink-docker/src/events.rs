//! Typed container lifecycle event stream (`start`, `die`, `oom`, `stop`)
//! consumed by `anylink-daemon` for event-driven supervision.

use crate::error::Result;
use bollard::models::{EventMessage, EventMessageTypeEnum};
use futures_util::Stream;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::pin::Pin;

/// Boxed async stream of container lifecycle events.
pub type EventStream = Pin<Box<dyn Stream<Item = Result<ContainerLifecycleEvent>> + Send>>;

/// Supported container lifecycle event categories.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LifecycleEventKind {
    Start,
    Die,
    Oom,
    Stop,
    Other(String),
}

impl LifecycleEventKind {
    pub fn from_action(action: &str) -> Self {
        match action {
            "start" => Self::Start,
            "die" => Self::Die,
            "oom" => Self::Oom,
            "stop" => Self::Stop,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Start => "start",
            Self::Die => "die",
            Self::Oom => "oom",
            Self::Stop => "stop",
            Self::Other(s) => s.as_str(),
        }
    }

    /// Returns `true` for the four canonical supervisor lifecycle events.
    pub fn is_core_lifecycle(&self) -> bool {
        matches!(self, Self::Start | Self::Die | Self::Oom | Self::Stop)
    }
}

/// Typed container lifecycle event emitted by Docker Engine or `FakeDockerBackend`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerLifecycleEvent {
    pub kind: LifecycleEventKind,
    pub container_id: String,
    pub container_name: Option<String>,
    pub image: Option<String>,
    pub exit_code: Option<i64>,
    pub timestamp: i64,
    #[serde(default)]
    pub attributes: HashMap<String, String>,
}

/// Filter applied when subscribing to container lifecycle events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContainerEventFilter {
    /// If non-empty, only emit events matching one of these container names (or IDs).
    pub containers: Vec<String>,
    /// If non-empty, only emit events matching one of these kinds.
    /// When empty, defaults to the 4 core lifecycle events (`start`, `die`, `oom`, `stop`).
    pub kinds: Vec<LifecycleEventKind>,
}

impl ContainerEventFilter {
    /// Returns `true` if `event` satisfies this filter.
    pub fn matches(&self, event: &ContainerLifecycleEvent) -> bool {
        let kind_ok = if self.kinds.is_empty() {
            event.kind.is_core_lifecycle()
        } else {
            self.kinds.contains(&event.kind)
        };
        if !kind_ok {
            return false;
        }
        if self.containers.is_empty() {
            return true;
        }
        self.containers.iter().any(|target| {
            let clean = target.trim_start_matches('/');
            event.container_id == clean
                || event.container_id.starts_with(clean)
                || event
                    .container_name
                    .as_deref()
                    .map(|n| n.trim_start_matches('/') == clean)
                    .unwrap_or(false)
        })
    }

    /// Returns the list of Docker event action strings to request from Bollard.
    pub fn action_strings(&self) -> Vec<String> {
        if self.kinds.is_empty() {
            vec![
                "start".to_string(),
                "die".to_string(),
                "oom".to_string(),
                "stop".to_string(),
            ]
        } else {
            self.kinds.iter().map(|k| k.as_str().to_string()).collect()
        }
    }
}

/// Converts a raw Bollard `EventMessage` into a typed `ContainerLifecycleEvent`.
/// Returns `None` for non-container events or events without an action.
pub fn parse_bollard_event(msg: EventMessage) -> Option<ContainerLifecycleEvent> {
    if msg.typ != Some(EventMessageTypeEnum::CONTAINER) {
        return None;
    }
    let action = msg.action?;
    // Ignore sub-actions like `exec_start: ...` or `health_status: ...`
    let base_action = action.split(':').next()?.trim();
    let kind = LifecycleEventKind::from_action(base_action);

    let actor = msg.actor?;
    let container_id = actor.id.unwrap_or_default();
    let attributes = actor.attributes.unwrap_or_default();
    let container_name = attributes.get("name").cloned();
    let image = attributes.get("image").cloned();
    let exit_code = attributes
        .get("exitCode")
        .and_then(|v| v.trim().parse::<i64>().ok());

    Some(ContainerLifecycleEvent {
        kind,
        container_id,
        container_name,
        image,
        exit_code,
        timestamp: msg.time.unwrap_or(0),
        attributes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::EventActor;

    fn sample_event(action: &str, name: &str, exit_code: Option<&str>) -> EventMessage {
        let mut attrs = HashMap::new();
        attrs.insert("name".to_string(), name.to_string());
        attrs.insert("image".to_string(), "python:3.12-alpine".to_string());
        if let Some(ec) = exit_code {
            attrs.insert("exitCode".to_string(), ec.to_string());
        }
        EventMessage {
            typ: Some(EventMessageTypeEnum::CONTAINER),
            action: Some(action.to_string()),
            actor: Some(EventActor {
                id: Some("abcdef123456".to_string()),
                attributes: Some(attrs),
            }),
            time: Some(1_700_000_000),
            ..Default::default()
        }
    }

    #[test]
    fn parses_core_lifecycle_events_and_filters() {
        let ev_die =
            parse_bollard_event(sample_event("die", "mesh-producer", Some("137"))).unwrap();
        assert_eq!(ev_die.kind, LifecycleEventKind::Die);
        assert_eq!(ev_die.exit_code, Some(137));
        assert_eq!(ev_die.container_name.as_deref(), Some("mesh-producer"));

        let ev_oom = parse_bollard_event(sample_event("oom", "mesh-producer", None)).unwrap();
        assert_eq!(ev_oom.kind, LifecycleEventKind::Oom);

        let ev_exec =
            parse_bollard_event(sample_event("exec_start: echo hi", "mesh-producer", None))
                .unwrap();
        assert!(!ev_exec.kind.is_core_lifecycle());

        let filter = ContainerEventFilter {
            containers: vec!["mesh-producer".to_string()],
            kinds: vec![],
        };
        assert!(filter.matches(&ev_die));
        assert!(filter.matches(&ev_oom));
        assert!(!filter.matches(&ev_exec));

        let other_filter = ContainerEventFilter {
            containers: vec!["mesh-consumer".to_string()],
            kinds: vec![],
        };
        assert!(!other_filter.matches(&ev_die));
    }

    #[test]
    fn ignores_non_container_events() {
        let mut msg = sample_event("create", "vol", None);
        msg.typ = Some(EventMessageTypeEnum::VOLUME);
        assert!(parse_bollard_event(msg).is_none());
    }
}
