//! Public admission of revocation for the Gateway's superseded T3 sessions.
use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode, Uri},
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::activity_http::{
    Answer, active_peer, error, gateway_access, gateway_db, request_id, respond,
};
use crate::public_http::{
    CommandAudit, PublicInput, accepted_operation, idempotency_key,
    operation_fingerprint_preserving_fractions, replay_operation_answer,
};

const KIND: &str = "conn.gateway_sessions_revoke";
const COMMAND: &str = "conn:environment:cleanup";

#[derive(laravel::db::FromRow)]
struct Environment {
    id: i64,
    url: String,
    cleanup_version: i64,
    cleanup_completed_version: i64,
    admin_session: String,
}

pub(super) async fn cleanup(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let response_id = request_id.clone();
    laravel::task::spawn(async move {
        let input = match PublicInput::from_http(&headers, &uri, bytes) {
            Ok(input) => input,
            Err(answer) => {
                return CommandAudit::refuse_unparsed(
                    COMMAND,
                    &request_id,
                    peer,
                    &laravel::axum::http::Method::POST,
                    &uri,
                    answer,
                )
                .await;
            }
        };
        let audit = CommandAudit::start(COMMAND, &request_id, peer, &uri, &input.fields).await;
        let answer = match audit {
            Ok(audit) => {
                let answer = admit(peer, &selector, &headers, &input.bytes, &request_id)
                    .await
                    .unwrap_or_else(|_| unhandled());
                if audit
                    .finish(None, answer.0.as_u16(), &answer.1)
                    .await
                    .is_err()
                {
                    tracing::error!(%request_id, "Conn session cleanup Activity completion failed");
                }
                answer
            }
            Err(_) => unhandled(),
        };
        if answer.0 == StatusCode::NO_CONTENT {
            let mut response = StatusCode::NO_CONTENT.into_response();
            response.headers_mut().insert(
                "x-orbit-request-id",
                request_id.parse().expect("valid request identifier"),
            );
            response
        } else {
            respond(answer.0, &request_id, answer.1)
        }
    })
    .await
    .unwrap_or_else(|_| {
        let answer = unhandled();
        respond(answer.0, &response_id, answer.1)
    })
}

async fn admit(
    peer: SocketAddr,
    selector: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(answer),
    };
    if !super::enabled().await? {
        return Ok(conflict(
            "extension.disabled",
            "The conn extension is disabled.",
        ));
    }
    let db = gateway_db()?;
    let Some(id) = db
        .query("select id from conn_environments where environment_id = ?")
        .bind(selector)
        .scalar::<i64>()
        .await?
    else {
        return Ok(super::missing());
    };
    if let Some(answer) = gateway_access(&caller).await? {
        return Ok(answer);
    }
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let fingerprint = key.map(|_| {
        operation_fingerprint_preserving_fractions(
            Some((caller.id, COMMAND)),
            &format!(r#"{{"environment":{id}}}"#),
            body,
        )
    });
    let mut tx = db.begin().await?;
    crate::engine::claim(&mut tx, 0).await?;
    if let Some((key, digest)) = key.zip(fingerprint.as_deref())
        && let Some(answer) =
            replay_operation_answer(&mut tx, KIND, key, digest, request_id).await?
    {
        return Ok(answer);
    }
    let Some(gateway) = super::active_gateway().await? else {
        return Ok(conflict(
            "conn.gateway_missing",
            "Cleanup needs one active Gateway Node.",
        ));
    };
    let Some(environment) = tx.query("select id, url, cleanup_version, cleanup_completed_version, admin_session from conn_environments where id = ? and environment_id = ?")
        .bind(id).bind(selector).select_one_as::<Environment>().await? else {
        return Ok(super::missing());
    };
    if environment.cleanup_version <= environment.cleanup_completed_version {
        return Ok((StatusCode::NO_CONTENT, serde_json::Value::Null, None));
    }
    if tx
        .query(
            "select 1 from operations where kind in ('conn.pairing_create', 'conn.session_hold')
        and json_extract(input,'$.conn_environment_id') = ?
        and status not in ('succeeded','failed','cancelled','interrupted') limit 1",
        )
        .bind(id)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(conflict(
            "conn.pairing_in_progress",
            "A pairing on this server still runs with the earlier session. Clean up after it ends.",
        ));
    }

    let Some(socket) = std::env::var("ORBIT_RUST_ENGINE_SOCKET")
        .ok()
        .filter(|value| value.starts_with('/'))
    else {
        return Ok(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "conn.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        ));
    };
    let input = json!({
        "conn_environment_id": environment.id, "cleanup_version": environment.cleanup_version,
        "caller_node_id": caller.id,
        "intent": {"url": environment.url, "labels": ["Orbit Gateway"], "links": [], "revision": environment.cleanup_version},
        "execution_secrets": {"admin_session": {"vault": "orbit-control-inputs", "key": format!("conn-pairing-revoke-{}", uuid::Uuid::new_v4())}},
    });
    let operation = super::provider::Operation {
        kind: KIND,
        target_type: "conn_environment",
        target_id: environment.id,
        gateway,
        input,
        key,
        fingerprint: fingerprint.as_deref(),
        lock: Some(format!("conn_environment:{}", environment.id)),
        socket: &socket,
        admin_snapshot: &environment.admin_session,
    };
    let operation = match operation.stage(&mut tx).await? {
        Ok(id) => id,
        Err(answer) => return Ok(answer),
    };
    let answer = accepted_operation(&mut tx, operation, false, request_id).await?;
    tx.commit().await?;
    Ok(answer)
}

fn conflict(code: &'static str, detail: &'static str) -> Answer {
    error(StatusCode::CONFLICT, code, detail, json!({}))
}

fn unhandled() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The Gateway could not complete the request.",
        json!({}),
    )
}
