//! Answers the Dashboard's question ([`orbit_proto::dashboard`]) from the Prometheus that Metrics runs on this node.
//!
//! The queries are fixed. A caller fills in one resource's identity, which every selector filters on before anything is
//! grouped, and for a Project on the epoch that its ID belongs to. Each query reads whole hours, and the answer adds those up to its buckets and windows, so an hour that was not
//! observed costs its bucket no more than that hour.
//!
//! Only reads go to Prometheus. Whatever keeps it from answering makes the answer a gap that says why.

use std::{collections::BTreeSet, collections::HashMap, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use futures::{StreamExt as _, TryStreamExt as _, stream};
use orbit_http::{BodyError, hardened_client, read_bounded_bytes};
use orbit_proto::{
    dashboard::{Count, Metric, Query, Reason, Reply, Scope, Window},
    metrics::{EVENT_COUNTERS_JOB, SCRAPE_SECONDS},
};
use serde::{Deserialize, de::DeserializeOwned, de::IgnoredAny};

/// The milliseconds between two scrapes.
const SCRAPE: i64 = SCRAPE_SECONDS * 1000;
/// The most series one counter may have for a resource. With the fixed hours and ranges it bounds the samples a query reads.
const MAX_SERIES: usize = 1000;
/// The most bytes of one answer of Prometheus. Three groups over 30 days in hours take a tenth of it.
const MAX_BODY: usize = 512 * 1024;
/// How many queries run at once.
const CONCURRENCY: usize = 4;

/// Answers `query` from the Prometheus at `url` within `budget`.
pub(super) async fn answer(url: &str, query: &Query, budget: Duration) -> Reply {
    let read = tokio::time::timeout(budget, read(url, query, budget)).await;
    read.unwrap_or(Err(Reason::TimedOut))
        .unwrap_or_else(|reason| {
            tracing::warn!(?reason, "the Dashboard query was not answered");
            Reply::gap(query, reason)
        })
}

async fn read(url: &str, query: &Query, budget: Duration) -> Result<Reply, Reason> {
    let client = hardened_client(Duration::from_secs(2), budget)
        .build()
        .map_err(|_| Reason::Unavailable)?;
    let prometheus = Prometheus {
        client,
        url,
        budget: format!("{}s", budget.as_secs().max(1)),
    };
    let (current, previous) = (query.current(), query.previous());
    for &metric in query.scope.metrics() {
        prometheus
            .check_size(&selector(metric, query), previous.start, current.end)
            .await?;
    }
    let probes = query
        .scope
        .metrics()
        .iter()
        .flat_map(|&metric| {
            [
                Probe::Increase,
                Probe::Observed,
                Probe::Resets,
                Probe::UnknownStart,
            ]
            .map(|p| p(metric))
        })
        .chain([Probe::Scrapes, Probe::Sources, Probe::Minutes]);
    let asks: Vec<_> = [current, previous]
        .into_iter()
        .flat_map(runs)
        .flat_map(|run| probes.clone().map(move |probe| (probe, run)))
        .collect();
    let found: Vec<_> = stream::iter(asks)
        .map(|(probe, run)| prometheus.probe(probe, query, run))
        .buffer_unordered(CONCURRENCY)
        .try_collect()
        .await?;
    let found = Found(found.into_iter().flatten().collect());
    let newest = prometheus.newest_scrape(current.end).await?;
    Ok(Reply::build(query, newest, |metric, group, hour| {
        found.count(metric, group, hour)
    }))
}

/// The name of a counter and the label its groups are in.
const fn names(metric: Metric) -> (&'static str, &'static str) {
    match metric {
        Metric::ProductionDeploys => ("orbit_production_deploys_total", "result"),
        Metric::Operations => ("orbit_operations_total", "status"),
    }
}

/// The series of `metric` that belong to the resource of `query`. The labels hold its identity: for a node its ID, not its name,
/// and for a Project its number within the epoch, as an earlier epoch can have another one's under it. The values are numbers
/// and UUIDs, so there is nothing to escape.
fn selector(metric: Metric, query: &Query) -> String {
    let (name, _) = names(metric);
    let resource = match query.scope {
        Scope::Project { id } => {
            format!("epoch=\"{}\",project_id=\"{id}\"", query.epoch.simple())
        }
        Scope::Node { id } => format!("node=\"{}\"", id.hyphenated()),
    };
    format!("{name}{{job=\"{EVENT_COUNTERS_JOB}\",{resource}}}")
}

/// Hours of the same length, by their ends.
#[derive(Clone, Copy)]
struct Run {
    first: DateTime<Utc>,
    last: DateTime<Utc>,
    /// How long each is, in milliseconds.
    length: i64,
}

/// The hours of `window`: the whole ones, and the one it ends in.
fn runs(window: Window) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for hour in window.split(TimeDelta::hours(1)) {
        let length = (hour.end - hour.start).num_milliseconds();
        match runs.last_mut() {
            Some(run) if run.length == length => run.last = hour.end,
            _ => runs.push(Run {
                first: hour.end,
                last: hour.end,
                length,
            }),
        }
    }
    runs
}

/// What is asked about each hour.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Probe {
    /// How much the counters of each group went up.
    Increase(Metric),
    /// How many of those scrapes had a counter of each group, by the one that most had.
    Observed(Metric),
    /// How many counters of each group went back.
    Resets(Metric),
    /// How many counters of each group were above zero when they were first seen.
    UnknownStart(Metric),
    /// How often the counters were scraped, as [`Due`] counts it.
    Scrapes,
    /// How many epochs and addresses the counters had.
    Sources,
    /// How many of its minutes have a scrape at most five minutes before.
    Minutes,
}

impl Probe {
    const fn group(self) -> Option<&'static str> {
        match self {
            Self::Increase(metric)
            | Self::Observed(metric)
            | Self::Resets(metric)
            | Self::UnknownStart(metric) => Some(names(metric).1),
            Self::Scrapes | Self::Sources | Self::Minutes => None,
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
        let of = |metric| (selector(metric, query), names(metric).1);
        let scrapes = |by: &str, series: &str| Due::of(length).expression(by, series);
        match self {
            // After a reset `increase` takes all that a counter stands at for new.
            Self::Increase(metric) => {
                let (series, group) = of(metric);
                format!(
                    "sum by ({group}) (increase({series}[{range}ms]) unless resets({series}[{range}ms]) > 0) * {length} / {range}"
                )
            }
            Self::Observed(metric) => {
                let (series, group) = of(metric);
                scrapes(&format!("max by ({group}) "), &series)
            }
            Self::Resets(metric) => {
                let (series, group) = of(metric);
                format!("count by ({group}) (resets({series}[{range}ms]) > 0)")
            }
            Self::UnknownStart(metric) => {
                let (series, group) = of(metric);
                format!(
                    "count by ({group}) (min_over_time({series}[{range}ms]) > 0 unless last_over_time({series}[{SCRAPE}ms] offset {length}ms))"
                )
            }
            Self::Scrapes => scrapes("sum", &epoch),
            Self::Sources => format!("count(count_over_time({epoch}[{range}ms]))"),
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
struct Found(HashMap<(Probe, String, i64), f64>);

impl Found {
    fn count(&self, metric: Metric, group: &str, hour: Window) -> Count {
        let get = |probe: Probe| {
            let group = if probe.group().is_some() { group } else { "" };
            let key = (probe, group.to_owned(), hour.end.timestamp_millis());
            self.0.get(&key).copied()
        };
        let number = |probe| get(probe).unwrap_or(0.0);
        let length = (hour.end - hour.start).num_milliseconds();
        let expected = Due::of(length).scrapes() as f64;
        let scrapes = number(Probe::Scrapes);
        let restored = number(Probe::Sources) > 1.0;
        let reasons = [
            (scrapes < expected, Reason::MissedScrapes),
            (restored, Reason::Restored),
            // Each epoch has only its part of the hour in which another one starts.
            (
                !restored && number(Probe::Observed(metric)) < scrapes.min(expected),
                Reason::Absent,
            ),
            (number(Probe::Resets(metric)) > 0.0, Reason::Reset),
            (
                number(Probe::UnknownStart(metric)) > 0.0,
                Reason::UnknownStart,
            ),
        ];
        let mut reasons: BTreeSet<_> = reasons
            .into_iter()
            .filter_map(|(found, reason)| found.then_some(reason))
            .collect();
        // Over a hole of more than five minutes the increase would only bridge what nobody saw.
        let whole = number(Probe::Minutes) >= (length / SCRAPE) as f64;
        let value = get(Probe::Increase(metric)).filter(|_| whole);
        if value.is_none() && reasons.is_empty() {
            reasons.insert(Reason::Pending);
        }
        Count::new(value, reasons)
    }
}

struct Prometheus<'a> {
    client: reqwest::Client,
    url: &'a str,
    budget: String,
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

impl Prometheus<'_> {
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

    /// Refuses a counter with more than [`MAX_SERIES`] series before any query reads their samples.
    async fn check_size(
        &self,
        selector: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<(), Reason> {
        let parameters = [
            ("match[]", selector.to_owned()),
            ("start", seconds(start)),
            ("end", seconds(end)),
            ("limit", (MAX_SERIES + 1).to_string()),
        ];
        let series: Vec<IgnoredAny> = self.read("series", &parameters).await?;
        if series.len() > MAX_SERIES {
            return Err(Reason::TooLarge);
        }
        Ok(())
    }

    async fn range(&self, expression: String, run: Run) -> Result<Vec<Line>, Reason> {
        let parameters = [
            ("query", expression),
            ("start", seconds(run.first)),
            ("end", seconds(run.last)),
            ("step", "3600".to_owned()),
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
        let lines = self.range(probe.expression(query, run.length), run).await?;
        let mut found = Vec::new();
        for mut line in lines {
            let group = match probe.group() {
                None => String::new(),
                Some(label) => line.metric.remove(label).ok_or(Reason::Unavailable)?,
            };
            // Leaving out a group that the answer has no place for would hide what it counted.
            if let Probe::Increase(metric) = probe
                && !metric.groups().contains(&group.as_str())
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
        let run = Run {
            first: end,
            last: end,
            length: 0,
        };
        let lines = self.range(expression, run).await?;
        let Some((_, at)) = lines.first().and_then(|line| line.values.first()) else {
            return Ok(None);
        };
        Ok(DateTime::from_timestamp_millis(
            (number(at)? * 1000.0) as i64,
        ))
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
