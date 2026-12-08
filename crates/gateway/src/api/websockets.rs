//! WebSocket app routes: create, list, show, rotate and destroy Reverb apps, and `websocket:sync`.
//!
//! Fields, rules and refusal codes follow Orbit's StoreWebSocketAppRequest, WebSocketAppIssuer
//! and WebSocketRegistry. Each change advances the registry revision; the Operation sends the
//! whole registry snapshot to every online node with an active websocket role at once
//! (`websocket.registry_apply`), where the agent publishes it to Reverb's registry endpoint,
//! tells Reverb to pull it, and checks over Pusher's HTTP API that Reverb serves or dropped the
//! app. Each node that applied it is recorded with its revision and Reverb's listener for
//! Instances (`reverb.<suffix>:8443`). A node that already holds a later revision refuses it,
//! and the Operation fails `websocket.registry_superseded`. An offline websocket node still owes
//! the revision: the Operation names it and fails `websocket.registry_pending`, as Orbit's closer
//! fails a change some required runtime has not confirmed.
//!
//! `websocket:sync` sends the current registry to every websocket node with no app check; each node confirms once its
//! Reverb reports the revision (Orbit's runtime report). Every 30 s ([`catch_up`], Orbit's pull interval) the Gateway
//! sends the current registry to each online websocket node that owes it, so a node that returns from offline drops a
//! destroyed app and serves a new one. Orbit's Reverb pulls the snapshot from the Gateway itself; this Gateway has no
//! HTTPS endpoint nodes can reach, so it pushes to the node's Caddy, which serves the snapshot to Reverb.

use axum::{
    Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use orbit_proto::action;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{
    ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit,
    private_address,
};
use crate::{
    AppState,
    db::Operation,
    db::{
        self,
        websockets::{self as wdb, App, CreateRefused},
    },
    heartbeats::Liveness,
    operations::{self, Job, JobResult},
    secret,
};

/// Operation kinds.
pub mod kind {
    pub const APP_CREATE: &str = "websocket.app_create";
    pub const APP_DESTROY: &str = "websocket.app_destroy";
    pub const APP_ROTATE: &str = "websocket.app_rotate";
    pub const SYNC: &str = "websocket.sync";
}

/// How often the Gateway brings websocket nodes that owe the current revision up to date (Orbit's Reverb pull).
pub const CATCH_UP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// The app Orbit keeps for the Gateway's own broadcasts.
pub const GATEWAY_APP: &str = "gateway";
/// Orbit's `WebSocketAppIssuer` lengths.
const IDENTIFIER_LENGTH: usize = 20;
const SECRET_LENGTH: usize = 40;

pub fn routes(route: &mut Router) {
    route.get("/websocket-apps", list);
    route.post("/websocket-apps", create);
    route.get("/websocket-apps/{app}", show);
    route.delete("/websocket-apps/{app}", destroy);
    route.post("/websocket-apps/{app}/rotate", rotate);
    route.get("/websocket-registry", registry);
    route.post("/websocket-sync", sync);
}

/// The registry's epoch and revision, the revision each websocket node applied, and the nodes that still owe the
/// current revision.
async fn registry() -> ApiResult {
    let version = wdb::version().await?;
    let nodes = wdb::node_records().await?;
    let pending = wdb::owing().await?;
    Ok(data(json!({
        "epoch": version.epoch,
        "revision": version.revision,
        "nodes": nodes,
        "pending": pending,
    })))
}

async fn view(a: App) -> crate::db::Result<Value> {
    let mut v = json!(a);
    v["instance_ids"] = json!(wdb::attached_instance_ids(a.id).await?);
    Ok(v)
}

async fn find(name: &str) -> ApiResult<App> {
    wdb::get(name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("websocket app {name} not found")))
}

/// Orbit's slug rule for app names.
pub fn valid_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.split('-').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// One Reverb runtime: the node and the private address its listener for Instances binds.
#[derive(Debug, Clone)]
struct Runtime {
    node: String,
    address: std::net::Ipv4Addr,
}

/// The nodes a registry change goes to: every node with an active websocket role. The online ones take it now; the
/// offline ones still owe it and take it when they return.
struct Targets {
    online: Vec<Runtime>,
    offline: Vec<String>,
}

impl Targets {
    fn online_names(&self) -> Vec<String> {
        node_names(&self.online)
    }
}

/// Every node with an active websocket role, online or not. Refused with `node.liveness_unknown`
/// when the heartbeat subscriber is not current, or `websocket.runtime_unavailable` when none is
/// online.
async fn targets(state: &AppState) -> ApiResult<Targets> {
    let now = Utc::now();
    let mut online = Vec::new();
    let mut offline = Vec::new();
    let mut any_unknown = false;
    for name in wdb::role_holders().await? {
        let Some(n) = db::get_node(&name).await? else {
            continue;
        };
        match state.agents.liveness(n.last_seen, now) {
            Liveness::Online => online.push(Runtime {
                node: n.name.clone(),
                address: private_address(&n)?,
            }),
            Liveness::Unknown => any_unknown = true,
            Liveness::Offline { .. } | Liveness::NotSeen => offline.push(n.name),
        }
    }
    if any_unknown {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "node.liveness_unknown",
            "websocket node liveness is unknown: the Gateway's heartbeat subscriber is not current",
        ));
    }
    if online.is_empty() {
        return Err(ApiError::conflict(
            "websocket.runtime_unavailable",
            "no online node has an active websocket role",
        ));
    }
    Ok(Targets { online, offline })
}

fn internal(err: std::io::Error) -> ApiError {
    tracing::error!(%err, "generate websocket credentials");
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "could not generate credentials",
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateBody {
    name: String,
}

async fn create(
    state: Inject<AppState>,
    body: Result<Json<CreateBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    if !valid_name(&body.name) {
        return Err(ApiError::validation(
            "name",
            "name must be 1 to 63 lowercase letters or digits, words joined by single hyphens",
        ));
    }
    if body.name == GATEWAY_APP {
        return Err(ApiError::validation("name", "name gateway is reserved"));
    }
    let targets = targets(&state).await?;
    let app_id = secret::random(IDENTIFIER_LENGTH).map_err(internal)?;
    let key = secret::random(IDENTIFIER_LENGTH).map_err(internal)?;
    let secret = secret::random(SECRET_LENGTH).map_err(internal)?;
    let version = wdb::create(&body.name, &app_id, &key, &secret, Utc::now())
        .await?
        .map_err(|refused| match refused {
            CreateRefused::NameTaken => {
                ApiError::validation("name", format!("name {} is already taken", body.name))
            }
            CreateRefused::Limit => ApiError::conflict(
                "websocket.app_limit",
                format!(
                    "the Gateway already holds {} websocket apps",
                    wdb::APP_LIMIT
                ),
            ),
        })?;
    let (names, pending) = (targets.online_names(), targets.offline);
    let input = json!({"name": body.name, "app_id": app_id, "revision": version.revision,
        "nodes": names, "pending": pending});
    let first = names[0].clone();
    let op = operations::start(&state, &first, kind::APP_CREATE, input, move |s| {
        apply_create(s, names, pending, body.name)
    })
    .await?;
    Ok(accepted(op))
}

fn node_names(nodes: &[Runtime]) -> Vec<String> {
    nodes.iter().map(|r| r.node.clone()).collect()
}

/// The Operations of this family that can run again after a Gateway restart: each job reads the app's credentials
/// from the records (a created app's row, a removed app's Operation secret) and its nodes' addresses when it starts.
pub(crate) fn resume(state: &AppState, op: &Operation) -> Option<Job> {
    let s = state.clone();
    let nodes: Vec<String> = op.input["nodes"]
        .as_array()?
        .iter()
        .map(|n| n.as_str().map(str::to_owned))
        .collect::<Option<_>>()?;
    let pending: Vec<String> = op.input["pending"]
        .as_array()
        .map(|p| {
            p.iter()
                .filter_map(|n| n.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let text = |key: &str| op.input[key].as_str().map(str::to_owned);
    Some(match op.kind.as_str() {
        kind::APP_CREATE => Box::pin(apply_create(s, nodes, pending, text("name")?)),
        kind::APP_DESTROY => Box::pin(apply_destroy(s, op.id, nodes, pending, text("app_id")?)),
        kind::APP_ROTATE => Box::pin(rotate_job(s, op.id, nodes, pending, text("name")?)),
        kind::SYNC => Box::pin(sync_job(s, nodes, pending)),
        _ => return None,
    })
}

/// The registry's nodes, in the order the Operation named them, with their private addresses.
async fn runtimes_of(names: &[String]) -> Result<Vec<Runtime>, String> {
    let mut nodes = Vec::with_capacity(names.len());
    for name in names {
        let n = db::get_node(name)
            .await
            .map_err(db_err)?
            .ok_or_else(|| format!("node {name} was removed"))?;
        let address = private_address(&n).map_err(|e| e.message)?;
        nodes.push(Runtime {
            node: n.name,
            address,
        });
    }
    Ok(nodes)
}

/// The app's credentials come from its row; its secret from the encrypted column.
async fn apply_create(
    state: AppState,
    nodes: Vec<String>,
    pending: Vec<String>,
    name: String,
) -> JobResult {
    let app = wdb::get(&name)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("websocket app {name} was removed"))?;
    let check = json!({"app_id": app.app_id, "key": app.key, "secret": app.secret.as_str(), "present": true});
    let nodes = runtimes_of(&nodes).await?;
    apply(state, nodes, check, &pending).await
}

/// The removed app's key and secret come from the Operation's encrypted secret.
async fn apply_destroy(
    state: AppState,
    op: uuid::Uuid,
    nodes: Vec<String>,
    pending: Vec<String>,
    app_id: String,
) -> JobResult {
    let secret = operations::secret(op).await?;
    let check = json!({"app_id": app_id, "key": secret["key"], "secret": secret["secret"], "present": false});
    let nodes = runtimes_of(&nodes).await?;
    apply(state, nodes, check, &pending).await
}

fn db_err(err: laravel::Error) -> String {
    tracing::error!(%err, "database error in websocket operation");
    "database error".into()
}

async fn destroy(state: Inject<AppState>, Path(name): Path<String>) -> ApiResult<Response> {
    let app = find(&name).await?;
    if app.name == GATEWAY_APP {
        return Err(ApiError::conflict(
            "websocket.app_reserved",
            "the gateway app cannot be removed",
        ));
    }
    if !wdb::attached_instance_ids(app.id).await?.is_empty() {
        return Err(ApiError::conflict(
            "websocket.app_in_use",
            format!("websocket app {name} is attached to an Instance; detach it first"),
        ));
    }
    let targets = targets(&state).await?;
    let version = wdb::delete(&name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("websocket app {name} not found")))?;
    let (names, pending) = (targets.online_names(), targets.offline);
    let input = json!({"name": name, "app_id": app.app_id, "revision": version.revision,
        "nodes": names, "pending": pending});
    // The row is gone; the nodes' check still needs the app's key and secret, so the Operation keeps them, encrypted.
    let payload = json!({"key": app.key, "secret": app.secret.as_str()});
    let first = names[0].clone();
    let op = operations::start_with_secret(
        &state,
        &first,
        kind::APP_DESTROY,
        input,
        &payload,
        move |s, op| apply_destroy(s, op, names, pending, app.app_id),
    )
    .await?;
    Ok(accepted(op))
}

/// Orbit's `websocket:app:rotate` (`ChangeWebSocketRegistryAction` for `rotate`): the Gateway issues a new secret,
/// stores it with the next credential generation, writes the new keys into the stored environment of each attached
/// Instance and advances the revision. The Operation then sends `websocket.app_rotate` to every runtime at once; each
/// checks that Reverb takes the new secret and refuses the previous one. Then it carries out Orbit's `instance_rollout`
/// (`requires_env_sync`, `requires_reload`): each attached Instance gets the new keys in `.env` and its units restarted
/// ([`rollout`]).
async fn rotate(state: Inject<AppState>, Path(name): Path<String>) -> ApiResult<Response> {
    let app = find(&name).await?;
    if app.name == GATEWAY_APP {
        return Err(ApiError::conflict(
            "websocket.app_reserved",
            "the gateway app is reserved",
        ));
    }
    let targets = targets(&state).await?;
    let secret = secret::random(SECRET_LENGTH).map_err(internal)?;
    let mut next = app.clone();
    next.secret = db::encrypt(secret.clone()).await?;
    let values = crate::operations::attach::reverb_values(&next, &state.domain_suffix);
    let rotated = wdb::rotate(app.id, &secret, &values)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("websocket app {name} not found")))?;
    let (names, pending) = (targets.online_names(), targets.offline);
    let input = json!({
        "name": name, "app_id": app.app_id, "revision": rotated.version.revision,
        "credential_generation": rotated.credential_generation, "instance_ids": rotated.instance_ids,
        "nodes": names, "pending": pending,
    });
    // The row now holds the new secret; the nodes' check also needs the previous one, so the Operation keeps it.
    let payload = json!({"previous_secret": app.secret.as_str()});
    let first = names[0].clone();
    let op = operations::start_with_secret(
        &state,
        &first,
        kind::APP_ROTATE,
        input,
        &payload,
        move |s, op| rotate_job(s, op, names, pending, name),
    )
    .await?;
    Ok(accepted(op))
}

/// Sends `websocket.app_rotate` with the current registry to every runtime at once. A node that took it holds the new
/// revision, so its record follows. The new secret comes from the app's row, the previous one from the Operation's
/// secret.
async fn rotate_job(
    state: AppState,
    op: uuid::Uuid,
    nodes: Vec<String>,
    pending: Vec<String>,
    name: String,
) -> JobResult {
    let app = wdb::get(&name)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("websocket app {name} was removed"))?;
    let previous = operations::secret(op).await?;
    let check = json!({
        "app_id": app.app_id, "key": app.key, "secret": app.secret.as_str(),
        "previous_secret": previous["previous_secret"],
    });
    let nodes = runtimes_of(&nodes).await?;
    let snapshot = wdb::snapshot().await.map_err(db_err)?;
    let revision = snapshot["revision"].clone();
    let sends = nodes
        .iter()
        .map(|runtime| {
            let params = json!({"snapshot": snapshot, "check": check});
            (runtime.node.clone(), params)
        })
        .collect();
    let outs = operations::send_actions(&state, action::WEBSOCKET_APP_ROTATE, sends).await;
    let records = wdb::node_records().await.map_err(db_err)?;
    let mut rotated = Vec::new();
    let mut failed = Vec::new();
    for (runtime, out) in nodes.iter().zip(outs) {
        match out {
            Ok(out) => {
                if let Some(mut record) = records.iter().find(|r| r.node == runtime.node).cloned() {
                    record.epoch = snapshot["epoch"].as_str().unwrap_or_default().to_owned();
                    record.revision = out["revision"].as_i64().unwrap_or(record.revision);
                    record.applied_at = Utc::now();
                    wdb::record_node(&record).await.map_err(db_err)?;
                }
                rotated.push(json!({"node": runtime.node, "result": out}));
            }
            Err(e) => failed.push((runtime.node.clone(), e)),
        }
    }
    // Instances follow only a secret some node serves; with none, their stored keys wait for the next run.
    let rolled = if rotated.is_empty() {
        Vec::new()
    } else {
        rollout(&state, &app).await?
    };
    let mut instances = Vec::new();
    for (id, out) in rolled {
        match out {
            Ok(out) => instances.push(json!({"instance_id": id, "changed": out["changed"]})),
            Err(e) => {
                instances.push(json!({"instance_id": id, "error": e}));
                failed.push((format!("instance {id}"), e));
            }
        }
    }
    settle(
        json!({"revision": revision, "nodes": rotated, "instance_rollout": instances}),
        &failed,
        &pending,
    )
}

/// Orbit's `instance_rollout` after a rotation: each Instance that attaches `app` gets the app's keys (with the new
/// secret, already stored) written into `.env` and its running units restarted, through the same node action as
/// `instance:websocket:add` (`instance.connection_environment`), all at once. Answers each Instance's outcome; one
/// that failed keeps the stored keys, which its next environment sync writes.
async fn rollout(state: &AppState, app: &App) -> Result<Vec<(i64, JobResult)>, String> {
    let ids = wdb::attached_instance_ids(app.id).await.map_err(db_err)?;
    let values = crate::operations::attach::reverb_values(app, &state.domain_suffix);
    let runs = ids.into_iter().map(|id| {
        let state = state.clone();
        let values = values.clone();
        async move { (id, rollout_one(state, id, values).await) }
    });
    Ok(futures::future::join_all(runs).await)
}

async fn rollout_one(
    state: AppState,
    id: i64,
    values: serde_json::Map<String, Value>,
) -> JobResult {
    let i = db::instances::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {id} was removed"))?;
    let application = crate::operations::instances::application_of(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {id} has no project"))?;
    let access = crate::operations::attach::current_access(&i, &state.domain_suffix)
        .await
        .map_err(db_err)?;
    let change = crate::operations::attach::Change {
        instance_id: id,
        node: i.node.clone(),
        production: i.is_production(),
        application,
        set: values,
        forget: Vec::new(),
        access,
    };
    let summary = json!({"instance_id": id, "operation": "rotate"});
    crate::operations::attach::run(state, change, summary, || async { Ok(()) }).await
}

/// A registry change's end: its result when every websocket node took it, else the error naming the nodes that did
/// not. A node that refused or failed comes first ([`failure`]); offline nodes that still owe the revision fail it
/// `websocket.registry_pending`, as Orbit's closer does for a required runtime that has not confirmed.
fn settle(result: Value, failed: &[(String, String)], pending: &[String]) -> JobResult {
    if !failed.is_empty() {
        return Err(failure(failed));
    }
    if !pending.is_empty() {
        return Err(format!(
            "websocket.registry_pending: offline node {} has not taken revision {}; it takes it when it is back online",
            pending.join(", "),
            result["revision"]
        ));
    }
    Ok(result)
}

/// The error of a registry change some nodes did not take: `websocket.registry_superseded` when a node holds a later
/// revision.
fn failure(failed: &[(String, String)]) -> String {
    let detail = failed
        .iter()
        .map(|(node, e)| format!("node {node}: {e}"))
        .collect::<Vec<_>>()
        .join("; ");
    if failed
        .iter()
        .any(|(_, e)| e.starts_with("websocket.registry_superseded"))
    {
        format!("websocket.registry_superseded: {detail}")
    } else {
        detail
    }
}

/// The host name of Reverb's listener for Instances (Orbit's `reverb.orbit`).
pub fn reverb_hostname(suffix: &str) -> String {
    format!("reverb.{suffix}")
}

/// What one node answered to the registry: its record, or why it did not apply.
fn node_outcome(runtime: &Runtime, out: Result<Value, String>) -> Result<wdb::NodeRecord, String> {
    let out = out?;
    let listener = &out["listener"];
    let text = |v: &Value, what: &str| {
        v.as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("the node answered no {what}"))
    };
    Ok(wdb::NodeRecord {
        node: runtime.node.clone(),
        epoch: text(&out["epoch"], "epoch")?,
        revision: out["revision"]
            .as_i64()
            .ok_or("the node answered no revision")?,
        address: runtime.address.to_string(),
        bridge_address: listener["bridge_address"].as_str().map(str::to_owned),
        certificate: text(&listener["certificate"], "listener certificate")?,
        applied_at: Utc::now(),
    })
}

/// Applies the current registry on `node`, a node that just took the websocket role (`role.add`, `node:add`,
/// `node:role:relocate`). The node confirms once its Reverb reports the revision.
pub(crate) async fn apply_on(state: AppState, node: String) -> JobResult {
    let order = operations::step_order_id(action::WEBSOCKET_REGISTRY_APPLY, "role-websocket");
    apply_on_order(state, node, order).await
}

/// Applies the current registry on `node` under a caller-chosen stable order id (`node.converge`).
pub(crate) async fn apply_on_order(state: AppState, node: String, order: String) -> JobResult {
    let nodes = runtimes_of(std::slice::from_ref(&node)).await?;
    apply_with_orders(state, nodes, Value::Null, &[], Some(vec![order])).await
}

/// `websocket:sync` (Orbit's `websocket.sync`): sends the current registry to every websocket node again, with no app
/// change and no new revision. Each online node confirms once its Reverb reports the revision; an offline node still
/// owes it. Refused with `websocket.runtime_unavailable` when no websocket node is online.
async fn sync(state: Inject<AppState>) -> ApiResult<Response> {
    let targets = targets(&state).await?;
    let (names, pending) = (targets.online_names(), targets.offline);
    let op = start_sync(&state, names, pending).await?;
    Ok(accepted(op))
}

async fn start_sync(
    state: &AppState,
    names: Vec<String>,
    pending: Vec<String>,
) -> crate::db::Result<Operation> {
    let version = wdb::version().await?;
    let input = json!({"epoch": version.epoch, "revision": version.revision,
        "nodes": names, "pending": pending});
    let first = names[0].clone();
    operations::start(state, &first, kind::SYNC, input, move |s| {
        sync_job(s, names, pending)
    })
    .await
}

async fn sync_job(state: AppState, nodes: Vec<String>, pending: Vec<String>) -> JobResult {
    let nodes = runtimes_of(&nodes).await?;
    apply(state, nodes, Value::Null, &pending).await
}

/// The MCP tool `websocket-sync`: the same as `POST /websocket-sync`.
pub(crate) async fn sync_tool(state: AppState) -> ApiResult<Value> {
    let targets = targets(&state).await?;
    let (names, pending) = (targets.online_names(), targets.offline);
    let op = start_sync(&state, names, pending).await?;
    Ok(super::operations::view(op))
}

/// Brings every online websocket node that owes the current revision up to date, every [`CATCH_UP_INTERVAL`]: one
/// `websocket.sync` Operation for those nodes, unless a websocket Operation already runs (it sends the registry
/// itself). Orbit's Reverb pulls the registry on the same interval; here the Gateway pushes it.
pub async fn catch_up(state: AppState) {
    let mut tick = tokio::time::interval(CATCH_UP_INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        match catch_up_once(&state).await {
            Ok(Some(op)) => {
                tracing::info!(id = %op.id, nodes = %op.input["nodes"], "websocket nodes owe the registry; syncing");
            }
            Ok(None) => {}
            Err(err) => tracing::error!(%err, "websocket registry catch-up"),
        }
    }
}

/// One catch-up pass; the Operation it started, if any.
pub(crate) async fn catch_up_once(state: &AppState) -> crate::db::Result<Option<Operation>> {
    let owing = wdb::owing().await?;
    if owing.is_empty() || websocket_operation_running().await? {
        return Ok(None);
    }
    let now = Utc::now();
    let mut online = Vec::new();
    for name in owing {
        if let Some(n) = db::get_node(&name).await?
            && state.agents.liveness(n.last_seen, now).is_online()
            && private_address(&n).is_ok()
        {
            online.push(n.name);
        }
    }
    if online.is_empty() {
        return Ok(None);
    }
    start_sync(state, online, Vec::new()).await.map(Some)
}

/// Whether an Operation of this family still runs.
async fn websocket_operation_running() -> crate::db::Result<bool> {
    for k in [
        kind::APP_CREATE,
        kind::APP_DESTROY,
        kind::APP_ROTATE,
        kind::SYNC,
    ] {
        let filter = db::OperationFilter {
            node: None,
            kind: Some(k),
            status: Some(db::Status::Running),
            before: None,
        };
        if !db::list_operations(&filter, 1).await?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Sends the current registry to every runtime at once. With an app `check`, each node checks that Reverb serves (or
/// dropped) that app; without one (`null`), each node confirms once its Reverb reports the revision. Records each node
/// that applied it. Fails when any node did not, with `websocket.registry_superseded` when a node holds a later one,
/// and `websocket.registry_pending` when an offline node in `pending` still owes it.
async fn apply(
    state: AppState,
    nodes: Vec<Runtime>,
    check: Value,
    pending: &[String],
) -> JobResult {
    apply_with_orders(state, nodes, check, pending, None).await
}

async fn apply_with_orders(
    state: AppState,
    nodes: Vec<Runtime>,
    check: Value,
    pending: &[String],
    orders: Option<Vec<String>>,
) -> JobResult {
    let snapshot = wdb::snapshot().await.map_err(db_err)?;
    let revision = snapshot["revision"].clone();
    let hostname = reverb_hostname(&state.domain_suffix);
    let sends: Vec<(String, Value)> = nodes
        .iter()
        .map(|runtime| {
            let params = json!({"snapshot": snapshot, "check": check,
                "listener": {"hostname": hostname, "address": runtime.address.to_string()}});
            (runtime.node.clone(), params)
        })
        .collect();
    let outs = match orders {
        Some(orders) => {
            futures::future::join_all(sends.into_iter().zip(orders).map(|((node, params), id)| {
                let state = &state;
                async move {
                    operations::send_order(
                        state,
                        &node,
                        action::WEBSOCKET_REGISTRY_APPLY,
                        params,
                        id,
                    )
                    .await
                }
            }))
            .await
        }
        None => operations::send_actions(&state, action::WEBSOCKET_REGISTRY_APPLY, sends).await,
    };
    let mut applied = Vec::new();
    let mut failed = Vec::new();
    for (runtime, out) in nodes.iter().zip(outs) {
        match node_outcome(runtime, out) {
            Ok(record) => {
                wdb::record_node(&record).await.map_err(db_err)?;
                applied.push(json!({"node": record.node, "revision": record.revision,
                    "addresses": [record.address, record.bridge_address]}));
            }
            Err(e) => failed.push((runtime.node.clone(), e)),
        }
    }
    settle(
        json!({"revision": revision, "nodes": applied}),
        &failed,
        pending,
    )
}

#[derive(Deserialize)]
struct ListQuery {
    limit: Option<usize>,
    cursor: Option<String>,
}

async fn list(query: Result<Query<ListQuery>, QueryRejection>) -> ApiResult {
    let Query(q) = query?;
    let limit = page_limit(q.limit)?;
    let after = q.cursor.as_deref().map(decode_cursor).transpose()?;
    let mut apps = wdb::list(after.as_deref(), limit + 1).await?;
    let next = if apps.len() > limit {
        apps.truncate(limit);
        apps.last().map(|a| encode_cursor(&a.name))
    } else {
        None
    };
    let mut views = Vec::with_capacity(apps.len());
    for a in apps {
        views.push(view(a).await?);
    }
    let items = views;
    Ok(page(items, next))
}

async fn show(Path(name): Path<String>) -> ApiResult {
    let app = find(&name).await?;
    Ok(data(view(app).await?))
}

#[cfg(test)]
mod tests {
    use axum::http::Method;
    use laravel::Application;

    use super::*;
    use crate::api::tests::{TestState, call, finished, state};

    async fn runtime() {
        db::insert_node("ws", "10.0.0.7", &["websocket".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("ws", "websocket", "active", Utc::now())
            .await
            .unwrap();
        db::test_heartbeat("ws", Utc::now()).await.unwrap();
    }

    /// The registry answer of a websocket agent: the revision it was sent, and its listener.
    fn registry_answer(kind: &str, params: &Value) -> Result<Value, String> {
        match kind {
            action::WEBSOCKET_REGISTRY_APPLY => Ok(json!({
                "epoch": params["snapshot"]["epoch"], "revision": params["snapshot"]["revision"],
                "listener": {"bridge_address": null, "certificate": "PEM"},
            })),
            action::WEBSOCKET_APP_ROTATE => Ok(json!({"revision": params["snapshot"]["revision"]})),
            action::INSTANCE_CONNECTION_ENVIRONMENT => {
                Ok(json!({"environment": {"status": "changed"}, "access": {"changed": false}}))
            }
            _ => Ok(json!({})),
        }
    }

    /// An agent that applies every registry it is sent.
    fn serving() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(registry_answer);
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// An agent whose Reverb never serves a checked app: every create fails on the node.
    fn failing_create() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, params| {
                if kind == action::WEBSOCKET_REGISTRY_APPLY && params["check"]["present"] == true {
                    Err("Reverb did not serve app x (Reverb answered 404) within 25s".into())
                } else {
                    registry_answer(kind, params)
                }
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// A node with an active websocket role whose agent takes orders; online when `online`.
    async fn websocket_node(s: &TestState, name: &str, host: &str, online: bool) {
        db::insert_node(name, host, &["websocket".into()], Utc::now())
            .await
            .unwrap();
        db::set_role(name, "websocket", "active", Utc::now())
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        if online {
            db::test_heartbeat(name, Utc::now()).await.unwrap();
        }
    }

    /// The registry snapshots the agent applied on `node`, as (revision, app ids, checked).
    fn applied(s: &TestState, node: &str) -> Vec<(i64, Vec<String>, bool)> {
        s.bus
            .agent()
            .unwrap()
            .runs()
            .into_iter()
            .filter(|r| r.node == node && r.kind == action::WEBSOCKET_REGISTRY_APPLY)
            .map(|r| {
                let apps = r.params["snapshot"]["apps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|a| a["app_id"].as_str().unwrap().to_owned())
                    .collect();
                (
                    r.params["snapshot"]["revision"].as_i64().unwrap(),
                    apps,
                    !r.params["check"].is_null(),
                )
            })
            .collect()
    }

    async fn run(s: &TestState, method: Method, uri: &str, body: Option<Value>) -> Value {
        let (status, res) = call(s, method, uri, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        finished(s, res["data"]["id"].as_str().unwrap()).await
    }

    /// A node that takes the websocket role (again) serves the apps that exist at once: role add sends it the current
    /// registry, and node:converge sends it a revision it owes.
    #[laravel::test(app = serving)]
    async fn a_node_that_takes_the_websocket_role_serves_existing_apps(app: Application) {
        let s = state(&app).await;
        wdb::create("chat", "chatid", "chatkey", "sec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        db::insert_node("dev", "10.0.0.8", &[], Utc::now())
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        db::test_heartbeat("dev", Utc::now()).await.unwrap();
        let done = run(
            &s,
            Method::POST,
            "/api/v1/nodes/dev/roles",
            Some(json!({"role": "websocket"})),
        )
        .await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(applied(&s, "dev"), [(2, vec!["chatid".to_owned()], false)]);
        assert_eq!(wdb::confirmed(2).await.unwrap()[0].node, "dev");
        assert!(wdb::owing().await.unwrap().is_empty());

        // The node reports its role in sync and the bridge its listener binds.
        use orbit_proto::state::{NodeState, RoleState};
        use std::collections::BTreeMap;
        let listener = wdb::node_record("dev").await.unwrap().unwrap();
        s.node_states.record(
            NodeState {
                node: "dev".into(),
                observed_at: Utc::now(),
                roles: BTreeMap::from([(
                    "websocket".into(),
                    RoleState {
                        planned: "p".into(),
                        applied: Some("p".into()),
                        drift: vec![],
                    },
                )]),
                tools: BTreeMap::new(),
                settings: "s".into(),
                role_settings: Some(orbit_proto::RoleSettings::default().digest()),
                bridge_address: listener.bridge_address,
                reserved: BTreeMap::new(),
            },
            Utc::now(),
        );
        // node:converge sends nothing to a node that holds the current revision, and the registry to one that owes it.
        let converge = "/api/v1/nodes/dev/converge";
        let done = run(&s, Method::POST, converge, Some(json!({}))).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(applied(&s, "dev").len(), 1);
        wdb::create("news", "newsid", "newskey", "sec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        let done = run(&s, Method::POST, converge, Some(json!({}))).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            applied(&s, "dev").len(),
            2,
            "converge sends the registry it owes"
        );
        assert_eq!(done["result"]["nodes"]["dev"]["registry"]["revision"], 3);
    }

    /// Finding 3: a repair `node:converge` on a failed `websocket` role whose agent reports the
    /// role in sync must still apply the registry before marking `websocket` active (both when the
    /// node is offline and when it is online).
    #[laravel::test(app = serving)]
    async fn converge_of_failed_websocket_role_applies_registry_before_activating(
        app: Application,
    ) {
        use orbit_proto::state::{NodeState, RoleState};
        use std::collections::BTreeMap;

        let s = state(&app).await;
        wdb::create("chat", "chatid", "chatkey", "sec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        db::insert_node("dev", "10.0.0.8", &[], Utc::now())
            .await
            .unwrap();
        db::set_role("dev", "websocket", "failed", Utc::now())
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        // Agent reports role:websocket in sync (e.g. role.add finished, apply_on failed), so work.is_empty() is true.
        s.node_states.record(
            NodeState {
                node: "dev".into(),
                observed_at: Utc::now(),
                roles: BTreeMap::from([(
                    "websocket".into(),
                    RoleState {
                        planned: "p".into(),
                        applied: Some("p".into()),
                        drift: vec![],
                    },
                )]),
                tools: BTreeMap::new(),
                settings: "s".into(),
                role_settings: Some(orbit_proto::RoleSettings::default().digest()),
                bridge_address: None,
                reserved: BTreeMap::new(),
            },
            Utc::now(),
        );

        // Offline: converge cannot apply the registry, so it must fail and leave websocket failed.
        let done = run(
            &s,
            Method::POST,
            "/api/v1/nodes/dev/converge",
            Some(json!({})),
        )
        .await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error"], "dev: node is offline");
        assert_eq!(
            db::get_role("dev", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed",
            "offline converge must not promote failed websocket role to active"
        );
        assert!(wdb::node_records().await.unwrap().is_empty());

        // Online: converge applies the registry first, records websocket_nodes, then activates the role.
        db::test_heartbeat("dev", Utc::now()).await.unwrap();
        let done = run(
            &s,
            Method::POST,
            "/api/v1/nodes/dev/converge",
            Some(json!({})),
        )
        .await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["nodes"]["dev"]["status"], "converged");
        assert_eq!(done["result"]["nodes"]["dev"]["registry"]["revision"], 2);
        assert_eq!(applied(&s, "dev"), [(2, vec!["chatid".to_owned()], false)]);
        assert_eq!(
            db::get_role("dev", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "active"
        );
        assert_eq!(wdb::confirmed(2).await.unwrap()[0].node, "dev");
    }

    /// Whether the fake node of [`bridging`] has its Instance bridge: `role.add app-dev` makes it, `role.remove` drops it.
    static BRIDGE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// An agent whose Reverb binds the Instance bridge once `app-dev` made it, as the real agent reads it.
    fn bridging() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, params| {
                use std::sync::atomic::Ordering;
                match kind {
                    action::ROLE_ADD if params["role"] == "app-dev" => {
                        BRIDGE.store(true, Ordering::SeqCst);
                        Ok(json!({}))
                    }
                    action::ROLE_REMOVE if params["role"] == "app-dev" => {
                        BRIDGE.store(false, Ordering::SeqCst);
                        Ok(json!({}))
                    }
                    action::DATABASE_SERVER_CREATE => {
                        let bridge = BRIDGE.load(Ordering::SeqCst).then_some("10.253.0.1");
                        Ok(json!({"addresses": [params["address"]], "bridge_address": bridge}))
                    }
                    action::WEBSOCKET_REGISTRY_APPLY => {
                        let bridge = BRIDGE.load(Ordering::SeqCst).then_some("10.253.0.1");
                        Ok(json!({
                            "epoch": params["snapshot"]["epoch"], "revision": params["snapshot"]["revision"],
                            "listener": {"bridge_address": bridge, "certificate": "PEM"},
                        }))
                    }
                    _ => registry_answer(kind, params),
                }
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// The Reverb address an Instance on `node` gets when it attaches a websocket app now.
    async fn reverb_address_for(node: &str) -> Value {
        let records = wdb::confirmed(wdb::version().await.unwrap().revision)
            .await
            .unwrap();
        let listener = crate::operations::attach::listener_for(node, &records);
        crate::operations::attach::access(node, &[], &serde_json::Map::new(), listener, "omega")
            ["hosts"][0]["address"]
            .clone()
    }

    /// A node that took `websocket` before `app-dev` binds Reverb to the bridge `app-dev` makes: the role add applies the
    /// registry again, so an Instance on the node then reaches Reverb over the bridge. Removing `app-dev` binds it off
    /// the bridge again, and a converge that finds the reported bridge differs from the record applies it too.
    #[laravel::test(app = bridging)]
    async fn adding_app_dev_to_a_websocket_node_binds_reverb_to_the_bridge(app: Application) {
        use orbit_proto::state::{NodeState, RoleState};
        use std::collections::BTreeMap;
        use std::sync::atomic::Ordering;

        BRIDGE.store(false, Ordering::SeqCst);
        let s = state(&app).await;
        wdb::create("chat", "chatid", "chatkey", "sec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        websocket_node(&s, "dev", "10.0.0.8", true).await;
        let server =
            crate::db::databases::upsert_server("pg", "pgsql", "dev", "18", 5432, Utc::now())
                .await
                .unwrap()
                .unwrap();
        crate::db::databases::root_password(server, "pw")
            .await
            .unwrap();
        crate::db::databases::set_server_active(server, "10.0.0.8", None, Utc::now())
            .await
            .unwrap();
        let server_bridge = || async {
            crate::db::databases::get_server("pg")
                .await
                .unwrap()
                .unwrap()
                .bridge_address
        };
        let done = run(&s, Method::POST, "/api/v1/websocket-sync", None).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(reverb_address_for("dev").await, "10.0.0.8");

        let done = run(
            &s,
            Method::POST,
            "/api/v1/nodes/dev/roles",
            Some(json!({"role": "app-dev"})),
        )
        .await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            wdb::node_record("dev")
                .await
                .unwrap()
                .unwrap()
                .bridge_address
                .as_deref(),
            Some("10.253.0.1")
        );
        assert_eq!(reverb_address_for("dev").await, "10.253.0.1");
        assert_eq!(server_bridge().await.as_deref(), Some("10.253.0.1"));

        let done = run(
            &s,
            Method::DELETE,
            "/api/v1/nodes/dev/roles/app-dev",
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            wdb::node_record("dev")
                .await
                .unwrap()
                .unwrap()
                .bridge_address,
            None
        );
        assert_eq!(reverb_address_for("dev").await, "10.0.0.8");
        assert_eq!(server_bridge().await, None);

        // The bridge appeared without a role change here: the node's report names it, the record does not.
        BRIDGE.store(true, Ordering::SeqCst);
        let in_sync = RoleState {
            planned: "p".into(),
            applied: Some("p".into()),
            drift: vec![],
        };
        let report = |bridge: Option<&str>| NodeState {
            node: "dev".into(),
            observed_at: Utc::now(),
            roles: BTreeMap::from([("websocket".into(), in_sync.clone())]),
            tools: BTreeMap::new(),
            settings: "s".into(),
            role_settings: Some(orbit_proto::RoleSettings::default().digest()),
            bridge_address: bridge.map(Into::into),
            reserved: BTreeMap::new(),
        };
        let before = applied(&s, "dev").len();
        s.node_states.record(report(None), Utc::now());
        let converge = "/api/v1/nodes/dev/converge";
        let done = run(&s, Method::POST, converge, Some(json!({}))).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            applied(&s, "dev").len(),
            before,
            "the record matches the report"
        );
        s.node_states.record(report(Some("10.253.0.1")), Utc::now());
        let done = run(&s, Method::POST, converge, Some(json!({}))).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(applied(&s, "dev").len(), before + 1, "{done}");
        assert_eq!(reverb_address_for("dev").await, "10.253.0.1");
        assert_eq!(server_bridge().await.as_deref(), Some("10.253.0.1"));
    }

    /// An agent on a node whose Instance bridge is up: Reverb and each database server bind it.
    fn bridged() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
                action::DATABASE_SERVER_CREATE => {
                    Ok(json!({"addresses": [params["address"]], "bridge_address": "10.253.0.1"}))
                }
                action::WEBSOCKET_REGISTRY_APPLY => Ok(json!({
                    "epoch": params["snapshot"]["epoch"], "revision": params["snapshot"]["revision"],
                    "listener": {"bridge_address": "10.253.0.1", "certificate": "PEM"},
                })),
                _ => registry_answer(kind, params),
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// A converge the caller scoped to `app-dev` still binds Reverb to the bridge the node reports. A database server
    /// another Operation holds is skipped and keeps its record, so the rebind never writes it while that Operation runs;
    /// the next converge binds it, as the job's step `rebind-<id>`.
    #[laravel::test(app = bridged)]
    async fn a_scoped_converge_rebinds_reverb_and_skips_a_fenced_server(app: Application) {
        use orbit_proto::state::{NodeState, RoleState};
        use std::collections::BTreeMap;

        let s = state(&app).await;
        wdb::create("chat", "chatid", "chatkey", "sec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        websocket_node(&s, "dev", "10.0.0.8", true).await;
        db::set_role("dev", "app-dev", "active", Utc::now())
            .await
            .unwrap();
        let server =
            crate::db::databases::upsert_server("vk", "redis", "dev", "8.1", 6379, Utc::now())
                .await
                .unwrap()
                .unwrap();
        crate::db::databases::root_password(server, "pw")
            .await
            .unwrap();
        crate::db::databases::set_server_active(server, "10.0.0.8", None, Utc::now())
            .await
            .unwrap();
        // Reverb's listener started before the bridge existed.
        let registry = wdb::version().await.unwrap();
        wdb::record_node(&wdb::NodeRecord {
            node: "dev".into(),
            epoch: registry.epoch,
            revision: registry.revision,
            address: "10.0.0.8".into(),
            bridge_address: None,
            certificate: "PEM".into(),
            applied_at: Utc::now(),
        })
        .await
        .unwrap();
        assert_eq!(reverb_address_for("dev").await, "10.0.0.8");

        // The bridge is up now and the node says so; every role is in sync.
        let in_sync = RoleState {
            planned: "p".into(),
            applied: Some("p".into()),
            drift: vec![],
        };
        s.node_states.record(
            NodeState {
                node: "dev".into(),
                observed_at: Utc::now(),
                roles: BTreeMap::from([
                    ("websocket".into(), in_sync.clone()),
                    ("app-dev".into(), in_sync),
                ]),
                tools: BTreeMap::new(),
                settings: "s".into(),
                role_settings: Some(orbit_proto::RoleSettings::default().digest()),
                bridge_address: Some("10.253.0.1".into()),
                reserved: BTreeMap::new(),
            },
            Utc::now(),
        );
        let server_creates = || {
            s.bus
                .agent()
                .unwrap()
                .runs()
                .into_iter()
                .filter(|r| r.kind == action::DATABASE_SERVER_CREATE)
                .collect::<Vec<_>>()
        };
        let server_bridge = || async {
            crate::db::databases::get_server("vk")
                .await
                .unwrap()
                .unwrap()
                .bridge_address
        };
        let converge = "/api/v1/nodes/dev/converge";
        let scoped = json!({"roles": ["app-dev"]});

        // Another Operation holds the server.
        let fence = s
            .database_server_locks
            .claim(&[format!("database_server:{server}")])
            .unwrap();
        let done = run(&s, Method::POST, converge, Some(scoped.clone())).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(reverb_address_for("dev").await, "10.253.0.1", "{done}");
        let out = &done["result"]["nodes"]["dev"]["database_servers"][0];
        assert_eq!(out["skipped"], "operation.target_busy", "{done}");
        assert!(server_creates().is_empty());
        assert_eq!(server_bridge().await, None);

        drop(fence);
        let done = run(&s, Method::POST, converge, Some(scoped)).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let sent = server_creates();
        assert_eq!(sent.len(), 1, "{done}");
        assert_eq!(
            sent[0].order,
            format!(
                "{}.database-server.create.rebind-{server}",
                done["id"].as_str().unwrap()
            )
        );
        assert_eq!(server_bridge().await.as_deref(), Some("10.253.0.1"));
    }

    fn failing_registry_apply() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
                action::NODE_CONVERGE => Ok(json!({
                    "roles": {"websocket": {"status": "converged", "changed": 0, "steps": 1}},
                    "state": null,
                })),
                action::WEBSOCKET_REGISTRY_APPLY => {
                    Err("Reverb did not report revision 2 within 25s".into())
                }
                _ => registry_answer(kind, params),
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// Finding 3: when `apply_on_order` fails during `node:converge` (both when the role was
    /// already in sync and when `node.converge` ran the role), a failed `websocket` role stays
    /// `failed` and is never promoted to `active`.
    #[laravel::test(app = failing_registry_apply)]
    async fn converge_keeps_failed_websocket_role_failed_when_registry_apply_fails(
        app: Application,
    ) {
        use orbit_proto::state::{NodeState, RoleState};
        use std::collections::BTreeMap;

        let s = state(&app).await;
        wdb::create("chat", "chatid", "chatkey", "sec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        db::insert_node("dev", "10.0.0.8", &[], Utc::now())
            .await
            .unwrap();
        db::set_role("dev", "websocket", "failed", Utc::now())
            .await
            .unwrap();
        let agent = s.bus.agent().unwrap();
        db::record_seal_key("dev", &agent.seal_key("dev"))
            .await
            .unwrap();
        db::test_heartbeat("dev", Utc::now()).await.unwrap();

        // Case 1: no fresh report -> node.converge runs role:websocket (succeeds), then registry apply fails.
        let done = run(
            &s,
            Method::POST,
            "/api/v1/nodes/dev/converge",
            Some(json!({})),
        )
        .await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap()
                .contains("websocket registry:"),
            "{done}"
        );
        assert_eq!(
            db::get_role("dev", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed",
            "failed registry apply after role converge must not activate websocket"
        );
        assert!(wdb::node_records().await.unwrap().is_empty());

        // Case 2: fresh in-sync report -> work.is_empty() is true, then registry apply fails.
        s.node_states.record(
            NodeState {
                node: "dev".into(),
                observed_at: Utc::now(),
                roles: BTreeMap::from([(
                    "websocket".into(),
                    RoleState {
                        planned: "p".into(),
                        applied: Some("p".into()),
                        drift: vec![],
                    },
                )]),
                tools: BTreeMap::new(),
                settings: "s".into(),
                role_settings: Some(orbit_proto::RoleSettings::default().digest()),
                bridge_address: None,
                reserved: BTreeMap::new(),
            },
            Utc::now(),
        );
        let done = run(
            &s,
            Method::POST,
            "/api/v1/nodes/dev/converge",
            Some(json!({})),
        )
        .await;
        assert_eq!(done["status"], "failed", "{done}");
        assert!(
            done["error"]
                .as_str()
                .unwrap()
                .contains("websocket registry:"),
            "{done}"
        );
        assert_eq!(
            db::get_role("dev", "websocket")
                .await
                .unwrap()
                .unwrap()
                .status,
            "failed",
            "failed registry apply on unchanged role must not activate websocket"
        );
        assert!(wdb::node_records().await.unwrap().is_empty());
    }

    /// A destroy while a websocket node is offline fails `websocket.registry_pending` and names it; once the node is
    /// back, the catch-up sends it the registry without the app.
    #[laravel::test(app = serving)]
    async fn an_offline_node_drops_a_destroyed_app_when_it_returns(app: Application) {
        let s = state(&app).await;
        websocket_node(&s, "ws-a", "10.0.0.7", true).await;
        websocket_node(&s, "ws-b", "10.0.0.8", true).await;
        let done = run(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name": "chat"})),
        )
        .await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(wdb::owing().await.unwrap().is_empty());

        db::test_heartbeat("ws-b", Utc::now() - chrono::TimeDelta::minutes(10))
            .await
            .unwrap();
        let done = run(&s, Method::DELETE, "/api/v1/websocket-apps/chat", None).await;
        assert_eq!(done["status"], "failed", "{done}");
        let error = done["error"].as_str().unwrap();
        assert!(
            error.starts_with("websocket.registry_pending") && error.contains("ws-b"),
            "{error}"
        );
        assert_eq!(
            applied(&s, "ws-b").len(),
            1,
            "the offline node got no order"
        );
        assert_eq!(wdb::owing().await.unwrap(), ["ws-b"]);
        let (_, registry) = call(&s, Method::GET, "/api/v1/websocket-registry", None).await;
        assert_eq!(registry["data"]["pending"], json!(["ws-b"]));
        // Offline still: nothing to do.
        assert!(catch_up_once(&s).await.unwrap().is_none());

        db::test_heartbeat("ws-b", Utc::now()).await.unwrap();
        let op = catch_up_once(&s).await.unwrap().expect("a sync for ws-b");
        assert_eq!(op.kind, kind::SYNC);
        assert_eq!(op.input["nodes"], json!(["ws-b"]));
        let done = finished(&s, &op.id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(applied(&s, "ws-b").last().unwrap(), &(3, Vec::new(), false));
        assert!(wdb::owing().await.unwrap().is_empty());
        assert!(catch_up_once(&s).await.unwrap().is_none());
    }

    /// A create while a websocket node is offline: Instances reach the app only through the node that confirmed it.
    #[laravel::test(app = serving)]
    async fn attach_uses_only_nodes_that_confirmed_the_app(app: Application) {
        let s = state(&app).await;
        websocket_node(&s, "ws-a", "10.0.0.7", true).await;
        websocket_node(&s, "ws-b", "10.0.0.8", false).await;
        // ws-b applied an earlier revision before it went offline.
        let v = wdb::version().await.unwrap();
        wdb::record_node(&wdb::NodeRecord {
            node: "ws-b".into(),
            epoch: v.epoch,
            revision: v.revision,
            address: "10.0.0.8".into(),
            bridge_address: None,
            certificate: "PEM".into(),
            applied_at: Utc::now(),
        })
        .await
        .unwrap();
        let done = run(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name": "chat"})),
        )
        .await;
        assert_eq!(done["status"], "failed");
        assert!(done["error"].as_str().unwrap().contains("ws-b"));
        let chat = wdb::get("chat").await.unwrap().unwrap();
        let confirmed = wdb::confirmed(chat.revision).await.unwrap();
        assert_eq!(confirmed.len(), 1);
        assert_eq!(
            crate::operations::attach::listener_for("ws-b", &confirmed)
                .unwrap()
                .node,
            "ws-a",
            "an Instance on ws-b uses ws-a until ws-b serves the app"
        );
    }

    /// `websocket:sync` sends the current registry to every websocket node, unchecked, and changes no revision.
    #[laravel::test(app = serving)]
    async fn sync_sends_the_current_registry_to_every_node(app: Application) {
        let s = state(&app).await;
        let (status, res) = call(&s, Method::POST, "/api/v1/websocket-sync", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "websocket.runtime_unavailable");
        websocket_node(&s, "ws-a", "10.0.0.7", true).await;
        websocket_node(&s, "ws-b", "10.0.0.8", true).await;
        wdb::create("chat", "chatid", "chatkey", "sec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        let done = run(&s, Method::POST, "/api/v1/websocket-sync", None).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["kind"], "websocket.sync");
        for node in ["ws-a", "ws-b"] {
            assert_eq!(applied(&s, node), [(2, vec!["chatid".to_owned()], false)]);
        }
        assert_eq!(wdb::version().await.unwrap().revision, 2);
        assert!(wdb::owing().await.unwrap().is_empty());
    }

    /// A rotation writes the new secret into each attached Instance's `.env` and restarts its units (Orbit's
    /// `instance_rollout`), through the node that serves the new secret.
    #[laravel::test(app = serving)]
    async fn rotate_rolls_the_new_secret_out_to_attached_instances(app: Application) {
        let s = state(&app).await;
        websocket_node(&s, "ws", "10.0.0.7", true).await;
        let done = run(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name": "chat"})),
        )
        .await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let instance = crate::api::instances::tests::instance_on(
            "ws",
            "shop",
            "laravel-app",
            crate::db::instances::status::ACTIVE,
        )
        .await;
        let chat = wdb::get("chat").await.unwrap().unwrap();
        wdb::set_target(instance, chat.id, Utc::now())
            .await
            .unwrap();
        let done = run(&s, Method::POST, "/api/v1/websocket-apps/chat/rotate", None).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["instance_rollout"],
            json!([{"instance_id": instance, "changed": true}])
        );
        let rotated = wdb::get("chat").await.unwrap().unwrap();
        let sent: Vec<_> = s
            .bus
            .agent()
            .unwrap()
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::INSTANCE_CONNECTION_ENVIRONMENT)
            .collect();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].node, "ws");
        assert_eq!(sent[0].params["instance_id"], instance);
        let secret = sent[0].params["environment"]["set"]
            .as_array()
            .unwrap()
            .iter()
            .find(|kv| kv["key"] == "REVERB_APP_SECRET")
            .unwrap()["value"]
            .clone();
        assert_eq!(secret, rotated.secret.as_str());
        assert_eq!(sent[0].params["access"]["hosts"][0]["address"], "10.0.0.7");
        crate::api::tests::assert_operations_hold_none_of(&[rotated.secret.as_str()]).await;
    }

    /// An agent whose Reverb is stuck on an earlier revision: app create and destroy checks fail
    /// (including stale-404 destroys), while a subsequent sync confirms once Reverb catches up.
    fn stuck_reverb() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, params| {
                if kind == action::WEBSOCKET_REGISTRY_APPLY && !params["check"].is_null() {
                    if params["check"]["present"] == true {
                        Err("Reverb did not serve app x (Reverb answered 404) within 25s".into())
                    } else {
                        Err("Reverb did not drop app x: Reverb did not report revision 4 within 25s"
                            .into())
                    }
                } else {
                    registry_answer(kind, params)
                }
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// A failed create followed by an unconfirmed destroy must not advance `websocket_nodes.revision`:
    /// the node stays in `owing()` for catch-up and the failed-create app stays unattachable until
    /// a confirmed sync runs.
    #[laravel::test(app = stuck_reverb)]
    async fn unconfirmed_destroy_keeps_node_owing_and_failed_create_unattachable(app: Application) {
        let s = state(&app).await;
        websocket_node(&s, "ws", "10.0.0.7", true).await;
        let v1 = wdb::version().await.unwrap();
        wdb::record_node(&wdb::NodeRecord {
            node: "ws".into(),
            epoch: v1.epoch.clone(),
            revision: v1.revision,
            address: "10.0.0.7".into(),
            bridge_address: None,
            certificate: "PEM".into(),
            applied_at: Utc::now(),
        })
        .await
        .unwrap();

        // Create chat (rev 2) and temp (rev 3): both fail on the stuck Reverb.
        for name in ["chat", "temp"] {
            let done = run(
                &s,
                Method::POST,
                "/api/v1/websocket-apps",
                Some(json!({"name": name})),
            )
            .await;
            assert_eq!(done["status"], "failed", "{name}: {done}");
        }
        // Destroy temp (rev 4): agent refuses stale 404, so ws stays at rev 1 and remains owing.
        let done = run(&s, Method::DELETE, "/api/v1/websocket-apps/temp", None).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(wdb::node_records().await.unwrap()[0].revision, v1.revision);
        assert_eq!(wdb::owing().await.unwrap(), ["ws"]);

        let instance = crate::api::instances::tests::instance_on(
            "ws",
            "shop",
            "laravel-app",
            crate::db::instances::status::ACTIVE,
        )
        .await;
        let uri = format!("/api/v1/instances/{instance}/websocket-apps/chat");
        let (status, res) = call(&s, Method::PUT, &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "websocket.registry_pending");

        // Catch-up sync confirms rev 4, clears owing(), and allows attaching chat.
        let op = catch_up_once(&s).await.unwrap().expect("catch-up sync");
        let done = finished(&s, &op.id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(wdb::owing().await.unwrap().is_empty());
        let (status, res) = call(&s, Method::PUT, &uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    }

    /// A create no node served leaves an app no Instance can attach until a node confirms it.
    #[laravel::test(app = failing_create)]
    async fn a_failed_create_is_not_attachable(app: Application) {
        let s = state(&app).await;
        websocket_node(&s, "ws", "10.0.0.7", true).await;
        let done = run(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name": "chat"})),
        )
        .await;
        assert_eq!(done["status"], "failed", "{done}");
        let instance = crate::api::instances::tests::instance_on(
            "ws",
            "shop",
            "laravel-app",
            crate::db::instances::status::ACTIVE,
        )
        .await;
        let uri = format!("/api/v1/instances/{instance}/websocket-apps/chat");
        let (status, res) = call(&s, Method::PUT, &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(res["error"]["code"], "websocket.registry_pending");
        assert!(wdb::target(instance).await.unwrap().is_none());

        // websocket:sync confirms the registry that holds the app; then it attaches.
        let done = run(&s, Method::POST, "/api/v1/websocket-sync", None).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let (status, res) = call(&s, Method::PUT, &uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_validates_and_needs_a_runtime(app: Application) {
        let s = state(&app).await;
        for body in [
            json!({"name": "Chat"}),
            json!({"name": "gateway"}),
            json!({"name": "a--b"}),
            json!({"name": "chat", "secret": "x"}),
        ] {
            let (status, _) = call(
                &s,
                Method::POST,
                "/api/v1/websocket-apps",
                Some(body.clone()),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name": "chat"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "websocket.runtime_unavailable");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_issues_credentials_and_never_shows_the_secret(app: Application) {
        let s = state(&app).await;
        runtime().await;
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name": "chat"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "websocket.app_create");
        assert_eq!(res["data"]["node"], "ws");
        assert_eq!(res["data"]["input"]["revision"], 2);
        let secret = wdb::get("chat").await.unwrap().unwrap().secret;
        assert_eq!(secret.len(), 40);
        let (_, shown) = call(&s, Method::GET, "/api/v1/websocket-apps/chat", None).await;
        assert_eq!(shown["data"]["key"].as_str().unwrap().len(), 20);
        assert_eq!(shown["data"]["instance_ids"], json!([]));
        let (_, listed) = call(&s, Method::GET, "/api/v1/websocket-apps", None).await;
        assert_eq!(listed["data"][0]["name"], "chat");
        for body in [&res, &shown, &listed] {
            assert!(!body.to_string().contains(secret.as_str()));
        }
        crate::api::tests::assert_operations_hold_none_of(&[secret.as_str()]).await;
        let (status, _) = call(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name": "chat"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn the_registry_shows_each_nodes_revision_without_its_certificate(app: Application) {
        let s = state(&app).await;
        runtime().await;
        wdb::record_node(&wdb::NodeRecord {
            node: "ws".into(),
            epoch: wdb::version().await.unwrap().epoch,
            revision: 1,
            address: "10.0.0.7".into(),
            bridge_address: None,
            certificate: "-----BEGIN CERTIFICATE-----".into(),
            applied_at: Utc::now(),
        })
        .await
        .unwrap();
        let (status, res) = call(&s, Method::GET, "/api/v1/websocket-registry", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(res["data"]["revision"], 1);
        assert_eq!(res["data"]["nodes"][0]["node"], "ws");
        assert_eq!(res["data"]["nodes"][0]["revision"], 1);
        assert!(!res.to_string().contains("BEGIN CERTIFICATE"));
    }

    #[test]
    fn every_node_answers_and_a_superseded_one_names_the_refusal() {
        let runtime = Runtime {
            node: "ws".into(),
            address: "10.0.0.7".parse().unwrap(),
        };
        let ok = node_outcome(
            &runtime,
            Ok(
                json!({"epoch": "e", "revision": 4, "listener": {"bridge_address": "10.253.0.1",
                "certificate": "PEM"}}),
            ),
        )
        .unwrap();
        assert_eq!((ok.revision, ok.address.as_str()), (4, "10.0.0.7"));
        assert_eq!(ok.bridge_address.as_deref(), Some("10.253.0.1"));
        assert!(node_outcome(&runtime, Ok(json!({"revision": 4}))).is_err());
        assert_eq!(
            node_outcome(&runtime, Err("websocket.registry_superseded: x".into())).unwrap_err(),
            "websocket.registry_superseded: x"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn destroy_removes_the_app_and_advances_the_registry(app: Application) {
        let s = state(&app).await;
        let (status, _) = call(&s, Method::DELETE, "/api/v1/websocket-apps/chat", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        wdb::create("chat", "i", "k", "sec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        let (status, res) = call(&s, Method::DELETE, "/api/v1/websocket-apps/chat", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "websocket.runtime_unavailable");
        runtime().await;
        let (status, res) = call(&s, Method::DELETE, "/api/v1/websocket-apps/chat", None).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(res["data"]["kind"], "websocket.app_destroy");
        assert_eq!(res["data"]["input"]["revision"], 3);
        assert!(wdb::get("chat").await.unwrap().is_none());
    }
    #[laravel::test(app = crate::app::testing)]
    async fn rotate_issues_a_new_secret_into_attached_instances(app: Application) {
        let s = state(&app).await;
        let uri = "/api/v1/websocket-apps/chat/rotate";
        let (status, _) = call(&s, Method::POST, uri, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        for name in ["gateway", "chat"] {
            wdb::create(
                name,
                &format!("{name}-id"),
                &format!("{name}-key"),
                "old-secret",
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
        }
        let (status, res) = call(&s, Method::POST, uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "websocket.runtime_unavailable");
        runtime().await;
        let (status, res) = call(
            &s,
            Method::POST,
            "/api/v1/websocket-apps/gateway/rotate",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(res["error"]["code"], "websocket.app_reserved");

        let attached = crate::api::instances::tests::instance_on(
            "ws",
            "shop",
            "laravel-app",
            crate::db::instances::status::ACTIVE,
        )
        .await;
        let chat = wdb::get("chat").await.unwrap().unwrap();
        wdb::set_target(attached, chat.id, Utc::now())
            .await
            .unwrap();
        let (status, res) = call(&s, Method::POST, uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "websocket.app_rotate");
        assert_eq!(res["data"]["input"]["revision"], 4);
        assert_eq!(res["data"]["input"]["credential_generation"], 2);
        assert_eq!(res["data"]["input"]["instance_ids"], json!([attached]));
        let rotated = wdb::get("chat").await.unwrap().unwrap();
        assert_eq!(rotated.secret.len(), 40);
        assert_ne!(rotated.secret.as_str(), "old-secret");
        assert_eq!(rotated.key, chat.key);
        assert_eq!(rotated.credential_generation, 2);
        let env = crate::db::instances::environment(attached).await.unwrap();
        assert_eq!(env["REVERB_APP_SECRET"], rotated.secret.as_str());
        assert_eq!(env["REVERB_APP_KEY"], "chat-key");
        assert_eq!(env["APP_KEY"], "k");
        assert!(!res.to_string().contains(rotated.secret.as_str()));
        crate::api::tests::assert_operations_hold_none_of(&[rotated.secret.as_str(), "old-secret"])
            .await;
        // The gateway app keeps its secret.
        assert_eq!(
            wdb::get("gateway").await.unwrap().unwrap().secret.as_str(),
            "old-secret"
        );
    }
}
