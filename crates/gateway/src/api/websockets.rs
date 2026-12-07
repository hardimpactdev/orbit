//! WebSocket app routes: create, list, show and destroy Reverb apps.
//!
//! Fields, rules and refusal codes follow Orbit's StoreWebSocketAppRequest, WebSocketAppIssuer
//! and WebSocketRegistry. Each change advances the registry revision; the Operation sends the
//! whole registry snapshot to every node with the websocket role at once
//! (`websocket.registry_apply`), where the agent publishes it to Reverb's registry endpoint,
//! tells Reverb to pull it, and checks over Pusher's HTTP API that Reverb serves or dropped the
//! app. Each node that applied it is recorded with its revision and Reverb's listener for
//! Instances (`reverb.<suffix>:8443`). A node that already holds a later revision refuses it,
//! and the Operation fails `websocket.registry_superseded`. Orbit's Reverb pulls the snapshot
//! from the Gateway and reports back; this Gateway has no HTTPS endpoint nodes can reach, so the
//! node's Caddy serves the snapshot to Reverb instead.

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
    db::{
        self,
        websockets::{self as wdb, App, CreateRefused},
    },
    operations::{self, JobResult, is_online},
    secret,
};

/// Operation kinds.
pub mod kind {
    pub const APP_CREATE: &str = "websocket.app_create";
    pub const APP_DESTROY: &str = "websocket.app_destroy";
    pub const APP_ROTATE: &str = "websocket.app_rotate";
}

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
}

/// The registry's epoch and revision, and the revision each websocket node applied.
async fn registry() -> ApiResult {
    let version = wdb::version().await?;
    let nodes = wdb::node_records().await?;
    Ok(data(json!({
        "epoch": version.epoch,
        "revision": version.revision,
        "nodes": nodes,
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

/// The online nodes with an active websocket role: the Reverb runtimes.
async fn runtimes() -> ApiResult<Vec<Runtime>> {
    let mut nodes = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let batch = db::list_nodes(after.as_deref(), 200).await?;
        let Some(last) = batch.last() else { break };
        after = Some(last.name.clone());
        nodes.extend(batch.into_iter().filter(|n| {
            is_online(n.last_seen, Utc::now())
                && n.roles
                    .iter()
                    .any(|r| r.role == "websocket" && r.status == "active")
        }));
    }
    let nodes = nodes
        .iter()
        .map(|n| {
            Ok(Runtime {
                node: n.name.clone(),
                address: private_address(n)?,
            })
        })
        .collect::<ApiResult<Vec<_>>>()?;
    if nodes.is_empty() {
        return Err(ApiError::conflict(
            "websocket.runtime_unavailable",
            "no online node has an active websocket role",
        ));
    }
    Ok(nodes)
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
            "name must be 1 to 63 lowercase letters or digits, words joined by single hyphens",
        ));
    }
    if body.name == GATEWAY_APP {
        return Err(ApiError::validation("name gateway is reserved"));
    }
    let nodes = runtimes().await?;
    let app_id = secret::random(IDENTIFIER_LENGTH).map_err(internal)?;
    let key = secret::random(IDENTIFIER_LENGTH).map_err(internal)?;
    let secret = secret::random(SECRET_LENGTH).map_err(internal)?;
    let version = wdb::create(&body.name, &app_id, &key, &secret, Utc::now())
        .await?
        .map_err(|refused| match refused {
            CreateRefused::NameTaken => {
                ApiError::validation(format!("name {} is already taken", body.name))
            }
            CreateRefused::Limit => ApiError::conflict(
                "websocket.app_limit",
                format!(
                    "the Gateway already holds {} websocket apps",
                    wdb::APP_LIMIT
                ),
            ),
        })?;
    let input = json!({"name": body.name, "app_id": app_id, "revision": version.revision});
    let check = json!({"app_id": app_id, "key": key, "secret": secret, "present": true});
    let first = nodes[0].node.clone();
    let hostname = reverb_hostname(&state.domain_suffix);
    let op = operations::start(&state, &first, kind::APP_CREATE, input, move |s| {
        apply(s, nodes, check, hostname)
    })
    .await?;
    Ok(accepted(op))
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
    let nodes = runtimes().await?;
    let version = wdb::delete(&name)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("websocket app {name} not found")))?;
    let input = json!({"name": name, "app_id": app.app_id, "revision": version.revision});
    let check = json!({"app_id": app.app_id, "key": app.key, "secret": app.secret.as_str(), "present": false});
    let first = nodes[0].node.clone();
    let hostname = reverb_hostname(&state.domain_suffix);
    let op = operations::start(&state, &first, kind::APP_DESTROY, input, move |s| {
        apply(s, nodes, check, hostname)
    })
    .await?;
    Ok(accepted(op))
}

/// Orbit's `websocket:app:rotate` (`ChangeWebSocketRegistryAction` for `rotate`): the Gateway issues a new secret,
/// stores it with the next credential generation, writes the new keys into the stored environment of each attached
/// Instance (they reach `.env` with the next environment sync, as in Orbit) and advances the revision. The Operation
/// then sends `websocket.app_rotate` to every runtime at once; each checks that Reverb takes the new secret and refuses
/// the previous one.
async fn rotate(state: Inject<AppState>, Path(name): Path<String>) -> ApiResult<Response> {
    let app = find(&name).await?;
    if app.name == GATEWAY_APP {
        return Err(ApiError::conflict(
            "websocket.app_reserved",
            "the gateway app is reserved",
        ));
    }
    let nodes = runtimes().await?;
    let secret = secret::random(SECRET_LENGTH).map_err(internal)?;
    let mut next = app.clone();
    next.secret = db::encrypt(secret.clone()).await?;
    let values = crate::operations::attach::reverb_values(&next, &state.domain_suffix);
    let rotated = wdb::rotate(app.id, &secret, &values)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("websocket app {name} not found")))?;
    let input = json!({
        "name": name, "app_id": app.app_id, "revision": rotated.version.revision,
        "credential_generation": rotated.credential_generation, "instance_ids": rotated.instance_ids,
    });
    let check = json!({
        "app_id": app.app_id, "key": app.key, "secret": secret, "previous_secret": app.secret.as_str(),
    });
    let first = nodes[0].node.clone();
    let op = operations::start(&state, &first, kind::APP_ROTATE, input, move |s| {
        rotate_job(s, nodes, check)
    })
    .await?;
    Ok(accepted(op))
}

/// Sends `websocket.app_rotate` with the current registry to every runtime at once. A node that took it holds the new
/// revision, so its record follows.
async fn rotate_job(state: AppState, nodes: Vec<Runtime>, check: Value) -> JobResult {
    let snapshot = wdb::snapshot().await.map_err(|err| {
        tracing::error!(%err, "read websocket registry");
        "database error".to_string()
    })?;
    let revision = snapshot["revision"].clone();
    let sends = nodes.iter().map(|runtime| {
        let params = json!({"snapshot": snapshot, "check": check});
        let state = state.clone();
        async move {
            let out = operations::send_action(
                &state,
                &runtime.node,
                action::WEBSOCKET_APP_ROTATE,
                params,
            )
            .await;
            (runtime, out)
        }
    });
    let db_err = |err: laravel::Error| {
        tracing::error!(%err, "record websocket node");
        "database error".to_string()
    };
    let records = wdb::node_records().await.map_err(db_err)?;
    let mut rotated = Vec::new();
    let mut failed = Vec::new();
    for (runtime, out) in futures::future::join_all(sends).await {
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
    if failed.is_empty() {
        Ok(json!({"revision": revision, "nodes": rotated}))
    } else {
        Err(failure(&failed))
    }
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

/// Applies the current registry on `node`, a node that just took the websocket role (`node:role:relocate`), checked
/// against the first app. Nothing to apply without an app.
pub(crate) async fn apply_on(state: AppState, node: String) -> JobResult {
    let db_error = |err: laravel::Error| {
        tracing::error!(%err, "read websocket apps");
        "database error".to_string()
    };
    let Some(app) = wdb::list(None, 1)
        .await
        .map_err(db_error)?
        .into_iter()
        .next()
    else {
        return Ok(json!({"revision": null, "nodes": []}));
    };
    let n = db::get_node(&node)
        .await
        .map_err(db_error)?
        .ok_or_else(|| format!("node {node} not found"))?;
    let address = private_address(&n).map_err(|e| e.text())?;
    let check = json!({"app_id": app.app_id, "key": app.key, "secret": app.secret.as_str(), "present": true});
    let hostname = reverb_hostname(&state.domain_suffix);
    apply(state, vec![Runtime { node, address }], check, hostname).await
}

/// Sends the current registry to every runtime at once; each checks that Reverb serves the change. Records each node
/// that applied it. Fails when any node did not, with `websocket.registry_superseded` when a node holds a later one.
async fn apply(state: AppState, nodes: Vec<Runtime>, check: Value, hostname: String) -> JobResult {
    let snapshot = wdb::snapshot().await.map_err(|err| {
        tracing::error!(%err, "read websocket registry");
        "database error".to_string()
    })?;
    let revision = snapshot["revision"].clone();
    let sends = nodes.iter().map(|runtime| {
        let params = json!({"snapshot": snapshot, "check": check,
            "listener": {"hostname": hostname, "address": runtime.address.to_string()}});
        let state = state.clone();
        async move {
            let out = operations::send_action(
                &state,
                &runtime.node,
                action::WEBSOCKET_REGISTRY_APPLY,
                params,
            )
            .await;
            (runtime, node_outcome(runtime, out))
        }
    });
    let mut applied = Vec::new();
    let mut failed = Vec::new();
    for (runtime, outcome) in futures::future::join_all(sends).await {
        match outcome {
            Ok(record) => {
                wdb::record_node(&record).await.map_err(|err| {
                    tracing::error!(%err, "record websocket node");
                    "database error".to_string()
                })?;
                applied.push(json!({"node": record.node, "revision": record.revision,
                    "addresses": [record.address, record.bridge_address]}));
            }
            Err(e) => failed.push((runtime.node.clone(), e)),
        }
    }
    if failed.is_empty() {
        return Ok(json!({"revision": revision, "nodes": applied}));
    }
    Err(failure(&failed))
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
    use crate::api::tests::{call, state};

    async fn runtime() {
        db::insert_node("ws", "10.0.0.7", &["websocket".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("ws", "websocket", "active", Utc::now())
            .await
            .unwrap();
        db::test_heartbeat("ws", Utc::now()).await.unwrap();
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
