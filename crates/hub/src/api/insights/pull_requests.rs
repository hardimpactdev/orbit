//! How pull requests get through over time (`GET /api/v1/insights/pull-requests`).
//!
//! The pull requests are the Hub's own records, so it counts them itself, from the rows that `pull-request:list` shows. No node and
//! no GitHub is asked. What nobody can know is a gap with its reason: all that happened before a repository was connected, and what
//! GitHub kept from the Hub since the last complete read.

use std::{collections::BTreeSet, ops::Range};

use axum::{
    Extension, Json,
    extract::{Query as Parameters, rejection::QueryRejection},
    http::StatusCode,
};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::container::Inject;
use orbit_extension::{
    Host,
    dashboard::{
        Change, Compared, Count, Metric, Period, Reason, Series, Window, nearest_rank,
        runs::MAX_LISTED,
    },
    insights::{ConnectedRepository, Gap, PullRequestWaits, PullRequestWaitsSource, Reference},
};
use orbit_hub_projects::github::pull_requests::observe;
use serde::{Deserialize, Serialize};

use super::{
    Availability, Frame, SeriesView, SourceState, in_time, runs::Body, unanswered, whole_second,
};
use crate::{
    AppState,
    access::{self, Caller},
    api::{ApiError, ApiResult},
    db::{
        projects,
        pull_requests::{
            self as store,
            over_time::{self, Connected, Happened, History, Reading},
        },
    },
};

/// How old the last complete read of a repository may be. A sync reads each that often, so then several have failed.
const FRESH: TimeDelta = TimeDelta::seconds(3 * observe::PERIOD.as_secs().cast_signed());

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ask {
    period: Period,
    /// The slug or the ID of a Project, as the list takes it.
    project: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct PullRequests {
    #[serde(flatten)]
    frame: Frame,
    /// The Project that all of it is narrowed to.
    project: Option<Reference>,
    sources: Sources,
    series: Vec<SeriesView>,
    projects: ProjectsView,
    /// `None` when the caller reaches no connected repository.
    task_medians: Option<TaskMedians>,
}

#[derive(Debug, Serialize)]
struct Sources {
    github: SourceState,
    tasks: SourceState,
}

/// The Projects with a connected repository, those with most merges first.
#[derive(Debug, Serialize)]
struct ProjectsView {
    found: Vec<ProjectView>,
    more: bool,
}

#[derive(Debug, Serialize)]
struct ProjectView {
    #[serde(rename = "ref")]
    reference: Reference,
    name: String,
    slug: String,
    /// As `owner/name`.
    repository: String,
    /// The list of its pull requests. `None` without Hub access, which that needs.
    path: Option<String>,
    /// How its repository is read.
    github: SourceState,
    merged: Compared,
    opened: Compared,
    /// Where each window ends.
    open: Compared,
}

/// Where the time of the merged pull requests went that tasks published.
#[derive(Debug, Serialize)]
struct TaskMedians {
    pr_review_wait_ms: Compared,
    pr_ready_to_enqueue_ms: Compared,
    pr_queue_wait_ms: Compared,
}

pub(super) async fn show(
    state: Inject<AppState>,
    host: Inject<dyn Host>,
    Extension(caller): Extension<Caller>,
    ask: Result<Parameters<Ask>, QueryRejection>,
) -> ApiResult<Json<Body<PullRequests>>> {
    let Parameters(ask) =
        ask.map_err(|_| ApiError::validation("period", "period must be 24h, 7d or 30d"))?;
    let (fleet, mut reached) = access::reached_projects(&state, &caller).await?;
    let mut project = None;
    if let Some(named) = &ask.project {
        // Only among those that the caller reaches: another one answers as one that does not exist, and hides none of these.
        let id = projects::named(named, &reached).await?;
        let missing = || ApiError::new(StatusCode::NOT_FOUND, "not_found", "No such Project.");
        let id = id.ok_or_else(missing)?;
        project = Some(Reference::Project(id));
        reached = vec![id];
    }
    let data = read(&*host, fleet, &reached, ask.period, Utc::now()).await?;
    Ok(Json(Body {
        data: PullRequests { project, ..data },
    }))
}

/// What happened to the pull requests of the Projects `reached` up to `now`, in whole seconds.
async fn read(
    host: &dyn Host,
    fleet: bool,
    reached: &[i64],
    period: Period,
    now: DateTime<Utc>,
) -> ApiResult<PullRequests> {
    let end = whole_second(now);
    let connected = over_time::connected(reached).await?;
    let mut histories = over_time::history(reached, period, end).await?;
    let clock = Clock::new(period, end);
    let repositories: Vec<_> = connected
        .into_iter()
        .map(|one| {
            let history = histories.remove(&one.project_id).unwrap_or_default();
            Repository::new(one, &history, clock)
        })
        .collect();
    let (tasks, task_medians) = task_medians(host, &repositories, clock).await?;
    Ok(PullRequests {
        frame: Frame::new(period, fleet, end),
        project: None,
        sources: Sources {
            github: github(&repositories),
            tasks,
        },
        series: series(&repositories, clock),
        projects: ProjectsView::new(&repositories, clock, fleet),
        task_medians,
    })
}

/// The two windows of an answer.
#[derive(Debug, Clone, Copy)]
struct Clock {
    period: Period,
    end: DateTime<Utc>,
    previous: Window,
    current: Window,
}

impl Clock {
    fn new(period: Period, end: DateTime<Utc>) -> Self {
        Self {
            period,
            end,
            previous: period.previous(end),
            current: period.current(end),
        }
    }

    /// How many buckets both windows have.
    fn buckets(self) -> usize {
        2 * self.period.buckets().unsigned_abs() as usize
    }

    /// The places of the buckets that `window` is made of.
    fn places(self, window: Window) -> Range<usize> {
        let step = self.period.bucket().num_seconds();
        let place = |at: DateTime<Utc>| (at - self.previous.start).num_seconds();
        let first = place(window.start) / step;
        let last = (place(window.end) + step - 1) / step;
        usize::try_from(first).unwrap_or(0)..usize::try_from(last).unwrap_or(0)
    }

    /// What `count` finds in both windows.
    fn compare(self, count: impl Fn(Window) -> Count) -> Compared {
        let (previous, current) = (count(self.previous), count(self.current));
        Compared {
            change: Change::between(&previous, &current),
            current,
            previous,
        }
    }
}

/// A connected repository and what happened to its pull requests.
struct Repository {
    connected: Connected,
    clock: Clock,
    /// What happened in each bucket of both windows.
    happened: Vec<Happened>,
    /// How many were open where each of them ends. The last one is the number that the list has.
    open: Vec<usize>,
}

impl Repository {
    fn new(connected: Connected, history: &History, clock: Clock) -> Self {
        let buckets = clock.buckets();
        let mut open = vec![history.open; buckets];
        // Back from now: what was opened after a bucket was not open in it, and what ended after it still was.
        let mut later = history.happened.iter().rev().peekable();
        let (mut ended, mut opened) = (0, 0);
        for bucket in (0..buckets.saturating_sub(1)).rev() {
            while let Some((_, one)) = later.next_if(|(place, _)| **place > (bucket, false)) {
                ended += one.ended;
                opened += one.opened;
            }
            open[bucket] = (history.open + ended).saturating_sub(opened);
        }
        let own = |bucket| history.happened.get(&(bucket, false)).cloned();
        Self {
            happened: (0..buckets).map(|at| own(at).unwrap_or_default()).collect(),
            open,
            connected,
            clock,
        }
    }

    /// Why what happened after the last complete read can be missing, if it can.
    fn late(&self) -> Option<Gap> {
        let Reading::Stored {
            last,
            state,
            withheld,
            ..
        } = &self.connected.reading
        else {
            return None;
        };
        let old = last.is_none_or(|last| self.clock.end - last > FRESH);
        match state {
            _ if *withheld => Some(Gap::Refused),
            store::SourceState::RateLimited => Some(Gap::RateLimited),
            store::SourceState::Unknown => Some(Gap::Unavailable),
            store::SourceState::Current => old.then_some(Gap::Unavailable),
        }
    }

    /// How GitHub let the Hub read it.
    fn state(&self) -> SourceState {
        match self.connected.reading {
            Reading::Stored { last, .. } => {
                let reason = self.late();
                SourceState {
                    status: if reason.is_some() {
                        Availability::Partial
                    } else {
                        Availability::Available
                    },
                    reason,
                    observed_at: last,
                }
            }
            Reading::Refused { last } => SourceState {
                observed_at: last,
                ..SourceState::unavailable(Gap::Refused)
            },
            Reading::RateLimited { last } => SourceState {
                observed_at: last,
                ..SourceState::unavailable(Gap::RateLimited)
            },
            Reading::Never => SourceState::unavailable(Gap::Unavailable),
        }
    }

    /// Since when it is connected, or why nothing of it is known.
    const fn since(&self) -> Result<DateTime<Utc>, Reason> {
        match self.connected.reading {
            Reading::Stored { since, .. } => Ok(since),
            Reading::Refused { .. } => Err(Reason::Refused),
            Reading::RateLimited { .. } => Err(Reason::RateLimited),
            Reading::Never => Err(Reason::Unavailable),
        }
    }

    /// Why what happened in `window` is not all known because of when the repository was connected, and whether nothing is.
    fn unconnected(&self, window: Window) -> (BTreeSet<Reason>, bool) {
        match self.since() {
            Err(reason) => (BTreeSet::from([reason]), true),
            Ok(since) if since >= window.end => (BTreeSet::from([Reason::NotConnected]), true),
            Ok(since) if since > window.start => (BTreeSet::from([Reason::NotConnected]), false),
            Ok(_) => (BTreeSet::new(), false),
        }
    }

    /// Why what happened in `window` is not all known, and whether nothing was read of it at all.
    fn missing(&self, window: Window) -> (BTreeSet<Reason>, bool) {
        let (mut reasons, nothing) = self.unconnected(window);
        if nothing {
            return (reasons, true);
        }
        let Some(late) = self.late() else {
            return (reasons, false);
        };
        let until = self.state().observed_at;
        if until.is_some_and(|until| until >= window.end) {
            return (reasons, false);
        }
        reasons.insert(reason(late));
        (reasons, until.is_none_or(|until| until <= window.start))
    }

    /// How many of `what` happened in `window`. Without a complete read since it began, none is no number.
    fn count(&self, window: Window, what: impl Fn(&Happened) -> usize) -> Count {
        let (reasons, unread) = self.missing(window);
        let places = self.clock.places(window);
        let number: usize = self.happened[places].iter().map(what).sum();
        let unknown = self.unconnected(window).1 || (unread && number == 0);
        Count::new((!unknown).then_some(number as f64), reasons)
    }

    /// How many were open where `window` ends. At the end of the answer that is always the number of the list.
    fn open(&self, window: Window) -> Count {
        let (mut reasons, _) = self.missing(window);
        let listed = window.end == self.clock.end && self.since().is_ok();
        if self.unconnected(window).1 && !listed {
            return Count::new(None, reasons);
        }
        // What was open before says nothing about the end.
        reasons.remove(&Reason::NotConnected);
        let last = self.clock.places(window).end.saturating_sub(1);
        Count::new(Some(self.open[last] as f64), reasons)
    }
}

const fn reason(gap: Gap) -> Reason {
    match gap {
        Gap::Refused => Reason::Refused,
        Gap::RateLimited => Reason::RateLimited,
        _ => Reason::Unavailable,
    }
}

/// The `percent`th percentile of the seconds from opening to merging, of what was merged in `window`.
fn open_to_merge(repositories: &[Repository], window: Window, percent: usize) -> Count {
    let (mut times, mut reasons, mut read) = (Vec::new(), BTreeSet::new(), false);
    for one in repositories {
        let (missing, nothing) = one.missing(window);
        reasons.extend(missing);
        read |= !nothing;
        if !one.unconnected(window).1 {
            let happened = &one.happened[one.clock.places(window)];
            times.extend(happened.iter().flat_map(|one| &one.merged));
        }
    }
    times.sort_unstable();
    quantile(nearest_rank(&times, percent), reasons, read)
}

/// A quantile, which a span that was `read` has unless nothing was merged in it.
fn quantile(value: Option<i64>, mut reasons: BTreeSet<Reason>, read: bool) -> Count {
    if value.is_none() && read {
        reasons.insert(Reason::NoEvents);
    }
    Count::new(value.map(|value| value as f64), reasons)
}

/// Every series, or none without a repository.
fn series(repositories: &[Repository], clock: Clock) -> Vec<SeriesView> {
    if repositories.is_empty() {
        return Vec::new();
    }
    let sum = |count: &dyn Fn(&Repository) -> Count| {
        Count::total(&repositories.iter().map(count).collect::<Vec<_>>())
    };
    let metrics = [
        Metric::OpenPullRequests,
        Metric::PullRequests,
        Metric::OpenToMergeSeconds,
    ];
    let groups = metrics
        .iter()
        .flat_map(|metric| metric.groups().iter().map(move |group| (*metric, *group)));
    let series = groups.map(|(metric, group)| {
        let count = |window| match group {
            "open" => sum(&|one| one.open(window)),
            "opened" => sum(&|one| one.count(window, opened)),
            "merged" => sum(&|one| one.count(window, merged)),
            "p50" => open_to_merge(repositories, window, 50),
            _ => open_to_merge(repositories, window, 95),
        };
        SeriesView {
            estimated: false,
            ..Series::over(clock.period, clock.end, metric, group, count).into()
        }
    });
    series.collect()
}

const fn opened(one: &Happened) -> usize {
    one.opened
}

const fn merged(one: &Happened) -> usize {
    one.merged.len()
}

impl ProjectsView {
    fn new(repositories: &[Repository], clock: Clock, fleet: bool) -> Self {
        let mut found: Vec<_> = repositories
            .iter()
            .map(|one| {
                let Connected {
                    project_id,
                    slug,
                    name,
                    repository,
                    ..
                } = &one.connected;
                ProjectView {
                    reference: Reference::Project(*project_id),
                    name: name.clone(),
                    slug: slug.clone(),
                    repository: repository.clone(),
                    path: fleet.then(|| format!("/api/v1/pull-requests?project={slug}&state=all")),
                    github: one.state(),
                    merged: clock.compare(|window| one.count(window, merged)),
                    opened: clock.compare(|window| one.count(window, opened)),
                    open: clock.compare(|window| one.open(window)),
                }
            })
            .collect();
        // Those with the same numbers stay in the order of their names.
        found.sort_by(|a, b| {
            let of = |one: &ProjectView| {
                [&one.merged, &one.opened, &one.open].map(|one| one.current.value.unwrap_or(-1.0))
            };
            of(b)
                .partial_cmp(&of(a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let more = found.len() > MAX_LISTED;
        found.truncate(MAX_LISTED);
        Self { found, more }
    }
}

/// How GitHub let the Hub read all of `repositories`: with the oldest last complete read of those it keeps something from, or of all.
fn github(repositories: &[Repository]) -> SourceState {
    let states: Vec<_> = repositories.iter().map(Repository::state).collect();
    let reason = states.iter().filter_map(|one| one.reason).max();
    let held = |one: &&SourceState| reason.is_none() || one.reason.is_some();
    let gone = |one: &SourceState| one.status == Availability::Unavailable;
    SourceState {
        status: match reason {
            None => Availability::Available,
            Some(_) if states.iter().all(gone) => Availability::Unavailable,
            Some(_) => Availability::Partial,
        },
        reason,
        observed_at: states
            .iter()
            .filter(held)
            .filter_map(|one| one.observed_at)
            .min(),
    }
}

/// Where the time of the pull requests went that tasks published, and the state of Tasks. A repository has none from before it was
/// connected here either.
async fn task_medians(
    host: &dyn Host,
    repositories: &[Repository],
    clock: Clock,
) -> ApiResult<(SourceState, Option<TaskMedians>)> {
    if repositories.is_empty() {
        let nothing = SourceState::of_parts(std::iter::empty(), None);
        return Ok((nothing, None));
    }
    let known = repositories.iter().filter_map(|one| {
        Some(ConnectedRepository {
            project: one.connected.project_id,
            since: one.since().ok()?,
            names: [
                one.connected.repository.clone(),
                one.connected.named.clone(),
            ],
        })
    });
    let known: Vec<_> = known.collect();
    let tasks = laravel::resolve::<dyn PullRequestWaitsSource>().await?;
    let waits = in_time(tasks.waits(host, &known, [clock.previous, clock.current])).await;
    let state = SourceState::of(&waits, clock.end);
    let compared = |of: fn(&PullRequestWaits) -> Option<i64>| match &waits {
        Err(gap) => Compared::gap(unanswered(*gap)),
        Ok([previous, current]) => clock.compare(|window| {
            let (mut reasons, mut read) = (BTreeSet::new(), false);
            for one in repositories {
                let (missing, nothing) = one.unconnected(window);
                reasons.extend(missing);
                read |= !nothing;
            }
            let own = if window == clock.current {
                current
            } else {
                previous
            };
            quantile(of(own), reasons, read)
        }),
    };
    let medians = TaskMedians {
        pr_review_wait_ms: compared(|one| one.review),
        pr_ready_to_enqueue_ms: compared(|one| one.ready_to_enqueue),
        pr_queue_wait_ms: compared(|one| one.queue),
    };
    Ok((state, Some(medians)))
}

#[cfg(test)]
#[path = "pull_requests_tests.rs"]
mod tests;
