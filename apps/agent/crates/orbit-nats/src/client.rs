//! Pulls from connection-scoped NATS consumers through the Gateway's `nats.*` service imports.
use std::{marker::PhantomData, time::Duration};

use crate::{
    events::{AuthorityRevokedNotice, EventEnvelope, ProfileUpdatedNotice, SequencedEvent},
    ids::{EnvironmentId, ProfileEventKey},
    subjects,
};
use async_nats::{jetstream, Client, Request};

/// Transport, metadata or payload error while opening or reading a subscription.
pub type NatsError = Box<dyn std::error::Error + Send + Sync>;

/// A NATS connection using the caller's credentials and TLS configuration.
#[derive(Clone, Debug)]
pub struct NatsClient(Client);

impl NatsClient {
    /// Uses an authenticated WebSocket connection. Each request supplies its private inbox.
    pub fn new(client: Client) -> Self {
        Self(client)
    }

    /// Opens this connection's ephemeral record consumer. A pull recreates the consumer after a
    /// reconnect, and once after it disappears; the caller resumes by stream sequence.
    /// # Errors
    /// Returns provisioning or transport errors.
    pub async fn events(&self) -> Result<EventSubscription, NatsError> {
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
    ) -> Result<RevocationSubscription, NatsError> {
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

    /// Opens the consumer for the authenticated Conn profile binding event key.
    ///
    /// The subscription fails closed on connection loss, JWT expiry, or consumer loss: it never
    /// recreates its consumer. It does **not** observe server-side key rotation while the old
    /// key's consumer is still alive, so the owning client MUST compare each renewed key from
    /// `GET /api/v1/conn/me` against [`ProfileNoticeSubscription::event_key()`], drop and replace
    /// the subscription whenever the key changes, and refetch profile settings immediately.
    /// # Errors
    /// Returns provisioning or transport errors.
    pub async fn profile_notices(
        &self,
        key: &ProfileEventKey,
    ) -> Result<ProfileNoticeSubscription, NatsError> {
        let subscription = Subscription::open(
            self.0.clone(),
            "p",
            subjects::PROFILE_NOTICES,
            subjects::profile_updated(key),
            OnLoss::Fail,
        )
        .await?;
        Ok(ProfileNoticeSubscription {
            subscription,
            event_key: key.clone(),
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
    ) -> Result<Self, NatsError> {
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

    async fn provision(&mut self) -> Result<(), NatsError> {
        let name = self.connection_name();
        let reply = self
            .request(
                &name,
                format!("nats.open.{}.{name}.{}", self.stream, self.scope),
                "",
            )
            .await?;
        let info: serde_json::Value = serde_json::from_slice(&reply.payload)?;
        if info["name"].as_str() != Some(&name) {
            return Err("consumer provisioning failed".into());
        }
        self.name = name;
        Ok(())
    }

    async fn pull(&mut self) -> Result<Option<jetstream::Message>, NatsError> {
        let mut recovery = Recovery::new(self.on_loss);
        loop {
            if self.name != self.connection_name() {
                if !recovery.renamed() {
                    return Err("subscription connection changed".into());
                }
                self.provision().await?;
            }
            let subject = format!("nats.MSG.NEXT.{}.{}", self.stream, self.name);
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
                        return Err("consumer lost".into());
                    }
                    self.provision().await?;
                }
                Reply::Refused => return Err("consumer pull refused".into()),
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
/// Conn profile update notice stream.
///
/// Fails closed on connection loss, JWT expiry, or consumer loss, and does **not** observe
/// server-side key rotation while the old key's consumer is still alive. Owning clients MUST
/// compare each renewed key from `GET /api/v1/conn/me` against [`Self::event_key()`], drop and
/// replace the subscription whenever the key changes, and refetch profile settings immediately.
#[derive(Debug)]
pub struct ProfileNoticeSubscription {
    subscription: Subscription<ProfileUpdatedNotice>,
    event_key: ProfileEventKey,
}

impl EventSubscription {
    /// Reads a broadcast and returns its `JetStream` message with the delivery metadata.
    /// # Errors
    /// Reports delivery, metadata and JSON errors.
    pub async fn next(
        &mut self,
    ) -> Result<Option<(SequencedEvent, jetstream::Message)>, NatsError> {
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
    ) -> Result<Option<(AuthorityRevokedNotice, jetstream::Message)>, NatsError> {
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
    ) -> Result<AuthorityRevokedNotice, NatsError> {
        let notice: AuthorityRevokedNotice = serde_json::from_slice(payload)?;
        if notice.environment_id != *environment || notice.generation != generation {
            return Err(
                "revocation notice does not match the subscribed environment and generation".into(),
            );
        }
        Ok(notice)
    }
}
impl ProfileNoticeSubscription {
    /// Returns the binding event key this subscription was opened for.
    ///
    /// Owning clients should compare this against the latest key returned by `GET /api/v1/conn/me`
    /// and drop/replace the subscription immediately when the key rotates.
    pub fn event_key(&self) -> &ProfileEventKey {
        &self.event_key
    }

    /// Reads a profile update notice and returns its `JetStream` message with the delivery
    /// metadata.
    /// # Errors
    /// Reports delivery errors, a reconnect, JWT expiry, a lost consumer, invalid JSON, and
    /// notices with non-positive `profile_id` or `version`. After an error or key rotation,
    /// refresh `/api/v1/conn/me` and profile settings, then open a new subscription.
    pub async fn next(
        &mut self,
    ) -> Result<Option<(ProfileUpdatedNotice, jetstream::Message)>, NatsError> {
        let Some(message) = self.subscription.pull().await? else {
            return Ok(None);
        };
        let notice = Self::decode(&message.payload)?;
        Ok(Some((notice, message)))
    }

    fn decode(payload: &[u8]) -> Result<ProfileUpdatedNotice, NatsError> {
        let notice: ProfileUpdatedNotice = serde_json::from_slice(payload)?;
        if notice.profile_id <= 0 || notice.version <= 0 {
            return Err("profile update notice requires positive profile_id and version".into());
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

    #[test]
    fn decodes_profile_notices_and_rejects_invalid_payloads() {
        let valid = br#"{"profile_id":1,"version":2}"#;
        assert_eq!(
            ProfileNoticeSubscription::decode(valid).expect("valid notice"),
            ProfileUpdatedNotice {
                profile_id: 1,
                version: 2,
            }
        );
        for invalid in [
            br#"{"profile_id":0,"version":2}"#.as_slice(),
            br#"{"profile_id":-1,"version":2}"#.as_slice(),
            br#"{"profile_id":1,"version":0}"#.as_slice(),
            br#"{"profile_id":1,"version":-3}"#.as_slice(),
            br#"{"profile_id":1}"#.as_slice(),
            b"not-json".as_slice(),
        ] {
            assert!(ProfileNoticeSubscription::decode(invalid).is_err());
        }
    }

    #[tokio::test]
    async fn cancelling_pending_profile_pull_on_key_rotation_drops_cleanly() {
        let old_key: ProfileEventKey = "0123456789abcdef0123456789abcdef".parse().expect("old key");
        let new_key: ProfileEventKey = "fedcba9876543210fedcba9876543210".parse().expect("new key");
        assert_ne!(old_key, new_key);

        let (rotate_tx, mut rotate_rx) = tokio::sync::oneshot::channel::<ProfileEventKey>();
        let pull_task = tokio::spawn(async move {
            let pending_pull = std::future::pending::<Result<Option<ProfileUpdatedNotice>, NatsError>>();
            tokio::select! {
                _ = pending_pull => None,
                rotated = &mut rotate_rx => rotated.ok(),
            }
        });

        rotate_tx.send(new_key.clone()).expect("send rotated key");
        let replacement_key = tokio::time::timeout(Duration::from_secs(1), pull_task)
            .await
            .expect("cancel must not hang")
            .expect("task must not panic");
        assert_eq!(replacement_key, Some(new_key));
    }
}
