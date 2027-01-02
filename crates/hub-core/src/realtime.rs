//! Record events for open clients, Orbit's realtime model on NATS. The Rust code that changes a node, Instance, Route,
//! Process, Operation or Activity queues the record's fixed snapshot in the same transaction ([`created`], [`updated`],
//! [`deleted`]); the snapshot reaches the [`Outbox`] only once that transaction commits (a rollback drops it), and
//! [`run`] decodes each one in commit order, normalizes timestamps, redacts strings and sends it on
//! `<prefix>.events.<type>`. A client subscribes once to `<prefix>.events.>`, using a short-lived WebSocket grant
//! verified by the NATS auth callout ([`crate::nats_auth`]).
//!
//! Each event is Orbit's envelope `{type, id, at, data}`. `data` is the fixed snapshot read in the transaction that made
//! the change: no Operation `input` or `result`, no Process `spec`/`runtime_config`, no Instance `.env`, and no Activity
//! `properties`. A `*.deleted` event carries a short identifying snapshot, read before the row goes.
//!
//! Beside that, [`run`] tells the same change on the message bus, where the event is a [`Notice`]: what kind of record changed
//! and which one. The app then reads it over HTTP, with its own access. Each transport has its own queue, so one that is away or
//! slow neither holds up nor fails the other. Nothing keeps a notice: an app that was away reads everything again.
//!
//! Queuing registers after-commit work. When a node record goes away, the Hub runs the access removal hooks
//! after the commit and before handing the event to the publisher. JetStream retains published events
//! for scoped replay.

use async_nats::jetstream;
use chrono::{DateTime, Utc};
use orbit_bus_proto::fleet;
use orbit_extension::{
    HostResult, Refusal,
    live::{Audience, PendingEvent, RecordId},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use std::sync::Arc;

use tokio::sync::mpsc;
use uuid::Uuid;

use crate::{AppState, converge, db};

pub mod replay;

/// Every core record event type a client can receive.
pub const EVENT_TYPES: &[&str] = &[
    "node.created",
    "node.updated",
    "node.deleted",
    "instance.created",
    "instance.updated",
    "instance.deleted",
    "route.created",
    "route.updated",
    "route.deleted",
    "cluster.created",
    "cluster.updated",
    "cluster.deleted",
    "process.created",
    "process.updated",
    "process.deleted",
    "schedule.created",
    "schedule.updated",
    "schedule.deleted",
    "tool.created",
    "tool.updated",
    "tool.deleted",
    "operation.created",
    "operation.updated",
    "activity.created",
    "pull_request.invalidated",
    "annotation.invalidated",
];

/// A committed change's event, before it is decoded for clients.
struct Pending {
    kind: &'static str,
    data: EventData,
    at: String,
}

enum EventData {
    Core {
        record_id: String,
        snapshot: String,
        /// Whether this committed change should also emit a node-scoped
        /// `orbit.agent.<node>.managed.changed` notice when it affects managed policy.
        notify_managed: bool,
    },
    Extension {
        id: RecordId,
        audience: Audience,
        data: Vec<u8>,
    },
}

impl Pending {
    fn subject(&self, prefix: &str) -> String {
        match self.data {
            EventData::Extension {
                audience: Audience::Profile(id),
                ..
            } => orbit_proto::subject::profile_events(prefix, id, self.kind),
            EventData::Core { .. }
            | EventData::Extension {
                audience: Audience::Fleet,
                ..
            } => orbit_proto::subject::events(prefix, self.kind),
        }
    }
}

/// Where committed events wait for the publisher: an unbounded channel, so queuing never blocks a commit.
#[derive(Clone)]
pub struct Outbox {
    tx: mpsc::UnboundedSender<Pending>,
    rx: Arc<std::sync::Mutex<Option<mpsc::UnboundedReceiver<Pending>>>>,
}

impl Default for Outbox {
    fn default() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            tx,
            rx: Arc::new(std::sync::Mutex::new(Some(rx))),
        }
    }
}

impl Outbox {
    fn send(&self, event: Pending) {
        // Without a receiver (the publisher ended) the event is dropped: events are live notices.
        let _ = self.tx.send(event);
    }

    /// The receiving end, once: the publisher takes it.
    fn take(&self) -> Option<mpsc::UnboundedReceiver<Pending>> {
        self.rx.lock().expect("outbox receiver").take()
    }
}

/// A record whose change clients hear about.
#[derive(Debug, Clone, Copy)]
pub enum Record<'a> {
    Node(&'a str),
    Instance(i64),
    Route(i64),
    Process(i64),
    Schedule(&'a str),
    Tool(i64),
    Operation(Uuid),
    Activity(i64),
}

impl Record<'_> {
    fn prefix(self) -> &'static str {
        match self {
            Self::Node(_) => "node",
            Self::Instance(_) => "instance",
            Self::Route(_) => "route",
            Self::Process(_) => "process",
            Self::Schedule(_) => "schedule",
            Self::Tool(_) => "tool",
            Self::Operation(_) => "operation",
            Self::Activity(_) => "activity",
        }
    }

    fn id(self) -> String {
        match self {
            Self::Node(name) | Self::Schedule(name) => name.to_owned(),
            Self::Instance(id)
            | Self::Route(id)
            | Self::Process(id)
            | Self::Tool(id)
            | Self::Activity(id) => id.to_string(),
            Self::Operation(id) => id.to_string(),
        }
    }

    /// The stored snapshot `created`/`updated` events carry, as one JSON text.
    fn snapshot_sql(self) -> &'static str {
        match self {
            Self::Node(_) => NODE_SNAPSHOT,
            Self::Instance(_) => INSTANCE_SNAPSHOT,
            Self::Route(_) => ROUTE_SNAPSHOT,
            Self::Process(_) => PROCESS_SNAPSHOT,
            Self::Schedule(_) => SCHEDULE_SNAPSHOT,
            Self::Tool(_) => TOOL_SNAPSHOT,
            Self::Operation(_) => OPERATION_SNAPSHOT,
            Self::Activity(_) => ACTIVITY_SNAPSHOT,
        }
    }

    /// The short snapshot a `deleted` event carries; none for a record clients never see deleted.
    fn deleted_sql(self) -> Option<&'static str> {
        Some(match self {
            Self::Node(_) => "SELECT json_object('name', name) FROM nodes WHERE name = ?1",
            Self::Instance(_) => {
                "SELECT json_object('id', id, 'name', name, 'project_id', project_id, 'node', (SELECT name FROM nodes WHERE id = node), 'worker_node', (SELECT name FROM nodes WHERE id = worker_node))
                 FROM instances WHERE id = ?1"
            }
            Self::Route(_) => {
                "SELECT json_object('id', id, 'domain', domain, 'node', (SELECT name FROM nodes WHERE id = node)) FROM routes WHERE id = ?1"
            }
            Self::Process(_) => {
                "SELECT json_object('id', id, 'name', name, 'node', (SELECT name FROM nodes WHERE id = node), 'instance_id', instance_id)
                 FROM processes WHERE id = ?1"
            }
            Self::Schedule(_) => {
                "SELECT json_object('id', s.id, 'name', s.name, 'node', (SELECT name FROM nodes WHERE id = COALESCE(s.node, i.worker_node, i.node)), 'instance_id', s.instance_id)
                 FROM schedules s LEFT JOIN instances i ON i.id = s.instance_id WHERE s.id = ?1"
            }
            Self::Tool(_) => {
                "SELECT json_object('id', id, 'node', (SELECT name FROM nodes WHERE id = node), 'manager', manager, 'package', package)
                 FROM tools WHERE id = ?1"
            }
            Self::Operation(_) | Self::Activity(_) => return None,
        })
    }

    async fn read(self, statement: &'static str) -> db::Result<Option<String>> {
        let query = db::sql(statement)?;
        let query = match self {
            Self::Node(name) | Self::Schedule(name) => query.bind(name.to_owned()),
            Self::Instance(id)
            | Self::Route(id)
            | Self::Process(id)
            | Self::Tool(id)
            | Self::Activity(id) => query.bind(id),
            Self::Operation(id) => query.bind(id.to_string()),
        };
        query.scalar::<String>().await
    }
}

const NODE_SNAPSHOT: &str = "SELECT json_object(
    'id', n.id, 'name', n.name, 'host', n.host, 'version', n.version,
    'checked_in', n.seal_key IS NOT NULL OR n.version IS NOT NULL,
    'offline_since', n.offline_since,
    'firewall_revision', n.firewall_revision, 'firewall_digest', n.firewall_digest,
    'firewall_stale', n.firewall_stale, 'firewall_conflict', n.firewall_conflict,
    'created_at', n.created_at, 'platform', n.platform,
    'wireguard_ip', n.wireguard_ip, 'lan_ip', n.lan_ip, 'agent', n.agent,
    'approval', json((SELECT record FROM provider_approval WHERE id = 1)),
    'devices', json_extract(n.settings, '$.devices'),
    'roles', json(COALESCE(
        (SELECT json_group_array(json_object('role', role, 'status', status, 'created_at', created_at))
         FROM (SELECT role, status, created_at FROM node_roles WHERE node = n.id ORDER BY role)),
        '[]')))
    FROM nodes n WHERE n.name = ?1";

const INSTANCE_SNAPSHOT: &str = "SELECT json_object(
    'id', i.id, 'project_id', i.project_id,
    'project', COALESCE((SELECT slug FROM projects WHERE id = i.project_id), ''),
    'node', (SELECT name FROM nodes WHERE id = i.node), 'worker_node', (SELECT name FROM nodes WHERE id = i.worker_node), 'name', i.name, 'status', i.status, 'branch', i.branch, 'domain', i.domain,
    'url', CASE WHEN i.domain IS NOT NULL THEN 'https://' || i.domain ELSE NULL END,
    'container', i.container, 'kind', i.kind, 'power', i.power, 'ip', i.ip, 'remote_control', i.remote_control,
    'starting_commit', i.starting_commit, 'created_at', i.created_at, 'updated_at', i.updated_at)
    FROM instances i WHERE i.id = ?1";

const ROUTE_SNAPSHOT: &str = "SELECT json_object(
    'id', r.id, 'domain', r.domain, 'publication', r.publication, 'node', (SELECT name FROM nodes WHERE id = r.node),
    'instance_id', r.instance_id, 'upstream', r.upstream, 'web_root', r.web_root, 'status', r.status,
    'targets', json(CASE WHEN r.instance_id IS NOT NULL THEN json_array(r.instance_id) ELSE '[]' END),
    'updated_at', r.updated_at)
    FROM routes r WHERE r.id = ?1";

const PROCESS_SNAPSHOT: &str = "SELECT json_object(
    'id', p.id, 'node', (SELECT name FROM nodes WHERE id = p.node), 'instance_id', p.instance_id, 'name', p.name, 'runtime', p.runtime,
    'desired_state', p.desired_state, 'status', p.status, 'runtime_status', p.runtime_status,
    'updated_at', p.updated_at)
    FROM processes p WHERE p.id = ?1";

const SCHEDULE_SNAPSHOT: &str = "SELECT json_object(
     'id', s.id, 'node', (SELECT name FROM nodes WHERE id = COALESCE(s.node, i.worker_node, i.node)),
    'target_type', CASE WHEN s.node IS NULL THEN 'instance' ELSE 'node' END, 'target_id', s.instance_id,
    'instance_id', s.instance_id, 'working_directory', s.working_directory, 'user', s.user,
    'project_schedule_id', s.project_schedule_id, 'name', s.name, 'calendar', s.calendar,
    'timeout_seconds', s.timeout_seconds, 'desired_timer_state', s.desired_timer_state,
    'status', s.status, 'failed_step', s.failed_step, 'error_code', s.error_code,
    'last_run_at', s.last_run_at, 'last_run_status', s.last_run_status,
    'last_run_exit_code', s.last_run_exit_code, 'timer_state', s.timer_state,
    'created_at', s.created_at, 'updated_at', s.updated_at)
    FROM schedules s LEFT JOIN instances i ON i.id = s.instance_id WHERE s.id = ?1";

const TOOL_SNAPSHOT: &str = "SELECT json_object(
    'id', t.id, 'node', (SELECT name FROM nodes WHERE id = t.node), 'manager', t.manager, 'package', t.package,
    'display_name', t.display_name, 'status', t.status,
    'installed_version', t.installed_version, 'available_version', t.available_version,
    'needs_quit', t.needs_quit, 'updates_checked_at', t.updates_checked_at,
    'failed_operation', t.failed_operation, 'error_code', t.error_code,
    'repository', r.name, 'desired_version', t.desired_version,
    'version_constraint', t.version_constraint, 'owned', t.owned,
    'core', CASE WHEN t.manager IN ('agent', 'orbit') AND t.package = 'orbit-agent' THEN 1 ELSE 0 END, 'pinned', t.pinned,
    'created_at', t.created_at, 'updated_at', t.updated_at)
    FROM tools t LEFT JOIN apt_repositories r ON r.id = t.apt_repository_id WHERE t.id = ?1";

const OPERATION_SNAPSHOT: &str = "SELECT json_object(
    'id', o.id, 'node', COALESCE((SELECT name FROM node_names WHERE id = o.node), o.node), 'kind', o.kind, 'status', o.status, 'error', o.error,
    'created_at', o.created_at, 'finished_at', o.finished_at,
    'progress', json(COALESCE(
        (SELECT json_group_array(json_object('phase', phase, 'state', state, 'seconds', seconds))
         FROM (SELECT phase, state, seconds FROM operation_progress WHERE operation_id = o.id ORDER BY position)),
        '[]')))
    FROM operations o WHERE o.id = ?1";

const ACTIVITY_SNAPSHOT: &str = "SELECT json_object(
    'id', a.id, 'request_id', a.request_id, 'command', a.command, 'status', a.status,
    'error_code', a.error_code, 'message', a.message, 'caller_node', a.caller_node,
    'target_node', a.target_node, 'target_type', a.target_type, 'target_id', a.target_id,
    'operation_id', a.operation_id, 'duration_ms', a.duration_ms, 'created_at', a.created_at)
    FROM activities a WHERE a.id = ?1";

/// Every event type, by record and change.
fn event_type(record: Record<'_>, change: &str) -> &'static str {
    EVENT_TYPES
        .iter()
        .copied()
        .find(|t| {
            t.strip_prefix(record.prefix())
                .and_then(|rest| rest.strip_prefix('.'))
                == Some(change)
        })
        .unwrap_or_else(|| panic!("no {change} event for {}", record.prefix()))
}

/// Adds an event to the shared outbox for the current transaction's commit.
async fn queue(kind: &'static str, data: EventData) -> db::Result<()> {
    let event = Pending {
        kind,
        data,
        at: Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    };
    laravel::db::after_commit(move || async move {
        // A tool run of the Hub binary has no state and no clients.
        if let Ok(state) = laravel::container::resolve::<AppState>().await {
            if matches!(
                kind,
                "instance.created" | "instance.updated" | "instance.deleted" | "node.created"
            ) {
                state.egress_changed.notify_one();
            }
            // Its key, address or name may be another one, and so who may use the message bus.
            if kind.starts_with("node.") {
                state.bus_access.unconfirmed();
            }
            state.events.send(event);
        }
        Ok(())
    })
    .await
}

pub async fn publish_extension(event: PendingEvent) -> HostResult<()> {
    let (kind, id, audience, data) = event.into_parts();
    if EVENT_TYPES.contains(&kind) {
        return Err(Refusal::new(
            422,
            "live.invalid_event",
            "The live event type belongs to a core record.",
        ));
    }
    queue(kind, EventData::Extension { id, audience, data })
        .await
        .map_err(|_| Refusal::new(500, "live.unavailable", "Could not queue the live event."))
}

/// Opaque fleet invalidation queued after Hub's pull request projection changes, or a webhook reports a change that
/// only a pull request's detail, activity or diff shows.
///
/// Intentionally carries no repository name, PR title, or private metadata on the fleet subject;
/// authorized clients re-fetch via `GET /api/v1/pull-requests`.
pub async fn pull_request_invalidated() -> db::Result<()> {
    queue(
        "pull_request.invalidated",
        EventData::Core {
            record_id: "pull-requests".to_owned(),
            snapshot: "{}".to_owned(),
            notify_managed: false,
        },
    )
    .await
}

/// Opaque fleet invalidation queued after a Hub annotation change commits: an intake, claim, release, completion,
/// screenshot, reassignment, removal, or a Project or Instance deletion that takes annotations with it.
///
/// Intentionally carries no Project ID, comment, capture or thread ID on the fleet subject. Its JetStream sequence is
/// only the transport's replay position; authorized clients re-read `GET /api/v1/annotations` with their own
/// annotation `cursor`, which scopes the changes to what they can still reach.
pub async fn annotation_invalidated() -> db::Result<()> {
    queue(
        "annotation.invalidated",
        EventData::Core {
            record_id: "annotations".to_owned(),
            snapshot: "{}".to_owned(),
            notify_managed: false,
        },
    )
    .await
}

/// `<record>.created`, with the snapshot read now. Call it after the insert, in the same transaction.
pub async fn created(record: Record<'_>) -> db::Result<()> {
    changed(record, "created", true).await
}

/// `<record>.updated`, with the snapshot read now. Call it after the change, in the same transaction.
pub async fn updated(record: Record<'_>) -> db::Result<()> {
    changed(record, "updated", true).await
}

/// `<record>.updated` triggered by observed `NodeState` reconciliation: broadcasts to live clients
/// without echoing `managed.changed` back to the reporting node.
pub async fn updated_observed(record: Record<'_>) -> db::Result<()> {
    changed(record, "updated", false).await
}

async fn changed(record: Record<'_>, change: &str, notify_managed: bool) -> db::Result<()> {
    let Some(snapshot) = record.read(record.snapshot_sql()).await? else {
        return Ok(());
    };
    queue(
        event_type(record, change),
        EventData::Core {
            record_id: record.id(),
            snapshot,
            notify_managed,
        },
    )
    .await
}

#[derive(Clone, Copy)]
pub enum ClusterChange {
    Created,
    Updated,
    Deleted,
}

/// Queues a Cluster snapshot with the same commit that changed the record.
pub async fn cluster_changed(
    cluster: &db::clusters::Cluster,
    change: ClusterChange,
) -> db::Result<()> {
    let (kind, snapshot) = match change {
        ClusterChange::Created => ("cluster.created", json!(cluster)),
        ClusterChange::Updated => ("cluster.updated", json!(cluster)),
        ClusterChange::Deleted => (
            "cluster.deleted",
            json!({"id": cluster.id, "name": cluster.name}),
        ),
    };
    queue(
        kind,
        EventData::Core {
            record_id: cluster.id.to_string(),
            snapshot: snapshot.to_string(),
            notify_managed: false,
        },
    )
    .await
}

/// `<record>.deleted`, with the short snapshot read now. Call it before the delete, in the same transaction.
pub async fn deleted(record: Record<'_>) -> db::Result<()> {
    let Some(statement) = record.deleted_sql() else {
        return Ok(());
    };
    let Some(snapshot) = record.read(statement).await? else {
        return Ok(());
    };
    queue(
        event_type(record, "deleted"),
        EventData::Core {
            record_id: record.id(),
            snapshot,
            notify_managed: true,
        },
    )
    .await
}

/// What a `DELETE FROM processes ...` returns for [`processes_deleted_rows`]: each row's id and `process.deleted`
/// snapshot, read as the row goes. A literal, for `concat!`.
macro_rules! process_deleted_returning {
    () => {
        " RETURNING id, json_object('id', id, 'name', name, 'node', (SELECT name FROM nodes WHERE id = node), 'instance_id', instance_id)"
    };
}
pub(crate) use process_deleted_returning;

/// `process.deleted` for each row a delete with [`process_deleted_returning`] returned. Returns how many went.
pub async fn processes_deleted_rows(rows: &[laravel::db::Row]) -> db::Result<usize> {
    for r in rows {
        let id: i64 = r.try_get(0)?;
        queue(
            event_type(Record::Process(id), "deleted"),
            EventData::Core {
                record_id: id.to_string(),
                snapshot: r.try_get(1)?,
                notify_managed: true,
            },
        )
        .await?;
    }
    Ok(rows.len())
}

/// `process.updated` for each Process `ids` names.
pub async fn processes_updated(ids: &[i64]) -> db::Result<()> {
    for id in ids {
        updated(Record::Process(*id)).await?;
    }
    Ok(())
}

/// `process.deleted` for each Process `ids` names; call it before the delete.
pub async fn processes_deleted(ids: &[i64]) -> db::Result<()> {
    for id in ids {
        deleted(Record::Process(*id)).await?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct StoredRole {
    role: String,
    status: String,
    created_at: String,
}

#[derive(Serialize)]
struct RolePayload {
    #[serde(serialize_with = "db::public_role")]
    role: String,
    status: String,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct StoredNode {
    /// For the Hub alone: no event carries it.
    id: String,
    name: String,
    host: String,
    version: Option<String>,
    /// 1 when the node's agent ever checked in.
    #[serde(default)]
    checked_in: i64,
    #[serde(default)]
    offline_since: Option<String>,
    #[serde(default)]
    firewall_revision: u64,
    #[serde(default)]
    firewall_digest: Option<orbit_proto::firewall::Digest>,
    /// SQLite's 0 or 1.
    #[serde(default)]
    firewall_stale: i64,
    #[serde(default)]
    firewall_conflict: i64,
    created_at: String,
    platform: String,
    wireguard_ip: Option<String>,
    lan_ip: Option<String>,
    agent: i64,
    approval: db::provider_approval::Approval,
    /// The `devices` setting, SQLite's 0 or 1.
    #[serde(default)]
    devices: Option<i64>,
    #[serde(default)]
    roles: Vec<StoredRole>,
}

#[derive(Deserialize)]
struct StoredInstance {
    id: i64,
    project_id: i64,
    project: String,
    node: String,
    worker_node: Option<String>,
    name: String,
    status: String,
    branch: Option<String>,
    domain: Option<String>,
    url: Option<String>,
    container: Option<String>,
    kind: String,
    power: String,
    #[serde(default)]
    ip: Option<String>,
    #[serde(default)]
    remote_control: Option<String>,
    starting_commit: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Deserialize)]
struct StoredRoute {
    id: i64,
    domain: String,
    publication: String,
    node: String,
    instance_id: Option<i64>,
    upstream: Option<String>,
    web_root: Option<String>,
    status: String,
    #[serde(default)]
    targets: Vec<i64>,
    updated_at: String,
}

#[derive(Deserialize)]
struct StoredProcess {
    id: i64,
    node: String,
    instance_id: Option<i64>,
    name: String,
    runtime: String,
    desired_state: String,
    status: String,
    runtime_status: Option<String>,
    updated_at: String,
}

#[derive(Deserialize)]
struct StoredTool {
    id: i64,
    node: String,
    manager: String,
    package: String,
    display_name: Option<String>,
    status: String,
    installed_version: Option<String>,
    available_version: Option<String>,
    #[serde(default)]
    needs_quit: i64,
    updates_checked_at: Option<String>,
    failed_operation: Option<String>,
    error_code: Option<String>,
    repository: Option<String>,
    desired_version: Option<String>,
    version_constraint: Option<String>,
    #[serde(default)]
    owned: i64,
    #[serde(default)]
    core: i64,
    #[serde(default)]
    pinned: i64,
    created_at: String,
    updated_at: String,
}

#[derive(Deserialize, Serialize)]
struct StoredPhase {
    phase: String,
    state: String,
    seconds: Option<f64>,
}

#[derive(Deserialize)]
struct StoredOperation {
    id: String,
    node: String,
    kind: String,
    status: String,
    error: Option<String>,
    created_at: String,
    finished_at: Option<String>,
    #[serde(default)]
    progress: Vec<StoredPhase>,
}

#[derive(Deserialize)]
struct StoredActivity {
    id: i64,
    request_id: String,
    command: String,
    status: String,
    error_code: Option<String>,
    message: Option<String>,
    caller_node: Option<String>,
    target_node: Option<String>,
    target_type: Option<String>,
    target_id: Option<String>,
    operation_id: Option<String>,
    duration_ms: Option<i64>,
    created_at: String,
}

fn parse_ts(s: &str) -> Option<DateTime<Utc>> {
    db::parse_time(s).ok()
}

fn parse_opt_ts(s: Option<&str>) -> Option<DateTime<Utc>> {
    s.and_then(parse_ts)
}

/// The envelope's `id`: a number for numbered records, else the text (a node name, an Operation UUID).
fn envelope_id(record_id: &str) -> Value {
    record_id
        .parse::<i64>()
        .map_or_else(|_| json!(record_id), |n| json!(n))
}

/// Decodes a captured snapshot into Orbit's fixed outbound `data` payload, with RFC 3339
/// timestamps and computed node liveness/health. Returns `None` if the snapshot is absent or invalid.
fn decode_snapshot(state: &AppState, kind: &str, snapshot: &str) -> Option<Value> {
    if kind.ends_with(".deleted") {
        return serde_json::from_str::<Value>(snapshot).ok();
    }
    match kind {
        "cluster.created"
        | "cluster.updated"
        | "pull_request.invalidated"
        | "annotation.invalidated" => serde_json::from_str(snapshot).ok(),
        "node.created" | "node.updated" => {
            let n: StoredNode = serde_json::from_str(snapshot).ok()?;
            let created_at = parse_ts(&n.created_at)?;
            let offline_since = parse_opt_ts(n.offline_since.as_deref());
            let liveness = state.presence.liveness_with_offline_since(
                &n.name,
                (n.agent != 0).then_some(n.checked_in != 0),
                offline_since,
            );
            let roles: Vec<RolePayload> = n
                .roles
                .into_iter()
                .filter_map(|r| {
                    Some(RolePayload {
                        role: r.role,
                        status: r.status,
                        created_at: parse_ts(&r.created_at)?,
                    })
                })
                .collect();
            let db_node = db::Node {
                id: n.id.parse().ok()?,
                name: n.name.clone(),
                host: n.host.clone(),
                version: n.version.clone(),
                created_at,
                roles: roles
                    .iter()
                    .map(|r| db::Role {
                        role: r.role.clone(),
                        status: r.status.clone(),
                        created_at: r.created_at,
                    })
                    .collect(),
                nats_key: None,
                seal_key: None,
                platform: n.platform.clone(),
                wireguard_public_key: None,
                wireguard_ip: n.wireguard_ip.clone(),
                lan_ip: n.lan_ip.clone(),
                dns_server_override: None,
                login_user: None,
                agent: n.agent != 0,
                settings: orbit_proto::RoleSettings {
                    devices: n.devices.map(|on| on != 0),
                    ..Default::default()
                },
                offline_since,
                tags: Vec::new(),
                firewall: db::firewall::Numbered {
                    wanted: n
                        .firewall_digest
                        .map(|digest| orbit_proto::firewall::Applied {
                            revision: n.firewall_revision,
                            digest,
                        }),
                    change: None,
                    stale: n.firewall_stale != 0,
                    conflict: n.firewall_conflict != 0,
                    // What clients see of a node says nothing about these.
                    peer_addresses: Default::default(),
                    access: Default::default(),
                    exposures: None,
                    recorded: None,
                    ahead: None,
                    sources: None,
                    switch: None,
                    highest: 0,
                },
            };
            let newest = state.node_states.newest(&n.name);
            let items = converge::items(
                &converge::desired(&db_node, &[], None, n.approval.of(&db_node).as_ref()),
                newest.as_ref().map(|(s, _)| s),
                None,
            );
            let health = converge::health(liveness, &items);
            let reported = state.node_states.reported(&n.name);
            // `ORBIT_SERVING_ADDRESS` comes with every serving host, so the zone's `hub.orbit` answer needs no
            // read here; only a serving host without one falls back to its own VPN address.
            let intended = crate::vpn_zone::hub_answer(
                crate::vpn_zone::serving(state.serving_node.as_deref(), state.node_http_address)
                    .as_ref(),
                |serving| {
                    (serving == n.name)
                        .then(|| n.wireguard_ip.as_deref()?.parse().ok())
                        .flatten()
                },
            );
            let mut data = json!({
                "name": n.name,
                "host": n.host,
                "roles": roles,
                "online": liveness.is_online(),
                "possibly_outdated": liveness.is_offline(),
                "health": health,
                "reboot_required": newest.as_ref().map(|(report, _)| report.reboot_required),
                "kernel": newest.as_ref().and_then(|(report, _)| converge::kernel_observation(&db_node, report)),
                "time": newest.as_ref().and_then(|(report, _)| converge::time_observation(&db_node, report)),
                "dns": newest.as_ref().and_then(|(report, _)| converge::dns_observation(&db_node, report)),
                "wireguard": converge::wireguard_health(&db_node, liveness, reported.as_ref()),
                "broker": converge::broker_health(&db_node, liveness, reported.as_ref(), state.broker.agent_url()),
                "dns_resolution": converge::dns_resolution_health(&db_node, liveness, reported.as_ref()),
                "private_route": converge::private_route_health(&db_node, liveness, reported.as_ref(), intended),
                "ai_router_direct_ready": state.presence.ai_router_direct_ready(&n.name),
                "agent": liveness.agent_json(),
                "wireguard_ip": n.wireguard_ip,
                "lan_ip": n.lan_ip,
                "last_seen": state.presence.last_seen(&n.name),
                "version": n.version,
                "created_at": created_at,
                "platform": n.platform,
            });
            if let Some(devices) = converge::device_platforms(&db_node, liveness, reported.as_ref())
            {
                data["devices"] = json!(devices);
            }
            Some(data)
        }
        "instance.created" | "instance.updated" => {
            let i: StoredInstance = serde_json::from_str(snapshot).ok()?;
            Some(json!({
                "id": i.id,
                "project": i.project,
                "project_id": i.project_id,
                "node": i.node,
                "worker_node": i.worker_node,
                "name": i.name,
                "status": i.status,
                "branch": i.branch,
                "domain": i.domain,
                "url": i.url,
                "container": i.container,
                "kind": i.kind,
                "power": i.power,
                "ip": i.ip,
                "remote_control": i.remote_control,
                "starting_commit": i.starting_commit,
                "created_at": parse_ts(&i.created_at)?,
                "updated_at": parse_ts(&i.updated_at)?,
            }))
        }
        "route.created" | "route.updated" => {
            let r: StoredRoute = serde_json::from_str(snapshot).ok()?;
            Some(json!({
                "id": r.id,
                "domain": r.domain,
                "publication": r.publication,
                "node": r.node,
                "instance_id": r.instance_id,
                "upstream": r.upstream,
                "web_root": r.web_root,
                "status": r.status,
                "targets": r.targets,
                "updated_at": parse_ts(&r.updated_at)?,
            }))
        }
        "process.created" | "process.updated" => {
            let p: StoredProcess = serde_json::from_str(snapshot).ok()?;
            Some(json!({
                "id": p.id,
                "node": p.node,
                "instance_id": p.instance_id,
                "name": p.name,
                "runtime": p.runtime,
                "desired_state": p.desired_state,
                "status": p.status,
                "runtime_status": p.runtime_status,
                "updated_at": parse_ts(&p.updated_at)?,
            }))
        }
        "schedule.created" | "schedule.updated" => {
            let mut s: Value = serde_json::from_str(snapshot).ok()?;
            for key in ["created_at", "updated_at", "last_run_at"] {
                s[key] = json!(parse_opt_ts(s[key].as_str()));
            }
            Some(s)
        }
        "tool.created" | "tool.updated" => {
            let t: StoredTool = serde_json::from_str(snapshot).ok()?;
            Some(json!({
                "id": t.id,
                "node": t.node,
                "manager": t.manager,
                "package": t.package,
                "display_name": t.display_name,
                "status": t.status,
                "installed_version": t.installed_version,
                "available_version": t.available_version,
                "needs_quit": t.needs_quit != 0,
                "updates_checked_at": parse_opt_ts(t.updates_checked_at.as_deref()),
                "failed_operation": t.failed_operation,
                "error_code": t.error_code,
                "repository": t.repository,
                "desired_version": t.desired_version,
                "version_constraint": t.version_constraint,
                "owned": t.owned != 0,
                "core": t.core != 0,
                "pinned": t.pinned != 0,
                "created_at": parse_ts(&t.created_at)?,
                "updated_at": parse_ts(&t.updated_at)?,
            }))
        }
        "operation.created" | "operation.updated" => {
            let o: StoredOperation = serde_json::from_str(snapshot).ok()?;
            Some(json!({
                "id": o.id,
                "node": o.node,
                "kind": o.kind,
                "status": o.status,
                "error": o.error,
                "created_at": parse_ts(&o.created_at)?,
                "finished_at": parse_opt_ts(o.finished_at.as_deref()),
                "progress": o.progress,
            }))
        }
        "activity.created" => {
            let a: StoredActivity = serde_json::from_str(snapshot).ok()?;
            Some(json!({
                "id": a.id,
                "request_id": a.request_id,
                "command": a.command,
                "status": a.status,
                "error_code": a.error_code,
                "message": a.message,
                "caller_node": a.caller_node,
                "target_node": a.target_node,
                "target_type": a.target_type,
                "target_id": a.target_id,
                "operation_id": a.operation_id,
                "duration_ms": a.duration_ms,
                "created_at": parse_ts(&a.created_at)?,
            }))
        }
        _ => None,
    }
}

/// One envelope, or None when the event carries no valid snapshot.
fn envelope(state: &AppState, event: &Pending) -> Option<Value> {
    let (mut id, data) = match &event.data {
        EventData::Core {
            record_id,
            snapshot,
            ..
        } => (envelope_id(record_id), {
            let mut data = decode_snapshot(state, event.kind, snapshot)?;
            redact_strings(&mut data);
            data
        }),
        EventData::Extension { id, data, .. } => (
            serde_json::to_value(id).ok()?,
            crate::redact::sanitize(&serde_json::from_slice(data).ok()?),
        ),
    };
    redact_strings(&mut id);
    Some(json!({
        "type": event.kind,
        "id": id,
        "at": event.at,
        "data": data,
    }))
}

/// Runs every string through the shared secret redaction, so an Operation's error or Activity
/// message never reaches a client with a secret in it, whatever wrote it.
fn redact_strings(value: &mut Value) {
    match value {
        Value::String(s) => *s = orbit_redact::redact_text(s),
        Value::Array(items) => items.iter_mut().for_each(redact_strings),
        Value::Object(map) => map.values_mut().for_each(redact_strings),
        _ => {}
    }
}

/// Sends each committed event already queued, in commit order, through `publish` (subject, payload). Returns how many
/// went out. For tests, which read the queue without a publisher.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn drain<F, Fut>(state: &AppState, mut publish: F) -> usize
where
    F: FnMut(String, Vec<u8>) -> Fut,
    Fut: Future<Output = bool>,
{
    let queued: Vec<Pending> = {
        let mut rx = state.events.rx.lock().expect("outbox receiver");
        let Some(rx) = rx.as_mut() else {
            return 0;
        };
        std::iter::from_fn(|| rx.try_recv().ok()).collect()
    };
    let mut sent = 0;
    for event in queued {
        let Some(envelope) = envelope(state, &event) else {
            continue;
        };
        let subject = event.subject(&state.subject_prefix);
        if publish(subject, envelope.to_string().into_bytes()).await {
            sent += 1;
        }
    }
    sent
}

/// What an app hears on [`fleet::CONN_EVENTS`]: that something changed. It reads what over HTTP, with its own rights.
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Notice {
    #[serde(rename = "type")]
    kind: &'static str,
    /// The record, or none when only some may know which one it is.
    id: Option<Value>,
    /// The task a thread event belongs to, which has no record of its own over HTTP.
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<Value>,
}

impl Notice {
    /// The notice of `event`; none when the event carries no valid snapshot. One for a single profile names nothing: every app
    /// hears it, and reads its own profile.
    fn of(state: &AppState, event: &Pending) -> Option<Self> {
        let private = matches!(
            event.data,
            EventData::Extension {
                audience: Audience::Profile(_),
                ..
            }
        );
        if private {
            return Some(Self {
                kind: event.kind,
                id: None,
                task_id: None,
            });
        }
        let envelope = envelope(state, event)?;
        let data = &envelope["data"];
        let task = ["task_id", "task_group_id"]
            .into_iter()
            .map(|key| &data[key])
            .find(|value| !value.is_null());
        Some(Self {
            kind: event.kind,
            id: Some(envelope["id"].clone()),
            task_id: task.cloned(),
        })
    }
}

/// The next event and all that came with it; none once nothing comes any more.
async fn batch(queue: &mut mpsc::UnboundedReceiver<Arc<Pending>>) -> Option<Vec<Arc<Pending>>> {
    let mut batch = vec![queue.recv().await?];
    while let Ok(more) = queue.try_recv() {
        batch.push(more);
    }
    Some(batch)
}

/// Whether the Instances that some node hosts changed.
fn instances_changed(batch: &[Arc<Pending>]) -> bool {
    batch
        .iter()
        .any(|event| matches!(event.kind, "instance.updated" | "instance.deleted"))
}

/// The nodes whose managed Tools or Processes changed, each once.
fn managed_changed(batch: &[Arc<Pending>]) -> std::collections::BTreeSet<String> {
    batch
        .iter()
        .filter_map(|event| managed_changed_node(event))
        .collect()
}

/// Sends each committed event as it arrives until the Hub stops: it waits on the outbox, never on a timer. The
/// presence view queues `node.updated` when a node goes online or offline ([`crate::presence`]).
///
/// NATS and the message bus each get every event, at their own pace.
pub async fn run(state: AppState) {
    let Some(mut rx) = state.events.take() else {
        tracing::error!("record events already have a publisher");
        return;
    };
    let (nats, on_nats) = mpsc::unbounded_channel();
    let (bus, on_bus) = mpsc::unbounded_channel();
    let hand_out = async move {
        while let Some(event) = rx.recv().await {
            let event = Arc::new(event);
            let _ = nats.send(Arc::clone(&event));
            let _ = bus.send(event);
        }
    };
    tokio::join!(
        hand_out,
        tell_nats(&state, on_nats),
        tell_bus(&state, on_bus)
    );
}

/// Tells of each event over the message bus. What happens while the Hub is away from it is told to nobody.
async fn tell_bus(state: &AppState, mut events: mpsc::UnboundedReceiver<Arc<Pending>>) {
    let link = &state.bus_link;
    while let Some(batch) = batch(&mut events).await {
        if !link.connected() {
            continue;
        }
        if instances_changed(&batch) {
            link.notify_all(fleet::Notice::Instances).await;
        }
        for node in managed_changed(&batch) {
            link.notify_node(&node, fleet::Notice::Managed).await;
        }
        let mut told = Vec::new();
        for event in &batch {
            // Several changes of one record at once are one thing to read again.
            if let Some(notice) = Notice::of(state, event)
                && !told.contains(&notice)
            {
                link.tell_apps(&notice);
                told.push(notice);
            }
        }
    }
}

/// Publishes each event on NATS.
async fn tell_nats(state: &AppState, mut events: mpsc::UnboundedReceiver<Arc<Pending>>) {
    let js = jetstream::new(state.nats.clone());
    while let Some(batch) = batch(&mut events).await {
        if instances_changed(&batch)
            && let Err(error) = state
                .nats
                .publish(
                    orbit_proto::conn::inventory_changed(&state.subject_prefix),
                    Default::default(),
                )
                .await
        {
            tracing::warn!(%error, "Conn inventory notification failed");
        }
        for node in managed_changed(&batch) {
            // An agent that has no token right now asks for all of it when it is back.
            let token = match crate::db::node_wire::token(&node).await {
                Ok(Some(token)) => token,
                Ok(None) => continue,
                Err(error) => {
                    tracing::warn!(%error, %node, "managed inventory notification failed");
                    continue;
                }
            };
            if let Err(error) = state
                .nats
                .publish(
                    orbit_proto::managed::changed_subject(&state.subject_prefix, &token),
                    Default::default(),
                )
                .await
            {
                tracing::warn!(%error, %node, "managed inventory notification failed");
            }
        }
        for event in &batch {
            let Some(envelope) = envelope(state, event) else {
                continue;
            };
            let subject = event.subject(&state.subject_prefix);
            let published = match js.publish(subject, envelope.to_string().into()).await {
                Ok(ack) => ack.await,
                Err(err) => Err(err),
            };
            if let Err(err) = published {
                tracing::warn!(%err, kind = event.kind, "store record event");
            }
        }
    }
}

/// Returns the target node name when a committed event changes a node's managed Tools or
/// node-scoped Processes policy, and `None` for observed-only refreshes or unrelated records.
fn managed_changed_node(event: &Pending) -> Option<String> {
    let EventData::Core {
        snapshot,
        notify_managed: true,
        ..
    } = &event.data
    else {
        return None;
    };
    let value: Value = serde_json::from_str(snapshot).ok()?;
    match event.kind {
        "tool.created" | "tool.updated" | "tool.deleted" => {
            if value["manager"]
                .as_str()
                .zip(value["package"].as_str())
                .is_some_and(|(manager, package)| db::tools::is_core_tool(manager, package))
            {
                return None;
            }
            value["node"]
                .as_str()
                .filter(|n| orbit_proto::is_subject_token(n))
                .map(str::to_owned)
        }
        "process.created" | "process.updated" | "process.deleted" => {
            if !value["instance_id"].is_null() {
                return None;
            }
            value["node"]
                .as_str()
                .filter(|n| orbit_proto::is_subject_token(n))
                .map(str::to_owned)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn core_event(kind: &'static str, snapshot: Value, notify_managed: bool) -> Pending {
        Pending {
            kind,
            data: EventData::Core {
                record_id: "1".into(),
                snapshot: snapshot.to_string(),
                notify_managed,
            },
            at: "2026-12-11T01:00:00.000Z".into(),
        }
    }

    #[test]
    fn managed_changed_fires_only_for_policy_tool_and_node_process_changes() {
        let tool = json!({"id": 1, "node": "nick", "manager": "brew", "package": "ripgrep"});
        assert_eq!(
            managed_changed_node(&core_event("tool.created", tool.clone(), true)).as_deref(),
            Some("nick")
        );
        assert_eq!(
            managed_changed_node(&core_event("tool.updated", tool.clone(), true)).as_deref(),
            Some("nick")
        );
        assert_eq!(
            managed_changed_node(&core_event("tool.deleted", tool.clone(), true)).as_deref(),
            Some("nick")
        );
        // Observed NodeState refreshes set notify_managed = false so they never bounce back.
        assert_eq!(
            managed_changed_node(&core_event("tool.updated", tool, false)),
            None
        );
        // Core agent Tool is excluded from managed inventory under both legacy "agent" and
        // unified "orbit" managers, while non-core "orbit" tools notify managed inventory.
        for manager in ["agent", "orbit"] {
            let core =
                json!({"id": 2, "node": "nick", "manager": manager, "package": "orbit-agent"});
            assert_eq!(
                managed_changed_node(&core_event("tool.updated", core, true)),
                None
            );
        }
        let orbit_app =
            json!({"id": 5, "node": "nick", "manager": "orbit", "package": "example-app"});
        assert_eq!(
            managed_changed_node(&core_event("tool.updated", orbit_app, true)).as_deref(),
            Some("nick")
        );
        // Node-scoped Processes notify; Instance-scoped Processes do not.
        let node_proc = json!({"id": 3, "node": "nick", "instance_id": null, "name": "caddy"});
        let inst_proc = json!({"id": 4, "node": "nick", "instance_id": 9, "name": "worker"});
        assert_eq!(
            managed_changed_node(&core_event("process.created", node_proc, true)).as_deref(),
            Some("nick")
        );
        assert_eq!(
            managed_changed_node(&core_event("process.created", inst_proc, true)),
            None
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_orbit_app_install_that_settles_notifies_its_node(app: laravel::Application) {
        let state = crate::testing::state(&app).await;
        let mut events = state.events.take().expect("the outbox receiver");
        let now = Utc::now();
        db::insert_node("mac-notice", "10.44.0.24", &[], now)
            .await
            .unwrap();
        let tool = db::tools::ensure_orbit_app_enrolled("mac-notice", "sample-app", None, now)
            .await
            .unwrap();
        let mut noticed = || {
            let mut nodes = Vec::new();
            while let Ok(event) = events.try_recv() {
                nodes.extend(managed_changed_node(&event));
            }
            nodes
        };
        assert_eq!(noticed(), ["mac-notice"]);

        let commit = "1111111111111111111111111111111111111111";
        db::tools::mark_orbit_app_failed(tool.id, commit, "install", "test.failed", now)
            .await
            .unwrap();
        assert_eq!(noticed(), ["mac-notice"]);
        db::tools::mark_orbit_app_installed(tool.id, commit, None, false, now)
            .await
            .unwrap();
        assert_eq!(noticed(), ["mac-notice"]);
    }

    use std::time::{Duration, Instant};

    use orbit_bus_client::client::{Delivery, Event, Feed};
    use orbit_bus_client::{Client, Credentials};
    use orbit_bus_proto::{Id, ticket::Claims};

    use crate::live_bus::{LiveBus, eventually, identity};

    const LIMIT: Duration = Duration::from_secs(20);

    /// The app of the person at the serving host, on `bus`.
    async fn person(state: &AppState, bus: &LiveBus) -> Client {
        let at = crate::bus_link::usable(state).await.unwrap().endpoint;
        let user = crate::testing::SERVING_NODE;
        let known = state.bus_access.user(user).await.unwrap().unwrap();
        let now = Utc::now().timestamp();
        let claims = Claims {
            id: Id([7; 16]),
            user: identity(user).await,
            generation: known.tickets(&at),
            issued_at: now,
            expires_at: now + 900,
        };
        let key = db::hub_key::signing_key().await.unwrap();
        bus.dial(Credentials::Ticket(claims.sign(&key)))
    }

    /// The next message: the end of its subject and what it holds.
    async fn heard(feed: &mut Feed<Delivery>) -> (String, Value) {
        let next = async {
            loop {
                match feed.next().await.unwrap() {
                    Event::Item(Delivery::Message {
                        subject, payload, ..
                    }) => {
                        let payload = serde_json::from_slice(&payload).unwrap_or(Value::Null);
                        let name = subject.rsplit_once('.').unwrap().1;
                        return (name.to_owned(), payload);
                    }
                    Event::Item(missed) => panic!("{missed:?}"),
                    Event::Current | Event::Interrupted => {}
                }
            }
        };
        let next = tokio::time::timeout(LIMIT, next).await;
        next.expect("nothing was heard")
    }

    fn instance_deleted(id: i64) -> Pending {
        let snapshot = json!({"id": id, "name": "shop", "project_id": 1, "node": "nick"});
        let mut event = core_event("instance.deleted", snapshot, true);
        if let EventData::Core { record_id, .. } = &mut event.data {
            *record_id = id.to_string();
        }
        event
    }

    fn extension_event(kind: &'static str, audience: Audience, data: &Value) -> Pending {
        let data = EventData::Extension {
            id: RecordId::Number(5),
            audience,
            data: data.to_string().into_bytes(),
        };
        Pending {
            data,
            ..core_event(kind, Value::Null, false)
        }
    }

    /// No NATS server answers in this test, and each event waits seconds for one. The bus hears all of them meanwhile.
    #[laravel::test(app = crate::testing::testing)]
    async fn changes_reach_the_bus_while_nats_is_away(app: laravel::Application) {
        let state: AppState = (*crate::testing::state(&app).await).clone();
        let mut bus = LiveBus::serving(&state).await;
        db::insert_node("nick", "nick", &[], Utc::now())
            .await
            .unwrap();
        db::access::set_address("nick", Some("10.44.0.24"))
            .await
            .unwrap();
        let node = bus.join(&state, "nick").await;
        let mut notices = node
            .subscribe(&format!("node.{}.notice.*", identity("nick").await))
            .await
            .unwrap();
        let person = person(&state, &bus).await;
        let mut changes = person.subscribe(fleet::CONN_EVENTS).await.unwrap();
        drain(&state, async |_, _| true).await;
        laravel::task::spawn(run(state.clone()));

        let began = Instant::now();
        for id in 0..20 {
            state.events.send(instance_deleted(id));
            assert_eq!(heard(&mut notices).await.0, "instances");
            let notice = json!({"type": "instance.deleted", "id": id});
            assert_eq!(heard(&mut changes).await, ("events".into(), notice));
        }
        assert!(
            began.elapsed() < Duration::from_secs(5),
            "it waited for NATS"
        );

        // What only some may know names nothing, and nobody hears what a record holds.
        let tool = json!({"id": 1, "node": "nick", "manager": "brew", "package": "ripgrep"});
        state.events.send(core_event("tool.deleted", tool, true));
        assert_eq!(heard(&mut notices).await.0, "managed");
        let notice = json!({"type": "tool.deleted", "id": 1});
        assert_eq!(heard(&mut changes).await.1, notice);
        let data = json!({"task_id": 9, "title": "synthetic"});
        for (audience, notice) in [
            (
                Audience::Fleet,
                json!({"type": "chat.updated", "id": 5, "task_id": 9}),
            ),
            (
                Audience::Profile(3),
                json!({"type": "chat.updated", "id": null}),
            ),
        ] {
            let event = extension_event("chat.updated", audience, &data);
            state.events.send(event);
            assert_eq!(heard(&mut changes).await.1, notice);
        }

        // Whoever comes back reads everything again, so what happened meanwhile does not come. What happens next does.
        bus.stop().await;
        eventually(async || !state.bus_link.connected()).await;
        state.events.send(instance_deleted(30));
        tokio::time::sleep(Duration::from_millis(100)).await;
        bus.start().await;
        eventually(async || crate::bus_link::usable(&state).await.is_some()).await;
        for (client, name) in [(&node, "the node"), (&person, "the app")] {
            let back = tokio::time::timeout(LIMIT, client.connected()).await;
            back.unwrap_or_else(|_| panic!("{name} is not back"));
        }
        // A subscription opens again a moment after its connection. The node that came back is news as well.
        let mut deleted = async || {
            loop {
                let (_, notice) = heard(&mut changes).await;
                match notice["type"].as_str() {
                    Some("instance.deleted") => return notice["id"].as_i64().unwrap(),
                    Some("node.updated") if notice["id"] == "nick" => {}
                    _ => panic!("unexpected: {notice}"),
                }
            }
        };
        let again = async {
            for id in 31.. {
                state.events.send(instance_deleted(id));
                let soon = Duration::from_millis(200);
                if let Ok(id) = tokio::time::timeout(soon, deleted()).await {
                    return id;
                }
            }
            unreachable!()
        };
        assert!(again.await > 30);
    }

    /// NATS gets every event in every state of the bus: without one, with one, while it stands still and the Hub has not noticed
    /// yet, and once it is gone.
    #[laravel::test(app = crate::testing::testing)]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_changes_reach_nats_whatever_the_bus_does(app: laravel::Application) {
        use futures::StreamExt as _;

        let nats = crate::bus::test_nats::Nats::start().await;
        let mut state: AppState = (*crate::testing::state(&app).await).clone();
        state.nats = nats.connect().await;
        let _replay = replay::start(&state).await.unwrap();
        let client = nats.connect().await;
        let mut events = client
            .subscribe("orbit.events.instance.deleted")
            .await
            .unwrap();
        let inventory = orbit_proto::conn::inventory_changed(&state.subject_prefix);
        let mut inventory = client.subscribe(inventory).await.unwrap();
        client.flush().await.unwrap();
        drain(&state, async |_, _| true).await;
        laravel::task::spawn(run(state.clone()));
        let mut changed = async |ids: std::ops::Range<i64>| {
            let began = Instant::now();
            ids.clone()
                .for_each(|id| state.events.send(instance_deleted(id)));
            for id in ids {
                let event = tokio::time::timeout(LIMIT, events.next()).await;
                let event = event.unwrap().unwrap();
                let event: Value = serde_json::from_slice(&event.payload).unwrap();
                assert_eq!(
                    (&event["id"], &event["data"]["name"]),
                    (&json!(id), &json!("shop"))
                );
            }
            let told = tokio::time::timeout(LIMIT, inventory.next()).await;
            assert!(told.unwrap().is_some());
            began.elapsed()
        };
        changed(0..1).await;

        let mut bus = LiveBus::serving(&state).await;
        let person = person(&state, &bus).await;
        let mut changes = person.subscribe(fleet::CONN_EVENTS).await.unwrap();
        changed(1..2).await;
        // The nodes of this test are news as well.
        let both = async { while heard(&mut changes).await.1["id"] != 1 {} };
        tokio::time::timeout(LIMIT, both).await.unwrap();

        // More than the bus's client takes before it waits for the connection.
        bus.reachable(false);
        let stands = changed(2..150).await;
        assert!(state.bus_link.connected(), "the Hub noticed already");
        assert!(
            stands < Duration::from_secs(2),
            "NATS waited for the bus: {stands:?}"
        );
        eventually(async || !state.bus_link.connected()).await;
        changed(150..151).await;
        bus.reachable(true);
        eventually(async || state.bus_link.connected()).await;
        bus.stop().await;
        changed(151..152).await;
    }
}
