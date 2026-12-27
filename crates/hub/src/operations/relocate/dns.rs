//! The `dns` playbook: moves the fleet's private DNS (`orbit-dns.service` and the zone it serves) from its source to
//! another managed Linux node, and leaves the VPN hub, `gateway.orbit`, the message bus and Reverb where they are.
//!
//! `dns` is protected from generic mutation ([`orbit_proto::IMMUTABLE_ROLES`]); this relocation is the one way to move
//! it ([`Playbook::overrides_immutability`]), while `node:role:add` and `node:role:remove` keep refusing it. The role is
//! a singleton: the source stays the one `active` holder until the cutover, which makes the target the one in the same
//! transaction ([`Playbook::exclusive`]).
//!
//! Admission refuses, before anything is recorded, unless: the source is the one `active` `dns` holder; the VPN is
//! converged and the target has a WireGuard peer address in its subnet; both Orbit Agents carry out `dns.converge`;
//! the Hub holds a verified `orbit-dns` build for the target; every managed Linux peer is online, so each one can take
//! its new resolver; no other `vpn` or `dns` relocation, `vpn.converge` or DNS publication runs; and no node pins the
//! source's listener in `nodes.dns_server_override`, at its WireGuard address or at its `lan_ip`. Retiring a listener a
//! node still names would leave that node without private DNS, so the override is cleared first.
//!
//! Before the cutover, in order, with the source answering every query:
//! 1. `role.add dns` on the target with its `orbit-dns` pin: the build is staged.
//! 2. `dns.converge` on the target with its own WireGuard and LAN addresses and the whole canonical zone; the digest it
//!    answers must be the zone's.
//! 3. `role.add dns` again: the target's Orbit Agent starts `orbit-dns.service` on the saved zone, or finds it already
//!    serving, and answers `serving`. An Orbit Agent from before `3B-3b-2` may still answer `handed_over`, which counts
//!    too until every Orbit Agent is upgraded.
//! 4. `dns.converge` again: the service, not the agent's fallback, must answer the zone over UDP and TCP on every
//!    address, and the digest must still be the whole zone's, its requester-specific Cluster answers among it.
//!
//! A failure, or a Hub that stopped, before the cutover keeps the source authoritative: a resumed job runs the
//! steps again with the same order ids, and a failed one removes the role from the target (`role.remove dns`, which
//! stops the service and withdraws its zone) and drops its `pending` row.
//!
//! The cutover commits, in one transaction: the source `removing`, the target `active`, and the relocation's
//! checkpoint. It fails, and the target rolls back, when a node pinned the source's listener in the meantime.
//!
//! After it ([`Playbook::retire`]), forward only:
//! 5. Every managed Linux peer gets its full peer input again; its default resolver is now the target's WireGuard
//!    address, and an explicit override stays. All of them must take it.
//! 6. `role.remove dns` on the source: it stops `orbit-dns.service`, waits for it to exit, then withdraws the saved zone.
//!    Its `vpn` role, WireGuard tunnel and other firewall rules stay. The source's row goes.
//!
//! A failure there fails the Operation with the target holding `dns`; a new request for the same nodes continues from
//! step 5 ([`Playbook::continues`]). The source's row stays `removing`, or `failed` after a removal that may have
//! changed the host, and is never made `active` again: no retry, rollback or restart starts the retired listener.

use std::net::Ipv4Addr;

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::{Admission, Movement, Playbook, REMOVED};
use crate::{
    api::{ApiError, ApiResult},
    db::{self, node_settings as sdb, vpn as store},
    locks::{Key, ResourceKind},
    operations::{
        JobError, JobResult, db_err, install_role_step, load_step, record_step, require_online,
        role_remove_params, send_step,
    },
    vpn::{self, DnsDestination},
};
use orbit_proto::action;
use orbit_proto::server_binary::Server;

pub(super) struct Dns;

/// Recorded with the target's first `role.add dns`.
const STAGED: &str = "dns.staged";
/// Recorded once the target saved the zone.
const ZONE: &str = "dns.zone";
/// Recorded once the target's service owns port 53.
const HANDED_OVER: &str = "dns.handed_over";
/// Recorded once every peer took its new resolver.
const RESOLVERS: &str = "dns.resolvers";

/// The handover outcomes of the target's `role.add dns` that mean `orbit-dns.service` owns port 53.
const SERVING: [&str; 2] = ["serving", "handed_over"];

impl Playbook for Dns {
    fn role(&self) -> &'static str {
        "dns"
    }

    fn continues(&self) -> bool {
        true
    }

    fn overrides_immutability(&self) -> bool {
        true
    }

    fn exclusive(&self) -> bool {
        true
    }

    fn admit<'a>(&'a self, a: Admission<'a>) -> BoxFuture<'a, ApiResult<Map<String, Value>>> {
        Box::pin(admit(a))
    }

    fn install<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(install(m))
    }

    fn transfer<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(stage_zone(m))
    }

    fn verify<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(hand_over(m))
    }

    fn cutover<'a>(
        &'a self,
        m: &'a Movement,
        now: DateTime<Utc>,
    ) -> BoxFuture<'a, laravel::Result<()>> {
        Box::pin(async move {
            if let Some(users) = pinned(&m.input).await? {
                return Err(laravel::Error::msg(format!(
                    "dns.override_pinned: nodes {users} resolve private names at the source's listener"
                )));
            }
            db::set_role(&m.from, "dns", "removing", now).await
        })
    }

    fn retire<'a>(&'a self, m: &'a Movement) -> BoxFuture<'a, JobResult> {
        Box::pin(retire(m))
    }
}

fn refused(code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::conflict(code, message.into())
}

fn ipv4(raw: Option<&str>) -> Option<Ipv4Addr> {
    raw.and_then(|ip| ip.parse().ok())
}

/// The source's listener addresses, as admission recorded them: its WireGuard address and its `lan_ip`.
fn source_addresses(input: &Value) -> Vec<Ipv4Addr> {
    input["dns"]["source_addresses"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|ip| ip.as_str()?.parse().ok())
        .collect()
}

/// The nodes whose `dns_server_override` names one of `addresses`, comma-separated, or `None`.
async fn pinned_at(addresses: &[Ipv4Addr]) -> db::Result<Option<String>> {
    let mut users = Vec::new();
    for address in addresses {
        users.extend(sdb::nodes_resolving_at(*address).await?);
    }
    users.sort();
    users.dedup();
    Ok((!users.is_empty()).then(|| users.join(", ")))
}

async fn pinned(input: &Value) -> db::Result<Option<String>> {
    pinned_at(&source_addresses(input)).await
}

async fn admit(a: Admission<'_>) -> ApiResult<Map<String, Value>> {
    let (source, target) = (a.source, a.target);
    let owner = store::active_dns_owner()
        .await?
        .map_err(|error| refused(error.code(), error.message()))?;
    // A continuation: the target took the role at the earlier relocation's cutover; the source's retirement remains.
    if target
        .roles
        .iter()
        .any(|r| r.role == "dns" && r.status == "active")
    {
        if owner.node != target.name {
            return Err(refused(
                "dns.owner_ambiguous",
                "The target is not the one active dns node.",
            ));
        }
        let last = db::last_role_relocation(&source.name, &target.name, "dns")
            .await?
            .ok_or_else(super::busy)?;
        return Ok(Map::from_iter([(
            "dns".to_owned(),
            last.input["dns"].clone(),
        )]));
    }
    if owner.node != source.name {
        return Err(refused(
            "dns.owner_ambiguous",
            format!(
                "The source is not the one active dns node; {} is.",
                owner.node
            ),
        ));
    }
    let settings = store::settings()
        .await?
        .filter(|s| s.converged_at.is_some())
        .ok_or_else(|| refused("vpn.hub_missing", "Converge the VPN before moving its DNS."))?;
    let subnet: vpn::HubAddress = settings.address.parse().map_err(|()| {
        refused(
            "vpn.hub_address_invalid",
            "The stored hub address is invalid.",
        )
    })?;
    let listen = ipv4(target.wireguard_ip.as_deref())
        // The hub's own address counts: the private DNS may move onto the hub.
        .filter(|ip| {
            subnet.subnet.contains(ip)
                && *ip != subnet.subnet.network()
                && *ip != subnet.subnet.broadcast()
        })
        .ok_or_else(|| {
            ApiError::validation(
                "node",
                "The target needs a WireGuard address in the VPN subnet.",
            )
        })?;
    let lan = ipv4(target.lan_ip.as_deref()).filter(|lan| *lan != listen);
    let mut addresses: Vec<Ipv4Addr> = [owner.wireguard_ip, owner.lan_ip]
        .into_iter()
        .flatten()
        .collect();
    addresses.dedup();
    if addresses.contains(&listen) || lan.is_some_and(|lan| addresses.contains(&lan)) {
        return Err(ApiError::validation(
            "node",
            "The target's addresses must differ from the source's.",
        ));
    }
    if let Some(users) = pinned_at(&addresses).await? {
        return Err(refused(
            "dns.override_pinned",
            format!(
                "Nodes {users} resolve private names at the source's listener: clear their dns_server_override first."
            ),
        ));
    }
    for node in [source, target] {
        if !a.state.presence.is_online(&node.name) {
            return Err(refused(
                "node.offline",
                format!("Node {} is offline.", node.name),
            ));
        }
        if !vpn::supports_dns_converge(a.state, &node.name) {
            return Err(refused(
                "dns.agent_unsupported",
                format!(
                    "The Orbit Agent on {} does not carry out dns.converge yet; update it first.",
                    node.name
                ),
            ));
        }
    }
    let pin = match a.state.hooks.server_pin {
        Some(pin) => pin(a.state, Server::Dns, &target.name).await,
        None => None,
    };
    if pin.is_none() {
        return Err(refused(
            "dns.pin_missing",
            "The Hub holds no verified orbit-dns build for the target.",
        ));
    }
    busy(&a).await?;
    let hub = store::active_hub().await?;
    let removing = store::removing_nodes().await?;
    for node in db::list_nodes(None, usize::MAX >> 1).await? {
        if !node.agent
            || node.platform != "linux"
            || node.wireguard_ip.is_none()
            || hub.as_deref() == Some(node.name.as_str())
            || removing.contains(&node.name)
        {
            continue;
        }
        if !a.state.presence.is_online(&node.name) {
            return Err(refused(
                "dns.peer_unavailable",
                format!(
                    "Peer {} is offline; every peer takes its new resolver before the source retires.",
                    node.name
                ),
            ));
        }
    }
    Ok(Map::from_iter([(
        "dns".to_owned(),
        json!({
            "listen": listen.to_string(),
            "lan": lan.map(|lan| lan.to_string()),
            "source_addresses": addresses.iter().map(ToString::to_string).collect::<Vec<_>>(),
        }),
    )]))
}

/// Refuses while another relocation of `vpn` or `dns`, a `vpn.converge`, or a DNS publication runs.
async fn busy(a: &Admission<'_>) -> ApiResult<()> {
    let relocations = db::sql(
        "SELECT COUNT(*) FROM operations WHERE kind = ?1 AND status IN ('queued', 'running')
           AND json_extract(params, '$.role') IN ('vpn', 'dns')",
    )?
    .bind(super::KIND)
    .scalar::<i64>()
    .await?
    .unwrap_or(0);
    let converging = db::sql(
        "SELECT COUNT(*) FROM operations WHERE kind = ?1 AND status IN ('queued', 'running')",
    )?
    .bind(vpn::KIND)
    .scalar::<i64>()
    .await?
    .unwrap_or(0);
    let locks = &a.state.locks;
    if relocations > 0
        || converging > 0
        || ["hub", "dns", "policy"]
            .iter()
            .any(|name| locks.held(&Key::new(ResourceKind::VpnSend, *name)))
    {
        return Err(refused(
            "operation.target_busy",
            "A VPN or DNS change is running; move the DNS after it.",
        ));
    }
    Ok(())
}

/// Where the target serves once it holds `dns`, as admission fixed it.
fn destination(m: &Movement) -> Result<DnsDestination, JobError> {
    let plan = &m.input["dns"];
    let listen = ipv4(plan["listen"].as_str())
        .ok_or_else(|| JobError::coded("dns.plan_invalid", "The relocation has no DNS plan."))?;
    Ok(DnsDestination {
        node: m.to.clone(),
        listen,
        lan: ipv4(plan["lan"].as_str()),
    })
}

/// The handover outcome of a `role.add dns` reply.
fn outcome(out: &Value) -> Option<&str> {
    out["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|step| step["outcome"].as_str())
}

/// Step 1: the target's `role.add dns` with its pin. Without one it stages nothing, so the move fails.
async fn install(m: &Movement) -> JobResult {
    if let Some(done) = load_step(STAGED).await? {
        return Ok(done);
    }
    let mut out = install_role_step(&m.state, &m.to, "dns", "dns-stage").await?;
    orbit_redact::redact_command_output(action::ROLE_ADD, &mut out);
    if outcome(&out) == Some("no_pin") {
        return Err(JobError::coded(
            "dns.pin_missing",
            "The Hub sent the target no verified orbit-dns build.",
        ));
    }
    record_step(STAGED, &out).await?;
    Ok(out)
}

/// Step 2: the target saves the whole zone at its own addresses.
async fn stage_zone(m: &Movement) -> JobResult {
    if let Some(done) = load_step(ZONE).await? {
        return Ok(done);
    }
    let out = vpn::publish_dns_candidate(&m.state, &destination(m)?, "dns-stage-zone").await?;
    record_step(ZONE, &out).await?;
    Ok(out)
}

/// Steps 3 and 4: the target's service takes port 53 and answers the zone.
async fn hand_over(m: &Movement) -> JobResult {
    let handed = match load_step(HANDED_OVER).await? {
        Some(done) => done,
        None => {
            let mut out = install_role_step(&m.state, &m.to, "dns", "dns-handover").await?;
            orbit_redact::redact_command_output(action::ROLE_ADD, &mut out);
            let found = outcome(&out).unwrap_or("none");
            if !SERVING.contains(&found) {
                return Err(JobError::coded(
                    "dns.handover_incomplete",
                    format_args!(
                        "orbit-dns.service on {} does not own port 53 (outcome {found})",
                        m.to
                    ),
                ));
            }
            let done = json!({"outcome": found});
            record_step(HANDED_OVER, &done).await?;
            done
        }
    };
    let served = vpn::publish_dns_candidate(&m.state, &destination(m)?, "dns-verify-zone").await?;
    if served["served_by"] != "orbit-dns" {
        return Err(JobError::coded(
            "dns.handover_incomplete",
            format_args!(
                "the zone on {} is served by {}, not orbit-dns.service",
                m.to, served["served_by"]
            ),
        ));
    }
    Ok(json!({"handover": handed["outcome"], "served": served}))
}

/// Steps 5 and 6: every peer resolves at the target, then the source's listener retires for good.
async fn retire(m: &Movement) -> JobResult {
    if let Some(done) = load_step(REMOVED).await? {
        return Ok(done);
    }
    let resolvers = match load_step(RESOLVERS).await? {
        Some(done) => done,
        None => {
            let done = vpn::converge_after_dns_move(&m.state).await?;
            let summary = json!({"resolver": done["resolver"], "peers": done["peers_converged"]});
            record_step(RESOLVERS, &summary).await?;
            summary
        }
    };
    if let Some(users) = pinned(&m.input).await.map_err(db_err)? {
        return Err(JobError::coded(
            "dns.override_pinned",
            format_args!("nodes {users} resolve private names at the source's listener"),
        ));
    }
    if db::get_role(&m.from, "dns")
        .await
        .map_err(db_err)?
        .is_some()
    {
        require_online(&m.state, &m.from).await?;
        let mut out = match send_step(
            &m.state,
            &m.from,
            action::ROLE_REMOVE,
            "retire-dns",
            role_remove_params("dns", false),
        )
        .await
        {
            Ok(out) => out,
            Err(error) => {
                // Never `active` again: a refusal leaves it `removing` for the continuation, any other failure
                // `failed`, as the listener may already be gone.
                if !crate::operations::role_remove_unchanged_refusal(error.message()) {
                    db::fail_role_removal(&m.from, "dns", Utc::now())
                        .await
                        .map_err(db_err)?;
                }
                return Err(error);
            }
        };
        orbit_redact::redact_command_output(action::ROLE_REMOVE, &mut out);
        let done = json!({"resolvers": resolvers, "retired": out});
        db::transaction(async |_| {
            db::delete_role(&m.from, "dns").await?;
            record_step(REMOVED, &done)
                .await
                .map_err(laravel::Error::msg)
        })
        .await
        .map_err(db_err)?;
        return Ok(done);
    }
    let done = json!({"resolvers": resolvers, "retired": null});
    record_step(REMOVED, &done).await?;
    Ok(done)
}

#[cfg(test)]
#[path = "dns_tests.rs"]
mod tests;
