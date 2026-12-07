//! Live events: how Gateway code, core or extension, sends an event to the clients that follow the Gateway.
//!
//! The Gateway binds one [`LiveEvents`] in its service container. Code calls [`publish`] (or takes
//! `Inject<dyn LiveEvents>`) with a [`LiveEvent`]: [`LiveEvent::fleet`] for an event every client may read, such as a
//! task change, or [`LiveEvent::profile`] for one only the clients of one profile may read, such as a change to that
//! profile's settings. The Gateway queues the event in its database, in order with the record events, and sends it on
//! the events stream as `{type, id, at, data}`. `publish` returns once the event is queued; sending never fails the
//! caller's work.

use std::fmt;

use futures::future::BoxFuture;

pub use orbit_proto::live::{Audience, LiveEvent, RecordId};

/// Why an event was not queued.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PublishError {
    /// The event's kind or profile cannot name a subject (see [`LiveEvent::is_valid`]).
    Invalid(String),
    /// The Gateway could not queue it.
    Queue(String),
}

impl fmt::Display for PublishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(kind) => write!(f, "invalid live event {kind:?}"),
            Self::Queue(err) => write!(f, "queue a live event: {err}"),
        }
    }
}

impl std::error::Error for PublishError {}

/// The Gateway's live event queue.
pub trait LiveEvents: Send + Sync {
    /// Queues one event. Events go out in the order they were queued.
    fn publish(&self, event: LiveEvent) -> BoxFuture<'_, Result<(), PublishError>>;
}

/// Queues one live event through the Gateway's [`LiveEvents`].
///
/// # Errors
///
/// [`PublishError::Invalid`] for an event that cannot name a subject, [`PublishError::Queue`] when the Gateway has no
/// queue or could not write to it.
pub async fn publish(event: LiveEvent) -> Result<(), PublishError> {
    let events = laravel::container::resolve::<dyn LiveEvents>()
        .await
        .map_err(|err| PublishError::Queue(err.to_string()))?;
    events.publish(event).await
}

/// A NATS credential for one client of one profile, as the Gateway grants it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    /// The NATS token the client connects with. It is a secret: never log it.
    pub token: String,
    /// When the credential ends, as Unix seconds. NATS drops the connection then; the client asks for a new one.
    pub expires_at: i64,
}

/// Where a client connects and what it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    /// The NATS URL clients connect to (the TLS WebSocket listener), or None when the Gateway has none set.
    pub url: Option<String>,
    /// The subject prefix, such as `omega`.
    pub prefix: String,
    /// The events stream.
    pub stream: String,
}

/// Where a client's consumers start when the Gateway has to make them again: the last stream sequence the client
/// read on each, or None to start with the next new event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Resume {
    /// The last sequence read from the record events consumer.
    pub fleet: Option<u64>,
    /// The last sequence read from the profile's own consumer.
    pub profile: Option<u64>,
}

/// Why the Gateway could not grant a credential: its NATS or the events stream is not there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantError(pub String);

impl fmt::Display for GrantError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "grant a realtime credential: {}", self.0)
    }
}

impl std::error::Error for GrantError {}

/// Grants NATS credentials scoped to one profile.
pub trait LiveGrants: Send + Sync {
    /// Where clients connect.
    fn connection(&self) -> Connection;

    /// A credential for client `client` of `profile`. The Gateway makes the client's two pull consumers on the events
    /// stream when they are gone (one on the record events, one on `profile`'s own events), starting after `resume`,
    /// and keeps them when they live. The credential may pull from, read and acknowledge on those two consumers and
    /// nothing else.
    fn grant(
        &self,
        profile: i64,
        client: &str,
        resume: Resume,
    ) -> BoxFuture<'_, Result<Grant, GrantError>>;
}
