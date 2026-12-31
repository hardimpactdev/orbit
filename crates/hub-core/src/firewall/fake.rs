//! A node's firewall as an agent that takes snapshots keeps it, for tests ([`crate::bus::fake::Agent::keep_firewall`]).

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::Utc;
use orbit_proto::firewall::exposure::Access;
use orbit_proto::firewall::switch::{Failure, NOT_STARTED, Phase, Progress, Retirement};
use orbit_proto::firewall::ufw::Preflight;
use orbit_proto::firewall::{
    Applied, Apply, Digest, FirewallRule, FirewallState, LiveRule, PolicyMode, Report, Retire,
    SNAPSHOT_PARAM, Snapshot, Unconfirmed, Verdict,
};
use orbit_proto::state::NodeState;
use orbit_proto::{
    ActionError, FIREWALL_ACCESS_CAPABILITY, FIREWALL_GRANTS_CAPABILITY,
    FIREWALL_SNAPSHOT_CAPABILITY, FIREWALL_STRICT_CAPABILITY, FIREWALL_UFW_RETIRE_CAPABILITY,
    action, rpc,
};
use serde::Deserialize as _;
use serde_json::{Value, json};

use crate::AppState;
use crate::db::{Operation, Status};
use crate::locks::{Claim, Key, ResourceKind};
use crate::operations::{self, JobError};

/// What one node holds, and how it answers.
#[derive(Debug, Clone, Default)]
pub struct Node {
    /// The applied snapshot.
    pub held: Option<Snapshot>,
    /// The rules of a node that applied none yet.
    pub before: Vec<FirewallRule>,
    /// The code with which it refuses an added rule.
    pub refuses: Option<&'static str>,
    /// An active `ufw` decides on it: it says so, and refuses every added allow.
    pub coexists: bool,
    /// Its own policy already opens what an added rule asks for.
    pub protects: bool,
    /// It fails every snapshot with this code.
    pub fails: Option<&'static str>,
    /// It fails every snapshot with strict access with this code, as one that lost the interface of a zone.
    pub fails_strict: Option<&'static str>,
    /// It cannot read its table, so no one learns what it holds.
    pub unreadable: bool,
    /// Its agent is one from before snapshots: it names no revision, takes none, and holds the rules it was left.
    pub earlier: bool,
    /// What another Hub has it hold by the time the next snapshot arrives.
    pub overtaken_by: Option<Snapshot>,
    /// The ports it keeps for SSH beside 22.
    pub ssh_ports: Vec<u16>,
    /// It says which access it confirmed, and what became of its last switch.
    pub tells_access: bool,
    /// The last switch it began.
    pub switch: Option<Progress>,
    /// It puts a switch back with this code and reason.
    pub reverts: Option<(&'static str, &'static str)>,
    /// It refuses a switch with this code before it begins.
    pub never_begins: Option<&'static str>,
    /// Another change has its turn whenever it is asked, or its table waits for the Hub.
    pub busy: bool,
    pub pending: bool,
    /// Where it stands with a changed table of its own, in its report and its answer alike. One that it put back leaves it at rest.
    pub unconfirmed: Option<Unconfirmed>,
    /// What it answers to a cancellation of an order it does not know. None knows no such call.
    pub cancels: Option<rpc::CancelOrderReply>,
    /// It retires `ufw`, and says which mode it confirmed and what became of the last retirement.
    pub retires: bool,
    /// The rules in its `ufw` that are not Orbit's.
    pub ufw_rules: Vec<String>,
    /// It fails to read them with this error.
    pub ufw_unreadable: Option<&'static str>,
    /// It answers with these, whatever its `ufw` has.
    pub ufw_answer: Option<Preflight>,
    /// The last retirement it began.
    pub retirement: Option<Retirement>,
    /// It undoes a retirement with this code and reason.
    pub undoes: Option<(&'static str, &'static str)>,
    /// It undoes a retirement and cannot bring `ufw` back, until somebody lets it ([`Node::restore_ufw`]).
    pub cannot_restore: bool,
    /// It refuses a retirement with this code before it writes anything down.
    pub refuses_retirement: Option<&'static str>,
    /// It keeps a retirement only once it was told of both answers of the Hub ([`Node::hears_the_hub`]).
    pub asks_the_hub: bool,
    /// The snapshot of a retirement that waits for an answer, and how many it had.
    pub attempt: Option<(Snapshot, u8)>,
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
            rpc::kind::FIREWALL_UFW_PREFLIGHT => Some(self.preflight()),
            action::FIREWALL_UFW_RETIRE => Some(
                Retire::deserialize(params)
                    .map_err(|error| ActionError::coded("firewall.input_invalid", error))
                    .and_then(|order| self.retire(order)),
            ),
            <rpc::CancelOrder as rpc::Call>::KIND => self.cancels.map(|reply| Ok(json!(reply))),
            _ => {
                let snapshot = params.get(SNAPSHOT_PARAM)?;
                let snapshot = Snapshot::deserialize(snapshot).expect("a snapshot reads");
                self.apply(Apply {
                    snapshot,
                    adds: None,
                    switch: None,
                })
                .err()
                .map(Err)
            }
        }
    }

    /// The access of the snapshot it holds.
    pub fn access(&self) -> Access {
        let held = self.held.as_ref();
        held.and_then(|held| held.access).unwrap_or_default()
    }

    fn apply(&mut self, apply: Apply) -> Result<Value, ActionError> {
        let Some(order) = apply.switch.clone() else {
            return self.take(apply);
        };
        if !self.tells_access {
            let error = "an agent from before the member refuses it";
            return Err(ActionError::coded("firewall.input_invalid", error));
        }
        if let Some(code) = self.never_begins {
            let error = ActionError::coded(code, "refused by the test node");
            return Err(error.with_details(json!({ NOT_STARTED: true })));
        }
        let (candidate, access) = (apply.snapshot.applied(), apply.snapshot.access);
        let ended = match self.reverts {
            Some((code, reason)) => Err(ActionError::coded(code, reason)),
            None => self.take(apply),
        };
        self.switch = Some(Progress {
            order,
            candidate,
            access: access.unwrap_or_default(),
            phase: match ended {
                Ok(_) => Phase::Confirmed,
                Err(_) => Phase::Reverted,
            },
            failure: ended.as_ref().err().map(|error| Failure {
                code: error.code().to_owned(),
                reason: error.message().to_owned(),
            }),
        });
        ended
    }

    fn unowned(&self) -> Digest {
        Digest::of(self.ufw_rules.join("\n").as_bytes())
    }

    fn preflight(&self) -> Result<Value, ActionError> {
        if let Some(error) = self.ufw_unreadable {
            return Err(ActionError::from(error.to_owned()));
        }
        if !self.coexists {
            return Err(ActionError::coded("firewall.ufw_inactive", "ufw is off"));
        }
        let read = || Preflight {
            rules: self.ufw_rules.clone(),
            ufw_rules_sha256: self.unowned(),
        };
        Ok(json!(self.ufw_answer.clone().unwrap_or_else(read)))
    }

    fn retire(&mut self, order: Retire) -> Result<Value, ActionError> {
        if let Some(code) = self.refuses_retirement {
            return Err(ActionError::coded(code, "refused by the test node"));
        }
        let candidate = order.snapshot.applied();
        let refused = if !self.coexists {
            Some(("firewall.coexist_required", "ufw does not decide"))
        } else if self.unowned() != order.ufw_rules_sha256 {
            Some(("firewall.ufw_rules_changed", "other rules"))
        } else {
            self.undoes
        };
        let new = order.snapshot.rules.iter().map(|rule| rule.id);
        let new: BTreeSet<u64> = new.filter(|id| !self.rules().contains(id)).collect();
        if new != order.allows {
            let error = "the order does not name what is new in it";
            return Err(ActionError::coded("firewall.input_invalid", error));
        }
        let mut told = Retirement {
            order: order.order,
            candidate,
            phase: Phase::Confirmed,
            failure: None,
        };
        if self.cannot_restore {
            told.phase = Phase::Pending;
            self.pending = true;
        } else if refused.is_some() {
            told.phase = Phase::Reverted;
        } else if self.asks_the_hub {
            told.phase = Phase::Pending;
            self.pending = true;
            self.attempt = Some((order.snapshot, 0));
            self.retirement = Some(told);
            // It answers the order in the end only, so nobody gets to read this.
            return Err(ActionError::coded("firewall.busy", "it waits for the Hub"));
        } else {
            self.held = Some(order.snapshot);
            self.coexists = false;
        }
        let failure = if self.cannot_restore {
            Some(("firewall.ufw_restore_failed", "ufw does not start"))
        } else {
            refused
        };
        told.failure = failure.map(|(code, reason)| Failure {
            code: code.into(),
            reason: format!("{code}: {reason}"),
        });
        self.retirement = Some(told.clone());
        match told.failure.clone() {
            None => Ok(json!(told)),
            Some(Failure { code, reason }) => {
                let error = ActionError::from_parts(reason, Some(code), None);
                Err(error.with_details(json!({ "retirement": told })))
            }
        }
    }

    /// The snapshot that it asks the Hub to confirm now, and how many answers it had for it.
    pub fn asks_for(&self) -> Option<(Applied, u8)> {
        let attempt = self.attempt.as_ref();
        attempt.map(|(snapshot, answers)| (snapshot.applied(), *answers))
    }

    /// The Hub confirmed what it asked for. After the first answer it switches `ufw` off and asks again, after the second one it keeps
    /// the retirement.
    pub fn hears_the_hub(&mut self) {
        let (snapshot, answers) = self.attempt.take().expect("it asks the Hub");
        if answers == 0 {
            self.attempt = Some((snapshot, 1));
            return;
        }
        self.held = Some(snapshot);
        self.coexists = false;
        self.pending = false;
        self.retirement.as_mut().expect("it retires ufw").phase = Phase::Confirmed;
    }

    /// Lets a retirement that it could not undo end: `ufw` is back.
    pub fn restore_ufw(&mut self) {
        self.cannot_restore = false;
        self.pending = false;
        let told = self.retirement.as_mut().expect("a retirement began");
        told.phase = Phase::Reverted;
        told.failure = Some(Failure {
            code: "firewall.unconfirmed".into(),
            reason: "firewall.unconfirmed: the Hub did not answer".into(),
        });
    }

    fn mode(&self) -> PolicyMode {
        if self.coexists {
            PolicyMode::Coexist
        } else {
            PolicyMode::Enforce
        }
    }

    fn take(&mut self, Apply { snapshot, adds, .. }: Apply) -> Result<Value, ActionError> {
        let refuse = |code: &str| Err(ActionError::coded(code, "refused by the test node"));
        let answer = |changed, rules: usize| json!({"table": "orbit_firewall", "changed": changed, "rules": rules});
        if self.earlier {
            return refuse("action.unknown");
        }
        if let Some(other) = self.overtaken_by.take() {
            self.held = Some(other);
        }
        let strict = snapshot.access == Some(Access::Strict);
        if let Some(code) = self.fails.or(self.fails_strict.filter(|_| strict)) {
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
        if let Some(id) = adds {
            let added = snapshot.rules.iter().find(|rule| rule.id == id);
            if self.coexists && added.is_some_and(|rule| rule.action == Verdict::Allow) {
                return refuse("firewall.allow_unavailable");
            }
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
            mode: self.retires.then(|| self.mode()),
            access: self.tells_access.then(|| self.access()),
            switch: self.switch.clone(),
            retirement: self.retirement.clone(),
            unconfirmed: self.unconfirmed,
            pending: self.pending,
            busy: self.busy,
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

/// The agent of `node` can be switched between legacy and strict access, and has the one that it confirmed.
pub fn announce_access(state: &AppState, node: &str) {
    let capabilities = [
        FIREWALL_SNAPSHOT_CAPABILITY,
        FIREWALL_STRICT_CAPABILITY,
        FIREWALL_ACCESS_CAPABILITY,
        FIREWALL_GRANTS_CAPABILITY,
    ];
    state.node_states.record_known_roles(
        node,
        orbit_proto::state::KnownRoles {
            capabilities: capabilities.map(str::to_owned).into(),
            ..Default::default()
        },
    );
}

/// `node`, whose firewall the test agent keeps, is a shared host whose agent can retire `ufw`, settled on what the Hub wants. It has
/// reported that.
pub async fn make_retirable(state: &AppState, node: &str) {
    let agent = state.bus.agent().expect("a fake agent");
    agent.firewall(node, |firewall| {
        firewall.coexists = true;
        firewall.retires = true;
    });
    make_switchable(state, node).await;
    let mut known = state.node_states.known_roles(node);
    known
        .capabilities
        .push(FIREWALL_UFW_RETIRE_CAPABILITY.into());
    state.node_states.record_known_roles(node, known);
    state.node_states.record(report(state, node), Utc::now());
}

/// The state report `node` sends now: a healthy firewall with the snapshot the test agent keeps for it.
pub fn report(state: &AppState, node: &str) -> NodeState {
    let agent = state.bus.agent().expect("a fake agent");
    let unconfirmed = agent.firewall(node, |firewall| firewall.unconfirmed);
    let mode = agent.firewall(node, |firewall| firewall.mode());
    let retirement = agent.firewall(node, |firewall| firewall.retirement.clone());
    let (applied, ssh_ports, access, switch) = agent.firewall(node, |firewall| {
        let applied = firewall.applied().filter(|_| !firewall.earlier);
        let access = firewall.tells_access.then(|| firewall.access());
        (applied, firewall.ssh(), access, firewall.switch.clone())
    });
    let mut report: NodeState = serde_json::from_value(json!({
        "node": node, "observed_at": Utc::now(), "roles": {}, "tools": {}, "settings": "",
    }))
    .expect("a node state reads");
    report.firewall = Some(FirewallState {
        mode,
        detected_mode: Some(mode),
        transport_ports: Some(state.firewall_ports.transport()),
        in_sync: Some(true),
        unconfirmed,
        emergency_open: None,
        unsettled: Default::default(),
        revoking: false,
        boot: (mode == PolicyMode::Enforce)
            .then(|| orbit_proto::firewall::BootUnitState::Enabled.into()),
        access,
        switch,
        retirement,
        wireguard_listen_port: None,
        applied,
        ssh_ports: Some(ssh_ports),
    });
    report
}

/// `node`, whose firewall the test agent keeps, can be switched and settled on what the Hub wants.
pub async fn make_switchable(state: &AppState, node: &str) {
    let agent = state.bus.agent().expect("a fake agent");
    agent.firewall(node, |firewall| firewall.tells_access = true);
    announce_access(state, node);
    super::snapshot::deliver(state, node)
        .await
        .expect("the node takes its snapshot");
}

/// Asks for `access` to `node`, which reports what it holds first, and waits until the switch is on record. None when the node has that
/// access already.
///
/// # Errors
///
/// Why the switch did not begin, whether the request or its queued Operation says so.
pub async fn switch(
    state: &AppState,
    node: &str,
    access: Access,
) -> Result<Option<Operation>, JobError> {
    state.node_states.record(report(state, node), Utc::now());
    begin(state, node, access).await
}

/// [`switch`] of a node that reports nothing first.
///
/// # Errors
///
/// As [`switch`].
pub async fn begin(
    state: &AppState,
    node: &str,
    access: Access,
) -> Result<Option<Operation>, JobError> {
    let record = crate::db::get_node(node).await.expect("the nodes read");
    let record = record.expect("the node is on record");
    let started = super::snapshot::switch::start(state, &record, access).await?;
    loop {
        let now = crate::db::get_operation(started.id).await;
        let now = now.expect("the Operations read").expect("the switch");
        match now.status {
            Status::Queued => tokio::time::sleep(Duration::from_millis(1)).await,
            Status::Running => return Ok(Some(now)),
            Status::Succeeded => {
                let changed = now.result.as_ref().is_some_and(|r| r["changed"] == true);
                return Ok(changed.then_some(now));
            }
            // Only a switch that began says which access the node kept.
            _ if now
                .result
                .as_ref()
                .is_some_and(|r| !r["requested"].is_null()) =>
            {
                return Ok(Some(now));
            }
            _ => {
                let error = now.error.unwrap_or_default();
                return Err(JobError::from_parts(error, now.error_code, None));
            }
        }
    }
}

/// A switch to strict access that somebody asked for while another sender has its turn on the node's firewall. Only its queued
/// Operation is on record yet.
pub struct Queued {
    turn: Option<Claim>,
    started: tokio::task::JoinHandle<Result<Option<Operation>, JobError>>,
}

/// Asks for strict access to `node`, and holds the switch up before it begins.
pub async fn queue_strict(state: &AppState, node: &str) -> Queued {
    let key = Key::new(ResourceKind::FirewallSend, node);
    let turn = state.locks.claim([key], None).await.expect("its turn");
    Queued {
        turn: Some(turn),
        ..ask_for_strict(state, node).await
    }
}

/// Asks for strict access to `node`. Answers once the switch is announced, whatever it waits for then.
pub async fn ask_for_strict(state: &AppState, node: &str) -> Queued {
    let before = state.locks.strict_switches();
    let (hub, name) = (state.clone(), node.to_owned());
    let started = laravel::task::spawn(async move { switch(&hub, &name, Access::Strict).await });
    while state.locks.strict_switches() == before {
        assert!(
            !started.is_finished(),
            "the switch was never announced: {:?}",
            started.await
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    Queued {
        turn: None,
        started,
    }
}

impl Queued {
    /// Lets the switch go on and waits for its end.
    pub async fn ends(self, state: &AppState) -> Operation {
        drop(self.turn);
        let started = self.started.await.expect("the switch did not panic");
        let operation = started.expect("the switch began").expect("a switch");
        let ended = operations::wait_settled(state, operation.id, Duration::from_secs(20)).await;
        ended.expect("the switch ended")
    }

    /// Lets the switch go on, and answers why it did not begin.
    pub async fn refused(self) -> JobError {
        drop(self.turn);
        let started = self.started.await.expect("the switch did not panic");
        started.expect_err("the switch did not begin")
    }

    /// Whether it is on record, or came to nothing.
    pub fn began(&self) -> bool {
        self.started.is_finished()
    }
}

/// Waits until `count` running Operations are on record as waiting, or having waited, for a switch to strict access.
pub async fn until_waiting(count: i64) {
    for _ in 0..2000 {
        let waiting = crate::db::sql(
            "SELECT COUNT(DISTINCT s.operation) FROM operation_steps s JOIN operations o ON o.id = s.operation
             WHERE o.finished_at IS NULL AND s.step LIKE 'firewall.awaited.%'",
        );
        let waiting = waiting.expect("a query").scalar::<i64>().await;
        if waiting.expect("the steps read") == Some(count) {
            // Whatever one of them did wrongly before its wait would be sent by now.
            tokio::time::sleep(Duration::from_millis(50)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("fewer or more Operations than {count} wait for a switch");
}
