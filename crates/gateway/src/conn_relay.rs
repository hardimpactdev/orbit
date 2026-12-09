//! The Gateway owns the Conn relay inventory. Extensions opt in by Instance ID.

use std::{collections::HashSet, time::Duration};

use futures::StreamExt as _;
use orbit_extension::{AcceptedTaskTurn, HostResult, Refusal};
use orbit_proto::{
    conn,
    rpc::{TaskMetrics, TaskMetricsReply, TaskTurn},
    stream, subject,
};

use crate::{AppState, api, db, extensions};

const PROMPT_TIMEOUT: Duration = Duration::from_secs(50);
const METRICS_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn start(state: &AppState) -> anyhow::Result<async_nats::Subscriber> {
    let requests = state
        .nats
        .subscribe(conn::inventory_subject(&state.subject_prefix, "*"))
        .await?;
    state.nats.flush().await?;
    Ok(requests)
}

pub(crate) async fn serve(state: AppState, mut requests: async_nats::Subscriber) {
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

pub(crate) async fn turn(state: &AppState, call: &TaskTurn) -> HostResult<AcceptedTaskTurn> {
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

pub(crate) async fn metrics(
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

pub(crate) async fn observations(state: &AppState) -> anyhow::Result<()> {
    use async_nats::jetstream::consumer::{self, AckPolicy};

    let stream = async_nats::jetstream::new(state.nats.clone())
        .get_stream(stream::conn_observations(&state.subject_prefix))
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let consumer = stream
        .get_or_create_consumer(
            "gateway-conn",
            consumer::pull::Config {
                durable_name: Some("gateway-conn".into()),
                ack_policy: AckPolicy::Explicit,
                ack_wait: Duration::from_secs(120),
                max_ack_pending: 1,
                ..Default::default()
            },
        )
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut messages = consumer
        .messages()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    while let Some(message) = messages.next().await {
        let message = message.map_err(|error| anyhow::anyhow!("{error}"))?;
        if let Some(node) = message.subject.split('.').nth(2) {
            match serde_json::from_slice::<conn::Observation>(&message.payload) {
                Ok(observation) => observed(node, &observation).await?,
                Err(error) => tracing::warn!(%error, "Invalid Conn observation"),
            }
        }
        message
            .ack()
            .await
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    }
    anyhow::bail!("Conn observation subscription ended")
}

pub(crate) async fn observed(node: &str, observation: &conn::Observation) -> anyhow::Result<()> {
    let Ok(instance) = i64::try_from(observation.instance_id) else {
        return Ok(());
    };
    let Some(instance) = db::instances::get(instance)
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?
    else {
        return Ok(());
    };
    if instance.node != node {
        return Ok(());
    }
    for slug in db::extensions::enabled()
        .await
        .map_err(|error| anyhow::anyhow!("{error}"))?
    {
        if let Some(extension) = extensions::registry().find(&slug) {
            extension
                .observe_conn(observation)
                .await
                .map_err(|error| anyhow::anyhow!("Conn observation for {slug}: {}", error.code))?;
        }
    }
    Ok(())
}
