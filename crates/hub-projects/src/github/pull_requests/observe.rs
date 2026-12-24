//! Coalesced Hub Pull Request observer (`pull_request.observe`, chart `docs/flows/pull-request/observe.mmd`):
//! mirrors `ActionsObserver` with a single background worker, merged dirty set, `Notify` wakeups,
//! startup + periodic reconciliation, rate-limit backoff, and immediate uninstall/removal purge.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio::sync::Notify;

use super::{
    DetailCache, ListSyncParams, PrReadError, fetch_pr_summary, fetch_repository_list_page,
};
use crate::db::{
    projects,
    pull_requests::{self as store, PrSource, SourceState},
};
use crate::github::read_cache::ReadCache;
use crate::github::token::project_repository;

/// Safety-net reconciliation interval catching any silently dropped GitHub webhook delivery.
pub const PERIOD: Duration = Duration::from_secs(600);
/// Pages of open PRs read per project during a full scan (50/page = up to 250 open PRs/project).
const OPEN_PAGES: usize = 5;
/// Recent closed/merged PRs fetched per project during a full scan.
const RECENT_CLOSED_LIMIT: usize = 30;
/// Maximum dirty PR hints processed per project in one pass before promoting to a full scan.
const DIRTY_PROMOTE_THRESHOLD: usize = 20;

/// Clock function used by [`PrObserver`] for deterministic tests.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

#[derive(Debug, Default, Clone)]
struct Dirty {
    full_all: bool,
    full_projects: BTreeSet<i64>,
    repo_prs: BTreeMap<i64, BTreeSet<i64>>,
    repo_heads: BTreeMap<i64, BTreeSet<String>>,
}

impl Dirty {
    fn is_empty(&self) -> bool {
        !self.full_all
            && self.full_projects.is_empty()
            && self.repo_prs.is_empty()
            && self.repo_heads.is_empty()
    }
}

/// Shared singleton observer keeping `pr_sources` and `pull_requests` current.
pub struct PrObserver {
    clock: Clock,
    wake: Notify,
    dirty: Mutex<Dirty>,
    detail_cache: DetailCache,
}

impl std::fmt::Debug for PrObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrObserver").finish_non_exhaustive()
    }
}

impl Default for PrObserver {
    fn default() -> Self {
        Self::new(Arc::new(Utc::now))
    }
}

impl PrObserver {
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            wake: Notify::new(),
            dirty: Mutex::new(Dirty::default()),
            detail_cache: DetailCache::default(),
        }
    }

    /// Access to the shared short-TTL PR view cache so read routes and webhook invalidations stay in sync.
    pub fn detail_cache(&self) -> &DetailCache {
        &self.detail_cache
    }

    /// Requests a full reconciliation of all tracked Orbit GitHub App projects.
    pub fn refresh_all(&self) {
        let mut dirty = self.dirty.lock().unwrap_or_else(PoisonError::into_inner);
        dirty.full_all = true;
        drop(dirty);
        self.wake.notify_one();
    }

    /// Requests a full reconciliation of one Orbit Project (invalidating its detail cache).
    pub fn refresh_project(&self, project_id: i64) {
        self.detail_cache.invalidate_project(project_id);
        let mut dirty = self.dirty.lock().unwrap_or_else(PoisonError::into_inner);
        dirty.full_projects.insert(project_id);
        drop(dirty);
        self.wake.notify_one();
    }

    /// Enqueues a non-blocking webhook hint for one PR by GitHub numeric repository ID & PR number.
    pub fn hint_pr(&self, repository_id: i64, number: i64) {
        let mut dirty = self.dirty.lock().unwrap_or_else(PoisonError::into_inner);
        dirty
            .repo_prs
            .entry(repository_id)
            .or_default()
            .insert(number);
        drop(dirty);
        self.wake.notify_one();
    }

    /// Enqueues a non-blocking webhook hint for a commit SHA (`check_run`, `check_suite`, `status`).
    pub fn hint_head(&self, repository_id: i64, head_sha: &str) {
        let mut dirty = self.dirty.lock().unwrap_or_else(PoisonError::into_inner);
        dirty
            .repo_heads
            .entry(repository_id)
            .or_default()
            .insert(head_sha.to_owned());
        drop(dirty);
        self.wake.notify_one();
    }

    /// Immediately purges cached projections & detail views for uninstalled/suspended installations.
    pub async fn purge_inactive_installations(
        &self,
        active_installation_ids: &[i64],
    ) -> crate::db::Result<u64> {
        self.detail_cache.clear();
        let removed = store::purge_inactive_installations(active_installation_ids).await?;
        if removed > 0 {
            let _ = crate::realtime::pull_request_invalidated().await;
        }
        Ok(removed)
    }

    /// Runs the observer loop forever (startup full sync, webhook hints via `Notify`, and safety-net ticks).
    pub async fn run(self: Arc<Self>, api: String, read_cache: ReadCache) {
        self.refresh_all();
        loop {
            self.drain_once(&api, &read_cache).await;
            let sleep = tokio::time::sleep(PERIOD);
            tokio::select! {
                () = self.wake.notified() => {}
                () = sleep => {
                    self.refresh_all();
                }
            }
        }
    }

    /// Executes one coalesced reconciliation pass (directly callable in deterministic tests).
    pub async fn drain_once(&self, api: &str, read_cache: &ReadCache) -> usize {
        let batch = {
            let mut dirty = self.dirty.lock().unwrap_or_else(PoisonError::into_inner);
            if dirty.is_empty() {
                return 0;
            }
            std::mem::take(&mut *dirty)
        };

        let mut changed_count = 0usize;
        let all_projects = match projects::list_projects(None, None, 1000).await {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!(error = %err, "pr observer could not list projects");
                return 0;
            }
        };

        let github_projects: Vec<_> = all_projects
            .into_iter()
            .filter_map(|p| project_repository(&p).map(|repo| (p, repo)))
            .collect();

        // 1. Full reconciliation across all GitHub App projects or explicitly requested projects.
        let mut full_done = BTreeSet::new();
        for (project, repo) in &github_projects {
            if batch.full_all || batch.full_projects.contains(&project.id) {
                changed_count += self
                    .sync_project_full(api, read_cache, project.id, repo)
                    .await;
                full_done.insert(project.id);
            }
        }

        // 2. Targeted PR hints & head_sha resolution for projects not already full-synced in this batch.
        let mut targeted_by_project: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        for (repo_id, numbers) in batch.repo_prs {
            if let Ok(sources) = store::find_sources_by_repository_id(repo_id).await {
                for src in sources {
                    if !full_done.contains(&src.project_id) {
                        targeted_by_project
                            .entry(src.project_id)
                            .or_default()
                            .extend(numbers.iter().copied());
                    }
                }
            }
        }
        for (repo_id, heads) in batch.repo_heads {
            if let Ok(sources) = store::find_sources_by_repository_id(repo_id).await {
                for src in sources {
                    if full_done.contains(&src.project_id) {
                        continue;
                    }
                    for sha in &heads {
                        if let Ok(nums) = store::find_numbers_by_head_sha(repo_id, sha).await {
                            targeted_by_project
                                .entry(src.project_id)
                                .or_default()
                                .extend(nums);
                        }
                    }
                }
            }
        }

        for (project_id, numbers) in targeted_by_project {
            let Some((_, repo)) = github_projects.iter().find(|(p, _)| p.id == project_id) else {
                continue;
            };
            if numbers.len() > DIRTY_PROMOTE_THRESHOLD {
                self.detail_cache.invalidate_project(project_id);
                changed_count += self
                    .sync_project_full(api, read_cache, project_id, repo)
                    .await;
                continue;
            }
            for number in numbers {
                self.detail_cache.invalidate_pr(project_id, number);
                let now = (self.clock)();
                match fetch_pr_summary(read_cache, api, project_id, repo, number, now).await {
                    Ok((item, installation_id)) => {
                        let _ = store::upsert_source(&PrSource {
                            project_id,
                            installation_id,
                            repository_id: item.repository_id,
                            repository: item.repository.clone(),
                            state: SourceState::Current,
                            retry_after: None,
                            last_reconciled_at: None,
                            degraded_reason: None,
                            updated_at: now,
                        })
                        .await;
                        if let Ok(true) = store::upsert_pr(&item).await {
                            changed_count += 1;
                        }
                    }
                    Err(PrReadError::NotAuthorized(reason)) => {
                        tracing::warn!(
                            project_id,
                            reason,
                            "pr observer lost authorization; purging project projection"
                        );
                        self.detail_cache.invalidate_project(project_id);
                        let _ = store::purge_project(project_id).await;
                        changed_count += 1;
                        break;
                    }
                    Err(PrReadError::RateLimited(retry_at)) => {
                        tracing::warn!(
                            project_id,
                            "pr observer rate limited during targeted refresh"
                        );
                        if let Ok(sources) = store::list_sources().await
                            && let Some(src) =
                                sources.into_iter().find(|s| s.project_id == project_id)
                        {
                            let _ = store::upsert_source(&PrSource {
                                project_id,
                                installation_id: src.installation_id,
                                repository_id: src.repository_id,
                                repository: src.repository,
                                state: SourceState::RateLimited,
                                retry_after: retry_at.or_else(|| Some(now + TimeDelta::minutes(1))),
                                last_reconciled_at: None,
                                degraded_reason: Some(
                                    "GitHub rate limit active; showing cached pull requests."
                                        .to_owned(),
                                ),
                                updated_at: now,
                            })
                            .await;
                        }
                        break;
                    }
                    Err(err) => {
                        tracing::debug!(
                            project_id,
                            number,
                            ?err,
                            "pr observer targeted refresh failed"
                        );
                    }
                }
            }
        }

        if changed_count > 0 {
            let _ = crate::realtime::pull_request_invalidated().await;
        }
        changed_count
    }

    async fn sync_project_full(
        &self,
        api: &str,
        read_cache: &ReadCache,
        project_id: i64,
        repo: &crate::github::Repository,
    ) -> usize {
        let now = (self.clock)();
        // Respect active rate-limit backoff window if still in the future.
        if let Ok(sources) = store::list_sources().await
            && let Some(src) = sources.into_iter().find(|s| s.project_id == project_id)
            && src.state == SourceState::RateLimited
            && src.retry_after.is_some_and(|until| until > now)
        {
            return 0;
        }

        let mut changed = 0usize;
        let mut after: Option<String> = None;
        let mut seen_open = BTreeSet::new();
        let mut open_complete = false;
        let mut meta: Option<(i64, i64, String)> = None;

        for _ in 0..OPEN_PAGES {
            match fetch_repository_list_page(
                read_cache,
                api,
                repo,
                ListSyncParams {
                    project_id,
                    states: &["OPEN"],
                    first: 50,
                    after: after.as_deref(),
                    now,
                },
            )
            .await
            {
                Ok(page) => {
                    meta = Some((
                        page.installation_id,
                        page.repository_id,
                        page.repository.clone(),
                    ));
                    let _ = store::upsert_source(&PrSource {
                        project_id,
                        installation_id: page.installation_id,
                        repository_id: page.repository_id,
                        repository: page.repository.clone(),
                        state: SourceState::Current,
                        retry_after: None,
                        last_reconciled_at: None,
                        degraded_reason: None,
                        updated_at: now,
                    })
                    .await;
                    for item in page.items {
                        seen_open.insert(item.number);
                        if let Ok(true) = store::upsert_pr(&item).await {
                            changed += 1;
                        }
                    }
                    if page.next_cursor.is_none() {
                        open_complete = true;
                        break;
                    }
                    after = page.next_cursor;
                }
                Err(PrReadError::NotAuthorized(reason)) => {
                    tracing::warn!(
                        project_id,
                        reason,
                        "pr full sync unauthorized; purging projection"
                    );
                    self.detail_cache.invalidate_project(project_id);
                    if let Ok(n) = store::purge_project(project_id).await
                        && n > 0
                    {
                        changed += 1;
                    }
                    return changed;
                }
                Err(PrReadError::RateLimited(retry_at)) => {
                    if let Some((inst_id, repo_id, repo_name)) = meta {
                        let _ = store::upsert_source(&PrSource {
                            project_id,
                            installation_id: inst_id,
                            repository_id: repo_id,
                            repository: repo_name,
                            state: SourceState::RateLimited,
                            retry_after: retry_at.or_else(|| Some(now + TimeDelta::minutes(1))),
                            last_reconciled_at: None,
                            degraded_reason: Some(
                                "GitHub rate limit active; showing cached pull requests."
                                    .to_owned(),
                            ),
                            updated_at: now,
                        })
                        .await;
                    }
                    return changed;
                }
                Err(err) => {
                    tracing::warn!(project_id, ?err, "pr full sync open scan failed");
                    return changed;
                }
            }
        }

        // Also pull recent closed/merged PRs (top 30) so Merged/Closed filters work immediately.
        if let Ok(page) = fetch_repository_list_page(
            read_cache,
            api,
            repo,
            ListSyncParams {
                project_id,
                states: &["CLOSED", "MERGED"],
                first: RECENT_CLOSED_LIMIT,
                after: None,
                now,
            },
        )
        .await
        {
            meta = Some((
                page.installation_id,
                page.repository_id,
                page.repository.clone(),
            ));
            for item in page.items {
                if let Ok(true) = store::upsert_pr(&item).await {
                    changed += 1;
                }
            }
        }

        // Reconcile any previously-stored open PR that disappeared from a verified complete open scan
        // by fetching its individual summary (never deleting/guessing blindly!).
        if open_complete && let Some((inst_id, repo_id, repo_name)) = meta {
            if let Ok(stored_open) = store::open_numbers(project_id, repo_id).await {
                for missing_num in stored_open {
                    if !seen_open.contains(&missing_num)
                        && let Ok((fresh, _)) =
                            fetch_pr_summary(read_cache, api, project_id, repo, missing_num, now)
                                .await
                        && let Ok(true) = store::upsert_pr(&fresh).await
                    {
                        changed += 1;
                    }
                }
            }
            let _ = store::upsert_source(&PrSource {
                project_id,
                installation_id: inst_id,
                repository_id: repo_id,
                repository: repo_name,
                state: SourceState::Current,
                retry_after: None,
                last_reconciled_at: Some(now),
                degraded_reason: None,
                updated_at: now,
            })
            .await;
        }

        changed
    }
}
