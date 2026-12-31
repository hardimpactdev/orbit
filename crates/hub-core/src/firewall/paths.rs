//! Opens a new path before an Operation uses it.
//!
//! [`open`] saves a path that no record gives for the running Operation and, for each `strict` node it leads to, waits until
//! that node said it applied the snapshot that opens it. The path ends with the Operation (`db::held_paths`); by then the Hub's records
//! name what the Operation set up, or the attachment it left unfinished has the path. A `legacy` node admits the path anyway, so nothing waits for it, and it gets the
//! exposure with the next derivation. A path that ended closes with the next derivation too.
//!
//! A node that somebody asked strict access for is neither until that switch is over, also while its Operation still waits for its
//! turn. So the path is saved first, and then [`after_switches`] waits: what was saved before a switch is in its strict snapshot, and
//! nobody uses a path by the word of a legacy table that is about to go.
//!
//! What let a path through can be gone by the time of its first use: a job reads a node's capacity, builds a release or waits for a DNS
//! answer in between. So the Operation records its [`Admission`]s, and its job looks at them again right before it writes ([`begin`]), also
//! after a Hub restart.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use futures::future::BoxFuture;
use orbit_proto::cluster::UpstreamUrl;
use orbit_proto::firewall::PolicyMode;
use orbit_proto::firewall::exposure::{Access, Path, Protocol, Zone};
use orbit_proto::{BUS_ROLE, MailTarget, rpc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::time::Instant;
use uuid::Uuid;

use super::admission::{self, Table};
use super::exposures::{Dial, EndpointNode, Opening, Records, UnknownDial};
use super::snapshot;
use crate::AppState;
use crate::db::routes::Route;
use crate::db::{self, held_paths};
use crate::operations::{self, JobError, cancel, db_err};

/// A strict node does not let a connection through that an Operation is about to use, or did not say so.
pub const NOT_OPEN: &str = "firewall.path_not_open";
/// Something outside an Operation asked for a path to a strict node. Nothing would close it.
pub const NO_OPERATION: &str = "firewall.path_without_operation";

/// The service of the staged broker store on the source of a `nats` relocation.
pub const HANDOFF: &str = "broker-handoff";

/// Makes sure that the running Operation can use `openings`: each strict node they lead to lets the connection through, by its
/// own word. An operator's deny comes before an exposure.
///
/// While a switch of one of these nodes to strict access is on its way, this waits until that is over ([`after_switches`]), and the
/// node counts as what it is then. When it stayed legacy, the table that it kept is checked ([`judge_kept`]).
///
/// A path that no record gives is opened for the Operation and waits for its node to apply the snapshot with it. One that a
/// record gives already opens nothing. A node that settled on the current records is judged by the table it holds and can be
/// away. Any other one may have yet to hear of the path, so that waits for it too.
///
/// # Errors
///
/// [`NOT_OPEN`] when a strict node does not confirm a path, or would still drop it, and when the table of a node that stayed
/// legacy after the wait does. The Operation's end takes it back.
/// [`NO_OPERATION`] outside an Operation, when one of the nodes is strict.
pub async fn open(state: &AppState, openings: Vec<Opening>) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    open_by(state, records, openings, Vec::new()).await
}

/// The ways that a job was let through, and what they were judged by. The nodes can have been switched since.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Admission {
    ways: Ways,
    nodes: BTreeMap<String, Seen>,
}

/// What a path was judged by on its node: the access, and the last Operation that asked for strict access there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Seen {
    access: Access,
    switch: Option<String>,
}

impl Seen {
    async fn of(node: &db::Node) -> db::Result<Self> {
        Ok(Self {
            access: node.firewall.access,
            switch: db::firewall::last_strict_switch(&node.name).await?,
        })
    }
}

impl Admission {
    async fn is_overtaken(&self) -> db::Result<bool> {
        for (name, seen) in &self.nodes {
            let now = match db::get_node(name).await? {
                Some(node) => Some(Seen::of(&node).await?),
                None => None,
            };
            if now.as_ref() != Some(seen) || db::firewall::becomes_strict(name).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The step with what let the paths of an Operation through that it has yet to use. All its parts share it.
const ADMISSIONS: &str = "firewall.admissions";

/// What let the paths of the running job through that it has yet to use, also before the Hub restarted.
async fn admissions() -> db::Result<Vec<Admission>> {
    let Some(operation) = operations::current_operation() else {
        return Ok(Vec::new());
    };
    let step = db::operation_step(operation, ADMISSIONS).await?;
    let kept = step.map(|step| serde_json::from_value(step.result));
    let kept = kept.transpose().map_err(unreadable)?;
    Ok(kept.unwrap_or_default())
}

fn unreadable(error: serde_json::Error) -> laravel::Error {
    laravel::Error::msg(format!("the recorded paths of an Operation: {error}"))
}

/// Records what let `ways` through for the running job.
async fn admit(ways: Ways, nodes: BTreeMap<String, Seen>) -> db::Result<()> {
    let Some(operation) = operations::current_operation() else {
        return Ok(());
    };
    db::transaction(async |_| {
        let mut kept = admissions().await?;
        kept.retain(|admission| admission.ways != ways);
        kept.push(Admission { ways, nodes });
        let kept = serde_json::to_value(kept).map_err(unreadable)?;
        db::replace_operation_step(operation, ADMISSIONS, &kept, chrono::Utc::now()).await
    })
    .await
}

/// The first of the running job's admissions that no longer holds.
async fn overtaken() -> db::Result<Option<Admission>> {
    for admission in admissions().await? {
        if admission.is_overtaken().await? {
            return Ok(Some(admission));
        }
    }
    Ok(None)
}

/// Whether somebody asked for strict access to a node that the running job has a path to since that was let through, whatever became
/// of it, or such a node has another access now. Asks the records alone, so the transaction of a write can look too.
///
/// # Errors
///
/// When the records do not read.
pub async fn is_overtaken() -> db::Result<bool> {
    Ok(overtaken().await?.is_some())
}

/// Has every path that the running job was let through judged again until no switch overtook it: by the table that the switch gave the
/// node or left it. Without a switch since then it asks nobody.
///
/// # Errors
///
/// As [`open`].
pub async fn look_again(state: &AppState) -> Result<(), JobError> {
    look_until(state, None).await
}

/// [`look_again`] that waits for a switch until `deadline` at most.
async fn look_until(state: &AppState, deadline: Option<Instant>) -> Result<(), JobError> {
    // Callers nest this deep: its state stays off their stack.
    Box::pin(async {
        while let Some(admission) = overtaken().await.map_err(db_err)? {
            if let Some(operation) = operations::running_operation() {
                for (name, seen) in &admission.nodes {
                    let last = db::firewall::last_strict_switch(name).await;
                    if last.map_err(db_err)? != seen.switch {
                        waited_for(operation, name).await?;
                    }
                }
            }
            let records = Records::load(state, None).await?;
            open_ways_until(state, records, admission.ways, deadline).await?;
        }
        Ok(())
    })
    .await
}

/// How long a job waits for a switch while something is stopped for it. A node that is there needs seconds for a whole switch.
#[cfg(not(any(test, feature = "test-fixtures")))]
const WHILE_STOPPED: Duration = Duration::from_secs(60);
#[cfg(any(test, feature = "test-fixtures"))]
const WHILE_STOPPED: Duration = Duration::from_secs(3);

/// What a job writes with its paths in one go, such as one side of a release.
#[derive(Debug, Clone, Copy)]
pub struct Write<'a> {
    /// Tells it from the job's other ones.
    pub name: &'a str,
    /// Something is already stopped for it, so it is refused when a switch does not end soon: whoever stopped that starts it again.
    pub stopped: bool,
    /// From here on nothing takes the job back for one of its paths.
    pub last: bool,
}

impl<'a> Write<'a> {
    /// The one write of a job that stopped nothing for it.
    #[must_use]
    pub const fn only(name: &'a str) -> Self {
        Self {
            name,
            stopped: false,
            last: true,
        }
    }

    fn step(&self) -> String {
        format!("firewall.began:{}", self.name)
    }
}

/// Whether the running job began with the write `name`, also before the Hub restarted.
///
/// # Errors
///
/// When the step does not read.
pub async fn has_begun(name: &str) -> Result<bool, JobError> {
    let step = Write::only(name).step();
    Ok(operations::load_step(&step).await?.is_some())
}

/// [`look_again`] right before `write`, and records in the transaction that looked last that it began. One that began before the Hub
/// restarted can have been sent, so it goes on and asks nobody. Any other one still waits and is judged then.
///
/// # Errors
///
/// As [`open`], and [`NOT_OPEN`] when something is stopped for the write and a switch takes too long: the job must not write.
pub async fn begin(state: &AppState, write: Write<'_>) -> Result<(), JobError> {
    begin_with(state, write, || Box::pin(async { Ok(()) })).await
}

/// [`begin`] for a `change` of the records that is the write itself. It is made in the same transaction, once.
///
/// # Errors
///
/// As [`begin`].
pub async fn begin_with<'a>(
    state: &AppState,
    write: Write<'_>,
    change: impl Fn() -> BoxFuture<'a, db::Result<()>> + Send + Sync,
) -> Result<(), JobError> {
    let deadline = write.stopped.then(|| Instant::now() + WHILE_STOPPED);
    while !has_begun(write.name).await? {
        look_until(state, deadline).await?;
        let begun = db::transaction(async |_| {
            if is_overtaken().await? {
                return Ok(false);
            }
            change().await?;
            let recorded = operations::record_step(&write.step(), &Value::Null).await;
            recorded.map_err(laravel::Error::msg)?;
            Ok(true)
        });
        // Outside an Operation nothing is recorded.
        if begun.await.map_err(db_err)? {
            break;
        }
    }
    if write.last {
        forget().await?;
    }
    Ok(())
}

/// Lets go of what let the running job through: it undoes what it did, and that asks for its own paths.
///
/// # Errors
///
/// When the step does not go.
pub async fn forget() -> Result<(), JobError> {
    if let Some(operation) = operations::current_operation() {
        let gone = db::delete_operation_step(operation, ADMISSIONS);
        gone.await.map_err(db_err)?;
    }
    Ok(())
}

/// [`open`] by `records`, which gave the `openings`, and checks the `existing` paths too, which the Operation uses and never
/// opens: a record or an operator's rule has to let them through.
pub(crate) async fn open_by(
    state: &AppState,
    records: Records,
    openings: Vec<Opening>,
    existing: Vec<Opening>,
) -> Result<(), JobError> {
    let ways = Ways {
        opened: openings,
        existing,
        ..Ways::default()
    };
    open_ways(state, records, ways).await
}

/// [`open_by`] for the `ways` of a proxy. The Operation keeps what they were judged by ([`look_again`]).
///
/// # Errors
///
/// As [`open`], and [`NOT_OPEN`] when no record says where one leads, and it can be a strict node.
async fn open_ways(state: &AppState, records: Records, ways: Ways) -> Result<(), JobError> {
    open_ways_until(state, records, ways, None).await
}

/// [`open_ways`] that waits for a switch until `deadline` at most.
async fn open_ways_until(
    state: &AppState,
    records: Records,
    ways: Ways,
    deadline: Option<Instant>,
) -> Result<(), JobError> {
    // Callers nest this deep: its state stays off their stack.
    let nodes = Box::pin(judge_ways(state, records, ways.clone(), deadline)).await?;
    Ok(admit(ways, nodes).await.map_err(db_err)?)
}

/// [`open_ways`]: answers what the ways were judged by on each node.
async fn judge_ways(
    state: &AppState,
    records: Records,
    ways: Ways,
    deadline: Option<Instant>,
) -> Result<BTreeMap<String, Seen>, JobError> {
    let Ways {
        opened,
        existing,
        unknown,
        serves_soon,
    } = ways;
    let opens = |records: &Records| -> Vec<Opening> {
        let new = opened.iter().filter(|opening| !records.opens(opening));
        new.cloned().collect()
    };
    // Before anybody looks for a switch, so that the strict snapshot of one that is recorded after that has them.
    let mut early = opens(&records);
    early.retain(|opening| !is_strict(&records, opening));
    hold(&records, operations::running_operation(), &early).await?;
    let used = opened.iter().chain(&existing).filter(|o| o.leaves());
    let led_to = used.map(|opening| &opening.node);
    let nodes = led_to.chain(unknown.iter().flat_map(|dial| &dial.nodes));
    let nodes: BTreeSet<String> = nodes.cloned().collect();
    let After {
        records,
        waited,
        seen,
    } = after_switches(state, records, &nodes, deadline).await?;

    let operation = operation_for(&records, opened.iter().chain(&existing))?;
    for dial in &unknown {
        let strict = |name: &&String| {
            let node = records.node(name);
            node.is_some_and(|node| node.firewall.access == Access::Strict)
        };
        if let Some(strict) = dial.nodes.iter().find(strict) {
            return Err(not_open(strict, &dial.why));
        }
    }
    // The other legacy nodes hold nobody up. One of these kept its table when the switch came to nothing, and that has to let the
    // Operation through.
    for name in &waited {
        let serves_soon = serves_soon.as_ref() == Some(name);
        let ways = (&*opened, &*existing, &*unknown);
        judge_kept(state, &records, (name, serves_soon), ways).await?;
    }
    let new = opens(&records);
    let recorded: Vec<Opening> = opened.into_iter().filter(|o| !new.contains(o)).collect();
    let (mut needed, mut unsettled) = (Vec::new(), Vec::new());
    for name in strict(&records, recorded.iter().chain(&existing)) {
        let node = records.node(&name).ok_or("a strict node is on record")?;
        let there = |openings: &[Opening]| -> Vec<Opening> {
            let there = openings.iter().filter(|o| o.node == name);
            there.cloned().collect()
        };
        let (recorded, existing) = (there(&recorded), there(&existing));
        // Only a report says which ports are SSH's. Until the first one the node itself is asked.
        let asks_ssh = |o: &Opening| o.path == Path::Host && o.protocol == Protocol::Tcp;
        let ssh = recorded.iter().chain(&existing).any(asks_ssh);
        let table = snapshot::held_by(state, node, &records).await?;
        match table.filter(|table| table.ssh_ports.is_some() || !ssh) {
            Some(table) => {
                judge(&records, &name, &table, &recorded)?;
                judge_existing(&records, &name, &table, &existing)?;
            }
            None => {
                needed.extend(recorded);
                unsettled.extend(existing);
            }
        }
    }
    // Nothing is opened, or waited for, when nobody could come through.
    let used = new.iter().chain(&unsettled);
    for opening in used.filter(|o| is_strict(&records, o)) {
        let sources = records.sources(opening);
        sources.map_err(|why| not_open(&opening.node, &why))?;
    }
    hold(&records, operation, &new).await?;
    needed.extend(new);
    let nodes = strict(&records, needed.iter().chain(&unsettled));
    if nodes.is_empty() {
        return Ok(seen);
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
        judge_existing(&records, node, &table, &unsettled)?;
    }
    Ok(seen)
}

/// What [`after_switches`] found once no switch was on its way.
struct After {
    /// With the access that each node has then.
    records: Records,
    /// The nodes that the Operation ever waited for: also for an earlier path, or before the Hub restarted.
    waited: BTreeSet<String>,
    seen: BTreeMap<String, Seen>,
}

fn waited_step(node: &str) -> String {
    format!("firewall.waited:{node}")
}

/// Records that a switch of `node` to strict access held `operation` up, or overtook it.
async fn waited_for(operation: Uuid, node: &str) -> Result<(), JobError> {
    let (step, now) = (waited_step(node), chrono::Utc::now());
    let recorded = db::put_operation_step(operation, &step, &Value::Null, now);
    Ok(recorded.await.map_err(db_err)?)
}

/// Waits until every switch of one of `nodes` to strict access that somebody asked for is over, however long its node is away. A failed
/// or refused switch leaves its node legacy. With a `deadline` it waits no longer than that.
///
/// # Errors
///
/// [`NO_OPERATION`] outside an Operation, which has to wait for one, a cancel meanwhile, and [`NOT_OPEN`] at the `deadline`.
async fn after_switches(
    state: &AppState,
    records: Records,
    nodes: &BTreeSet<String>,
    deadline: Option<Instant>,
) -> Result<After, JobError> {
    // The switches and what the nodes are belong together, so nothing comes in between.
    let look = async || {
        let looked = db::transaction(async |_| {
            let (mut switching, mut rows) = (BTreeSet::new(), Vec::new());
            for name in nodes {
                if db::firewall::becomes_strict(name).await? {
                    switching.insert(name.clone());
                }
                if let Some(node) = db::get_node(name).await? {
                    let seen = Seen::of(&node).await?;
                    rows.push((node, seen));
                }
            }
            Ok((switching, rows))
        });
        Ok::<_, JobError>(looked.await.map_err(db_err)?)
    };
    let operation = operations::running_operation();
    let mut waited = BTreeSet::new();
    let (mut switching, mut rows) = look().await?;
    if !switching.is_empty() {
        let operation = operation.ok_or_else(no_operation)?;
        cancel::wait(async {
            // The end of an Operation releases what it holds, and so does whoever settles an open switch in the node's queue.
            let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            let mut releases = state.locks.releases(left);
            loop {
                for node in &switching {
                    waited_for(operation, node).await?;
                }
                waited.append(&mut switching);
                (switching, rows) = look().await?;
                if switching.is_empty() {
                    return Ok(());
                }
                if !releases.next().await && deadline.is_some() {
                    return Err(still_switching(&switching));
                }
            }
        })
        .await?;
    }
    if let Some(operation) = operation {
        for node in nodes {
            let step = waited_step(node);
            let step = db::operation_step(operation, &step).await;
            waited.extend(step.map_err(db_err)?.map(|_| node.clone()));
        }
    }
    let seen = rows
        .iter()
        .map(|(node, seen)| (node.name.clone(), seen.clone()));
    let seen = seen.collect();
    let rows = rows.into_iter().map(|(node, _)| node).collect();
    Ok(After {
        records: records.with_firewalls(rows),
        waited,
        seen,
    })
}

/// The end of a wait that something is stopped for.
fn still_switching(nodes: &BTreeSet<String>) -> JobError {
    let nodes: Vec<_> = nodes.iter().map(String::as_str).collect();
    JobError::coded(
        NOT_OPEN,
        format_args!(
            "a switch to strict access is still on its way on {}, and what stopped for this Operation does not wait for it any longer: run it again once the switch is over",
            nodes.join(", ")
        ),
    )
}

/// Checks that the table which the legacy `node` kept lets those of the opened, existing and unknown connections through that lead to it: its
/// operator rules first, then what it opens by itself, also for a role that the Operation is about to bring when the node
/// `serves_soon`. A strict node is judged by its own table later.
///
/// # Errors
///
/// [`NOT_OPEN`] when it does not, or when nobody can tell which rules the node has.
async fn judge_kept(
    state: &AppState,
    records: &Records,
    (node, serves_soon): (&str, bool),
    (opened, existing, unknown): (&[Opening], &[Opening], &[UnknownDial]),
) -> Result<(), JobError> {
    let kept = |why: &str| {
        JobError::coded(
            NOT_OPEN,
            format_args!(
                "node {node} kept legacy access, and does not let the path through: {why}"
            ),
        )
    };
    let Some(record) = records.node(node) else {
        return Ok(());
    };
    if record.firewall.access == Access::Strict {
        return Ok(());
    }
    let rules = snapshot::kept_rules(record).await?;
    let rules = rules.ok_or_else(|| kept("it holds a firewall this Hub never sent it"))?;
    // Beside an active `ufw` the table drops nothing but what a rule denies.
    let told = state.node_states.latest(node);
    let told = told.and_then(|report| report.firewall);
    let coexists = told.is_some_and(|firewall| firewall.mode == PolicyMode::Coexist);
    let known = opened.iter().map(|opening| (opening, false));
    let ways = known.chain(existing.iter().map(|o| (o, o.consumer.is_none())));
    for (opening, any_source) in ways.filter(|(o, _)| o.node == node && o.leaves()) {
        let opens = |source| coexists || records.legacy_opens(opening, source, serves_soon);
        let sources = records.sources(opening);
        sources
            .and_then(|from| admission::legacy_admits(&rules, opening, &from, any_source, opens))
            .map_err(|why| kept(&why))?;
    }
    // Nobody knows as whom the proxy comes to these, or on which network, so it has to get in as anyone.
    for dial in unknown
        .iter()
        .filter(|dial| dial.nodes.iter().any(|name| name == node))
    {
        let opening = records.anyones(record, dial);
        let opens = |source| coexists || records.legacy_opens(&opening, source, serves_soon);
        admission::legacy_admits(&rules, &opening, &[], true, opens).map_err(|why| kept(&why))?;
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

/// [`keep`] for every way that the web side of `instance` on `consumer` has now, while it moves to another node: to its attachments
/// in `access` ([`open_access`]), to the websocket listener on the node `listener`, which it was given last, and to what its unfinished
/// environments may use.
///
/// # Errors
///
/// As [`keep`].
pub async fn keep_web_side(
    state: &AppState,
    (instance, consumer): (i64, &str),
    access: &Value,
    known: &[EndpointNode],
    listener: Option<&str>,
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let used = records.web_side((instance, consumer), access, known, listener);
    keep(state, used).await
}

/// Makes sure that the Caddy of a Route's node can use the new or changed `route` before it gets it: its way to where it will
/// really dial the upstream and, for a public Route, its own web ports from everywhere. An upstream on the node itself, or
/// outside the fleet, needs nothing.
///
/// Only the port that a Process publishes is opened, as the record of the Route does later. Any other one has to be admitted
/// already.
///
/// # Errors
///
/// As [`open`], and [`NOT_OPEN`] when no record says how the proxy dials a strict node, or which.
pub async fn open_route(state: &AppState, route: &Route) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let mut ways = proxy(&records, &route.node, std::slice::from_ref(route));
    if route.publication == "public" {
        ways.opened.extend(records.public_web(&route.node, false));
    }
    open_ways(state, records, ways).await
}

/// Makes sure that the Router of its Cluster reaches `member`, before that gets a new private site: the Router proxies to it once
/// the Route is on record. Nothing opens that way for the Operation, so a record or an operator's rule has to. The caller holds the
/// Cluster.
///
/// # Errors
///
/// As [`open_route`].
pub async fn open_routed_member(state: &AppState, member: &str) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let ways = ways(records.router_dial(member));
    open_ways(state, records, ways).await
}

/// [`open_route`] on `to` for all the public `routes` that the `ingress` role takes there from `from`. The web ports of `to`
/// count without a Route too: it is about to be the way in. `from` keeps every way to the upstreams that a record gives it until
/// the relocation ended: it serves the Routes until the switch, and withdraws them after it.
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
    let mut ways = proxy(&records, to, routes);
    ways.opened.extend(records.public_web(to, true));
    ways.serves_soon = Some(to.to_owned());
    let used = dials(&records, from, routes).filter_map(|dial| match dial {
        Dial::Recorded(way) => Some(way),
        Dial::Existing(way) => records.opens(&way).then_some(way),
        Dial::Unknown(_) => None,
    });
    keep(state, used.collect()).await?;
    open_ways(state, records, ways).await
}

/// Opens the web ports of `to` from everywhere, before a public Route that `from` serves itself moves there with its Instance, and
/// keeps those of `from` until the move ended: visitors come to it until its Caddy lets go.
///
/// # Errors
///
/// As [`open`].
pub async fn open_moving_web(state: &AppState, from: &str, to: &str) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let (kept, opened) = (
        records.public_web(from, false),
        records.public_web(to, false),
    );
    keep(state, kept).await?;
    open_by(state, records, opened, Vec::new()).await.map(drop)
}

/// Opens `destination` to every node that runs an Instance, or its workers, with database server `server` attached, before it moves
/// there and answers at `address`. Those ways to it where it is now stay until the move ended.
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
    let opened = records.moved_server(server, destination, address);
    keep(state, records.current_server(server)).await?;
    open_by(state, records, opened, Vec::new()).await.map(drop)
}

/// Makes sure that the sites `node` serves now still reach their upstreams once it holds the Cluster configuration that the
/// records give, before it is sent that: Caddy changes the dial of all of them at once. Reads and asks alone, and changes nothing
/// in what `node` serves.
///
/// # Errors
///
/// As [`open_route`], and [`NOT_OPEN`] when a site would lose its upstream because the private DNS does not lead there.
pub async fn open_served_routes(state: &AppState, node: &str) -> Result<(), JobError> {
    let records = Records::load(state, None).await?.with_current_config(node);
    let served = served(node).await?;
    reached(&records, node, &served)?;
    let ways = proxy(&records, node, &served);
    // Callers nest this deep: its state stays off their stack.
    Box::pin(open_ways(state, records, ways)).await
}

/// [`open_served_routes`] for a `node` that may still have proxies which no record gives it. It keeps them too while the private
/// DNS leads the clients of their names to `node`.
///
/// # Errors
///
/// As [`open_served_routes`].
pub async fn open_kept_routes(state: &AppState, node: &str) -> Result<(), JobError> {
    let records = Records::load(state, None).await?.with_current_config(node);
    if let Some(name) = records.led_back(node).first() {
        return Err(lost(name, node));
    }
    drop(records);
    open_served_routes(state, node).await
}

/// [`open_served_routes`] for the configuration that `node` gets once `change` is on record, before that is. A way that only the
/// changed records give is opened for the Operation, and one that the sites use now stays open until it ended. The clients of the
/// private names of a member that is `leaving` have to be led to it afterwards.
///
/// # Errors
///
/// As [`open_served_routes`], and why `change` cannot be recorded.
pub async fn open_planned_routes(
    state: &AppState,
    node: &str,
    leaving: Option<&str>,
    change: impl AsyncFnOnce() -> db::Result<()>,
) -> Result<(), JobError> {
    let planned = Box::pin(Records::planned(state, change)).await?;
    let planned = planned.with_current_config(node);
    let served = served(node).await?;
    reached(&planned, node, &served)?;
    if let Some(name) = leaving.and_then(|member| planned.unserved_names(member).pop()) {
        return Err(lost(name, node));
    }
    let records = Records::load(state, None).await?;
    // One that may still have proxies of an earlier configuration keeps them as [`open_kept_routes`] says.
    if records.is_pending(node)
        && let Some(name) = planned.led_back(node).first()
    {
        return Err(lost(name, node));
    }
    let ways = proxy(&planned, node, &served);
    let (given, existing) = ways
        .existing
        .into_iter()
        .partition::<Vec<_>, _>(|way| planned.opens(way));
    let used = dials(&records, node, &served).filter_map(|dial| match dial {
        Dial::Recorded(way) | Dial::Existing(way) => records.opens(&way).then_some(way),
        Dial::Unknown(_) => None,
    });
    keep(state, used.collect()).await?;
    let ways = Ways {
        opened: ways.opened.into_iter().chain(given).collect(),
        existing,
        ..ways
    };
    Box::pin(open_ways(state, records, ways)).await
}

/// Whether a site that `node` serves proxies to the private production name of another node. A Router that kept its configuration
/// dials that node itself for it.
///
/// # Errors
///
/// When the Routes do not read.
pub async fn proxies_private_names(node: &str) -> Result<bool, JobError> {
    for route in served(node).await? {
        let upstream = route.upstream.as_deref().map(UpstreamUrl::parse);
        let Some(Ok(upstream)) = upstream.filter(|_| route.restricted_proxy.is_none()) else {
            continue;
        };
        if let Some(name) = upstream.production_host()
            && let Some(named) = db::routes::by_domain(name).await.map_err(db_err)?
            && named.publication == "private"
            && named.node != node
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The Routes whose sites `node` serves now. One that is being removed answers until its node confirmed that.
async fn served(node: &str) -> Result<Vec<Route>, JobError> {
    let mut served = db::routes::on_node(node).await.map_err(db_err)?;
    served.retain(|route| !["pending", "failed"].contains(&route.status.as_str()));
    Ok(served)
}

/// Refuses a configuration of `node` after which nothing leads one of the `served` sites to its upstream, whatever the access of the
/// node behind it.
fn reached(records: &Records, node: &str, served: &[Route]) -> Result<(), JobError> {
    let lost_upstream = served.iter().find_map(|route| {
        let upstream = route.upstream.as_deref()?;
        let lost = route.restricted_proxy.is_none() && records.needs_proxy(node, upstream);
        lost.then_some(upstream)
    });
    lost_upstream.map_or(Ok(()), |upstream| Err(lost(upstream, node)))
}

fn lost(name: &str, node: &str) -> JobError {
    JobError::coded(
        NOT_OPEN,
        format_args!(
            "the private DNS does not lead to the node behind {name}, which only the present proxy of node {node} reaches"
        ),
    )
}

/// The ways of a proxy to its upstreams.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Ways {
    /// Those that the records of its Routes give, or will.
    opened: Vec<Opening>,
    /// Those that something else has to give.
    existing: Vec<Opening>,
    /// Those of which no record says which node they lead to, or how.
    unknown: Vec<UnknownDial>,
    /// The node to which the Operation brings a role whose sites Caddy serves, with its web ports.
    serves_soon: Option<String>,
}

/// Everywhere that the Caddy of `node` may dial for the upstreams of `routes`.
fn dials<'a>(
    records: &'a Records,
    node: &'a str,
    routes: &'a [Route],
) -> impl Iterator<Item = Dial> + 'a {
    routes.iter().flat_map(move |route| {
        let upstream = route.upstream.as_deref();
        let restricted = route.restricted_proxy.is_some();
        upstream.map_or_else(Vec::new, |upstream| {
            records.dial(node, upstream, restricted)
        })
    })
}

/// The ways of the Caddy of `node` to the upstreams of `routes`.
fn proxy(records: &Records, node: &str, routes: &[Route]) -> Ways {
    ways(dials(records, node, routes))
}

/// [`proxy`] for these `dials`.
fn ways(dials: impl IntoIterator<Item = Dial>) -> Ways {
    let mut ways = Ways::default();
    for dial in dials {
        match dial {
            Dial::Recorded(opening) => ways.opened.push(opening),
            Dial::Existing(opening) => ways.existing.push(opening),
            Dial::Unknown(dial) => ways.unknown.push(dial),
        }
    }
    ways
}

/// Opens the ports that an extension is about to use. Those on record stay open until the running Operation ended as well: it can
/// replace what the record stands for, such as the container of an exporter.
///
/// # Errors
///
/// As [`open`].
pub async fn open_extension(
    state: &AppState,
    exposures: &[orbit_extension::NodeExposure],
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let openings = exposures.iter().flat_map(|e| records.extension_openings(e));
    let openings: Vec<Opening> = openings.collect();
    let operation = operation_for(&records, &openings)?;
    let recorded = openings.iter().filter(|o| records.opens(o)).cloned();
    hold(&records, operation, &recorded.collect::<Vec<_>>()).await?;
    open_by(state, records, openings, Vec::new()).await
}

/// [`keep`] for ports that an extension uses.
///
/// # Errors
///
/// As [`keep`].
pub async fn keep_extension(
    state: &AppState,
    exposures: &[orbit_extension::NodeExposure],
) -> Result<(), JobError> {
    let records = Records::load(state, None).await?;
    let openings = exposures.iter().flat_map(|e| records.extension_openings(e));
    keep(state, openings.collect()).await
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
    open_by(state, records, opened, Vec::new()).await.map(drop)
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
fn strict<'a>(
    records: &Records,
    openings: impl IntoIterator<Item = &'a Opening>,
) -> BTreeSet<String> {
    let strict = openings.into_iter().filter(|o| is_strict(records, o));
    strict.map(|opening| opening.node.clone()).collect()
}

/// The running Operation, which `openings` end with. Without one only legacy nodes are fine: they need none.
fn operation_for<'a>(
    records: &Records,
    openings: impl IntoIterator<Item = &'a Opening>,
) -> Result<Option<Uuid>, JobError> {
    let operation = operations::running_operation();
    if operation.is_none() && openings.into_iter().any(|o| is_strict(records, o)) {
        return Err(no_operation());
    }
    Ok(operation)
}

fn no_operation() -> JobError {
    JobError::coded(
        NO_OPERATION,
        "only an Operation opens a path to a strict node",
    )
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
    held_paths::hold(operation, &used(records, openings))
        .await
        .map_err(|error| db_err(error).into())
}

/// Those of `openings` that need a path and let someone in.
pub(crate) fn used(records: &Records, openings: &[Opening]) -> Vec<Opening> {
    let used = |o: &&Opening| o.leaves() && records.sources(o).is_ok();
    openings.iter().filter(used).cloned().collect()
}

/// What a failed order that carries the firewall of `node` beside its own work means for an Operation that needs a path there: a
/// strict node that did not take its firewall did not open the path. Any other failure stays as it is.
///
/// # Errors
///
/// When the record of the node does not read.
pub async fn refused_beside(node: &str, error: JobError) -> Result<JobError, JobError> {
    if error.code() == NOT_OPEN || !error.code().starts_with("firewall.") {
        return Ok(error);
    }
    let record = db::get_node(node).await.map_err(db_err)?;
    if record.is_none_or(|node| node.firewall.access != Access::Strict) {
        return Ok(error);
    }
    Ok(not_open(node, &format!("{} ({error})", error.code())))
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

/// [`judge`] for those of the `existing` connections that lead to `node`. Nothing opens them for the Operation. What another one holds
/// open ends with that one, so only a record or an operator's rule counts. One without a consumer has to be let through from
/// wherever it comes.
fn judge_existing(
    records: &Records,
    node: &str,
    table: &Table,
    existing: &[Opening],
) -> Result<(), JobError> {
    let mut rules = table.clone();
    rules.snapshot.exposures.clear();
    let to_node = existing.iter().filter(|o| o.node == node && o.leaves());
    for opening in to_node {
        let table = if records.opens(opening) {
            table
        } else {
            &rules
        };
        if opening.consumer.is_some() {
            judge(records, node, table, std::slice::from_ref(opening))?;
        } else {
            admission::admits_any_source(table, opening).map_err(|why| not_open(node, &why))?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "paths_tests.rs"]
mod tests;
