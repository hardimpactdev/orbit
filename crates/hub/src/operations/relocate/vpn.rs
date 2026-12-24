//! The `vpn` playbook: moves the WireGuard hub from its source to the target with no moment where two hubs are
//! `active`, and leaves the private DNS, `gateway.orbit` and the NATS broker where they are.
//!
//! `vpn` is protected from generic mutation ([`orbit_proto::IMMUTABLE_ROLES`]); this relocation is the one way to move
//! it ([`Playbook::overrides_immutability`]). Admission fixes the whole plan in the Operation's input: the target's own
//! WireGuard address becomes the hub's, and every managed peer, the source among them at its old hub address, becomes
//! a peer of the target. A VPN with imported peers (`vpn_peers`) is refused as `vpn.imported_peers_present`, and one
//! whose hub serves a keyed Node without a managed Linux Technician (an operator Mac or Conn device) as
//! `vpn.unmanaged_peers_present`: Orbit cannot restage configurations it does not manage.
//!
//! Before the cutover, in order:
//! 1. Stage (`hub_switch.prepare`, one deadline): the target passively with the new hub, then the source and every
//!    peer with the new hub's endpoint and key, each keeping its NATS broker. Any participant that cannot stage, or
//!    that answers another broker or hub key, refuses the move before anything changed.
//! 2. Fence the source's listener (`vpn.hub_fence`), which leaves its private DNS as it is.
//! 3. Switch (`hub_switch.execute`): the target becomes the hub, then the source and every peer re-point.
//! 4. Verify: a fresh order reaches every participant after its switch, and the new hub has a handshake with traffic
//!    from every peer on its new interface (`vpn.hub_handshakes`).
//!
//! The cutover then commits, in one transaction, the hub settings (address, endpoint, hub node), the source's
//! `removing` and the target's `active` role and cleared convergence digests, and checks that no more than one node
//! holds `vpn` `active`. A failure before it rolls every staged switch back (a fenced hub never comes back) and never
//! sends `role.remove`, which would take the target's own tunnel or the source's DNS.
//!
//! After the cutover the target records the role (`role.add`), every participant confirms its switch, the source
//! retires its hub (`vpn.hub_retire`, DNS untouched) and its `vpn` row goes. A failure there fails the Operation with
//! the target holding `vpn`; a new request for the same nodes continues from the source's retirement. The `dns` role
//! and its resolver stay on the source, and node removal keeps refusing it while it holds them.

use std::net::Ipv4Addr;

use chrono::{DateTime, Duration, Utc};
use futures::future::BoxFuture;
use orbit_proto::{
    action,
    hub_switch::{
        HubEndpoints, HubRetirement, HubSwitchPrepare, HubSwitchStep, WireGuardHubPeer,
        WireGuardHubPlan,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{Admission, Movement, Playbook, REMOVED, busy};
use crate::{
    api::{ApiError, ApiResult},
    db::{self, vpn as store},
    locks::{Claim, Key, ResourceKind},
    operations::{JobError, JobResult, db_err, install_role, load_step, record_step, send_step},
};

pub(super) struct Vpn;

/// The step id every staged switch of a relocation carries, on each participant.
const SWITCH_STEP: &str = "relocate-vpn";
/// How long a staged switch stays authorized without confirmation.
const SWITCH_WINDOW_MINUTES: i64 = 30;
/// Recorded with the deadline before the first participant stages.
const DEADLINE: &str = "vpn.deadline";
/// Recorded once every participant staged.
const STAGED: &str = "vpn.staged";
/// Recorded once the source's listener is fenced: from here on a rollback cannot bring the old hub back.
const FENCED: &str = "vpn.fenced";
/// Recorded with the time every participant switched.
const SWITCHED: &str = "vpn.switched";
/// Recorded once the post-cutover confirmations ran.
const CONFIRMED: &str = "vpn.confirmed";
/// How often the new hub's handshakes are read before the move fails.
const HANDSHAKE_ATTEMPTS: u32 = 12;
/// The wait between two reads of the new hub's handshakes.
#[cfg(not(test))]
const HANDSHAKE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
#[cfg(test)]
const HANDSHAKE_WAIT: std::time::Duration = std::time::Duration::from_millis(5);
/// How far the new hub's clock may run behind the Gateway's for a handshake to count as fresh.
const CLOCK_SKEW_SECONDS: i64 = 120;

/// One node the relocation re-points, with the address and key it keeps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Participant {
    name: String,
    public_key: String,
    address: Ipv4Addr,
}

/// The whole move, fixed at admission in the Operation's `vpn` input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Plan {
    /// The Operation every staged switch is bound to: the one that staged them, which a continuation finishes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    switch_operation: Option<Uuid>,
    /// The target's own address with the VPN prefix: the new hub's address.
    hub_address: String,
    listen_port: u16,
    /// `host:port` the peers reach the new hub at.
    endpoint: String,
    /// The target's WireGuard key, which becomes the hub's.
    hub_key: String,
    /// The broker every participant keeps.
    nats_url: String,
    /// The source, which becomes a peer at its old hub address.
    source: Participant,
    /// Every other managed peer.
    peers: Vec<Participant>,
}

impl Plan {
    fn of(m: &Movement) -> Result<Self, JobError> {
        serde_json::from_value(m.input["vpn"].clone())
            .map_err(|_| JobError::coded("vpn.plan_invalid", "The relocation has no VPN plan."))
    }

    fn switch_operation(&self, m: &Movement) -> Uuid {
        self.switch_operation.unwrap_or(m.id)
    }

    fn step(&self, m: &Movement) -> HubSwitchStep {
        HubSwitchStep {
            operation_id: self.switch_operation(m),
            step_id: SWITCH_STEP.into(),
        }
    }

    /// The source and every peer: the nodes that re-point to the new hub.
    fn movers(&self) -> impl Iterator<Item = &Participant> {
        std::iter::once(&self.source).chain(&self.peers)
    }

    /// Every node with a staged switch: the target first, then the movers.
    fn participants<'a>(&'a self, target: &'a str) -> Vec<&'a str> {
        std::iter::once(target)
            .chain(self.movers().map(|p| p.name.as_str()))
            .collect()
    }

    fn hub_plan(&self) -> WireGuardHubPlan {
        WireGuardHubPlan {
            address: self.hub_address.clone(),
            listen_port: self.listen_port,
            peers: self
                .movers()
                .map(|p| WireGuardHubPeer {
                    name: p.name.clone(),
                    public_key: p.public_key.clone(),
                    address: p.address,
                })
                .collect(),
        }
    }

    fn prepare(&self, m: &Movement, node: &str, deadline: DateTime<Utc>) -> HubSwitchPrepare {
        let step = self.step(m);
        let becomes_hub = node == m.to;
        HubSwitchPrepare {
            operation_id: step.operation_id,
            step_id: step.step_id,
            destination: HubEndpoints {
                nats_url: self.nats_url.clone(),
                vpn_hub_endpoint: (!becomes_hub).then(|| self.endpoint.clone()),
                vpn_hub_public_key: (!becomes_hub).then(|| self.hub_key.clone()),
            },
            deadline,
            wireguard_hub: becomes_hub.then(|| self.hub_plan()),
        }
    }
}

impl Playbook for Vpn {
    fn role(&self) -> &'static str {
        "vpn"
    }

    fn continues(&self) -> bool {
        true
    }

    fn overrides_immutability(&self) -> bool {
        true
    }

    /// The target becomes the hub through its staged switch; `role.add` only records the role after the cutover, and
    /// no rollback sends `role.remove`.
    fn installs_role(&self) -> bool {
        false
    }

    fn exclusive(&self) -> bool {
        true
    }

    fn admit<'a>(
        &'a self,
        admission: Admission<'a>,
    ) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(admit(admission))
    }

    /// Every VPN send waits while the hub moves: the hub input, the peer policy and each participant's peer input.
    fn claim<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, Result<Option<Claim>, JobError>> {
        Box::pin(async move {
            let plan = Plan::of(m)?;
            let keys = ["hub".to_owned(), "policy".to_owned()]
                .into_iter()
                .chain(
                    plan.participants(&m.to)
                        .into_iter()
                        .map(|n| format!("peer/{n}")),
                )
                .map(|name| Key::new(ResourceKind::VpnSend, name))
                .collect::<Vec<_>>();
            let claim = m
                .state
                .locks
                .claim(keys, None)
                .await
                .expect("an untimed VPN claim waits until free");
            Ok(Some(claim))
        })
    }

    fn transfer<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(stage(m))
    }

    fn verify<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(switch(m))
    }

    fn cutover<'a>(
        &'a self,
        m: &'a Movement,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, laravel::Result<()>> {
        Box::pin(swap(m, now))
    }

    fn retire<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(retire(m))
    }

    fn rollback<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(rollback(m))
    }
}

fn refused(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::conflict(code, message.into())
}

/// `host:port` of `node`'s WireGuard listener, as the hub's own endpoint is made.
fn endpoint_of(host: &str, port: u16) -> String {
    if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn participant(node: &db::Node, address: Option<Ipv4Addr>) -> ApiResult<Participant> {
    let missing = || {
        refused(
            "vpn.peer_unavailable",
            format!(
                "Node {} has no WireGuard key or address to move to the new hub.",
                node.name
            ),
        )
    };
    let address = match address {
        Some(address) => address,
        None => node
            .wireguard_ip
            .as_deref()
            .and_then(|a| a.parse().ok())
            .ok_or_else(missing)?,
    };
    Ok(Participant {
        name: node.name.clone(),
        public_key: node.wireguard_public_key.clone().ok_or_else(missing)?,
        address,
    })
}

async fn admit(a: Admission<'_>) -> ApiResult<Map<String, Value>> {
    let continuing = a
        .target
        .roles
        .iter()
        .any(|r| r.role == "vpn" && r.status == "active");
    let plan = if continuing {
        continued_plan(&a).await?
    } else {
        new_plan(&a, Check::Admission).await?
    };
    Ok(Map::from_iter([(
        "vpn".to_owned(),
        serde_json::to_value(plan).expect("a plan serializes"),
    )]))
}

/// A continuation finishes the switches the failed relocation staged: its plan, bound to its Operation.
async fn continued_plan(a: &Admission<'_>) -> ApiResult<Plan> {
    let last = db::last_role_relocation(&a.source.name, &a.target.name, "vpn")
        .await?
        .ok_or_else(busy)?;
    let mut plan: Plan = serde_json::from_value(last.input["vpn"].clone()).map_err(|_| {
        refused(
            "vpn.plan_invalid",
            "The relocation it continues has no VPN plan.",
        )
    })?;
    plan.switch_operation.get_or_insert(last.id);
    let settings = store::settings().await?;
    if store::active_hubs().await? != 1
        || settings.and_then(|s| s.hub_node).as_deref() != Some(a.target.name.as_str())
    {
        return Err(refused(
            "vpn.hub_ambiguous",
            "The VPN does not name the target as its one active hub.",
        ));
    }
    Ok(plan)
}

/// Where the plan is checked: at the request, or again by the job once it owns both nodes and every VPN send.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Check {
    Admission,
    /// The job holds the VPN send claim itself, so only a running `vpn.converge` counts as another VPN change.
    Job,
}

async fn new_plan(a: &Admission<'_>, check: Check) -> ApiResult<Plan> {
    let (source, target) = (a.source, a.target);
    let Some(settings) = store::settings().await? else {
        return Err(refused(
            "vpn.hub_missing",
            "Configure a VPN before moving its hub.",
        ));
    };
    if settings.converged_at.is_none() {
        return Err(refused(
            "vpn.hub_missing",
            "Converge the VPN before moving its hub.",
        ));
    }
    // The one source `db::vpn::active_hub` and the VPN send path read: a unique active `vpn`, the settings' hub.
    if store::active_hubs().await? != 1
        || store::active_hub().await?.as_deref() != Some(source.name.as_str())
        || settings
            .hub_node
            .as_deref()
            .is_some_and(|hub| hub != source.name)
    {
        return Err(refused(
            "vpn.hub_ambiguous",
            "The source is not the VPN's one active hub.",
        ));
    }
    if !store::peers().await?.is_empty() {
        return Err(refused(
            "vpn.imported_peers_present",
            "The VPN has imported peers that are no Orbit node; Orbit cannot restage their configuration. Remove them first.",
        ));
    }
    let locks = &a.state.locks;
    if (check == Check::Admission
        && ["hub", "policy"]
            .iter()
            .any(|name| locks.held(&Key::new(ResourceKind::VpnSend, *name))))
        || vpn_converge_running().await?
        || dns_relocation_running().await?
    {
        return Err(refused(
            "operation.target_busy",
            "A VPN change is running; move the hub after it.",
        ));
    }
    let hub_address: crate::vpn::HubAddress = settings.address.parse().map_err(|()| {
        refused(
            "vpn.hub_address_invalid",
            "The stored hub address is invalid.",
        )
    })?;
    if source.wireguard_ip.as_deref() != Some(hub_address.address.to_string().as_str()) {
        return Err(refused(
            "vpn.hub_address_mismatch",
            "The configured hub address differs from the hub Node's address.",
        ));
    }
    for node in [source, target] {
        if !a.state.presence.is_online(&node.name) {
            return Err(refused(
                "node.offline",
                format!("Node {} is offline.", node.name),
            ));
        }
    }
    let target_address = target
        .wireguard_ip
        .as_deref()
        .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
        .filter(|ip| {
            hub_address.subnet.contains(ip)
                && *ip != hub_address.address
                && *ip != hub_address.subnet.network()
                && *ip != hub_address.subnet.broadcast()
        })
        .ok_or_else(|| {
            ApiError::validation(
                "node",
                "The target needs a WireGuard address in the VPN subnet.",
            )
        })?;
    let hub_key = target
        .wireguard_public_key
        .clone()
        .ok_or_else(|| ApiError::validation("node", "The target has no WireGuard key yet."))?;
    let endpoint = endpoint_of(&target.host, settings.listen_port);
    let nats_url = a.state.broker.agent_url().to_owned();
    // The broker stays: it must be a URL every participant accepts as its switch destination.
    HubEndpoints {
        nats_url: nats_url.clone(),
        vpn_hub_endpoint: Some(endpoint.clone()),
        vpn_hub_public_key: Some(hub_key.clone()),
    }
    .validate()
    .map_err(|_| {
        refused(
            "vpn.endpoint_unreachable",
            format!("Peers cannot reach the target at {endpoint}."),
        )
    })?;

    let removing = store::removing_nodes().await?;
    let mut peers = Vec::new();
    let mut unmanaged = Vec::new();
    for node in db::list_nodes(None, usize::MAX >> 1).await? {
        if node.name == source.name || node.name == target.name || removing.contains(&node.name) {
            continue;
        }
        if !node.agent || node.platform != "linux" || a.state.is_serving_node(&node.name) {
            // The hub serves every keyed Node as a peer (`vpn::desired`), also an operator device such as a Mac or a
            // Conn device. Orbit runs no Technician there, so it cannot restage its config, as with imported peers.
            if node.wireguard_public_key.is_some() && node.wireguard_ip.is_some() {
                unmanaged.push(node.name);
            }
            continue;
        }
        if !a.state.presence.is_online(&node.name) {
            return Err(refused(
                "vpn.peer_unavailable",
                format!(
                    "Peer {} is offline; every peer stages its switch before the hub moves.",
                    node.name
                ),
            ));
        }
        let peer = participant(&node, None)?;
        if !hub_address.subnet.contains(&peer.address) {
            return Err(refused(
                "vpn.peer_unavailable",
                format!("Peer {} is outside the VPN subnet.", node.name),
            ));
        }
        check_version(target, &node)?;
        peers.push(peer);
    }
    if !unmanaged.is_empty() {
        return Err(refused(
            "vpn.unmanaged_peers_present",
            format!(
                "Hub peers {} run no Orbit Technician; Orbit cannot restage their WireGuard configuration. Remove their WireGuard key or the Nodes first.",
                unmanaged.join(", ")
            ),
        ));
    }
    check_version(target, source)?;
    Ok(Plan {
        switch_operation: None,
        hub_address: format!("{target_address}/{}", hub_address.subnet.prefix_len()),
        listen_port: settings.listen_port,
        endpoint,
        hub_key,
        nats_url,
        source: participant(source, Some(hub_address.address))?,
        peers,
    })
}

/// Every participant runs the target's Technician version: each one carries out the staged switch the same way.
fn check_version(target: &db::Node, node: &db::Node) -> ApiResult<()> {
    match (&target.version, &node.version) {
        (Some(want), Some(have)) if want == have => Ok(()),
        _ => Err(refused(
            "vpn.technician_incompatible",
            format!(
                "Node {} runs Technician {} and the target {}; update them to one version first.",
                node.name,
                node.version.as_deref().unwrap_or("unknown"),
                target.version.as_deref().unwrap_or("unknown"),
            ),
        )),
    }
}

async fn vpn_converge_running() -> db::Result<bool> {
    let running = db::list_operations(
        &db::OperationFilter {
            kind: Some(crate::vpn::KIND),
            status: Some(db::Status::Running),
            ..Default::default()
        },
        1,
    )
    .await?;
    Ok(!running.is_empty())
}

/// Whether a `dns` relocation is queued or running: its resolver convergence sends every peer's input, so the hub
/// moves after it.
async fn dns_relocation_running() -> db::Result<bool> {
    Ok(db::sql(
        "SELECT COUNT(*) FROM operations WHERE kind = ?1 AND status IN ('queued', 'running')
           AND json_extract(params, '$.role') = 'dns'",
    )?
    .bind(super::KIND)
    .scalar::<i64>()
    .await?
    .unwrap_or(0)
        > 0)
}

fn step_for(prefix: &str, node: &str) -> String {
    format!("{prefix}-{node}")
}

/// Checks the admitted plan again before anything is staged. A relocation may wait `queued` behind another owner of
/// either node, and VPN changes go on meanwhile: a Node or an imported peer may join the hub, another node may take
/// `vpn`, or a converge may start. Every admission check runs again, now that the job owns both nodes and every VPN
/// send, and the managed peers must be the ones the plan stages: a stale plan would leave a peer on the retired hub.
async fn recheck(m: &Movement, plan: &Plan) -> Result<(), JobError> {
    let node = async |name: &str| {
        db::get_node(name)
            .await
            .map_err(db_err)?
            .ok_or_else(|| JobError::coded("node.not_found", format_args!("node {name} not found")))
    };
    let (source, target) = (node(&m.from).await?, node(&m.to).await?);
    let admission = Admission {
        state: &m.state,
        source: &source,
        target: &target,
    };
    let fresh = new_plan(&admission, Check::Job)
        .await
        .map_err(|refusal| JobError::coded(refusal.code, refusal.message))?;
    let admitted = Plan {
        switch_operation: None,
        ..plan.clone()
    };
    if fresh == admitted {
        return Ok(());
    }
    let names = |p: &Plan| -> std::collections::BTreeSet<String> {
        p.movers().map(|p| p.name.clone()).collect()
    };
    let (now, then) = (names(&fresh), names(&admitted));
    let joined: Vec<_> = now.difference(&then).cloned().collect();
    let left: Vec<_> = then.difference(&now).cloned().collect();
    Err(JobError::coded(
        "vpn.plan_stale",
        format_args!(
            "the VPN changed while the relocation waited (joined: [{}], left: [{}]); send the request again",
            joined.join(", "),
            left.join(", ")
        ),
    ))
}

/// Stages every participant: the target passively first, then the source and each peer. Nothing changes on any node.
async fn stage(m: &Movement) -> JobResult {
    let plan = Plan::of(m)?;
    if let Some(done) = load_step(STAGED).await? {
        return Ok(done);
    }
    if load_step(DEADLINE).await?.is_none() {
        recheck(m, &plan).await?;
    }
    let deadline = match load_step(DEADLINE).await? {
        Some(done) => serde_json::from_value(done["deadline"].clone())
            .map_err(|_| "invalid recorded VPN switch deadline")?,
        None => {
            let deadline = Utc::now() + Duration::minutes(SWITCH_WINDOW_MINUTES);
            record_step(DEADLINE, &json!({"deadline": deadline})).await?;
            deadline
        }
    };
    let mut staged = Map::new();
    for node in plan.participants(&m.to) {
        let prepare = plan.prepare(m, node, deadline);
        let out = send_step(
            &m.state,
            node,
            action::HUB_SWITCH_PREPARE,
            &step_for("stage", node),
            serde_json::to_value(&prepare).expect("a prepare serializes"),
        )
        .await
        .map_err(|e| {
            e.map_message(|text| format!("node {node} cannot stage the hub switch: {text}"))
        })?;
        if out["nats_url"].as_str() != Some(plan.nats_url.as_str()) {
            return Err(JobError::coded(
                "vpn.broker_mismatch",
                format_args!(
                    "node {node} dials another NATS broker than {}; the hub move keeps the broker",
                    plan.nats_url
                ),
            ));
        }
        if node == m.to && out["wireguard"]["public_key"].as_str() != Some(plan.hub_key.as_str()) {
            return Err(JobError::coded(
                "vpn.hub_key_mismatch",
                "The target's WireGuard key differs from the one the peers would trust.",
            ));
        }
        staged.insert(node.to_owned(), json!({"phase": out["phase"]}));
    }
    let done = json!({"deadline": deadline, "staged": staged});
    record_step(STAGED, &done).await?;
    Ok(done)
}

/// Fences the source's listener, switches every participant, and proves the new hub carries the VPN.
async fn switch(m: &Movement) -> JobResult {
    let plan = Plan::of(m)?;
    let order = HubRetirement {
        operation_id: plan.switch_operation(m),
        step_id: SWITCH_STEP.into(),
    };
    let order = serde_json::to_value(&order).expect("a retirement serializes");
    if load_step(FENCED).await?.is_none() {
        let out = send_step(
            &m.state,
            &m.from,
            action::VPN_HUB_FENCE,
            "fence-hub",
            order.clone(),
        )
        .await?;
        record_step(FENCED, &out).await?;
    }
    let step = serde_json::to_value(plan.step(m)).expect("a step serializes");
    let switched_at = match load_step(SWITCHED).await? {
        Some(done) => done["at"].as_i64().unwrap_or_default(),
        None => {
            for node in plan.participants(&m.to) {
                send_step(
                    &m.state,
                    node,
                    action::HUB_SWITCH_EXECUTE,
                    &step_for("switch", node),
                    step.clone(),
                )
                .await
                .map_err(|e| e.map_message(|text| format!("node {node} did not switch: {text}")))?;
            }
            let at = Utc::now().timestamp();
            record_step(SWITCHED, &json!({"at": at})).await?;
            at
        }
    };
    // A fresh order after the switch, not the presence the node had before it, proves its control channel.
    for node in plan.participants(&m.to) {
        send_step(
            &m.state,
            node,
            action::HUB_SWITCH_EXECUTE,
            &step_for("reach", node),
            step.clone(),
        )
        .await
        .map_err(|e| {
            JobError::coded(
                "vpn.control_unreachable",
                format_args!(
                    "node {node} is unreachable after its switch: {}",
                    e.message()
                ),
            )
        })?;
    }
    let handshakes = fresh_handshakes(m, &plan, &order, switched_at).await?;
    Ok(json!({"hub": m.to, "address": plan.hub_address, "handshakes": handshakes}))
}

/// Reads the new hub's peers until each mover has a handshake since the switch with traffic on the new interface.
async fn fresh_handshakes(m: &Movement, plan: &Plan, order: &Value, since: i64) -> JobResult {
    let mut missing = Vec::new();
    for attempt in 0..HANDSHAKE_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(HANDSHAKE_WAIT).await;
        }
        let out = send_step(
            &m.state,
            &m.to,
            action::VPN_HUB_HANDSHAKES,
            &format!("handshakes-{attempt}"),
            order.clone(),
        )
        .await?;
        let peers = out["peers"].as_array().cloned().unwrap_or_default();
        missing = plan
            .movers()
            .filter(|p| !fresh(&peers, &p.public_key, since))
            .map(|p| p.name.clone())
            .collect();
        if missing.is_empty() {
            return Ok(json!({"peers": plan.movers().count(), "attempts": attempt + 1}));
        }
    }
    Err(JobError::coded(
        "vpn.handshake_missing",
        format_args!(
            "the new hub has no fresh handshake from {}",
            missing.join(", ")
        ),
    ))
}

fn fresh(peers: &[Value], key: &str, since: i64) -> bool {
    peers.iter().any(|peer| {
        peer["public_key"].as_str() == Some(key)
            && peer["last_handshake"]
                .as_i64()
                .is_some_and(|at| at >= since - CLOCK_SKEW_SECONDS)
            && peer["rx_bytes"].as_u64().is_some_and(|rx| rx > 0)
    })
}

/// The cutover's VPN records: the hub settings move to the target and the source stops being `active` in the same
/// transaction that makes the target `active`.
async fn swap(m: &Movement, now: DateTime<Utc>) -> laravel::Result<()> {
    let plan = Plan::of(m).map_err(|e| laravel::Error::msg(e.message().to_owned()))?;
    let mut settings = store::settings()
        .await?
        .ok_or_else(|| laravel::Error::msg("vpn.hub_missing: the VPN settings are gone"))?;
    settings.address = plan.hub_address;
    // The new hub's host and port, as the hub endpoint is made when none is configured.
    settings.endpoint = None;
    settings.hub_node = Some(m.to.clone());
    store::set_settings(&settings, now).await?;
    store::reset_convergence().await?;
    db::set_role(&m.from, "vpn", "removing", now).await
}

/// Records the role on the target, confirms every switch, then retires the source's hub and its `vpn` row.
async fn retire(m: &Movement) -> JobResult {
    if let Some(done) = load_step(REMOVED).await? {
        return Ok(done);
    }
    let plan = Plan::of(m)?;
    let mut target = install_role(&m.state, &m.to, "vpn").await?;
    orbit_redact::redact_command_output(action::ROLE_ADD, &mut target);
    let confirmed = match load_step(CONFIRMED).await? {
        Some(done) => done,
        None => {
            let done = confirm(m, &plan).await?;
            record_step(CONFIRMED, &done).await?;
            done
        }
    };
    let order = HubRetirement {
        operation_id: plan.switch_operation(m),
        step_id: SWITCH_STEP.into(),
    };
    let retired = send_step(
        &m.state,
        &m.from,
        action::VPN_HUB_RETIRE,
        "retire-hub",
        serde_json::to_value(&order).expect("a retirement serializes"),
    )
    .await?;
    let out = json!({"target": target, "confirmed": confirmed, "retired": retired});
    db::transaction(async |_| {
        db::delete_role(&m.from, "vpn").await?;
        record_step(REMOVED, &out)
            .await
            .map_err(laravel::Error::msg)
    })
    .await
    .map_err(db_err)?;
    Ok(out)
}

/// Confirms each participant's switch. The new hub and the source must confirm; a peer whose switch already ended
/// (its deadline passed) is named in `unconfirmed`, and the next VPN converge points it at the new hub, which the
/// cleared peer policy digest forces.
async fn confirm(m: &Movement, plan: &Plan) -> JobResult {
    let step = serde_json::to_value(plan.step(m)).expect("a step serializes");
    let mut unconfirmed = Vec::new();
    for node in plan.participants(&m.to) {
        let result = send_step(
            &m.state,
            node,
            action::HUB_SWITCH_CONFIRM,
            &step_for("confirm", node),
            step.clone(),
        )
        .await;
        match result {
            Ok(_) => {}
            Err(error) if node != m.to && node != m.from => {
                unconfirmed.push(json!({"node": node, "error": error.message()}));
            }
            Err(error) => {
                return Err(JobError::coded(
                    "vpn.switch_unconfirmed",
                    format_args!(
                        "node {node} did not confirm its switch: {}",
                        error.message()
                    ),
                ));
            }
        }
    }
    Ok(json!({"unconfirmed": unconfirmed}))
}

/// Rolls every staged switch back before the cutover. The agents roll back on their own at the deadline too, so a
/// participant that does not answer is left to it. A fenced source never runs its hub again.
async fn rollback(m: &Movement) -> Result<(), JobError> {
    let Ok(plan) = Plan::of(m) else {
        return Ok(());
    };
    if load_step(DEADLINE).await?.is_none() {
        return Ok(());
    }
    let step = serde_json::to_value(plan.step(m)).expect("a step serializes");
    for node in plan.participants(&m.to) {
        if let Err(error) = send_step(
            &m.state,
            node,
            action::HUB_SWITCH_ROLLBACK,
            &step_for("rollback", node),
            step.clone(),
        )
        .await
        {
            tracing::warn!(%node, error = error.message(), "roll back the staged hub switch");
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "vpn_tests.rs"]
mod tests;
