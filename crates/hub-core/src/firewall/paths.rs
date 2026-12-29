//! Opens a new path before an Operation uses it.
//!
//! [`open`] records the path for the running Operation and, for each `strict` node it leads to, waits until that node said
//! it applied the snapshot that opens it. The path ends with the Operation (`db::held_paths`); by then the Hub's records
//! name what the Operation set up. A `legacy` node admits the path anyway, so nothing waits for it, and it gets the
//! exposure with the next derivation.

use std::collections::BTreeSet;

use orbit_proto::firewall::exposure::{Access, Path, Protocol, Zone};
use orbit_proto::rpc;
use serde_json::Value;

use super::exposures::{Opening, Records};
use super::snapshot;
use crate::AppState;
use crate::db::{self, held_paths};
use crate::operations::{self, JobError, db_err};

/// A strict node did not say that it opened the path an Operation is about to use.
pub const NOT_OPEN: &str = "firewall.path_not_open";
/// Something outside an Operation asked for a path to a strict node. Nothing would close it.
const NO_OPERATION: &str = "firewall.path_without_operation";

/// The service of the broker's staged store on the source of a `nats` relocation.
pub const HANDOFF: &str = "broker-handoff";

/// Opens `openings` for the running Operation and waits for every strict node they lead to.
///
/// # Errors
///
/// [`NOT_OPEN`] when a strict node does not confirm it. The Operation's end takes the path back.
pub async fn open(state: &AppState, openings: Vec<Opening>) -> Result<(), JobError> {
    open_beside(state, openings, &[]).await
}

/// [`open`], and waits as well for the strict nodes of the paths `recorded` already: such a node may have yet to hear of
/// one.
pub(crate) async fn open_beside(
    state: &AppState,
    openings: Vec<Opening>,
    recorded: &[Opening],
) -> Result<(), JobError> {
    let nodes = openings.iter().chain(recorded);
    let strict = strict(nodes.map(|opening| opening.node.as_str())).await?;
    match operations::running_operation() {
        _ if openings.is_empty() => {}
        Some(operation) => held_paths::hold(operation, &openings)
            .await
            .map_err(db_err)?,
        None if strict.is_empty() => {}
        None => {
            return Err(JobError::coded(
                NO_OPERATION,
                "only an Operation opens a path to a strict node",
            ));
        }
    }
    confirm(state, &strict).await
}

/// Opens what a container on `consumer` needs for its whole `access` (`operations::attach::access`).
///
/// # Errors
///
/// As [`open`].
pub async fn open_access(state: &AppState, consumer: &str, access: &Value) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let (recorded, new): (Vec<_>, Vec<_>) = records
        .endpoints(consumer, access)
        .into_iter()
        .partition(|opening| records.opens(opening));
    open_beside(state, new, &recorded).await
}

/// Opens the way from the node of a Route to its `upstream`, and waits for the node itself: a public Route is visited on
/// it as soon as its Caddy serves it.
///
/// # Errors
///
/// As [`open`].
pub async fn open_route(
    state: &AppState,
    node: &str,
    public: bool,
    upstream: Option<&str>,
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let mut openings = upstream.map_or_else(Vec::new, |url| records.upstream(node, url));
    if public && let Some(node) = records.node(node) {
        openings.extend(super::exposures::public_web(&records, node));
    }
    open(state, openings).await
}

/// Opens `destination` for everyone who attaches database server `server`, before it moves there and answers at `address`.
///
/// # Errors
///
/// As [`open`].
pub async fn open_moving_server(
    state: &AppState,
    server: i64,
    destination: &str,
    address: &str,
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    open(state, records.moved_server(server, destination, address)).await
}

/// Opens the fleet's Mailpit for `sender`, before its containers send their mail there.
///
/// # Errors
///
/// As [`open`].
pub async fn open_mail(state: &AppState, sender: &str) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    open(state, records.mail_opening(sender).into_iter().collect()).await
}

/// Opens the ports an extension is about to use.
///
/// # Errors
///
/// As [`open`].
pub async fn open_extension(
    state: &AppState,
    exposures: &[orbit_extension::NodeExposure],
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let openings = exposures
        .iter()
        .flat_map(|exposure| records.extension_openings(exposure))
        .collect();
    open(state, openings).await
}

/// Opens the ports of `role`, which moves from one node to another without being recorded on both, on both of them until
/// the relocation ends.
///
/// # Errors
///
/// As [`open`].
pub async fn open_moving_role(
    state: &AppState,
    role: &str,
    from: &str,
    to: &str,
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let openings = |node| match role {
        "nats" => records.broker_openings(node),
        orbit_proto::BUS_ROLE => Records::bus_openings(node),
        _ => Vec::new(),
    };
    open(state, [from, to].into_iter().flat_map(openings).collect()).await
}

/// Opens TCP `port` of `source` over WireGuard for the broker's staged store, and only for `destination`.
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
    };
    open(state, vec![opening]).await
}

/// Closes the running Operation's paths to `service` before it ends. A node that is away closes them with its next report.
///
/// # Errors
///
/// When the records do not read.
pub async fn close(state: &AppState, service: &str) -> Result<(), JobError> {
    let Some(operation) = operations::running_operation() else {
        return Ok(());
    };
    let nodes = held_paths::close(operation, service)
        .await
        .map_err(db_err)?;
    if !nodes.is_empty() {
        super::exposures::refresh(state, Some(&nodes)).await;
    }
    Ok(())
}

/// The strict ones of `nodes`.
async fn strict<'a>(nodes: impl Iterator<Item = &'a str>) -> Result<BTreeSet<String>, JobError> {
    let mut out = BTreeSet::new();
    for node in nodes.collect::<BTreeSet<_>>() {
        let record = db::get_node(node).await.map_err(db_err)?;
        if record.is_some_and(|record| record.firewall.access == Access::Strict) {
            out.insert(node.to_owned());
        }
    }
    Ok(out)
}

async fn confirm(state: &AppState, nodes: &BTreeSet<String>) -> Result<(), JobError> {
    for node in nodes {
        snapshot::confirm(state, node).await.map_err(|error| {
            if error.code() == rpc::CANCELLED {
                return error;
            }
            JobError::coded(
                NOT_OPEN,
                format_args!(
                    "node {node} has strict access and did not open the path ({}): {error}",
                    error.code()
                ),
            )
        })?;
    }
    Ok(())
}
