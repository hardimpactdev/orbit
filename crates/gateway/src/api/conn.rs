//! `conn:environment:session` (`GET /conn/environments/{environment}/session`): the caller's held session on an
//! Instance's Conn Server, the one way Conn desktop, the iPhone and other Conn Servers reach it.
//!
//! The caller is the node its connection comes from, and it needs access to the node the Instance runs on. A held
//! session it already has answers 200 with the token (`Cache-Control: no-store`). Otherwise the call starts
//! `conn.session_hold` and answers 202 with the Operation; a call while it runs answers the same Operation. Once it
//! succeeded the next call answers 200. The session lasts until the caller's access to the node ends.
//!
//! Ported from Orbit's `held_session.rs` (`families/conn_tasks/conn/public`). Left out: renewal, pairings, the admin
//! session the old Gateway kept per server, and the managed-authority notices.

use std::net::SocketAddr;

use axum::{
    Extension,
    extract::{ConnectInfo, Path},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::container::Inject;
use serde_json::json;

use super::{ApiError, ApiResult, accepted, data};
use crate::{
    AppState,
    access::{self, Caller},
    db::{self, conn as cdb, instances as idb},
    operations::{self, conn as ops},
};

pub fn routes(route: &mut super::Api<'_>) {
    route.get(
        "conn:environment:session",
        "/conn/environments/{environment}/session",
        session,
    );
    route.http_only("conn:environment:session");
}

async fn session(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(environment): Path<String>,
) -> ApiResult<Response> {
    let consumer = &caller.node;
    let serving = cdb::by_environment(&environment)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("Conn environment {environment} not found")))?
        .node;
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
            let mut response = data(json!({
                "environment_id": env.environment_id,
                "url": env.url,
                "token_type": "Bearer",
                "access_token": token,
                "expires_at": null,
            }))
            .into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            Ok(response)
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
            operations::run(&state, op.clone(), move |s| ops::hold(s, held));
            Ok(accepted(op))
        }
    }
}

enum Answer {
    Held(cdb::Environment, cdb::Held),
    Running(String),
    Started(db::Operation, i64),
}
