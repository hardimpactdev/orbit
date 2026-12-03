use super::{engine as worker, read};
use orbit_executor_core::action::Action;
use serde_json::json;

pub(super) static ENGINE: worker::Definition = worker::Definition {
    kind: "database.write",
    fence: read::fence,
    steps: &[
        read::INSPECT,
        worker::StepDefinition {
            name: "write-row",
            action: Action::PostgresRowUpdate,
            budget_ms: 60_000,
            resend_ms: 35_000,
            order_input: |intent, previous| {
                Ok(json!({
                    "run":read::run(intent, previous, 5432)?,"database":intent["database"],
                    "schema":intent["schema"],"table":intent["table"],
                    "key_column":intent["key_column"],"value_column":intent["value_column"],
                }))
            },
            evidence: |_, _, outcome| {
                let output = read::output(outcome)?;
                let count = output["row_count"].as_u64().filter(|count| *count <= 1)?;
                (output["committed"] == true)
                    .then_some(json!({"backend":"active","row_count":count,"truncated":false}))
            },
            failure_code: |code| {
                if code == Some("postgres.write_outcome_unknown") {
                    "database.write_outcome_unknown"
                } else {
                    "database.query_failed"
                }
            },
        },
    ],
    project: read::project_result,
    project_failure: Some(|_, _, _, _, _| Box::pin(async { Ok("Run the write") })),
};
