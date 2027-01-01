//! Which way the agent goes to its Hub, and how it leaves NATS for the message bus without losing an order, the same on Linux and
//! macOS.
//!
//! An agent that starts tries the bus first ([`start`]). Without it the agent works over NATS and keeps trying. Everything that asks,
//! tells or follows the Hub goes over one [`Line`], and the agent takes that to the bus while it runs. It never takes it back: the
//! bus's client connects again by itself, and only the next start looks at NATS again.
//!
//! The Hub sends a node its orders over the bus as soon as the node is there, so JetStream holds only what came before.
//! [`NatsOrders::serve`] finishes that. It leaves NATS once the node's own consumer has nothing to deliver and waits for no
//! acknowledgement, nothing that came from it still runs here, and every receipt is stored. A pull that brought nothing proves none
//! of that: an order that a former process took comes again only after its acknowledgement wait. While NATS cannot be reached, the
//! agent works over the bus and the rest waits.
//!
//! The orders of both ways share one journal and the claims of one handler, so none runs twice. An order of JetStream keeps the NATS
//! connection that brought it until it ends, and its receipt goes back there, where its Hub waits for it.
//!
//! NATS and everything here that is about it are temporary.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::anyhow;
use async_nats::jetstream::{self, AckKind};
use futures::future::BoxFuture;
use orbit_ai_forwarder::{Connection, Uplink, bus_connection, bus_reach};
use orbit_bus_client::Client;
use orbit_proto::jetstream::{
    Acknowledge, DirectPull, PULL_RETRY_INITIAL, PullBackoff, PullSource, PullStep,
};
use orbit_proto::seal::SealKey;
use orbit_proto::{Receipt, stream};
use serde::Deserialize;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

use crate::bus::Bus;
use crate::journal::Journal;
use crate::orders::{
    CONSUMER_WAIT, JetStreamReceipts, OrderConsumer, OrderDelivery, OrderHandler, ReceiptSink,
};

/// How long an agent that starts waits for the bus before it turns to NATS. Both tries and the first report must fit into the time
/// that an update gives the new agent (`HEALTH_WAIT` of the agent Tool's swap, 30 s).
pub const BUS_FIRST: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 8 });
/// How often an agent that leaves NATS looks whether anything is left there.
const LOOK: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 1000 });
/// How long JetStream may take to tell.
const ANSWER: Duration = Duration::from_secs(5);
/// The first and the longest pause before NATS is tried again.
const AGAIN: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 2000 });
const AGAIN_MAX: Duration = Duration::from_secs(60);
/// How long each step of closing the NATS connection may take.
const CLOSE: Duration = Duration::from_secs(2);
/// JetStream's code for a consumer that does not exist. The Hub makes it before it sends a node its first order over NATS.
const CONSUMER_NOT_FOUND: u64 = 10014;

/// One way to the Hub, and what the agent knows of its connection there.
#[derive(Clone, Debug)]
pub struct Way {
    pub uplink: Uplink,
    /// The node's own connection.
    pub connection: Connection,
    /// The same with the Hub at its other end, where the way can tell.
    pub reach: Connection,
}

impl Way {
    /// Over NATS. `uplink` goes there, and `connection` is its client's.
    #[must_use]
    pub fn nats(uplink: Uplink, connection: Connection) -> Self {
        Self {
            uplink,
            reach: connection.clone(),
            connection,
        }
    }

    /// Over the bus, as its identity `node`. `heard` learns of each change of the connection before anybody else does.
    #[must_use]
    pub fn bus(client: &Client, node: &str, heard: impl Fn(bool) + Send + 'static) -> Self {
        Self {
            uplink: Uplink::over_bus(client.clone(), node),
            connection: bus_connection(client, heard),
            reach: bus_reach(client),
        }
    }
}

/// The way that the agent goes now. Whoever holds one of its parts goes along when that changes, and sees a new connection then.
#[derive(Clone, Debug)]
pub struct Line {
    uplink: Arc<watch::Sender<Uplink>>,
    way: Arc<watch::Sender<Way>>,
    connection: Connection,
    reach: Connection,
}

impl Line {
    /// Call it within a Tokio runtime.
    #[must_use]
    pub fn new(way: Way) -> Self {
        let uplink = watch::Sender::new(way.uplink.clone());
        let way = watch::Sender::new(way);
        Self {
            connection: merged(way.subscribe(), |way| &way.connection),
            reach: merged(way.subscribe(), |way| &way.reach),
            uplink: Arc::new(uplink),
            way: Arc::new(way),
        }
    }

    /// Goes `way` from now on.
    pub fn go(&self, way: Way) {
        // First: whoever hears of the new connection asks over it.
        self.uplink.send_replace(way.uplink.clone());
        self.way.send_replace(way);
    }

    #[must_use]
    pub fn uplink(&self) -> Uplink {
        Uplink::latest(self.uplink.subscribe())
    }

    #[must_use]
    pub fn connection(&self) -> Connection {
        self.connection.clone()
    }

    #[must_use]
    pub fn reach(&self) -> Connection {
        self.reach.clone()
    }

    #[must_use]
    pub fn on_bus(&self) -> bool {
        self.uplink.borrow().is_bus()
    }
}

/// The connection that `of` picks from whatever way is taken. A change of the way is a new connection.
fn merged(mut way: watch::Receiver<Way>, of: fn(&Way) -> &Connection) -> Connection {
    let mut now = of(&way.borrow_and_update()).clone();
    let (shown, connection) = watch::channel(*now.borrow_and_update());
    tokio::spawn(async move {
        loop {
            let ended = tokio::select! {
                moved = way.changed() => {
                    if moved.is_err() {
                        return;
                    }
                    now = of(&way.borrow_and_update()).clone();
                    false
                }
                changed = now.changed() => changed.is_err(),
            };
            let online = now.borrow_and_update().1 && !ended;
            shown.send_modify(|(generation, connected)| {
                *generation += 1;
                *connected = online;
            });
            if ended {
                // Its client is over. Only another way brings a connection now.
                if way.changed().await.is_err() {
                    return;
                }
                way.mark_changed();
            }
        }
    });
    connection
}

/// Waits until the node is on the bus and its Hub is there too.
pub async fn reached(bus: &Bus) -> Client {
    loop {
        let client = bus.client().await;
        let mut reach = bus_reach(&client);
        if reach.wait_for(|(_, there)| *there).await.is_ok() {
            drop(reach);
            return client;
        }
        sleep(AGAIN).await;
    }
}

/// Where an agent begins.
#[derive(Debug)]
pub enum Start<N> {
    Bus(Client),
    Nats(N),
}

/// Chooses the way of an agent that starts: the bus when the Hub is reached there within [`BUS_FIRST`], or else what `nats` connects
/// to. `bus` is none for an agent that may not go there yet.
///
/// # Errors
/// Neither way is there: the error of `nats`.
pub async fn start<N, E>(
    bus: Option<&Bus>,
    nats: impl Future<Output = Result<N, E>>,
) -> Result<Start<N>, E> {
    let Some(bus) = bus.filter(|bus| bus.can_ask()) else {
        return nats.await.map(Start::Nats);
    };
    let reached = reached(bus);
    tokio::pin!(reached);
    if let Ok(client) = timeout(BUS_FIRST, &mut reached).await {
        return Ok(Start::Bus(client));
    }
    tracing::warn!("the message bus is not reached; trying NATS");
    let error = tokio::select! {
        biased;
        client = &mut reached => return Ok(Start::Bus(client)),
        connected = nats => match connected {
            Ok(connected) => return Ok(Start::Nats(connected)),
            Err(error) => error,
        },
    };
    // The bus lets the node in and only the Hub is away, as while it restarts. It comes back there.
    bus.here().map(Start::Bus).ok_or(error)
}

/// What came from JetStream and did not end yet.
#[derive(Debug, Default)]
struct Counts {
    running: usize,
    /// A pull is under way, and may still bring an order.
    pulling: bool,
    /// No pull begins.
    closed: bool,
}

/// An order from JetStream, counted until it is done with.
struct Counted<M> {
    message: M,
    counts: Arc<watch::Sender<Counts>>,
}

impl<M> Drop for Counted<M> {
    fn drop(&mut self) {
        self.counts.send_modify(|counts| counts.running -= 1);
    }
}

impl<M: Acknowledge + Send> Acknowledge for Counted<M> {
    async fn acknowledge(&self, kind: AckKind) -> Result<(), async_nats::Error> {
        self.message.acknowledge(kind).await
    }

    async fn acknowledge_confirmed(&self) -> Result<(), async_nats::Error> {
        self.message.acknowledge_confirmed().await
    }
}

impl<M: OrderDelivery> OrderDelivery for Counted<M> {
    fn payload(&self) -> &[u8] {
        self.message.payload()
    }
}

/// Counts what `source` brings.
struct CountedSource<S> {
    source: S,
    counts: Arc<watch::Sender<Counts>>,
}

impl<S: PullSource + Send> PullSource for CountedSource<S> {
    type Message = Counted<S::Message>;
    type Error = S::Error;

    async fn pull_one(&mut self) -> PullStep<Self::Message, Self::Error> {
        let mut open = self.counts.subscribe();
        loop {
            let begun = self.counts.send_if_modified(|counts| {
                counts.pulling |= !counts.closed;
                counts.pulling
            });
            if begun {
                break;
            }
            // This holds the sender.
            let _ = open.wait_for(|counts| !counts.closed).await;
        }
        let step = self.source.pull_one().await;
        self.counts.send_modify(|counts| {
            counts.pulling = false;
            counts.running += usize::from(matches!(step, PullStep::Message(_)));
        });
        match step {
            PullStep::Message(message) => PullStep::Message(Counted {
                message,
                counts: Arc::clone(&self.counts),
            }),
            PullStep::Empty => PullStep::Empty,
            PullStep::Transient(error) => PullStep::Transient(error),
            PullStep::Fatal(error) => PullStep::Fatal(error),
        }
    }
}

/// The receipts that JetStream has not stored, by order.
type Owed = Arc<Mutex<BTreeMap<String, Receipt>>>;

fn lock(owed: &Owed) -> MutexGuard<'_, BTreeMap<String, Receipt>> {
    owed.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keeps each receipt until `receipts` has it. Its order comes again meanwhile, unless the stream forgot that.
struct Owing<R> {
    receipts: R,
    owed: Owed,
}

impl<R: ReceiptSink> Owing<R> {
    /// Offers what is owed once more. Answers whether nothing is any more.
    async fn settle(&self) -> bool {
        let owed: Vec<_> = lock(&self.owed).values().cloned().collect();
        let mut all = true;
        for receipt in owed {
            all &= self.publish_receipt(&receipt).await;
        }
        all
    }
}

impl<R: ReceiptSink> ReceiptSink for Owing<R> {
    async fn publish_receipt(&self, receipt: &Receipt) -> bool {
        lock(&self.owed).insert(receipt.order.clone(), receipt.clone());
        let stored = self.receipts.publish_receipt(receipt).await;
        if stored {
            lock(&self.owed).remove(&receipt.order);
        }
        stored
    }
}

/// One connection to NATS that brings orders.
pub struct Session<H> {
    pub client: async_nats::Client,
    /// Carries out its orders, each with this connection at hand.
    pub handler: H,
    /// Ends when this connection is of no more use, and says why.
    pub lost: BoxFuture<'static, anyhow::Error>,
    /// What else lives as long as the connection, such as the answers to the Hub's calls about these orders. Dropped before it closes.
    pub beside: Box<dyn Send>,
}

impl<H> Session<H> {
    /// Ends the connection, also for whoever still holds its client.
    async fn close(self) {
        let Self { client, beside, .. } = self;
        drop(beside);
        let _ = timeout(CLOSE, client.flush()).await;
        // A client that is not connected does this once it is.
        let _ = timeout(CLOSE, client.drain()).await;
        let closed = async { while client.flush().await.is_ok() {} };
        if timeout(CLOSE, closed).await.is_err() {
            tracing::warn!("the NATS connection does not close yet");
        }
    }
}

/// Why a session brings no more orders.
struct Ended {
    why: anyhow::Error,
    /// The connection is of no more use.
    over: bool,
}

/// The node's orders in JetStream.
pub struct NatsOrders {
    prefix: String,
    /// Who the node is on NATS.
    node: String,
    journal: Journal,
    seal: Arc<SealKey>,
    /// The acknowledgement wait of the node's consumer ([`crate::orders::ACK_WAIT`]).
    ack_wait: Duration,
    counts: Arc<watch::Sender<Counts>>,
    owed: Owed,
}

impl NatsOrders {
    #[must_use]
    pub fn new(
        prefix: &str,
        node: &str,
        journal: Journal,
        seal: Arc<SealKey>,
        ack_wait: Duration,
    ) -> Self {
        Self {
            prefix: prefix.to_owned(),
            node: node.to_owned(),
            journal,
            seal,
            ack_wait,
            counts: Arc::default(),
            owed: Owed::default(),
        }
    }

    /// Carries out the orders that JetStream brings. Once `leaving` holds it ends when none is left, with the connection closed.
    ///
    /// `first` is the connection that the agent has. Another one comes from `open`, as often as it takes. That happens only while the
    /// agent leaves: until then its orders need the connection.
    ///
    /// # Errors
    /// The connection brings no more orders, and the agent does not leave NATS.
    pub async fn serve<H, F>(
        &self,
        first: Option<Session<H>>,
        leaving: watch::Receiver<bool>,
        open: impl Fn() -> F,
    ) -> anyhow::Result<()>
    where
        H: OrderHandler + Clone,
        F: Future<Output = anyhow::Result<Session<H>>>,
    {
        let mut held = first;
        let mut pause = AGAIN;
        loop {
            let Some(mut session) = held.take() else {
                match open().await {
                    Ok(session) => {
                        held = Some(session);
                        pause = AGAIN;
                    }
                    Err(error) => {
                        let error = format!("{error:#}");
                        if pause == AGAIN {
                            tracing::warn!(%error, "what may wait in JetStream waits until NATS is back");
                        } else {
                            tracing::debug!(%error, again_in = ?pause, "NATS is still away");
                        }
                        sleep(pause).await;
                        pause = (pause * 2).min(AGAIN_MAX);
                    }
                }
                continue;
            };
            let Ended { why, over } = match self.run(&mut session, leaving.clone()).await {
                Ok(()) => {
                    session.close().await;
                    tracing::info!("no order is left in JetStream; the agent left NATS");
                    return Ok(());
                }
                Err(ended) => ended,
            };
            if !*leaving.borrow() {
                return Err(why);
            }
            let why = format!("{why:#}");
            tracing::warn!(%why, "JetStream brings no orders now; trying again");
            // Only a client that is over refuses to flush. One that is away waits.
            let over = over || matches!(timeout(CLOSE, session.client.flush()).await, Ok(Err(_)));
            if over {
                session.close().await;
            } else {
                held = Some(session);
            }
            sleep(AGAIN).await;
        }
    }

    /// Ends well only once `leaving` holds and nothing is left.
    async fn run<H: OrderHandler + Clone>(
        &self,
        session: &mut Session<H>,
        mut leaving: watch::Receiver<bool>,
    ) -> Result<(), Ended> {
        let js = jetstream::new(session.client.clone());
        let receipts = JetStreamReceipts::new(js.clone(), self.prefix.clone(), self.node.clone());
        let consumer = Arc::new(OrderConsumer {
            node: self.node.clone(),
            journal: self.journal.clone(),
            seal: Arc::clone(&self.seal),
            receipts: Owing {
                receipts,
                owed: Arc::clone(&self.owed),
            },
            handler: session.handler.clone(),
        });
        let (stream, name) = (
            stream::orders(&self.prefix),
            stream::node_consumer(&self.node),
        );
        tracing::info!(consumer = %name, ack_wait = ?self.ack_wait, "pulling orders");
        // A pull that a former session gave up brings nothing any more.
        self.counts.send_modify(|counts| {
            counts.pulling = false;
            counts.closed = false;
        });
        let mut source = CountedSource {
            source: DirectPull::new(js, &stream, &name),
            counts: Arc::clone(&self.counts),
        };
        let backoff = PullBackoff::new(PULL_RETRY_INITIAL, CONSUMER_WAIT);
        let pulling = Arc::clone(&consumer).run_source(&mut source, self.ack_wait, backoff);
        let emptied = async {
            if leaving.wait_for(|leaving| *leaving).await.is_err() {
                std::future::pending::<()>().await;
            }
            let info = format!("$JS.API.CONSUMER.INFO.{stream}.{name}");
            self.emptied(&session.client, &info, &consumer.receipts)
                .await;
        };
        tokio::select! {
            pulled = pulling => Err(Ended {
                why: pulled.err().unwrap_or_else(|| anyhow!("the order loop ended")),
                over: false,
            }),
            why = &mut session.lost => Err(Ended { why, over: true }),
            () = emptied => Ok(()),
        }
    }

    /// Waits until nothing of the node's orders is left, neither here nor in JetStream. No pull is under way then.
    async fn emptied(
        &self,
        client: &async_nats::Client,
        info: &str,
        receipts: &Owing<JetStreamReceipts>,
    ) {
        let mut counts = self.counts.subscribe();
        loop {
            // This holds the sender.
            let _ = counts.wait_for(|counts| counts.running == 0).await;
            if nothing_waits(client, info).await {
                // The pull that is under way asked before that, and may still bring an order.
                self.counts.send_modify(|counts| counts.closed = true);
                let _ = counts.wait_for(|counts| !counts.pulling).await;
                let idle = counts.borrow_and_update().running == 0;
                if idle && receipts.settle().await && nothing_waits(client, info).await {
                    return;
                }
                self.counts.send_modify(|counts| counts.closed = false);
            }
            sleep(LOOK).await;
        }
    }
}

/// Whether the consumer that `info` asks for says that it has nothing to deliver and waits for no acknowledgement. Anything else
/// than its word is no.
async fn nothing_waits(client: &async_nats::Client, info: &str) -> bool {
    #[derive(Deserialize)]
    struct Info {
        num_pending: Option<u64>,
        num_ack_pending: Option<u64>,
        error: Option<Refused>,
    }
    #[derive(Deserialize)]
    struct Refused {
        err_code: Option<u64>,
    }
    let asked = timeout(ANSWER, client.request(info.to_owned(), Default::default())).await;
    let answer = match asked {
        Ok(Ok(answer)) => answer,
        Ok(Err(error)) => {
            tracing::debug!(%error, "JetStream does not say what is left");
            return false;
        }
        Err(_) => return false,
    };
    match serde_json::from_slice(&answer.payload) {
        // No consumer, no order: the Hub never sent this node one over NATS.
        Ok(Info {
            error: Some(Refused { err_code }),
            ..
        }) => err_code == Some(CONSUMER_NOT_FOUND),
        Ok(info) => info.num_pending == Some(0) && info.num_ack_pending == Some(0),
        Err(_) => false,
    }
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
