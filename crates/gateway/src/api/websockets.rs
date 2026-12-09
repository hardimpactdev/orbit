//! Websocket app operations publish registry changes to JetStream KV.

use crate::operations::JobError;

use axum::{
    Json,
    extract::{Path, Query, rejection::JsonRejection, rejection::QueryRejection},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use futures::StreamExt as _;
use laravel::container::Inject;
use orbit_proto::{action, websocket_apps as wire};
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
    operations::{self, JobResult},
    secret, websocket_apps,
};

/// Operation kinds.
pub mod kind {
    pub const APP_CREATE: &str = "websocket.app_create";
    pub const APP_DESTROY: &str = "websocket.app_destroy";
    pub const APP_ROTATE: &str = "websocket.app_rotate";
    pub const SYNC: &str = "websocket.sync";
}

pub use wdb::GATEWAY_APP;
/// Orbit's `WebSocketAppIssuer` lengths.
const IDENTIFIER_LENGTH: usize = 20;
const SECRET_LENGTH: usize = 40;
const REGISTRY_WRITE_FAILED: &str = "websocket.registry_write_failed";

pub fn routes(route: &mut super::Api<'_>) {
    route.get("websocket:app:list", "/websocket-apps", list);
    route.post("websocket:app:create", "/websocket-apps", create);
    route.get("websocket:app:show", "/websocket-apps/{app}", show);
    route.delete("websocket:app:destroy", "/websocket-apps/{app}", destroy);
    route.post(
        "websocket:app:rotate",
        "/websocket-apps/{app}/rotate",
        rotate,
    );
    route.get("websocket:registry:show", "/websocket-registry", registry);
    route.post("websocket:sync", "/websocket-sync", sync);
}

/// The registry version and the configured Instance listeners.
async fn registry() -> ApiResult {
    let v = wdb::version().await?;
    Ok(data(json!({
        "epoch": v.epoch, "revision": v.revision,
        "nodes": wdb::node_records().await?, "pending": [],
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

/// Keep the admission rule that an app operation needs an online websocket role.
async fn targets(state: &AppState) -> ApiResult<Vec<String>> {
    let online: Vec<_> = wdb::role_holders()
        .await?
        .into_iter()
        .filter(|node| state.presence.is_online(node))
        .collect();
    if online.is_empty() {
        return Err(ApiError::conflict(
            "websocket.runtime_unavailable",
            "no online node has an active websocket role",
        ));
    }
    Ok(online)
}

async fn healthy_node(state: &AppState, app: &App, nodes: &[String]) -> ApiResult<String> {
    let check = orbit_proto::rpc::WebsocketHealth(app.registry_entry());
    let mut checks: futures::stream::FuturesUnordered<_> = nodes
        .iter()
        .map(|node| {
            let check = &check;
            async move { (operations::call(state, node, check).await == Ok(true), node) }
        })
        .collect();
    while let Some((healthy, node)) = checks.next().await {
        if healthy {
            return Ok(node.clone());
        }
    }
    Err(ApiError::conflict(
        "websocket.runtime_unavailable",
        "No Reverb process is serving this app.",
    )
    .with_details(json!({"reason":"no_runtime"})))
}

fn db_err(err: laravel::Error) -> String {
    tracing::error!(%err, "database error in websocket operation");
    "database error".into()
}

fn registry_error(err: anyhow::Error) -> JobError {
    tracing::error!(%err, "publish websocket registry");
    JobError::coded(
        REGISTRY_WRITE_FAILED,
        "could not publish the websocket registry",
    )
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
    let held = websocket_apps::lock(&state).await;
    let nodes = targets(&state).await?;
    let app = wire::App {
        app_id: secret::random(IDENTIFIER_LENGTH).map_err(internal)?,
        key: secret::random(IDENTIFIER_LENGTH).map_err(internal)?,
        secret: secret::random(SECRET_LENGTH).map_err(internal)?,
        credential_generation: 1,
    };
    let (op, version) = super::transaction(async || {
        wdb::check_create(&body.name)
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
        let version = wdb::advance().await?;
        let input = json!({
            "name": body.name, "app_id": app.app_id, "revision": version.revision,
            "nodes": nodes, "pending": [],
        });
        let op = operations::record(&nodes[0], kind::APP_CREATE, input).await?;
        Ok((op, version))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        let _held = held;
        websocket_apps::upsert(&s, &app, &version)
            .await
            .map_err(registry_error)?;
        wdb::insert(&body.name, &app, Utc::now(), &version)
            .await
            .map_err(db_err)?;
        Ok(json!({"revision": version.revision, "nodes": []}))
    });
    Ok(accepted(op))
}

async fn destroy(state: Inject<AppState>, Path(name): Path<String>) -> ApiResult<Response> {
    let app_lock = websocket_apps::lock_app(&state, &name).await;
    let registry_lock = websocket_apps::lock(&state).await;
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
    let nodes = targets(&state).await?;
    let (op, version) = super::transaction(async || {
        let version = wdb::advance().await?;
        let input = json!({
            "name": name, "app_id": app.app_id, "revision": version.revision,
            "nodes": nodes, "pending": [],
        });
        let op = operations::record(&nodes[0], kind::APP_DESTROY, input).await?;
        Ok((op, version))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        let _app_lock = app_lock;
        let _registry_lock = registry_lock;
        websocket_apps::delete(&s, &app.app_id, &version)
            .await
            .map_err(registry_error)?;
        wdb::remove(&name).await.map_err(db_err)?;
        Ok(json!({"revision": version.revision, "nodes": []}))
    });
    Ok(accepted(op))
}

async fn rotate(state: Inject<AppState>, Path(name): Path<String>) -> ApiResult<Response> {
    let app_lock = websocket_apps::lock_app(&state, &name).await;
    let registry_lock = websocket_apps::lock(&state).await;
    let mut app = find(&name).await?;
    if app.name == GATEWAY_APP {
        return Err(ApiError::conflict(
            "websocket.app_reserved",
            "the gateway app is reserved",
        ));
    }
    let nodes = targets(&state).await?;
    let healthy = healthy_node(&state, &app, &nodes).await?;
    let secret = secret::random(SECRET_LENGTH).map_err(internal)?;
    app.key = secret::random(IDENTIFIER_LENGTH).map_err(internal)?;
    app.secret = db::encrypt(secret).await?;
    let values = crate::operations::attach::reverb_values(&app, &state.domain_suffix);
    app.credential_generation += 1;
    let (op, version, ids) = super::transaction(async || {
        if db::role_relocation_running("websocket", None).await? {
            return Err(ApiError::conflict(
                "operation.target_busy",
                "The websocket role is being relocated.",
            ));
        }
        let version = wdb::advance().await?;
        let ids = wdb::attached_instance_ids(app.id).await?;
        let input = json!({
            "name": name, "app_id": app.app_id, "revision": version.revision,
            "credential_generation": app.credential_generation, "instance_ids": ids,
            "nodes": nodes, "pending": [],
        });
        let op = operations::record(&healthy, kind::APP_ROTATE, input).await?;
        Ok((op, version, ids))
    })
    .await?;
    operations::run(&state, op.clone(), move |s| async move {
        let _app_lock = app_lock;
        // A failed KV write rolls back the credentials and the attached environments together.
        super::transaction(async || {
            wdb::rotate(&app, &version, &ids, &values).await?;
            websocket_apps::upsert(&s, &app.registry_entry(), &version)
                .await
                .map_err(|error| {
                    ApiError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        REGISTRY_WRITE_FAILED,
                        registry_error(error).message(),
                    )
                })?;
            Ok(())
        })
        .await
        .map_err(|error| JobError::from_parts(error.message, Some(error.code.into()), None))?;
        drop(registry_lock);
        let mut instances = Vec::new();
        let mut failed = Vec::new();
        for (id, out) in rollout(&s, ids, &app, values).await {
            match out {
                Ok(out) if out["status"] == "skipped" => instances.push(out),
                Ok(out) => instances.push(json!({"instance_id": id, "changed": out["changed"]})),
                Err(err) => failed.push(format!("instance {id}: {err}")),
            }
        }
        if !failed.is_empty() {
            return Err(JobError::coded(
                "websocket.rollout_failed",
                failed.join(", "),
            ));
        }
        Ok(json!({"revision": version.revision, "nodes": [], "instance_rollout": instances}))
    });
    Ok(accepted(op))
}

/// Refresh each attached Instance. Sleeping development guests take no file writes.
async fn rollout(
    state: &AppState,
    ids: Vec<i64>,
    app: &App,
    values: serde_json::Map<String, Value>,
) -> Vec<(i64, JobResult)> {
    let runs = ids.into_iter().map(|id| {
        let state = state.clone();
        let values = values.clone();
        async move {
            (
                id,
                rollout_one(state, id, app.credential_generation, values).await,
            )
        }
    });
    futures::future::join_all(runs).await
}

fn skipped(id: i64, reason: &str) -> Value {
    json!({"instance_id": id, "status": "skipped", "changed": false, "reason": reason})
}

async fn rollout_one(
    state: AppState,
    id: i64,
    generation: i64,
    values: serde_json::Map<String, Value>,
) -> JobResult {
    let i = db::instances::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {id} was removed"))?;
    if !i.is_production() {
        if i.status != db::instances::status::ACTIVE {
            return Ok(skipped(id, "not_active"));
        }
        let asleep = i.power != db::instances::power::AWAKE;
        if !state.presence.is_online(&i.node) {
            return Ok(skipped(id, if asleep { "asleep" } else { "offline" }));
        }
        let env = crate::operations::power::websocket_environment(&i, generation, &values).await?;
        let set = env
            .values
            .iter()
            .map(|(key, value)| json!({"key": key, "value": value}))
            .collect::<Vec<_>>();
        let params = json!({
            "instance_id": id, "application": env.application, "set": set,
            "websocket_generation": env.generation,
        });
        let step = format!("instance-{id}");
        let out = operations::send_step(
            &state,
            &i.node,
            action::INSTANCE_SYNC_ENVIRONMENT,
            &step,
            params,
        )
        .await?;
        return match out["environment"]["status"].as_str() {
            Some("asleep") => Ok(skipped(id, "asleep")),
            Some("changed") => Ok(json!({"changed": true})),
            Some("unchanged") => Ok(json!({"changed": false})),
            _ => Err(JobError::coded(
                "env.write_failed",
                "the node did not confirm the websocket environment",
            )),
        };
    }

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
        production: true,
        application,
        set: values,
        forget: Vec::new(),
        access,
    };
    let summary = json!({"instance_id": id, "operation": "rotate"});
    crate::operations::attach::run(state, change, summary, || async { Ok(()) }).await
}

/// The internal DNS name of the websocket listener.
pub fn reverb_hostname(suffix: &str) -> String {
    format!("reverb.{suffix}")
}

/// Sets the Instance listener on a node taking the websocket role.
pub(crate) async fn apply_on(state: AppState, node: String) -> JobResult {
    let order = operations::step_order_id(action::WEBSOCKET_LISTENER, "role-websocket");
    apply_on_order(state, node, order).await
}

/// Sets the listener under a caller-chosen stable order ID.
pub(crate) async fn apply_on_order(state: AppState, node: String, order: String) -> JobResult {
    configure_listener(state, node, order, false).await
}

pub(crate) async fn configure_listener(
    state: AppState,
    node: String,
    order: String,
    wait_for_registry: bool,
) -> JobResult {
    let record = db::get_node(&node)
        .await
        .map_err(db_err)?
        .ok_or("node was removed")?;
    let address = private_address(&record).map_err(|e| e.message)?;
    let listener = json!({"hostname": reverb_hostname(&state.domain_suffix), "address": address});
    let mut params = json!({"listener": listener});
    if wait_for_registry {
        params["wait_for_registry"] = json!(true);
    }
    let out =
        operations::send_order(&state, &node, action::WEBSOCKET_LISTENER, params, order).await?;
    let version = wdb::version().await.map_err(db_err)?;
    let bridge_address = out["listener"]["bridge_address"]
        .as_str()
        .map(str::to_owned);
    wdb::record_node(&wdb::NodeRecord {
        node: node.clone(),
        epoch: version.epoch,
        revision: version.revision,
        address: address.to_string(),
        bridge_address: bridge_address.clone(),
        applied_at: Utc::now(),
    })
    .await
    .map_err(db_err)?;
    Ok(
        json!({"revision": version.revision, "nodes": [{"node": node, "revision": version.revision, "addresses": [Some(address.to_string()), bridge_address]}]}),
    )
}

async fn sync(state: Inject<AppState>) -> ApiResult<Response> {
    Ok(accepted(start_sync(&state).await?))
}

async fn start_sync(state: &AppState) -> ApiResult<Operation> {
    let nodes = targets(state).await?;
    let v = wdb::version().await?;
    let input = json!({"epoch": v.epoch, "revision": v.revision, "nodes": nodes, "pending": []});
    Ok(
        operations::start(state, &nodes[0], kind::SYNC, input, |s| async move {
            websocket_apps::sync(&s).await.map_err(registry_error)?;
            let version = wdb::version().await.map_err(db_err)?;
            Ok(json!({"revision": version.revision, "nodes": []}))
        })
        .await?,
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
    use super::*;
    use crate::api::tests::{TestState, call, finished, state};
    use async_nats::jetstream;
    use axum::{body::to_bytes, http::Method};
    use laravel::Application;
    use std::{sync::Arc, time::Duration};

    fn serving() -> Application {
        with_reverb::<true, false>()
    }

    fn serving_with_asleep_dev() -> Application {
        with_reverb::<true, true>()
    }

    fn unhealthy() -> Application {
        with_reverb::<false, false>()
    }

    fn with_reverb<const HEALTHY: bool, const ASLEEP: bool>() -> Application {
        crate::app::testing_with(|s| {
            let agent = crate::bus::fake::Agent::new(|kind, _| {
                Ok(match kind {
                    orbit_proto::rpc::kind::WEBSOCKET_HEALTH => json!(HEALTHY),
                    _ => {
                        json!({"environment":{"status": if ASLEEP { "asleep" } else { "changed" }}})
                    }
                })
            });
            s.bus =
                Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        })
    }

    async fn runtime(seal_key: Option<&str>) {
        db::insert_node("ws", "10.0.0.7", &["websocket".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("ws", "websocket", "active", Utc::now())
            .await
            .unwrap();
        if let Some(key) = seal_key {
            db::record_seal_key("ws", key).await.unwrap();
        }
        crate::presence::test_heartbeat("ws", Utc::now())
            .await
            .unwrap();
    }

    async fn run(s: &TestState, method: Method, uri: &str, body: Option<Value>) -> Value {
        let (status, res) = call(s, method, uri, body).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{res}");
        finished(s, res["data"]["id"].as_str().unwrap()).await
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

    #[laravel::test(app = serving)]
    async fn create_issues_credentials_and_never_shows_the_secret(app: Application) {
        let s = state(&app).await;
        runtime(None).await;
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
        let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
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

    async fn live_registry(
        s: &TestState,
    ) -> Option<(crate::bus::test_nats::Nats, Inject<AppState>)> {
        let Some(server) = crate::bus::test_nats::Nats::start().await else {
            eprintln!("skipped: no nats-server (set NATS_SERVER or put it on the PATH)");
            return None;
        };
        let mut live = (**s).clone();
        live.nats = server.connect().await;
        Some((server, Arc::new(live).into()))
    }

    async fn completed(s: &TestState, response: ApiResult<Response>) -> Value {
        let response = response.unwrap();
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let data: Value = serde_json::from_slice(&bytes).unwrap();
        finished(s, data["data"]["id"].as_str().unwrap()).await
    }

    fn chat() -> Result<Json<CreateBody>, JsonRejection> {
        Ok(Json(CreateBody {
            name: "chat".into(),
        }))
    }

    #[laravel::test(app = crate::app::testing)]
    async fn create_with_failed_kv_write_can_retry_and_sync_purges_orphans(app: Application) {
        let s = state(&app).await;
        let Some((_server, live)) = live_registry(&s).await else {
            return;
        };
        let node_key = orbit_proto::seal::SealKey::generate();
        runtime(Some(&node_key.public())).await;

        let failed = completed(&s, create(live.clone(), chat()).await).await;
        assert_eq!(failed["status"], "failed", "{failed}");
        assert!(
            failed["error"]
                .as_str()
                .unwrap()
                .contains("websocket.registry_write_failed")
        );
        assert!(wdb::get("chat").await.unwrap().is_none());

        let _snapshots = websocket_apps::start(&live).await.unwrap();
        let done = completed(&s, create(live.clone(), chat()).await).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let app = wdb::get("chat").await.unwrap().unwrap();
        let js = jetstream::new(live.nats.clone());
        let kv = js
            .get_key_value(wire::bucket(&live.subject_prefix))
            .await
            .unwrap();
        let sealed = kv.entry(&app.app_id).await.unwrap().unwrap();
        let entries: wire::SealedApps = serde_json::from_slice(&sealed.value).unwrap();
        let plain = node_key.open_sealed(&entries["ws"]).unwrap();
        let published: wire::App = serde_json::from_slice(&plain).unwrap();
        assert!(published == app.registry_entry());

        // Model a publish that reached KV before the Gateway committed its row.
        kv.put("orphaned-app", sealed.value).await.unwrap();
        kv.purge(&app.app_id).await.unwrap();
        let done = completed(&s, sync(live).await).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(
            kv.entry("orphaned-app")
                .await
                .unwrap()
                .unwrap()
                .value
                .is_empty()
        );
        assert!(
            !kv.entry(&app.app_id)
                .await
                .unwrap()
                .unwrap()
                .value
                .is_empty()
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn destroy_with_failed_kv_purge_can_retry_and_remove_credentials(app: Application) {
        let s = state(&app).await;
        let Some((_server, live)) = live_registry(&s).await else {
            return;
        };
        let node_key = orbit_proto::seal::SealKey::generate();
        runtime(Some(&node_key.public())).await;
        let _snapshots = websocket_apps::start(&live).await.unwrap();
        let done = completed(&s, create(live.clone(), chat()).await).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let app = wdb::get("chat").await.unwrap().unwrap();

        let js = jetstream::new(live.nats.clone());
        let bucket = wire::bucket(&live.subject_prefix);
        let kv = js.get_key_value(&bucket).await.unwrap();
        let mut stream = js.get_stream(format!("KV_{bucket}")).await.unwrap();
        let mut config = stream.info().await.unwrap().config.clone();
        config.allow_rollup = false;
        js.create_or_update_stream(config.clone()).await.unwrap();

        let failed = completed(&s, destroy(live.clone(), Path("chat".into())).await).await;
        assert_eq!(failed["status"], "failed", "{failed}");
        assert!(
            failed["error"]
                .as_str()
                .unwrap()
                .contains("websocket.registry_write_failed")
        );
        assert!(wdb::get("chat").await.unwrap().is_some());
        assert!(
            !kv.entry(&app.app_id)
                .await
                .unwrap()
                .unwrap()
                .value
                .is_empty()
        );

        config.allow_rollup = true;
        js.create_or_update_stream(config).await.unwrap();
        let done = completed(&s, destroy(live, Path("chat".into())).await).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(wdb::get("chat").await.unwrap().is_none());
        let purged = kv.entry(&app.app_id).await.unwrap().unwrap();
        assert_eq!(purged.operation, jetstream::kv::Operation::Purge);
        assert!(purged.value.is_empty());
    }

    #[laravel::test(app = serving)]
    async fn in_flight_attachment_serializes_destroy_and_rotate(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        runtime(Some(&agent.seal_key("ws"))).await;
        let v = wdb::version().await.unwrap();
        wdb::record_node(&wdb::NodeRecord {
            node: "ws".into(),
            epoch: v.epoch,
            revision: v.revision,
            address: "10.0.0.7".into(),
            bridge_address: Some("10.253.0.1".into()),
            applied_at: Utc::now(),
        })
        .await
        .unwrap();
        run(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name":"chat"})),
        )
        .await;
        let id = crate::api::instances::tests::instance_on(
            "ws",
            "shop",
            "laravel-app",
            db::instances::status::ACTIVE,
        )
        .await;
        agent.hold_kind(action::INSTANCE_CONNECTION_ENVIRONMENT);
        let (status, attached) = call(
            &s,
            Method::PUT,
            &format!("/api/v1/instances/{id}/websocket-apps/chat"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{attached}");
        assert_eq!(attached["data"]["kind"], "instance.websocket_add");
        agent.wait_for_held_receipt().await;
        assert!(wdb::target(id).await.unwrap().is_none());
        let key = crate::locks::Key::new(crate::locks::ResourceKind::WebsocketApp, "chat");
        assert!(
            s.locks.held(&key),
            "attachment must hold the app until the node answers"
        );

        let destroy = call(&s, Method::DELETE, "/api/v1/websocket-apps/chat", None);
        let rotate = call(&s, Method::POST, "/api/v1/websocket-apps/chat/rotate", None);
        tokio::pin!(destroy, rotate);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut destroy)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut rotate)
                .await
                .is_err()
        );
        s.bus.release_held();

        let ((status, refused), (accepted, rotation)) = tokio::join!(destroy, rotate);
        assert_eq!(status, StatusCode::CONFLICT, "{refused}");
        assert_eq!(refused["error"]["code"], "websocket.app_in_use");
        assert_eq!(accepted, StatusCode::ACCEPTED, "{rotation}");
        let done = finished(&s, rotation["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let app = wdb::target(id).await.unwrap().unwrap();
        assert_eq!(app.credential_generation, 2);
        let instance = db::instances::get(id).await.unwrap().unwrap();
        assert_eq!(instance.environment["REVERB_APP_KEY"], app.key);
        assert_eq!(
            done["result"]["instance_rollout"],
            json!([{"instance_id": id, "changed": true}])
        );
        let runs = agent.runs();
        let rollout = runs
            .iter()
            .find(|r| r.kind == action::INSTANCE_SYNC_ENVIRONMENT)
            .unwrap();
        assert_eq!(rollout.params["instance_id"], id);
        let set = rollout.params["set"].as_array().unwrap();
        assert_eq!(set.len(), crate::operations::attach::REVERB_KEYS.len());
        assert!(
            set.iter()
                .any(|pair| pair["key"] == "REVERB_APP_SECRET"
                    && pair["value"] == app.secret.as_str())
        );
    }

    #[laravel::test(app = unhealthy)]
    async fn rotation_refuses_unhealthy_reverb_before_recording_or_mutating(app: Application) {
        let s = state(&app).await;
        let agent = s.bus.agent().unwrap();
        runtime(Some(&agent.seal_key("ws"))).await;
        run(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name":"chat"})),
        )
        .await;
        let chat = wdb::get("chat").await.unwrap().unwrap();
        let id = crate::api::instances::tests::instance_on(
            "ws",
            "shop",
            "laravel-app",
            db::instances::status::ACTIVE,
        )
        .await;
        wdb::set_target(id, chat.id, Utc::now()).await.unwrap();
        let old_environment = db::instances::get(id).await.unwrap().unwrap().environment;
        let version = wdb::version().await.unwrap();
        let uri = "/api/v1/websocket-apps/chat/rotate";
        let (status, response) = call(&s, Method::POST, uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(response["error"]["code"], "websocket.runtime_unavailable");
        assert_eq!(response["error"]["details"]["reason"], "no_runtime");
        assert_eq!(wdb::version().await.unwrap(), version);
        let same = wdb::get("chat").await.unwrap().unwrap();
        assert_eq!(same.credential_generation, chat.credential_generation);
        assert!(same.secret.as_str() == chat.secret.as_str());
        assert_eq!(same.key, chat.key);
        assert_eq!(
            db::instances::get(id).await.unwrap().unwrap().environment,
            old_environment
        );
        let filter = db::OperationFilter {
            kind: Some(kind::APP_ROTATE),
            ..Default::default()
        };
        let ops = db::list_operations(&filter, 10).await.unwrap();
        assert!(ops.is_empty());
        assert_eq!(
            agent
                .runs()
                .iter()
                .filter(|r| r.kind == orbit_proto::rpc::kind::WEBSOCKET_HEALTH)
                .count(),
            1
        );
    }

    #[laravel::test(app = serving_with_asleep_dev)]
    async fn rotation_updates_stored_keys_and_skips_an_asleep_development_instance(
        app: Application,
    ) {
        let s = state(&app).await;
        runtime(Some(&s.bus.agent().unwrap().seal_key("ws"))).await;
        let done = run(
            &s,
            Method::POST,
            "/api/v1/websocket-apps",
            Some(json!({"name":"chat"})),
        )
        .await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let chat = wdb::get("chat").await.unwrap().unwrap();
        let asleep = crate::api::instances::tests::instance_on(
            "ws",
            "shop",
            "laravel-app",
            db::instances::status::ACTIVE,
        )
        .await;
        db::instances::set_power(asleep, db::instances::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        wdb::set_target(asleep, chat.id, Utc::now()).await.unwrap();

        let done = run(&s, Method::POST, "/api/v1/websocket-apps/chat/rotate", None).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(
            done["result"]["instance_rollout"],
            json!([
                {"instance_id": asleep, "status": "skipped", "changed": false, "reason": "asleep"},
            ])
        );
        let rotated = wdb::get("chat").await.unwrap().unwrap();
        assert_ne!(rotated.key, chat.key);
        assert!(rotated.secret.as_str() != chat.secret.as_str());
        assert_eq!(rotated.credential_generation, 2);
        let stored = db::instances::get(asleep).await.unwrap().unwrap();
        assert_eq!(stored.environment["REVERB_APP_KEY"], rotated.key);
        assert!(stored.environment["REVERB_APP_SECRET"] == rotated.secret.as_str());
        let agent = s.bus.agent().unwrap();
        let runs = agent.runs();
        let staged = runs
            .iter()
            .find(|r| r.kind == action::INSTANCE_SYNC_ENVIRONMENT)
            .unwrap();
        assert_eq!(staged.params["instance_id"], asleep);
        assert_eq!(staged.params["websocket_generation"], 2);
        let new_secret = staged.params["set"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pair| pair["key"] == "REVERB_APP_SECRET")
            .unwrap();
        assert!(new_secret["value"] == rotated.secret.as_str());
        let wake = run(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{asleep}/wake"),
            None,
        )
        .await;
        assert_eq!(wake["status"], "succeeded", "{wake}");
        assert_eq!(wake["result"]["power"], db::instances::power::AWAKE);
        let runs = agent.runs();
        let wake = runs
            .iter()
            .find(|r| r.kind == action::INSTANCE_WAKE)
            .unwrap();
        assert_eq!(wake.params["websocket_env"]["generation"], 2);
        assert!(
            wake.params["websocket_env"]["values"]["REVERB_APP_SECRET"] == rotated.secret.as_str()
        );
        crate::api::tests::assert_operations_hold_none_of(&[
            rotated.secret.as_str(),
            chat.secret.as_str(),
        ])
        .await;

        let (status, _) = call(&s, Method::DELETE, "/api/v1/websocket-apps/chat", None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        wdb::delete_target(asleep, chat.id).await.unwrap();
        let done = run(&s, Method::DELETE, "/api/v1/websocket-apps/chat", None).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(wdb::get("chat").await.unwrap().is_none());
    }
}
