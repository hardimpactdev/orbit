//! Answers the question about the requests to Routes ([`orbit_proto::dashboard::routes`]) from what each machine counted.
//!
//! The agent of a machine counts by Route, only what visitors reach there first, and its counters go on when Caddy forgets its own. So
//! all there is to do is to add up by Route: what the series of a Route have at the end of an hour, less what they had at its start.
//! Each series begins with zero, so a Route that comes to a machine within the hour has all of it there, beside what it had on the one
//! before.

use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use futures::{future::try_join_all, try_join};
use orbit_proto::{
    dashboard::{
        Change, Compared, Count, Reason, Window,
        routes::{DomainRequests, Domains, FAILED, MAX_DOMAINS, MAX_ROUTES, Query, Reply, TOTAL},
    },
    metrics::NODE_EXPORTER_JOB,
};

use super::{HOUR, Line, Load, Prometheus, Run, SCRAPE, number, one_of, runs};

const REQUESTS: &str = "orbit_route_requests_total";
const FAILURES: &str = "orbit_route_failures_total";
/// The most series of all Routes together. A Route has one on each machine that it was on.
const MAX_SERIES: usize = 3000;
/// The most bytes of one answer of Prometheus: a number for each hour of a month and each Route.
const MAX_BODY: usize = 8 * 1024 * 1024;
/// How many scrapes in a row may be missing, in minutes. The counters go on meanwhile, so nothing is lost by that.
const MISSING: i64 = 5;

/// Answers `query` from the Prometheus at `url` within `budget`.
pub async fn answer(url: &str, query: &Query, budget: Duration) -> Reply {
    if query.routes.len() > MAX_ROUTES {
        return Reply::gap(query, Reason::TooLarge);
    }
    let prometheus = Prometheus::new(url, budget, MAX_BODY);
    let Some(prometheus) = prometheus.filter(|_| !query.routes.is_empty()) else {
        return Reply::gap(query, Reason::Unavailable);
    };
    match prometheus.part("Routes", read(&prometheus, query)).await {
        Ok((found, newest)) => reply(query, &found, newest),
        Err(reason) => Reply::gap(query, reason),
    }
}

/// What is asked about each Route and hour.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Ask {
    /// How much its requests went up.
    Requests,
    /// How much its failures went up, where they did.
    Failures,
    /// How many minutes have a scrape of it on any machine.
    Seen,
    /// How many of its series began in the hour.
    Began,
    /// How many of these stood above zero when they were first seen.
    UnknownStart,
    /// How many of its series went back.
    Resets,
}

const ASKS: [Ask; 6] = [
    Ask::Requests,
    Ask::Failures,
    Ask::Seen,
    Ask::Began,
    Ask::UnknownStart,
    Ask::Resets,
];

impl Ask {
    /// The query for hours that are `length` milliseconds long.
    fn expression(self, ids: &[String], length: i64) -> String {
        let of = |name| {
            format!(
                "{name}{{job=\"{NODE_EXPORTER_JOB}\",{}}}",
                one_of("route", ids)
            )
        };
        let series = of(if self == Self::Failures {
            FAILURES
        } else {
            REQUESTS
        });
        let near = MISSING * SCRAPE;
        let before = format!("last_over_time({series}[{near}ms] offset {length}ms)");
        let longer = length + near;
        match self {
            Self::Requests | Self::Failures => {
                let grown = format!(
                    "sum by (route) ((last_over_time({series}[{length}ms]) - ({before} or min_over_time({series}[{length}ms]))) unless resets({series}[{longer}ms]) > 0)"
                );
                if self == Self::Failures {
                    format!("{grown} > 0")
                } else {
                    grown
                }
            }
            Self::Seen => format!(
                "count_over_time((count by (route) (last_over_time({series}[{SCRAPE}ms])))[{length}ms:{SCRAPE}ms])"
            ),
            Self::Began => {
                format!("count by (route) (last_over_time({series}[{length}ms]) unless {before})")
            }
            Self::UnknownStart => format!(
                "count by (route) (min_over_time({series}[{length}ms]) > 0 unless {before})"
            ),
            Self::Resets => format!("count by (route) (resets({series}[{longer}ms]) > 0)"),
        }
    }
}

/// What was asked, about which Route, and the end of the hour in milliseconds.
type Place = (Ask, i64, i64);
type Found = HashMap<Place, f64>;

async fn read(
    prometheus: &Prometheus<'_>,
    query: &Query,
) -> Result<(Found, Option<DateTime<Utc>>), Reason> {
    let ids: Vec<_> = query.routes.iter().map(|one| one.id.to_string()).collect();
    let series = format!(
        "{REQUESTS}{{job=\"{NODE_EXPORTER_JOB}\",{}}}",
        one_of("route", &ids)
    );
    let both = Window {
        start: query.previous().start,
        end: query.current().end,
    };
    prometheus.check_size(&series, MAX_SERIES, both).await?;
    let windows = [query.current(), query.previous()].into_iter();
    let runs = windows.flat_map(|window| runs(window, HOUR));
    let asks = runs.flat_map(|run| ASKS.map(|ask| (ask, run)));
    let lines = asks.map(async |(ask, run)| {
        let load = if ask == Ask::Seen {
            Load::Heavy
        } else {
            Load::Light
        };
        let lines = prometheus.range(ask.expression(&ids, run.length), run, load);
        let lines = lines.await?.into_iter().map(|line| found(ask, &line));
        lines.collect::<Result<Vec<_>, _>>()
    });
    let newest = format!("max(timestamp({series}))");
    let now = Run::moment(query.current().end);
    let (lines, newest) = try_join!(
        try_join_all(lines),
        prometheus.range(newest, now, Load::Light)
    )?;
    let newest = newest.first().and_then(|line| line.values.first());
    let newest = newest.map(|(_, at)| number(at)).transpose()?;
    Ok((
        lines.into_iter().flatten().flatten().collect(),
        newest.and_then(|at| DateTime::from_timestamp_millis((at * 1000.0) as i64)),
    ))
}

fn found(ask: Ask, line: &Line) -> Result<Vec<(Place, f64)>, Reason> {
    let id = line.group(&["route"])?.parse();
    let id = id.map_err(|_| Reason::Unavailable)?;
    let values = line.values.iter().map(|(at, value)| {
        let at = (at * 1000.0).round() as i64;
        Ok(((ask, id, at), number(value)?))
    });
    values.collect()
}

/// Both groups of one Route, or of all, in one hour.
type Hour = (Window, [Count; 2]);

/// What the Route `id`, which is there since `since`, had in `hour`.
fn count(found: &Found, id: i64, since: DateTime<Utc>, hour: Window) -> [Count; 2] {
    let get = |ask| found.get(&(ask, id, hour.end.timestamp_millis())).copied();
    let any = |ask| get(ask).is_some_and(|number| number > 0.0);
    let there = hour.end - hour.start.max(since);
    let due = there.num_milliseconds().max(0) / SCRAPE;
    let short = get(Ask::Seen).unwrap_or(0.0) < (due - MISSING) as f64;
    let grown = get(Ask::Requests);
    let reasons = [
        (any(Ask::Resets), Reason::Reset),
        (any(Ask::UnknownStart), Reason::UnknownStart),
        (short && any(Ask::Began), Reason::Absent),
        (
            short && grown.is_some() && !any(Ask::Began),
            Reason::MissedScrapes,
        ),
    ];
    let reasons = reasons.into_iter();
    let mut reasons: BTreeSet<_> = reasons
        .filter_map(|(found, reason)| found.then_some(reason))
        .collect();
    if grown.is_none() && reasons.is_empty() {
        // Right after it came, or after the hour began, no scrape can be there yet.
        let begun = (1..=MISSING).contains(&due) || (due == 0 && there > TimeDelta::zero());
        reasons.insert(if begun {
            Reason::Pending
        } else {
            Reason::Absent
        });
    }
    [
        Count::new(grown, reasons.clone()),
        // One without a failure is left out of the answer.
        Count::new(grown.map(|_| get(Ask::Failures).unwrap_or(0.0)), reasons),
    ]
}

fn total(hours: &[Hour], group: usize) -> Count {
    let counts = hours.iter().map(|(_, counts)| counts[group].clone());
    Count::total(&counts.collect::<Vec<_>>())
}

fn change(previous: &[Hour], current: &[Hour], group: usize) -> Option<Change> {
    let own = |hours: &[Hour]| {
        let own = hours
            .iter()
            .map(|(hour, counts)| (*hour, counts[group].clone()));
        own.collect::<Vec<_>>()
    };
    Change::between_totals(&own(previous), &own(current))
}

fn reply(query: &Query, found: &Found, newest: Option<DateTime<Utc>>) -> Reply {
    let windows = [query.previous(), query.current()].map(|window| window.split(HOUR));
    let all: Vec<_> = query
        .routes
        .iter()
        .map(|route| {
            let hours = windows.each_ref().map(|hours| {
                let hours = hours.iter();
                let hours = hours.map(|hour| (*hour, count(found, route.id, route.since, *hour)));
                hours.collect::<Vec<Hour>>()
            });
            (route, hours)
        })
        .collect();
    let domains = all.iter().map(|(route, [previous, current])| {
        let compared = |group| Compared {
            current: total(current, group),
            previous: total(previous, group),
            change: change(previous, current, group),
        };
        DomainRequests {
            id: route.id,
            requests: compared(0),
            failed: compared(1),
        }
    });
    // All Routes together. One that was not there yet in an hour had no requests, which is no gap. With `measured`, one that was
    // never counted in either window is left out too: it is missing in both, so the others compare without it.
    let sums = |window: usize, measured: bool| {
        let hours = windows[window].iter().enumerate();
        let hours = hours.map(|(at, hour)| {
            let own = all.iter().filter(|(route, hours)| {
                let mut counts = hours.iter().flatten();
                route.since < hour.end
                    && (!measured || counts.any(|(_, [all, _])| all.value.is_some()))
            });
            let own: Vec<_> = own.map(|(_, hours)| &hours[window][at].1).collect();
            let sum = |group: usize| match &own[..] {
                [] => Count::new(None, BTreeSet::from([Reason::Absent])),
                own => Count::total(&own.iter().map(|one| one[group].clone()).collect::<Vec<_>>()),
            };
            (*hour, [sum(0), sum(1)])
        });
        hours.collect::<Vec<Hour>>()
    };
    let (previous, current) = (sums(0, false), sums(1, false));
    let mut reply = Reply::build(query, newest, ranked(domains.collect()), |group, window| {
        let hours = previous.iter().chain(&current);
        let own = hours.filter(|(hour, _)| hour.start >= window.start && hour.end <= window.end);
        total(
            &own.cloned().collect::<Vec<_>>(),
            usize::from(group == FAILED),
        )
    });
    let (previous, current) = (sums(0, true), sums(1, true));
    for series in &mut reply.series {
        series.change = change(&previous, &current, usize::from(series.group != TOTAL));
    }
    reply
}

/// The Routes with most failures first, then with most requests, then the older one. One that is not measured comes last.
fn ranked(mut all: Vec<DomainRequests>) -> Domains {
    let value = |both: &Compared| both.current.value.unwrap_or(-1.0);
    all.sort_by(|one, other| {
        let order = value(&other.failed).total_cmp(&value(&one.failed));
        let order = order.then(value(&other.requests).total_cmp(&value(&one.requests)));
        order.then(one.id.cmp(&other.id))
    });
    let more = all.len() > MAX_DOMAINS;
    all.truncate(MAX_DOMAINS);
    Domains {
        found: all,
        more,
        reasons: BTreeSet::new(),
    }
}
