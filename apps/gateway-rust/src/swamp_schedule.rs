//! Schedule workflow mutations over the Swamp CLI's authenticated server transport.

use std::{
    io::{Seek, Write},
    process::Stdio,
    time::Duration,
};

use crate::activity_http::{Answer, error};
use laravel::axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command};
use uuid::Uuid;

// Swamp can take 15 seconds to connect and 30 seconds to answer each request.
const CLI_TIMEOUT: Duration = Duration::from_secs(45);
pub(crate) const REMOVE_TRIGGER_TIMEOUT: Duration = Duration::from_secs(47);
pub(crate) const CONTROL_TIMEOUT: Duration = Duration::from_secs(184);

pub(crate) const REMOVE_TRIGGER: &str = "/engine/schedule/remove-trigger";

pub(crate) const CONTROL: &str = "/engine/schedule/workflow-control";

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Control {
    Publish {
        schedule: Uuid,
        workflow: Option<Uuid>,
        content: serde_json::Map<String, Value>,
        command: String,
        calendar: Option<String>,
    },
    SetTrigger {
        schedule: Uuid,
        calendar: String,
    },
    Destroy {
        schedule: Uuid,
        published: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    CalendarInvalid,
    Unavailable,
}

impl Failure {
    fn status(self) -> laravel::axum::http::StatusCode {
        match self {
            Self::CalendarInvalid => laravel::axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            Self::Unavailable => laravel::axum::http::StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Published {
    workflow: Uuid,
}

pub(crate) async fn publish(control: &Control) -> Result<(), Answer> {
    let reply = crate::credential_admission::post(CONTROL, control, CONTROL_TIMEOUT)
        .await
        .ok_or_else(publish_unavailable)?;
    match reply.status() {
        StatusCode::OK => reply
            .json::<Published>()
            .await
            .map(|_| ())
            .map_err(|_| publish_unavailable()),
        StatusCode::UNPROCESSABLE_ENTITY => Err(calendar_invalid()),
        _ => Err(publish_unavailable()),
    }
}

pub(crate) fn publish_unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "swamp.schedule_publish_unavailable",
        "Swamp did not confirm the Schedule workflow change.",
        json!({}),
    )
}

pub(crate) fn calendar_invalid() -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "schedule.calendar_invalid",
        "Swamp refused the Schedule calendar.",
        json!({}),
    )
}

pub(crate) async fn control(
    laravel::axum::Json(control): laravel::axum::Json<Control>,
) -> Result<laravel::axum::Json<Value>, laravel::axum::http::StatusCode> {
    let worker = laravel::resolve::<Worker>()
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let result = match control {
        Control::Publish {
            schedule,
            workflow,
            content,
            command,
            calendar,
        } => worker
            .publish(schedule, workflow, content, &command, calendar.as_deref())
            .await
            .map(|workflow| json!(Published { workflow })),
        Control::SetTrigger { schedule, calendar } => worker
            .set_trigger(schedule, &calendar)
            .await
            .map(|()| json!({"ready": true})),
        Control::Destroy {
            schedule,
            published,
        } => {
            let schedule = schedule.to_string();
            if worker.remove_trigger(&schedule).await
                && (!published || worker.delete_workflow(&schedule).await)
                && worker.delete_command(&schedule).await
            {
                Ok(json!({"ready": true}))
            } else {
                Err(Failure::Unavailable)
            }
        }
    }
    .map_err(Failure::status)?;
    Ok(laravel::axum::Json(result))
}

/// Registered exclusively on the private engine worker.
pub(crate) struct Worker;

pub(crate) async fn remove_trigger(
    laravel::axum::Json(id): laravel::axum::Json<uuid::Uuid>,
) -> laravel::axum::Json<bool> {
    laravel::axum::Json(match laravel::resolve::<Worker>().await {
        Ok(worker) => worker.remove_trigger(&id.to_string()).await,
        Err(_) => false,
    })
}

impl Worker {
    pub(crate) async fn remove_trigger(&self, id: &str) -> bool {
        let workflow = format!("schedule-{id}");
        self.run(&["workflow", "trigger", "remove", &workflow], None)
            .await
    }

    pub(crate) async fn delete_workflow(&self, id: &str) -> bool {
        let workflow = format!("schedule-{id}");
        self.run(
            &["workflow", "delete", &workflow, "--force"],
            Some(&workflow),
        )
        .await
    }

    pub(crate) async fn delete_command(&self, id: &str) -> bool {
        let command = format!("schedule-command-{id}");
        self.run(
            &[
                "vault",
                "delete",
                "orbit-control-inputs",
                &command,
                "--force",
            ],
            None,
        )
        .await
    }

    async fn set_trigger(&self, id: Uuid, calendar: &str) -> Result<(), Failure> {
        let workflow = format!("schedule-{id}");
        let reply = run_checked(
            &[
                "workflow",
                "trigger",
                "set",
                &workflow,
                "--schedule",
                calendar,
            ],
            None,
            None,
        )
        .await?;
        serde_json::from_slice::<Value>(&reply)
            .is_ok_and(|value| {
                value["workflowName"] == workflow && value["entry"]["schedule"] == calendar
            })
            .then_some(())
            .ok_or(Failure::Unavailable)
    }

    async fn publish(
        &self,
        id: Uuid,
        workflow: Option<Uuid>,
        mut content: serde_json::Map<String, Value>,
        command: &str,
        calendar: Option<&str>,
    ) -> Result<Uuid, Failure> {
        let name = format!("schedule-{id}");
        let key = format!("schedule-command-{id}");
        let vault = laravel::resolve::<orbit_gateway::swamp_vault::VaultTransport>()
            .await
            .map_err(|_| Failure::Unavailable)?;
        vault
            .put("orbit-control-inputs", &key, command)
            .await
            .map_err(|_| Failure::Unavailable)?;
        let workflow = match workflow {
            Some(id) => id,
            None => {
                let reply = run_checked(&["workflow", "create", &name], None, None).await?;
                let record: Value =
                    serde_json::from_slice(&reply).map_err(|_| Failure::Unavailable)?;
                if record["name"] != name {
                    return Err(Failure::Unavailable);
                }
                record["id"]
                    .as_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .ok_or(Failure::Unavailable)?
            }
        };
        content.insert("id".into(), json!(workflow));
        content.insert("name".into(), json!(name));
        let content = serde_json::to_vec(&content).map_err(|_| Failure::Unavailable)?;
        run_checked(
            &["workflow", "edit", &workflow.to_string()],
            Some(&content),
            None,
        )
        .await?;
        // A rejected trigger still leaves a published workflow that destroy must remove.
        let saved = crate::activity_http::gateway_db()
            .map_err(|_| Failure::Unavailable)?
            .query("update schedules set swamp_workflow_id=?,updated_at=datetime('now') where id=?")
            .bind(workflow.to_string())
            .bind(id.to_string())
            .statement()
            .await
            .map_err(|_| Failure::Unavailable)?;
        if saved.rows_affected() != 1 {
            return Err(Failure::Unavailable);
        }
        match calendar {
            Some(calendar) => self.set_trigger(id, calendar).await?,
            None => {
                if !self.remove_trigger(&id.to_string()).await {
                    return Err(Failure::Unavailable);
                }
            }
        }
        Ok(workflow)
    }

    async fn run(&self, args: &[&str], deleting_workflow: Option<&str>) -> bool {
        run_checked(args, None, Some(deleting_workflow))
            .await
            .is_ok()
    }
}

async fn run_checked(
    args: &[&str],
    input: Option<&[u8]>,
    absent: Option<Option<&str>>,
) -> Result<Vec<u8>, Failure> {
    let server = std::env::var_os("SWAMP_SERVE_URL")
        .filter(|value| !value.is_empty())
        .ok_or(Failure::Unavailable)?;
    let vault = laravel::resolve::<orbit_gateway::swamp_vault::VaultTransport>()
        .await
        .map_err(|_| Failure::Unavailable)?;
    let token = vault.cli_token_file().map_err(|_| Failure::Unavailable)?;
    let stdin = match input {
        Some(content) => {
            let mut file = tempfile::tempfile().map_err(|_| Failure::Unavailable)?;
            file.write_all(content).map_err(|_| Failure::Unavailable)?;
            file.rewind().map_err(|_| Failure::Unavailable)?;
            Stdio::from(file)
        }
        None => Stdio::null(),
    };
    let mut child = Command::new("/usr/local/lib/orbit-swamp/swamp-env")
        .arg("swamp")
        .args(args)
        .args(["--json", "--quiet", "--no-telemetry", "--server"])
        .arg(server)
        .arg("--token-file")
        .arg(token.path())
        .env_remove("SWAMP_SERVER_TOKEN_FILE")
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| Failure::Unavailable)?;
    let stdout = child.stdout.take().ok_or(Failure::Unavailable)?;
    let stderr = child.stderr.take().ok_or(Failure::Unavailable)?;
    tokio::time::timeout(CLI_TIMEOUT, async {
        let (reply, diagnostic) = tokio::try_join!(read(stdout, 65_536), read(stderr, 8192))
            .map_err(|_| Failure::Unavailable)?;
        if child
            .wait()
            .await
            .map_err(|_| Failure::Unavailable)?
            .success()
        {
            Ok(reply)
        } else if absent.is_some_and(|workflow| acceptable_absence(&diagnostic, workflow)) {
            Ok(Vec::new())
        } else if calendar_rejected(&diagnostic) {
            Err(Failure::CalendarInvalid)
        } else {
            Err(Failure::Unavailable)
        }
    })
    .await
    .unwrap_or(Err(Failure::Unavailable))
}

fn calendar_rejected(diagnostic: &[u8]) -> bool {
    let Ok(diagnostic) = std::str::from_utf8(diagnostic) else {
        return false;
    };
    let diagnostic = match diagnostic.split_once('\n') {
        Some((banner, payload)) if banner.trim_start().starts_with("Remote ") => payload,
        _ => diagnostic,
    };
    let Ok(error) = serde_json::from_str::<Value>(diagnostic) else {
        return false;
    };
    matches!(
        error["code"].as_str(),
        Some("workflow_trigger_set_failed" | "workflow_edit_failed")
    )
}

async fn read(stream: impl tokio::io::AsyncRead + Unpin, limit: u64) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if stream.take(limit + 1).read_to_end(&mut bytes).await? as u64 > limit {
        return Err(std::io::Error::other("Swamp CLI output exceeded its limit"));
    }
    Ok(bytes)
}

fn acceptable_absence(diagnostic: &[u8], deleting_workflow: Option<&str>) -> bool {
    let Ok(diagnostic) = std::str::from_utf8(diagnostic) else {
        return false;
    };
    // The pinned CLI prints its Remote banner on stderr before the JSON error.
    let diagnostic = match diagnostic.split_once('\n') {
        Some((banner, payload)) if banner.trim_start().starts_with("Remote ") => payload,
        _ => diagnostic,
    };
    let Ok(error) = serde_json::from_str::<Value>(diagnostic) else {
        return false;
    };
    error["code"] == "not_found"
        || deleting_workflow.is_some_and(|name| {
            error["code"] == "workflow_delete_failed"
                && (error["message"] == format!("Workflow not found: {name}")
                    || error["error"]
                        == format!(
                            "Server reported workflow_delete_failed: Workflow not found: {name}"
                        ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_confirmed_absence_can_replace_a_successful_reply() {
        assert!(acceptable_absence(br#"{"code":"not_found"}"#, None));
        assert!(acceptable_absence(
            b"     Remote   wss://127.0.0.1\n{\n  \"code\": \"not_found\"\n}",
            None,
        ));
        let missing =
            br#"{"code":"workflow_delete_failed","message":"Workflow not found: schedule-copy"}"#;
        assert!(acceptable_absence(missing, Some("schedule-copy")));
        assert!(!acceptable_absence(missing, Some("schedule-other")));
        assert!(!acceptable_absence(missing, None));
        assert!(!acceptable_absence(
            br#"{"code":"auth_gate_blocked"}"#,
            None
        ));
        assert!(!acceptable_absence(
            b"workflow not found",
            Some("schedule-copy")
        ));
    }
}
