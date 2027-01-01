//! What the Linux agent serves on each way to its Hub, NATS and the message bus, and how it goes from the one to the other
//! ([`orbit_agent::transport`]).
//!
//! The agent serves the Hub's orders, calls and live logs on the bus before anything else of it goes there. It serves the orders and
//! calls on NATS for as long as JetStream holds an order of the node's, the calls because the Hub asks about such an order there.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context as _, anyhow};
use futures::FutureExt as _;
use orbit_agent::Uplink;
use orbit_agent::bus::{Bus, Settings};
use orbit_agent::bus_orders::{self, BusOrders, BusReceipts};
use orbit_agent::hub_calls;
use orbit_agent::transport::{self, Line, NatsOrders, Session, Way};
use orbit_ai_forwarder::Dial;
use orbit_bus_client::{Client, Error, client};
use orbit_proto::node_key::NodeKey;
use orbit_proto::{rpc, subject};
use tokio::sync::watch;
use tokio_util::task::AbortOnDropHandle;

use crate::executor::terminal::Terminal;
use crate::executor::{self, Context, calls::Calls, firewall, hub_switch::Broker};
use crate::{CLOSE_WAIT, Config, credentials};

/// The pause after the bus took the node in and refused what it serves.
const AGAIN: Duration = Duration::from_secs(5);
/// How long an agent on the bus tries to reach NATS at a time.
const DIAL: Duration = Duration::from_secs(10);

fn node_key(config: &Config) -> anyhow::Result<NodeKey> {
    let seed = zeroize::Zeroizing::new(credentials::nats_seed(&config.nats_credentials)?);
    NodeKey::from_seed(&seed).context("the node's seed is no key")
}

/// Asks the Hub about a firewall that changes before the agent is anywhere, over the bus with the certificate of an earlier run. It
/// does nothing by itself. None as for [`start_bus`].
pub fn dial_kept(config: &Config, hub_key: &orbit_agent::lane::HubKey) -> Option<Dial> {
    let key = node_key(config).ok().filter(|_| !config.named)?;
    let state = std::path::Path::new(&config.roles.state);
    let (node, hub_key) = (&config.node, hub_key.clone());
    Some(orbit_agent::bus::dial_kept(state, node, key, hub_key))
}

/// Starts to get on the bus, which asks the Hub and connects from now on. None for an agent that cannot be there: one that has yet
/// to move to its node's identity, or whose own key cannot be read.
pub fn start_bus(config: &Config, hub_key: &orbit_agent::lane::HubKey) -> Option<Bus> {
    if config.named {
        return None;
    }
    let started = || {
        let key = node_key(config)?;
        Bus::start(Settings {
            hub: config.hub_origin.clone(),
            address: None,
            node: config.node.clone(),
            key,
            hub_key: hub_key.clone(),
            state: config.roles.state.clone().into(),
            pace: Default::default(),
        })
    };
    started()
        .inspect_err(|error| {
            let error = format!("{error:#}");
            tracing::error!(%error, "the agent cannot get on the message bus");
        })
        .ok()
}

/// The Terminal hears of one connection, the one that brings its orders.
#[derive(Clone)]
pub struct TerminalLink {
    terminal: Arc<Terminal>,
    on_bus: Arc<AtomicBool>,
}

impl TerminalLink {
    pub fn new(terminal: Arc<Terminal>) -> Self {
        Self {
            terminal,
            on_bus: Arc::default(),
        }
    }

    pub fn on_nats_event(&self, event: &async_nats::Event) {
        if !self.on_bus.load(Ordering::SeqCst) {
            orbit_agent::remote_control_terminal::on_bus_event(&self.terminal, event);
        }
    }

    /// The way over the bus that `client` has for `node`. From now on only that connection opens the Terminal, and as with any new
    /// connection that takes a new order.
    pub fn bus(&self, client: &Client, node: &str) -> Way {
        use orbit_agent::remote_control_terminal::on_connection;
        self.on_bus.store(true, Ordering::SeqCst);
        on_connection(&self.terminal, false);
        let terminal = Arc::clone(&self.terminal);
        Way::bus(client, node, move |connected| {
            on_connection(&terminal, connected);
        })
    }
}

/// What the agent serves on the bus. Dropped, it serves nothing there, and offers no receipt there any more.
pub struct Served {
    _orders: bus_orders::Serving,
    _calls: client::Serving,
    _logs: client::Serving,
}

/// What both ways share.
pub struct Ways {
    pub config: Config,
    pub broker: Broker,
    pub line: Line,
    pub terminal: TerminalLink,
    /// What serves the orders. Its connection is replaced by the one of each way.
    pub bus: executor::bus::Bus,
    pub ctx: Arc<Context>,
    pub calls: Arc<Calls>,
    /// Whether the agent is done with NATS but for what JetStream holds.
    pub leaving: watch::Sender<bool>,
}

/// The broker lets go of its client with this.
struct Held(Broker);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.left();
    }
}

impl Ways {
    fn handler(&self, uplink: Uplink) -> executor::bus::LinuxOrderHandler {
        let ctx = Arc::new(self.ctx.over(uplink.clone()));
        let bus = executor::bus::Bus {
            uplink,
            ..self.bus.clone()
        };
        executor::bus::LinuxOrderHandler::new(bus, ctx)
    }

    /// The orders and calls over the NATS connection `client`, which dialed `url`.
    pub fn nats(
        &self,
        client: async_nats::Client,
        url: &str,
    ) -> Session<executor::bus::LinuxOrderHandler> {
        let (prefix, node) = (self.bus.prefix.clone(), self.bus.node.clone());
        self.broker.connected(client.clone(), url);
        let logs = {
            let (prefix, node) = (prefix.clone(), node.clone());
            let publish = self
                .ctx
                .logs
                .clone()
                .publish(client.clone(), move |stream| {
                    subject::log_stream(&prefix, &node, stream)
                });
            AbortOnDropHandle::new(tokio::spawn(publish))
        };
        let mut calls = {
            let (client, prefix, node) = (client.clone(), prefix.clone(), node.clone());
            let (seal, calls) = (Arc::clone(&self.bus.seal), Arc::clone(&self.calls));
            AbortOnDropHandle::new(tokio::spawn(async move {
                match rpc::serve(client, &prefix, &node, seal, calls).await {
                    Ok(()) => anyhow!("the call subscription ended"),
                    Err(error) => error.into(),
                }
            }))
        };
        let (broker, running, leaving) = (
            self.broker.clone(),
            self.bus.running.clone(),
            self.leaving.subscribe(),
        );
        let lost = async move {
            tokio::select! {
                ended = &mut calls => ended.unwrap_or_else(Into::into),
                () = broker.stranded() => {
                    if !*leaving.borrow() {
                        running.close(CLOSE_WAIT).await;
                    }
                    anyhow!(
                        "the hub switch rolled back; restart on the prior NATS broker {}",
                        broker.url()
                    )
                }
            }
        };
        Session {
            handler: self.handler(Uplink::over_nats(client.clone(), &prefix, &node)),
            client,
            lost: lost.boxed(),
            beside: Box::new((logs, Held(self.broker.clone()))),
        }
    }

    /// Carries out the orders of JetStream, over `first` or a connection of its own, until the agent is on the bus and none is left.
    ///
    /// # Errors
    /// The agent is on NATS, and that brings no more orders.
    pub async fn serve_nats(
        &self,
        first: Option<(async_nats::Client, String)>,
    ) -> anyhow::Result<()> {
        let orders = NatsOrders::new(
            &self.bus.prefix,
            &self.bus.node,
            self.bus.journal.clone(),
            Arc::clone(&self.bus.seal),
            crate::orders::ACK_WAIT,
        );
        let first = first.map(|(client, url)| self.nats(client, &url));
        let open = || async {
            let url = self.broker.url();
            // Nobody follows this connection: the agent is on the bus.
            let connection = watch::Sender::new((0, false));
            let terminal = self.terminal.clone();
            let client = crate::connect_nats(&self.config, &url, connection, terminal, DIAL);
            Ok(self.nats(client.await?, &url))
        };
        orders.serve(first, self.leaving.subscribe(), open).await?;
        // The Hub hears now that the node has no broker connection any more.
        self.bus.changed.notify_one();
        Ok(())
    }

    /// Serves the orders, calls and logs that come over the bus.
    ///
    /// # Errors
    /// The bus refused one of them, or the client ended.
    pub async fn serve_bus(&self, client: &Client) -> Result<Served, Error> {
        let node = &self.bus.node;
        let calls = hub_calls::serve_calls(client, node, Arc::clone(&self.calls)).await?;
        let logs = hub_calls::serve_logs(client, node, Arc::clone(&self.calls)).await?;
        let orders = BusOrders::new(
            node,
            self.ctx.hub_key.clone(),
            self.bus.journal.clone(),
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
    pub async fn move_to_bus(&self, bus: &Bus) -> (Client, Served) {
        loop {
            let client = transport::reached(bus).await;
            match self.serve_bus(&client).await {
                Ok(served) => {
                    self.on_bus();
                    if !self.line.on_bus() {
                        self.line.go(self.terminal.bus(&client, &self.bus.node));
                        tracing::info!("the agent moved to the message bus");
                    }
                    return (client, served);
                }
                Err(error) => {
                    tracing::warn!(%error, "the message bus does not take what the node serves");
                    tokio::time::sleep(AGAIN).await;
                }
            }
        }
    }

    fn on_bus(&self) {
        firewall::confirm::goes(true);
        self.leaving.send_replace(true);
    }
}

/// Runs `watch`, the deadline of a staged hub switch. Its rollback has an agent on NATS start again on the prior broker. One on the
/// bus goes on: only its NATS connection goes back, if it still has one.
///
/// # Errors
/// As `watch` ends, for an agent on NATS.
pub async fn watch_switch<F: Future<Output = anyhow::Result<()>>>(
    watch: impl Fn() -> F,
    broker: &Broker,
    uplink: &Uplink,
) -> anyhow::Result<()> {
    loop {
        let ended = watch().await;
        if !uplink.is_bus() {
            return ended.context("watch the hub switch");
        }
        if let Err(error) = ended {
            let error = format!("{error:#}");
            tracing::warn!(%error, "the agent is on the message bus and goes on there");
        }
        broker.clone().follow().await;
    }
}

#[cfg(test)]
#[path = "ways_tests.rs"]
mod tests;
