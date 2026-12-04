use orbit_executor_core::action::Action;
use orbit_nats::machine::Outcome;
use serde_json::{Value, json};

use super::{
    destroy::{LABELS, guard_evidence, postgres_input, run_evidence},
    engine as worker,
};

const KIND: &str = "database.import";

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: KIND,
    fence: |intent| Some(format!("database_server:{}", intent["server_id"].as_i64()?)),
    steps: &[
        worker::StepDefinition {
            name: "inspect-run",
            action: Action::DockerContainerRead,
            budget_ms: 30_000,
            resend_ms: 10_000,
            order_input: |intent, _| {
                Ok(json!({
                    "name": intent["container"].as_str().ok_or_else(intent_invalid)?,
                    "labels": LABELS, "timeout_seconds": 5, "replay": "first"
                }))
            },
            evidence: run_evidence,
            failure_code: failure,
        },
        worker::StepDefinition {
            name: "guard-database",
            action: Action::PostgresDatabaseGuard,
            budget_ms: 90_000,
            resend_ms: 40_000,
            order_input: postgres_input,
            evidence: guard_evidence,
            failure_code: failure,
        },
        worker::StepDefinition {
            name: "load-dump",
            action: Action::PostgresPlainLoad,
            budget_ms: 90_000,
            resend_ms: 40_000,
            order_input: |intent, previous| {
                let mut input = postgres_input(intent, previous)?;
                input["path"] = json!(intent["file"].as_str().ok_or_else(intent_invalid)?);
                input["file_account"] =
                    json!(intent["file_account"].as_str().ok_or_else(intent_invalid)?);
                Ok(input)
            },
            evidence: loaded,
            failure_code: failure,
        },
    ],
    project: |_, _, proof| Box::pin(async move { Ok(proof.clone()) }),
    project_failure: Some(|_, _, _, _, _| Box::pin(async { Ok("Load the dump") })),
};

fn intent_invalid() -> laravel::Error {
    laravel::abort_with(500, "database.import_intent_invalid")
}

fn failure(code: Option<&str>) -> &'static str {
    match code {
        Some("postgres.dump_file_refused") => "database.import_file_refused",
        Some("postgres.load_login_failed") => "database.import_login_failed",
        Some("postgres.load_not_empty") => "database.not_empty",
        _ => "database.import_failed",
    }
}

fn loaded(_: &Value, _: Option<&Value>, outcome: Outcome) -> Option<Value> {
    let Outcome::Output { stdout } = outcome else {
        return None;
    };
    let read: Value = serde_json::from_str(&stdout).ok()?;
    let bytes = read["bytes_read"].as_u64()?;
    let tables = read["tables"].as_u64()?;
    (read["exit_code"] == 0
        && (1..=2 * 1024 * 1024).contains(&bytes)
        && (1..=128).contains(&tables))
    .then(|| json!({"exit_code":0, "bytes_read":bytes, "tables":tables}))
}
