//! Coalesced Hub Pull Request observer (`pull_request.observe`, chart `docs/flows/pull-request/observe.mmd`): one
//! background worker over a merged queue. A webhook hint waits for its pull request's [`HINT_WINDOW`], so a burst becomes
//! one read; the safety sync keeps its own [`PERIOD`] however many hints arrive; and a rate limit holds a Project's work
//! back until GitHub's retry time without dropping any.
//!
//! A hinted pull request is announced even when its stored row stays the same: a resolved thread or a renamed check shows
//! only in its views. The [`Change`] of its hints says which cached views are evicted before that.
//!
//! One pull request that enters or leaves a merge queue moves the others in it, which get no event of their own. A
//! webhook about a queue is therefore a reason to read that queue's pull requests again, never a source of positions.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, DurationRound, TimeDelta, Utc};
use orbit_github_pr::normalize::MergeQueue;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::{
    DetailCache, ListSyncPage, ListSyncParams, PrReadError, fetch_pr_summary,
    fetch_repository_list_page, read_token,
};
use crate::db::{
    projects,
    pull_requests::{self as store, Change, PrSource, SourceState, UpsertPullRequest},
};
use crate::github::Repository;
use crate::github::read_cache::{Permission, ReadCache};
use crate::github::token::project_repository;

/// Time between two safety syncs, which catch any silently dropped GitHub webhook delivery.
pub const PERIOD: Duration = Duration::from_secs(600);
/// The first webhook hint for a pull request opens this window. Every hint inside it shares the one read at its end.
pub const HINT_WINDOW: Duration = Duration::from_secs(5);
/// Pages of open PRs read per project during a full scan (50/page = up to 250 open PRs/project).
const OPEN_PAGES: usize = 5;
/// Pages of open PRs read at once for a merge queue whose PRs are not on the first ones. A longer list is read in steps.
const QUEUE_PAGES: usize = 20;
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
    /// Single pull requests, each with what its hints reported. A pull request without any is announced only when its row
    /// changes.
    numbers: BTreeMap<i64, Option<Reported>>,
    /// The base branches whose merge queue may have moved.
    queues: BTreeSet<String>,
    /// Those of `numbers` to read together with the merge queues.
    named: BTreeSet<i64>,
    /// The next step of the Project's [`Scan`] is due.
    scan: bool,
}

impl Work {
    fn one(number: i64) -> Self {
        Self {
            numbers: BTreeMap::from([(number, None)]),
            ..Self::default()
        }
    }

    fn merge(&mut self, other: Self) {
        self.full |= other.full;
        self.scan |= other.scan;
        self.queues.extend(other.queues);
        self.named.extend(other.named);
        for (number, reported) in other.numbers {
            self.add(number, reported);
        }
    }

    /// Adds what a merge queue read is to look at.
    fn look(&mut self, branches: impl IntoIterator<Item = String>, numbers: BTreeSet<i64>) {
        self.queues.extend(branches);
        for number in &numbers {
            self.add(*number, None);
        }
        self.named.extend(numbers);
    }

    fn add(&mut self, number: i64, reported: Option<Reported>) {
        let known = self.numbers.entry(number).or_default();
        *known = Reported::join(known.take(), reported);
    }
}

/// What webhooks reported about a pull request.
#[derive(Debug, Clone)]
struct Reported {
    /// The widest change.
    change: Change,
    /// The head that the last report to name one said the pull request has, after the number of that report.
    head: Option<(u64, String)>,
}

impl Reported {
    fn join(one: Option<Self>, other: Option<Self>) -> Option<Self> {
        match (one, other) {
            (Some(one), Some(other)) => Some(Self {
                change: one.change.max(other.change),
                head: one.head.max(other.head),
            }),
            (one, other) => one.or(other),
        }
    }
}

/// [`Work`] and when it may start.
#[derive(Debug)]
struct Queued {
    due: Instant,
    work: Work,
}

/// What a webhook names. Only the first is a pull request; the others find theirs through the stored rows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Subject {
    /// A pull request, by number.
    Pull(i64),
    /// Every pull request with this head commit.
    Head(String),
    /// The pull requests of a branch that moved away from the commit `before`.
    Push { branch: String, before: String },
}

/// One Project's view of a pull request: the Project ID and the number.
type Target = (i64, i64);

/// What webhooks reported about one [`Subject`] since its window opened.
#[derive(Debug)]
struct Hint {
    /// The end of its window.
    due: Instant,
    /// The repository as `owner/name`, for a pull request. It finds a Project that never synced, which no repository ID
    /// names yet.
    repository: String,
    /// The last report of each change, as [`Queue::reports`] numbered it.
    reports: BTreeMap<Change, u64>,
    /// As [`Reported::head`].
    head: Option<(u64, String)>,
    /// The last report that a read of each target began after.
    answered: BTreeMap<Target, u64>,
}

impl Hint {
    /// What was reported for `target` up to the report `until` and no read has answered yet.
    fn open(&self, target: Target, until: u64) -> Option<Reported> {
        let answered = self.answered.get(&target).copied().unwrap_or(0);
        let open = |report: u64| report > answered && report <= until;
        let reports = self.reports.iter().filter(|(_, report)| open(**report));
        let change = reports.map(|(change, _)| *change).max()?;
        let head = self.head.clone().filter(|(report, _)| open(*report));
        Some(Reported { change, head })
    }

    /// Marks what was reported for `target` up to the report `read` as answered, and returns it.
    fn answer(&mut self, target: Target, read: u64) -> Option<Reported> {
        let reported = self.open(target, read);
        let answered = self.answered.entry(target).or_default();
        *answered = read.max(*answered);
        reported
    }
}

/// What webhooks reported about the merge queue of one base branch since its window opened.
#[derive(Debug)]
struct QueueHint {
    /// The end of its window.
    due: Instant,
    /// As [`Hint::repository`].
    repository: String,
    /// The pull requests that the reports named.
    numbers: BTreeSet<i64>,
}

/// The merge queue facts of one Project that could not be read, until a later read succeeds.
#[derive(Debug)]
struct Owed {
    /// When to read them again.
    due: Instant,
    /// The wait after the next failure.
    delay: Duration,
    /// Queues that were not read at all.
    branches: BTreeSet<String>,
    /// Pull requests whose place GitHub did not tell. A row can still say that such a one is not queued.
    numbers: BTreeSet<i64>,
}

impl Owed {
    fn is_empty(&self) -> bool {
        self.branches.is_empty() && self.numbers.is_empty()
    }
}

/// A look through the open list for pull requests in a merge queue.
#[derive(Debug, Clone, Default)]
struct Look {
    /// The page to go on from, or the first one.
    after: Option<String>,
    /// The pull requests that no page has shown yet.
    waiting: BTreeSet<i64>,
    /// The base branches whose other pull requests are stored on the way: one may be queued without the Hub knowing it.
    branches: BTreeSet<String>,
    /// Why GitHub left pull requests out of a page, when it did.
    gap: Option<String>,
    /// The last page was read.
    ended: bool,
}

/// A [`Look`] through a list that is too long for one pass. It goes on until it found everyone or the list ended, because the
/// safety sync does not get that far. A failure only makes it wait longer.
#[derive(Debug)]
struct Scan {
    /// When its next step starts.
    due: Instant,
    /// The wait after a failure.
    delay: Duration,
    look: Look,
    /// Those that a later event was about, after it had passed them perhaps. They are looked for from the first page again.
    again: BTreeSet<i64>,
}

/// Where the pull requests of one Project are read.
#[derive(Clone, Copy)]
struct Upstream<'a> {
    api: &'a str,
    read_cache: &'a ReadCache,
    project_id: i64,
    repo: &'a Repository,
}

/// A pull request whose summary could not be read, until a later read succeeds. Its stored row can name an old head.
#[derive(Debug)]
struct Unread {
    /// When to read it again.
    due: Instant,
    /// The wait after the next failure.
    delay: Duration,
    /// What was announced without the summary.
    announced: Option<Announced>,
}

/// What was announced after the report `report`, with the views evicted that it can alter.
#[derive(Debug)]
struct Announced {
    reported: Reported,
    report: u64,
}

impl Announced {
    /// What a read that found `head` and changed the row by `stored` leaves to evict. A reader has seen the announced
    /// change, but only at the head that was known then: a head that moved since is new, whatever the row says. So a
    /// commit event that found nobody while the head was unknown is not lost: this read shows its checks too.
    fn unseen(&self, head: &str, stored: Option<Change>) -> Option<Change> {
        let moved = match &self.reported.head {
            Some((_, known)) => known != head,
            None => stored == Some(Change::Revision),
        };
        if moved {
            return Some(Change::Revision);
        }
        stored.filter(|stored| *stored > self.reported.change)
    }
}

#[derive(Debug, Default)]
struct Queue {
    full_all: bool,
    /// Refreshes a caller asked for, due at once, and work a rate limit holds back until its retry time.
    projects: BTreeMap<i64, Queued>,
    /// Webhook hints by repository ID.
    hints: BTreeMap<(i64, Subject), Hint>,
    /// How many reports the hints ever got. A read that begins now answers all of them.
    reports: u64,
    /// The ends of the rate limits that refused readers. Each is announced on its own, whatever other work runs.
    limits: BTreeMap<DateTime<Utc>, Instant>,
    /// Summaries to read again.
    unread: BTreeMap<Target, Unread>,
    /// Webhook hints about merge queues, by repository ID and base branch.
    queue_hints: BTreeMap<(i64, String), QueueHint>,
    /// Merge queue facts to read again, by Project ID.
    owed: BTreeMap<i64, Owed>,
    /// Looks through long lists, by Project ID.
    scans: BTreeMap<i64, Scan>,
}

/// The work that [`PrObserver::take_due`] took out of the queue.
#[derive(Debug, Default)]
struct Due {
    full_all: bool,
    projects: BTreeMap<i64, Work>,
    /// A rate limit that refused a reader ended.
    limit_ended: bool,
}

/// What a pass has to announce.
#[derive(Debug, Default)]
struct News {
    changed: bool,
    /// Someone waits for it: a webhook reported it, or a limit that refused a reader ended.
    awaited: bool,
}

/// Finds the [`Target`]s of hints, through the stored rows and through what webhooks said about the unread ones.
struct Targets {
    sources: Vec<PrSource>,
    /// The unread pull requests with the head that a webhook gave them. Their rows can still name an older one.
    unread: Vec<(Target, String)>,
    /// Projects by repository name.
    named: BTreeMap<String, Vec<i64>>,
}

impl Targets {
    async fn load(observer: &PrObserver) -> Self {
        let unread = observer
            .queue()
            .unread
            .iter()
            .filter_map(|(target, unread)| {
                let (_, head) = unread.announced.as_ref()?.reported.head.as_ref()?;
                Some((*target, head.clone()))
            })
            .collect();
        let sources = store::list_sources().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "pr observer could not list sources");
            Vec::new()
        });
        Self {
            sources,
            unread,
            named: BTreeMap::new(),
        }
    }

    fn tracks(&self, project_id: i64, repository_id: i64) -> bool {
        self.sources
            .iter()
            .any(|source| source.project_id == project_id && source.repository_id == repository_id)
    }

    async fn of(
        &mut self,
        repository_id: i64,
        subject: &Subject,
        repository: &str,
    ) -> BTreeSet<Target> {
        let unresolved = |error| {
            tracing::warn!(repository_id, %error, "pr observer could not resolve a head");
        };
        let mut unread = BTreeSet::new();
        let numbers = match subject {
            Subject::Pull(number) => vec![*number],
            Subject::Head(sha) => {
                unread = self.unread_at(repository_id, sha);
                store::find_numbers_by_head_sha(repository_id, sha)
                    .await
                    .map_err(unresolved)
                    .unwrap_or_default()
            }
            // Another branch at the same commit stays where it is.
            Subject::Push { branch, before } => {
                let mut open = store::open_heads(repository_id, branch)
                    .await
                    .map_err(unresolved)
                    .unwrap_or_default();
                unread = self.unread_at(repository_id, before);
                unread.retain(|(_, unread)| open.iter().any(|(number, _)| number == unread));
                open.retain(|(_, head)| head == before);
                open.into_iter().map(|(number, _)| number).collect()
            }
        };
        let projects = self.projects(repository_id, repository).await;
        projects
            .into_iter()
            .flat_map(|project_id| numbers.iter().map(move |number| (project_id, *number)))
            .chain(unread)
            .collect()
    }

    /// The Projects of a repository.
    async fn projects(&mut self, repository_id: i64, repository: &str) -> BTreeSet<i64> {
        let mut projects: BTreeSet<i64> = self
            .sources
            .iter()
            .filter(|source| source.repository_id == repository_id)
            .map(|source| source.project_id)
            .collect();
        // A Project whose first sync did not get through has no source, but its hints must outlast its pause.
        if !repository.is_empty() {
            if !self.named.contains_key(repository) {
                let ids = projects::github_app_projects(&format!("github.com/{repository}"))
                    .await
                    .unwrap_or_else(|error| {
                        tracing::warn!(repository_id, %error, "pr observer could not find a hinted Project");
                        Vec::new()
                    });
                self.named.insert(repository.to_owned(), ids);
            }
            projects.extend(&self.named[repository]);
        }
        projects
    }

    /// The unread pull requests of the repository that a webhook placed at `head`.
    fn unread_at(&self, repository_id: i64, head: &str) -> BTreeSet<Target> {
        self.unread
            .iter()
            .filter(|(target, known)| known == head && self.tracks(target.0, repository_id))
            .map(|(target, _)| *target)
            .collect()
    }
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
            .chain(self.hints.values().map(|hint| hint.due))
            .chain(self.limits.values().copied())
            .chain(self.unread.values().map(|unread| unread.due))
            .chain(self.queue_hints.values().map(|hint| hint.due))
            .chain(self.owed.values().map(|owed| owed.due))
            .chain(self.scans.values().map(|scan| scan.due))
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
            .add(project_id, Instant::now(), Work::one(number));
        self.wake.notify_one();
    }

    /// Announces a change at `retry_at`, when the rate limit that refused a reader a view ends. Nothing changed by then,
    /// so no webhook would tell that reader, and nothing is read or evicted for it.
    pub fn wake_readers(&self, retry_at: Option<DateTime<Utc>>) {
        let now = (self.clock)();
        let until = pause_end(retry_at, now);
        // Whole seconds, so repeated refusals by one limit share a notice, which never comes too early.
        let until = until
            .duration_trunc(TimeDelta::seconds(1))
            .map_or(until, |whole| {
                if whole < until {
                    whole + TimeDelta::seconds(1)
                } else {
                    whole
                }
            });
        let wait = (until - now).to_std().unwrap_or_default();
        self.queue()
            .limits
            .entry(until)
            .or_insert_with(|| Instant::now() + wait);
        self.wake.notify_one();
    }

    /// Enqueues a non-blocking webhook hint that `change` happened to one PR, by GitHub repository (numeric ID and
    /// `owner/name`) & PR number. `head` is the head commit the webhook gives the PR, if it names one.
    pub fn hint_pr(
        &self,
        repository_id: i64,
        repository: &str,
        number: i64,
        change: Change,
        head: Option<&str>,
    ) {
        let subject = Subject::Pull(number);
        self.hint(repository_id, repository, subject, change, head);
    }

    /// Enqueues a non-blocking webhook hint for the checks of a commit SHA (`check_run`, `check_suite`, `status`).
    pub fn hint_head(&self, repository_id: i64, head_sha: &str) {
        let subject = Subject::Head(head_sha.to_owned());
        self.hint(repository_id, "", subject, Change::Checks, None);
    }

    /// Enqueues a non-blocking webhook hint that a push moved `branch` from the commit `before` to `after`.
    pub fn hint_push(&self, repository_id: i64, branch: &str, before: &str, after: &str) {
        let subject = Subject::Push {
            branch: branch.to_owned(),
            before: before.to_owned(),
        };
        self.hint(repository_id, "", subject, Change::Revision, Some(after));
    }

    /// Enqueues a non-blocking webhook hint that the merge queue of the base branch `branch` may have moved, because
    /// something happened to its pull request `number`. It shares the window that a hint about that one just opened.
    pub fn hint_queue(
        &self,
        repository_id: i64,
        repository: &str,
        branch: &str,
        number: Option<i64>,
    ) {
        let mut queue = self.queue();
        let due = number
            .and_then(|number| queue.hints.get(&(repository_id, Subject::Pull(number))))
            .map_or_else(|| Instant::now() + HINT_WINDOW, |hint| hint.due);
        queue
            .queue_hints
            .entry((repository_id, branch.to_owned()))
            .or_insert_with(|| QueueHint {
                due,
                repository: repository.to_owned(),
                numbers: BTreeSet::new(),
            })
            .numbers
            .extend(number);
        drop(queue);
        self.wake.notify_one();
    }

    fn hint(
        &self,
        repository_id: i64,
        repository: &str,
        subject: Subject,
        change: Change,
        head: Option<&str>,
    ) {
        let mut queue = self.queue();
        queue.reports += 1;
        let report = queue.reports;
        let hint = queue
            .hints
            .entry((repository_id, subject))
            .or_insert_with(|| Hint {
                due: Instant::now() + HINT_WINDOW,
                repository: repository.to_owned(),
                reports: BTreeMap::new(),
                head: None,
                answered: BTreeMap::new(),
            });
        hint.reports.insert(change, report);
        if let Some(head) = head {
            hint.head = Some((report, head.to_owned()));
        }
        drop(queue);
        self.wake.notify_one();
    }

    /// The waiting webhook hints, by repository ID, each with the widest change it reported.
    #[cfg(test)]
    pub(crate) fn hinted(&self) -> Vec<(i64, Subject, Change)> {
        let queue = self.queue();
        let hints = queue.hints.iter();
        hints
            .filter_map(|((repository, subject), hint)| {
                let (change, _) = hint.reports.last_key_value()?;
                Some((*repository, subject.clone(), *change))
            })
            .collect()
    }

    /// The base branches with a waiting merge queue hint, each with the pull requests it names.
    #[cfg(test)]
    pub(crate) fn hinted_queues(&self) -> Vec<(String, Vec<i64>)> {
        let queue = self.queue();
        let hints = queue.queue_hints.iter();
        hints
            .map(|((_, branch), hint)| (branch.clone(), hint.numbers.iter().copied().collect()))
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
    /// invalidations it published: one for the hinted work, however much changed, one for each full sync that also
    /// answered hints, and one for the other full syncs together.
    ///
    /// The hinted work goes first, and hints that come due during the full syncs go between two Projects, so a long
    /// safety sync never keeps an open pull request waiting.
    pub async fn drain_once(&self, api: &str, read_cache: &ReadCache) -> usize {
        let mut published = 0usize;
        let mut news = News::default();
        let mut projects: Vec<(i64, Repository)> = Vec::new();
        let mut full: BTreeMap<i64, Work> = BTreeMap::new();
        loop {
            let now = Instant::now();
            if self.queue().next_due(now).is_some_and(|due| due <= now) {
                let mut due = self.take_due(now).await;
                news.changed |= due.limit_ended;
                news.awaited |= due.limit_ended;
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
                {
                    let known = |id: &i64| projects.iter().any(|(project, _)| project == id);
                    let mut queue = self.queue();
                    queue.scans.retain(|id, _| known(id));
                    queue.owed.retain(|id, _| known(id));
                }
                for (project_id, repo) in &projects {
                    if due.full_all {
                        full.entry(*project_id).or_default().full = true;
                    }
                    match due.projects.remove(project_id) {
                        Some(work) if work.full => {
                            full.entry(*project_id).or_default().merge(work);
                        }
                        Some(work) => {
                            self.refresh(api, read_cache, *project_id, repo, work, &mut news)
                                .await;
                        }
                        None => {}
                    }
                }
                published += usize::from(publish(&mut news).await);
                self.settle().await;
            }
            let next = projects
                .iter()
                .find_map(|(id, repo)| full.remove(id).map(|work| (*id, repo, work)));
            let Some((project_id, repo, work)) = next else {
                break;
            };
            self.refresh(api, read_cache, project_id, repo, work, &mut news)
                .await;
            if news.awaited {
                published += usize::from(publish(&mut news).await);
            }
            self.settle().await;
        }
        published + usize::from(publish(&mut news).await)
    }

    /// Takes the due work out of the queue, with webhook hints resolved to Projects and PR numbers. A hint that arrives
    /// after this opens a new window, so the last one always gets a read that starts after it.
    async fn take_due(&self, now: Instant) -> Due {
        let (mut due, hints, queue_hints) = {
            let mut queue = self.queue();
            let mut due = Due {
                full_all: std::mem::take(&mut queue.full_all),
                projects: queue
                    .projects
                    .extract_if(.., |_, queued| queued.due <= now)
                    .map(|(project_id, queued)| (project_id, queued.work))
                    .collect(),
                limit_ended: queue.limits.extract_if(.., |_, at| *at <= now).count() > 0,
            };
            // By the last retry the safety sync has had its turn.
            queue
                .unread
                .retain(|_, unread| unread.due > now || unread.delay < PERIOD);
            for ((project_id, number), unread) in &mut queue.unread {
                if unread.due <= now {
                    unread.delay *= 2;
                    unread.due = now + unread.delay;
                    let work = due.projects.entry(*project_id).or_default();
                    work.add(*number, None);
                }
            }
            for (project_id, scan) in &mut queue.scans {
                if scan.due <= now {
                    scan.due = now + scan.delay;
                    scan.delay = PERIOD.min(scan.delay * 2);
                    due.projects.entry(*project_id).or_default().scan = true;
                }
            }
            queue.owed.retain(|_, owed| !owed.is_empty());
            for (project_id, owed) in &mut queue.owed {
                if owed.due <= now {
                    owed.delay = PERIOD.min(owed.delay * 2);
                    owed.due = now + owed.delay;
                    // What fails again comes back, with the longer wait.
                    let work = due.projects.entry(*project_id).or_default();
                    work.look(
                        std::mem::take(&mut owed.branches),
                        std::mem::take(&mut owed.numbers),
                    );
                }
            }
            let hints: Vec<_> = queue
                .hints
                .extract_if(.., |_, hint| hint.due <= now)
                .collect();
            let queue_hints: Vec<_> = queue
                .queue_hints
                .extract_if(.., |_, hint| hint.due <= now)
                .collect();
            (due, hints, queue_hints)
        };
        if hints.is_empty() && queue_hints.is_empty() {
            return due;
        }
        let mut targets = Targets::load(self).await;
        for ((repository_id, branch), hint) in queue_hints {
            for project_id in targets.projects(repository_id, &hint.repository).await {
                let work = due.projects.entry(project_id).or_default();
                work.look([branch.clone()], hint.numbers.clone());
            }
        }
        for (key, mut hint) in hints {
            let about = targets.of(key.0, &key.1, &hint.repository).await;
            let last = hint.reports.values().copied().max().unwrap_or(0);
            for target in &about {
                if let Some(reported) = hint.answer(*target, last) {
                    let work = due.projects.entry(target.0).or_default();
                    work.add(target.1, Some(reported));
                }
            }
        }
        due
    }

    /// The number of the last report. A read that begins now answers the reports up to it.
    fn reported(&self) -> u64 {
        self.queue().reports
    }

    /// Marks the waiting hints that a read of `item` answered: those about it, by its number or by the head that the read
    /// found, up to the report `read` that the read began after. Returns what they reported after `announced`. A push names
    /// only the head it left, so finding that head again answers nothing.
    fn answer(&self, item: &UpsertPullRequest, announced: u64, read: u64) -> Option<Reported> {
        let target = (item.project_id, item.number);
        let mut reported = None;
        for ((repository_id, subject), hint) in &mut self.queue().hints {
            let about = match subject {
                Subject::Pull(number) => *number == item.number,
                Subject::Head(sha) => *sha == item.head_sha,
                Subject::Push { .. } => false,
            };
            if about && *repository_id == item.repository_id {
                hint.answer(target, announced);
                reported = Reported::join(reported, hint.answer(target, read));
            }
        }
        reported
    }

    /// Remembers that the read of `target` that began after the report `read` failed, and that `reported` is announced
    /// without it.
    fn retry(&self, target: Target, reported: Option<Reported>, read: u64) {
        let mut queue = self.queue();
        let unread = queue.unread.entry(target).or_insert_with(|| Unread {
            due: Instant::now(),
            delay: HINT_WINDOW,
            announced: None,
        });
        unread.due = Instant::now() + unread.delay;
        if reported.is_some() {
            let known = unread.announced.take().map(|known| known.reported);
            unread.announced = Reported::join(known, reported).map(|reported| Announced {
                reported,
                report: read,
            });
        }
    }

    /// [`Self::answer`] for a read of `target` that failed. It found no head, so the stored row and [`Self::retry`] say
    /// which hints are about the pull request, a push to its branch included. The eviction that follows serves all of them.
    async fn answer_failed(&self, target: Target, read: u64) -> Option<Reported> {
        let waiting = self.waiting(|hint| hint.open(target, read).is_some());
        if waiting.is_empty() {
            return None;
        }
        let mut targets = Targets::load(self).await;
        let mut reported = None;
        for (key, repository) in waiting {
            if targets
                .of(key.0, &key.1, &repository)
                .await
                .contains(&target)
                && let Some(hint) = self.queue().hints.get_mut(&key)
            {
                reported = Reported::join(reported, hint.answer(target, read));
            }
        }
        reported
    }

    /// The subjects with a hint that `wanted` picks, each with its repository's name.
    fn waiting(&self, wanted: impl Fn(&Hint) -> bool) -> BTreeMap<(i64, Subject), String> {
        let queue = self.queue();
        let hints = queue.hints.iter();
        hints
            .filter(|(_, hint)| wanted(hint))
            .map(|(key, hint)| (key.clone(), hint.repository.clone()))
            .collect()
    }

    /// Drops the waiting hints that reads have answered for every pull request they are about, so the next report opens
    /// a window of its own.
    async fn settle(&self) {
        let answered = self.waiting(|hint| !hint.answered.is_empty());
        if answered.is_empty() {
            return;
        }
        let mut targets = Targets::load(self).await;
        for (key, repository) in answered {
            let about = targets.of(key.0, &key.1, &repository).await;
            let mut queue = self.queue();
            if queue.hints.get(&key).is_some_and(|hint| {
                about
                    .iter()
                    .all(|target| hint.open(*target, u64::MAX).is_none())
            }) {
                queue.hints.remove(&key);
            }
        }
    }

    /// Reads one Project's `work`, or holds it back while a rate limit pauses the Project. The cached views of a pull
    /// request in the `news` are gone by then, so whoever hears of it reads it again.
    async fn refresh(
        &self,
        api: &str,
        read_cache: &ReadCache,
        project_id: i64,
        repo: &Repository,
        mut work: Work,
        news: &mut News,
    ) {
        let now = (self.clock)();
        if let Some(until) = self.paused_until(project_id, now).await {
            self.hold(project_id, until, work);
            return;
        }
        let to = Upstream {
            api,
            read_cache,
            project_id,
            repo,
        };
        work.full |= work.numbers.len() > DIRTY_PROMOTE_THRESHOLD;
        if work.full {
            let synced = self
                .sync_project_full(api, read_cache, project_id, repo, &mut work, news)
                .await;
            if let Err(error) = synced {
                self.list_failed(to, &error, news).await;
                if matches!(error, PrReadError::MergeQueue(_)) {
                    withheld(project_id).await;
                }
                if self.stopped(to, &error, &mut work, news).await {
                    return;
                }
            }
            // Only what the full sync did not read is left, such as an older closed pull request.
            work.full = false;
        }
        if !work.queues.is_empty() || !work.named.is_empty() {
            let read = self.sync_queues(to, &mut work, news).await;
            if let Err(error) = read {
                self.list_failed(to, &error, news).await;
                if self.stopped(to, &error, &mut work, news).await {
                    return;
                }
                let named = std::mem::take(&mut work.named);
                self.defer(project_id, &named, &mut work, news);
                self.owe(project_id, &work.queues, &named);
            }
            work.queues.clear();
        }
        if work.scan
            && let Err(error) = self.resume(to, &mut work, news).await
        {
            self.list_failed(to, &error, news).await;
            if self.stopped(to, &error, &mut work, news).await {
                return;
            }
        }
        while let Some((&number, hinted)) = work.numbers.first_key_value() {
            let hinted = hinted.clone();
            let now = (self.clock)();
            let read = self.reported();
            match fetch_pr_summary(read_cache, api, project_id, repo, number, now).await {
                Ok((item, installation_id)) => {
                    let source = PrSource {
                        project_id,
                        installation_id,
                        repository_id: item.repository_id,
                        repository: item.repository.clone(),
                        state: SourceState::Current,
                        retry_after: None,
                        last_reconciled_at: None,
                        degraded_reason: None,
                        updated_at: now,
                    };
                    let _ = store::upsert_source(&source, &repo.identity()).await;
                    self.store(&item, hinted, read, news).await;
                }
                Err(error) => {
                    if self.stopped(to, &error, &mut work, news).await {
                        return;
                    }
                    if let PrReadError::MergeQueue(reason) = &error {
                        self.unread(project_id, number, reason, news).await;
                    }
                    // The hints stand without the summary, which is read again for the row and its head. A head they
                    // name can lead to more hints, such as the checks of that head.
                    let target = (project_id, number);
                    let mut hinted = hinted;
                    self.retry(target, hinted.clone(), read);
                    while let Some(more) = self.answer_failed(target, read).await {
                        self.retry(target, Some(more.clone()), read);
                        hinted = Reported::join(hinted, Some(more));
                    }
                    let change = hinted.as_ref().map(|hinted| hinted.change);
                    if matches!(
                        error,
                        PrReadError::Unavailable(_) | PrReadError::MergeQueue(_)
                    ) {
                        self.retry(target, hinted, read);
                    } else {
                        self.queue().unread.remove(&target);
                    }
                    self.evict(project_id, number, change, news);
                    news.awaited |= change.is_some();
                }
            }
            work.numbers.remove(&number);
        }
        // With nothing left to read again, the next failure starts with the short wait.
        self.queue()
            .owed
            .retain(|project, owed| *project != project_id || !owed.is_empty());
    }

    /// Reads the merge queues of `work` again for the pull requests that webhooks named and those last read in such a queue,
    /// whose place a change to another one moves. They come from the open list, not one by one, with every other pull request
    /// of those base branches. What was read is taken out of `work`. Those that a [`Scan`] under way still looks for are left
    /// to it, and out of `work` too: it reads them later than now, and together.
    async fn sync_queues(
        &self,
        to: Upstream<'_>,
        work: &mut Work,
        news: &mut News,
    ) -> Result<(), PrReadError> {
        let project_id = to.project_id;
        let mut waiting = work.named.clone();
        for branch in &work.queues {
            let queued = store::queued_numbers(project_id, Some(branch)).await;
            waiting.extend(queued.map_err(|error| unlisted(project_id, &error))?);
        }
        let mut pending = BTreeSet::new();
        if let Some(scan) = self.queue().scans.get_mut(&project_id) {
            pending.extend(waiting.extract_if(.., |number| {
                scan.look.waiting.contains(number) || scan.again.contains(number)
            }));
            if !pending.is_empty() {
                // After failures its next step can be far away, and this event is a reason to try before.
                scan.due = scan.due.min(Instant::now() + HINT_WINDOW);
            }
        }
        work.named.retain(|number| !pending.contains(number));
        self.defer(project_id, &pending, work, news);
        let mut look = Look {
            waiting,
            branches: work.queues.clone(),
            ..Look::default()
        };
        self.look(to, &mut look, work, news).await?;
        self.conclude(project_id, look, work, news).await;
        Ok(())
    }

    /// Goes on with the Project's [`Scan`] where its last step ended.
    async fn resume(
        &self,
        to: Upstream<'_>,
        work: &mut Work,
        news: &mut News,
    ) -> Result<(), PrReadError> {
        let project_id = to.project_id;
        let look = self.queue().scans.get(&project_id).map(|s| s.look.clone());
        let Some(mut look) = look else {
            return Ok(());
        };
        let read = self.look(to, &mut look, work, news).await;
        if read.is_err() {
            // It keeps the pages it got through, and its longer wait.
            if let Some(scan) = self.queue().scans.get_mut(&project_id) {
                // A cursor that GitHub never takes again must not hold it up for good.
                if scan.delay >= PERIOD {
                    look.after = None;
                }
                scan.look = look;
            }
            return read;
        }
        let again = self.queue().scans.remove(&project_id).map(|s| s.again);
        self.conclude(project_id, look, work, news).await;
        self.scan(
            project_id,
            Look {
                waiting: again.unwrap_or_default(),
                ..Look::default()
            },
        );
        Ok(())
    }

    /// Reads up to [`QUEUE_PAGES`] pages of the open list from where `look` is, until at most one of those it waits for is left.
    async fn look(
        &self,
        to: Upstream<'_>,
        look: &mut Look,
        work: &mut Work,
        news: &mut News,
    ) -> Result<(), PrReadError> {
        let project_id = to.project_id;
        let mut wanted = look.waiting.clone();
        let unread = store::queue_unread_numbers(project_id).await;
        wanted.extend(unread.map_err(|error| unlisted(project_id, &error))?);
        let now = (self.clock)();
        for _ in 0..QUEUE_PAGES {
            if look.waiting.len() <= 1 {
                break;
            }
            let read = self.reported();
            let params = ListSyncParams {
                project_id,
                states: &["OPEN"],
                first: 50,
                after: look.after.as_deref(),
                now,
            };
            let mut page =
                fetch_repository_list_page(to.read_cache, to.api, to.repo, params).await?;
            let _ =
                store::upsert_source(&source(project_id, &page, None, now), &to.repo.identity())
                    .await;
            let mut failed = BTreeSet::new();
            for item in &page.items {
                look.waiting.remove(&item.number);
                work.named.remove(&item.number);
                if !work.numbers.contains_key(&item.number)
                    && !wanted.contains(&item.number)
                    && !look.branches.contains(&item.base_branch)
                {
                    continue;
                }
                let hinted = work.numbers.remove(&item.number).flatten();
                self.store(item, hinted, read, news).await;
                if item.queue_error.is_some() && !page.queue_refused {
                    failed.insert(item.number);
                }
            }
            // At once, because a later page can fail.
            self.owe(project_id, &BTreeSet::new(), &failed);
            look.gap = look.gap.take().or(page.gap.take());
            look.after = page.next_cursor.take();
            if look.after.is_none() {
                look.ended = true;
                break;
            }
        }
        Ok(())
    }

    /// Decides about those that `look` still waits for. A single one is left to its own read, and so is each that a look at
    /// every open pull request did not find: it is no longer open. When GitHub left some out, the rest wait for the next try
    /// together. When the list goes on, a [`Scan`] does too.
    async fn conclude(&self, project_id: i64, look: Look, work: &mut Work, news: &mut News) {
        if look.gap.is_some() || look.ended {
            self.gap(project_id, look.gap.as_deref(), None, news).await;
        }
        if look.waiting.len() <= 1 || (look.ended && look.gap.is_none()) {
            for number in look.waiting {
                work.add(number, None);
            }
            return;
        }
        self.defer(project_id, &look.waiting, work, news);
        if !look.ended {
            self.scan(project_id, look);
            return;
        }
        for number in &look.waiting {
            let reason = look.gap.as_deref().unwrap_or_default();
            self.unread(project_id, *number, reason, news).await;
        }
        self.owe(project_id, &BTreeSet::new(), &look.waiting);
    }

    /// Has the Project's [`Scan`] look for what `look` waits for. One under way takes them when it is through, so events that
    /// keep coming never send it back to the first page.
    fn scan(&self, project_id: i64, look: Look) {
        if look.waiting.is_empty() {
            return;
        }
        let mut queue = self.queue();
        if let Some(scan) = queue.scans.get_mut(&project_id) {
            scan.again.extend(look.waiting);
            return;
        }
        let scan = Scan {
            due: Instant::now() + HINT_WINDOW,
            delay: HINT_WINDOW,
            look,
            again: BTreeSet::new(),
        };
        queue.scans.insert(project_id, scan);
    }

    /// Announces what was reported for `numbers` without a read, and takes them out of `work`. A pull request with new
    /// commits stays in it: only its own read finds a head that later events are about.
    fn defer(&self, project_id: i64, numbers: &BTreeSet<i64>, work: &mut Work, news: &mut News) {
        for number in numbers {
            let hinted = work.numbers.get(number).cloned().flatten();
            let change = hinted.map(|hinted| hinted.change);
            if change == Some(Change::Revision) {
                continue;
            }
            work.numbers.remove(number);
            self.evict(project_id, *number, change, news);
            news.awaited |= change.is_some();
        }
    }

    /// Reads the merge queues of `branches` and the pull requests `numbers` again later, ever less often, but never more
    /// than [`PERIOD`] apart: the safety sync does not see the end of a long list.
    fn owe(&self, project_id: i64, branches: &BTreeSet<String>, numbers: &BTreeSet<i64>) {
        if branches.is_empty() && numbers.is_empty() {
            return;
        }
        let mut queue = self.queue();
        let owed = queue.owed.entry(project_id).or_insert_with(|| Owed {
            due: Instant::now(),
            delay: HINT_WINDOW,
            branches: BTreeSet::new(),
            numbers: BTreeSet::new(),
        });
        owed.due = Instant::now() + owed.delay;
        owed.branches.extend(branches.iter().cloned());
        owed.numbers.extend(numbers);
    }

    /// Records for the list that GitHub refused all of it because of the merge queue, which no page and so no row can tell. A
    /// Project that never got a page has no source yet, so this makes one: without a repository ID, which the first page sets.
    async fn list_failed(&self, to: Upstream<'_>, error: &PrReadError, news: &mut News) {
        let PrReadError::MergeQueue(reason) = error else {
            return;
        };
        let now = (self.clock)();
        let sources = store::list_sources().await.unwrap_or_default();
        if !sources.iter().any(|s| s.project_id == to.project_id)
            && let Ok((_, installation_id, _)) =
                read_token(to.read_cache, to.api, to.repo, Permission::PullRequests).await
        {
            let source = PrSource {
                project_id: to.project_id,
                installation_id,
                repository_id: 0,
                repository: format!("{}/{}", to.repo.owner, to.repo.name),
                state: SourceState::Current,
                retry_after: None,
                last_reconciled_at: None,
                degraded_reason: None,
                updated_at: now,
            };
            let _ = store::upsert_source(&source, &to.repo.identity()).await;
        }
        self.gap(to.project_id, Some(reason), Some(now), news).await;
    }

    /// Records for the list why GitHub left pull requests out of an answer, or that it did not. `refused_at` is the time of a
    /// list that it refused as a whole.
    async fn gap(
        &self,
        project_id: i64,
        reason: Option<&str>,
        refused_at: Option<DateTime<Utc>>,
        news: &mut News,
    ) {
        match store::set_merge_queue_error(project_id, reason, refused_at).await {
            Ok(changed) => news.changed |= changed,
            Err(error) => {
                tracing::warn!(project_id, %error, "pr observer could not record a merge queue read");
            }
        }
    }

    /// Records for the list and the lookup why the merge queue facts of a pull request could not be read. Without its row
    /// the Project's source says so, and a Project that has none yet gets one with its first full sync.
    async fn unread(&self, project_id: i64, number: i64, reason: &str, news: &mut News) {
        let known = store::queue_error(project_id, number).await.ok().flatten();
        match store::mark_queue_unread(project_id, number, reason).await {
            Ok(true) => news.changed |= known.as_deref() != Some(reason),
            Ok(false) => {
                let sources = store::list_sources().await.unwrap_or_default();
                if sources.iter().any(|source| source.project_id == project_id) {
                    self.gap(project_id, Some(reason), None, news).await;
                } else {
                    let work = Work {
                        full: true,
                        ..Work::default()
                    };
                    self.queue().add(project_id, Instant::now(), work);
                }
            }
            Err(error) => {
                tracing::warn!(project_id, number, %error, "pr observer could not record a merge queue read");
            }
        }
    }

    /// Stores one read of a pull request that `hinted` was reported for, and that began after the report `read`.
    async fn store(
        &self,
        item: &UpsertPullRequest,
        hinted: Option<Reported>,
        read: u64,
        news: &mut News,
    ) {
        let target = (item.project_id, item.number);
        // A failure that was announced hides a later change as wide as that. Readers may have seen the place in the merge
        // queue since then, so a new one is evicted all the same.
        let retried = self.queue().unread.contains_key(&target);
        let moved = retried
            && item.queue != MergeQueue::Missing
            && store::queue_place(item.project_id, item.number)
                .await
                .is_ok_and(|place| place != (item.queue.is_queued(), item.queue.position()));
        let (stored, announced) = match store::upsert_pr(item).await {
            Ok(stored) => {
                let unread = self.queue().unread.remove(&target);
                (stored, unread.and_then(|unread| unread.announced))
            }
            Err(error) => {
                tracing::warn!(project_id = item.project_id, number = item.number, %error, "pr observer could not store a pull request");
                (None, None)
            }
        };
        let report = announced.as_ref().map_or(0, |known| known.report);
        let hinted = Reported::join(hinted, self.answer(item, report, read));
        let hinted = hinted.map(|hinted| hinted.change);
        // The row may only catch up with what its readers saw: then the list hears of it, and their views stay warm.
        let change = match &announced {
            Some(known) => known.unseen(&item.head_sha, stored),
            None => stored,
        };
        news.changed |= stored.is_some();
        self.evict(item.project_id, item.number, change.max(hinted), news);
        if moved {
            self.evict(item.project_id, item.number, Some(Change::Checks), news);
        }
        news.awaited |= hinted.is_some();
    }

    /// Evicts the cached views that `change` can alter, and adds it to the `news`.
    fn evict(&self, project_id: i64, number: i64, change: Option<Change>, news: &mut News) {
        if let Some(change) = change {
            self.detail_cache
                .invalidate_change(project_id, number, change);
            news.changed = true;
        }
    }

    /// Reacts to a failed read. True when the Project's remaining work must stop: GitHub confirmed that access is gone,
    /// which purges its rows, or a rate limit pauses it, which holds the work back. Any other failure leaves the rows to
    /// the next read.
    async fn stopped(
        &self,
        to: Upstream<'_>,
        error: &PrReadError,
        work: &mut Work,
        news: &mut News,
    ) -> bool {
        let (project_id, identity) = (to.project_id, to.repo.identity());
        match error {
            PrReadError::NotAuthorized(reason) => {
                tracing::warn!(
                    project_id,
                    reason,
                    "pr observer lost authorization; purging project projection"
                );
                self.detail_cache.invalidate_project(project_id);
                {
                    let mut queue = self.queue();
                    queue.unread.retain(|target, _| target.0 != project_id);
                    queue.owed.remove(&project_id);
                    queue.scans.remove(&project_id);
                }
                if store::refused(project_id, &identity)
                    .await
                    .is_ok_and(|n| n > 0)
                {
                    news.changed = true;
                }
                true
            }
            PrReadError::RateLimited(retry_at) => {
                let now = (self.clock)();
                let until = pause_end(*retry_at, now);
                tracing::warn!(project_id, %until, "pr observer paused by a GitHub rate limit");
                self.pauses().insert(project_id, until);
                if let Err(error) =
                    store::mark_rate_limited(project_id, &identity, until, now).await
                {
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

    /// Reads every open and the recent closed pull requests of one Project, and takes those it read out of `work`, its merge
    /// queues included. It is a complete read only when GitHub left nothing out of any list.
    async fn sync_project_full(
        &self,
        api: &str,
        read_cache: &ReadCache,
        project_id: i64,
        repo: &Repository,
        work: &mut Work,
        news: &mut News,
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

        let identity = repo.identity();
        let mut scanned = false;
        let mut left_out = false;
        let mut deeper = None;
        let mut gap = None;
        let mut failed = BTreeSet::new();
        let mut read = self.reported();
        let mut open = page(&["OPEN"], 50, None).await?;
        for number in 1.. {
            let _ = store::upsert_source(&source(project_id, &open, None, now), &identity).await;
            for item in &open.items {
                seen.insert(item.number);
                self.store(item, hinted(item.number), read, news).await;
                if item.queue_error.is_some() && !open.queue_refused {
                    failed.insert(item.number);
                }
            }
            self.owe(project_id, &BTreeSet::new(), &failed);
            gap = gap.or(open.gap.take());
            // At once, because a later page can fail.
            if open.left_out {
                left_out = true;
                withheld(project_id).await;
            }
            let Some(after) = open.next_cursor.take() else {
                scanned = true;
                break;
            };
            if number == OPEN_PAGES {
                deeper = Some(after);
                break;
            }
            read = self.reported();
            open = page(&["OPEN"], 50, Some(&after)).await?;
        }

        self.gap(project_id, gap.as_deref(), None, news).await;
        // A pull request that GitHub left out is not one that disappeared.
        if let Some(reason) = gap.as_deref().filter(|_| scanned) {
            let stored = store::open_numbers(project_id, open.repository_id).await;
            for number in stored.unwrap_or_default() {
                if !seen.contains(&number) {
                    self.unread(project_id, number, reason, news).await;
                    failed.insert(number);
                }
            }
        }
        self.owe(project_id, &BTreeSet::new(), &failed);
        // Members of a merge queue that are too deep in the list for this sync have a scan of their own.
        if !scanned {
            let queued = store::queued_numbers(project_id, None).await;
            let mut waiting: BTreeSet<i64> = queued.unwrap_or_default().into_iter().collect();
            waiting.extend(
                store::queue_unread_numbers(project_id)
                    .await
                    .unwrap_or_default(),
            );
            waiting.retain(|number| !seen.contains(number));
            let known = self.queue().scans.contains_key(&project_id);
            if !known {
                self.scan(
                    project_id,
                    Look {
                        after: deeper,
                        waiting,
                        gap: gap.clone(),
                        ..Look::default()
                    },
                );
            }
        }
        let open_complete = scanned && gap.is_none();

        // Also pull recent closed/merged PRs (top 30) so Merged/Closed filters work immediately.
        let read = self.reported();
        let closed = page(&["CLOSED", "MERGED"], RECENT_CLOSED_LIMIT, None).await?;
        for item in &closed.items {
            seen.insert(item.number);
            self.store(item, hinted(item.number), read, news).await;
        }
        if closed.left_out {
            left_out = true;
            withheld(project_id).await;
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
                let read = self.reported();
                match fetch_pr_summary(read_cache, api, project_id, repo, number, now).await {
                    Ok((fresh, _)) => {
                        self.store(&fresh, hinted(number), read, news).await;
                    }
                    Err(error @ (PrReadError::NotAuthorized(_) | PrReadError::RateLimited(_))) => {
                        return Err(error);
                    }
                    Err(error) => {
                        tracing::debug!(project_id, number, ?error, "pr reconcile read failed");
                        if let PrReadError::MergeQueue(reason) = error {
                            self.unread(project_id, number, &reason, news).await;
                        }
                    }
                }
            }
            let complete = (!left_out).then_some(now);
            let source = source(project_id, &closed, complete, now);
            let _ = store::upsert_source(&source, &identity).await;
        }
        if open_complete {
            work.queues.clear();
            work.named.clear();
        }
        Ok(())
    }
}

/// Records that a full sync was not complete, because GitHub kept something from it.
async fn withheld(project_id: i64) {
    if let Err(error) = store::mark_withheld(project_id).await {
        tracing::warn!(project_id, %error, "pr observer could not record an incomplete sync");
    }
}

fn unlisted(project_id: i64, error: &laravel::Error) -> PrReadError {
    tracing::warn!(project_id, %error, "pr observer could not list a merge queue");
    PrReadError::Unavailable("The stored merge queue could not be read.".into())
}

/// When a pause ends that GitHub asked for until `retry_at`.
fn pause_end(retry_at: Option<DateTime<Utc>>, now: DateTime<Utc>) -> DateTime<Utc> {
    retry_at
        .filter(|at| *at > now)
        .unwrap_or(now + UNSTATED_PAUSE)
}

/// Publishes one invalidation when there is `news`, and starts over. Returns whether it did.
async fn publish(news: &mut News) -> bool {
    if !std::mem::take(news).changed {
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
