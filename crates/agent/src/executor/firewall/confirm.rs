//! Asks the Hub to confirm a changed firewall over a connection opened after the table was loaded. The connection the
//! agent already has proves nothing: an open one survives a table that lets no new one through.

use std::sync::{Arc, OnceLock};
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
    dial: Dial,
    /// The broker that `dial` goes to; none when it goes to the message bus.
    broker: Option<Broker>,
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

/// Names the Hub that confirms this process's firewall changes, before the first one.
pub(crate) fn through(config: &crate::Config, active: &hub_switch::Broker) {
    HUB.get_or_init(|| Hub::of(config, active));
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
    fn of(config: &crate::Config, active: &hub_switch::Broker) -> Self {
        Self::over(Broker {
            active: active.clone(),
            credentials: config.nats_credentials.clone(),
            node: config.node.clone(),
            prefix: config.subject_prefix.clone(),
        })
    }

    /// The port of the broker, as [`hub_port`].
    pub(in crate::executor) fn port(&self) -> Result<Option<u16>, String> {
        let Some(broker) = &self.broker else {
            return Ok(None);
        };
        crate::nats_port(&broker.active.url())
            .map(|port| Some(port.get()))
            .ok_or_else(|| "the Hub's address names no port".into())
    }

    pub(in crate::executor) fn over(broker: Broker) -> Self {
        Self {
            node: broker.node.clone(),
            dial: broker.clone().dial(),
            broker: Some(broker),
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
                match self.attempt(applied).await {
                    Ok(()) => return,
                    Err(error) => last = error,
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
    async fn attempt(&self, applied: Applied) -> anyhow::Result<()> {
        let uplink = tokio::time::timeout(ATTEMPT, (self.dial)())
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
