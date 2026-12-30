//! Why a Conn run failed, as Conn Server tells Orbit's task workflow.
//!
//! Conn Server decides the reason from its provider's structured error, never from message text, and sends it with
//! the run's failure event and with the run's state (`/api/orbit/*`). [`TurnFailureReason::transient`] is the one rule
//! for what may be tried again. A reason this build does not know reads as [`TurnFailureReason::Unknown`], and a
//! missing one means the same, so an older or a newer peer never causes a retry.

use serde::{Deserialize, Serialize};

/// Why a run failed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TurnFailureReason {
    /// The provider answered 429 with no usage window spent.
    RateLimited,
    /// The provider answered with a server error or was overloaded.
    ServerError,
    /// The connection to the provider was lost.
    TransportLost,
    /// The provider's process ended during the run. Alone, it says nothing about the cause.
    ProcessExited,
    /// The conversation no longer fits the model's context.
    ContextExhausted,
    /// The account's usage window or allowance is spent.
    QuotaExhausted,
    /// The provider refused the credential or needs a person to sign in.
    AuthFailed,
    /// The Instance, its Conn Server or the thread is gone. Set by the Hub, never by Conn Server.
    InstanceUnavailable,
    /// The provider refused the request itself, so the same request fails again.
    Fatal,
    /// The run was interrupted or cancelled in Conn without a failure. Set by the Hub, never by Conn Server.
    Stopped,
    /// The run made no progress, or its work did not settle, for longer than the Hub waits. Set by the Hub.
    Stalled,
    /// Conn could not say how the run's work ended. Set by the Hub.
    Unconfirmed,
    /// The turn's prompt could not be prepared, or Conn refused or did not acknowledge it. Set by the Hub.
    DispatchFailed,
    /// The run delivered the commit its task started from. Set by the Hub.
    NoChanges,
    /// No structured evidence, conflicting evidence, or a reason this build does not know.
    #[default]
    #[serde(other)]
    Unknown,
}

impl TurnFailureReason {
    /// Every reason, in order.
    pub const ALL: &'static [Self] = &[
        Self::RateLimited,
        Self::ServerError,
        Self::TransportLost,
        Self::ProcessExited,
        Self::ContextExhausted,
        Self::QuotaExhausted,
        Self::AuthFailed,
        Self::InstanceUnavailable,
        Self::Fatal,
        Self::Stopped,
        Self::Stalled,
        Self::Unconfirmed,
        Self::DispatchFailed,
        Self::NoChanges,
        Self::Unknown,
    ];

    /// The reason as the wire and the Hub's records write it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::ServerError => "server_error",
            Self::TransportLost => "transport_lost",
            Self::ProcessExited => "process_exited",
            Self::ContextExhausted => "context_exhausted",
            Self::QuotaExhausted => "quota_exhausted",
            Self::AuthFailed => "auth_failed",
            Self::InstanceUnavailable => "instance_unavailable",
            Self::Fatal => "fatal",
            Self::Stopped => "stopped",
            Self::Stalled => "stalled",
            Self::Unconfirmed => "unconfirmed",
            Self::DispatchFailed => "dispatch_failed",
            Self::NoChanges => "no_changes",
            Self::Unknown => "unknown",
        }
    }

    /// Reads the wire form. Any other text is [`Self::Unknown`].
    #[must_use]
    pub fn parse(text: &str) -> Self {
        Self::ALL
            .iter()
            .copied()
            .find(|reason| reason.as_str() == text)
            .unwrap_or_default()
    }

    /// Whether the same work may succeed when it is tried again soon. Only positive evidence of a passing cause counts.
    #[must_use]
    pub const fn transient(self) -> bool {
        matches!(
            self,
            Self::RateLimited | Self::ServerError | Self::TransportLost
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_round_trip_and_an_unknown_one_never_retries() {
        for reason in TurnFailureReason::ALL {
            let text = serde_json::to_string(reason).unwrap_or_default();
            assert_eq!(text, format!("\"{}\"", reason.as_str()));
            assert_eq!(
                serde_json::from_str::<TurnFailureReason>(&text).ok(),
                Some(*reason)
            );
            assert_eq!(TurnFailureReason::parse(reason.as_str()), *reason);
        }
        let later = serde_json::from_str::<TurnFailureReason>("\"a_later_reason\"").ok();
        assert_eq!(later, Some(TurnFailureReason::Unknown));
        assert!(!TurnFailureReason::default().transient());
        assert_eq!(
            TurnFailureReason::ALL
                .iter()
                .filter(|r| r.transient())
                .count(),
            3
        );
    }
}
