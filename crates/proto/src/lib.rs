//! Message types and NATS subjects shared by the Orbit Omega Gateway and agent.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Every Orbit Omega NATS subject starts with this prefix, so Omega never collides with the old Orbit.
pub const SUBJECT_PREFIX: &str = "omega";

/// How often the agent publishes a heartbeat.
pub const HEARTBEAT_INTERVAL_SECS: u64 = 5;

/// A node counts as online when its last heartbeat is younger than this.
pub const ONLINE_WINDOW_SECS: i64 = 15;

/// Roles a node can hold.
pub const ROLES: &[&str] = &["gateway", "app-dev", "app-prod", "database", "websocket"];

/// Whether `role` is one of [`ROLES`].
pub fn is_role(role: &str) -> bool {
    ROLES.contains(&role)
}

/// Action kinds the Gateway sends to an agent.
pub mod action {
    /// Answers with the hostname and uptimes.
    pub const PING: &str = "ping";
    /// Params `{"role": ...}`. Applies a role to the node.
    pub const ROLE_ADD: &str = "role.add";
    /// Params `{"role": ...}`. Takes a role off the node.
    pub const ROLE_REMOVE: &str = "role.remove";
    /// The node leaves the fleet: the agent answers, then stops and disables its own systemd unit.
    pub const NODE_REMOVE: &str = "node.remove";
}

/// The systemd unit the agent runs as on a node.
pub const AGENT_UNIT: &str = "orbit-omega-agent.service";

pub mod subject {
    use super::SUBJECT_PREFIX;

    /// `omega.agent.<node>.heartbeat`
    pub fn heartbeat(node: &str) -> String {
        format!("{SUBJECT_PREFIX}.agent.{node}.heartbeat")
    }

    /// Wildcard that matches every node's heartbeat.
    pub fn heartbeat_all() -> String {
        format!("{SUBJECT_PREFIX}.agent.*.heartbeat")
    }

    /// `omega.agent.<node>.action` (request/reply).
    pub fn action(node: &str) -> String {
        format!("{SUBJECT_PREFIX}.agent.{node}.action")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub node: String,
    pub version: String,
    pub started_at: DateTime<Utc>,
    pub sent_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionRequest {
    pub id: Uuid,
    pub kind: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionResult {
    pub id: Uuid,
    pub ok: bool,
    #[serde(default)]
    pub output: serde_json::Value,
    #[serde(default)]
    pub error: Option<String>,
}

impl ActionResult {
    pub fn success(id: Uuid, output: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            output,
            error: None,
        }
    }

    pub fn failure(id: Uuid, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            output: serde_json::Value::Null,
            error: Some(error.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn subjects() {
        assert_eq!(subject::heartbeat("local"), "omega.agent.local.heartbeat");
        assert_eq!(subject::action("local"), "omega.agent.local.action");
        assert_eq!(subject::heartbeat_all(), "omega.agent.*.heartbeat");
    }

    #[test]
    fn roles() {
        assert!(is_role("app-dev"));
        assert!(!is_role("vpn"));
    }

    #[test]
    fn heartbeat_round_trip() {
        let hb = Heartbeat {
            node: "local".into(),
            version: "0.1.0".into(),
            started_at: Utc::now(),
            sent_at: Utc::now(),
        };
        let back: Heartbeat = serde_json::from_slice(&serde_json::to_vec(&hb).unwrap()).unwrap();
        assert_eq!(hb, back);
    }

    #[test]
    fn action_round_trip() {
        let req = ActionRequest {
            id: Uuid::new_v4(),
            kind: "ping".into(),
            params: json!({"a": 1}),
        };
        let back: ActionRequest =
            serde_json::from_slice(&serde_json::to_vec(&req).unwrap()).unwrap();
        assert_eq!(req, back);

        let res = ActionResult::failure(req.id, "boom");
        let back: ActionResult =
            serde_json::from_slice(&serde_json::to_vec(&res).unwrap()).unwrap();
        assert_eq!(res, back);
    }

    #[test]
    fn action_request_params_default() {
        let req: ActionRequest =
            serde_json::from_value(json!({"id": Uuid::nil(), "kind": "ping"})).unwrap();
        assert_eq!(req.params, serde_json::Value::Null);
    }
}
