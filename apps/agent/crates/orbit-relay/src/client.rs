//! Pulls from connection-scoped relay consumers through the Gateway service imports.
use std::{marker::PhantomData, time::Duration};

use crate::{
    events::{AuthorityRevokedNotice, EventEnvelope, SequencedEvent},
    ids::EnvironmentId,
    subjects,
};
use async_nats::{jetstream, Client, Request};

/// Transport, metadata or payload error while opening or reading a subscription.
pub type RelayError = Box<dyn std::error::Error + Send + Sync>;

/// A relay connection using the caller's NATS credentials and TLS configuration.
#[derive(Clone, Debug)]
pub struct RelayClient(Client);

impl RelayClient {
    /// Uses an authenticated WebSocket connection. Each request supplies its private inbox.
    pub fn new(client: Client) -> Self {
        Self(client)
    }

    /// Opens this connection's ephemeral record consumer. A pull recreates the consumer after a
    /// reconnect, and once after it disappears; the caller resumes by stream sequence.
    /// # Errors
    /// Returns provisioning or transport errors.
    pub async fn events(&self) -> Result<EventSubscription, RelayError> {
        Subscription::open(
            self.0.clone(),
            "c",
            subjects::EVENTS,
            "events".to_owned(),
            OnLoss::Reprovision,
        )
        .await
    }

    /// Opens the consumer for the authenticated environment and generation. The subscription
    /// fails closed: it never recreates its consumer, so a reconnect or a lost consumer ends it
    /// with an error, and the caller must open a new one from a fresh authority snapshot.
    /// # Errors
    /// Returns provisioning or transport errors.
    pub async fn revocations(
        &self,
        environment: &EnvironmentId,
        generation: u64,
    ) -> Result<RevocationSubscription, RelayError> {
        let subscription = Subscription::open(
            self.0.clone(),
            "t",
            subjects::TARGET_NOTICES,
            subjects::target_revoked(environment, generation),
            OnLoss::Fail,
        )
        .await?;
        Ok(RevocationSubscription {
            subscription,
            environment: environment.clone(),
            generation,
        })
    }
}

/// A pull consumer private to the server-assigned connection ID.
#[derive(Debug)]
pub struct Subscription<T> {
    client: Client,
    role: &'static str,
    stream: &'static str,
    scope: String,
    name: String,
    on_loss: OnLoss,
    kind: PhantomData<T>,
}

/// What a pull does when its consumer is lost or its connection was replaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OnLoss {
    /// Recreates the consumer; the stream replays from the caller's sequence.
    Reprovision,
    /// Ends the subscription with an error.
    Fail,
}

/// How a pull reply's status code is handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reply {
    /// A message.
    Delivered,
    /// The pull expired with nothing to deliver.
    Idle,
    /// The consumer is gone or was replaced.
    Lost,
    /// Any other refusal.
    Refused,
}

impl Reply {
    fn of(status: Option<u16>) -> Self {
        match status {
            None => Self::Delivered,
            Some(408) => Self::Idle,
            Some(404 | 409) => Self::Lost,
            Some(_) => Self::Refused,
        }
    }
}

/// Whether one `pull` may recreate its consumer.
#[derive(Clone, Copy, Debug)]
struct Recovery {
    allowed: bool,
    used: bool,
}

impl Recovery {
    fn new(on_loss: OnLoss) -> Self {
        Self {
            allowed: on_loss == OnLoss::Reprovision,
            used: false,
        }
    }

    /// A reconnect gave the connection a new name, so its consumer must be opened again.
    fn renamed(self) -> bool {
        self.allowed
    }

    /// The consumer disappeared. A pull recreates it at most once.
    fn lost(&mut self) -> bool {
        let recreate = self.allowed && !self.used;
        self.used = true;
        recreate
    }
}

impl<T> Subscription<T> {
    async fn open(
        client: Client,
        role: &'static str,
        stream: &'static str,
        scope: String,
        on_loss: OnLoss,
    ) -> Result<Self, RelayError> {
        let mut subscription = Self {
            client,
            role,
            stream,
            scope,
            name: String::new(),
            on_loss,
            kind: PhantomData,
        };
        subscription.provision().await?;
        Ok(subscription)
    }

    fn connection_name(&self) -> String {
        let info = self.client.server_info();
        format!("conn-{}-{}-{}", self.role, info.server_id, info.client_id)
    }

    async fn request(
        &self,
        name: &str,
        subject: String,
        payload: &'static str,
    ) -> Result<async_nats::Message, async_nats::RequestError> {
        let inbox = format!("_INBOX.{name}.{}", self.client.new_inbox());
        let request = Request::new()
            .inbox(inbox)
            .payload(payload.into())
            .timeout(Some(Duration::from_secs(5)));
        self.client.send_request(subject, request).await
    }

    async fn provision(&mut self) -> Result<(), RelayError> {
        let name = self.connection_name();
        let reply = self
            .request(
                &name,
                format!("relay.open.{}.{name}.{}", self.stream, self.scope),
                "",
            )
            .await?;
        let info: serde_json::Value = serde_json::from_slice(&reply.payload)?;
        if info["name"].as_str() != Some(&name) {
            return Err("relay consumer provisioning failed".into());
        }
        self.name = name;
        Ok(())
    }

    async fn pull(&mut self) -> Result<Option<jetstream::Message>, RelayError> {
        let mut recovery = Recovery::new(self.on_loss);
        loop {
            if self.name != self.connection_name() {
                if !recovery.renamed() {
                    return Err("revocation subscription connection changed".into());
                }
                self.provision().await?;
            }
            let subject = format!("relay.MSG.NEXT.{}.{}", self.stream, self.name);
            let message = match self
                .request(&self.name, subject, r#"{"batch":1,"expires":2000000000}"#)
                .await
            {
                Err(error) if error.kind() == async_nats::RequestErrorKind::NoResponders => {
                    if !recovery.lost() {
                        return Err(error.into());
                    }
                    self.provision().await?;
                    continue;
                }
                result => result?,
            };
            match Reply::of(message.status.map(|code| code.as_u16())) {
                Reply::Idle => {}
                Reply::Lost => {
                    if !recovery.lost() {
                        return Err("relay consumer lost".into());
                    }
                    self.provision().await?;
                }
                Reply::Refused => return Err("relay pull refused".into()),
                Reply::Delivered => {
                    return Ok(Some(jetstream::Message {
                        message,
                        context: jetstream::new(self.client.clone()),
                    }))
                }
            }
        }
    }
}

/// Record stream with `JetStream` sequence numbers for replay.
pub type EventSubscription = Subscription<SequencedEvent>;
/// Target authority notice stream.
#[derive(Debug)]
pub struct RevocationSubscription {
    subscription: Subscription<AuthorityRevokedNotice>,
    environment: EnvironmentId,
    generation: u64,
}

impl EventSubscription {
    /// Reads a broadcast and returns its `JetStream` message with the delivery metadata.
    /// # Errors
    /// Reports delivery, metadata and JSON errors.
    pub async fn next(
        &mut self,
    ) -> Result<Option<(SequencedEvent, jetstream::Message)>, RelayError> {
        let Some(message) = self.pull().await? else {
            return Ok(None);
        };
        let event: EventEnvelope = serde_json::from_slice(&message.payload)?;
        let sequence = message.info()?.stream_sequence;
        Ok(Some((SequencedEvent { sequence, event }, message)))
    }
}
impl RevocationSubscription {
    /// Reads a notice and returns its `JetStream` message with the delivery metadata.
    /// # Errors
    /// Reports delivery errors, a reconnect, a lost consumer, invalid JSON and notices for
    /// another environment or generation. After an error, open a new subscription.
    pub async fn next(
        &mut self,
    ) -> Result<Option<(AuthorityRevokedNotice, jetstream::Message)>, RelayError> {
        let Some(message) = self.subscription.pull().await? else {
            return Ok(None);
        };
        let notice = Self::decode(&message.payload, &self.environment, self.generation)?;
        Ok(Some((notice, message)))
    }

    fn decode(
        payload: &[u8],
        environment: &EnvironmentId,
        generation: u64,
    ) -> Result<AuthorityRevokedNotice, RelayError> {
        let notice: AuthorityRevokedNotice = serde_json::from_slice(payload)?;
        if notice.environment_id != *environment || notice.generation != generation {
            return Err(
                "revocation notice does not match the subscribed environment and generation".into(),
            );
        }
        Ok(notice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_pull_replies() {
        assert_eq!(Reply::of(None), Reply::Delivered);
        assert_eq!(Reply::of(Some(408)), Reply::Idle);
        assert_eq!(Reply::of(Some(404)), Reply::Lost);
        assert_eq!(Reply::of(Some(409)), Reply::Lost);
        assert_eq!(Reply::of(Some(503)), Reply::Refused);
    }

    #[test]
    fn revocations_never_recreate_their_consumer() {
        let mut recovery = Recovery::new(OnLoss::Fail);
        assert!(!recovery.renamed());
        assert!(!recovery.lost());
        assert!(!recovery.lost());
    }

    #[test]
    fn events_recreate_a_lost_consumer_once_per_pull() {
        let mut recovery = Recovery::new(OnLoss::Reprovision);
        assert!(recovery.renamed());
        assert!(recovery.lost());
        assert!(!recovery.lost());
        assert!(recovery.renamed());
    }

    #[test]
    fn rejects_revocations_outside_the_subscription() {
        let payload = br#"{"environment_id":"a.1","generation":2,"revision":7,"edge_ids":[11]}"#;
        let environment = "a.1".parse().expect("environment");
        assert!(RevocationSubscription::decode(payload, &environment, 2).is_ok());
        assert!(RevocationSubscription::decode(payload, &environment, 1).is_err());
        assert!(
            RevocationSubscription::decode(payload, &"a".parse().expect("environment"), 2).is_err()
        );
    }
}
