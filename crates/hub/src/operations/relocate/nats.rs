//! `nats`: moves the singleton broker, with its populated JetStream store, to a destination Linux node.
//!
//! The Hub's whole bus (`AppState.bus`, event replay, JetStream, the auth callout, presence) runs on one NATS
//! connection made at startup, and the broker it dials goes away mid-relocation. So the relocation never swaps the bus
//! in place: it commits the new broker as the stored [`db::broker`] row and restarts the Hub through its unit, and
//! the restarted Hub dials the new broker and resumes this Operation from its recorded steps.
//!
//! Before that, the destination's broker ports open to the fleet, and those of the source stay open until the relocation ends.
//! The source's handoff port opens to the destination before either side is staged, until every agent confirmed
//! ([`orbit_hub_core::firewall::paths`]).
//!
//! While the old broker still serves, nothing is irreversible ([`Playbook::install`], [`Playbook::transfer`]):
//!
//! 1. `broker.passive_install` on the destination: the pinned broker, its unit and its config, stopped.
//! 2. `broker.handoff_stage` on both sides under one operation key: the source's WireGuard HTTPS listener (on a
//!    managed node by its Orbit Agent, on the local agentless Hub in-process) and the destination's pull. The key is
//!    derived from the Hub's seed and the Operation id, so it is never stored and a resumed job stages the same.
//! 3. `hub_switch.prepare` on every Linux agent, naming the new broker, then `hub_switch.execute` on each but a managed
//!    source, which follows the moved broker on its own right after its fence.
//!
//! A failure up to here rolls back: every agent gets `hub_switch.rollback` (one that already switched and that only
//! NATS reaches rolls back on its own at the switch deadline) and the destination's role goes. The cutover then moves
//! the role's row to the destination and records a pending handoff ([`bdb::begin_handoff`]); the stored broker still
//! names the old one, so a Hub that stops before the fence starts on the old broker again and fences it. From there
//! everything goes forward only ([`Playbook::retire`]), and a failed step is continued by a new request
//! ([`Playbook::continues`]):
//!
//! 4. Fence the source: `broker.source_fence` (masks, stops and exports; its answer may never arrive, because the
//!    broker that would carry it stops), or the same primitives in-process on the local Hub.
//! 5. Wait until the destination accepts writes: the local Hub serves the archive until the destination reports it;
//!    for a managed source the Hub waits until the destination broker accepts its connection. Only then the stored
//!    broker becomes the destination ([`bdb::finish_handoff`]).
//! 6. Restart the Hub through `systemctl restart`. Startup reconnects every bus subsystem to the stored broker,
//!    and the Operation resumes here. A Hub that stopped between the fence and step 5 finds the old broker closed
//!    and dials the handoff's destination instead ([`crate::EffectiveBroker::resolve`]).
//! 7. `hub_switch.confirm` on every agent, then a `node.converge` of the Hub's role on each managed node that holds
//!    it, so its firewall drops the legacy `nats-agent` and `nats-ws` ports now that the `nats` node owns them.
//! 8. `broker.retire` on the source (in-process on the local Hub): it stays masked for good.
//!
//! Nothing here ever starts the fenced source again: no step, rollback, deadline or restart sends or runs a start. The
//! Orbit Agent's own guard ([`orbit_broker_handoff::restart_fenced_source`]) refuses one once the archive left.

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};
use futures::future::BoxFuture;
use hmac::Mac as _;
use orbit_proto::hub_switch::{
    BrokerHandoffSide, BrokerHandoffStage, BrokerHandoffStep, BrokerPassiveInstall, HandoffKey,
    HubEndpoints, HubSwitchPrepare, HubSwitchStep,
};
use orbit_proto::{HUB_ROLE, LEGACY_HUB_ROLE, action};
use serde_json::{Map, Value, json};

use super::{Admission, Movement, Playbook, REMOVED};
use crate::{
    api::{ApiError, ApiResult},
    db::{self, broker as bdb},
    operations::{JobError, JobResult, db_err, load_step, record_step, send_step},
};
use orbit_hub_core::firewall::paths;

/// The `nats` relocation playbook.
pub(crate) struct Nats;

/// The source's HTTPS listener for the staged pull, on its WireGuard address. The listener answers only the
/// destination, and a source with strict access opens the port to it alone while the store moves.
pub const HANDOFF_PORT: u16 = 4290;

/// How long the fleet's staged switch, and the staged transfer, stay authorized: the store must move and the restarted
/// Hub confirm every agent within it.
pub const SWITCH_WINDOW: Duration = Duration::minutes(30);

/// The step id every order of the handoff names.
const STEP_ID: &str = "nats-relocate";

/// The handoff's window ended before the source was fenced.
const EXPIRED: &str = "broker.handoff_expired";

/// The longest wait for a managed source's fence answer, past the Orbit Agent's own 90-second exit budget.
const FENCE_ANSWER_WAIT: std::time::Duration = std::time::Duration::from_secs(120);

// The playbook's recorded steps.
const INSTALLED: &str = "broker.installed";
const WINDOW: &str = "broker.window";
const SOURCE_STAGED: &str = "broker.source_staged";
const DESTINATION_STAGED: &str = "broker.destination_staged";
const PREPARED: &str = "broker.switch_prepared";
const EXECUTED: &str = "broker.switch_executed";
const FENCED: &str = "broker.fenced";
const ACCEPTED: &str = "broker.accepted";
const RESTARTING: &str = "hub.restarting";
const CONFIRMED: &str = "broker.switch_confirmed";
const FIREWALL: &str = "hub.firewall";
const RETIRED: &str = "broker.retired";

impl Playbook for Nats {
    fn role(&self) -> &'static str {
        "nats"
    }

    fn continues(&self) -> bool {
        true
    }

    fn overrides_immutability(&self) -> bool {
        true
    }

    fn local_agentless_source(&self) -> bool {
        true
    }

    fn moves_row(&self) -> bool {
        true
    }

    fn admit<'a>(&'a self, a: Admission<'a>) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(admit(a))
    }

    /// The broker stands still on the destination until the source is fenced, long after its install: the fleet, the store and the fence
    /// all count on the same two nodes.
    fn open<'a>(
        &'a self,
        m: &'a Movement,
    ) -> BoxFuture<'a, Result<Option<paths::Admission>, JobError>> {
        Box::pin(open(m))
    }

    fn install<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(install(m))
    }

    fn transfer<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(transfer(m))
    }

    fn cutover<'a>(
        &'a self,
        m: &'a Movement,
        _now: DateTime<Utc>,
    ) -> BoxFuture<'a, laravel::Result<()>> {
        Box::pin(async move {
            // Only a pending handoff: the stored broker stays the old one until it is fenced and the destination
            // accepts connections ([`retire`]).
            let settings = destination(m).map_err(laravel::Error::msg)?;
            bdb::begin_handoff(m.id, &settings).await
        })
    }

    fn retire<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(retire(m))
    }

    fn rollback<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, Result<(), JobError>> {
        Box::pin(rollback(m))
    }
}

/// What the admission recorded in the Operation's input for the playbook.
struct Plan {
    /// The source's and destination's WireGuard addresses.
    source: std::net::IpAddr,
    destination: std::net::IpAddr,
    /// The new broker's URL, for the Hub and every agent.
    url: Option<String>,
    /// Every Linux agent the staged switch moves, in order: their order steps are numbered by this list.
    agents: Vec<String>,
}

impl Plan {
    fn of(m: &Movement) -> Result<Self, String> {
        let ip = |field: &str| {
            m.input[field]
                .as_str()
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| format!("the relocation has no {field}"))
        };
        Ok(Self {
            source: ip("source_address")?,
            destination: ip("destination_address")?,
            url: m.input["broker_url"].as_str().map(str::to_owned),
            agents: m.input["agents"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        })
    }

    fn listen(&self) -> std::net::SocketAddr {
        std::net::SocketAddr::new(self.source, HANDOFF_PORT)
    }
}

/// The node's WireGuard address, which the broker listens on and the handoff travels over.
fn wireguard(node: &db::Node) -> ApiResult<std::net::IpAddr> {
    node.wireguard_ip
        .as_deref()
        .and_then(|ip| ip.parse().ok())
        .ok_or_else(|| {
            ApiError::validation(
                "role",
                format!(
                    "Node [{}] has no WireGuard address; the broker moves over WireGuard.",
                    node.name
                ),
            )
        })
}

async fn admit(a: Admission<'_>) -> ApiResult<Map<String, Value>> {
    let source = wireguard(a.source)?;
    let destination = wireguard(a.target)?;
    let port = a.state.firewall_ports.transport().nats.get();
    let url = format!("nats://{}", std::net::SocketAddr::new(destination, port));
    let mut agents = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = db::list_nodes(after.as_deref(), 200).await?;
        let Some(last) = page.last() else { break };
        after = Some(last.name.clone());
        agents.extend(
            page.into_iter()
                .filter(|n| n.agent && n.platform == "linux")
                .map(|n| n.name),
        );
    }
    let mut out = Map::new();
    out.insert("local_source".into(), json!(!a.source.agent));
    out.insert("source_address".into(), json!(source.to_string()));
    out.insert("destination_address".into(), json!(destination.to_string()));
    out.insert("broker_url".into(), json!(url));
    out.insert("agents".into(), json!(agents));
    Ok(out)
}

fn handoff_step(m: &Movement) -> BrokerHandoffStep {
    BrokerHandoffStep {
        operation_id: m.id,
        step_id: STEP_ID.into(),
    }
}

fn switch_step(m: &Movement) -> HubSwitchStep {
    HubSwitchStep {
        operation_id: m.id,
        step_id: STEP_ID.into(),
    }
}

/// The handoff's operation key: HMAC-SHA256 of the Operation id under the Hub's seed. Never stored or logged; a
/// resumed job derives the same key, so a replayed stage is recognized.
fn handoff_key(m: &Movement) -> HandoffKey {
    let seed = zeroize::Zeroizing::new(m.state.nats_keys.connect_seed());
    let mut mac = <hmac::Hmac<sha2::Sha256> as hmac::Mac>::new_from_slice(seed.as_bytes())
        .expect("HMAC takes any key length");
    mac.update(b"orbit broker handoff v1:");
    mac.update(m.id.as_bytes());
    let bytes = zeroize::Zeroizing::new(mac.finalize().into_bytes());
    HandoffKey::new(base64::engine::general_purpose::STANDARD.encode(bytes.as_slice()))
}

/// Runs a step once: answers its recorded result, or runs `f` and records what it answers.
async fn once<F>(name: &str, f: F) -> JobResult
where
    F: std::future::Future<Output = JobResult>,
{
    if let Some(done) = load_step(name).await? {
        return Ok(done);
    }
    let out = f.await?;
    record_step(name, &out).await?;
    Ok(out)
}

async fn open(m: &Movement) -> Result<Option<paths::Admission>, JobError> {
    m.open_role(&[paths::handoff(&m.from, &m.to, HANDOFF_PORT)])
        .await
}

async fn install(m: &Movement) -> JobResult {
    once(INSTALLED, async {
        let node = db::get_node(&m.to)
            .await
            .map_err(db_err)?
            .ok_or("the destination was removed")?;
        let config = orbit_hub_core::nats_config::broker_config(&m.state, &node)
            .await?
            .ok_or_else(|| {
                JobError::coded(
                    "node.no_wireguard",
                    "The destination has no WireGuard address.",
                )
            })?;
        let order = BrokerPassiveInstall {
            operation_id: m.id,
            step_id: STEP_ID.into(),
            config,
            server_name: None,
        };
        let out = send_step(
            &m.state,
            &m.to,
            action::BROKER_PASSIVE_INSTALL,
            "broker-install",
            json!(order),
        )
        .await?;
        Ok(json!({"changed": out["changed"], "running": false}))
    })
    .await
}

async fn deadline() -> Result<DateTime<Utc>, JobError> {
    let window = once(WINDOW, async {
        Ok(json!({"deadline": Utc::now() + SWITCH_WINDOW}))
    })
    .await?;
    serde_json::from_value(window["deadline"].clone())
        .map_err(|_| JobError::from("invalid recorded handoff deadline"))
}

/// Checks that the staged handoff is still authorized. The destination starts its broker for the first time only before the deadline, and
/// a wait for a switch to strict access has no end of its own: whoever stops the source's broker after both would leave the fleet without
/// any. A relocation that continues another one has no window: the source refuses the fence of a stage that is not its own.
///
/// # Errors
///
/// [`EXPIRED`] from the deadline on.
async fn still_authorized() -> Result<(), JobError> {
    if load_step(WINDOW).await?.is_some() && Utc::now() >= deadline().await? {
        return Err(JobError::coded(
            EXPIRED,
            "the broker handoff's window ended with no fence of the source on record; nothing is fenced for it any more",
        ));
    }
    Ok(())
}

async fn transfer(m: &Movement) -> JobResult {
    let plan = Plan::of(m)?;
    let url = plan
        .url
        .clone()
        .ok_or("the relocation names no broker URL")?;
    let deadline = deadline().await?;
    let stage = |side| BrokerHandoffStage {
        operation_id: m.id,
        step_id: STEP_ID.into(),
        key: handoff_key(m),
        deadline,
        side,
    };
    let source = once(SOURCE_STAGED, async {
        let stage = stage(BrokerHandoffSide::Source {
            listen: plan.listen(),
            puller: plan.destination,
        });
        let certificate = if m.local_source {
            blocking(m, move |host| host.stage(&stage))
                .await
                .map_err(|e| JobError::coded("broker.stage_failed", e))?
        } else {
            send_step(
                &m.state,
                &m.from,
                action::BROKER_HANDOFF_STAGE,
                "broker-stage-source",
                json!(stage),
            )
            .await?["certificate_sha256"]
                .as_str()
                .ok_or("the source answered no certificate")?
                .to_owned()
        };
        Ok(json!({"certificate_sha256": certificate}))
    })
    .await?;
    let certificate = source["certificate_sha256"]
        .as_str()
        .ok_or("invalid recorded source stage")?
        .to_owned();
    once(DESTINATION_STAGED, async {
        let stage = stage(BrokerHandoffSide::Destination {
            source: plan.listen(),
            certificate_sha256: certificate.clone(),
        });
        send_step(
            &m.state,
            &m.to,
            action::BROKER_HANDOFF_STAGE,
            "broker-stage-destination",
            json!(stage),
        )
        .await?;
        Ok(json!({}))
    })
    .await?;
    once(PREPARED, async {
        let prepare = HubSwitchPrepare {
            operation_id: m.id,
            step_id: STEP_ID.into(),
            destination: HubEndpoints::nats(url.clone()),
            deadline,
            wireguard_hub: None,
        };
        for (i, node) in plan.agents.iter().enumerate() {
            send_step(
                &m.state,
                node,
                action::HUB_SWITCH_PREPARE,
                &format!("switch-prepare-{i}"),
                json!(prepare),
            )
            .await
            .map_err(|e| e.map_message(|t| format!("prepare the switch on {node}: {t}")))?;
        }
        Ok(json!({"agents": plan.agents}))
    })
    .await?;
    once(EXECUTED, async {
        let mut switched = Vec::new();
        for (i, node) in plan.agents.iter().enumerate() {
            // A managed source still carries its fence over the old broker; it switches right after it.
            if !m.local_source && *node == m.from {
                continue;
            }
            send_step(
                &m.state,
                node,
                action::HUB_SWITCH_EXECUTE,
                &format!("switch-execute-{i}"),
                json!(switch_step(m)),
            )
            .await
            .map_err(|e| e.map_message(|t| format!("switch {node}: {t}")))?;
            switched.push(node.clone());
        }
        Ok(json!({"switched": switched}))
    })
    .await?;
    // The role does not move for a handoff that cannot end.
    still_authorized().await?;
    Ok(json!({"broker_url": url, "deadline": deadline, "agents": plan.agents}))
}

/// Before the cutover: every agent goes back to the old broker. One that already switched and gets its orders over NATS
/// answers nothing (it left the old broker) and rolls back on its own at the deadline; over the message bus it goes back
/// at once. A staged source was never fenced and keeps serving.
async fn rollback(m: &Movement) -> Result<(), JobError> {
    if load_step(PREPARED).await?.is_none() && load_step(WINDOW).await?.is_none() {
        return Ok(());
    }
    let plan = Plan::of(m)?;
    for (i, node) in plan.agents.iter().enumerate() {
        if let Err(err) = send_step(
            &m.state,
            node,
            action::HUB_SWITCH_ROLLBACK,
            &format!("switch-rollback-{i}"),
            json!(switch_step(m)),
        )
        .await
        {
            tracing::warn!(%node, %err, "roll back the staged broker switch; it rolls back at its deadline");
        }
    }
    Ok(())
}

/// The broker the relocation moves to, as the Hub and every agent dial it.
fn destination(m: &Movement) -> Result<bdb::BrokerSettings, String> {
    let url = Plan::of(m)?
        .url
        .ok_or("the relocation names no broker URL")?;
    bdb::BrokerSettings::new(bdb::BrokerOwner::External, &url, &url).map_err(|e| format!("{e:#}"))
}

async fn retire(m: &Movement) -> JobResult {
    if let Some(done) = load_step(REMOVED).await? {
        return Ok(done);
    }
    let plan = Plan::of(m)?;
    let settings = destination(m)?;
    // This Hub already dials the destination: it started after the fence, from the stored broker or, after a
    // crash before the handoff finished, from the pending handoff whose old broker no longer answered.
    let restarted = m.state.broker.owner() == bdb::BrokerOwner::External
        && m.state.broker.hub_url() == settings.hub_url();
    if !restarted {
        // The broker serves until the fence, so whoever goes on without an admission waits for a switch here at the latest.
        if load_step(FENCED).await?.is_none() {
            m.take_turn().await?;
            still_authorized().await?;
        }
        // This Hub still dials the old broker, which is not fenced yet (or a fence it refused).
        once(FENCED, fence(m)).await?;
        once(ACCEPTED, async {
            let host = host(&m.state);
            let accepted = if m.local_source {
                host.serve().await
            } else {
                host.destination_accepts(
                    settings.hub_url().to_owned(),
                    m.state.nats_keys.connect_seed(),
                    deadline().await?,
                )
                .await
            };
            accepted.map_err(|e| JobError::coded("broker.transfer_failed", e))?;
            Ok(json!({"accepted": true}))
        })
        .await?;
    }
    // Only now the stored broker becomes the destination: the old one is fenced and the destination serves.
    if bdb::handoff().await.map_err(db_err)?.is_some() {
        bdb::finish_handoff(&settings).await.map_err(db_err)?;
    }
    if !restarted && load_step(RESTARTING).await?.is_none() {
        // Recorded first: the restarted Hub, or one systemd starts after a crash here, resumes past this point.
        record_step(RESTARTING, &json!({})).await?;
        let err = host(&m.state).restart_hub().await;
        return Err(JobError::coded("hub.restart_failed", err));
    }
    let confirm = switch_step(m);
    once(CONFIRMED, async {
        for (i, node) in plan.agents.iter().enumerate() {
            send_step(
                &m.state,
                node,
                action::HUB_SWITCH_CONFIRM,
                &format!("switch-confirm-{i}"),
                json!(confirm),
            )
            .await
            .map_err(|e| e.map_message(|t| format!("confirm the switch on {node}: {t}")))?;
        }
        Ok(json!({"agents": plan.agents}))
    })
    .await?;
    // The destination pulled the store, and every agent keeps its broker.
    paths::close(paths::HANDOFF).await?;
    once(FIREWALL, hub_firewall(m)).await?;
    once(RETIRED, async {
        let retired = if m.local_source {
            let step = handoff_step(m);
            blocking(m, move |host| host.retire(&step))
                .await
                .map_err(|e| JobError::coded("broker.retire_failed", e))?
        } else {
            send_step(
                &m.state,
                &m.from,
                action::BROKER_RETIRE,
                "broker-retire",
                json!(handoff_step(m)),
            )
            .await?["retired"]
                .as_bool()
                .unwrap_or(false)
        };
        Ok(json!({"retired": retired, "masked": true}))
    })
    .await?;
    // The cutover already moved the role's one row to the destination.
    let out = json!({"retired": true, "masked": true, "node": m.from});
    record_step(REMOVED, &out).await?;
    Ok(out)
}

/// Fences the source. In-process on the local Hub, where a failure is known. On a managed source the answer may never
/// arrive: the broker carrying it stops. An answer that does arrive with the source's own refusal means its broker
/// still ran, and fails the step (a continuation fences again); no answer means the fence went through.
async fn fence(m: &Movement) -> JobResult {
    if m.local_source {
        let step = handoff_step(m);
        let out = blocking(m, move |host| host.fence(&step))
            .await
            .map_err(|e| JobError::coded("broker.fence_failed", e))?;
        return Ok(json!({"answered": true, "stopped": out["stopped"]}));
    }
    let sent = tokio::time::timeout(
        FENCE_ANSWER_WAIT,
        send_step(
            &m.state,
            &m.from,
            action::BROKER_SOURCE_FENCE,
            "broker-fence",
            json!(handoff_step(m)),
        ),
    )
    .await;
    match sent {
        Ok(Ok(out)) => Ok(json!({"answered": true, "stopped": out["stopped"]})),
        Ok(Err(err)) if refused_by_source(&err) => Err(err),
        Ok(Err(err)) => {
            tracing::info!(%err, "the fenced source's answer did not arrive");
            Ok(json!({"answered": false}))
        }
        Err(_) => Ok(json!({"answered": false})),
    }
}

/// An error the source's Orbit Agent answered: it carries one of the handoff's own codes.
fn refused_by_source(err: &JobError) -> bool {
    let code = err.code();
    code.starts_with("broker.") || code.starts_with("hub_switch.")
}

/// Each node that holds the Hub's role and the name it holds it under. A rename that did not finish can leave a node
/// both names: its `active` one is the one its agent holds.
async fn hub_role_holders() -> laravel::Result<Vec<(String, &'static str)>> {
    let mut named = Vec::new();
    for role in [HUB_ROLE, LEGACY_HUB_ROLE] {
        for (node, status) in db::node_settings::role_holders(role).await? {
            named.push((status != "active", node, role));
        }
    }
    named.sort_by_key(|(inactive, ..)| *inactive);
    let mut holders: Vec<(String, &'static str)> = Vec::new();
    for (_, node, role) in named {
        if !holders.iter().any(|(held, _)| *held == node) {
            holders.push((node, role));
        }
    }
    Ok(holders)
}

/// A `node.converge` of the Hub's role on every managed node that holds it: its order carries the restarted Hub's
/// transport ports, whose `broker_external` drops the legacy `nats-agent` and `nats-ws` ports from its firewall.
async fn hub_firewall(m: &Movement) -> JobResult {
    let holders = hub_role_holders().await.map_err(db_err)?;
    let mut converged = Vec::new();
    for (i, (name, role)) in holders.iter().enumerate() {
        let scope = vec![(*role).to_owned()];
        let Some(node) = db::get_node(name).await.map_err(db_err)? else {
            continue;
        };
        if !(node.agent && node.platform == "linux") {
            continue;
        }
        let target = crate::operations::converge::Target::of(&node, Some(&scope));
        let params = crate::operations::converge::role_params(
            &target,
            &scope,
            false,
            &m.state.domain_suffix,
            None,
            &m.state.github_api,
        )
        .await?;
        send_step(
            &m.state,
            name,
            action::NODE_CONVERGE,
            &format!("hub-firewall-{i}"),
            params,
        )
        .await
        .map_err(|e| e.map_message(|t| format!("drop the broker ports on {name}: {t}")))?;
        converged.push(name.clone());
    }
    Ok(json!({"nodes": converged}))
}

/// Runs `f` on the Hub's host off the async runtime.
async fn blocking<T: Send + 'static>(
    m: &Movement,
    f: impl FnOnce(&dyn Host) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let host = host(&m.state);
    tokio::task::spawn_blocking(move || f(host.as_ref()))
        .await
        .map_err(|e| format!("the host task ended: {e}"))?
}

// ---- the Hub's host ------------------------------------------------------------------------------------------------

/// What the relocation does on the Hub's own host: the local agentless source's side of the handoff, and the
/// Hub's controlled restart.
pub(crate) trait Host: Send + Sync {
    /// Persists the local source's stage and answers its certificate's SHA-256.
    fn stage(&self, stage: &BrokerHandoffStage) -> Result<String, String>;
    /// Fences the local source broker and exports its stopped store.
    fn fence(&self, step: &BrokerHandoffStep) -> Result<Value, String>;
    /// Serves the exported store until the destination reports that it accepts writes.
    fn serve(&self) -> BoxFuture<'static, Result<(), String>>;
    /// Retires the fenced local source: it stays masked for good.
    fn retire(&self, step: &BrokerHandoffStep) -> Result<bool, String>;
    /// Waits until the destination broker at `url` accepts the Hub's connection (`seed` is its nkey), at most until
    /// `until`: it starts once it imported the store the fenced source sent.
    fn destination_accepts(
        &self,
        url: String,
        seed: String,
        until: DateTime<Utc>,
    ) -> BoxFuture<'static, Result<(), String>>;
    /// Restarts the Hub through its unit. Never answers once the restart is under way; answers why it failed.
    fn restart_hub(&self) -> BoxFuture<'static, String>;
}

/// The handoff folder of the local Hub: beside the Hub's database.
pub fn handoff_dir(db_path: &std::path::Path) -> std::path::PathBuf {
    db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."))
        .join(orbit_broker_handoff::HANDOFF_DIR)
}

/// The local source's side, on the real handoff primitives.
pub(crate) struct Local<S> {
    pub paths: orbit_broker_handoff::Paths,
    pub handoff: orbit_broker_handoff::Handoff,
    pub service: S,
}

/// How long a local fence waits for the broker's process to exit, as the Orbit Agent's.
const FENCE_EXIT_BUDGET: std::time::Duration = std::time::Duration::from_secs(90);

impl<S: orbit_broker_handoff::Service + Send + Sync + 'static> Local<S> {
    pub fn stage(&self, stage: &BrokerHandoffStage) -> Result<String, String> {
        use orbit_broker_handoff as h;
        self.handoff.save_stage(stage, Utc::now())?;
        h::source_identity(&self.handoff, stage)?.fingerprint()
    }

    pub fn fence(&self, step: &BrokerHandoffStep) -> Result<Value, String> {
        use orbit_broker_handoff as h;
        let fenced = h::fence_source(
            &self.paths,
            &self.handoff,
            step,
            &self.service,
            FENCE_EXIT_BUDGET,
        )?;
        let manifest = h::export_store(&self.paths, &self.handoff, step, &self.service)?;
        Ok(
            json!({"stopped": fenced.stopped, "replay": fenced.replay, "streams": manifest.streams.len()}),
        )
    }

    pub fn retire(&self, step: &BrokerHandoffStep) -> Result<bool, String> {
        use orbit_broker_handoff as h;
        let retired = h::retire_source(&self.paths, &self.handoff, step, &self.service)?;
        if let Ok(Some(BrokerHandoffStage {
            side: BrokerHandoffSide::Source { listen, .. },
            ..
        })) = self.handoff.stage()
        {
            // Wakes a listener still waiting, so it sees the retirement and ends.
            let _ =
                std::net::TcpStream::connect_timeout(&listen, std::time::Duration::from_secs(1));
        }
        Ok(retired)
    }
}

/// The outcome of the one serving thread of this process, shared by the startup resume and the job.
type Serving = tokio::sync::watch::Receiver<Option<Result<(), String>>>;

static SERVING: Mutex<Option<Serving>> = Mutex::new(None);

/// Serves `handoff`'s exported store on its staged listener from one thread of this process, until the destination
/// reports that it accepts writes or the stage's deadline. Answers that thread's outcome.
fn start_serving(handoff: orbit_broker_handoff::Handoff) -> Serving {
    use orbit_broker_handoff::{self as h, marker};
    let mut serving = SERVING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(rx) = serving.as_ref()
        && rx.borrow().is_none()
    {
        return rx.clone();
    }
    let (tx, rx) = tokio::sync::watch::channel(None);
    *serving = Some(rx.clone());
    let run = move || -> Result<(), String> {
        if !handoff.marked(marker::ACCEPTED) {
            let stage = handoff.stage()?.ok_or("no broker handoff is staged here")?;
            let BrokerHandoffSide::Source { listen, .. } = stage.side else {
                return Err("this Hub is staged as the handoff's destination".into());
            };
            let listener = std::net::TcpListener::bind(listen)
                .map_err(|e| format!("listen on {listen}: {e}"))?;
            h::serve_source(&handoff, listener)?;
        }
        if handoff.marked(marker::ACCEPTED) {
            Ok(())
        } else {
            Err("the destination did not accept writes before the handoff deadline".into())
        }
    };
    let spawned = std::thread::Builder::new()
        .name("broker-handoff-source".into())
        .spawn(move || {
            let _ = tx.send(Some(run()));
        });
    if let Err(e) = spawned {
        let (tx, rx) = tokio::sync::watch::channel(Some(Err(format!("serve the handoff: {e}"))));
        drop(tx);
        *serving = Some(rx.clone());
        return rx;
    }
    rx
}

/// The serving Hub's own host.
struct System {
    local: Arc<Local<orbit_broker_handoff::Systemd>>,
}

impl System {
    fn from_env() -> Self {
        let db = orbit_hub_core::state::database_setting();
        Self {
            local: Arc::new(Local {
                paths: orbit_broker_handoff::Paths::default(),
                handoff: orbit_broker_handoff::Handoff::new(handoff_dir(&db)),
                service: orbit_broker_handoff::Systemd,
            }),
        }
    }
}

impl Host for System {
    fn stage(&self, stage: &BrokerHandoffStage) -> Result<String, String> {
        self.local.stage(stage)
    }

    fn fence(&self, step: &BrokerHandoffStep) -> Result<Value, String> {
        self.local.fence(step)
    }

    fn serve(&self) -> BoxFuture<'static, Result<(), String>> {
        let mut rx = start_serving(self.local.handoff.clone());
        Box::pin(async move {
            rx.wait_for(Option::is_some)
                .await
                .map_err(|_| "the handoff's serving thread ended".to_owned())?
                .clone()
                .unwrap_or_else(|| Err("the handoff's serving thread ended".into()))
        })
    }

    fn retire(&self, step: &BrokerHandoffStep) -> Result<bool, String> {
        self.local.retire(step)
    }

    fn destination_accepts(
        &self,
        url: String,
        seed: String,
        until: DateTime<Utc>,
    ) -> BoxFuture<'static, Result<(), String>> {
        Box::pin(async move {
            let seed = zeroize::Zeroizing::new(seed);
            let wait = (until - Utc::now()).to_std().map_err(|_| {
                "the handoff deadline passed before the destination broker started".to_owned()
            })?;
            // The client's own connect retry waits for the listener; no poll loop here.
            let connect = async_nats::ConnectOptions::with_nkey(seed.to_string())
                .name("orbit-hub-handoff")
                .retry_on_initial_connect()
                .connect(url.as_str());
            let client = tokio::time::timeout(wait, connect)
                .await
                .map_err(|_| {
                    format!(
                        "the destination broker at {url} did not start before the handoff deadline"
                    )
                })?
                .map_err(|e| format!("connect to the destination broker at {url}: {e}"))?;
            client
                .flush()
                .await
                .map_err(|e| format!("the destination broker at {url}: {e}"))?;
            drop(client);
            Ok(())
        })
    }

    fn restart_hub(&self) -> BoxFuture<'static, String> {
        Box::pin(async {
            let unit = match crate::hub_release::serving_unit().await {
                Ok(unit) => unit,
                Err(e) => return format!("find the Hub's unit to restart: {e:#}"),
            };
            let mut command = tokio::process::Command::new("systemctl");
            command.args(["--no-ask-password", "restart", "--no-block", unit]);
            match command.output().await {
                Ok(out) if restart_ordered(out.status) => {
                    tracing::info!("the broker moved; the Hub restarts to dial it");
                    // systemd stops this process; nothing here runs on.
                    futures::future::pending::<()>().await;
                    unreachable!("a pending future never resolves")
                }
                Ok(out) => format!(
                    "systemctl restart {unit} failed ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
                Err(e) => format!("run systemctl restart {unit}: {e}"),
            }
        })
    }
}

/// `systemctl` runs in the unit it restarts, so systemd may stop it, like this Hub, before it reports the order as taken.
fn restart_ordered(status: std::process::ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt as _;
    let stopped = tokio::signal::unix::SignalKind::terminate().as_raw_value();
    status.success() || status.signal() == Some(stopped)
}

#[cfg(not(test))]
fn host(_state: &crate::AppState) -> Arc<dyn Host> {
    static SYSTEM: std::sync::OnceLock<Arc<dyn Host>> = std::sync::OnceLock::new();
    Arc::clone(SYSTEM.get_or_init(|| Arc::new(System::from_env())))
}

/// Tests give each app state its own host, keyed by its bus.
#[cfg(test)]
static TEST_HOSTS: Mutex<Vec<(usize, Arc<dyn Host>)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn set_test_host(state: &crate::AppState, host: Arc<dyn Host>) {
    let key = Arc::as_ptr(&state.bus) as usize;
    let mut hosts = TEST_HOSTS.lock().unwrap();
    hosts.retain(|(k, _)| *k != key);
    hosts.push((key, host));
}

#[cfg(test)]
fn host(state: &crate::AppState) -> Arc<dyn Host> {
    let key = Arc::as_ptr(&state.bus) as usize;
    TEST_HOSTS
        .lock()
        .unwrap()
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, h)| Arc::clone(h))
        .unwrap_or_else(|| Arc::new(System::from_env()))
}

/// Resumes, at the Hub's start and before it dials any broker, serving the store of a fenced local source: a
/// Hub that stopped before the destination accepted writes dials the destination ([`crate::EffectiveBroker`]
/// picks it once this broker is fenced), which needs this store to start.
pub fn resume_local_source(db_path: &std::path::Path) {
    use orbit_broker_handoff::{self as h, marker};
    let handoff = h::Handoff::new(handoff_dir(db_path));
    let stage = match handoff.stage() {
        Ok(Some(stage)) => stage,
        Ok(None) => return,
        Err(err) => {
            tracing::error!(%err, "read the local broker handoff stage");
            return;
        }
    };
    if !matches!(stage.side, BrokerHandoffSide::Source { .. }) {
        return;
    }
    if [marker::RETIRED, marker::REVOKED, marker::ACCEPTED]
        .iter()
        .any(|m| handoff.marked(m))
        || Utc::now() >= stage.deadline
    {
        return;
    }
    // An unfenced source still serves as the old broker: the resumed relocation fences it over its own path.
    if !handoff.marked(marker::FENCED) {
        return;
    }
    drop(start_serving(handoff));
}

#[cfg(test)]
#[path = "nats_tests.rs"]
mod tests;
