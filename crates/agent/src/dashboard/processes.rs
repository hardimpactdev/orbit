//! Answers the question about Processes over time ([`orbit_proto::dashboard::processes`]) from what their machines measured.
//!
//! The agent of a machine counts the restarts by Process and keeps them on disk, so what was counted in an hour is what the counter
//! stood at as it ended, less what it stood at when it was seen last before: an Instance that slept in between lost nothing.
//! cAdvisor measures CPU and memory of the Docker containers and of the units inside Instances, each of which has the ID of its
//! Process in its name. So a Process goes on in another container, and one with the name of a removed one has nothing of it.
//!
//! An Instance that sleeps frozen keeps its units, whose CPU time then stands still. That is no zero: the agent does not see such a
//! Process, and then nothing of it counts.
//!
//! How many queries are made does not depend on how many Processes there are. Each is a part of its own, and takes only its numbers
//! along when it fails.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};

use chrono::{DateTime, Utc};
use futures::{future::try_join_all, join, try_join};
use orbit_proto::{
    dashboard::{
        Change, Compared, Count, Metric, Reason, Window,
        processes::{
            Highest, MAX_LISTED, MAX_OVER_TIME, MAX_PROCESSES, Process, ProcessUse, Processes,
            Query, Reply,
        },
    },
    metrics::{CADVISOR_JOB, NODE_EXPORTER_JOB, PROCESS_CPU, PROCESS_MEMORY, PROCESS_UNIT},
};

use super::{
    HOUR, Load, Prometheus, Run, SCRAPE, number, one_of, routes::MISSING, runs, runs::weeks,
};

const RESTARTS: &str = "orbit_process_restarts_total";
/// The most series of one measure. A Docker Process has another one in each container that it had.
const MAX_SERIES: usize = 4000;
/// The most bytes of one answer of Prometheus: a number for each hour of a week and each Process.
const MAX_BODY: usize = 8 * 1024 * 1024;
/// How long the spans are whose mean CPU is taken, in milliseconds.
const MEAN: i64 = 5 * SCRAPE;
/// How long the spans are whose scrapes are counted. In one in which a container took over, at most one of three is lost.
const COUNTED: i64 = 3 * SCRAPE;

/// What one machine has of a Process, or of a job, at the end of each hour in milliseconds.
struct Line {
    node: String,
    values: BTreeMap<i64, f64>,
}

/// The lines of each Process, or of each job.
type Lines = HashMap<String, Vec<Line>>;

/// What was counted in the hours that have a scrape of the counter, and why that is not all.
type Grown = HashMap<(i64, i64), (Option<f64>, Option<Reason>)>;

struct Read<'a> {
    query: &'a Query,
    /// Those of the previous window and of the current one.
    hours: [Vec<Hour>; 2],
    /// How often each job was scraped on each machine.
    scraped: Result<Lines, Reason>,
    /// How many scrapes had a Process that its agent saw.
    seen: Result<Lines, Reason>,
    restarts: Result<Grown, Reason>,
    /// How many scrapes of cAdvisor had it. Each has the CPU and the memory of a container, so this is read once for both.
    measured: Result<Lines, Reason>,
    /// The highest of each hour.
    cpu: Result<Lines, Reason>,
    memory: Result<Lines, Reason>,
}

/// Answers `query` from the Prometheus at `url` within `budget`.
pub async fn answer(url: &str, query: &Query, budget: Duration) -> Reply {
    if query.processes.len() > MAX_PROCESSES {
        return Reply::gap(query, Reason::TooLarge);
    }
    let prometheus = Prometheus::new(url, budget, MAX_BODY);
    let Some(prometheus) = &prometheus.filter(|_| !query.processes.is_empty()) else {
        return Reply::gap(query, Reason::Unavailable);
    };
    let (newest, scraped, seen, restarts, measured, cpu, memory) = join!(
        prometheus.part("the newest scrape of Processes", newest(prometheus, query)),
        prometheus.part(
            "the scrapes of machines",
            hourly(prometheus, query, "job", scrapes)
        ),
        prometheus.part(
            "the looks at Processes",
            hourly(prometheus, query, "process", |length| {
                counter(query, "count_over_time", length)
            })
        ),
        prometheus.part("the restarts of Processes", restarts(prometheus, query)),
        prometheus.part(
            "the scrapes of Processes",
            levels(prometheus, query, PROCESS_MEMORY, measured)
        ),
        prometheus.part(
            "the CPU of Processes",
            levels(prometheus, query, PROCESS_CPU, busiest)
        ),
        prometheus.part(
            "the memory of Processes",
            levels(prometheus, query, PROCESS_MEMORY, largest)
        ),
    );
    let read = Read {
        query,
        hours: [query.previous(), query.current()].map(Hour::all),
        scraped,
        seen,
        restarts,
        measured,
        cpu,
        memory,
    };
    read.reply(newest.ok().flatten())
}

fn scrapes(length: i64) -> String {
    let jobs = [CADVISOR_JOB, NODE_EXPORTER_JOB].map(str::to_owned);
    format!(
        "sum by (job, node) (sum_over_time(up{{{}}}[{length}ms]))",
        one_of("job", &jobs)
    )
}

/// The counters of the restarts of all Processes of `query`.
fn counters(query: &Query) -> String {
    let ids = query.processes.iter().map(|one| one.id.to_string());
    let ids = one_of("process", &ids.collect::<Vec<_>>());
    format!("{RESTARTS}{{job=\"{NODE_EXPORTER_JOB}\",{ids}}}")
}

/// What `function` makes of these counters in `length` milliseconds.
fn counter(query: &Query, function: &str, length: i64) -> String {
    format!(
        "max by (process, node) ({function}({}[{length}ms]))",
        counters(query)
    )
}

/// The series `name` of the Processes of `query`: those of Docker, and those in Instances, each only in its own one. Beside each is the
/// label that has the ID.
fn selectors(query: &Query, name: &str) -> Vec<(&'static str, String)> {
    let mut docker = Vec::new();
    let mut instances: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for process in &query.processes {
        let own = process.instance.map(|id| instances.entry(id).or_default());
        own.unwrap_or(&mut docker).push(process.id.to_string());
    }
    let mut selectors = Vec::new();
    let mut add = |label, pattern: String| {
        let job = format!("job=\"{CADVISOR_JOB}\"");
        selectors.push((label, format!("{name}{{{job},{label}=~\"{pattern}\"}}")));
    };
    if !docker.is_empty() {
        // A container that an update parked has a dot in its name.
        add(
            "name",
            format!("orbit-process-(?:{})-[a-z0-9-]+", docker.join("|")),
        );
    }
    if !instances.is_empty() {
        let units = instances.iter().map(|(instance, ids)| {
            let ids = ids.join("|");
            format!("{instance}(?:-[0-9a-f]+)?{PROCESS_UNIT}(?:{ids})-")
        });
        let units = units.collect::<Vec<_>>().join("|");
        add(
            "id",
            format!("/lxc[.]payload[.][^/_]+_instance-(?:{units})[a-z0-9-]+[.]service"),
        );
    }
    selectors
}

/// The highest that `of` finds in the series `name`, by Process and machine.
///
/// The ID is the first one in the name of a container or a unit: what follows is the name of the Process, which can look the same.
fn by_process(query: &Query, name: &str, of: impl Fn(&str) -> String) -> String {
    let parts = selectors(query, name).into_iter().map(|(label, series)| {
        let unit = format!("/[^/]+{PROCESS_UNIT}");
        let start = if label == "id" {
            &*unit
        } else {
            "orbit-process-"
        };
        format!(
            "label_replace({}, \"process\", \"$1\", \"{label}\", \"{start}([0-9]+)-.+\")",
            of(&series)
        )
    });
    let parts = parts.collect::<Vec<_>>().join(" or ");
    format!("max by (process, node) ({parts})")
}

/// When one of the Processes was last scraped.
async fn newest(
    prometheus: &Prometheus<'_>,
    query: &Query,
) -> Result<Option<DateTime<Utc>>, Reason> {
    let newest = format!("max(timestamp({}))", counters(query));
    let now = Run::moment(query.current().end);
    let newest = prometheus.range(newest, now, Load::Light).await?;
    let newest = newest.first().and_then(|line| line.values.first());
    let newest = newest.map(|(_, at)| number(at)).transpose()?;
    Ok(newest.and_then(|at| DateTime::from_timestamp_millis((at * 1000.0) as i64)))
}

/// What the expression for hours of a length finds in each hour of both windows, by `label` and machine.
async fn hourly(
    prometheus: &Prometheus<'_>,
    query: &Query,
    label: &str,
    expression: impl Fn(i64) -> String,
) -> Result<Lines, Reason> {
    let windows = [query.current(), query.previous()].into_iter();
    let hours = windows
        .flat_map(|window| runs(window, HOUR))
        .flat_map(weeks);
    let asks = hours.map(|run| (expression(run.length), run));
    lines(prometheus, label, asks).await
}

async fn lines(
    prometheus: &Prometheus<'_>,
    label: &str,
    asks: impl Iterator<Item = (String, Run)>,
) -> Result<Lines, Reason> {
    let found = asks.map(|(expression, run)| prometheus.range(expression, run, Load::Heavy));
    let mut lines = Lines::new();
    for line in try_join_all(found).await?.into_iter().flatten() {
        let (whose, node) = (line.group(&[label])?, line.group(&["node"])?);
        let own = lines.entry(whose).or_default();
        let at = own.iter().position(|one| one.node == node);
        let at = at.unwrap_or_else(|| {
            let values = BTreeMap::new();
            own.push(Line { node, values });
            own.len() - 1
        });
        for (time, value) in &line.values {
            let time = (time * 1000.0).round() as i64;
            own[at].values.insert(time, number(value)?);
        }
    }
    Ok(lines)
}

fn both(query: &Query) -> Window {
    Window {
        start: query.previous().start,
        end: query.current().end,
    }
}

async fn restarts(prometheus: &Prometheus<'_>, query: &Query) -> Result<Grown, Reason> {
    prometheus
        .check_size(&counters(query), MAX_SERIES, both(query))
        .await?;
    // What a counter stood at as a window began. Between both windows is a part of an hour that is in neither.
    let starts = [query.current().start, query.previous().start];
    let near = counter(query, "last_over_time", MISSING * SCRAPE);
    let began = starts.map(|start| (near.clone(), Run::moment(start)));
    let (began, last, first) = try_join!(
        lines(prometheus, "process", began.into_iter()),
        hourly(prometheus, query, "process", |length| {
            counter(query, "last_over_time", length)
        }),
        hourly(prometheus, query, "process", |length| {
            counter(query, "min_over_time", length)
        }),
    )?;
    let of = |lines: &Lines, process: &str, node: &str| {
        let own = lines.get(process).into_iter().flatten();
        let own = own.filter(|line| line.node == node);
        own.flat_map(|line| line.values.clone())
            .collect::<BTreeMap<_, _>>()
    };
    let mut grown = Grown::new();
    for (process, own) in &last {
        let id = process.parse().map_err(|_| Reason::Unavailable)?;
        for line in own {
            let first = of(&first, process, &line.node);
            // The hour that ends as a window begins has the same number.
            let mut all = of(&began, process, &line.node);
            all.extend(&line.values);
            let mut before: Option<f64> = None;
            for (at, now) in all {
                let Some(&least) = first.get(&at) else {
                    before = Some(now);
                    continue;
                };
                let (value, reason) = match before {
                    Some(before) if least < before => (None, Some(Reason::Reset)),
                    Some(before) => (Some(now - before), None),
                    None if least > 0.0 => (Some(now - least), Some(Reason::UnknownStart)),
                    None => (Some(now), None),
                };
                before = Some(now);
                // In the hour in which its Instance moved it has a part on each machine.
                let hour: &mut (Option<f64>, Option<Reason>) = grown.entry((id, at)).or_default();
                hour.0 = [hour.0, value].into_iter().flatten().reduce(|a, b| a + b);
                hour.1 = hour.1.or(reason);
            }
        }
    }
    Ok(grown)
}

/// The highest mean CPU in `length` milliseconds.
fn busiest(query: &Query, length: i64) -> String {
    // One scrape more than the span has minutes: so each span begins with the scrape that the one before it ended with.
    let range = MEAN + SCRAPE;
    by_process(query, PROCESS_CPU, |series| {
        format!("max_over_time(rate({series}[{range}ms])[{length}ms:{MEAN}ms])")
    })
}

/// The most memory in `length` milliseconds.
fn largest(query: &Query, length: i64) -> String {
    by_process(query, PROCESS_MEMORY, |series| {
        format!("max_over_time({series}[{length}ms])")
    })
}

/// How many scrapes of cAdvisor had a Process in `length` milliseconds.
///
/// It can have had several containers, one after the other or for a while at once. So the scrapes of each short span are those of the
/// one that has most, and the spans add up.
fn measured(query: &Query, length: i64) -> String {
    let span = by_process(query, PROCESS_MEMORY, |series| {
        format!("count_over_time({series}[{COUNTED}ms])")
    });
    format!("sum_over_time(({span})[{length}ms:{COUNTED}ms])")
}

/// What `expression` finds in each hour of the series `name`, unless there are too many of them.
async fn levels(
    prometheus: &Prometheus<'_>,
    query: &Query,
    name: &str,
    expression: fn(&Query, i64) -> String,
) -> Result<Lines, Reason> {
    let sizes = selectors(query, name).into_iter().map(async |(_, series)| {
        prometheus
            .check_size(&series, MAX_SERIES, both(query))
            .await
    });
    try_join_all(sizes).await?;
    hourly(prometheus, query, "process", |length| {
        expression(query, length)
    })
    .await
}

/// The sum of what every machine of `lines` has at `at`.
fn sum(lines: &[Line], at: i64) -> f64 {
    lines.iter().filter_map(|line| line.values.get(&at)).sum()
}

/// An hour of a window, or as much of it as the window has.
#[derive(Clone, Copy)]
struct Hour {
    window: Window,
    /// Its start and its end, in milliseconds.
    start: i64,
    end: i64,
}

impl Hour {
    fn all(window: Window) -> Vec<Self> {
        let hours = window.split(HOUR).into_iter().map(|window| Self {
            window,
            start: window.start.timestamp_millis(),
            end: window.end.timestamp_millis(),
        });
        hours.collect()
    }
}

/// Whether `scrapes` are fewer than an hour with that many minutes may miss.
fn short(scrapes: f64, due: i64) -> bool {
    scrapes < (due - MISSING) as f64
}

fn gap(reason: Reason) -> Count {
    Count::new(None, BTreeSet::from([reason]))
}

/// The parts of a window without the reason that a Process was away for some of them, for what compares: what it did when it was there
/// is known. A part without a number stays one.
fn compared(parts: &[(Window, Count)]) -> Vec<(Window, Count)> {
    let parts = parts.iter().map(|(hour, one)| {
        let mut reasons = one.reasons.clone();
        if one.value.is_some() {
            reasons.remove(&Reason::Absent);
        }
        (*hour, Count::new(one.value, reasons))
    });
    parts.collect()
}

fn counts(parts: &[(Window, Count)]) -> Vec<Count> {
    parts.iter().map(|(_, one)| one.clone()).collect()
}

/// What was read of one Process.
struct Own<'a> {
    process: &'a Process,
    /// When it was added, in milliseconds.
    since: i64,
    seen: Result<&'a [Line], Reason>,
    measured: Result<&'a [Line], Reason>,
    cpu: Result<&'a [Line], Reason>,
    memory: Result<&'a [Line], Reason>,
}

impl Own<'_> {
    /// The minutes of `hour` in which the Process was there.
    fn due(&self, hour: Hour) -> i64 {
        (hour.end - hour.start.max(self.since)).max(0) / SCRAPE
    }

    /// Why there is no number in `hour` although nothing is known to be missing.
    fn waits(&self, hour: Hour) -> Reason {
        if self.due(hour) <= MISSING {
            Reason::Pending
        } else {
            Reason::Absent
        }
    }
}

impl Read<'_> {
    fn own<'a>(&'a self, process: &'a Process) -> Own<'a> {
        let id = process.id.to_string();
        let of = |read: &'a Result<Lines, Reason>| {
            let lines = read.as_ref().map_err(|reason| *reason)?;
            Ok(lines.get(&id).map_or(&[][..], Vec::as_slice))
        };
        Own {
            process,
            since: process.since.timestamp_millis(),
            seen: of(&self.seen),
            measured: of(&self.measured),
            cpu: of(&self.cpu),
            memory: of(&self.memory),
        }
    }

    /// Why so much of `hour` has no scrape by `job` of a Process that has the lines of `own`: its machine was not scraped, or was and
    /// did not have it.
    fn lacks(&self, job: &str, own: &[Line], hour: Hour, due: i64) -> Reason {
        let scraped = match &self.scraped {
            Ok(scraped) => scraped.get(job).into_iter().flatten(),
            Err(reason) => return *reason,
        };
        let at = hour.end;
        // The machine that had it at that time, or else the one that had it last before, or first.
        let near = |line: &&Line| {
            let before = line.values.range(..=at).next_back();
            before.map_or(i64::MIN, |(before, _)| *before)
        };
        let Some(line) = own.iter().max_by_key(near) else {
            return Reason::Absent;
        };
        let scrapes = scraped.filter(|one| one.node == line.node);
        let scrapes: f64 = scrapes.filter_map(|one| one.values.get(&at)).sum();
        if short(scrapes, due) {
            Reason::MissedScrapes
        } else {
            Reason::Absent
        }
    }

    /// How often the agent of its machine saw the Process in `hour`, and why not all the time.
    fn seen(&self, own: &Own, hour: Hour) -> (Option<f64>, Option<Reason>) {
        let seen = match own.seen {
            Ok(seen) => seen,
            Err(reason) => return (None, Some(reason)),
        };
        let due = own.due(hour);
        let scrapes = sum(seen, hour.end);
        let lacks = || self.lacks(NODE_EXPORTER_JOB, seen, hour, due);
        (Some(scrapes), short(scrapes, due).then(lacks))
    }

    fn hour(&self, metric: Metric, own: &Own, hour: Hour) -> Count {
        if hour.end <= own.since {
            return gap(Reason::Absent);
        }
        let highest = match metric {
            Metric::ProcessRestarts => return self.restarts(own, hour),
            Metric::ProcessCpu => own.cpu,
            _ => own.memory,
        };
        let highest = match highest {
            Ok(highest) => highest,
            Err(reason) => return gap(reason),
        };
        let mut reasons = BTreeSet::new();
        if own.process.instance.is_some() {
            let (seen, reason) = self.seen(own, hour);
            if seen.is_none_or(|seen| seen == 0.0) {
                return gap(reason.unwrap_or_else(|| own.waits(hour)));
            }
            reasons.extend(reason);
        }
        let (at, due) = (hour.end, own.due(hour));
        match own.measured {
            Ok(scrapes) if short(sum(scrapes, at), due) => {
                reasons.insert(self.lacks(CADVISOR_JOB, scrapes, hour, due));
            }
            Ok(_) => {}
            Err(reason) => {
                reasons.insert(reason);
            }
        }
        let value = highest.iter().filter_map(|line| line.values.get(&at));
        let value = value.copied().reduce(f64::max);
        if value.is_none() && reasons.is_empty() {
            reasons.insert(own.waits(hour));
        }
        Count::new(value, reasons)
    }

    fn restarts(&self, own: &Own, hour: Hour) -> Count {
        let grown = match &self.restarts {
            Ok(grown) => grown.get(&(own.process.id, hour.end)),
            Err(reason) => return gap(*reason),
        };
        let (value, reason) = grown.copied().unwrap_or_default();
        let reasons = [reason, self.seen(own, hour).1];
        let mut reasons: BTreeSet<_> = reasons.into_iter().flatten().collect();
        if value.is_none() && reasons.is_empty() {
            reasons.insert(own.waits(hour));
        }
        Count::new(value, reasons)
    }

    fn hours(&self, metric: Metric, own: &Own, hours: &[Hour]) -> Vec<(Window, Count)> {
        let hours = hours.iter();
        hours
            .map(|&hour| (hour.window, self.hour(metric, own, hour)))
            .collect()
    }

    /// The restarts of all Processes that were there in each of `hours`.
    fn all(&self, owns: &[Own], hours: &[Hour]) -> Vec<(Window, Count)> {
        let hours = hours.iter().map(|&hour| {
            let there = owns.iter().filter(|own| own.since < hour.end);
            let there: Vec<_> = there.map(|own| self.restarts(own, hour)).collect();
            let all = match &there[..] {
                [] => gap(Reason::Absent),
                there => Count::total(there),
            };
            (hour.window, all)
        });
        hours.collect()
    }

    /// What a Process has of a metric in both windows, and the start of the first hour that has the highest of the current one.
    fn highest(&self, metric: Metric, own: &Own) -> Highest {
        let [previous, current] = self
            .hours
            .each_ref()
            .map(|one| self.hours(metric, own, one));
        let total = Count::highest(current.iter().map(|(_, one)| one));
        let mut hours = current.iter();
        let at = hours.find(|(_, one)| one.value.is_some() && one.value == total.value);
        Highest {
            at: at.map(|(hour, _)| hour.start),
            compared: Compared {
                change: Change::between_highest(&compared(&previous), &compared(&current)),
                previous: Count::highest(previous.iter().map(|(_, one)| one)),
                current: total,
            },
        }
    }

    fn used(&self, own: &Own) -> ProcessUse {
        let windows = self.hours.each_ref();
        let [previous, current] = windows.map(|one| self.hours(Metric::ProcessRestarts, own, one));
        ProcessUse {
            id: own.process.id,
            restarts: Compared {
                change: Change::between_totals(&compared(&previous), &compared(&current)),
                previous: Count::total(&counts(&previous)),
                current: Count::total(&counts(&current)),
            },
            cpu: self.highest(Metric::ProcessCpu, own),
            memory: self.highest(Metric::ProcessMemory, own),
        }
    }

    fn reply(&self, newest: Option<DateTime<Utc>>) -> Reply {
        let owns = self.query.processes.iter().map(|one| self.own(one));
        let owns: Vec<_> = owns.collect();
        let (found, more, leaders) = ranked(owns.iter().map(|own| self.used(own)).collect());
        let reasons = [
            self.scraped.as_ref().err(),
            self.seen.as_ref().err(),
            self.restarts.as_ref().err(),
            self.measured.as_ref().err(),
            self.cpu.as_ref().err(),
            self.memory.as_ref().err(),
        ];
        let list = Processes {
            found,
            more,
            reasons: reasons.into_iter().flatten().copied().collect(),
        };
        let all = self.hours.each_ref().map(|hours| self.all(&owns, hours));
        let by_id: HashMap<_, _> = owns.iter().map(|own| (own.process.id, own)).collect();
        let [cpu, memory] = &leaders;
        let count = |metric, id, window: Window| match id {
            None => {
                let hours = all.iter().flatten();
                let own = hours
                    .filter(|(hour, _)| hour.start >= window.start && hour.end <= window.end)
                    .map(|(_, one)| one.clone());
                Count::total(&own.collect::<Vec<_>>())
            }
            Some(id) => {
                let hours = self.hours(metric, by_id[&id], &Hour::all(window));
                Count::highest(hours.iter().map(|(_, one)| one))
            }
        };
        let mut reply = Reply::build(self.query, newest, list, [cpu, memory], count);
        let [previous, current] = all.each_ref().map(|hours| compared(hours));
        for series in &mut reply.series {
            series.change = Change::between_totals(&previous, &current);
        }
        // The same windows are in the list, where every leader is.
        let listed: HashMap<_, _> = reply
            .processes
            .found
            .iter()
            .map(|one| (one.id, one))
            .collect();
        for one in &mut reply.cpu {
            one.series.change = listed[&one.id].cpu.compared.change;
        }
        for one in &mut reply.memory {
            one.series.change = listed[&one.id].memory.compared.change;
        }
        reply
    }
}

/// The first [`MAX_LISTED`] of `all`, whether there are more, and who leads in CPU and in memory.
///
/// Each has its place among the restarts, the CPU and the memory of the current window, and the best of the three decides. So every
/// leader of one is among the first, whatever it has of the others. Of nothing there is no place.
fn ranked(mut all: Vec<ProcessUse>) -> (Vec<ProcessUse>, bool, [Vec<i64>; 2]) {
    let measures: [fn(&ProcessUse) -> &Count; 3] = [
        |one| &one.restarts.current,
        |one| &one.cpu.compared.current,
        |one| &one.memory.compared.current,
    ];
    let orders = measures.map(|of| {
        let some = all.iter().filter_map(|one| Some((of(one).value?, one.id)));
        let mut some: Vec<_> = some.filter(|(value, _)| *value > 0.0).collect();
        some.sort_by(|(one, id), (other, other_id)| other.total_cmp(one).then(id.cmp(other_id)));
        some.into_iter().map(|(_, id)| id).collect::<Vec<_>>()
    });
    let mut best: HashMap<i64, usize> = HashMap::new();
    for (measure, order) in orders.iter().enumerate() {
        for (place, id) in order.iter().enumerate() {
            let place = place * orders.len() + measure;
            let best = best.entry(*id).or_insert(place);
            *best = place.min(*best);
        }
    }
    all.sort_by_key(|one| {
        let place = best.get(&one.id).copied().unwrap_or(usize::MAX);
        let unmeasured = measures.iter().all(|of| of(one).value.is_none());
        (place, unmeasured, one.id)
    });
    let more = all.len() > MAX_LISTED;
    all.truncate(MAX_LISTED);
    let [_, cpu, memory] = orders.map(|mut order| {
        order.truncate(MAX_OVER_TIME);
        order
    });
    (all, more, [cpu, memory])
}
