//! The typed reason of a failed turn, as a provider's mapper records it in the failure's `reason`.
//!
//! A mapper decides it from the provider's own structured error alone: its error kind, HTTP status and reported usage
//! windows. The failure's `class`, `message`, `code` and `resetAt` are for people and for the limit wait, and some of
//! them are read from text, so none of them decides the reason.

pub use orbit_hub_shared_operations::turn_failure::TurnFailureReason;

/// What the HTTP status of a provider's answer says. A 429 is a passing limit unless the mapper knows of a spent window.
#[must_use]
pub fn of_status(status: u64) -> TurnFailureReason {
    match status {
        401 | 403 => TurnFailureReason::AuthFailed,
        429 => TurnFailureReason::RateLimited,
        500..=599 => TurnFailureReason::ServerError,
        408 => TurnFailureReason::Unknown,
        400..=499 => TurnFailureReason::Fatal,
        _ => TurnFailureReason::Unknown,
    }
}
