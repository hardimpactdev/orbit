//! The Dashboard's question to the node that runs Metrics: what one resource counted in a period, and in as much of the period
//! before it ([`crate::rpc::kind::METRICS_DASHBOARD`]).
//!
//! A caller names a resource, a UTC end and a period, and nothing else: the node owns the queries. The node also does all the
//! arithmetic, so the Hub and its callers show the answer as it is.
//!
//! Every value is an estimate, as Prometheus extrapolates between scrapes, and keeps its fraction. What was not observed is a
//! [`Coverage::Gap`] without a value, and never zero.

use std::{collections::BTreeSet, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// How long the node works on one question. The Hub waits longer, so a node that runs out of time still says so itself.
pub const BUDGET: Duration = Duration::from_secs(10);

/// The one resource a question is about. A question adds the epoch ([`Query::epoch`]) within which each names one resource only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Scope {
    /// The Project with this ID. A database restore turns the IDs back, so it can have been another one's in an earlier epoch.
    Project { id: i64 },
    /// The node with this identity, which no other node gets. Its name is no scope: another node can have it later.
    Node { id: Uuid },
}

impl Scope {
    /// The counters that name the resource.
    #[must_use]
    pub const fn metrics(self) -> &'static [Metric] {
        match self {
            Self::Project { .. } => &[Metric::ProductionDeploys],
            Self::Node { .. } => &[Metric::Operations],
        }
    }
}

/// A counter of the Hub that the Dashboard shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Metric {
    /// Finished production deploys, by result.
    ProductionDeploys,
    /// Finished Operations, by status.
    Operations,
}

impl Metric {
    /// Every group the counter has. An answer has a series for each, also for one that was never observed.
    #[must_use]
    pub const fn groups(self) -> &'static [&'static str] {
        match self {
            Self::ProductionDeploys => &["succeeded", "failed"],
            Self::Operations => &["succeeded", "failed", "cancelled"],
        }
    }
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub scope: Scope,
    /// The epoch of the Hub's counters in which [`Self::scope`] was found to be the resource. A Project's ID counts in no other.
    pub epoch: Uuid,
    /// Where the period ends, to the millisecond.
    pub end: DateTime<Utc>,
    pub period: Period,
}

impl Query {
    /// The current window. Its last bucket is the one [`Self::end`] is in, as far as it has come. An end on a boundary ends the
    /// bucket before it.
    #[must_use]
    pub fn current(&self) -> Window {
        let end = floor(self.end, TimeDelta::milliseconds(1));
        let step = self.period.bucket();
        let last = floor(end, step);
        let whole = if last < end { last + step } else { end };
        Window {
            start: whole - self.period.length(),
            end,
        }
    }

    /// The same window one period earlier: as much time has passed in it, up to the same point of its last bucket.
    #[must_use]
    pub fn previous(&self) -> Window {
        let current = self.current();
        let length = self.period.length();
        Window {
            start: current.start - length,
            end: current.end - length,
        }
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
    /// The counters started again after a database restore, or come from another address.
    Restored,
    /// The span has only begun, and no scrape took place in it yet.
    Pending,
    /// The answer took too long.
    TimedOut,
    /// There was more to read than one answer may take.
    TooLarge,
    /// The node or its Prometheus gave no answer that can be read.
    Unavailable,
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
    /// The current count less the previous one.
    pub difference: f64,
    /// The difference as a share of the previous count. `None` when that is zero.
    pub ratio: Option<f64>,
}

impl Change {
    /// The change between two complete counts. There is none when either misses anything.
    #[must_use]
    pub fn between(previous: &Count, current: &Count) -> Option<Self> {
        let (previous, current) = (previous.complete()?, current.complete()?);
        let difference = current - previous;
        Some(Self {
            difference,
            ratio: (previous > 0.0).then(|| difference / previous),
        })
    }
}

/// One group of a counter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Series {
    pub metric: Metric,
    /// One of [`Metric::groups`].
    pub group: String,
    /// The buckets of the current window, oldest first.
    pub buckets: Vec<Bucket>,
    /// All of the current window.
    pub current: Count,
    /// All of the previous window.
    pub previous: Count,
    /// `None` unless both windows are complete.
    pub change: Option<Change>,
}

impl Series {
    /// Whether there is a change exactly when both windows are complete, with a share exactly when there is something to share.
    /// What the numbers are is the node's to say: its decimals can come through JSON a little different.
    fn compares_fairly(&self) -> bool {
        match (
            self.change,
            self.previous.complete(),
            self.current.complete(),
        ) {
            (Some(change), Some(previous), Some(_)) => change.ratio.is_some() == (previous > 0.0),
            (change, previous, current) => {
                change.is_none() && (previous.is_none() || current.is_none())
            }
        }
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
    /// Every group of every counter of the scope, in the order of [`Scope::metrics`] and [`Metric::groups`].
    pub series: Vec<Series>,
}

impl Reply {
    /// The answer to `query` whose counts `count` finds, by metric, group and hour. Each window is asked for in whole hours and
    /// what is left at its end, whatever the period's buckets are.
    #[must_use]
    pub fn build(
        query: &Query,
        newest_scrape: Option<DateTime<Utc>>,
        count: impl Fn(Metric, &str, Window) -> Count,
    ) -> Self {
        let (current, previous) = (query.current(), query.previous());
        let step = query.period.bucket();
        let mut series = Vec::new();
        for &metric in query.scope.metrics() {
            for &group in metric.groups() {
                let total = |window: Window| {
                    let hours = window.split(TimeDelta::hours(1));
                    let counts: Vec<_> = hours
                        .into_iter()
                        .map(|hour| count(metric, group, hour))
                        .collect();
                    Count::total(&counts)
                };
                let buckets: Vec<_> = current
                    .split(step)
                    .into_iter()
                    .map(|window| Bucket {
                        window,
                        partial: window.end - window.start < step,
                        count: total(window),
                    })
                    .collect();
                let (now, before) = (total(current), total(previous));
                series.push(Series {
                    metric,
                    group: group.to_owned(),
                    buckets,
                    change: Change::between(&before, &now),
                    current: now,
                    previous: before,
                });
            }
        }
        Self {
            scope: query.scope,
            period: query.period,
            current,
            previous,
            newest_scrape,
            series,
        }
    }

    /// The answer to `query` when nothing could be read: every bucket is there, as a gap.
    #[must_use]
    pub fn gap(query: &Query, reason: Reason) -> Self {
        Self::build(query, None, |_, _, _| {
            Count::new(None, BTreeSet::from([reason]))
        })
    }

    /// Why this is no answer to `query`, if so: it has more than one may have, is about something else, or contradicts itself.
    #[must_use]
    pub fn fault(&self, query: &Query) -> Option<Reason> {
        let expected = Self::gap(query, Reason::Unavailable);
        let size = |reply: &Self| {
            let buckets = reply.series.iter().map(|one| one.buckets.len());
            (reply.series.len(), buckets.sum::<usize>())
        };
        let ((series, buckets), (most_series, most_buckets)) = (size(self), size(&expected));
        if series > most_series || buckets > most_buckets {
            return Some(Reason::TooLarge);
        }
        let shape = |reply: &Self| {
            let series = reply.series.iter().map(|one| {
                let buckets = one.buckets.iter().map(|b| (b.window, b.partial));
                (one.metric, one.group.clone(), buckets.collect::<Vec<_>>())
            });
            (
                (reply.scope, reply.period, reply.current, reply.previous),
                series.collect::<Vec<_>>(),
            )
        };
        let sound = self.series.iter().all(|one| {
            one.buckets.iter().all(|bucket| bucket.count.sound())
                && one.current.sound()
                && one.previous.sound()
                && one.compares_fairly()
        });
        (shape(self) != shape(&expected) || !sound).then_some(Reason::Unavailable)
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
            end: end.parse().unwrap(),
            period,
        }
    }

    #[test]
    fn a_query_names_one_resource_an_end_and_a_known_period_and_nothing_else() {
        let asked = json!({"scope": {"type": "project", "id": 7}, "epoch": Uuid::from_u128(1), "end": "2026-12-30T10:42:05Z", "period": "24h"});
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
        assert_eq!(with(|r| drop(r.series.pop())), unavailable);
        assert_eq!(
            with(|r| r.series[0].buckets[0].count.value = None),
            unavailable
        );
        assert_eq!(
            with(|r| r.series[0].previous = Count::new(None, BTreeSet::from([Reason::Absent]))),
            unavailable,
            "a change without a complete previous window"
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
        let change = series.change.unwrap();
        assert_eq!(change.difference, -10.0);
        assert!((change.ratio.unwrap() + 10.0 / 11.0).abs() < 1e-12);
        assert_eq!(reply.fault(&asked), None);

        // A change that no complete previous window stands behind is still refused, and so is one that is missing.
        let change = reply.series[0].change.take();
        assert_eq!(reply.fault(&asked), Some(Reason::Unavailable));
        reply.series[0].change = change;
        reply.series[0].previous = Count::new(Some(11.0), BTreeSet::from([Reason::MissedScrapes]));
        assert_eq!(reply.fault(&asked), Some(Reason::Unavailable));
    }
}
