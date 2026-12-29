//! Attach routes: `instance:database:add`, `instance:database:remove`, `instance:websocket:add` and
//! `instance:websocket:remove`, at Orbit's paths and with its refusal codes.
//!
//! As in Orbit, an add that would change stored keys needs `replace` (databases), an add that changes nothing is skipped
//! (`changed: false`, no Operation), and a remove of something not attached is `*.attachment_missing`. Unlike Orbit, a
//! change writes `.env` at once (slice 2): it answers 202 with a short Operation, and records the attachment only after
//! the node wrote the file, with the container's access to its servers ([`attach::access`]). One that failed after the node may
//! have written the file can be removed as well: it is on no record, but its values are ([`held_paths::unfinished`]).
//! Left out: `shared` (copies take no attachment along) and `public` (no public Reverb paths).

use axum::{
    Extension,
    extract::Path,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::find;
use crate::{
    AppState,
    access::{Caller, Scope},
    api::{ApiError, ApiResult, accepted, data},
    db::Operation,
    db::{
        databases::{self as ddb, Database, Server},
        held_paths::{self, Attached},
        instances::{self as idb, Instance, status},
        websockets as wdb,
    },
    operations::{
        self, JobResult,
        attach::{self, Change, kind},
        instances::{self as ops, application},
    },
};

pub fn routes(route: &mut crate::api::Api<'_>) {
    route.put(
        "instance:database:add",
        "/instances/{instance}/database-connections/{database}",
        database_add,
    );
    route.delete(
        "instance:database:remove",
        "/instances/{instance}/database-connections/{database}",
        database_remove,
    );
    route.put(
        "instance:websocket:add",
        "/instances/{instance}/websocket-apps/{app}",
        websocket_add,
    );
    route.delete(
        "instance:websocket:remove",
        "/instances/{instance}/websocket-apps/{app}",
        websocket_remove,
    );
}

/// Inside a database transaction: checks that the Instance is active on an online node, with no other lifecycle,
/// Process, Schedule or attach Operation running (Orbit's `env.owner_unavailable` and `instance.lifecycle_busy`), and
/// that a development Instance is awake: these changes write its running container and never wake it (Orbit's
/// `process.target_inactive`).
/// Callers wait for in-flight Processes outside the transaction with [`super::wait_for_processes`] first.
pub(super) async fn settled_instance_tx(
    state: &AppState,
    id: &str,
) -> ApiResult<(Instance, String)> {
    let i = find(id).await?;
    let app = settled_application(state, &i).await?;
    Ok((i, app))
}

async fn settled_application(state: &AppState, i: &Instance) -> ApiResult<String> {
    if i.status != status::ACTIVE {
        return Err(ApiError::conflict(
            "env.owner_unavailable",
            format!("instance {} is {}, not active", i.id, i.status),
        ));
    }
    let Some(n) = crate::db::get_node(&i.node).await? else {
        return Err(ApiError::conflict(
            "env.owner_unavailable",
            format!("node {} of instance {} is offline", i.node, i.id),
        ));
    };
    crate::api::require_online_at_request(state, &n, || {
        ApiError::conflict(
            "env.owner_unavailable",
            format!("node {} of instance {} is offline", i.node, i.id),
        )
    })?;
    if let Some(worker) = i.worker_node.as_deref() {
        let Some(w) = crate::db::get_node(worker).await? else {
            return Err(ApiError::conflict(
                "env.owner_unavailable",
                format!("worker node {worker} of instance {} is offline", i.id),
            ));
        };
        crate::api::require_online_at_request(state, &w, || {
            ApiError::conflict(
                "env.owner_unavailable",
                format!("worker node {worker} of instance {} is offline", i.id),
            )
        })?;
    }
    if crate::operations::instances::busy(i.id, &ops::busy_kinds()).await {
        return Err(ApiError::conflict(
            "instance.lifecycle_busy",
            format!("another change of instance {} is running", i.id),
        ));
    }
    if !i.is_production() && i.power != idb::power::AWAKE {
        return Err(ApiError::conflict(
            "process.target_inactive",
            format!(
                "instance {} is asleep; this change does not wake it: wake it first",
                i.id
            ),
        ));
    }
    Ok(application(i, &super::project_of(i).await?))
}

/// Outcome of an atomic attachment admission transaction.
struct Admitted {
    op: Operation,
    plan: (Change, Value),
    target_id: i64,
}

enum Admit {
    Unchanged(Response),
    Start(Box<Admitted>),
}

/// The stored keys after a change: `forget` gone, `set` written.
fn env_after(
    stored: &Map<String, Value>,
    set: &Map<String, Value>,
    forget: &[String],
) -> Map<String, Value> {
    let mut env = stored.clone();
    for key in forget {
        env.remove(key);
    }
    env.extend(set.clone());
    env
}

/// The container's whole access after a change ([`attach::access`]): `prefixes` are the database attachments and
/// `websocket` the app attached after the change.
async fn access_after(
    i: &Instance,
    prefixes: &[String],
    env: &Map<String, Value>,
    websocket: Option<&wdb::App>,
    suffix: &str,
) -> ApiResult<Value> {
    let listener = match websocket {
        Some(_) => websocket_listener(i).await?,
        None => None,
    };
    Ok(attach::access(
        &i.node,
        prefixes,
        env,
        listener.as_ref(),
        suffix,
        &crate::db::node_services::list(i.id).await?,
    ))
}

async fn websocket_listener(i: &Instance) -> ApiResult<Option<wdb::NodeRecord>> {
    let records = wdb::node_records().await?;
    // Take the same listener the attachment uses for its network access.
    Ok(attach::listener_for(&i.node, &records).cloned())
}

fn listener_unavailable(app: &wdb::App) -> ApiError {
    ApiError::conflict(
        "websocket.runtime_unavailable",
        format!("no active websocket listener for app {}", app.name),
    )
}

/// The prefixes of the Instance's database attachments.
async fn prefixes(i: &Instance) -> ApiResult<Vec<String>> {
    Ok(ddb::targets(i.id)
        .await?
        .into_iter()
        .map(|t| t.prefix)
        .collect())
}

/// A skipped add: nothing to change.
fn unchanged(mut summary: Value, i: &Instance) -> Response {
    summary["changed"] = json!(false);
    summary["key_count"] = json!(i.environment.len());
    (StatusCode::OK, data(summary)).into_response()
}

// ---- databases ----

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct DatabaseAddBody {
    prefix: Option<String>,
    #[serde(default)]
    network: ddb::Network,
    #[serde(default)]
    replace: bool,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct DatabaseRemoveBody {
    prefix: Option<String>,
}

fn prefix(p: Option<&str>) -> ApiResult<String> {
    let p = p.unwrap_or(attach::DEFAULT_PREFIX);
    if !attach::valid_prefix(p) {
        return Err(ApiError::validation(
            "prefix",
            "prefix must be an uppercase name of at most 32 characters that starts with a letter",
        ));
    }
    Ok(p.to_owned())
}

/// The address the Instance's container reaches an active database server at.
async fn attachable_address(
    i: &Instance,
    d: &Database,
    server: &Server,
    network: ddb::Network,
) -> ApiResult<std::net::Ipv4Addr> {
    if d.status != "active" {
        return Err(ApiError::conflict(
            "operation.target_busy",
            format!("database {} is {}", d.slug, d.status),
        ));
    }
    // A server that moves rebinds only the Instances attached when the move started.
    if server.status == "transferring" {
        return Err(ApiError::conflict(
            "database.server_busy",
            format!("database server {} is transferring", server.slug),
        ));
    }
    attach::database_address(&i.node, server, network).await?
    .ok_or_else(|| {
        ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            if network == ddb::Network::Lan { "database.lan_unavailable" } else { "database.network_unavailable" },
            format!(
                "database server {} records no address instance {} can reach; run database:server:create again",
                server.slug, i.id
            ),
        )
    })
}

async fn database_add(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path((id, slug)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let body: DatabaseAddBody = crate::api::optional_json(&body)?;
    let prefix = prefix(body.prefix.as_deref())?;
    super::wait_for_processes(&state, find(&id).await?.id).await?;
    let admitted = crate::api::transaction(async || {
        let i = find(&id).await?;
        let database = ddb::get_database(&slug).await?;
        let server = match &database {
            Some(database) => ddb::get_server_by_id(database.server_id).await?,
            None => None,
        };
        if let Some(server) = &server {
            let mut nodes: Vec<&str> = vec![&i.node, &server.node];
            if let Some(worker) = i.worker_node.as_deref() {
                nodes.push(worker);
            }
            crate::api::require_access(&state, &caller, &Scope::Nodes(&nodes)).await?;
        }
        let application = settled_application(&state, &i).await?;
        let d = database
            .ok_or_else(|| ApiError::not_found(format!("database {slug} not found")))?;
        let server = server
            .ok_or_else(|| ApiError::not_found(format!("database {slug} has no server")))?;
        let host = attachable_address(&i, &d, &server, body.network).await?;
        let values = attach::database_values(&prefix, &d, &server, host);
        let recorded = ddb::targets(i.id)
            .await?
            .into_iter()
            .find(|t| t.prefix == prefix);
        if recorded.as_ref().is_some_and(|t| t.database.id == d.id && t.network == body.network)
            && attach::stored(&i.environment, &values)
            // A failed change of these keys may have left other values in the file.
            && !left(i.id, None, |key| values.contains_key(key)).await?
        {
            let mut s = database_summary(&i, &d, &prefix, Some((host, server.port)));
            s["code"] = json!("database.attachment_unchanged");
            return Ok(Admit::Unchanged(unchanged(s, &i)));
        }
        let conflicts = attach::conflicts(&i.environment, &values);
        if !body.replace && !conflicts.is_empty() {
            return Err(ApiError::conflict(
                "database.environment_conflict",
                format!(
                    "the attachment would change the stored keys {}; set replace to true to allow it",
                    conflicts.join(", ")
                ),
            ));
        }
        let plan =
            database_add_change(&state, &i, application, &d, &server, host, &prefix).await?;
        let mut input = json!({"instance_id": i.id, "slug": d.slug, "prefix": prefix});
        if body.network == ddb::Network::Lan {
            input["network"] = json!(body.network);
        }
        if let Some(worker) = i.worker_node.as_deref() {
            input["worker_node"] = json!(worker);
        }
        let op = operations::record(&i.node, kind::DATABASE_ADD, input).await?;
        Ok(Admit::Start(Box::new(Admitted {
            op,
            plan,
            target_id: d.id,
        })))
    })
    .await?;
    match admitted {
        Admit::Unchanged(res) => Ok(res),
        Admit::Start(admitted) => {
            let Admitted {
                op,
                plan,
                target_id,
            } = *admitted;
            operations::run(&state, op.clone(), move |s| {
                database_add_run(s, plan, target_id, prefix, body.network)
            });
            Ok(accepted(op))
        }
    }
}

/// Whether a change that failed may have left a key that `is` true of in the Instance: any change, or only an attach of `of`.
async fn left(instance: i64, of: Option<Attached>, is: impl Fn(&str) -> bool) -> ApiResult<bool> {
    let unfinished = held_paths::unfinished(instance).await?.into_iter();
    let mut sides = unfinished
        .filter(|left| of.is_none() || left.attached == of)
        .flat_map(|left| left.written);
    Ok(sides.any(|side| side.values.keys().any(|key| is(key))))
}

/// `keys` as [`Change::forget`] and [`Change::restore`] take them out again: all of an `attached` service are Orbit's own. When a
/// failed attach left them, one that was stored before gets that value back.
fn taken_out(i: &Instance, keys: Vec<String>, attached: bool) -> (Vec<String>, Vec<String>) {
    keys.into_iter()
        .partition(|key| attached || !i.environment.contains_key(key))
}

/// What an attachment change reports beside the node's answer.
fn database_summary(
    i: &Instance,
    d: &Database,
    prefix: &str,
    server: Option<(std::net::Ipv4Addr, i64)>,
) -> Value {
    json!({
        "instance_id": i.id, "slug": d.slug, "prefix": prefix, "keys": attach::database_keys(prefix),
        "host": server.map(|(host, _)| host.to_string()), "port": server.map(|(_, port)| port),
        "operation": if server.is_some() { "attach" } else { "detach" },
    })
}

/// The node's change for attaching `d` under `prefix`, and its summary. The handler and a resumed job both build it
/// from the records, so the job holds no secret of its own.
async fn database_add_change(
    state: &AppState,
    i: &Instance,
    application: String,
    d: &Database,
    server: &Server,
    host: std::net::Ipv4Addr,
    prefix: &str,
) -> ApiResult<(Change, Value)> {
    let values = attach::database_values(prefix, d, server, host);
    let mut after = prefixes(i).await?;
    if !after.iter().any(|p| p == prefix) {
        after.push(prefix.to_owned());
    }
    let websocket = wdb::target(i.id).await?;
    if let Some(app) = &websocket
        && websocket_listener(i).await?.is_none()
    {
        return Err(listener_unavailable(app));
    }
    let access = access_after(
        i,
        &after,
        &env_after(&i.environment, &values, &[]),
        websocket.as_ref(),
        &state.domain_suffix,
    )
    .await?;
    let port = u16::try_from(server.port)
        .map_err(|_| ApiError::from_status(StatusCode::INTERNAL_SERVER_ERROR))?;
    let change = Change {
        instance_id: i.id,
        node: i.node.clone(),
        production: i.is_production(),
        application,
        set: values,
        forget: Vec::new(),
        access,
        restore_autostart: false,
        restore: Vec::new(),
        adds: vec![attach::server_nodes(server, (host, port))],
        attaches: Some(Attached::Database(d.id)),
    };
    Ok((
        change,
        database_summary(i, d, prefix, Some((host, server.port))),
    ))
}

async fn database_add_run(
    state: AppState,
    (change, summary): (Change, Value),
    connection_id: i64,
    prefix: String,
    network: ddb::Network,
) -> JobResult {
    let instance_id = change.instance_id;
    attach::run(state, change, summary, move || async move {
        ddb::set_target_network(instance_id, &prefix, connection_id, network, Utc::now()).await
    })
    .await
}

async fn database_remove(
    state: Inject<AppState>,
    Path((id, slug)): Path<(String, String)>,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let body: DatabaseRemoveBody = crate::api::optional_json(&body)?;
    let prefix = prefix(body.prefix.as_deref())?;
    super::wait_for_processes(&state, find(&id).await?.id).await?;
    let (op, plan, connection_id) = crate::api::transaction(async || {
        let (i, application) = settled_instance_tx(&state, &id).await?;
        let d = database(&slug).await?;
        let attached = ddb::targets(i.id)
            .await?
            .iter()
            .any(|t| t.prefix == prefix && t.database.id == d.id);
        let keys = attach::database_keys(&prefix);
        let is_ours = |key: &str| keys.iter().any(|own| own == key);
        let unfinished = left(i.id, Some(Attached::Database(d.id)), is_ours);
        if !attached && !unfinished.await? {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "database.attachment_missing",
                format!(
                    "database {slug} is not attached to instance {} with prefix {prefix}",
                    i.id
                ),
            ));
        }
        let plan = database_remove_change(&state, &i, application, &d, &prefix, attached).await?;
        let mut input = json!({"instance_id": i.id, "slug": d.slug, "prefix": prefix});
        if let Some(worker) = i.worker_node.as_deref() {
            input["worker_node"] = json!(worker);
        }
        let op = operations::record(&i.node, kind::DATABASE_REMOVE, input).await?;
        Ok((op, plan, d.id))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| {
        database_remove_run(s, plan, connection_id, prefix)
    });
    Ok(accepted(op))
}

async fn database(slug: &str) -> ApiResult<Database> {
    ddb::get_database(slug)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("database {slug} not found")))
}

/// The node's change for detaching `d` from `prefix`, and its summary. When it is not `attached`, the change takes back what a
/// failed attach left and keeps every attachment on record, one under the same prefix included.
async fn database_remove_change(
    state: &AppState,
    i: &Instance,
    application: String,
    d: &Database,
    prefix: &str,
    attached: bool,
) -> ApiResult<(Change, Value)> {
    let (forget, restore) = taken_out(i, attach::database_keys(prefix), attached);
    // The rule to the server stays while another attachment of the Instance uses the same server.
    let after: Vec<String> = prefixes(i)
        .await?
        .into_iter()
        .filter(|p| !attached || p != prefix)
        .collect();
    let websocket = wdb::target(i.id).await?;
    let access = access_after(
        i,
        &after,
        &env_after(&i.environment, &Map::new(), &forget),
        websocket.as_ref(),
        &state.domain_suffix,
    )
    .await?;
    let change = Change {
        instance_id: i.id,
        node: i.node.clone(),
        production: i.is_production(),
        application,
        set: Default::default(),
        forget,
        access,
        restore_autostart: false,
        restore,
        adds: Vec::new(),
        attaches: None,
    };
    Ok((change, database_summary(i, d, prefix, None)))
}

async fn database_remove_run(
    state: AppState,
    (change, summary): (Change, Value),
    connection_id: i64,
    prefix: String,
) -> JobResult {
    let instance_id = change.instance_id;
    attach::run(state, change, summary, move || async move {
        ddb::delete_target(instance_id, &prefix, connection_id)
            .await
            .map(|_| ())
    })
    .await
}

// ---- websocket apps ----

async fn app(name: &str) -> ApiResult<wdb::App> {
    wdb::get(name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("websocket app {name} not found")))
}

/// [`app`] for an attachment, which hands the Instance the app's secret: never Orbit's own app. A name can come to mean
/// that one while an attachment waits ([`wdb::HUB_APP`]), so every lookup asks.
async fn attachable_app(name: &str) -> ApiResult<wdb::App> {
    let a = app(name).await?;
    if a.reserved {
        return Err(ApiError::conflict(
            "websocket.app_reserved",
            format!("websocket app {name} belongs to the Hub; create an app for the Instance"),
        ));
    }
    Ok(a)
}

fn websocket_summary(i: &Instance, a: &wdb::App, operation: &str) -> Value {
    json!({
        "instance_id": i.id, "name": a.name, "keys": attach::REVERB_KEYS, "operation": operation,
    })
}

async fn websocket_add(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    attachable_app(&name).await?;
    super::wait_for_processes(&state, find(&id).await?.id).await?;
    let app_lock = attach::lock_websocket_app(&state, &name).await;
    let admitted = crate::api::transaction(async || {
        if crate::db::role_relocation_running("websocket", None).await? {
            return Err(ApiError::conflict(
                "operation.target_busy",
                "The websocket role is being relocated.",
            ));
        }
        // Read again under the app's lock: what the wait let through counts, not what was there before.
        let a = attachable_app(&name).await?;
        let i = find(&id).await?;
        let listener = websocket_listener(&i).await?;
        if let Some(listener) = &listener {
            let mut nodes: Vec<&str> = vec![&i.node, &listener.node];
            if let Some(worker) = i.worker_node.as_deref() {
                nodes.push(worker);
            }
            crate::api::require_access(&state, &caller, &Scope::Nodes(&nodes)).await?;
        }
        let application = settled_application(&state, &i).await?;
        let values = attach::reverb_values(&a, &state.domain_suffix);
        let held = wdb::target(i.id).await?;
        if held.as_ref().is_some_and(|h| h.id == a.id)
            && attach::stored(&i.environment, &values)
            && !left(i.id, None, |key| key == attach::REVERB_APP).await?
        {
            let mut s = websocket_summary(&i, &a, "attach");
            s["code"] = json!("websocket.attachment_unchanged");
            return Ok(Admit::Unchanged(unchanged(s, &i)));
        }
        let listener = listener.ok_or_else(|| listener_unavailable(&a))?;
        let plan = websocket_add_change(&state, &i, application, &a, &listener).await?;
        let mut input = json!({"instance_id": i.id, "name": a.name});
        if let Some(worker) = i.worker_node.as_deref() {
            input["worker_node"] = json!(worker);
        }
        let op = operations::record(&i.node, kind::WEBSOCKET_ADD, input).await?;
        Ok(Admit::Start(Box::new(Admitted {
            op,
            plan,
            target_id: a.id,
        })))
    })
    .await?;
    match admitted {
        Admit::Unchanged(res) => Ok(res),
        Admit::Start(admitted) => {
            let Admitted {
                op,
                plan,
                target_id,
            } = *admitted;
            operations::run_held(&state, op.clone(), app_lock, move |s| {
                websocket_add_run(s, plan, target_id)
            });
            Ok(accepted(op))
        }
    }
}

/// The node's change for attaching app `a`, and its summary. The app's secret comes from its encrypted column.
async fn websocket_add_change(
    state: &AppState,
    i: &Instance,
    application: String,
    a: &wdb::App,
    listener: &wdb::NodeRecord,
) -> ApiResult<(Change, Value)> {
    let values = attach::reverb_values(a, &state.domain_suffix);
    let access = attach::access(
        &i.node,
        &prefixes(i).await?,
        &env_after(&i.environment, &values, &[]),
        Some(listener),
        &state.domain_suffix,
        &crate::db::node_services::list(i.id).await?,
    );
    let change = Change {
        instance_id: i.id,
        node: i.node.clone(),
        production: i.is_production(),
        application,
        set: values,
        forget: Vec::new(),
        access,
        restore_autostart: false,
        restore: Vec::new(),
        // Each side has a listener of its own, which its access names.
        adds: Vec::new(),
        attaches: Some(Attached::WebsocketApp(a.id)),
    };
    Ok((change, websocket_summary(i, a, "attach")))
}

async fn websocket_add_run(
    state: AppState,
    (change, summary): (Change, Value),
    app_id: i64,
) -> JobResult {
    let instance_id = change.instance_id;
    attach::run(state, change, summary, move || async move {
        wdb::set_target(instance_id, app_id, Utc::now()).await
    })
    .await
}

async fn websocket_remove(
    state: Inject<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> ApiResult<Response> {
    let _ = app(&name).await?;
    super::wait_for_processes(&state, find(&id).await?.id).await?;
    // As an attach and a rotate do: a detach never interleaves with the app's credential change.
    let app_lock = attach::lock_websocket_app(&state, &name).await;
    let (op, plan, app_id) = crate::api::transaction(async || {
        let a = app(&name).await?;
        let (i, application) = settled_instance_tx(&state, &id).await?;
        let held = wdb::target(i.id).await?;
        let attached = held.as_ref().is_some_and(|h| h.id == a.id);
        let app = Some(Attached::WebsocketApp(a.id));
        let unfinished = left(i.id, app, |key| key == attach::REVERB_APP);
        if !attached && !unfinished.await? {
            return Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "websocket.attachment_missing",
                format!("websocket app {name} is not on instance {}", i.id),
            ));
        }
        let kept = held.filter(|_| !attached);
        let plan =
            websocket_remove_change(&state, &i, application, &a, attached, kept.as_ref()).await?;
        let mut input = json!({"instance_id": i.id, "name": a.name});
        if let Some(worker) = i.worker_node.as_deref() {
            input["worker_node"] = json!(worker);
        }
        let op = operations::record(&i.node, kind::WEBSOCKET_REMOVE, input).await?;
        Ok((op, plan, a.id))
    })
    .await?;
    operations::run_held(&state, op.clone(), app_lock, move |s| {
        websocket_remove_run(s, plan, app_id)
    });
    Ok(accepted(op))
}

/// The node's change for detaching app `a`, and its summary. When it is not `attached`, the change takes back what a failed attach
/// left, and the Instance keeps the app `kept` that it has on record.
async fn websocket_remove_change(
    state: &AppState,
    i: &Instance,
    application: String,
    a: &wdb::App,
    attached: bool,
    kept: Option<&wdb::App>,
) -> ApiResult<(Change, Value)> {
    let (forget, restore) = taken_out(i, attach::REVERB_KEYS.map(str::to_owned).into(), attached);
    let access = access_after(
        i,
        &prefixes(i).await?,
        &env_after(&i.environment, &Map::new(), &forget),
        kept,
        &state.domain_suffix,
    )
    .await?;
    let change = Change {
        instance_id: i.id,
        node: i.node.clone(),
        production: i.is_production(),
        application,
        set: Default::default(),
        forget,
        access,
        restore_autostart: false,
        restore,
        adds: Vec::new(),
        attaches: None,
    };
    Ok((change, websocket_summary(i, a, "detach")))
}

async fn websocket_remove_run(
    state: AppState,
    (change, summary): (Change, Value),
    app_id: i64,
) -> JobResult {
    let instance_id = change.instance_id;
    attach::run(state, change, summary, move || async move {
        wdb::delete_target(instance_id, app_id).await.map(|_| ())
    })
    .await
}

#[cfg(test)]
mod tests {
    use axum::http::Method;

    use super::*;
    use crate::api::instances::tests::instance_on;
    use crate::api::tests::{call, finished, online_node, state};
    use crate::db::{self, databases::NewDatabase};
    use laravel::Application;

    /// Node `dev` (app-dev, database, online) with an active server `pg` on port 5433 at `10.0.0.1` and the bridge
    /// `10.253.0.1`, and an active database `shop-dev`; node `far` with server `far-pg`, which records no address, and
    /// database `far-db`; an active Instance on `dev`.
    async fn fleet() -> i64 {
        {
            for node in ["dev", "far"] {
                db::insert_node(node, "h", &["database".into()], Utc::now())
                    .await
                    .unwrap();
                db::set_role(node, "database", "active", Utc::now())
                    .await
                    .unwrap();
                crate::presence::test_heartbeat(node, Utc::now())
                    .await
                    .unwrap();
            }
            for (server, node, port, slug) in [
                ("pg", "dev", 5433, "shop-dev"),
                ("far-pg", "far", 5432, "far-db"),
            ] {
                let sid = ddb::upsert_server(server, "pgsql", node, "18", port, Utc::now())
                    .await
                    .unwrap()
                    .unwrap();
                if node == "dev" {
                    ddb::set_server_active(sid, "10.0.0.1", Some("10.253.0.1"), Utc::now())
                        .await
                        .unwrap();
                } else {
                    ddb::set_server_status(sid, "active", None, Utc::now())
                        .await
                        .unwrap();
                }
                let name = slug.replace('-', "_");
                let id = ddb::insert_database(
                    &NewDatabase {
                        slug,
                        driver: "pgsql",
                        server_id: sid,
                        database: &name,
                        locale: None,
                        username: &name,
                        password: "pw-secret",
                        acl_rules: None,
                    },
                    Utc::now(),
                )
                .await
                .unwrap()
                .unwrap();
                ddb::set_database_status(id, "active", Utc::now())
                    .await
                    .unwrap();
            }
        }
        instance_on("dev", "shop", "laravel-app", status::ACTIVE).await
    }

    fn uri(id: i64, rest: &str) -> String {
        format!("/api/v1/instances/{id}/{rest}")
    }

    fn code(v: &Value) -> &str {
        v["error"]["code"].as_str().unwrap_or_default()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn an_attach_waits_for_a_production_clone_or_rollback(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        for kind in [
            operations::production::CLONE,
            operations::production::ROLLBACK,
        ] {
            let held = crate::db::Operation {
                id: uuid::Uuid::new_v4(),
                node: "dev".into(),
                kind: kind.into(),
                input: json!({"instance_id": id}),
                status: crate::db::Status::Running,
                result: None,
                error: None,
                error_code: None,
                created_at: Utc::now(),
                finished_at: None,
            };
            crate::db::insert_operation(&held).await.unwrap();
            let (status, res) = call(
                &s,
                Method::PUT,
                &uri(id, "database-connections/shop-dev"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{kind}: {res}");
            assert_eq!(code(&res), "instance.lifecycle_busy", "{kind}");
            let mut done = held;
            done.status = crate::db::Status::Succeeded;
            done.finished_at = Some(Utc::now());
            crate::db::finish_operation(&done).await.unwrap();
        }
    }

    /// What every release container of a production Instance gets: the same access an attach gives the live one.
    #[laravel::test(app = crate::app::testing)]
    async fn current_access_follows_the_stored_attachments(app: Application) {
        let _s = state(&app).await;
        let id = fleet().await;
        let i = idb::get(id).await.unwrap().unwrap();
        assert_eq!(
            attach::current_access(&i, "alt").await.unwrap(),
            json!({"endpoints": [], "hosts": []})
        );
        let d = ddb::get_database("shop-dev").await.unwrap().unwrap();
        ddb::set_target(id, "DB", d.id, Utc::now()).await.unwrap();
        let mut env = i.environment.clone();
        env.insert("DB_HOST".into(), json!("10.253.0.1"));
        env.insert("DB_PORT".into(), json!("5433"));
        idb::set_environment(id, &env, Utc::now()).await.unwrap();
        let i = idb::get(id).await.unwrap().unwrap();
        assert_eq!(
            attach::current_access(&i, "alt").await.unwrap()["endpoints"],
            json!([{"address": "10.253.0.1", "port": 5433}])
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn lan_database_address_is_preserved_and_rechecked_during_transfer(app: Application) {
        let s = state(&app).await;
        let instance = fleet().await;
        let path = uri(instance, "database-connections/far-db");
        for (node, ip) in [("dev", "192.168.6.10"), ("far", "192.168.6.40")] {
            db::node_settings::set_lan_ip(node, Some(ip.parse().unwrap()))
                .await
                .unwrap();
        }
        let server = ddb::get_server("far-pg").await.unwrap().unwrap();
        let (status, response) =
            call(&s, Method::PUT, &path, Some(json!({"network": "lan"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{response}");
        assert_eq!(code(&response), "database.lan_unavailable");

        ddb::set_server_bindings(
            server.id,
            "10.44.0.40",
            None,
            Some("192.168.6.40"),
            Utc::now(),
        )
        .await
        .unwrap();
        let database = ddb::get_database("far-db").await.unwrap().unwrap();
        ddb::set_target_network(instance, "DB", database.id, ddb::Network::Lan, Utc::now())
            .await
            .unwrap();
        let i = idb::get(instance).await.unwrap().unwrap();
        let (env, access) = attach::for_node(&i, "dev", "orbit").await.unwrap();
        assert_eq!(env["DB_HOST"], "192.168.6.40");
        assert_eq!(
            access["endpoints"],
            json!([{"address": "192.168.6.40", "port": 5432}])
        );

        db::node_settings::set_lan_ip("dev", Some("192.168.7.10".parse().unwrap()))
            .await
            .unwrap();
        assert!(attach::for_node(&i, "dev", "orbit").await.is_err());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn database_add_refuses_what_orbit_refuses(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        let path = uri(id, "database-connections/shop-dev");
        let (status, res) =
            call(&s, Method::PUT, &uri(id, "database-connections/nope"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/far-db"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{res}");
        assert_eq!(code(&res), "database.network_unavailable");
        let (status, _) = call(&s, Method::PUT, &path, Some(json!({"prefix": "db"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = call(&s, Method::PUT, &path, Some(json!({"network": "lan"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) = call(
            &s,
            Method::PUT,
            &uri(99, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let creating = instance_on("dev", "blog", "laravel-app", status::CREATING).await;
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(creating, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&res), "env.owner_unavailable");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn database_add_records_nothing_until_the_node_wrote_env(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "instance.database_add");
        assert_eq!(
            res["data"]["input"],
            json!({"instance_id": id, "slug": "shop-dev", "prefix": "DB"})
        );
        assert!(!res.to_string().contains("pw-secret"));
        // NATS is down here, so the node never answers: until it wrote `.env`, nothing is recorded.
        {
            assert!(ddb::targets(id).await.unwrap().is_empty());
            assert!(
                !idb::get(id)
                    .await
                    .unwrap()
                    .unwrap()
                    .environment
                    .contains_key("DB_HOST")
            );
            assert_eq!(ddb::instance_attachments(1).await.unwrap(), 0);
        }
        // A second change waits for the first.
        let (status, busy) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-dev"),
            Some(json!({"prefix": "OTHER"})),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{busy}");
        assert_eq!(code(&busy), "instance.lifecycle_busy");
    }

    fn attaching_agent() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = attaching_agent)]
    async fn charter_destroy_refuses_an_attach_in_flight(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        let agent = s.bus.agent().unwrap();
        db::sql("UPDATE nodes SET seal_key = ?1 WHERE name = 'dev'")
            .unwrap()
            .bind(agent.seal_key("dev"))
            .update()
            .await
            .unwrap();
        let d = ddb::get_database("shop-dev").await.unwrap().unwrap();
        ddb::root_password(d.server_id, "admin").await.unwrap();
        agent.hold_kind(orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT);

        let (status, attached) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{attached}");
        agent.wait_for_held_receipt().await;
        assert!(ddb::targets(id).await.unwrap().is_empty());

        let database_uri = "/api/v1/database-connections/shop-dev";
        let (status, busy) = call(&s, Method::DELETE, database_uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{busy}");
        assert_eq!(code(&busy), "operation.target_busy");

        s.bus.release_held();
        let done = crate::api::tests::finished(&s, attached["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(ddb::targets(id).await.unwrap()[0].database.id, d.id);
        let (status, busy) = call(&s, Method::DELETE, database_uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{busy}");
        assert_eq!(code(&busy), "database.connection_attached");
        assert_eq!(
            ddb::get_database("shop-dev").await.unwrap().unwrap().status,
            "active"
        );
        assert!(
            !agent
                .runs()
                .iter()
                .any(|r| r.kind == orbit_proto::action::DATABASE_DESTROY)
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn charter_target_requires_an_active_database(app: Application) {
        let _s = state(&app).await;
        let id = fleet().await;
        let d = ddb::get_database("shop-dev").await.unwrap().unwrap();
        ddb::set_database_status(d.id, "removing", Utc::now())
            .await
            .unwrap();

        assert!(ddb::set_target(id, "DB", d.id, Utc::now()).await.is_err());
        assert!(ddb::targets(id).await.unwrap().is_empty());
    }

    /// A sleeping development Instance refuses every attach change, as Orbit does: the change writes its running
    /// container and never wakes it. Nothing is recorded.
    #[laravel::test(app = crate::app::testing)]
    async fn a_sleeping_instance_refuses_attach_changes(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        wdb::create("shop", "sid", "skey", "ssec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        idb::set_power(id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let before = idb::get(id).await.unwrap().unwrap().environment;
        for (method, rest) in [
            (Method::PUT, "database-connections/shop-dev"),
            (Method::PUT, "websocket-apps/shop"),
        ] {
            let (status, res) = call(&s, method, &uri(id, rest), None).await;
            assert_eq!(status, StatusCode::CONFLICT, "{rest}: {res}");
            assert_eq!(code(&res), "process.target_inactive", "{rest}");
        }
        assert!(ddb::targets(id).await.unwrap().is_empty());
        assert_eq!(idb::get(id).await.unwrap().unwrap().environment, before);
        attached(id).await;
        let app = wdb::get("shop").await.unwrap().unwrap();
        wdb::set_target(id, app.id, Utc::now()).await.unwrap();
        for rest in ["database-connections/shop-dev", "websocket-apps/shop"] {
            let (status, res) = call(&s, Method::DELETE, &uri(id, rest), None).await;
            assert_eq!(status, StatusCode::CONFLICT, "{rest}: {res}");
            assert_eq!(code(&res), "process.target_inactive", "{rest}");
        }
        assert!(
            crate::db::running_operations().await.unwrap().is_empty(),
            "a refused change started an Operation"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn an_offline_node_refuses_the_change(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        crate::presence::test_heartbeat("dev", Utc::now() - chrono::Duration::minutes(5))
            .await
            .unwrap();
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(code(&res), "env.owner_unavailable");
    }

    /// Records `shop-dev` under `DB` as a finished add leaves it.
    async fn attached(id: i64) {
        attached_as(id, "DB").await;
    }

    async fn attached_as(id: i64, prefix: &str) {
        let d = ddb::get_database("shop-dev").await.unwrap().unwrap();
        let server = ddb::get_server_by_id(d.server_id).await.unwrap().unwrap();
        ddb::set_target(id, prefix, d.id, Utc::now()).await.unwrap();
        let mut env = idb::get(id).await.unwrap().unwrap().environment;
        env.extend(attach::database_values(
            prefix,
            &d,
            &server,
            "10.253.0.1".parse().unwrap(),
        ));
        idb::set_environment(id, &env, Utc::now()).await.unwrap();
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_repeat_is_skipped_a_change_needs_replace_and_attached_databases_stay(
        app: Application,
    ) {
        let s = state(&app).await;
        let id = fleet().await;
        attached(id).await;
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["changed"], false);
        assert_eq!(res["data"]["code"], "database.attachment_unchanged");
        assert_eq!(res["data"]["key_count"], 7);
        assert!(!res.to_string().contains("pw-secret"));

        // Another database under DB would change the stored keys.
        {
            let sid = ddb::get_server("pg").await.unwrap().unwrap().id;
            let other = ddb::insert_database(
                &NewDatabase {
                    slug: "shop-two",
                    driver: "pgsql",
                    server_id: sid,
                    database: "shop_two",
                    locale: None,
                    username: "shop_two",
                    password: "pw2",
                    acl_rules: None,
                },
                Utc::now(),
            )
            .await
            .unwrap()
            .unwrap();
            ddb::set_database_status(other, "active", Utc::now())
                .await
                .unwrap();
        }
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-two"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&res), "database.environment_conflict");
        assert!(
            res["error"]["message"]
                .as_str()
                .unwrap()
                .contains("DB_PASSWORD")
        );
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(id, "database-connections/shop-two"),
            Some(json!({"replace": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        // Another prefix holds no stored keys, so it needs no replace; on another Instance it runs at once.
        let other = instance_on("dev", "blog", "laravel-app", status::ACTIVE).await;
        let (status, res) = call(
            &s,
            Method::PUT,
            &uri(other, "database-connections/shop-two"),
            Some(json!({"prefix": "REPORTING"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");

        // An attached database cannot go.
        let (status, res) = call(
            &s,
            Method::DELETE,
            "/api/v1/database-connections/shop-dev",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&res), "database.connection_attached");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn database_remove_needs_the_attachment(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        let (status, res) = call(
            &s,
            Method::DELETE,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(code(&res), "database.attachment_missing");
        attached(id).await;
        let (status, res) = call(
            &s,
            Method::DELETE,
            &uri(id, "database-connections/shop-dev"),
            Some(json!({"prefix": "OTHER"})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{res}");
        let (status, res) = call(
            &s,
            Method::DELETE,
            &uri(id, "database-connections/shop-dev"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "instance.database_remove");
        // The Instance cannot go while the change runs.
        let (status, busy) =
            call(&s, Method::DELETE, &format!("/api/v1/instances/{id}"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{busy}");
        assert_eq!(code(&busy), "operation.target_busy");
        // The node has not answered: the attachment stays.
        assert_eq!(ddb::instance_attachments(1).await.unwrap(), 1);
    }

    fn detaching_agent() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|_, params| {
                let removed = params["environment"]["remove"].as_array().unwrap();
                if removed.iter().any(|edit| edit["key"] == "BROKEN_HOST") {
                    return Err(orbit_proto::ActionError::coded(
                        "env.write_failed",
                        "the container refused the change",
                    ));
                }
                Ok(json!({"environment": {"status": "changed"}, "access": {"changed": false}}))
            });
            s.bus = std::sync::Arc::new(
                crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent),
            );
        })
    }

    /// A removal by `prefix` takes only that attachment's keys, and the server stays reachable while another attachment
    /// uses it. A change the node refuses leaves the attachment.
    #[laravel::test(app = detaching_agent)]
    async fn database_remove_detaches_the_prefix_the_node_confirms(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap().clone();
        online_node(&agent, "dev", &["app-dev"]).await;
        let id = fleet().await;
        for prefix in ["DB", "REPORTING", "BROKEN"] {
            attached_as(id, prefix).await;
        }
        let remove = async |body: Option<Value>| {
            let path = uri(id, "database-connections/shop-dev");
            let (status, res) = call(&s, Method::DELETE, &path, body).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{res}");
            finished(&s, res["data"]["id"].as_str().unwrap()).await
        };
        let prefixes = async || -> Vec<String> {
            let targets = ddb::targets(id).await.unwrap();
            targets.into_iter().map(|target| target.prefix).collect()
        };
        let keys = async |prefix: &str| {
            let environment = idb::get(id).await.unwrap().unwrap().environment;
            attach::database_keys(prefix)
                .iter()
                .filter(|key| environment.contains_key(*key))
                .count()
        };

        let done = remove(Some(json!({"prefix": "REPORTING"}))).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["input"]["prefix"], "REPORTING");
        assert_eq!(done["result"]["operation"], "detach");
        assert_eq!(done["result"]["prefix"], "REPORTING");
        assert_eq!(done["result"]["changed"], true);
        assert_eq!(done["result"]["key_count"], 13);
        let run = agent.runs().pop().unwrap();
        assert_eq!(
            (run.node.as_str(), run.kind.as_str()),
            ("dev", orbit_proto::action::INSTANCE_CONNECTION_ENVIRONMENT)
        );
        assert_eq!(run.params["environment"]["set"], json!([]));
        let removed: Vec<_> = run.params["environment"]["remove"]
            .as_array()
            .unwrap()
            .iter()
            .map(|edit| edit["key"].as_str().unwrap())
            .collect();
        assert_eq!(removed, attach::database_keys("REPORTING"));
        assert_eq!(
            run.params["access"]["endpoints"],
            json!([{"address": "10.253.0.1", "port": 5433}])
        );
        assert_eq!(prefixes().await, ["BROKEN", "DB"]);
        assert_eq!((keys("REPORTING").await, keys("DB").await), (0, 6));

        let failed = remove(Some(json!({"prefix": "BROKEN"}))).await;
        assert_eq!(failed["status"], "failed", "{failed}");
        assert_eq!(failed["error_code"], "env.write_failed", "{failed}");
        assert_eq!(prefixes().await, ["BROKEN", "DB"]);
        assert_eq!(keys("BROKEN").await, 6);

        // Without a prefix the removal takes `DB`.
        let done = remove(None).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(done["result"]["prefix"], "DB");
        assert_eq!(prefixes().await, ["BROKEN"]);
        assert_eq!(keys("DB").await, 0);
        crate::api::tests::assert_operations_hold_none_of(&["pw-secret"]).await;
    }

    #[laravel::test(app = crate::app::testing)]
    async fn websocket_add_and_remove_follow_orbit(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        let app = {
            wdb::create("gateway", "gid", "gkey", "gsec", Utc::now())
                .await
                .unwrap()
                .unwrap();
            wdb::create("shop", "sid", "skey", "ssec", Utc::now())
                .await
                .unwrap()
                .unwrap();
            wdb::get("shop").await.unwrap().unwrap()
        };
        let (status, res) = call(&s, Method::PUT, &uri(id, "websocket-apps/hub"), None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&res), "websocket.app_reserved");
        let (status, res) = call(&s, Method::DELETE, &uri(id, "websocket-apps/shop"), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(code(&res), "websocket.attachment_missing");

        // An attachment needs a configured listener.
        let (status, res) = call(&s, Method::PUT, &uri(id, "websocket-apps/shop"), None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{res}");
        assert_eq!(code(&res), "websocket.runtime_unavailable");
        db::set_role("dev", "websocket", "active", Utc::now())
            .await
            .unwrap();
        let registry = wdb::version().await.unwrap();
        // Listener configuration can predate the app. KV handles app delivery independently.
        let record = wdb::NodeRecord {
            node: "dev".into(),
            epoch: registry.epoch,
            revision: app.revision - 1,
            address: "10.0.0.1".into(),
            bridge_address: Some("10.253.0.1".into()),
            applied_at: Utc::now(),
        };
        wdb::record_node(&record).await.unwrap();

        // A repeat is skipped, and an attached app cannot go.
        let id = instance_on("dev", "blog", "laravel-app", status::ACTIVE).await;
        {
            wdb::set_target(id, app.id, Utc::now()).await.unwrap();
            let mut env = idb::get(id).await.unwrap().unwrap().environment;
            env.extend(attach::reverb_values(&app, "orbit"));
            idb::set_environment(id, &env, Utc::now()).await.unwrap();
        }
        let (status, res) = call(&s, Method::PUT, &uri(id, "websocket-apps/shop"), None).await;
        assert_eq!(status, StatusCode::OK, "{res}");
        assert_eq!(res["data"]["code"], "websocket.attachment_unchanged");
        assert!(!res.to_string().contains("ssec"));
        let (_, shown) = call(&s, Method::GET, "/api/v1/websocket-apps/shop", None).await;
        assert_eq!(shown["data"]["instance_ids"], json!([id]));
        let (status, res) = call(&s, Method::DELETE, "/api/v1/websocket-apps/shop", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(code(&res), "websocket.app_in_use");
        let (status, res) = call(&s, Method::DELETE, &uri(id, "websocket-apps/shop"), None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        assert_eq!(res["data"]["kind"], "instance.websocket_remove");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn websocket_changes_refuse_unknown_instances_without_changes(app: Application) {
        let s = state(&app).await;
        let id = fleet().await;
        wdb::create("shop", "sid", "skey", "ssec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        let app = wdb::get("shop").await.unwrap().unwrap();
        wdb::set_target(id, app.id, Utc::now()).await.unwrap();
        let instances = idb::list(&idb::Filter::default(), 50).await.unwrap();
        let apps = wdb::list(None, 50).await.unwrap();
        let version = wdb::version().await.unwrap();
        let operations = crate::api::tests::operation_count().await;
        for method in [Method::PUT, Method::DELETE] {
            let (status, body) = call(&s, method, &uri(999999, "websocket-apps/shop"), None).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
            assert_eq!(code(&body), "not_found");
            assert_eq!(crate::api::tests::operation_count().await, operations);
            assert_eq!(wdb::list(None, 50).await.unwrap(), apps);
            assert_eq!(wdb::version().await.unwrap(), version);
            assert_eq!(wdb::attached_instance_ids(app.id).await.unwrap(), [id]);
            assert_eq!(wdb::target(999999).await.unwrap(), None);
            assert_eq!(
                idb::list(&idb::Filter::default(), 50).await.unwrap(),
                instances
            );
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn attachments_stay_with_their_instance_and_node() {
        db::insert_node("dev", "h", &[], Utc::now()).await.unwrap();
        let pid = orbit_hub_test_support::project("shop").await;
        let i = idb::insert(
            &idb::NewInstance {
                project_id: pid,
                node: "dev".into(),
                worker_node: None,
                name: "default".into(),
                branch: None,
                root: None,
                domain: None,
                source_instance_id: None,
                environment: Default::default(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let sid = ddb::upsert_server("pg", "pgsql", "dev", "18", 5432, Utc::now())
            .await
            .unwrap()
            .unwrap();
        let did = ddb::insert_database(
            &NewDatabase {
                slug: "shop-dev",
                driver: "pgsql",
                server_id: sid,
                database: "shop_dev",
                locale: None,
                username: "shop_dev",
                password: "pw",
                acl_rules: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(did, "active", Utc::now())
            .await
            .unwrap();
        ddb::set_target(i.id, "DB", did, Utc::now()).await.unwrap();
        wdb::create("shop", "sid", "skey", "ssec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        let app = wdb::get("shop").await.unwrap().unwrap();
        wdb::set_target(i.id, app.id, Utc::now()).await.unwrap();
        assert_eq!(ddb::instance_attachments(did).await.unwrap(), 1);
        assert_eq!(wdb::attached_instance_ids(app.id).await.unwrap(), [i.id]);
        // An attached database or app cannot be deleted under the Instance.
        assert!(ddb::delete_database(did).await.is_err());
        assert!(wdb::delete("shop").await.is_err());
        // The node's Instance and server refuse its removal, even offline; they and the attachments stay.
        assert!(db::node_removal::delete("dev", true).await.is_err());
        assert_eq!(wdb::attached_instance_ids(app.id).await.unwrap(), [i.id]);
        assert_eq!(ddb::instance_attachments(did).await.unwrap(), 1);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn concurrent_attachment_changes_admit_only_one_and_refuse_the_rest_as_busy(
        app: Application,
    ) {
        let s = state(&app).await;
        let id = fleet().await;
        let sid = ddb::get_server("pg").await.unwrap().unwrap().id;
        let second = ddb::insert_database(
            &NewDatabase {
                slug: "shop-cache",
                driver: "pgsql",
                server_id: sid,
                database: "shop_cache",
                locale: None,
                username: "shop_cache",
                password: "pw2",
                acl_rules: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        ddb::set_database_status(second, "active", Utc::now())
            .await
            .unwrap();
        wdb::create("shop", "sid", "skey", "ssec", Utc::now())
            .await
            .unwrap()
            .unwrap();
        db::set_role("dev", "websocket", "active", Utc::now())
            .await
            .unwrap();
        let ws = wdb::get("shop").await.unwrap().unwrap();
        let registry = wdb::version().await.unwrap();
        wdb::record_node(&wdb::NodeRecord {
            node: "dev".into(),
            epoch: registry.epoch,
            revision: ws.revision,
            address: "10.0.0.1".into(),
            bridge_address: Some("10.253.0.1".into()),
            applied_at: Utc::now(),
        })
        .await
        .unwrap();

        let u1 = uri(id, "database-connections/shop-dev");
        let u2 = uri(id, "database-connections/shop-cache");
        let u3 = uri(id, "websocket-apps/shop");
        let (r1, r2, r3) = tokio::join!(
            call(&s, Method::PUT, &u1, Some(json!({"prefix": "DB"}))),
            call(&s, Method::PUT, &u2, Some(json!({"prefix": "CACHE"}))),
            call(&s, Method::PUT, &u3, None),
        );
        let results = [r1, r2, r3];
        let accepted_count = results
            .iter()
            .filter(|(st, _)| *st == StatusCode::ACCEPTED)
            .count();
        let busy_count = results
            .iter()
            .filter(|(st, body)| {
                *st == StatusCode::CONFLICT && code(body) == "instance.lifecycle_busy"
            })
            .count();
        assert_eq!(
            (accepted_count, busy_count),
            (1, 2),
            "exactly one concurrent attach may be admitted: {results:?}"
        );
    }
}
