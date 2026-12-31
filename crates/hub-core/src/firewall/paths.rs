//! Opens a new path before an Operation uses it.
//!
//! [`open`] saves a path that no record gives for the running Operation and, for each `strict` node it leads to, waits until
//! that node said it applied the snapshot that opens it. The path ends with the Operation (`db::held_paths`); by then the Hub's records
//! name what the Operation set up, or the attachment it left unfinished has the path. A `legacy` node admits the path anyway, so nothing waits for it, and it gets the
//! exposure with the next derivation. A path that ended closes with the next derivation too.
//!
//! Every way to open a path goes through [`admit`], which orders it with the switches of its nodes to strict access:
//!
//! - While one is announced, queued, running or unsettled, whoever opens a path there waits, before anything is recorded or sent. A
//!   Hub restart changes nothing about that: the switch is on record, and so is that the Operation waited.
//! - Then the table that came out of it decides, also when the node kept legacy access: an operator's deny counts there too. That goes
//!   for everything that this Operation opens on that node until it ends.
//! - What it gets is an [`Admission`]. Its holder keeps it until the last write that depends on the path is done, and no switch to
//!   strict access begins before that. A job with several of them, or one that stops something in between, takes it for all
//!   ([`during`], [`Admission::lasts`]), also over a Hub restart: it never waits for a switch, nor is refused by it, halfway.
//! - Whoever takes a Cluster or a node's Route sends first tries that and the admission together ([`unlocked`]). When a switch comes first
//!   it has neither while it waits: an Operation that is admitted already can need them, and the switch waits for that one.
//! - Whoever cannot keep it that long opens the same ways again right before the write, all of them, also those that a record gives. A
//!   switch can have come and gone in between.

use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use orbit_proto::cluster::UpstreamUrl;
use orbit_proto::firewall::exposure::{Access, Path, Protocol, Zone};
use orbit_proto::{BUS_ROLE, MailTarget, rpc};
use serde_json::{Value, json};
use uuid::Uuid;

use super::admission::{self, Origin, Table};
pub use super::exposures::Opening;
use super::exposures::{Dial, EndpointNode, Records};
use super::snapshot::{self, switch};
use crate::AppState;
use crate::db::routes::Route;
use crate::db::{self, firewall as fdb, held_paths};
use crate::locks::paths::PathAdmission;
use crate::node_id::NodeId;
use crate::operations::{self, JobError, db_err};

/// A strict node does not let a connection through that an Operation is about to use, or did not say so.
pub const NOT_OPEN: &str = "firewall.path_not_open";
/// Something outside an Operation asked for a path to a strict node. Nothing would close it.
pub const NO_OPERATION: &str = "firewall.path_without_operation";

/// The service of the staged broker store on the source of a `nats` relocation.
pub const HANDOFF: &str = "broker-handoff";

/// What [`admit`] fails with where it must not wait. [`unlocked`] waits then, so nobody else sees it.
const BEHIND_SWITCH: &str = "firewall.path_behind_switch";

tokio::task_local! {
    /// What is tried here, by whoever must not wait for a switch meanwhile ([`without_waiting`]).
    static ATTEMPT: Arc<Attempt>;
}

#[derive(Default)]
struct Attempt {
    /// What the attempts before this one waited for.
    awaited: Mutex<BTreeSet<NodeId>>,
    /// The nodes whose switch comes first.
    behind: Mutex<BTreeSet<NodeId>>,
}

/// The nodes whose switch to strict access somebody waited for, or that ended since what they do began. Their tables judge every path that
/// is opened then, also with legacy access. An Operation has that on record. Whoever tries again without one has to pass this on.
#[derive(Debug, Default)]
pub struct Awaited(BTreeSet<NodeId>);

impl Awaited {
    /// Adds the nodes whose switch to strict access ended after `began`, or has yet to: whoever goes on with what began then may have waited
    /// for them before the Hub restarted.
    ///
    /// # Errors
    ///
    /// When the records do not read.
    pub async fn since(&mut self, began: DateTime<Utc>) -> db::Result<()> {
        self.0.extend(fdb::switches_since(began).await?);
        Ok(())
    }
}

/// The nodes whose switch to strict access comes before what somebody tried.
#[must_use]
pub(crate) struct Behind(BTreeSet<NodeId>);

impl Behind {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Waits until the switches are over. The caller has let go of its claims.
    ///
    /// # Errors
    ///
    /// A cancel while it waits, or when the records do not read.
    pub async fn resolved(self, state: &AppState) -> Result<(), JobError> {
        switch::resolved(state, operations::running_operation(), &self.0).await
    }
}

/// Runs `attempt`, which never waits for a switch to strict access: where one comes first it fails. Then what it did counts for nothing,
/// whatever it answers, and the next one has to pass the tables of what is `awaited` by then. Inside of another one that is for the outer
/// one to find.
pub(crate) async fn without_waiting<T>(
    awaited: &mut Awaited,
    attempt: impl Future<Output = T>,
) -> (T, Behind) {
    let nested = ATTEMPT.try_with(|outer| {
        let mut known = outer.awaited.lock().expect("awaited switches");
        known.extend(awaited.0.iter().copied());
    });
    if nested.is_ok() {
        return (attempt.await, Behind(BTreeSet::new()));
    }
    let this = Arc::new(Attempt {
        awaited: Mutex::new(awaited.0.clone()),
        ..Attempt::default()
    });
    let out = ATTEMPT.scope(Arc::clone(&this), attempt).await;
    let nodes = std::mem::take(&mut *this.behind.lock().expect("switches that come first"));
    awaited.0.extend(nodes.iter().copied());
    (out, Behind(nodes))
}

/// Takes the claims that `attempt` takes, on a Cluster or a node's Route sends, together with the admission that it needs under them. While
/// a switch to strict access comes first it lets go of all of that, waits, and tries again from the start. So `attempt` changes nothing
/// that another try would not do again, and what depends on it comes after this.
///
/// # Errors
///
/// Those of `attempt`, and a cancel while it waits.
pub async fn unlocked<T, F>(state: &AppState, attempt: impl Fn() -> F) -> Result<T, JobError>
where
    F: Future<Output = Result<T, JobError>>,
{
    unlocked_since(state, &mut Awaited::default(), attempt).await
}

/// [`unlocked`] for whoever `awaited` switches before, and answers there what this waited for too.
///
/// # Errors
///
/// As [`unlocked`].
pub async fn unlocked_since<T, F>(
    state: &AppState,
    awaited: &mut Awaited,
    attempt: impl Fn() -> F,
) -> Result<T, JobError>
where
    F: Future<Output = Result<T, JobError>>,
{
    loop {
        let (out, behind) = without_waiting(awaited, Box::pin(attempt())).await;
        if behind.is_empty() {
            return out;
        }
        drop(out);
        behind.resolved(state).await?;
    }
}

/// The right to use the paths that an Operation just opened, or found open. No switch of one of their nodes to strict access begins
/// before it is dropped.
#[must_use = "a switch to strict access can come first as soon as the admission is dropped"]
pub struct Admission {
    state: AppState,
    operation: Option<Uuid>,
    nodes: BTreeSet<NodeId>,
    /// The nodes with strict access, and those whose switch to it the Operation waited for at any time, as far as this leads to them.
    strict: BTreeSet<String>,
    awaited: BTreeSet<String>,
    _order: PathAdmission,
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admission")
            .field("operation", &self.operation)
            .field("strict", &self.strict)
            .field("awaited", &self.awaited)
            .finish_non_exhaustive()
    }
}

impl Admission {
    /// Whether a switch to strict access that this waited for, now or before, decided about a node: what was known of the ways there may
    /// not hold any more.
    #[must_use]
    pub fn waited(&self) -> bool {
        !self.awaited.is_empty()
    }

    /// Keeps the admission until [`end_lasting`], whatever the Operation does meanwhile, or until it ends. After a Hub restart in between it
    /// has it again before anybody can ask for a switch.
    ///
    /// # Errors
    ///
    /// When it is not recorded. Then it is over.
    pub async fn lasts(self) -> Result<(), JobError> {
        let nodes: Vec<String> = self.nodes.iter().map(ToString::to_string).collect();
        operations::record_step(fdb::ADMITTED, &json!(nodes)).await?;
        self.until_end();
        Ok(())
    }

    /// Keeps the admission in this Hub until [`end_lasting`]. Outside of an Operation it is over.
    fn until_end(self) {
        if let Some(operation) = self.operation {
            let nodes = self.nodes.iter().copied();
            self.state.locks.restore_paths(operation, nodes);
        }
    }
}

/// Ends the admission that [`Admission::lasts`]. Ending it again does nothing.
pub async fn end_lasting(state: &AppState) {
    if let Err(error) = operations::record_step(fdb::ADMITTED_ENDED, &Value::Null).await {
        // A restart gives it back until the Operation ends.
        tracing::warn!(%error, "could not record that an Operation used its paths");
    }
    if let Some(operation) = operations::running_operation() {
        state.locks.end_restored_paths(operation);
    }
}

/// Runs `job`, which uses the paths of `admission` in more than one write, and ends the admission with it. A job without one uses no path.
///
/// # Errors
///
/// Those of `job`, and when the admission is not recorded: then nothing of `job` ran.
pub async fn during<T>(
    state: &AppState,
    admission: Option<Admission>,
    job: impl Future<Output = Result<T, JobError>>,
) -> Result<T, JobError> {
    let Some(admission) = admission else {
        return job.await;
    };
    admission.lasts().await?;
    let done = job.await;
    end_lasting(state).await;
    done
}

/// What somebody is about to use, by the records that say so.
#[derive(Default)]
pub(crate) struct Ways {
    /// Those that the records of what the Operation sets up give, or will. A new one is opened for it.
    opened: Vec<Opening>,
    /// Those that something else has to give: a record, or an operator's rule.
    existing: Vec<Opening>,
    /// Those in use already, which stay until the Operation ended, whatever the records say by then.
    kept: Vec<Opening>,
    /// Those that no record tells.
    unknown: Vec<Unknown>,
    /// Nodes that a switch to strict access must not come to in between either.
    nodes: Vec<String>,
}

/// A connection to a node that no record tells enough about.
struct Unknown {
    node: String,
    why: String,
    /// The port and, unless that is a name, the address that the proxy dials, when its upstream names them.
    at: Option<(u16, Option<IpAddr>)>,
}

impl Ways {
    pub fn opened(opened: Vec<Opening>) -> Self {
        Self {
            opened,
            ..Self::default()
        }
    }

    /// The nodes that they lead to.
    fn targets(&self, records: &Records) -> BTreeMap<NodeId, String> {
        let openings = [&self.opened, &self.existing];
        let openings = openings.into_iter().flatten().filter(|o| o.leaves());
        let unknown = self.unknown.iter().map(|unknown| &unknown.node);
        let names = openings.map(|o| &o.node).chain(unknown).chain(&self.nodes);
        names
            .filter_map(|name| Some((records.node(name)?.id, name.clone())))
            .collect()
    }
}

/// The records as they were just read, and what somebody is about to use by them. That is planned again after a wait: then they can
/// say something else.
pub(crate) type Planned = Result<(Records, Ways), JobError>;

/// Admits the running Operation to every node that `plan` leads to. While one of them is about to get strict access, it waits for the end of
/// that, however long the node is away, and plans again.
async fn admit<P>(
    state: &AppState,
    plan: impl Fn() -> P,
) -> Result<(Admission, Records, Ways), JobError>
where
    P: Future<Output = Planned>,
{
    let operation = operations::running_operation();
    let mut awaited = match operation {
        Some(operation) => fdb::awaited_switches(operation).await.map_err(db_err)?,
        None => BTreeSet::new(),
    };
    // Whoever tries again waited already, with or without an Operation that has it on record.
    let _ = ATTEMPT.try_with(|this| {
        awaited.extend(this.awaited.lock().expect("awaited switches").iter());
    });
    loop {
        let seen = state.locks.strict_switches();
        let (records, ways) = plan().await?;
        let targets = ways.targets(&records);
        let nodes = records.fleet.nodes.iter();
        let waits = |node: &&db::Node| {
            targets.contains_key(&node.id)
                && (switch::is_open_to_strict(node)
                    || state.locks.is_behind_switch(operation, node.id))
        };
        let waits: BTreeSet<NodeId> = nodes.filter(waits).map(|node| node.id).collect();
        if waits.is_empty() {
            let nodes = targets.keys().copied();
            // None when a switch was announced, or ended, since the records were read.
            let Some(order) = state.locks.admit_paths(operation, nodes, seen) else {
                continue;
            };
            let has = |with: &dyn Fn(&db::Node) -> bool| {
                let nodes = records.fleet.nodes.iter();
                let there = nodes.filter(|node| targets.contains_key(&node.id) && with(node));
                there.map(|node| node.name.clone()).collect()
            };
            let admission = Admission {
                state: state.clone(),
                operation,
                strict: has(&|node| node.firewall.access == Access::Strict),
                awaited: has(&|node| awaited.contains(&node.id)),
                nodes: targets.into_keys().collect(),
                _order: order,
            };
            return Ok((admission, records, ways));
        }
        drop((records, ways));
        if let Some(operation) = operation {
            for node in &waits {
                fdb::await_switch(operation, *node).await.map_err(db_err)?;
            }
        }
        let elsewhere = ATTEMPT.try_with(|this| {
            let mut behind = this.behind.lock().expect("switches that come first");
            behind.extend(waits.iter().copied());
        });
        if elsewhere.is_ok() {
            return Err(JobError::coded(
                BEHIND_SWITCH,
                "a switch to strict access comes first",
            ));
        }
        switch::resolved(state, operation, &waits).await?;
        awaited.extend(waits);
    }
}

/// Makes sure that the running Operation can use `openings`: each strict node they lead to lets the connection through, by its
/// own word. An operator's deny comes before an exposure.
///
/// A path that no record gives is opened for the Operation and waits for its node to apply the snapshot with it. One that a
/// record gives already opens nothing. A node that settled on the current records is judged by the table it holds and can be
/// away. Any other one may have yet to hear of the path, so that waits for it too.
///
/// # Errors
///
/// [`NOT_OPEN`] when a strict node does not confirm a path, or would still drop it, and when a node whose switch to strict access
/// this waited for kept legacy access and an operator's rule that drops it. The Operation's end takes it back.
/// [`NO_OPERATION`] outside an Operation, when one of the nodes is strict. A cancel while it waits for a switch.
pub async fn open(state: &AppState, openings: Vec<Opening>) -> Result<Admission, JobError> {
    let openings = &openings;
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        Ok((records, Ways::opened(openings.clone())))
    };
    open_by(state, plan).await
}

/// [`open`] for what `plan` says, and checks its `existing` paths too, which the Operation uses and never opens: a record or an
/// operator's rule has to let them through.
pub(crate) async fn open_by<P>(
    state: &AppState,
    plan: impl Fn() -> P,
) -> Result<Admission, JobError>
where
    P: Future<Output = Planned>,
{
    // Callers nest this deep: its state stays off their stack.
    let (admission, records, ways) = Box::pin(admit(state, plan)).await?;
    Box::pin(check(state, &admission, records, ways)).await?;
    Ok(admission)
}

/// Has a record of the paths in `plan` wait like a use of them, while nothing uses them yet: whoever does so later opens them. A node with
/// strict access is asked only then. But a switch that this waited for has to leave them open, or nothing is recorded.
///
/// # Errors
///
/// As [`open`], after such a wait alone.
pub(crate) async fn before_record<P>(
    state: &AppState,
    plan: impl Fn() -> P,
) -> Result<Admission, JobError>
where
    P: Future<Output = Planned>,
{
    let (admission, records, ways) = Box::pin(admit(state, plan)).await?;
    if !admission.awaited.is_empty() {
        Box::pin(check(state, &admission, records, ways)).await?;
    }
    Ok(admission)
}

/// [`open_by`], recorded as `step`: when the Operation did that already for the same `what`, also before a Hub restart, and no node got
/// strict access and no switch was waited for since, it is only admitted again and asks nobody.
pub(crate) async fn open_once<P>(
    state: &AppState,
    step: &str,
    what: Value,
    plan: impl Fn() -> P,
) -> Result<Admission, JobError>
where
    P: Future<Output = Planned>,
{
    let (admission, records, ways) = Box::pin(admit(state, plan)).await?;
    let done = json!({"paths": what, "strict": admission.strict, "awaited": admission.awaited});
    // A recorded step stays as it is, so what a switch changed gets another one.
    let mut free = step.to_owned();
    for time in 2.. {
        match operations::load_step(&free).await? {
            Some(earlier) if earlier == done => return Ok(admission),
            Some(_) => free = format!("{step}.{time}"),
            None => break,
        }
    }
    Box::pin(check(state, &admission, records, ways)).await?;
    operations::record_step(&free, &done).await?;
    Ok(admission)
}

/// Admits the running Operation to `nodes` for a write that it can no longer be refused: the paths were checked before the work that
/// this one completes. It waits for a switch that came first, and has nothing to wait for while an earlier admission lasts.
///
/// # Errors
///
/// A cancel while it waits, or when the records do not read.
pub async fn admit_again(state: &AppState, nodes: &[&str]) -> Result<Admission, JobError> {
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let ways = Ways {
            nodes: nodes.iter().map(|&node| node.to_owned()).collect(),
            ..Ways::default()
        };
        Ok((records, ways))
    };
    let (admission, ..) = Box::pin(admit(state, plan)).await?;
    Ok(admission)
}

/// [`admit_again`] for whoever knew at `began` what the ways to `nodes` let through. [`Admission::waited`] then also tells of a switch that
/// ended since, before this could wait for it.
///
/// # Errors
///
/// As [`admit_again`].
pub async fn admit_since(
    state: &AppState,
    nodes: &[&str],
    began: DateTime<Utc>,
) -> Result<Admission, JobError> {
    let mut awaited = Awaited::default();
    awaited.since(began).await.map_err(db_err)?;
    unlocked_since(state, &mut awaited, || admit_again(state, nodes)).await
}

/// Opens and checks `ways` for the holder of `admission`.
async fn check(
    state: &AppState,
    admission: &Admission,
    records: Records,
    ways: Ways,
) -> Result<(), JobError> {
    let Ways {
        opened: openings,
        existing,
        kept,
        unknown,
        nodes: _,
    } = ways;
    let was_awaited = |node: &String| admission.awaited.contains(node);
    let is_strict_node = |name: &str| {
        let node = records.node(name);
        node.is_some_and(|node| node.firewall.access == Access::Strict)
    };
    if let Some(strict) = unknown.iter().find(|u| is_strict_node(&u.node)) {
        return Err(not_open(&strict.node, &strict.why));
    }
    let operation = operation_for(&records, openings.iter().chain(&existing).chain(&kept))?;
    hold(&records, operation, &kept).await?;
    let left_legacy = |node: &String| was_awaited(node) && !is_strict_node(node);
    let legacy = |all: &[Opening], everyone: Origin| -> Vec<_> {
        let left = all.iter().filter(|o| o.leaves() && left_legacy(&o.node));
        let origins = left.map(|opening| {
            let port = (opening.port, opening.protocol);
            (
                opening.node.clone(),
                port,
                origin(&records, opening, &everyone),
            )
        });
        origins.collect()
    };
    let mut kept_legacy = legacy(&openings, Origin::Everyone);
    // Nobody opens these, so one without a consumer is a caller that nobody knows, not a listener for everyone.
    for way in &existing {
        let unknown = Origin::Unknown(way.at);
        kept_legacy.extend(legacy(std::slice::from_ref(way), unknown));
    }
    let untold = unknown.iter().filter(|u| left_legacy(&u.node));
    kept_legacy.extend(untold.filter_map(|unknown| {
        let (port, at) = unknown.at?;
        let port = (port, Protocol::Tcp);
        Some((unknown.node.clone(), port, Origin::Unknown(at)))
    }));
    judge_legacy(kept_legacy).await?;
    let (recorded, new): (Vec<_>, Vec<_>) = openings
        .into_iter()
        .partition(|opening| records.opens(opening));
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
        judge_existing(&records, node, &table, &unsettled)?;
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
) -> Result<Admission, JobError> {
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let ways = Ways::opened(records.endpoints(consumer, access, known));
        Ok((records, ways))
    };
    open_by(state, plan).await
}

/// A container about to get `access` on the node `consumer` (`operations::attach::access`). `known` names the nodes that its
/// attachments lead to.
pub struct Side<'a> {
    pub consumer: &'a str,
    pub access: &'a Value,
    pub known: Vec<EndpointNode>,
    /// Where it may get, too, though nobody tells: no table can be judged for that, only that an operator's rules stop none of it.
    pub untold: Vec<EndpointNode>,
}

/// Opens what the containers of `sides` need for their whole access, as `step` of the Operation: an order that may run already, before
/// a Hub restart, had them open and asks nobody again ([`open_once`]). No switch comes to `nodes` either while the caller keeps the answer.
///
/// # Errors
///
/// As [`open`].
pub async fn open_sides(
    state: &AppState,
    step: &str,
    sides: &[Side<'_>],
    nodes: &[&str],
) -> Result<Admission, JobError> {
    let what: Vec<_> = sides.iter().map(|s| (s.consumer, s.access)).collect();
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let openings = sides
            .iter()
            .flat_map(|side| records.endpoints(side.consumer, side.access, &side.known));
        let ways = Ways {
            opened: openings.collect(),
            unknown: sides
                .iter()
                .flat_map(|side| &side.untold)
                .map(untold)
                .collect(),
            nodes: nodes.iter().map(|&node| node.to_owned()).collect(),
            ..Ways::default()
        };
        Ok((records, ways))
    };
    open_once(state, step, json!(what), plan).await
}

fn untold(to: &EndpointNode) -> Unknown {
    Unknown {
        node: to.node.clone(),
        why: format!(
            "its agent does not say whether port {} is one of those that the other node is about to use; update the agent first",
            to.port
        ),
        at: Some((to.port, to.address.parse().ok())),
    }
}

/// The web side of an Instance that moves to another node.
pub struct Moving<'a> {
    pub instance: i64,
    pub from: &'a str,
    /// What it has there now, the nodes behind that, and that of the websocket listener it was given last.
    pub has: &'a Value,
    pub known: &'a [EndpointNode],
    pub listener: Option<&'a str>,
    /// What it gets on the other node.
    pub to: Side<'a>,
    /// What its unfinished changes lead to from there.
    pub leftovers: &'a [Opening],
    /// Who else gets a new way with the move, such as its retained worker to the other node. No switch comes to them in between either.
    pub beside: &'a [Side<'a>],
    /// Whether the nodes serve an active private Route of it: then the Router of the other one's Cluster has to reach that, and
    /// neither Cluster changes until the Router and DNS follow the Route.
    pub is_private: bool,
    /// Whether the node serves a public Route of it itself: then the web ports of the other one open to everyone, and visitors come to
    /// the former one until its Caddy lets go.
    pub is_public: bool,
}

/// Opens, as `step`, everything that `moving` needs on its new node, and keeps every way that it has now until the move ended: to its
/// attachments, to its websocket listener, and to what its unfinished environments may use. All of it is one admission, to the new node too.
///
/// What a move did already is never undone for a firewall: once it `began` to make something on the new node, this only admits it
/// ([`admit_again`]).
///
/// # Errors
///
/// As [`open`], and as [`open_routes`] for a private Route.
pub async fn open_moving_instance(
    state: &AppState,
    step: &str,
    moving: &Moving<'_>,
    began: bool,
) -> Result<Admission, JobError> {
    let to = &moving.to;
    let what = json!([
        to.consumer,
        to.access,
        moving.leftovers.len(),
        [moving.is_public, moving.is_private],
        moving
            .beside
            .iter()
            .map(|side| (side.consumer, side.access))
            .collect::<Vec<_>>(),
    ]);
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let has = (moving.instance, moving.from);
        let mut kept = records.web_side(has, moving.has, moving.known, moving.listener);
        let mut opened = records.endpoints(to.consumer, to.access, &to.known);
        opened.extend_from_slice(moving.leftovers);
        let mut nodes = vec![to.consumer.to_owned()];
        for side in moving.beside {
            opened.extend(records.endpoints(side.consumer, side.access, &side.known));
            nodes.push(side.consumer.to_owned());
        }
        if moving.is_public {
            kept.extend(records.public_web(moving.from, false));
            opened.extend(records.public_web(to.consumer, false));
        }
        let mut ways = Ways {
            opened,
            kept,
            nodes,
            ..Ways::default()
        };
        if moving.is_private
            && let Some(dial) = records.router_dial(to.consumer)
        {
            ways.dial(dial, None);
        }
        let members = [moving.from, to.consumer];
        let routing = routing(&records, &members, moving.is_private).await?;
        ways.nodes.extend(routing);
        Ok((records, ways))
    };
    if began {
        let (admission, ..) = Box::pin(admit(state, plan)).await?;
        return Ok(admission);
    }
    open_once(state, step, what, plan).await
}

/// Every node that a change of private Routes on `members` can lead over, beside those of the Routes themselves: their Clusters, whose
/// Routers follow it, and wherever the sites lead that any of these nodes serves. One that missed an earlier configuration takes it with the
/// change, and its sites get other dials with that.
async fn routing(
    records: &Records,
    members: &[&str],
    clusters: bool,
) -> Result<Vec<String>, JobError> {
    let mut nodes: BTreeSet<String> = members.iter().map(|&name| name.to_owned()).collect();
    let own = records.fleet.clusters.iter().filter(|cluster| {
        clusters
            && cluster
                .nodes
                .iter()
                .any(|name| members.contains(&name.as_str()))
    });
    for cluster in own {
        let routers = cluster.router.iter().chain(&cluster.retiring_router);
        nodes.extend(cluster.nodes.iter().chain(routers).cloned());
    }
    for node in nodes.clone() {
        let ways = proxy(records, &node, &served(&node).await?);
        nodes.extend(ways.targets(records).into_values());
    }
    Ok(nodes.into_iter().collect())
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
pub async fn open_route(state: &AppState, route: &Route) -> Result<Admission, JobError> {
    open_routes(state, &route.node, std::slice::from_ref(route), false).await
}

/// [`open_route`] for all of `routes`, which `node` gets with one order. With `routed` the Router of its Cluster has to reach it as
/// well: it proxies to `node` once a private one is on record. Nothing opens that way for the Operation, so a record or an operator's rule
/// has to. The caller holds the Cluster then, and keeps the admission until the Router follows: it leads over everything that this
/// touches.
///
/// # Errors
///
/// As [`open_route`].
pub async fn open_routes(
    state: &AppState,
    node: &str,
    routes: &[Route],
    routed: bool,
) -> Result<Admission, JobError> {
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let mut ways = proxy(&records, node, routes);
        if routes.iter().any(|route| route.publication == "public") {
            ways.opened.extend(records.public_web(node, false));
        }
        if routed {
            if let Some(dial) = records.router_dial(node) {
                ways.dial(dial, None);
            }
            ways.nodes.extend(routing(&records, &[node], true).await?);
        }
        Ok((records, ways))
    };
    open_by(state, plan).await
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
) -> Result<Admission, JobError> {
    open_by(state, move || moving_routes(state, from, to, routes)).await
}

/// The turn of a relocation that is about to do [`open_moving_routes`], from before the target gets the role: a switch to strict access of
/// any node on the way comes before all of that, or after it. Nothing is opened or checked yet.
///
/// # Errors
///
/// As [`admit_again`].
pub async fn before_moving_routes(
    state: &AppState,
    from: &str,
    to: &str,
    routes: &[Route],
) -> Result<Admission, JobError> {
    let plan = move || moving_routes(state, from, to, routes);
    let (admission, ..) = Box::pin(admit(state, plan)).await?;
    Ok(admission)
}

async fn moving_routes(state: &AppState, from: &str, to: &str, routes: &[Route]) -> Planned {
    let records = Records::load(state, None).await?;
    let mut ways = proxy(&records, to, routes);
    ways.opened.extend(records.public_web(to, true));
    ways.kept = dials(&records, from, routes)
        .filter_map(|dial| match dial {
            Dial::Recorded(way) => Some(way),
            Dial::Existing(way) => records.opens(&way).then_some(way),
            Dial::Unknown { .. } => None,
        })
        .collect();
    ways.nodes.push(to.to_owned());
    Ok((records, ways))
}

/// Opens `destination`, as `step`, to every node that runs an Instance, or its workers, with database server `server` attached, before
/// it moves there and answers at `address`. Those ways to it where it is now stay until the move ended.
///
/// # Errors
///
/// As [`open`].
pub async fn open_moving_server(
    state: &AppState,
    step: &str,
    server: i64,
    (destination, address): (&str, &str),
) -> Result<Admission, JobError> {
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let ways = Ways {
            opened: records.moved_server(server, destination, address),
            kept: records.current_server(server),
            nodes: vec![destination.to_owned()],
            ..Ways::default()
        };
        Ok((records, ways))
    };
    open_once(state, step, json!([server, destination, address]), plan).await
}

/// Makes sure that the sites `node` serves now still reach their upstreams once it holds the Cluster configuration that the
/// records give, before it is sent that: Caddy changes the dial of all of them at once. Reads and asks alone, and changes nothing
/// in what `node` serves.
///
/// # Errors
///
/// As [`open_route`], and [`NOT_OPEN`] when a site would lose its upstream because the private DNS does not lead there.
pub async fn open_served_routes(state: &AppState, node: &str) -> Result<Admission, JobError> {
    let plan = move || async move {
        let records = Records::load(state, None).await?.with_current_config(node);
        let served = served(node).await?;
        reached(&records, node, &served)?;
        let mut ways = proxy(&records, node, &served);
        // Its proxies to the members come with the same configuration. Whoever put those on record checked them.
        for dial in records.member_dials(node) {
            ways.pass(dial);
        }
        Ok((records, ways))
    };
    open_by(state, plan).await
}

/// [`open_served_routes`] for a `node` that may still have proxies which no record gives it. It keeps them too while the private
/// DNS leads the clients of their names to `node`.
///
/// # Errors
///
/// As [`open_served_routes`].
pub async fn open_kept_routes(state: &AppState, node: &str) -> Result<Admission, JobError> {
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
pub async fn open_planned_routes<C>(
    state: &AppState,
    node: &str,
    leaving: Option<&str>,
    change: impl Fn() -> C,
) -> Result<Admission, JobError>
where
    C: Future<Output = db::Result<()>>,
{
    let change = &change;
    let plan = move || async move {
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
        let mut ways = proxy(&planned, node, &served);
        // A Router gets a proxy to every member with private sites, too. What is new has to let it in, like the upstream of a site of its
        // own. One that it has already is nobody's to refuse now, and no switch comes in between either.
        let has = records.member_dials(node);
        for dial in planned.member_dials(node) {
            if has.contains(&dial) {
                ways.pass(dial);
            } else {
                ways.dial(dial, None);
            }
        }
        let (given, existing) = ways
            .existing
            .into_iter()
            .partition::<Vec<_>, _>(|way| planned.opens(way));
        ways.opened.extend(given);
        ways.existing = existing;
        ways.kept = dials(&records, node, &served)
            .filter_map(|dial| match dial {
                Dial::Recorded(way) | Dial::Existing(way) => records.opens(&way).then_some(way),
                Dial::Unknown { .. } => None,
            })
            .collect();
        Ok((records, ways))
    };
    open_by(state, plan).await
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
    let mut ways = Ways::default();
    for route in routes {
        // A private production name can be a proxy to another port.
        let upstream = route.upstream.as_deref().map(UpstreamUrl::parse);
        let upstream = upstream.and_then(Result::ok);
        let named = upstream.filter(|to| to.production_host().is_none());
        let at = named.map(|to| {
            let host = to.host.trim_matches(['[', ']']);
            (to.port, host.parse().ok())
        });
        for dial in dials(records, node, std::slice::from_ref(route)) {
            ways.dial(dial, at);
        }
    }
    ways
}

impl Ways {
    /// Adds the nodes that `dial` leads to, and not the way itself.
    fn pass(&mut self, dial: Dial) {
        match dial {
            Dial::Recorded(opening) | Dial::Existing(opening) => self.nodes.push(opening.node),
            Dial::Unknown { nodes, .. } => self.nodes.extend(nodes),
        }
    }

    /// Adds where a proxy dials, `at` the port and address that its upstream names.
    fn dial(&mut self, dial: Dial, at: Option<(u16, Option<IpAddr>)>) {
        match dial {
            Dial::Recorded(opening) => self.opened.push(opening),
            Dial::Existing(opening) => self.existing.push(opening),
            Dial::Unknown { nodes, why } => {
                self.unknown.extend(nodes.into_iter().map(|node| Unknown {
                    node,
                    why: why.clone(),
                    at,
                }));
            }
        }
    }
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
) -> Result<Admission, JobError> {
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let openings = exposures.iter().flat_map(|e| records.extension_openings(e));
        let opened: Vec<Opening> = openings.collect();
        let recorded = opened.iter().filter(|o| records.opens(o));
        let ways = Ways {
            kept: recorded.cloned().collect(),
            opened,
            ..Ways::default()
        };
        Ok((records, ways))
    };
    open_by(state, plan).await
}

/// Admits the running Operation for an order that has an extension use the ports of `node` that it opened there. When a switch ended since it
/// did, or was waited for, all of them have to pass the table that came out of it.
///
/// # Errors
///
/// As [`open`].
pub async fn before_extension_order(state: &AppState, node: &str) -> Result<Admission, JobError> {
    let operation = operations::running_operation();
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let held = operation.map(|id| records.held_by(id, node));
        let ways = Ways {
            opened: held.unwrap_or_default(),
            nodes: vec![node.to_owned()],
            ..Ways::default()
        };
        Ok((records, ways))
    };
    let (admission, records, ways) = Box::pin(admit(state, plan)).await?;
    let switched = match operation {
        Some(id) => fdb::switched_since(id, node).await.map_err(db_err)?,
        None => false,
    };
    if switched || !admission.awaited.is_empty() {
        Box::pin(check(state, &admission, records, ways)).await?;
    }
    Ok(admission)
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
pub async fn open_mail(
    state: &AppState,
    sender: &str,
    mail: MailTarget,
) -> Result<Admission, JobError> {
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let ways = Ways::opened(records.mail_opening(sender, mail).into_iter().collect());
        Ok((records, ways))
    };
    open_by(state, plan).await
}

/// Opens, as `step`, the ports of `role` on `to`, before it moves there, and keeps those of `from`. Only one of the two has the role on
/// record at any time, and both are open until the relocation ends. What the move takes `beside` them, such as [`handoff`], is part of the
/// same admission, and so are both nodes: neither gets strict access while the fleet goes from one to the other.
///
/// # Errors
///
/// As [`open`], and for a role whose ports nobody knows.
pub async fn open_moving_role(
    state: &AppState,
    step: &str,
    role: &str,
    (from, to): (&str, &str),
    beside: &[Opening],
) -> Result<Admission, JobError> {
    let plan = move || async move {
        let records = Records::load(state, None).await?;
        let ports = |node| match role {
            "nats" => Ok(records.broker_openings(node)),
            BUS_ROLE => Ok(Records::bus_openings(node)),
            _ => Err(format!("nobody knows the ports that move with role {role}")),
        };
        let mut opened: Vec<Opening> = ports(to)?;
        opened.extend_from_slice(beside);
        let ways = Ways {
            kept: ports(from)?,
            opened,
            nodes: vec![from.to_owned(), to.to_owned()],
            ..Ways::default()
        };
        Ok((records, ways))
    };
    open_once(state, step, json!([role, from, to]), plan).await
}

/// TCP `port` of `source` over WireGuard for the staged broker store ([`HANDOFF`]), and only for `destination`.
#[must_use]
pub fn handoff(source: &str, destination: &str, port: u16) -> Opening {
    Opening {
        node: source.to_owned(),
        consumer: Some(destination.to_owned()),
        service: HANDOFF.into(),
        zone: Zone::Wireguard,
        port,
        protocol: Protocol::Tcp,
        path: Path::Host,
        at: None,
    }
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

/// Whether `node` has strict access, or is about to get it: whoever opens a path there waits first, and then finds
/// either that or legacy access.
pub fn may_be_strict(state: &AppState, node: &db::Node) -> bool {
    node.firewall.access == Access::Strict
        || switch::is_open_to_strict(node)
        || state.locks.is_behind_switch(None, node.id)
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

/// Where the connections through `opening` come from, with `nobody` for one that names no consumer.
fn origin(records: &Records, opening: &Opening, nobody: &Origin) -> Origin {
    match records.sources(opening) {
        Ok(sources) if !sources.is_empty() => Origin::Known(sources),
        Ok(_) => nobody.clone(),
        Err(_) => Origin::Unknown(opening.at),
    }
}

/// Checks that the operator's rules of nodes that kept legacy access let everybody through who has to get in at a port. Such a node drops
/// nothing else.
async fn judge_legacy(ways: Vec<(String, (u16, Protocol), Origin)>) -> Result<(), JobError> {
    for (node, port, origin) in ways {
        let rules = fdb::list(Some(&node)).await.map_err(db_err)?;
        admission::denies_none(rules, port, &origin).map_err(|why| {
            JobError::coded(
                NOT_OPEN,
                format_args!(
                    "node {node} kept legacy access after its switch to strict and does not open the path: {why}"
                ),
            )
        })?;
    }
    Ok(())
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
#[expect(
    unused_must_use,
    reason = "most of these tests are about the path alone, and nothing that uses it follows"
)]
#[path = "paths_tests.rs"]
mod tests;
