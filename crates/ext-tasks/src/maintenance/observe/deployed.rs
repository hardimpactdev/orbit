//! Keeps the dependency inventory of each production Instance and each Project's default, as its last successful deployment left it
//! (`task_instance_observations`).
//!
//! Only a deployment or rollback that succeeded has an Instance read, and only that one. Nothing reads it again as time passes or a
//! feed changes. A read that fails is tried again for that deployment, a few times. Until one succeeds the inventory of the
//! deployment before stays and is stale. The ID of a deployment orders them, so a late answer for an earlier one is dropped, also when
//! the later one is a rollback to an older release. No Instance is woken: its node reads the files of one that sleeps too.

use std::{sync::Arc, time::Duration};

use orbit_extension::{Host, HostResult, InstanceDeployed, Refusal};
use orbit_proto::dependencies::Inventory;

use super::{Refreshes, Running, database_error, decode, encode, host, refreshes, sql};
use crate::{SLUG, maintenance::dependencies::Standing};

/// The minutes before each retry. After the last one only the return of the node's agent has it tried again.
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

/// At Hub start: the signal of a deployment can have been lost to the restart.
pub(crate) async fn reconcile() -> HostResult<()> {
    let host = host().await?;
    if host.extension_enabled(SLUG).await? {
        for event in host.deployed_instances().await? {
            deployed(&event).await?;
        }
    }
    Ok(())
}

/// Starts the retries that are due.
pub(crate) async fn retry() -> HostResult<()> {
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

/// The agent of `node` is back: what it still owes is due now. Where no attempt was left there is one more.
pub(crate) async fn returned(node: &str) -> HostResult<()> {
    let owes = sql("UPDATE task_instance_observations
         SET next_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), attempts = MIN(attempts, ?2)
         WHERE observed_deployment_id IS NOT deployment_id AND instance_id IN (
             SELECT i.id FROM instances i JOIN nodes n ON n.id = i.node WHERE n.name = ?1)")?
    .bind(node)
    .bind(i64::try_from(RETRIES.len()).map_err(database_error)?)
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

/// The inventory that is recorded of `instance`, and whether that is proven to be of its last deployment. `None` when there is none.
pub(in super::super) async fn recorded(instance: i64) -> HostResult<Option<(Inventory, Standing)>> {
    let row = sql(
        "SELECT inventory, observed_deployment_id IS deployment_id AND json_extract(observed, '$.commit') IS NOT NULL
         FROM task_instance_observations WHERE instance_id = ?1 AND inventory IS NOT NULL",
    )?
    .bind(instance)
    .select_one()
    .await
    .map_err(database_error)?;
    row.map(|row| {
        let inventory: String = row.try_get(0).map_err(database_error)?;
        let standing = if row.try_get(1).map_err(database_error)? {
            Standing::Confirmed
        } else {
            Standing::Unproven
        };
        Ok((decode(&inventory)?, standing))
    })
    .transpose()
}

#[cfg(test)]
mod tests;
