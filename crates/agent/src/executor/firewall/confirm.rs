//! Asks the Hub to confirm a changed firewall over a connection opened after the table was loaded. The connection the
//! agent already has proves nothing: an open one survives a table that lets no new one through.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use orbit_proto::firewall::Applied;
pub(super) use orbit_proto::firewall::confirm::TURN;
use orbit_proto::firewall::confirm::{LIMIT, Request, subject};
use orbit_proto::identity::{FIREWALL_CONFIRMATION, side_client};

use crate::hub_switch::{Store, effective_nats_url};

/// How long one connection gets before the next is tried.
const ATTEMPT: Duration = Duration::from_secs(5);
const PAUSE: Duration = Duration::from_millis(500);

/// How this node reaches its Hub.
#[derive(Debug)]
pub(crate) struct Hub {
    /// `ORBIT_NATS_URL`, unless the hub switch names another broker.
    bootstrap: String,
    switch: Store,
    credentials: std::path::PathBuf,
    node: String,
    prefix: String,
}

static HUB: OnceLock<Hub> = OnceLock::new();

/// Names the Hub that confirms this process's firewall changes, before the first one.
pub(crate) fn through(config: &crate::Config) {
    HUB.get_or_init(|| Hub::of(config));
}

/// Answers once the Hub confirmed `applied`, or why it did not by `until`.
pub(super) fn ask(applied: Applied, until: Instant) -> Result<(), String> {
    HUB.get()
        .ok_or("this process does not know its Hub")?
        .ask(applied, until.saturating_duration_since(Instant::now()))
}

/// The port of the broker the node uses now.
pub(super) fn hub_port() -> Result<u16, String> {
    let hub = HUB.get().ok_or("this process does not know its Hub")?;
    let switch = hub.switch.load().map_err(|error| format!("{error:#}"))?;
    crate::nats_port(effective_nats_url(&hub.bootstrap, switch.as_ref()))
        .map(std::num::NonZeroU16::get)
        .ok_or_else(|| "the Hub's address names no port".into())
}

impl Hub {
    fn of(config: &crate::Config) -> Self {
        Self {
            bootstrap: config.nats_url.clone(),
            switch: Store::in_state_dir(&config.roles.state),
            credentials: config.nats_credentials.clone(),
            node: config.node.clone(),
            prefix: config.subject_prefix.clone(),
        }
    }

    /// Runs on a thread and runtime of its own: firewall changes come from blocking and from async callers.
    fn ask(&self, applied: Applied, limit: Duration) -> Result<(), String> {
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

    /// One new connection to the broker the node uses now, and one question over it.
    async fn attempt(&self, applied: Applied) -> anyhow::Result<()> {
        let switch = self.switch.load()?;
        let url = effective_nats_url(&self.bootstrap, switch.as_ref());
        // Not the agent's main connection, which says whether the node is online.
        let name = side_client(&self.node, FIREWALL_CONFIRMATION);
        let options =
            crate::nats_options(&self.credentials, &self.node, &name)?.connection_timeout(ATTEMPT);
        let client = tokio::time::timeout(ATTEMPT, options.connect(url))
            .await
            .context("the broker took no connection")??;
        let request = Request::fresh(applied);
        let payload = serde_json::to_vec(&request)?.into();
        let answer = tokio::time::timeout(
            ATTEMPT,
            client.request(subject(&self.prefix, &self.node), payload),
        )
        .await
        .context("the Hub gave no answer")??;
        anyhow::ensure!(
            request.confirmed_by(&self.node, &answer.payload),
            "the answer confirms another firewall"
        );
        Ok(())
    }
}

#[cfg(test)]
#[path = "confirm_tests.rs"]
pub(super) mod tests;
