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
    extract::{ConnectInfo, Path},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::Utc;
use laravel::{container::Inject, routing::Router};
use serde_json::json;

use super::{ApiError, ApiResult, accepted, data};
use crate::{
    AppState,
    db::{self, conn as cdb, instances as idb},
    operations::{self, conn as ops},
};

pub fn routes(route: &mut Router) {
    route.get("/conn/environments/{environment}/session", session);
}

async fn session(
    state: Inject<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(environment): Path<String>,
) -> ApiResult<Response> {
    let consumer = caller::node(peer.ip()).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        )
    })?;
    let env = cdb::by_environment(&environment)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("Conn environment {environment} not found")))?;
    if !caller::allows(&state, &consumer, &env.node).await? {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "node_access.required",
            format!("node {consumer} has no access to node {}", env.node),
        ));
    }
    let started = super::transaction(async || {
        let i = idb::get(env.instance_id).await?.ok_or_else(|| {
            ApiError::not_found(format!("Conn environment {environment} not found"))
        })?;
        if i.status != idb::status::ACTIVE {
            return Err(ApiError::conflict(
                "conn.environment_unavailable",
                format!("instance {} is {}", i.id, i.status),
            ));
        }
        match cdb::open(i.id, &consumer).await? {
            Some(held) if held.status == cdb::status::HELD => Ok(Answer::Held(held)),
            Some(held) => match cdb::hold_operation(held.id).await? {
                Some(op) => Ok(Answer::Running(op)),
                // Its Operation ended without recording it, so it is no longer open.
                None => Err(ApiError::conflict(
                    "conn.session_pending",
                    "the held session is being settled; read again",
                )),
            },
            None => {
                let held =
                    cdb::insert_issuing(i.id, &consumer, &ops::subject(), Utc::now()).await?;
                let input = json!({"held_id": held, "instance_id": i.id, "consumer": consumer});
                let op = operations::record(&i.node, ops::HOLD, input).await?;
                db::put_operation_secret(op.id, &ops::hold_secret()).await?;
                Ok(Answer::Started(op, held))
            }
        }
    })
    .await?;
    match started {
        Answer::Held(held) => {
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
            let id = op.id;
            operations::run(&state, op.clone(), move |s| ops::hold(s, id, held));
            Ok(accepted(op))
        }
    }
}

enum Answer {
    Held(cdb::Held),
    Running(String),
    Started(db::Operation, i64),
}

/// Who calls and what it reaches.
pub(crate) mod caller {
    use std::net::IpAddr;

    use crate::{AppState, db};

    /// The node whose address the connection comes from.
    pub async fn node(ip: IpAddr) -> db::Result<Option<String>> {
        db::sql("SELECT name FROM nodes WHERE host = ?1")?
            .bind(ip.to_canonical().to_string())
            .scalar()
            .await
    }

    /// Whether `consumer` reaches `serving`: the node itself.
    pub async fn allows(_state: &AppState, consumer: &str, serving: &str) -> db::Result<bool> {
        Ok(consumer == serving)
    }
}
