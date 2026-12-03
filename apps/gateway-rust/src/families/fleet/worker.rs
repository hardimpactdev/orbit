//! Private worker admission for Fleet rollout, reboot, CLI converge, and Conn Server rollout.
use std::{process::Stdio, time::Duration};

use laravel::axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

use crate::{
    activity_http::{Answer, error, gateway_db},
    credential_admission::Replay,
    engine,
    firewall::{now, operation_data},
    public_http::operation_replay,
};

const MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Rollout {
        node_ids: Option<Vec<i64>>,
    },
    Reboot {
        node_ids: Option<Vec<i64>>,
    },
    Cli {
        node_ids: Option<Vec<i64>>,
    },
    ConnServer {
        dry_run: bool,
        scope: String,
        node_ids: Option<Vec<i64>>,
        caller_name: Option<String>,
        version: Option<String>,
        withdraw: bool,
        canary_operation_id: Option<i64>,
        retry_operation_id: Option<i64>,
    },
}

#[derive(Deserialize)]
struct CaptureError {
    status: u16,
    code: String,
    message: String,
    #[serde(default)]
    details: Value,
}

#[derive(Deserialize)]
struct CaptureReply {
    ok: Option<bool>,
    error: Option<CaptureError>,
    kind: Option<String>,
    target_type: Option<String>,
    target_id: Option<i64>,
    node_id: Option<i64>,
    lock_node_id: Option<i64>,
    lock_key: Option<String>,
    triggered_by: Option<String>,
    swamp_workflow: Option<String>,
    input: Option<Value>,
    rust_plan: Option<Map<String, Value>>,
    instance_plan: Option<String>,
    record_result: Option<Value>,
    existing_operation_id: Option<i64>,
    stage_key: Option<String>,
    stage_fingerprint: Option<String>,
    continue_release_id: Option<i64>,
}

pub(crate) async fn admit(
    request_id: &str,
    replay: Option<&Replay>,
    request: Request,
) -> laravel::Result<Answer> {
    let payload = match &request {
        Request::Rollout { node_ids } => json!({"action": "rollout", "node_ids": node_ids}),
        Request::Reboot { node_ids } => json!({"action": "reboot", "node_ids": node_ids}),
        Request::Cli { node_ids } => json!({"action": "cli", "node_ids": node_ids}),
        Request::ConnServer {
            dry_run,
            scope,
            node_ids,
            caller_name,
            version,
            withdraw,
            canary_operation_id,
            retry_operation_id,
        } => json!({
            "action": "conn_server",
            "dry_run": dry_run,
            "scope": scope,
            "node_ids": node_ids,
            "caller_name": caller_name,
            "request_id": request_id,
            "version": version,
            "withdraw": withdraw,
            "canary_operation_id": canary_operation_id,
            "retry_operation_id": retry_operation_id,
        }),
    };

    let capture = match run_capture(&payload).await? {
        Ok(capture) => capture,
        Err(answer) => return Ok(answer),
    };
    admit_captured(request_id, replay, capture).await
}

async fn admit_captured(
    request_id: &str,
    replay: Option<&Replay>,
    capture: CaptureReply,
) -> laravel::Result<Answer> {
    let kind = capture
        .kind
        .as_deref()
        .ok_or_else(|| engine::fail("fleet capture omitted kind"))?;
    let lock_node_id = capture
        .lock_node_id
        .or(capture.node_id)
        .ok_or_else(|| engine::fail("fleet capture omitted lock_node_id"))?;

    let mut tx = gateway_db()?.begin().await?;
    tx.query("update nodes set id = id where id = ?")
        .bind(lock_node_id)
        .statement()
        .await?;

    if let Some(replay) = replay {
        match operation_replay(&mut tx, kind, &replay.key, &replay.fingerprint).await? {
            Ok(Some(id)) => {
                let data = operation_data(&mut tx, id, true).await?;
                tx.commit().await?;
                return Ok((
                    StatusCode::ACCEPTED,
                    json!({"data": data, "meta": {"request_id": request_id}}),
                    None,
                ));
            }
            Ok(None) => {}
            Err(answer) => return Ok(answer),
        }
    }

    let at = now();
    if let Some(existing_id) = capture.existing_operation_id {
        if let Some(replay) = replay {
            tx.query(
                "insert or ignore into operation_idempotency_aliases
                 (kind, key, fingerprint, operation_id)
                 values (?, ?, ?, ?)",
            )
            .bind(kind)
            .bind(&replay.key)
            .bind(&replay.fingerprint)
            .bind(existing_id)
            .statement()
            .await?;
        }
        let data = operation_data(&mut tx, existing_id, true).await?;
        tx.commit().await?;
        if let Some(release_id) = capture.continue_release_id {
            let _ = dispatch_continue_release(release_id).await;
        }
        return Ok((
            StatusCode::ACCEPTED,
            json!({"data": data, "meta": {"request_id": request_id}}),
            None,
        ));
    }

    if tx
        .query("select 1 from deprecated_operation_versions where kind = ? and version = 1")
        .bind(kind)
        .scalar::<i64>()
        .await?
        .is_some()
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.version_deprecated",
            "This Gateway cannot admit the selected Operation version.",
            json!({}),
        ));
    }

    if let Some(lock_key) = capture.lock_key.as_deref()
        && tx
            .query("select id from operations where lock_key = ? limit 1")
            .bind(lock_key)
            .scalar::<i64>()
            .await?
            .is_some()
    {
        return Ok(error(
            StatusCode::CONFLICT,
            "operation.target_busy",
            "Another Operation holds this target lock.",
            json!({}),
        ));
    }

    let target_type = capture.target_type.as_deref().unwrap_or("fleet");
    let target_id = capture
        .target_id
        .ok_or_else(|| engine::fail("fleet capture omitted target_id"))?;
    let node_id = capture
        .node_id
        .ok_or_else(|| engine::fail("fleet capture omitted node_id"))?;
    let input = capture
        .input
        .ok_or_else(|| engine::fail("fleet capture omitted input"))?;
    let triggered_by = capture.triggered_by.as_deref().unwrap_or("swamp");
    let primary_key = capture
        .stage_key
        .as_deref()
        .or_else(|| replay.map(|r| r.key.as_str()));
    let primary_fp = capture
        .stage_fingerprint
        .as_deref()
        .or_else(|| replay.map(|r| r.fingerprint.as_str()));

    let op_id = tx
        .query(
            "insert into operations
             (operation_version,child_versions,kind,target_type,target_id,node_id,lock_key,input,state,
              status,sequence,attempts,triggered_by,request_id,idempotency_key,idempotency_fingerprint,created_at,updated_at)
             values (1,'[]',?,?,?,?,?,?,?,'queued',1,0,?,?,?,?,?,?) returning id",
        )
        .bind(kind)
        .bind(target_type)
        .bind(target_id)
        .bind(node_id)
        .bind(capture.lock_key.as_deref())
        .bind(input.to_string())
        .bind("[]")
        .bind(triggered_by)
        .bind(request_id)
        .bind(primary_key)
        .bind(primary_fp)
        .bind(&at)
        .bind(&at)
        .insert_returning_id()
        .await?
        .ok_or_else(|| engine::fail("Fleet operation insert vanished"))?;

    if let (Some(stage_key), Some(replay)) = (capture.stage_key.as_deref(), replay)
        && stage_key != replay.key
    {
        tx.query(
            "insert or ignore into operation_idempotency_aliases
             (kind, key, fingerprint, operation_id)
             values (?, ?, ?, ?)",
        )
        .bind(kind)
        .bind(&replay.key)
        .bind(&replay.fingerprint)
        .bind(op_id)
        .statement()
        .await?;
    }

    crate::firewall_notices::operation(&mut tx, op_id, true, true).await?;

    let mut publish_engine = false;
    if let Some(result) = capture.record_result {
        tx.query(
            "update operations set status='succeeded', sequence=2, result=?, started_at=?, finished_at=?, lock_key=null, updated_at=? where id=?",
        )
        .bind(result.to_string())
        .bind(&at)
        .bind(&at)
        .bind(&at)
        .bind(op_id)
        .statement()
        .await?;
        crate::firewall_notices::operation(&mut tx, op_id, false, true).await?;
    } else if let Some(plan) = capture.rust_plan {
        let order: Vec<&str> = plan.keys().map(String::as_str).collect();
        let state = json!({
            "engine": {"owner": "rust", "plan": "receipt_plan", "order": order, "steps": plan},
            "swamp_run_id": format!("engine-{op_id}"),
        });
        tx.query("update operations set state=?, sequence=sequence+1, updated_at=? where id=?")
            .bind(state.to_string())
            .bind(&at)
            .bind(op_id)
            .statement()
            .await?;
        for (step_name, step_spec) in &plan {
            let step_node = step_spec["node"].as_i64().unwrap_or(node_id);
            tx.query(
                "insert into operation_engine_steps (operation_id, step, node_id, status, sends, created_at, updated_at)
                 values (?, ?, ?, 'pending', 0, ?, ?)",
            )
            .bind(op_id)
            .bind(step_name)
            .bind(step_node)
            .bind(&at)
            .bind(&at)
            .statement()
            .await?;
        }
        publish_engine = true;
    } else if let Some(instance_plan) = capture.instance_plan {
        let state = json!({
            "engine": {"owner": "rust", "instance_plan": instance_plan, "reboot_observations": []},
            "swamp_run_id": format!("engine-{op_id}"),
        });
        tx.query("update operations set state=?, sequence=sequence+1, updated_at=? where id=?")
            .bind(state.to_string())
            .bind(&at)
            .bind(op_id)
            .statement()
            .await?;
        publish_engine = true;
    } else {
        let workflow = capture.swamp_workflow.as_deref();
        crate::firewall_swamp::start(&mut tx, op_id, node_id, workflow).await?;
    }

    let data = operation_data(&mut tx, op_id, false).await?;
    tx.commit().await?;

    if publish_engine && let Err(err) = engine::publish_start(op_id).await {
        tracing::error!(operation = op_id, %err, "Fleet engine start publish failed");
    }
    if let Some(release_id) = capture.continue_release_id {
        let _ = dispatch_continue_release(release_id).await;
    }

    Ok((
        StatusCode::ACCEPTED,
        json!({"data": data, "meta": {"request_id": request_id}}),
        None,
    ))
}

async fn run_capture(payload: &Value) -> laravel::Result<Result<CaptureReply, Answer>> {
    let provider = std::env::var_os("ORBIT_RUST_CADDY_PROVIDER")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| engine::fail("ORBIT_RUST_CADDY_PROVIDER is not configured"))?;
    let php = std::env::var_os("ORBIT_RUST_CADDY_PHP")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/usr/bin/php"));
    let mut command = tokio::process::Command::new(php);
    command
        .arg(provider)
        .arg("fleet-capture")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(checkout) = std::env::var_os("ORBIT_GATEWAY_CHECKOUT").filter(|v| !v.is_empty()) {
        command.current_dir(checkout);
    }
    let mut child = command.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(&serde_json::to_vec(payload)?).await?;
        stdin.shutdown().await?;
    }
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| engine::fail("fleet-capture stdout unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| engine::fail("fleet-capture stderr unavailable"))?;
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut stdout_take = stdout.take(MAX_CAPTURE_BYTES as u64 + 1);
    let mut stderr_take = stderr.take(65536);
    let status = tokio::time::timeout(CAPTURE_TIMEOUT, async {
        let (_, _, status) = tokio::try_join!(
            stdout_take.read_to_end(&mut out),
            stderr_take.read_to_end(&mut err),
            child.wait()
        )?;
        Ok::<_, std::io::Error>(status)
    })
    .await
    .map_err(|_| engine::fail("fleet-capture timed out"))??;
    if !status.success() || out.len() > MAX_CAPTURE_BYTES {
        let msg = String::from_utf8_lossy(&err);
        tracing::error!(status = %status, stderr = %msg, "fleet-capture failed");
        return Err(engine::fail("fleet-capture failed"));
    }
    let reply: CaptureReply = serde_json::from_slice(&out)?;
    if let Some(err) = reply.error {
        let code = StatusCode::from_u16(err.status).unwrap_or(StatusCode::CONFLICT);
        let details = if err.details.is_null() {
            json!({})
        } else {
            err.details
        };
        return Ok(Err((
            code,
            json!({"error": {"code": err.code, "message": err.message, "details": details}}),
            None,
        )));
    }
    if reply.ok != Some(true) {
        return Err(engine::fail("fleet-capture returned unexpected shape"));
    }
    Ok(Ok(reply))
}

async fn dispatch_continue_release(release_id: i64) -> laravel::Result<()> {
    let Some(provider) = std::env::var_os("ORBIT_RUST_CADDY_PROVIDER").filter(|v| !v.is_empty())
    else {
        return Ok(());
    };
    let php = std::env::var_os("ORBIT_RUST_CADDY_PHP")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| std::ffi::OsString::from("/usr/bin/php"));
    let mut command = tokio::process::Command::new(php);
    command
        .arg(provider)
        .arg("fleet-continue-release")
        .arg(release_id.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(checkout) = std::env::var_os("ORBIT_GATEWAY_CHECKOUT").filter(|v| !v.is_empty()) {
        command.current_dir(checkout);
    }
    let _ = tokio::time::timeout(Duration::from_secs(10), command.status()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::{
        Application,
        config::{Env, database::ConnectionConfig},
        db::sqlx::{self, Connection as _, sqlite::SqliteConnectOptions},
    };

    async fn worker_test_app() -> (tempfile::TempDir, std::path::PathBuf, Application) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.sqlite");
        let opts = SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true);
        let mut conn = sqlx::SqliteConnection::connect_with(&opts).await.unwrap();
        // Matches 2027_03_27_000000_create_operation_idempotency_aliases_table.php strictly:
        // only (kind, key, fingerprint, operation_id).
        sqlx::raw_sql(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE nodes (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL,
                 wireguard_ip TEXT,
                 status TEXT,
                 user TEXT,
                 ssh_host_key_type TEXT,
                 ssh_host_key TEXT
             );
             CREATE TABLE node_roles (node_id INTEGER, role TEXT, status TEXT);
             CREATE TABLE deprecated_operation_versions (kind TEXT, version INTEGER);
             CREATE TABLE operations (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 operation_version INTEGER NOT NULL,
                 child_versions TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 target_type TEXT NOT NULL,
                 target_id INTEGER NOT NULL,
                 node_id INTEGER NOT NULL,
                 lock_key TEXT,
                 input TEXT NOT NULL,
                 state TEXT NOT NULL,
                 result TEXT,
                 status TEXT NOT NULL,
                 sequence INTEGER NOT NULL,
                 current_step TEXT,
                 failed_step TEXT,
                 error_code TEXT,
                 attempts INTEGER NOT NULL,
                 triggered_by TEXT NOT NULL,
                 request_id TEXT,
                 idempotency_key TEXT,
                 idempotency_fingerprint TEXT,
                 cancel_requested_at TEXT,
                 started_at TEXT,
                 finished_at TEXT,
                 created_at TEXT,
                 updated_at TEXT
             );
             CREATE TABLE operation_idempotency_aliases (
                 kind TEXT NOT NULL,
                 key TEXT NOT NULL,
                 fingerprint TEXT NOT NULL,
                 operation_id INTEGER NOT NULL REFERENCES operations(id) ON DELETE CASCADE,
                 PRIMARY KEY (kind, key)
             );
             CREATE INDEX operation_idempotency_aliases_operation_id_index
                 ON operation_idempotency_aliases (operation_id);
             CREATE TABLE rust_firewall_notices (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 type TEXT,
                 fleet INTEGER,
                 notice TEXT
             );
             CREATE TABLE rust_firewall_starts (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 operation_id INTEGER NOT NULL
             );
             INSERT INTO nodes VALUES (1, 'gateway', '10.44.0.1', 'active', 'orbit', 'ssh-ed25519', 'key');
             INSERT INTO node_roles VALUES (1, 'swamp', 'active');",
        )
        .execute(&mut conn)
        .await
        .unwrap();
        let db_path = path.clone();
        let app = Application::configure()
            .replace_env(Env::default())
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    ConnectionConfig::sqlite(SqliteConnectOptions::new().filename(db_path)),
                );
                config.database.default = "gateway".into();
            })
            .create();
        (dir, path, app)
    }

    #[tokio::test]
    async fn keyed_conn_server_release_stage_and_existing_operation_alias_writes_match_real_schema()
    {
        let (_dir, path, app) = worker_test_app().await;
        app.scope(async || {
            let client_replay = Replay {
                key: "client-stage-key-1".to_owned(),
                fingerprint: "fp-client-1".to_owned(),
            };
            let stage_capture = CaptureReply {
                ok: Some(true),
                error: None,
                kind: Some("fleet.conn_server_rollout".to_owned()),
                target_type: Some("fleet".to_owned()),
                target_id: Some(1),
                node_id: Some(1),
                lock_node_id: Some(1),
                lock_key: None,
                triggered_by: Some("operator".to_owned()),
                swamp_workflow: Some("operation-fleet-conn-server-rollout".to_owned()),
                input: Some(json!({"scope": "canary", "release_stage": "canary"})),
                rust_plan: None,
                instance_plan: None,
                record_result: Some(json!({"outcome": "dry_run"})),
                existing_operation_id: None,
                stage_key: Some("conn-server-release:stage:canary".to_owned()),
                stage_fingerprint: Some("fp-stage-canary".to_owned()),
                continue_release_id: None,
            };

            // Site 2: new release-stage admission inserts client key alias into operation_idempotency_aliases.
            let (status, body, _) = admit_captured(
                "11111111-2222-4333-8444-555555555551",
                Some(&client_replay),
                stage_capture,
            )
            .await
            .unwrap();
            assert_eq!(status, StatusCode::ACCEPTED);
            let op_id = body["data"]["id"].as_i64().unwrap();

            // Replaying with the client key resolves through operation_idempotency_aliases.
            let mut tx = gateway_db().unwrap().begin().await.unwrap();
            let replayed = operation_replay(
                &mut tx,
                "fleet.conn_server_rollout",
                "client-stage-key-1",
                "fp-client-1",
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(replayed, Some(op_id));
            let conflict = operation_replay(
                &mut tx,
                "fleet.conn_server_rollout",
                "client-stage-key-1",
                "fp-other",
            )
            .await
            .unwrap();
            assert!(conflict.is_err());
            tx.commit().await.unwrap();

            // Site 1: reusing an existing release-stage operation with another client key inserts alias too.
            let second_replay = Replay {
                key: "client-stage-key-2".to_owned(),
                fingerprint: "fp-client-2".to_owned(),
            };
            let existing_capture = CaptureReply {
                ok: Some(true),
                error: None,
                kind: Some("fleet.conn_server_rollout".to_owned()),
                target_type: Some("fleet".to_owned()),
                target_id: Some(1),
                node_id: Some(1),
                lock_node_id: Some(1),
                lock_key: None,
                triggered_by: Some("operator".to_owned()),
                swamp_workflow: Some("operation-fleet-conn-server-rollout".to_owned()),
                input: Some(json!({"scope": "canary", "release_stage": "canary"})),
                rust_plan: None,
                instance_plan: None,
                record_result: None,
                existing_operation_id: Some(op_id),
                stage_key: None,
                stage_fingerprint: None,
                continue_release_id: None,
            };
            let (status2, body2, _) = admit_captured(
                "11111111-2222-4333-8444-555555555552",
                Some(&second_replay),
                existing_capture,
            )
            .await
            .unwrap();
            assert_eq!(status2, StatusCode::ACCEPTED);
            assert_eq!(body2["data"]["id"].as_i64(), Some(op_id));
        })
        .await;

        let mut conn =
            sqlx::SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
                .await
                .unwrap();
        let aliases: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT kind, key, fingerprint, operation_id FROM operation_idempotency_aliases ORDER BY key",
        )
        .fetch_all(&mut conn)
        .await
        .unwrap();
        assert_eq!(
            aliases,
            vec![
                (
                    "fleet.conn_server_rollout".to_owned(),
                    "client-stage-key-1".to_owned(),
                    "fp-client-1".to_owned(),
                    1,
                ),
                (
                    "fleet.conn_server_rollout".to_owned(),
                    "client-stage-key-2".to_owned(),
                    "fp-client-2".to_owned(),
                    1,
                ),
            ]
        );
    }
}
