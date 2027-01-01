//! Answers the question about the requests to Routes ([`orbit_proto::dashboard::routes`]) from the Caddy counters of every machine.
//!
//! **One request, one count.** Caddy counts a request once for each handler it passes, and every machine on its way counts it
//! again. One handler counts here: the `subroute` that each site of a node consists of ([`orbit_caddy::build`]). It has the code that
//! the visitor got, also when the machine behind did not answer. And one machine counts in each hour: the first one of
//! [`Route::places`] that counted anything, which is where a visitor arrives. Before a Route came to these places another machine
//! had it. Its counters still have the domain, so its numbers stay ([`serving`]).
//!
//! **Counters that begin again.** Caddy forgets its counters whenever its configuration changes, which is with each change of a
//! Route on the machine, and says when it loaded the one it has. So no reset has to be guessed from a lower number, which a busy
//! site would hide. In each minute a counter grew by what it has now less what it had a minute before, or by all it has when Caddy
//! began again in between or did not have the domain yet. What is lost is what came after the last scrape and before the new
//! beginning, at most one minute each time, and the connections that were still open then.
//!
//! Those minutes add up to few numbers, so that a month need not be read minute by minute ([`Ask`]): what a counter has at the end
//! of an hour, less what it had at its start, plus what it had before each new beginning or missed scrape, less what it had after
//! the scrapes came back.
//!
//! Only the domains of the question are asked for. What a caller sends as a host that is no Route is in no answer.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    time::Duration,
};

use chrono::{DateTime, TimeDelta, Utc};
use futures::{future::try_join_all, join, try_join};
use orbit_caddy::build::{LOOPBACK_HTTP, SITE_HANDLER, SITES};
use orbit_proto::{
    dashboard::{
        Change, Compared, Count, Reason, Window,
        routes::{
            DomainRequests, Domains, FAILED, MAX_DOMAINS, MAX_ROUTES, Query, Reply, Route, TOTAL,
        },
    },
    metrics::CADDY_JOB,
};

use super::{HOUR, Line, Load, Prometheus, Run, SCRAPE, number, runs};

/// The most series that the requests or the failures of all Routes may have.
const MAX_SERIES: usize = 3000;
/// The most bytes of one answer of Prometheus. A number for each hour of a month, domain and machine takes most of it.
const MAX_BODY: usize = 8 * 1024 * 1024;
/// When Caddy loaded the configuration it has. Every scrape has it.
const LOADED: &str = "caddy_config_last_reload_success_timestamp_seconds";

/// Answers `query` from the Prometheus at `url` within `budget`.
pub async fn answer(url: &str, query: &Query, budget: Duration) -> Reply {
    if query.routes.is_empty() {
        return Reply::gap(query, Reason::Unavailable);
    }
    if query.routes.len() > MAX_ROUTES {
        return Reply::gap(query, Reason::TooLarge);
    }
    let Some(prometheus) = &Prometheus::new(url, budget, MAX_BODY) else {
        return Reply::gap(query, Reason::Unavailable);
    };
    let (machines, requests, failed) = join!(
        prometheus.part("Caddy scrapes", machines(prometheus, query)),
        prometheus.part("requests", grown(prometheus, query, Counter::Requests)),
        prometheus.part("failed answers", grown(prometheus, query, Counter::Failed)),
    );
    // Without the requests nobody knows which machine stands for a Route.
    match (machines, requests) {
        (Err(reason), _) | (_, Err(reason)) => Reply::gap(query, reason),
        (Ok(machines), Ok(requests)) => Counted {
            machines,
            requests,
            failed,
        }
        .reply(query),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Counter {
    Requests,
    /// The requests by code, for the codes from 500.
    Failed,
}

/// The series of `counter` for the domains of `query`.
///
/// A domain has only letters, digits, hyphens and dots. Any other character would match all here, and [`Places::find`] compares
/// the whole name.
fn selector(counter: Counter, query: &Query) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '-';
    let domains = query.routes.iter().map(|route| {
        let name = route.domain.chars().map(|c| match c {
            '.' => "[.]".to_owned(),
            c if plain(c) => c.to_string(),
            _ => ".".to_owned(),
        });
        name.collect::<String>()
    });
    let domains = domains.collect::<Vec<_>>().join("|");
    let (name, codes) = match counter {
        Counter::Requests => ("caddy_http_requests_total", ""),
        Counter::Failed => (
            "caddy_http_request_duration_seconds_count",
            ",code=~\"5[0-9][0-9]\"",
        ),
    };
    format!(
        "{name}{{job=\"{CADDY_JOB}\",server=~\"{SITES}|{LOOPBACK_HTTP}\",handler=\"{SITE_HANDLER}\",host=~\"{domains}\"{codes}}}"
    )
}

/// What is asked about each hour. The counters are looked at once in each minute, as they are scraped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    /// What a counter has at the end of the hour.
    Level,
    /// What it had a minute before each minute of the hour in which Caddy began again or was not scraped.
    Ended,
    /// What it has in each minute of the hour that has a scrape and comes after one without.
    Returned,
    /// How many minutes have a scrape, and so has the one before.
    Scraped,
    /// In how many of these Caddy began again.
    Began,
}

impl Ask {
    /// The query about `series` for hours that are `length` milliseconds long.
    fn expression(self, series: &str, length: i64) -> String {
        let loaded = format!("{LOADED}{{job=\"{CADDY_JOB}\"}}");
        let now = |series: &str| format!("last_over_time({series}[{SCRAPE}ms])");
        let was = |series: &str| format!("last_over_time({series}[{SCRAPE}ms] offset {SCRAPE}ms)");
        let (loaded, before) = (now(&loaded), was(&loaded));
        let minutes = format!("[{length}ms:{SCRAPE}ms]");
        let same = "and on (node, instance)";
        match self {
            Self::Level => format!("sum by (host, node) ({})", now(series)),
            Self::Ended => format!(
                "sum by (host, node) (sum_over_time(({} {same} ({before} unless {loaded} == {before})){minutes}))",
                was(series)
            ),
            Self::Returned => format!(
                "sum by (host, node) (sum_over_time(({} {same} ({loaded} unless {before})){minutes}))",
                now(series)
            ),
            Self::Scraped => {
                format!("sum by (node) (count_over_time(({loaded} and {before}){minutes}))")
            }
            Self::Began => {
                format!("sum by (node) (count_over_time(({loaded} != {before}){minutes}))")
            }
        }
    }

    const fn load(self) -> Load {
        match self {
            Self::Level | Self::Scraped | Self::Began => Load::Light,
            Self::Ended | Self::Returned => Load::Heavy,
        }
    }
}

/// `window` up to the last whole minute, which is when the counters are looked at last.
fn whole_minutes(window: Window) -> Window {
    let past = window.end.timestamp_millis().rem_euclid(SCRAPE);
    Window {
        start: window.start,
        end: window.end - TimeDelta::milliseconds(past),
    }
}

/// How many whole minutes `window` has.
fn minutes(window: Window) -> f64 {
    let length = (window.end - window.start).num_milliseconds();
    (length.max(0) / SCRAPE) as f64
}

/// What `ask` finds in both windows of `query`, by the end of the hour in milliseconds.
async fn hours(
    prometheus: &Prometheus<'_>,
    query: &Query,
    ask: Ask,
    series: &str,
) -> Result<Vec<Line>, Reason> {
    let windows = [query.current(), query.previous()].map(whole_minutes);
    let mut asks = Vec::new();
    for window in windows {
        for run in runs(window, HOUR) {
            // The level at the start of the first hour is asked for along with those at the ends.
            let first = if ask == Ask::Level && run.first == window.start + HOUR {
                window.start
            } else {
                run.first
            };
            asks.push((ask.expression(series, run.length), Run { first, ..run }));
        }
    }
    let asks = asks.into_iter();
    let asks = asks.map(|(expression, run)| prometheus.range(expression, run, ask.load()));
    Ok(try_join_all(asks).await?.into_iter().flatten().collect())
}

/// A number at each of some times in milliseconds.
type Times = HashMap<i64, f64>;

fn times(line: &Line) -> Result<Times, Reason> {
    let values = line.values.iter().map(|(at, value)| {
        let at = (at * 1000.0).round() as i64;
        Ok((at, number(value)?))
    });
    values.collect()
}

fn label<'a>(line: &'a Line, name: &str) -> Result<&'a str, Reason> {
    let found = line.metric.get(name).map(String::as_str);
    found.ok_or(Reason::Unavailable)
}

/// What each machine has of something, by the end of the hour.
type ByMachine = HashMap<String, Times>;

/// How the machines were scraped.
struct Machines {
    scraped: ByMachine,
    began: ByMachine,
    newest: Option<DateTime<Utc>>,
}

async fn machines(prometheus: &Prometheus<'_>, query: &Query) -> Result<Machines, Reason> {
    let newest = format!("max by (node) (timestamp({LOADED}{{job=\"{CADDY_JOB}\"}}))");
    let now = Run::moment(query.current().end);
    let (scraped, began, newest) = try_join!(
        hours(prometheus, query, Ask::Scraped, ""),
        hours(prometheus, query, Ask::Began, ""),
        prometheus.range(newest, now, Load::Light),
    )?;
    let by_machine = |lines: Vec<Line>| {
        let mut found = ByMachine::new();
        for line in &lines {
            let own = found.entry(label(line, "node")?.to_owned()).or_default();
            own.extend(times(line)?);
        }
        Ok(found)
    };
    let places = query.routes.iter().flat_map(|route| &route.places);
    let places: BTreeSet<_> = places.map(String::as_str).collect();
    let mut last = None;
    for line in &newest {
        if places.contains(label(line, "node")?) {
            let own = times(line)?.into_values().map(|at| (at * 1000.0) as i64);
            last = last.max(own.max());
        }
    }
    Ok(Machines {
        scraped: by_machine(scraped)?,
        began: by_machine(began)?,
        newest: last.and_then(DateTime::from_timestamp_millis),
    })
}

/// How much was counted in an hour on each machine that counted anything.
type OnMachines = BTreeMap<String, f64>;
/// The same for each hour of one Route in which there was anything, by its start in milliseconds.
type Hours = BTreeMap<i64, OnMachines>;
/// The same for each Route, in the order of the question.
type Grown = Vec<Hours>;

/// How much `counter` grew in each hour, for each Route and machine.
async fn grown(
    prometheus: &Prometheus<'_>,
    query: &Query,
    counter: Counter,
) -> Result<Grown, Reason> {
    let series = &selector(counter, query);
    let both = Window {
        start: query.previous().start,
        end: query.current().end,
    };
    prometheus.check_size(series, MAX_SERIES, both).await?;
    let (level, ended, returned) = try_join!(
        hours(prometheus, query, Ask::Level, series),
        hours(prometheus, query, Ask::Ended, series),
        hours(prometheus, query, Ask::Returned, series),
    )?;
    let routes = query.routes.iter().enumerate();
    let routes: HashMap<_, _> = routes.map(|(at, one)| (one.domain.as_str(), at)).collect();
    let by_series = |lines: Vec<Line>| {
        let mut found: HashMap<(usize, String), Times> = HashMap::new();
        for line in &lines {
            // A pattern can find more than the name it was made of.
            if let Some(&route) = routes.get(label(line, "host")?) {
                let place = (route, label(line, "node")?.to_owned());
                found.entry(place).or_default().extend(times(line)?);
            }
        }
        Ok(found)
    };
    let (level, ended, returned) = (by_series(level)?, by_series(ended)?, by_series(returned)?);
    let places = level.keys().chain(ended.keys()).chain(returned.keys());
    let places: BTreeSet<_> = places.collect();
    let windows = [query.current(), query.previous()].map(whole_minutes);
    let all: Vec<_> = windows.iter().flat_map(|one| one.split(HOUR)).collect();
    let mut grown: Grown = query.routes.iter().map(|_| Hours::new()).collect();
    for place in places {
        let get = |found: &HashMap<_, Times>, at: DateTime<Utc>| {
            let own = found.get(place);
            own.and_then(|own| own.get(&at.timestamp_millis()).copied())
                .unwrap_or(0.0)
        };
        let (route, machine) = place;
        for hour in &all {
            let more = get(&level, hour.end) - get(&level, hour.start) + get(&ended, hour.end)
                - get(&returned, hour.end);
            // What the domain counted in the hours before its Route was there is another's.
            if more > 0.0 && hour.end > query.routes[*route].since {
                let own = grown[*route].entry(hour.start.timestamp_millis());
                own.or_default().insert(machine.clone(), more);
            }
        }
    }
    Ok(grown)
}

/// The machines that stand for a Route in one hour.
#[derive(Debug, PartialEq, Eq)]
struct Serving {
    /// More than one only in the hour in which the Route went from one to the other.
    machines: Vec<String>,
    /// Whether another machine came in front of the one that had the Route alone until then. What that one counted before in this
    /// hour cannot be told from what both counted after.
    joined: bool,
}

/// Which machines stand for `route` in each hour in which it had requests.
///
/// It is the first of its places that counted any. Where none of them did, the Route was elsewhere: the machine that counted most
/// stands for it. When the Route moves within an hour, both counted requests of their own. That shows in the hours around it: the
/// one has the requests alone before, and the other one alone after.
fn serving(route: &Route, requests: &Hours) -> BTreeMap<i64, Serving> {
    let place = |machine: &String| {
        let place = route.places.iter().position(|place| place == machine);
        place.unwrap_or(usize::MAX)
    };
    let hours: Vec<_> = requests.iter().collect();
    let found = hours
        .iter()
        .enumerate()
        .filter_map(|(at, (hour, counted))| {
            let (first, _) = counted.iter().min_by(|(a, x), (b, y)| {
                let order = place(a).cmp(&place(b));
                order.then(y.total_cmp(x)).then(a.cmp(b))
            })?;
            let before = at.checked_sub(1).and_then(|at| hours.get(at));
            let after = hours.get(at + 1);
            // Whether `one` counted in the hour next to this, and `other` did not.
            let alone = |next: Option<&(&i64, &OnMachines)>, one: &String, other: &String| {
                next.is_some_and(|(_, own)| own.contains_key(one) && !own.contains_key(other))
            };
            let others = || counted.keys().filter(|one| *one != first);
            let moved = others().filter(|one| {
                (alone(before, one, first) && alone(after, first, one))
                    || (alone(before, first, one) && alone(after, one, first))
            });
            let machines: Vec<_> = [first].into_iter().chain(moved).cloned().collect();
            let joined = machines.len() == 1 && others().any(|one| alone(before, one, first));
            Some((**hour, Serving { machines, joined }))
        });
    found.collect()
}

/// What one Route, or all of them, had in one hour.
#[derive(Clone)]
struct Part {
    requests: Count,
    failed: Count,
    /// How many of its minutes were completely observed.
    observed: f64,
    /// How many it has in which the Route was there.
    due: f64,
}

impl Part {
    /// One with nothing that could have been observed, because of `reason`.
    fn gap(reason: Reason) -> Self {
        Self {
            requests: gap(reason),
            failed: gap(reason),
            observed: 0.0,
            due: 0.0,
        }
    }
}

/// What was read.
struct Counted {
    machines: Machines,
    requests: Grown,
    failed: Result<Grown, Reason>,
}

impl Counted {
    /// What the Route at `route` of the question had in `hour`.
    fn part(
        &self,
        query: &Query,
        route: usize,
        serving: &BTreeMap<i64, Serving>,
        hour: Window,
    ) -> Part {
        let since = query.routes[route].since;
        if since >= hour.end {
            return Part::gap(Reason::Absent);
        }
        let looked = whole_minutes(hour);
        let due = minutes(Window {
            start: looked.start.max(since),
            ..looked
        });
        if due == 0.0 {
            return Part::gap(Reason::Pending);
        }
        let start = hour.start.timestamp_millis();
        let own = serving.get(&start);
        let machines: Vec<&str> = if let Some(own) = own {
            own.machines.iter().map(String::as_str).collect()
        } else {
            // Nobody asked for the Route. That is known when the machine that had it was scraped: the next one that served it, and
            // the last one before too, as it can have moved in between. After the last request it is
            // where the Route is now.
            let next = serving.range(start..).next();
            let last = serving.range(..start).next_back();
            let last = last.filter(|_| next.is_some());
            let near = [next, last].into_iter().flatten();
            let near = near.filter_map(|(_, own)| own.machines.first());
            let now = query.routes[route].places.first();
            let now = now.filter(|_| next.is_none());
            near.chain(now).map(String::as_str).collect()
        };
        let at = looked.end.timestamp_millis();
        let of = |found: &ByMachine, machine: &str| {
            let own = found.get(machine).and_then(|own| own.get(&at));
            own.copied().unwrap_or(0.0).min(due)
        };
        let scraped = machines
            .iter()
            .map(|one| of(&self.machines.scraped, one))
            .reduce(f64::min)
            .unwrap_or(0.0);
        let began = machines.iter().map(|one| of(&self.machines.began, one));
        let began = began.fold(0.0, f64::max);
        let reasons = [
            (scraped < due, Reason::MissedScrapes),
            (began > 0.0, Reason::Reset),
            (own.is_some_and(|own| own.joined), Reason::Moved),
        ];
        let reasons = reasons.into_iter();
        let reasons: BTreeSet<_> = reasons
            .filter_map(|(found, reason)| found.then_some(reason))
            .collect();
        let count = |grown: &Grown| {
            let own = grown[route].get(&start);
            let own = machines.iter().filter_map(|one| own?.get(*one));
            // Without any the sum would be a negative zero.
            let sum = own.fold(0.0, |sum, one| sum + one);
            // What was counted is known, also when the machine was scraped only once.
            let known = scraped > 0.0 || sum > 0.0;
            Count::new(known.then_some(sum), reasons.clone())
        };
        Part {
            requests: count(&self.requests),
            failed: self
                .failed
                .as_ref()
                .map_or_else(|reason| gap(*reason), count),
            observed: (scraped - began).max(0.0),
            due,
        }
    }

    fn reply(&self, query: &Query) -> Reply {
        let hours = |window: Window| window.split(HOUR);
        let (current, previous) = (hours(query.current()), hours(query.previous()));
        let mut all = Totals {
            current: current.iter().map(|_| None).collect(),
            previous: previous.iter().map(|_| None).collect(),
        };
        let mut found = Vec::new();
        for (at, route) in query.routes.iter().enumerate() {
            let serving = serving(route, &self.requests[at]);
            let parts = |hours: &[Window]| {
                let parts = hours
                    .iter()
                    .map(|hour| self.part(query, at, &serving, *hour));
                parts.collect::<Vec<_>>()
            };
            let (now, before) = (parts(&current), parts(&previous));
            found.push(domain(route.id, query, &before, &now));
            // A machine that is never scraped is missing in both windows, so what the others have compares without it.
            let measured = now.iter().chain(&before).any(|part| part.observed > 0.0);
            add(&mut all.current, now, measured);
            add(&mut all.previous, before, measured);
        }
        let (before, now) = (known(all.previous), known(all.current));
        let order = |one: &DomainRequests| {
            let value = |both: &Compared| both.current.value.unwrap_or(-1.0);
            (value(&one.failed), value(&one.requests))
        };
        let names = query.routes.iter().map(|one| (one.id, &one.domain));
        let names: HashMap<_, _> = names.collect();
        let mut ranked: Vec<_> = found.into_iter().map(|one| (order(&one), one)).collect();
        ranked.sort_by(|((failed, requests), one), ((more_failed, more), other)| {
            let order = more_failed.total_cmp(failed);
            let order = order.then(more.total_cmp(requests));
            order.then_with(|| names[&one.id].cmp(names[&other.id]))
        });
        let more = ranked.len() > MAX_DOMAINS;
        ranked.truncate(MAX_DOMAINS);
        let domains = Domains {
            found: ranked.into_iter().map(|(_, one)| one).collect(),
            more,
            reasons: self.failed.as_ref().err().copied().into_iter().collect(),
        };
        let mut reply = Reply::build(query, self.machines.newest, domains, |group, window| {
            let both = [(&current, &now), (&previous, &before)].into_iter();
            let parts = both.flat_map(|(hours, parts)| hours.iter().zip(parts));
            let own =
                parts.filter(|(hour, _)| hour.start >= window.start && hour.end <= window.end);
            Count::total(
                &own.map(|(_, part)| of(part, group).clone())
                    .collect::<Vec<_>>(),
            )
        });
        for series in &mut reply.series {
            let share = |parts: &[Part]| {
                let sum = |of: fn(&Part) -> f64| parts.iter().map(of).sum::<f64>();
                sum(|part| part.observed) / sum(|part| part.due).max(1.0)
            };
            let (before, now) = (share(&before), share(&now));
            series.change = change((&series.previous, before), (&series.current, now));
        }
        reply
    }
}

fn gap(reason: Reason) -> Count {
    Count::new(None, BTreeSet::from([reason]))
}

fn of<'a>(part: &'a Part, group: &str) -> &'a Count {
    match group {
        TOTAL => &part.requests,
        _ => &part.failed,
    }
}

/// The change between two windows, each with the share of it that was observed.
fn change(previous: (&Count, f64), current: (&Count, f64)) -> Option<Change> {
    Change::between_shares(
        (previous.0.value?, previous.1),
        (current.0.value?, current.1),
    )
}

/// The Route `id`, from its hours in both windows. A window in which it was not there all the time is not completely observed.
fn domain(id: i64, query: &Query, previous: &[Part], current: &[Part]) -> DomainRequests {
    let share = |window: Window, parts: &[Part]| {
        let observed: f64 = parts.iter().map(|part| part.observed).sum();
        observed / minutes(whole_minutes(window))
    };
    let before = share(query.previous(), previous);
    let now = share(query.current(), current);
    let compared = |group: &str| {
        let total = |parts: &[Part]| {
            let counts = parts.iter().map(|part| of(part, group).clone());
            Count::total(&counts.collect::<Vec<_>>())
        };
        let (previous, current) = (total(previous), total(current));
        Compared {
            change: change((&previous, before), (&current, now)),
            current,
            previous,
        }
    };
    DomainRequests {
        id,
        requests: compared(TOTAL),
        failed: compared(FAILED),
    }
}

/// What all Routes had in each hour. `None` while none of them was there in it.
struct Totals {
    current: Vec<Option<Part>>,
    previous: Vec<Option<Part>>,
}

/// Adds the hours of a Route to those of the others. One that was not there yet had no requests, which is no gap.
fn add(all: &mut [Option<Part>], own: Vec<Part>, measured: bool) {
    for (all, mut own) in all.iter_mut().zip(own) {
        if own.requests.reasons.contains(&Reason::Absent) {
            continue;
        }
        if !measured {
            own.due = 0.0;
        }
        let Some(all) = all else {
            *all = Some(own);
            continue;
        };
        let add = |all: &mut Count, own: Count| {
            *all = Count::total(&[std::mem::replace(all, own.clone()), own]);
        };
        add(&mut all.requests, own.requests);
        add(&mut all.failed, own.failed);
        all.observed += own.observed;
        all.due += own.due;
    }
}

fn known(all: Vec<Option<Part>>) -> Vec<Part> {
    let all = all.into_iter();
    all.map(|part| part.unwrap_or_else(|| Part::gap(Reason::Absent)))
        .collect()
}
