//! Reads a held Conn session from the Gateway: one shared state machine for every transport.
//!
//! The machine does no I/O and keeps no clock. A transport asks it what to do next, does that,
//! and reports back with the current monotonic [`Instant`]:
//!
//! 1. `GET /api/v1/conn/environments/{environment}/session` ([`ConnEnvironmentSession`]).
//! 2. `200`: a held session. It is checked and returned.
//! 3. `202`: a `conn.session_hold` Operation. The machine follows that Operation by its UUID
//!    ([`OperationShow`]) until it ends. On success it reads the session again (step 1).
//! 4. `409 conn.session_pending`: wait [`PENDING_INTERVAL`], then read again (step 1).
//! 5. Anything else ends the read with a [`HoldError`].
//!
//! One deadline covers the whole read, requests and waits included: [`MAX_DEADLINE`] or the
//! caller's shorter limit. Nothing resets it, and no count of Operations caps the read. Each
//! [`Step::Send`] and [`Step::Wait`] carries the time left; the transport bounds its I/O and
//! sleep by it. To cancel, drop the machine and the future that drives it.
//!
//! The machine never wakes an Instance and never falls back to pairing.
//!
//! Secrets: the bearer lives only in [`AccessToken`], whose `Debug` is redacted and which has
//! no `Display`. [`HoldError`] holds statuses, validated codes, Operation UUIDs and our own
//! words. It never holds a body, an error `message`, an Operation's `error` text or a serde
//! message (those can quote the rejected value). A transport must not log the bodies it reads.
//!
//! The destination's URL is checked here only for presence. Each transport keeps its own stable
//! destination checks (scheme, host, trust) on [`HeldSession::url`].

use std::fmt;
use std::time::{Duration, Instant};

use crate::ops::{ConnEnvironmentSession, ConnEnvironmentSessionSuccess, OperationShow};
use crate::types::{ConnHeldSession, ErrorResponse, Operation, OperationStatus};
use crate::{AuthKind, DecodeError, GatewayOperation, Method};

/// The longest a read may take, requests and waits included.
pub const MAX_DEADLINE: Duration = Duration::from_secs(60);
/// The wait after `409 conn.session_pending`, and after an Operation without a supported
/// `poll_after_seconds`.
pub const PENDING_INTERVAL: Duration = Duration::from_secs(2);
/// The longest `poll_after_seconds` the machine follows; the Gateway caps it there too.
pub const MAX_POLL_AFTER: Duration = Duration::from_secs(15);
/// The Operation kind that issues a held session.
pub const HOLD_KIND: &str = "conn.session_hold";
/// The one conflict code the machine retries.
pub const SESSION_PENDING: &str = "conn.session_pending";

/// The environment whose held session is read, and what the caller already knows about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldTarget {
    environment_id: String,
    instance_id: Option<i64>,
}

impl HoldTarget {
    /// A target for `environment_id`. `None` when the id is empty or holds whitespace or
    /// control characters. The generated operation percent-encodes it in the path.
    pub fn new(environment_id: impl Into<String>) -> Option<Self> {
        let environment_id = environment_id.into();
        let usable = !environment_id.is_empty()
            && environment_id.len() <= 256
            && !environment_id
                .chars()
                .any(|c| c.is_whitespace() || c.is_control());
        usable.then_some(Self {
            environment_id,
            instance_id: None,
        })
    }

    /// The Instance that serves the environment, when the caller knows it. A hold Operation must
    /// then name this Instance in its input.
    #[must_use]
    pub fn with_instance_id(mut self, instance_id: i64) -> Self {
        self.instance_id = Some(instance_id);
        self
    }

    pub fn environment_id(&self) -> &str {
        &self.environment_id
    }

    pub fn instance_id(&self) -> Option<i64> {
        self.instance_id
    }
}

/// A held session's bearer. Its `Debug` is redacted and it has no `Display` or `Serialize`.
#[derive(Clone)]
pub struct AccessToken(String);

impl AccessToken {
    /// The bearer, for the `Authorization` header only.
    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessToken([redacted])")
    }
}

/// A validated held session.
#[derive(Debug, Clone)]
pub struct HeldSession {
    /// Equals the target's environment id.
    pub environment_id: String,
    /// The Conn Server's direct URL, not empty. The transport checks it as a destination.
    pub url: String,
    pub access_token: AccessToken,
    /// UTC expiry in the Gateway's RFC 3339 form, or `None` for a session that lasts until it is
    /// revoked. Only timestamp characters are let through; the transport parses it.
    pub expires_at: Option<String>,
}

/// An Operation UUID in its canonical hyphenated form.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OperationId(String);

impl OperationId {
    /// `None` unless `id` is a hyphenated UUID (`8-4-4-4-12` hex digits).
    pub fn parse(id: &str) -> Option<Self> {
        let shaped = id.len() == 36
            && id.bytes().enumerate().all(|(at, byte)| match at {
                8 | 13 | 18 | 23 => byte == b'-',
                _ => byte.is_ascii_hexdigit(),
            });
        shaped.then(|| Self(id.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A Gateway code, such as `node_access.required`: 1 to 128 of `a-z`, `0-9`, `.`, `_`, `-`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ErrorCode(String);

impl ErrorCode {
    pub fn parse(code: &str) -> Option<Self> {
        let shaped = (1..=128).contains(&code.len())
            && code.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'_' | b'-')
            });
        shaped.then(|| Self(code.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One request for the transport. Send it with `method`, `path_and_query` and `auth`, and give
/// up after `timeout`: the time left of the read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayRequest {
    /// The generated operation's `operationId`.
    pub operation_id: &'static str,
    pub method: Method,
    pub auth: AuthKind,
    /// Below the Gateway's origin, starting with `/api/v1/`.
    pub path_and_query: String,
    pub timeout: Duration,
}

impl GatewayRequest {
    fn of<O: GatewayOperation>(operation: &O, timeout: Duration) -> Self {
        Self {
            operation_id: O::ID,
            method: O::METHOD,
            auth: O::AUTH,
            path_and_query: operation.path_and_query(),
            timeout,
        }
    }
}

/// What the transport does next.
#[derive(Debug)]
pub enum Step {
    /// Send the request, bounded by its `timeout`, and report with
    /// [`HeldSessionFlow::on_response`] or [`HeldSessionFlow::on_timed_out`].
    Send(GatewayRequest),
    /// Sleep this long (already within the deadline), then call [`HeldSessionFlow::on_waited`].
    Wait(Duration),
    /// The read ended.
    Done(Result<HeldSession, HoldError>),
}

/// Which request an error answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    /// `conn-environment-session`.
    Session,
    /// `operation-show`, or the Operation a `202` carried.
    Operation,
}

/// Which identity check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mismatch {
    /// `operation-show` answered another Operation than the one followed.
    OperationId,
    /// The Operation is not a `conn.session_hold`.
    OperationKind,
    /// The Operation names another Instance than the target or than its own input.
    InstanceId,
    /// The Operation's result names another consumer than its input.
    Consumer,
    /// The held session is for another environment than the target.
    EnvironmentId,
}

/// Why an answer was not usable. Never quotes the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Malformed {
    /// The body is not the documented JSON. Position only; serde's message is dropped because
    /// it can quote the rejected value.
    Json {
        category: JsonCategory,
        line: usize,
        column: usize,
    },
    /// An error answer's `code` is not a well-formed code.
    ErrorCode,
    /// The Operation's `id` is not a UUID.
    OperationId,
    /// An Operation's `input` or `result` field has the wrong type.
    OperationField,
    /// A `202` named an Operation this read already followed to success.
    OperationRepeated,
    /// The held session's `access_token` is empty or holds whitespace or control characters.
    AccessToken,
    /// The held session's `url` is empty.
    Url,
    /// The held session's `expires_at` is not timestamp-shaped.
    ExpiresAt,
}

/// The kind of JSON failure, from `serde_json::error::Category`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum JsonCategory {
    Syntax,
    Data,
    Eof,
    Io,
}

/// Why a read ended without a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoldError {
    /// `403`: the caller may not read this (for example `node_access.required`).
    Denied {
        stage: Stage,
        code: ErrorCode,
    },
    /// `404`: the environment, or the followed Operation, is not there.
    NotFound {
        stage: Stage,
        code: ErrorCode,
    },
    /// `409` other than `conn.session_pending`, such as `conn.environment_unavailable` or
    /// `conn.admin_session_expired`. Not retried.
    Conflict {
        code: ErrorCode,
    },
    /// `502`, such as `conn.session_failed`.
    UpstreamFailed {
        code: ErrorCode,
    },
    /// Another documented error status.
    Refused {
        stage: Stage,
        status: u16,
        code: ErrorCode,
    },
    /// The hold Operation failed. `code` is its `error_code`; `None` when it gave none or an
    /// ill-formed one. The Operation's `error` text is never read.
    OperationFailed {
        operation_id: OperationId,
        code: Option<ErrorCode>,
    },
    OperationCancelled {
        operation_id: OperationId,
    },
    /// The deadline passed. Names the Operation being followed, if any.
    TimedOut {
        operation_id: Option<OperationId>,
    },
    /// An identity check failed.
    Mismatch {
        field: Mismatch,
    },
    /// The answer has a documented status but is not usable.
    Malformed {
        stage: Stage,
        status: u16,
        reason: Malformed,
    },
    /// The operation does not document this status.
    UnexpectedStatus {
        stage: Stage,
        status: u16,
    },
    /// The transport called the machine out of order (a programming error).
    OutOfOrder,
}

impl fmt::Display for HoldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Denied { stage, code } => write!(f, "{stage:?} denied: {code}"),
            Self::NotFound { stage, code } => write!(f, "{stage:?} not found: {code}"),
            Self::Conflict { code } => write!(f, "session conflict: {code}"),
            Self::UpstreamFailed { code } => write!(f, "session upstream failed: {code}"),
            Self::Refused {
                stage,
                status,
                code,
            } => write!(f, "{stage:?} refused with status {status}: {code}"),
            Self::OperationFailed {
                operation_id,
                code: Some(code),
            } => write!(f, "hold Operation {operation_id} failed: {code}"),
            Self::OperationFailed {
                operation_id,
                code: None,
            } => write!(f, "hold Operation {operation_id} failed without a code"),
            Self::OperationCancelled { operation_id } => {
                write!(f, "hold Operation {operation_id} was cancelled")
            }
            Self::TimedOut {
                operation_id: Some(id),
            } => write!(f, "timed out following hold Operation {id}"),
            Self::TimedOut { operation_id: None } => f.write_str("timed out reading the session"),
            Self::Mismatch { field } => write!(f, "identity mismatch: {field:?}"),
            Self::Malformed {
                stage,
                status,
                reason,
            } => write!(
                f,
                "{stage:?} answer with status {status} is malformed: {reason:?}"
            ),
            Self::UnexpectedStatus { stage, status } => {
                write!(f, "{stage:?} answered undocumented status {status}")
            }
            Self::OutOfOrder => f.write_str("held-session machine called out of order"),
        }
    }
}

impl std::error::Error for HoldError {}

/// What the Operation said about its destination, kept to compare later answers with.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Followed {
    id: OperationId,
    instance_id: Option<i64>,
    consumer: Option<String>,
}

#[derive(Debug)]
enum State {
    New,
    /// A session read is out.
    Reading,
    /// Waiting before the next session read.
    Pausing,
    /// Waiting before the next Operation read.
    Polling(Followed),
    /// An Operation read is out.
    Following(Followed),
    Done,
}

/// The held-session read. Create it, call [`HeldSessionFlow::start`], then do each [`Step`].
#[derive(Debug)]
pub struct HeldSessionFlow {
    target: HoldTarget,
    deadline: Instant,
    state: State,
    /// The last Operation this read followed to success.
    succeeded: Option<OperationId>,
}

impl HeldSessionFlow {
    /// A read that must end by `now + min(limit, MAX_DEADLINE)`.
    pub fn new(target: HoldTarget, now: Instant, limit: Option<Duration>) -> Self {
        let budget = limit.map_or(MAX_DEADLINE, |limit| limit.min(MAX_DEADLINE));
        Self {
            target,
            deadline: now.checked_add(budget).unwrap_or(now),
            state: State::New,
            succeeded: None,
        }
    }

    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// The time left at `now`.
    pub fn remaining(&self, now: Instant) -> Duration {
        self.deadline.saturating_duration_since(now)
    }

    /// The first step: the session read.
    pub fn start(&mut self, now: Instant) -> Step {
        match self.state {
            State::New => self.read_session(now),
            _ => self.out_of_order(),
        }
    }

    /// The transport slept the asked [`Step::Wait`].
    pub fn on_waited(&mut self, now: Instant) -> Step {
        match std::mem::replace(&mut self.state, State::Done) {
            State::Pausing => self.read_session(now),
            State::Polling(followed) => self.read_operation(now, followed),
            _ => self.out_of_order(),
        }
    }

    /// The transport's request hit its `timeout`. Ends the read.
    pub fn on_timed_out(&mut self, _now: Instant) -> Step {
        match std::mem::replace(&mut self.state, State::Done) {
            State::Reading => Step::Done(Err(HoldError::TimedOut { operation_id: None })),
            State::Following(followed) => Step::Done(Err(HoldError::TimedOut {
                operation_id: Some(followed.id),
            })),
            _ => self.out_of_order(),
        }
    }

    /// The answer to the last [`Step::Send`]: its status and body. The body is decoded with the
    /// generated decoders and dropped; it never reaches an error.
    pub fn on_response(&mut self, now: Instant, status: u16, body: &[u8]) -> Step {
        match std::mem::replace(&mut self.state, State::Done) {
            State::Reading => self.session_answer(now, status, body),
            State::Following(followed) => self.operation_answer(now, followed, status, body),
            _ => self.out_of_order(),
        }
    }

    fn out_of_order(&mut self) -> Step {
        self.state = State::Done;
        Step::Done(Err(HoldError::OutOfOrder))
    }

    fn fail(&mut self, error: HoldError) -> Step {
        self.state = State::Done;
        Step::Done(Err(error))
    }

    fn read_session(&mut self, now: Instant) -> Step {
        let remaining = self.remaining(now);
        if remaining.is_zero() {
            return self.fail(HoldError::TimedOut { operation_id: None });
        }
        self.state = State::Reading;
        let operation = ConnEnvironmentSession {
            environment: self.target.environment_id.clone(),
        };
        Step::Send(GatewayRequest::of(&operation, remaining))
    }

    fn read_operation(&mut self, now: Instant, followed: Followed) -> Step {
        let remaining = self.remaining(now);
        if remaining.is_zero() {
            return self.fail(HoldError::TimedOut {
                operation_id: Some(followed.id),
            });
        }
        let operation = OperationShow {
            id: followed.id.as_str().to_owned(),
        };
        self.state = State::Following(followed);
        Step::Send(GatewayRequest::of(&operation, remaining))
    }

    /// Waits `wait` and then goes to `next`, or times out when no time would be left after it.
    fn wait(&mut self, now: Instant, wait: Duration, next: State) -> Step {
        if wait >= self.remaining(now) {
            let operation_id = match next {
                State::Polling(followed) => Some(followed.id),
                _ => None,
            };
            return self.fail(HoldError::TimedOut { operation_id });
        }
        self.state = next;
        Step::Wait(wait)
    }

    fn session_answer(&mut self, now: Instant, status: u16, body: &[u8]) -> Step {
        if ConnEnvironmentSession::SUCCESS_STATUSES.contains(&status) {
            return match ConnEnvironmentSession::decode_success(status, body) {
                Ok(ConnEnvironmentSessionSuccess::Status200(held)) => {
                    let result = self.held(status, held.data);
                    self.state = State::Done;
                    Step::Done(result)
                }
                Ok(ConnEnvironmentSessionSuccess::Status202(pending)) => {
                    self.started(now, status, pending.0.data)
                }
                Err(error) => self.fail(decode_failure(Stage::Session, error)),
            };
        }
        let error = match refusal(Stage::Session, status, body, |status, body| {
            ConnEnvironmentSession::decode_error(status, body)
        }) {
            Ok(code) => code,
            Err(error) => return self.fail(error),
        };
        match status {
            409 if error.as_str() == SESSION_PENDING => {
                self.wait(now, PENDING_INTERVAL, State::Pausing)
            }
            403 => self.fail(HoldError::Denied {
                stage: Stage::Session,
                code: error,
            }),
            404 => self.fail(HoldError::NotFound {
                stage: Stage::Session,
                code: error,
            }),
            409 => self.fail(HoldError::Conflict { code: error }),
            502 => self.fail(HoldError::UpstreamFailed { code: error }),
            _ => self.fail(HoldError::Refused {
                stage: Stage::Session,
                status,
                code: error,
            }),
        }
    }

    /// A `202`: the Gateway started (or is running) a hold Operation.
    fn started(&mut self, now: Instant, status: u16, operation: Operation) -> Step {
        let Some(id) = OperationId::parse(&operation.id) else {
            return self.fail(malformed(Stage::Operation, status, Malformed::OperationId));
        };
        if operation.kind != HOLD_KIND {
            return self.fail(HoldError::Mismatch {
                field: Mismatch::OperationKind,
            });
        }
        if self.succeeded.as_ref() == Some(&id) {
            return self.fail(malformed(
                Stage::Operation,
                status,
                Malformed::OperationRepeated,
            ));
        }
        let (instance_id, consumer) = match destination(&operation.input) {
            Ok(found) => found,
            Err(reason) => return self.fail(malformed(Stage::Operation, status, reason)),
        };
        if let Some(expected) = self.target.instance_id
            && instance_id != Some(expected)
        {
            return self.fail(HoldError::Mismatch {
                field: Mismatch::InstanceId,
            });
        }
        let followed = Followed {
            id,
            instance_id,
            consumer,
        };
        self.progress(now, status, followed, &operation)
    }

    fn operation_answer(
        &mut self,
        now: Instant,
        followed: Followed,
        status: u16,
        body: &[u8],
    ) -> Step {
        if !OperationShow::SUCCESS_STATUSES.contains(&status) {
            let code = match refusal(Stage::Operation, status, body, |status, body| {
                OperationShow::decode_error(status, body)
            }) {
                Ok(code) => code,
                Err(error) => return self.fail(error),
            };
            let stage = Stage::Operation;
            return self.fail(match status {
                403 => HoldError::Denied { stage, code },
                404 => HoldError::NotFound { stage, code },
                _ => HoldError::Refused {
                    stage,
                    status,
                    code,
                },
            });
        }
        let operation = match OperationShow::decode_success(status, body) {
            Ok(shown) => shown.0.data,
            Err(error) => return self.fail(decode_failure(Stage::Operation, error)),
        };
        if operation.id != followed.id.as_str() {
            return self.fail(HoldError::Mismatch {
                field: Mismatch::OperationId,
            });
        }
        if operation.kind != HOLD_KIND {
            return self.fail(HoldError::Mismatch {
                field: Mismatch::OperationKind,
            });
        }
        // `operation:show` keeps scalars of the input, so the destination is there to compare.
        match destination(&operation.input) {
            Ok((instance_id, consumer)) => {
                if conflicts(instance_id.as_ref(), followed.instance_id.as_ref()) {
                    return self.fail(HoldError::Mismatch {
                        field: Mismatch::InstanceId,
                    });
                }
                if conflicts(consumer.as_ref(), followed.consumer.as_ref()) {
                    return self.fail(HoldError::Mismatch {
                        field: Mismatch::Consumer,
                    });
                }
            }
            Err(reason) => return self.fail(malformed(Stage::Operation, status, reason)),
        }
        self.progress(now, status, followed, &operation)
    }

    /// Goes on from an Operation's state: poll it, read the session again, or end.
    fn progress(
        &mut self,
        now: Instant,
        status: u16,
        followed: Followed,
        operation: &Operation,
    ) -> Step {
        match operation.status {
            OperationStatus::Queued | OperationStatus::Running => {
                let wait = poll_delay(operation.poll_after_seconds);
                self.wait(now, wait, State::Polling(followed))
            }
            OperationStatus::Succeeded => {
                if let Some(result) = &operation.result {
                    match destination(result) {
                        Ok((instance_id, consumer)) => {
                            if conflicts(instance_id.as_ref(), followed.instance_id.as_ref()) {
                                return self.fail(HoldError::Mismatch {
                                    field: Mismatch::InstanceId,
                                });
                            }
                            if conflicts(consumer.as_ref(), followed.consumer.as_ref()) {
                                return self.fail(HoldError::Mismatch {
                                    field: Mismatch::Consumer,
                                });
                            }
                        }
                        Err(reason) => {
                            return self.fail(malformed(Stage::Operation, status, reason));
                        }
                    }
                }
                // The first success reads the session at once; a later one waits first, so a
                // Gateway that keeps starting Operations is paced, not capped.
                let first = self.succeeded.replace(followed.id).is_none();
                if first {
                    self.read_session(now)
                } else {
                    self.wait(now, PENDING_INTERVAL, State::Pausing)
                }
            }
            OperationStatus::Failed => self.fail(HoldError::OperationFailed {
                operation_id: followed.id,
                code: operation.error_code.as_deref().and_then(ErrorCode::parse),
            }),
            OperationStatus::Cancelled => self.fail(HoldError::OperationCancelled {
                operation_id: followed.id,
            }),
        }
    }

    fn held(&self, status: u16, held: ConnHeldSession) -> Result<HeldSession, HoldError> {
        let ConnHeldSession {
            access_token,
            environment_id,
            expires_at,
            token_type: _,
            url,
        } = held;
        let bad = |reason| malformed(Stage::Session, status, reason);
        if environment_id != self.target.environment_id {
            return Err(HoldError::Mismatch {
                field: Mismatch::EnvironmentId,
            });
        }
        if access_token.is_empty()
            || access_token
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(bad(Malformed::AccessToken));
        }
        if url.trim().is_empty() {
            return Err(bad(Malformed::Url));
        }
        if let Some(at) = &expires_at
            && !timestamp_shaped(at)
        {
            return Err(bad(Malformed::ExpiresAt));
        }
        Ok(HeldSession {
            environment_id,
            url,
            access_token: AccessToken(access_token),
            expires_at,
        })
    }
}

fn malformed(stage: Stage, status: u16, reason: Malformed) -> HoldError {
    HoldError::Malformed {
        stage,
        status,
        reason,
    }
}

/// A decode failure without serde's message.
fn decode_failure(stage: Stage, error: DecodeError) -> HoldError {
    match error {
        DecodeError::UnexpectedStatus(status) => HoldError::UnexpectedStatus { stage, status },
        DecodeError::Json { status, error } => {
            use serde_json::error::Category;
            let category = match error.classify() {
                Category::Syntax => JsonCategory::Syntax,
                Category::Data => JsonCategory::Data,
                Category::Eof => JsonCategory::Eof,
                Category::Io => JsonCategory::Io,
            };
            malformed(
                stage,
                status,
                Malformed::Json {
                    category,
                    line: error.line(),
                    column: error.column(),
                },
            )
        }
    }
}

/// The validated code of a documented error answer. Its `message` is dropped.
fn refusal(
    stage: Stage,
    status: u16,
    body: &[u8],
    decode: impl FnOnce(u16, &[u8]) -> Result<ErrorResponse, DecodeError>,
) -> Result<ErrorCode, HoldError> {
    let answer = decode(status, body).map_err(|error| decode_failure(stage, error))?;
    ErrorCode::parse(&answer.error.code).ok_or(malformed(stage, status, Malformed::ErrorCode))
}

/// `instance_id` and `consumer` from an Operation's input or result, when present.
fn destination(
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<(Option<i64>, Option<String>), Malformed> {
    let instance_id = match fields.get("instance_id") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(value.as_i64().ok_or(Malformed::OperationField)?),
    };
    let consumer = match fields.get("consumer") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => Some(value.as_str().ok_or(Malformed::OperationField)?.to_owned()),
    };
    Ok((instance_id, consumer))
}

/// Both known and different.
fn conflicts<T: PartialEq>(seen: Option<&T>, known: Option<&T>) -> bool {
    matches!((seen, known), (Some(seen), Some(known)) if seen != known)
}

/// `poll_after_seconds` from 1 to 15, else [`PENDING_INTERVAL`].
fn poll_delay(poll_after_seconds: Option<i64>) -> Duration {
    poll_after_seconds
        .and_then(|seconds| u64::try_from(seconds).ok())
        .map(Duration::from_secs)
        .filter(|wait| !wait.is_zero() && *wait <= MAX_POLL_AFTER)
        .unwrap_or(PENDING_INTERVAL)
}

/// Only the characters of an RFC 3339 timestamp, at most 40 of them.
fn timestamp_shaped(at: &str) -> bool {
    (1..=40).contains(&at.len())
        && at.bytes().all(|byte| {
            byte.is_ascii_digit() || matches!(byte, b'-' | b':' | b'.' | b'+' | b'T' | b'Z')
        })
}
