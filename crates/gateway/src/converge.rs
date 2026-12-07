//! Node convergence: the node states agents report, the node locks converges and role changes
//! hold, and the rule that compares a node's reported state with its desired state.
//!
//! The Gateway sends a node work only for items whose reported state does not match: a role the
//! node does not report in sync, a Tool not installed at its desired version. A node whose items
//! all match gets no request. The Operation job that sends the work is in
//! [`crate::operations::converge`].
//!
//! The same comparison is the node's drift record: [`items`] compares the newest report with
//! what the node should have now, item by item, and [`health`] sums it up in one word. Node reads
//! show both, so drift is visible whenever a report arrives, not only during a converge. See
//! `dev/converge-contract.md`.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};

use chrono::{DateTime, TimeDelta, Utc};
use futures::StreamExt;
use orbit_proto::{
    ROLES,
    state::{DesiredTool, NodeState, STATE_FRESH_SECS},
    subject,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{AppState, db};

/// A node's state and the Gateway's time of receipt.
type Received = (NodeState, DateTime<Utc>);

/// The newest state each node reported.
#[derive(Clone, Default)]
pub struct NodeStates(Arc<RwLock<HashMap<String, Received>>>);

impl NodeStates {
    pub fn record(&self, state: NodeState, received_at: DateTime<Utc>) {
        self.0
            .write()
            .unwrap()
            .insert(state.node.clone(), (state, received_at));
    }

    /// The node's state when it arrived less than [`STATE_FRESH_SECS`] before `now`.
    pub fn fresh(&self, node: &str, now: DateTime<Utc>) -> Option<NodeState> {
        self.newest(node)
            .and_then(|(state, at)| is_fresh(at, now).then_some(state))
    }

    /// The node's newest state and when it arrived, however old.
    pub fn newest(&self, node: &str) -> Option<Received> {
        self.0.read().unwrap().get(node).cloned()
    }
}

/// Whether a state that arrived at `at` still counts at `now`.
pub fn is_fresh(at: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    now - at < TimeDelta::seconds(STATE_FRESH_SECS)
}

/// Records the states agents publish on `<prefix>.agent.*.state` for known nodes.
pub async fn listen(state: AppState) -> anyhow::Result<()> {
    let mut sub = state
        .nats
        .subscribe(subject::state_all(&state.subject_prefix))
        .await?;
    while let Some(msg) = sub.next().await {
        let observed: NodeState = match serde_json::from_slice(&msg.payload) {
            Ok(s) => s,
            Err(err) => {
                tracing::warn!(subject = %msg.subject, %err, "bad node state");
                continue;
            }
        };
        // The subject names the node; never trust a payload that claims another one.
        if msg.subject.as_str() != subject::state(&state.subject_prefix, &observed.node) {
            tracing::warn!(subject = %msg.subject, node = %observed.node, "state node does not match subject");
            continue;
        }
        match db::get_node(&observed.node).await {
            Ok(Some(_)) => {}
            Ok(None) => continue,
            Err(err) => {
                tracing::error!(%err, "read node for state");
                continue;
            }
        }
        state.node_states.record(observed, Utc::now());
    }
    anyhow::bail!("node state subscription ended")
}

/// Nodes a converge or a role change is working on. One node change at a time.
#[derive(Clone, Default)]
pub struct NodeLocks(Arc<Mutex<HashSet<String>>>);

impl NodeLocks {
    /// Holds every node in `nodes`, or none: the first busy node is the error.
    pub fn claim(&self, nodes: &[String]) -> Result<Claim, String> {
        let mut held = self.0.lock().unwrap();
        if let Some(busy) = nodes.iter().find(|n| held.contains(*n)) {
            return Err(busy.clone());
        }
        held.extend(nodes.iter().cloned());
        Ok(Claim {
            locks: self.clone(),
            nodes: nodes.to_vec(),
        })
    }
}

/// Held nodes; dropping it frees them.
pub struct Claim {
    locks: NodeLocks,
    nodes: Vec<String>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        let mut held = self.locks.0.lock().unwrap();
        for n in &self.nodes {
            held.remove(n);
        }
    }
}

/// A Tool in [`Desired`]: what the node should have, whether Orbit already owns it, and the
/// payload [`plan`] puts in [`Plan::tools`] when it needs work.
#[derive(Debug, Clone)]
pub struct WantedTool {
    pub id: i64,
    pub tool: DesiredTool,
    pub owned: bool,
    pub input: Value,
}

/// An owned Tool whose desired state the node's report already met, with the observed version
/// converge records when it settles the Tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetTool {
    pub id: i64,
    pub version: String,
}

/// What a node should have.
#[derive(Debug, Clone, Default)]
pub struct Desired {
    /// Roles to converge, in any order.
    pub roles: Vec<String>,
    /// Tools to check or converge.
    pub tools: Vec<WantedTool>,
}

/// What converge compares for `tools`: every Tool [`desired_tool`] keeps, with its ownership and
/// `{"id", "manager"}` payload for [`Plan::tools`].
pub fn desired_tools(tools: &[db::tools::Tool]) -> Vec<WantedTool> {
    tools
        .iter()
        .filter_map(|t| {
            desired_tool(t).map(|tool| WantedTool {
                id: t.id,
                tool,
                owned: t.owned,
                input: json!({"id": t.id, "manager": t.manager}),
            })
        })
        .collect()
}

/// What a node should have now: every assigned role that is not being removed, and every Tool
/// it records ([`desired_tools`]).
pub fn desired(node: &db::Node, tools: &[db::tools::Tool]) -> Desired {
    Desired {
        roles: node
            .roles
            .iter()
            .filter(|r| r.status != "removing")
            .map(|r| r.role.clone())
            .collect(),
        tools: desired_tools(tools),
    }
}

/// What converge compares for a Tool: none for a Tool being removed, or for the agent Tool
/// before its version is pinned (there is nothing to send it).
pub fn desired_tool(tool: &db::tools::Tool) -> Option<DesiredTool> {
    if tool.withdrawn() || tool.status == "removing" || (tool.is_core() && tool.release.is_none()) {
        return None;
    }
    Some(DesiredTool {
        manager: tool.manager.clone(),
        package: tool.package.clone(),
        desired_version: tool.desired_version.clone(),
        version_constraint: tool.version_constraint.clone(),
    })
}

/// One item of a node in its drift record.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Item {
    /// `role` or `tool`.
    pub family: &'static str,
    /// The role name, or `<manager>/<package>`.
    pub resource: String,
    /// `in_sync` or `absent` for a role; the desired version or `any` for a Tool.
    pub expected: String,
    /// `in_sync`, `drifted`, `changed` (its steps changed since the last apply), `not_applied` or
    /// `absent` for a role; the installed version or `absent` for a Tool; `null` when unknown.
    pub observed: Option<String>,
    pub matches: bool,
    /// The newest report cannot show this item: there is no fresh report, or it does not cover
    /// the item's Tool Manager.
    pub unverifiable: bool,
    /// The steps that drifted, for a role.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub drift: Vec<String>,
}

/// Compares `desired` with `observed` (a fresh report, or `None`) item by item. A role the node
/// reports but should not have is an item that expects it `absent`.
pub fn items(desired: &Desired, observed: Option<&NodeState>) -> Vec<Item> {
    let mut out = Vec::new();
    for role in ROLES {
        let wanted = desired.roles.iter().any(|d| d == role);
        let reported = observed.and_then(|s| s.roles.get(*role));
        if !wanted && reported.is_none() {
            continue;
        }
        let seen = match (observed, reported) {
            (None, _) => None,
            (Some(_), None) => Some("absent"),
            (Some(_), Some(r)) if r.in_sync() => Some("in_sync"),
            (Some(_), Some(r)) if r.applied.is_none() => Some("not_applied"),
            (Some(_), Some(r)) if r.applied.as_deref() != Some(r.planned.as_str()) => {
                Some("changed")
            }
            (Some(_), Some(_)) => Some("drifted"),
        };
        let expected = if wanted { "in_sync" } else { "absent" };
        out.push(Item {
            family: "role",
            resource: role.to_string(),
            expected: expected.into(),
            observed: seen.map(Into::into),
            matches: seen == Some(expected),
            unverifiable: observed.is_none(),
            drift: reported.map(|r| r.drift.clone()).unwrap_or_default(),
        });
    }
    for wanted in &desired.tools {
        let tool = &wanted.tool;
        let packages = observed.and_then(|s| s.tools.get(&tool.manager));
        let installed = packages.and_then(|p| p.get(&tool.package));
        out.push(Item {
            family: "tool",
            resource: format!("{}/{}", tool.manager, tool.package),
            expected: tool.desired_version.clone().unwrap_or_else(|| "any".into()),
            observed: packages.map(|_| installed.cloned().unwrap_or_else(|| "absent".into())),
            matches: wanted.owned && observed.is_some_and(|s| tool.met_by(s)),
            unverifiable: packages.is_none(),
            drift: Vec::new(),
        });
    }
    out
}

/// One word for a node: `offline` (no heartbeat), `drifted` (an item does not match),
/// `unverified` (an item cannot be checked) or `healthy`.
pub fn health(online: bool, items: &[Item]) -> &'static str {
    if !online {
        "offline"
    } else if items.iter().any(|i| !i.matches && !i.unverifiable) {
        "drifted"
    } else if items.iter().any(|i| i.unverifiable) {
        "unverified"
    } else {
        "healthy"
    }
}

/// The work a node still needs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// Roles to send, in [`ROLES`] order.
    pub roles: Vec<String>,
    /// `tool.converge` inputs of the Tools to send.
    pub tools: Vec<Value>,
    /// Items that match and get no work (`role:<name>`, `tool:<manager>/<package>`).
    pub unchanged: Vec<String>,
    /// Owned Tools the report already met, with their observed versions to settle on the records.
    #[serde(default)]
    pub met_tools: Vec<MetTool>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.roles.is_empty() && self.tools.is_empty()
    }
}

/// Compares `desired` with the node's fresh `observed` state. Without a state (none reported,
/// or too old) every item needs work; with `full` too.
pub fn plan(desired: &Desired, observed: Option<&NodeState>, full: bool) -> Plan {
    let observed = observed.filter(|_| !full);
    let mut out = Plan::default();
    for role in ROLES
        .iter()
        .filter(|r| desired.roles.iter().any(|d| d == *r))
    {
        let in_sync = observed
            .and_then(|s| s.roles.get(*role))
            .is_some_and(|r| r.in_sync());
        if in_sync {
            out.unchanged.push(format!("role:{role}"));
        } else {
            out.roles.push((*role).to_string());
        }
    }
    for wanted in &desired.tools {
        let met_version = if wanted.owned {
            observed
                .filter(|s| wanted.tool.met_by(s))
                .and_then(|s| s.tools.get(&wanted.tool.manager))
                .and_then(|packages| packages.get(&wanted.tool.package))
        } else {
            None
        };
        if let Some(version) = met_version {
            out.unchanged.push(format!(
                "tool:{}/{}",
                wanted.tool.manager, wanted.tool.package
            ));
            out.met_tools.push(MetTool {
                id: wanted.id,
                version: version.clone(),
            });
        } else {
            out.tools.push(wanted.input.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_proto::state::RoleState;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn role(in_sync: bool) -> RoleState {
        RoleState {
            planned: "p".into(),
            applied: Some(if in_sync { "p" } else { "q" }.into()),
            drift: vec![],
        }
    }

    fn observed() -> NodeState {
        NodeState {
            node: "n1".into(),
            observed_at: Utc::now(),
            roles: BTreeMap::from([
                ("websocket".into(), role(true)),
                ("database".into(), role(false)),
            ]),
            tools: BTreeMap::from([("apt".into(), BTreeMap::from([("jq".into(), "1.7".into())]))]),
            settings: "s".into(),
            reserved: BTreeMap::new(),
        }
    }

    fn tool(package: &str, version: Option<&str>) -> WantedTool {
        WantedTool {
            id: if package == "jq" { 1 } else { 2 },
            tool: DesiredTool {
                manager: "apt".into(),
                package: package.into(),
                desired_version: version.map(Into::into),
                version_constraint: None,
            },
            owned: true,
            input: json!({"manager": "apt", "package": package}),
        }
    }

    fn desired() -> Desired {
        Desired {
            roles: vec!["websocket".into(), "database".into(), "app-dev".into()],
            tools: vec![tool("jq", Some("1.7")), tool("ripgrep", None)],
        }
    }

    #[test]
    fn only_items_that_differ_get_work() {
        let p = plan(&desired(), Some(&observed()), false);
        // database drifted, app-dev is not installed; both in ROLES order.
        assert_eq!(p.roles, ["app-dev", "database"]);
        assert_eq!(p.tools, [json!({"manager": "apt", "package": "ripgrep"})]);
        assert_eq!(p.unchanged, ["role:websocket", "tool:apt/jq"]);
        assert_eq!(
            p.met_tools,
            [MetTool {
                id: 1,
                version: "1.7".into(),
            }]
        );
    }

    #[test]
    fn a_node_that_matches_needs_no_work() {
        let desired = Desired {
            roles: vec!["websocket".into()],
            tools: vec![tool("jq", None)],
        };
        let p = plan(&desired, Some(&observed()), false);
        assert!(p.is_empty());
        assert_eq!(p.unchanged, ["role:websocket", "tool:apt/jq"]);
        assert_eq!(
            p.met_tools,
            [MetTool {
                id: 1,
                version: "1.7".into(),
            }]
        );
    }

    #[test]
    fn unowned_tools_are_never_skipped_or_matched_by_observation() {
        let mut unowned = tool("jq", None);
        unowned.owned = false;
        let desired = Desired {
            roles: vec![],
            tools: vec![unowned],
        };
        let p = plan(&desired, Some(&observed()), false);
        assert!(p.unchanged.is_empty());
        assert!(p.met_tools.is_empty());
        assert_eq!(p.tools, [json!({"manager": "apt", "package": "jq"})]);
        let drift = items(&desired, Some(&observed()));
        assert!(!drift[0].matches);
        assert_eq!(drift[0].observed.as_deref(), Some("1.7"));
    }

    #[test]
    fn without_a_state_or_with_full_everything_runs() {
        for p in [
            plan(&desired(), None, false),
            plan(&desired(), Some(&observed()), true),
        ] {
            assert_eq!(p.roles, ["app-dev", "database", "websocket"]);
            assert_eq!(p.tools.len(), 2);
            assert!(p.unchanged.is_empty());
            assert!(p.met_tools.is_empty());
        }
    }

    #[test]
    fn items_record_each_role_and_tool_with_what_was_seen() {
        let mut state = observed();
        state.roles.insert(
            "app-prod".into(),
            RoleState {
                planned: "p".into(),
                applied: None,
                drift: vec![],
            },
        );
        state.roles.get_mut("database").unwrap().applied = Some("p".into());
        state
            .roles
            .get_mut("database")
            .unwrap()
            .drift
            .push("service docker.service".into());
        let desired = Desired {
            roles: vec!["websocket".into(), "database".into(), "app-dev".into()],
            tools: vec![tool("jq", Some("1.8")), tool("ripgrep", None)],
        };
        let items = items(&desired, Some(&state));
        let view: Vec<(&str, &str, &str, Option<&str>, bool)> = items
            .iter()
            .map(|i| {
                let seen = i.observed.as_deref();
                (
                    i.family,
                    i.resource.as_str(),
                    i.expected.as_str(),
                    seen,
                    i.matches,
                )
            })
            .collect();
        assert_eq!(
            view,
            [
                ("role", "app-dev", "in_sync", Some("absent"), false),
                ("role", "app-prod", "absent", Some("not_applied"), false),
                ("role", "database", "in_sync", Some("drifted"), false),
                ("role", "websocket", "in_sync", Some("in_sync"), true),
                ("tool", "apt/jq", "1.8", Some("1.7"), false),
                ("tool", "apt/ripgrep", "any", Some("absent"), false),
            ]
        );
        assert_eq!(items[2].drift, ["service docker.service"]);
        assert_eq!(health(true, &items), "drifted");
        assert_eq!(health(false, &items), "offline");
    }

    #[test]
    fn without_a_fresh_report_items_are_unverifiable() {
        let desired = Desired {
            roles: vec!["websocket".into()],
            tools: vec![tool("jq", None)],
        };
        let none = items(&desired, None);
        assert!(
            none.iter()
                .all(|i| i.unverifiable && !i.matches && i.observed.is_none())
        );
        assert_eq!(health(true, &none), "unverified");

        // A report without the Tool's manager cannot show that Tool.
        let mut state = observed();
        state.tools.clear();
        state.roles.remove("database");
        let desired = Desired {
            roles: vec!["websocket".into()],
            tools: vec![tool("jq", None)],
        };
        let partial = items(&desired, Some(&state));
        assert!(partial[0].matches, "{partial:?}");
        assert!(partial[1].unverifiable);
        assert_eq!(health(true, &partial), "unverified");

        let healthy = items(
            &Desired {
                roles: vec!["websocket".into()],
                tools: vec![],
            },
            Some(&observed()),
        );
        // database is reported but no longer wanted.
        assert_eq!(health(true, &healthy), "drifted");
        let mut only_ws = observed();
        only_ws.roles.remove("database");
        let healthy = items(
            &Desired {
                roles: vec!["websocket".into()],
                tools: vec![],
            },
            Some(&only_ws),
        );
        assert_eq!(health(true, &healthy), "healthy");
    }

    #[test]
    fn states_go_stale() {
        let states = NodeStates::default();
        let now = Utc::now();
        states.record(observed(), now - TimeDelta::seconds(STATE_FRESH_SECS + 1));
        assert!(states.fresh("n1", now).is_none());
        states.record(observed(), now - TimeDelta::seconds(5));
        assert!(states.fresh("n1", now).is_some());
        assert!(states.fresh("n2", now).is_none());
    }

    #[test]
    fn claims_are_all_or_nothing_and_free_on_drop() {
        let locks = NodeLocks::default();
        let a = locks.claim(&["n1".into(), "n2".into()]).unwrap();
        assert_eq!(
            locks.claim(&["n3".into(), "n2".into()]).err(),
            Some("n2".into())
        );
        // n3 was not taken by the refused claim.
        drop(locks.claim(&["n3".into()]).unwrap());
        drop(a);
        assert!(locks.claim(&["n1".into(), "n2".into()]).is_ok());
    }
}
