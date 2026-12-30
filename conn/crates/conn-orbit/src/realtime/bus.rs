//! Orbit's change notices over its message bus (`orbit-bus`).
//!
//! `bus` of `GET /api/v1/realtime` says where the bus is, and the `ticket` of the grant lets this
//! device in. A notice says only that something changed: nothing is replayed, so whoever connects,
//! or sees the Hub come back, reads everything again.

use orbit_bus_client::client::{Delivery, Event, Status};
use orbit_bus_client::link::Tuning;
use orbit_bus_client::proto::control::HubPresence;
use orbit_bus_client::proto::{Endpoint, subject::is_subject};
use orbit_bus_client::{Client, Config, Credentials, tls};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use super::{Duration, Pending, TasksInvalidation, orbit_realtime_event, orbit_task_notice};

/// Where the bus is, whom to trust there and what to hear, as the Hub says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Offer {
    endpoints: Vec<Endpoint>,
    root: String,
    subject: String,
}

impl Offer {
    /// Reads a `bus` object that is not null. The error repeats nothing of it.
    pub(super) fn read(bus: &Value) -> Result<Self, &'static str> {
        let endpoints = bus["endpoints"]
            .as_array()
            .filter(|endpoints| !endpoints.is_empty())
            .ok_or("it has no endpoint")?
            .iter()
            .map(|endpoint| endpoint.as_str()?.parse().ok())
            .collect::<Option<Vec<Endpoint>>>()
            .ok_or("an endpoint is not quic://<host>:<port>")?;
        let root = bus["root"].as_str().ok_or("it has no root certificate")?;
        tls::client(root, None).map_err(|_| "its root is not one CA certificate")?;
        let subject = bus["subject"]
            .as_str()
            .filter(|subject| is_subject(subject))
            .ok_or("its subject is not one")?;
        Ok(Self {
            endpoints,
            root: root.to_owned(),
            subject: subject.to_owned(),
        })
    }
}

/// What the Hub says on the bus. `id` is null when only some may know the record.
#[derive(Debug, Deserialize)]
pub(super) struct Notice {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    id: Value,
    #[serde(default)]
    task_id: Value,
}

impl Notice {
    /// Asks for what the same change asks for over NATS. A task that is not named may be any.
    pub(super) fn apply(&self, pending: &mut Pending) {
        let task = if self.task_id.is_null() {
            &self.id
        } else {
            &self.task_id
        };
        let data = json!({"task_id": task, "task_group_id": self.task_id, "id": self.id});
        match self.kind.as_str() {
            "tasks.updated"
            | "task.created"
            | "task.updated"
            | "task.deleted"
            | "agent_thread.updated"
            | "task_group.created"
            | "task_group.updated" => {
                let named = orbit_task_notice(&self.kind, &data);
                pending.enqueue(named.unwrap_or(TasksInvalidation::List));
            }
            kind => {
                if let Some(event) = orbit_realtime_event(kind) {
                    pending.enqueue_orbit_event(event);
                }
            }
        }
    }
}

/// What happened on a [`Link`].
#[derive(Debug)]
pub(super) enum Change {
    /// It hears notices from now on, for the first time or again. Any before were missed.
    Open,
    Notice(Notice),
    /// Some notices were missed.
    Missed,
    /// The Hub left the bus. It may restart, or be on another one from now on: this bus tells of
    /// nothing until it is back.
    HubAway,
    /// The Hub is on the bus again. What it did while it was away was told to nobody.
    HubBack,
    /// It hears nothing: the connection or an attempt to connect ended, or the bus refused the
    /// subscription. It keeps trying.
    Lost,
}

/// One lasting session with the bus an [`Offer`] names. Dropped, it leaves the bus.
#[derive(Debug)]
pub(super) struct Link {
    offer: Offer,
    client: Client,
    status: watch::Receiver<Status>,
    hub: watch::Receiver<HubPresence>,
    heard: mpsc::Receiver<Change>,
    _listener: JoinSet<()>,
}

impl Link {
    /// Starts to connect and returns at once. None when the client cannot start.
    pub(super) fn open(offer: Offer, ticket: Vec<u8>, retry: Duration) -> Option<Self> {
        let client = Client::start(Config {
            endpoints: offer.endpoints.clone(),
            root: offer.root.clone(),
            credentials: Credentials::Ticket(ticket),
            tuning: Tuning::default(),
        })
        .ok()?;
        let (changes, heard) = mpsc::channel(64);
        let mut listener = JoinSet::new();
        listener.spawn(listen(
            client.clone(),
            offer.subject.clone(),
            changes,
            retry,
        ));
        Some(Self {
            status: client.status(),
            hub: client.hub(),
            offer,
            client,
            heard,
            _listener: listener,
        })
    }

    /// Its client and where that connects, to renew its ticket with.
    pub(super) fn session(&self) -> (Offer, Client) {
        (self.offer.clone(), self.client.clone())
    }

    /// Whether the Hub is on this bus now.
    pub(super) fn has_hub(&self) -> bool {
        *self.hub.borrow() != HubPresence::Offline
    }

    /// The next change. Dropping the future loses none.
    pub(super) async fn changed(&mut self) -> Change {
        loop {
            tokio::select! {
                // A loss comes before what was heard ahead of it.
                biased;
                Ok(()) = self.status.changed() => {
                    let status = self.status.borrow_and_update();
                    if status.connected.is_none() && status.last_error.is_some() {
                        return Change::Lost;
                    }
                }
                Ok(()) = self.hub.changed() => {
                    return match *self.hub.borrow_and_update() {
                        HubPresence::Offline => Change::HubAway,
                        HubPresence::Online { .. } => Change::HubBack,
                    };
                }
                Some(change) = self.heard.recv() => {
                    // The connection it opened on may be gone already. The next one opens it again.
                    let stale = matches!(change, Change::Open)
                        && self.status.borrow().connected.is_none();
                    if !stale {
                        return change;
                    }
                }
                else => std::future::pending().await,
            }
        }
    }
}

/// Subscribes to `subject`, again when the bus refuses to go on, and hands on what comes.
async fn listen(client: Client, subject: String, changes: mpsc::Sender<Change>, retry: Duration) {
    loop {
        if let Ok(mut feed) = client.subscribe(&subject).await {
            let mut change = Change::Open;
            loop {
                if changes.send(change).await.is_err() {
                    return;
                }
                change = loop {
                    match feed.next().await {
                        Ok(Event::Item(Delivery::Message { payload, .. })) => {
                            // An unreadable notice still says that something changed.
                            break serde_json::from_slice(&payload)
                                .map_or(Change::Missed, Change::Notice);
                        }
                        Ok(Event::Item(Delivery::Missed(_))) => break Change::Missed,
                        Ok(Event::Interrupted) => break Change::Open,
                        Ok(Event::Current) => {}
                        Err(_) => break Change::Lost,
                    }
                };
                if matches!(change, Change::Lost) {
                    break;
                }
            }
        }
        if changes.send(Change::Lost).await.is_err() {
            return;
        }
        tokio::time::sleep(retry).await;
    }
}
