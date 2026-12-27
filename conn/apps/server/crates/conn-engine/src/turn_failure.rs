//! Why a failed run failed, for Orbit's task workflow: the shared [`TurnFailureReason`] from the structured fields of
//! the provider's failure (`class`, `code`, `retryable`, `resetAt`).
//!
//! The message is never read. A cause counts as passing only on positive evidence: a code its provider sets for that
//! cause, with nothing beside it that disagrees. `retryable: false` always wins, and a code derived from a CLI's
//! printed text (Antigravity's) is no evidence, so it stays unknown.

use orbit_hub_shared_operations::turn_failure::TurnFailureReason as Reason;
use serde_json::{Value, json};

/// The typed reason of a stored provider failure. Anything without evidence is [`Reason::Unknown`].
pub(crate) fn reason(failure: &Value) -> Reason {
    let class = failure["class"].as_str().unwrap_or_default();
    let code = failure["code"].as_str().unwrap_or_default();
    let refused = failure["retryable"] == false;
    let positive = failure["retryable"] == true;
    let status = code
        .strip_prefix("api_error_")
        .and_then(|status| status.parse::<u16>().ok());
    // A passing cause that its own provider says not to try again is a conflict.
    let passing = |reason| if refused { Reason::Unknown } else { reason };

    match (class, code) {
        (_, "oom_kill" | "claude_process_exited" | "codex_process_exited") => Reason::ProcessExited,
        ("permission_error", _)
        | (_, "unauthorized" | "authentication_failed" | "VALIDATION_REQUIRED") => {
            Reason::AuthFailed
        }
        ("validation_error", _) => Reason::Fatal,
        // A limit is temporary only when the provider named no window, no reset and no veto.
        (
            "usage_limit",
            "api_error_429" | "rateLimitExceeded" | "responseTooManyFailedAttempts",
        ) if positive && failure["resetAt"].is_null() => Reason::RateLimited,
        ("usage_limit", _) => Reason::QuotaExhausted,
        (
            "provider_error",
            "prompt_too_long" | "blocking_limit" | "rapid_refill_breaker" | "contextWindowExceeded",
        ) => Reason::ContextExhausted,
        ("provider_error", "budget_exhausted" | "sessionBudgetExceeded") => Reason::QuotaExhausted,
        ("provider_error", "serverOverloaded" | "internalServerError") => {
            passing(Reason::ServerError)
        }
        // Codex names the status apart, and its mapper keeps what it says about another try in `retryable`.
        ("provider_error", "responseTooManyFailedAttempts") if positive => Reason::ServerError,
        (
            "provider_error" | "transport_error",
            "httpConnectionFailed"
            | "responseStreamConnectionFailed"
            | "responseStreamDisconnected",
        ) if positive => Reason::TransportLost,
        ("transport_error", "connection_lost") if positive => Reason::TransportLost,
        (
            "provider_error",
            "badRequest"
            | "cyberPolicy"
            | "sandboxError"
            | "threadRollbackFailed"
            | "activeTurnNotSteerable"
            | "image_error"
            | "malformed_tool_use_exhausted"
            | "structured_output_retry_exhausted"
            | "tool_deferred_unavailable"
            | "error_max_turns"
            | "error_max_budget_usd"
            | "error_max_structured_output_retries"
            | "INVALID_THINKING_SIGNATURE"
            | "invalid_encrypted_content",
        ) => Reason::Fatal,
        ("provider_error", _) => match status {
            Some(401 | 403) => Reason::AuthFailed,
            Some(500..=599) => passing(Reason::ServerError),
            Some(status @ 400..=499) if !matches!(status, 408 | 429) => Reason::Fatal,
            _ => Reason::Unknown,
        },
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

    /// `turn_failure_roundtrip`, Conn's half: what each provider's structured failure means.
    #[test]
    fn turn_failure_roundtrip_classifies_structured_evidence_only() {
        let secret = "Bearer synthetic-secret: 529 overloaded, please retry";
        let of = |class: &str, code: Value, retryable: Value, reset: Value| {
            reason(
                &json!({"class": class, "code": code, "retryable": retryable, "resetAt": reset,
                "message": secret}),
            )
        };
        let reset = json!("2026-12-27T12:00:00.000Z");
        for (class, code, retryable, reset_at, want) in [
            // A temporary 429 against a spent window: the reset or the veto tells them apart.
            (
                "usage_limit",
                json!("api_error_429"),
                json!(true),
                Value::Null,
                Reason::RateLimited,
            ),
            (
                "usage_limit",
                json!("rateLimitExceeded"),
                json!(true),
                Value::Null,
                Reason::RateLimited,
            ),
            (
                "usage_limit",
                json!("api_error_429"),
                json!(true),
                reset,
                Reason::QuotaExhausted,
            ),
            (
                "usage_limit",
                json!("api_error_429"),
                json!(false),
                Value::Null,
                Reason::QuotaExhausted,
            ),
            (
                "usage_limit",
                json!("api_error_429"),
                Value::Null,
                Value::Null,
                Reason::QuotaExhausted,
            ),
            (
                "usage_limit",
                json!("usageLimitExceeded"),
                json!(true),
                Value::Null,
                Reason::QuotaExhausted,
            ),
            (
                "usage_limit",
                json!("QUOTA_EXHAUSTED"),
                json!(true),
                Value::Null,
                Reason::QuotaExhausted,
            ),
            // Server errors.
            (
                "provider_error",
                json!("api_error_500"),
                Value::Null,
                Value::Null,
                Reason::ServerError,
            ),
            (
                "provider_error",
                json!("api_error_529"),
                json!(true),
                Value::Null,
                Reason::ServerError,
            ),
            (
                "provider_error",
                json!("serverOverloaded"),
                Value::Null,
                Value::Null,
                Reason::ServerError,
            ),
            (
                "provider_error",
                json!("api_error_503"),
                json!(false),
                Value::Null,
                Reason::Unknown,
            ),
            (
                "provider_error",
                json!("responseTooManyFailedAttempts"),
                json!(true),
                Value::Null,
                Reason::ServerError,
            ),
            (
                "provider_error",
                json!("responseTooManyFailedAttempts"),
                Value::Null,
                Value::Null,
                Reason::Unknown,
            ),
            // A lost connection.
            (
                "transport_error",
                json!("connection_lost"),
                json!(true),
                Value::Null,
                Reason::TransportLost,
            ),
            (
                "provider_error",
                json!("responseStreamDisconnected"),
                json!(true),
                Value::Null,
                Reason::TransportLost,
            ),
            (
                "provider_error",
                json!("httpConnectionFailed"),
                json!(false),
                Value::Null,
                Reason::Unknown,
            ),
            (
                "transport_error",
                json!("claude_request_unanswered"),
                json!(false),
                Value::Null,
                Reason::Unknown,
            ),
            // Antigravity's codes come from printed text.
            (
                "transport_error",
                json!("NETWORK_ERROR"),
                json!(true),
                Value::Null,
                Reason::Unknown,
            ),
            (
                "provider_error",
                json!("UNAVAILABLE"),
                json!(true),
                Value::Null,
                Reason::Unknown,
            ),
            // An exit alone is no cause, whatever its retry hint says.
            (
                "transport_error",
                json!("claude_process_exited"),
                json!(true),
                Value::Null,
                Reason::ProcessExited,
            ),
            (
                "transport_error",
                json!("codex_process_exited"),
                Value::Null,
                Value::Null,
                Reason::ProcessExited,
            ),
            (
                "provider_error",
                json!("oom_kill"),
                Value::Null,
                Value::Null,
                Reason::ProcessExited,
            ),
            (
                "provider_error",
                json!("prompt_too_long"),
                Value::Null,
                Value::Null,
                Reason::ContextExhausted,
            ),
            (
                "provider_error",
                json!("contextWindowExceeded"),
                Value::Null,
                Value::Null,
                Reason::ContextExhausted,
            ),
            (
                "provider_error",
                json!("api_error_401"),
                Value::Null,
                Value::Null,
                Reason::AuthFailed,
            ),
            (
                "provider_error",
                json!("unauthorized"),
                Value::Null,
                Value::Null,
                Reason::AuthFailed,
            ),
            (
                "permission_error",
                Value::Null,
                Value::Null,
                Value::Null,
                Reason::AuthFailed,
            ),
            (
                "provider_error",
                json!("api_error_400"),
                Value::Null,
                Value::Null,
                Reason::Fatal,
            ),
            (
                "validation_error",
                Value::Null,
                json!(true),
                Value::Null,
                Reason::Fatal,
            ),
            // Nothing to go on, or a class and a code that do not belong together.
            (
                "provider_error",
                Value::Null,
                json!(true),
                Value::Null,
                Reason::Unknown,
            ),
            (
                "provider_error",
                json!("api_error_429"),
                json!(true),
                Value::Null,
                Reason::Unknown,
            ),
            (
                "transport_error",
                json!("api_error_503"),
                json!(true),
                Value::Null,
                Reason::Unknown,
            ),
            (
                "a_later_class",
                json!("api_error_503"),
                json!(true),
                Value::Null,
                Reason::Unknown,
            ),
        ] {
            assert_eq!(
                of(class, code.clone(), retryable.clone(), reset_at),
                want,
                "{class} {code} {retryable}"
            );
        }
        for missing in [
            Value::Null,
            json!({}),
            json!({"message": secret}),
            json!("text"),
        ] {
            assert_eq!(reason(&missing), Reason::Unknown);
        }
    }
}
