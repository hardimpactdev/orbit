//! A replica refresh runs separately from deployment. Each send has an Operation-scoped
//! journal id. Only sealed, one-use capabilities cross the Gateway, never snapshot bytes.
use super::{JobError, db_err, require_online, send_action};
use crate::{
    AppState,
    api::instances::replicas::current,
    db::{self, replicas},
};
use orbit_proto::{
    action,
    replica::{Identity, Offer, Order, Plan, Step, Verified},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use uuid::Uuid;

pub fn start(state: &AppState, op: db::Operation) {
    let input = op.input.clone();
    let generation = op.id;
    if input["enabled"] == false {
        super::run(state, op, move |_| async move { Ok(input) });
        return;
    }
    let gateway = state.clone();
    super::run_committing(
        state,
        op,
        move |state| async move {
            let id = input["source_instance_id"].as_i64().ok_or_else(stale)?;
            let destination = input["destination"].as_str().ok_or_else(stale)?;
            let plan = load(&state, id, destination, generation).await?;
            require_online(&state, &plan.destination).await?;
            require_online(&state, &plan.source).await?;
            refresh(&state, plan).await
        },
        move |(p, v)| publish(gateway, p, v),
    );
}

fn stale() -> JobError {
    JobError::coded(
        "instance.replica_stale",
        "The source seed, destination or selected generation changed.",
    )
}

async fn load(
    state: &AppState,
    id: i64,
    destination: &str,
    generation: Uuid,
) -> Result<Plan, JobError> {
    let i = db::instances::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(stale)?;
    let row = replicas::list(id, Some(destination))
        .await
        .map_err(db_err)?
        .pop()
        .filter(|r| r.operation == generation)
        .ok_or_else(stale)?;
    current(state, &i, &row)
        .await
        .map_err(|e| JobError::coded(e.code, e.message))
}

async fn check(state: &AppState, p: &Plan) -> Result<(), JobError> {
    if let Some(ip) = p.destination_ip {
        let cluster = db::clusters::membership(&p.source)
            .await
            .map_err(db_err)?
            .and_then(|m| m.cluster_id)
            .ok_or_else(stale)?;
        if db::clusters::lan_ip_holder(cluster, &p.destination, &ip.to_string())
            .await
            .map_err(db_err)?
            .is_some()
        {
            return Err(stale());
        }
    }
    let mut now = load(state, p.instance_id as i64, &p.destination, p.generation).await?;
    now.destination_ip = now.destination_ip.or(p.destination_ip);
    if now != *p || super::instances::busy(p.instance_id as i64, &[super::instances::DEPLOY]).await
    {
        return Err(stale());
    }
    Ok(())
}

async fn send<T: DeserializeOwned>(
    state: &AppState,
    p: &Plan,
    action: Step,
) -> Result<T, JobError> {
    let order = Order {
        plan: p.clone(),
        action,
    };
    let result = send_action(state, order.node(), action::INSTANCE_REPLICA, json!(order)).await?;
    serde_json::from_value(result)
        .map_err(|_| JobError::coded("instance.replica_invalid", "Invalid replication receipt."))
}

async fn refresh(state: &AppState, mut p: Plan) -> Result<(Plan, Verified), JobError> {
    let ip: std::net::Ipv4Addr = send(state, &p, Step::Probe).await?;
    if p.destination_ip.is_some_and(|expected| ip != expected)
        || !ip.is_private()
        || ip == p.source_ip
    {
        return Err(stale());
    }
    p.destination_ip = Some(ip);
    let result = copy(state, &p).await;
    let cleanup = send::<Value>(state, &p, Step::Cleanup { staging: true }).await;
    let checked = async {
        let v = result?;
        cleanup?;
        check(state, &p).await?;
        Ok(v)
    }
    .await;
    match checked {
        Ok(v) => Ok((p, v)),
        Err(error) => {
            if let Err(e) = send::<Value>(state, &p, Step::Cleanup { staging: false }).await {
                tracing::warn!(generation=%p.generation,code=e.code(),"could not clean up replica candidate");
            }
            Err(error)
        }
    }
}

// This runs under the same write transaction as the successful Operation receipt.
async fn publish(state: AppState, p: Plan, v: Verified) -> db::Result<Value> {
    let id = p.instance_id as i64;
    let retired = replicas::list(id, Some(&p.destination))
        .await?
        .pop()
        .and_then(|row| row.previous);
    if check(&state, &p).await.is_err() || !replicas::publish(id, &p.destination, &v).await? {
        return Err(laravel::Error::msg("replica superseded before publication"));
    }
    if let Some(verified) = retired
        && !super::kinds::instances::seed_held(&state, id)
    {
        let plan = p.clone();
        laravel::db::after_commit(move || async move {
            laravel::task::spawn(async move {
                let generation = verified.generation;
                if let Err(e) = send::<Value>(&state, &plan, Step::Retire { verified }).await {
                    tracing::warn!(%generation,code=e.code(),"retained retired replica");
                }
            });
            Ok(())
        })
        .await?;
    }
    Ok(
        json!({"source":p.source,"destination":p.destination,"generation":p.generation,"snapshot":p.snapshot}),
    )
}

async fn copy(state: &AppState, p: &Plan) -> Result<Verified, JobError> {
    let recipient = db::node_seal_key(&p.destination)
        .await
        .map_err(db_err)?
        .flatten()
        .ok_or_else(stale)?;
    let before: Identity = send(state, p, Step::Inspect).await?;
    if !before.complete(p.nested.is_some()) {
        return Err(stale());
    }
    for part in p.parts() {
        check(state, p).await?;
        let offer: Offer = send(
            state,
            p,
            Step::Offer {
                part,
                recipient: recipient.clone(),
                expected: before.clone(),
            },
        )
        .await?;
        let operation = offer.operation.clone();
        check(state, p).await?;
        send::<Value>(state, p, Step::Pull { part, offer }).await?;
        send::<Value>(state, p, Step::Finish { part, operation }).await?;
    }
    let after: Identity = send(state, p, Step::Inspect).await?;
    if before != after {
        return Err(stale());
    }
    let verified: Verified = send(state, p, Step::Verify).await?;
    if verified.generation != p.generation || !verified.identity.complete(p.nested.is_some()) {
        return Err(stale());
    }
    Ok(verified)
}
