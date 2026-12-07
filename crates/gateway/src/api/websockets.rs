//! WebSocket app routes: create, list, show and destroy Reverb apps.
//!
//! Fields, rules and refusal codes follow Orbit's StoreWebSocketAppRequest, WebSocketAppIssuer
//! and WebSocketRegistry. Each change advances the registry revision; the Operation sends the
//! whole registry snapshot to every node with the websocket role (`websocket.registry_apply`),
//! where the agent publishes it to Reverb's registry endpoint, tells Reverb to pull it, and
//! checks over Pusher's HTTP API that Reverb serves or dropped the app. Orbit's Reverb pulls
//! the snapshot from the Gateway and reports back; this Gateway has no HTTPS endpoint nodes can
//! reach, so the node's Caddy serves the snapshot to Reverb instead.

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

use super::{ApiError, ApiResult, accepted, data, decode_cursor, encode_cursor, page, page_limit};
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

/// The online nodes with an active websocket role: the Reverb runtimes.
async fn runtimes() -> ApiResult<Vec<String>> {
    let mut nodes = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let batch = db::list_nodes(after.as_deref(), 200).await?;
        let Some(last) = batch.last() else { break };
        after = Some(last.name.clone());
        nodes.extend(
            batch
                .into_iter()
                .filter(|n| {
                    is_online(n.last_seen, Utc::now())
                        && n.roles
                            .iter()
                            .any(|r| r.role == "websocket" && r.status == "active")
                })
                .map(|n| n.name),
        );
    }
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
    let first = nodes[0].clone();
    let op = operations::start(&state, &first, kind::APP_CREATE, input, move |s| {
        apply(s, nodes, check)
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
    let first = nodes[0].clone();
    let op = operations::start(&state, &first, kind::APP_DESTROY, input, move |s| {
        apply(s, nodes, check)
    })
    .await?;
    Ok(accepted(op))
}

/// Sends the current registry to every runtime; each checks that Reverb serves the change.
async fn apply(state: AppState, nodes: Vec<String>, check: Value) -> JobResult {
    let snapshot = wdb::snapshot().await.map_err(|err| {
        tracing::error!(%err, "read websocket registry");
        "database error".to_string()
    })?;
    let revision = snapshot["revision"].clone();
    let mut applied = Vec::new();
    for node in nodes {
        let params = json!({"snapshot": snapshot, "check": check});
        let out = operations::send_action(&state, &node, action::WEBSOCKET_REGISTRY_APPLY, params)
            .await
            .map_err(|e| format!("node {node}: {e}"))?;
        applied.push(json!({"node": node, "result": out}));
    }
    Ok(json!({"revision": revision, "nodes": applied}))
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
        db::insert_node("ws", "h", &["websocket".into()], Utc::now())
            .await
            .unwrap();
        db::set_role("ws", "websocket", "active", Utc::now())
            .await
            .unwrap();
        db::record_heartbeat("ws", "0.1.0", Utc::now())
            .await
            .unwrap();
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
}
