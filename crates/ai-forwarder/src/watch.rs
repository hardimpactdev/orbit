use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use async_nats::{Client, ConnectOptions, Event, ServerError};
use futures::{FutureExt as _, StreamExt as _};
use hyper::body::Bytes;
use orbit_proto::ask;
use orbit_proto::conn::inventory_changed;
use tokio::sync::watch;

use crate::uplink::{ANSWER, Notice, Uplink, Way};
use crate::{Access, AccessState, AccessUpdate, OpenKey, access_changed, access_updates};

/// The state of the NATS connection. Generations preserve reconnects even when notifications coalesce.
pub type Connection = watch::Receiver<(u64, bool)>;

/// Connects the observer using the node's NATS user and its own inbox. `node` is who the node is on NATS.
pub fn connection_options(
    seed: String,
    node: &str,
    refresh: Arc<PermissionRefresh>,
) -> (ConnectOptions, Connection) {
    let (state, connection) = watch::channel((0, false));
    let options = ConnectOptions::with_nkey(seed)
        .custom_inbox_prefix(orbit_proto::subject::inbox(node))
        .name(orbit_proto::identity::side_client(
            node,
            orbit_proto::identity::MODEL_FORWARDER,
        ))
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
/// so this picks up a subject that Hub granted later. The cooldown stops a reconnect storm when a permission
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
/// The pause after a sync that failed while the node was connected, such as during a Hub restart.
const ACCESS_RETRY: Duration = Duration::from_secs(2);

/// [`follow_access_over`] the node's NATS connection.
///
/// # Errors
///
/// Returns an error when the connection's state can no longer be read.
pub async fn follow_access(
    client: &Client,
    prefix: &str,
    node: &str,
    connection: Connection,
    access: &Access,
    open: &OpenKey<'_>,
) -> Result<()> {
    let uplink = Uplink::over_nats(client.clone(), prefix, node);
    follow_access_over(&uplink, connection, access, open).await
}

/// Keeps `access` equal to the Hub's record. It subscribes before it asks for the complete
/// state, so no change falls between them. A Hub that restarts leaves the node what it holds, and has it ask again. A lost
/// connection drops it: the node cannot hear of a revocation then, and starts from the complete state once it is back.
///
/// On NATS a Hub of the previous release says nothing here when it accepts the destroy of an Instance, or when that destroy fails.
/// Beside one, which is known by the origin it does not name, the node also asks again whenever the Hub notifies its nodes
/// that an Instance changed: the complete state leaves out an Instance that is being destroyed.
///
/// # Errors
///
/// Returns an error when the connection's state can no longer be read.
pub async fn follow_access_over(
    uplink: &Uplink,
    mut connection: Connection,
    access: &Access,
    open: &OpenKey<'_>,
) -> Result<()> {
    let mut warned = false;
    loop {
        connection.wait_for(|(_, connected)| *connected).await?;
        let failed = tokio::select! {
            biased;
            change = connection.changed() => {
                access.forget();
                change?;
                continue;
            }
            result = access_session(uplink, access, open, &mut warned) => result.err(),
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
            biased;
            change = connection.changed() => {
                access.forget();
                change?;
            }
            () = tokio::time::sleep(ACCESS_RETRY) => {}
        }
    }
}

async fn access_session(
    uplink: &Uplink,
    access: &Access,
    open: &OpenKey<'_>,
    warned: &mut bool,
) -> Result<()> {
    // One session goes one way. The connection changes when the agent goes another, and that ends the session.
    let uplink = &uplink.now();
    match &uplink.way() {
        Way::Nats {
            client,
            prefix,
            node,
        } => updated_session(client, prefix, node, uplink, access, open, warned).await,
        Way::Bus { .. } => noticed_session(uplink, access, open, warned).await,
    }
}

/// Asks for the complete state and holds it. Answers whether it has all that the node waits for.
async fn complete_state(uplink: &Uplink, access: &Access, open: &OpenKey<'_>) -> Result<bool> {
    let answer = uplink.ask(ask::MODEL_ACCESS, Bytes::new(), ANSWER).await?;
    // The parser's message can quote the document.
    let state: AccessState = serde_json::from_slice(&answer)
        .map_err(|_| anyhow::anyhow!("invalid model access state"))?;
    Ok(access.replace(state, open))
}

/// Over the message bus, where the Hub says only that something changed: the complete state is read each time.
async fn noticed_session(
    uplink: &Uplink,
    access: &Access,
    open: &OpenKey<'_>,
    warned: &mut bool,
) -> Result<()> {
    let mut changes = uplink
        .changes(Notice::ModelAccess, |prefix, _| access_changed(prefix))
        .await?;
    loop {
        let complete = complete_state(uplink, access, open).await?;
        *warned = false;
        tokio::select! {
            told = changes.next() => drop(told?),
            () = tokio::time::sleep(PENDING_KEY), if !complete && !*access.ready().borrow() => {}
        }
    }
}

/// Over NATS, where the Hub also sends each change in order.
async fn updated_session(
    client: &Client,
    prefix: &str,
    node: &str,
    uplink: &Uplink,
    access: &Access,
    open: &OpenKey<'_>,
    warned: &mut bool,
) -> Result<()> {
    let mut changed = client.subscribe(access_changed(prefix)).await?;
    let mut updates = client.subscribe(access_updates(prefix, node)).await?;
    let mut instances = client.subscribe(inventory_changed(prefix)).await?;
    client.flush().await?;
    loop {
        // The state asked for next holds every change these told of.
        while instances.next().now_or_never().flatten().is_some() {}
        let complete = complete_state(uplink, access, open).await?;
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
                    let current = serde_json::from_slice::<AccessUpdate>(&message.payload)
                        .is_ok_and(|update| access.apply(update, open));
                    if !current {
                        break;
                    }
                }
                message = instances.next() => {
                    message.context("the Instance notifications ended")?;
                    if access.origin().is_none() {
                        break;
                    }
                }
                () = &mut retry, if !complete && !*access.ready().borrow() => break,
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
