//! Keeps the dependency inventory of each production Instance and each Project's default, as its last successful deployment left it
//! (`task_instance_observations`).
//!
//! The deployment history decides what is owed: a signal only makes it quick, and one that is lost is made up for.
//!
//! Only a deployment or rollback that succeeded has an Instance read, and only that one. Nothing reads it again as time passes or a
//! feed changes. A read that fails is tried again for that deployment, a few times. Until one succeeds the inventory of the
//! deployment before stays and is stale. The ID of a deployment orders them, so a late answer for an earlier one is dropped, also when
//! the later one is a rollback to an older release. No Instance is woken: its node reads the files of one that sleeps too.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use orbit_extension::{Host, HostResult, InstanceDeployed, Refusal};
use orbit_proto::dependencies::{Inventory, Observed};

use super::{Refreshes, Running, database_error, decode, encode, host, refreshes, sql};
use crate::{SLUG, maintenance::dependencies::Standing};

/// The minutes before each retry. After the last one only the return of the node's agent or a Hub start has it tried once more.
const RETRIES: [i64; 5] = [1, 3, 10, 30, 60];
/// How long one read may take. It ends before the first retry is due.
const PATIENCE: Duration = Duration::from_secs(30);
/// What a lockfile itself is refused for. The same deployment has the same one.
const FINAL: [&str; 2] = [
    "dependencies.lockfile_invalid",
    "dependencies.inventory_too_large",
];

/// Has the inventory of the Instance read for `event`, in the background. An event that comes twice or late changes nothing.
pub(crate) async fn deployed(event: &InstanceDeployed) -> HostResult<()> {
    let is_new = sql(
        "INSERT INTO task_instance_observations (instance_id, project_id, deployment_id, deployed_commit, next_at)
         SELECT id, project_id, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now') FROM instances WHERE id = ?1
         ON CONFLICT (instance_id) DO UPDATE SET
            deployment_id = excluded.deployment_id, deployed_commit = excluded.deployed_commit,
            attempts = 0, next_at = excluded.next_at, last_error = NULL
         WHERE excluded.deployment_id > task_instance_observations.deployment_id",
    )?
    .bind(event.instance_id)
    .bind(event.deployment_id)
    .bind(&event.commit)
    .update()
    .await
    .map_err(database_error)?
        > 0;
    if is_new {
        spawn(&refreshes().await?, event.instance_id, event.deployment_id);
    }
    Ok(())
}

/// Takes in the last deployment of each Instance that is not recorded yet: its signal can have been lost to a Hub restart, or the
/// record to a failure. That compares what the Hub has and asks no node.
async fn make_up(host: &dyn Host) -> HostResult<()> {
    let known = sql("SELECT instance_id, deployment_id FROM task_instance_observations")?;
    let known = known.select().await.map_err(database_error)?;
    let known: BTreeMap<i64, i64> = known
        .iter()
        .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
        .collect::<laravel::Result<_>>()
        .map_err(database_error)?;
    for event in host.deployed_instances().await? {
        if known.get(&event.instance_id) < Some(&event.deployment_id) {
            deployed(&event).await?;
        }
    }
    Ok(())
}

/// At Hub start: what came in before is made up for. An agent can have returned meanwhile, so what is owed is due.
pub(crate) async fn reconcile() -> HostResult<()> {
    let host = host().await?;
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let owed = resume(None).await;
    owed.and(make_up(&*host).await)
}

/// Every minute: starts the retries that are due, and makes up for what was lost.
pub(crate) async fn tick() -> HostResult<()> {
    let retried = retry().await;
    retried.and(make_up(&*host().await?).await)
}

async fn retry() -> HostResult<()> {
    let due = sql(
        "SELECT instance_id, deployment_id FROM task_instance_observations
         WHERE julianday(next_at) <= julianday('now') ORDER BY next_at",
    )?;
    let due = due.select().await.map_err(database_error)?;
    let refreshes = refreshes().await?;
    for row in due {
        let (instance, deployment) = (row.try_get(0), row.try_get(1));
        spawn(
            &refreshes,
            instance.map_err(database_error)?,
            deployment.map_err(database_error)?,
        );
    }
    Ok(())
}

/// The agent of `node` is back.
pub(crate) async fn returned(node: &str) -> HostResult<()> {
    resume(Some(node)).await
}

/// What is still owed on `node`, or on any, is due now. Where no attempt was left there is one more. What was refused for its
/// lockfile is settled, and stays so until the next deployment.
async fn resume(node: Option<&str>) -> HostResult<()> {
    let [invalid, too_large] = FINAL;
    let owes = sql("UPDATE task_instance_observations
         SET next_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), attempts = MIN(attempts, ?2)
         WHERE observed_deployment_id IS NOT deployment_id AND coalesce(last_error, '') NOT IN (?3, ?4)
           AND (?1 IS NULL OR instance_id IN (
             SELECT i.id FROM instances i JOIN nodes n ON n.id = i.node WHERE n.name = ?1))")?
    .bind(node)
    .bind(i64::try_from(RETRIES.len()).map_err(database_error)?)
    .bind(invalid)
    .bind(too_large)
    .update()
    .await
    .map_err(database_error)?
        > 0;
    if owes { retry().await } else { Ok(()) }
}

fn spawn(refreshes: &Arc<Refreshes>, instance: i64, deployment: i64) {
    let running = Running::start(refreshes);
    laravel::task::spawn(async move {
        let update = async {
            let _slot = running.0.deployed.acquire().await.map_err(database_error)?;
            update(&*host().await?, instance, deployment, PATIENCE).await
        };
        if let Err(error) = update.await {
            tracing::warn!(
                instance,
                deployment,
                code = error.code,
                "Could not read the dependencies of a deployed Instance"
            );
        }
    });
}

/// Reads and records the inventory of `deployment`, if that is due and no later one of `instance` succeeded.
async fn update(
    host: &dyn Host,
    instance: i64,
    deployment: i64,
    patience: Duration,
) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    // A later deployment does not wait for an earlier one.
    let _hold = host
        .lock(SLUG, &format!("deployed:{instance}:{deployment}"))
        .await?;
    let Some(commit) = begin(instance, deployment).await? else {
        return Ok(());
    };
    let read = tokio::time::timeout(patience, read(host, instance, commit.as_deref())).await;
    let read = read.unwrap_or_else(|_| {
        Err(Refusal::new(
            504,
            "dependencies.timed_out",
            "The dependencies of the Instance could not be read in time.",
        ))
    });
    match read {
        // The switch may have changed during the read. The next attempt is due once it is on again.
        Ok(_) if !host.extension_enabled(SLUG).await? => Ok(()),
        Ok(inventory) => save(instance, deployment, inventory).await,
        Err(error) => {
            fail(instance, deployment, error.code).await?;
            Err(error)
        }
    }
}

/// Counts an attempt and sets when the next one is due, so that one which is cut off is made up for. Answers the deployed commit,
/// and nothing when no attempt is due.
async fn begin(instance: i64, deployment: i64) -> HostResult<Option<Option<String>>> {
    let row = sql(
        "SELECT deployed_commit, attempts FROM task_instance_observations
         WHERE instance_id = ?1 AND deployment_id = ?2 AND julianday(next_at) <= julianday('now')",
    )?
    .bind(instance)
    .bind(deployment)
    .select_one()
    .await
    .map_err(database_error)?;
    let Some(row) = row else { return Ok(None) };
    let commit = row.try_get(0).map_err(database_error)?;
    let attempts: i64 = row.try_get(1).map_err(database_error)?;
    let wait = usize::try_from(attempts)
        .ok()
        .and_then(|begun| RETRIES.get(begun));
    let begun = sql(
        "UPDATE task_instance_observations
         SET attempts = attempts + 1, next_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+' || ?3 || ' minutes')
         WHERE instance_id = ?1 AND deployment_id = ?2 AND attempts = ?4",
    )?
    .bind(instance)
    .bind(deployment)
    .bind(wait.copied())
    .bind(attempts)
    .update()
    .await
    .map_err(database_error)?;
    Ok((begun > 0).then_some(commit))
}

/// What the node finds in the Instance. It has to be of the deployed `commit`, as far as both are known.
async fn read(host: &dyn Host, instance: i64, commit: Option<&str>) -> HostResult<Inventory> {
    let facts = host
        .instance(instance)
        .await?
        .ok_or_else(|| Refusal::new(404, "instance.not_found", "The Instance does not exist."))?;
    let inventory = host.instance_dependencies(&facts).await?;
    let found = inventory.observed.as_ref();
    let found = found.and_then(|observed| observed.commit.as_deref());
    if found
        .zip(commit)
        .is_some_and(|(found, commit)| found != commit)
    {
        return Err(Refusal::conflict(
            "dependencies.revision_changed",
            "The Instance is at another commit than its deployment.",
        ));
    }
    Ok(inventory)
}

async fn save(instance: i64, deployment: i64, mut inventory: Inventory) -> HostResult<()> {
    let observed = inventory.observed.take();
    sql(
        "UPDATE task_instance_observations
         SET observed_deployment_id = deployment_id, observed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
             observed = ?3, inventory = ?4, next_at = NULL, last_error = NULL
         WHERE instance_id = ?1 AND deployment_id = ?2",
    )?
    .bind(instance)
    .bind(deployment)
    .bind(observed.as_ref().map(encode).transpose()?)
    .bind(encode(&inventory)?)
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

async fn fail(instance: i64, deployment: i64, code: &str) -> HostResult<()> {
    sql(
        "UPDATE task_instance_observations SET last_error = ?3, next_at = iif(?4, NULL, next_at)
         WHERE instance_id = ?1 AND deployment_id = ?2",
    )?
    .bind(instance)
    .bind(deployment)
    .bind(code)
    .bind(FINAL.contains(&code))
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// What is recorded of an Instance.
pub(in super::super) struct Recorded {
    pub(in super::super) inventory: Inventory,
    /// What the scan saw of the Instance itself. `None` when the agent did not tell.
    pub(in super::super) observed: Option<Observed>,
    /// The deployment that it was read after, and when.
    pub(in super::super) deployment_id: Option<i64>,
    pub(in super::super) observed_at: Option<String>,
    /// Whether it is proven to be of the last deployment.
    pub(in super::super) standing: Standing,
}

/// The inventory that is recorded of `instance`, and whether that is proven to be of its last deployment. `None` when there is none.
pub(in super::super) async fn recorded(
    host: &dyn Host,
    instance: i64,
) -> HostResult<Option<(Inventory, Standing)>> {
    let recorded = evidence(host, instance).await?;
    Ok(recorded.map(|recorded| (recorded.inventory, recorded.standing)))
}

/// Everything that is recorded of `instance`. `None` when it has no inventory.
///
/// The deployment history tells which one is the last, so a deployment counts also when it could not be recorded here.
pub(in super::super) async fn evidence(
    host: &dyn Host,
    instance: i64,
) -> HostResult<Option<Recorded>> {
    let row = sql(
        "SELECT inventory, observed_deployment_id, observed_deployment_id IS deployment_id, observed, observed_at
         FROM task_instance_observations WHERE instance_id = ?1 AND inventory IS NOT NULL",
    )?
    .bind(instance)
    .select_one()
    .await
    .map_err(database_error)?;
    let Some(row) = row else { return Ok(None) };
    let inventory: String = row.try_get(0).map_err(database_error)?;
    let of: Option<i64> = row.try_get(1).map_err(database_error)?;
    let is_observed: bool = row.try_get(2).map_err(database_error)?;
    let observed: Option<String> = row.try_get(3).map_err(database_error)?;
    let observed: Option<Observed> = observed.as_deref().map(decode).transpose()?;
    let tells = observed.as_ref().is_some_and(|seen| seen.commit.is_some());
    let last = host.deployed_instance(instance).await?;
    let is_last = last.is_none_or(|last| Some(last.deployment_id) <= of);
    Ok(Some(Recorded {
        inventory: decode(&inventory)?,
        observed,
        deployment_id: of,
        observed_at: row.try_get(4).map_err(database_error)?,
        standing: if is_observed && tells && is_last {
            Standing::Confirmed
        } else {
            Standing::Unproven
        },
    }))
}

#[cfg(test)]
mod tests;
