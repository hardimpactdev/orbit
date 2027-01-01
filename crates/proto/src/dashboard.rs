//! The Dashboard's question to the node that runs Metrics: what one resource, or all that a caller has access to, counted in a
//! period and in as much of the period before it ([`crate::rpc::kind::METRICS_DASHBOARD`]), and how busy its machines are.
//!
//! A caller names a resource, a UTC end and a period, and nothing else: the Hub adds what that reaches ([`Reach`]), and the node
//! owns the queries. The node also does all the arithmetic, so the Hub and its callers show the answer as it is.
//!
//! Some counters name no single Project or node. Only a question about the whole fleet gets them. Any other answer lists them
//! as left out ([`Omission`]), and has no total that others are in.
//!
//! Every value is an estimate, as Prometheus extrapolates between scrapes, and keeps its fraction. What was not observed is a
//! [`Coverage::Gap`] without a value, and never zero.

use std::{collections::BTreeSet, net::Ipv4Addr, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub mod databases;
pub mod processes;
pub mod routes;
pub mod runs;

/// How long the node works on one question. The Hub waits longer, so a node that runs out of time still says so itself.
pub const BUDGET: Duration = Duration::from_secs(10);

/// The most models an answer has: every pair of provider and model with series of its own, and the one the others share.
pub const MAX_MODELS: usize = 65;

/// The most Projects an answer has: those with most first.
pub const MAX_PROJECTS: usize = 20;

/// The most kinds of Operations an answer has: those with most failures first.
pub const MAX_KINDS: usize = 20;

/// The least share of a window that has to be complete for a comparison: all but one hour of a day.
const COMPARABLE: f64 = 0.95;

/// What a question is about. A question adds the epoch ([`Query::epoch`]) within which each names one resource only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Scope {
    /// The Project with this ID. A database restore turns the IDs back, so it can have been another one's in an earlier epoch.
    Project { id: i64 },
    /// The node with this identity, which no other node gets. Its name is no scope: another node can have it later.
    Node { id: Uuid },
    /// All that the caller has access to, as the Hub finds it.
    Granted,
}

/// A machine as its exporter's series name it. They hold no identity, so its name and address have to match, and what they
/// hold from before it was there is another machine's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    pub id: Uuid,
    pub name: String,
    /// Its WireGuard address. Without one no exporter is scraped.
    pub address: Option<Ipv4Addr>,
    /// When the Hub added it.
    pub since: DateTime<Utc>,
}

/// What a question reaches. The Hub decides it from the caller's grants, and a caller names none of it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reach {
    /// Whether it is the whole fleet, with what names no single Project or node. [`Self::projects`] limits no total then.
    pub fleet: bool,
    /// The Projects that the Hub has. No other one is in [`Projects`], also not for the whole fleet, whose totals keep what a
    /// deleted one counted.
    pub projects: Vec<i64>,
    /// The nodes, whose Operations count and whose machines are shown.
    pub machines: Vec<Machine>,
}

/// What the Hub grants for a question: the epoch it holds in, and what it reaches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Access {
    pub epoch: Uuid,
    pub reach: Reach,
}

/// What an answer shows over time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// Finished production deploys, by result.
    ProductionDeploys,
    /// Merges whose first production release is known, when that was found out. One deploy can bring several or none, so this
    /// is no count of deploys.
    DeliveredMerges,
    /// How long those merges took to the finish of that release, in seconds: estimated quantiles.
    MergeToProductionSeconds,
    /// Ended top-level tasks, by result.
    TaskResults,
    /// Finished Operations, by status. Those on several nodes are only in the whole fleet's.
    Operations,
    /// How long finished Operations took from their creation, in seconds: estimated quantiles.
    OperationSeconds,
    /// Final tokens of ended tasks whose usage names a model, by type.
    Tokens,
    /// Final tokens of the same tasks whose usage names no model, by type.
    UnattributedTokens,
    /// The share of a machine's CPU time in which it worked, from 0 to 1.
    Cpu,
    /// The share of a machine's memory that is in use, from 0 to 1, as its platform counts that.
    Memory,
    /// Requests to Routes. Only an answer about these has it ([`routes`]).
    Requests,
    /// Recorded commands. Only an answer about what ran has this and the next three ([`runs`]).
    Commands,
    /// How long those commands took, in seconds: estimated quantiles.
    CommandSeconds,
    /// Ended runs of schedules.
    ScheduleRuns,
    /// The longest of those runs, in seconds: no run took longer. It is exact where a schedule ran once in an hour. Otherwise it is
    /// the upper bound of the histogram's bucket, or the time of all its runs in the hour when that is less.
    ScheduleRunSeconds,
    /// The share of the connections it takes that a database server used, from 0 to 1. Only an answer about these has this and the
    /// next one ([`databases`]).
    DatabaseConnections,
    /// Queries that took [`databases::SLOW_SECONDS`] or longer, as the database servers count them.
    SlowQueries,
    /// How often systemd or Docker started Processes again after they ended by themselves. Only an answer about Processes has this and
    /// the next two ([`processes`]).
    ProcessRestarts,
    /// The CPU time of a Process as a share of one core: the highest mean of five minutes.
    ProcessCpu,
    /// The bytes of memory that a Process uses and that cannot be reclaimed easily: the highest.
    ProcessMemory,
    /// Pull requests that are open where a span ends. Only an answer about pull requests has this and the next two, which the Hub
    /// counts itself and no node is asked for.
    OpenPullRequests,
    /// Pull requests, by what happened to them in the span.
    PullRequests,
    /// How long the pull requests merged in the span took from their opening, in seconds: exact quantiles by nearest rank.
    OpenToMergeSeconds,
}

impl Metric {
    /// Every group the metric has. An answer has a series for each, also for one that was never observed.
    #[must_use]
    pub const fn groups(self) -> &'static [&'static str] {
        match self {
            Self::ProductionDeploys => &["succeeded", "failed"],
            Self::DeliveredMerges => &["matched"],
            Self::TaskResults => &["completed", "cancelled"],
            Self::Operations => &["succeeded", "failed", "cancelled"],
            Self::OperationSeconds
            | Self::MergeToProductionSeconds
            | Self::CommandSeconds
            | Self::OpenToMergeSeconds => &["p50", "p95"],
            Self::Tokens | Self::UnattributedTokens => {
                &["input", "output", "other_input", "other_output"]
            }
            Self::Cpu => &["busy"],
            Self::Memory => &["used"],
            Self::Requests => &[routes::TOTAL, routes::FAILED],
            Self::Commands | Self::ScheduleRuns => runs::GROUPS,
            Self::ScheduleRunSeconds => &["longest"],
            Self::DatabaseConnections => &[databases::USED],
            Self::SlowQueries => &[routes::TOTAL],
            Self::ProcessRestarts => &[routes::TOTAL],
            Self::ProcessCpu | Self::ProcessMemory => &["highest"],
            Self::OpenPullRequests => &["open"],
            Self::PullRequests => &["opened", "merged"],
        }
    }
}

/// What an answer leaves out, because its series cannot be split to what the question reaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Omission {
    /// Operations on several nodes, which count for none of them.
    MultiNodeOperations,
    /// The times of Operations, which are counted by kind only.
    OperationSeconds,
    /// Tokens, which are counted by provider and model only.
    Tokens,
}

/// How long a question looks back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Period {
    /// 24 buckets of an hour.
    #[serde(rename = "24h")]
    Day,
    /// 56 buckets of three hours.
    #[serde(rename = "7d")]
    Week,
    /// 30 buckets of a UTC day.
    #[serde(rename = "30d")]
    Month,
}

impl Period {
    /// The period called `name`, one of `24h`, `7d` and `30d`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "24h" => Some(Self::Day),
            "7d" => Some(Self::Week),
            "30d" => Some(Self::Month),
            _ => None,
        }
    }

    /// How many buckets the period has.
    #[must_use]
    pub const fn buckets(self) -> i32 {
        match self {
            Self::Day => 24,
            Self::Week => 56,
            Self::Month => 30,
        }
    }

    /// How long one bucket is. Each starts at a multiple of that in UTC.
    #[must_use]
    pub const fn bucket(self) -> TimeDelta {
        match self {
            Self::Day => TimeDelta::hours(1),
            Self::Week => TimeDelta::hours(3),
            Self::Month => TimeDelta::days(1),
        }
    }

    /// How long the period is.
    #[must_use]
    pub fn length(self) -> TimeDelta {
        self.bucket() * self.buckets()
    }

    /// The current window of a question that ends at `end`. Its last bucket is the one that the end is in, as far as it has come.
    /// An end on a boundary ends the bucket before it.
    #[must_use]
    pub fn current(self, end: DateTime<Utc>) -> Window {
        let end = floor(end, TimeDelta::milliseconds(1));
        let step = self.bucket();
        let last = floor(end, step);
        let whole = if last < end { last + step } else { end };
        Window {
            start: whole - self.length(),
            end,
        }
    }

    /// The same window one period earlier: as much time has passed in it, up to the same point of its last bucket.
    #[must_use]
    pub fn previous(self, end: DateTime<Utc>) -> Window {
        let current = self.current(end);
        Window {
            start: current.start - self.length(),
            end: current.end - self.length(),
        }
    }
}

/// A span of time: its start, and its end that the next one begins with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

impl Window {
    /// Its parts between the multiples of `step` in UTC. The last one ends with the window, so it can be shorter.
    #[must_use]
    pub fn split(self, step: TimeDelta) -> Vec<Self> {
        let mut parts = Vec::new();
        let mut start = self.start;
        while start < self.end {
            let end = (floor(start, step) + step).min(self.end);
            parts.push(Self { start, end });
            start = end;
        }
        parts
    }
}

/// The last multiple of `step` in UTC up to `at`.
fn floor(at: DateTime<Utc>, step: TimeDelta) -> DateTime<Utc> {
    let past = at.timestamp_millis().rem_euclid(step.num_milliseconds());
    at - TimeDelta::milliseconds(past)
        - TimeDelta::nanoseconds(i64::from(at.timestamp_subsec_nanos() % 1_000_000))
}

/// What the Dashboard asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub scope: Scope,
    /// The epoch of the Hub's counters in which [`Self::scope`] was found to be the resource. A Project's ID counts in no other.
    pub epoch: Uuid,
    /// What [`Self::scope`] reaches for the caller.
    pub reach: Reach,
    /// Where the period ends, to the millisecond.
    pub end: DateTime<Utc>,
    pub period: Period,
}

impl Query {
    /// The metrics of an answer, in their order.
    #[must_use]
    pub fn metrics(&self) -> Vec<Metric> {
        let Reach {
            fleet,
            projects,
            machines,
        } = &self.reach;
        let mut metrics = Vec::new();
        if *fleet || !projects.is_empty() {
            metrics.extend([
                Metric::ProductionDeploys,
                Metric::DeliveredMerges,
                Metric::MergeToProductionSeconds,
                Metric::TaskResults,
            ]);
        }
        if *fleet || !machines.is_empty() {
            metrics.push(Metric::Operations);
        }
        if *fleet {
            metrics.extend([
                Metric::OperationSeconds,
                Metric::Tokens,
                Metric::UnattributedTokens,
            ]);
        }
        metrics
    }

    /// What an answer leaves out.
    #[must_use]
    pub const fn omitted(&self) -> &'static [Omission] {
        if self.reach.fleet {
            &[]
        } else {
            &[
                Omission::MultiNodeOperations,
                Omission::OperationSeconds,
                Omission::Tokens,
            ]
        }
    }

    /// The current window ([`Period::current`]).
    #[must_use]
    pub fn current(&self) -> Window {
        self.period.current(self.end)
    }

    /// The same window one period earlier ([`Period::previous`]).
    #[must_use]
    pub fn previous(&self) -> Window {
        self.period.previous(self.end)
    }
}

/// How much of a span was observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    /// All of it.
    Complete,
    /// Part of it. The value holds only what was observed.
    Incomplete,
    /// Nothing that a value can be made of.
    Gap,
}

/// Why a span is not completely observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// Prometheus has fewer scrapes of the counters than it takes. It keeps none from before Metrics ran or past its retention.
    MissedScrapes,
    /// The counters were scraped, and did not have this one, or only for a part of the span.
    Absent,
    /// A counter already stood above zero when it was first seen. That balance is in no value.
    UnknownStart,
    /// A counter went back. What it stood at afterwards is in no value.
    Reset,
    /// The exporter of the machine went to another port. What passed between the last scrape of one and the first of the other
    /// is in no value.
    Moved,
    /// The counters started again after a database restore, or come from another address.
    Restored,
    /// The span has only begun, and no scrape took place in it yet.
    Pending,
    /// Nothing finished in the span, so there is no time that it took.
    NoEvents,
    /// The database server was measured, and does not tell this. Nothing is missing: no answer could have it.
    NotTold,
    /// The answer took too long.
    TimedOut,
    /// There was more to read than one answer may take.
    TooLarge,
    /// The node or its Prometheus gave no answer that can be read.
    Unavailable,
    /// It is known about the whole fleet only, which the question does not reach. Nothing is missing: no answer could have it.
    FleetAccessRequired,
    /// The repository was connected after the span began, and nobody knows all that happened in it before. Only the Hub's own read of
    /// pull requests says this and the next one.
    NotConnected,
    /// GitHub's rate limit keeps the Hub from reading what happened since its last complete read.
    RateLimited,
    /// GitHub refused the Hub. The Hub's own read of CI jobs says this of a limit too.
    Refused,
    /// The Hub did not read GitHub for that time, or no longer keeps what it read. Only the Hub's own read of CI jobs says this.
    Unread,
}

/// What was counted in a span, and how much of the span that covers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Count {
    /// The estimated count, with its fraction. `None` exactly in a [`Coverage::Gap`].
    pub value: Option<f64>,
    pub coverage: Coverage,
    /// Empty exactly when the coverage is complete.
    pub reasons: BTreeSet<Reason>,
}

impl Count {
    /// The count of a span with `value` observed in it, and what kept the rest from being observed.
    #[must_use]
    pub fn new(value: Option<f64>, reasons: BTreeSet<Reason>) -> Self {
        let coverage = match value {
            None => Coverage::Gap,
            Some(_) if reasons.is_empty() => Coverage::Complete,
            Some(_) => Coverage::Incomplete,
        };
        Self {
            value,
            coverage,
            reasons,
        }
    }

    /// The count of the span that `parts` make up. One that is a gap adds its reasons and no zero.
    #[must_use]
    pub fn total(parts: &[Self]) -> Self {
        Self::new(
            parts
                .iter()
                .filter_map(|part| part.value)
                .reduce(|a, b| a + b),
            parts.iter().flat_map(|part| part.reasons.clone()).collect(),
        )
    }

    /// The highest of `parts`. One that is a gap adds its reasons and no zero.
    #[must_use]
    pub fn highest<'a>(parts: impl Iterator<Item = &'a Self>) -> Self {
        let (mut value, mut reasons) = (None, BTreeSet::new());
        for part in parts {
            value = value.into_iter().chain(part.value).reduce(f64::max);
            reasons.extend(&part.reasons);
        }
        Self::new(value, reasons)
    }

    /// The mean over the span that `parts` make up, each by its length. One that is a gap adds its reasons and no zero.
    #[must_use]
    pub fn mean(parts: &[(Window, Self)]) -> Self {
        let (mut sum, mut length) = (0.0, 0.0);
        for (window, part) in parts {
            if let Some(value) = part.value {
                let own = (window.end - window.start).num_milliseconds() as f64;
                sum += value * own;
                length += own;
            }
        }
        Self::new(
            (length > 0.0).then(|| sum / length),
            parts
                .iter()
                .flat_map(|(_, part)| part.reasons.clone())
                .collect(),
        )
    }

    /// The value, when it is of the whole span.
    fn complete(&self) -> Option<f64> {
        self.value.filter(|_| self.coverage == Coverage::Complete)
    }

    /// Whether the value and its coverage say the same.
    fn sound(&self) -> bool {
        *self == Self::new(self.value, self.reasons.clone())
            && (self.value.is_some() || !self.reasons.is_empty())
    }
}

/// The `percent`th percentile of `sorted` values by nearest rank: one of them, that at least as many percent do not exceed.
#[must_use]
pub fn nearest_rank(sorted: &[i64], percent: usize) -> Option<i64> {
    let rank = (sorted.len() * percent).div_ceil(100);
    sorted.get(rank.checked_sub(1)?).copied()
}

/// One bucket of the current window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bucket {
    #[serde(flatten)]
    pub window: Window,
    /// Whether the window ends before the bucket does.
    pub partial: bool,
    #[serde(flatten)]
    pub count: Count,
}

/// How the current window compares with the previous one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Change {
    /// The current number less the previous one.
    pub difference: f64,
    /// The difference as a share of the previous number. `None` when that is zero.
    pub ratio: Option<f64>,
}

impl Change {
    /// The change between two complete counts. There is none when either misses anything.
    #[must_use]
    pub fn between(previous: &Count, current: &Count) -> Option<Self> {
        Some(Self::of(previous.complete()?, current.complete()?))
    }

    /// The change between the counts of two windows, by the hours of each. The average of the complete ones stands for all.
    #[must_use]
    pub fn between_totals(
        previous: &[(Window, Count)],
        current: &[(Window, Count)],
    ) -> Option<Self> {
        let estimate = |hours| {
            let (complete, share) = comparable(hours)?;
            let sum: f64 = complete.iter().filter_map(|(_, one)| one.value).sum();
            Some(sum / share)
        };
        Some(Self::of(estimate(previous)?, estimate(current)?))
    }

    /// The change between the means of two windows, by the complete ones of the buckets of each.
    #[must_use]
    pub fn between_means(
        previous: &[(Window, Count)],
        current: &[(Window, Count)],
    ) -> Option<Self> {
        let estimate = |buckets| Count::mean(&comparable(buckets)?.0).value;
        Some(Self::of(estimate(previous)?, estimate(current)?))
    }

    /// The change between the highest of the complete ones of the parts of two windows.
    #[must_use]
    pub fn between_highest(
        previous: &[(Window, Count)],
        current: &[(Window, Count)],
    ) -> Option<Self> {
        let estimate = |parts| {
            let (complete, _) = comparable(parts)?;
            complete
                .iter()
                .filter_map(|(_, one)| one.value)
                .reduce(f64::max)
        };
        Some(Self::of(estimate(previous)?, estimate(current)?))
    }

    fn of(previous: f64, current: f64) -> Self {
        let difference = current - previous;
        Self {
            difference,
            ratio: (previous > 0.0).then(|| difference / previous),
        }
    }
}

/// The complete ones of the `parts` of a window and their share of its length, when that is enough to compare it. No window with
/// a restored database is compared.
fn comparable(parts: &[(Window, Count)]) -> Option<(Vec<(Window, Count)>, f64)> {
    let length = |parts: &[(Window, Count)]| {
        let lengths = parts.iter().map(|(window, _)| window.end - window.start);
        lengths.sum::<TimeDelta>().num_milliseconds() as f64
    };
    let complete = parts.iter().filter(|(_, one)| one.complete().is_some());
    let complete: Vec<_> = complete.cloned().collect();
    let share = length(&complete) / length(parts);
    let restored = |(_, one): &(Window, Count)| one.reasons.contains(&Reason::Restored);
    (share >= COMPARABLE && !parts.iter().any(restored)).then_some((complete, share))
}

/// One group of a metric.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Series {
    pub metric: Metric,
    /// One of [`Metric::groups`].
    pub group: String,
    /// The buckets of the current window, oldest first.
    pub buckets: Vec<Bucket>,
    /// Those of the previous window, each exactly a period before the one at its place in [`Self::buckets`]. The last one is as
    /// partial as that is.
    pub earlier: Vec<Count>,
    /// All of the current window.
    pub current: Count,
    /// All of the previous window.
    pub previous: Count,
    /// `None` when either window misses too much.
    pub change: Option<Change>,
}

impl Series {
    /// The series of `metric` and `group` for `query`, whose buckets and windows `count` finds. It compares complete windows only.
    #[must_use]
    pub fn build(
        query: &Query,
        metric: Metric,
        group: &str,
        count: impl Fn(Window) -> Count,
    ) -> Self {
        Self::over(query.period, query.end, metric, group, count)
    }

    /// As [`Self::build`], for any question about `period` up to `end`.
    #[must_use]
    pub fn over(
        period: Period,
        end: DateTime<Utc>,
        metric: Metric,
        group: &str,
        count: impl Fn(Window) -> Count,
    ) -> Self {
        let step = period.bucket();
        let (current, previous) = (period.current(end), period.previous(end));
        let buckets = current.split(step).into_iter();
        let buckets = buckets.map(|window| Bucket {
            window,
            partial: window.end - window.start < step,
            count: count(window),
        });
        let earlier = previous.split(step).into_iter().map(&count);
        let (current, previous) = (count(current), count(previous));
        Self {
            metric,
            group: group.to_owned(),
            buckets: buckets.collect(),
            earlier: earlier.collect(),
            change: Change::between(&previous, &current),
            current,
            previous,
        }
    }

    /// Every count of it: each bucket of both windows, and the windows.
    fn counts(&self) -> impl Iterator<Item = &Count> {
        let buckets = self.buckets.iter().map(|bucket| &bucket.count);
        let windows = [&self.current, &self.previous];
        buckets.chain(&self.earlier).chain(windows)
    }

    /// What it is about and the spans it has, without what was found in them.
    fn shape(&self) -> (Metric, &str, Vec<(Window, bool)>, usize) {
        let buckets = self.buckets.iter().map(|b| (b.window, b.partial));
        (
            self.metric,
            &self.group,
            buckets.collect(),
            self.earlier.len(),
        )
    }

    fn sound(&self) -> bool {
        self.counts().all(Count::sound)
            && compares_fairly(self.metric, self.change, &self.previous, &self.current)
    }
}

/// Why `own` are not the series of an answer that has the ones of `expected`, if so: there is more, something else, or one contradicts
/// itself.
fn misfit(own: &[Series], expected: &[Series]) -> Option<Reason> {
    let buckets = |all: &[Series]| {
        let buckets = all.iter().map(|one| one.buckets.len() + one.earlier.len());
        buckets.sum::<usize>()
    };
    if own.len() > expected.len() || buckets(own) > buckets(expected) {
        return Some(Reason::TooLarge);
    }
    let shapes = own.iter().map(Series::shape);
    let fits = shapes.eq(expected.iter().map(Series::shape)) && own.iter().all(Series::sound);
    (!fits).then_some(Reason::Unavailable)
}

/// Whether `change` can be the one of `metric` between the two windows. Complete ones have one, with a share exactly when there
/// is something to share, unless the metric goes on in another epoch, which can begin between them. Other windows can have one,
/// but no times, and none without a value or across a restore. How much they may miss and what the numbers are is the node's to
/// say: its decimals can come through JSON a little different.
fn compares_fairly(
    metric: Metric,
    change: Option<Change>,
    previous: &Count,
    current: &Count,
) -> bool {
    use Metric::{
        CommandSeconds, Commands, MergeToProductionSeconds, OperationSeconds, Operations,
        ScheduleRunSeconds, ScheduleRuns, Tokens, UnattributedTokens,
    };
    let times = matches!(
        metric,
        OperationSeconds | MergeToProductionSeconds | CommandSeconds | ScheduleRunSeconds
    );
    let goes_on = matches!(
        metric,
        Operations
            | OperationSeconds
            | Tokens
            | UnattributedTokens
            | Commands
            | CommandSeconds
            | ScheduleRuns
            | ScheduleRunSeconds
    );
    let whole = previous.complete().is_some() && current.complete().is_some();
    let restored = |count: &Count| count.reasons.contains(&Reason::Restored);
    match (change, previous.value, current.value) {
        (Some(change), Some(value), Some(_)) => {
            let shares = value > 0.0;
            // What the hours that are left out counted is in the value alone.
            let fits = change.ratio.is_some() == shares || (!whole && change.ratio.is_none());
            fits && (whole || !times) && !restored(previous) && !restored(current)
        }
        (change, ..) => change.is_none() && (goes_on || !whole),
    }
}

/// The final tokens of ended tasks that one model used, of every type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelTokens {
    pub provider: String,
    pub model: String,
    /// All of the current window.
    pub current: Count,
    /// All of the previous window.
    pub previous: Count,
    /// `None` when either window misses too much.
    pub change: Option<Change>,
}

/// The tokens by model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Models {
    /// By provider and model. Empty without any, and when they could not be read.
    pub found: Vec<ModelTokens>,
    /// Why they could not be read. Empty when they were, also when there are none.
    pub reasons: BTreeSet<Reason>,
}

impl Models {
    /// Models that could not be read, because of `reason`.
    #[must_use]
    pub fn gap(reason: Reason) -> Self {
        Self {
            found: Vec::new(),
            reasons: BTreeSet::from([reason]),
        }
    }

    fn sound(&self) -> bool {
        (self.found.is_empty() || self.reasons.is_empty())
            && self.found.iter().all(|one| {
                one.current.sound()
                    && one.previous.sound()
                    && compares_fairly(Metric::Tokens, one.change, &one.previous, &one.current)
            })
    }
}

/// What was counted in both windows, and how they compare.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Compared {
    /// All of the current window.
    pub current: Count,
    /// All of the previous window.
    pub previous: Count,
    /// `None` when either window misses too much.
    pub change: Option<Change>,
}

impl Compared {
    /// Nothing of either window, because of `reason`.
    #[must_use]
    pub fn gap(reason: Reason) -> Self {
        let gap = Count::new(None, BTreeSet::from([reason]));
        Self {
            current: gap.clone(),
            previous: gap,
            change: None,
        }
    }

    /// Both windows, unless no answer could have them.
    fn counts(&self) -> impl Iterator<Item = &Count> {
        let refused = |one: &Count| one.reasons.contains(&Reason::FleetAccessRequired);
        [&self.current, &self.previous]
            .into_iter()
            .filter(move |one| !refused(one))
    }

    fn sound(&self, metric: Metric) -> bool {
        self.current.sound()
            && self.previous.sound()
            && compares_fairly(metric, self.change, &self.previous, &self.current)
    }
}

/// What one Project got done.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectResults {
    /// Its number within [`Query::epoch`].
    pub id: i64,
    /// The `completed` ones of [`Metric::TaskResults`].
    pub completed_tasks: Compared,
    /// The `succeeded` ones of [`Metric::ProductionDeploys`].
    pub succeeded_deploys: Compared,
}

impl ProjectResults {
    fn counts(&self) -> impl Iterator<Item = &Count> {
        let both = [&self.completed_tasks, &self.succeeded_deploys];
        both.into_iter()
            .flat_map(|one| [&one.current, &one.previous])
    }
}

/// The Projects in which a task was completed or a production deploy succeeded, in either window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Projects {
    /// At most [`MAX_PROJECTS`] of [`Reach::projects`], those with most in the current window first.
    pub found: Vec<ProjectResults>,
    /// Whether [`Reach::projects`] has more of them.
    pub more: bool,
    /// Why the tasks, the deploys or both could not be read. When only one could, [`Self::found`] has what that says, and a gap
    /// with the reason for the other.
    pub reasons: BTreeSet<Reason>,
}

impl Projects {
    /// The Projects of `query` when they could not be read, because of `reason`. One that reaches none misses nothing.
    #[must_use]
    pub fn gap(query: &Query, reason: Reason) -> Self {
        let missed = (!query.reach.projects.is_empty()).then_some(reason);
        Self {
            reasons: missed.into_iter().collect(),
            ..Self::default()
        }
    }

    /// Whether these can be the ones that `query` reaches.
    fn sound(&self, query: &Query) -> bool {
        let reached: BTreeSet<_> = query.reach.projects.iter().collect();
        let own: BTreeSet<_> = self.found.iter().map(|one| &one.id).collect();
        own.len() == self.found.len()
            && own.is_subset(&reached)
            && (!self.more || self.found.len() == MAX_PROJECTS)
            && (self.reasons.is_empty() || !reached.is_empty())
            && self.found.iter().all(|one| {
                one.completed_tasks.sound(Metric::TaskResults)
                    && one.succeeded_deploys.sound(Metric::ProductionDeploys)
            })
    }
}

/// How the finished Operations of one kind went.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KindResults {
    /// As the Operations have it, or `other` for all that came after the first ones that the Hub keeps apart.
    pub kind: String,
    /// Those of [`Metric::Operations`] with any status.
    pub finished: Compared,
    /// Those with the status `failed`.
    pub failed: Compared,
    /// The median of [`Metric::OperationSeconds`], of what was observed in the window.
    pub p50: Compared,
    /// The 95th percentile, likewise.
    pub p95: Compared,
}

impl KindResults {
    fn all(&self) -> [&Compared; 4] {
        [&self.finished, &self.failed, &self.p50, &self.p95]
    }
}

/// The kinds of the Operations that finished in either window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperationKinds {
    /// At most [`MAX_KINDS`] of those that ran where the question reaches: those with most failures in the current window first,
    /// and of these the ones with the highest 95th percentile.
    pub found: Vec<KindResults>,
    /// Whether more of them ran there.
    pub more: bool,
    /// The mean of [`Metric::OperationSeconds`] over all kinds, also those that are not in [`Self::found`].
    pub mean: Compared,
    /// Why the numbers, the times or both could not be read. When only one could, [`Self::found`] has what that says, and a gap
    /// with the reason for the other. That times need the whole fleet is no such reason: they say it themselves.
    pub reasons: BTreeSet<Reason>,
}

impl OperationKinds {
    /// The kinds of `query` when they could not be read, because of `reason`. One that reaches no node misses nothing.
    #[must_use]
    pub fn gap(query: &Query, reason: Reason) -> Self {
        let missed = Self::reached(query).then_some(reason);
        Self {
            found: Vec::new(),
            more: false,
            mean: Self::unread_times(query, reason),
            reasons: missed.into_iter().collect(),
        }
    }

    /// Whether `query` reaches any Operation.
    #[must_use]
    pub fn reached(query: &Query) -> bool {
        query.reach.fleet || !query.reach.machines.is_empty()
    }

    /// A time that could not be read because of `reason`, or that `query` may not have.
    #[must_use]
    pub fn unread_times(query: &Query, reason: Reason) -> Compared {
        Compared::gap(if query.reach.fleet {
            reason
        } else {
            Reason::FleetAccessRequired
        })
    }

    /// Every count that an answer can have. A time that needs the whole fleet is none.
    fn counts(&self) -> impl Iterator<Item = &Count> {
        let kinds = self.found.iter().flat_map(KindResults::all);
        kinds.chain([&self.mean]).flat_map(Compared::counts)
    }

    /// Whether these can be the ones that `query` reaches. Which kinds ran there only the node knows.
    fn sound(&self, query: &Query) -> bool {
        let names: BTreeSet<_> = self.found.iter().map(|one| &one.kind).collect();
        let refused = Compared::gap(Reason::FleetAccessRequired);
        let time = |one: &Compared| {
            if query.reach.fleet {
                one.sound(Metric::OperationSeconds) && one.counts().count() == 2
            } else {
                *one == refused
            }
        };
        names.len() == self.found.len()
            && (!self.more || self.found.len() == MAX_KINDS)
            && (Self::reached(query) || (self.found.is_empty() && self.reasons.is_empty()))
            && !self.reasons.contains(&Reason::FleetAccessRequired)
            && time(&self.mean)
            && self.found.iter().all(|one| {
                let numbers = [&one.finished, &one.failed];
                numbers.iter().all(|both| both.sound(Metric::Operations))
                    && time(&one.p50)
                    && time(&one.p95)
            })
    }
}

/// Why nothing is said about when a volume is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoForecast {
    /// Its size changed within the week, so what was available before says nothing about now.
    Resized,
    /// An hour of the week before has no scrape of it.
    MissingHistory,
    /// It does not grow, or so slowly that it takes more than a year to fill.
    NotGrowing,
}

/// When a volume is full if it goes on as in the week before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Forecast {
    Full { at: DateTime<Utc> },
    None { reason: NoForecast },
}

/// A file system that keeps its data over a restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Volume {
    pub mountpoint: String,
    pub size_bytes: f64,
    /// What is left for anyone but root.
    pub available_bytes: f64,
    /// The share in use of what is in use and available, from 0 to 1.
    pub used: f64,
    pub forecast: Forecast,
}

/// The fullest volume of a machine as the current window ends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Disk {
    pub fullest: Option<Volume>,
    /// Why there is none. Empty exactly when there is one.
    pub reasons: BTreeSet<Reason>,
}

impl Disk {
    /// No volume, because of `reason`.
    #[must_use]
    pub fn gap(reason: Reason) -> Self {
        Self {
            fullest: None,
            reasons: BTreeSet::from([reason]),
        }
    }
}

/// How busy one machine is.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MachineUse {
    pub id: Uuid,
    /// The last scrape of its exporter before the current window ends. `None` when there was none in the five minutes before.
    pub newest_scrape: Option<DateTime<Utc>>,
    /// [`Metric::Cpu`]. A window has the mean of its buckets.
    pub cpu: Series,
    /// [`Metric::Memory`], likewise.
    pub memory: Series,
    pub disk: Disk,
}

impl MachineUse {
    /// `machine` when nothing could be read about it.
    #[must_use]
    pub fn gap(query: &Query, machine: &Machine, reason: Reason) -> Self {
        let gap = |metric: Metric| {
            Series::build(query, metric, metric.groups()[0], |_| {
                Count::new(None, BTreeSet::from([reason]))
            })
        };
        Self {
            id: machine.id,
            newest_scrape: None,
            cpu: gap(Metric::Cpu),
            memory: gap(Metric::Memory),
            disk: Disk::gap(reason),
        }
    }

    fn sound(&self) -> bool {
        self.cpu.sound()
            && self.memory.sound()
            && self.disk.fullest.is_some() == self.disk.reasons.is_empty()
    }
}

/// The answer to a [`Query`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    pub scope: Scope,
    pub period: Period,
    pub current: Window,
    pub previous: Window,
    /// The last scrape of the counters before the current window ends. `None` when there was none in the five minutes before.
    pub newest_scrape: Option<DateTime<Utc>>,
    /// Every group of every metric, in the order of [`Query::metrics`] and [`Metric::groups`].
    pub series: Vec<Series>,
    /// What each model used. `None` exactly when [`Omission::Tokens`] says that it is left out.
    pub models: Option<Models>,
    /// What got done in each Project. `None` when the node did not say: its agent is older than this list. That is not the answer
    /// that there are none, and the rest stands without it.
    pub projects: Option<Projects>,
    /// How the Operations of each kind went. `None` as for [`Self::projects`]: the node's agent is older than this list.
    pub operation_kinds: Option<OperationKinds>,
    /// The machines, in the order of [`Reach::machines`].
    pub machines: Vec<MachineUse>,
    /// What is left out, as [`Query::omitted`] says.
    pub omitted: Vec<Omission>,
}

impl Reply {
    /// The answer to `query` whose spans `count` finds, by metric and group. Its models, Projects, kinds and machines are
    /// gaps.
    #[must_use]
    pub fn assemble(
        query: &Query,
        newest_scrape: Option<DateTime<Utc>>,
        count: impl Fn(Metric, &str, Window) -> Count,
    ) -> Self {
        let mut series = Vec::new();
        for metric in query.metrics() {
            for &group in metric.groups() {
                let own = |window| count(metric, group, window);
                series.push(Series::build(query, metric, group, own));
            }
        }
        let machines = query.reach.machines.iter();
        let machines = machines.map(|one| MachineUse::gap(query, one, Reason::Unavailable));
        Self {
            scope: query.scope,
            period: query.period,
            current: query.current(),
            previous: query.previous(),
            newest_scrape,
            series,
            models: query.reach.fleet.then(|| Models::gap(Reason::Unavailable)),
            projects: Some(Projects::gap(query, Reason::Unavailable)),
            operation_kinds: Some(OperationKinds::gap(query, Reason::Unavailable)),
            machines: machines.collect(),
            omitted: query.omitted().to_vec(),
        }
    }

    /// As [`Self::assemble`], with each span added up from what `count` finds in its whole hours and what is left at its end,
    /// whatever the period's buckets are.
    #[must_use]
    pub fn build(
        query: &Query,
        newest_scrape: Option<DateTime<Utc>>,
        count: impl Fn(Metric, &str, Window) -> Count,
    ) -> Self {
        Self::assemble(query, newest_scrape, |metric, group, window| {
            let hours = window.split(TimeDelta::hours(1)).into_iter();
            let counts: Vec<_> = hours.map(|hour| count(metric, group, hour)).collect();
            Count::total(&counts)
        })
    }

    /// The answer to `query` when nothing could be read: every bucket is there, as a gap.
    #[must_use]
    pub fn gap(query: &Query, reason: Reason) -> Self {
        let mut reply = Self::assemble(query, None, |_, _, _| {
            Count::new(None, BTreeSet::from([reason]))
        });
        let machines = query.reach.machines.iter();
        reply.models = query.reach.fleet.then(|| Models::gap(reason));
        reply.projects = Some(Projects::gap(query, reason));
        reply.operation_kinds = Some(OperationKinds::gap(query, reason));
        reply.machines = machines
            .map(|one| MachineUse::gap(query, one, reason))
            .collect();
        reply
    }

    /// All of its series, with those of the machines.
    fn every_series(&self) -> impl Iterator<Item = &Series> {
        let machines = self.machines.iter();
        let machines = machines.flat_map(|machine| [&machine.cpu, &machine.memory]);
        self.series.iter().chain(machines)
    }

    /// Every count of it, in both windows: those of all series, with the machines', and those of each model, Project and kind.
    /// Whoever says how much of the answer is known looks at all of these, at [`Models::reasons`], at [`Projects::reasons`], at
    /// [`OperationKinds::reasons`] and at each [`Disk`].
    pub fn counts(&self) -> impl Iterator<Item = &Count> {
        let models = self.models.iter().flat_map(|models| &models.found);
        let models = models.flat_map(|model| [&model.current, &model.previous]);
        let projects = self.projects.iter().flat_map(|all| &all.found);
        let projects = projects.flat_map(ProjectResults::counts);
        let series = self.every_series().flat_map(Series::counts);
        let kinds = self.operation_kinds.iter().flat_map(OperationKinds::counts);
        series.chain(models).chain(projects).chain(kinds)
    }

    /// Why this is no answer to `query`, if so: it has more than one may have, is about something else, or contradicts itself.
    #[must_use]
    pub fn fault(&self, query: &Query) -> Option<Reason> {
        let expected = Self::gap(query, Reason::Unavailable);
        let size = |reply: &Self| {
            let buckets = reply
                .every_series()
                .map(|one| one.buckets.len() + one.earlier.len());
            (reply.every_series().count(), buckets.sum::<usize>())
        };
        let ((series, buckets), (most_series, most_buckets)) = (size(self), size(&expected));
        let models = self.models.as_ref().map_or(0, |models| models.found.len());
        let projects = self.projects.as_ref().map_or(0, |all| all.found.len());
        let kinds = self.operation_kinds.as_ref();
        let kinds = kinds.map_or(0, |all| all.found.len());
        if series > most_series
            || buckets > most_buckets
            || models > MAX_MODELS
            || projects > MAX_PROJECTS
            || kinds > MAX_KINDS
        {
            return Some(Reason::TooLarge);
        }
        let same = (self.scope, self.period, self.current, self.previous)
            == (
                expected.scope,
                expected.period,
                expected.current,
                expected.previous,
            )
            && self.omitted == expected.omitted
            && self.models.is_some() == query.reach.fleet
            && self.series.len() == expected.series.len()
            && self
                .machines
                .iter()
                .map(|machine| machine.id)
                .eq(expected.machines.iter().map(|machine| machine.id))
            && self
                .every_series()
                .map(Series::shape)
                .eq(expected.every_series().map(Series::shape));
        let sound = self.series.iter().all(Series::sound)
            && self.machines.iter().all(MachineUse::sound)
            && self.models.iter().all(Models::sound)
            && self.projects.iter().all(|all| all.sound(query))
            && self.operation_kinds.iter().all(|all| all.sound(query));
        (!same || !sound).then_some(Reason::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn query(period: Period, end: &str) -> Query {
        Query {
            scope: Scope::Project { id: 7 },
            epoch: Uuid::from_u128(1),
            reach: Reach {
                projects: vec![7],
                ..Reach::default()
            },
            end: end.parse().unwrap(),
            period,
        }
    }

    /// All that a caller with access to the whole fleet, or to one Project and one machine of it, asks about.
    fn granted(fleet: bool) -> Query {
        Query {
            scope: Scope::Granted,
            reach: Reach {
                fleet,
                projects: vec![7],
                machines: vec![Machine {
                    id: Uuid::from_u128(9),
                    name: "app-dev".into(),
                    address: Some(Ipv4Addr::new(10, 44, 0, 9)),
                    since: DateTime::UNIX_EPOCH,
                }],
            },
            ..query(Period::Day, "2026-12-30T10:42:05Z")
        }
    }

    #[test]
    fn only_the_whole_fleet_gets_what_names_no_single_resource() {
        let limited = granted(false);
        assert_eq!(
            limited.metrics(),
            [
                Metric::ProductionDeploys,
                Metric::DeliveredMerges,
                Metric::MergeToProductionSeconds,
                Metric::TaskResults,
                Metric::Operations
            ]
        );
        let complete = |_: Metric, _: &str, _| Count::new(Some(1.0), BTreeSet::new());
        let mut reply = Reply::build(&limited, None, complete);
        assert_eq!(reply.fault(&limited), None);
        assert_eq!(
            json!(reply.omitted),
            json!(["multi_node_operations", "operation_seconds", "tokens"])
        );
        // An answer with more than its question reaches is none.
        let fleet = granted(true);
        let all = Reply::build(&fleet, None, complete);
        assert_eq!((all.fault(&fleet), all.omitted.len()), (None, 0));
        assert_eq!(all.fault(&limited), Some(Reason::TooLarge));
        let one = Count::new(Some(5.0), BTreeSet::new());
        assert_eq!(reply.models, None);
        let model = ModelTokens {
            provider: "synthetic".into(),
            model: "one".into(),
            change: Change::between(&one, &one),
            previous: one.clone(),
            current: one,
        };
        let found = |found| Models {
            found,
            reasons: BTreeSet::new(),
        };
        reply.models = Some(found(vec![model]));
        assert_eq!(reply.fault(&limited), Some(Reason::Unavailable));
        let mut named = all.clone();
        named.models = reply.models.take();
        assert_eq!(named.fault(&fleet), None);
        // No model at all is another answer than models that could not be read, and neither can be both.
        named.models = Some(found(Vec::new()));
        assert_eq!(named.fault(&fleet), None);
        let gap = Reply::gap(&fleet, Reason::TimedOut);
        assert_eq!(gap.models, Some(Models::gap(Reason::TimedOut)));
        assert_ne!(gap.models, named.models);
        named.models = None;
        assert_eq!(named.fault(&fleet), Some(Reason::Unavailable));
        let one = Count::new(Some(5.0), BTreeSet::new());
        named.models = Some(Models {
            found: vec![ModelTokens {
                provider: "synthetic".into(),
                model: "one".into(),
                change: Change::between(&one, &one),
                previous: one.clone(),
                current: one,
            }],
            ..Models::gap(Reason::TimedOut)
        });
        assert_eq!(named.fault(&fleet), Some(Reason::Unavailable));
        reply.omitted.clear();
        assert_eq!(reply.fault(&limited), Some(Reason::Unavailable));

        // So is one about another machine.
        let mut other = all;
        other.machines[0].id = Uuid::from_u128(8);
        assert_eq!(other.fault(&fleet), Some(Reason::Unavailable));
        // Without any Project or node nothing is asked about either.
        let nothing = Query {
            reach: Reach::default(),
            ..limited
        };
        assert_eq!(nothing.metrics(), []);
    }

    /// An agent that does not know the list of Projects yet answers without it, and so does not say that there are none.
    #[test]
    fn an_answer_without_projects_keeps_the_rest() {
        let sent = include_str!("../tests/fixtures/dashboard-reply-before-projects.json");
        let reply: Reply = serde_json::from_str(sent).unwrap();
        assert_eq!((reply.series.len(), reply.machines.len()), (20, 3));
        let mut asked = granted(true);
        asked.end = "2026-12-30T10:00:00Z".parse().unwrap();
        let machine = asked.reach.machines[0].clone();
        asked.reach.machines = [1, 2, 3]
            .map(|id| Machine {
                id: Uuid::from_u128(id),
                ..machine.clone()
            })
            .into();
        assert_eq!(reply.fault(&asked), None);
        assert!(reply.counts().all(|one| one.coverage == Coverage::Complete));
        assert_eq!(reply.projects, None);
        // A part that a Hub does not know breaks nothing either.
        let more = sent.replacen('{', "{\"later\":{\"found\":[]},", 1);
        assert_eq!(serde_json::from_str::<Reply>(&more).unwrap(), reply);
    }

    /// As [`an_answer_without_projects_keeps_the_rest`], for an agent that does not know the kinds yet. The answer is the one that it
    /// sent, with its Projects.
    #[test]
    fn an_answer_without_kinds_keeps_the_rest() {
        let sent = include_str!("../tests/fixtures/dashboard-reply-before-operation-kinds.json");
        let reply: Reply = serde_json::from_str(sent).unwrap();
        assert_eq!((reply.series.len(), reply.machines.len()), (20, 3));
        assert_eq!(reply.projects.as_ref().unwrap().found.len(), 2);
        assert_eq!(reply.models.as_ref().unwrap().found.len(), 1);
        let mut asked = granted(true);
        asked.end = "2026-12-30T10:00:00Z".parse().unwrap();
        asked.reach.projects = vec![7, 8];
        let machine = asked.reach.machines[0].clone();
        asked.reach.machines = [1, 2, 3]
            .map(|id| Machine {
                id: Uuid::from_u128(id),
                ..machine.clone()
            })
            .into();
        assert_eq!(reply.fault(&asked), None);
        assert!(reply.counts().all(|one| one.coverage == Coverage::Complete));
        assert_eq!(reply.operation_kinds, None);
    }

    /// An answer has each kind once and no more than fit. Its times are the whole fleet's, and compare only complete windows.
    #[test]
    fn an_answer_gives_times_by_kind_to_the_whole_fleet_only() {
        let whole = |value| Count::new(Some(value), BTreeSet::new());
        let both = |value| Compared {
            current: whole(value),
            previous: whole(1.0),
            change: Change::between(&whole(1.0), &whole(value)),
        };
        let refused = || Compared::gap(Reason::FleetAccessRequired);
        let of = |count: usize, more, time: Compared| OperationKinds {
            found: (0..count)
                .map(|at| KindResults {
                    kind: format!("synthetic.{at}"),
                    finished: both(3.0),
                    failed: both(2.0),
                    p50: time.clone(),
                    p95: time.clone(),
                })
                .collect(),
            more,
            mean: time,
            reasons: BTreeSet::new(),
        };
        let fault = |query: &Query, kinds: OperationKinds| {
            let mut reply = Reply::build(query, None, |_, _, _| whole(1.0));
            reply.operation_kinds = Some(kinds);
            reply.fault(query)
        };
        let (fleet, part) = (granted(true), granted(false));
        let wrong = Some(Reason::Unavailable);
        for (name, query, kinds, expected) in [
            ("none", &fleet, of(0, false, both(4.0)), None),
            ("as many as fit", &fleet, of(20, true, both(4.0)), None),
            (
                "too many",
                &fleet,
                of(21, false, both(4.0)),
                Some(Reason::TooLarge),
            ),
            ("more without need", &fleet, of(19, true, both(4.0)), wrong),
            (
                "times that the fleet may have",
                &fleet,
                of(1, false, refused()),
                wrong,
            ),
            ("a part", &part, of(1, false, refused()), None),
            ("times for a part", &part, of(1, false, both(4.0)), wrong),
        ] {
            assert_eq!(fault(query, kinds), expected, "{name}");
        }
        let mut mean = of(1, false, refused());
        mean.mean = both(4.0);
        assert_eq!(fault(&part, mean), wrong);
        let mut twice = of(2, false, both(4.0));
        twice.found[1].kind = twice.found[0].kind.clone();
        assert_eq!(fault(&fleet, twice), wrong);

        // Each time can be known in part. Then it compares with nothing.
        let short = Compared {
            previous: Count::new(Some(1.0), BTreeSet::from([Reason::MissedScrapes])),
            change: None,
            ..both(4.0)
        };
        assert_eq!(fault(&fleet, of(1, false, short.clone())), None);
        let compared = Compared {
            change: both(4.0).change,
            ..short
        };
        let places: [fn(&mut OperationKinds) -> &mut Compared; 3] = [
            |kinds| &mut kinds.mean,
            |kinds| &mut kinds.found[0].p50,
            |kinds| &mut kinds.found[0].p95,
        ];
        for place in places {
            let mut kinds = of(1, false, both(4.0));
            *place(&mut kinds) = compared.clone();
            assert_eq!(fault(&fleet, kinds), wrong);
        }

        // What a part may not have is not missing. The numbers beside it can be.
        let mut reply = Reply::build(&part, None, |_, _, _| whole(1.0));
        let others = reply.counts().count();
        reply.operation_kinds = Some(of(1, false, refused()));
        assert_eq!(reply.counts().count() - others, 4);
        assert_eq!(
            (
                OperationKinds::gap(&part, Reason::TimedOut),
                Reply::gap(&part, Reason::TimedOut).fault(&part)
            ),
            (
                OperationKinds {
                    reasons: BTreeSet::from([Reason::TimedOut]),
                    ..of(0, false, refused())
                },
                None
            )
        );

        // A question that reaches no node has no kind, and misses none.
        let mut nowhere = part;
        nowhere.reach.machines.clear();
        assert_eq!(fault(&nowhere, of(0, false, refused())), None);
        assert_eq!(fault(&nowhere, of(1, false, refused())), wrong);
        let gap = Reply::gap(&nowhere, Reason::TimedOut);
        assert_eq!(gap.fault(&nowhere), None);
        assert_eq!(gap.operation_kinds, Some(of(0, false, refused())));
    }

    /// An answer names only Projects that its question reaches, each once, and no more than fit.
    #[test]
    fn an_answer_names_no_project_that_its_question_does_not_reach() {
        let mut asked = granted(false);
        asked.reach.projects = (1..=21).collect();
        let whole = |value| Count::new(Some(value), BTreeSet::new());
        let both = |value| Compared {
            current: whole(value),
            previous: whole(1.0),
            change: Change::between(&whole(1.0), &whole(value)),
        };
        let of = |ids: std::ops::RangeInclusive<i64>, more| Projects {
            found: ids
                .map(|id| ProjectResults {
                    id,
                    completed_tasks: both(3.0),
                    succeeded_deploys: both(2.0),
                })
                .collect(),
            more,
            reasons: BTreeSet::new(),
        };
        let fault = |query: &Query, projects: Projects| {
            let mut reply = Reply::build(query, None, |_, _, _| whole(1.0));
            reply.projects = Some(projects);
            reply.fault(query)
        };
        let refused = Some(Reason::Unavailable);
        for (name, projects, expected) in [
            ("none", Projects::default(), None),
            ("as many as fit", of(1..=20, true), None),
            ("too many", of(1..=21, false), Some(Reason::TooLarge)),
            ("one of others", of(21..=22, false), refused),
            ("more without need", of(1..=19, true), refused),
        ] {
            assert_eq!(fault(&asked, projects), expected, "{name}");
        }
        let mut twice = of(1..=2, false);
        twice.found[1].id = 1;
        assert_eq!(fault(&asked, twice), refused);
        let mut unequal = of(1..=1, false);
        unequal.found[0].succeeded_deploys.change = None;
        assert_eq!(fault(&asked, unequal), refused);
        // One counter that could not be read is a gap with the reason beside the other.
        let mut partly = of(1..=1, false);
        let gap = Count::new(None, BTreeSet::from([Reason::TimedOut]));
        partly.reasons = gap.reasons.clone();
        partly.found[0].succeeded_deploys = Compared {
            current: gap.clone(),
            previous: gap,
            change: None,
        };
        assert_eq!(fault(&asked, partly), None);

        // Also the whole fleet has only those that the Hub has. A question that reaches none has none, and misses nothing.
        let fleet = granted(true);
        assert_eq!(fault(&fleet, of(7..=7, false)), None);
        assert_eq!(fault(&fleet, of(8..=8, false)), refused);
        asked.reach.projects.clear();
        let gap = Reply::gap(&asked, Reason::TimedOut);
        assert_eq!(
            (&gap.projects, gap.fault(&asked)),
            (&Some(Projects::default()), None)
        );
        assert_eq!(
            fault(&asked, Projects::gap(&fleet, Reason::TimedOut)),
            refused
        );
    }

    #[test]
    fn a_mean_weighs_its_parts_by_their_length_and_takes_no_gap_for_zero() {
        let at = |hour: u32| format!("2026-12-30T{hour:02}:00:00Z").parse().unwrap();
        let part = |start, end, value, reason: Option<Reason>| {
            let window = Window {
                start: at(start),
                end: at(end),
            };
            (window, Count::new(value, reason.into_iter().collect()))
        };
        let long = part(0, 3, Some(0.2), None);
        let short = part(3, 4, Some(0.6), None);
        let whole = Count::mean(&[long.clone(), short]);
        assert!((whole.value.unwrap() - 0.3).abs() < 1e-12);
        assert_eq!(whole.coverage, Coverage::Complete);
        let gap = part(3, 4, None, Some(Reason::MissedScrapes));
        let rest = Count::mean(&[long, gap.clone()]);
        assert!((rest.value.unwrap() - 0.2).abs() < 1e-12);
        assert_eq!(rest.coverage, Coverage::Incomplete);
        assert_eq!(Count::mean(&[gap]).coverage, Coverage::Gap);
    }

    #[test]
    fn windows_compare_by_their_complete_hours() {
        // Two counts in each hour, and in the one in progress as many for its length. The first `missed` hours miss something.
        let hours = |window: Window, missed: usize, value: Option<f64>, reason| {
            let hours = window.split(TimeDelta::hours(1)).into_iter().enumerate();
            let hours = hours.map(|(at, hour)| {
                let length = (hour.end - hour.start).as_seconds_f64() / 3600.0;
                let count = if at < missed {
                    Count::new(value, BTreeSet::from([reason]))
                } else {
                    Count::new(Some(2.0 * length), BTreeSet::new())
                };
                (hour, count)
            });
            hours.collect::<Vec<_>>()
        };
        for (period, most) in [(Period::Day, 1), (Period::Week, 8), (Period::Month, 35)] {
            // In the middle of an hour, and just after one began.
            for end in ["2026-12-30T10:42:05Z", "2026-12-30T09:00:05Z"] {
                let asked = query(period, end);
                let (now, before) = (asked.current(), asked.previous());
                let whole = hours(now, 0, None, Reason::Absent);
                for reason in [
                    Reason::MissedScrapes,
                    Reason::Reset,
                    Reason::UnknownStart,
                    Reason::Absent,
                    Reason::Restored,
                ] {
                    for value in [None, Some(70.0)] {
                        for (missed, compared) in [(most, true), (most + 1, false)] {
                            let short = hours(before, missed, value, reason);
                            let compared = compared && reason != Reason::Restored;
                            for (previous, current) in [(&short, &whole), (&whole, &short)] {
                                let case = format!("{period:?} {end} {missed} {reason:?}");
                                let change = Change::between_totals(previous, current);
                                assert_eq!(change.is_some(), compared, "{case}");
                                let same = |change: Change| change.difference.abs() < 1e-9;
                                assert!(change.is_none_or(same), "{case}: {change:?}");
                                let change = Change::between_means(previous, current);
                                assert_eq!(change.is_some(), compared, "{case}");
                            }
                        }
                    }
                }
            }
        }
    }

    /// Times compare between complete windows only, and counts also when they miss a little. After a restore between the windows
    /// what goes on in another epoch has no change, though both are complete.
    #[test]
    fn an_answer_compares_times_more_strictly_than_counts() {
        let asked = granted(true);
        let full = Reply::build(&asked, None, |_, _, _| {
            Count::new(Some(0.5), BTreeSet::new())
        });
        assert_eq!(full.fault(&asked), None);
        let refused = Some(Reason::Unavailable);
        for (at, series) in full.series.iter().enumerate() {
            let (times, one_epoch) = match series.metric {
                Metric::OperationSeconds => (true, false),
                Metric::MergeToProductionSeconds => (true, true),
                Metric::Operations | Metric::Tokens | Metric::UnattributedTokens => (false, false),
                _ => (false, true),
            };
            let case = format!("{:?} {}", series.metric, series.group);
            let short = Count::new(Some(0.5), BTreeSet::from([Reason::MissedScrapes]));
            for current in [true, false] {
                let mut reply = full.clone();
                let own = &mut reply.series[at];
                *(if current {
                    &mut own.current
                } else {
                    &mut own.previous
                }) = short.clone();
                assert_eq!(reply.fault(&asked), refused.filter(|_| times), "{case}");
                reply.series[at].change = None;
                assert_eq!(reply.fault(&asked), None, "{case}");
            }
            let mut reply = full.clone();
            reply.series[at].change = None;
            assert_eq!(reply.fault(&asked), refused.filter(|_| one_epoch), "{case}");
        }
    }

    #[test]
    fn a_query_names_one_resource_an_end_and_a_known_period_and_nothing_else() {
        let asked = json!({"scope": {"type": "project", "id": 7}, "epoch": Uuid::from_u128(1), "reach": {"fleet": false, "projects": [7], "machines": []}, "end": "2026-12-30T10:42:05Z", "period": "24h"});
        let read = |value: &serde_json::Value| serde_json::from_value::<Query>(value.clone());
        assert_eq!(
            read(&asked).unwrap(),
            query(Period::Day, "2026-12-30T10:42:05Z")
        );
        for (key, value) in [
            ("scope", json!(null)),
            ("scope", json!({"type": "fleet"})),
            ("scope", json!({"type": "node", "id": "app-dev"})),
            ("scope", json!({"type": "project", "id": 7, "label": "x"})),
            ("epoch", json!("\"} or vector(1)")),
            ("reach", json!({"fleet": true})),
            (
                "reach",
                json!({"fleet": false, "projects": ["7\"} or up"], "machines": []}),
            ),
            ("period", json!("1h")),
            ("promql", json!("up")),
            ("url", json!("http://127.0.0.1")),
        ] {
            let mut other = asked.clone();
            other[key] = value;
            assert!(read(&other).is_err(), "{other}");
        }
        for period in [Period::Day, Period::Week, Period::Month] {
            let name = serde_json::to_value(period).unwrap();
            assert_eq!(Period::parse(name.as_str().unwrap()), Some(period));
        }
        assert_eq!(Period::parse("1h"), None);
    }

    #[test]
    fn an_answer_is_held_against_its_query() {
        let asked = query(Period::Day, "2026-12-30T10:42:05Z");
        let full = Reply::build(&asked, None, |_, _, _| {
            Count::new(Some(0.5), BTreeSet::new())
        });
        assert_eq!(full.fault(&asked), None);
        assert_eq!(full.series[0].change.unwrap().ratio, Some(0.0));
        let sent = serde_json::to_value(&full).unwrap();
        assert_eq!(serde_json::from_value::<Reply>(sent).unwrap(), full);

        let gap = Reply::gap(&asked, Reason::TimedOut);
        assert_eq!(gap.fault(&asked), None);
        assert_eq!(gap.series[1].buckets.len(), 24);
        assert_eq!(gap.series[1].current.value, None);
        assert_eq!(gap.series[1].change, None);

        let with = |change: fn(&mut Reply)| {
            let mut reply = full.clone();
            change(&mut reply);
            reply.fault(&asked)
        };
        let unavailable = Some(Reason::Unavailable);
        assert_eq!(
            with(|r| {
                let more = r.series[0].buckets.clone();
                r.series[0].buckets.extend(more);
            }),
            Some(Reason::TooLarge)
        );
        assert_eq!(with(|r| r.scope = Scope::Project { id: 8 }), unavailable);
        assert_eq!(with(|r| drop(r.series[0].earlier.pop())), unavailable);
        assert_eq!(with(|r| r.series[0].earlier[0].value = None), unavailable);
        assert_eq!(with(|r| drop(r.series.pop())), unavailable);
        assert_eq!(
            with(|r| r.series[0].buckets[0].count.value = None),
            unavailable
        );
        assert_eq!(
            with(|r| r.series[0].previous = Count::new(None, BTreeSet::from([Reason::Absent]))),
            unavailable,
            "a change without a previous value"
        );
    }

    /// The node's own numbers survive the way through JSON, whose decimals may come back a little different.
    #[tokio::test]
    async fn an_answer_keeps_its_change_through_json() {
        use crate::rpc::{self, Answer};

        struct Node;
        impl rpc::Handler for Node {
            async fn metrics_dashboard(&self, query: Query) -> Result<Reply, String> {
                let now = query.current();
                // The previous window counted 11 and the current one 1.
                Ok(Reply::build(&query, None, |_, _, hour| {
                    let first = hour.start == now.start - query.period.length();
                    let count = match (hour.start == now.start, first) {
                        (true, _) => 1.0,
                        (_, true) => 11.0,
                        _ => 0.0,
                    };
                    Count::new(Some(count), BTreeSet::new())
                }))
            }
            fn process_logs(&self, _: rpc::ProcessLogs) -> Result<rpc::ProcessLogsReply, String> {
                unreachable!()
            }
            fn schedule_logs(
                &self,
                _: rpc::ScheduleLogs,
            ) -> Result<rpc::ScheduleLogsReply, String> {
                unreachable!()
            }
            fn tool_scan(&self, _: rpc::ToolScan) -> Result<rpc::ToolScanReply, String> {
                unreachable!()
            }
            fn database_tables(&self, _: rpc::DatabaseTables) -> Result<rpc::TableNames, String> {
                unreachable!()
            }
            fn database_schema(&self, _: rpc::DatabaseSchema) -> Result<rpc::SchemaTables, String> {
                unreachable!()
            }
            fn database_query(&self, _: rpc::DatabaseQuery) -> Result<rpc::QueryRows, String> {
                unreachable!()
            }
        }

        let asked = query(Period::Day, "2026-12-30T10:42:05Z");
        let sent = rpc::Request::new(&asked).unwrap().encode().unwrap();
        let bytes = rpc::answer_request(std::sync::Arc::new(Node), &sent).await;
        let answer: Answer<Reply> = serde_json::from_slice(&bytes).unwrap();
        let mut reply = answer.into_result().unwrap();
        let series = &reply.series[0];
        assert_eq!(
            (series.previous.value, series.current.value),
            (Some(11.0), Some(1.0))
        );
        // Both windows have their buckets, at the same places.
        let first = |values: Vec<Option<f64>>| (values.len(), values[0], values[1]);
        let now = series.buckets.iter().map(|one| one.count.value).collect();
        let before = series.earlier.iter().map(|one| one.value).collect();
        assert_eq!(first(now), (24, Some(1.0), Some(0.0)));
        assert_eq!(first(before), (24, Some(11.0), Some(0.0)));
        let change = series.change.unwrap();
        assert_eq!(change.difference, -10.0);
        assert!((change.ratio.unwrap() + 10.0 / 11.0).abs() < 1e-12);
        assert_eq!(reply.fault(&asked), None);

        // A change across a restore is refused, and so is one that is missing between complete windows.
        let change = reply.series[0].change.take();
        assert_eq!(reply.fault(&asked), Some(Reason::Unavailable));
        reply.series[0].change = change;
        reply.series[0].previous = Count::new(Some(11.0), BTreeSet::from([Reason::Restored]));
        assert_eq!(reply.fault(&asked), Some(Reason::Unavailable));
        // How much a window may miss is the node's to say.
        reply.series[0].previous = Count::new(Some(11.0), BTreeSet::from([Reason::MissedScrapes]));
        assert_eq!(reply.fault(&asked), None);
    }
}
