use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use async_nats::{Client, ConnectOptions, Event};
use futures::StreamExt as _;
use hyper::body::Bytes;
use tokio::sync::watch;

use crate::{Guards, Snapshot, guard_subject, snapshot_subject};

/// The state of the NATS connection. Generations preserve reconnects even when notifications coalesce.
pub type Connection = watch::Receiver<(u64, bool)>;

/// Connects the observer using the node's NATS user and its own inbox.
pub fn connection_options(seed: String, inbox: String) -> (ConnectOptions, Connection) {
    let (state, connection) = watch::channel((0, false));
    let options = ConnectOptions::with_nkey(seed)
        .custom_inbox_prefix(inbox)
        .name("orbit-agent model forwarder")
        .ping_interval(Duration::from_secs(5))
        .retry_on_initial_connect()
        .event_callback(move |event| {
            let state = state.clone();
            async move {
                track_connection(&state, &event);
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
            let mut updates = client.subscribe(guard_subject(prefix, ">")).await?;
            client.flush().await?;
            let reply = client.request(initial.clone(), Bytes::new()).await?;
            let mut snapshot: Snapshot =
                serde_json::from_slice(&reply.payload).context("invalid model guard snapshot")?;
            let mut revision = snapshot.guards.revision;
            let origin = snapshot.origin;
            current.send_replace(Some(snapshot));
            while let Some(message) = updates.next().await {
                if message.subject.as_str() != own {
                    continue;
                }
                ensure!(
                    message
                        .headers
                        .as_ref()
                        .is_none_or(|headers| headers.get("KV-Operation").is_none()),
                    "model guards must be replaced with a versioned document"
                );
                let guards: Guards = serde_json::from_slice(&message.payload)
                    .context("invalid model guard update")?;
                if guards.revision > revision {
                    revision = guards.revision;
                    snapshot = Snapshot { origin, guards };
                    current.send_replace(Some(snapshot));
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
