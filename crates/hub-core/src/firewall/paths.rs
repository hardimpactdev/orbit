//! Opens a new path before an Operation uses it.
//!
//! [`open`] saves a path that no record gives for the running Operation and, for each `strict` node it leads to, waits until
//! that node said it applied the snapshot that opens it. The path ends with the Operation (`db::held_paths`); by then the Hub's records
//! name what the Operation set up. A `legacy` node admits the path anyway, so nothing waits for it, and it gets the
//! exposure with the next derivation. A path that ended closes with the next derivation too.

use std::collections::BTreeSet;

use orbit_proto::firewall::exposure::Access;
use orbit_proto::rpc;
use serde_json::Value;
use uuid::Uuid;

use super::admission::{self, Table};
use super::exposures::{EndpointNode, Opening, Records};
use super::snapshot;
use crate::AppState;
use crate::db::held_paths;
use crate::operations::{self, JobError, db_err};

/// A strict node does not let a connection through that an Operation is about to use, or did not say so.
pub const NOT_OPEN: &str = "firewall.path_not_open";
/// Something outside an Operation asked for a path to a strict node. Nothing would close it.
pub const NO_OPERATION: &str = "firewall.path_without_operation";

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

/// Opens what the Caddy of `node` needs before it gets a new or changed Route: its way to the `upstream` and, for a `public`
/// Route, its own web ports from everywhere. An upstream on the node itself, or outside the fleet, needs nothing.
///
/// # Errors
///
/// As [`open`]. An upstream port that no Process publishes is not opened, so a strict node has to admit `node` there already.
pub async fn open_route(
    state: &AppState,
    node: &str,
    public: bool,
    upstream: Option<&str>,
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let (mut openings, unopened) = proxy(&records, node, upstream);
    if public {
        openings.extend(records.public_web(node));
    }
    open_by(state, records, openings, unopened).await
}

/// [`open_route`] on `to` for the public Routes to `upstreams` that move there from `from`, all at once. Until the relocation
/// ended `from` keeps its way to them: it serves them until the switch, and withdraws them after it.
///
/// # Errors
///
/// As [`open_route`].
pub async fn open_moving_routes(
    state: &AppState,
    from: &str,
    to: &str,
    upstreams: &[&str],
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let (used, _) = proxy(&records, from, upstreams.iter().copied());
    keep(state, used).await?;
    let (mut openings, unopened) = proxy(&records, to, upstreams.iter().copied());
    openings.extend(records.public_web(to));
    open_by(state, records, openings, unopened).await
}

/// The ways of the proxy on `node` to `upstreams`: those that the records of its Routes give, and those that something else has
/// to give.
fn proxy<'a>(
    records: &Records,
    node: &str,
    upstreams: impl IntoIterator<Item = &'a str>,
) -> (Vec<Opening>, Vec<Opening>) {
    let (mut openings, mut unopened) = (Vec::new(), Vec::new());
    for upstream in upstreams {
        openings.extend(records.upstream(node, upstream));
        unopened.extend(records.unrecorded_upstream(node, upstream));
    }
    (openings, unopened)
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
