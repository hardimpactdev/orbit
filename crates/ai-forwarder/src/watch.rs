use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use async_nats::{Client, ConnectOptions, Event, ServerError};
use futures::StreamExt as _;
use hyper::body::Bytes;
use tokio::sync::watch;

use crate::{Guards, Snapshot, guard_subject, snapshot_subject};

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

/// Subscribes before taking a snapshot, then pushes newer revisions without using `JetStream` APIs.
///
/// # Errors
///
/// Returns an error if the subscription ends or its bootstrap fails while connected.
pub async fn follow(
    client: &Client,
    prefix: &str,
    node: &str,
    mut connection: Connection,
    current: watch::Sender<Option<Snapshot>>,
) -> Result<()> {
    let own = guard_subject(prefix, node);
    let initial = snapshot_subject(prefix, node);
    loop {
        connection.wait_for(|(_, connected)| *connected).await?;
        let sync = async {
            let mut updates = client.subscribe(own.clone()).await?;
            client.flush().await?;
            let reply = client.request(initial.clone(), Bytes::new()).await?;
            let snapshot: Snapshot =
                serde_json::from_slice(&reply.payload).context("invalid model guard snapshot")?;
            let mut revision = snapshot.guards.revision;
            let origin = snapshot.origin;
            current.send_replace(Some(snapshot));
            while let Some(message) = updates.next().await {
                ensure!(
                    message
                        .headers
                        .as_ref()
                        .is_none_or(|headers| headers.get("KV-Operation").is_none()),
                    "model guards must be replaced with a versioned document"
                );
                if let Some(newer) = replacement(&mut revision, origin, &message.payload)? {
                    current.send_replace(Some(newer));
                }
            }
            anyhow::bail!("model guard subscription ended")
        };
        let result = tokio::select! {
            biased;
            change = connection.changed() => change.map_err(Into::into),
            result = sync => result,
        };
        current.send_replace(None);
        result?;
    }
}

/// The snapshot a guard update replaces the current one with, when its revision is newer. The update replaces the
/// policies and the Hub's guarded-container tags whole, so a tag removed on the Hub leaves with it.
fn replacement(
    revision: &mut u64,
    origin: Option<std::net::SocketAddr>,
    payload: &[u8],
) -> Result<Option<Snapshot>> {
    let guards: Guards = serde_json::from_slice(payload).context("invalid model guard update")?;
    if guards.revision <= *revision {
        return Ok(None);
    }
    *revision = guards.revision;
    Ok(Some(Snapshot { origin, guards }))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use async_nats::ServerError;
    use serde_json::json;

    use super::{PermissionRefresh, Snapshot, permissions_violation, replacement};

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

    /// The initial snapshot and each newer replacement carry the Hub's guarded-container tags; a stale or repeated
    /// revision never brings an old tag set back, and a snapshot from a Gateway that sends no tags tags nothing.
    #[test]
    fn guard_tags_follow_the_initial_snapshot_and_each_newer_replacement() {
        let initial: Snapshot = serde_json::from_value(json!({
            "origin": "10.0.0.1:8080",
            "guards": {"revision": 3, "models": {}, "guarded": ["instance-8"]},
        }))
        .unwrap();
        assert!(initial.guards.tagged("instance-8"));
        assert!(!initial.guards.tagged("instance-7"));
        assert!(initial.guards.allows("instance-7", "any-model"));
        let origin = initial.origin;
        let mut revision = initial.guards.revision;

        let tagged = json!({"revision": 4, "models": {"instance-8": ["grok"]}, "guarded": ["instance-7", "instance-8"]});
        let next = replacement(&mut revision, origin, tagged.to_string().as_bytes())
            .unwrap()
            .expect("newer revision");
        assert_eq!(next.origin, origin);
        assert!(next.guards.tagged("instance-7") && next.guards.tagged("instance-8"));

        let stale = json!({"revision": 4, "models": {}, "guarded": []});
        assert!(
            replacement(&mut revision, origin, stale.to_string().as_bytes())
                .unwrap()
                .is_none()
        );

        let untagged = json!({"revision": 5, "models": {}});
        let cleared = replacement(&mut revision, origin, untagged.to_string().as_bytes())
            .unwrap()
            .expect("newer revision");
        assert!(cleared.guards.guarded.is_empty());
        assert_eq!(revision, 5);
        assert_eq!(
            serde_json::to_value(&cleared.guards).unwrap(),
            json!({"revision": 5, "models": {}}),
            "an untagged replacement serializes as before"
        );
        assert!(replacement(&mut revision, origin, b"{}").is_err());
    }
}
