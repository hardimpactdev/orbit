//! A replica refresh runs separately from deployment. Each send has an Operation-scoped
//! journal id. Only sealed, one-use capabilities cross the Hub, never snapshot bytes.
use super::{JobError, cancel, db_err, instances::secs, require_online, send_action};
use crate::{
    AppState,
    api::instances::replicas::{current, ineligible},
    db::{
        self,
        replicas::{self, Stage},
    },
    locks::{Claim, Key, ResourceKind},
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
    let recorded = replicas::recorded(p).await.map_err(db_err)?;
    send_recorded(state, action.end(p), &recorded, action).await
}

/// Sends a step of the [`replicas::recorded`] plan to the node that carries it out, which is called `node` now. Another node that has
/// the name by then gets nothing.
async fn send_recorded<T: DeserializeOwned>(
    state: &AppState,
    node: &str,
    recorded: &Plan,
    action: Step,
) -> Result<T, JobError> {
    let wire = db::node_wire::of(node).await.map_err(db_err)?;
    let wire = wire
        .filter(|wire| wire.id.to_string() == action.end(recorded))
        .ok_or_else(stale)?;
    let order = Order {
        node: wire.agent(),
        plan: replicas::labelled(recorded).await.map_err(db_err)?,
        action,
    };
    let result = send_action(state, node, action::INSTANCE_REPLICA, json!(order)).await?;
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
            inner_ancestors: requested.is_some(),
        },
    )
    .await?;
    let (ip, accepts) = match probe {
        Probe::Address(ip) => (ip, Accepts::default()),
        Probe::Extended {
            address,
            root_transfer,
            inner_transfer,
            inner_ancestors,
        } => (
            address.ok_or_else(stale)?,
            Accepts {
                root: root_transfer,
                inner: requested.and(inner_transfer),
                ancestors: inner_ancestors,
            },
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
    let v = copy(state, &p, accepts, phases).await?;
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

/// What the destination's probe answered it can receive.
#[derive(Clone, Copy, Default)]
struct Accepts {
    root: Option<RootTransfer>,
    inner: Option<InnerTransfer>,
    /// An inner stage that also holds other destinations' seeds.
    ancestors: bool,
}

/// The inner stage the source refreshes for this transfer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceStage {
    Shared,
    /// An older source agent makes one per destination.
    PerDestination,
    /// An older destination agent cannot receive the shared one and gets the selected snapshot alone.
    Unused,
}

// Serialize the last cleanup eligibility check and removal with allocation after re-enable.
// Take a pair's claim before its source's.
async fn claim(state: &AppState, kind: &'static str, name: String) -> db::Result<Claim> {
    let key = Key::new(ResourceKind::Extension(kind), name);
    state
        .locks
        .claim([key], None)
        .await
        .map_err(|_| laravel::Error::msg("stage is busy"))
}

async fn pair_claim(state: &AppState, p: &Plan) -> db::Result<Claim> {
    let name = format!("{}:{}", p.instance_id, p.destination);
    claim(state, "replica-stage", name).await
}

/// One destination at a time uses a source's inner stage, from its staging until its migration finished.
async fn source_claim(state: &AppState, p: &Plan) -> db::Result<Claim> {
    let name = format!("{}:{}", p.instance_id, p.source);
    claim(state, "replica-source-stage", name).await
}

fn seed(version: &str) -> Option<String> {
    crate::api::instances::valid_commit(version).then(|| format!("seed-{version}"))
}

/// The seed the destination last verified, unless this transfer replaces it.
fn base_snapshot(p: &Plan, version: Option<String>) -> Option<String> {
    version
        .and_then(|v| seed(&v))
        .filter(|seed| *seed != p.snapshot)
}

/// The claimed source stage and what its order names.
#[derive(Default)]
struct Source {
    claim: Option<Claim>,
    base: Option<String>,
    ancestors: Option<Vec<String>>,
}

/// Waits for the source's inner stage. It holds nothing while it waits, so a caller may leave it unpolled.
async fn wait_for_source(
    state: &AppState,
    p: &Plan,
    stage: SourceStage,
) -> Result<Option<Claim>, JobError> {
    if stage == SourceStage::Unused {
        return Ok(None);
    }
    let start = Instant::now();
    let claim = cancel::wait(async { Ok(source_claim(state, p).await.map_err(db_err)?) }).await?;
    tracing::info!(generation = %p.generation, source_stage_wait_ms = start.elapsed().as_millis(), "claimed inner source stage");
    Ok(Some(claim))
}

/// Under the `claim`, checks the generation again, reads which seeds the stage has to keep and records both stages.
/// Only after that may the source allocate anything.
async fn source_stage(
    state: &AppState,
    p: &Plan,
    stage: SourceStage,
    claim: Option<Claim>,
) -> Result<Source, JobError> {
    let Some(claim) = claim else {
        return Ok(Source::default());
    };
    let verified = check(state, p).await?;
    replicas::track_stage(p, Stage::Inner)
        .await
        .map_err(db_err)?;
    let mut source = Source {
        claim: Some(claim),
        ..Default::default()
    };
    if stage == SourceStage::Shared {
        let versions = replicas::ancestors(p.instance_id as i64, &p.source)
            .await
            .map_err(db_err)?;
        source.ancestors = Some(versions.iter().filter_map(|v| seed(v)).collect());
        replicas::track_stage(p, Stage::Source)
            .await
            .map_err(db_err)?;
    } else {
        source.base = base_snapshot(p, verified);
        replicas::track_stage(p, Stage::LegacySource)
            .await
            .map_err(db_err)?;
    }
    Ok(source)
}

async fn finish(
    state: &AppState,
    p: &Plan,
    part: Part,
    operation: &str,
    phase: &str,
    phases: &Phases,
) -> Result<(), JobError> {
    let t = Instant::now();
    let step = Step::Finish {
        part,
        operation: operation.to_owned(),
    };
    send::<Value>(state, p, step).await?;
    done(phases, phase, t.elapsed());
    Ok(())
}

async fn copy(
    state: &AppState,
    p: &Plan,
    accepts: Accepts,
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
    let mode = accepts.inner;
    let nested_refresh = p.nested.is_some() && mode == Some(InnerTransfer::ZfsRefresh);
    let mut pair = None;
    // The container offer says which stage the source keeps. Until then it is the older one.
    let mut stage = SourceStage::PerDestination;
    let mut prepared: Option<(Option<Claim>, StagedInner, Duration)> = None;
    for part in p.parts() {
        let (offer_phase, pull_phase, finish_phase) = match part {
            Part::Container => ("root_offer", "root_pull", "root_finish"),
            Part::Inner => ("inner_offer", "inner_pull", "inner_finish"),
        };
        let root_refresh = part == Part::Container && accepts.root.is_some();
        let inner_refresh = part == Part::Inner && mode.is_some();
        check(state, p).await?;
        let mut t = Instant::now();
        let inner_claim;
        let (request, staging, staging_lock) =
            if let Some((claim, mut staged, elapsed)) = prepared.take() {
                inner_claim = claim;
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
                    pair = Some(pair_claim(state, p).await.map_err(db_err)?);
                    check(state, p).await?;
                }
                if root_refresh {
                    replicas::track_stage(p, Stage::Root)
                        .await
                        .map_err(db_err)?;
                }
                let mut source = Source::default();
                if inner_refresh {
                    let claim = wait_for_source(state, p, stage).await?;
                    source = source_stage(state, p, stage, claim).await?;
                    t = Instant::now();
                }
                inner_claim = source.claim;
                (
                    Step::Offer {
                        part,
                        recipient: recipient.clone(),
                        expected: before.clone(),
                        inner_transfer: mode,
                        inner_base_snapshot: source.base,
                        inner_ancestors: source.ancestors,
                    },
                    Duration::ZERO,
                    None,
                )
            };
        let mut offer: Offer = send(state, p, request).await?;
        let lock = ZfsLock::sum(staging_lock, offer.zfs_lock.take());
        done_locked(phases, offer_phase, staging + t.elapsed(), lock);
        let overlap = part == Part::Container && nested_refresh && offer.stage_inner;
        if part == Part::Container && offer.shared_stage {
            stage = if accepts.ancestors {
                SourceStage::Shared
            } else {
                SourceStage::Unused
            };
        }
        let operation = offer.operation.clone();
        let verified_version = check(state, p).await?;
        let pull = match offer.inner_transfer {
            None if root_refresh => Step::PullRootRefresh { offer },
            None => Step::Pull { part, offer },
            Some(InnerTransfer::ZfsRefresh) if inner_refresh => Step::PullInnerRefresh {
                offer: Some(offer),
                inner_base_snapshot: base_snapshot(p, verified_version),
            },
            Some(_) => return Err(stale()),
        };
        let mut finished = false;
        if overlap {
            // Incus allows only 30s for the source WebSockets, so the pull never waits for the source stage.
            let mut waiting = std::pin::pin!(wait_for_source(state, p, stage));
            let mut pulling = std::pin::pin!(timed::<Value>(state, p, pull));
            // Only the lock wait races the pull: a suspended database query would keep its connection from the finish.
            let claim = tokio::select! {
                biased;
                claim = &mut waiting => claim,
                root = &mut pulling => {
                    // Another destination still has the stage, perhaps for longer than the source keeps this result.
                    let (receipt, elapsed) = root?;
                    done_locked(phases, pull_phase, elapsed, pulled_lock(&receipt));
                    finish(state, p, part, &operation, finish_phase, phases).await?;
                    finished = true;
                    waiting.await
                }
            };
            let staging = async {
                let source = source_stage(state, p, stage, claim?).await?;
                let step = Step::StageInner {
                    expected: before.clone(),
                    inner_base_snapshot: source.base,
                    inner_ancestors: source.ancestors,
                };
                let (staged, elapsed) = timed::<StagedInner>(state, p, step).await?;
                Ok::<_, JobError>((source.claim, staged, elapsed))
            };
            let inner = if finished {
                staging.await
            } else {
                // Overlap local staging only, and drain both orders even when one fails before cleanup can run.
                let (root, inner) = tokio::join!(pulling, staging);
                let (receipt, elapsed) = root?;
                done_locked(phases, pull_phase, elapsed, pulled_lock(&receipt));
                inner
            };
            let (claim, staged, elapsed) = inner?;
            if staged.generation != p.generation {
                return Err(stale());
            }
            prepared = Some((claim, staged, elapsed));
        } else {
            let (receipt, elapsed) = timed::<Value>(state, p, pull).await?;
            done_locked(phases, pull_phase, elapsed, pulled_lock(&receipt));
        }
        if !finished {
            finish(state, p, part, &operation, finish_phase, phases).await?;
        }
        if !overlap {
            drop(inner_claim);
            drop(pair.take());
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
        groups
            .entry((r.node().1.to_owned(), r.plan.generation))
            .or_insert_with(Vec::new)
            .push(r);
    }
    let mut pending = stream::iter(groups)
        .map(|((_, generation), group)| async move {
            let mut retry = false;
            for r in group {
                let node = r.node().0.to_owned();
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
    let p = &r.plan;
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
    let step = if let Some(stage) = r.stage {
        _claim = if stage == Stage::Source {
            source_claim(state, p).await?
        } else {
            pair_claim(state, p).await?
        };
        if !replicas::stage_retired(&r.recorded, stage).await? {
            return Ok(false);
        }
        match stage {
            Stage::Root => Step::RemoveRootStage,
            Stage::Inner => Step::CleanupDestinationStage,
            Stage::Source => Step::CleanupSharedSourceStage,
            Stage::LegacySource => Step::CleanupLegacySourceStage,
        }
    } else {
        Step::Cleanup {
            staging: r.staging,
            expected: r.identity.clone(),
        }
    };
    // The order goes to a name. Another node can have it by now, and that one never had what this removes.
    if !r.deliverable().await? {
        return Ok(true);
    }
    match send_recorded::<Value>(state, node, &r.recorded, step).await {
        Ok(receipt)
            if receipt["generation"] == p.generation.to_string()
                && match r.stage {
                    None => true,
                    Some(Stage::Root) => receipt["root_stage_removed"] == true,
                    Some(Stage::Source) => receipt["shared_stage_removed"] == true,
                    Some(stage @ (Stage::Inner | Stage::LegacySource)) => {
                        receipt["stage_removed"] == true
                            && receipt["source"] == (stage == Stage::LegacySource)
                    }
                } =>
        {
            if let Some(stage) = r.stage {
                replicas::stage_cleaned(&r.recorded, stage).await?;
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
