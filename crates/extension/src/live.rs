//! Publish typed client events through the Gateway's post-commit outbox.

use serde::Serialize;

use crate::{Host, HostResult, Refusal};

/// The event types an extension advertises to realtime clients.
#[derive(Debug, Default)]
pub struct EventTypes {
    /// Types published for fleet subscribers.
    pub fleet: &'static [&'static str],
    /// Types published only for the affected profile.
    pub profile: &'static [&'static str],
}

/// The clients allowed to receive a live event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "each audience must map explicitly to a NATS subject"
)]
pub enum Audience {
    /// Any fleet event subscriber.
    Fleet,
    /// Only subscribers authorized for this profile.
    Profile(i64),
}

/// The public record identity in a live event's wire envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum RecordId {
    /// An integer record ID.
    Number(i64),
    /// A string record ID, such as a UUID or slug.
    Text(String),
}

/// A state change with a typed payload. Include only fields the audience may see.
#[derive(Clone)]
pub struct LiveEvent<T> {
    /// The stable, dotted event type, such as task.updated.
    pub kind: &'static str,
    /// The record that changed.
    pub id: RecordId,
    /// Which clients may receive it.
    pub audience: Audience,
    /// The public fields for this event.
    pub data: T,
}

impl<T> std::fmt::Debug for LiveEvent<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveEvent")
            .field("kind", &self.kind)
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

/// A validated event ready for the Gateway's outbox. Construct it through publish.
pub struct PendingEvent {
    kind: &'static str,
    id: RecordId,
    audience: Audience,
    data: Vec<u8>,
}

impl PendingEvent {
    /// The envelope metadata and serialized event payload.
    pub fn into_parts(self) -> (&'static str, RecordId, Audience, Vec<u8>) {
        (self.kind, self.id, self.audience, self.data)
    }
}

impl std::fmt::Debug for PendingEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingEvent")
            .field("kind", &self.kind)
            .field("audience", &self.audience)
            .finish_non_exhaustive()
    }
}

/// Queues an event after the current SQLite transaction commits, or immediately outside one.
/// This only hands work to the outbox. The publisher performs NATS I/O separately.
///
/// # Errors
///
/// Refuses invalid event types or audiences, serialization errors, and outbox registration failures.
pub async fn publish<T: Serialize>(event: LiveEvent<T>) -> HostResult<()> {
    let kind_ok = event.kind.contains('.')
        && event.kind.split('.').all(|token| {
            !token.is_empty()
                && token.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'-' | b'_')
                })
        });
    if !kind_ok || matches!(event.audience, Audience::Profile(id) if id <= 0) {
        return Err(Refusal::new(
            422,
            "live.invalid_event",
            "The live event type or audience is invalid.",
        ));
    }
    let data = serde_json::to_vec(&event.data).map_err(|_| {
        Refusal::new(
            500,
            "live.serialization_failed",
            "Could not encode the live event.",
        )
    })?;
    let host = laravel::container::resolve::<dyn Host>()
        .await
        .map_err(|_| {
            Refusal::new(
                500,
                "live.unavailable",
                "The live event outbox is unavailable.",
            )
        })?;
    host.publish_live(PendingEvent {
        kind: event.kind,
        id: event.id,
        audience: event.audience,
        data,
    })
    .await
}
