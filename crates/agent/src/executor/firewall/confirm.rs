//! Asks the Hub to confirm a changed firewall over a connection opened after the table was loaded. The connection the
//! agent already has proves nothing: an open one survives a table that lets no new one through.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use orbit_agent::Uplink;
use orbit_ai_forwarder::Dial;
use orbit_proto::ask::FIREWALL_CONFIRM;
use orbit_proto::firewall::Applied;
pub(super) use orbit_proto::firewall::confirm::TURN;
use orbit_proto::firewall::confirm::{LIMIT, Request};
use orbit_proto::identity::{FIREWALL_CONFIRMATION, side_client};

use crate::executor::hub_switch;

/// How long one connection gets before the next is tried.
const ATTEMPT: Duration = Duration::from_secs(5);
const PAUSE: Duration = Duration::from_millis(500);

/// How this node reaches its Hub.
pub(crate) struct Hub {
    /// Who the node is there.
    node: String,
    /// The message bus; none for a node that cannot be on it.
    bus: Mutex<Option<Dial>>,
    /// None for a node that is on nothing but the bus.
    broker: Option<Broker>,
    on: Mutex<On>,
}

/// Which way the agent goes. The start may change the firewall before the agent knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum On {
    Either,
    Nats,
    Bus,
}

/// The way to the Hub over NATS.
#[derive(Clone)]
pub(in crate::executor) struct Broker {
    /// The one the agent uses, asked anew for each connection.
    pub(in crate::executor) active: hub_switch::Broker,
    pub(in crate::executor) credentials: std::path::PathBuf,
    pub(in crate::executor) node: String,
    pub(in crate::executor) prefix: String,
}

static HUB: OnceLock<Hub> = OnceLock::new();

/// Names the Hub that confirms this process's firewall changes, before the first one. Until [`goes`] says which way the agent goes,
/// either does: the message bus through `bus`, which the agent's own connection there replaces ([`bus_is`]), or the broker in effect.
pub(crate) fn through(config: &crate::Config, active: &hub_switch::Broker, bus: Option<Dial>) {
    HUB.get_or_init(|| Hub::of(config, active, bus));
}

/// What opens a new connection to the message bus now that the agent has one.
pub(crate) fn bus_is(dial: Dial) {
    if let Some(hub) = HUB.get() {
        *hub.bus.lock().unwrap_or_else(PoisonError::into_inner) = Some(dial);
    }
}

/// The agent goes over the message bus from now on, or over NATS. A node asks the other way no more.
pub(crate) fn goes(over_bus: bool) {
    if let Some(hub) = HUB.get() {
        hub.goes(over_bus);
    }
}

/// Answers once the Hub confirmed `applied`, or why it did not by `until`.
pub(super) fn ask(applied: Applied, until: Instant) -> Result<(), String> {
    HUB.get()
        .ok_or("this process does not know its Hub")?
        .ask(applied, until.saturating_duration_since(Instant::now()))
}

/// The port of the broker the node uses now; none for a node that reaches its Hub over the message bus. A packet of the node's own
/// opens that way again whenever it was closed.
pub(super) fn hub_port() -> Result<Option<u16>, String> {
    HUB.get()
        .ok_or("this process does not know its Hub")?
        .port()
}

impl Broker {
    /// Opens a new connection each time to the broker the node uses then.
    fn dial(self) -> Dial {
        Arc::new(move || {
            let broker = self.clone();
            Box::pin(async move { broker.connect().await.map_err(|error| format!("{error:#}")) })
        })
    }

    async fn connect(&self) -> anyhow::Result<Uplink> {
        // Not the agent's main connection, which says whether the node is online.
        let name = side_client(&self.node, FIREWALL_CONFIRMATION);
        let options =
            crate::nats_options(&self.credentials, &self.node, &name)?.connection_timeout(ATTEMPT);
        let client = options.connect(self.active.url()).await?;
        Ok(Uplink::over_nats(client, &self.prefix, &self.node))
    }
}

impl Hub {
    fn of(config: &crate::Config, active: &hub_switch::Broker, bus: Option<Dial>) -> Self {
        Self {
            on: Mutex::new(if bus.is_some() { On::Either } else { On::Nats }),
            bus: Mutex::new(bus),
            ..Self::over(Broker {
                active: active.clone(),
                credentials: config.nats_credentials.clone(),
                node: config.node.clone(),
                prefix: config.subject_prefix.clone(),
            })
        }
    }

    fn on(&self) -> On {
        *self.on.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(in crate::executor) fn goes(&self, over_bus: bool) {
        let on = if over_bus { On::Bus } else { On::Nats };
        *self.on.lock().unwrap_or_else(PoisonError::into_inner) = on;
    }

    /// What opens a new connection now, in the order to try.
    fn dials(&self) -> Vec<Dial> {
        let on = self.on();
        let bus = self.bus.lock().unwrap_or_else(PoisonError::into_inner);
        let bus = bus.clone().filter(|_| on != On::Nats);
        let broker = self.broker.clone().filter(|_| on != On::Bus);
        bus.into_iter().chain(broker.map(Broker::dial)).collect()
    }

    /// The port of the broker, as [`hub_port`].
    pub(in crate::executor) fn port(&self) -> Result<Option<u16>, String> {
        let Some(broker) = self.broker.as_ref().filter(|_| self.on() != On::Bus) else {
            return Ok(None);
        };
        crate::nats_port(&broker.active.url())
            .map(|port| Some(port.get()))
            .ok_or_else(|| "the Hub's address names no port".into())
    }

    pub(in crate::executor) fn over(broker: Broker) -> Self {
        Self {
            node: broker.node.clone(),
            bus: Mutex::default(),
            broker: Some(broker),
            on: Mutex::new(On::Nats),
        }
    }

    /// Over the message bus alone, as its identity `node`.
    #[cfg(test)]
    pub(in crate::executor) fn over_bus(node: &str, dial: Dial) -> Self {
        Self {
            node: node.to_owned(),
            bus: Mutex::new(Some(dial)),
            broker: None,
            on: Mutex::new(On::Bus),
        }
    }

    /// Runs on a thread and runtime of its own: firewall changes come from blocking and from async callers.
    pub(in crate::executor) fn ask(&self, applied: Applied, limit: Duration) -> Result<(), String> {
        let ask = || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("start a runtime")?;
            let confirmed = runtime.block_on(self.confirmed(applied, limit));
            // A name lookup that still runs must not hold up what follows a missed limit.
            runtime.shutdown_background();
            confirmed
        };
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("firewall-confirm".into())
                .spawn_scoped(scope, ask)
                .context("start a thread")?
                .join()
                .map_err(|_| anyhow::anyhow!("the confirmation panicked"))?
        })
        .map_err(|error: anyhow::Error| format!("{error:#}"))
    }

    async fn confirmed(&self, applied: Applied, limit: Duration) -> anyhow::Result<()> {
        let mut last = anyhow::anyhow!("no attempt ended in time");
        let tried = tokio::time::timeout(limit, async {
            loop {
                for dial in self.dials() {
                    match self.attempt(&dial, applied).await {
                        Ok(()) => return,
                        Err(error) => last = error,
                    }
                }
                tokio::time::sleep(PAUSE).await;
            }
        });
        tried.await.map_err(|_| {
            last.context(format!(
                "the Hub did not confirm it over a new connection within {} seconds of the change",
                LIMIT.as_secs()
            ))
        })
    }

    /// One new connection to the Hub, and one question over it.
    async fn attempt(&self, dial: &Dial, applied: Applied) -> anyhow::Result<()> {
        let uplink = tokio::time::timeout(ATTEMPT, dial())
            .await
            .context("no new connection to the Hub came about")?
            .map_err(anyhow::Error::msg)?;
        let request = Request::fresh(applied);
        let answer = async {
            let payload = serde_json::to_vec(&request)?;
            let answer = uplink.ask(FIREWALL_CONFIRM, payload, ATTEMPT).await;
            answer.context("the Hub gave no answer")
        };
        let answer = answer.await;
        // The Hub takes the newest connection of a node on the bus for the node's own.
        uplink.close().await;
        anyhow::ensure!(
            request.confirmed_by(&self.node, &answer?),
            "the answer confirms another firewall"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "confirm_tests.rs"]
pub(in crate::executor) mod tests;
