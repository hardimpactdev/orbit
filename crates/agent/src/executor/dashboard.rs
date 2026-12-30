//! Answers the Dashboard's question ([`orbit_proto::dashboard`]) from the Prometheus that Metrics runs on this node.
//!
//! The queries are fixed. A caller fills in one resource's identity, which every selector filters on before anything is
//! grouped. Each query reads whole hours, and the answer adds those up to its buckets and windows, so an hour that was not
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
            .check_size(&selector(metric, query.scope), previous.start, current.end)
            .await?;
    }
    let probes = query
        .scope
        .metrics()
        .iter()
        .flat_map(|&metric| {
            [Probe::Increase, Probe::Resets, Probe::UnknownStart].map(|p| p(metric))
        })
        .chain([Probe::Scrapes, Probe::Sources, Probe::Minutes]);
    let asks: Vec<_> = [current, previous]
        .into_iter()
        .flat_map(runs)
        .flat_map(|run| probes.clone().map(move |probe| (probe, run)))
        .collect();
    let found: Vec<_> = stream::iter(asks)
        .map(|(probe, run)| prometheus.probe(probe, query.scope, run))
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

/// The series of `metric` that belong to `scope`. The label holds the resource's identity: for a node its ID, not its name.
/// The values are a number and a UUID, so there is nothing to escape.
fn selector(metric: Metric, scope: Scope) -> String {
    let (name, _) = names(metric);
    let resource = match scope {
        Scope::Project { id } => format!("project_id=\"{id}\""),
        Scope::Node { id } => format!("node=\"{}\"", id.hyphenated()),
    };
    format!("{name}{{job=\"{EVENT_COUNTERS_JOB}\",{resource}}}")
}

/// Hours of the same length, by their ends.
#[derive(Clone, Copy)]
struct Run {
    first: DateTime<Utc>,
    last: DateTime<Utc>,
    seconds: i64,
}

/// The hours of `window`: the whole ones, and the one it ends in.
fn runs(window: Window) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    for hour in window.split(TimeDelta::hours(1)) {
        let seconds = (hour.end - hour.start).num_seconds();
        match runs.last_mut() {
            Some(run) if run.seconds == seconds => run.last = hour.end,
            _ => runs.push(Run {
                first: hour.end,
                last: hour.end,
                seconds,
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
    /// How many counters of each group went back.
    Resets(Metric),
    /// How many counters of each group were above zero when they were first seen.
    UnknownStart(Metric),
    /// How often the counters were scraped.
    Scrapes,
    /// How many epochs and addresses the counters had.
    Sources,
    /// How many of its minutes have a scrape at most five minutes before.
    Minutes,
}

impl Probe {
    const fn group(self) -> Option<&'static str> {
        match self {
            Self::Increase(metric) | Self::Resets(metric) | Self::UnknownStart(metric) => {
                Some(names(metric).1)
            }
            Self::Scrapes | Self::Sources | Self::Minutes => None,
        }
    }

    /// The query, for hours that are `seconds` long.
    ///
    /// Each range starts one scrape before its hour. Without that, no hour would have what happened between the last scrape of
    /// one and the first of the next. `increase` estimates for its whole range, so the estimate is cut back to the hour.
    fn expression(self, scope: Scope, seconds: i64) -> String {
        let range = seconds + SCRAPE_SECONDS;
        let epoch =
            format!("orbit_counter_epoch_start_timestamp_seconds{{job=\"{EVENT_COUNTERS_JOB}\"}}");
        match self {
            // After a reset `increase` takes all that a counter stands at for new.
            Self::Increase(metric) => {
                let (series, group) = (selector(metric, scope), names(metric).1);
                format!(
                    "sum by ({group}) (increase({series}[{range}s]) unless resets({series}[{range}s]) > 0) * {seconds} / {range}"
                )
            }
            Self::Resets(metric) => {
                let (series, group) = (selector(metric, scope), names(metric).1);
                format!("count by ({group}) (resets({series}[{range}s]) > 0)")
            }
            Self::UnknownStart(metric) => {
                let (series, group) = (selector(metric, scope), names(metric).1);
                format!(
                    "count by ({group}) (min_over_time({series}[{range}s]) > 0 unless last_over_time({series}[{SCRAPE_SECONDS}s] offset {seconds}s))"
                )
            }
            Self::Scrapes => format!("sum(count_over_time({epoch}[{range}s]))"),
            Self::Sources => format!("count(count_over_time({epoch}[{range}s]))"),
            Self::Minutes => {
                format!("count_over_time(count(last_over_time({epoch}[5m]))[{seconds}s:60s])")
            }
        }
    }
}

/// The answers, by probe, group and the end of the hour.
struct Found(HashMap<(Probe, String, i64), f64>);

impl Found {
    fn count(&self, metric: Metric, group: &str, hour: Window) -> Count {
        let seconds = (hour.end - hour.start).num_seconds();
        let get = |probe: Probe| {
            let group = if probe.group().is_some() { group } else { "" };
            let key = (probe, group.to_owned(), hour.end.timestamp());
            self.0.get(&key).copied()
        };
        let some = |probe, least: f64| get(probe).is_some_and(|value| value >= least);
        let expected = |seconds: i64| (seconds / SCRAPE_SECONDS) as f64;
        let reasons = [
            (
                !some(Probe::Scrapes, expected(seconds + SCRAPE_SECONDS)),
                Reason::MissedScrapes,
            ),
            (some(Probe::Sources, 2.0), Reason::Restored),
            (some(Probe::Resets(metric), 1.0), Reason::Reset),
            (some(Probe::UnknownStart(metric), 1.0), Reason::UnknownStart),
        ];
        let mut reasons: BTreeSet<_> = reasons
            .into_iter()
            .filter_map(|(found, reason)| found.then_some(reason))
            .collect();
        // Over a longer hole than that the increase would only bridge what nobody saw.
        let value =
            get(Probe::Increase(metric)).filter(|_| some(Probe::Minutes, expected(seconds)));
        if value.is_none() && reasons.is_empty() {
            reasons.insert(Reason::Absent);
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
            ("start", start.timestamp().to_string()),
            ("end", end.timestamp().to_string()),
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
            ("start", run.first.timestamp().to_string()),
            ("end", run.last.timestamp().to_string()),
            ("step", "3600".to_owned()),
            ("timeout", self.budget.clone()),
        ];
        let matrix: Matrix = self.read("query_range", &parameters).await?;
        Ok(matrix.result)
    }

    async fn probe(
        &self,
        probe: Probe,
        scope: Scope,
        run: Run,
    ) -> Result<Vec<((Probe, String, i64), f64)>, Reason> {
        let lines = self
            .range(probe.expression(scope, run.seconds), run)
            .await?;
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
                found.push(((probe, group.clone(), at as i64), number(&value)?));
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
            seconds: 0,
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

/// A sample's value. An infinite one or none is no count.
fn number(text: &str) -> Result<f64, Reason> {
    text.parse()
        .ok()
        .filter(|value: &f64| value.is_finite())
        .ok_or(Reason::Unavailable)
}

#[cfg(test)]
mod tests;
