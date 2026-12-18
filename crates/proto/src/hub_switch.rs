//! The staged switch of a node's hub endpoints: the NATS broker it reaches and the WireGuard hub it reaches it over.
//!
//! Moving either cuts the node off from the live NATS order channel, so a switch is authorized up front. The Hub
//! dispatches one [`HubSwitchPrepare`] bound to an Operation, a stable step and an explicit deadline; the Technician
//! persists it with the endpoints it had before ([`HubSwitchState`]) before it touches anything, then switches,
//! and either receives the confirmation or rolls back to the prior endpoints on its own, with no broker at all.
//!
//! Permission never outlives its deadline: an expired deadline or a wall clock that went backwards (an uncertain
//! clock) ends it, also across restarts, because the deadline and the latest observed time are persisted.

use std::fmt;

use base64::Engine as _;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// The version of [`HubSwitchState`] this build writes and reads.
pub const STATE_VERSION: u32 = 1;

/// The longest a prepared switch may stay authorized, from preparation to its deadline.
pub const MAX_SWITCH_WINDOW_SECONDS: i64 = 3600;

/// The longest step id.
pub const MAX_STEP_ID_LEN: usize = 128;

/// The endpoints a staged switch moves. Every other node setting (DNS, node name, roles) stays outside it and so is
/// never changed by a switch or its rollback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubEndpoints {
    /// The NATS broker URL (`nats://` or `tls://`).
    pub nats_url: String,
    /// The WireGuard hub peer endpoint (`host:port`), when the switch also moves the VPN hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn_hub_endpoint: Option<String>,
    /// The WireGuard hub peer's public key (base64 of 32 bytes); present exactly when the endpoint is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vpn_hub_public_key: Option<String>,
}

impl HubEndpoints {
    /// Endpoints that only name a NATS broker.
    pub fn nats(url: impl Into<String>) -> Self {
        Self {
            nats_url: url.into(),
            vpn_hub_endpoint: None,
            vpn_hub_public_key: None,
        }
    }

    /// Checks the shape of every field.
    ///
    /// # Errors
    ///
    /// [`HubSwitchError::InvalidEndpoints`] naming the field.
    pub fn validate(&self) -> Result<(), HubSwitchError> {
        let url = self.nats_url.as_str();
        let rest = url
            .strip_prefix("nats://")
            .or_else(|| url.strip_prefix("tls://"));
        if !rest.is_some_and(|rest| !rest.is_empty() && clean(rest) && rest.len() < 512) {
            return Err(HubSwitchError::InvalidEndpoints("nats_url"));
        }
        match (&self.vpn_hub_endpoint, &self.vpn_hub_public_key) {
            (None, None) => Ok(()),
            (Some(endpoint), Some(key)) => {
                let port = endpoint
                    .rsplit_once(':')
                    .and_then(|(host, port)| (!host.is_empty()).then_some(port))
                    .and_then(|port| port.parse::<u16>().ok());
                if !(clean(endpoint) && port.is_some_and(|p| p > 0)) {
                    return Err(HubSwitchError::InvalidEndpoints("vpn_hub_endpoint"));
                }
                let decoded = base64::engine::general_purpose::STANDARD.decode(key);
                if !decoded.is_ok_and(|bytes| bytes.len() == 32) {
                    return Err(HubSwitchError::InvalidEndpoints("vpn_hub_public_key"));
                }
                Ok(())
            }
            _ => Err(HubSwitchError::InvalidEndpoints("vpn_hub")),
        }
    }
}

fn clean(value: &str) -> bool {
    !value.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// The step a switch, confirmation or rollback names: the Operation and its stable step id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubSwitchStep {
    pub operation_id: Uuid,
    pub step_id: String,
}

/// The Hub-dispatched authorization of one switch. Replaying it with the same step is idempotent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubSwitchPrepare {
    pub operation_id: Uuid,
    /// Stable across retries of the same step, so a replay is recognized.
    pub step_id: String,
    /// The endpoints to switch to.
    pub destination: HubEndpoints,
    /// When permission to stay switched without confirmation ends.
    pub deadline: DateTime<Utc>,
}

impl HubSwitchPrepare {
    /// The step this prepare authorizes.
    pub fn step(&self) -> HubSwitchStep {
        HubSwitchStep {
            operation_id: self.operation_id,
            step_id: self.step_id.clone(),
        }
    }

    /// Checks the fields that do not depend on time.
    ///
    /// # Errors
    ///
    /// [`HubSwitchError::InvalidStep`] or [`HubSwitchError::InvalidEndpoints`].
    pub fn validate_shape(&self) -> Result<(), HubSwitchError> {
        if !valid_step_id(&self.step_id) {
            return Err(HubSwitchError::InvalidStep);
        }
        self.destination.validate()
    }

    /// Checks the prepare as received at `now`: its shape, and a deadline after `now` within
    /// [`MAX_SWITCH_WINDOW_SECONDS`].
    ///
    /// # Errors
    ///
    /// As [`Self::validate_shape`], [`HubSwitchError::DeadlinePassed`] or [`HubSwitchError::DeadlineTooFar`].
    pub fn validate(&self, now: DateTime<Utc>) -> Result<(), HubSwitchError> {
        self.validate_shape()?;
        check_window(now, self.deadline)
    }
}

fn check_window(from: DateTime<Utc>, deadline: DateTime<Utc>) -> Result<(), HubSwitchError> {
    if deadline <= from {
        return Err(HubSwitchError::DeadlinePassed);
    }
    if deadline - from > Duration::seconds(MAX_SWITCH_WINDOW_SECONDS) {
        return Err(HubSwitchError::DeadlineTooFar);
    }
    Ok(())
}

/// Whether `step_id` is 1-128 ASCII letters, digits, `.`, `_`, `-` or `:`.
pub fn valid_step_id(step_id: &str) -> bool {
    !step_id.is_empty()
        && step_id.len() <= MAX_STEP_ID_LEN
        && step_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

/// Where a staged switch stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HubSwitchPhase {
    /// Persisted with the prior endpoints; nothing switched yet.
    Prepared,
    /// Switched to the destination; awaiting confirmation before the deadline.
    Switched,
    /// Confirmed: the destination stays. Final.
    Confirmed,
    /// Back on the prior endpoints. Final.
    RolledBack,
}

impl HubSwitchPhase {
    /// Whether the switch still awaits an outcome.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Prepared | Self::Switched)
    }
}

/// Why a switch rolled back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackReason {
    /// The deadline passed without confirmation.
    DeadlineExpired,
    /// The wall clock went back behind a time already observed, so the deadline cannot be trusted.
    ClockUncertain,
    /// The broker could not be reached on the destination.
    BrokerUnreachable,
    /// The Hub ordered the rollback.
    Requested,
    /// Applying the destination endpoints failed.
    ApplyFailed,
}

/// Whether a persisted switch is still authorized at a given time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Permission {
    Valid,
    Expired,
    ClockUncertain,
}

impl Permission {
    /// The rollback reason of a permission that ended, `None` while valid.
    pub fn rollback_reason(self) -> Option<RollbackReason> {
        match self {
            Self::Valid => None,
            Self::Expired => Some(RollbackReason::DeadlineExpired),
            Self::ClockUncertain => Some(RollbackReason::ClockUncertain),
        }
    }
}

/// The Technician's persisted staged switch: the authorization, the prior known-good endpoints and the phase.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubSwitchState {
    pub version: u32,
    pub prepare: HubSwitchPrepare,
    /// The endpoints in effect when the switch was prepared; a rollback restores them.
    pub prior: HubEndpoints,
    pub phase: HubSwitchPhase,
    pub prepared_at: DateTime<Utc>,
    /// The latest wall-clock time the Technician observed while the switch was persisted.
    pub observed_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_reason: Option<RollbackReason>,
}

impl HubSwitchState {
    /// A switch prepared at `now` from `prior`.
    pub fn new(prepare: HubSwitchPrepare, prior: HubEndpoints, now: DateTime<Utc>) -> Self {
        Self {
            version: STATE_VERSION,
            prepare,
            prior,
            phase: HubSwitchPhase::Prepared,
            prepared_at: now,
            observed_at: now,
            rollback_reason: None,
        }
    }

    /// Checks a state read back from storage.
    ///
    /// # Errors
    ///
    /// [`HubSwitchError::UnsupportedVersion`], a shape error, or [`HubSwitchError::InvalidState`].
    pub fn validate(&self) -> Result<(), HubSwitchError> {
        if self.version != STATE_VERSION {
            return Err(HubSwitchError::UnsupportedVersion(self.version));
        }
        self.prepare.validate_shape()?;
        self.prior.validate()?;
        check_window(self.prepared_at, self.prepare.deadline)
            .map_err(|_| HubSwitchError::InvalidState)?;
        let reason_matches =
            self.rollback_reason.is_some() == (self.phase == HubSwitchPhase::RolledBack);
        if self.observed_at < self.prepared_at || !reason_matches {
            return Err(HubSwitchError::InvalidState);
        }
        Ok(())
    }

    /// The step this switch is bound to.
    pub fn step(&self) -> HubSwitchStep {
        self.prepare.step()
    }

    /// Whether the switch still awaits an outcome.
    pub fn is_active(&self) -> bool {
        self.phase.is_active()
    }

    /// The one configuration in effect for this phase: the destination once switched or confirmed, otherwise the
    /// prior endpoints.
    pub fn effective(&self) -> &HubEndpoints {
        match self.phase {
            HubSwitchPhase::Switched | HubSwitchPhase::Confirmed => &self.prepare.destination,
            HubSwitchPhase::Prepared | HubSwitchPhase::RolledBack => &self.prior,
        }
    }

    /// Whether `step` is the step this switch is bound to.
    ///
    /// # Errors
    ///
    /// [`HubSwitchError::OperationMismatch`] or [`HubSwitchError::StepMismatch`].
    pub fn check_step(&self, step: &HubSwitchStep) -> Result<(), HubSwitchError> {
        if step.operation_id != self.prepare.operation_id {
            return Err(HubSwitchError::OperationMismatch);
        }
        if step.step_id != self.prepare.step_id {
            return Err(HubSwitchError::StepMismatch);
        }
        Ok(())
    }

    /// Whether the switch is authorized at `now`. A clock behind the latest observed time is uncertain and ends
    /// permission, as does reaching the deadline; neither ever extends it.
    pub fn permission(&self, now: DateTime<Utc>) -> Permission {
        if now < self.observed_at {
            Permission::ClockUncertain
        } else if now >= self.prepare.deadline {
            Permission::Expired
        } else {
            Permission::Valid
        }
    }

    /// Records `now` as observed when it is later than the latest observed time.
    pub fn observe(&mut self, now: DateTime<Utc>) {
        self.observed_at = self.observed_at.max(now);
    }
}

/// Why a staged switch request was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HubSwitchError {
    InvalidStep,
    InvalidEndpoints(&'static str),
    DeadlinePassed,
    DeadlineTooFar,
    UnsupportedVersion(u32),
    InvalidState,
    /// No staged switch is persisted.
    NotPrepared,
    /// Another Operation's switch is persisted (and active, for a prepare).
    OperationMismatch,
    /// Another step of the Operation is persisted (and active, for a prepare).
    StepMismatch,
    /// The same step was replayed with a different payload.
    ConflictingReplay,
    /// The switch has not happened yet, so it cannot be confirmed.
    NotSwitched,
    /// The switch rolled back; it can no longer switch or be confirmed.
    RolledBack(RollbackReason),
    /// The switch was confirmed; it can no longer roll back.
    AlreadyConfirmed,
}

impl fmt::Display for HubSwitchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidStep => write!(
                f,
                "step_id must be 1-{MAX_STEP_ID_LEN} of A-Z a-z 0-9 . _ - :"
            ),
            Self::InvalidEndpoints(field) => write!(f, "invalid hub endpoint field {field}"),
            Self::DeadlinePassed => f.write_str("the switch deadline has passed"),
            Self::DeadlineTooFar => write!(
                f,
                "the switch deadline is more than {MAX_SWITCH_WINDOW_SECONDS} seconds away"
            ),
            Self::UnsupportedVersion(v) => write!(f, "unsupported hub switch state version {v}"),
            Self::InvalidState => f.write_str("the persisted hub switch state is inconsistent"),
            Self::NotPrepared => f.write_str("no hub switch is prepared"),
            Self::OperationMismatch => f.write_str("the hub switch belongs to another operation"),
            Self::StepMismatch => f.write_str("the hub switch belongs to another step"),
            Self::ConflictingReplay => {
                f.write_str("the hub switch step was replayed with a different payload")
            }
            Self::NotSwitched => f.write_str("the hub switch has not switched yet"),
            Self::RolledBack(reason) => write!(f, "the hub switch rolled back ({reason:?})"),
            Self::AlreadyConfirmed => f.write_str("the hub switch is already confirmed"),
        }
    }
}

impl std::error::Error for HubSwitchError {}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

    fn at(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
    }

    fn prepare() -> HubSwitchPrepare {
        HubSwitchPrepare {
            operation_id: Uuid::from_u128(7),
            step_id: "switch-nats".into(),
            destination: HubEndpoints {
                nats_url: "nats://10.9.0.2:4222".into(),
                vpn_hub_endpoint: Some("203.0.113.5:51820".into()),
                vpn_hub_public_key: Some(KEY.into()),
            },
            deadline: at(600),
        }
    }

    #[test]
    fn hub_switch_prepare_validates_shape_and_deadline() {
        let p = prepare();
        p.validate(at(0)).unwrap();
        assert_eq!(p.validate(at(600)), Err(HubSwitchError::DeadlinePassed));
        assert_eq!(
            p.validate(at(600 - MAX_SWITCH_WINDOW_SECONDS - 1)),
            Err(HubSwitchError::DeadlineTooFar)
        );
        for bad in ["", "a b", "x/y", &"s".repeat(129)] {
            let p = HubSwitchPrepare {
                step_id: bad.into(),
                ..prepare()
            };
            assert_eq!(
                p.validate(at(0)),
                Err(HubSwitchError::InvalidStep),
                "{bad:?}"
            );
        }
        for (endpoints, field) in [
            (HubEndpoints::nats("http://x:1"), "nats_url"),
            (HubEndpoints::nats("nats://"), "nats_url"),
            (HubEndpoints::nats("nats://a b"), "nats_url"),
            (
                HubEndpoints {
                    vpn_hub_endpoint: Some("h:1".into()),
                    ..HubEndpoints::nats("nats://a")
                },
                "vpn_hub",
            ),
            (
                HubEndpoints {
                    vpn_hub_endpoint: Some("h".into()),
                    vpn_hub_public_key: Some(KEY.into()),
                    ..HubEndpoints::nats("nats://a")
                },
                "vpn_hub_endpoint",
            ),
            (
                HubEndpoints {
                    vpn_hub_endpoint: Some("h:1".into()),
                    vpn_hub_public_key: Some("short".into()),
                    ..HubEndpoints::nats("nats://a")
                },
                "vpn_hub_public_key",
            ),
        ] {
            assert_eq!(
                endpoints.validate(),
                Err(HubSwitchError::InvalidEndpoints(field))
            );
        }
        HubEndpoints::nats("tls://nats.internal:4222")
            .validate()
            .unwrap();
    }

    #[test]
    fn hub_switch_state_effective_follows_phase() {
        let prior = HubEndpoints::nats("nats://10.9.0.1:4222");
        let mut state = HubSwitchState::new(prepare(), prior.clone(), at(0));
        state.validate().unwrap();
        assert!(state.is_active());
        assert_eq!(state.effective(), &prior);
        state.phase = HubSwitchPhase::Switched;
        assert_eq!(state.effective(), &prepare().destination);
        state.phase = HubSwitchPhase::Confirmed;
        assert!(!state.is_active());
        assert_eq!(state.effective(), &prepare().destination);
        state.phase = HubSwitchPhase::RolledBack;
        state.rollback_reason = Some(RollbackReason::Requested);
        state.validate().unwrap();
        assert_eq!(state.effective(), &prior);
    }

    #[test]
    fn hub_switch_permission_never_extends() {
        let mut state = HubSwitchState::new(prepare(), HubEndpoints::nats("nats://a"), at(0));
        assert_eq!(state.permission(at(599)), Permission::Valid);
        assert_eq!(state.permission(at(600)), Permission::Expired);
        state.observe(at(100));
        state.observe(at(50));
        assert_eq!(state.observed_at, at(100));
        assert_eq!(state.permission(at(99)), Permission::ClockUncertain);
        assert_eq!(
            Permission::ClockUncertain.rollback_reason(),
            Some(RollbackReason::ClockUncertain)
        );
    }

    #[test]
    fn hub_switch_step_mismatch_is_typed() {
        let state = HubSwitchState::new(prepare(), HubEndpoints::nats("nats://a"), at(0));
        state.check_step(&prepare().step()).unwrap();
        let other_op = HubSwitchStep {
            operation_id: Uuid::from_u128(8),
            ..prepare().step()
        };
        assert_eq!(
            state.check_step(&other_op),
            Err(HubSwitchError::OperationMismatch)
        );
        let other_step = HubSwitchStep {
            step_id: "other".into(),
            ..prepare().step()
        };
        assert_eq!(
            state.check_step(&other_step),
            Err(HubSwitchError::StepMismatch)
        );
    }

    #[test]
    fn hub_switch_state_round_trips_and_rejects_inconsistency() {
        let state = HubSwitchState::new(prepare(), HubEndpoints::nats("nats://a"), at(0));
        let json = serde_json::to_string(&state).unwrap();
        let back: HubSwitchState = serde_json::from_str(&json).unwrap();
        assert_eq!(back, state);
        let mut bad = state.clone();
        bad.version = 2;
        assert_eq!(bad.validate(), Err(HubSwitchError::UnsupportedVersion(2)));
        let mut bad = state.clone();
        bad.prepare.deadline = at(MAX_SWITCH_WINDOW_SECONDS + 1);
        assert_eq!(bad.validate(), Err(HubSwitchError::InvalidState));
        let mut bad = state.clone();
        bad.rollback_reason = Some(RollbackReason::Requested);
        assert_eq!(bad.validate(), Err(HubSwitchError::InvalidState));
        let mut bad = state;
        bad.observed_at = at(-1);
        assert_eq!(bad.validate(), Err(HubSwitchError::InvalidState));
        assert!(
            serde_json::from_str::<HubSwitchState>(
                &json.replace("\"version\"", "\"extra\":1,\"version\"")
            )
            .is_err()
        );
    }
}
