//! Answers the question about what ran ([`orbit_proto::dashboard::runs`]) from the Hub's counters.
//!
//! The Hub keeps its counters in its database, so within an epoch none of them goes back or is gone. What one counted in a span is what
//! it stood at as the span ended, less what it stood at as it began, also over a scrape that was missed in between. So each counter is
//! read where an hour ends, and not each of its samples: with a month of every name that the Hub counts apart, that is the difference
//! between two seconds and half a minute.
//!
//! How much of a span was observed is said by the scrapes, as for the Dashboard ([`target_reasons`]). Every counter is read by itself,
//! so one that cannot be read takes only its own numbers along. How many queries are made does not depend on how many names there are.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use futures::{
    future::{join_all, try_join_all},
    join, try_join,
};
use orbit_proto::{
    dashboard::{
        Change, Compared, Count, Metric, Query as Clock, Reach, Reason, Scope, Window,
        routes::{FAILED, TOTAL},
        runs::{
            About, By, CallerFailures, CallerResults, CommandResults, ErrorCount, List, Lists,
            MAX_ERRORS, MAX_LISTED, Only, Query, Reply, ScheduleResults,
        },
    },
    metrics::EVENT_COUNTERS_JOB,
};
use uuid::Uuid;

use super::{
    Found, HOUR, Load, Prometheus, Run, SCRAPE, both,
    kinds::{Rank, first},
    number, one_of, quantile, runs, target_reasons,
};

/// The most series of one counter. Each epoch has at most 1700: the 13 buckets of 129 commands or schedules.
const MAX_SERIES: usize = 4000;
/// The most bytes of one answer of Prometheus: a number for each hour of a month and each schedule.
const MAX_BODY: usize = 8 * 1024 * 1024;
/// How many times a counter by name is read at. It takes two for each window, and two more for each restore in it.
const MAX_MOMENTS: usize = 12;
/// How long after its last scrape a counter is taken to stand where it stood.
const NEAR: i64 = 5 * SCRAPE;

/// A counter of the Hub, in the groups that it is read in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Counter {
    /// The commands by status.
    Commands,
    /// The same by the upper bound of the time they took.
    Times,
    NamedCommands,
    NamedTimes,
    Callers,
    /// The failed ones by command and code.
    Errors,
    /// The same by command and caller.
    Failures,
    /// The runs of schedules by status.
    Runs,
    NamedRuns,
}

impl Counter {
    /// Its name and the labels that it is read by. The last one is what a name is divided into.
    const fn series(self) -> (&'static str, &'static [&'static str]) {
        let (commands, times) = (
            "orbit_commands_total",
            "orbit_command_duration_seconds_bucket",
        );
        match self {
            Self::Commands => (commands, &["status"]),
            Self::Times => (times, &["le"]),
            Self::NamedCommands => (commands, &["command", "status"]),
            Self::NamedTimes => (times, &["command", "le"]),
            Self::Callers => (commands, &["caller", "status"]),
            Self::Errors => ("orbit_command_errors_total", &["command", "code"]),
            Self::Failures => (commands, &["command", "caller"]),
            Self::Runs => ("orbit_schedule_runs_total", &["status"]),
            Self::NamedRuns => ("orbit_schedule_runs_total", &["schedule", "status"]),
        }
    }

    /// The counters to read for `query`.
    fn of(query: &Query) -> Vec<Self> {
        let named = [
            Self::NamedCommands,
            Self::NamedTimes,
            Self::Callers,
            Self::Errors,
            Self::Failures,
        ];
        match &query.about {
            About::Schedules { .. } => vec![Self::Runs, Self::NamedRuns],
            About::Activity {
                only: Some(Only { by: By::Caller, .. }),
            } => [&[Self::Commands], &named[..]].concat(),
            About::Activity { .. } => [&[Self::Commands, Self::Times], &named[..]].concat(),
        }
    }

    /// Whether it is read at the end of each hour, as the series are made of it.
    const fn hourly(self) -> bool {
        matches!(self, Self::Commands | Self::Times | Self::Runs)
    }

    /// A selector of its series that `query` is about.
    fn selector(self, query: &Query) -> String {
        let mut own = labels(query);
        if let About::Activity { only: Some(only) } = &query.about
            && self.hourly()
        {
            let label = match only.by {
                By::Command => "command",
                By::Caller => "caller",
            };
            own.push(format!("{label}=\"{}\"", only.name));
        }
        if self == Self::Failures {
            own.push("status=\"failed\"".into());
        }
        format!("{}{{{}}}", self.series().0, own.join(","))
    }
}

/// What every selector of `query` has.
fn labels(query: &Query) -> Vec<String> {
    let mut own = vec![format!("job=\"{EVENT_COUNTERS_JOB}\"")];
    if let About::Schedules { fleet: false, ids } = &query.about {
        let ids: Vec<_> = ids.iter().map(ToString::to_string).collect();
        own.push(one_of("schedule", &ids));
    }
    own
}

/// What `series` stood at as a span ended, or as it began, `before` milliseconds ago.
fn stood(series: &str, before: i64) -> String {
    let offset = match before {
        0 => String::new(),
        before => format!(" offset {before}ms"),
    };
    format!("last_over_time({series}[{NEAR}ms]{offset})")
}

/// The one counter that every scrape has.
fn epoch() -> String {
    format!("orbit_counter_epoch_start_timestamp_seconds{{job=\"{EVENT_COUNTERS_JOB}\"}}")
}

/// The query for the longest run of each schedule in hours that are `length` milliseconds long, in seconds.
///
/// No run took longer than the bound of the bucket that the longest one is in, and none took longer than all of them together, which
/// is exact for a single one, also for one that took none. Beyond the last bound only that is known, so there the bucket gets a bound that no run reaches.
///
/// What a histogram had as the hour began is taken off. One that was not there then began with zero, unless nothing was scraped then:
/// so an hour like that has no number.
fn longest(query: &Query, length: i64) -> String {
    let epoch = epoch();
    let grown = |by: &str, part: &str, bound: &[String]| {
        let labels = [bound, &labels(query)].concat().join(",");
        let series = format!("orbit_schedule_run_duration_seconds_{part}{{{labels}}}");
        format!(
            "sum by ({by}) ({} or label_replace(-{} and on (epoch) {}, \"at\", \"start\", \"\", \"\"))",
            stood(&series, 0),
            stood(&series, length),
            stood(&epoch, 0)
        )
    };
    // How many there were tells a run that took no time from none.
    let all = grown("schedule", "bucket", &["le=\"+Inf\"".into()]);
    format!(
        "min by (schedule) (histogram_quantile(1, {} or label_replace({all}, \"le\", \"1e+09\", \"\", \"\")) > 0 or label_replace({} and on (schedule) {all} > 0, \"of\", \"sum\", \"\", \"\")) and on () {}",
        grown("schedule, le", "bucket", &[]),
        grown("schedule", "sum", &[]),
        stood(&epoch, length)
    )
}

/// What one counter stood at, by time.
struct Line {
    epoch: String,
    /// The last one of its labels.
    part: String,
    values: HashMap<i64, f64>,
}

/// The lines of a counter by name, or under no name.
type Lines = BTreeMap<String, Vec<Line>>;

/// How the counters were scraped.
struct Scrapes {
    found: Found,
    newest: Option<DateTime<Utc>>,
    /// Whether both windows together have more than one epoch.
    restored: bool,
    /// The epochs that a scrape shortly before the start of a window, or the end of one of its hours, has.
    epochs: BTreeMap<i64, BTreeSet<String>>,
    /// The ends of the windows that have a scrape within their last hour.
    begun: BTreeSet<i64>,
    /// The ends of both windows.
    windows: [i64; 2],
}

/// What was observed of a span.
struct Seen {
    /// The parts of it that one epoch has: the epoch, and the first and the last time at which it is known what the counters stood at.
    parts: Vec<(String, i64, i64)>,
    reasons: BTreeSet<Reason>,
}

impl Scrapes {
    async fn read(prometheus: &Prometheus<'_>, query: &Query) -> Result<Self, Reason> {
        let (clock, hours) = (&clock(query), hours(query));
        let windows = [query.current(), query.previous()];
        let expression = format!("sum by (epoch) ({})", stood(&epoch(), 0));
        // One from just before the hour is near its end too, and says nothing of it.
        let last = windows.iter().filter_map(|window| window.split(HOUR).pop());
        let last = last.map(|hour| {
            let length = (hour.end - hour.start).num_milliseconds();
            let scrapes = format!("sum(count_over_time({}[{length}ms]))", epoch());
            prometheus.range(scrapes, Run::moment(hour.end), Load::Light)
        });
        let ((found, newest, restored), epochs, last) = try_join!(
            prometheus.scrapes(clock),
            lines(prometheus, &expression, &["epoch"], &hours, Load::Light),
            try_join_all(last)
        )?;
        let mut all: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
        for line in epochs.into_values().flatten() {
            for at in line.values.into_keys() {
                all.entry(at).or_default().insert(line.epoch.clone());
            }
        }
        let begun = windows.iter().zip(last);
        let begun = begun.filter(|(_, scrapes)| !scrapes.is_empty());
        Ok(Self {
            begun: begun.map(|(one, _)| one.end.timestamp_millis()).collect(),
            found,
            newest,
            restored,
            epochs: all,
            windows: windows.map(|one| one.end.timestamp_millis()),
        })
    }

    fn seen(&self, window: Window) -> Seen {
        let hours = window.split(HOUR);
        let missed = hours.iter().map(|hour| target_reasons(&self.found, *hour));
        let missed: Vec<_> = missed.collect();
        let (start, end) = (
            window.start.timestamp_millis(),
            window.end.timestamp_millis(),
        );
        // Nothing is known of an hour before its first scrape. When none was missed, that one is not due yet.
        let ends_a_window = self.windows.contains(&end);
        let waits = ends_a_window && !self.begun.contains(&end);
        let pending = waits && missed.last().is_some_and(BTreeSet::is_empty);
        let mut parts: Vec<(String, i64, i64)> = Vec::new();
        let mut before = None;
        for (&at, epochs) in self.epochs.range(start..=end) {
            for epoch in epochs {
                match parts.iter_mut().find(|(own, ..)| own == epoch) {
                    Some((.., last)) => *last = at,
                    // The counters of a later epoch began after the last time at which only another one was there.
                    None => parts.push((epoch.clone(), before.unwrap_or(at), at)),
                }
            }
            before = Some(at);
        }
        parts.retain(|(_, first, last)| first < last && !(waits && hours.len() == 1));
        let mut reasons: BTreeSet<_> = missed.into_iter().flatten().collect();
        if pending {
            reasons.insert(Reason::Pending);
        }
        Seen { parts, reasons }
    }

    /// Whether enough of both windows was observed to compare them, as for the totals of the Dashboard.
    fn comparable(&self, query: &Query) -> bool {
        let hours = |window: Window| {
            let hours = window.split(HOUR).into_iter();
            let hours = hours.map(|hour| {
                let reasons = target_reasons(&self.found, hour);
                (hour, Count::new(Some(1.0), reasons))
            });
            hours.collect::<Vec<_>>()
        };
        let change = Change::between_totals(&hours(query.previous()), &hours(query.current()));
        change.is_some() && !self.restored
    }
}

/// The start of both windows of `query` and the end of each of their hours.
fn hours(query: &Query) -> Vec<Run> {
    let windows = [query.current(), query.previous()].into_iter();
    let all = windows.flat_map(|window| {
        let mut all = runs(window, HOUR);
        if let Some(first) = all.first_mut() {
            first.first = window.start;
            first.step = HOUR.num_seconds();
        }
        all
    });
    all.collect()
}

/// What `expression` finds by `labels` at each time of `at`.
async fn lines(
    prometheus: &Prometheus<'_>,
    expression: &str,
    labels: &[&str],
    at: &[Run],
    load: Load,
) -> Result<Lines, Reason> {
    let found = at
        .iter()
        .map(|run| prometheus.range(expression.to_owned(), *run, load));
    let mut all: BTreeMap<(String, String), HashMap<i64, f64>> = BTreeMap::new();
    for line in try_join_all(found).await?.into_iter().flatten() {
        let place = (line.group(&["epoch"])?, line.group(labels)?);
        let own = all.entry(place).or_default();
        for (at, value) in &line.values {
            own.insert((at * 1000.0).round() as i64, number(value)?);
        }
    }
    let mut lines = Lines::new();
    for ((epoch, group), values) in all {
        let (name, part) = group.split_once('\n').unwrap_or(("", &group));
        lines.entry(name.to_owned()).or_default().push(Line {
            epoch,
            part: part.to_owned(),
            values,
        });
    }
    Ok(lines)
}

/// Answers `query` from the Prometheus at `url` within `budget`.
pub async fn answer(url: &str, query: &Query, budget: Duration) -> Reply {
    if let Some(reason) = query.refused() {
        return Reply::gap(query, reason);
    }
    let prometheus = Prometheus::new(url, budget, MAX_BODY);
    let Some(prometheus) = &prometheus.filter(|_| !query.metrics().is_empty()) else {
        return Reply::gap(query, Reason::Unavailable);
    };
    let scrapes = Scrapes::read(prometheus, query);
    let scrapes = match prometheus.part("the scrapes of what ran", scrapes).await {
        Ok(scrapes) => scrapes,
        Err(reason) => return Reply::gap(query, reason),
    };
    let counters = Counter::of(query).into_iter().map(async |counter| {
        let read = read(prometheus, query, &scrapes, counter);
        let name = format!("what ran: {counter:?}");
        (counter, prometheus.part(&name, read).await)
    });
    let (counters, longest) = join!(
        join_all(counters),
        prometheus.part("the longest runs", read_longest(prometheus, query))
    );
    let answer = Answer {
        query,
        windows: [query.previous(), query.current()].map(|one| (one, scrapes.seen(one))),
        compares: scrapes.comparable(query),
        scrapes,
        counters: counters.into_iter().collect(),
        longest,
    };
    answer.reply()
}

async fn read(
    prometheus: &Prometheus<'_>,
    query: &Query,
    scrapes: &Scrapes,
    counter: Counter,
) -> Result<Lines, Reason> {
    let at = if counter.hourly() {
        hours(query)
    } else {
        let windows = match counter {
            Counter::Errors | Counter::Failures => vec![query.current()],
            _ => vec![query.current(), query.previous()],
        };
        let parts = windows.into_iter().flat_map(|one| scrapes.seen(one).parts);
        let moments: BTreeSet<_> = parts.flat_map(|(_, first, last)| [first, last]).collect();
        if moments.len() > MAX_MOMENTS {
            return Err(Reason::TooLarge);
        }
        let moments = moments
            .into_iter()
            .filter_map(DateTime::from_timestamp_millis);
        moments.map(Run::moment).collect()
    };
    let (selector, (_, labels)) = (counter.selector(query), counter.series());
    prometheus
        .check_size(&selector, MAX_SERIES, both(&clock(query)))
        .await?;
    let by = labels.join(", ");
    let expression = format!("sum by (epoch, {by}) ({})", stood(&selector, 0));
    lines(prometheus, &expression, labels, &at, Load::Heavy).await
}

/// The Dashboard's question about the same time, for what is read as it reads that.
fn clock(query: &Query) -> Clock {
    Clock {
        scope: Scope::Granted,
        epoch: Uuid::nil(),
        reach: Reach::default(),
        end: query.end,
        period: query.period,
    }
}

/// The longest run in each hour of both windows, by schedule and, under no name, of all.
async fn read_longest(
    prometheus: &Prometheus<'_>,
    query: &Query,
) -> Result<HashMap<(String, i64), f64>, Reason> {
    let mut all: HashMap<(String, i64), f64> = HashMap::new();
    if matches!(query.about, About::Activity { .. }) {
        return Ok(all);
    }
    let windows = [query.current(), query.previous()].into_iter();
    let runs = windows.flat_map(|window| runs(window, HOUR));
    let found = runs
        .flat_map(weeks)
        .map(|run| prometheus.range(longest(query, run.length), run, Load::Heavy));
    for line in try_join_all(found).await?.into_iter().flatten() {
        let name = line.group(&["schedule"])?;
        for (at, seconds) in &line.values {
            let at = (at * 1000.0).round() as i64;
            // The Hub counts in milliseconds.
            let seconds = (number(seconds)? * 1000.0).round() / 1000.0;
            for name in [name.clone(), String::new()] {
                let longest = all.entry((name, at)).or_default();
                *longest = longest.max(seconds);
            }
        }
    }
    Ok(all)
}

/// The hours of `run`, a week at a time. Prometheus works on one query after the other, and on several at once.
pub(super) fn weeks(run: Run) -> Vec<Run> {
    let (mut weeks, mut first) = (Vec::new(), run.first);
    while first <= run.last {
        let last = (first + TimeDelta::days(7) - HOUR).min(run.last);
        weeks.push(Run { first, last, ..run });
        first = last + HOUR;
    }
    weeks
}

struct Answer<'a> {
    query: &'a Query,
    /// The previous window and the current one.
    windows: [(Window, Seen); 2],
    scrapes: Scrapes,
    /// Whether what was counted compares.
    compares: bool,
    counters: HashMap<Counter, Result<Lines, Reason>>,
    longest: Result<HashMap<(String, i64), f64>, Reason>,
}

impl Answer<'_> {
    fn reply(&self) -> Reply {
        let lists = match &self.query.about {
            About::Activity { .. } => Lists::Activity {
                commands: self.commands(),
                callers: self.callers(),
            },
            About::Schedules { ids, .. } => Lists::Schedules {
                schedules: self.schedules(ids),
            },
        };
        let newest = self.scrapes.newest;
        let mut reply = Reply::build(self.query, newest, lists, |metric, group, window| {
            let seen = self.scrapes.seen(window);
            let share = if group == "p50" { 0.5 } else { 0.95 };
            match metric {
                Metric::Commands => self.count(Counter::Commands, "", group, &seen),
                Metric::CommandSeconds => self.time(Counter::Times, "", share, &seen),
                Metric::ScheduleRuns => self.count(Counter::Runs, "", group, &seen),
                _ => self.longest("", window, &seen),
            }
        });
        for series in &mut reply.series {
            series.change = match series.metric {
                Metric::Commands | Metric::ScheduleRuns => {
                    self.change(&series.previous, &series.current)
                }
                _ => series.change.filter(|_| !self.scrapes.restored),
            };
        }
        reply
    }

    fn read(&self, counter: Counter) -> Result<&Lines, Reason> {
        let own = self.counters.get(&counter).ok_or(Reason::Unavailable)?;
        own.as_ref().map_err(|reason| *reason)
    }

    /// What `lines` counted in a span, each in the epoch it belongs to. One that was not there as the span began stood at zero.
    fn grown<'l>(lines: impl Iterator<Item = &'l Line>, seen: &Seen) -> Option<f64> {
        let grown = lines.flat_map(|line| {
            let parts = seen.parts.iter().filter(|(epoch, ..)| *epoch == line.epoch);
            parts.filter_map(|(_, first, last)| {
                let start = line.values.get(first).copied().unwrap_or(0.0);
                line.values.get(last).map(|end| (end - start).max(0.0))
            })
        });
        grown.reduce(|a, b| a + b)
    }

    /// Why a span is not whole for those of `lines`. Before one was there, nobody knows whether it was counted.
    fn missing(lines: &[Line], seen: &Seen) -> BTreeSet<Reason> {
        let first = seen.parts.first().map(|(_, first, _)| first);
        let there = |at| lines.iter().any(|line| line.values.contains_key(at));
        let absent = first.is_some_and(|at| !there(at)).then_some(Reason::Absent);
        seen.reasons.iter().copied().chain(absent).collect()
    }

    /// How often `name` is in `counter` in a span: in all, or with the one status `group`.
    fn count(&self, counter: Counter, name: &str, group: &str, seen: &Seen) -> Count {
        let lines = match self.read(counter) {
            Ok(lines) => lines.get(name).map_or(&[][..], Vec::as_slice),
            Err(reason) => return Count::new(None, BTreeSet::from([reason])),
        };
        let own = lines.iter();
        let own = own.filter(|line| group == TOTAL || line.part == group);
        let mut reasons = Self::missing(lines, seen);
        // A name that is there without the status never ended so.
        let value = Self::grown(own, seen).or_else(|| {
            let all = Self::grown(lines.iter(), seen);
            all.map(|_| 0.0)
        });
        if value.is_none() && reasons.is_empty() {
            reasons.insert(Reason::Absent);
        }
        Count::new(value, reasons)
    }

    /// The time that `share` of what `name` is in `counter` took at most.
    fn time(&self, counter: Counter, name: &str, share: f64, seen: &Seen) -> Count {
        let lines = match self.read(counter) {
            Ok(lines) => lines.get(name).map_or(&[][..], Vec::as_slice),
            Err(reason) => return Count::new(None, BTreeSet::from([reason])),
        };
        let bounds: BTreeSet<&str> = lines.iter().map(|line| &*line.part).collect();
        let buckets = bounds.into_iter().filter_map(|bound| {
            let own = lines.iter().filter(|line| line.part == bound);
            Some((bound.parse().ok()?, Self::grown(own, seen)?))
        });
        known(
            quantile(share, buckets.collect()),
            Self::missing(lines, seen),
        )
    }

    /// The longest run of the schedule `name`, or of all, in `window`. It misses what the number of these runs misses.
    fn longest(&self, name: &str, window: Window, seen: &Seen) -> Count {
        let found = match &self.longest {
            Ok(found) => found,
            Err(reason) => return Count::new(None, BTreeSet::from([*reason])),
        };
        let counter = if name.is_empty() {
            Counter::Runs
        } else {
            Counter::NamedRuns
        };
        let reasons = match self.read(counter) {
            Ok(_) => self.count(counter, name, TOTAL, seen).reasons,
            Err(_) => seen.reasons.clone(),
        };
        let hours = window.split(HOUR).into_iter();
        let own = hours.filter_map(|hour| {
            let place = (name.to_owned(), hour.end.timestamp_millis());
            found.get(&place).copied()
        });
        known(own.reduce(f64::max), reasons)
    }

    /// Two counts compare when enough of both windows was observed, and the counter was there all the time.
    fn change(&self, previous: &Count, current: &Count) -> Option<Change> {
        let whole = |one: &Count| {
            let there = self.compares && !one.reasons.contains(&Reason::Absent);
            Count::new(one.value.filter(|_| there), BTreeSet::new())
        };
        Change::between(&whole(previous), &whole(current))
    }

    /// Both windows of what `of` counts in one.
    fn counts(&self, of: impl Fn(&Seen) -> Count) -> Compared {
        let [previous, current] = self.windows.each_ref().map(|(_, seen)| of(seen));
        Compared {
            change: self.change(&previous, &current),
            current,
            previous,
        }
    }

    /// Both windows of a time, which compares between complete ones only.
    fn times(&self, of: impl Fn(Window, &Seen) -> Count) -> Compared {
        let windows = self.windows.each_ref();
        let [previous, current] = windows.map(|(window, seen)| of(*window, seen));
        let change = Change::between(&previous, &current);
        Compared {
            change: change.filter(|_| !self.scrapes.restored),
            current,
            previous,
        }
    }

    fn names(&self, counter: Counter) -> BTreeSet<&str> {
        let lines = self.read(counter).into_iter();
        lines
            .flat_map(|all| all.keys().map(String::as_str))
            .collect()
    }

    fn unread<const N: usize>(&self, counters: [Counter; N]) -> BTreeSet<Reason> {
        let unread = counters.into_iter();
        unread
            .filter_map(|counter| self.read(counter).err())
            .collect()
    }

    fn commands(&self) -> List<CommandResults> {
        let (numbers, times) = (Counter::NamedCommands, Counter::NamedTimes);
        let names = &self.names(numbers) | &self.names(times);
        let all = names.into_iter().map(|name| CommandResults {
            name: name.to_owned(),
            finished: self.counts(|seen| self.count(numbers, name, TOTAL, seen)),
            failed: self.counts(|seen| self.count(numbers, name, FAILED, seen)),
            p50: self.times(|_, seen| self.time(times, name, 0.5, seen)),
            p95: self.times(|_, seen| self.time(times, name, 0.95, seen)),
            errors: None,
            most_failures: None,
        });
        let (mut found, more) = first(all.collect(), MAX_LISTED, |one| Rank {
            name: one.name.clone(),
            finished: &one.finished,
            failed: &one.failed,
            slowest: Some(&one.p95),
        });
        for one in &mut found {
            let errors = self.most_frequent(Counter::Errors, &one.name).ok();
            one.errors = errors.map(|all| {
                let all = all.into_iter().take(MAX_ERRORS);
                all.map(|(code, count)| ErrorCount { code, count })
                    .collect()
            });
            let callers = self.most_frequent(Counter::Failures, &one.name).ok();
            let most = callers.and_then(|all| all.into_iter().next());
            one.most_failures = most.map(|(caller, count)| CallerFailures { caller, count });
        }
        List {
            found,
            more,
            reasons: self.unread([numbers, times, Counter::Errors, Counter::Failures]),
        }
    }

    /// The codes or callers that `counter` has for the command `name` in the current window, the most frequent ones first. The Hub
    /// has none before its first failure, so that is no gap.
    fn most_frequent(&self, counter: Counter, name: &str) -> Result<Vec<(String, Count)>, Reason> {
        let lines = self.read(counter)?.get(name);
        let lines = lines.map_or(&[][..], Vec::as_slice);
        let (_, seen) = &self.windows[1];
        let parts: BTreeSet<&str> = lines.iter().map(|line| &*line.part).collect();
        let all = parts.into_iter().filter_map(|part| {
            let own = lines.iter().filter(|line| line.part == part);
            let value = Self::grown(own, seen).filter(|value| *value > 0.0)?;
            let count = Count::new(Some(value), seen.reasons.clone());
            Some((part.to_owned(), count))
        });
        let mut all: Vec<_> = all.collect();
        all.sort_by(|(_, one), (_, other)| {
            let value = |count: &Count| count.value.unwrap_or(0.0);
            value(other).total_cmp(&value(one))
        });
        Ok(all)
    }

    fn callers(&self) -> List<CallerResults> {
        let counter = Counter::Callers;
        let all = self.names(counter).into_iter().map(|name| CallerResults {
            name: name.to_owned(),
            finished: self.counts(|seen| self.count(counter, name, TOTAL, seen)),
            failed: self.counts(|seen| self.count(counter, name, FAILED, seen)),
        });
        let (found, more) = first(all.collect(), MAX_LISTED, |one| Rank {
            name: one.name.clone(),
            finished: &one.finished,
            failed: &one.failed,
            slowest: None,
        });
        List {
            found,
            more,
            reasons: self.unread([counter]),
        }
    }

    /// Those of `ids` that ran. Another schedule, such as one that is gone, is neither listed nor the reason that there are more.
    fn schedules(&self, ids: &[Uuid]) -> List<ScheduleResults> {
        let counter = Counter::NamedRuns;
        let all = ids.iter().map(|id| {
            let name = id.to_string();
            ScheduleResults {
                id: *id,
                finished: self.counts(|seen| self.count(counter, &name, TOTAL, seen)),
                failed: self.counts(|seen| self.count(counter, &name, FAILED, seen)),
                longest: self.times(|window, seen| self.longest(&name, window, seen)),
            }
        });
        let (found, more) = first(all.collect(), MAX_LISTED, |one| Rank {
            name: one.id.to_string(),
            finished: &one.finished,
            failed: &one.failed,
            slowest: Some(&one.longest),
        });
        let mut reasons = self.unread([counter]);
        reasons.extend(self.longest.as_ref().err());
        List {
            found,
            more,
            reasons,
        }
    }
}

/// A time and what it misses. Without either, nothing took any time.
fn known(value: Option<f64>, mut reasons: BTreeSet<Reason>) -> Count {
    if value.is_none() && reasons.is_empty() {
        reasons.insert(Reason::NoEvents);
    }
    Count::new(value, reasons)
}
