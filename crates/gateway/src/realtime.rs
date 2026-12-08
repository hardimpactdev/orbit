//! Record events for open clients, Orbit's realtime model on NATS. The Rust code that changes a node, Instance, Route,
//! Process, Operation or Activity queues the record's fixed snapshot in the same transaction ([`created`], [`updated`],
//! [`deleted`]); the snapshot reaches the [`Outbox`] only once that transaction commits (a rollback drops it), and
//! [`run`] decodes each one in commit order, normalizes timestamps, redacts strings and sends it on
//! `<prefix>.events.<type>`. A client subscribes once to `<prefix>.events.>`, authenticated by the API's bearer token
//! through the NATS auth callout ([`crate::nats_auth`]).
//!
//! Each event is Orbit's envelope `{type, id, at, data}`. `data` is the fixed snapshot read in the transaction that made
//! the change: no Operation `input` or `result`, no Process `spec`/`runtime_config`, no Instance `.env`, and no Activity
//! `properties`. A `*.deleted` event carries a short identifying snapshot, read before the row goes.
//!
//! A transaction never waits on NATS: queuing only registers after-commit work, which hands the event to the
//! publisher's channel without blocking. Events are live notices, not a log: one queued while no publisher runs, or
//! lost with the process, is gone; a client reads the lists again after it reconnects.

use std::time::Duration;

use chrono::{DateTime, Utc};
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

/// Every event type a client can receive.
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
    "process.created",
    "process.updated",
    "process.deleted",
    "operation.created",
    "operation.updated",
    "activity.created",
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
            } => {
                format!("{prefix}.profiles.{id}.{}", self.kind)
            }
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
            Self::Operation(_) => "operation",
            Self::Activity(_) => "activity",
        }
    }

    fn id(self) -> String {
        match self {
            Self::Node(name) => name.to_owned(),
            Self::Instance(id) | Self::Route(id) | Self::Process(id) | Self::Activity(id) => {
                id.to_string()
            }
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
            Self::Operation(_) => OPERATION_SNAPSHOT,
            Self::Activity(_) => ACTIVITY_SNAPSHOT,
        }
    }

    /// The short snapshot a `deleted` event carries; none for a record clients never see deleted.
    fn deleted_sql(self) -> Option<&'static str> {
        Some(match self {
            Self::Node(_) => "SELECT json_object('name', name) FROM nodes WHERE name = ?1",
            Self::Instance(_) => {
                "SELECT json_object('id', id, 'name', name, 'project_id', project_id, 'node', node)
                 FROM instances WHERE id = ?1"
            }
            Self::Route(_) => {
                "SELECT json_object('id', id, 'domain', domain, 'node', node) FROM routes WHERE id = ?1"
            }
            Self::Process(_) => {
                "SELECT json_object('id', id, 'name', name, 'node', node, 'instance_id', instance_id)
                 FROM processes WHERE id = ?1"
            }
            Self::Operation(_) | Self::Activity(_) => return None,
        })
    }

    async fn read(self, statement: &'static str) -> db::Result<Option<String>> {
        let query = db::sql(statement)?;
        let query = match self {
            Self::Node(name) => query.bind(name.to_owned()),
            Self::Instance(id) | Self::Route(id) | Self::Process(id) | Self::Activity(id) => {
                query.bind(id)
            }
            Self::Operation(id) => query.bind(id.to_string()),
        };
        query.scalar::<String>().await
    }
}

const NODE_SNAPSHOT: &str = "SELECT json_object(
    'name', n.name, 'host', n.host, 'version', n.version,
    'checked_in', n.seal_key IS NOT NULL OR n.version IS NOT NULL,
    'created_at', n.created_at, 'platform', n.platform,
    'wireguard_ip', n.wireguard_ip, 'agent', n.agent,
    'roles', json(COALESCE(
        (SELECT json_group_array(json_object('role', role, 'status', status, 'created_at', created_at))
         FROM (SELECT role, status, created_at FROM node_roles WHERE node = n.name ORDER BY role)),
        '[]')))
    FROM nodes n WHERE n.name = ?1";

const INSTANCE_SNAPSHOT: &str = "SELECT json_object(
    'id', i.id, 'project_id', i.project_id,
    'project', COALESCE((SELECT slug FROM projects WHERE id = i.project_id), ''),
    'node', i.node, 'name', i.name, 'status', i.status, 'branch', i.branch, 'domain', i.domain,
    'url', CASE WHEN i.domain IS NOT NULL THEN 'https://' || i.domain ELSE NULL END,
    'container', i.container, 'kind', i.kind, 'power', i.power, 'starting_commit', i.starting_commit,
    'created_at', i.created_at, 'updated_at', i.updated_at)
    FROM instances i WHERE i.id = ?1";

const ROUTE_SNAPSHOT: &str = "SELECT json_object(
    'id', r.id, 'domain', r.domain, 'publication', r.publication, 'node', r.node,
    'instance_id', r.instance_id, 'upstream', r.upstream, 'web_root', r.web_root, 'status', r.status,
    'targets', json(CASE WHEN r.instance_id IS NOT NULL THEN json_array(r.instance_id) ELSE '[]' END),
    'updated_at', r.updated_at)
    FROM routes r WHERE r.id = ?1";

const PROCESS_SNAPSHOT: &str = "SELECT json_object(
    'id', p.id, 'node', p.node, 'instance_id', p.instance_id, 'name', p.name, 'runtime', p.runtime,
    'desired_state', p.desired_state, 'status', p.status, 'runtime_status', p.runtime_status,
    'updated_at', p.updated_at)
    FROM processes p WHERE p.id = ?1";

const OPERATION_SNAPSHOT: &str = "SELECT json_object(
    'id', o.id, 'node', o.node, 'kind', o.kind, 'status', o.status, 'error', o.error,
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
        // A tool run of the Gateway binary has no state and no clients.
        if let Ok(state) = laravel::container::resolve::<AppState>().await {
            state.events.send(event);
        }
        Ok(())
    })
    .await
}

pub(crate) async fn publish_extension(event: PendingEvent) -> HostResult<()> {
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

/// `<record>.created`, with the snapshot read now. Call it after the insert, in the same transaction.
pub async fn created(record: Record<'_>) -> db::Result<()> {
    changed(record, "created").await
}

/// `<record>.updated`, with the snapshot read now. Call it after the change, in the same transaction.
pub async fn updated(record: Record<'_>) -> db::Result<()> {
    changed(record, "updated").await
}

async fn changed(record: Record<'_>, change: &str) -> db::Result<()> {
    let Some(snapshot) = record.read(record.snapshot_sql()).await? else {
        return Ok(());
    };
    queue(
        event_type(record, change),
        EventData::Core {
            record_id: record.id(),
            snapshot,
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
        },
    )
    .await
}

/// What a `DELETE FROM processes ...` returns for [`processes_deleted_rows`]: each row's id and `process.deleted`
/// snapshot, read as the row goes. A literal, for `concat!`.
macro_rules! process_deleted_returning {
    () => {
        " RETURNING id, json_object('id', id, 'name', name, 'node', node, 'instance_id', instance_id)"
    };
}
pub(crate) use process_deleted_returning;

/// `process.deleted` for each row a delete with [`process_deleted_returning`] returned. Returns how many went.
pub async fn processes_deleted_rows(rows: &[laravel::db::AnyRow]) -> db::Result<usize> {
    for r in rows {
        let id: i64 = r.try_get(0)?;
        queue(
            event_type(Record::Process(id), "deleted"),
            EventData::Core {
                record_id: id.to_string(),
                snapshot: r.try_get(1)?,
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
    role: String,
    status: String,
    created_at: DateTime<Utc>,
}

#[derive(Deserialize)]
struct StoredNode {
    name: String,
    host: String,
    version: Option<String>,
    /// 1 when the node's agent ever checked in.
    #[serde(default)]
    checked_in: i64,
    created_at: String,
    platform: String,
    wireguard_ip: Option<String>,
    agent: i64,
    #[serde(default)]
    roles: Vec<StoredRole>,
}

#[derive(Deserialize)]
struct StoredInstance {
    id: i64,
    project_id: i64,
    project: String,
    node: String,
    name: String,
    status: String,
    branch: Option<String>,
    domain: Option<String>,
    url: Option<String>,
    container: Option<String>,
    kind: String,
    power: String,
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
        "node.created" | "node.updated" => {
            let n: StoredNode = serde_json::from_str(snapshot).ok()?;
            let now = Utc::now();
            let created_at = parse_ts(&n.created_at)?;
            let liveness = state.presence.liveness(&n.name, n.checked_in != 0);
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
                agent: n.agent != 0,
                settings: Default::default(),
            };
            let fresh = state
                .node_states
                .newest(&n.name)
                .filter(|(_, at)| converge::is_fresh(*at, now));
            let items = converge::items(
                &converge::desired(&db_node, &[]),
                fresh.as_ref().map(|(s, _)| s),
            );
            let health = converge::health(liveness, &items);
            Some(json!({
                "name": n.name,
                "host": n.host,
                "roles": roles,
                "online": liveness.is_online(),
                "health": health,
                "agent": if db_node.agent { liveness.agent_json() } else { json!(false) },
                "wireguard_ip": n.wireguard_ip,
                "last_seen": state.presence.last_seen(&n.name),
                "version": n.version,
                "created_at": created_at,
                "platform": n.platform,
            }))
        }
        "instance.created" | "instance.updated" => {
            let i: StoredInstance = serde_json::from_str(snapshot).ok()?;
            Some(json!({
                "id": i.id,
                "project": i.project,
                "project_id": i.project_id,
                "node": i.node,
                "name": i.name,
                "status": i.status,
                "branch": i.branch,
                "domain": i.domain,
                "url": i.url,
                "container": i.container,
                "kind": i.kind,
                "power": i.power,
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
    let (id, mut data) = match &event.data {
        EventData::Core {
            record_id,
            snapshot,
        } => (
            envelope_id(record_id),
            decode_snapshot(state, event.kind, snapshot)?,
        ),
        EventData::Extension { id, data, .. } => (
            serde_json::to_value(id).ok()?,
            serde_json::from_slice(data).ok()?,
        ),
    };
    redact_strings(&mut data);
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
#[cfg(test)]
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

/// Sends each committed event as it arrives until the Gateway stops: it waits on the outbox, never on a timer. The
/// presence view queues `node.updated` when a node goes online or offline ([`crate::presence`]).
pub async fn run(state: AppState) {
    let Some(mut rx) = state.events.take() else {
        tracing::error!("record events already have a publisher");
        return;
    };
    while let Some(event) = rx.recv().await {
        let mut batch = vec![event];
        while let Ok(more) = rx.try_recv() {
            batch.push(more);
        }
        for event in &batch {
            let Some(envelope) = envelope(&state, event) else {
                continue;
            };
            let subject = event.subject(&state.subject_prefix);
            if let Err(err) = state
                .nats
                .publish(subject, envelope.to_string().into())
                .await
            {
                tracing::warn!(%err, kind = event.kind, "publish record event");
            }
        }
        if let Err(err) = tokio::time::timeout(Duration::from_secs(2), state.nats.flush())
            .await
            .map_err(|_| "timed out".to_owned())
            .and_then(|r| r.map_err(|e| e.to_string()))
        {
            tracing::warn!(%err, "flush record events");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};

    use axum::http::{Method, StatusCode};
    use laravel::Application;
    use serde_json::json;

    use super::*;
    use crate::api::tests::{call, finished, state};

    /// A subscribed client: every event published on `<prefix>.events.>`.
    #[derive(Clone, Default)]
    struct Client(Arc<Mutex<Vec<(String, Value)>>>);

    impl Client {
        fn publish(&self) -> impl FnMut(String, Vec<u8>) -> std::future::Ready<bool> + '_ {
            |subject, payload| {
                if subject.starts_with("orbit.events.") {
                    let event: Value = serde_json::from_slice(&payload).unwrap();
                    self.0.lock().unwrap().push((subject, event));
                }
                std::future::ready(true)
            }
        }

        fn types(&self) -> HashSet<String> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .map(|(_, e)| e["type"].as_str().unwrap().to_owned())
                .collect()
        }

        fn all(&self) -> Vec<(String, Value)> {
            self.0.lock().unwrap().clone()
        }
    }

    /// An offline app-dev node and a Laravel Project, as the Instance tests set them up.
    async fn fleet(s: &crate::api::tests::TestState) {
        db::insert_node("dev", "10.0.0.5", &["app-dev".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("dev", "app-dev", "active", Utc::now())
            .await
            .unwrap();
        let (status, body) = call(
            s,
            Method::POST,
            "/api/v1/projects",
            Some(json!({"slug": "shop", "type": "laravel-app",
                "repository_url": "https://github.com/acme/shop.git", "root": "public", "default_branch": "main"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    /// Operations that change each record kind: instance:create (an Instance and its Route), node:role:add and
    /// process:create, each run to its end (the node is offline, so each fails there).
    async fn operate(s: &crate::api::tests::TestState) {
        let starts = [
            (
                "/api/v1/instances",
                json!({"project": "shop", "node": "dev", "name": "default", "domain": "shop.orbit"}),
            ),
            ("/api/v1/nodes/dev/roles", json!({"role": "database"})),
            (
                "/api/v1/processes",
                json!({"target_type": "node", "target_id": "dev", "name": "web",
                "runtime": "systemd", "command": ["/usr/bin/sleep", "infinity"],
                "environment": {"API_KEY": "hunter2hunter2"}, "start": true}),
            ),
        ];
        for (path, body) in starts {
            let (status, op) = call(s, Method::POST, path, Some(body)).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{path}: {op}");
            finished(s, op["data"]["id"].as_str().unwrap()).await;
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_subscribed_client_receives_each_record_kind_an_operation_changes(app: Application) {
        let s = state(&app).await;
        fleet(&s).await;
        // Nothing queued so far goes to this client.
        drain(&s, |_, _| std::future::ready(true)).await;

        operate(&s).await;
        let client = Client::default();
        drain(&s, client.publish()).await;

        let types = client.types();
        for kind in [
            "instance.created",
            "instance.updated",
            "route.created",
            "node.updated",
            "process.created",
            "process.updated",
            "operation.created",
            "operation.updated",
            "activity.created",
        ] {
            assert!(types.contains(kind), "no {kind} in {types:?}");
        }
        for (subject, event) in client.all() {
            assert_eq!(
                subject,
                format!("orbit.events.{}", event["type"].as_str().unwrap())
            );
            assert!(
                event["at"].is_string() && event["data"].is_object(),
                "{event}"
            );
            assert!(
                !event.to_string().contains("hunter2"),
                "a secret was pushed: {event}"
            );
        }
        // The data is the fixed commit-time snapshot: no Process spec/runtime_config, no Operation
        // input/result, and Activity carries request_id without properties.
        let process = client
            .all()
            .into_iter()
            .rev()
            .find(|(_, e)| e["type"] == "process.updated")
            .unwrap()
            .1;
        assert_eq!(process["data"]["status"], "failed");
        assert!(
            process["data"].get("runtime_config").is_none(),
            "process snapshot must omit runtime_config: {process}"
        );
        let operation = client
            .all()
            .into_iter()
            .find(|(_, e)| e["type"] == "operation.created")
            .unwrap()
            .1;
        assert!(
            operation["data"].get("input").is_none() && operation["data"].get("result").is_none(),
            "operation snapshot must omit input and result: {operation}"
        );
        assert_eq!(operation["data"]["status"], "running");
        assert!(operation["data"]["progress"].is_array());
        let activity = client
            .all()
            .into_iter()
            .find(|(_, e)| e["type"] == "activity.created")
            .unwrap()
            .1;
        assert!(activity["data"]["request_id"].is_string(), "{activity}");
        assert!(activity["data"].get("properties").is_none(), "{activity}");
        let node = client
            .all()
            .into_iter()
            .find(|(_, e)| e["type"] == "node.updated")
            .unwrap()
            .1;
        assert_eq!(node["id"], "dev");
        assert_eq!(node["data"]["name"], "dev");
        assert!(node["data"]["roles"].is_array(), "{node}");

        // Every row went out once: a second pass sends nothing.
        let again = Client::default();
        assert_eq!(drain(&s, again.publish()).await, 0);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn snapshots_are_taken_at_commit_and_go_out_in_commit_order(app: Application) {
        let s = state(&app).await;
        fleet(&s).await;
        drain(&s, |_, _| std::future::ready(true)).await;
        db::reenroll_node_with_settings(
            "dev",
            "10.0.0.6",
            &["app-dev".into()],
            &orbit_proto::RoleSettings::default(),
            None,
            Utc::now(),
        )
        .await
        .unwrap();
        assert!(db::node_removal::delete("dev", false).await.unwrap());

        let client = Client::default();
        drain(&s, client.publish()).await;
        let events = client.all();
        let node_events: Vec<_> = events
            .iter()
            .filter(|(_, e)| e["type"].as_str().unwrap().starts_with("node."))
            .collect();
        // The update's snapshot was read when it committed, so the later delete does not lose it.
        assert_eq!(node_events.len(), 2, "{node_events:?}");
        assert_eq!(node_events[0].1["type"], "node.updated");
        assert_eq!(node_events[0].1["data"]["host"], "10.0.0.6");
        assert_eq!(node_events[1].1["type"], "node.deleted");
        assert_eq!(node_events[1].1["data"], json!({"name": "dev"}));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn node_rename_publishes_the_scrubbed_pair_only_after_commit(app: Application) {
        let s = state(&app).await;
        fleet(&s).await;
        db::sql("UPDATE nodes SET wireguard_public_key = 'fixture-node-key' WHERE name = 'dev'")
            .unwrap()
            .update()
            .await
            .unwrap();
        drain(&s, |_, _| std::future::ready(true)).await;

        let rollback: db::Result<()> = db::transaction(async |_| {
            db::node_settings::rename("dev", "rolled-back").await?;
            assert_eq!(drain(&s, |_, _| std::future::ready(true)).await, 0);
            Err(laravel::Error::msg("roll back the rename"))
        })
        .await;
        assert!(rollback.is_err());
        assert_eq!(drain(&s, |_, _| std::future::ready(true)).await, 0);
        assert!(db::get_node("dev").await.unwrap().is_some());

        let (status, body) = call(
            &s,
            Method::PATCH,
            "/api/v1/nodes/dev",
            Some(json!({"name": "renamed"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(db::get_node("renamed").await.unwrap().is_some());
        assert!(db::get_node("dev").await.unwrap().is_none());

        let client = Client::default();
        drain(&s, client.publish()).await;
        let events: Vec<_> = client
            .all()
            .into_iter()
            .filter(|(subject, _)| subject.starts_with("orbit.events.node."))
            .collect();
        assert_eq!(events.len(), 2, "{events:?}");
        assert_eq!(events[0].0, "orbit.events.node.deleted");
        assert_eq!(events[0].1["id"], "dev");
        assert_eq!(events[0].1["data"], json!({"name": "dev"}));
        assert_eq!(events[1].0, "orbit.events.node.updated");
        assert_eq!(events[1].1["id"], "renamed");
        assert_eq!(events[1].1["data"]["name"], "renamed");
        assert!(!events[1].1.to_string().contains("fixture-node-key"));
        assert!(events[1].1["data"].get("wireguard_public_key").is_none());
    }

    /// The keys of each event type's `data`, as clients read them.
    fn shape(kind: &str) -> Vec<&'static str> {
        let mut keys = match kind {
            "node.created" | "node.updated" => vec![
                "name",
                "host",
                "roles",
                "online",
                "health",
                "agent",
                "wireguard_ip",
                "last_seen",
                "version",
                "created_at",
                "platform",
            ],
            "node.deleted" => vec!["name"],
            "instance.created" | "instance.updated" => vec![
                "id",
                "project",
                "project_id",
                "node",
                "name",
                "status",
                "branch",
                "domain",
                "url",
                "container",
                "kind",
                "power",
                "starting_commit",
                "created_at",
                "updated_at",
            ],
            "instance.deleted" => vec!["id", "name", "project_id", "node"],
            "route.created" | "route.updated" => vec![
                "id",
                "domain",
                "publication",
                "node",
                "instance_id",
                "upstream",
                "web_root",
                "status",
                "targets",
                "updated_at",
            ],
            "route.deleted" => vec!["id", "domain", "node"],
            "process.created" | "process.updated" => vec![
                "id",
                "node",
                "instance_id",
                "name",
                "runtime",
                "desired_state",
                "status",
                "runtime_status",
                "updated_at",
            ],
            "process.deleted" => vec!["id", "name", "node", "instance_id"],
            "operation.created" | "operation.updated" => vec![
                "id",
                "node",
                "kind",
                "status",
                "error",
                "created_at",
                "finished_at",
                "progress",
            ],
            "activity.created" => vec![
                "id",
                "request_id",
                "command",
                "status",
                "error_code",
                "message",
                "caller_node",
                "target_node",
                "target_type",
                "target_id",
                "operation_id",
                "duration_ms",
                "created_at",
            ],
            other => panic!("unknown event type {other}"),
        };
        keys.sort_unstable();
        keys
    }

    /// Each change the record triggers once announced still sends its event, with the same `type`, `id` and `data`
    /// keys: a node's insert, update, role add, role change, role removal and delete; an Instance's, Route's and
    /// Process's insert, update and delete; an Operation's insert, a phase report, a phase change and its end; and an
    /// Activity.
    #[laravel::test(app = crate::app::testing)]
    async fn every_former_trigger_still_sends_its_event_with_the_same_shape(app: Application) {
        use crate::db::{activities, instances, processes, routes};

        let s = state(&app).await;
        fleet(&s).await;
        drain(&s, |_, _| std::future::ready(true)).await;
        let now = Utc::now();
        let mut expected: Vec<(&str, Value)> = Vec::new();

        // node.* (record_node_created, record_node_updated, record_node_role_*).
        db::insert_node("n2", "10.0.0.7", &[], now).await.unwrap();
        expected.push(("node.created", json!("n2")));
        db::node_settings::set_platform("n2", "linux")
            .await
            .unwrap();
        expected.push(("node.updated", json!("n2")));
        db::set_role("n2", "database", "pending", now)
            .await
            .unwrap();
        db::set_role("n2", "database", "active", now).await.unwrap();
        db::delete_role("n2", "database").await.unwrap();
        for _ in 0..3 {
            expected.push(("node.updated", json!("n2")));
        }

        // instance.*, route.*, process.*.
        let project: i64 = db::sql("SELECT id FROM projects WHERE slug = 'shop'")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        let i = instances::insert(
            &instances::NewInstance {
                project_id: project,
                node: "dev".into(),
                name: "feature".into(),
                branch: Some("feature".into()),
                root: None,
                domain: Some("feature.shop.orbit".into()),
                source_instance_id: None,
                environment: Default::default(),
            },
            now,
        )
        .await
        .unwrap();
        expected.push(("instance.created", json!(i.id)));
        instances::set_status(i.id, "active", now).await.unwrap();
        expected.push(("instance.updated", json!(i.id)));
        let route = routes::insert(
            &routes::NewRoute {
                domain: "feature.shop.orbit".into(),
                publication: "private".into(),
                node: "dev".into(),
                instance_id: Some(i.id),
                web_root: None,
                upstream: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        expected.push(("route.created", json!(route)));
        routes::set_status(route, "active", now).await.unwrap();
        expected.push(("route.updated", json!(route)));
        let p = processes::insert_process(
            &processes::NewProcess {
                node: "dev".into(),
                instance_id: Some(i.id),
                project_process_id: None,
                name: "queue".into(),
                runtime: "systemd".into(),
                spec: Default::default(),
                desired_state: "running".into(),
            },
            now,
        )
        .await
        .unwrap();
        expected.push(("process.created", json!(p.id)));
        processes::set_state(p.id, "running", None, Some("active"), now)
            .await
            .unwrap();
        expected.push(("process.updated", json!(p.id)));

        // operation.* (record_operation_*, record_operation_progress_*) and activity.created.
        let mut op = crate::operations::record("dev", "node.action", json!({"kind": "ping"}))
            .await
            .unwrap();
        expected.push(("operation.created", json!(op.id.to_string())));
        for state in ["running", "done"] {
            let progress = orbit_proto::Progress {
                order: format!("{}.ping.0", op.id),
                phase: "ping".into(),
                state: state.into(),
                seconds: None,
                detail: None,
            };
            assert!(
                crate::operations::progress::record("dev", &progress)
                    .await
                    .unwrap()
            );
            expected.push(("operation.updated", json!(op.id.to_string())));
        }
        op.status = db::Status::Succeeded;
        op.finished_at = Some(now);
        db::finish_operation(&op).await.unwrap();
        expected.push(("operation.updated", json!(op.id.to_string())));
        let activity = activities::insert(&activities::NewActivity {
            request_id: "r1".into(),
            command: "node:update".into(),
            method: "PATCH".into(),
            path: "/api/v1/nodes/n2".into(),
            status: "succeeded",
            http_status: 200,
            error_code: None,
            message: None,
            caller_node: None,
            caller_ip: None,
            target_node: Some("n2".into()),
            target_type: Some("node".into()),
            target_id: Some("n2".into()),
            operation_id: None,
            duration_ms: 3,
            properties: json!({}),
            created_at: now,
        })
        .await
        .unwrap();
        expected.push(("activity.created", json!(activity)));

        // The deletes (record_*_deleted); an Instance's delete takes its Processes with it.
        routes::delete(route).await.unwrap();
        expected.push(("route.deleted", json!(route)));
        instances::delete(i.id).await.unwrap();
        expected.push(("process.deleted", json!(p.id)));
        expected.push(("instance.deleted", json!(i.id)));
        assert!(db::node_removal::delete("n2", false).await.unwrap());
        expected.push(("node.deleted", json!("n2")));

        let client = Client::default();
        drain(&s, client.publish()).await;
        let got: Vec<(String, Value)> = client
            .all()
            .into_iter()
            .map(|(subject, e)| {
                assert_eq!(
                    subject,
                    format!("orbit.events.{}", e["type"].as_str().unwrap())
                );
                let mut keys: Vec<String> =
                    e["data"].as_object().unwrap().keys().cloned().collect();
                keys.sort_unstable();
                assert_eq!(keys, shape(e["type"].as_str().unwrap()), "{e}");
                assert!(e["at"].is_string(), "{e}");
                (e["type"].as_str().unwrap().to_owned(), e["id"].clone())
            })
            .collect();
        let expected: Vec<(String, Value)> = expected
            .into_iter()
            .map(|(t, id)| (t.to_owned(), id))
            .collect();
        assert_eq!(got, expected);
        // Every event type a client can receive was sent.
        for kind in EVENT_TYPES {
            assert!(got.iter().any(|(t, _)| t == kind), "no {kind}");
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rolled_back_writes_emit_no_record_events(app: Application) {
        let s = state(&app).await;
        fleet(&s).await;
        drain(&s, |_, _| std::future::ready(true)).await;

        let _: Result<(), laravel::Error> = crate::db::transaction(async |_| {
            let op =
                crate::operations::record("dev", "node.action", json!({"kind": "ping"})).await?;
            db::sql("UPDATE operations SET status = 'succeeded' WHERE id = ?1")?
                .bind(op.id.to_string())
                .update()
                .await?;
            Err(laravel::Error::msg("rollback"))
        })
        .await;

        let client = Client::default();
        assert_eq!(drain(&s, client.publish()).await, 0);
        assert!(client.all().is_empty(), "{:?}", client.all());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn node_updated_carries_the_presence_view(app: Application) {
        let s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        crate::presence::test_heartbeat("n1", Utc::now())
            .await
            .unwrap();
        drain(&s, |_, _| std::future::ready(true)).await;

        updated(Record::Node("n1")).await.unwrap();
        let client = Client::default();
        drain(&s, client.publish()).await;
        let events = client.all();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].1["type"], "node.updated");
        assert_eq!(events[0].1["data"]["online"], true);
        assert_eq!(events[0].1["data"]["version"], "0.1.0");

        let since = Utc::now() - chrono::TimeDelta::hours(1);
        crate::presence::test_heartbeat("n1", since).await.unwrap();
        updated(Record::Node("n1")).await.unwrap();
        let client = Client::default();
        drain(&s, client.publish()).await;
        let events = client.all();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].1["data"]["online"], false);
        assert_eq!(events[0].1["data"]["health"], "offline");
        assert_eq!(events[0].1["data"]["agent"]["state"], "offline");
        assert_eq!(events[0].1["data"]["agent"]["since"], json!(since));

        // A node that checked in before this Gateway started and has no presence now is offline, not unseen.
        s.presence.forget("n1");
        updated(Record::Node("n1")).await.unwrap();
        let client = Client::default();
        drain(&s, client.publish()).await;
        assert_eq!(
            client.all()[0].1["data"]["agent"],
            json!({"state": "offline", "since": null})
        );
    }

    /// End to end through a real `nats-server` with the Gateway's auth callout: a client that connects with the API
    /// token receives the events; one with another token is refused. Runs when `ORBIT_TEST_NATS_SERVER` names a
    /// `nats-server` binary.
    #[laravel::test(app = crate::app::testing)]
    async fn a_nats_client_with_the_api_token_receives_events(app: Application) {
        use futures::StreamExt as _;

        let Ok(binary) = std::env::var("ORBIT_TEST_NATS_SERVER") else {
            eprintln!("ORBIT_TEST_NATS_SERVER is not set; skipping the nats-server run");
            return;
        };
        let s = state(&app).await;
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("nats.conf");
        let ports = dir.path().join("ports");
        std::fs::create_dir(&ports).unwrap();
        std::fs::write(
            &conf,
            format!(
                "listen: \"127.0.0.1:-1\"\nports_file_dir: {}\n{}",
                serde_json::Value::from(ports.to_string_lossy()),
                s.nats_keys.server_config()
            ),
        )
        .unwrap();
        let mut server = tokio::process::Command::new(binary)
            .arg("-c")
            .arg(&conf)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let url = crate::bus::nats_test_url(&ports).await;
        let mut gateway = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Ok(c) = async_nats::ConnectOptions::with_nkey(s.nats_keys.gateway_seed())
                .connect(&url)
                .await
            {
                gateway = Some(c);
                break;
            }
        }
        let mut live = (*s).clone();
        live.nats = gateway.expect("the Gateway connects to nats-server");
        live.token = "api-token".into();
        live.subject_prefix = "orbit".into();
        tokio::spawn(crate::nats_auth::run(live.clone()));
        tokio::time::sleep(Duration::from_millis(200)).await;

        let refused = async_nats::ConnectOptions::with_token("wrong".into())
            .connect(&url)
            .await;
        assert!(refused.is_err(), "a wrong token was admitted");
        let client = async_nats::ConnectOptions::with_token("api-token".into())
            .connect(&url)
            .await
            .unwrap();
        let mut events = client.subscribe("orbit.events.>").await.unwrap();
        // The client may not publish.
        client
            .publish("orbit.events.node.updated", "forged".into())
            .await
            .unwrap();
        client.flush().await.unwrap();

        fleet(&s).await;
        let nats = live.nats.clone();
        drain(&live, |subject, payload| {
            let nats = nats.clone();
            async move { nats.publish(subject, payload.into()).await.is_ok() }
        })
        .await;
        live.nats.flush().await.unwrap();
        let first = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .unwrap()
            .unwrap();
        let event: Value = serde_json::from_slice(&first.payload).expect("not the forged message");
        assert_eq!(event["type"], "node.created");
        // Subscribe after draining the fixture events so only the rename reaches this receiver.
        let mut renamed = client.subscribe("orbit.events.node.*").await.unwrap();
        client.flush().await.unwrap();

        let (status, _) = call(
            &s,
            Method::PATCH,
            "/api/v1/nodes/dev",
            Some(json!({"name": "renamed"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let publisher = tokio::spawn(run(live));
        for (kind, name) in [("node.deleted", "dev"), ("node.updated", "renamed")] {
            let event = tokio::time::timeout(Duration::from_secs(5), renamed.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(event.subject.as_str(), format!("orbit.events.{kind}"));
            let body: Value = serde_json::from_slice(&event.payload).unwrap();
            assert_eq!(body["id"], name);
            assert_eq!(body["data"]["name"], name);
            assert!(body["data"].get("wireguard_public_key").is_none());
        }
        publisher.abort();
        assert!(publisher.await.unwrap_err().is_cancelled());
        server.kill().await.unwrap();
    }
}
