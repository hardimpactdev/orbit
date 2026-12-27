//! Why a failed run failed, for Orbit's task workflow: the shared [`TurnFailureReason`] of its stored failure.
//!
//! The provider's mapper decided it from the provider's structured error and left it in `reason`
//! (`conn_provider_support::turn_failure`). A failure without one names at most a cause that does not pass by itself:
//! nothing here reads its message, code or reset time as a reason to try again.

use conn_provider_support::turn_failure::TurnFailureReason as Reason;
use serde_json::{Value, json};

/// The typed reason of a stored failure. Anything without evidence is [`Reason::Unknown`].
pub(crate) fn reason(failure: &Value) -> Reason {
    // The engine's own finding, whatever the provider said before the kernel killed it.
    if failure["code"] == "oom_kill" {
        return Reason::ProcessExited;
    }
    if let Some(reason) = failure["reason"].as_str() {
        return Reason::parse(reason);
    }
    match failure["class"].as_str() {
        Some("usage_limit") => Reason::QuotaExhausted,
        Some("permission_error") => Reason::AuthFailed,
        Some("validation_error") => Reason::Fatal,
        _ => Reason::Unknown,
    }
}

/// What a sidecar reads of one run: its status and, once it failed, why. Never the failure's message.
pub(crate) fn run_state(thread_id: &str, run: &Value, failure: Option<&Value>) -> Value {
    let mut state = json!({
        "threadId": thread_id,
        "runId": run["id"],
        "status": run["status"],
        "completedAt": run["completedAt"],
    });
    if run["status"] == "failed" {
        let failure = failure.unwrap_or(&Value::Null);
        state["errorClass"] = failure["class"].clone();
        state["errorCode"] = failure["code"].clone();
        state["errorReason"] = json!(reason(failure));
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `turn_failure_roundtrip`: only the mapper's own reason can name a passing cause.
    #[test]
    fn turn_failure_roundtrip_reads_the_mappers_reason_only() {
        for stamped in Reason::ALL {
            // Nothing beside it changes it: not a class, a code, a retry hint, a reset time or a message.
            let failure = json!({"reason": stamped, "class": "usage_limit", "code": "api_error_503",
                "retryable": false, "resetAt": "2026-12-27T12:00:00.000Z", "message": "Try again at 3:00 PM."});
            assert_eq!(reason(&failure), *stamped);
        }
        for (failure, want) in [
            (
                json!({"reason": "server_error", "code": "oom_kill"}),
                Reason::ProcessExited,
            ),
            (json!({"reason": "a_later_reason"}), Reason::Unknown),
            (
                json!({"class": "usage_limit", "code": "api_error_429", "retryable": true}),
                Reason::QuotaExhausted,
            ),
            (json!({"class": "permission_error"}), Reason::AuthFailed),
            (json!({"class": "validation_error"}), Reason::Fatal),
            (
                json!({"class": "provider_error", "code": "api_error_529", "retryable": true}),
                Reason::Unknown,
            ),
            (
                json!({"class": "transport_error", "code": "NETWORK_ERROR", "retryable": true}),
                Reason::Unknown,
            ),
            (
                json!({"message": "529 overloaded, please retry"}),
                Reason::Unknown,
            ),
            (Value::Null, Reason::Unknown),
        ] {
            assert_eq!(reason(&failure), want, "{failure}");
        }
    }

    /// `turn_failure_roundtrip`: the account reports a spent window only after the run failed. The stored reason of that
    /// exact run changes, whether the message holds a reset time, a shared allowance or neither.
    #[test]
    fn turn_failure_roundtrip_stores_a_late_account_report_whatever_the_message_says() {
        use crate::commands::{IdleWrite, RunEnd, finish_run_as};
        use crate::runner::RunFailure;
        use crate::store::{Draft, Store};
        use conn_contract::from_json;
        use conn_provider_codex::mapper::{Mapper, Out};
        use conn_provider_codex::protocol::Inbound;
        use conn_provider_codex::status::AccountLimit;
        use conn_provider_support::ids::SystemEnv;

        let selection = json!({"instanceId": "codex", "model": "gpt-6-luna"});
        let app_thread = json!({
            "createdBy": "user", "creationSource": "web", "id": "t", "projectId": "p1",
            "title": "T", "providerInstanceId": "codex", "modelSelection": selection,
            "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
            "worktreePath": null, "activeProviderThreadId": null,
            "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": "t"},
            "forkedFrom": null, "createdAt": "x", "updatedAt": "x", "archivedAt": null,
        });
        let provider_thread = json!({
            "id": "pt1", "driver": "codex", "providerInstanceId": "codex", "providerSessionId": "s1",
            "appThreadId": "t", "ownerNodeId": null,
            "nativeThreadRef": {"driver": "codex", "nativeId": "th", "strength": "strong"},
            "nativeConversationHeadRef": null, "status": "idle", "firstRunOrdinal": null,
            "lastRunOrdinal": null, "handoffIds": [], "forkedFrom": null, "createdAt": "x", "updatedAt": "x",
        });
        let reset = "2036-01-01T00:00:00.000Z";
        for message in [
            "Too many requests.",
            "Too many requests. Try again at Jan 1st, 2099 3:00 PM.",
            "This user has reached their Subscription Sharing usage limit",
        ] {
            for (limit, want) in [
                (
                    AccountLimit {
                        spent: true,
                        reset: Some(reset.into()),
                    },
                    "quota_exhausted",
                ),
                (
                    AccountLimit {
                        spent: true,
                        reset: None,
                    },
                    "quota_exhausted",
                ),
                (AccountLimit::default(), "rate_limited"),
            ] {
                let mut mapper = Mapper::new(SystemEnv);
                mapper.begin_turn(
                    "th",
                    &conn_provider::TurnInput {
                        context_window: None,
                        native_thread_has_turns: None,
                        restart_continuation_of_run_id: None,
                        app_context: vec![],
                        app_thread: from_json(app_thread.clone()).unwrap(),
                        thread_id: "t".into(),
                        run_id: "run".into(),
                        run_ordinal: 1,
                        provider_turn_ordinal: 1,
                        attempt_id: "a1".into(),
                        root_node_id: "root".into(),
                        provider_thread: from_json(provider_thread.clone()).unwrap(),
                        message: conn_provider::TurnMessage::user("m".into(), "hi".into(), vec![]),
                        model_selection: from_json(selection.clone()).unwrap(),
                        runtime_policy: from_json(json!({"runtimeMode": "full-access",
                            "interactionMode": "default", "cwd": "/tmp"}))
                        .unwrap(),
                    },
                );
                let _ = mapper.turn_start_result("th", &json!({"turn": {"id": "tu"}}));
                let events = |outs: Vec<Out>| -> Vec<Value> {
                    outs.into_iter()
                        .filter_map(|out| match out {
                            Out::Event(event) => Some(serde_json::to_value(event).unwrap()),
                            _ => None,
                        })
                        .collect()
                };
                let failed = events(mapper.handle(Inbound::from_value(json!({
                    "method": "turn/completed", "params": {"threadId": "th", "turn": {"id": "tu", "status": "failed",
                        "error": {"message": message, "codexErrorInfo": "rateLimitExceeded"}}}}))));
                let end = failed
                    .iter()
                    .find(|e| e["type"] == "turn.terminal")
                    .unwrap();

                // Only this message holds a time, so the late report meets an error that already shows one.
                assert_eq!(
                    end["failure"]["resetAt"].is_string(),
                    message.contains("Try again at")
                );

                let mut store = Store::open(std::path::Path::new(":memory:")).unwrap();
                let mut tx = store.tx().unwrap();
                let mut thread = app_thread.clone();
                thread["id"] = json!("t");
                tx.append(Draft::new("t", "thread.created", thread))
                    .unwrap();
                tx.append(Draft::new(
                    "t",
                    "run.updated",
                    json!({"id": "run", "threadId": "t", "status": "running",
                    "ordinal": 1, "rootNodeId": "root", "providerThreadId": "pt1"}),
                ))
                .unwrap();
                let failure = RunFailure {
                    detail: end["failure"].clone(),
                    retry: None,
                };
                finish_run_as(
                    &mut tx,
                    "t",
                    "run",
                    "failed",
                    "failed",
                    Some(failure),
                    None,
                    IdleWrite::TurnEnd,
                    RunEnd::Settled,
                )
                .unwrap();
                for late in events(mapper.update_limit(limit.clone())) {
                    tx.append(Draft::new(
                        "t",
                        "turn-item.updated",
                        late["turnItem"].clone(),
                    ))
                    .unwrap();
                }
                tx.commit(None).unwrap();
                let run = store.reader().thread_run("t", "run").unwrap().unwrap();
                assert_eq!(run["errorReason"], want, "{message} {limit:?}");
            }
        }
    }
}
