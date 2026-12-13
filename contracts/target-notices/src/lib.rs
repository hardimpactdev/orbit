//! The Orbit Gateway's Conn managed target notice wire: `TARGET_NOTICES` over NATS.
//!
//! A managed Conn target connects to Orbit NATS over a WebSocket as
//! `conn-target:{environment}:{generation}` with its service credential. The Gateway's auth
//! callout names the connection `conn-t-{server_id}-{client_id}` and lets it publish only to
//! [`open_subject`] and [`pull_subject`] for that name and [`target_revoked`] scope, and
//! subscribe only under `_INBOX.{name}.>`. The target opens its consumer, pulls one notice at a
//! time, and fences each notice to its own environment and generation.
//!
//! This crate holds the wire: names, subjects, payloads and the notice type. It has no transport.
//! It is taken from `orbit-nats` in `hardimpactdev/orbit-php` at `47c0ccc0` (MIT); `PROVENANCE.md`
//! lists the source files and what changed.

use std::{fmt, str::FromStr, time::Duration};

use serde::{Deserialize, Serialize};

/// The JetStream stream that holds target notices.
pub const TARGET_NOTICES: &str = "TARGET_NOTICES";
/// The subjects of [`TARGET_NOTICES`].
pub const TARGET_NOTICES_FILTER: &str = "orbit.conn.target.>";
/// The role letter the Gateway puts in a target connection's consumer name.
pub const CONSUMER_ROLE: &str = "t";
/// The payload of an open request.
pub const OPEN_PAYLOAD: &str = "";
/// The payload of a pull: one message, with the longest wait the Gateway allows (2 s, in ns).
pub const PULL_PAYLOAD: &str = r#"{"batch":1,"expires":2000000000}"#;
/// How long the target waits for the answer to an open or a pull.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The longest environment ID, in characters (the Gateway's Laravel `max:255`).
const MAX_ENVIRONMENT_CHARS: usize = 255;

/// A Conn environment ID as the Gateway registers it: 1 to 255 characters, no ASCII whitespace.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EnvironmentId(String);

/// Why text is not an [`EnvironmentId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidEnvironmentId;

impl fmt::Display for InvalidEnvironmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid environment ID")
    }
}

impl std::error::Error for InvalidEnvironmentId {}

// Registration uses Laravel max:255 (characters) and a byte-mode PCRE whitespace class.
fn check_environment(raw: &str) -> Result<(), InvalidEnvironmentId> {
    if raw.is_empty()
        || raw.chars().count() > MAX_ENVIRONMENT_CHARS
        || raw.bytes().any(|b| matches!(b, b' ' | b'\t'..=b'\r'))
    {
        return Err(InvalidEnvironmentId);
    }
    Ok(())
}

impl EnvironmentId {
    /// The ID as text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for EnvironmentId {
    type Err = InvalidEnvironmentId;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        check_environment(raw)?;
        Ok(Self(raw.to_owned()))
    }
}

impl TryFrom<String> for EnvironmentId {
    type Error = InvalidEnvironmentId;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        check_environment(&raw)?;
        Ok(Self(raw))
    }
}

impl From<EnvironmentId> for String {
    fn from(id: EnvironmentId) -> Self {
        id.0
    }
}

impl fmt::Display for EnvironmentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Notice that a target's authority has ended for some access edges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityRevokedNotice {
    /// Managed environment whose access changed.
    pub environment_id: EnvironmentId,
    /// Enrolment generation.
    pub generation: u64,
    /// Committed authority revision.
    pub revision: u64,
    /// Removed access edges.
    pub edge_ids: Vec<u64>,
}

/// The NATS user of a target: the Gateway binds it to the serving peer, the credential and
/// the generation.
#[must_use]
pub fn target_user(environment: &EnvironmentId, generation: u64) -> String {
    format!("conn-target:{environment}:{generation}")
}

/// The exact subject, and consumer scope, of one environment's notices in one generation.
#[must_use]
pub fn target_revoked(environment: &EnvironmentId, generation: u64) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(environment.as_str().as_bytes());
    format!("orbit.conn.target.{digest:x}.{generation}.revoked")
}

/// The consumer name the Gateway assigns to a target connection, from the NATS server's
/// `server_id` and the connection's `client_id`. It changes when the connection is replaced.
#[must_use]
pub fn consumer_name(server_id: &str, client_id: u64) -> String {
    format!("conn-{CONSUMER_ROLE}-{server_id}-{client_id}")
}

/// A reply inbox under the connection's only subscribe grant, `_INBOX.{name}.>`.
#[must_use]
pub fn request_inbox(name: &str, unique: &str) -> String {
    format!("_INBOX.{name}.{unique}")
}

/// The request that opens the connection's consumer on `scope` ([`target_revoked`]).
#[must_use]
pub fn open_subject(name: &str, scope: &str) -> String {
    format!("nats.open.{TARGET_NOTICES}.{name}.{scope}")
}

/// The request that pulls the next notice from the connection's consumer.
#[must_use]
pub fn pull_subject(name: &str) -> String {
    format!("nats.MSG.NEXT.{TARGET_NOTICES}.{name}")
}

/// Why an open was not confirmed.
#[derive(Debug)]
pub enum OpenError {
    /// The answer is not JSON.
    Json(serde_json::Error),
    /// The answer names another consumer, or none.
    Refused,
}

impl fmt::Display for OpenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => error.fmt(f),
            Self::Refused => f.write_str("consumer provisioning failed"),
        }
    }
}

impl std::error::Error for OpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            Self::Refused => None,
        }
    }
}

/// Checks the answer to an open: the Gateway confirms with `{"name": "<name>"}`.
///
/// # Errors
///
/// [`OpenError`] when the answer is not JSON or names another consumer.
pub fn confirm_open(payload: &[u8], name: &str) -> Result<(), OpenError> {
    let info: serde_json::Value = serde_json::from_slice(payload).map_err(OpenError::Json)?;
    if info["name"].as_str() != Some(name) {
        return Err(OpenError::Refused);
    }
    Ok(())
}

/// What a pull's answer means, from its NATS status code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullReply {
    /// A message.
    Delivered,
    /// The pull expired with nothing to deliver (`408`).
    Idle,
    /// The consumer is gone or was replaced (`404`, `409`).
    Lost,
    /// Any other refusal.
    Refused,
}

impl PullReply {
    /// Classifies a pull answer's status code; `None` is a message.
    #[must_use]
    pub fn of(status: Option<u16>) -> Self {
        match status {
            None => Self::Delivered,
            Some(408) => Self::Idle,
            Some(404 | 409) => Self::Lost,
            Some(_) => Self::Refused,
        }
    }
}

/// Why a delivered payload is not a notice for this subscription.
#[derive(Debug)]
pub enum NoticeError {
    /// The payload is not an [`AuthorityRevokedNotice`].
    Json(serde_json::Error),
    /// The notice names another environment or generation.
    Foreign,
}

impl fmt::Display for NoticeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => error.fmt(f),
            Self::Foreign => f.write_str(
                "revocation notice does not match the subscribed environment and generation",
            ),
        }
    }
}

impl std::error::Error for NoticeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Json(error) => Some(error),
            Self::Foreign => None,
        }
    }
}

/// Decodes a delivered notice and refuses one for another environment or generation.
///
/// # Errors
///
/// [`NoticeError`] for invalid JSON or a foreign notice.
pub fn decode_notice(
    payload: &[u8],
    environment: &EnvironmentId,
    generation: u64,
) -> Result<AuthorityRevokedNotice, NoticeError> {
    let notice: AuthorityRevokedNotice =
        serde_json::from_slice(payload).map_err(NoticeError::Json)?;
    if notice.environment_id != *environment || notice.generation != generation {
        return Err(NoticeError::Foreign);
    }
    Ok(notice)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(raw: &str) -> EnvironmentId {
        raw.parse()
            .unwrap_or_else(|_| unreachable!("{raw} is valid"))
    }

    #[test]
    fn environment_ids_follow_the_gateway_registration_limits() {
        assert!("é".repeat(255).parse::<EnvironmentId>().is_ok());
        assert!("é".repeat(256).parse::<EnvironmentId>().is_err());
        for value in ["", "a b", "a\tb", "a\u{b}b", "a\rb"] {
            assert_eq!(value.parse::<EnvironmentId>(), Err(InvalidEnvironmentId));
        }
        assert!(serde_json::from_str::<EnvironmentId>(r#""a b""#).is_err());
    }

    #[test]
    fn pull_replies_are_classified_by_status() {
        assert_eq!(PullReply::of(None), PullReply::Delivered);
        assert_eq!(PullReply::of(Some(408)), PullReply::Idle);
        assert_eq!(PullReply::of(Some(404)), PullReply::Lost);
        assert_eq!(PullReply::of(Some(409)), PullReply::Lost);
        assert_eq!(PullReply::of(Some(503)), PullReply::Refused);
    }

    #[test]
    fn notices_outside_the_subscription_are_refused() {
        let payload = br#"{"environment_id":"a.1","generation":2,"revision":7,"edge_ids":[11]}"#;
        assert!(decode_notice(payload, &env("a.1"), 2).is_ok());
        assert!(matches!(
            decode_notice(payload, &env("a.1"), 1),
            Err(NoticeError::Foreign)
        ));
        assert!(matches!(
            decode_notice(payload, &env("a"), 2),
            Err(NoticeError::Foreign)
        ));
        assert!(matches!(
            decode_notice(b"not json", &env("a"), 2),
            Err(NoticeError::Json(_))
        ));
    }

    #[test]
    fn an_open_is_confirmed_only_for_this_consumer() {
        assert!(confirm_open(br#"{"name":"conn-t-N-1"}"#, "conn-t-N-1").is_ok());
        for refused in [
            br#"{"name":"conn-t-N-2"}"#.as_slice(),
            b"{}",
            br#"{"name":1}"#,
        ] {
            assert!(matches!(
                confirm_open(refused, "conn-t-N-1"),
                Err(OpenError::Refused)
            ));
        }
        assert!(matches!(
            confirm_open(b"", "conn-t-N-1"),
            Err(OpenError::Json(_))
        ));
    }
}
