//! Answers the Dashboard's question ([`orbit_proto::dashboard`]) from the Prometheus that Metrics runs on this node.
//!
//! The queries are fixed. The Hub fills in what the question reaches, and every selector filters on that before anything is
//! grouped: a Project's ID within the epoch it belongs to, a node's ID, and a machine's name and address ([`machines`]). The
//! Hub's counters are read in whole hours, and the answer adds those up to its buckets and windows, so an hour that was not
//! observed costs its bucket no more than that hour.
//!
//! Only reads go to Prometheus. Each counter and each measure of the machines is read by itself, and whatever keeps one from
//! being read makes that one a gap that says why.

use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use futures::{
    future::{join_all, try_join_all},
    join, try_join,
};
use orbit_http::{BodyError, hardened_client, read_bounded_bytes};
use orbit_proto::{
    dashboard::{
        Change, Compared, Count, MAX_MODELS, MAX_PROJECTS, Metric, ModelTokens, Models,
        ProjectResults, Projects, Query, Reason, Reply, Window,
    },
    metrics::{EVENT_COUNTERS_JOB, SCRAPE_SECONDS},
};
use serde::{Deserialize, de::DeserializeOwned, de::IgnoredAny};
use tokio::{sync::Semaphore, time::Instant};

pub mod databases;
mod kinds;
mod machines;
pub mod processes;
pub mod routes;
pub mod runs;

/// The milliseconds between two scrapes.
const SCRAPE: i64 = SCRAPE_SECONDS * 1000;
const HOUR: TimeDelta = TimeDelta::hours(1);
/// The most series one counter may have for a resource. With the fixed hours and ranges it bounds the samples a query reads.
const MAX_SERIES: usize = 1000;
/// The most for all resources of a caller together.
const MAX_GRANTED_SERIES: usize = 3000;
/// The most bytes of one answer of Prometheus. The tokens of every model over 30 days in hours take most of it.
const MAX_BODY: usize = 2 * 1024 * 1024;
/// The label that says which part of a query a series answers, in [`Prometheus::window`].
const PART: &str = "part";
/// How many queries run at once.
const CONCURRENCY: usize = 4;

/// How much a query has to read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Load {
    Light,
    /// Its series grow with the fleet. One slot always stays free of these, so that they delay only each other.
    Heavy,
}

/// Answers `query` from the Prometheus at `url` within `budget`.
pub async fn answer(url: &str, query: &Query, budget: Duration) -> Reply {
    let Some(prometheus) = &Prometheus::new(url, budget, MAX_BODY) else {
        return Reply::gap(query, Reason::Unavailable);
    };
    let asked = counters(query);
    let (scrapes, counted, machines) = join!(
        prometheus.part("scrapes", prometheus.scrapes(query)),
        join_all(
            asked
                .iter()
                .map(|&counter| prometheus.counter(counter, query))
        ),
        machines::read(prometheus, query),
    );
    let (scrapes, newest, restored) = match scrapes {
        Ok((scrapes, newest, restored)) => (Ok(scrapes), newest, restored),
        Err(reason) => (Err(reason), None, false),
    };
    let counted = Counted {
        scrapes,
        restored,
        counters: counted.into_iter().flatten().collect(),
    };
    let mut reply = Reply::assemble(query, newest, |metric, group, window| {
        match Counter::of(metric) {
            Some(counter @ (Counter::Durations | Counter::Deliveries)) => {
                // Every merge took a time, so the bucket that has all of them is their count.
                if metric == Metric::DeliveredMerges {
                    counted.total(counter, "+Inf", window)
                } else {
                    counted.quantile(counter, group, window)
                }
            }
            Some(counter) => counted.total(counter, group, window),
            None => Count::new(None, BTreeSet::from([Reason::Unavailable])),
        }
    });
    for series in &mut reply.series {
        let group = match series.metric {
            // The times stay compared between complete windows only.
            Metric::OperationSeconds | Metric::MergeToProductionSeconds => {
                series.change = series.change.filter(|_| !counted.restored);
                continue;
            }
            Metric::DeliveredMerges => "+Inf",
            _ => &series.group,
        };
        if let Some(counter) = Counter::of(series.metric) {
            series.change = counted.change(counter, group, query);
        }
    }
    reply.models = query.reach.fleet.then(|| counted.models(query));
    reply.projects = Some(counted.projects(query));
    reply.operation_kinds = Some(counted.kinds(query));
    reply.machines = machines;
    reply
}

/// A counter of the Hub, in the groups that it is read in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Counter {
    Deploys,
    /// The merges that went live by the upper bound of the time they took.
    Deliveries,
    Tasks,
    Operations,
    /// The finished Operations by the upper bound of the time they took.
    Durations,
    Tokens,
    UnattributedTokens,
    /// The same tokens as [`Self::Tokens`], by model.
    Models,
    /// The `succeeded` ones of [`Self::Deploys`], by Project.
    ProjectDeploys,
    /// The `completed` ones of [`Self::Tasks`], by Project.
    ProjectTasks,
    /// The same Operations as [`Self::Operations`], by kind too.
    KindOperations,
    /// The same times as [`Self::Durations`], by kind too.
    KindDurations,
    /// All times of a kind together, in seconds. It is a part of the histogram of [`Self::KindDurations`].
    KindSums,
    /// How many times of a kind there are, likewise. The last bucket says the same, so only its scrapes are read.
    KindCounts,
}

/// What the series of a counter say about whose they are.
#[derive(PartialEq, Eq)]
enum Owner {
    Project,
    Node,
    /// Nothing, so only the whole fleet has them.
    Nobody,
}

impl Counter {
    /// The one that `metric` is made of; none for what a machine measures, and what another read or the Hub itself counts.
    const fn of(metric: Metric) -> Option<Self> {
        Some(match metric {
            Metric::ProductionDeploys => Self::Deploys,
            Metric::DeliveredMerges | Metric::MergeToProductionSeconds => Self::Deliveries,
            Metric::TaskResults => Self::Tasks,
            Metric::Operations => Self::Operations,
            Metric::OperationSeconds => Self::Durations,
            Metric::Tokens => Self::Tokens,
            Metric::UnattributedTokens => Self::UnattributedTokens,
            Metric::Cpu
            | Metric::Memory
            | Metric::Requests
            | Metric::Commands
            | Metric::CommandSeconds
            | Metric::ScheduleRuns
            | Metric::ScheduleRunSeconds
            | Metric::DatabaseConnections
            | Metric::SlowQueries
            | Metric::ProcessRestarts
            | Metric::ProcessCpu
            | Metric::ProcessMemory
            | Metric::OpenPullRequests
            | Metric::PullRequests
            | Metric::OpenToMergeSeconds => return None,
        })
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Deploys | Self::ProjectDeploys => "orbit_production_deploys_total",
            Self::Deliveries => "orbit_merge_to_production_seconds_bucket",
            Self::Tasks | Self::ProjectTasks => "orbit_task_results_total",
            Self::Operations | Self::KindOperations => "orbit_operations_total",
            Self::Durations | Self::KindDurations => "orbit_operation_duration_seconds_bucket",
            Self::KindSums => "orbit_operation_duration_seconds_sum",
            Self::KindCounts => "orbit_operation_duration_seconds_count",
            Self::Tokens | Self::Models => "orbit_task_tokens_total",
            Self::UnattributedTokens => "orbit_task_unattributed_tokens_total",
        }
    }

    /// The labels its groups are in.
    const fn labels(self) -> &'static [&'static str] {
        match self {
            Self::Deploys | Self::Tasks => &["result"],
            Self::Operations => &["status"],
            Self::Durations | Self::Deliveries => &["le"],
            Self::Tokens | Self::UnattributedTokens => &["type"],
            Self::Models => &["provider", "model"],
            Self::ProjectDeploys | Self::ProjectTasks => &["project_id"],
            Self::KindOperations => &["kind", "status"],
            Self::KindDurations => &["kind", "le"],
            Self::KindSums | Self::KindCounts => &["kind"],
        }
    }

    /// Whether it is read for a window at once ([`kinds::TIMES`]).
    const fn at_once(self) -> bool {
        matches!(
            self,
            Self::KindDurations | Self::KindSums | Self::KindCounts
        )
    }

    /// Those of its series whose scrapes are counted, by [`Self::observed_by`]. The Hub has every status of a kind on a node from
    /// the same scrape on, so one of them says it for all.
    fn observed(self, query: &Query) -> String {
        let series = selector(self, query);
        match self {
            Self::KindOperations => {
                format!("{},status=\"failed\"}}", series.trim_end_matches('}'))
            }
            _ => series,
        }
    }

    /// The labels that its scrapes are counted by.
    const fn observed_by(self) -> &'static [&'static str] {
        match self {
            Self::KindOperations => &["kind"],
            _ => self.labels(),
        }
    }

    /// The one of [`Self::observed_by`] that has the scrapes of `group`.
    fn observed_in(self, group: &str) -> &str {
        match (self, group.split_once('\n')) {
            (Self::KindOperations, Some((kind, _))) => kind,
            _ => group,
        }
    }

    /// The counter that has some of the same series for a list: the good results by Project, or everything by kind.
    fn listed(self, query: &Query) -> Option<Self> {
        let projects = !query.reach.projects.is_empty();
        match self {
            Self::Deploys => projects.then_some(Self::ProjectDeploys),
            Self::Tasks => projects.then_some(Self::ProjectTasks),
            Self::Operations => Some(Self::KindOperations),
            Self::Durations => Some(Self::KindDurations),
            _ => None,
        }
    }

    /// Whether the whole hours in which nothing was counted are left out of an answer. Most kinds do nothing in most hours, and
    /// with a number for each of them the hours of a month would not fit into one.
    const fn leaves_out_zeros(self) -> bool {
        matches!(self, Self::KindOperations)
    }

    /// The one result it counts, for a counter by Project.
    const fn result(self) -> Option<&'static str> {
        match self {
            Self::ProjectDeploys => Some("succeeded"),
            Self::ProjectTasks => Some("completed"),
            _ => None,
        }
    }

    const fn probes(self) -> [Probe; 4] {
        [
            Probe::Increase(self),
            Probe::Observed(self),
            Probe::Resets(self),
            Probe::UnknownStart(self),
        ]
    }

    const fn owner(self) -> Owner {
        match self {
            Self::Deploys
            | Self::Deliveries
            | Self::Tasks
            | Self::ProjectDeploys
            | Self::ProjectTasks => Owner::Project,
            Self::Operations | Self::KindOperations => Owner::Node,
            Self::Durations
            | Self::KindDurations
            | Self::KindSums
            | Self::KindCounts
            | Self::Tokens
            | Self::UnattributedTokens
            | Self::Models => Owner::Nobody,
        }
    }

    const fn load(self) -> Load {
        match self {
            Self::Operations
            | Self::Durations
            | Self::Deliveries
            | Self::KindOperations
            | Self::KindDurations
            | Self::KindSums
            | Self::KindCounts => Load::Heavy,
            Self::Deploys
            | Self::Tasks
            | Self::Tokens
            | Self::UnattributedTokens
            | Self::Models
            | Self::ProjectDeploys
            | Self::ProjectTasks => Load::Light,
        }
    }

    /// Whether an answer has a place for `group`.
    fn has(self, group: &str) -> bool {
        let known = |metric: Metric| metric.groups().contains(&group);
        let known_status = |status| Metric::Operations.groups().contains(&status);
        match self {
            Self::Deploys => known(Metric::ProductionDeploys),
            Self::Tasks => known(Metric::TaskResults),
            Self::Operations => known(Metric::Operations),
            Self::Durations | Self::Deliveries => group.parse::<f64>().is_ok(),
            Self::Tokens | Self::UnattributedTokens => known(Metric::Tokens),
            Self::Models => true,
            Self::ProjectDeploys | Self::ProjectTasks => group.parse::<i64>().is_ok(),
            Self::KindOperations => {
                let status = group.split_once('\n').map(|(_, status)| status);
                status.is_some_and(known_status)
            }
            Self::KindDurations => {
                let bound = group.split_once('\n').map(|(_, bound)| bound);
                bound.is_some_and(|bound| bound.parse::<f64>().is_ok())
            }
            Self::KindSums | Self::KindCounts => true,
        }
    }
}

/// The counters to read for `query`.
fn counters(query: &Query) -> Vec<Counter> {
    let metrics = query.metrics().into_iter();
    let mut counters: Vec<_> = metrics.filter_map(Counter::of).collect();
    // The merges and their times are one histogram.
    counters.dedup();
    if counters.contains(&Counter::Tokens) {
        counters.push(Counter::Models);
    }
    counters
}

/// A selector's condition that `label` is one of `values`, which are numbers or UUIDs, so there is nothing to escape.
fn one_of(label: &str, values: &[String]) -> String {
    match values {
        [one] => format!("{label}=\"{one}\""),
        _ => format!("{label}=~\"{}\"", values.join("|")),
    }
}

/// The series of `counter` that belong to what `query` reaches. The labels hold the identities: for a node its ID, not its name,
/// and for a Project its number within the epoch, as an earlier epoch can have another one's under it. The whole fleet has the
/// Operations on several nodes too, whose label is no node's ID. By Project it has only those that the Hub has.
fn selector(counter: Counter, query: &Query) -> String {
    let reach = &query.reach;
    let mut own = vec![format!("job=\"{EVENT_COUNTERS_JOB}\"")];
    match counter.owner() {
        Owner::Project => {
            own.push(format!("epoch=\"{}\"", query.epoch.simple()));
            if !reach.fleet || counter.result().is_some() {
                let ids: Vec<_> = reach.projects.iter().map(i64::to_string).collect();
                own.push(one_of("project_id", &ids));
            }
            if let Some(result) = counter.result() {
                own.push(format!("result=\"{result}\""));
            }
        }
        Owner::Node if !reach.fleet => {
            let ids = reach.machines.iter();
            let ids: Vec<_> = ids.map(|one| one.id.hyphenated().to_string()).collect();
            own.push(one_of("node", &ids));
        }
        Owner::Node | Owner::Nobody => {}
    }
    format!("{}{{{}}}", counter.name(), own.join(","))
}

/// Spans of the same length that follow each other, by their ends.
#[derive(Clone, Copy)]
struct Run {
    first: DateTime<Utc>,
    last: DateTime<Utc>,
    /// How long each is, in milliseconds.
    length: i64,
    /// How far their ends are apart, in seconds.
    step: i64,
}

impl Run {
    /// The one moment `at`.
    const fn moment(at: DateTime<Utc>) -> Self {
        Self {
            first: at,
            last: at,
            length: 0,
            step: 1,
        }
    }

    /// All of `window` as one span.
    fn whole(window: Window) -> Self {
        Self {
            length: (window.end - window.start).num_milliseconds(),
            ..Self::moment(window.end)
        }
    }
}

/// The parts of `window` between the multiples of `step`: the whole ones, and the one it ends in.
fn runs(window: Window, step: TimeDelta) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for part in window.split(step) {
        let length = (part.end - part.start).num_milliseconds();
        match runs.last_mut() {
            Some(run) if run.length == length => run.last = part.end,
            _ => runs.push(Run {
                first: part.end,
                last: part.end,
                length,
                step: step.num_seconds(),
            }),
        }
    }
    runs
}

/// What is asked about each hour.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Probe {
    /// How much the counters of each group went up.
    Increase(Counter),
    /// How many of those scrapes had a counter of each group, by the one that most had.
    Observed(Counter),
    /// How many counters of each group went back.
    Resets(Counter),
    /// How many counters of each group were above zero when they were first seen.
    UnknownStart(Counter),
    /// How often the counters were scraped, as [`Due`] counts it.
    Scrapes,
    /// How many addresses the counters had in each epoch.
    Sources,
    /// How many of its minutes have a scrape at most five minutes before.
    Minutes,
    /// How many scrapes the hour that a longer span ends in has, with the one before it.
    LastHour,
}

impl Probe {
    const fn labels(self) -> &'static [&'static str] {
        match self {
            Self::Increase(counter) | Self::Resets(counter) | Self::UnknownStart(counter) => {
                counter.labels()
            }
            Self::Observed(counter) => counter.observed_by(),
            Self::Sources => &["epoch"],
            Self::Scrapes | Self::Minutes | Self::LastHour => &[],
        }
    }

    /// The query, for hours that are `length` milliseconds long.
    ///
    /// Each range starts one scrape before its hour. Without that, no hour would have what happened between the last scrape of
    /// one and the first of the next. `increase` estimates for its whole range, so the estimate is cut back to the hour.
    fn expression(self, query: &Query, length: i64) -> String {
        let range = length + SCRAPE;
        let epoch =
            format!("orbit_counter_epoch_start_timestamp_seconds{{job=\"{EVENT_COUNTERS_JOB}\"}}");
        let of = |counter: Counter| (selector(counter, query), counter.labels().join(", "));
        let scrapes = |by: &str, series: &str| Due::of(length).expression(by, series);
        match self {
            // All hours of a window in one number, each as [`count`] has it: none after a reset, and none with a hole. The parts of
            // a histogram go back together, so its count tells that for every bucket.
            Self::Increase(counter) if counter.at_once() => {
                let (series, group) = of(counter);
                let (counts, _) = of(Counter::KindCounts);
                let increase = |length: i64| {
                    let range = length + SCRAPE;
                    let whole = match length / SCRAPE {
                        0 => String::new(),
                        minutes => {
                            let seen = Self::Minutes.expression(query, length);
                            format!(" and on () {seen} >= {minutes}")
                        }
                    };
                    format!(
                        "increase({series}[{range}ms]) unless ignoring (le) resets({counts}[{range}ms]) > 0{whole}"
                    )
                };
                let hour = HOUR.num_milliseconds();
                let last = last_hour(length);
                // The hours before the last one end at multiples of an hour, as the steps of a subquery do.
                format!(
                    "sum by ({group}) (label_replace(sum_over_time(({})[{}ms:{hour}ms] offset {last}ms) * {hour} / {}, \"span\", \"hours\", \"\", \"\") or ({}) * {last} / {})",
                    increase(hour),
                    length - last,
                    hour + SCRAPE,
                    increase(last),
                    last + SCRAPE
                )
            }
            // After a reset `increase` takes all that a counter stands at for new.
            Self::Increase(counter) => {
                let (series, group) = of(counter);
                format!(
                    "sum by ({group}) (increase({series}[{range}ms]) unless resets({series}[{range}ms]) > 0) * {length} / {range}"
                )
            }
            Self::Observed(counter) => {
                let group = counter.observed_by().join(", ");
                scrapes(&format!("max by ({group}) "), &counter.observed(query))
            }
            Self::Resets(counter) => {
                let (series, group) = of(counter);
                format!("count by ({group}) (resets({series}[{range}ms]) > 0)")
            }
            Self::UnknownStart(counter) => {
                let (series, group) = of(counter);
                format!(
                    "count by ({group}) (min_over_time({series}[{range}ms]) > 0 unless last_over_time({series}[{SCRAPE}ms] offset {length}ms))"
                )
            }
            Self::Scrapes => scrapes("sum", &epoch),
            Self::Sources => format!("count by (epoch) (count_over_time({epoch}[{range}ms]))"),
            Self::LastHour => {
                let range = last_hour(length) + SCRAPE;
                format!("sum(count_over_time({epoch}[{range}ms]))")
            }
            Self::Minutes => {
                format!("count_over_time(count(last_over_time({epoch}[5m]))[{length}ms:60s])")
            }
        }
    }
}

/// How much of a window of `length` milliseconds is in the hour that it ends in.
const fn last_hour(length: i64) -> i64 {
    (length - 1) % HOUR.num_milliseconds() + 1
}

/// The scrapes that must be there for a span to be observed up to its end, whatever second of the minute they take place at.
///
/// The one before the span and those of its whole minutes are counted first. What is left at its end can have another one: so the
/// last minute before the end is counted too, which has exactly one wherever it begins. Without it the newest scrape that was
/// due is missing. Both counts are there or neither is, as `+` has no result for one side alone.
struct Due {
    /// The scrape before the span and one for each of its whole minutes.
    whole: i64,
    /// What is left of the span after them, in milliseconds.
    left: i64,
}

impl Due {
    const fn of(length: i64) -> Self {
        Self {
            whole: length / SCRAPE + 1,
            left: length % SCRAPE,
        }
    }

    /// How many [`Self::expression`] counts when none is missing.
    const fn scrapes(&self) -> i64 {
        self.whole + 1
    }

    fn expression(&self, by: &str, series: &str) -> String {
        let (whole, left) = (self.whole * SCRAPE, self.left);
        format!(
            "{by}(count_over_time({series}[{whole}ms] offset {left}ms)) + {by}(count_over_time({series}[{SCRAPE}ms]))"
        )
    }
}

/// The probe, the group and the end of the hour in milliseconds that an answer is about.
type Place = (Probe, String, i64);
/// The answers of one query.
type Samples = Vec<(Place, f64)>;
/// The answers of all queries, by what they are about.
type Found = HashMap<Place, f64>;

/// What the Hub counted, or why that is not known.
struct Counted {
    /// The scrapes of all counters, as they are one target.
    scrapes: Result<Found, Reason>,
    /// Whether the hours of both windows have more than one epoch. Then nothing compares, also when no single hour has two.
    restored: bool,
    counters: HashMap<Counter, Result<Found, Reason>>,
}

impl Counted {
    fn read(&self, counter: Counter) -> Result<(&Found, &Found), Reason> {
        let own = self.counters.get(&counter).ok_or(Reason::Unavailable)?;
        let own = own.as_ref().map_err(|reason| *reason)?;
        Ok((self.scrapes.as_ref().map_err(|reason| *reason)?, own))
    }

    /// The groups in which something of `counter` was found.
    fn groups(&self, counter: Counter) -> BTreeSet<&str> {
        let own = self
            .counters
            .get(&counter)
            .and_then(|own| own.as_ref().ok());
        let keys = own.into_iter().flat_map(HashMap::keys);
        keys.map(|(_, group, _)| group.as_str()).collect()
    }

    /// What was counted in each hour of `window`.
    fn hours(&self, counter: Counter, group: &str, window: Window) -> Vec<(Window, Count)> {
        let read = self.read(counter);
        let hours = window.split(HOUR).into_iter();
        let hours = hours.map(|hour| {
            let count = match read {
                Err(reason) => Count::new(None, BTreeSet::from([reason])),
                Ok((scrapes, own)) => count(scrapes, own, counter, group, hour),
            };
            (hour, count)
        });
        hours.collect()
    }

    fn total(&self, counter: Counter, group: &str, window: Window) -> Count {
        let hours = self.hours(counter, group, window).into_iter();
        Count::total(&hours.map(|(_, count)| count).collect::<Vec<_>>())
    }

    /// Both windows of `query` as a whole.
    fn compared(&self, counter: Counter, group: &str, query: &Query) -> Compared {
        self.compared_by(query, |window| self.hours(counter, group, window))
    }

    /// As [`Self::compared`], for what `hours` finds in each hour of a window.
    fn compared_by(
        &self,
        query: &Query,
        hours: impl Fn(Window) -> Vec<(Window, Count)>,
    ) -> Compared {
        let (previous, current) = (hours(query.previous()), hours(query.current()));
        let total = |hours: &[(Window, Count)]| {
            let counts = hours.iter().map(|(_, count)| count.clone());
            Count::total(&counts.collect::<Vec<_>>())
        };
        let compared = (!self.restored).then(|| Change::between_totals(&previous, &current));
        Compared {
            current: total(&current),
            previous: total(&previous),
            change: compared.flatten(),
        }
    }

    fn change(&self, counter: Counter, group: &str, query: &Query) -> Option<Change> {
        self.compared(counter, group, query).change
    }

    /// The `group` of the times that what `counter` counted in `window` took, in seconds.
    fn quantile(&self, counter: Counter, group: &str, window: Window) -> Count {
        let bounds = self.groups(counter);
        // Without any bound there is still a reason, which the last one has.
        let bounds = if bounds.is_empty() {
            BTreeSet::from(["+Inf"])
        } else {
            bounds
        };
        let mut reasons = BTreeSet::new();
        let mut buckets = Vec::new();
        for text in bounds {
            let count = self.total(counter, text, window);
            if let (Ok(bound), Some(value)) = (text.parse::<f64>(), count.value) {
                buckets.push((bound, value));
            }
            reasons.extend(count.reasons);
        }
        let share = if group == "p50" { 0.5 } else { 0.95 };
        let value = quantile(share, buckets);
        if value.is_none() && reasons.is_empty() {
            reasons.insert(Reason::NoEvents);
        }
        Count::new(value, reasons)
    }

    fn models(&self, query: &Query) -> Models {
        if let Err(reason) = self.read(Counter::Models) {
            return Models::gap(reason);
        }
        let models = self.groups(Counter::Models).into_iter();
        let models = models.filter_map(|group| {
            let (provider, model) = group.split_once('\n')?;
            let both = self.compared(Counter::Models, group, query);
            Some(ModelTokens {
                provider: provider.to_owned(),
                model: model.to_owned(),
                current: both.current,
                previous: both.previous,
                change: both.change,
            })
        });
        Models {
            found: models.collect(),
            reasons: BTreeSet::new(),
        }
    }

    fn projects(&self, query: &Query) -> Projects {
        // Nothing is read about the Projects of a question that reaches none.
        if query.reach.projects.is_empty() {
            return Projects::default();
        }
        let (tasks, deploys) = (Counter::ProjectTasks, Counter::ProjectDeploys);
        let unread = [tasks, deploys].map(|counter| self.read(counter).err());
        let ids = [tasks, deploys].map(|counter| self.groups(counter));
        let ids: BTreeSet<_> = ids.into_iter().flatten().collect();
        let (found, more) = most(ids.into_iter().filter_map(|group| {
            Some(ProjectResults {
                id: group.parse().ok()?,
                completed_tasks: self.compared(tasks, group, query),
                succeeded_deploys: self.compared(deploys, group, query),
            })
        }));
        Projects {
            found,
            more,
            reasons: unread.into_iter().flatten().collect(),
        }
    }
}

/// The Projects of `all` in which anything was counted, those with most in the current window first. Between equal ones the previous
/// window decides, and then the ID.
fn most(all: impl Iterator<Item = ProjectResults>) -> (Vec<ProjectResults>, bool) {
    let sums = |one: &ProjectResults| {
        let (tasks, deploys) = (&one.completed_tasks, &one.succeeded_deploys);
        let sum = |a: &Count, b: &Count| a.value.unwrap_or(0.0) + b.value.unwrap_or(0.0);
        (
            sum(&tasks.current, &deploys.current),
            sum(&tasks.previous, &deploys.previous),
        )
    };
    let ranked = all.map(|one| (sums(&one), one));
    let mut ranked: Vec<_> = ranked
        .filter(|((current, previous), _)| current + previous > 0.0)
        .collect();
    ranked.sort_by(|((now, before), one), ((other_now, other_before), other)| {
        let order = other_now.total_cmp(now);
        let order = order.then(other_before.total_cmp(before));
        order.then(one.id.cmp(&other.id))
    });
    let more = ranked.len() > MAX_PROJECTS;
    ranked.truncate(MAX_PROJECTS);
    (ranked.into_iter().map(|(_, one)| one).collect(), more)
}

/// The time that `share` of the observations took at most, by how many took at most each bound. It is estimated as
/// `histogram_quantile` does: evenly within a bucket, and the last finite bound for one that took longer than that.
fn quantile(share: f64, mut buckets: Vec<(f64, f64)>) -> Option<f64> {
    buckets.sort_by(|a, b| a.0.total_cmp(&b.0));
    let &(last, all) = buckets.last()?;
    if last.is_finite() || all <= 0.0 {
        return None;
    }
    let rank = share * all;
    // The estimates of two buckets can be a little out of order.
    let (mut below, mut fewer) = (0.0, 0.0_f64);
    for (bound, count) in buckets {
        if bound.is_infinite() {
            break;
        }
        let count = count.max(fewer);
        if count >= rank && count > fewer {
            return Some(below + (bound - below) * (rank - fewer) / (count - fewer));
        }
        (below, fewer) = (bound, count);
    }
    Some(below)
}

/// What `probe` found in `hour` about the target that all counters are.
fn target(scrapes: &Found, probe: Probe, hour: Window) -> f64 {
    let at = hour.end.timestamp_millis();
    let found = scrapes.get(&(probe, String::new(), at));
    found.copied().unwrap_or(0.0)
}

/// Why no counter is completely observed in `hour`, if so.
fn target_reasons(scrapes: &Found, hour: Window) -> BTreeSet<Reason> {
    let expected = Due::of((hour.end - hour.start).num_milliseconds()).scrapes() as f64;
    let reasons = [
        (
            target(scrapes, Probe::Scrapes, hour) < expected,
            Reason::MissedScrapes,
        ),
        (
            target(scrapes, Probe::Sources, hour) > 1.0,
            Reason::Restored,
        ),
    ];
    let reasons = reasons.into_iter();
    reasons
        .filter_map(|(found, reason)| found.then_some(reason))
        .collect()
}

/// What the `group` of `counter` counted in `hour`.
fn count(scrapes: &Found, own: &Found, counter: Counter, group: &str, hour: Window) -> Count {
    let at = hour.end.timestamp_millis();
    let get = |probe| own.get(&(probe, group.to_owned(), at)).copied();
    let number = |probe| get(probe).unwrap_or(0.0);
    let observed = own.get(&(
        Probe::Observed(counter),
        counter.observed_in(group).to_owned(),
        at,
    ));
    let observed = observed.copied().unwrap_or(0.0);
    let target = |probe| target(scrapes, probe, hour);
    let length = (hour.end - hour.start).num_milliseconds();
    let expected = Due::of(length).scrapes() as f64;
    let mut reasons = target_reasons(scrapes, hour);
    let restored = reasons.contains(&Reason::Restored);
    let own_reasons = [
        // Each epoch has only its part of the hour in which another one starts.
        (
            !restored && observed < target(Probe::Scrapes).min(expected),
            Reason::Absent,
        ),
        (number(Probe::Resets(counter)) > 0.0, Reason::Reset),
        (
            number(Probe::UnknownStart(counter)) > 0.0,
            Reason::UnknownStart,
        ),
    ];
    let own_reasons = own_reasons.into_iter();
    reasons.extend(own_reasons.filter_map(|(found, reason)| found.then_some(reason)));
    // Over a hole of more than five minutes the increase would only bridge what nobody saw.
    let whole = target(Probe::Minutes) >= (length / SCRAPE) as f64;
    // A whole hour with two scrapes of the counter, of which the newest is counted twice, has an increase, unless that was zero.
    let zero = counter.leaves_out_zeros()
        && hour.end - hour.start == HOUR
        && observed > 2.0
        && number(Probe::Resets(counter)) == 0.0;
    let value = get(Probe::Increase(counter)).or(zero.then_some(0.0));
    let value = value.filter(|_| whole);
    if value.is_none() && reasons.is_empty() {
        reasons.insert(Reason::Pending);
    }
    Count::new(value, reasons)
}

struct Prometheus<'a> {
    client: reqwest::Client,
    url: &'a str,
    budget: String,
    /// The most bytes of one of its answers.
    most_bytes: usize,
    /// When the answer has to be there.
    until: Instant,
    /// One for each query that may run.
    slots: Semaphore,
    /// One for each [`Load::Heavy`] query that may run.
    heavy: Semaphore,
}

#[derive(Deserialize)]
struct Envelope<T> {
    data: Option<T>,
    #[serde(rename = "errorType")]
    error_type: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Matrix {
    result: Vec<Line>,
}

#[derive(Deserialize)]
struct Line {
    metric: HashMap<String, String>,
    values: Vec<(f64, String)>,
}

impl Line {
    /// The values of `labels`, one on each line.
    fn group(&self, labels: &[&str]) -> Result<String, Reason> {
        let values = labels.iter().map(|label| self.metric.get(*label));
        let values: Option<Vec<_>> = values.map(|value| value.map(String::as_str)).collect();
        Ok(values.ok_or(Reason::Unavailable)?.join("\n"))
    }

    /// What it says as an answer to `probe`.
    fn found(self, probe: Probe) -> Result<Samples, Reason> {
        let group = self.group(probe.labels())?;
        // Leaving out a group that the answer has no place for would hide what it counted.
        if let Probe::Increase(counter) = probe
            && !counter.has(&group)
        {
            return Err(Reason::Unavailable);
        }
        let values = self.values.into_iter().map(|(at, value)| {
            let at = (at * 1000.0).round() as i64;
            Ok(((probe, group.clone(), at), number(&value)?))
        });
        values.collect()
    }
}

impl<'a> Prometheus<'a> {
    /// The one at `url`, which has `budget` for everything and `most_bytes` for each answer.
    fn new(url: &'a str, budget: Duration, most_bytes: usize) -> Option<Self> {
        let client = hardened_client(Duration::from_secs(2), budget).build();
        Some(Self {
            client: client.ok()?,
            url,
            budget: format!("{}s", budget.as_secs().max(1)),
            most_bytes,
            until: Instant::now() + budget,
            slots: Semaphore::new(CONCURRENCY),
            heavy: Semaphore::new(CONCURRENCY - 1),
        })
    }

    /// What `read` finds, unless that takes too long.
    async fn part<T>(
        &self,
        name: &str,
        read: impl Future<Output = Result<T, Reason>>,
    ) -> Result<T, Reason> {
        let read = tokio::time::timeout_at(self.until, read).await;
        let read = read.unwrap_or(Err(Reason::TimedOut));
        if let Err(reason) = &read {
            tracing::warn!(?reason, name, "a part of the Dashboard was not read");
        }
        read
    }

    /// The scrapes of the counters in each hour, the newest one, and whether the hours have more than one epoch.
    async fn scrapes(&self, query: &Query) -> Result<(Found, Option<DateTime<Utc>>, bool), Reason> {
        let probes = [Probe::Scrapes, Probe::Sources, Probe::Minutes];
        let (mut found, newest) = try_join!(
            self.probes(&probes, query),
            self.newest_scrape(query.current().end)
        )?;
        // An hour itself needs only the number of its sources.
        let sources: Vec<_> = found
            .extract_if(|(probe, ..), _| *probe == Probe::Sources)
            .collect();
        let mut epochs = BTreeSet::new();
        for ((probe, epoch, at), number) in sources {
            *found.entry((probe, String::new(), at)).or_default() += number;
            epochs.insert(epoch);
        }
        Ok((found, newest, epochs.len() > 1))
    }

    /// What is found of `counter`, and of the one that has some of the same series for a list ([`Counter::listed`]). Either can
    /// fail alone, unless there are too many series.
    async fn counter(
        &self,
        counter: Counter,
        query: &Query,
    ) -> Vec<(Counter, Result<Found, Reason>)> {
        let reach = &query.reach;
        let one = !reach.fleet && reach.projects.len() + reach.machines.len() == 1;
        let most = if one { MAX_SERIES } else { MAX_GRANTED_SERIES };
        let listed = counter.listed(query);
        let selector = selector(counter, query);
        let size = self.check_size(&selector, most, both(query));
        if let Err(reason) = self.part(counter.name(), size).await {
            let all = [Some(counter), listed].into_iter().flatten();
            return all.map(|counter| (counter, Err(reason))).collect();
        }
        let probes = counter.probes();
        let own = self.part(counter.name(), self.probes(&probes, query));
        let Some(listed) = listed else {
            return vec![(counter, own.await)];
        };
        let name = format!("{listed:?}");
        let windows = self.part(&name, self.windows(listed, query));
        let (own, windows) = join!(own, windows);
        vec![(counter, own), (listed, windows)]
    }

    /// As [`Self::probes`] for those of `counter`, with one query for each window.
    async fn windows(&self, counter: Counter, query: &Query) -> Result<Found, Reason> {
        let (current, previous) = try_join!(
            self.window(counter, query, query.current()),
            self.window(counter, query, query.previous()),
        )?;
        Ok(current.into_iter().chain(previous).collect())
    }

    /// Every probe of `counter` is a part of the query, once for the whole hours of `window` and once for the hour it ends in. That
    /// one is of another length, so it is read at its own end, and only the last step has it. The times by kind are read once for
    /// all of `window` instead ([`kinds::TIMES`]).
    async fn window(
        &self,
        counter: Counter,
        query: &Query,
        window: Window,
    ) -> Result<Samples, Reason> {
        let (probes, runs) = if counter.at_once() {
            (kinds::TIMES.to_vec(), vec![Run::whole(window)])
        } else {
            (counter.probes().to_vec(), runs(window, HOUR))
        };
        let Some(&hours) = runs.first() else {
            return Ok(Vec::new());
        };
        let parts = runs.iter().enumerate();
        let parts = parts.flat_map(|(at, &run)| {
            let probes = probes.iter();
            probes.map(move |&probe| (probe, (at > 0).then_some(run)))
        });
        let parts: Vec<_> = parts.collect();
        let expression = parts.iter().enumerate().map(|(at, (probe, alone))| {
            let own = match alone {
                None if counter.leaves_out_zeros() && *probe == Probe::Increase(counter) => {
                    format!("{} > 0", probe.expression(query, hours.length))
                }
                None => probe.expression(query, hours.length),
                Some(run) => format!(
                    "last_over_time(({})[1ms:1ms] @ {}) and on() (vector(time()) == {})",
                    probe.expression(query, run.length),
                    seconds(run.last),
                    seconds(hours.last)
                ),
            };
            format!("label_replace({own}, \"{PART}\", \"{at}\", \"\", \"\")")
        });
        let expression = expression.collect::<Vec<_>>().join(" or ");
        let mut found = Vec::new();
        for line in self.range(expression, hours, counter.load()).await? {
            let part = line.group(&[PART])?.parse::<usize>().ok();
            let part = part.and_then(|part| parts.get(part));
            let &(probe, alone) = part.ok_or(Reason::Unavailable)?;
            let end = alone.map(|run| run.last.timestamp_millis());
            for ((probe, group, at), value) in line.found(probe)? {
                found.push(((probe, group, end.unwrap_or(at)), value));
            }
        }
        Ok(found)
    }

    /// What `probes` find in every hour of both windows.
    async fn probes(&self, probes: &[Probe], query: &Query) -> Result<Found, Reason> {
        let windows = [query.current(), query.previous()].into_iter();
        let runs = windows.flat_map(|window| runs(window, HOUR));
        let asks = runs.flat_map(|run| probes.iter().map(move |&probe| (probe, run)));
        let found = try_join_all(asks.map(|(probe, run)| self.probe(probe, query, run))).await?;
        let found: Found = found.into_iter().flatten().collect();
        let models = found.keys().filter_map(|(probe, group, _)| {
            matches!(probe, Probe::Observed(Counter::Models)).then_some(group)
        });
        if models.collect::<BTreeSet<_>>().len() > MAX_MODELS {
            return Err(Reason::TooLarge);
        }
        Ok(found)
    }

    async fn read<T: DeserializeOwned>(
        &self,
        path: &str,
        parameters: &[(&str, String)],
    ) -> Result<T, Reason> {
        let failed = |error: &reqwest::Error| {
            if error.is_timeout() {
                Reason::TimedOut
            } else {
                Reason::Unavailable
            }
        };
        let _slot = self.slots.acquire().await;
        let request = self.client.get(format!("{}/api/v1/{path}", self.url));
        let response = request.query(parameters).send().await;
        let body = read_bounded_bytes(response.map_err(|error| failed(&error))?, self.most_bytes)
            .await
            .map_err(|error| match error {
                BodyError::TooLarge { .. } => Reason::TooLarge,
                BodyError::Transport(error) => failed(&error),
                _ => Reason::Unavailable,
            })?;
        let answer: Envelope<T> = serde_json::from_slice(&body).map_err(|_| Reason::Unavailable)?;
        let error = answer.error.unwrap_or_default();
        answer.data.ok_or(match answer.error_type.as_deref() {
            Some("timeout" | "canceled") => Reason::TimedOut,
            _ if error.contains("too many samples") => Reason::TooLarge,
            _ => Reason::Unavailable,
        })
    }

    /// Refuses more than `most` series in `window`, which the queries read, before any of them reads their samples.
    async fn check_size(&self, selector: &str, most: usize, window: Window) -> Result<(), Reason> {
        let parameters = [
            ("match[]", selector.to_owned()),
            ("start", seconds(window.start)),
            ("end", seconds(window.end)),
            ("limit", (most + 1).to_string()),
        ];
        let series: Vec<IgnoredAny> = self.read("series", &parameters).await?;
        if series.len() > most {
            return Err(Reason::TooLarge);
        }
        Ok(())
    }

    async fn range(&self, expression: String, run: Run, load: Load) -> Result<Vec<Line>, Reason> {
        let _heavy = match load {
            Load::Light => None,
            Load::Heavy => Some(self.heavy.acquire().await),
        };
        let parameters = [
            ("query", expression),
            ("start", seconds(run.first)),
            ("end", seconds(run.last)),
            ("step", run.step.to_string()),
            ("timeout", self.budget.clone()),
        ];
        let matrix: Matrix = self.read("query_range", &parameters).await?;
        Ok(matrix.result)
    }

    async fn probe(&self, probe: Probe, query: &Query, run: Run) -> Result<Samples, Reason> {
        let load = match probe {
            Probe::Increase(counter)
            | Probe::Observed(counter)
            | Probe::Resets(counter)
            | Probe::UnknownStart(counter) => counter.load(),
            Probe::Scrapes | Probe::Sources | Probe::Minutes | Probe::LastHour => Load::Light,
        };
        let expression = probe.expression(query, run.length);
        let lines = self.range(expression, run, load).await?;
        let found = lines.into_iter().map(|line| line.found(probe));
        let found: Vec<_> = found.collect::<Result<_, _>>()?;
        Ok(found.into_iter().flatten().collect())
    }

    /// When the counters were last scraped, looking back five minutes from `end` as any query does.
    async fn newest_scrape(&self, end: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, Reason> {
        let expression = format!(
            "max(timestamp(orbit_counter_epoch_start_timestamp_seconds{{job=\"{EVENT_COUNTERS_JOB}\"}}))"
        );
        let lines = self
            .range(expression, Run::moment(end), Load::Light)
            .await?;
        let Some((_, at)) = lines.first().and_then(|line| line.values.first()) else {
            return Ok(None);
        };
        Ok(DateTime::from_timestamp_millis(
            (number(at)? * 1000.0) as i64,
        ))
    }
}

/// Both windows of `query`, and what is between them.
fn both(query: &Query) -> Window {
    Window {
        start: query.previous().start,
        end: query.current().end,
    }
}

/// A time as Prometheus reads it, in seconds with their fraction.
fn seconds(at: DateTime<Utc>) -> String {
    let at = at.timestamp_millis();
    format!("{}.{:03}", at.div_euclid(1000), at.rem_euclid(1000))
}

/// A sample's value. An infinite one or none is no count.
fn number(text: &str) -> Result<f64, Reason> {
    text.parse()
        .ok()
        .filter(|value: &f64| value.is_finite())
        .ok_or(Reason::Unavailable)
}

#[cfg(test)]
mod tests;
