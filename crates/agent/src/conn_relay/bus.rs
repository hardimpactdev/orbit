//! The Conn relay over the message bus. No shipped agent starts it yet: NATS serves the fleet.
//!
//! Everything in [`Chats`] is told on each connection of the node and to each run of the Hub. The Hub knows by itself what it
//! had before ([`orbit_proto::ask::CHAT`]), so nothing here remembers where the Hub was. One observation of an Instance is on
//! its way at a time, and none goes before the Hub took the one before it.

use std::sync::Arc;
use std::time::Duration;

use orbit_bus_client::client::{Delivery, Event, Feed, Status};
use orbit_bus_client::proto::Id;
use orbit_bus_client::proto::control::HubPresence;
use orbit_bus_client::proto::fleet::{self, Notice};
use orbit_bus_client::{Client, Error};
use orbit_proto::ask;
use tokio::sync::watch;

use super::chats::Chats;
use super::{Instances, RETRY, Relay, Workers};

/// How long the Hub may take to name the Instances.
const INVENTORY: Duration = Duration::from_secs(10);
/// How long the Hub may take for one observation: its extensions act on it first. What they do goes on after that, and the
/// next call finds what became of it.
const ANSWER: Duration = Duration::from_secs(60);
/// The longest pause after an observation that the Hub did not take. The first is [`super::BUS_PAUSE`], and it doubles.
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// The Hub as this node reaches it now: the node's connection, and the run of the Hub.
type Reach = Option<(Id, Id)>;

/// Watches where the Hub is.
struct Hub {
    status: watch::Receiver<Status>,
    presence: watch::Receiver<HubPresence>,
}

impl Hub {
    fn of(client: &Client) -> Self {
        Self {
            status: client.status(),
            presence: client.hub(),
        }
    }

    fn reach(&self) -> Reach {
        let connection = self.status.borrow().connected.as_ref()?.connection_id;
        match *self.presence.borrow() {
            HubPresence::Online { hub_session_id } => Some((connection, hub_session_id)),
            HubPresence::Offline => None,
        }
    }

    /// Waits until the Hub is reached in another way than `on`, or no more.
    async fn moved(&mut self, on: Reach) {
        while self.reach() == on {
            let changed = tokio::select! {
                changed = self.status.changed() => changed,
                changed = self.presence.changed() => changed,
            };
            if changed.is_err() {
                // The client holds both senders, and whoever waits here holds the client.
                std::future::pending::<()>().await;
            }
        }
    }
}

/// The next time the Instances of the node changed.
async fn noticed(notices: &mut Feed<Delivery>) -> Result<(), Error> {
    // A new connection asks for the names by itself.
    while !matches!(notices.next().await?, Event::Item(_)) {}
    Ok(())
}

impl<I: Instances> Relay<I> {
    /// Follows the Instances that the Hub names over the message bus, and tells it there of their chats. It asks for the names
    /// on each connection, of each run of the Hub, and when they changed. `node` is the node's identity (`nodes.id`).
    ///
    /// # Errors
    /// The bus refused the notices, or the client ended.
    pub async fn follow_bus(self: Arc<Self>, client: Client, node: &str) -> Result<(), Error> {
        let mut notices = client.subscribe(&Notice::Instances.subject(node)).await?;
        let names = fleet::to_hub(ask::CONN_INVENTORY, node);
        let subject: Arc<str> = fleet::to_hub(ask::CHAT, node).into();
        let mut hub = Hub::of(&client);
        let mut workers = Workers::default();
        loop {
            let on = hub.reach();
            if on.is_none() {
                hub.moved(on).await;
                continue;
            }
            let answer = tokio::select! {
                biased;
                () = hub.moved(on) => continue,
                answer = client.call(&names, Default::default(), INVENTORY) => answer,
            };
            let inventory = answer
                .map_err(|error| error.code().unwrap_or("bus.lost").to_owned())
                .and_then(|names| {
                    serde_json::from_slice(&names).map_err(|_| "it is unreadable".to_owned())
                });
            match inventory {
                Ok(inventory) => workers.keep(inventory, |id| {
                    let (relay, client) = (Arc::clone(&self), client.clone());
                    let subject = Arc::clone(&subject);
                    async move {
                        let chats = Chats::default();
                        tokio::join!(
                            relay.relay_instance(id, &chats),
                            tell(&chats, &client, &subject, relay.bus_pause)
                        );
                    }
                }),
                Err(error) => {
                    tracing::warn!(%error, "Conn inventory unavailable");
                    tokio::select! {
                        () = hub.moved(on) => {}
                        change = noticed(&mut notices) => change?,
                        () = tokio::time::sleep(RETRY) => {}
                    }
                    continue;
                }
            }
            tokio::select! {
                () = hub.moved(on) => {}
                change = noticed(&mut notices) => change?,
                () = workers.ended() => {}
            }
        }
    }
}

/// Tells the Hub of `chats` on `subject` for as long as it is polled.
async fn tell(chats: &Chats, client: &Client, subject: &str, first_pause: Duration) {
    let mut hub = Hub::of(client);
    let mut on = None;
    let mut pause = first_pause;
    loop {
        let now = hub.reach();
        if now != on {
            on = now;
            pause = first_pause;
            chats.again();
        }
        let next = if on.is_some() { chats.next() } else { None };
        let Some(chat) = next else {
            tokio::select! {
                () = hub.moved(on) => {}
                () = chats.changed.notified() => {}
            }
            continue;
        };
        let body = serde_json::to_vec(&*chat).expect("Conn observations are JSON");
        let answer = tokio::select! {
            biased;
            // The answer may be lost with the connection, and all is told again anyway.
            () = hub.moved(on) => continue,
            answer = client.call(subject, body.into(), ANSWER) => answer,
        };
        let Err(error) = answer else {
            chats.taken(&chat);
            pause = first_pause;
            continue;
        };
        let (instance, code) = (
            chat.observation.instance_id,
            error.code().unwrap_or("bus.lost"),
        );
        if code == ask::INVALID {
            tracing::warn!(instance, code, "the Hub cannot read a Conn observation");
            chats.taken(&chat);
            continue;
        }
        tracing::debug!(instance, code, "the Hub did not take a Conn observation");
        tokio::select! {
            () = hub.moved(on) => {}
            () = tokio::time::sleep(pause) => {}
        }
        pause = (pause * 2).min(LONGEST_PAUSE);
    }
}
