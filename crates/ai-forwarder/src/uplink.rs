//! A node's way to its Hub: what the agent asks, tells and hears there, over NATS or over the message bus.
//!
//! Whoever asks says what in the words of [`orbit_proto::ask`] and gets the Hub's bytes back, which are the same over both. So
//! what an answer means is decided once, by whoever asked, and an [`Uplink`] only carries it.
//!
//! What the Hub tells by itself differs. NATS brings what changed. A notice on the bus says only that something did: the node
//! then reads the whole setting again ([`Changes`]). It does so too when a connection came back, its own or the Hub's, since
//! nobody keeps a notice for who was away.
//!
//! An agent that moves from NATS to the bus while it runs gives its followers one [`Uplink::latest`]: it goes over what the agent
//! uses at that moment.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::{FutureExt as _, Stream, StreamExt as _};
use hyper::body::Bytes;
use orbit_bus_client::client::{Delivery, Event, Feed, Status};
use orbit_bus_client::proto::control::HubPresence;
use orbit_bus_client::proto::fleet;
pub use orbit_bus_client::proto::fleet::Notice;
use orbit_bus_client::proto::{Id, Refusal};
use orbit_bus_client::{Client, Error};
use orbit_proto::object::{BUS_MISSING, BusChunk, ReadError, ReadRequest, Reader};
use orbit_proto::state::NodeState;
use orbit_proto::{ask, github_credentials, kv};
use tokio::sync::watch;

use crate::Connection;

/// How long the Hub may take to answer when nothing else says so.
pub const ANSWER: Duration = Duration::from_secs(10);
/// How long the Hub may take to note something that nobody depends on.
const TOLD: Duration = Duration::from_secs(5);

/// The agent's connection to its Hub, as the node it is there. Clones share the connection.
#[derive(Clone)]
pub struct Uplink(Source);

#[derive(Clone)]
enum Source {
    Fixed(Way),
    /// What the agent uses now.
    Latest(watch::Receiver<Uplink>),
}

#[derive(Clone)]
pub(crate) enum Way {
    Nats {
        client: async_nats::Client,
        prefix: String,
        /// Who the node is on NATS.
        node: String,
    },
    Bus {
        client: Client,
        /// The node's identity.
        node: String,
    },
}

impl Way {
    /// The node's subject for `what` on NATS.
    fn subject(&self, what: &str) -> Result<String, Unanswered> {
        match self {
            Way::Nats { prefix, node, .. } => ask::endpoint(what)
                .map(|endpoint| format!("{prefix}.agent.{node}.{endpoint}"))
                .ok_or_else(|| Unanswered::Lost(format!("NATS has no subject for {what}"))),
            Way::Bus { .. } => Err(Unanswered::Lost("the bus has other subjects".into())),
        }
    }
}

/// Opens a connection to the Hub that is new, and answers once it stands. The one that the agent has proves nothing about a new
/// one.
pub type Dial = Arc<dyn Fn() -> BoxFuture<'static, Result<Uplink, String>> + Send + Sync>;

impl fmt::Debug for Uplink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (transport, node) = match &self.way() {
            Way::Nats { node, .. } => ("nats", node.clone()),
            Way::Bus { node, .. } => ("bus", node.clone()),
        };
        write!(f, "Uplink({transport}, {node})")
    }
}

/// Why the Hub did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unanswered {
    /// Nobody takes such a request from the node on NATS now.
    NoResponders,
    /// The Hub or the bus said no.
    Refused(Refusal),
    /// The request or its answer got lost, or took too long.
    Lost(String),
}

impl Unanswered {
    /// Whether the Hub does not do this for the node. On NATS nobody listens then.
    #[must_use]
    pub fn denied(&self) -> bool {
        match self {
            Self::NoResponders => true,
            Self::Refused(refusal) => refusal.code == ask::DENIED,
            Self::Lost(_) => false,
        }
    }
}

impl fmt::Display for Unanswered {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoResponders => f.write_str("nobody answers the node"),
            Self::Refused(refusal) => refusal.fmt(f),
            Self::Lost(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for Unanswered {}

impl From<Error> for Unanswered {
    fn from(error: Error) -> Self {
        match error {
            Error::Refused(refusal) => Self::Refused(refusal),
            error => Self::Lost(error.to_string()),
        }
    }
}

impl From<async_nats::RequestError> for Unanswered {
    fn from(error: async_nats::RequestError) -> Self {
        match error.kind() {
            async_nats::RequestErrorKind::NoResponders => Self::NoResponders,
            _ => Self::Lost(error.to_string()),
        }
    }
}

impl Uplink {
    /// Over the node's own NATS connection, where it is `node` under the subject prefix `prefix`.
    #[must_use]
    pub fn over_nats(client: async_nats::Client, prefix: &str, node: &str) -> Self {
        Self(Source::Fixed(Way::Nats {
            client,
            prefix: prefix.to_owned(),
            node: node.to_owned(),
        }))
    }

    /// Over the node's connection to the message bus, where it is its identity `node`.
    #[must_use]
    pub fn over_bus(client: Client, node: &str) -> Self {
        Self(Source::Fixed(Way::Bus {
            client,
            node: node.to_owned(),
        }))
    }

    /// Over whatever `now` holds each time it is used. What began on one way ends there.
    #[must_use]
    pub const fn latest(now: watch::Receiver<Self>) -> Self {
        Self(Source::Latest(now))
    }

    pub(crate) fn way(&self) -> Way {
        match &self.0 {
            Source::Fixed(way) => way.clone(),
            Source::Latest(now) => now.borrow().way(),
        }
    }

    /// The one way that this goes now. It stays that one.
    #[must_use]
    pub fn now(&self) -> Self {
        Self(Source::Fixed(self.way()))
    }

    /// The NATS connection, for what only a broker carries: the objects a node writes, and a move to another broker.
    #[must_use]
    pub fn nats(&self) -> Option<async_nats::Client> {
        match self.way() {
            Way::Nats { client, .. } => Some(client),
            Way::Bus { .. } => None,
        }
    }

    /// Whether this goes over the message bus now.
    #[must_use]
    pub fn is_bus(&self) -> bool {
        matches!(self.way(), Way::Bus { .. })
    }

    /// Waits until this goes over NATS no more, for ever when it never goes another way.
    pub async fn left_nats(&self) {
        if let Source::Latest(now) = &self.0
            && now.clone().wait_for(Self::is_bus).await.is_ok()
        {
            return;
        }
        std::future::pending::<()>().await;
    }

    /// The Hub's answer to `payload`, one of the requests that [`orbit_proto::ask`] names as `what`, within `limit`.
    ///
    /// # Errors
    /// The Hub refused it or did not answer.
    pub async fn ask(
        &self,
        what: &str,
        payload: impl Into<Bytes>,
        limit: Duration,
    ) -> Result<Bytes, Unanswered> {
        let way = self.way();
        match &way {
            Way::Bus { client, node } => {
                let subject = fleet::to_hub(what, node);
                Ok(client.call(&subject, payload.into(), limit).await?)
            }
            Way::Nats { client, .. } => {
                let mut request = async_nats::Request::new()
                    .payload(payload.into())
                    .timeout(Some(limit));
                // One subject takes three kinds of request on NATS, and only the header names this one, in both directions.
                let own = what == ask::GITHUB_CREDENTIAL;
                if own {
                    let mut headers = async_nats::HeaderMap::new();
                    headers.insert(
                        github_credentials::REQUEST_HEADER,
                        github_credentials::VERSION,
                    );
                    request = request.headers(headers);
                }
                let reply = client.send_request(way.subject(what)?, request).await?;
                let version = reply
                    .headers
                    .as_ref()
                    .and_then(|headers| headers.get(github_credentials::REQUEST_HEADER));
                if own
                    && version.is_none_or(|version| version.as_str() != github_credentials::VERSION)
                {
                    return Err(Unanswered::Lost("the answer is for another request".into()));
                }
                Ok(reply.payload)
            }
        }
    }

    /// Tells the Hub something that nobody depends on, and gives it up when it does not get there now.
    ///
    /// # Errors
    /// It did not get there.
    pub async fn tell(&self, what: &str, payload: impl Into<Bytes>) -> Result<(), Unanswered> {
        let now = self.now();
        let way = now.way();
        match &way {
            Way::Bus { client, .. } => {
                if *client.hub().borrow() == HubPresence::Offline {
                    return Err(Unanswered::Lost("the Hub is away".into()));
                }
                now.ask(what, payload, TOLD).await.map(drop)
            }
            Way::Nats { client, .. } => client
                .publish(way.subject(what)?, payload.into())
                .await
                .map_err(|error| Unanswered::Lost(error.to_string())),
        }
    }

    /// Has the Hub take the node's whole `state`, and answers once it did. Over the bus the report names the connection that the
    /// node has now: what the Hub heard over another one counts no more.
    ///
    /// # Errors
    /// The Hub did not confirm it. It may have it all the same.
    pub async fn report_state(&self, state: &NodeState) -> Result<(), String> {
        let unreadable = |error: serde_json::Error| format!("write the node state: {error}");
        let now = self.now();
        match &now.way() {
            Way::Nats {
                client,
                prefix,
                node,
            } => {
                let payload = serde_json::to_vec(state).map_err(unreadable)?;
                let js = async_nats::jetstream::new(client.clone());
                kv::put(&js, kv::node_state_subject(prefix, node), payload).await
            }
            Way::Bus { client, .. } => {
                let connection = connection_of(&client.status().borrow());
                let connection = connection.ok_or("the node is not on the message bus")?;
                let payload =
                    ask::state_report(state, &connection.to_string()).map_err(unreadable)?;
                let answer = now.ask(ask::STATE, payload, ANSWER).await;
                answer.map(drop).map_err(|error| error.to_string())
            }
        }
    }

    /// Reads object `name` of the node's own in-bucket through the Hub, chunk by chunk. It ends after the last chunk or the first
    /// error.
    pub fn object(
        &self,
        name: &str,
    ) -> impl Stream<Item = Result<Bytes, ReadError>> + Send + use<> {
        let now = self.now();
        let from = match &now.way() {
            Way::Nats {
                client,
                prefix,
                node,
            } => Object::Nats(Reader::new(client.clone(), prefix, node, name)),
            Way::Bus { .. } => Object::Bus {
                uplink: now,
                name: name.to_owned(),
                after: 0,
            },
        };
        futures::stream::try_unfold(from, async |mut from| {
            Ok(from.next().await?.map(|chunk| (chunk, from)))
        })
    }

    /// Hears from now on when what `notice` names may have changed. On NATS the messages on `subject` tell it, made from the
    /// prefix and the node. What is read after this holds every change before it.
    ///
    /// # Errors
    /// The connection does not take the subscription.
    pub async fn changes(
        &self,
        notice: Notice,
        subject: impl FnOnce(&str, &str) -> String,
    ) -> Result<Changes, Unanswered> {
        let lost = |error: &dyn fmt::Display| Unanswered::Lost(error.to_string());
        Ok(Changes(match &self.way() {
            Way::Nats {
                client,
                prefix,
                node,
            } => {
                let updates = client.subscribe(subject(prefix, node)).await;
                let updates = updates.map_err(|error| lost(&error))?;
                client.flush().await.map_err(|error| lost(&error))?;
                Heard::Nats(updates)
            }
            Way::Bus { client, node } => {
                let mut hub = client.hub();
                hub.mark_unchanged();
                let notices = client.subscribe(&notice.subject(node)).await?;
                Heard::Bus { notices, hub }
            }
        }))
    }

    /// Leaves the Hub. The bus learns of it now, and not only when it misses the node.
    pub async fn close(self) {
        if let Way::Bus { client, .. } = self.way() {
            client.close().await;
        }
    }
}

/// Where an object is read from, and how far.
enum Object {
    Nats(Reader),
    Bus {
        uplink: Uplink,
        name: String,
        /// What the Hub gave for the next request. It alone knows what this stands for.
        after: u64,
    },
}

impl Object {
    async fn next(&mut self) -> Result<Option<Bytes>, ReadError> {
        let (uplink, name, after) = match self {
            Self::Nats(reader) => return reader.next().await,
            Self::Bus {
                uplink,
                name,
                after,
            } => (uplink, name, after),
        };
        let request = ReadRequest {
            name: name.clone(),
            after: *after,
            batch: None,
            max_bytes: None,
            inbox: None,
        };
        let failed = |why: &dyn fmt::Display| ReadError::Failed(why.to_string());
        let request = serde_json::to_vec(&request).map_err(|error| failed(&error))?;
        let answer = uplink.ask(ask::OBJECT, request, ANSWER).await;
        let answer = answer.map_err(|error| match error {
            Unanswered::Refused(refusal) if refusal.code == BUS_MISSING => ReadError::Missing,
            error => failed(&error),
        })?;
        let chunk = BusChunk::decode(&answer).map_err(|why| failed(&why))?;
        Ok(chunk.map(|chunk| {
            *after = chunk.seq;
            chunk.bytes
        }))
    }
}

/// Tells when something that the Hub decides may have changed.
pub struct Changes(Heard);

impl fmt::Debug for Changes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match &self.0 {
            Heard::Nats(_) => "Changes(nats)",
            Heard::Bus { .. } => "Changes(bus)",
        })
    }
}

enum Heard {
    Nats(async_nats::Subscriber),
    Bus {
        notices: Feed<Delivery>,
        hub: watch::Receiver<HubPresence>,
    },
}

impl Changes {
    /// Waits for the next change. NATS brings what the Hub sent with it. None says that the node has to ask: over the bus always,
    /// and there also when either end came back, or the node was too slow, and may have missed something.
    ///
    /// # Errors
    /// Nothing tells it any more.
    pub async fn next(&mut self) -> Result<Option<Bytes>, Unanswered> {
        let (notices, hub) = match &mut self.0 {
            Heard::Nats(updates) => {
                let ended = || Unanswered::Lost("the subscription ended".into());
                return updates
                    .next()
                    .await
                    .map(|message| Some(message.payload))
                    .ok_or_else(ended);
            }
            Heard::Bus { notices, hub } => (notices, hub),
        };
        loop {
            tokio::select! {
                event = notices.next() => {
                    // Nothing exists at the start of a subscription.
                    if event? != Event::Current {
                        break;
                    }
                }
                changed = hub.changed() => {
                    changed.map_err(|_| Unanswered::Lost("the client ended".into()))?;
                    if *hub.borrow_and_update() != HubPresence::Offline {
                        break;
                    }
                }
            }
        }
        // What is asked for next holds every change that these told of too. A subscription that ended says so again.
        while let Some(Ok(_)) = notices.next().now_or_never() {}
        Ok(None)
    }
}

const fn connection_of(status: &Status) -> Option<Id> {
    match &status.connected {
        Some(connected) => Some(connected.connection_id),
        None => None,
    }
}

/// The [`Connection`] that `client` has to the message bus. `heard` learns of each change before anybody else does.
#[must_use]
pub fn bus_connection(client: &Client, heard: impl Fn(bool) + Send + 'static) -> Connection {
    track(client, |status, _| connection_of(status), heard)
}

/// As [`bus_connection`], but it stands only while the Hub is there too, and is another one for another Hub process: that one
/// knows nothing that the node told the one before.
#[must_use]
pub fn bus_reach(client: &Client) -> Connection {
    let reached = |status: &Status, hub: &HubPresence| match hub {
        HubPresence::Online { hub_session_id } => Some((connection_of(status)?, *hub_session_id)),
        HubPresence::Offline => None,
    };
    track(client, reached, |_| {})
}

/// Follows what `now` makes of the client's state until nobody listens, or the client ends.
fn track<K: PartialEq + Send + 'static>(
    client: &Client,
    now: impl Fn(&Status, &HubPresence) -> Option<K> + Send + 'static,
    heard: impl Fn(bool) + Send + 'static,
) -> Connection {
    let (mut status, mut hub) = (client.status(), client.hub());
    let (shown, connection) = watch::channel((0, false));
    tokio::spawn(async move {
        let mut was = None;
        loop {
            let is = now(&status.borrow_and_update(), &hub.borrow_and_update());
            if is != was {
                // Both may have happened since the last look.
                if was.is_some() {
                    heard(false);
                }
                if is.is_some() {
                    heard(true);
                }
                shown.send_modify(|(generation, online)| {
                    *generation += 1;
                    *online = is.is_some();
                });
                was = is;
            }
            let changed = tokio::select! {
                () = shown.closed() => return,
                changed = status.changed() => changed,
                changed = hub.changed() => changed,
            };
            if changed.is_err() {
                // Nobody waits for a client that ended: the sender goes with this.
                if was.is_some() {
                    heard(false);
                }
                return;
            }
        }
    });
    connection
}

#[cfg(test)]
#[path = "uplink_tests.rs"]
mod tests;
