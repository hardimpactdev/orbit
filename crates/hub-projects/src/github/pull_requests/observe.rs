//! Coalesced Hub Pull Request observer (`pull_request.observe`, chart `docs/flows/pull-request/observe.mmd`): one
//! background worker over a merged queue. A webhook hint waits for its pull request's [`HINT_WINDOW`], so a burst becomes
//! one read; the safety sync keeps its own [`PERIOD`] however many hints arrive; and a rate limit holds a Project's work
//! back until GitHub's retry time without dropping any.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::{
    DetailCache, ListSyncPage, ListSyncParams, PrReadError, fetch_pr_summary,
    fetch_repository_list_page,
};
use crate::db::{
    projects,
    pull_requests::{self as store, PrSource, SourceState, UpsertPullRequest},
};
use crate::github::Repository;
use crate::github::read_cache::ReadCache;
use crate::github::token::project_repository;

/// Time between two safety syncs, which catch any silently dropped GitHub webhook delivery.
pub const PERIOD: Duration = Duration::from_secs(600);
/// The first webhook hint for a pull request opens this window. Every hint inside it shares the one read at its end.
pub const HINT_WINDOW: Duration = Duration::from_secs(5);
/// Pages of open PRs read per project during a full scan (50/page = up to 250 open PRs/project).
const OPEN_PAGES: usize = 5;
/// Recent closed/merged PRs fetched per project during a full scan.
const RECENT_CLOSED_LIMIT: usize = 30;
/// Maximum dirty PR hints processed per project in one pass before promoting to a full scan.
const DIRTY_PROMOTE_THRESHOLD: usize = 20;
/// The pause after a rate limit that GitHub gave no usable retry time for.
const UNSTATED_PAUSE: TimeDelta = TimeDelta::minutes(1);

/// Clock function used by [`PrObserver`] for deterministic tests.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// What to read for one Project.
#[derive(Debug, Default)]
struct Work {
    full: bool,
    numbers: BTreeSet<i64>,
}

/// [`Work`] and when it may start.
#[derive(Debug)]
struct Queued {
    due: Instant,
    work: Work,
}

/// A webhook hint for one pull request.
#[derive(Debug)]
struct Hint {
    /// The end of its window.
    due: Instant,
    /// The repository as `owner/name`. It finds a Project that never synced, which no repository ID names yet.
    repository: String,
}

#[derive(Debug, Default)]
struct Queue {
    full_all: bool,
    /// Refreshes a caller asked for, due at once, and work a rate limit holds back until its retry time.
    projects: BTreeMap<i64, Queued>,
    /// Webhook hints by repository ID and PR number.
    prs: BTreeMap<(i64, i64), Hint>,
    /// Webhook hints by repository ID and head commit, each with the end of its window.
    heads: BTreeMap<(i64, String), Instant>,
}

impl Queue {
    fn add(&mut self, project_id: i64, due: Instant, work: Work) {
        let queued = self.projects.entry(project_id).or_insert(Queued {
            due,
            work: Work::default(),
        });
        queued.due = queued.due.min(due);
        queued.work.full |= work.full;
        queued.work.numbers.extend(work.numbers);
    }

    /// When the next work may start, at the earliest `now`.
    fn next_due(&self, now: Instant) -> Option<Instant> {
        if self.full_all {
            return Some(now);
        }
        self.projects
            .values()
            .map(|queued| queued.due)
            .chain(self.prs.values().map(|hint| hint.due))
            .chain(self.heads.values().copied())
            .min()
    }
}

/// Shared singleton observer keeping `pr_sources` and `pull_requests` current.
pub struct PrObserver {
    clock: Clock,
    wake: Notify,
    queue: Mutex<Queue>,
    /// Rate limits by Project. `pr_sources` holds them too, but a Project that never synced has no source yet.
    pauses: Mutex<BTreeMap<i64, DateTime<Utc>>>,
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
            queue: Mutex::new(Queue::default()),
            pauses: Mutex::new(BTreeMap::new()),
            detail_cache: DetailCache::default(),
        }
    }

    /// Access to the shared short-TTL PR view cache so read routes and webhook invalidations stay in sync.
    pub fn detail_cache(&self) -> &DetailCache {
        &self.detail_cache
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pauses(&self) -> MutexGuard<'_, BTreeMap<i64, DateTime<Utc>>> {
        self.pauses.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Requests a full reconciliation of all tracked Orbit GitHub App projects.
    pub fn refresh_all(&self) {
        self.queue().full_all = true;
        self.wake.notify_one();
    }

    /// Requests a full reconciliation of one Orbit Project (invalidating its detail cache).
    pub fn refresh_project(&self, project_id: i64) {
        self.detail_cache.invalidate_project(project_id);
        let work = Work {
            full: true,
            ..Work::default()
        };
        self.queue().add(project_id, Instant::now(), work);
        self.wake.notify_one();
    }

    /// Requests one PR of an Orbit Project now, for a caller who waits for it (invalidating its cached views).
    pub fn refresh_pr(&self, project_id: i64, number: i64) {
        self.detail_cache.invalidate_pr(project_id, number);
        let work = Work {
            full: false,
            numbers: BTreeSet::from([number]),
        };
        self.queue().add(project_id, Instant::now(), work);
        self.wake.notify_one();
    }

    /// Enqueues a non-blocking webhook hint for one PR by GitHub repository (numeric ID and `owner/name`) & PR number.
    pub fn hint_pr(&self, repository_id: i64, repository: &str, number: i64) {
        self.queue()
            .prs
            .entry((repository_id, number))
            .or_insert_with(|| Hint {
                due: Instant::now() + HINT_WINDOW,
                repository: repository.to_owned(),
            });
        self.wake.notify_one();
    }

    /// Enqueues a non-blocking webhook hint for a commit SHA (`check_run`, `check_suite`, `status`).
    pub fn hint_head(&self, repository_id: i64, head_sha: &str) {
        self.queue()
            .heads
            .entry((repository_id, head_sha.to_owned()))
            .or_insert_with(|| Instant::now() + HINT_WINDOW);
        self.wake.notify_one();
    }

    /// The pull requests with a waiting webhook hint, by repository ID and number.
    #[cfg(test)]
    pub(crate) fn hinted_prs(&self) -> Vec<(i64, i64)> {
        self.queue().prs.keys().copied().collect()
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

    /// Runs the observer loop forever: the safety sync at startup and every [`PERIOD`], and queued work when it is due.
    pub async fn run(self: Arc<Self>, api: String, read_cache: ReadCache) {
        let mut tick = Instant::now();
        loop {
            self.pass(&mut tick, &api, &read_cache).await;
            self.wait(tick).await;
        }
    }

    /// Serves the due work, with the safety sync when `tick` has come. Only that moves `tick`.
    async fn pass(&self, tick: &mut Instant, api: &str, read_cache: &ReadCache) -> usize {
        let now = Instant::now();
        if now >= *tick {
            *tick = now + PERIOD;
            self.queue().full_all = true;
        }
        self.drain_once(api, read_cache).await
    }

    /// Waits for `tick`, the next due work or a new request.
    async fn wait(&self, tick: Instant) {
        let wake_at = self
            .queue()
            .next_due(Instant::now())
            .map_or(tick, |due| due.min(tick));
        tokio::select! {
            () = self.wake.notified() => {}
            () = tokio::time::sleep_until(wake_at) => {}
        }
    }

    /// Executes one coalesced pass over the due work (directly callable in deterministic tests). Returns how many
    /// visible changes it stored; any number of them publishes one invalidation.
    pub async fn drain_once(&self, api: &str, read_cache: &ReadCache) -> usize {
        let now = Instant::now();
        if self.queue().next_due(now).is_none_or(|due| due > now) {
            return 0;
        }
        let (full_all, mut work) = self.take_due(now).await;
        let github_projects = match projects::list_projects(None, None, 1000).await {
            Ok(list) => list
                .into_iter()
                .filter_map(|p| project_repository(&p).map(|repo| (p.id, repo))),
            Err(err) => {
                tracing::warn!(error = %err, "pr observer could not list projects");
                return 0;
            }
        };

        let mut changed = 0usize;
        for (project_id, repo) in github_projects {
            let mut work = work.remove(&project_id).unwrap_or_default();
            work.full |= full_all;
            if work.full || !work.numbers.is_empty() {
                changed += self.refresh(api, read_cache, project_id, &repo, work).await;
            }
        }
        if changed > 0 {
            let _ = crate::realtime::pull_request_invalidated().await;
        }
        changed
    }

    /// Takes the due work out of the queue, with webhook hints resolved to Projects and PR numbers. A hint that arrives
    /// after this opens a new window, so the last one always gets a read that starts after it.
    async fn take_due(&self, now: Instant) -> (bool, BTreeMap<i64, Work>) {
        let mut names = BTreeMap::new();
        let (full_all, mut work, mut numbers, heads) = {
            let mut queue = self.queue();
            let full_all = std::mem::take(&mut queue.full_all);
            let work: BTreeMap<i64, Work> = queue
                .projects
                .extract_if(.., |_, queued| full_all || queued.due <= now)
                .map(|(project_id, queued)| (project_id, queued.work))
                .collect();
            let numbers: BTreeSet<(i64, i64)> = queue
                .prs
                .extract_if(.., |_, hint| hint.due <= now)
                .map(|(pr, hint)| {
                    names.insert(pr.0, hint.repository);
                    pr
                })
                .collect();
            let heads: Vec<(i64, String)> = queue
                .heads
                .extract_if(.., |_, due| *due <= now)
                .map(|(head, _)| head)
                .collect();
            (full_all, work, numbers, heads)
        };
        for (repository_id, sha) in &heads {
            numbers.extend(resolve_head(*repository_id, sha).await);
        }
        if numbers.is_empty() {
            return (full_all, work);
        }

        // The reads below also answer the younger hints for the same pull requests, whether by number or by head.
        let younger: Vec<(i64, String)> = {
            let mut queue = self.queue();
            queue.prs.retain(|pr, _| !numbers.contains(pr));
            let read: BTreeSet<i64> = numbers
                .iter()
                .map(|(repository_id, _)| *repository_id)
                .collect();
            queue
                .heads
                .keys()
                .filter(|(repository_id, _)| read.contains(repository_id))
                .cloned()
                .collect()
        };
        for head in younger {
            let resolved = resolve_head(head.0, &head.1).await;
            if !resolved.is_empty() && resolved.is_subset(&numbers) {
                self.queue().heads.remove(&head);
            }
        }

        let sources = store::list_sources().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "pr observer could not list sources");
            Vec::new()
        });
        let mut projects: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
        for source in sources {
            projects
                .entry(source.repository_id)
                .or_default()
                .insert(source.project_id);
        }
        // A Project whose first sync did not get through has no source, but its hints must outlast its pause.
        for (repository_id, name) in names {
            match projects::github_app_projects(&format!("github.com/{name}")).await {
                Ok(ids) => projects.entry(repository_id).or_default().extend(ids),
                Err(error) => {
                    tracing::warn!(repository_id, %error, "pr observer could not find a hinted Project");
                }
            }
        }
        for (repository_id, number) in numbers {
            for project_id in projects.get(&repository_id).into_iter().flatten() {
                work.entry(*project_id).or_default().numbers.insert(number);
            }
        }
        (full_all, work)
    }

    /// Reads one Project's `work`, or holds it back while a rate limit pauses the Project. Returns the stored changes.
    async fn refresh(
        &self,
        api: &str,
        read_cache: &ReadCache,
        project_id: i64,
        repo: &Repository,
        mut work: Work,
    ) -> usize {
        let now = (self.clock)();
        if let Some(until) = self.paused_until(project_id, now).await {
            self.hold(project_id, until, work);
            return 0;
        }
        for number in &work.numbers {
            self.detail_cache.invalidate_pr(project_id, *number);
        }
        let mut changed = 0usize;
        if work.numbers.len() > DIRTY_PROMOTE_THRESHOLD {
            self.detail_cache.invalidate_project(project_id);
            work.full = true;
        }
        if work.full {
            let mut seen = BTreeSet::new();
            let synced = self
                .sync_project_full(api, read_cache, project_id, repo, &mut changed, &mut seen)
                .await;
            if let Err(error) = synced
                && self
                    .stopped(project_id, &error, &mut work, &mut changed)
                    .await
            {
                return changed;
            }
            // Only what the full sync did not read is left, such as an older closed pull request.
            work.full = false;
            work.numbers.retain(|number| !seen.contains(number));
        }
        while let Some(number) = work.numbers.first().copied() {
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
                    changed += upsert(&item).await;
                }
                Err(error) => {
                    if self
                        .stopped(project_id, &error, &mut work, &mut changed)
                        .await
                    {
                        return changed;
                    }
                }
            }
            work.numbers.remove(&number);
        }
        changed
    }

    /// Reacts to a failed read. True when the Project's remaining work must stop: GitHub confirmed that access is gone,
    /// which purges its rows, or a rate limit pauses it, which holds the work back. Any other failure leaves the rows to
    /// the next read.
    async fn stopped(
        &self,
        project_id: i64,
        error: &PrReadError,
        work: &mut Work,
        changed: &mut usize,
    ) -> bool {
        match error {
            PrReadError::NotAuthorized(reason) => {
                tracing::warn!(
                    project_id,
                    reason,
                    "pr observer lost authorization; purging project projection"
                );
                self.detail_cache.invalidate_project(project_id);
                if store::purge_project(project_id).await.is_ok_and(|n| n > 0) {
                    *changed += 1;
                }
                true
            }
            PrReadError::RateLimited(retry_at) => {
                let now = (self.clock)();
                let until = retry_at
                    .filter(|at| *at > now)
                    .unwrap_or(now + UNSTATED_PAUSE);
                tracing::warn!(project_id, %until, "pr observer paused by a GitHub rate limit");
                self.pauses().insert(project_id, until);
                if let Err(error) = store::mark_rate_limited(project_id, until, now).await {
                    tracing::warn!(project_id, %error, "pr observer could not record a rate limit");
                }
                self.hold(project_id, until, std::mem::take(work));
                true
            }
            error => {
                tracing::warn!(project_id, ?error, "pr observer read failed");
                false
            }
        }
    }

    /// Queues `work` again for when the pause ends.
    fn hold(&self, project_id: i64, until: DateTime<Utc>, work: Work) {
        let wait = (until - (self.clock)()).to_std().unwrap_or_default();
        self.queue().add(project_id, Instant::now() + wait, work);
    }

    /// The end of the rate limit that pauses a Project now. The stored one outlives a restart.
    async fn paused_until(&self, project_id: i64, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let known = {
            let mut pauses = self.pauses();
            pauses.retain(|_, until| *until > now);
            pauses.get(&project_id).copied()
        };
        if known.is_some() {
            return known;
        }
        store::list_sources()
            .await
            .ok()?
            .into_iter()
            .find(|s| s.project_id == project_id && s.state == SourceState::RateLimited)?
            .retry_after
            .filter(|until| *until > now)
    }

    /// Reads every open and the recent closed pull requests of one Project. `seen` collects the numbers it read.
    async fn sync_project_full(
        &self,
        api: &str,
        read_cache: &ReadCache,
        project_id: i64,
        repo: &Repository,
        changed: &mut usize,
        seen: &mut BTreeSet<i64>,
    ) -> Result<(), PrReadError> {
        let now = (self.clock)();
        let page = async |states: &[&str], first: usize, after: Option<&str>| {
            let params = ListSyncParams {
                project_id,
                states,
                first,
                after,
                now,
            };
            fetch_repository_list_page(read_cache, api, repo, params).await
        };

        let mut open_complete = false;
        let mut open = page(&["OPEN"], 50, None).await?;
        for number in 1.. {
            let _ = store::upsert_source(&source(project_id, &open, None, now)).await;
            for item in &open.items {
                seen.insert(item.number);
                *changed += upsert(item).await;
            }
            let Some(after) = open.next_cursor.take() else {
                open_complete = true;
                break;
            };
            if number == OPEN_PAGES {
                break;
            }
            open = page(&["OPEN"], 50, Some(&after)).await?;
        }

        // Also pull recent closed/merged PRs (top 30) so Merged/Closed filters work immediately.
        let closed = page(&["CLOSED", "MERGED"], RECENT_CLOSED_LIMIT, None).await?;
        for item in &closed.items {
            seen.insert(item.number);
            *changed += upsert(item).await;
        }

        // Reconcile any previously-stored open PR that disappeared from a verified complete open scan
        // by fetching its individual summary (never deleting/guessing blindly!).
        if open_complete {
            let stored = store::open_numbers(project_id, open.repository_id)
                .await
                .unwrap_or_default();
            for number in stored {
                if seen.contains(&number) {
                    continue;
                }
                match fetch_pr_summary(read_cache, api, project_id, repo, number, now).await {
                    Ok((fresh, _)) => {
                        seen.insert(number);
                        *changed += upsert(&fresh).await;
                    }
                    Err(error @ (PrReadError::NotAuthorized(_) | PrReadError::RateLimited(_))) => {
                        return Err(error);
                    }
                    Err(error) => {
                        tracing::debug!(project_id, number, ?error, "pr reconcile read failed");
                    }
                }
            }
            let _ = store::upsert_source(&source(project_id, &closed, Some(now), now)).await;
        }
        Ok(())
    }
}

/// The pull requests whose stored head is `sha`, as `(repository ID, number)`.
async fn resolve_head(repository_id: i64, sha: &str) -> BTreeSet<(i64, i64)> {
    match store::find_numbers_by_head_sha(repository_id, sha).await {
        Ok(numbers) => numbers.into_iter().map(|n| (repository_id, n)).collect(),
        Err(error) => {
            tracing::warn!(repository_id, %error, "pr observer could not resolve a head");
            BTreeSet::new()
        }
    }
}

/// Stores one read and counts it when a visible value changed.
async fn upsert(item: &UpsertPullRequest) -> usize {
    match store::upsert_pr(item).await {
        Ok(changed) => usize::from(changed),
        Err(error) => {
            tracing::warn!(project_id = item.project_id, number = item.number, %error, "pr observer could not store a pull request");
            0
        }
    }
}

fn source(
    project_id: i64,
    page: &ListSyncPage,
    last_reconciled_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> PrSource {
    PrSource {
        project_id,
        installation_id: page.installation_id,
        repository_id: page.repository_id,
        repository: page.repository.clone(),
        state: SourceState::Current,
        retry_after: None,
        last_reconciled_at,
        degraded_reason: None,
        updated_at: now,
    }
}

#[cfg(test)]
#[path = "observe_tests.rs"]
mod tests;
