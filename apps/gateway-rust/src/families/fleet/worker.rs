//! Private worker admission for Fleet rollout, reboot, CLI converge, and Conn Server rollout.
use std::{process::Stdio, time::Duration};

use crate::families::receipt_plan::{self, CapturedStep};
use laravel::axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
    rust_plan: Option<Vec<CapturedStep>>,
    budget_seconds: Option<i64>,
    publication_nodes: Option<Vec<i64>>,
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
                 (operation_id, kind, key, fingerprint) values (?, ?, ?, ?)",
            )
            .bind(existing_id)
            .bind(kind)
            .bind(&replay.key)
            .bind(&replay.fingerprint)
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

    if let Some(answer) = maintenance_conflict(&mut tx, kind).await? {
        return Ok(answer);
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
             (operation_id, kind, key, fingerprint) values (?, ?, ?, ?)",
        )
        .bind(op_id)
        .bind(kind)
        .bind(&replay.key)
        .bind(&replay.fingerprint)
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
        receipt_plan::bind_capture(
            &mut tx,
            op_id,
            kind,
            capture
                .lock_key
                .as_deref()
                .ok_or_else(|| engine::fail("missing Fleet fence"))?,
            capture
                .budget_seconds
                .ok_or_else(|| engine::fail("missing Fleet budget"))?,
            plan,
        )
        .await?;
        publish_engine = true;
    } else if let Some(instance_plan) = capture.instance_plan {
        receipt_plan::bind_state(
            &mut tx,
            op_id,
            capture
                .budget_seconds
                .ok_or_else(|| engine::fail("missing reboot budget"))?,
            json!({"instance_plan":instance_plan,"reboot_observations":[]}),
        )
        .await?;
        publish_engine = true;
    } else {
        if matches!(kind, "fleet.rollout" | "fleet.cli_converge") {
            for node in capture
                .publication_nodes
                .ok_or_else(|| engine::fail("missing Fleet lease targets"))?
            {
                let acquired = tx.query("insert into fleet_publication_leases (node_id, operation_id) values (?, ?) on conflict(node_id) do nothing")
                    .bind(node).bind(op_id).statement().await?;
                if acquired.rows_affected() != 1 {
                    return Ok(error(
                        StatusCode::CONFLICT,
                        "operation.target_busy",
                        "A Node publication is already running.",
                        json!({}),
                    ));
                }
            }
        }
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

async fn maintenance_conflict(
    tx: &mut laravel::db::AnyTransaction<'_>,
    kind: &str,
) -> laravel::Result<Option<Answer>> {
    if !matches!(kind, "fleet.reboot" | "fleet.rollout") {
        return Ok(None);
    }
    let busy = |code, message| Some(error(StatusCode::CONFLICT, code, message, json!({})));
    if tx.query("select id from operations where kind='fleet.reboot' and status not in ('succeeded','failed','cancelled','interrupted') limit 1")
        .scalar::<i64>().await?.is_some() {
        return Ok(if kind == "fleet.reboot" { busy("fleet.reboot_busy", "A fleet reboot pass is already running.") }
            else { busy("fleet.rollout_busy", "A fleet reboot pass is running.") });
    }
    let rollout = tx
        .query(
            "select id from operations where status in ('queued','running','waiting') and
        (kind='fleet.rollout' or json_extract(input,'$._converge.intent.automatic')=1) limit 1",
        )
        .scalar::<i64>()
        .await?
        .is_some();
    if kind == "fleet.rollout" {
        return Ok(if rollout {
            busy(
                "fleet.rollout_busy",
                "A fleet maintenance Operation is running.",
            )
        } else {
            None
        });
    }
    // GatewayRelease::awaitingPublication allows a queued automatic release to wait alongside a reboot.
    let release = tx.query("select id from gateway_releases where outcome in ('running','queued') and
        not coalesce(outcome='queued' and trigger='auto' and json_extract(phases,'$.publication.outcome')='waiting'
        and json_type(phases,'$.publication.since')='text' and json_type(phases,'$.publication.alerted') in ('true','false'), 0) limit 1")
        .scalar::<i64>().await?.is_some();
    Ok(if rollout || release {
        busy(
            "fleet.reboot_waiting",
            "A fleet rollout or a Gateway release runs; the pass waits for it.",
        )
    } else {
        None
    })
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
