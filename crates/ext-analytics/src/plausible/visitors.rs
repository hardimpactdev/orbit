//! The distinct visitors of a site in exactly the spans that the Dashboard shows, from Plausible's Stats API v2.
//!
//! A visitor who comes back is one visitor in the total and one in each bucket with a visit. So Plausible counts the total and the
//! buckets separately, and nothing here adds numbers up.

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use orbit_extension::{
    dashboard::{Period, Window},
    insights::{Gap, Visitors},
};
use serde::Deserialize;
use serde_json::json;
use tokio::time::Instant;

use super::{Plausible, stats::ReadError};

/// How Plausible counts in the buckets of a period.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Grain {
    Hour,
    Day,
}

impl Grain {
    /// Plausible has no bucket of three hours, which the parts of a week are.
    const fn of(period: Period) -> Option<Self> {
        match period {
            Period::Day => Some(Self::Hour),
            Period::Week => None,
            Period::Month => Some(Self::Day),
        }
    }

    const fn dimension(self) -> &'static str {
        match self {
            Self::Hour => "time:hour",
            Self::Day => "time:day",
        }
    }

    /// How Plausible names the bucket that begins at `start`, `offset` seconds east of UTC. `None` when its buckets begin at
    /// other times than those in UTC.
    fn label(self, start: DateTime<Utc>, offset: i32) -> Option<String> {
        let local = start.naive_utc() + TimeDelta::seconds(offset.into());
        match self {
            Self::Hour if offset % 3600 == 0 => Some(local.format("%F %T").to_string()),
            Self::Day if offset == 0 => Some(local.format("%F").to_string()),
            Self::Hour | Self::Day => None,
        }
    }
}

#[derive(Deserialize)]
struct Report {
    results: Vec<Row>,
    #[serde(default)]
    meta: Meta,
    query: Echo,
}

#[derive(Deserialize)]
struct Row {
    metrics: [u64; 1],
    dimensions: Vec<String>,
}

#[derive(Default, Deserialize)]
struct Meta {
    time_labels: Option<Vec<String>>,
}

/// The question as Plausible took it, with its times in the site's timezone.
#[derive(Deserialize)]
struct Echo {
    date_range: [String; 2],
}

impl Echo {
    /// How many seconds east of UTC the site is over the whole span: `None` when that changes within it.
    fn offset(&self, asked: [DateTime<Utc>; 2]) -> Result<Option<i32>, ReadError> {
        let mut offsets = [0; 2];
        for ((offset, text), asked) in offsets.iter_mut().zip(&self.date_range).zip(asked) {
            let at = DateTime::parse_from_rfc3339(text).map_err(|_| ReadError::INVALID_RESPONSE)?;
            if at != asked {
                return Err(ReadError::INVALID_RESPONSE);
            }
            *offset = at.offset().local_minus_utc();
        }
        Ok((offsets[0] == offsets[1]).then_some(offsets[0]))
    }
}

/// The first and the last second of `window`. Plausible counts in whole seconds and includes the last one.
fn seconds(window: Window) -> [DateTime<Utc>; 2] {
    let last = window.end - TimeDelta::nanoseconds(1);
    [
        window.start,
        last - TimeDelta::nanoseconds(last.timestamp_subsec_nanos().into()),
    ]
}

impl Plausible {
    /// The visitors of the site `domain` in `window`, in the buckets of `period`. What does not come before `until` is a gap.
    pub(crate) async fn visitors(
        &self,
        domain: &str,
        window: Window,
        period: Period,
        until: Instant,
    ) -> Visitors {
        let (total, buckets) = tokio::join!(
            in_time(until, self.total(domain, window)),
            in_time(until, self.buckets(domain, window, period)),
        );
        Visitors { total, buckets }
    }

    async fn total(&self, domain: &str, window: Window) -> Result<u64, Gap> {
        let report = self.query(domain, window, None).await?;
        let known = report.query.offset(seconds(window));
        match (known, &*report.results) {
            (Ok(_), [row]) if row.dimensions.is_empty() => Ok(row.metrics[0]),
            _ => Err(ReadError::INVALID_RESPONSE.gap()),
        }
    }

    async fn buckets(&self, domain: &str, window: Window, period: Period) -> Result<Vec<u64>, Gap> {
        let grain = Grain::of(period).ok_or(Gap::UnsupportedGranularity)?;
        let report = self.query(domain, window, Some(grain)).await?;
        in_buckets(&report, grain, window, period)
    }

    async fn query(
        &self,
        domain: &str,
        window: Window,
        grain: Option<Grain>,
    ) -> Result<Report, Gap> {
        let range = seconds(window).map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true));
        let mut question = json!({"site_id": domain, "metrics": ["visitors"], "date_range": range});
        if let Some(grain) = grain {
            question["dimensions"] = json!([grain.dimension()]);
            // Plausible leaves out a bucket without a visit. Only its label says that it was counted.
            question["include"] = json!({"time_labels": true});
        }
        let request = self.client.post(format!("{}/api/v2/query", self.origin));
        self.read(request.json(&question))
            .await
            .map_err(|error| error.gap())
    }
}

async fn in_time<T>(until: Instant, read: impl Future<Output = Result<T, Gap>>) -> Result<T, Gap> {
    let read = tokio::time::timeout_at(until, read).await;
    read.unwrap_or(Err(Gap::TimedOut))
}

/// The numbers of `report` in the buckets of `window`.
fn in_buckets(
    report: &Report,
    grain: Grain,
    window: Window,
    period: Period,
) -> Result<Vec<u64>, Gap> {
    let invalid = || ReadError::INVALID_RESPONSE.gap();
    let offset = report.query.offset(seconds(window));
    let offset = offset
        .map_err(|error| error.gap())?
        .ok_or(Gap::UnsupportedGranularity)?;
    let labels = report.meta.time_labels.as_ref().ok_or_else(invalid)?;
    let parts = window.split(period.bucket()).into_iter();
    let parts = parts.map(|part| {
        let label = grain.label(part.start, offset);
        let label = label.ok_or(Gap::UnsupportedGranularity)?;
        let row = report
            .results
            .iter()
            .find(|row| row.dimensions == [label.as_str()]);
        match row {
            Some(row) => Ok(row.metrics[0]),
            None if labels.contains(&label) => Ok(0),
            None => Err(invalid()),
        }
    });
    let found = parts.collect::<Result<_, _>>()?;
    // A row that is in no bucket has visitors that would go missing here.
    let labelled = report.results.iter().all(|row| {
        let label = |part: Window| grain.label(part.start, offset);
        let mut parts = window.split(period.bucket()).into_iter();
        parts.any(|part| label(part).is_some_and(|label| row.dimensions == [label]))
    });
    if labelled { Ok(found) } else { Err(invalid()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str) -> DateTime<Utc> {
        text.parse().expect("a fixture time")
    }

    fn report(range: [&str; 2], labels: &[&str], rows: &[(&str, u64)]) -> Report {
        let rows = rows
            .iter()
            .map(|(label, visitors)| json!({"metrics": [visitors], "dimensions": [label]}));
        serde_json::from_value(json!({
            "results": rows.collect::<Vec<_>>(),
            "meta": {"time_labels": labels},
            "query": {"site_id": "shop.example", "date_range": range},
        }))
        .expect("a fixture report")
    }

    /// Only a timezone whose hours or days begin with those in UTC has numbers for the Dashboard's buckets.
    #[test]
    fn buckets_are_read_in_the_sites_timezone_and_only_when_they_are_the_same_spans() {
        let hours = Window {
            start: at("2026-12-30T22:00:00Z"),
            end: at("2026-12-31T00:20:00Z"),
        };
        assert_eq!(seconds(hours)[1], at("2026-12-31T00:19:59Z"));
        let read = |range, labels: &[&str], rows: &[(&str, u64)]| {
            in_buckets(
                &report(range, labels, rows),
                Grain::Hour,
                hours,
                Period::Day,
            )
        };
        let paris = ["2026-12-30T23:00:00+01:00", "2026-12-31T01:19:59+01:00"];
        let labels = [
            "2026-12-30 23:00:00",
            "2026-12-31 00:00:00",
            "2026-12-31 01:00:00",
        ];
        let rows = [("2026-12-30 23:00:00", 4), ("2026-12-31 01:00:00", 2)];
        assert_eq!(read(paris, &labels, &rows), Ok(vec![4, 0, 2]));
        // Without its label a bucket was not counted, so it has no zero.
        assert_eq!(read(paris, &labels[..1], &rows), Err(Gap::Unavailable));
        let other = [rows[0], ("2026-12-31 09:00:00", 2)];
        assert_eq!(read(paris, &labels, &other), Err(Gap::Unavailable));
        // The offset of Kathmandu is no whole hour, and a clock change leaves no single one.
        let kathmandu = ["2026-12-31T03:45:00+05:45", "2026-12-31T06:04:59+05:45"];
        let changed = ["2026-12-30T22:00:00+00:00", "2026-12-31T01:19:59+01:00"];
        for range in [kathmandu, changed] {
            assert_eq!(
                read(range, &labels, &rows),
                Err(Gap::UnsupportedGranularity)
            );
        }
        // An answer about another span is none.
        let wrong = ["2026-12-30T22:00:00Z", "2026-12-31T00:59:59Z"];
        assert_eq!(read(wrong, &labels, &rows), Err(Gap::Unavailable));

        let days = Window {
            start: at("2026-12-30T00:00:00Z"),
            end: at("2026-12-31T10:00:00Z"),
        };
        let read = |range| {
            let report = report(range, &["2026-12-30", "2026-12-31"], &[("2026-12-31", 7)]);
            in_buckets(&report, Grain::Day, days, Period::Month)
        };
        let utc = ["2026-12-30T00:00:00Z", "2026-12-31T09:59:59Z"];
        assert_eq!(read(utc), Ok(vec![0, 7]));
        let paris = ["2026-12-30T01:00:00+01:00", "2026-12-31T10:59:59+01:00"];
        assert_eq!(read(paris), Err(Gap::UnsupportedGranularity));
    }
}
