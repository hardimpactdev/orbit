//! A node's Gateway-managed (adopted) Tools and Processes, requested over Core NATS Request/Reply.

use serde::{Deserialize, Serialize};

/// Subject on which node `node` requests its Gateway-managed Tools and Processes.
pub fn subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.managed")
}

/// Subject on which the Gateway notifies node `node` that its managed policy changed.
pub fn changed_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.managed.changed")
}

/// The Tools and Processes Orbit explicitly manages (adopted or installed) on a node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    #[serde(default)]
    pub tools: Vec<Tool>,
    #[serde(default)]
    pub processes: Vec<Process>,
}

/// One Tool adopted or installed by Orbit on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub id: i64,
    pub manager: String,
    pub package: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub pinned: bool,
}

/// One Process managed by Orbit on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Process {
    pub id: i64,
    pub name: String,
    pub runtime: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_subject_and_inventory_round_trip() {
        assert_eq!(subject("orbit", "nick"), "orbit.agent.nick.managed");
        assert_eq!(
            changed_subject("orbit", "nick"),
            "orbit.agent.nick.managed.changed"
        );
        let inv = Inventory {
            tools: vec![Tool {
                id: 7,
                manager: "mas".into(),
                package: "1663047912".into(),
                display_name: Some("Screens 5".into()),
                pinned: true,
            }],
            processes: vec![Process {
                id: 3,
                name: "caddy".into(),
                runtime: "launchd".into(),
            }],
        };
        let bytes = serde_json::to_vec(&inv).expect("serialize managed inventory");
        let decoded: Inventory =
            serde_json::from_slice(&bytes).expect("deserialize managed inventory");
        assert_eq!(decoded, inv);
    }
}
