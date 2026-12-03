//! Schedule workflow mutations over the Swamp CLI's authenticated server transport.

use std::{process::Stdio, time::Duration};

use serde_json::Value;
use tokio::{io::AsyncReadExt, process::Command};

pub(crate) const REMOVE_TRIGGER: &str = "/engine/schedule/remove-trigger";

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

    async fn run(&self, args: &[&str], deleting_workflow: Option<&str>) -> bool {
        run(args, deleting_workflow).await
    }
}

pub(crate) async fn has_workflow(id: &str, name: &str) -> bool {
    let (Some(server), Some(token)) = (
        std::env::var_os("SWAMP_SERVE_URL").filter(|value| !value.is_empty()),
        std::env::var_os("SWAMP_SERVER_TOKEN_FILE").filter(|value| !value.is_empty()),
    ) else {
        return false;
    };
    let mut command = Command::new("swamp");
    command
        .args([
            "workflow",
            "get",
            id,
            "--json",
            "--quiet",
            "--no-telemetry",
            "--server",
        ])
        .arg(server)
        .arg("--token-file")
        .arg(token)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let Some(stdout) = child.stdout.take() else {
        return false;
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        const MAX_OUTPUT: u64 = 131_072;
        let mut output = Vec::new();
        if stdout
            .take(MAX_OUTPUT + 1)
            .read_to_end(&mut output)
            .await
            .is_err()
            || output.len() as u64 > MAX_OUTPUT
            || !child.wait().await.is_ok_and(|status| status.success())
        {
            return false;
        }
        let Ok(reply) = serde_json::from_slice::<Value>(&output) else {
            return false;
        };
        let outer = reply
            .get("workflow")
            .or_else(|| reply.get("data"))
            .unwrap_or(&reply);
        let workflow = outer.get("workflow").unwrap_or(outer);
        workflow["id"].as_str() == Some(id) && workflow["name"].as_str() == Some(name)
    })
    .await
    .unwrap_or(false)
}

async fn run(args: &[&str], deleting_workflow: Option<&str>) -> bool {
    let (Some(server), Some(token)) = (
        std::env::var_os("SWAMP_SERVE_URL").filter(|value| !value.is_empty()),
        std::env::var_os("SWAMP_SERVER_TOKEN_FILE").filter(|value| !value.is_empty()),
    ) else {
        return false;
    };
    let mut command = Command::new("swamp");
    command
        .args(args)
        .args(["--json", "--quiet", "--no-telemetry", "--server"])
        .arg(server)
        .arg("--token-file")
        .arg(token)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let Ok(mut child) = command.spawn() else {
        return false;
    };
    let Some(stderr) = child.stderr.take() else {
        return false;
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        const MAX_DIAGNOSTIC: u64 = 8192;
        let mut diagnostic = Vec::new();
        if stderr
            .take(MAX_DIAGNOSTIC + 1)
            .read_to_end(&mut diagnostic)
            .await
            .is_err()
            || diagnostic.len() as u64 > MAX_DIAGNOSTIC
        {
            return false;
        }
        child.wait().await.is_ok_and(|status| status.success())
            || acceptable_absence(&diagnostic, deleting_workflow)
    })
    .await
    .unwrap_or(false)
}

fn acceptable_absence(diagnostic: &[u8], deleting_workflow: Option<&str>) -> bool {
    let Ok(error) = serde_json::from_slice::<Value>(diagnostic) else {
        return false;
    };
    error["code"] == "not_found"
        || deleting_workflow.is_some_and(|name| {
            error["code"] == "workflow_delete_failed"
                && error["message"] == format!("Workflow not found: {name}")
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_confirmed_absence_can_replace_a_successful_reply() {
        assert!(acceptable_absence(br#"{"code":"not_found"}"#, None));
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
