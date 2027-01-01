//! Keeps one inventory of each Project's default branch, whatever its maintenance setting, and what the advisory feeds say about it.
//!
//! The source is read when something tells that it changed, and otherwise every [`RECONCILE_HOURS`]. Between two reads the recorded
//! inventory is matched again when a feed changed, without the source or the node that has it. `evidence` names the feeds of the last
//! match while the inventory is what the source had when it was last read, and no push left that commit behind. Otherwise it is
//! `NULL`: then the findings are only what was known last, and no maintenance starts from them.

mod source;

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use futures::{StreamExt as _, stream};
use laravel::db::{Query, default_connection};
use orbit_extension::{Host, HostResult, ProjectFacts, Refusal};
use orbit_proto::dependencies::{Inventory, Package};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::{Semaphore, watch};

pub(crate) use self::source::Push;
use super::{
    advisories::{self, Revisions},
    dependencies::{self, ProjectSource},
    updates::{self, Update},
};
use crate::SLUG;

const KIND: &str = "project.observe";
/// The most hours between two reads of a source.
const RECONCILE_HOURS: i64 = 6;
/// The hours between two ticks. A source that would be overdue at the next one is read now.
const TICK_HOURS: i64 = 1;
/// How many sources are read at once.
const CONCURRENCY: usize = 4;
/// How long one source may take. It is one node and a few small files, so more means that somebody is away or limits the rate.
const PATIENCE: Duration = Duration::from_mins(2);

#[derive(Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Advisory {
    #[serde(flatten)]
    pub(super) package: Package,
    pub(super) id: String,
}

/// The reads that a changed source asked for.
pub(crate) struct Refreshes {
    slots: Semaphore,
    /// The Projects whose read has not begun. It sees every change until then.
    waiting: Mutex<BTreeSet<i64>>,
    running: watch::Sender<usize>,
}

impl Default for Refreshes {
    fn default() -> Self {
        Self {
            slots: Semaphore::new(CONCURRENCY),
            waiting: Mutex::default(),
            running: watch::Sender::new(0),
        }
    }
}

impl Refreshes {
    fn waiting(&self) -> MutexGuard<'_, BTreeSet<i64>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A read that [`settled`] waits for until this is dropped.
struct Running(Arc<Refreshes>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.send_modify(|running| *running -= 1);
    }
}

async fn refreshes() -> HostResult<Arc<Refreshes>> {
    Ok(laravel::resolve::<Refreshes>()
        .await
        .map_err(database_error)?
        .into())
}

/// Returns once every read that a changed source asked for has ended.
pub(crate) async fn settled() {
    if let Ok(refreshes) = refreshes().await {
        let mut running = refreshes.running.subscribe();
        let _ = running.wait_for(|running| *running == 0).await;
    }
}

/// Takes in a push to the repository of `project`: what is recorded of a commit that it left behind is stale at once.
pub(crate) async fn pushed(project: i64, push: &Push<'_>) -> HostResult<()> {
    let host = host().await?;
    let Some(facts) = host.project_by_id(project).await? else {
        return Ok(());
    };
    let configured = match dependencies::configured_branch(&*host, &facts).await? {
        Some(branch) => Some(branch),
        None => sql("SELECT branch FROM task_project_observations WHERE project_id = ?1")?
            .bind(project)
            .scalar::<String>()
            .await
            .map_err(database_error)?,
    };
    if configured.as_deref() == Some(push.branch)
        && crate::tasks::transaction(source::push(project, push)).await?
    {
        source_changed(project).await?;
    }
    Ok(())
}

/// Reads the source of `project` in the background. Changes that come in before the read begins share it.
pub(crate) async fn source_changed(project: i64) -> HostResult<()> {
    let refreshes = refreshes().await?;
    if !refreshes.waiting().insert(project) {
        return Ok(());
    }
    refreshes.running.send_modify(|running| *running += 1);
    let running = Running(refreshes);
    laravel::task::spawn(async move {
        let refreshes = &running.0;
        let read = async {
            let host = host().await?;
            let _hold = host.lock(SLUG, &key(project)).await?;
            let _slot = refreshes.slots.acquire().await.map_err(database_error)?;
            refreshes.waiting().remove(&project);
            observe(&*host, project, Cause::Changed, &feeds().await, PATIENCE).await
        };
        if let Err(error) = read.await {
            refreshes.waiting().remove(&project);
            failed(project, &error);
        }
    });
    Ok(())
}

pub(crate) async fn tick() -> HostResult<()> {
    let host = host().await?;
    reconcile(&*host, &*refreshes().await?, PATIENCE).await
}

async fn reconcile(host: &dyn Host, refreshes: &Refreshes, patience: Duration) -> HostResult<()> {
    let feeds = feeds().await;
    stream::iter(source::projects().await?)
        .for_each_concurrent(CONCURRENCY, async |project| {
            let observed = async {
                let _slot = refreshes.slots.acquire().await.map_err(database_error)?;
                // Whoever holds it reads the source now.
                let _hold = match host.try_lock(SLUG, &key(project)) {
                    Err(error) if error.code == "extension.busy" => return Ok(()),
                    hold => hold?,
                };
                observe(host, project, Cause::Tick, &feeds, patience).await
            };
            if let Err(error) = observed.await {
                failed(project, &error);
            }
        })
        .await;
    Ok(())
}

/// The feeds that are current now. Without an answer that is none, and the next match finds out why.
async fn feeds() -> Revisions {
    advisories::refresh().await.unwrap_or_default()
}

fn key(project: i64) -> String {
    format!("observe:{project}")
}

fn failed(project: i64, error: &Refusal) {
    tracing::warn!(project, code = error.code, "Project observation failed");
}

/// An inventory and the commit it is of.
pub(super) struct Snapshot {
    pub(super) source: ProjectSource,
    pub(super) inventory: Inventory,
}

/// What is recorded of a Project.
struct Saved {
    repository: String,
    snapshot: Snapshot,
    updates: BTreeSet<Update>,
    advisories: BTreeSet<Advisory>,
    evidence: Option<Revisions>,
}

impl Saved {
    async fn of(project: i64) -> HostResult<Option<Self>> {
        let row = sql(
            "SELECT repository, branch, commit_sha, inventory, pending_updates, pending_advisories, evidence
             FROM task_project_observations WHERE project_id = ?1",
        )?
        .bind(project)
        .select_one()
        .await
        .map_err(database_error)?;
        let Some(row) = row else { return Ok(None) };
        let text = |column: usize| row.try_get::<String>(column).map_err(database_error);
        let evidence = row.try_get::<Option<String>>(6).map_err(database_error)?;
        Ok(Some(Self {
            repository: text(0)?,
            snapshot: Snapshot {
                source: ProjectSource {
                    branch: text(1)?,
                    commit: text(2)?,
                },
                inventory: decode(&text(3)?)?,
            },
            updates: decode(&text(4)?)?,
            advisories: decode(&text(5)?)?,
            evidence: evidence.as_deref().map(decode).transpose()?,
        }))
    }
}

/// Why a Project is looked at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cause {
    /// Something tells that its source changed.
    Changed,
    Tick,
}

/// Reads the source of `id` if it changed or that is due, and matches its inventory if that or a feed is another one. The caller
/// holds the Project's [`key`].
async fn observe(
    host: &dyn Host,
    id: i64,
    cause: Cause,
    feeds: &Revisions,
    patience: Duration,
) -> HostResult<()> {
    if !host.extension_enabled(SLUG).await? {
        return Ok(());
    }
    let Some(project) = host.project_by_id(id).await? else {
        return Ok(());
    };
    let Some(repository) = source::repository(&project).await? else {
        return Ok(());
    };
    let saved = Saved::of(id).await?;
    let configured = source::configured(&project, &repository);
    let due = cause == Cause::Changed
        || source::is_due(id, &configured, RECONCILE_HOURS - TICK_HOURS).await?;
    let mut refused = None;
    let mut read = None;
    if due {
        source::attempt(id, &configured).await?;
        let known = saved.as_ref().map(|saved| &saved.snapshot);
        let answer = dependencies::default_branch(host, &project, known);
        match tokio::time::timeout(patience, answer).await {
            Ok(Ok((source, inventory))) => read = Some(Snapshot { source, inventory }),
            Ok(Err(error)) => refused = Some(error),
            Err(_) => {
                refused = Some(Refusal::new(
                    504,
                    "dependencies.timed_out",
                    "The dependencies of the Project could not be read in time.",
                ));
            }
        }
        if read.is_none() {
            crate::tasks::transaction(source::lose(id)).await?;
        }
    }
    let recorded = match (read, saved) {
        (None, None) => Ok(()),
        (read, saved) => {
            let observation = Observation::of(host, &repository, read, saved, feeds).await;
            let (observation, unmatched) = observation?;
            if let Some(observation) = observation {
                host.commit_project_operation(KIND, id, Box::pin(observation.save(host, &project)))
                    .await?;
            }
            unmatched.map_or(Ok(()), Err)
        }
    };
    refused.map_or(Ok(()), Err).and(recorded)
}

struct Observation {
    repository: String,
    source: ProjectSource,
    /// Whether the source was read just now. Otherwise the inventory is the recorded one.
    read: bool,
    inventory: String,
    updates: String,
    advisories: String,
    /// The feeds that it was matched in, if all of them are current.
    evidence: Option<String>,
}

impl Observation {
    /// What to record of the inventory that was `read`, or else of the `saved` one, and why it could not be matched. `None` when
    /// what is recorded is still right.
    async fn of(
        host: &dyn Host,
        repository: &str,
        read: Option<Snapshot>,
        saved: Option<Saved>,
        feeds: &Revisions,
    ) -> HostResult<(Option<Self>, Option<Refusal>)> {
        let is_read = read.is_some();
        let (kept, of) = match saved {
            Some(saved) => (
                Some((saved.updates, saved.advisories, saved.evidence)),
                Some((saved.repository, saved.snapshot)),
            ),
            None => (None, None),
        };
        let same = match (&read, &of) {
            (Some(read), Some((_, saved))) => read.inventory == saved.inventory,
            _ => !is_read,
        };
        let (repository, snapshot) = match (read, of) {
            (Some(read), _) => (repository.to_owned(), read),
            (None, Some(saved)) => saved,
            (None, None) => return Ok((None, None)),
        };
        let current = |evidence: &Revisions| {
            let mut of = evidence.iter();
            of.all(|(ecosystem, revision)| feeds.get(ecosystem) == Some(revision))
        };
        let (updates, advisories, evidence, unmatched) = match kept {
            Some((updates, advisories, Some(evidence))) if same && current(&evidence) => {
                if !is_read {
                    return Ok((None, None));
                }
                (updates, advisories, Some(evidence), None)
            }
            kept => match matched(host, &snapshot.inventory).await {
                Ok((updates, advisories, evidence)) => (updates, advisories, Some(evidence), None),
                // What a missing or stale feed leaves out would end a finding that still holds, so the last ones stay. Those of a
                // package that is gone end.
                Err(error) => {
                    let (mut updates, mut advisories, _) = kept.unwrap_or_default();
                    let packages: BTreeSet<_> =
                        snapshot.inventory.packages.iter().map(identity).collect();
                    updates.retain(|update| packages.contains(&identity(&update.package)));
                    advisories.retain(|advisory| packages.contains(&identity(&advisory.package)));
                    (updates, advisories, None, Some(error))
                }
            },
        };
        let observation = Self {
            repository,
            source: snapshot.source,
            read: is_read,
            inventory: encode(&snapshot.inventory)?,
            updates: encode(&updates)?,
            advisories: encode(&advisories)?,
            evidence: evidence.as_ref().map(encode).transpose()?,
        };
        Ok((Some(observation), unmatched))
    }

    async fn save(self, host: &dyn Host, project: &ProjectFacts) -> HostResult<bool> {
        // The switch or Project source may have changed while the reads were in flight.
        if !host.extension_enabled(SLUG).await?
            || !host
                .project_by_id(project.id)
                .await?
                .is_some_and(|current| {
                    current.repository_url == project.repository_url
                        && current.github_repository == project.github_repository
                        && current.default_branch == project.default_branch
                })
        {
            return Ok(false);
        }
        let (branch, commit) = (&self.source.branch, &self.source.commit);
        // So may the branch: a push can have come in that left this commit behind.
        let superseded = source::is_superseded(project.id, branch, commit).await?;
        if self.read && superseded && source::has_other(project.id, branch, commit).await? {
            // The checkout is further behind than what is recorded, which is worth more then.
            source::lose(project.id).await?;
            return Ok(false);
        }
        if self.read {
            let read = (!superseded).then_some(commit.as_str());
            source::record_read(project.id, read).await?;
        }
        let current = source::read_commit(project.id).await?.as_ref() == Some(commit);
        let known = sql(
            "SELECT count(*) FROM task_project_observations WHERE project_id = ?1
             AND (repository, branch, inventory, pending_updates, pending_advisories) = (?2, ?3, ?4, ?5, ?6)",
        )?
        .bind(project.id)
        .bind(&self.repository)
        .bind(branch)
        .bind(&self.inventory)
        .bind(&self.updates)
        .bind(&self.advisories)
        .scalar::<i64>()
        .await
        .map_err(database_error)?;
        sql(
            "INSERT INTO task_project_observations
                (project_id, repository, branch, commit_sha, inventory, pending_updates, pending_advisories, evidence)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (project_id) DO UPDATE SET
                repository = excluded.repository,
                branch = excluded.branch,
                commit_sha = excluded.commit_sha,
                inventory = excluded.inventory,
                pending_updates = excluded.pending_updates,
                pending_advisories = excluded.pending_advisories,
                evidence = excluded.evidence",
        )?
        .bind(project.id)
        .bind(&self.repository)
        .bind(branch)
        .bind(commit)
        .bind(&self.inventory)
        .bind(&self.updates)
        .bind(&self.advisories)
        .bind(self.evidence.filter(|_| current && !superseded))
        .statement()
        .await
        .map_err(database_error)?;
        // A new commit or confirmation alone is no Operation.
        Ok(known == Some(0))
    }
}

type Matched = (BTreeSet<Update>, BTreeSet<Advisory>, Revisions);

/// What the feeds say about the packages of `inventory`. They go to the Metrics node only.
async fn matched(host: &dyn Host, inventory: &Inventory) -> HostResult<Matched> {
    let matches = dependencies::advisory_matches(host, inventory).await?;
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
    Ok((updates, advisories, evidence))
}

fn identity(package: &Package) -> (orbit_proto::dependencies::Ecosystem, &str, &str) {
    (package.ecosystem, &package.name, &package.version)
}

async fn host() -> HostResult<Arc<dyn Host>> {
    Ok(laravel::resolve::<dyn Host>()
        .await
        .map_err(database_error)?
        .into())
}

fn sql(statement: &'static str) -> HostResult<Query<'static>> {
    Ok(default_connection()
        .map_err(database_error)?
        .query(statement))
}

fn encode(value: &impl Serialize) -> HostResult<String> {
    serde_json::to_string(value).map_err(|_| database_error(()))
}

fn decode<T: DeserializeOwned>(text: &str) -> HostResult<T> {
    serde_json::from_str(text).map_err(database_error)
}

fn database_error(_: impl Sized) -> Refusal {
    Refusal::new(500, "internal", "Could not access Project observations.")
}

#[cfg(test)]
mod tests;
