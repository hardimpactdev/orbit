//! Typed subscriptions to Gateway-provisioned `JetStream` consumers.
use std::{fmt, marker::PhantomData};

use async_nats::jetstream::{self, consumer::pull};
use futures_util::StreamExt as _;

use crate::{
    events::{AuthorityRevokedNotice, EventEnvelope, SequencedEvent},
    subjects,
};

/// Transport, metadata or payload error while opening or reading a subscription.
pub type RelayError = Box<dyn std::error::Error + Send + Sync>;

/// A relay connection using the caller's NATS credentials and TLS configuration.
#[derive(Clone, Debug)]
pub struct RelayClient(jetstream::Context);

impl RelayClient {
    /// Uses an authenticated connection, including a WebSocket connection under the ws feature.
    pub fn new(client: async_nats::Client) -> Self {
        Self(jetstream::new(client))
    }

    /// Opens an existing durable record consumer.
    /// # Errors
    /// Returns the `JetStream` lookup or pull error.
    pub async fn events(&self, consumer: &str) -> Result<EventSubscription, RelayError> {
        self.subscription(subjects::EVENTS, consumer).await
    }

    /// Opens the target's existing authority notice consumer.
    /// # Errors
    /// Returns the `JetStream` lookup or pull error.
    pub async fn revocations(&self, consumer: &str) -> Result<RevocationSubscription, RelayError> {
        self.subscription(subjects::TARGET_NOTICES, consumer).await
    }

    async fn subscription<T>(
        &self,
        stream: &str,
        name: &str,
    ) -> Result<Subscription<T>, RelayError> {
        let consumer: jetstream::consumer::PullConsumer =
            self.0.get_consumer_from_stream(name, stream).await?;
        Ok(Subscription {
            messages: consumer.messages().await?,
            kind: PhantomData,
        })
    }
}

/// Deliveries from a durable pull consumer.
pub struct Subscription<T> {
    messages: pull::Stream,
    kind: PhantomData<T>,
}
impl<T> fmt::Debug for Subscription<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscription").finish_non_exhaustive()
    }
}

/// Record stream with `JetStream` sequence numbers for replay.
pub type EventSubscription = Subscription<SequencedEvent>;
/// Target authority notice stream.
pub type RevocationSubscription = Subscription<AuthorityRevokedNotice>;

impl EventSubscription {
    /// Reads a broadcast and returns its message for acknowledgement after processing.
    /// # Errors
    /// Reports delivery, metadata and JSON errors.
    pub async fn next(
        &mut self,
    ) -> Result<Option<(SequencedEvent, jetstream::Message)>, RelayError> {
        let Some(message) = self.messages.next().await.transpose()? else {
            return Ok(None);
        };
        let event: EventEnvelope = serde_json::from_slice(&message.payload)?;
        let sequence = message.info()?.stream_sequence;
        Ok(Some((SequencedEvent { sequence, event }, message)))
    }
}
impl RevocationSubscription {
    /// Reads a notice and returns its message for acknowledgement after processing.
    /// # Errors
    /// Reports delivery and JSON errors.
    pub async fn next(
        &mut self,
    ) -> Result<Option<(AuthorityRevokedNotice, jetstream::Message)>, RelayError> {
        let Some(message) = self.messages.next().await.transpose()? else {
            return Ok(None);
        };
        Ok(Some((serde_json::from_slice(&message.payload)?, message)))
    }
}
