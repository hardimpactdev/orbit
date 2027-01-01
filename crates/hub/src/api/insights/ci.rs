//! The GitHub Actions jobs over time (`GET /api/v1/insights/ci`, chart `docs/flows/insights/ci.mmd`).
//!
//! Unlike the other reads here this one counts itself: the jobs are the Hub's own records and no metric. One bounded query reads
//! those of both windows, and everything else is arithmetic over them. What the Hub could not read is a gap in time, and a number
//! that is zero in one is not known.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::{
    Extension, Json,
    extract::{Query as Parameters, rejection::QueryRejection},
};
use chrono::{DateTime, TimeDelta, Utc};
use laravel::container::Inject;
use orbit_extension::{
    dashboard::{
        Change, Compared, Count, Coverage, Period, Reason, Window,
        runs::{List, MAX_LISTED},
    },
    insights::Gap,
};
use orbit_hub_projects::api::ci_repositories::{self, Reached, RepositoryView};
use serde::Serialize;

use super::{Ask, Frame, SourceState, Span, number, whole_second};
use crate::{
    AppState,
    access::Caller,
    api::{ApiError, ApiResult},
    db::{
        actions::{self as adb, SourceState as Reading, Status, TimedJob},
        ci_runners::{self, Known, Listed},
    },
};

/// How old the last good read may be before the time since counts as not observed: three passes of the observer.
const LATE: TimeDelta = TimeDelta::minutes(15);

/// How long before a window a job can have been created that still ran in it: a day in the queue and five days on a runner, the most
/// that GitHub allows.
const OVERLAP: TimeDelta = TimeDelta::days(6);

/// What GitHub calls each of the runners it hosts, before their number.
const HOSTED_NAME: &str = "GitHub Actions ";

#[derive(Serialize)]
pub(super) struct Body {
    data: Ci,
}

#[derive(Debug, Serialize)]
pub(crate) struct Ci {
    #[serde(flatten)]
    frame: Frame,
    sources: Sources,
    repositories: Vec<serde_json::Value>,
    series: Vec<Series>,
    workflows: List<Workflow>,
    runner_kinds: List<Kind>,
    runners: List<Runner>,
}

#[derive(Debug, Serialize)]
struct Sources {
    github: SourceState,
}

#[derive(Debug, Serialize)]
struct Series {
    metric: &'static str,
    group: &'static str,
    estimated: bool,
    #[serde(flatten)]
    timeline: Timeline,
}

/// What was counted in both windows, over time.
#[derive(Debug, Serialize)]
struct Timeline {
    current: Span,
    previous: Span,
    change: Option<Change>,
}

/// What is told of the jobs of one workflow or kind of runner.
#[derive(Debug, Serialize)]
struct Told {
    jobs: Timeline,
    failed: Timeline,
    longest_wait: Timeline,
    usual_duration: Compared,
}

#[derive(Debug, Serialize)]
struct Workflow {
    repository_id: i64,
    repository: Option<String>,
    name: String,
    #[serde(flatten)]
    told: Told,
}

#[derive(Debug, Serialize)]
struct Kind {
    name: String,
    labels: Vec<String>,
    hosted: Option<bool>,
    #[serde(flatten)]
    told: Told,
}

#[derive(Debug, Serialize)]
struct Runner {
    runner_id: i64,
    name: String,
    registered: bool,
    jobs: Compared,
    work: Compared,
}

pub(super) async fn show(
    state: Inject<AppState>,
    Extension(caller): Extension<Caller>,
    ask: Result<Parameters<Ask>, QueryRejection>,
) -> ApiResult<Json<Body>> {
    let Parameters(ask) =
        ask.map_err(|_| ApiError::validation("period", "period must be 24h, 7d or 30d"))?;
    let data = read(&state, &caller, ask.period, Utc::now()).await?;
    Ok(Json(Body { data }))
}

/// What `caller` sees at `now`, in whole seconds.
pub(crate) async fn read(
    state: &AppState,
    caller: &Caller,
    period: Period,
    now: DateTime<Utc>,
) -> ApiResult<Ci> {
    let end = whole_second(now);
    let reached = ci_repositories::reached(state, caller).await?;
    let windows = [period.current(end), period.previous(end)];
    let start = windows[1].start;
    let mut jobs = adb::jobs_over_time(&reached.ids(), start - OVERLAP, start, end).await?;
    let mut blind = blind(&reached, &adb::gaps().await?, end);
    // The newest come first, so what is missing is before the oldest one.
    if jobs.len() > adb::OVER_TIME_LIMIT {
        jobs.truncate(adb::OVER_TIME_LIMIT);
        let oldest = jobs.last().map_or(end, |job| job.created_at);
        for unseen in blind.values_mut() {
            unseen.push(Unseen {
                window: before(oldest),
                reason: Reason::TooLarge,
            });
        }
    }
    let known = ci_runners::known().await?;
    Ok(Seen {
        reached: &reached,
        period,
        end,
        windows,
        blind,
        known,
    }
    .tell(&jobs))
}

/// All time before `end`.
fn before(end: DateTime<Utc>) -> Window {
    Window {
        start: DateTime::<Utc>::MIN_UTC,
        end,
    }
}

/// A time in which the Hub did not see what happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Unseen {
    window: Window,
    reason: Reason,
}

/// What the Hub did not see of each repository up to `end`.
fn blind(reached: &Reached, gaps: &[adb::Gap], end: DateTime<Utc>) -> HashMap<i64, Vec<Unseen>> {
    let of = |source: &adb::Source| {
        let reason = |refused| {
            if refused {
                Reason::Refused
            } else {
                Reason::Unread
            }
        };
        // Finished runs from before this are no longer kept.
        let from = source.observed_from.unwrap_or(end);
        let mut unseen = vec![Unseen {
            window: before(from.max(end - adb::RETENTION)),
            reason: Reason::Unread,
        }];
        let own = gaps
            .iter()
            .filter(|gap| gap.repository_id == source.repository_id);
        unseen.extend(own.map(|gap| Unseen {
            window: Window {
                start: gap.started_at,
                end: gap.ended_at,
            },
            reason: reason(gap.refusal_code.is_some()),
        }));
        let refused = source.state != Reading::Current;
        let never = DateTime::<Utc>::MIN_UTC;
        let last = source.last_reconciled_at.unwrap_or(never);
        if last < end && (refused || end - last > LATE) {
            let refused = refused && source.last_refusal_code.is_some()
                || source.last_refused_at.is_some_and(|at| at >= last);
            unseen.push(Unseen {
                window: Window { start: last, end },
                reason: reason(refused),
            });
        }
        (source.repository_id, unseen)
    };
    reached
        .repositories
        .iter()
        .map(|one| of(&one.source))
        .collect()
}

fn overlap(one: Window, other: Window) -> Option<Window> {
    let (start, end) = (one.start.max(other.start), one.end.min(other.end));
    (start < end).then_some(Window { start, end })
}

/// `parts` in order, those that touch or overlap as one.
fn merged(mut parts: Vec<Window>) -> Vec<Window> {
    parts.sort_by_key(|part| part.start);
    let mut all: Vec<Window> = Vec::with_capacity(parts.len());
    for part in parts {
        match all.last_mut() {
            Some(last) if part.start <= last.end => last.end = last.end.max(part.end),
            _ => all.push(part),
        }
    }
    all
}

fn seconds(length: TimeDelta) -> f64 {
    length.num_milliseconds() as f64 / 1000.0
}

/// A number as exact as anybody reads it.
fn rounded(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

fn rounded_change(change: Change) -> Change {
    Change {
        difference: rounded(change.difference),
        ratio: change.ratio.map(rounded),
    }
}

/// The buckets of both windows, and why each is not completely observed.
struct Clock {
    /// Of the current window, then of the previous one.
    buckets: [Vec<(Window, BTreeSet<Reason>)>; 2],
    step: TimeDelta,
}

impl Clock {
    fn new(period: Period, windows: [Window; 2], unseen: &[Unseen]) -> Self {
        let step = period.bucket();
        let buckets = windows.map(|window| {
            let parts = window.split(step).into_iter();
            parts
                .map(|part| {
                    let missed = unseen
                        .iter()
                        .filter(|one| overlap(one.window, part).is_some());
                    (part, missed.map(|one| one.reason).collect())
                })
                .collect()
        });
        Self { buckets, step }
    }

    /// The window and bucket that `at` is in.
    fn place(&self, at: DateTime<Utc>) -> Option<(usize, usize)> {
        self.buckets.iter().enumerate().find_map(|(side, all)| {
            let (first, last) = (all.first()?.0, all.last()?.0);
            (at >= first.start && at < last.end).then(|| {
                let passed = (at - first.start).num_milliseconds();
                let bucket = passed / self.step.num_milliseconds();
                (side, usize::try_from(bucket).unwrap_or_default())
            })
        })
    }

    fn reasons(&self, side: usize) -> BTreeSet<Reason> {
        let all = self.buckets[side].iter();
        all.flat_map(|(_, reasons)| reasons.iter().copied())
            .collect()
    }
}

/// How many of something there were in each bucket of both windows.
#[derive(Debug, Clone)]
struct Tally([Vec<u32>; 2]);

impl Tally {
    fn new(clock: &Clock) -> Self {
        Self([0, 1].map(|side: usize| vec![0; clock.buckets[side].len()]))
    }

    fn add(&mut self, (side, bucket): (usize, usize)) {
        self.0[side][bucket] += 1;
    }

    fn sum(&self, side: usize) -> u32 {
        self.0[side].iter().sum()
    }

    fn counts(&self, clock: &Clock) -> [Vec<(Window, Count)>; 2] {
        [0, 1].map(|side: usize| {
            let parts = clock.buckets[side].iter().zip(&self.0[side]);
            parts
                .map(|((window, reasons), number)| {
                    // Nothing was seen where not everything was: that is no zero.
                    let known = *number > 0 || reasons.is_empty();
                    let value = known.then(|| f64::from(*number));
                    (*window, Count::new(value, reasons.clone()))
                })
                .collect()
        })
    }

    fn timeline(&self, clock: &Clock) -> Timeline {
        let counts = self.counts(clock);
        let change = Change::between_totals(&counts[1], &counts[0]).map(rounded_change);
        let [current, previous] = counts.map(|parts| {
            let parts: Vec<Count> = parts.into_iter().map(|(_, count)| count).collect();
            Span::new(parts.iter(), Count::total(&parts))
        });
        Timeline {
            current,
            previous,
            change,
        }
    }

    fn compared(&self, clock: &Clock) -> Compared {
        let timeline = self.timeline(clock);
        Compared {
            current: timeline.current.period,
            previous: timeline.previous.period,
            change: timeline.change,
        }
    }
}

/// Times have no zero to mistake: without one, either nothing took any, or that is not known.
fn measured(value: Option<f64>, reasons: &BTreeSet<Reason>) -> Count {
    let mut reasons = reasons.clone();
    if value.is_none() && reasons.is_empty() {
        reasons.insert(Reason::NoEvents);
    }
    Count::new(value.map(rounded), reasons)
}

/// What is counted of the jobs of one workflow, one kind of runner or all.
#[derive(Debug, Clone)]
struct Group {
    jobs: Tally,
    failed: Tally,
    /// The longest wait of each bucket, in seconds.
    waits: [Vec<Option<f64>>; 2],
    durations: [Vec<f64>; 2],
}

impl Group {
    fn new(clock: &Clock) -> Self {
        Self {
            jobs: Tally::new(clock),
            failed: Tally::new(clock),
            waits: [0, 1].map(|side: usize| vec![None; clock.buckets[side].len()]),
            durations: [Vec::new(), Vec::new()],
        }
    }

    /// Adds `job`, whose wait for a runner was `wait`.
    fn add(&mut self, at: (usize, usize), job: &TimedJob, wait: Option<f64>) {
        self.jobs.add(at);
        if failed(job) {
            self.failed.add(at);
        }
        let longest = &mut self.waits[at.0][at.1];
        *longest = longer(*longest, wait);
        if let (Some("success"), Some(start), Some(end)) =
            (job.conclusion.as_deref(), job.started_at, job.completed_at)
        {
            self.durations[at.0].push(seconds(end - start).max(0.0));
        }
    }

    fn longest(&self, side: usize) -> Option<f64> {
        self.waits[side].iter().copied().fold(None, longer)
    }

    fn longest_wait(&self, clock: &Clock) -> Timeline {
        let [current, previous] = [0, 1].map(|side: usize| {
            let parts = clock.buckets[side].iter().zip(&self.waits[side]);
            let parts: Vec<Count> = parts
                .map(|((_, reasons), wait)| measured(*wait, reasons))
                .collect();
            let whole = measured(self.longest(side), &clock.reasons(side));
            Span::new(parts.iter(), whole)
        });
        Timeline {
            change: Change::between(&previous.period, &current.period).map(rounded_change),
            current,
            previous,
        }
    }

    fn usual_duration(&self, clock: &Clock) -> Compared {
        let [current, previous] = [0, 1].map(|side: usize| {
            let median = median(self.durations[side].clone());
            measured(median, &clock.reasons(side))
        });
        Compared {
            change: Change::between(&previous, &current).map(rounded_change),
            current,
            previous,
        }
    }

    fn told(&self, clock: &Clock) -> Told {
        Told {
            jobs: self.jobs.timeline(clock),
            failed: self.failed.timeline(clock),
            longest_wait: self.longest_wait(clock),
            usual_duration: self.usual_duration(clock),
        }
    }

    /// Those with most failures first, of these the one with the longest wait, then the one with most jobs.
    fn rank(&self) -> (u32, f64, u32, u32) {
        (
            self.failed.sum(0),
            self.longest(0).unwrap_or(-1.0),
            self.jobs.sum(0),
            self.jobs.sum(1),
        )
    }
}

fn longer(one: Option<f64>, other: Option<f64>) -> Option<f64> {
    match (one, other) {
        (Some(one), Some(other)) => Some(one.max(other)),
        (one, other) => one.or(other),
    }
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    let upper = *values.get(middle)?;
    Some(if values.len().is_multiple_of(2) {
        f64::midpoint(values[middle - 1], upper)
    } else {
        upper
    })
}

fn failed(job: &TimedJob) -> bool {
    matches!(
        job.conclusion.as_deref(),
        Some("failure" | "timed_out" | "startup_failure")
    )
}

/// The seconds `job` waited for a runner, or has waited at `seen`. `None` when it never waited for one to the end: it was skipped, or
/// cancelled before a runner took it.
fn wait(job: &TimedJob, seen: DateTime<Utc>) -> Option<f64> {
    let until = match job.status {
        Status::Queued => job.active.then_some(seen)?,
        Status::InProgress => job.started_at?,
        Status::Completed => match job.conclusion.as_deref() {
            Some("skipped") => return None,
            _ => job.runner_id.and(job.started_at)?,
        },
    };
    Some(seconds(until - job.created_at).max(0.0))
}

/// The labels of `job` in one order, as their set is what it asks for.
fn asked(job: &TimedJob) -> Vec<String> {
    let labels: BTreeSet<&String> = job.labels.iter().collect();
    labels.into_iter().cloned().collect()
}

/// Whether `label` is one of those that GitHub gives the runners it hosts, such as `ubuntu-24.04` or `macos-latest`.
fn standard(label: &str) -> bool {
    ["ubuntu-", "windows-", "macos-"].iter().any(|system| {
        label.strip_prefix(system).is_some_and(|version| {
            version.starts_with("latest")
                || version.starts_with(|first: char| first.is_ascii_digit())
        })
    })
}

/// What tells who hosts the runners of one kind.
#[derive(Debug, Clone, Copy, Default)]
struct Signs {
    github: bool,
    own: bool,
}

impl Signs {
    const fn hosted(self) -> Option<bool> {
        match (self.github, self.own) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    }
}

/// What an answer is made of, beside the jobs.
struct Seen<'a> {
    reached: &'a Reached,
    period: Period,
    end: DateTime<Utc>,
    windows: [Window; 2],
    blind: HashMap<i64, Vec<Unseen>>,
    known: Vec<Known>,
}

impl Seen<'_> {
    /// Until when the Hub knows what `job` does: now, or when it last read it while GitHub does not answer.
    fn seen(&self, job: &TimedJob) -> DateTime<Utc> {
        let unseen = self.blind.get(&job.repository_id).into_iter().flatten();
        if unseen.filter(|one| one.window.end == self.end).count() == 0 {
            self.end
        } else {
            job.read_at.min(self.end)
        }
    }

    fn clock(&self, repository: Option<i64>) -> Clock {
        let unseen: Vec<Unseen> = self
            .blind
            .iter()
            .filter(|(id, _)| repository.is_none_or(|only| only == **id))
            .flat_map(|(_, unseen)| unseen.iter().copied())
            .collect();
        Clock::new(self.period, self.windows, &unseen)
    }

    fn tell(&self, jobs: &[TimedJob]) -> Ci {
        let clock = self.clock(None);
        let mut all = Group::new(&clock);
        let (mut cancelled, mut skipped) = (Tally::new(&clock), Tally::new(&clock));
        let mut workflows: BTreeMap<(i64, &str), Group> = BTreeMap::new();
        let mut kinds: BTreeMap<Vec<String>, Group> = BTreeMap::new();
        for job in jobs.iter().filter(|job| job.latest && self.kept(job)) {
            let Some(at) = clock.place(job.created_at) else {
                continue;
            };
            let wait = wait(job, self.seen(job));
            let empty = || Group::new(&clock);
            all.add(at, job, wait);
            workflows
                .entry((job.repository_id, &job.workflow))
                .or_insert_with(empty)
                .add(at, job, wait);
            let labels = asked(job);
            if !labels.is_empty() {
                let kind = kinds.entry(labels).or_insert_with(empty);
                kind.add(at, job, wait);
            }
            match job.conclusion.as_deref() {
                Some("cancelled") => cancelled.add(at),
                Some("skipped") => skipped.add(at),
                _ => {}
            }
        }
        let series = if self.reached.repositories.is_empty() {
            Vec::new()
        } else {
            let of = |metric, group, timeline| Series {
                metric,
                group,
                estimated: false,
                timeline,
            };
            vec![
                of("ci_jobs", "total", all.jobs.timeline(&clock)),
                of("ci_jobs", "failed", all.failed.timeline(&clock)),
                of("ci_jobs", "cancelled", cancelled.timeline(&clock)),
                of("ci_jobs", "skipped", skipped.timeline(&clock)),
                of("ci_job_wait_seconds", "longest", all.longest_wait(&clock)),
            ]
        };
        let signs = self.signs(jobs);
        let workflows = ranked(workflows, |(repository_id, name), group| Workflow {
            repository_id,
            repository: self.reached.name(repository_id).map(Into::into),
            name: name.to_owned(),
            told: group.told(&self.clock(Some(repository_id))),
        });
        let runner_kinds = ranked(kinds, |labels, group| Kind {
            name: labels.join(", "),
            hosted: signs.get(&labels).copied().unwrap_or_default().hosted(),
            labels,
            told: group.told(&clock),
        });
        Ci {
            frame: Frame::new(self.period, self.reached.fleet, self.end),
            sources: Sources {
                github: self.source(&series),
            },
            repositories: self.views(),
            workflows,
            runner_kinds,
            runners: self.runners(jobs, &signs, &clock),
            series,
        }
    }

    fn views(&self) -> Vec<serde_json::Value> {
        let views = self.reached.views().into_iter();
        views
            .map(|view: RepositoryView<'_>| serde_json::json!(view))
            .collect()
    }

    /// Whether `job` is from a time of which the Hub keeps every finished run.
    fn kept(&self, job: &TimedJob) -> bool {
        job.created_at >= self.end - adb::RETENTION
    }

    fn source(&self, series: &[Series]) -> SourceState {
        let sources = self.reached.repositories.iter().map(|one| &one.source);
        let reads: Option<Vec<_>> = sources.map(|one| one.last_reconciled_at).collect();
        let oldest = reads.and_then(|reads| reads.into_iter().min());
        if series.is_empty() && self.reached.fleet {
            // The Hub observes nothing yet.
            return SourceState::unavailable(Gap::NotConfigured);
        }
        let spans = series
            .iter()
            .flat_map(|one| [&one.timeline.current, &one.timeline.previous]);
        let parts = spans.flat_map(|span| {
            let missed = span.incomplete.iter().filter(|one| {
                // That nothing waited is all there is to know.
                !one.reasons.iter().eq([&Reason::NoEvents])
            });
            let missed = missed.map(|one| (one.coverage != Coverage::Gap, false));
            std::iter::once(number(&span.period)).chain(missed)
        });
        SourceState {
            observed_at: oldest,
            ..SourceState::of_parts(parts, oldest)
        }
    }

    /// Who hosts each kind of runner, by what the jobs and GitHub's listings say of it.
    fn signs(&self, jobs: &[TimedJob]) -> HashMap<Vec<String>, Signs> {
        let own: HashSet<i64> = self.known.iter().map(|one| one.id).collect();
        let mut all: HashMap<Vec<String>, Signs> = HashMap::new();
        for job in jobs {
            let signs = all.entry(asked(job)).or_default();
            let name = job.runner_name.as_deref();
            signs.github |= name.is_some_and(|name| name.starts_with(HOSTED_NAME));
            signs.own |= job.runner_id.is_some_and(|id| own.contains(&id));
        }
        for (labels, signs) in &mut all {
            let has = |own: &[String], label: &String| {
                own.iter().any(|one| one.eq_ignore_ascii_case(label))
            };
            signs.github |= !labels.is_empty() && labels.iter().all(|label| standard(label));
            signs.own |= has(labels, &"self-hosted".to_owned())
                || !labels.is_empty()
                    && self
                        .known
                        .iter()
                        .any(|one| labels.iter().all(|label| has(&one.labels, label)));
        }
        all
    }

    fn runners(
        &self,
        jobs: &[TimedJob],
        signs: &HashMap<Vec<String>, Signs>,
        clock: &Clock,
    ) -> List<Runner> {
        struct Worker {
            name: String,
            registered: bool,
            jobs: Tally,
            ran: Vec<Window>,
        }
        let ids: BTreeSet<i64> = self.known.iter().map(|one| one.id).collect();
        let worker = |name: &str, registered| Worker {
            name: name.to_owned(),
            registered,
            jobs: Tally::new(clock),
            ran: Vec::new(),
        };
        let mut workers: BTreeMap<i64, Worker> = BTreeMap::new();
        // One that did nothing did not work, and is told too. Whoever reaches only some repositories hears of their runners only.
        let repositories: HashSet<i64> = self.reached.ids().into_iter().collect();
        for one in self.known.iter().filter(|one| one.registered) {
            let told = match one.listed {
                Listed::Organization(_) => self.reached.fleet,
                Listed::Repository(id) => repositories.contains(&id),
            };
            if told {
                workers.insert(one.id, worker(&one.name, true));
            }
        }
        // The newest job comes first, so a renamed runner has its last name.
        for job in jobs {
            let (Some(id), Some(name)) = (job.runner_id, job.runner_name.as_deref()) else {
                continue;
            };
            let own = ids.contains(&id)
                || !name.starts_with(HOSTED_NAME)
                    && signs.get(&asked(job)).and_then(|one| one.hosted()) == Some(false);
            if !own {
                continue;
            }
            let registered = self.known.iter().any(|one| one.id == id && one.registered);
            let worker = workers
                .entry(id)
                .or_insert_with(|| worker(name, registered));
            if self.kept(job)
                && let Some(at) = clock.place(job.created_at)
            {
                worker.jobs.add(at);
            }
            if let Some(start) = job.started_at {
                let end = match job.completed_at {
                    Some(end) => end,
                    None if job.active => self.seen(job),
                    None => job.read_at,
                };
                worker.ran.push(Window { start, end });
            }
        }
        let mut found: Vec<Runner> = workers
            .into_iter()
            .filter_map(|(runner_id, worker)| {
                let ran = merged(worker.ran);
                let work = self.work(&ran);
                // One that is gone is told while it did something in either window.
                let worked = [&work.current, &work.previous];
                let worked = worked.iter().any(|one| one.value.unwrap_or(0.0) > 0.0);
                let counted = worker.jobs.sum(0) + worker.jobs.sum(1) > 0;
                (worker.registered || worked || counted).then(|| Runner {
                    runner_id,
                    name: worker.name,
                    registered: worker.registered,
                    jobs: worker.jobs.compared(clock),
                    work,
                })
            })
            .collect();
        let share = |one: &Runner| one.work.current.value.unwrap_or(-1.0);
        found.sort_by(|one, other| {
            let registered = other.registered.cmp(&one.registered);
            let worked = share(other).total_cmp(&share(one));
            registered
                .then(worked)
                .then_with(|| one.name.cmp(&other.name))
        });
        let more = found.len() > MAX_LISTED;
        found.truncate(MAX_LISTED);
        List {
            found,
            more,
            reasons: BTreeSet::new(),
        }
    }

    /// The share of the observed time of each window in which a runner `ran`.
    fn work(&self, ran: &[Window]) -> Compared {
        let unseen: Vec<Unseen> = self.blind.values().flatten().copied().collect();
        let dark = merged(unseen.iter().map(|one| one.window).collect());
        let [current, previous] = self.windows.map(|window| {
            let length = |parts: &[Window]| -> f64 {
                let parts = parts.iter().filter_map(|part| overlap(*part, window));
                parts.map(|part| seconds(part.end - part.start)).sum()
            };
            let missed: Vec<Window> = dark
                .iter()
                .filter_map(|part| overlap(*part, window))
                .collect();
            let observed = seconds(window.end - window.start) - length(&missed);
            // What ran in a time that was not observed is in neither part of the share.
            let hidden = ran.iter().flat_map(|one| {
                let parts = missed.iter().filter_map(|part| overlap(*one, *part));
                parts.collect::<Vec<_>>()
            });
            let hidden: Vec<Window> = hidden.collect();
            let worked = length(ran) - length(&hidden);
            let reasons = unseen
                .iter()
                .filter(|one| overlap(one.window, window).is_some())
                .map(|one| one.reason);
            let share = (observed > 0.0).then(|| rounded((worked / observed).clamp(0.0, 1.0)));
            let count = Count::new(share, reasons.collect());
            // The same as parts: what was observed, and what was not.
            let middle = window.start + TimeDelta::milliseconds((observed * 1000.0) as i64);
            let parts = [
                Window {
                    start: window.start,
                    end: middle,
                },
                Window {
                    start: middle,
                    end: window.end,
                },
            ];
            let seen = Count::new(share, BTreeSet::new());
            let unseen = Count::new(None, count.reasons.clone());
            (count, [(parts[0], seen), (parts[1], unseen)])
        });
        let change = Change::between_means(&previous.1, &current.1).map(rounded_change);
        Compared {
            current: current.0,
            previous: previous.0,
            change,
        }
    }
}

/// The first of `groups` by [`Group::rank`], then by name.
fn ranked<K: Ord, T>(groups: BTreeMap<K, Group>, show: impl Fn(K, &Group) -> T) -> List<T> {
    let mut groups: Vec<(K, Group)> = groups.into_iter().collect();
    groups.sort_by(|(_, one), (_, other)| {
        let (one, other) = (one.rank(), other.rank());
        let failed = other.0.cmp(&one.0);
        let waited = other.1.total_cmp(&one.1);
        failed
            .then(waited)
            .then((other.2, other.3).cmp(&(one.2, one.3)))
    });
    let more = groups.len() > MAX_LISTED;
    groups.truncate(MAX_LISTED);
    List {
        found: groups
            .into_iter()
            .map(|(key, group)| show(key, &group))
            .collect(),
        more,
        reasons: BTreeSet::new(),
    }
}

#[cfg(test)]
#[path = "ci_tests.rs"]
mod tests;
