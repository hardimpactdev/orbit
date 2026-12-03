use serde_json::{Value, json};

pub(super) enum TerminalOutcome<'a> {
    Succeeded,
    Failed(Option<&'a str>),
    Interrupted(Option<&'a str>),
    Cancelled,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct MissingOrigin;

pub(super) fn project(
    intent: &Value,
    outcome: TerminalOutcome<'_>,
) -> Result<Value, MissingOrigin> {
    match outcome {
        TerminalOutcome::Succeeded => {
            let resource = match intent.get("forwarder") {
                Some(forwarder) if !forwarder.is_null() => forwarder,
                _ => intent,
            };
            let origin = resource["origin"].as_str().ok_or(MissingOrigin)?;
            Ok(json!({"origin": origin}))
        }
        TerminalOutcome::Failed(code) | TerminalOutcome::Interrupted(code) => {
            Ok(json!({"error_code": code}))
        }
        TerminalOutcome::Cancelled => Ok(json!({})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_projects_the_admitted_resource_origin() {
        let mut intent = json!({"origin": "http://192.0.2.1:8080"});
        assert_eq!(
            project(&intent, TerminalOutcome::Succeeded).unwrap(),
            intent
        );
        intent["forwarder"] = json!({"origin": "http://192.0.2.2:8080"});
        assert_eq!(
            project(&intent, TerminalOutcome::Succeeded).unwrap(),
            intent["forwarder"]
        );
        intent["forwarder"] = json!({});
        assert_eq!(
            project(&intent, TerminalOutcome::Succeeded),
            Err(MissingOrigin)
        );
    }

    #[test]
    fn other_terminal_outcomes_do_not_require_a_successful_origin() {
        let intent = json!({});
        let code = "failed";
        for (outcome, result) in [
            (
                TerminalOutcome::Failed(Some(code)),
                json!({"error_code": code}),
            ),
            (
                TerminalOutcome::Interrupted(None),
                json!({"error_code": null}),
            ),
            (TerminalOutcome::Cancelled, json!({})),
        ] {
            assert_eq!(project(&intent, outcome).unwrap(), result);
        }
    }
}
