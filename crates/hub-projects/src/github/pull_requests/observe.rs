//! Coalesced Hub Pull Request observer (`pull_request.observe`, chart `docs/flows/pull-request/observe.mmd`): one
//! background worker over a merged queue. A webhook hint waits for its pull request's [`HINT_WINDOW`], so a burst becomes
//! one read; the safety sync keeps its own [`PERIOD`] however many hints arrive; and a rate limit holds a Project's work
//! back until GitHub's retry time without dropping any.
//!
//! A hinted pull request is announced even when its stored row stays the same: a resolved thread or a renamed check shows
//! only in its views. The [`Change`] of its hints says which cached views are evicted before that.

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
    pull_requests::{self as store, Change, PrSource, SourceState, UpsertPullRequest},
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
    /// Single pull requests, each with the change its hints reported. A pull request without one is announced only when
    /// its row changes.
    numbers: BTreeMap<i64, Option<Change>>,
}

impl Work {
    fn one(number: i64, change: Option<Change>) -> Self {
        Self {
            full: false,
            numbers: BTreeMap::from([(number, change)]),
        }
    }

    fn merge(&mut self, other: Self) {
        self.full |= other.full;
        for (number, change) in other.numbers {
            self.add(number, change);
        }
    }

    fn add(&mut self, number: i64, change: Option<Change>) {
        let known = self.numbers.entry(number).or_default();
        *known = change.max(*known);
    }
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
    change: Change,
}

/// A webhook hint for one head commit.
#[derive(Debug)]
struct HeadHint {
    /// The end of its window.
    due: Instant,
    change: Change,
}

#[derive(Debug, Default)]
struct Queue {
    full_all: bool,
    /// Refreshes a caller asked for, due at once, and work a rate limit holds back until its retry time.
    projects: BTreeMap<i64, Queued>,
    /// Webhook hints by repository ID and PR number.
    prs: BTreeMap<(i64, i64), Hint>,
    /// Webhook hints by repository ID and head commit.
    heads: BTreeMap<(i64, String), HeadHint>,
}

impl Queue {
    fn add(&mut self, project_id: i64, due: Instant, work: Work) {
        let queued = self.projects.entry(project_id).or_insert(Queued {
            due,
            work: Work::default(),
        });
        queued.due = queued.due.min(due);
        queued.work.merge(work);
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
            .chain(self.heads.values().map(|hint| hint.due))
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
        self.queue()
            .add(project_id, Instant::now(), Work::one(number, None));
        self.wake.notify_one();
    }

    /// Announces one PR of an Orbit Project again at `retry_at`, when the rate limit that refused a reader one of its
    /// views ends. No webhook would tell that reader.
    pub fn resume_pr(&self, project_id: i64, number: i64, retry_at: Option<DateTime<Utc>>) {
        let until = pause_end(retry_at, (self.clock)());
        self.hold(project_id, until, Work::one(number, Some(Change::Checks)));
        self.wake.notify_one();
    }

    /// Enqueues a non-blocking webhook hint that `change` happened to one PR, by GitHub repository (numeric ID and
    /// `owner/name`) & PR number.
    pub fn hint_pr(&self, repository_id: i64, repository: &str, number: i64, change: Change) {
        self.queue()
            .prs
            .entry((repository_id, number))
            .and_modify(|hint| hint.change = hint.change.max(change))
            .or_insert_with(|| Hint {
                due: Instant::now() + HINT_WINDOW,
                repository: repository.to_owned(),
                change,
            });
        self.wake.notify_one();
    }

    /// Enqueues a non-blocking webhook hint that `change` happened to the PRs whose stored head is a commit SHA
    /// (`check_run`, `check_suite`, `status`, `push`).
    pub fn hint_head(&self, repository_id: i64, head_sha: &str, change: Change) {
        self.queue()
            .heads
            .entry((repository_id, head_sha.to_owned()))
            .and_modify(|hint| hint.change = hint.change.max(change))
            .or_insert_with(|| HeadHint {
                due: Instant::now() + HINT_WINDOW,
                change,
            });
        self.wake.notify_one();
    }

    /// The pull requests with a waiting webhook hint, by repository ID and number.
    #[cfg(test)]
    pub(crate) fn hinted_prs(&self) -> Vec<(i64, i64, Change)> {
        let queue = self.queue();
        let prs = queue.prs.iter();
        prs.map(|((repository, number), hint)| (*repository, *number, hint.change))
            .collect()
    }

    /// The head commits with a waiting webhook hint, by repository ID and SHA.
    #[cfg(test)]
    pub(crate) fn hinted_heads(&self) -> Vec<(i64, String, Change)> {
        let queue = self.queue();
        let heads = queue.heads.iter();
        heads
            .map(|((repository, sha), hint)| (*repository, sha.clone(), hint.change))
            .collect()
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
    /// invalidations it published: one for the hinted work, however much changed, and one for the full syncs.
    ///
    /// The hinted work goes first, and hints that come due during the full syncs go between two Projects, so a long
    /// safety sync never keeps an open pull request waiting.
    pub async fn drain_once(&self, api: &str, read_cache: &ReadCache) -> usize {
        let mut published = 0usize;
        let mut changed = false;
        let mut projects: Vec<(i64, Repository)> = Vec::new();
        let mut full: BTreeMap<i64, Work> = BTreeMap::new();
        loop {
            let now = Instant::now();
            if self.queue().next_due(now).is_some_and(|due| due <= now) {
                let (full_all, mut due) = self.take_due(now).await;
                projects = match projects::list_projects(None, None, 1000).await {
                    Ok(list) => list
                        .into_iter()
                        .filter_map(|p| project_repository(&p).map(|repo| (p.id, repo)))
                        .collect(),
                    Err(err) => {
                        tracing::warn!(error = %err, "pr observer could not list projects");
                        break;
                    }
                };
                for (project_id, repo) in &projects {
                    if full_all {
                        full.entry(*project_id).or_default().full = true;
                    }
                    match due.remove(project_id) {
                        Some(work) if work.full => {
                            full.entry(*project_id).or_default().merge(work);
                        }
                        Some(work) => {
                            changed |= self.refresh(api, read_cache, *project_id, repo, work).await;
                        }
                        None => {}
                    }
                }
                published += usize::from(publish(&mut changed).await);
            }
            let next = projects
                .iter()
                .find_map(|(id, repo)| full.remove(id).map(|work| (*id, repo, work)));
            let Some((project_id, repo, work)) = next else {
                break;
            };
            changed |= self.refresh(api, read_cache, project_id, repo, work).await;
        }
        published + usize::from(publish(&mut changed).await)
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
                .extract_if(.., |_, queued| queued.due <= now)
                .map(|(project_id, queued)| (project_id, queued.work))
                .collect();
            let numbers: BTreeMap<(i64, i64), Change> = queue
                .prs
                .extract_if(.., |_, hint| hint.due <= now)
                .map(|(pr, hint)| {
                    names.insert(pr.0, hint.repository);
                    (pr, hint.change)
                })
                .collect();
            let heads: Vec<((i64, String), HeadHint)> = queue
                .heads
                .extract_if(.., |_, hint| hint.due <= now)
                .collect();
            (full_all, work, numbers, heads)
        };
        for ((repository_id, sha), hint) in &heads {
            for pr in resolve_head(*repository_id, sha).await {
                let change = numbers.entry(pr).or_insert(hint.change);
                *change = hint.change.max(*change);
            }
        }
        if numbers.is_empty() {
            return (full_all, work);
        }

        // The reads below also answer the younger hints for the same pull requests, whether by number or by head.
        let younger: Vec<(i64, String)> = {
            let mut queue = self.queue();
            queue.prs.retain(|pr, hint| match numbers.get_mut(pr) {
                Some(change) => {
                    *change = hint.change.max(*change);
                    false
                }
                None => true,
            });
            let read: BTreeSet<i64> = numbers
                .keys()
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
            if resolved.is_empty() || !resolved.iter().all(|pr| numbers.contains_key(pr)) {
                continue;
            }
            let Some(hint) = self.queue().heads.remove(&head) else {
                continue;
            };
            for pr in resolved {
                numbers
                    .entry(pr)
                    .and_modify(|change| *change = hint.change.max(*change));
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
        for ((repository_id, number), change) in numbers {
            for project_id in projects.get(&repository_id).into_iter().flatten() {
                work.entry(*project_id)
                    .or_default()
                    .add(number, Some(change));
            }
        }
        (full_all, work)
    }

    /// Reads one Project's `work`, or holds it back while a rate limit pauses the Project. Returns whether a pull request
    /// changed. Its cached views are gone by then, so whoever hears of it reads it again.
    async fn refresh(
        &self,
        api: &str,
        read_cache: &ReadCache,
        project_id: i64,
        repo: &Repository,
        mut work: Work,
    ) -> bool {
        let now = (self.clock)();
        if let Some(until) = self.paused_until(project_id, now).await {
            self.hold(project_id, until, work);
            return false;
        }
        let mut changed = false;
        work.full |= work.numbers.len() > DIRTY_PROMOTE_THRESHOLD;
        if work.full {
            let synced = self
                .sync_project_full(api, read_cache, project_id, repo, &mut work, &mut changed)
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
        }
        while let Some((&number, &hinted)) = work.numbers.first_key_value() {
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
                    changed |= self.store(&item, hinted).await;
                }
                Err(error) => {
                    if self
                        .stopped(project_id, &error, &mut work, &mut changed)
                        .await
                    {
                        return changed;
                    }
                    // The hint stands without its summary.
                    changed |= self.evict(project_id, number, hinted);
                }
            }
            work.numbers.remove(&number);
        }
        changed
    }

    /// Stores one read of a pull request that `hinted` was reported for. Returns whether it changed.
    async fn store(&self, item: &UpsertPullRequest, hinted: Option<Change>) -> bool {
        let stored = store::upsert_pr(item).await.unwrap_or_else(|error| {
            tracing::warn!(project_id = item.project_id, number = item.number, %error, "pr observer could not store a pull request");
            None
        });
        self.evict(item.project_id, item.number, stored.max(hinted))
    }

    /// Evicts the cached views that `change` can alter. Returns whether there is a change to announce.
    fn evict(&self, project_id: i64, number: i64, change: Option<Change>) -> bool {
        if let Some(change) = change {
            self.detail_cache
                .invalidate_change(project_id, number, change);
        }
        change.is_some()
    }

    /// Reacts to a failed read. True when the Project's remaining work must stop: GitHub confirmed that access is gone,
    /// which purges its rows, or a rate limit pauses it, which holds the work back. Any other failure leaves the rows to
    /// the next read.
    async fn stopped(
        &self,
        project_id: i64,
        error: &PrReadError,
        work: &mut Work,
        changed: &mut bool,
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
                    *changed = true;
                }
                true
            }
            PrReadError::RateLimited(retry_at) => {
                let now = (self.clock)();
                let until = pause_end(*retry_at, now);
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

    /// Reads every open and the recent closed pull requests of one Project, and takes those it read out of `work`.
    async fn sync_project_full(
        &self,
        api: &str,
        read_cache: &ReadCache,
        project_id: i64,
        repo: &Repository,
        work: &mut Work,
        changed: &mut bool,
    ) -> Result<(), PrReadError> {
        let now = (self.clock)();
        let mut seen = BTreeSet::new();
        let mut hinted = |number| work.numbers.remove(&number).flatten();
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
                *changed |= self.store(item, hinted(item.number)).await;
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
            *changed |= self.store(item, hinted(item.number)).await;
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
                        *changed |= self.store(&fresh, hinted(number)).await;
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

/// When a pause ends that GitHub asked for until `retry_at`.
fn pause_end(retry_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> DateTime<Utc> {
    retry_at
        .filter(|at| *at > now)
        .unwrap_or(now + UNSTATED_PAUSE)
}

/// Publishes one invalidation when something `changed`, and starts over. Returns whether it did.
async fn publish(changed: &mut bool) -> bool {
    if !std::mem::take(changed) {
        return false;
    }
    crate::realtime::pull_request_invalidated()
        .await
        .inspect_err(|error| tracing::warn!(%error, "pr observer could not announce a change"))
        .is_ok()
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
