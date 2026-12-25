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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub id: i64,
    pub manager: String,
    pub package: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    /// The version the Hub records as installed, or `None` when none ever was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    /// The Tool record's status (`pending`, `installing`, `installed`, `updating` or `failed`). `None` from a Hub that
    /// does not send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// `install` or `update`: what failed last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_operation: Option<String>,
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
                installed_version: None,
                status: Some("failed".into()),
                failed_operation: Some("install".into()),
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

    #[test]
    fn install_state_is_optional_in_both_directions() {
        // An older Hub sends no install state.
        let old = r#"{"tools":[{"id":7,"manager":"orbit","package":"sample-app","pinned":false}]}"#;
        let decoded: Inventory = serde_json::from_str(old).expect("decode an older inventory");
        assert_eq!(
            decoded.tools,
            [Tool {
                id: 7,
                manager: "orbit".into(),
                package: "sample-app".into(),
                ..Tool::default()
            }]
        );
        assert_eq!(
            serde_json::to_string(&decoded.tools).unwrap(),
            old[9..old.len() - 1]
        );

        // An older agent decodes only the fields it knows.
        #[derive(Deserialize)]
        struct OldTool {
            id: i64,
            package: String,
        }
        let new = serde_json::to_vec(&Tool {
            installed_version: Some("1".into()),
            status: Some("failed".into()),
            failed_operation: Some("update".into()),
            ..decoded.tools[0].clone()
        })
        .unwrap();
        let old: OldTool = serde_json::from_slice(&new).expect("an older agent decodes it");
        assert_eq!((old.id, old.package.as_str()), (7, "sample-app"));
    }
}
