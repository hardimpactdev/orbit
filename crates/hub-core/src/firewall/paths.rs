//! Opens a new path before an Operation uses it.
//!
//! [`open`] saves a path that no record gives for the running Operation and, for each `strict` node it leads to, waits until
//! that node said it applied the snapshot that opens it. The path ends with the Operation (`db::held_paths`); by then the Hub's records
//! name what the Operation set up. A `legacy` node admits the path anyway, so nothing waits for it, and it gets the
//! exposure with the next derivation. A path that ended closes with the next derivation too.

use std::collections::BTreeSet;

use orbit_proto::firewall::exposure::{Access, Path, Protocol, Zone};
use orbit_proto::{BUS_ROLE, MailTarget, rpc};
use serde_json::Value;
use uuid::Uuid;

use super::admission::{self, Table};
use super::exposures::{EndpointNode, Opening, Records, production};
use super::snapshot;
use crate::AppState;
use crate::db::routes::Route;
use crate::db::{self, held_paths};
use crate::locks::{Key, ResourceKind};
use crate::operations::{self, JobError, db_err};

/// A strict node does not let a connection through that an Operation is about to use, or did not say so.
pub const NOT_OPEN: &str = "firewall.path_not_open";
/// Something outside an Operation asked for a path to a strict node. Nothing would close it.
pub const NO_OPERATION: &str = "firewall.path_without_operation";

/// The service of the staged broker store on the source of a `nats` relocation.
pub const HANDOFF: &str = "broker-handoff";

/// Makes sure that the running Operation can use `openings`: each strict node they lead to lets the connection through, by its
/// own word. An operator's deny comes before an exposure.
///
/// A path that no record gives is opened for the Operation and waits for its node to apply the snapshot with it. One that a
/// record gives already opens nothing. A node that settled on the current records is judged by the table it holds and can be
/// away. Any other one may have yet to hear of the path, so that waits for it too.
///
/// # Errors
///
/// [`NOT_OPEN`] when a strict node does not confirm a path, or would still drop it. The Operation's end takes it back.
/// [`NO_OPERATION`] outside an Operation, when one of the nodes is strict.
pub async fn open(state: &AppState, openings: Vec<Opening>) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    open_by(state, records, openings, Vec::new()).await
}

/// [`open`], and checks as well the paths in `unopened`, which the Operation uses and does not open: something else has to let
/// them through, a record or an operator's rule.
async fn open_by(
    state: &AppState,
    records: Records,
    openings: Vec<Opening>,
    unopened: Vec<Opening>,
) -> Result<(), JobError> {
    let operation = operation_for(&records, openings.iter().chain(&unopened))?;
    let (mut recorded, new): (Vec<_>, Vec<_>) = openings
        .into_iter()
        .partition(|opening| records.opens(opening));
    // Nothing is opened, or waited for, when nobody could come through.
    for opening in new.iter().chain(&unopened) {
        if is_strict(&records, opening) {
            let sources = records.sources(opening);
            sources.map_err(|why| not_open(&opening.node, &why))?;
        }
    }
    recorded.extend(unopened);
    let mut needed = Vec::new();
    for name in strict(&records, &recorded) {
        let node = records.node(&name).ok_or("a strict node is on record")?;
        match snapshot::held_by(state, node, &records).await? {
            Some(table) => judge(&records, &name, &table, &recorded)?,
            None => needed.extend(recorded.iter().filter(|o| o.node == name).cloned()),
        }
    }
    hold(&records, operation, &new).await?;
    needed.extend(new);
    let nodes = strict(&records, &needed);
    if nodes.is_empty() {
        return Ok(());
    }
    let records = Records::load(state, None).await?;
    for node in &nodes {
        let table = snapshot::confirm(state, node).await.map_err(|error| {
            if error.code() == rpc::CANCELLED {
                return error;
            }
            not_open(node, &format!("{} ({error})", error.code()))
        })?;
        judge(&records, node, &table, &needed)?;
    }
    Ok(())
}

/// Keeps `openings` that are in use until the running Operation ended, whatever the records say by then. Nothing new is used,
/// so nothing waits for their nodes.
///
/// # Errors
///
/// [`NO_OPERATION`] outside an Operation, when one of the nodes is strict.
pub async fn keep(state: &AppState, openings: Vec<Opening>) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let operation = operation_for(&records, &openings)?;
    hold(&records, operation, &openings).await
}

/// Opens what a container on `consumer` needs for its whole `access` (`operations::attach::access`). `known` names the nodes
/// that its attachments lead to.
///
/// # Errors
///
/// As [`open`].
pub async fn open_access(
    state: &AppState,
    consumer: &str,
    access: &Value,
    known: &[EndpointNode],
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let openings = records.endpoints(consumer, access, known);
    open_by(state, records, openings, Vec::new()).await
}

/// Opens what the Caddy of a Route's node needs before it gets the new or changed `route`: its way to the upstream and, for a
/// public Route, its own web ports from everywhere. An upstream on the node itself, or outside the fleet, needs nothing.
///
/// # Errors
///
/// As [`open`]. An upstream port that no Process publishes is not opened, so a strict node has to admit the Route's node there
/// already.
pub async fn open_route(state: &AppState, route: &Route) -> Result<(), JobError> {
    let public = route.publication == "public";
    open_proxy(state, &route.node, std::slice::from_ref(route), public).await
}

/// [`open_route`] on `to` for the public `routes` that move there from `from`, all at once. The web ports of `to` count without a
/// Route too: it is about to be the way in. Until the relocation ended `from` keeps its way to the upstreams: it serves the
/// Routes until the switch, and withdraws them after it.
///
/// # Errors
///
/// As [`open_route`].
pub async fn open_moving_routes(
    state: &AppState,
    from: &str,
    to: &str,
    routes: &[Route],
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let upstreams = routes.iter().filter_map(|route| route.upstream.as_deref());
    let used = upstreams.filter_map(|upstream| records.upstream(from, upstream));
    keep(state, used.collect()).await?;
    open_proxy(state, to, routes, true).await
}

/// Opens the ways of the Caddy on `node` to the upstreams of `routes` and, when it is `public`, its web ports.
///
/// A node that may hold another Cluster configuration than the records give is judged by the records, before anything there changes.
/// Only then it gets that one ([`drop_former_cluster`]).
async fn open_proxy(
    state: &AppState,
    node: &str,
    routes: &[Route],
    public: bool,
) -> Result<(), JobError> {
    let mut records = Records::load(state, None).await?;
    let holds_former = records.without_former_cluster(node);
    let (mut openings, unopened) = proxy(&records, node, routes)?;
    if public {
        openings.extend(records.public_web(node));
    }
    open_by(state, records, openings, unopened).await?;
    if holds_former {
        drop_former_cluster(state, node, routes).await?;
    }
    Ok(())
}

/// Has `node` replace the earlier Cluster configuration it may hold before its Caddy gets `routes`, whose ways without that are open.
/// The hook admits what that changes for the sites it serves already ([`admit_withdrawal`]).
///
/// A Route that depends on the configuration waits for that: a private site gets its visitors by it, and a private production name
/// is dialled by it. Any other one is the same with and without it, so the node may keep it for a later try.
///
/// # Errors
///
/// Why the node kept it, when one of `routes` depends on it.
async fn drop_former_cluster(
    state: &AppState,
    node: &str,
    routes: &[Route],
) -> Result<(), JobError> {
    let private = routes.iter().any(|route| route.publication == "private");
    let depends = private || routes.iter().any(|route| production_name(route).is_some());
    if let Err(error) = clear(state, node).await {
        if error.code() == rpc::CANCELLED || private || withdrawal_waits(&error) && depends {
            return Err(error);
        }
        tracing::warn!(%node, code = error.code(), %error, "the node kept its former Cluster configuration");
    }
    if !depends {
        return Ok(());
    }
    let mut records = Records::load(state, None).await?;
    // A strict member that the retained configuration may dial refuses.
    proxy(&records, node, routes)?;
    if private && records.without_former_cluster(node) {
        return Err(JobError::coded(
            NOT_OPEN,
            format_args!("node {node} did not take its current Cluster configuration yet"),
        ));
    }
    Ok(())
}

/// Tries again to have `node` drop the configuration of its former Cluster, now that it serves one site less. A failure stays on
/// record for the next try.
pub async fn retry_withdrawal(state: &AppState, node: &str) {
    if let Err(error) = operations::cancel::settling(clear(state, node)).await {
        tracing::warn!(%node, code = error.code(), %error, "the node kept its former Cluster configuration");
    }
}

async fn clear(state: &AppState, node: &str) -> Result<(), JobError> {
    let Some(clear) = state.hooks.clear_departed_clusters else {
        return Ok(());
    };
    let departures = db::clusters::departures(node).await.map_err(db_err)?;
    if departures.is_empty() {
        return Ok(());
    }
    // As a send of the node's sites does: a membership change waits for this before it starts.
    let _send = state
        .locks
        .claim([Key::new(ResourceKind::RouteSend, node)], None)
        .await
        .map_err(|busy| {
            JobError::coded(
                "route.send_failed",
                format_args!("{} stayed held", busy.name()),
            )
        })?;
    clear(state, node).await
}

/// Admits what the sites that `node` serves now dial once it holds the Cluster configuration that the records give, before anyone
/// sends it that: Caddy changes the dial of every one of them at once. Reads and asks alone, and changes nothing on `node`.
///
/// # Errors
///
/// As [`open`], and [`NOT_OPEN`] when a site would lose its upstream because the private DNS does not answer its name.
pub async fn admit_withdrawal(state: &AppState, node: &str) -> Result<(), JobError> {
    let mut records = Records::load(state, None).await?;
    records.without_former_cluster(node);
    let mut served = db::routes::on_node(node).await.map_err(db_err)?;
    // One that is being removed answers until its node confirmed that, and stays when it does not.
    served.retain(|route| {
        !["pending", "failed"].contains(&route.status.as_str()) && production_name(route).is_some()
    });
    for route in &served {
        if let Some(upstream) = production_name(route)
            && records.is_unanswered(node, upstream)
        {
            return Err(JobError::coded(
                NOT_OPEN,
                format_args!(
                    "the private DNS does not answer {upstream}, which {} on node {node} proxies to by its earlier Cluster configuration",
                    route.domain
                ),
            ));
        }
    }
    let (openings, unopened) = proxy(&records, node, &served)?;
    open_by(state, records, openings, unopened).await
}

/// Whether `error` says that a node keeps its former configuration because the sites it serves need it: that waits for another try.
#[must_use]
pub fn withdrawal_waits(error: &JobError) -> bool {
    [NOT_OPEN, NO_OPERATION].contains(&error.code())
}

/// The upstream of `route` when it is a private production name whose dial can depend on a Cluster configuration. A restricted proxy
/// has a TLS name of its own and dials its upstream as it is.
fn production_name(route: &Route) -> Option<&str> {
    let upstream = route.upstream.as_deref()?;
    (route.restricted_proxy.is_none() && production(upstream).is_some()).then_some(upstream)
}

/// What a failed order that carries the firewall of `node` beside its own work means for an Operation that opens it: a strict
/// node that did not take its firewall did not open the path. Any other failure stays as it is.
///
/// # Errors
///
/// When the record of the node does not read.
pub async fn refused_beside(node: &str, error: JobError) -> Result<JobError, JobError> {
    let record = db::get_node(node).await.map_err(db_err)?;
    let strict = record.is_some_and(|node| node.firewall.access == Access::Strict);
    if strict && error.code() != NOT_OPEN && error.code().starts_with("firewall.") {
        return Ok(not_open(node, &format!("{} ({error})", error.code())));
    }
    Ok(error)
}

/// The ways of the proxy on `node` to the upstreams of `routes`: those that the records of the Routes give, and those that
/// something else has to give.
///
/// # Errors
///
/// [`NOT_OPEN`] when a Cluster's Router dials a strict member and no record says how.
fn proxy<'a>(
    records: &Records,
    node: &str,
    routes: impl IntoIterator<Item = &'a Route>,
) -> Result<(Vec<Opening>, Vec<Opening>), JobError> {
    let (mut openings, mut unopened) = (Vec::new(), Vec::new());
    for route in routes {
        let Some(upstream) = route.upstream.as_deref() else {
            continue;
        };
        let name = production_name(route);
        if let Some((member, way)) = name.and_then(|name| records.member_behind(node, name)) {
            match way {
                Ok(way) => unopened.push(way),
                Err(why) if member.firewall.access == Access::Strict => {
                    return Err(not_open(&member.name, &why));
                }
                Err(_) => {}
            }
            continue;
        }
        openings.extend(records.upstream(node, upstream));
        unopened.extend(records.unrecorded_upstream(node, upstream));
    }
    Ok((openings, unopened))
}

/// Opens the fleet's Mailpit at `mail` for `sender`, before its containers send their mail there.
///
/// # Errors
///
/// As [`open`].
pub async fn open_mail(state: &AppState, sender: &str, mail: MailTarget) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let openings = records.mail_opening(sender, mail).into_iter().collect();
    open_by(state, records, openings, Vec::new()).await
}

/// Opens the ports of `role` on `to`, before it moves there, and keeps those of `from`. Only one of the two has the role on
/// record at any time, and both are open until the relocation ends.
///
/// # Errors
///
/// As [`open`], and for a role whose ports nobody knows.
pub async fn open_moving_role(
    state: &AppState,
    role: &str,
    from: &str,
    to: &str,
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let ports = |node| match role {
        "nats" => Ok(records.broker_openings(node)),
        BUS_ROLE => Ok(Records::bus_openings(node)),
        _ => Err(format!("nobody knows the ports that move with role {role}")),
    };
    let (kept, opened) = (ports(from)?, ports(to)?);
    keep(state, kept).await?;
    open_by(state, records, opened, Vec::new()).await
}

/// Opens TCP `port` of `source` over WireGuard for the staged broker store ([`HANDOFF`]), and only for `destination`.
///
/// # Errors
///
/// As [`open`].
pub async fn open_handoff(
    state: &AppState,
    source: &str,
    destination: &str,
    port: u16,
) -> Result<(), JobError> {
    let opening = Opening {
        node: source.to_owned(),
        consumer: Some(destination.to_owned()),
        service: HANDOFF.into(),
        zone: Zone::Wireguard,
        port,
        protocol: Protocol::Tcp,
        path: Path::Host,
        at: None,
    };
    open(state, vec![opening]).await
}

/// Closes the running Operation's paths to `service` before it ends. Their nodes close them with the next derivation, or, when
/// they are away, with their next report.
///
/// # Errors
///
/// When the records do not write.
pub async fn close(service: &str) -> Result<(), JobError> {
    if let Some(operation) = operations::running_operation() {
        held_paths::close(operation, service)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

fn is_strict(records: &Records, opening: &Opening) -> bool {
    let node = records.node(&opening.node);
    opening.leaves() && node.is_some_and(|node| node.firewall.access == Access::Strict)
}

/// The strict nodes that `openings` lead to.
fn strict(records: &Records, openings: &[Opening]) -> BTreeSet<String> {
    let strict = openings.iter().filter(|o| is_strict(records, o));
    strict.map(|opening| opening.node.clone()).collect()
}

/// The running Operation, which `openings` end with. Without one only legacy nodes are fine: they need none.
fn operation_for<'a>(
    records: &Records,
    openings: impl IntoIterator<Item = &'a Opening>,
) -> Result<Option<Uuid>, JobError> {
    let operation = operations::running_operation();
    if operation.is_none() && openings.into_iter().any(|o| is_strict(records, o)) {
        return Err(JobError::coded(
            NO_OPERATION,
            "only an Operation opens a path to a strict node",
        ));
    }
    Ok(operation)
}

/// Records those of `openings` that let someone in for `operation`.
async fn hold(
    records: &Records,
    operation: Option<Uuid>,
    openings: &[Opening],
) -> Result<(), JobError> {
    let Some(operation) = operation else {
        return Ok(());
    };
    let used = |o: &&Opening| o.leaves() && records.sources(o).is_ok();
    let used: Vec<Opening> = openings.iter().filter(used).cloned().collect();
    held_paths::hold(operation, &used)
        .await
        .map_err(|error| db_err(error).into())
}

fn not_open(node: &str, why: &str) -> JobError {
    JobError::coded(
        NOT_OPEN,
        format_args!("node {node} has strict access and did not open the path: {why}"),
    )
}

/// Checks that the `table` the strict `node` holds lets every one of the `needed` connections to it through.
fn judge(records: &Records, node: &str, table: &Table, needed: &[Opening]) -> Result<(), JobError> {
    let to_node = needed.iter().filter(|o| o.node == node && o.leaves());
    for opening in to_node {
        records
            .sources(opening)
            .and_then(|from| admission::admits(table, opening, &from, records.own_address(opening)))
            .map_err(|why| not_open(node, &why))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "paths_tests.rs"]
mod tests;
