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
    CommandAudit, PublicInput, accepted_operation, operation_fingerprint, operation_key,
    operation_replay,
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
        let input = PublicInput::from_http(&headers, &uri, bytes);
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
    let keys = headers
        .get_all("idempotency-key")
        .iter()
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .collect::<Vec<_>>();
    let key = match operation_key(&keys, false) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let fingerprint = key.map(|_| {
        operation_fingerprint(
            &format!(r#"{{"environment":{id}}}"#),
            Some((caller.id, COMMAND)),
            body,
        )
    });
    let mut tx = db.begin().await?;
    crate::engine::claim(&mut tx, 0).await?;
    if let Some((key, digest)) = key.zip(fingerprint.as_deref())
        && let Some(answer) = operation_replay(&mut tx, KIND, key, digest, request_id).await?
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
    let now = crate::engine::now();
    let inserted = tx.query("insert into operations (operation_version, kind, target_type, target_id, node_id,
        input, state, status, sequence, attempts, triggered_by, idempotency_key, idempotency_fingerprint, lock_key, created_at, updated_at)
        values (1, ?, 'conn_environment', ?, ?, ?, '[]', 'queued', 1, 0, 'operator', ?, ?, ?, ?, ?) returning id")
        .bind(KIND).bind(environment.id).bind(gateway).bind(input.to_string())
        .bind(key).bind(fingerprint).bind(format!("conn_environment:{}", environment.id)).bind(&now).bind(&now)
        .insert_returning_id().await;
    let operation = match inserted {
        Ok(Some(id)) => id,
        Err(reason) if reason.to_string().contains("operations.lock_key") => {
            return Ok(conflict(
                "operation.target_busy",
                "Another Operation owns this target.",
            ));
        }
        Err(reason) if reason.to_string().contains("operation.version_deprecated") => {
            return Ok(conflict(
                "operation.version_deprecated",
                "This Gateway cannot admit the selected Operation version.",
            ));
        }
        Err(reason) => return Err(reason),
        Ok(None) => return Err(std::io::Error::other("Conn cleanup insert returned no ID").into()),
    };
    // Preserve the existing Laravel ciphertext, so the public listener never opens the credential.
    let state = json!({
        "swamp_run_id": format!("engine-{operation}"),
        "engine": {"owner": "rust", "conn_socket": socket, "conn_admin_snapshot": environment.admin_session, "conn_public_admission": true},
    });
    tx.query("update operations set state = ?, sequence = 2 where id = ?")
        .bind(state.to_string())
        .bind(operation)
        .statement()
        .await?;
    tx.query("insert into conn_provider_starts (operation_id) values (?)")
        .bind(operation)
        .statement()
        .await?;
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
