//! What the Mac's agent serves on each way to its Hub, NATS and the message bus, and how it goes from the one to the other
//! ([`orbit_agent::transport`]). Linux has the same in `ways.rs`.
//!
//! The agent serves the Hub's calls, live logs and orders on the bus before anything else of it goes there. It serves the orders
//! and calls on NATS for as long as JetStream holds an order of the node's, the calls because the Hub asks about such an order
//! there.
//!
//! The agent's process holds the WireGuard tunnel, so nothing here ends the agent. What fails is tried again.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context as _;
use futures::FutureExt as _;
use orbit_agent::Uplink;
use orbit_agent::bus::{Bus, HubOrigin, Settings};
use orbit_agent::bus_orders::{self, BusOrders, BusReceipts};
use orbit_agent::hub_calls;
use orbit_agent::identity::Wire;
use orbit_agent::lane::HubKey;
use orbit_agent::transport::{self, Line, NatsOrders, Session, Start};
use orbit_ai_forwarder::PermissionRefresh;
use orbit_bus_client::{Client, Error, client};
use orbit_proto::node_key::NodeKey;
use orbit_proto::seal::SealKey;
use orbit_proto::{Heartbeat, kv, rpc, subject};
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

use super::BusEvents;
use super::calls::MacRpcHandler;
use super::orders::MacOrderHandler;
use crate::credentials;
use crate::journal::Journal;
use crate::orders::ACK_WAIT;

/// The pause before a service that ended is tried again.
const AGAIN: Duration = Duration::from_secs(2);
/// The pause after the bus took the node in and refused what it serves.
const REFUSED: Duration = Duration::from_secs(5);
/// How often the NATS client looks whether the server is still there. What the agent holds of the Hub's word, such as who may use the
/// models, counts only while the connection stands, so one that died silently has to be noticed soon.
const PING: Duration = Duration::from_secs(5);
/// How long an agent on the bus tries to reach NATS at a time.
const DIAL: Duration = Duration::from_secs(10);

/// Starts to get on the bus, which asks the Hub and connects from now on. None for an agent that cannot be there: one that has yet
/// to move to its node's identity, or whose own key cannot be read.
pub(super) fn start_bus(
    wire: &Wire,
    seed: &str,
    state: &Path,
    hub: &HubOrigin,
    hub_key: &HubKey,
) -> Option<Arc<Bus>> {
    if wire.named {
        return None;
    }
    let started = || {
        Bus::start(Settings {
            hub: hub.clone(),
            address: None,
            node: wire.token.clone(),
            key: NodeKey::from_seed(seed).context("the node's seed is no key")?,
            hub_key: hub_key.clone(),
            state: state.to_owned(),
            pace: Default::default(),
        })
    };
    started()
        .inspect_err(|error| {
            let error = format!("{error:#}");
            tracing::error!(%error, "the agent cannot get on the message bus");
        })
        .ok()
        .map(Arc::new)
}

/// The NATS server that the Mac's enrollment named, and who the agent is there.
#[derive(Clone)]
pub(super) struct Nats {
    pub(super) url: String,
    pub(super) node: String,
    /// The file with the node's nkey seed.
    pub(super) seed: PathBuf,
    pub(super) events: Arc<BusEvents>,
}

impl Nats {
    /// Its NATS user may receive replies only under its own inbox prefix.
    fn options(&self) -> anyhow::Result<(async_nats::ConnectOptions, Arc<PermissionRefresh>)> {
        let refresh = Arc::<PermissionRefresh>::default();
        let (events, refreshes) = (Arc::clone(&self.events), Arc::clone(&refresh));
        let seed = credentials::nats_seed(&self.seed)?;
        let options = async_nats::ConnectOptions::with_nkey(seed)
            .custom_inbox_prefix(subject::inbox(&self.node))
            .name(orbit_proto::identity::client(&self.node))
            .ping_interval(PING)
            .event_callback(move |event| {
                events.on(&event);
                refreshes.on_event(&event);
                std::future::ready(())
            });
        Ok((options, refresh))
    }

    /// The connection of an agent that works over NATS. It is there at once and gets through as soon as the server is.
    async fn connect(&self) -> anyhow::Result<async_nats::Client> {
        let (options, refresh) = self.options()?;
        let connect = options.retry_on_initial_connect().connect(&self.url);
        let client = connect
            .await
            .with_context(|| format!("connect to NATS at {}", self.url))?;
        refresh.attach(&client);
        Ok(client)
    }

    /// A connection that stands, for what JetStream still holds for an agent on the bus.
    async fn reach(&self) -> anyhow::Result<async_nats::Client> {
        let (options, refresh) = self.options()?;
        let client = tokio::time::timeout(DIAL, options.connect(&self.url))
            .await
            .context("NATS does not answer")
            .and_then(|connected| Ok(connected?))
            .with_context(|| format!("connect to NATS at {}", self.url))?;
        refresh.attach(&client);
        Ok(client)
    }
}

/// Chooses the way of an agent that starts. One that no NATS server was named to waits for the bus for as long as it takes, and one
/// that has neither way waits for ever: its tunnel goes on, and nobody guesses a server.
///
/// # Errors
/// Neither way is there, and the NATS server cannot even be tried.
pub(super) async fn begin(
    nats: Option<&Nats>,
    bus: Option<&Bus>,
) -> anyhow::Result<Start<async_nats::Client>> {
    match (nats, bus) {
        (Some(nats), bus) => transport::start(bus, nats.connect()).await,
        (None, Some(bus)) => Ok(Start::Bus(transport::reached(bus).await)),
        (None, None) => {
            tracing::error!("this Mac has neither a NATS server nor the message bus to work over");
            std::future::pending().await
        }
    }
}

/// Where the agent reaches its Hub now, which an independent WireGuard tunnel has to lead to ([`super::vmpal::tunnel_admit`]).
#[derive(Clone)]
pub(super) struct ControlTargets {
    /// The NATS server, when the Mac has one.
    pub(super) nats: Option<String>,
    pub(super) hub: HubOrigin,
    pub(super) bus: Option<Arc<Bus>>,
    pub(super) events: Arc<BusEvents>,
}

impl ControlTargets {
    /// The NATS server alone while the agent works over it. After that, and on a Mac without one, the Hub's HTTP origin and every
    /// address of the bus that the Hub certified last. None when the Mac knows no origin.
    pub(super) fn now(&self) -> Vec<String> {
        if let Some(nats) = &self.nats
            && !self.events.on_bus()
        {
            return vec![nats.clone()];
        }
        let Some(origin) = self.hub.get() else {
            return Vec::new();
        };
        let certified = self.bus.iter().flat_map(|bus| bus.endpoints());
        std::iter::once(origin).chain(certified).collect()
    }
}

/// Puts the node's presence every [`orbit_proto::HEARTBEAT_INTERVAL_SECS`] for as long as the agent is on NATS. The message bus knows
/// by itself who is connected. It proves no health: only a state that the Hub took does.
pub(super) async fn keep_presence(
    client: async_nats::Client,
    subject: String,
    heartbeat: impl Fn() -> Heartbeat,
    uplink: Uplink,
) {
    let js = async_nats::jetstream::new(client);
    let puts = async {
        let every = Duration::from_secs(orbit_proto::HEARTBEAT_INTERVAL_SECS);
        let mut tick = tokio::time::interval(every);
        loop {
            tick.tick().await;
            let Ok(payload) = serde_json::to_vec(&heartbeat()) else {
                continue;
            };
            if let Err(err) = kv::put(&js, subject.clone(), payload).await {
                tracing::warn!(%err, "presence put failed");
            }
        }
    };
    tokio::select! {
        () = puts => {}
        () = uplink.left_nats() => {}
    }
}

/// The answers to the Hub's calls over one NATS connection, until the last copy is dropped.
pub(super) type Answers = Arc<AbortOnDropHandle<()>>;

/// What the agent serves on the bus. Dropped, it serves nothing there, and offers no receipt there any more.
pub(super) struct Served {
    _orders: bus_orders::Serving,
    _calls: client::Serving,
    _logs: client::Serving,
}

/// What both ways share.
pub(super) struct Ways {
    /// None on a Mac that was given no NATS server.
    pub(super) nats: Option<Nats>,
    pub(super) line: Line,
    pub(super) events: Arc<BusEvents>,
    /// What carries out the orders. Its connection is replaced by the one of each way.
    pub(super) handler: MacOrderHandler,
    pub(super) calls: Arc<MacRpcHandler>,
    pub(super) journal: Journal,
    pub(super) seal: Arc<SealKey>,
    /// Whether the agent is done with NATS but for what JetStream holds.
    pub(super) leaving: watch::Sender<bool>,
}

impl Ways {
    /// Who the agent is to its Hub.
    fn wire(&self) -> &str {
        &self.handler.ctx.wire
    }

    fn handler(&self, uplink: Uplink) -> MacOrderHandler {
        MacOrderHandler {
            uplink,
            ..self.handler.clone()
        }
    }

    /// Answers the Hub's calls over the NATS connection `client`.
    pub(super) fn answer_nats(&self, client: &async_nats::Client) -> Answers {
        let (client, prefix) = (client.clone(), self.handler.prefix.clone());
        let (node, seal) = (self.wire().to_owned(), Arc::clone(&self.seal));
        let calls = Arc::clone(&self.calls);
        Arc::new(AbortOnDropHandle::new(tokio::spawn(async move {
            loop {
                let (client, seal) = (client.clone(), Arc::clone(&seal));
                if let Err(err) = rpc::serve(client, &prefix, &node, seal, Arc::clone(&calls)).await
                {
                    tracing::error!(%err, "macOS RPC server stopped; retrying");
                }
                tokio::time::sleep(AGAIN).await;
            }
        })))
    }

    fn session(&self, client: async_nats::Client, answers: Answers) -> Session<MacOrderHandler> {
        let uplink = Uplink::over_nats(client.clone(), &self.handler.prefix, self.wire());
        Session {
            handler: self.handler(uplink),
            client,
            lost: std::future::pending().boxed(),
            beside: Box::new(answers),
        }
    }

    /// Carries out the orders of JetStream, over `first` or a connection of its own, until the agent is on the bus and none is left.
    /// NATS is closed then.
    pub(super) async fn serve_nats(&self, first: Option<(async_nats::Client, Answers)>) {
        let Some(nats) = &self.nats else { return };
        let orders = NatsOrders::new(
            &self.handler.prefix,
            self.wire(),
            self.journal.clone(),
            Arc::clone(&self.seal),
            ACK_WAIT,
        );
        let open = || async {
            let client = nats.reach().await?;
            let answers = self.answer_nats(&client);
            Ok(self.session(client, answers))
        };
        loop {
            let held = first
                .as_ref()
                .map(|(client, answers)| self.session(client.clone(), Arc::clone(answers)));
            let leaving = self.leaving.subscribe();
            match orders.serve(held, leaving, open).await {
                Ok(()) => return,
                Err(err) => tracing::warn!(%err, "macOS order loop stopped; retrying"),
            }
            tokio::time::sleep(AGAIN).await;
        }
    }

    /// Serves the calls and logs that come over the bus, and the orders too once `recovered` holds: the clones of a former run come
    /// before any order.
    ///
    /// # Errors
    /// The bus refused one of them, or the client ended.
    async fn serve_bus(
        &self,
        client: &Client,
        recovered: &mut watch::Receiver<bool>,
    ) -> Result<Served, Error> {
        let node = self.wire();
        let calls = hub_calls::serve_calls(client, node, Arc::clone(&self.calls)).await?;
        let logs = hub_calls::serve_logs(client, node, Arc::clone(&self.calls)).await?;
        if recovered.wait_for(|recovered| *recovered).await.is_err() {
            // The agent ends.
            std::future::pending::<()>().await;
        }
        let orders = BusOrders::new(
            node,
            self.handler.ctx.hub_key.clone(),
            self.journal.clone(),
            self.handler(Uplink::over_bus(client.clone(), node)),
            BusReceipts::new(client.clone(), node),
        );
        Ok(Served {
            _orders: orders.serve(client).await?,
            _calls: calls,
            _logs: logs,
        })
    }

    /// Gets the agent on the bus as soon as the node and its Hub are there, and serves it there for good. Everything that goes over
    /// the [`Line`] is there once this returned, and NATS is left to what JetStream holds.
    pub(super) async fn move_to_bus(
        &self,
        bus: &Bus,
        mut recovered: watch::Receiver<bool>,
    ) -> (Client, Served) {
        loop {
            let client = transport::reached(bus).await;
            match self.serve_bus(&client, &mut recovered).await {
                Ok(served) => {
                    self.leaving.send_replace(true);
                    if !self.line.on_bus() {
                        self.line.go(self.events.bus(&client, self.wire()));
                        tracing::info!("the agent moved to the message bus");
                    }
                    return (client, served);
                }
                Err(error) => {
                    tracing::warn!(%error, "the message bus does not take what the node serves");
                    tokio::time::sleep(REFUSED).await;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "ways_tests.rs"]
mod tests;
