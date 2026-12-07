//! The node state digest the agent's observer publishes on `<prefix>.agent.<node>.state`, and
//! the rules the Gateway uses to decide which converge items a node still needs.
//!
//! The digest is cheap to compute and carries no secret: role digests are keyed with a key that
//! never leaves the node, so they only compare equal to digests from the same node. Tool versions
//! are package names and versions, which are not secret. See `dev/converge-contract.md`.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// How often the observer reads the node again and republishes its state when nothing changed.
pub const STATE_INTERVAL_SECS: u64 = 30;

/// The Gateway trusts a state younger than this to skip work: two intervals and some slack.
pub const STATE_FRESH_SECS: i64 = 75;

/// What the agent observed on its node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeState {
    pub node: String,
    pub observed_at: DateTime<Utc>,
    /// Each role the agent installed (it holds a role mark), by role name.
    pub roles: BTreeMap<String, RoleState>,
    /// Installed packages per Tool Manager: manager (`apt`) → package → version.
    pub tools: BTreeMap<String, BTreeMap<String, String>>,
    /// Keyed digest of the agent settings the role steps read (ports, names, proxy).
    pub settings: String,
}

/// One installed role as the observer sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleState {
    /// Keyed digest of the steps the role would run now (this agent's code and settings).
    pub planned: String,
    /// Keyed digest of the steps of the role's last successful apply; `None` when it has none
    /// (never applied by this rule, or the last apply failed).
    pub applied: Option<String>,
    /// Steps whose result is no longer in place (a changed file, a stopped unit), by description.
    pub drift: Vec<String>,
}

impl RoleState {
    /// The role needs no work: it was applied with the current steps and nothing drifted.
    pub fn in_sync(&self) -> bool {
        self.applied.as_deref() == Some(self.planned.as_str()) && self.drift.is_empty()
    }
}

/// A Tool the Gateway wants on a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DesiredTool {
    pub manager: String,
    pub package: String,
    /// An exact version, or `None` for any installed version.
    pub desired_version: Option<String>,
}

impl DesiredTool {
    /// Whether `state` shows this Tool installed at a version it accepts.
    pub fn met_by(&self, state: &NodeState) -> bool {
        let installed = state
            .tools
            .get(&self.manager)
            .and_then(|packages| packages.get(&self.package));
        match (installed, &self.desired_version) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(have), Some(want)) => have == want,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state() -> NodeState {
        NodeState {
            node: "n1".into(),
            observed_at: Utc::now(),
            roles: BTreeMap::new(),
            tools: BTreeMap::from([(
                "apt".into(),
                BTreeMap::from([("jq".into(), "1.7.1-3".into())]),
            )]),
            settings: "s".into(),
        }
    }

    #[test]
    fn role_in_sync_needs_the_current_steps_and_no_drift() {
        let mut role = RoleState {
            planned: "a".into(),
            applied: Some("a".into()),
            drift: vec![],
        };
        assert!(role.in_sync());
        role.drift.push("file /etc/x".into());
        assert!(!role.in_sync());
        role.drift.clear();
        role.applied = Some("b".into());
        assert!(!role.in_sync());
        role.applied = None;
        assert!(!role.in_sync());
    }

    #[test]
    fn tool_matches_any_or_exact_version() {
        let s = state();
        let tool = |package: &str, version: Option<&str>| DesiredTool {
            manager: "apt".into(),
            package: package.into(),
            desired_version: version.map(Into::into),
        };
        assert!(tool("jq", None).met_by(&s));
        assert!(tool("jq", Some("1.7.1-3")).met_by(&s));
        assert!(!tool("jq", Some("1.8.0-1")).met_by(&s));
        assert!(!tool("ripgrep", None).met_by(&s));
        let other_manager = DesiredTool {
            manager: "composer".into(),
            ..tool("jq", None)
        };
        assert!(!other_manager.met_by(&s));
    }

    #[test]
    fn state_round_trip() {
        let mut s = state();
        s.roles.insert(
            "websocket".into(),
            RoleState {
                planned: "a".into(),
                applied: None,
                drift: vec!["service x".into()],
            },
        );
        let back: NodeState = serde_json::from_slice(&serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(s, back);
    }
}
