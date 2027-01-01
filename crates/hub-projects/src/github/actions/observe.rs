//! The Hub's Actions observer (`ci.actions_observe`, chart `docs/flows/ci/actions-observe.mmd`, step 1.4): one
//! background worker that keeps the stored job attempts of each source current, at startup, every two minutes and
//! when asked through [`ActionsObserver::refresh`]. A head commit GitHub lists no jobs for yet is read again after
//! [`HEAD_RETRIES`] and then left to the scheduled pass.
//!
//! A pass over a source re-reads its stored active attempts (least recently read first, bounded per pass), then
//! continues recent discovery of the last 24 hours page by page. Each page's facts and the position reached are
//! committed in one transaction, so a scan cut short by its per-pass budget resumes from that page on the next pass.
//! Discovery is complete only when a final re-read of the first page shows the count and newest run it began with;
//! otherwise it starts over on the next pass. A rate limit stops the source until GitHub's time, or, when GitHub
//! named none, one minute doubling up to fifteen; refused authorization marks the source `unknown` until a later
//! pass reads it again.
//!
//! Observation only: nothing here claims capacity, starts a runner or changes a task, merge or deploy decision.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::{
    ActionsClient, Conclusion, Denial, Job, RateLimitKind, ReadError, Run, RunsPage, Source, Status,
};
use crate::db::actions::{self as store, Cursor, Discovery, Observed, Progress};
use crate::github::PAGE_SIZE;

/// The first and only source: `hardimpactdev/orbit` through its installation.
pub const ORBIT: Source = Source {
    installation_id: 164_772_419,
    repository_id: 1_486_801_149,
};

/// Time between scheduled passes.
pub const PERIOD: Duration = Duration::from_secs(300);

/// How far back recent discovery looks on startup or before a completed reconciliation.
pub const WINDOW: TimeDelta = TimeDelta::hours(24);

/// Overlap before the last completed reconciliation for incremental recent discovery.
pub const DISCOVERY_OVERLAP: TimeDelta = TimeDelta::minutes(15);

/// Minimum interval between hint-driven reads of the same head once GitHub has listed jobs for it.
pub const HEAD_COOLDOWN: TimeDelta = TimeDelta::seconds(30);

/// Pages of recent discovery before the scan reports itself incomplete.
pub const DISCOVERY_PAGES: usize = 10;

/// The first wait after a rate limit GitHub gave no time for, doubled for each such limit in a row.
const FIRST_WAIT: TimeDelta = TimeDelta::minutes(1);

/// The longest of those waits.
const LONGEST_WAIT: TimeDelta = TimeDelta::minutes(15);

/// When a head GitHub listed no jobs for is read again, counted from the read that found none. After the last, the
/// head is left to the scheduled pass.
pub const HEAD_RETRIES: [TimeDelta; 3] = [
    TimeDelta::seconds(30),
    TimeDelta::minutes(2),
    TimeDelta::minutes(10),
];

/// How much one pass reads from one source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Stored active attempts re-read per pass, least recently read first.
    pub active_attempts: usize,
    /// Attempts first seen in recent discovery whose jobs are listed per pass. A page that would pass the budget
    /// waits for the next pass, unless it is the pass's first, so every pass makes progress.
    pub new_attempts: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            active_attempts: 100,
            new_attempts: PAGE_SIZE,
        }
    }
}

/// The clock the observer stamps reads and waits with.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// What a refresh asks of a source: a full pass, and the head commits to read now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Wanted {
    full: bool,
    heads: BTreeSet<String>,
}

impl Wanted {
    fn merge(&mut self, other: Self) {
        self.full |= other.full;
        self.heads.extend(other.heads);
    }
}

/// A head commit GitHub listed no jobs for yet, and its next read.
#[derive(Debug, Clone, Copy)]
struct HeadRetry {
    /// The read that first found no jobs.
    since: DateTime<Utc>,
    /// The index in [`HEAD_RETRIES`] of the next read.
    next: usize,
    /// When that read is due; `None` while it waits for the worker.
    due: Option<DateTime<Utc>>,
}

/// The observer: its sources, its per-pass limits and the refreshes waiting for the worker.
pub struct ActionsObserver {
    sources: Vec<Source>,
    limits: Limits,
    clock: Clock,
    wake: Notify,
    pending: Mutex<BTreeMap<i64, Wanted>>,
    /// Rate limits in a row without a time from GitHub, per repository ID.
    unstated: Mutex<HashMap<i64, u32>>,
    /// Heads GitHub listed no jobs for yet, per repository ID and head SHA. In memory only, like `pending`.
    retries: Mutex<BTreeMap<(i64, String), HeadRetry>>,
    /// When a head that already had jobs may be read again from a hint. In memory only, pruned on write.
    cooldowns: Mutex<HashMap<(i64, String), DateTime<Utc>>>,
}

impl std::fmt::Debug for ActionsObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActionsObserver")
            .field("sources", &self.sources)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl Default for ActionsObserver {
    fn default() -> Self {
        Self::new(vec![ORBIT], Limits::default(), Arc::new(Utc::now))
    }
}

/// Why a pass over a source stopped early.
enum Stop {
    Read(ReadError),
    Store(laravel::Error),
}

impl From<ReadError> for Stop {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

impl From<laravel::Error> for Stop {
    fn from(error: laravel::Error) -> Self {
        Self::Store(error)
    }
}

type Step<T> = std::result::Result<T, Stop>;

impl ActionsObserver {
    pub fn new(sources: Vec<Source>, limits: Limits, clock: Clock) -> Self {
        Self {
            sources,
            limits,
            clock,
            wake: Notify::new(),
            pending: Mutex::new(BTreeMap::new()),
            unstated: Mutex::new(HashMap::new()),
            retries: Mutex::new(BTreeMap::new()),
            cooldowns: Mutex::new(HashMap::new()),
        }
    }

    /// Asks for a refresh of the source `repository_id`, and of `head_sha` on it when given. Requests coalesce per
    /// source; one that arrives during a pass makes the worker run exactly one more. A repository that is not a
    /// source, or a head that is not a full commit SHA, is ignored. Never blocks and never fails.
    pub fn refresh(&self, repository_id: i64, head_sha: Option<&str>) {
        if !self
            .sources
            .iter()
            .any(|s| s.repository_id == repository_id)
        {
            return;
        }
        let wanted = match head_sha {
            Some(sha) if sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()) => Wanted {
                full: false,
                heads: BTreeSet::from([sha.to_ascii_lowercase()]),
            },
            Some(_) => return,
            None => Wanted {
                full: true,
                heads: BTreeSet::new(),
            },
        };
        self.put_back(repository_id, wanted);
        self.wake.notify_one();
    }

    /// Whether the worker was woken since this was last asked, taking the wakeup.
    #[cfg(test)]
    pub(crate) async fn signalled(&self) -> bool {
        tokio::time::timeout(Duration::ZERO, self.wake.notified())
            .await
            .is_ok()
    }

    /// The refresh waiting for `repository_id`: whether it asks for a full pass, and its heads.
    #[cfg(test)]
    pub(crate) fn waiting(&self, repository_id: i64) -> Option<(bool, Vec<String>)> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&repository_id)
            .map(|w| (w.full, w.heads.iter().cloned().collect()))
    }

    fn put_back(&self, repository_id: i64, wanted: Wanted) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(repository_id)
            .or_default()
            .merge(wanted);
    }

    fn take(&self, repository_id: i64) -> Wanted {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&repository_id)
            .unwrap_or_default()
    }

    /// Whether a refresh of `head_sha` on `repository_id` waits for the worker.
    pub fn wants(&self, repository_id: i64, head_sha: &str) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&repository_id)
            .is_some_and(|wanted| wanted.heads.contains(head_sha))
    }

    /// When the next read of a head GitHub listed no jobs for is due.
    pub fn next_retry(&self) -> Option<DateTime<Utc>> {
        self.retries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter_map(|retry| retry.due)
            .min()
    }

    /// Queues every head retry that is due by `now` as a refresh of its head.
    fn release_due(&self, now: DateTime<Utc>) {
        let due: Vec<(i64, String)> = {
            let mut retries = self.retries.lock().unwrap_or_else(PoisonError::into_inner);
            retries
                .iter_mut()
                .filter(|(_, retry)| retry.due.is_some_and(|at| at <= now))
                .map(|(key, retry)| {
                    retry.due = None;
                    key.clone()
                })
                .collect()
        };
        for (repository_id, head) in due {
            self.put_back(
                repository_id,
                Wanted {
                    full: false,
                    heads: BTreeSet::from([head]),
                },
            );
        }
    }

    /// Takes note of a complete read of `head`: jobs found end its retries and start its hint cooldown; none found
    /// schedules the next read, or leaves the head to the scheduled pass after the last. A read while a retry is
    /// still due changes nothing.
    fn head_read(&self, repository_id: i64, head: &str, found: bool, now: DateTime<Utc>) {
        let mut retries = self.retries.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (repository_id, head.to_owned());
        if found {
            retries.remove(&key);
            drop(retries);
            let mut cooldowns = self
                .cooldowns
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            cooldowns.retain(|_, until| *until > now);
            cooldowns.insert(key, now + HEAD_COOLDOWN);
            return;
        }
        match retries.get_mut(&key) {
            None => {
                retries.insert(
                    key,
                    HeadRetry {
                        since: now,
                        next: 0,
                        due: Some(now + HEAD_RETRIES[0]),
                    },
                );
            }
            Some(retry) if retry.due.is_none() => {
                retry.next += 1;
                match HEAD_RETRIES.get(retry.next) {
                    Some(after) => retry.due = Some(retry.since + *after),
                    None => {
                        retries.remove(&key);
                    }
                }
            }
            Some(_) => {}
        }
    }

    /// A read of `wanted` that failed for good: a head retry it carried counts as used, so retries stay bounded.
    fn heads_unread(&self, repository_id: i64, wanted: &Wanted, now: DateTime<Utc>) {
        for head in &wanted.heads {
            let in_flight = self
                .retries
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&(repository_id, head.clone()))
                .is_some_and(|retry| retry.due.is_none());
            if in_flight {
                self.head_read(repository_id, head, false, now);
            }
        }
    }

    fn has_pending(&self, repository_id: i64) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_key(&repository_id)
    }

    /// The worker: a pass over every source at startup and every [`PERIOD`], and the waiting refreshes whenever one
    /// is asked for or a rate limit that held one back ends. Passes never overlap. Never returns.
    pub async fn run(&self, api: &str) {
        let mut deferred = self.reconcile(api).await;
        let mut tick = Instant::now() + PERIOD;
        loop {
            let wake_at =
                earliest(deferred, self.next_retry()).map_or(tick, |at| tick.min(self.instant(at)));
            tokio::select! {
                () = self.wake.notified() => {}
                () = tokio::time::sleep_until(wake_at) => {}
            }
            if Instant::now() >= tick {
                deferred = self.tick(api).await;
                tick = Instant::now() + PERIOD;
            } else {
                deferred = self.serve_requests(api).await;
            }
        }
    }

    fn instant(&self, at: DateTime<Utc>) -> Instant {
        Instant::now() + (at - (self.clock)()).to_std().unwrap_or_default()
    }

    /// A full pass over every source, absorbing the refreshes waiting for each. Returns when the earliest refresh a
    /// rate limit still holds back becomes due.
    pub async fn reconcile(&self, api: &str) -> Option<DateTime<Utc>> {
        self.release_due((self.clock)());
        let mut deferred = None;
        for source in &self.sources {
            let mut wanted = self.take(source.repository_id);
            wanted.full = true;
            deferred = earliest(deferred, self.pass(api, *source, wanted).await);
        }
        deferred
    }

    /// The periodic pass: [`Self::reconcile`], then removal of attempts GitHub reported `completed` over
    /// [`store::RETENTION`] ago, with their jobs. Active attempts are always kept. A failed removal is logged and
    /// retried on the next tick. Returns as [`Self::reconcile`].
    pub async fn tick(&self, api: &str) -> Option<DateTime<Utc>> {
        let deferred = self.reconcile(api).await;
        match store::sweep((self.clock)()).await {
            Ok(0) => {}
            Ok(removed) => tracing::info!(removed, "Actions observer: removed expired attempts"),
            Err(error) => tracing::warn!(%error, "Actions observer: remove expired attempts"),
        }
        deferred
    }

    /// Splits `heads` into those ready to read now and those still inside [`HEAD_COOLDOWN`], returning the
    /// earliest cooldown expiry among the deferred heads.
    fn partition_cooldown(
        &self,
        repository_id: i64,
        heads: BTreeSet<String>,
        now: DateTime<Utc>,
    ) -> (BTreeSet<String>, BTreeSet<String>, Option<DateTime<Utc>>) {
        let mut cooldowns = self
            .cooldowns
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cooldowns.retain(|_, until| *until > now);
        let mut ready = BTreeSet::new();
        let mut deferred = BTreeSet::new();
        let mut next_at = None;
        for head in heads {
            if let Some(&until) = cooldowns.get(&(repository_id, head.clone()))
                && until > now
            {
                next_at = earliest(next_at, Some(until));
                deferred.insert(head);
            } else {
                ready.insert(head);
            }
        }
        (ready, deferred, next_at)
    }

    /// Serves the waiting refreshes of every source that is not rate limited. Returns as [`Self::reconcile`].
    pub async fn serve_requests(&self, api: &str) -> Option<DateTime<Utc>> {
        let now = (self.clock)();
        self.release_due(now);
        let mut deferred = None;
        for source in &self.sources {
            if !self.has_pending(source.repository_id) {
                continue;
            }
            let mut wanted = self.take(source.repository_id);
            if !wanted.full && !wanted.heads.is_empty() {
                let (ready, held, next_at) =
                    self.partition_cooldown(source.repository_id, wanted.heads, now);
                if !held.is_empty() {
                    self.put_back(
                        source.repository_id,
                        Wanted {
                            full: false,
                            heads: held,
                        },
                    );
                    deferred = earliest(deferred, next_at);
                }
                if ready.is_empty() {
                    continue;
                }
                wanted.heads = ready;
            }
            deferred = earliest(deferred, self.pass(api, *source, wanted).await);
        }
        deferred
    }

    /// One pass over one source. Every failure ends here: it is recorded on the source or logged, never raised.
    async fn pass(&self, api: &str, source: Source, wanted: Wanted) -> Option<DateTime<Utc>> {
        let now = (self.clock)();
        let repository_id = source.repository_id;
        let stop = match self.read_source(api, source, &wanted, now).await {
            Ok(Some(retry_after)) => {
                // Held back by a rate limit stored earlier: the request waits for it.
                self.put_back(repository_id, wanted);
                return Some(retry_after);
            }
            Ok(None) => {
                self.unstated_reset(repository_id);
                return None;
            }
            Err(stop) => stop,
        };
        match stop {
            Stop::Read(ReadError::RateLimited(limit)) => {
                let retry_after = if limit.stated {
                    self.unstated_reset(repository_id);
                    limit.retry_at
                } else {
                    now + self.unstated_wait(repository_id)
                };
                let code = match limit.kind {
                    RateLimitKind::Primary => "github.rate_limited",
                    RateLimitKind::Secondary => "github.secondary_rate_limited",
                };
                if let Err(error) =
                    store::mark_rate_limited(repository_id, retry_after, code, now).await
                {
                    tracing::warn!(repository_id, %error, "Actions observer: record a rate limit");
                }
                self.put_back(repository_id, wanted);
                return Some(retry_after);
            }
            Stop::Read(ReadError::NotAuthorized(denial)) => {
                self.unstated_reset(repository_id);
                if let Err(error) =
                    store::mark_unknown(repository_id, refusal_code(denial), now).await
                {
                    tracing::warn!(repository_id, %error, "Actions observer: record a refusal");
                }
            }
            Stop::Read(error @ (ReadError::Incomplete(_) | ReadError::Unavailable)) => {
                self.unstated_reset(repository_id);
                tracing::info!(repository_id, %error, "Actions observer: read again next pass");
            }
            Stop::Store(error) => {
                tracing::warn!(repository_id, %error, "Actions observer: store observations");
            }
        }
        self.heads_unread(repository_id, &wanted, now);
        None
    }

    fn unstated_wait(&self, repository_id: i64) -> TimeDelta {
        let mut unstated = self.unstated.lock().unwrap_or_else(PoisonError::into_inner);
        let streak = unstated.entry(repository_id).or_default();
        let wait = FIRST_WAIT
            .checked_mul(1 << (*streak).min(4))
            .unwrap_or(LONGEST_WAIT)
            .min(LONGEST_WAIT);
        *streak = streak.saturating_add(1);
        wait
    }

    fn unstated_reset(&self, repository_id: i64) {
        self.unstated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&repository_id);
    }

    /// Reads one source as `wanted` asks. `Ok(Some(at))` when a stored rate limit holds it until `at`.
    async fn read_source(
        &self,
        api: &str,
        source: Source,
        wanted: &Wanted,
        now: DateTime<Utc>,
    ) -> Step<Option<DateTime<Utc>>> {
        let repository_id = source.repository_id;
        store::add_source(repository_id, source.installation_id, now).await?;
        let Some(stored) = store::source(repository_id).await? else {
            return Ok(None);
        };
        if let Some(retry_after) = stored.retry_after.filter(|at| *at > now) {
            return Ok(Some(retry_after));
        }
        let client = ActionsClient::connect(api, source).await?;
        let reader = Reader {
            client: &client,
            repository_id,
            now,
        };
        for head in &wanted.heads {
            let found = reader.head(head).await?;
            self.head_read(repository_id, head, found, now);
        }
        if wanted.full {
            let covered = reader.active(self.limits.active_attempts).await?;
            reader
                .discover(
                    stored.discovery,
                    stored.last_reconciled_at,
                    self.limits.new_attempts,
                    covered,
                )
                .await?;
        }
        Ok(None)
    }
}

fn earliest(a: Option<DateTime<Utc>>, b: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// The code `github:app:show` reports for a refused read.
fn refusal_code(denial: Denial) -> &'static str {
    match denial {
        Denial::NoApp => "github.app_missing",
        Denial::Unauthenticated => "github.unauthenticated",
        Denial::Forbidden => "github.forbidden",
        Denial::NotFound => "github.not_found",
        Denial::NotGranted => "github.not_installed",
    }
}

/// One pass's reads of one source.
struct Reader<'a> {
    client: &'a ActionsClient,
    repository_id: i64,
    now: DateTime<Utc>,
}

impl Reader<'_> {
    /// Re-reads the stored active attempts, at most `limit`, least recently read first. Whether every one was read.
    async fn active(&self, limit: usize) -> Step<bool> {
        let mut attempts = store::active_attempts(self.repository_id).await?;
        attempts.sort_by_key(|a| a.read_at);
        let covered = attempts.len() <= limit;
        for attempt in attempts.into_iter().take(limit) {
            let number = u32::try_from(attempt.run_attempt)
                .map_err(|_| laravel::Error::msg("stored run attempt out of range"))?;
            self.attempt(attempt.run_id, number).await?;
        }
        Ok(covered)
    }

    /// One known attempt: its own status, then its jobs, stored together; then a newer attempt of its run.
    async fn attempt(&self, run_id: i64, attempt: u32) -> Step<()> {
        let Some(run) = self
            .gone_on_404(run_id, self.client.attempt(run_id, attempt).await)
            .await?
        else {
            return Ok(());
        };
        let Some(jobs) = self
            .gone_on_404(run_id, self.client.jobs(run_id, attempt).await)
            .await?
        else {
            return Ok(());
        };
        self.store(
            vec![observed(&run, jobs, self.now)],
            Discovery::Unchanged,
            None,
        )
        .await?;
        // A newer attempt can only exist once this attempt has completed; checking `runs/{id}` while
        // still queued or in progress wastes a REST call on every active attempt on every tick.
        if run.status != Status::Completed {
            return Ok(());
        }
        let Some(latest) = self
            .gone_on_404(run_id, self.client.run(run_id).await)
            .await?
        else {
            return Ok(());
        };
        if latest.attempt > attempt
            && store::attempt(self.repository_id, run_id, i64::from(latest.attempt))
                .await?
                .is_none()
        {
            let jobs = self.client.jobs(run_id, latest.attempt).await?;
            self.store(
                vec![observed(&latest, jobs, self.now)],
                Discovery::Unchanged,
                None,
            )
            .await?;
        }
        Ok(())
    }

    /// A `404` for a run while the source still answers its listing means the run was deleted: its attempts are
    /// removed and `None` returned. A `404` the listing shares is the source's own refusal.
    async fn gone_on_404<T>(&self, run_id: i64, read: super::Result<T>) -> Step<Option<T>> {
        match read {
            Err(ReadError::NotAuthorized(Denial::NotFound)) => {
                self.client.recent_runs_page(self.now - WINDOW, 1).await?;
                store::remove_run(self.repository_id, run_id).await?;
                Ok(None)
            }
            read => Ok(Some(read?)),
        }
    }

    /// Every run GitHub lists for one head commit, each attempt not stored as finished with its jobs. Whether GitHub
    /// listed any job for the head.
    async fn head(&self, head_sha: &str) -> Step<bool> {
        let mut found = false;
        for run in self.client.head_runs(head_sha).await? {
            let stored = store::attempt(self.repository_id, run.id, i64::from(run.attempt)).await?;
            if stored.is_some_and(|a| a.status == store::Status::Completed) {
                found = true;
                continue;
            }
            let jobs = self.client.jobs(run.id, run.attempt).await?;
            found |= !jobs.is_empty();
            self.store(
                vec![observed(&run, jobs, self.now)],
                Discovery::Unchanged,
                None,
            )
            .await?;
        }
        Ok(found)
    }

    /// Recent discovery from `cursor`, or from its first page. Lists the jobs of each attempt not stored yet, within
    /// `budget`; commits each page with the position after it. A reconciliation is recorded only when the last page
    /// is followed by a first page that still shows the count and newest run the scan began with, and `covered`
    /// says this pass read every active attempt.
    async fn discover(
        &self,
        cursor: Option<Cursor>,
        last_reconciled_at: Option<DateTime<Utc>>,
        budget: usize,
        covered: bool,
    ) -> Step<()> {
        let full_window = self.now - WINDOW;
        let (since, mut page, mut began) = match cursor {
            Some(c) => (c.since, c.page, Some((c.total, c.newest_run))),
            None => {
                let since = last_reconciled_at
                    .map_or(full_window, |at| (at - DISCOVERY_OVERLAP).max(full_window));
                (since, 1, None)
            }
        };
        let mut used = 0usize;
        loop {
            let number = usize::try_from(page)
                .map_err(|_| laravel::Error::msg("stored discovery page out of range"))?;
            let listing = self.client.recent_runs_page(since, number).await?;
            let total = i64::try_from(listing.total)
                .map_err(|_| laravel::Error::msg("discovery count out of range"))?;
            let (began_total, newest_run) = *began.get_or_insert((total, newest(&listing)));
            if total != began_total {
                // The listing changed under the scan: start over on the next pass.
                return self.store(Vec::new(), Discovery::Done, None).await;
            }
            let mut fresh = Vec::new();
            for run in &listing.runs {
                if store::attempt(self.repository_id, run.id, i64::from(run.attempt))
                    .await?
                    .is_none()
                {
                    fresh.push(run);
                }
            }
            if used > 0 && used + fresh.len() > budget {
                // Out of budget: the position committed with the last page stands for the next pass.
                return Ok(());
            }
            used += fresh.len();
            let mut observations = Vec::with_capacity(fresh.len());
            for run in fresh {
                let jobs = self.client.jobs(run.id, run.attempt).await?;
                observations.push(observed(run, jobs, self.now));
            }
            let read = PAGE_SIZE.saturating_mul(number);
            let last = i64::try_from(read).map_or(true, |read| read >= total);
            if !last {
                let discovery = if number >= DISCOVERY_PAGES {
                    // Past the page bound before the count: incomplete, and the next pass starts over.
                    Discovery::Done
                } else {
                    Discovery::At(Cursor {
                        since,
                        page: page + 1,
                        total: began_total,
                        newest_run,
                    })
                };
                let more = discovery != Discovery::Done;
                self.store(observations, discovery, None).await?;
                if !more {
                    return Ok(());
                }
                page += 1;
                continue;
            }
            let unchanged = if number == 1 && observations.is_empty() {
                true
            } else {
                let check = self.client.recent_runs_page(since, 1).await?;
                i64::try_from(check.total) == Ok(began_total) && newest(&check) == newest_run
            };
            // Every run created since `since` was read by now.
            let reconciled = (unchanged && covered).then_some(since);
            return self.store(observations, Discovery::Done, reconciled).await;
        }
    }

    async fn store(
        &self,
        observed: Vec<Observed>,
        discovery: Discovery,
        reconciled_from: Option<DateTime<Utc>>,
    ) -> Step<()> {
        store::record(
            self.repository_id,
            &observed,
            &Progress {
                reconciled_at: reconciled_from.map(|_| self.now),
                discovered_from: reconciled_from,
                discovery,
            },
            self.now,
        )
        .await?;
        Ok(())
    }
}

/// The newest run of a first page, or 0 for an empty listing.
fn newest(page: &RunsPage) -> i64 {
    page.runs.first().map_or(0, |run| run.id)
}

/// A run attempt and its jobs as the store keeps them. Only allowlisted facts cross: no step, log or payload.
fn observed(run: &Run, jobs: Vec<Job>, now: DateTime<Utc>) -> Observed {
    let run_status = status(run.status);
    Observed {
        attempt: store::Attempt {
            repository_id: run.repository_id,
            run_id: run.id,
            run_attempt: i64::from(run.attempt),
            workflow: run
                .name
                .clone()
                .unwrap_or_else(|| run.workflow_id.to_string()),
            head_sha: run.head_sha.clone(),
            event: run.event.clone(),
            pull_request: run
                .pull_requests
                .first()
                .and_then(|n| i64::try_from(*n).ok()),
            status: run_status,
            // GitHub's run carries no completion time of its own; its last update is when it completed.
            completed_at: (run_status == store::Status::Completed).then_some(run.updated_at),
            read_at: now,
        },
        jobs: jobs
            .into_iter()
            .map(|job| store::Job {
                job_id: job.id,
                name: Some(job.name),
                labels: job.labels,
                status: status(job.status),
                created_at: job.created_at,
                started_at: job.started_at,
                completed_at: job.completed_at,
                runner_id: job.runner.as_ref().map(|r| r.id),
                runner_name: job.runner.map(|r| r.name),
                conclusion: job.conclusion.map(|c| conclusion(c).to_owned()),
                read_at: now,
            })
            .collect(),
    }
}

/// GitHub's statuses as the store orders them. Every status before a runner takes the work, and any status GitHub
/// adds later, is `queued`: never finished.
fn status(status: Status) -> store::Status {
    match status {
        Status::Completed => store::Status::Completed,
        Status::InProgress => store::Status::InProgress,
        Status::Requested
        | Status::Pending
        | Status::Waiting
        | Status::Queued
        | Status::Unknown => store::Status::Queued,
    }
}

fn conclusion(conclusion: Conclusion) -> &'static str {
    match conclusion {
        Conclusion::Success => "success",
        Conclusion::Failure => "failure",
        Conclusion::Neutral => "neutral",
        Conclusion::Cancelled => "cancelled",
        Conclusion::Skipped => "skipped",
        Conclusion::TimedOut => "timed_out",
        Conclusion::ActionRequired => "action_required",
        Conclusion::StartupFailure => "startup_failure",
        Conclusion::Stale => "stale",
        Conclusion::Unknown => "unknown",
    }
}

#[cfg(test)]
#[path = "observe_tests.rs"]
mod tests;
