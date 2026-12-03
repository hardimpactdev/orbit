//! Stop a selected Task Operation through its recorded owner.

use std::{process::Stdio, time::Duration};

use laravel::axum::http::StatusCode;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command};

use crate::{
    activity_http::{Answer, error, gateway_db},
    engine,
};

/// Called by credential-worker admission with no SQLite writer held. A live
/// holder must confirm its end before the caller can admit a conflicting write.
pub async fn stop(
    operation: i64,
    group: i64,
    subtask: Option<i64>,
) -> laravel::Result<Option<Answer>> {
    let store = gateway_db()?;
    let Some((status, rust)) = store.query(
        "select status, coalesce(json_extract(state,'$.engine.owner')='rust', 0) as rust
         from operations where id=? and target_type='task_group' and target_id=? and kind<>'tasks.cancel'
           and (? is null or json_extract(input,'$.subtask')=?)")
        .bind(operation).bind(group).bind(subtask).bind(subtask)
        .select_one_as::<(String,bool)>().await?
    else {
        return Ok(Some(unavailable()));
    };

    let terminal = if rust {
        if engine::TERMINAL.contains(&status.as_str()) {
            return Ok(None);
        }
        let mut tx = store.begin().await?;
        let updated = tx
            .query(
                "update operations set cancel_requested_at=?,sequence=sequence+1,updated_at=?
             where id=? and json_extract(state,'$.engine.owner')='rust'
               and status in ('queued','running','waiting') and cancel_requested_at is null",
            )
            .bind(engine::now())
            .bind(engine::now())
            .bind(operation)
            .statement()
            .await?;
        if updated.rows_affected() != 0 {
            crate::firewall_notices::operation(&mut tx, operation, false, true).await?;
        }
        tx.commit().await?;
        engine::advance(operation, false).await?;
        store
            .query("select status from operations where id=?")
            .bind(operation)
            .scalar::<String>()
            .await?
            .is_some_and(|status| engine::TERMINAL.contains(&status.as_str()))
    } else {
        match stop_through_php(operation, group, subtask).await {
            Ok(terminal) => terminal,
            Err(answer) => return Ok(Some(answer)),
        }
    };
    Ok((!terminal).then(|| error(
        StatusCode::CONFLICT,
        "operation.target_busy",
        "The group's running Operation was asked to stop; retry this request when it has ended.",
        json!({"operation_id":operation}),
    )))
}

#[derive(Deserialize)]
struct OwnerReply {
    status: u16,
    terminal: Option<bool>,
    error: Option<Value>,
}

async fn stop_through_php(
    operation: i64,
    group: i64,
    subtask: Option<i64>,
) -> Result<bool, Answer> {
    // The credential worker starts its local Gateway CLI under the same service
    // account and configuration. IDs travel in argv. No listener or token is involved.
    let mut command = Command::new("/opt/orbit-runtime/current/php/8.5/bin/php");
    command
        .args([
            "artisan",
            "operations:cancel-php-task-owner",
            "--no-interaction",
            "--no-ansi",
        ])
        .arg(operation.to_string())
        .arg(group.to_string());
    if let Some(subtask) = subtask {
        command.arg(format!("--subtask={subtask}"));
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| unavailable())?;
    let stdout = child.stdout.take().ok_or_else(unavailable)?;
    let buffer = tokio::time::timeout(Duration::from_secs(8), async {
        const LIMIT: u64 = 8192;
        let mut buffer = Vec::new();
        stdout.take(LIMIT + 1).read_to_end(&mut buffer).await.ok()?;
        if buffer.len() as u64 > LIMIT || !child.wait().await.ok()?.success() {
            return None;
        }
        Some(buffer)
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(unavailable)?;
    parse_reply(&buffer)
}

fn parse_reply(bytes: &[u8]) -> Result<bool, Answer> {
    let reply: OwnerReply = serde_json::from_slice(bytes).map_err(|_| unavailable())?;
    if reply.status == 200 {
        return reply.terminal.ok_or_else(unavailable);
    }
    let status = StatusCode::from_u16(reply.status).map_err(|_| unavailable())?;
    let body = reply
        .error
        .filter(Value::is_object)
        .ok_or_else(unavailable)?;
    if !status.is_client_error() && !status.is_server_error() {
        return Err(unavailable());
    }
    Err((status, json!({"error":body}), None))
}

fn unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "tasks.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_terminal_and_running_replies_and_refuses_malformed_output() {
        assert!(parse_reply(br#"{"status":200,"terminal":true}"#).unwrap());
        assert!(!parse_reply(br#"{"status":200,"terminal":false}"#).unwrap());
        let reply = parse_reply(br#"{"status":409,"error":{"code":"operation.owner_changed"}}"#)
            .unwrap_err();
        assert_eq!(reply.0, StatusCode::CONFLICT);
        assert_eq!(reply.1["error"]["code"], "operation.owner_changed");
        assert!(parse_reply(br#"{"status":200}"#).is_err());
    }

    #[tokio::test]
    async fn queued_rust_task_operation_settles_on_its_own_handler() -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let path = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .with_config(move |config, _| {
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(path),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table operations(id integer primary key, kind text, target_type text, target_id integer,
                    status text, sequence integer, input text, state text, cancel_requested_at text, lock_key text,
                    current_step text, failed_step text, started_at text, finished_at text, error_code text,
                    result text, updated_at text)",
                "create table rust_firewall_notices(type text, fleet integer, notice text)",
            ] {
                db.query(sql).statement().await?;
            }
            db.query("insert into operations(id,kind,target_type,target_id,status,sequence,input,state,lock_key)
                      values (1,'tasks.pr_ready','task_group',2,'queued',1,?,?,'task_group:2')")
                .bind(json!({"group_id":2,"repository":"owner/repo","pr_number":3,
                    "head_sha":"a".repeat(40),"mode":"automatic"}).to_string())
                .bind(json!({"swamp_run_id":"engine-1", "engine":{"owner":"rust","local_plan":"tasks.pr_ready.r1",
                    "start_pending":true,"base_ref":"main","deadline_ms":engine::now_ms()+60_000}}).to_string())
                .statement().await?;
            assert!(stop(1, 2, None).await?.is_none());
            assert_eq!(db.query("select status from operations where id=1 and cancel_requested_at is not null and lock_key is null")
                .scalar::<String>().await?.as_deref(), Some("cancelled"));
            Ok(())
        }).await
    }
}
