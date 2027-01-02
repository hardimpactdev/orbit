//! Answers the question about the database servers ([`orbit_proto::dashboard::databases`]) from what the agent of each machine measured.
//!
//! Each agent measures once a minute, and its exporter has a server's numbers only while that was measured. So the minutes of an hour
//! that have a number say how much of it is known, and the scrapes of the exporter itself say why the others have none.
//!
//! The counters of slow queries go on while nobody measures. Each hour is what the last sample of them stands at, less what the last one
//! before the hour did, also when that is up to an hour older. Every sample counts, wherever in the hour it is. An hour without a slow
//! query is left out of an answer, so a month of every database fits into one.
//!
//! A counter is one that the agent of a machine began at some time, which it says. Every exporter that the machine had reads the same one,
//! so the series of these are one counter and count once. A server that moves has one on each machine, and both count. So does one that the
//! agent began again after it lost its counts. What a counter has when it is first seen is new, unless it began long before.
//!
//! Each query has all servers, and how many are made does not depend on how many there are. One that cannot be read takes only its own
//! numbers along.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use futures::{future::try_join_all, join, try_join};
use orbit_proto::{
    dashboard::{
        Change, Compared, Count, Reason, Window,
        databases::{Database, DatabaseUse, Highest, Query, Reply, Server, ServerUse},
        runs::{List, MAX_LISTED},
    },
    metrics::NODE_EXPORTER_JOB,
};

use super::{HOUR, Line, Load, PART, Prometheus, Run, SCRAPE, number, one_of, runs};

const CONNECTIONS: &str = "orbit_database_connections";
const LIMIT: &str = "orbit_database_connections_max";
const SLOW: &str = "orbit_database_slow_queries_total";
/// When each of these counters began, in seconds.
const START: &str = "orbit_database_slow_queries_start_timestamp_seconds";
/// When the last slow query came for which a server did not say in which database it was, in seconds.
const UNPLACED: &str = "orbit_database_slow_queries_unplaced_timestamp_seconds";
/// The labels that the series of one place for a counter share: each exporter of the machine has its own there.
const PLACE: &str = "node, server, database";
/// The most series of slow queries. A server has one for each database on each machine that it was on.
const MAX_SERIES: usize = 3000;
/// The most bytes of one answer of Prometheus: a number for each hour of two months and each server.
const MAX_BODY: usize = 12 * 1024 * 1024;
/// How many minutes of an hour may be missing. What is there stands for these, so the hour is taken for complete.
const MISSING: i64 = 5;
/// How long before an hour the last number of a counter may be from, in milliseconds.
const BEFORE: i64 = HOUR.num_milliseconds();
/// The most spans of hours with new counters that are read each by itself. With more, those that are nearest to each other are read as one.
const MAX_SPANS: usize = 100;
/// How long before the end of a window the limit of a server is taken from any of its series, in milliseconds.
const LATELY: i64 = 5 * SCRAPE;

/// Answers `query` from the Prometheus at `url` within `budget`.
pub async fn answer(url: &str, query: &Query, budget: Duration) -> Reply {
    if let Some(reason) = query.refused() {
        return Reply::gap(query, reason);
    }
    let prometheus = Prometheus::new(url, budget, MAX_BODY);
    let Some(prometheus) = &prometheus.filter(|_| !query.servers.is_empty()) else {
        return Reply::gap(query, Reason::Unavailable);
    };
    // Without these nobody knows what was measured.
    let measured = async {
        try_join!(
            newest(prometheus, query),
            hours(prometheus, query, Ask::Measured),
            hours(prometheus, query, Ask::Scraped)
        )
    };
    let slow = prometheus.part("slow queries", slow(prometheus, query));
    let (measured, shares, peaks, limits, slow) = join!(
        prometheus.part("the measurements of database servers", measured),
        prometheus.part("database connections", hours(prometheus, query, Ask::Share)),
        prometheus.part(
            "most database connections",
            hours(prometheus, query, Ask::Peak)
        ),
        prometheus.part("limits of database connections", limits(prometheus, query)),
        slow,
    );
    let (newest, measured, scraped) = match measured {
        Ok(measured) => measured,
        Err(reason) => return Reply::gap(query, reason),
    };
    let read = Read {
        query,
        nodes: nodes(query),
        measured,
        scraped,
        shares,
        slow,
    };
    let mut reply = read.reply(newest);
    // When the highest share was takes another look at that hour, for the servers that are listed.
    let listed: Vec<_> = reply.servers.found.iter().map(|one| one.id).collect();
    let peaks = match peaks {
        Ok(peaks) => {
            let moments = moments(prometheus, query, &listed, &peaks);
            prometheus.part("when connections were most", moments).await
        }
        Err(reason) => Err(reason),
    };
    for unread in [peaks.as_ref().err(), limits.as_ref().err()] {
        reply.servers.reasons.extend(unread);
    }
    for one in &mut reply.servers.found {
        let (peaks, limits) = (peaks.as_ref().ok(), limits.as_ref().ok());
        one.highest = peaks.and_then(|all| all.get(&one.id).copied());
        one.limit = limits.and_then(|all| all.get(&(one.id, NONE)).copied());
    }
    reply
}

/// What is asked about each hour.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    /// The mean share of the connections that each server used.
    Share,
    /// The highest share of a minute, in the current window only.
    Peak,
    /// In how many minutes each server was measured.
    Measured,
    /// In how many minutes the exporter of each machine was scraped.
    Scraped,
    /// In how many minutes each server told its slow queries.
    Told,
    /// In how many of these it told them by database.
    Placed,
}

/// The series `name` of the servers of `query`.
fn selector(name: &str, query: &Query) -> String {
    let ids: Vec<_> = query.servers.iter().map(|one| one.id.to_string()).collect();
    series(name, &ids)
}

/// The series `name` of the servers `ids`.
fn series(name: &str, ids: &[String]) -> String {
    let own = one_of("server", ids);
    format!("{name}{{job=\"{NODE_EXPORTER_JOB}\",{own}}}")
}

/// Those of `series` that count what is in no database. Every server that tells slow queries has one.
fn without_database(series: &str) -> String {
    format!("{},database=\"\"}}", series.trim_end_matches('}'))
}

/// The share of its connections that each server uses at a moment.
fn share(ids: &[String]) -> String {
    format!("{} / {}", series(CONNECTIONS, ids), series(LIMIT, ids))
}

impl Ask {
    /// The labels that its groups are in.
    const fn labels(self) -> &'static [&'static str] {
        match self {
            Self::Scraped => &["node"],
            _ => &["server"],
        }
    }

    const fn load(self) -> Load {
        match self {
            Self::Peak | Self::Placed => Load::Heavy,
            _ => Load::Light,
        }
    }

    /// The query for hours that are `length` milliseconds long.
    fn expression(self, query: &Query, length: i64) -> String {
        let by = self.labels().join(", ");
        let slow = selector(SLOW, query);
        let own = without_database(&slow);
        match self {
            Self::Share => {
                let sum = |name| {
                    let series = selector(name, query);
                    format!("sum by ({by}) (sum_over_time({series}[{length}ms]))")
                };
                format!("{} / {}", sum(CONNECTIONS), sum(LIMIT))
            }
            Self::Peak => {
                let ids: Vec<_> = query.servers.iter().map(|one| one.id.to_string()).collect();
                let share = share(&ids);
                format!("max by ({by}) (max_over_time(({share})[{length}ms:{SCRAPE}ms]))")
            }
            Self::Measured => {
                let series = selector(CONNECTIONS, query);
                format!("sum by ({by}) (count_over_time({series}[{length}ms]))")
            }
            Self::Scraped => {
                // A character that a name can only have had long ago matches any other here.
                let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
                let nodes = nodes(query).into_iter();
                let nodes: Vec<_> = nodes.map(|one| one.replace(|c| !plain(c), ".")).collect();
                format!(
                    "sum by ({by}) (count_over_time(node_exporter_build_info{{job=\"{NODE_EXPORTER_JOB}\",node=~\"{}\"}}[{length}ms]))",
                    nodes.join("|")
                )
            }
            // Each exporter and each machine that had it has some of the minutes.
            Self::Told => format!("sum by ({by}) (count_over_time({own}[{length}ms]))"),
            Self::Placed => {
                let named = format!("{},database!=\"\"}}", slow.trim_end_matches('}'));
                format!(
                    "max by ({by}) (sum by (server, database) (count_over_time({named}[{length}ms])))"
                )
            }
        }
    }
}

/// What was found of a server, of one database on it or of none, by the end of the hour in milliseconds.
type Found = HashMap<(i64, i64, i64), f64>;
/// The database of what a server says of itself or of all it has. No record has this ID.
const NONE: i64 = 0;

/// The server and the database that `line` is about, or the place of its machine in [`nodes`].
fn whose(line: &Line, nodes: &[&str]) -> Result<(i64, i64), Reason> {
    // To Prometheus an empty label is none.
    let id = |name| line.metric.get(name).filter(|id| !id.is_empty());
    let id = |name| id(name).map(|id| id.parse::<i64>());
    let id = |name| id(name).transpose().map_err(|_| Reason::Unavailable);
    if let Some(node) = line.metric.get("node") {
        let own = nodes.iter().position(|one| one == node);
        // Its pattern can match another name too, which is asked about by nobody.
        return Ok((own.map_or(-1, |at| at as i64), NONE));
    }
    Ok((
        id("server")?.unwrap_or(NONE),
        id("database")?.unwrap_or(NONE),
    ))
}

/// The machines that the servers of `query` run on.
fn nodes(query: &Query) -> Vec<&str> {
    let nodes: BTreeSet<_> = query.servers.iter().map(|one| one.node.as_str()).collect();
    nodes.into_iter().collect()
}

/// What `ask` finds in every hour.
async fn hours(prometheus: &Prometheus<'_>, query: &Query, ask: Ask) -> Result<Found, Reason> {
    let previous = (ask != Ask::Peak).then(|| query.previous());
    let windows = previous.into_iter().chain([query.current()]);
    let runs = windows.flat_map(|window| runs(window, HOUR));
    let lines = runs.map(|run| {
        let expression = ask.expression(query, run.length);
        prometheus.range(expression, run, ask.load())
    });
    let (nodes, mut found) = (nodes(query), Found::new());
    for line in try_join_all(lines).await?.into_iter().flatten() {
        let (server, database) = whose(&line, &nodes)?;
        for (at, value) in &line.values {
            found.insert((server, database, millis(*at)), number(value)?);
        }
    }
    Ok(found)
}

/// The place of a counter: its machine, and the server and the database that it is about.
type Place = (String, i64, i64);
/// A counter's place and the end of an hour in milliseconds.
type Spot = (Place, i64);

/// What one series has at the end of an hour.
struct Sample {
    spot: Spot,
    /// The exporter that it is from.
    instance: String,
    /// The name of a [`Detail`], where more is read at once.
    detail: String,
    value: f64,
}

/// What each series that `expression` finds has in the hours of `run`.
async fn samples(
    prometheus: &Prometheus<'_>,
    expression: String,
    run: Run,
    load: Load,
) -> Result<Vec<Sample>, Reason> {
    let mut all = Vec::new();
    for line in prometheus.range(expression, run, load).await? {
        let text = |name| line.metric.get(name).cloned().unwrap_or_default();
        let id = |name| match &*text(name) {
            "" => Ok(NONE),
            id => id.parse().map_err(|_| Reason::Unavailable),
        };
        let place = (text("node"), id("server")?, id("database")?);
        for (at, value) in &line.values {
            all.push(Sample {
                spot: (place.clone(), millis(*at)),
                instance: text("instance"),
                detail: text(PART),
                value: number(value)?,
            });
        }
    }
    Ok(all)
}

/// The last sample of each of `series` in the hour, and in the one before it.
fn last_and_before(series: &str, length: i64) -> (String, String) {
    (
        format!("last_over_time({series}[{length}ms])"),
        format!("last_over_time({series}[{BEFORE}ms] offset {length}ms)"),
    )
}

/// When the counters in `series` began that have no sample in the hour before, or had another beginning there.
fn fresh(series: &str, length: i64) -> String {
    let (last, before) = last_and_before(series, length);
    format!("{last} unless {last} == {before}")
}

/// By how many slow queries the counters grew that go on from the hour before. Where one is new, as in an hour of [`new_hours`], that says
/// nothing.
fn grown(query: &Query, length: i64) -> String {
    let (last, before) = last_and_before(&selector(SLOW, query), length);
    format!("max by ({PLACE}) ({last}) - max by ({PLACE}) ({before}) > 0")
}

/// What is read of each series of a server in an hour in which one of its counters can be [`fresh`].
#[derive(Clone, Copy)]
enum Detail {
    Last,
    First,
    Start,
    Before,
    StartBefore,
}

/// What one series has by [`Detail`].
type Details = [Option<f64>; 5];

impl Detail {
    const ALL: [(Self, &str); 5] = [
        (Self::Last, "last"),
        (Self::First, "first"),
        (Self::Start, "start"),
        (Self::Before, "before"),
        (Self::StartBefore, "start_before"),
    ];

    /// The query for all of them of the servers `ids`.
    fn expression(ids: &[String], length: i64) -> String {
        let slow = series(SLOW, ids);
        let (last, before) = last_and_before(&slow, length);
        let (start, start_before) = last_and_before(&series(START, ids), length);
        let all = Self::ALL.map(|(detail, name)| {
            let own = match detail {
                Self::Last => &last,
                Self::First => &format!("min_over_time({slow}[{length}ms])"),
                Self::Start => &start,
                Self::Before => &before,
                Self::StartBefore => &start_before,
            };
            format!("label_replace({own}, \"{}\", \"{name}\", \"\", \"\")", PART)
        });
        all.join(" or ")
    }
}

/// What the series of one counter have together in an hour.
#[derive(Default)]
struct Counter {
    last: Option<f64>,
    first: Option<f64>,
    before: Option<f64>,
}

/// What came of a place in an hour.
#[derive(Debug, Default, PartialEq)]
struct Growth {
    new: f64,
    /// A counter ended, and another began. What the former had at last is not known.
    reset: bool,
    /// A counter that began long ago stood above zero when it was first seen.
    unknown: bool,
}

/// What `of` makes of both, or the one that is there.
fn either(one: Option<f64>, other: Option<f64>, of: fn(f64, f64) -> f64) -> Option<f64> {
    one.zip(other)
        .map(|(one, other)| of(one, other))
        .or(one)
        .or(other)
}

/// Brings together what `series` have of one place in an hour, each by [`Detail`]. Those that began at the same time are one counter.
/// What one has is new if it began after `long_ago`, in seconds.
fn growth<'a>(series: impl IntoIterator<Item = &'a Details>, long_ago: f64) -> Growth {
    let mut counters: BTreeMap<i64, Counter> = BTreeMap::new();
    for [last, first, start, before, start_before] in series {
        if let Some(start) = start {
            let own = counters.entry(millis(*start)).or_default();
            own.last = either(own.last, *last, f64::max);
            own.first = either(own.first, *first, f64::min);
        }
        if let Some(start) = start_before {
            let own = counters.entry(millis(*start)).or_default();
            own.before = either(own.before, *before, f64::max);
        }
    }
    let mut all = counters.values();
    let began = all.any(|one| one.last.is_some() && one.before.is_none());
    let mut growth = Growth::default();
    for (start, counter) in counters {
        let Some(last) = counter.last else {
            growth.reset |= began;
            continue;
        };
        let base = match counter.before {
            Some(before) => before,
            None if start as f64 / 1000.0 >= long_ago => 0.0,
            None => {
                let first = counter.first.unwrap_or(last);
                growth.unknown |= first > 0.0;
                first
            }
        };
        growth.new += (last - base).max(0.0);
    }
    growth
}

/// By how much each place [`grown`] in every hour.
async fn grown_hours(
    prometheus: &Prometheus<'_>,
    query: &Query,
) -> Result<HashMap<Spot, f64>, Reason> {
    let windows = [query.previous(), query.current()].into_iter();
    let runs = windows.flat_map(|window| runs(window, HOUR));
    let found = runs.map(|run| samples(prometheus, grown(query, run.length), run, Load::Heavy));
    let found = try_join_all(found).await?.into_iter().flatten();
    Ok(found.map(|one| (one.spot, one.value)).collect())
}

/// The ends of the hours in which a counter can be [`fresh`], and the servers of these. The exporter has the counters of a server together.
/// So they are where the one of no database is, or where one began lately.
async fn new_hours(
    prometheus: &Prometheus<'_>,
    query: &Query,
) -> Result<BTreeMap<i64, BTreeSet<i64>>, Reason> {
    let windows = [query.previous(), query.current()].into_iter();
    let runs = windows.flat_map(|window| runs(window, HOUR));
    let found = runs.map(async |run| {
        let series = selector(START, query);
        let own = fresh(&without_database(&series), run.length);
        let newest = format!(
            "max by (server) (last_over_time({series}[{}ms]))",
            run.length
        );
        let (own, newest) = try_join!(
            samples(prometheus, own, run, Load::Light),
            samples(prometheus, newest, run, Load::Heavy)
        )?;
        let lately = newest
            .into_iter()
            .filter(move |one| millis(one.value) >= one.spot.1 - run.length - BEFORE);
        Ok::<_, Reason>(own.into_iter().chain(lately).map(|one| one.spot))
    });
    let mut all: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    for ((_, server, _), at) in try_join_all(found).await?.into_iter().flatten() {
        all.entry(at).or_default().insert(server);
    }
    Ok(all)
}

/// What can be read about the slow queries.
async fn slow(prometheus: &Prometheus<'_>, query: &Query) -> Result<Slow, Reason> {
    prometheus
        .check_size(&selector(SLOW, query), MAX_SERIES, both(query))
        .await?;
    let (grown, new, told, placed, unplaced, started) = try_join!(
        grown_hours(prometheus, query),
        new_hours(prometheus, query),
        hours(prometheus, query, Ask::Told),
        hours(prometheus, query, Ask::Placed),
        unplaced(prometheus, query),
        started(prometheus, query),
    )?;
    let spans = spans([query.previous(), query.current()], &new);
    let mut new = grown;
    let details = spans.iter().map(async |(run, servers)| {
        let ids: Vec<_> = servers.iter().map(i64::to_string).collect();
        let expression = Detail::expression(&ids, run.length);
        let found = samples(prometheus, expression, *run, Load::Light).await?;
        Ok::<_, Reason>((run.length, found))
    });
    let mut places: HashMap<(Spot, i64), HashMap<String, Details>> = HashMap::new();
    for (length, found) in try_join_all(details).await? {
        for one in found {
            let detail = Detail::ALL.iter().find(|(_, name)| *name == one.detail);
            let (detail, _) = detail.ok_or(Reason::Unavailable)?;
            let own = places.entry((one.spot, length)).or_default();
            own.entry(one.instance).or_default()[*detail as usize] = Some(one.value);
        }
    }
    let (mut back, mut unknown) = (HashSet::new(), HashSet::new());
    for ((spot, length), series) in places {
        let long_ago = (spot.1 - length - BEFORE) as f64 / 1000.0;
        let growth = growth(series.values(), long_ago);
        let ((_, server, database), at) = spot;
        back.extend(growth.reset.then_some((server, database, at)));
        unknown.extend(growth.unknown.then_some((server, database, at)));
        new.insert(spot, growth.new);
    }
    let (mut own, mut all) = (Found::new(), HashMap::new());
    for (((_, server, database), at), count) in new {
        *own.entry((server, database, at)).or_default() += count;
        *all.entry((server, at)).or_default() += count;
    }
    Ok(Slow {
        new: own,
        all,
        back,
        unknown,
        told,
        placed,
        unplaced,
        started,
    })
}

/// In which hours each server had a slow query for which it did not say in which database it was.
async fn unplaced(
    prometheus: &Prometheus<'_>,
    query: &Query,
) -> Result<HashSet<(i64, i64)>, Reason> {
    let windows = [query.previous(), query.current()].into_iter();
    let found = windows
        .flat_map(|window| runs(window, HOUR))
        .map(async |run| {
            let (last, before) = last_and_before(&selector(UNPLACED, query), run.length);
            let [last, before] = [last, before].map(|one| format!("max by (server) ({one})"));
            let expression = format!("{last} unless {last} == {before}");
            let found = samples(prometheus, expression, run, Load::Light).await?;
            // One that is first seen long after it came was in an hour that has no number.
            let new = found
                .into_iter()
                .filter(move |one| millis(one.value) >= one.spot.1 - run.length - BEFORE);
            Ok::<_, Reason>(new.map(|one| (one.spot.0.1, one.spot.1)))
        });
    Ok(try_join_all(found).await?.into_iter().flatten().collect())
}

/// The hours of `windows` that end when `new` says, with the servers that it has for them. Those that follow each other are one, and these are
/// at most [`MAX_SPANS`] and the hours that are shorter.
fn spans(windows: [Window; 2], new: &BTreeMap<i64, BTreeSet<i64>>) -> Vec<(Run, BTreeSet<i64>)> {
    let mut spans: Vec<(Run, BTreeSet<i64>)> = Vec::new();
    for hour in windows.into_iter().flat_map(|window| window.split(HOUR)) {
        let Some(servers) = new.get(&hour.end.timestamp_millis()) else {
            continue;
        };
        let run = Run::whole(hour);
        match spans.last_mut() {
            Some((last, all)) if last.length == run.length && last.last + HOUR == run.last => {
                last.last = run.last;
                all.extend(servers);
            }
            _ => spans.push((
                Run {
                    step: HOUR.num_seconds(),
                    ..run
                },
                servers.clone(),
            )),
        }
    }
    while spans.len() > MAX_SPANS {
        let near = spans.windows(2).enumerate();
        let near = near.filter(|(_, two)| two[0].0.length == two[1].0.length);
        let nearest = near.min_by_key(|(_, two)| two[1].0.first - two[0].0.last);
        let Some((at, _)) = nearest else { break };
        let (run, servers) = spans.remove(at + 1);
        spans[at].0.last = run.last;
        spans[at].1.extend(servers);
    }
    spans
}

fn millis(at: f64) -> i64 {
    (at * 1000.0).round() as i64
}

/// What `expression` has as the current window ends, by server and database.
async fn at_end(
    prometheus: &Prometheus<'_>,
    query: &Query,
    expression: String,
) -> Result<HashMap<(i64, i64), f64>, Reason> {
    let now = Run::moment(query.current().end);
    let lines = prometheus.range(expression, now, Load::Light).await?;
    let values = lines.iter().filter_map(|line| {
        let (_, value) = line.values.first()?;
        Some(number(value).and_then(|value| Ok((whose(line, &[])?, value))))
    });
    values.collect()
}

/// When one of the servers was last measured.
async fn newest(
    prometheus: &Prometheus<'_>,
    query: &Query,
) -> Result<Option<DateTime<Utc>>, Reason> {
    let newest = format!("max(timestamp({}))", selector(CONNECTIONS, query));
    let newest = at_end(prometheus, query, newest).await?;
    let newest = newest.values().next();
    Ok(newest.and_then(|at| DateTime::from_timestamp_millis(millis(*at))))
}

/// How many connections each server takes.
async fn limits(
    prometheus: &Prometheus<'_>,
    query: &Query,
) -> Result<HashMap<(i64, i64), f64>, Reason> {
    let window = query.current();
    let length = (window.end - window.start).num_milliseconds();
    // The series of a machine that it was on before, or of another exporter, can have another one.
    let [lately, ever] = [LATELY, length].map(|range| {
        let series = selector(LIMIT, query);
        format!("max by (server) (last_over_time({series}[{range}ms]))")
    });
    let limit = format!("{lately} or {ever}");
    at_end(prometheus, query, limit).await
}

/// When each counter began, by server and database, in milliseconds: the first time, if the machine lost its counts since.
async fn started(
    prometheus: &Prometheus<'_>,
    query: &Query,
) -> Result<HashMap<(i64, i64), i64>, Reason> {
    let window = both(query);
    let length = (window.end - window.start).num_milliseconds();
    let started = format!(
        "min by (server, database) (min_over_time({}[{length}ms]))",
        selector(START, query)
    );
    let started = at_end(prometheus, query, started).await?;
    let started = started.into_iter();
    Ok(started.map(|(own, at)| (own, millis(at))).collect())
}

/// The highest share of each of the servers `listed`, and the minute in which it was. `peaks` has the highest of each hour.
async fn moments(
    prometheus: &Prometheus<'_>,
    query: &Query,
    listed: &[i64],
    peaks: &Found,
) -> Result<HashMap<i64, Highest>, Reason> {
    let hours = query.current().split(HOUR);
    // The servers whose highest share is in the same hour are read at once.
    let mut asks: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for id in listed {
        let own = hours.iter().enumerate().filter_map(|(at, hour)| {
            let peak = peaks.get(&(*id, NONE, hour.end.timestamp_millis()))?;
            Some((at, *peak))
        });
        let highest = own.reduce(|best, one| if one.1 > best.1 { one } else { best });
        if let Some((at, _)) = highest {
            asks.entry(at).or_default().push(id.to_string());
        }
    }
    let minute = TimeDelta::milliseconds(SCRAPE);
    let lines = asks.into_iter().map(|(at, ids)| {
        // The same minutes as the steps of the query for the hour: its whole ones.
        let minutes = hours[at].split(minute).into_iter().map(|one| one.end);
        let whole = minutes.filter(|end| end.timestamp_millis() % SCRAPE == 0);
        let whole: Vec<_> = whole.collect();
        async move {
            let (Some(&first), Some(&last)) = (whole.first(), whole.last()) else {
                return Ok(Vec::new());
            };
            let run = Run {
                first,
                last,
                length: SCRAPE,
                step: minute.num_seconds(),
            };
            let expression = format!("max by (server) ({})", share(&ids));
            prometheus.range(expression, run, Load::Light).await
        }
    });
    let mut found: HashMap<i64, Highest> = HashMap::new();
    for line in try_join_all(lines).await?.into_iter().flatten() {
        let (id, _) = whose(&line, &[])?;
        for (at, value) in &line.values {
            let value = number(value)?.clamp(0.0, 1.0);
            let Some(at) = DateTime::from_timestamp_millis(millis(*at)) else {
                continue;
            };
            let highest = found.entry(id).or_insert(Highest { value, at });
            if value > highest.value {
                *highest = Highest { value, at };
            }
        }
    }
    Ok(found)
}

/// Both windows of `query`, and what is between them.
fn both(query: &Query) -> Window {
    Window {
        start: query.previous().start,
        end: query.current().end,
    }
}

/// What was read about the slow queries.
struct Slow {
    /// How many there were, where there was any.
    new: Found,
    /// The same of each server, also in databases that the Hub does not have, or no longer has.
    all: HashMap<(i64, i64), f64>,
    /// Where a counter began again in an hour, by server and database.
    back: HashSet<(i64, i64, i64)>,
    /// Where one stood above zero when it was first seen, although it began long before.
    unknown: HashSet<(i64, i64, i64)>,
    told: Found,
    placed: Found,
    /// The hours in which a server did not say of every slow query in which database it was.
    unplaced: HashSet<(i64, i64)>,
    started: HashMap<(i64, i64), i64>,
}

struct Read<'a> {
    query: &'a Query,
    nodes: Vec<&'a str>,
    measured: Found,
    scraped: Found,
    shares: Result<Found, Reason>,
    slow: Result<Slow, Reason>,
}

/// The hours of a window with what each has.
type Hours = Vec<(Window, Count)>;

fn gap(reason: Reason) -> Count {
    Count::new(None, BTreeSet::from([reason]))
}

/// How many scrapes of `hour` are due for what is there since `since`.
fn due(hour: Window, since: DateTime<Utc>) -> i64 {
    (hour.end - hour.start.max(since)).num_milliseconds().max(0) / SCRAPE
}

fn total(hours: &[(Window, Count)]) -> Count {
    Count::total(
        &hours
            .iter()
            .map(|(_, count)| count.clone())
            .collect::<Vec<_>>(),
    )
}

/// Both windows of what was counted, by their hours.
fn compared([previous, current]: &[Hours; 2]) -> Compared {
    Compared {
        current: total(current),
        previous: total(previous),
        change: Change::between_totals(previous, current),
    }
}

impl Read<'_> {
    /// Why `hour` is not all known of a `server`, and in how many of its minutes it was measured.
    fn missing(&self, server: &Server, hour: Window) -> (BTreeSet<Reason>, i64) {
        let at = hour.end.timestamp_millis();
        let of = |found: &Found, id| found.get(&(id, NONE, at)).copied().unwrap_or(0.0) as i64;
        let measured = of(&self.measured, server.id);
        let node = self.nodes.iter().position(|one| *one == server.node);
        let scraped = node.map_or(0, |node| of(&self.scraped, node as i64));
        let due = due(hour, server.since);
        let mut reasons = BTreeSet::new();
        if measured < due - MISSING {
            let unscraped = scraped < due - MISSING;
            reasons.extend(unscraped.then_some(Reason::MissedScrapes));
            // The machine was there and said nothing of the server.
            let silent = measured < scraped.min(due) - MISSING || !unscraped;
            reasons.extend(silent.then_some(Reason::Absent));
        }
        if measured == 0 && reasons.is_empty() {
            // Right after it came, or after the hour began, no number can be there yet.
            reasons.insert(if hour.end > server.since {
                Reason::Pending
            } else {
                Reason::Absent
            });
        }
        (reasons, measured)
    }

    /// The share of its connections that `server` used in `hour`.
    fn connections(&self, server: &Server, hour: Window) -> Count {
        let shares = match &self.shares {
            Ok(shares) => shares,
            Err(reason) => return gap(*reason),
        };
        let (mut reasons, _) = self.missing(server, hour);
        let place = (server.id, NONE, hour.end.timestamp_millis());
        let share = shares.get(&place).map(|share| share.clamp(0.0, 1.0));
        if share.is_none() && reasons.is_empty() {
            reasons.insert(Reason::Absent);
        }
        Count::new(share, reasons)
    }

    /// The slow queries of `server` in `hour`, or those of one `database` on it.
    fn slow(&self, server: &Server, database: Option<&Database>, hour: Window) -> Count {
        let slow = match &self.slow {
            Ok(slow) => slow,
            Err(reason) => return gap(*reason),
        };
        let at = hour.end.timestamp_millis();
        let (mut reasons, measured) = self.missing(server, hour);
        let told = slow.told.get(&(server.id, NONE, at));
        let told = told.copied().unwrap_or(0.0) as i64;
        if told == 0 {
            // That a server was measured and told nothing is all there is to know.
            return match measured {
                0 => Count::new(None, reasons),
                _ => gap(Reason::NotTold),
            };
        }
        reasons.extend((told < measured - MISSING).then_some(Reason::NotTold));
        if let Some(database) = database {
            let started = slow.started.get(&(server.id, database.id));
            let placed = slow.placed.get(&(server.id, NONE, at));
            let placed = placed.copied().unwrap_or(0.0) as i64;
            match started {
                _ if hour.end <= database.since => return gap(Reason::Absent),
                None if due(hour, database.since) <= MISSING => return gap(Reason::Pending),
                None => return gap(Reason::NotTold),
                _ if placed == 0 => return gap(Reason::NotTold),
                Some(started) if at < *started => return gap(Reason::Absent),
                Some(_) => {}
            }
            reasons.extend((placed < told - MISSING).then_some(Reason::NotTold));
        }
        let found = |places: &HashSet<(i64, i64, i64)>| match database {
            Some(database) => places.contains(&(server.id, database.id, at)),
            None => places
                .iter()
                .any(|(id, _, end)| (*id, *end) == (server.id, at)),
        };
        reasons.extend(found(&slow.back).then_some(Reason::Reset));
        reasons.extend(found(&slow.unknown).then_some(Reason::UnknownStart));
        let value = match database {
            Some(database) => slow.new.get(&(server.id, database.id, at)).copied(),
            None => slow.all.get(&(server.id, at)).copied(),
        };
        if database.is_some() && slow.unplaced.contains(&(server.id, at)) {
            reasons.insert(Reason::NotTold);
            // It can have been in this one, which then had more than none.
            if value.is_none_or(|value| value == 0.0) {
                return Count::new(None, reasons);
            }
        }
        Count::new(Some(value.unwrap_or(0.0)), reasons)
    }

    /// What `of` finds in each hour of both windows, the previous one first.
    fn windows(&self, of: impl Fn(Window) -> Count) -> [Hours; 2] {
        [self.query.previous(), self.query.current()].map(|window| {
            let hours = window.split(HOUR).into_iter();
            hours.map(|hour| (hour, of(hour))).collect()
        })
    }

    fn reply(&self, newest: Option<DateTime<Utc>>) -> Reply {
        let query = self.query;
        // The hours of `all` that `window` has.
        let within = |all: &[Hours; 2], window: Window| -> Hours {
            let hours = all.iter().flatten();
            let own =
                hours.filter(|(hour, _)| hour.start >= window.start && hour.end <= window.end);
            own.cloned().collect()
        };
        let slow: Vec<_> = query
            .servers
            .iter()
            .map(|server| (server, self.windows(|hour| self.slow(server, None, hour))))
            .collect();
        let servers = slow.iter().map(|(server, slow)| {
            let hours = self.windows(|hour| self.connections(server, hour));
            let count = |window| Count::mean(&within(&hours, window));
            let mut connections = Reply::connections(query, count);
            let [previous, current] = &hours;
            connections.change = Change::between_means(previous, current);
            ServerUse {
                id: server.id,
                connections,
                highest: None,
                limit: None,
                slow_queries: compared(slow),
            }
        });
        let of: HashMap<i64, &Server> = query.servers.iter().map(|one| (one.id, one)).collect();
        let databases = query.databases.iter().map(|database| {
            let slow = of.get(&database.server).map_or_else(
                || self.windows(|_| gap(Reason::Unavailable)),
                |server| self.windows(|hour| self.slow(server, Some(database), hour)),
            );
            DatabaseUse {
                id: database.id,
                slow_queries: compared(&slow),
            }
        });
        let servers = ranked(
            servers.collect(),
            |one| one.connections.current.value,
            |one| one.id,
            self.shares.as_ref().err(),
        );
        let databases = ranked(
            databases.collect(),
            |one| one.slow_queries.current.value,
            |one| one.id,
            self.slow.as_ref().err(),
        );
        // All servers together. One that was not there yet had none, which is no gap. With `measured`, one that told nothing in either
        // window is left out too: it is missing in both, so the others compare without it.
        let sums = |measured: bool| {
            self.windows(|hour| {
                let own = slow.iter().filter(|(server, hours)| {
                    let mut counts = hours.iter().flatten();
                    server.since < hour.end
                        && (!measured || counts.any(|(_, count)| count.value.is_some()))
                });
                let own = own.filter_map(|(_, hours)| {
                    let mut all = hours.iter().flatten();
                    all.find(|(own, _)| *own == hour)
                        .map(|(_, count)| count.clone())
                });
                match &own.collect::<Vec<_>>()[..] {
                    [] => gap(Reason::Absent),
                    own => Count::total(own),
                }
            })
        };
        let all = sums(false);
        let count = |window| total(&within(&all, window));
        let mut reply = Reply::build(query, newest, servers, databases, count);
        for series in &mut reply.series {
            series.change = compared(&sums(true)).change;
        }
        reply
    }
}

/// The first of `all`, those with the highest `value` first and then the older ones. One without a value comes last.
fn ranked<T>(
    mut all: Vec<T>,
    value: impl Fn(&T) -> Option<f64>,
    id: impl Fn(&T) -> i64,
    unread: Option<&Reason>,
) -> List<T> {
    all.sort_by(|one, other| {
        let rank = |one: &T| value(one).unwrap_or(-1.0);
        let order = rank(other).total_cmp(&rank(one));
        order.then(id(one).cmp(&id(other)))
    });
    let more = all.len() > MAX_LISTED;
    all.truncate(MAX_LISTED);
    List {
        found: all,
        more,
        reasons: unread.into_iter().copied().collect(),
    }
}
