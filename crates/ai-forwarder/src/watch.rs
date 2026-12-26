use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_nats::{Client, ConnectOptions, Event, ServerError};
use futures::StreamExt as _;
use hyper::body::Bytes;
use tokio::sync::watch;

use crate::{Access, OpenKey, Snapshot, Update, access_changed, access_subject, access_updates};

/// The state of the NATS connection. Generations preserve reconnects even when notifications coalesce.
pub type Connection = watch::Receiver<(u64, bool)>;

/// Connects the observer using the node's NATS user and its own inbox.
pub fn connection_options(
    seed: String,
    inbox: String,
    refresh: Arc<PermissionRefresh>,
) -> (ConnectOptions, Connection) {
    let (state, connection) = watch::channel((0, false));
    let options = ConnectOptions::with_nkey(seed)
        .custom_inbox_prefix(inbox)
        .name("orbit-agent model forwarder")
        .ping_interval(Duration::from_secs(5))
        .retry_on_initial_connect()
        .event_callback(move |event| {
            let (state, refresh) = (state.clone(), Arc::clone(&refresh));
            async move {
                track_connection(&state, &event);
                refresh.on_event(&event);
            }
        });
    (options, connection)
}

/// Records connection transitions, including a slow consumer that needs a fresh snapshot.
pub fn track_connection(state: &watch::Sender<(u64, bool)>, event: &Event) {
    state.send_if_modified(|(generation, connected)| {
        match event {
            Event::Connected => *connected = true,
            Event::Disconnected | Event::Closed => *connected = false,
            Event::SlowConsumer(_) if *connected => {}
            _ => return false,
        }
        *generation += 1;
        true
    });
}

/// The shortest time between two reconnects that a permissions violation triggers.
const PERMISSION_RECONNECT_COOLDOWN: Duration = Duration::from_secs(60);

/// Reconnects after the server rejects a subject. A connection keeps the permissions of the JWT it connected with,
/// so this picks up a subject that Gateway granted later. The cooldown stops a reconnect storm when a permission
/// is genuinely missing.
#[derive(Debug, Default)]
pub struct PermissionRefresh {
    client: OnceLock<Client>,
    last: Mutex<Option<Instant>>,
}

impl PermissionRefresh {
    /// Gives the refresh the client to reconnect, once `connect` has returned it.
    pub fn attach(&self, client: &Client) {
        let _ = self.client.set(client.clone());
    }

    /// Reconnects on a permissions violation unless the last such reconnect is within the cooldown.
    pub fn on_event(&self, event: &Event) {
        let Event::ServerError(error) = event else {
            return;
        };
        let Some(client) = permissions_violation(error)
            .then(|| self.client.get())
            .flatten()
        else {
            return;
        };
        if !self.claim(Instant::now()) {
            tracing::warn!(%error, "NATS permissions violation; reconnect skipped during the cooldown");
            return;
        }
        tracing::warn!(%error, "NATS permissions violation; reconnecting to refresh permissions");
        let client = client.clone();
        // The event dispatcher awaits this callback; a full command channel must not stall it.
        tokio::spawn(async move {
            if let Err(error) = client.force_reconnect().await {
                tracing::warn!(%error, "NATS reconnect to refresh permissions failed");
            }
        });
    }

    /// Whether a reconnect at `now` falls outside the cooldown; if so, starts a new cooldown.
    fn claim(&self, now: Instant) -> bool {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if last.is_some_and(|at| now.saturating_duration_since(at) < PERMISSION_RECONNECT_COOLDOWN)
        {
            return false;
        }
        *last = Some(now);
        true
    }
}

/// The NATS server reports a denied subject as `Permissions Violation for Publish to "..."` or `... Subscription to
/// "..."`; async-nats passes it through as an untyped error.
fn permissions_violation(error: &ServerError) -> bool {
    matches!(error, ServerError::Other(message)
        if message.get(..21).is_some_and(|start| start.eq_ignore_ascii_case("permissions violation")))
}

/// How long a node waits for a router key the Hub still has to create before it asks again.
const PENDING_KEY: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(2);

/// Keeps `access` equal to the Hub's record over the node's NATS connection. It subscribes before it asks for the
/// snapshot, so no change falls between them. What the node holds stays in use while the Hub or the broker is away.
///
/// # Errors
///
/// Returns an error when the connection's state can no longer be read.
pub async fn follow(
    client: &Client,
    prefix: &str,
    node: &str,
    mut connection: Connection,
    access: &Access,
    open: &OpenKey<'_>,
) -> Result<()> {
    let mut warned = false;
    loop {
        connection.wait_for(|(_, connected)| *connected).await?;
        let failed = tokio::select! {
            biased;
            change = connection.changed() => { change?; continue; }
            result = session(client, prefix, node, access, open, &mut warned) => result.err(),
        };
        if let Some(error) = failed {
            // A Hub that restarts fails every attempt until it is back.
            if std::mem::replace(&mut warned, true) {
                tracing::debug!(%error, "model access sync failed again, keeping the last state");
            } else {
                tracing::warn!(%error, "model access sync failed, keeping the last state");
            }
        }
        tokio::select! {
            change = connection.changed() => change?,
            () = tokio::time::sleep(RETRY) => {}
        }
    }
}

async fn session(
    client: &Client,
    prefix: &str,
    node: &str,
    access: &Access,
    open: &OpenKey<'_>,
    warned: &mut bool,
) -> Result<()> {
    let mut changed = client.subscribe(access_changed(prefix)).await?;
    let mut updates = client.subscribe(access_updates(prefix, node)).await?;
    client.flush().await?;
    loop {
        let reply = client
            .request(access_subject(prefix, node), Bytes::new())
            .await?;
        // The parser's message can quote the document.
        let snapshot: Snapshot = serde_json::from_slice(&reply.payload)
            .map_err(|_| anyhow::anyhow!("invalid model access snapshot"))?;
        let complete = access.replace(snapshot, open);
        *warned = false;
        let retry = tokio::time::sleep(PENDING_KEY);
        tokio::pin!(retry);
        loop {
            tokio::select! {
                message = changed.next() => {
                    message.context("the model access notifications ended")?;
                    break;
                }
                message = updates.next() => {
                    let message = message.context("the model access updates ended")?;
                    let current = serde_json::from_slice::<Update>(&message.payload)
                        .is_ok_and(|update| access.apply(update, open));
                    if !current {
                        break;
                    }
                }
                () = &mut retry, if !complete && access.upstreams().1.is_none() => break,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use async_nats::ServerError;

    use super::{PermissionRefresh, permissions_violation};

    #[test]
    fn only_a_permissions_violation_refreshes_permissions() {
        for message in [
            r#"Permissions Violation for Publish to "orbit.ai.credentials.node-1""#,
            r#"permissions violation for Subscription to "orbit.guards.node-1""#,
        ] {
            assert!(
                permissions_violation(&ServerError::Other(message.into())),
                "{message}"
            );
        }
        for error in [
            ServerError::AuthorizationViolation,
            ServerError::SlowConsumer(7),
            ServerError::Other("Maximum Payload Violation".into()),
            ServerError::Other("Slow Consumer".into()),
            ServerError::Other("Stale Connection".into()),
            ServerError::Other("Permissions".into()),
        ] {
            assert!(!permissions_violation(&error), "{error}");
        }
    }

    #[test]
    fn permission_reconnects_wait_out_the_cooldown() {
        let refresh = PermissionRefresh::default();
        let start = Instant::now();
        assert!(refresh.claim(start), "the first violation reconnects");
        assert!(!refresh.claim(start + Duration::from_secs(59)));
        assert!(
            refresh.claim(start + Duration::from_secs(60)),
            "the cooldown has passed"
        );
        assert!(!refresh.claim(start + Duration::from_secs(61)));
    }
}
