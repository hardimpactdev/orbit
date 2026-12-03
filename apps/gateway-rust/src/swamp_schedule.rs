//! Schedule workflow mutations over the Swamp CLI's authenticated server transport.

use std::{
    io::{Seek, Write},
    process::Stdio,
    time::Duration,
};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{io::AsyncReadExt, process::Command};
use uuid::Uuid;

// Swamp can take 15 seconds to connect and 30 seconds to answer each request.
const CLI_TIMEOUT: Duration = Duration::from_secs(45);
pub(crate) const REMOVE_TRIGGER_TIMEOUT: Duration = Duration::from_secs(47);

pub(crate) const REMOVE_TRIGGER: &str = "/engine/schedule/remove-trigger";

pub(crate) const CONTROL: &str = "/engine/schedule/workflow-control";

#[derive(Deserialize)]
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

pub(crate) async fn control(
    laravel::axum::Json(control): laravel::axum::Json<Control>,
) -> Result<laravel::axum::Json<Value>, laravel::axum::http::StatusCode> {
    use laravel::axum::http::StatusCode;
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
        } => {
            let workflow = worker
                .publish(schedule, workflow, content, &command, calendar.as_deref())
                .await;
            workflow.map(|workflow| json!({"workflow": workflow}))
        }
        Control::SetTrigger { schedule, calendar } => worker
            .set_trigger(schedule, &calendar)
            .await
            .then(|| json!({"ready": true})),
        Control::Destroy {
            schedule,
            published,
        } => {
            let schedule = schedule.to_string();
            (worker.remove_trigger(&schedule).await
                && (!published || worker.delete_workflow(&schedule).await)
                && worker.delete_command(&schedule).await)
                .then(|| json!({"ready": true}))
        }
    }
    .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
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

    async fn set_trigger(&self, id: Uuid, calendar: &str) -> bool {
        let workflow = format!("schedule-{id}");
        let Some(reply) = run(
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
        .await
        else {
            return false;
        };
        serde_json::from_slice::<Value>(&reply).is_ok_and(|value| {
            value["workflowName"] == workflow && value["entry"]["schedule"] == calendar
        })
    }

    async fn publish(
        &self,
        id: Uuid,
        workflow: Option<Uuid>,
        mut content: serde_json::Map<String, Value>,
        command: &str,
        calendar: Option<&str>,
    ) -> Option<Uuid> {
        let name = format!("schedule-{id}");
        let key = format!("schedule-command-{id}");
        run(
            &["vault", "put", "orbit-control-inputs", &key, "--force"],
            Some(command.as_bytes()),
            None,
        )
        .await?;
        let workflow = match workflow {
            Some(id) => id,
            None => {
                let reply = run(&["workflow", "create", &name], None, None).await?;
                let record: Value = serde_json::from_slice(&reply).ok()?;
                if record["name"] != name {
                    return None;
                }
                Uuid::parse_str(record["id"].as_str()?).ok()?
            }
        };
        content.insert("id".into(), json!(workflow));
        content.insert("name".into(), json!(name));
        let content = serde_json::to_vec(&content).ok()?;
        run(
            &["workflow", "edit", &workflow.to_string()],
            Some(&content),
            None,
        )
        .await?;
        let armed = match calendar {
            Some(calendar) => self.set_trigger(id, calendar).await,
            None => self.remove_trigger(&id.to_string()).await,
        };
        armed.then_some(workflow)
    }

    async fn run(&self, args: &[&str], deleting_workflow: Option<&str>) -> bool {
        run(args, None, Some(deleting_workflow)).await.is_some()
    }
}

async fn run(args: &[&str], input: Option<&[u8]>, absent: Option<Option<&str>>) -> Option<Vec<u8>> {
    let server = std::env::var_os("SWAMP_SERVE_URL").filter(|value| !value.is_empty())?;
    let token = std::env::var_os("SWAMP_SERVER_TOKEN_FILE").filter(|value| !value.is_empty())?;
    let stdin = match input {
        Some(content) => {
            let mut file = tempfile::tempfile().ok()?;
            file.write_all(content).ok()?;
            file.rewind().ok()?;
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
        .arg(token)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let stderr = child.stderr.take()?;
    tokio::time::timeout(CLI_TIMEOUT, async {
        let (reply, diagnostic) =
            tokio::try_join!(read(stdout, 65_536), read(stderr, 8192)).ok()?;
        if child.wait().await.ok()?.success() {
            Some(reply)
        } else if absent.is_some_and(|workflow| acceptable_absence(&diagnostic, workflow)) {
            Some(Vec::new())
        } else {
            None
        }
    })
    .await
    .ok()
    .flatten()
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
