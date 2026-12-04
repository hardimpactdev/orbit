use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode, Uri},
    response::Response,
};
use serde_json::{Value, json};

use crate::activity_http::{
    Answer, NodeRow, active_peer, allows_serving, error, gateway_db, request_id, respond,
};
use crate::public_http::{
    CommandAudit, PublicInput, accepted_operation, idempotency_key,
    operation_fingerprint_preserving_fractions, replay_operation_answer,
};

mod revoke;

#[derive(Clone, Copy)]
enum Command {
    Create,
    Revoke,
}

impl Command {
    fn kind(self) -> &'static str {
        match self {
            Self::Create => "conn.pairing_create",
            Self::Revoke => "conn.pairing_revoke",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Create => "conn:pairing:create",
            Self::Revoke => "conn:pairing:revoke",
        }
    }
}

#[derive(laravel::db::FromRow)]
struct Environment {
    id: i64,
    node_id: Option<i64>,
    label: String,
    url: String,
    admin_session: String,
    admin_active: bool,
    instance_status: Option<String>,
}

pub(super) async fn create(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    handle(Command::Create, peer, selector, uri, headers, bytes).await
}

pub(super) async fn revoke(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(selector): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    handle(Command::Revoke, peer, selector, uri, headers, bytes).await
}

async fn handle(
    command: Command,
    peer: SocketAddr,
    selector: String,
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
                    command.name(),
                    &request_id,
                    peer,
                    &laravel::axum::http::Method::POST,
                    &uri,
                    answer,
                )
                .await;
            }
        };
        let audit =
            CommandAudit::start(command.name(), &request_id, peer, &uri, &input.fields).await;
        let answer = match audit {
            Ok(audit) => {
                let answer = admit(command, peer, &selector, &headers, &input, &request_id)
                    .await
                    .unwrap_or_else(|_| unhandled());
                if audit
                    .finish(None, answer.0.as_u16(), &answer.1)
                    .await
                    .is_err()
                {
                    tracing::error!(%request_id, "Conn pairing Activity completion failed");
                }
                answer
            }
            Err(_) => unhandled(),
        };
        respond(answer.0, &request_id, answer.1)
    })
    .await
    .unwrap_or_else(|_| {
        let answer = unhandled();
        respond(answer.0, &response_id, answer.1)
    })
}

async fn admit(
    command: Command,
    peer: SocketAddr,
    selector: &str,
    headers: &HeaderMap,
    body: &PublicInput,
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
    let gateway = super::active_gateway().await?;
    if !super::collection_access(caller.id, gateway).await? {
        return Ok(super::denied(&caller, None));
    }
    let mut tx = db.begin().await?;
    crate::engine::claim(&mut tx, 0).await?;
    let Some(environment) = tx.query("select e.id, e.node_id, e.label, e.url, e.admin_session,
        coalesce(e.admin_session_expires_at > datetime('now'), 0) as admin_active,
        i.status as instance_status from conn_environments e left join instances i on i.id = e.instance_id
        where environment_id = ?")
        .bind(selector).select_one_as::<Environment>().await? else {
        return Ok(super::missing());
    };
    let key = match idempotency_key(headers) {
        Ok(key) => key,
        Err(answer) => return Ok(answer),
    };
    let fingerprint = key.map(|_| {
        operation_fingerprint_preserving_fractions(
            Some((caller.id, command.name())),
            &format!(r#"{{"environment":{}}}"#, environment.id),
            &body.bytes,
        )
    });
    if let Some((key, digest)) = key.zip(fingerprint.as_deref())
        && let Some(answer) =
            replay_operation_answer(&mut tx, command.kind(), key, digest, request_id).await?
    {
        return Ok(answer);
    }
    let revoke = if matches!(command, Command::Revoke) {
        match revoke::Selection::validate(&mut tx, &body.fields, caller.id).await? {
            Ok(selection) => Some(selection),
            Err(answer) => return Ok(answer),
        }
    } else {
        None
    };
    let renew = match (command, body.fields.get("renew")) {
        (_, None) | (Command::Revoke, _) => false,
        (_, Some(Value::Bool(value))) => *value,
        (_, Some(_)) => {
            return Ok(error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
                "The request data is invalid.",
                json!({"renew": ["The renew field must be true or false."]}),
            ));
        }
    };
    let serving = match environment.node_id {
        Some(id) => {
            tx.query("select id, name from nodes where id = ?")
                .bind(id)
                .select_one_as::<NodeRow>()
                .await?
        }
        None => None,
    };
    let allowed = match &serving {
        Some(node) if node.id == caller.id => true,
        Some(node) => allows_serving(caller.id, node.id).await?,
        None => super::gateway_authority(caller.id, gateway).await?,
    };
    if !allowed {
        return Ok(super::denied(&caller, serving.as_ref()));
    }
    let Some(gateway) = gateway else {
        return Ok(conflict(
            "conn.gateway_missing",
            "Pairing needs one active Gateway Node.",
        ));
    };
    if let Some(selection) = revoke {
        let operation = match selection
            .stage(
                &mut tx,
                revoke::Admission {
                    environment: &environment,
                    caller: caller.id,
                    gateway,
                    key,
                    fingerprint: fingerprint.as_deref(),
                },
            )
            .await?
        {
            Ok(id) => id,
            Err(answer) => return Ok(answer),
        };
        let answer = accepted_operation(&mut tx, operation, false, request_id).await?;
        tx.commit().await?;
        return Ok(answer);
    }
    if environment.instance_status.as_deref() == Some("removing") {
        return Ok(conflict(
            "instance.removal_conflict",
            "The Instance is being removed.",
        ));
    }
    if !environment.admin_active {
        return Ok(conflict(
            "conn.session_expired",
            &format!(
                "The Gateway's admin session on {} expired. Restart that T3 server so it registers again.",
                environment.label
            ),
        ));
    }
    if renew
        && tx
            .query(
                "select revoked_at is not null from conn_pairings
        where node_id = ? and conn_environment_id = ? and held = 0 order by id desc limit 1",
            )
            .bind(caller.id)
            .bind(environment.id)
            .scalar::<bool>()
            .await?
            == Some(true)
    {
        return Ok(conflict(
            "conn.pairing_revoked",
            &format!(
                "This Node's newest pairing on {} was revoked, so it is not renewed. Pair again without renew to bring the server back.",
                environment.label
            ),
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
    let now = crate::engine::now();
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let label = format!("{} via Orbit {}", caller.name, &suffix[..8]);
    let pairing = tx.query("insert into conn_pairings (node_id, conn_environment_id, client_label, created_at, updated_at)
        values (?, ?, ?, ?, ?) returning id")
        .bind(caller.id).bind(environment.id).bind(&label).bind(&now).bind(&now)
        .insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("Conn pairing insert returned no ID"))?;
    let scopes = super::held_session::SCOPES;
    let request_body = format!(
        r#"{{"label":{},"scopes":{},"sessionTtl":"until-revoked"}}"#,
        crate::php_json::encode(&json!(label)),
        crate::php_json::encode(&json!(scopes)),
    );
    let input = json!({
        "conn_environment_id": environment.id, "pairing_ids": [pairing], "caller_node_id": caller.id,
        "intent": {"url": environment.url, "pairing_id": pairing, "label": label, "request_body": request_body},
        "execution_secrets": {"admin_session": {"vault": "orbit-control-inputs", "key": format!("conn-pairing-create-{}", uuid::Uuid::new_v4())}},
    });
    let operation = super::provider::Operation {
        kind: command.kind(),
        target_type: "conn_pairing",
        target_id: pairing,
        gateway,
        input,
        key,
        fingerprint: fingerprint.as_deref(),
        lock: None,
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

fn conflict(code: &'static str, detail: &str) -> Answer {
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
