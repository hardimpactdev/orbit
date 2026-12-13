//! The target's `TARGET_NOTICES` consumer, pulled through the Gateway's `nats.*` service import.
//!
//! The wire (names, subjects, payloads, the notice) is `orbit-target-notices` in `contracts/`.
//! This is the client: it opens the consumer the Gateway assigned to this connection and pulls
//! one notice at a time. It fails closed: it never reopens its consumer, so a reconnect, a lost
//! consumer or a foreign notice ends it with an error, and the caller opens a new one from a
//! fresh authority snapshot. Behaviour carried over from `orbit-nats` (orbit-php `47c0ccc0`,
//! `client.rs`, `OnLoss::Fail`).

use async_nats::{Client, Request};
use orbit_target_notices::{
    AuthorityRevokedNotice, EnvironmentId, OPEN_PAYLOAD, PULL_PAYLOAD, PullReply, REQUEST_TIMEOUT,
    confirm_open, consumer_name, decode_notice, open_subject, pull_subject, request_inbox,
    target_revoked,
};

/// Transport, refusal or payload error while opening or reading the subscription.
pub type NatsError = Box<dyn std::error::Error + Send + Sync>;

/// This target's notices for one environment and generation.
#[derive(Debug)]
pub struct RevocationSubscription {
    client: Client,
    name: String,
    environment: EnvironmentId,
    generation: u64,
}

impl RevocationSubscription {
    /// Opens the consumer for the authenticated environment and generation on `client`, an
    /// authenticated connection as `conn-target:{environment}:{generation}`.
    ///
    /// # Errors
    ///
    /// Transport errors and an open the Gateway does not confirm.
    pub async fn open(
        client: Client,
        environment: &EnvironmentId,
        generation: u64,
    ) -> Result<Self, NatsError> {
        let name = connection_name(&client);
        let scope = target_revoked(environment, generation);
        let reply = request(&client, &name, open_subject(&name, &scope), OPEN_PAYLOAD).await?;
        confirm_open(&reply.payload, &name)?;
        Ok(Self {
            client,
            name,
            environment: environment.clone(),
            generation,
        })
    }

    /// The next notice. Waits through idle pulls.
    ///
    /// # Errors
    ///
    /// Delivery errors, a reconnect, a lost consumer, a refused pull, invalid JSON and notices
    /// for another environment or generation. After an error, open a new subscription.
    pub async fn next(&mut self) -> Result<AuthorityRevokedNotice, NatsError> {
        loop {
            // A reconnect gives the connection a new name, and the Gateway a new consumer.
            if self.name != connection_name(&self.client) {
                return Err("subscription connection changed".into());
            }
            let message = request(
                &self.client,
                &self.name,
                pull_subject(&self.name),
                PULL_PAYLOAD,
            )
            .await?;
            match PullReply::of(message.status.map(|code| code.as_u16())) {
                PullReply::Idle => {}
                PullReply::Lost => return Err("consumer lost".into()),
                PullReply::Refused => return Err("consumer pull refused".into()),
                PullReply::Delivered => {
                    return Ok(decode_notice(
                        &message.payload,
                        &self.environment,
                        self.generation,
                    )?);
                }
            }
        }
    }
}

/// The consumer name the Gateway gave this connection.
fn connection_name(client: &Client) -> String {
    let info = client.server_info();
    consumer_name(&info.server_id, info.client_id)
}

/// One request, answered under the connection's own inbox grant.
async fn request(
    client: &Client,
    name: &str,
    subject: String,
    payload: &'static str,
) -> Result<async_nats::Message, async_nats::RequestError> {
    let request = Request::new()
        .inbox(request_inbox(name, &client.new_inbox()))
        .payload(payload.into())
        .timeout(Some(REQUEST_TIMEOUT));
    client.send_request(subject, request).await
}
