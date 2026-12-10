//! Conn Server environment registration and held bearer sessions.
//!
//! - `POST /conn/environments` (`conn:environment:register`): a host Node registers its own Conn Server
//!   (`environment_id`, `label`, `url`, and an `"Orbit Gateway"` admin session).
//! - `DELETE /conn/environments/{environment}` (`conn:environment:unregister`): unregisters a host Node's Conn Server,
//!   revoking its held sessions and logging out the Gateway's admin session. When the server does not confirm a
//!   revocation, the record and the unrevoked sessions stay (`502 conn.revoke_failed`) and a repeat finishes it.
//! - `GET /conn/environments/{environment}/session` (`conn:environment:session`): reads or mints the calling node's
//!   held bearer session for either an Instance's Conn Server or a host Node's Conn Server. The caller needs a direct
//!   access grant to the serving node (or is the serving node itself).

use std::net::SocketAddr;

use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, rejection::JsonRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, ApiResult, accepted, data};
use crate::{
    AppState,
    access::{self, Caller},
    db::{self, conn as cdb, instances as idb},
    operations::{self, conn as ops},
};

pub fn routes(route: &mut super::Api<'_>) {
    route.post("conn:environment:register", "/conn/environments", register);
    route.http_only("conn:environment:register");
    route.delete(
        "conn:environment:unregister",
        "/conn/environments/{environment}",
        unregister,
    );
    route.http_only("conn:environment:unregister");
    route.get(
        "conn:environment:session",
        "/conn/environments/{environment}/session",
        session,
    );
    route.http_only("conn:environment:session");
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RegisterBody {
    environment_id: String,
    label: String,
    url: String,
    admin_session: String,
    #[serde(default)]
    is_primary_agent: Option<bool>,
}

fn normalize_host_url(raw: &str, node: &db::Node) -> Result<String, ApiError> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| ApiError::validation("url", "url must be a valid http(s) URL."))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(ApiError::validation(
            "url",
            "url must use the http or https scheme.",
        ));
    }
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(ApiError::validation(
            "url",
            "url must not include credentials, query parameters, or a fragment.",
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| ApiError::validation("url", "url must include a host."))?;
    let host_matches = host.eq_ignore_ascii_case(&node.host)
        || node
            .wireguard_ip
            .as_deref()
            .is_some_and(|ip| host.eq_ignore_ascii_case(ip));
    if !host_matches {
        return Err(ApiError::validation(
            "url",
            format!(
                "url host [{host}] must match node [{}]'s registered WireGuard or host address.",
                node.name
            ),
        ));
    }
    Ok(trimmed.to_owned())
}

async fn register(
    Extension(caller): Extension<Caller>,
    body: Result<Json<RegisterBody>, JsonRejection>,
) -> ApiResult {
    let Json(body) = body?;
    let environment_id = body.environment_id.trim();
    if environment_id.is_empty() || environment_id.len() > 128 {
        return Err(ApiError::validation(
            "environment_id",
            "environment_id must be a non-empty string up to 128 characters.",
        ));
    }
    let label = body.label.trim();
    if label.is_empty() || label.len() > 128 {
        return Err(ApiError::validation(
            "label",
            "label must be a non-empty string up to 128 characters.",
        ));
    }
    let admin_session = body.admin_session.trim();
    if admin_session.is_empty() {
        return Err(ApiError::validation(
            "admin_session",
            "admin_session is required.",
        ));
    }
    let node = db::get_node(&caller.node).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Calling node is not registered.",
        )
    })?;
    let url = normalize_host_url(&body.url, &node)?;

    // Reject an environment_id already registered to an Instance or another Node before contacting the host.
    if cdb::by_environment(environment_id).await?.is_some() {
        return Err(ApiError::conflict(
            "conn.environment_conflict",
            format!("Conn environment {environment_id} belongs to an Instance."),
        ));
    }
    if let Some(existing) = cdb::node_env_by_environment(environment_id).await?
        && existing.node != caller.node
    {
        return Err(ApiError::conflict(
            "conn.environment_conflict",
            format!(
                "Conn environment {environment_id} is already registered to node {}.",
                existing.node
            ),
        ));
    }

    let verified = ops::verify_host_registration(&url, environment_id, admin_session)
        .await
        .map_err(|err| {
            let (status, code) = match err.code() {
                "conn.environment_mismatch" => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "conn.environment_mismatch",
                ),
                "conn.admin_session_invalid" => (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "conn.admin_session_invalid",
                ),
                "conn.host_invalid" => (StatusCode::UNPROCESSABLE_ENTITY, "conn.host_invalid"),
                _ => (StatusCode::BAD_GATEWAY, "conn.host_unreachable"),
            };
            ApiError::new(status, code, err.message().to_owned())
        })?;

    let saved = super::transaction(async || {
        if cdb::by_environment(environment_id).await?.is_some() {
            return Err(ApiError::conflict(
                "conn.environment_conflict",
                format!("Conn environment {environment_id} belongs to an Instance."),
            ));
        }
        if let Some(existing) = cdb::node_env_by_environment(environment_id).await?
            && existing.node != caller.node
        {
            return Err(ApiError::conflict(
                "conn.environment_conflict",
                format!(
                    "Conn environment {environment_id} is already registered to node {}.",
                    existing.node
                ),
            ));
        }
        Ok(cdb::upsert_node_env(
            &caller.node,
            environment_id,
            label,
            &url,
            admin_session,
            verified.admin_session_expires_at.as_deref(),
            body.is_primary_agent,
            Utc::now(),
        )
        .await?)
    })
    .await?;

    ops::revoke_prior_gateway_sessions(
        &saved.url,
        &saved.admin_session,
        &verified.prior_gateway_session_ids,
    )
    .await;

    Ok(data(json!({
        "node": saved.node,
        "environment_id": saved.environment_id,
        "label": saved.label,
        "url": saved.url,
        "is_primary_agent": saved.is_primary_agent,
        "admin_session_expires_at": saved.admin_session_expires_at,
    })))
}

async fn unregister(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path(environment): Path<String>,
) -> ApiResult {
    if cdb::by_environment(&environment).await?.is_some() {
        return Err(ApiError::conflict(
            "conn.environment_is_instance",
            "Instance Conn environments are removed by destroying the Instance.",
        ));
    }
    let Some(env) = cdb::node_env_by_environment(&environment).await? else {
        return Ok(data(json!({ "removed": false })));
    };
    let allowed =
        caller.node == env.node || access::has_gateway_authority(&state, &caller.node).await?;
    if !allowed {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
        )
        .with_details(json!({
            "consumer_node": {"name": caller.node},
            "serving_node": {"name": env.node},
        })));
    }
    let marked = super::transaction(async || {
        cdb::mark_all_node_sessions_revoking(&env.node, Utc::now()).await?;
        Ok(cdb::all_node_sessions_for_serving(&env.node).await?)
    })
    .await?;
    // An issue in flight settles before its session is revoked: each consumer's session lock is held until the end.
    let _session_claims = state
        .locks
        .claim(
            marked
                .iter()
                .map(|row| ops::node_session_key(&env.node, &row.consumer)),
            None,
        )
        .await
        .expect("an untimed node session claim waits until free");
    let rows = cdb::all_node_sessions_for_serving(&env.node).await?;
    // The record holds the only way to revoke these sessions. It stays, with every session the server has not
    // confirmed gone, until a repeat of this request finishes the revocation.
    if let Err(error) = ops::revoke_node_sessions_locked(&env, &rows).await {
        tracing::warn!(node = %env.node, %error, "conn: revoking held sessions before unregistering failed");
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "conn.revoke_failed",
            "Revoking the held Conn sessions failed. Repeat the request to finish revocation.",
        ));
    }
    let removed = super::transaction(async || {
        // Deleting the record deletes its session rows. A session issued since the revocation is still live.
        if !cdb::all_node_sessions_for_serving(&env.node)
            .await?
            .is_empty()
        {
            return Err(ApiError::conflict(
                "conn.session_pending",
                "A Conn session was issued during the unregistration. Repeat the request.",
            ));
        }
        Ok(cdb::delete_node_env(&env.node).await?)
    })
    .await?;
    ops::logout_host_admin_session(&env.url, &env.admin_session).await;
    Ok(data(json!({ "removed": removed })))
}

fn no_store_session_response(environment_id: &str, url: &str, token: &str) -> Response {
    let mut response = data(json!({
        "environment_id": environment_id,
        "url": url,
        "token_type": "Bearer",
        "access_token": token,
        "expires_at": null,
    }))
    .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn session(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(environment): Path<String>,
) -> ApiResult<Response> {
    if let Some(instance_env) = cdb::by_environment(&environment).await? {
        return instance_session(&state, caller, peer, environment, instance_env.node).await;
    }
    if let Some(node_env) = cdb::node_env_by_environment(&environment).await? {
        return node_session(&state, caller, peer, environment, node_env.node).await;
    }
    Err(ApiError::not_found(format!(
        "Conn environment {environment} not found"
    )))
}

async fn node_session(
    state: &AppState,
    caller: Caller,
    peer: SocketAddr,
    environment: String,
    serving: String,
) -> ApiResult<Response> {
    let consumer = &caller.node;
    let _edge_claim = state
        .locks
        .claim([ops::node_session_key(&serving, consumer)], None)
        .await
        .expect("an untimed node session claim waits until free");
    let step = {
        let access_keys =
            [consumer.as_str(), serving.as_str()].map(crate::locks::Locks::node_access_key);
        let _claim = state.locks.try_claim(access_keys).map_err(|_| {
            ApiError::conflict(
                "conn.session_pending",
                "Node access is changing. Read again.",
            )
        })?;
        super::transaction(async || {
            let env = cdb::node_env_by_environment(&environment)
                .await?
                .ok_or_else(|| {
                    ApiError::not_found(format!("Conn environment {environment} not found"))
                })?;
            if env.node != serving
                || access::wireguard_caller(peer.ip()).await?.as_ref() != Some(&caller)
                || db::node_removal::claimed(consumer).await?
                || db::node_removal::claimed(&env.node).await?
                || !access::allows(consumer, &env.node).await?
            {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "node_access.required",
                    "Node access is required.",
                )
                .with_details(json!({
                    "consumer_node": {"name": consumer},
                    "serving_node": {"name": env.node},
                })));
            }
            if let Some(held) = cdb::open_node_held(&env.node, consumer).await? {
                if held.status == cdb::status::HELD
                    && let Some(token) = held.token
                {
                    return Ok(NodeSessionStep::Held {
                        environment_id: env.environment_id,
                        url: env.url,
                        token,
                    });
                }
                // Interrupted earlier issue: mark revoking and replace below.
                cdb::mark_node_held_revoking(held.id, Utc::now()).await?;
            }
            let label = ops::node_held_label(consumer);
            let held_id = cdb::insert_node_issuing(&env.node, consumer, &label, Utc::now()).await?;
            Ok(NodeSessionStep::Issue {
                env,
                held_id,
                label,
            })
        })
        .await?
    };

    match step {
        NodeSessionStep::Held {
            environment_id,
            url,
            token,
        } => Ok(no_store_session_response(&environment_id, &url, &token)),
        NodeSessionStep::Issue {
            env,
            held_id,
            label,
        } => {
            // Drain any previously failed holds for this consumer before minting a new one.
            let stale: Vec<cdb::NodeHeld> = cdb::revoking_node_sessions(consumer, &env.node)
                .await?
                .into_iter()
                .filter(|r| r.id != held_id)
                .collect();
            if !stale.is_empty() {
                let _ = ops::revoke_node_sessions_locked(&env, &stale).await;
            }
            match ops::issue_host_held_session(&env, &label).await {
                Ok((session_id, token)) => {
                    let stored =
                        cdb::set_node_held(held_id, session_id.as_deref(), &token, Utc::now())
                            .await?;
                    if !stored {
                        let revoking = cdb::revoking_node_sessions(consumer, &env.node).await?;
                        let _ = ops::revoke_node_sessions_locked(&env, &revoking).await;
                        return Err(ApiError::new(
                            StatusCode::FORBIDDEN,
                            "node_access.required",
                            "Node access is required.",
                        )
                        .with_details(json!({
                            "consumer_node": {"name": consumer},
                            "serving_node": {"name": env.node},
                        })));
                    }
                    Ok(no_store_session_response(
                        &env.environment_id,
                        &env.url,
                        &token,
                    ))
                }
                Err(err) => {
                    cdb::mark_node_held_revoking(held_id, Utc::now()).await?;
                    let revoking = cdb::revoking_node_sessions(consumer, &env.node).await?;
                    let _ = ops::revoke_node_sessions_locked(&env, &revoking).await;
                    let (status, code) = match err.code() {
                        "conn.environment_unavailable" => {
                            (StatusCode::CONFLICT, "conn.environment_unavailable")
                        }
                        "conn.admin_session_expired" => {
                            (StatusCode::CONFLICT, "conn.admin_session_expired")
                        }
                        _ => (StatusCode::BAD_GATEWAY, "conn.session_failed"),
                    };
                    Err(ApiError::new(status, code, err.message().to_owned()))
                }
            }
        }
    }
}

enum NodeSessionStep {
    Held {
        environment_id: String,
        url: String,
        token: String,
    },
    Issue {
        env: cdb::NodeEnvironment,
        held_id: i64,
        label: String,
    },
}

async fn instance_session(
    state: &AppState,
    caller: Caller,
    peer: SocketAddr,
    environment: String,
    serving: String,
) -> ApiResult<Response> {
    let consumer = &caller.node;
    let access_keys =
        [consumer.as_str(), serving.as_str()].map(crate::locks::Locks::node_access_key);
    let _claim = state.locks.try_claim(access_keys).map_err(|_| {
        ApiError::conflict(
            "conn.session_pending",
            "Node access is changing. Read again.",
        )
    })?;
    let started = super::transaction(async || {
        let env = cdb::by_environment(&environment).await?.ok_or_else(|| {
            ApiError::not_found(format!("Conn environment {environment} not found"))
        })?;
        // A grant removed after middleware admission must not issue or return a token.
        if env.node != serving
            || access::wireguard_caller(peer.ip()).await?.as_ref() != Some(&caller)
            || db::node_removal::claimed(consumer).await?
            || db::node_removal::claimed(&env.node).await?
            || !access::allows(consumer, &env.node).await?
        {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "node_access.required",
                "Node access is required.",
            )
            .with_details(json!({
                "consumer_node": {"name": consumer},
                "serving_node": {"name": env.node},
            })));
        }
        let i = idb::get(env.instance_id).await?.ok_or_else(|| {
            ApiError::not_found(format!("Conn environment {environment} not found"))
        })?;
        if i.status != idb::status::ACTIVE {
            return Err(ApiError::conflict(
                "conn.environment_unavailable",
                format!("instance {} is {}", i.id, i.status),
            ));
        }
        if state.locks.held_by(
            &operations::instances::instance_key(i.id),
            &[operations::transfer::TRANSFER],
        ) {
            return Err(ApiError::conflict(
                "conn.environment_unavailable",
                format!("instance {} is transferring", i.id),
            ));
        }
        if let Some(held) = cdb::open(i.id, consumer).await? {
            if held.status == cdb::status::HELD {
                return Ok(Answer::Held(env, held));
            }
            if let Some(op) = cdb::hold_operation(held.id).await? {
                return Ok(Answer::Running(op));
            }
            // A restart can leave an interrupted Operation recorded before it releases the row.
            cdb::mark_held_revoking(held.id, Utc::now()).await?;
        }
        let held = cdb::insert_issuing(i.id, consumer, &ops::subject(), Utc::now()).await?;
        let input = json!({
            "held_id": held, "instance_id": i.id, "consumer": consumer,
            "consumer_identity": caller.idempotency_scope,
        });
        let op = operations::record(&i.node, ops::HOLD, input).await?;
        Ok(Answer::Started(op, held))
    })
    .await?;
    match started {
        Answer::Held(env, held) => {
            let token = held
                .token
                .ok_or_else(|| ApiError::conflict("conn.session_pending", "read again"))?;
            let env_id = env.environment_id.as_deref().unwrap_or(&environment);
            Ok(no_store_session_response(env_id, &env.url, &token))
        }
        Answer::Running(id) => {
            let id = id
                .parse()
                .map_err(|_| ApiError::conflict("conn.session_pending", "read again"))?;
            let op = db::get_operation(id)
                .await?
                .ok_or_else(|| ApiError::conflict("conn.session_pending", "read again"))?;
            Ok(accepted(op))
        }
        Answer::Started(op, held) => {
            operations::run(state, op.clone(), move |s| ops::hold(s, held));
            Ok(accepted(op))
        }
    }
}

enum Answer {
    Held(cdb::Environment, cdb::Held),
    Running(String),
    Started(db::Operation, i64),
}
