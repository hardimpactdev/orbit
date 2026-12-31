//! Conn Server environment registration and held bearer sessions.
//!
//! - `POST /conn/environments` (`conn:environment:register`): a host Node registers its own Conn Server
//!   (`environment_id`, `label`, `url`, and an `"Orbit Hub"` admin session).
//! - `DELETE /conn/environments/{environment}` (`conn:environment:unregister`): unregisters a host Node's Conn Server,
//!   revoking its held sessions and logging out the Hub's admin session. When the server does not confirm a
//!   revocation, the record and the unrevoked sessions stay (`502 conn.revoke_failed`) and a repeat finishes it.
//! - `GET /conn/environments/{environment}/session` (`conn:environment:session`): reads or mints the calling node's
//!   held bearer session for either an Instance's Conn Server or a host Node's Conn Server. The caller needs a direct
//!   access grant to the serving node (or is the serving node itself). A host Node's session is issued during the
//!   request by that node's Orbit Agent (`conn.host_session_issue`), never over the server's pairing API.
//! - `/conn/environments/{environment}/thread-filings`: the environment's General-thread filings
//!   ([`super::conn_thread_filings`]). Unregistering a host Node's Conn Server drops its filings.

use std::net::SocketAddr;

use axum::{
    Extension,
    extract::{ConnectInfo, Path},
    http::StatusCode,
    response::Response,
};
use chrono::Utc;
use laravel::container::Inject;
use orbit_hub_shared_operations::{
    HeldSession, NODE_ACCESS_REQUIRED, NOT_FOUND, TokenType,
    conn_environment_session::{
        self as session_op, ADMIN_SESSION_EXPIRED, ENVIRONMENT_UNAVAILABLE, SESSION_FAILED,
        SESSION_PENDING,
    },
};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, ApiResult, data, defined_answer};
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
    route.defined(&session_op::OPERATION, session);
    // The answer carries a bearer token no transcript may hold.
    route.http_only(session_op::OPERATION.name);
    super::conn_thread_filings::routes(route);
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
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    crate::api::SecretJson(body): crate::api::SecretJson<RegisterBody>,
) -> ApiResult {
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
    // Any peer may register its own Conn Server, but the primary agent is a fleet-wide choice: making a server the
    // primary agent takes the role from every other node.
    let current = cdb::node_env(&caller.node).await?;
    if body.is_primary_agent == Some(true)
        && !current.as_ref().is_some_and(|env| env.is_primary_agent)
    {
        require_hub_authority(
            &state,
            &caller.node,
            "Making a Conn Server the primary agent",
        )
        .await?;
    }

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

    // A new environment_id replaces the server and every session held on the old one. Grant changes, identity
    // revocation and unregistration of this node wait, and so do new sessions on it.
    let _access_claim = state.locks.claim_revoking([caller.node.as_str()]).await?;
    let replaced = match cdb::node_env(&caller.node).await? {
        Some(old) if old.environment_id != environment_id => Some(old),
        _ => None,
    };
    if let Some(old) = &replaced {
        revoke_all_node_sessions(&state, old).await.map_err(|error| {
            tracing::warn!(node = %old.node, %error, "conn: revoking the replaced server's held sessions failed");
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "conn.revoke_failed",
                "Revoking the sessions held on the replaced Conn Server failed. Repeat the request, or unregister \
                 the old environment with force (Hub authority) when that server is gone.",
            )
        })?;
    }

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
        let saved = cdb::upsert_node_env(
            &caller.node,
            environment_id,
            label,
            &url,
            admin_session,
            verified.admin_session_expires_at.as_deref(),
            body.is_primary_agent,
            Utc::now(),
        )
        .await?;
        db::annotations::node_registered(saved.node.clone()).await;
        Ok(saved)
    })
    .await?;

    state.catalog_ready.host(&saved.node);
    if let Some(old) = &replaced {
        ops::logout_host_admin_session(&old.url, &old.admin_session).await;
    }
    ops::revoke_prior_hub_sessions(
        &saved.url,
        &saved.admin_session,
        &verified.prior_hub_session_ids,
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

/// What an unregistration asks for: `force` (Hub authority only) drops the record and its held sessions without
/// contacting the server, for a Conn Server that is gone.
fn unregister_force(body: &[u8]) -> Result<bool, ApiError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(false);
    }
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|e| ApiError::validation("body", e.to_string()))?;
    let Some(fields) = value.as_object() else {
        return Err(ApiError::validation("body", "must be a JSON object"));
    };
    if fields.keys().any(|key| key != "force") {
        return Err(ApiError::validation("body", "only force is supported"));
    }
    match fields.get("force") {
        None => Ok(false),
        Some(serde_json::Value::Bool(force)) => Ok(*force),
        Some(_) => Err(ApiError::validation("force", "must be true or false")),
    }
}

fn access_required(consumer: &str, serving: &str) -> ApiError {
    ApiError::refusal(&NODE_ACCESS_REQUIRED, "Node access is required.").with_details(json!({
        "consumer_node": {"name": consumer},
        "serving_node": {"name": serving},
    }))
}

async fn require_hub_authority(state: &AppState, caller: &str, what: &str) -> ApiResult<()> {
    if access::has_hub_authority(state, caller).await? {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        "node_access.required",
        format!("{what} requires Hub authority."),
    )
    .with_details(json!({"consumer_node": {"name": caller}})))
}

/// Marks every session held on `env`'s server `revoking` and revokes them on the server, holding each consumer's
/// session lock so an issue in flight settles first. Rows the server did not confirm gone stay for a repeat.
async fn revoke_all_node_sessions(
    state: &AppState,
    env: &cdb::NodeEnvironment,
) -> Result<(), String> {
    let marked = db::transaction(async |_| {
        cdb::mark_all_node_sessions_revoking(&env.node, Utc::now()).await?;
        cdb::all_node_sessions_for_serving(&env.node).await
    })
    .await
    .map_err(|error| error.to_string())?;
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
    let rows = cdb::all_node_sessions_for_serving(&env.node)
        .await
        .map_err(|error| error.to_string())?;
    ops::revoke_node_sessions_locked(env, &rows).await
}

async fn unregister(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    Path(environment): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult {
    let force = unregister_force(&body)?;
    if cdb::by_environment(&environment).await?.is_some() {
        return Err(ApiError::conflict(
            "conn.environment_is_instance",
            "Instance Conn environments are removed by destroying the Instance.",
        ));
    }
    let Some(env) = cdb::node_env_by_environment(&environment).await? else {
        return Ok(data(json!({ "removed": false })));
    };
    let admin = access::has_hub_authority(&state, &caller.node).await?;
    if !(caller.node == env.node || admin) {
        return Err(access_required(&caller.node, &env.node));
    }
    if force && !admin {
        require_hub_authority(&state, &caller.node, "Forcing an unregistration").await?;
    }
    // A registration replacing this server, grant changes and identity revocation of the node wait for this one.
    let _access_claim = state.locks.claim_revoking([env.node.as_str()]).await?;
    let Some(env) = cdb::node_env_by_environment(&environment).await? else {
        return Ok(data(json!({ "removed": false })));
    };
    if force {
        // The server is gone, so its sessions died with it: drop their rows and the record without contacting it.
        let removed = super::transaction(async || {
            cdb::mark_all_node_sessions_revoking(&env.node, Utc::now()).await?;
            let ids: Vec<i64> = cdb::all_node_sessions_for_serving(&env.node)
                .await?
                .iter()
                .map(|row| row.id)
                .collect();
            cdb::delete_node_held(&ids).await?;
            db::thread_filings::delete_environment(&env.environment_id).await?;
            Ok(cdb::delete_node_env(&env.node, &env.environment_id).await?)
        })
        .await?;
        return Ok(data(json!({ "removed": removed })));
    }
    // The record holds the only way to revoke these sessions. It stays, with every session the server has not
    // confirmed gone, until a repeat of this request finishes the revocation.
    if let Err(error) = revoke_all_node_sessions(&state, &env).await {
        tracing::warn!(node = %env.node, %error, "conn: revoking held sessions before unregistering failed");
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "conn.revoke_failed",
            "Revoking the held Conn sessions failed. Repeat the request to finish revocation, or force it (Hub \
             authority) when the server is gone.",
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
        db::thread_filings::delete_environment(&env.environment_id).await?;
        Ok(cdb::delete_node_env(&env.node, &env.environment_id).await?)
    })
    .await?;
    ops::logout_host_admin_session(&env.url, &env.admin_session).await;
    Ok(data(json!({ "removed": removed })))
}

/// A `conn:environment:session` success, answered with the status and fixed headers its definition documents.
fn session_answer(answer: &session_op::Answer) -> Response {
    defined_answer(&session_op::OPERATION, answer.status(), answer.to_body())
}

/// The `200` held session: a bearer that lasts until it is revoked, sent with `Cache-Control: no-store`.
fn held_session_response(environment_id: &str, url: &str, token: &str) -> Response {
    session_answer(&session_op::Answer::Held(HeldSession {
        environment_id: environment_id.to_owned(),
        url: url.to_owned(),
        token_type: TokenType::Bearer,
        access_token: token.to_owned(),
        expires_at: None,
    }))
}

/// The `202` running `conn.session_hold` Operation, with its full public input.
fn pending_session_response(op: db::Operation) -> ApiResult<Response> {
    let record = crate::api::operations::accepted_record(op)?;
    Ok(session_answer(&session_op::Answer::Pending(Box::new(
        record,
    ))))
}

fn environment_not_found(environment: &str) -> ApiError {
    ApiError::refusal(
        &NOT_FOUND,
        format!("Conn environment {environment} not found"),
    )
}

fn access_changing() -> ApiError {
    ApiError::refusal(&SESSION_PENDING, "Node access is changing. Read again.")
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
    Err(environment_not_found(&environment))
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
        let _claim = state
            .locks
            .try_claim(access_keys)
            .map_err(|_| access_changing())?;
        super::transaction(async || {
            let env = cdb::node_env_by_environment(&environment)
                .await?
                .ok_or_else(|| environment_not_found(&environment))?;
            if env.node != serving
                || access::wireguard_caller(peer.ip()).await?.as_ref() != Some(&caller)
                || db::node_removal::claimed(consumer).await?
                || db::node_removal::claimed(&env.node).await?
                || !access::allows(consumer, &env.node).await?
            {
                return Err(access_required(consumer, &env.node));
            }
            let open = cdb::open_node_held(&env.node, consumer).await?;
            if let Some(held) = &open
                && held.status == cdb::status::HELD
                && let Some(token) = &held.token
            {
                return Ok(NodeSessionStep::Held {
                    environment_id: env.environment_id,
                    url: env.url,
                    token: token.clone(),
                });
            }
            // Only the serving node's Orbit Agent issues; an offline one refuses before anything is recorded or sent.
            if !state.presence.is_online(&env.node) {
                return Err(ApiError::refusal(
                    &ENVIRONMENT_UNAVAILABLE,
                    format!("the Orbit Agent on {} is offline", env.node),
                ));
            }
            if let Some(held) = open {
                // An issue whose order got no receipt: issue again under its subject, which drops whatever it issued.
                if held.status == cdb::status::ISSUING && held.subject.is_some() {
                    return Ok(NodeSessionStep::Issue {
                        env: Box::new(env),
                        row: held,
                    });
                }
                // A row issued before subjects were recorded, or one that lost its token: revoke it and replace it.
                cdb::mark_node_held_revoking(held.id, Utc::now()).await?;
            }
            let label = ops::node_held_label(consumer);
            let subject = ops::subject();
            let id =
                cdb::insert_node_issuing(&env.node, consumer, &label, &subject, Utc::now()).await?;
            let row = cdb::NodeHeld {
                id,
                node: env.node.clone(),
                consumer: consumer.clone(),
                label,
                status: cdb::status::ISSUING.to_owned(),
                session_id: None,
                token: None,
                subject: Some(subject),
            };
            Ok(NodeSessionStep::Issue {
                env: Box::new(env),
                row,
            })
        })
        .await?
    };

    match step {
        NodeSessionStep::Held {
            environment_id,
            url,
            token,
        } => Ok(held_session_response(&environment_id, &url, &token)),
        NodeSessionStep::Issue { env, row } => {
            // Drain any previously failed holds for this consumer before issuing a new one.
            let stale: Vec<cdb::NodeHeld> = cdb::revoking_node_sessions(consumer, &env.node)
                .await?
                .into_iter()
                .filter(|r| r.id != row.id)
                .collect();
            if !stale.is_empty() {
                let _ = ops::revoke_node_sessions_locked(&env, &stale).await;
            }
            match ops::issue_host_held_session(state, &env, &row).await {
                Ok((session_id, token)) => {
                    let stored =
                        cdb::set_node_held(row.id, &session_id, &token, Utc::now()).await?;
                    if !stored {
                        // Access ended while the session was issued. The new session never reaches the caller, and
                        // its row may already be gone, so revoke it on the server directly: an `until-revoked`
                        // bearer must not outlive this request.
                        let subject = row.subject.as_deref().unwrap_or_default();
                        if let Err(error) =
                            ops::revoke_minted_host_session(&env, &session_id, subject).await
                        {
                            tracing::warn!(node = %env.node, consumer, %error, "conn: revoking a refused session failed");
                        }
                        let revoking = cdb::revoking_node_sessions(consumer, &env.node).await?;
                        let _ = ops::revoke_node_sessions_locked(&env, &revoking).await;
                        return Err(access_required(consumer, &env.node));
                    }
                    Ok(held_session_response(&env.environment_id, &env.url, &token))
                }
                Err(failure) => {
                    if failure.settled {
                        cdb::mark_node_held_revoking(row.id, Utc::now()).await?;
                        let revoking = cdb::revoking_node_sessions(consumer, &env.node).await?;
                        let _ = ops::revoke_node_sessions_locked(&env, &revoking).await;
                    }
                    // Only the codes the host path names refuse with their own code; any other failure, a code this
                    // request does not know included, is `conn.session_failed`.
                    let err = failure.error;
                    let refusal = [&ENVIRONMENT_UNAVAILABLE, &ADMIN_SESSION_EXPIRED]
                        .into_iter()
                        .find(|known| known.code == err.code())
                        .unwrap_or(&SESSION_FAILED);
                    Err(ApiError::refusal(refusal, err.message().to_owned()))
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
        env: Box<cdb::NodeEnvironment>,
        row: cdb::NodeHeld,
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
    let _claim = state
        .locks
        .try_claim(access_keys)
        .map_err(|_| access_changing())?;
    let started = super::transaction(async || {
        let env = cdb::by_environment(&environment)
            .await?
            .ok_or_else(|| environment_not_found(&environment))?;
        // A grant removed after middleware admission must not issue or return a token.
        if env.node != serving
            || access::wireguard_caller(peer.ip()).await?.as_ref() != Some(&caller)
            || db::node_removal::claimed(consumer).await?
            || db::node_removal::claimed(&env.node).await?
            || !access::allows(consumer, &env.node).await?
        {
            return Err(access_required(consumer, &env.node));
        }
        let i = idb::get(env.instance_id)
            .await?
            .ok_or_else(|| environment_not_found(&environment))?;
        if i.status != idb::status::ACTIVE {
            return Err(ApiError::refusal(
                &ENVIRONMENT_UNAVAILABLE,
                format!("instance {} is {}", i.id, i.status),
            ));
        }
        if state.locks.held_by(
            &operations::instances::instance_key(i.id),
            &[operations::transfer::TRANSFER],
        ) {
            return Err(ApiError::refusal(
                &ENVIRONMENT_UNAVAILABLE,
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
    let read_again = || ApiError::refusal(&SESSION_PENDING, "read again");
    match started {
        Answer::Held(env, held) => {
            let token = held.token.ok_or_else(read_again)?;
            let env_id = env.environment_id.as_deref().unwrap_or(&environment);
            Ok(held_session_response(env_id, &env.url, &token))
        }
        Answer::Running(id) => {
            let id = id.parse().map_err(|_| read_again())?;
            let op = db::get_operation(id).await?.ok_or_else(read_again)?;
            pending_session_response(op)
        }
        Answer::Started(op, held) => {
            operations::run(state, op.clone(), move |s| ops::hold(s, held));
            pending_session_response(op)
        }
    }
}

enum Answer {
    Held(cdb::Environment, cdb::Held),
    Running(String),
    Started(db::Operation, i64),
}
