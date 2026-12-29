//! A node's firewall as an agent that takes snapshots keeps it, for tests ([`crate::bus::fake::Agent::keep_firewall`]).

use std::collections::BTreeSet;

use chrono::Utc;
use orbit_proto::firewall::exposure::Access;
use orbit_proto::firewall::{
    Applied, Apply, FirewallRule, FirewallState, LiveRule, PolicyMode, Report, SNAPSHOT_PARAM,
    Snapshot,
};
use orbit_proto::state::NodeState;
use orbit_proto::{
    ActionError, FIREWALL_SNAPSHOT_CAPABILITY, FIREWALL_STRICT_CAPABILITY, action, rpc,
};
use serde::Deserialize as _;
use serde_json::{Value, json};

use crate::AppState;

/// What one node holds, and how it answers.
#[derive(Debug, Clone, Default)]
pub struct Node {
    /// The applied snapshot.
    pub held: Option<Snapshot>,
    /// The rules of a node that applied none yet.
    pub before: Vec<FirewallRule>,
    /// The code with which it refuses an added rule.
    pub refuses: Option<&'static str>,
    /// Its own policy already opens what an added rule asks for.
    pub protects: bool,
    /// It fails every snapshot with this code.
    pub fails: Option<&'static str>,
    /// It cannot read its table, so no one learns what it holds.
    pub unreadable: bool,
    /// Its agent is one from before snapshots: it names no revision, takes none, and holds the rules it was left.
    pub earlier: bool,
    /// What another Hub has it hold by the time the next snapshot arrives.
    pub overtaken_by: Option<Snapshot>,
    /// The ports it keeps for SSH beside 22.
    pub ssh_ports: Vec<u16>,
}

impl Node {
    pub fn applied(&self) -> Option<Applied> {
        self.held.as_ref().map(Snapshot::applied)
    }

    /// What it says about SSH.
    fn ssh(&self) -> BTreeSet<u16> {
        self.ssh_ports.iter().copied().chain([22]).collect()
    }

    /// The ids of the rules it holds.
    pub fn rules(&self) -> Vec<u64> {
        self.table().iter().map(|rule| rule.id).collect()
    }

    fn table(&self) -> &[FirewallRule] {
        self.held.as_ref().map_or(&self.before, |held| &held.rules)
    }

    /// Answers an order or call about the firewall; none for another kind.
    pub(crate) fn answer(
        &mut self,
        kind: &str,
        params: &Value,
    ) -> Option<Result<Value, ActionError>> {
        match kind {
            action::FIREWALL_APPLY => Some(
                Apply::deserialize(params)
                    .map_err(|error| ActionError::coded("firewall.input_invalid", error))
                    .and_then(|apply| self.apply(apply)),
            ),
            rpc::kind::FIREWALL_LIST => Some(self.list()),
            _ => {
                let snapshot = params.get(SNAPSHOT_PARAM)?;
                let snapshot = Snapshot::deserialize(snapshot).expect("a snapshot reads");
                self.apply(Apply {
                    snapshot,
                    adds: None,
                })
                .err()
                .map(Err)
            }
        }
    }

    fn apply(&mut self, Apply { snapshot, adds }: Apply) -> Result<Value, ActionError> {
        let refuse = |code: &str| Err(ActionError::coded(code, "refused by the test node"));
        let answer = |changed, rules: usize| json!({"table": "orbit_firewall", "changed": changed, "rules": rules});
        if self.earlier {
            return refuse("action.unknown");
        }
        if let Some(other) = self.overtaken_by.take() {
            self.held = Some(other);
        }
        if let Some(code) = self.fails {
            return refuse(code);
        }
        if let Some(held) = self.applied() {
            if held == snapshot.applied() {
                return Ok(answer(false, snapshot.rules.len()));
            }
            if held.revision == snapshot.revision {
                return refuse("firewall.revision_conflict");
            }
            if held.revision > snapshot.revision {
                return refuse("firewall.revision_stale");
            }
        }
        if adds.is_some() {
            if let Some(code) = self.refuses {
                return refuse(code);
            }
            if self.protects {
                let mut out = answer(false, self.table().len());
                out["protected"] = json!(true);
                return Ok(out);
            }
        }
        let rules = snapshot.rules.len();
        self.held = Some(snapshot);
        Ok(answer(true, rules))
    }

    fn list(&self) -> Result<Value, ActionError> {
        if self.unreadable {
            return Err(ActionError::coded("firewall.read_failed", "no table"));
        }
        let live = self
            .table()
            .iter()
            .flat_map(|rule| {
                let wire = json!(rule);
                let protocols = match wire["protocol"].as_str() {
                    Some("any") => vec!["tcp".to_owned(), "udp".to_owned()],
                    protocol => protocol.map(str::to_owned).into_iter().collect(),
                };
                protocols.into_iter().map(move |protocol| LiveRule {
                    action: wire["action"].as_str().unwrap_or_default().to_owned(),
                    protocol,
                    port: rule.port.clone(),
                    destination: "any".into(),
                    source_port: "any".into(),
                    source: rule.source.clone(),
                    direction: "in".into(),
                    in_interface: None,
                    out_interface: None,
                    family: None,
                    comment: rule.comment(),
                })
            })
            .collect();
        Ok(json!(Report {
            table: "orbit_firewall".into(),
            present: true,
            in_sync: true,
            rules: self.table().to_vec(),
            live,
            applied: self.applied().filter(|_| !self.earlier),
            ssh_ports: Some(self.ssh()),
        }))
    }
}

/// The agent of `node` says it takes snapshots, as its first report does.
pub fn announce(state: &AppState, node: &str) {
    state.node_states.record_known_roles(
        node,
        orbit_proto::state::KnownRoles {
            capabilities: vec![FIREWALL_SNAPSHOT_CAPABILITY.into()],
            ..Default::default()
        },
    );
}

/// The agent of `node` can also render strict access, and the Hub gives it that.
pub async fn announce_strict(state: &AppState, node: &str) {
    let capabilities = [FIREWALL_SNAPSHOT_CAPABILITY, FIREWALL_STRICT_CAPABILITY];
    state.node_states.record_known_roles(
        node,
        orbit_proto::state::KnownRoles {
            capabilities: capabilities.map(str::to_owned).into(),
            ..Default::default()
        },
    );
    crate::db::firewall::set_access(node, Access::Strict)
        .await
        .expect("the node is on record");
}

/// The state report `node` sends now: a healthy firewall with the snapshot the test agent keeps for it.
pub fn report(state: &AppState, node: &str) -> NodeState {
    let agent = state.bus.agent().expect("a fake agent");
    let (applied, ssh_ports) = agent.firewall(node, |firewall| {
        let applied = firewall.applied().filter(|_| !firewall.earlier);
        (applied, firewall.ssh())
    });
    let mut report: NodeState = serde_json::from_value(json!({
        "node": node, "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "",
    }))
    .expect("a node state reads");
    report.firewall = Some(FirewallState {
        mode: PolicyMode::Enforce,
        detected_mode: Some(PolicyMode::Enforce),
        transport_ports: Some(state.firewall_ports.transport()),
        in_sync: Some(true),
        unconfirmed: None,
        emergency_open: None,
        unsettled: Default::default(),
        revoking: false,
        boot: Some(orbit_proto::firewall::BootUnitState::Enabled.into()),
        wireguard_listen_port: None,
        applied,
        ssh_ports: Some(ssh_ports),
    });
    report
}
