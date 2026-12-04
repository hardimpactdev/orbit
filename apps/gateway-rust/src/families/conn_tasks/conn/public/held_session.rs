//! Public Conn held-session acquisition. The native worker owns server pairing and projection.
use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path, RawQuery},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::json;
use uuid::Uuid;

use crate::activity_http::{
    Answer, NodeRow, active_peer, allows_serving, error, gateway_db, request_id, respond,
};
use crate::credential_admission::{self, conn};
use crate::public_http::stage_native_start;
use crate::read_audit::Read;

const KIND: &str = "conn.session_hold";
const COMMAND: &str = "conn:environment:session";
const WORKFLOW: &str = "operation-conn-session-hold";
pub(super) const SCOPES: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
    "providers:manage",
    "environment:maintain",
    "preview:operate",
    "diagnostics:read",
    "terminal:read",
    "terminal:operate",
    "source-control:write",
    "filesystem:read",
    "filesystem:write",
    "relay:read",
    "access:read",
    "access:write",
    "relay:write",
];

#[derive(laravel::db::FromRow)]
struct Environment {
    id: i64,
    environment_id: String,
    url: String,
    node_id: Option<i64>,
}

#[derive(laravel::db::FromRow)]
struct Pairing {
    id: i64,
}

#[derive(laravel::db::FromRow)]
struct AdmissionEnvironment {
    label: String,
    instance_status: Option<String>,
    power_state: Option<String>,
    admin_active: bool,
}

enum Session {
    Held(Pairing),
    Operation(Answer),
}

pub(super) async fn show(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(environment): Path<String>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let request_id = request_id(&headers);
    let audit = Read::start(
        COMMAND,
        &request_id,
        peer,
        format!("api/v1/conn/environments/{environment}/session"),
        query.as_deref(),
    );
    let answer = match crate::public_http::parse_body(&headers, &body) {
        Err(refusal) => refusal,
        Ok(_) => session(peer, &environment, &request_id)
            .await
            .unwrap_or_else(|_| {
                tracing::error!(%request_id, "Held session request failed");
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "gateway.unhandled",
                    "The gateway could not complete the request.",
                    json!({}),
                )
            }),
    };
    let status = answer.0;
    audit
        .finish(
            status.as_u16(),
            answer.2.filter(|code| *code != "extension.disabled"),
        )
        .await;
    let mut response = respond(status, &request_id, answer.1);
    if status == StatusCode::OK {
        response.headers_mut().insert(
            laravel::axum::http::header::CACHE_CONTROL,
            laravel::axum::http::HeaderValue::from_static("no-store"),
        );
    }
    response
}

async fn session(peer: SocketAddr, selector: &str, request_id: &str) -> laravel::Result<Answer> {
    let caller = match active_peer(peer).await? {
        Ok(caller) => caller,
        Err(denial) => return Ok(denial),
    };
    let db = gateway_db()?;
    let Some(environment) = db.query("select id, environment_id, url, node_id from conn_environments where environment_id = ?")
        .bind(selector.to_owned()).select_one_as::<Environment>().await? else {
        return Ok(super::missing());
    };
    let gateway = super::active_gateway().await?;
    if !super::collection_access(caller.id, gateway).await? {
        return Ok(super::denied(&caller, None));
    }
    if !super::enabled().await? {
        return Ok(error(
            StatusCode::CONFLICT,
            "extension.disabled",
            "The conn extension is disabled.",
            json!({}),
        ));
    }
    let serving = match environment.node_id {
        Some(id) => {
            db.query("select id, name from nodes where id = ?")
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

    match acquire(&environment, &caller, gateway, request_id).await? {
        Session::Operation(answer) => Ok(answer),
        Session::Held(pairing) => {
            let Some(answer) = credential_admission::send(&credential_admission::Request {
                request_id: request_id.to_owned(),
                caller: caller.id,
                replay: None,
                operation: credential_admission::Operation::Conn {
                    input: conn::Request::ReadHeldSession {
                        pairing_id: pairing.id,
                        environment_id: environment.id,
                    },
                },
            })
            .await
            else {
                return Ok(unavailable());
            };
            let Some(token) = answer.1["session"]
                .as_str()
                .filter(|_| answer.0 == StatusCode::OK)
            else {
                return Ok(if answer.0 == StatusCode::NOT_FOUND {
                    super::missing()
                } else {
                    unavailable()
                });
            };
            Ok((
                StatusCode::OK,
                json!({"data": {
                "environment_id": environment.environment_id,
                "url": environment.url,
                "pairing_id": pairing.id,
                "token_type": "Bearer",
                "access_token": token,
                "expires_at": answer.1["expires_at"],
            }, "meta": {"request_id": request_id}}),
                None,
            ))
        }
    }
}

async fn acquire(
    environment: &Environment,
    caller: &NodeRow,
    gateway: Option<i64>,
    request_id: &str,
) -> laravel::Result<Session> {
    let mut tx = gateway_db()?.begin().await?;
    crate::engine::claim(&mut tx, 0).await?;
    if let Some(pairing) = tx.query("select id from conn_pairings where node_id = ? and conn_environment_id = ? and held = 1 and session is not null
        and withdrawn_at is null and revoked_at is null and session_expires_at > datetime('now') order by id desc limit 1")
        .bind(caller.id).bind(environment.id).select_one_as::<Pairing>().await?
    {
        tx.commit().await?;
        return Ok(Session::Held(pairing));
    }

    let Some(gateway) = gateway else {
        return Ok(Session::Operation(conflict(
            "conn.gateway_missing",
            "A held session needs one active Gateway Node.",
        )));
    };
    if let Some(operation) = tx.query("select id from operations where kind = ?
        and json_extract(input,'$.conn_environment_id') = ? and json_extract(input,'$.caller_node_id') = ?
        and status not in ('succeeded','failed','cancelled','interrupted') order by id limit 1")
        .bind(KIND).bind(environment.id).bind(caller.id).scalar::<i64>().await?
    {
        let answer = crate::public_http::accepted_operation(&mut tx, operation, false, request_id).await?;
        tx.commit().await?;
        return Ok(Session::Operation(answer));
    }
    let Some(server) = tx
        .query(
            "select e.label, i.status as instance_status, r.power_state,
        coalesce(e.admin_session_expires_at > datetime('now'),0) as admin_active
        from conn_environments e left join instances i on i.id = e.instance_id
        left join instance_runtimes r on r.instance_id = i.id where e.id = ?",
        )
        .bind(environment.id)
        .select_one_as::<AdmissionEnvironment>()
        .await?
    else {
        return Ok(Session::Operation(super::missing()));
    };
    let refusal = match server.instance_status.as_deref() {
        Some("removing") => Some(conflict(
            "instance.removal_conflict",
            "This Instance is being removed.",
        )),
        _ if server.power_state.as_deref() == Some("stopped") => Some(conflict(
            "conn.environment_asleep",
            &format!(
                "{} is asleep. Wake its Instance, then read again.",
                server.label
            ),
        )),
        _ if !server.admin_active => Some(conflict(
            "conn.session_expired",
            &format!(
                "The Gateway's admin session on {} expired. Renew it first.",
                server.label
            ),
        )),
        _ => None,
    };
    if let Some(answer) = refusal {
        return Ok(Session::Operation(answer));
    }
    let now = crate::engine::now();
    let suffix = Uuid::new_v4().simple().to_string();
    let label = format!("{} via Orbit {}", caller.name, &suffix[..8]);
    let pairing = tx.query("insert into conn_pairings (node_id, conn_environment_id, held, client_label, created_at, updated_at)
        values (?, ?, 1, ?, ?, ?) returning id")
        .bind(caller.id).bind(environment.id).bind(&label).bind(&now).bind(&now)
        .insert_returning_id().await?
        .ok_or_else(|| std::io::Error::other("Held pairing insert returned no ID"))?;
    let key = format!("conn-session-hold-{}", Uuid::new_v4());
    let request_body = format!(
        r#"{{"label":{},"scopes":{},"sessionTtl":"until-revoked","orbitHeld":true}}"#,
        crate::php_json::encode(&json!(label)),
        crate::php_json::encode(&json!(SCOPES))
    );
    let input = json!({
        "conn_environment_id": environment.id, "caller_node_id": caller.id, "pairing_ids": [pairing],
        "renews_pairing_id": null, "intent": {"url": environment.url, "environment": environment.id,
            "pairing_id": pairing, "label": label, "request_body": request_body},
        "execution_secrets": {"admin_session": {"vault": "orbit-control-inputs", "key": key}},
    });
    let inserted = tx.query("insert into operations (operation_version, kind, target_type, target_id, node_id,
        input, state, status, sequence, attempts, triggered_by, created_at, updated_at)
        values (1, ?, 'conn_pairing', ?, ?, ?, '[]', 'queued', 1, 0, 'operator', ?, ?) returning id")
        .bind(KIND).bind(pairing).bind(gateway).bind(input.to_string()).bind(&now).bind(&now)
        .insert_returning_id().await;
    let operation = match inserted {
        Ok(Some(id)) => id,
        Err(reason) if reason.to_string().contains("operation.version_deprecated") => {
            return Ok(Session::Operation(conflict(
                "operation.version_deprecated",
                "This Gateway cannot admit the selected Operation version.",
            )));
        }
        Err(reason) => return Err(reason),
        Ok(None) => return Err(std::io::Error::other("Held session insert returned no ID").into()),
    };
    stage_native_start(
        &mut tx,
        operation,
        &json!({"swamp_start": {"key": format!("operation:{operation}"), "workflow": WORKFLOW}}),
    )
    .await?;
    let answer =
        crate::public_http::accepted_operation(&mut tx, operation, false, request_id).await?;
    tx.commit().await?;
    Ok(Session::Operation(answer))
}

fn conflict(code: &'static str, message: &str) -> Answer {
    error(StatusCode::CONFLICT, code, message, json!({}))
}

fn unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "conn.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn acquire_keeps_pending_and_held_sessions_scoped_to_the_caller() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let url = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(url),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table conn_environments (id integer primary key, label text, instance_id integer, admin_session_expires_at text)",
                "create table instances (id integer primary key, status text)",
                "create table instance_runtimes (instance_id integer, power_state text)",
                "create table conn_pairings (id integer primary key, node_id integer, conn_environment_id integer, held integer,
                    client_label text, session text, session_expires_at text, withdrawn_at text, revoked_at text, created_at text, updated_at text)",
                "create table operations (id integer primary key, operation_version integer, kind text, target_type text,
                    target_id integer, node_id integer, input text, state text, status text, sequence integer, attempts integer,
                    triggered_by text, result text, current_step text, failed_step text, error_code text, cancel_requested_at text,
                    started_at text, finished_at text, created_at text, updated_at text)",
                "create table nodes (id integer primary key, name text)",
                "create table rust_firewall_starts (operation_id integer primary key)",
                "insert into instances values (12,'active')",
                "insert into instance_runtimes values (12,'running')",
                "insert into conn_environments values (4,'dev server',12,datetime('now','+1 hour'))",
                "insert into conn_environments values (5,'host server',null,datetime('now','+1 hour'))",
                "insert into conn_environments values (6,'expired host server',null,datetime('now','-1 hour'))",
                "insert into conn_pairings (id,node_id,conn_environment_id,held,session,session_expires_at)
                    values (10,18,4,1,'opaque fixture',datetime('now','+1 hour'))",
            ] {
                db.query(sql).statement().await?;
            }
            let environment = Environment {id: 4, environment_id: "dev".into(), url: "https://dev.example".into(), node_id: Some(19)};
            let caller = NodeRow {id: 17, name: "device".into()};
            let mut first = None;
            for request_id in ["first", "retry"] {
                let Session::Operation((status, body, _)) = acquire(&environment, &caller, Some(1), request_id).await? else {
                    panic!("another caller's held session must not be used");
                };
                assert_eq!(status, StatusCode::ACCEPTED);
                assert_eq!(body["data"]["input"]["caller_node_id"], 17);
                assert_eq!(body["meta"]["request_id"], request_id);
                let operation = body["data"]["id"].as_i64().unwrap();
                assert_eq!(*first.get_or_insert(operation), operation);
            }
            assert_eq!(db.query("select count(*) from rust_firewall_starts").scalar::<i64>().await?, Some(1));
            let request_body = db.query("select json_extract(input, '$.intent.request_body') from operations where id = ?")
                .bind(first.unwrap()).scalar::<String>().await?.unwrap();
            let request_body: serde_json::Value = serde_json::from_str(&request_body).unwrap();
            assert_eq!(request_body["orbitHeld"], true);
            let Session::Held(pairing) = acquire(&environment, &NodeRow {id: 18, name: "other".into()}, Some(1), "held").await? else {
                panic!("expected the existing held session");
            };
            assert_eq!(pairing.id, 10);
            let host = Environment {id: 5, environment_id: "host".into(), url: "https://host.example".into(), node_id: Some(19)};
            let Session::Operation((status, body, _)) = acquire(&host, &caller, Some(1), "host").await? else {
                panic!("an accessible registered host must admit a hold");
            };
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(body["data"]["input"]["conn_environment_id"], 5);
            let expired = Environment {id: 6, environment_id: "expired".into(), ..host};
            let Session::Operation((status, _, code)) = acquire(&expired, &caller, Some(1), "expired").await? else {
                panic!("an expired host admin session must refuse a new hold");
            };
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(code, Some("conn.session_expired"));
            Ok(())
        }).await
    }
}
