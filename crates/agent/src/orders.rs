//! What the Linux and the macOS agent both do with an order's result.

use orbit_proto::{ActionError, ActionResult, action};

/// Redacts `Err` output and the named command-output fields in `Ok` results
/// ([`orbit_redact::COMMAND_OUTPUT_FIELDS`]) with [`orbit_redact::redact_credentials`] before they
/// enter the journal or reach the Hub. Data results stay intact and keep their own redaction
/// rules (for example, `database.read` redacts only its connection password plus `redact_text`).
pub(crate) fn finalize(
    id: uuid::Uuid,
    kind: &str,
    result: Result<serde_json::Value, ActionError>,
) -> ActionResult {
    match result {
        Ok(mut output) => {
            orbit_redact::redact_command_output(kind, &mut output);
            ActionResult::success(id, output)
        }
        // One place for every action: a failed step's output can carry a secret, and the error reaches the Hub.
        Err(error) => ActionResult::failure(
            id,
            error.map_message(|text| orbit_redact::redact_credentials(&text)),
        ),
    }
}

/// Whether `order` succeeded at `node.remove` and the agent should stop itself once the Hub
/// has the answer.
pub fn should_stop_self(kind: &str, result: &ActionResult) -> bool {
    kind == action::NODE_REMOVE && result.ok
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn finalized_instance_check_redacts_project_and_deliverable_output() {
        use orbit_proto::instance_check::Checked;
        let result = finalize(
            uuid::Uuid::new_v4(),
            action::INSTANCE_CHECK,
            Ok(json!({
                "exit_code": 1, "project_exit_code": 0, "output": "project TOKEN=synthetic",
                "objective_results": [
                    {"id": "lint", "status": "passed", "exit_code": 0, "seconds": 0.1,
                     "output": "lint TOKEN=synthetic"}
                ],
                "deliverables": [
                    {"id": "test", "command": "TOKEN=fixture cargo test", "status": "passed",
                     "exit_code": 0, "seconds": 1.0, "output": "tests TOKEN=synthetic"},
                    {"id": "fmt", "command": "cargo fmt", "status": "failed",
                     "exit_code": 1, "seconds": 0.5, "output": "format TOKEN=synthetic"}
                ]
            })),
        );
        assert!(result.ok);
        let checked: Checked = serde_json::from_value(result.output).unwrap();
        assert_eq!(checked.output, "project TOKEN=[REDACTED]");
        assert_eq!(checked.objective_results[0].output, "lint TOKEN=[REDACTED]");
        assert_eq!(checked.deliverables[0].output, "tests TOKEN=[REDACTED]");
        assert_eq!(checked.deliverables[1].output, "format TOKEN=[REDACTED]");
    }

    #[test]
    fn stop_self_runs_only_for_a_succeeded_node_remove() {
        let ok = ActionResult::success(uuid::Uuid::nil(), json!({"stopping": true}));
        let failed = ActionResult::failure(uuid::Uuid::nil(), "node.busy");
        assert!(should_stop_self(action::NODE_REMOVE, &ok));
        assert!(!should_stop_self(action::NODE_REMOVE, &failed));
        assert!(!should_stop_self(action::NODE_SETUP, &ok));
        assert!(!should_stop_self(action::PING, &ok));
    }
}
