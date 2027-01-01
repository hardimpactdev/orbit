//! Collects maintenance findings. Each Project has one current snapshot for downstream work.

use std::collections::BTreeSet;

use laravel::db::{Query, default_connection};
use orbit_extension::{Host, HostResult, ProjectFacts, Refusal};
use orbit_proto::dependencies::{Inventory, Package};
use serde::{Deserialize, Serialize};

use super::{
    advisories::Revisions,
    dependencies::{self, ProjectSource},
    settings,
    updates::{self, Update},
};
use crate::SLUG;

const KIND: &str = "project.observe";

#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Advisory {
    #[serde(flatten)]
    pub(super) package: Package,
    pub(super) id: String,
}

pub(crate) async fn tick() -> HostResult<()> {
    let projects = settings::maintained_projects().await?;
    if projects.is_empty() {
        return Ok(());
    }
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(database_error)?;
    for project in projects {
        if !host.extension_enabled(SLUG).await? {
            break;
        }
        if let Err(error) = observe(&*host, project).await {
            tracing::warn!(project, code = error.code, "Project observation failed");
        }
    }
    Ok(())
}

async fn observe(host: &dyn Host, id: i64) -> HostResult<()> {
    let _hold = match host.try_lock(SLUG, &format!("observe:{id}")) {
        Ok(hold) => hold,
        Err(error) if error.code == "extension.busy" => return Ok(()),
        Err(error) => return Err(error),
    };
    let Some(project) = host.project_by_id(id).await? else {
        return Ok(());
    };
    let Some(repository) = &project.github_repository else {
        return Ok(());
    };
    let observed = observe_source(host, &project, repository).await;
    if observed.is_err() {
        // The findings stay to be seen, but nothing confirms them any more.
        sql("UPDATE task_project_observations SET evidence = NULL WHERE project_id = ?1")?
            .bind(id)
            .statement()
            .await
            .map_err(database_error)?;
    }
    observed
}

async fn observe_source(
    host: &dyn Host,
    project: &ProjectFacts,
    repository: &str,
) -> HostResult<()> {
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
    let updates = updates::known(&inventory.packages, &matches.packages);
    let advisories = inventory
        .packages
        .iter()
        .zip(matches.packages)
        .flat_map(|(package, known)| {
            known
                .advisory_ids
                .into_iter()
                .flatten()
                .map(move |id| Advisory {
                    package: package.clone(),
                    id,
                })
        })
        .collect();
    let observation = Observation::new(
        repository,
        &source,
        &inventory,
        &updates,
        &advisories,
        &evidence,
    )?;
    host.commit_project_operation(KIND, project.id, Box::pin(observation.save(host, project)))
        .await
}

struct Observation<'a> {
    repository: &'a str,
    source: &'a ProjectSource,
    inventory: String,
    updates: String,
    advisories: String,
    evidence: String,
}

impl<'a> Observation<'a> {
    fn new(
        repository: &'a str,
        source: &'a ProjectSource,
        inventory: &Inventory,
        updates: &BTreeSet<Update>,
        advisories: &BTreeSet<Advisory>,
        evidence: &Revisions,
    ) -> HostResult<Self> {
        Ok(Self {
            repository,
            source,
            inventory: encode(inventory)?,
            updates: encode(updates)?,
            advisories: encode(advisories)?,
            evidence: encode(evidence)?,
        })
    }

    async fn save(self, host: &dyn Host, project: &ProjectFacts) -> HostResult<bool> {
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
        let changed = sql(
                "INSERT INTO task_project_observations
                    (project_id, repository, branch, commit_sha, inventory, pending_updates, pending_advisories)
                 SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 FROM task_project_settings
                 WHERE project_id = ?1 AND maintenance = 'on'
                 ON CONFLICT (project_id) DO UPDATE SET
                    repository = excluded.repository,
                    branch = excluded.branch,
                    commit_sha = excluded.commit_sha,
                    inventory = excluded.inventory,
                    pending_updates = excluded.pending_updates,
                    pending_advisories = excluded.pending_advisories
                 WHERE (repository, branch, inventory, pending_updates, pending_advisories)
                    <> (excluded.repository, excluded.branch, excluded.inventory,
                        excluded.pending_updates, excluded.pending_advisories)",
            )?
            .bind(project.id)
            .bind(self.repository)
            .bind(&self.source.branch)
            .bind(&self.source.commit)
            .bind(&self.inventory)
            .bind(&self.updates)
            .bind(&self.advisories)
            .update()
            .await
            .map_err(database_error)?;
        // Also findings that did not change are confirmed anew. That is no Operation.
        sql(
            "UPDATE task_project_observations SET evidence = ?7 WHERE project_id = ?1
             AND (repository, branch, inventory, pending_updates, pending_advisories) = (?2, ?3, ?4, ?5, ?6)",
        )?
        .bind(project.id)
        .bind(self.repository)
        .bind(&self.source.branch)
        .bind(&self.inventory)
        .bind(&self.updates)
        .bind(&self.advisories)
        .bind(&self.evidence)
        .statement()
        .await
        .map_err(database_error)?;
        Ok(changed != 0)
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
