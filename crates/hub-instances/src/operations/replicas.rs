//! A replica refresh runs separately from deployment. Each send has an Operation-scoped
//! journal id. Only sealed, one-use capabilities cross the Hub, never snapshot bytes.
use super::{JobError, db_err, instances::secs, require_online, send_action};
use crate::{
    AppState,
    api::instances::replicas::{current, ineligible},
    db::{self, replicas},
};
use orbit_proto::{
    action,
    phases::{self as timings, Phases, State},
    replica::{
        Identity, InnerTransfer, Offer, Order, Part, Plan, Probe, RootTransfer, StagedInner, Step,
        Verified, ZfsLock,
    },
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::time::{Duration, Instant};
use uuid::Uuid;

fn done(phases: &Phases, name: &str, elapsed: Duration) {
    phases.record(name, State::Done, elapsed);
}

/// A phase whose order may have used the node's ZFS volume lock: `zfs_lock` says what it waited and held, when either is
/// known and not zero.
fn done_locked(phases: &Phases, name: &str, elapsed: Duration, lock: ZfsLock) {
    let mut entry = timings::entry(State::Done, elapsed);
    if !lock.is_zero() {
        entry["zfs_lock"] = json!(lock);
    }
    phases.insert(name, entry);
}

/// The lock stats of a pull's receipt; none from an older agent.
fn pulled_lock(receipt: &Value) -> ZfsLock {
    ZfsLock::deserialize(&receipt["zfs_lock"]).unwrap_or_default()
}

async fn timed<T: DeserializeOwned>(
    state: &AppState,
    p: &Plan,
    step: Step,
) -> Result<(T, Duration), JobError> {
    let start = Instant::now();
    let result = send(state, p, step).await?;
    Ok((result, start.elapsed()))
}

/// Finishes the Operation of a disabled replica. Its admission fenced the replica at once, which took `elapsed` (phase
/// `disable`) and is all of its work; the result is its input with that.
pub fn finish_disable(state: &AppState, op: db::Operation, elapsed: Duration) {
    let mut result = op.input.clone();
    let phases = Phases::default();
    done(&phases, "disable", elapsed);
    result["phases"] = phases.to_value();
    result["seconds"] = json!(timings::seconds(timings::millis(elapsed)));
    super::run(state, op, move |_| async move { Ok(result) });
}

/// Refreshes an enabled replica.
pub fn start(state: &AppState, op: db::Operation) {
    let input = op.input.clone();
    let generation = op.id;
    let app_state = state.clone();
    super::run_committing(
        state,
        op,
        move |state| async move {
            let started = Instant::now();
            let id = input["source_instance_id"].as_i64().ok_or_else(stale)?;
            let destination = input["destination"].as_str().ok_or_else(stale)?;
            let (plan, _) = load(&state, id, destination, generation).await?;
            require_online(&state, &plan.destination).await?;
            require_online(&state, &plan.source).await?;
            let phases = Phases::default();
            let (p, v) = refresh(&state, plan, &phases).await?;
            Ok((p, v, phases, started))
        },
        move |(p, v, phases, started)| publish(app_state, p, v, phases, started),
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
) -> Result<(Plan, Option<String>), JobError> {
    let unavailable = || {
        let e = ineligible();
        JobError::coded(e.code, e.message)
    };
    let i = db::instances::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(unavailable)?;
    let row = replicas::list(id, Some(destination))
        .await
        .map_err(db_err)?
        .pop()
        .filter(|r| r.enabled)
        .ok_or_else(unavailable)?;
    if row.operation != generation {
        return Err(stale());
    }
    require_online(state, destination).await?;
    require_online(state, &i.node).await?;
    let plan = current(state, &i, &row)
        .await
        .map_err(|e| JobError::coded(e.code, e.message))?;
    Ok((plan, row.verified_version))
}

/// Return the destination's last verified version from the same generation check.
async fn check(state: &AppState, p: &Plan) -> Result<Option<String>, JobError> {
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
    let (mut now, verified_version) =
        load(state, p.instance_id as i64, &p.destination, p.generation).await?;
    now.destination_ip = now.destination_ip.or(p.destination_ip);
    if now != *p || super::instances::busy(p.instance_id as i64, &[super::instances::DEPLOY]).await
    {
        return Err(stale());
    }
    Ok(verified_version)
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

async fn refresh(
    state: &AppState,
    mut p: Plan,
    phases: &Phases,
) -> Result<(Plan, Verified), JobError> {
    let t = Instant::now();
    let requested = p.nested.as_ref().map(|_| InnerTransfer::ZfsRefresh);
    let probe: Probe = send(
        state,
        &p,
        Step::Probe {
            root_transfer: Some(RootTransfer::StageRefresh),
            inner_transfer: requested,
        },
    )
    .await?;
    let (ip, root, mode) = match probe {
        Probe::Address(ip) => (ip, None, None),
        Probe::Extended {
            address,
            root_transfer,
            inner_transfer,
        } => (
            address.ok_or_else(stale)?,
            root_transfer,
            requested.and(inner_transfer),
        ),
    };
    done(phases, "probe", t.elapsed());
    if p.destination_ip.is_some_and(|expected| ip != expected)
        || !ip.is_private()
        || ip == p.source_ip
    {
        return Err(stale());
    }
    p.destination_ip = Some(ip);
    replicas::track(&p).await.map_err(db_err)?;
    let v = copy(state, &p, root, mode, phases).await?;
    replicas::remember(&v).await.map_err(db_err)?;
    check(state, &p).await?;
    Ok((p, v))
}

// This runs under the same write transaction as the successful Operation receipt.
async fn publish(
    state: AppState,
    p: Plan,
    v: Verified,
    phases: Phases,
    started: Instant,
) -> db::Result<Value> {
    let t = Instant::now();
    let id = p.instance_id as i64;
    if check(&state, &p).await.is_err() || !replicas::publish(id, &p.destination, &v).await? {
        return Err(laravel::Error::msg("replica superseded before publication"));
    }
    crate::extensions::linux_task_capacity_changed().await?;
    done(&phases, "publish", t.elapsed());
    Ok(json!({
        "source": p.source, "destination": p.destination,
        "generation": p.generation, "snapshot": p.snapshot,
        "phases": phases.to_value(), "seconds": secs(started),
    }))
}

// Serialize the last cleanup eligibility check and removal with allocation after re-enable.
async fn stage_claim(state: &AppState, p: &Plan) -> db::Result<crate::locks::Claim> {
    use crate::locks::{Key, ResourceKind};
    let key = Key::new(
        ResourceKind::Extension("replica-stage"),
        format!("{}:{}", p.instance_id, p.destination),
    );
    state
        .locks
        .claim([key], None)
        .await
        .map_err(|_| laravel::Error::msg("stage is busy"))
}

async fn copy(
    state: &AppState,
    p: &Plan,
    root: Option<RootTransfer>,
    mode: Option<InnerTransfer>,
    phases: &Phases,
) -> Result<Verified, JobError> {
    let recipient = db::node_seal_key(&p.destination)
        .await
        .map_err(db_err)?
        .flatten()
        .ok_or_else(stale)?;
    let t = Instant::now();
    let before: Identity = send(state, p, Step::Inspect).await?;
    done(phases, "inspect_before", t.elapsed());
    if !before.complete(p.nested.is_some()) {
        return Err(stale());
    }
    let base_snapshot = |version: Option<String>| {
        version
            .filter(|v| crate::api::instances::valid_commit(v))
            .map(|v| format!("seed-{v}"))
            .filter(|seed| *seed != p.snapshot)
    };
    let nested_refresh = p.nested.is_some() && mode == Some(InnerTransfer::ZfsRefresh);
    let mut claim = None;
    let mut prepared: Option<(StagedInner, Duration)> = None;
    for part in p.parts() {
        let (offer_phase, pull_phase, finish_phase) = match part {
            Part::Container => ("root_offer", "root_pull", "root_finish"),
            Part::Inner => ("inner_offer", "inner_pull", "inner_finish"),
        };
        let root_refresh = part == Part::Container && root.is_some();
        let inner_refresh = part == Part::Inner && mode.is_some();
        let verified_version = check(state, p).await?;
        let t = Instant::now();
        let (request, staging, staging_lock) = if let Some((mut staged, elapsed)) = prepared.take()
        {
            let lock = staged.zfs_lock.take();
            (
                Step::OfferStagedInner {
                    recipient: recipient.clone(),
                    staged,
                },
                elapsed,
                lock,
            )
        } else {
            if root_refresh || nested_refresh || inner_refresh {
                claim = Some(stage_claim(state, p).await.map_err(db_err)?);
                check(state, p).await?;
            }
            if root_refresh || inner_refresh {
                replicas::track_stages(p, part).await.map_err(db_err)?;
            }
            (
                Step::Offer {
                    part,
                    recipient: recipient.clone(),
                    expected: before.clone(),
                    inner_transfer: mode,
                    inner_base_snapshot: base_snapshot(verified_version.filter(|_| inner_refresh)),
                },
                Duration::ZERO,
                None,
            )
        };
        let mut offer: Offer = send(state, p, request).await?;
        let lock = ZfsLock::sum(staging_lock, offer.zfs_lock.take());
        done_locked(phases, offer_phase, staging + t.elapsed(), lock);
        let overlap = part == Part::Container && nested_refresh && offer.stage_inner;
        let operation = offer.operation.clone();
        let verified_version = check(state, p).await?;
        let pull = match offer.inner_transfer {
            None if root_refresh => Step::PullRootRefresh { offer },
            None => Step::Pull { part, offer },
            Some(InnerTransfer::ZfsRefresh) if inner_refresh => {
                Step::PullInnerRefresh { offer: Some(offer) }
            }
            Some(_) => return Err(stale()),
        };
        if overlap {
            replicas::track_stages(p, Part::Inner)
                .await
                .map_err(db_err)?;
            // Incus allows only 30s for the source WebSockets. Overlap local staging
            // only, and drain both orders even when one fails before cleanup can run.
            let stage = Step::StageInner {
                expected: before.clone(),
                inner_base_snapshot: base_snapshot(verified_version),
            };
            let (root, inner) = tokio::join!(
                timed::<Value>(state, p, pull),
                timed::<StagedInner>(state, p, stage),
            );
            let (receipt, elapsed) = root?;
            done_locked(phases, pull_phase, elapsed, pulled_lock(&receipt));
            let (staged, elapsed) = inner?;
            if staged.generation != p.generation {
                return Err(stale());
            }
            prepared = Some((staged, elapsed));
        } else {
            let (receipt, elapsed) = timed::<Value>(state, p, pull).await?;
            done_locked(phases, pull_phase, elapsed, pulled_lock(&receipt));
        }
        let t = Instant::now();
        send::<Value>(state, p, Step::Finish { part, operation }).await?;
        done(phases, finish_phase, t.elapsed());
        if !overlap {
            drop(claim.take());
        }
    }
    check(state, p).await?;
    let t = Instant::now();
    let after: Identity = send(state, p, Step::Inspect).await?;
    done(phases, "inspect_after", t.elapsed());
    if before != after {
        return Err(stale());
    }
    let t = Instant::now();
    let verified: Verified = send(state, p, Step::Verify).await?;
    done(phases, "verify", t.elapsed());
    if verified.generation != p.generation || !verified.identity.complete(p.nested.is_some()) {
        return Err(stale());
    }
    Ok(verified)
}

/// Only one worker owns cleanup. Startup, Operation commits and released seed holds wake it.
/// A missed receipt or an offline peer leaves its exact side in SQLite for retry.
pub async fn recover(state: AppState) {
    loop {
        let retry = match cleanup(&state).await {
            Ok(retry) => retry,
            Err(e) => {
                tracing::warn!(%e, "could not read replica cleanup records");
                true
            }
        };
        let wake = state.replica_cleanup.notified();
        if retry {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(60), wake).await;
        } else {
            wake.await;
        }
    }
}

pub(crate) async fn cleanup(state: &AppState) -> db::Result<bool> {
    use futures::{StreamExt, stream};
    // The agent excludes every other order for a generation on that node.
    // Queue its removals together so blocked siblings never consume worker slots.
    let mut groups = std::collections::BTreeMap::new();
    for r in replicas::pending().await? {
        let node = if r.staging {
            &r.plan.source
        } else {
            &r.plan.destination
        };
        groups
            .entry((node.clone(), r.plan.generation))
            .or_insert_with(Vec::new)
            .push(r);
    }
    let mut pending = stream::iter(groups)
        .map(|((node, generation), group)| async move {
            let mut retry = false;
            for r in group {
                // Returning early would drop other groups' stage claims during agent deletion.
                match cleanup_one(state, &node, r).await {
                    Ok(pending) => retry |= pending,
                    Err(e) => {
                        tracing::warn!(%e, %generation, node, "replica cleanup still pending");
                        retry = true;
                    }
                }
            }
            retry
        })
        .buffer_unordered(4);
    let mut retry = false;
    while let Some(outcome) = pending.next().await {
        retry |= outcome;
    }
    Ok(retry)
}

async fn cleanup_one(state: &AppState, node: &str, r: replicas::Resource) -> db::Result<bool> {
    let p = r.plan;
    if r.stage.is_none()
        && !r.staging
        && super::kinds::instances::seed_held(state, p.instance_id as i64)
    {
        return Ok(false); // The last create will wake us.
    }
    if !state.presence.is_online(node) {
        return Ok(true);
    }
    let _claim;
    let step = if let Some(part) = r.stage {
        _claim = stage_claim(state, &p).await?;
        if !replicas::stage_retired(&p, part).await? {
            return Ok(false);
        }
        if part == Part::Container {
            Step::RemoveRootStage
        } else if r.staging {
            Step::CleanupSourceStage
        } else {
            Step::CleanupDestinationStage
        }
    } else {
        Step::Cleanup {
            staging: r.staging,
            expected: r.identity,
        }
    };
    match send::<Value>(state, &p, step).await {
        Ok(receipt)
            if receipt["generation"] == p.generation.to_string()
                && (r.stage.is_none()
                    || (r.stage == Some(Part::Container)
                        && receipt["root_stage_removed"] == true)
                    || (r.stage == Some(Part::Inner)
                        && receipt["stage_removed"] == true
                        && receipt["source"] == r.staging)) =>
        {
            if let Some(part) = r.stage {
                replicas::stage_cleaned(&p, part, r.staging).await?;
            } else {
                replicas::cleaned(p.generation, r.staging).await?;
            }
            Ok(false)
        }
        _ => {
            tracing::warn!(generation=%p.generation, node, "replica cleanup still pending");
            Ok(true)
        }
    }
}
