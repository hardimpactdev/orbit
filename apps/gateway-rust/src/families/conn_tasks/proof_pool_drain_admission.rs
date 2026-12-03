//! Public admission and worker execution for `POST /api/v1/proof/pool/drain`.

use std::net::SocketAddr;

use laravel::{
    axum::{
        body::Bytes,
        extract::{ConnectInfo, FromRequest, Request as HttpRequest},
        http::{HeaderValue, StatusCode, header},
        response::{IntoResponse, Response},
    },
    routing::Routing,
};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::{
    activity_http::{self, Answer, NodeRow, error, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    public_http::{CommandAudit, PublicInput},
};

use super::{
    proof_warm_pool,
    task_group_cancel::{self, extension_refusal},
};

const COMMAND: &str = "proof:pool:drain";
const TRIGGER: &str = "proof-pool";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/proof/pool/drain", drain);
    });
}

async fn drain(ConnectInfo(peer): ConnectInfo<SocketAddr>, request: HttpRequest) -> Response {
    let request_id = activity_http::request_id(request.headers());
    let id = request_id.clone();
    laravel::task::spawn(async move {
        let uri = request.uri().clone();
        let mut audit = match CommandAudit::start(COMMAND, &id, peer, &uri, &json!({})).await {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
        };
        let headers = request.headers().clone();
        let (response, body) = match Bytes::from_request(request, &()).await {
            Ok(body) => {
                let input = PublicInput::from_http(&headers, &uri, body);
                audit.record_input(&input.fields);
                match admit(peer, &headers, &id).await {
                    Ok(reply) => reply,
                    Err(_) => serialize(internal(), &id),
                }
            }
            Err(error) => (error.into_response(), Value::Null),
        };
        if audit
            .finish_subject(None, response.status().as_u16(), &body)
            .await
            .is_err()
        {
            tracing::error!("Proof pool drain Activity completion failed");
        }
        let mut response = response;
        if let Ok(value) = HeaderValue::from_str(&id) {
            response.headers_mut().insert("x-orbit-request-id", value);
        }
        response
    })
    .await
    .unwrap_or_else(|_| serialize(internal(), &request_id).0)
}

async fn admit(
    peer: SocketAddr,
    headers: &laravel::axum::http::HeaderMap,
    id: &str,
) -> laravel::Result<(Response, Value)> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(mut answer) => {
            answer.1["error"]["details"] = json!([]);
            return Ok(serialize(answer, id));
        }
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(serialize(answer, id));
    }
    if let Some(answer) = extension_refusal().await? {
        return Ok(serialize(answer, id));
    }
    let request = Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay: None,
        operation: Operation::ProofPoolDrain {},
    };
    let Some(response) = credential_admission::task_deadline::post(headers, &request).await else {
        return Ok(serialize(unavailable(), id));
    };
    let status = response.status();
    let Ok(bytes) = response.bytes().await else {
        return Ok(serialize(unavailable(), id));
    };
    let Ok(body) = serde_json::from_slice(&bytes) else {
        return Ok(serialize(unavailable(), id));
    };
    Ok(serialize((status, body, None), id))
}

pub(crate) async fn commit(caller: i64, id: &str) -> laravel::Result<Answer> {
    let store = gateway_db()?;
    let Some(caller) = store
        .query("select id, name from nodes where id=? and status='active'")
        .bind(caller)
        .select_one_as::<NodeRow>()
        .await?
    else {
        return Ok(error(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "The caller is not an active WireGuard peer.",
            json!([]),
        ));
    };
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(answer);
    }
    if let Some(answer) = extension_refusal().await? {
        return Ok(answer);
    }

    let at = laravel::time::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S+00:00")
        .to_string();
    let mut tx = store.begin().await?;
    let warm_ids = proof_warm_pool::begin_drain(&mut tx, &at).await?;
    crate::credential_admission::task_deadline::commit(tx).await?;

    for warm_id in warm_ids {
        let mut tx = store.begin().await?;
        let task_id = proof_warm_pool::claim_drop(&mut tx, warm_id).await?;
        let group_status = match task_id {
            Some(group) => {
                tx.query("select status from tasks where parent_id is null and id=?")
                    .bind(group)
                    .scalar::<String>()
                    .await?
            }
            None => None,
        };
        crate::credential_admission::task_deadline::commit(tx).await?;
        let Some(group) = task_id else {
            continue;
        };
        if !group_status
            .as_deref()
            .is_some_and(|status| status != "cancelled")
        {
            continue;
        }
        let replay = cancel_attempt_replay(&store, group).await?;
        match task_group_cancel::admit_for_caller(&caller, TRIGGER, group, replay, id, None, true)
            .await
        {
            Ok((status, _, _)) if status.is_success() => {}
            Ok((_, body, _)) => {
                let code = body["error"]["code"].as_str();
                if !matches!(
                    code,
                    Some("operation.target_busy" | "tasks.not_cancellable" | "tasks.group_closed")
                ) {
                    tracing::warn!(
                        warm_id,
                        group,
                        ?code,
                        "Proof pool drain could not discard warm copy"
                    );
                }
            }
            Err(err) => {
                tracing::warn!(
                    warm_id,
                    group,
                    %err,
                    "Proof pool drain failed to discard warm copy"
                );
            }
        }
    }

    let mut tx = store.begin().await?;
    let state = proof_warm_pool::state(&mut tx).await?;
    crate::credential_admission::task_deadline::commit(tx).await?;
    Ok((StatusCode::OK, json!({"data": state}), None))
}

async fn cancel_attempt_replay(
    store: &laravel::db::AnyConnection,
    group: i64,
) -> laravel::Result<Replay> {
    let copy = store
        .query("select id from instances where task_workspace_owner_id=? limit 1")
        .bind(group)
        .scalar::<i64>()
        .await?;
    let failed = match copy {
        Some(instance) => store
            .query(
                "select count(*) from operations where kind='instance.destroy'
                   and target_type='instance' and target_id=?
                   and status in ('failed','cancelled','interrupted')",
            )
            .bind(instance)
            .scalar::<i64>()
            .await?
            .unwrap_or_default(),
        None => 0,
    };
    let key = if failed == 0 {
        format!("proof:{group}:tasks.cancel")
    } else {
        format!("proof:{group}:tasks.cancel:{failed}")
    };
    let fingerprint = hex::encode(Sha256::digest(key.as_bytes()));
    Ok(Replay { key, fingerprint })
}

fn serialize((status, body, _): Answer, request: &str) -> (Response, Value) {
    let encoded = crate::php_json::encode(&body);
    let response = (
        status,
        [
            (header::CONTENT_TYPE.as_str(), "application/json"),
            ("x-orbit-request-id", request),
        ],
        encoded,
    )
        .into_response();
    (response, body)
}

fn unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "proof.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!([]),
    )
}

fn internal() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!([]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::Application;
    use laravel::config::{Env, database::ConnectionConfig};
    use laravel::db::sqlx::sqlite::SqliteConnectOptions;

    async fn setup_app() -> (tempfile::TempDir, Application) {
        let dir = tempfile::tempdir().unwrap();
        // SAFETY: nextest runs each test in its own process.
        unsafe {
            std::env::set_var("ORBIT_HOME", dir.path());
        }
        let path = dir.path().join("gateway.sqlite");
        let app = Application::configure()
            .replace_env(Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    ConnectionConfig::sqlite(
                        SqliteConnectOptions::new()
                            .filename(&path)
                            .create_if_missing(true),
                    ),
                );
                config.database.default = "gateway".into();
            })
            .create();
        app.boot().await.unwrap();
        app.scope(async || {
            let db = gateway_db().unwrap();
            for sql in [
                "create table nodes (id integer primary key, name text, status text, wireguard_ip text)",
                "create table node_roles (id integer primary key, node_id integer, role text, status text)",
                "create table node_access (id integer primary key, consumer_node_id integer, serving_node_id integer)",
                "create table projects (id integer primary key, repository_url text, review_and_merge integer not null default 0, merge_check text, source_access text)",
                "create table settings (id integer primary key, scope_type text, scope_id integer, key text, value text, is_secret integer not null default 0, created_at text, updated_at text, unique(scope_type, scope_id, key))",
                "create table tasks (id integer primary key, project_id integer, parent_id integer, taskable_id integer, taskable_type text, status text, pr_url text, pr_branch text, settled_at text, reserved_at text, capacity_wait_reason text, auto_queued_at text, updated_at text, ended_at text, assistance_requested integer default 0, assistance_kind text, assistance_question text, assistance_reason text, lines_added integer, lines_deleted integer, line_diff integer, type text)",
                "create table task_questions (task_id integer, status text, answer text, answered_at text, updated_at text)",
                "create table task_comments (id integer primary key, task_group_id integer, type text, commit_sha text)",
                "create table task_reviewed_commits (id integer primary key, task_id integer, sha text)",
                "create table instances (id integer primary key, project_id integer, node_id integer, name text, task_workspace_owner_id integer)",
                "create table instance_runtimes (id integer primary key, instance_id integer, node_id integer, incus_project text)",
                "create table proof_warm_copies (id integer primary key, task_id integer, node_id integer, seed_commit text, seed_taken_at text, dropped_at text, created_at text, updated_at text)",
                "create table operations (id integer primary key, operation_version integer, child_versions text, kind text, target_type text, target_id integer, node_id integer, lock_key text unique, input text, state text, status text, sequence integer, attempts integer, triggered_by text, request_id text, idempotency_key text, idempotency_fingerprint text, created_at text, updated_at text, result text, started_at text, finished_at text, current_step text, failed_step text, error_code text, cancel_requested_at text, swamp_run_id text)",
                "create table operation_idempotency_aliases (kind text, key text, operation_id integer, fingerprint text)",
                "create table rust_firewall_notices (type text, fleet integer, notice text)",
                "create table rust_broadcast_outbox (event text, channel text, snapshot text)",
                "insert into nodes (id, name, status, wireguard_ip) values (1, 'gateway', 'active', '10.44.0.1'), (2, 'ungranted', 'active', '10.44.0.209')",
                "insert into node_roles (node_id, role, status) values (1, 'gateway', 'active'), (1, 'swamp', 'active')",
                "insert into projects (id, repository_url) values (2, 'https://github.com/example/repo.git')",
                "insert into settings (scope_type, scope_id, key, value, is_secret) values ('gateway', 0, 'extension.tasks.enabled', '1', 0)",
            ] {
                db.query(sql).statement().await.unwrap();
            }
        })
        .await;
        (dir, app)
    }

    #[tokio::test]
    async fn drain_sets_flag_cancels_idle_warm_copy_and_preserves_running_proof_copy() {
        let (_dir, app) = setup_app().await;
        app.scope(async || {
            let db = gateway_db().unwrap();
            // Group 10: idle warm copy without live container (settles cleanly as proof-pool cancel).
            // Group 20: busy warm copy (held by open tasks.cancel, must be skipped without error).
            // Group 30: taken proof copy owned by proof.command (must remain in proof_copies).
            for sql in [
                "insert into tasks (id, project_id, parent_id, status) values (10, 2, null, 'reserved'), (20, 2, null, 'reserved'), (30, 2, null, 'running')",
                "insert into instances (id, project_id, node_id, name, task_workspace_owner_id) values (102, 2, 1, 'warm-20', 20), (103, 2, 1, 'proof-30', 30)",
                "insert into instance_runtimes (instance_id, incus_project) values (102, 'orbit-instances-nested'), (103, 'orbit-instances-nested')",
                "insert into proof_warm_copies (id, task_id, node_id, seed_commit, seed_taken_at) values (1, 10, 1, 'abc', '2026-01-01 00:00:00'), (2, 20, 1, 'abc', '2026-01-01 00:00:00')",
                "insert into operations (id, operation_version, child_versions, kind, target_type, target_id, node_id, lock_key, status, sequence, attempts, triggered_by) values (50, 1, '[]', 'tasks.cancel', 'task_group', 20, 1, 'task_group:20', 'running', 1, 0, 'proof-pool'), (51, 1, '[]', 'proof.command', 'task_group', 30, 1, null, 'running', 1, 0, 'gateway')",
            ] {
                db.query(sql).statement().await.unwrap();
            }

            let (status, body, _) = commit(1, "req-1").await.unwrap();
            assert_eq!(status, StatusCode::OK);
            assert!(body.get("meta").is_none());
            assert_eq!(
                body,
                json!({
                    "data": {
                        "drained": true,
                        "warm_copies": [102],
                        "proof_copies": [103],
                    }
                })
            );

            let (task_status,): (String,) = db
                .query("select status from tasks where id=10")
                .select_one_as()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(task_status, "cancelled");

            let (triggered_by, request_id, key): (String, Option<String>, String) = db
                .query("select triggered_by, request_id, idempotency_key from operations where kind='tasks.cancel' and target_id=10")
                .select_one_as()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(triggered_by, "proof-pool");
            assert_eq!(request_id, None);
            assert_eq!(key, "proof:10:tasks.cancel");

            let dropped: i64 = db
                .query("select count(*) from proof_warm_copies where dropped_at is not null")
                .scalar()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(dropped, 2);
        })
        .await;
    }

    #[tokio::test]
    async fn drain_refuses_caller_without_gateway_access_or_disabled_extension() {
        let (_dir, app) = setup_app().await;
        app.scope(async || {
            let db = gateway_db().unwrap();
            let (status, body, _) = commit(2, "req-ungranted").await.unwrap();
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(body["error"]["code"], "node_access.required");

            let flag = db
                .query("select value from settings where scope_type='gateway' and scope_id=0 and key='proof.warm_pool_drained'")
                .scalar::<String>()
                .await
                .unwrap();
            assert!(flag.is_none());

            db.query("update settings set value='0' where key='extension.tasks.enabled'")
                .statement()
                .await
                .unwrap();
            let (status, body, _) = commit(1, "req-disabled").await.unwrap();
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body["error"]["code"], "extension.disabled");
        })
        .await;
    }

    #[tokio::test]
    async fn cancel_attempt_replay_appends_failed_destroy_count() {
        let (_dir, app) = setup_app().await;
        app.scope(async || {
            let db = gateway_db().unwrap();
            db.query("insert into instances (id, project_id, node_id, name, task_workspace_owner_id) values (99, 2, 1, 'warm-99', 9)")
                .statement()
                .await
                .unwrap();
            let first = cancel_attempt_replay(&db, 9).await.unwrap();
            assert_eq!(first.key, "proof:9:tasks.cancel");

            db.query("insert into operations (id, operation_version, child_versions, kind, target_type, target_id, node_id, status, sequence, attempts, triggered_by) values (71, 1, '[]', 'instance.destroy', 'instance', 99, 1, 'failed', 1, 0, 'proof-pool'), (72, 1, '[]', 'instance.destroy', 'instance', 99, 1, 'succeeded', 1, 0, 'proof-pool')")
                .statement()
                .await
                .unwrap();
            let retry = cancel_attempt_replay(&db, 9).await.unwrap();
            assert_eq!(retry.key, "proof:9:tasks.cancel:1");
            assert_ne!(first.fingerprint, retry.fingerprint);
        })
        .await;
    }
}
