//! The Gateway owns the Conn relay inventory. Extensions opt in by Instance ID.

use std::{
    collections::{HashMap, HashSet, VecDeque, hash_map::Entry},
    time::Duration,
};

use async_nats::jetstream::Message;
use futures::{StreamExt as _, stream::FuturesUnordered};
use orbit_extension::{AcceptedTaskTurn, Extension, HostResult, Refusal};
use orbit_proto::{
    conn,
    rpc::{TaskMetrics, TaskMetricsReply, TaskTurn},
    stream, subject,
};

use crate::{AppState, api, db, extensions};

const PROMPT_TIMEOUT: Duration = Duration::from_secs(50);
const METRICS_TIMEOUT: Duration = Duration::from_secs(10);
/// How often JetStream delivers an observation that an extension keeps refusing, before the
/// relay drops it. A refused observation must not hold the consumer's pending window.
const HOOK_DELIVERIES: i64 = 5;

pub async fn start(state: &AppState) -> anyhow::Result<async_nats::Subscriber> {
    let requests = state
        .nats
        .subscribe(conn::inventory_subject(&state.subject_prefix, "*"))
        .await?;
    state.nats.flush().await?;
    Ok(requests)
}

pub async fn serve(state: AppState, mut requests: async_nats::Subscriber) {
    while let Some(request) = requests.next().await {
        if let Err(error) = answer(&state, request).await {
            tracing::warn!(%error, "Conn inventory request failed");
        }
    }
}

async fn answer(state: &AppState, request: async_nats::Message) -> anyhow::Result<()> {
    let Some(node) = request.subject.split('.').nth(2) else {
        return Ok(());
    };
    let Some(reply) = request
        .reply
        .filter(|reply| subject::own_inbox(node, reply))
    else {
        return Ok(());
    };
    let inventory = inventory(node)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let payload = serde_json::to_vec(&inventory)?;
    state.nats.publish(reply, payload.into()).await?;
    Ok(())
}

async fn inventory(node: &str) -> db::Result<conn::Inventory> {
    let mut desired = HashSet::new();
    for slug in db::extensions::enabled().await? {
        if let Some(extension) = extensions::registry().find(&slug) {
            desired.extend(extension.conn_instances().await.map_err(|error| {
                laravel::Error::msg(format!(
                    "could not read Conn relay Instances: {}",
                    error.code
                ))
            })?);
        }
    }
    if desired.is_empty() {
        return Ok(conn::Inventory {
            instances: Vec::new(),
        });
    }

    let rows = db::sql("SELECT i.id FROM instances i
                        JOIN conn_environments e ON e.instance_id = i.id AND e.node = i.node
                        WHERE i.node = ?1 AND i.status = 'active' AND i.power = 'awake' ORDER BY i.id")?
        .bind(node)
        .select()
        .await?;
    let mut instances = Vec::new();
    for row in rows {
        let id = row.try_get::<i64>(0)?;
        if desired.contains(&id) {
            instances
                .push(u64::try_from(id).map_err(|_| laravel::Error::msg("invalid Instance ID"))?);
        }
    }
    Ok(conn::Inventory { instances })
}

pub async fn turn(state: &AppState, call: &TaskTurn) -> HostResult<AcceptedTaskTurn> {
    let target = target(call.instance_id).await?;
    let reply = state
        .bus
        .call(&target.node, &target.seal, call, PROMPT_TIMEOUT)
        .await
        .map_err(|message| Refusal::new(502, "conn.prompt_failed", message))?;
    Ok(AcceptedTaskTurn {
        environment_id: target.environment_id,
        thread_id: reply.thread_id,
        run_id: reply.run_id,
    })
}

pub async fn metrics(
    state: &AppState,
    environment_id: &str,
    call: &TaskMetrics,
) -> HostResult<TaskMetricsReply> {
    let target = target(call.instance_id).await?;
    if target.environment_id != environment_id {
        return Err(unavailable());
    }
    state
        .bus
        .call(&target.node, &target.seal, call, METRICS_TIMEOUT)
        .await
        .map_err(|message| Refusal::new(502, "conn.metrics_failed", message))
}

struct Target {
    node: String,
    seal: String,
    environment_id: String,
}

async fn target(instance_id: u64) -> HostResult<Target> {
    let id = i64::try_from(instance_id).map_err(|_| unavailable())?;
    let instance = db::instances::get(id)
        .await
        .map_err(api::ApiError::from)?
        .filter(|instance| {
            !instance.is_production()
                && instance.status == db::instances::status::ACTIVE
                && instance.power == db::instances::power::AWAKE
        })
        .ok_or_else(unavailable)?;
    if !db::instances::restricted_guest(id)
        .await
        .map_err(api::ApiError::from)?
    {
        return Err(unavailable());
    }
    let environment_id = db::conn::get(id)
        .await
        .map_err(api::ApiError::from)?
        .and_then(|environment| environment.environment_id)
        .ok_or_else(unavailable)?;
    let seal = db::node_seal_key(&instance.node)
        .await
        .map_err(api::ApiError::from)?
        .flatten()
        .ok_or_else(|| Refusal::new(503, "conn.node_unavailable", "The node has no seal key."))?;
    Ok(Target {
        node: instance.node,
        seal,
        environment_id,
    })
}

fn unavailable() -> Refusal {
    Refusal::conflict(
        "conn.instance_unavailable",
        "Conn needs an active restricted Instance.",
    )
}

pub async fn observations(state: &AppState) -> anyhow::Result<()> {
    use async_nats::jetstream::consumer::{self, AckPolicy};

    let stream = async_nats::jetstream::new(state.nats.clone())
        .get_stream(stream::conn_observations(&state.subject_prefix))
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let consumer = stream
        .create_consumer(consumer::pull::Config {
            durable_name: Some("gateway-conn".into()),
            ack_policy: AckPolicy::Explicit,
            ack_wait: Duration::from_secs(120),
            max_ack_pending: 256,
            ..Default::default()
        })
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut messages = consumer
        .messages()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut applying = FuturesUnordered::new();
    let mut waiting = HashMap::<u64, VecDeque<PendingObservation>>::new();
    let mut unacked = HashSet::new();
    loop {
        tokio::select! {
            Some((instance, sequence, result)) = applying.next() => {
                result?;
                unacked.remove(&sequence);
                if let Entry::Occupied(mut entry) = waiting.entry(instance) {
                    if let Some(next) = entry.get_mut().pop_front() {
                        applying.push(apply_observation(next));
                    } else {
                        entry.remove();
                    }
                }
            }
            message = messages.next() => {
                let message = message
                    .ok_or_else(|| anyhow::anyhow!("Conn observation subscription ended"))?
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                let observation: conn::Observation = match serde_json::from_slice(&message.payload) {
                    Ok(observation) => observation,
                    Err(error) => {
                        tracing::warn!(%error, "Invalid Conn observation");
                        ack(&message).await?;
                        continue;
                    }
                };
                let sequence = message.info().map_err(|error| anyhow::anyhow!("{error}"))?.stream_sequence;
                // JetStream may redeliver during a long task Operation. The original delivery
                // is still queued and will be acknowledged after it is applied.
                if !unacked.insert(sequence) {
                    continue;
                }
                let pending = PendingObservation { sequence, message, observation };
                match waiting.entry(pending.observation.instance_id) {
                    Entry::Occupied(mut entry) => entry.get_mut().push_back(pending),
                    Entry::Vacant(entry) => {
                        entry.insert(VecDeque::new());
                        applying.push(apply_observation(pending));
                    }
                }
            }
        }
    }
}

struct PendingObservation {
    sequence: u64,
    message: Message,
    observation: conn::Observation,
}

async fn apply_observation(pending: PendingObservation) -> (u64, u64, anyhow::Result<()>) {
    let result = async {
        let taken = match pending.message.subject.split('.').nth(2) {
            Some(node) => deliver(node, &pending.observation).await?,
            None => true,
        };
        let deliveries = pending
            .message
            .info()
            .map_err(|error| anyhow::anyhow!("{error}"))?
            .delivered;
        match settle(taken, deliveries) {
            Settle::Acknowledge => ack(&pending.message).await,
            // JetStream delivers it again after the acknowledgement wait.
            Settle::Redeliver => Ok(()),
        }
    }
    .await;
    (pending.observation.instance_id, pending.sequence, result)
}

/// What the relay does with an observation after the extensions saw it.
#[derive(Debug, PartialEq, Eq)]
enum Settle {
    Acknowledge,
    Redeliver,
}

/// An observation every extension took is acknowledged. A refused one is delivered again, up to
/// [`HOOK_DELIVERIES`] times, and is then dropped.
fn settle(taken: bool, deliveries: i64) -> Settle {
    if taken || deliveries >= HOOK_DELIVERIES {
        Settle::Acknowledge
    } else {
        Settle::Redeliver
    }
}

async fn ack(message: &Message) -> anyhow::Result<()> {
    message
        .ack()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))
}

/// Hands an observation from `node` to the enabled extensions. An extension's refusal is logged
/// and is not an error here.
pub async fn observed(node: &str, observation: &conn::Observation) -> anyhow::Result<()> {
    deliver(node, observation).await.map(drop)
}

/// [`observed`], with whether every enabled extension took the observation.
async fn deliver(node: &str, observation: &conn::Observation) -> anyhow::Result<bool> {
    let Ok(instance) = i64::try_from(observation.instance_id) else {
        return Ok(true);
    };
    let Some(instance) = db::instances::get(instance)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?
    else {
        return Ok(true);
    };
    if instance.node != node {
        return Ok(true);
    }
    let enabled = db::extensions::enabled()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let registry = extensions::registry();
    Ok(notify(
        enabled.iter().filter_map(|slug| registry.find(slug)),
        observation,
    )
    .await)
}

/// Gives the observation to each extension. One extension's refusal stays its own: it is logged,
/// the other extensions still get the observation, and the relay goes on. Returns whether every
/// extension took it.
async fn notify<'a>(
    extensions: impl Iterator<Item = &'a dyn Extension>,
    observation: &conn::Observation,
) -> bool {
    let mut taken = true;
    for extension in extensions {
        if let Err(refusal) = extension.observe_conn(observation).await {
            tracing::warn!(
                extension = extension.slug(),
                code = refusal.code,
                instance = observation.instance_id,
                event = %observation.event_id,
                "extension refused a Conn observation"
            );
            taken = false;
        }
    }
    taken
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use futures::future::BoxFuture;

    use super::*;

    struct Hook {
        slug: &'static str,
        refuses: bool,
        seen: AtomicUsize,
    }

    impl Hook {
        fn new(slug: &'static str, refuses: bool) -> Self {
            Self {
                slug,
                refuses,
                seen: AtomicUsize::new(0),
            }
        }
    }

    impl Extension for Hook {
        fn slug(&self) -> &'static str {
            self.slug
        }

        fn description(&self) -> &'static str {
            "A Conn observer."
        }

        fn observe_conn<'a>(
            &'a self,
            _observation: &'a conn::Observation,
        ) -> BoxFuture<'a, HostResult<()>> {
            self.seen.fetch_add(1, Ordering::SeqCst);
            let refused = self
                .refuses
                .then(|| Refusal::new(500, "tasks.database", "The task store is unavailable."));
            Box::pin(async move { refused.map_or(Ok(()), Err) })
        }
    }

    /// A refusing hook used to end the consumer, and with it the Gateway. Now it costs one
    /// redelivery: the relay returns, the next extension still sees the observation and the next
    /// observation is delivered as usual.
    #[tokio::test]
    async fn a_refusing_extension_hook_does_not_end_the_relay() {
        let observation = conn::Observation {
            instance_id: 7,
            event_id: "event-1".into(),
            thread_id: "thread".into(),
            project_id: "project".into(),
            delegated: false,
            occurred_at: chrono::Utc::now(),
            initial: false,
            event: conn::Event::TurnFailed {
                run_id: "run".into(),
                error_class: None,
                error_code: None,
            },
        };
        let (refusing, healthy) = (Hook::new("refusing", true), Hook::new("healthy", false));
        let hooks = || [&refusing as &dyn Extension, &healthy].into_iter();

        assert!(!notify(hooks(), &observation).await);
        assert!(!notify(hooks(), &observation).await);
        assert_eq!(refusing.seen.load(Ordering::SeqCst), 2);
        assert_eq!(healthy.seen.load(Ordering::SeqCst), 2);
        assert!(notify([&healthy as &dyn Extension].into_iter(), &observation).await);

        // The refused observation comes back, and leaves the consumer after the last delivery.
        assert_eq!(settle(false, 1), Settle::Redeliver);
        assert_eq!(settle(false, HOOK_DELIVERIES - 1), Settle::Redeliver);
        assert_eq!(settle(false, HOOK_DELIVERIES), Settle::Acknowledge);
        assert_eq!(settle(true, 1), Settle::Acknowledge);
    }
}
