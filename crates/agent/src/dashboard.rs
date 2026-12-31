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
        Change, Count, MAX_MODELS, Metric, ModelTokens, Models, Query, Reason, Reply, Window,
    },
    metrics::{EVENT_COUNTERS_JOB, SCRAPE_SECONDS},
};
use serde::{Deserialize, de::DeserializeOwned, de::IgnoredAny};
use tokio::{sync::Semaphore, time::Instant};

mod machines;

/// The milliseconds between two scrapes.
const SCRAPE: i64 = SCRAPE_SECONDS * 1000;
const HOUR: TimeDelta = TimeDelta::hours(1);
/// The most series one counter may have for a resource. With the fixed hours and ranges it bounds the samples a query reads.
const MAX_SERIES: usize = 1000;
/// The most for all resources of a caller together.
const MAX_GRANTED_SERIES: usize = 3000;
/// The most bytes of one answer of Prometheus. The tokens of every model over 30 days in hours take most of it.
const MAX_BODY: usize = 2 * 1024 * 1024;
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
    let Ok(client) = hardened_client(Duration::from_secs(2), budget).build() else {
        return Reply::gap(query, Reason::Unavailable);
    };
    let prometheus = &Prometheus {
        client,
        url,
        budget: format!("{}s", budget.as_secs().max(1)),
        until: Instant::now() + budget,
        slots: Semaphore::new(CONCURRENCY),
        heavy: Semaphore::new(CONCURRENCY - 1),
    };
    let asked = counters(query);
    let (scrapes, counted, machines) = join!(
        prometheus.part("scrapes", prometheus.scrapes(query)),
        join_all(asked.iter().map(|&counter| async move {
            let read = prometheus.counter(counter, query);
            (counter, prometheus.part(counter.name(), read).await)
        })),
        machines::read(prometheus, query),
    );
    let (scrapes, newest, restored) = match scrapes {
        Ok((scrapes, newest, restored)) => (Ok(scrapes), newest, restored),
        Err(reason) => (Err(reason), None, false),
    };
    let counted = Counted {
        scrapes,
        restored,
        counters: counted.into_iter().collect(),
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
    /// The one that `metric` is made of; none for what a machine measures.
    const fn of(metric: Metric) -> Option<Self> {
        Some(match metric {
            Metric::ProductionDeploys => Self::Deploys,
            Metric::DeliveredMerges | Metric::MergeToProductionSeconds => Self::Deliveries,
            Metric::TaskResults => Self::Tasks,
            Metric::Operations => Self::Operations,
            Metric::OperationSeconds => Self::Durations,
            Metric::Tokens => Self::Tokens,
            Metric::UnattributedTokens => Self::UnattributedTokens,
            Metric::Cpu | Metric::Memory => return None,
        })
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Deploys => "orbit_production_deploys_total",
            Self::Deliveries => "orbit_merge_to_production_seconds_bucket",
            Self::Tasks => "orbit_task_results_total",
            Self::Operations => "orbit_operations_total",
            Self::Durations => "orbit_operation_duration_seconds_bucket",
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
        }
    }

    const fn owner(self) -> Owner {
        match self {
            Self::Deploys | Self::Deliveries | Self::Tasks => Owner::Project,
            Self::Operations => Owner::Node,
            Self::Durations | Self::Tokens | Self::UnattributedTokens | Self::Models => {
                Owner::Nobody
            }
        }
    }

    const fn load(self) -> Load {
        match self {
            Self::Operations | Self::Durations | Self::Deliveries => Load::Heavy,
            Self::Deploys
            | Self::Tasks
            | Self::Tokens
            | Self::UnattributedTokens
            | Self::Models => Load::Light,
        }
    }

    /// Whether an answer has a place for `group`.
    fn has(self, group: &str) -> bool {
        let known = |metric: Metric| metric.groups().contains(&group);
        match self {
            Self::Deploys => known(Metric::ProductionDeploys),
            Self::Tasks => known(Metric::TaskResults),
            Self::Operations => known(Metric::Operations),
            Self::Durations | Self::Deliveries => group.parse::<f64>().is_ok(),
            Self::Tokens | Self::UnattributedTokens => known(Metric::Tokens),
            Self::Models => true,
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
/// Operations on several nodes too, whose label is no node's ID.
fn selector(counter: Counter, query: &Query) -> String {
    let reach = &query.reach;
    let mut own = vec![format!("job=\"{EVENT_COUNTERS_JOB}\"")];
    match counter.owner() {
        Owner::Project => {
            own.push(format!("epoch=\"{}\"", query.epoch.simple()));
            if !reach.fleet {
                let ids: Vec<_> = reach.projects.iter().map(i64::to_string).collect();
                own.push(one_of("project_id", &ids));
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
}

impl Probe {
    const fn labels(self) -> &'static [&'static str] {
        match self {
            Self::Increase(counter)
            | Self::Observed(counter)
            | Self::Resets(counter)
            | Self::UnknownStart(counter) => counter.labels(),
            Self::Sources => &["epoch"],
            Self::Scrapes | Self::Minutes => &[],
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
            // After a reset `increase` takes all that a counter stands at for new.
            Self::Increase(counter) => {
                let (series, group) = of(counter);
                format!(
                    "sum by ({group}) (increase({series}[{range}ms]) unless resets({series}[{range}ms]) > 0) * {length} / {range}"
                )
            }
            Self::Observed(counter) => {
                let (series, group) = of(counter);
                scrapes(&format!("max by ({group}) "), &series)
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
            Self::Minutes => {
                format!("count_over_time(count(last_over_time({epoch}[5m]))[{length}ms:60s])")
            }
        }
    }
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

/// The answers, by probe, group and the end of the hour in milliseconds.
type Found = HashMap<(Probe, String, i64), f64>;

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

    fn change(&self, counter: Counter, group: &str, query: &Query) -> Option<Change> {
        if self.restored {
            return None;
        }
        let hours = |window| self.hours(counter, group, window);
        Change::between_totals(&hours(query.previous()), &hours(query.current()))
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
            let total = |window| self.total(Counter::Models, group, window);
            let (current, previous) = (total(query.current()), total(query.previous()));
            Some(ModelTokens {
                provider: provider.to_owned(),
                model: model.to_owned(),
                change: self.change(Counter::Models, group, query),
                current,
                previous,
            })
        });
        Models {
            found: models.collect(),
            reasons: BTreeSet::new(),
        }
    }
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

/// What the `group` of `counter` counted in `hour`.
fn count(scrapes: &Found, own: &Found, counter: Counter, group: &str, hour: Window) -> Count {
    let at = hour.end.timestamp_millis();
    let get = |probe| own.get(&(probe, group.to_owned(), at)).copied();
    let number = |probe| get(probe).unwrap_or(0.0);
    let target = |probe| scrapes.get(&(probe, String::new(), at)).copied();
    let target = |probe| target(probe).unwrap_or(0.0);
    let length = (hour.end - hour.start).num_milliseconds();
    let expected = Due::of(length).scrapes() as f64;
    let scrapes = target(Probe::Scrapes);
    let restored = target(Probe::Sources) > 1.0;
    let reasons = [
        (scrapes < expected, Reason::MissedScrapes),
        (restored, Reason::Restored),
        // Each epoch has only its part of the hour in which another one starts.
        (
            !restored && number(Probe::Observed(counter)) < scrapes.min(expected),
            Reason::Absent,
        ),
        (number(Probe::Resets(counter)) > 0.0, Reason::Reset),
        (
            number(Probe::UnknownStart(counter)) > 0.0,
            Reason::UnknownStart,
        ),
    ];
    let mut reasons: BTreeSet<_> = reasons
        .into_iter()
        .filter_map(|(found, reason)| found.then_some(reason))
        .collect();
    // Over a hole of more than five minutes the increase would only bridge what nobody saw.
    let whole = target(Probe::Minutes) >= (length / SCRAPE) as f64;
    let value = get(Probe::Increase(counter)).filter(|_| whole);
    if value.is_none() && reasons.is_empty() {
        reasons.insert(Reason::Pending);
    }
    Count::new(value, reasons)
}

struct Prometheus<'a> {
    client: reqwest::Client,
    url: &'a str,
    budget: String,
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
}

impl Prometheus<'_> {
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

    async fn counter(&self, counter: Counter, query: &Query) -> Result<Found, Reason> {
        let reach = &query.reach;
        let one = !reach.fleet && reach.projects.len() + reach.machines.len() == 1;
        let most = if one { MAX_SERIES } else { MAX_GRANTED_SERIES };
        self.check_size(&selector(counter, query), most, both(query))
            .await?;
        let probes = [
            Probe::Increase(counter),
            Probe::Observed(counter),
            Probe::Resets(counter),
            Probe::UnknownStart(counter),
        ];
        self.probes(&probes, query).await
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
        let body = read_bounded_bytes(response.map_err(|error| failed(&error))?, MAX_BODY)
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

    async fn probe(
        &self,
        probe: Probe,
        query: &Query,
        run: Run,
    ) -> Result<Vec<((Probe, String, i64), f64)>, Reason> {
        let load = match probe {
            Probe::Increase(counter)
            | Probe::Observed(counter)
            | Probe::Resets(counter)
            | Probe::UnknownStart(counter) => counter.load(),
            Probe::Scrapes | Probe::Sources | Probe::Minutes => Load::Light,
        };
        let expression = probe.expression(query, run.length);
        let lines = self.range(expression, run, load).await?;
        let mut found = Vec::new();
        for line in lines {
            let group = line.group(probe.labels())?;
            // Leaving out a group that the answer has no place for would hide what it counted.
            if let Probe::Increase(counter) = probe
                && !counter.has(&group)
            {
                return Err(Reason::Unavailable);
            }
            for (at, value) in line.values {
                let at = (at * 1000.0).round() as i64;
                found.push(((probe, group.clone(), at), number(&value)?));
            }
        }
        Ok(found)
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
