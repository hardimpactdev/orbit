//! Records what is known of the dependencies on each Project's default branch, also where nobody turned maintenance on. Each Project
//! has one current observation for downstream work.

pub mod undo;

use std::{collections::BTreeSet, time::Duration};

use futures::{StreamExt as _, stream};
use laravel::db::{Query, default_connection};
use orbit_extension::{Host, HostResult, ProjectFacts, Refusal};
use serde::{Deserialize, Serialize};

use super::{
    dependencies::{self, ProjectSource},
    updates,
};
use crate::SLUG;

const KIND: &str = "project.observe";
/// How many Projects are read at once.
const CONCURRENCY: usize = 4;
/// How long the reads of one Project may take. They are of one node and a few small files, so more means that somebody is away or
/// limits the rate.
const PATIENCE: Duration = Duration::from_mins(2);

#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Advisory {
    /// Its package, by the place in the inventory of the same observation.
    pub(super) package_index: usize,
    pub(super) id: String,
}

pub(crate) async fn tick() -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(database_error)?;
    observe_all(&*host, PATIENCE).await
}

async fn observe_all(host: &dyn Host, patience: Duration) -> HostResult<()> {
    stream::iter(host.projects().await?)
        .for_each_concurrent(CONCURRENCY, async |project| {
            if let Err(error) = observe(host, &project, patience).await {
                tracing::warn!(
                    project = project.id,
                    code = error.code,
                    "Project observation failed"
                );
            }
        })
        .await;
    Ok(())
}

async fn observe(host: &dyn Host, project: &ProjectFacts, patience: Duration) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let _hold = match host.try_lock(SLUG, &format!("observe:{}", project.id)) {
        Ok(hold) => hold,
        Err(error) if error.code == "extension.busy" => return Ok(()),
        Err(error) => return Err(error),
    };
    let scan_seq = next_scan().await?;
    // Only the reads are cut off, never the transaction that records them.
    let scanned = tokio::time::timeout(patience, scan(host, project))
        .await
        .unwrap_or_else(|_| {
            Err(Refusal::new(
                504,
                "dependencies.timed_out",
                "The dependencies of the Project could not be read in time.",
            ))
        });
    let recorded = match scanned {
        Ok(observation) => {
            let save = observation.save(host, project, scan_seq);
            host.commit_project_operation(KIND, project.id, Box::pin(save))
                .await
        }
        Err(error) => Err(error),
    };
    if recorded.is_err() {
        record_failure(project.id, scan_seq).await?;
    }
    recorded
}

/// The number of a scan that starts now. It is above that of every scan that started before, also on another Hub of this database.
async fn next_scan() -> HostResult<i64> {
    sql("UPDATE task_observation_scans SET last_seq = last_seq + 1 RETURNING last_seq")?
        .scalar()
        .await
        .map_err(database_error)?
        .ok_or_else(|| database_error(()))
}

/// The findings stay to be seen, but nothing confirms them any more.
async fn record_failure(project: i64, scan_seq: i64) -> HostResult<()> {
    sql(
        "INSERT INTO task_project_observations (project_id, source, refreshed_at, scan_seq)
         SELECT id, 'project', strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?2 FROM projects WHERE id = ?1
         ON CONFLICT (project_id) WHERE instance_id IS NULL DO UPDATE SET
            evidence = NULL,
            refreshed_at = excluded.refreshed_at,
            scan_seq = excluded.scan_seq
         WHERE excluded.scan_seq > task_project_observations.scan_seq",
    )?
    .bind(project)
    .bind(scan_seq)
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

async fn scan(host: &dyn Host, project: &ProjectFacts) -> HostResult<Observation> {
    let (source, inventory) = dependencies::default_branch(host, project).await?;
    let matches = dependencies::advisory_matches(host, &inventory).await?;
    // What a missing or stale feed leaves out would end a finding that still holds, so the last observation stays.
    let evidence = matches.evidence().ok_or_else(|| {
        Refusal::new(
            503,
            "dependencies.advisories_stale",
            "An advisory feed is missing or out of date on the Metrics node.",
        )
    })?;
    let updates = updates::known(&matches.packages);
    let advisories: BTreeSet<_> = matches
        .packages
        .into_iter()
        .enumerate()
        .flat_map(|(package_index, known)| {
            let ids = known.advisory_ids.into_iter().flatten();
            ids.map(move |id| Advisory { package_index, id })
        })
        .collect();
    Ok(Observation {
        source,
        inventory: encode(&inventory)?,
        updates: encode(&updates)?,
        advisories: encode(&advisories)?,
        evidence: encode(&evidence)?,
    })
}

struct Observation {
    source: ProjectSource,
    inventory: String,
    updates: String,
    advisories: String,
    evidence: String,
}

impl Observation {
    /// Records all of it, unless a scan that started later did so before. Answers whether there is anything new in it but the commit
    /// and the evidence, which is an Operation.
    async fn save(
        self,
        host: &dyn Host,
        project: &ProjectFacts,
        scan_seq: i64,
    ) -> HostResult<bool> {
        // The switch or Project source may have changed while the reads were in flight.
        if !host.extension_enabled(SLUG).await?
            || !host
                .project_by_id(project.id)
                .await?
                .is_some_and(|current| {
                    current.repository_url == project.repository_url
                        && current.default_branch == project.default_branch
                })
        {
            return Ok(false);
        }
        let known = sql(
            "SELECT count(*) FROM task_project_observations WHERE project_id = ?1 AND instance_id IS NULL
             AND (repository, branch, inventory, pending_updates, pending_advisories) IS (?2, ?3, ?4, ?5, ?6)",
        )?
        .bind(project.id)
        .bind(&project.github_repository)
        .bind(&self.source.branch)
        .bind(&self.inventory)
        .bind(&self.updates)
        .bind(&self.advisories)
        .scalar::<i64>()
        .await
        .map_err(database_error)?;
        let saved = sql(
            "INSERT INTO task_project_observations
                (project_id, source, repository, branch, commit_sha, inventory, pending_updates, pending_advisories,
                 evidence, observed_at, refreshed_at, scan_seq)
             VALUES (?1, 'project', ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?9)
             ON CONFLICT (project_id) WHERE instance_id IS NULL DO UPDATE SET
                repository = excluded.repository,
                branch = excluded.branch,
                commit_sha = excluded.commit_sha,
                inventory = excluded.inventory,
                pending_updates = excluded.pending_updates,
                pending_advisories = excluded.pending_advisories,
                evidence = excluded.evidence,
                observed_at = excluded.observed_at,
                refreshed_at = excluded.refreshed_at,
                scan_seq = excluded.scan_seq
             WHERE excluded.scan_seq > task_project_observations.scan_seq",
        )?
        .bind(project.id)
        .bind(&project.github_repository)
        .bind(&self.source.branch)
        .bind(&self.source.commit)
        .bind(&self.inventory)
        .bind(&self.updates)
        .bind(&self.advisories)
        .bind(&self.evidence)
        .bind(scan_seq)
        .update()
        .await
        .map_err(database_error)?;
        Ok(saved != 0 && known == Some(0))
    }
}

fn sql(statement: &'static str) -> HostResult<Query<'static>> {
    Ok(default_connection()
        .map_err(database_error)?
        .query(statement))
}

fn encode(value: &impl Serialize) -> HostResult<String> {
    serde_json::to_string(value).map_err(|_| database_error(()))
}

fn database_error(_: impl Sized) -> Refusal {
    Refusal::new(500, "internal", "Could not access Project observations.")
}

#[cfg(test)]
mod tests;
