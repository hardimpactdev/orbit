//! Reports each ended Schedule run to the Gateway, which records it on the Schedule (Orbit's `schedule:complete`).
//!
//! Every [`INTERVAL`] the observer reads the run records in the node's Instance containers
//! ([`crate::executor::schedules::runs`]) and sends each one as a request on `<prefix>.agent.<node>.schedule_runs`. A
//! record leaves the container only after the Gateway answered `ok`; a lost request or a Gateway that is down leaves it
//! for the next read, and the Gateway keeps a run it already holds once.

use std::time::Duration;

use orbit_proto::{ScheduleRunReply, subject};

use crate::executor::roles::Settings;
use crate::executor::schedules::runs::{self, Ended};

/// How often the containers are read.
pub const INTERVAL: Duration = Duration::from_secs(10);
/// How long the Gateway may take to answer one report.
const REPLY: Duration = Duration::from_secs(10);

/// Reads and reports until the agent stops. Failures are logged and retried at the next read.
pub async fn run(client: async_nats::Client, prefix: String, node: String, settings: Settings) {
    let subject = subject::schedule_runs(&prefix, &node);
    let mut tick = tokio::time::interval(INTERVAL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let read = settings.effective();
        let ended = match tokio::task::spawn_blocking(move || runs::collect(&read)).await {
            Ok(Ok(ended)) => ended,
            // A node without Instances has no Incus project to list.
            Ok(Err(err)) => {
                tracing::debug!(%err, "read Schedule runs");
                continue;
            }
            Err(err) => {
                tracing::warn!(%err, "Schedule run read stopped");
                continue;
            }
        };
        for e in ended {
            if report(&client, &subject, &e).await {
                let s = settings.effective();
                let id = e.run.schedule_id.clone();
                match tokio::task::spawn_blocking(move || runs::acknowledge(&s, &e)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(%err, schedule = %id, "remove reported Schedule run")
                    }
                    Err(err) => {
                        tracing::warn!(%err, schedule = %id, "remove reported Schedule run")
                    }
                }
            }
        }
    }
}

/// Whether the Gateway holds the run.
async fn report(client: &async_nats::Client, subject: &str, e: &Ended) -> bool {
    let payload = match serde_json::to_vec(&e.run) {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(%err, "encode Schedule run");
            return false;
        }
    };
    let reply =
        tokio::time::timeout(REPLY, client.request(subject.to_owned(), payload.into())).await;
    match reply {
        Ok(Ok(msg)) => match serde_json::from_slice::<ScheduleRunReply>(&msg.payload) {
            Ok(r) => r.ok,
            Err(err) => {
                tracing::warn!(%err, "bad Schedule run reply");
                false
            }
        },
        Ok(Err(err)) => {
            tracing::debug!(%err, schedule = %e.run.schedule_id, "Schedule run report not answered");
            false
        }
        Err(_) => {
            tracing::debug!(schedule = %e.run.schedule_id, "Schedule run report timed out");
            false
        }
    }
}
