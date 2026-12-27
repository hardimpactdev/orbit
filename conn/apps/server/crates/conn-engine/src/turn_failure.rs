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
}
