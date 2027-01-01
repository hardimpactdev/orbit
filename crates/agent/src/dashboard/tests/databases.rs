//! The connections and slow queries of database servers, from what the agents measured. [`Fleet`] has what each agent shows of its
//! servers: a number for every minute in which one was measured, and counters that go on meanwhile.

use std::{collections::BTreeMap, ops::Range};

use orbit_proto::dashboard::databases::{
    self as wire, Database, DatabaseUse, MAX_SERVERS, Query, Server as Asked, ServerUse,
};

use super::{super::databases::answer, *};

const CONNECTIONS: &str = "orbit_database_connections";
const LIMIT: &str = "orbit_database_connections_max";
const SLOW: &str = "orbit_database_slow_queries_total";
const BEGAN: &str = "orbit_database_slow_queries_start_timestamp_seconds";
const START: &str = "2026-12-28T10:30:00Z";
const LONG_AGO: &str = "2026-10-01T00:00:00Z";

/// Makes a number of the samples of a counter and of the time at which it began.
type FromStart<'a> = &'a dyn Fn(&[(i64, f64)], f64) -> Option<f64>;

/// What the fixed queries about database servers find at `t`.
pub(super) fn evaluate(
    world: &World,
    expression: &str,
    t: i64,
) -> Option<Vec<(String, String, f64)>> {
    let form = |form: &'static str| parts(expression, form);
    let number = |text: &str| text.parse::<i64>().unwrap();
    let last = |samples: &[(i64, f64)], t, range| Some(within(samples, t, range).last()?.1);
    let least = |samples: &[(i64, f64)], t, range| {
        let own = within(samples, t, range).iter().map(|(_, value)| *value);
        own.reduce(f64::min)
    };
    let label = |series: &str, name: &str| {
        let all = series
            .split(['{', ',', '}'])
            .filter_map(|one| one.split_once('='));
        let mut own = all.filter(|(own, _)| *own == name);
        own.next().map_or(String::new(), |(_, value)| {
            value.trim_matches('"').to_owned()
        })
    };
    // Brings together by group what `of` finds in each series.
    let by = |group: &str, selector: &str, join: fn(f64, f64) -> f64, of: &Reading| {
        let mut all: BTreeMap<String, f64> = BTreeMap::new();
        for (series, samples) in world.select(selector) {
            if let Some(value) = of(samples) {
                let own: Vec<_> = group.split(", ").map(|name| label(series, name)).collect();
                let own = all.entry(own.join("\n"));
                own.and_modify(|sum| *sum = join(*sum, value))
                    .or_insert(value);
            }
        }
        let all = all.into_iter();
        all.map(|(own, value)| (group.to_owned(), own, value))
            .collect::<Vec<_>>()
    };
    let add = |a: f64, b: f64| a + b;
    // The share of each server at the moment `t`, as an instant selector finds it.
    let share = |used: &str, of: &str, t: i64| {
        let now = |selector: &str| by("server", selector, f64::max, &|s| last(s, t, 300_000));
        let limits: BTreeMap<_, _> = now(of).into_iter().map(|(_, id, n)| (id, n)).collect();
        let used = now(used).into_iter();
        used.filter_map(|(group, id, used)| Some((group, id.clone(), used / limits.get(&id)?)))
            .collect::<Vec<_>>()
    };
    if let Some(p) = form(
        "sum by (LABEL) (sum_over_time(SERIES[Nms])) / sum by (LABEL) (sum_over_time(SERIES[Nms]))",
    ) {
        let sum = |selector: &str| {
            by(&p[0], selector, add, &|samples| {
                let own = within(samples, t, number(&p[2]))
                    .iter()
                    .map(|(_, value)| *value);
                own.reduce(|a, b| a + b)
            })
        };
        let limits: BTreeMap<_, _> = sum(&p[4]).into_iter().map(|(_, id, n)| (id, n)).collect();
        let used = sum(&p[1]).into_iter();
        return Some(
            used.map(|(group, id, used)| (group, id.clone(), used / limits[&id]))
                .collect(),
        );
    }
    if let Some(p) = form("max by (server) (max_over_time((SERIES / SERIES)[Nms:Nms]))") {
        let (length, step) = (number(&p[2]), number(&p[3]));
        let mut most: BTreeMap<String, f64> = BTreeMap::new();
        for minute in (t - length).div_euclid(step) + 1..=t.div_euclid(step) {
            for (_, id, value) in share(&p[0], &p[1], minute * step) {
                let own = most.entry(id).or_default();
                *own = own.max(value);
            }
        }
        let most = most.into_iter();
        return Some(
            most.map(|(id, value)| ("server".into(), id, value))
                .collect(),
        );
    }
    if let Some(p) = form("max by (server) (SERIES / SERIES)") {
        return Some(share(&p[0], &p[1], t));
    }
    let count = |samples: &[(i64, f64)], range: &str| {
        let count = within(samples, t, number(range)).len();
        (count > 0).then_some(count as f64)
    };
    if let Some(p) = form("sum by (LABEL) (count_over_time(SERIES[Nms]))") {
        return Some(by(&p[0], &p[1], add, &|samples| count(samples, &p[2])));
    }
    if let Some(p) = form("max by (LABEL) (count_over_time(SERIES[Nms]))") {
        return Some(by(&p[0], &p[1], f64::max, &|samples| count(samples, &p[2])));
    }
    if let Some(p) = form("max by (LABEL) (last_over_time(SERIES[Nms]))") {
        return Some(by(&p[0], &p[1], f64::max, &|s| last(s, t, number(&p[2]))));
    }
    // Finds by server and database what `of` makes of the samples of a counter and of the time at which it began.
    let with_start = |p: &[String], start: &str, of: FromStart| {
        let starts = world.select(start);
        let labels = |series: &str| series.split_once('{').unwrap().1.to_owned();
        let length = number(&p[2]);
        let mut all: BTreeMap<String, f64> = BTreeMap::new();
        for (series, samples) in world.select(&p[1]) {
            let own = starts.iter().find(|(one, _)| labels(one) == labels(series));
            let Some(start) = own.and_then(|(_, samples)| last(samples, t, length)) else {
                continue;
            };
            if last(samples, t - length, 3_600_000).is_none()
                && let Some(value) = of(samples, start)
            {
                let own: Vec<_> = p[0].split(", ").map(|name| label(series, name)).collect();
                *all.entry(own.join("\n")).or_default() += value;
            }
        }
        let all = all.into_iter().filter(|(_, value)| *value > 0.0);
        all.map(|(own, value)| (p[0].clone(), own, value))
            .collect::<Vec<_>>()
    };
    let long_ago = |start: f64, before: &str| start < t as f64 / 1000.0 - number(before) as f64;
    if let Some(p) = form(
        "sum by (LABEL) (last_over_time(SERIES[Nms]) - last_over_time(SERIES[3600000ms] offset Nms)) != 0",
    ) {
        let length = number(&p[2]);
        let mut found = by(&p[0], &p[1], add, &|samples| {
            Some(last(samples, t, length)? - last(samples, t - length, 3_600_000)?)
        });
        found.retain(|(.., new)| *new != 0.0);
        return Some(found);
    }
    if let Some(p) = form(
        "sum by (LABEL) (last_over_time(SERIES[Nms]) - min_over_time(SERIES[Nms]) * (last_over_time(SERIES[Nms]) < bool (time() - N)) unless last_over_time(SERIES[3600000ms] offset Nms)) > 0",
    ) {
        return Some(with_start(&p, &p[5], &|samples, start| {
            let length = number(&p[2]);
            let first = least(samples, t, length)?;
            let base = if long_ago(start, &p[7]) { first } else { 0.0 };
            Some(last(samples, t, length)? - base)
        }));
    }
    if let Some(p) = form(
        "count by (LABEL) (min_over_time(SERIES[Nms]) > 0 and last_over_time(SERIES[Nms]) < (time() - N) unless last_over_time(SERIES[3600000ms] offset Nms))",
    ) {
        return Some(with_start(&p, &p[3], &|samples, start| {
            let first = least(samples, t, number(&p[2]))?;
            (first > 0.0 && long_ago(start, &p[5])).then_some(1.0)
        }));
    }
    if let Some(p) = form(
        "count by (LABEL) (last_over_time(SERIES[Nms]) unless last_over_time(SERIES[3600000ms] offset Nms))",
    ) {
        let length = number(&p[2]);
        return Some(by(&p[0], &p[1], add, &|samples| {
            last(samples, t, length)?;
            last(samples, t - length, 3_600_000)
                .is_none()
                .then_some(1.0)
        }));
    }
    let p = form("min by (LABEL) (min_over_time(SERIES[Nms]))")?;
    Some(by(&p[0], &p[1], f64::min, &|s| least(s, t, number(&p[2]))))
}

/// A server as its agent shows it.
struct Shown {
    id: i64,
    machine: &'static str,
    there: Range<i64>,
    limit: f64,
    /// The connections at a time.
    used: Box<dyn Fn(i64) -> f64 + Send>,
    /// When it was not measured.
    unmeasured: Vec<Range<i64>>,
    /// Since when it tells its slow queries.
    tells: Option<i64>,
    /// The databases that it tells them by, and since when it does.
    databases: Vec<(i64, i64)>,
    /// When it did not say in which database they were.
    unplaced: Option<Range<i64>>,
    /// When how many queries were slow in a database, or in one that the Hub does not have.
    slow: Vec<(i64, Option<i64>, u64)>,
    /// When the agent lost its counts.
    lost: Option<i64>,
}

impl Shown {
    fn new(
        id: i64,
        machine: &'static str,
        limit: f64,
        used: impl Fn(i64) -> f64 + Send + 'static,
    ) -> Self {
        Self {
            id,
            machine,
            there: at(LONG_AGO)..i64::MAX,
            limit,
            used: Box::new(used),
            unmeasured: Vec::new(),
            tells: Some(at(LONG_AGO)),
            databases: Vec::new(),
            unplaced: None,
            slow: Vec::new(),
            lost: None,
        }
    }

    fn with(mut self, databases: impl IntoIterator<Item = i64>) -> Self {
        self.databases
            .extend(databases.into_iter().map(|id| (id, at(LONG_AGO))));
        self
    }

    fn slow(mut self, time: &str, database: Option<i64>, count: u64) -> Self {
        self.slow.push((at(time), database, count));
        self
    }

    fn unmeasured(mut self, from: &str, to: &str) -> Self {
        self.unmeasured.push(at(from)..at(to));
        self
    }
}

#[derive(Default)]
struct Fleet {
    servers: Vec<Shown>,
    machines: BTreeSet<&'static str>,
    /// When the exporter of a machine was not scraped.
    down: Vec<(&'static str, Range<i64>)>,
}

impl Fleet {
    fn with(mut self, server: Shown) -> Self {
        self.machines.insert(server.machine);
        self.servers.push(server);
        self
    }

    fn down(mut self, machine: &'static str, from: &str, to: &str) -> Self {
        self.down.push((machine, at(from)..at(to)));
        self
    }

    /// What Prometheus has of it since `start`.
    fn world(&self, start: &str) -> World {
        let mut world = World::default();
        let times = |machine: &str| -> Vec<i64> {
            let all = (at(start) + 17..at(NOW) + 120).step_by(60);
            all.filter(|t| {
                let mut down = self.down.iter();
                !down.any(|(name, down)| *name == machine && down.contains(t))
            })
            .collect()
        };
        let mut add = |name: &str, machine: &str, labels: &str, samples: Vec<(i64, f64)>| {
            let of =
                format!("job=\"node_exporter\",instance=\"{machine}:9100\",node=\"{machine}\"");
            world
                .series
                .push((format!("{name}{{{of}{labels}}}"), samples));
        };
        for machine in &self.machines {
            let samples = times(machine).into_iter().map(|t| (t, 1.0));
            add("node_exporter_build_info", machine, "", samples.collect());
        }
        for server in &self.servers {
            let times: Vec<_> = times(server.machine)
                .into_iter()
                .filter(|t| {
                    server.there.contains(t) && !server.unmeasured.iter().any(|r| r.contains(t))
                })
                .collect();
            let of = |value: &dyn Fn(i64) -> f64| times.iter().map(|&t| (t, value(t))).collect();
            let own = format!(",server=\"{}\"", server.id);
            add(CONNECTIONS, server.machine, &own, of(&server.used));
            add(LIMIT, server.machine, &own, of(&|_| server.limit));
            let Some(tells) = server.tells else { continue };
            let named = server
                .databases
                .iter()
                .map(|(id, since)| (Some(*id), *since));
            for (database, since) in named.chain([(None, tells)]) {
                let own = match database {
                    None => own.clone(),
                    Some(id) => format!("{own},database=\"{id}\""),
                };
                let mut new: Vec<_> = server.slow.iter().filter(|one| one.1 == database).collect();
                new.sort_unstable();
                let mut sums = vec![0];
                sums.extend(new.iter().scan(0, |sum, one| {
                    *sum += one.2;
                    Some(*sum)
                }));
                // The first look finds what was slow before, which is not new.
                let total = |t: i64| {
                    let from = server.lost.filter(|lost| t >= *lost).unwrap_or(since);
                    let first = new.partition_point(|one| one.0 < from);
                    (sums[new.partition_point(|one| one.0 <= t).max(first)] - sums[first]) as f64
                };
                let shown = |t: &i64| {
                    let hidden = server.unplaced.iter().any(|when| when.contains(t));
                    *t >= since.max(tells) && !(hidden && database.is_some())
                };
                let times: Vec<_> = times.iter().copied().filter(shown).collect();
                let samples = times.iter().map(|&t| (t, total(t)));
                add(SLOW, server.machine, &own, samples.collect());
                let began = |t: i64| server.lost.filter(|lost| t >= *lost).unwrap_or(since);
                let samples = times.iter().map(|&t| (t, began(t) as f64));
                add(BEGAN, server.machine, &own, samples.collect());
            }
        }
        world
    }

    /// Every server of it with these `databases`, all from long ago.
    fn ask(&self, period: Period, databases: &[(i64, i64)]) -> Query {
        Query {
            servers: self
                .servers
                .iter()
                .map(|one| Asked {
                    id: one.id,
                    node: one.machine.into(),
                    since: DateTime::UNIX_EPOCH,
                })
                .collect(),
            databases: databases
                .iter()
                .map(|(id, server)| Database {
                    id: *id,
                    server: *server,
                    since: DateTime::UNIX_EPOCH,
                })
                .collect(),
            end: NOW.parse().unwrap(),
            period,
        }
    }
}

async fn asked(source: &Source, query: &Query) -> wire::Reply {
    let reply = answer(&source.url, query, PATIENCE).await;
    assert_eq!(reply.fault(query), None, "{reply:?}");
    reply
}

fn server(reply: &wire::Reply, id: i64) -> &ServerUse {
    let found = reply.servers.found.iter().find(|one| one.id == id);
    found.unwrap()
}

fn database(reply: &wire::Reply, id: i64) -> &DatabaseUse {
    let found = reply.databases.found.iter().find(|one| one.id == id);
    found.unwrap()
}

fn reasons(count: &Count) -> Vec<Reason> {
    count.reasons.iter().copied().collect()
}

/// The previous and the current value.
fn values(both: &Compared) -> [Option<f64>; 2] {
    [both.previous.value, both.current.value]
}

fn whole(value: f64) -> (Option<f64>, Coverage, Vec<Reason>) {
    (Some(value), Coverage::Complete, Vec::new())
}

fn time(text: &str) -> DateTime<Utc> {
    text.parse().unwrap()
}

/// A PostgreSQL server that is busy for eight minutes, and a Valkey server.
fn two() -> Fleet {
    let busy = at("2026-12-30T02:12:00Z")..at("2026-12-30T02:20:00Z");
    let used = move |t: i64| match t {
        t if t == at("2026-12-30T02:16:17Z") => 93.0,
        t if busy.contains(&t) => 80.0,
        t if t < at("2026-12-29T11:00:00Z") => 20.0,
        _ => 30.0,
    };
    let main = Shown::new(3, "database-1", 100.0, used)
        .with([12, 15, 16])
        .slow("2026-12-29T09:10:30Z", Some(12), 1)
        .slow("2026-12-29T14:10:30Z", Some(12), 1)
        .slow("2026-12-30T02:15:30Z", Some(12), 2)
        .slow("2026-12-30T02:15:30Z", Some(15), 1)
        // One that was deleted since, and one that Orbit never had.
        .slow("2026-12-30T05:15:30Z", Some(16), 4)
        .slow("2026-12-30T10:30:30Z", None, 1);
    let cache =
        Shown::new(4, "database-2", 10_000.0, |_| 50.0).slow("2026-12-29T20:00:30Z", None, 2);
    Fleet::default().with(main).with(cache)
}

const TWO: [(i64, i64); 3] = [(12, 3), (15, 3), (13, 4)];

/// The share of each server over time with its highest minute, and the slow queries of all, of each server and by database.
async fn shares_and_sums(backend: Backend) {
    let fleet = two();
    let source = backend.store(fleet.world(START)).await;
    let reply = asked(&source, &fleet.ask(Period::Day, &TWO)).await;
    assert_eq!(reply.newest_scrape, Some(time("2026-12-30T10:41:17Z")));
    let order: Vec<_> = reply.servers.found.iter().map(|one| one.id).collect();
    assert_eq!((order, reply.servers.more), (vec![3, 4], false));

    let main = server(&reply, 3);
    assert_eq!(
        bucket(&main.connections, "2026-12-29T12:00:00Z"),
        whole(0.3)
    );
    let busy = bucket(&main.connections, "2026-12-30T02:00:00Z");
    let mean = (52.0 * 30.0 + 7.0 * 80.0 + 93.0) / 6000.0;
    assert!(
        near(busy.0, mean) && busy.1 == Coverage::Complete,
        "{busy:?}"
    );
    assert_eq!(main.limit, Some(100.0));
    let highest = main.highest.unwrap();
    // The first whole minute after the scrape that had it.
    assert_eq!(
        (highest.value, highest.at),
        (0.93, time("2026-12-30T02:17:00Z"))
    );
    assert_eq!(main.connections.previous.value, Some(0.2));
    let change = main.connections.change.unwrap();
    assert!(near(
        Some(change.difference),
        main.connections.current.value.unwrap() - 0.2
    ));
    assert_eq!(server(&reply, 4).connections.current.value, Some(0.005));
    assert_eq!(server(&reply, 4).limit, Some(10_000.0));

    let [total] = &reply.series[..] else {
        panic!("{:?}", reply.series)
    };
    assert_eq!(
        (total.metric, &*total.group),
        (Metric::SlowQueries, "total")
    );
    assert_eq!(
        [total.previous.value, total.current.value],
        [Some(1.0), Some(11.0)]
    );
    assert_eq!(total.current.coverage, Coverage::Complete);
    assert_eq!(total.change.unwrap().ratio, Some(10.0));
    assert_eq!(bucket(total, "2026-12-30T02:00:00Z"), whole(3.0));
    assert_eq!(bucket(total, "2026-12-30T03:00:00Z"), whole(0.0));
    assert_eq!(bucket(total, "2026-12-30T10:00:00Z"), whole(1.0));
    assert_eq!(total.earlier[22].value, Some(1.0));
    assert_eq!(values(&main.slow_queries), [Some(1.0), Some(9.0)]);
    assert_eq!(
        values(&server(&reply, 4).slow_queries),
        [Some(0.0), Some(2.0)]
    );

    // Those with most first, and then the one whose server does not tell it.
    let order: Vec<_> = reply.databases.found.iter().map(|one| one.id).collect();
    assert_eq!(order, [12, 15, 13]);
    assert_eq!(
        values(&database(&reply, 12).slow_queries),
        [Some(1.0), Some(3.0)]
    );
    assert_eq!(
        values(&database(&reply, 15).slow_queries),
        [Some(0.0), Some(1.0)]
    );
    let cache = &database(&reply, 13).slow_queries;
    assert_eq!((values(cache), cache.change), ([None, None], None));
    assert_eq!(reasons(&cache.current), [Reason::NotTold]);
    assert!(reply.servers.reasons.is_empty() && reply.databases.reasons.is_empty());
}

/// A server that was stopped, full or slow, and a machine that was not scraped: what was measured stays and says what it misses. Queries
/// that were slow meanwhile count as soon as the server is measured again.
async fn gaps(backend: Backend) {
    let steady = |id, machine| Shown::new(id, machine, 100.0, |_| 40.0);
    let fleet = Fleet::default()
        .with(
            steady(1, "stopped")
                .with([11])
                .unmeasured("2026-12-29T14:10:00Z", "2026-12-29T14:30:00Z")
                .slow("2026-12-29T14:20:30Z", Some(11), 2)
                // Three minutes are no gap, and two hours are.
                .unmeasured("2026-12-29T18:10:00Z", "2026-12-29T18:13:00Z")
                .unmeasured("2026-12-30T04:00:00Z", "2026-12-30T06:00:00Z"),
        )
        .with(
            steady(2, "unscraped")
                .with([21])
                .slow("2026-12-29T14:59:30Z", Some(21), 1)
                .slow("2026-12-29T15:04:30Z", Some(21), 3),
        )
        // Around the turn of an hour, as when the Hub gets a release.
        .down("unscraped", "2026-12-29T14:50:00Z", "2026-12-29T15:10:00Z");
    let source = backend.store(fleet.world(START)).await;
    let reply = asked(&source, &fleet.ask(Period::Day, &[(11, 1), (21, 2)])).await;
    let (stopped, unscraped) = (server(&reply, 1), server(&reply, 2));
    let (absent, missed) = (vec![Reason::Absent], vec![Reason::MissedScrapes]);
    let part = |value, why: &Vec<Reason>| (Some(value), Coverage::Incomplete, why.clone());
    let none = |why: &Vec<Reason>| (None, Coverage::Gap, why.clone());
    for (start, expected) in [
        ("2026-12-29T14:00:00Z", part(0.4, &absent)),
        ("2026-12-29T18:00:00Z", whole(0.4)),
        ("2026-12-30T04:00:00Z", none(&absent)),
        ("2026-12-30T06:00:00Z", whole(0.4)),
    ] {
        assert_eq!(bucket(&stopped.connections, start), expected, "{start}");
    }
    for start in ["2026-12-29T14:00:00Z", "2026-12-29T15:00:00Z"] {
        assert_eq!(
            bucket(&unscraped.connections, start),
            part(0.4, &missed),
            "{start}"
        );
    }
    let total = &reply.series[0];
    assert_eq!(
        bucket(total, "2026-12-29T14:00:00Z"),
        part(2.0, &vec![Reason::MissedScrapes, Reason::Absent])
    );
    // All four of the other server are in the hour in which it was seen again.
    assert_eq!(bucket(total, "2026-12-29T15:00:00Z"), part(4.0, &missed));
    assert_eq!(bucket(total, "2026-12-30T05:00:00Z"), part(0.0, &absent));
    assert_eq!(total.current.value, Some(6.0));
    assert_eq!(database(&reply, 11).slow_queries.current.value, Some(2.0));
    // After two hours nobody knows when the two that the counter has were.
    assert_eq!(
        reasons(&database(&reply, 11).slow_queries.current),
        [Reason::Absent, Reason::UnknownStart]
    );
    assert_eq!(database(&reply, 21).slow_queries.current.value, Some(4.0));
    assert_eq!(stopped.slow_queries.current.coverage, Coverage::Incomplete);
    // Three of the 24 hours are not complete, which is too many to compare. Two are of the other.
    assert_eq!(
        (stopped.connections.change, stopped.slow_queries.change),
        (None, None)
    );
    assert_eq!(reply.newest_scrape, Some(time("2026-12-30T10:41:17Z")));
}

/// A PostgreSQL server without `pg_stat_statements` tells its connections alone. Until a person restarted it with that, its slow queries
/// are not told, and never zero. The agent of a machine can also be older than all of this.
async fn untold(backend: Backend) {
    let steady = |id, machine| Shown::new(id, machine, 100.0, |_| 10.0);
    let fleet = Fleet::default()
        .with(Shown {
            tells: None,
            ..steady(1, "database-1")
        })
        .with(Shown {
            tells: Some(at("2026-12-30T08:30:00Z")),
            ..steady(2, "database-1")
                .with([22])
                .slow("2026-12-30T09:10:30Z", Some(22), 1)
        })
        .with(Shown {
            there: i64::MAX - 1..i64::MAX,
            ..steady(3, "older")
        });
    let source = backend.store(fleet.world(START)).await;
    let all = fleet.ask(Period::Day, &[(11, 1), (22, 2), (33, 3)]);
    let reply = asked(&source, &all).await;
    let without = server(&reply, 1);
    assert_eq!(without.connections.current.coverage, Coverage::Complete);
    assert_eq!(values(&without.slow_queries), [None, None]);
    for count in [
        &without.slow_queries.current,
        &database(&reply, 11).slow_queries.current,
    ] {
        assert_eq!((count.value, reasons(count)), (None, vec![Reason::NotTold]));
    }
    let later = &server(&reply, 2).slow_queries;
    assert_eq!(values(later), [None, Some(1.0)]);
    assert_eq!(reasons(&later.current), [Reason::NotTold]);
    assert_eq!(
        values(&database(&reply, 22).slow_queries),
        [None, Some(1.0)]
    );
    let older = server(&reply, 3);
    for count in [
        &older.connections.current,
        &older.slow_queries.current,
        &database(&reply, 33).slow_queries.current,
    ] {
        assert_eq!((count.value, reasons(count)), (None, vec![Reason::Absent]));
    }
    assert_eq!((older.highest, older.limit), (None, None));
    // What is not known comes last.
    let order = |ids: &[i64]| ids.to_vec();
    assert_eq!(
        reply
            .servers
            .found
            .iter()
            .map(|one| one.id)
            .collect::<Vec<_>>(),
        order(&[1, 2, 3])
    );
    assert_eq!(
        reply
            .databases
            .found
            .iter()
            .map(|one| one.id)
            .collect::<Vec<_>>(),
        order(&[22, 11, 33])
    );
    // Alone, a server that tells nothing leaves no zero in the sum either.
    let alone = Query {
        servers: vec![all.servers[0].clone()],
        databases: Vec::new(),
        ..all
    };
    let reply = asked(&source, &alone).await;
    assert_eq!(reply.series[0].current.value, None);
    assert_eq!(reasons(&reply.series[0].current), [Reason::NotTold]);
}

/// A server and a database that came within the window have all from then on, and nothing is missing of the time before in the sums.
async fn young(backend: Backend) {
    let came = "2026-12-30T07:20:00Z";
    let old = Shown::new(1, "database-1", 100.0, |_| 10.0)
        .with([11])
        .slow("2026-12-30T08:10:30Z", Some(12), 2)
        .slow("2026-12-30T08:10:30Z", Some(11), 1);
    let old = Shown {
        databases: vec![(11, at(LONG_AGO)), (12, at(came))],
        ..old
    };
    let new = Shown {
        there: at(came)..i64::MAX,
        tells: Some(at(came)),
        databases: vec![(21, at(came))],
        ..Shown::new(2, "database-1", 100.0, |_| 60.0).slow("2026-12-30T09:10:30Z", Some(21), 1)
    };
    let fleet = Fleet::default().with(old).with(new);
    let source = backend.store(fleet.world(START)).await;
    let mut query = fleet.ask(Period::Day, &[(11, 1), (12, 1), (21, 2), (22, 2)]);
    query.servers[1].since = time(came);
    for database in &mut query.databases[1..3] {
        database.since = time(came);
    }
    // The Hub has just added it, and the agent did not hear of it yet.
    query.databases[3].since = time("2026-12-30T10:40:00Z");
    let reply = asked(&source, &query).await;
    let total = &reply.series[0];
    assert_eq!(
        (total.current.value, total.current.coverage),
        (Some(4.0), Coverage::Complete)
    );
    assert_eq!(total.change.unwrap().difference, 4.0);
    let new = server(&reply, 2);
    assert_eq!(bucket(&new.connections, "2026-12-30T07:00:00Z"), whole(0.6));
    assert_eq!(new.connections.current.value, Some(0.6));
    assert_eq!(reasons(&new.connections.current), [Reason::Absent]);
    for (id, count) in [(12, 2.0), (21, 1.0)] {
        let own = &database(&reply, id).slow_queries;
        assert_eq!(values(own), [None, Some(count)], "{id}");
        assert_eq!(reasons(&own.current), [Reason::Absent], "{id}");
    }
    let waits = &database(&reply, 22).slow_queries.current;
    assert_eq!(
        (waits.value, reasons(waits)),
        (
            None,
            vec![Reason::Pending, Reason::Absent]
                .into_iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect()
        )
    );
}

/// An agent that lost its counts begins again, and after a long outage a counter is first seen with a balance. Neither is taken for new.
async fn lost_counts(backend: Backend) {
    let long = ("2026-12-30T00:30:00Z", "2026-12-30T03:30:00Z");
    let steady = |id| Shown::new(id, "database-1", 100.0, |_| 10.0);
    let fleet = Fleet::default()
        .with(Shown {
            lost: Some(at("2026-12-29T20:00:30Z")),
            ..steady(1)
                .with([11])
                .slow("2026-12-29T09:10:30Z", Some(11), 5)
                .slow("2026-12-29T20:30:30Z", Some(11), 1)
                .slow("2026-12-29T21:10:30Z", Some(11), 2)
        })
        .with(
            steady(2)
                .with([21])
                .slow("2026-12-29T12:10:30Z", Some(21), 3)
                .slow("2026-12-30T02:10:30Z", Some(21), 2)
                .slow("2026-12-30T03:40:30Z", Some(21), 1)
                .unmeasured(long.0, long.1),
        );
    let source = backend.store(fleet.world(START)).await;
    let reply = asked(&source, &fleet.ask(Period::Day, &[(11, 1), (21, 2)])).await;
    let one = &database(&reply, 11).slow_queries;
    assert_eq!(values(one), [Some(5.0), Some(2.0)]);
    assert_eq!(reasons(&one.current), [Reason::Reset]);
    let other = &database(&reply, 21).slow_queries;
    assert_eq!(other.current.value, Some(4.0));
    assert_eq!(
        reasons(&other.current),
        [Reason::Absent, Reason::UnknownStart]
    );
}

/// A database that came, had a slow query and was no longer scraped between two full hours, on a server that was there all along: what
/// was seen counts once, and the hour says that it is not all.
async fn between_hours(backend: Backend) {
    let came = "2026-12-30T08:10:05Z";
    let old = Shown::new(1, "database-1", 100.0, |_| 10.0)
        .with([11])
        .slow("2026-12-30T08:20:30Z", Some(12), 1);
    let old = Shown {
        databases: vec![(11, at(LONG_AGO)), (12, at(came))],
        ..old
    };
    let fleet = Fleet::default().with(old).down(
        "database-1",
        "2026-12-30T08:45:00Z",
        "2026-12-30T10:45:00Z",
    );
    let source = backend.store(fleet.world(START)).await;
    let mut query = fleet.ask(Period::Day, &[(11, 1), (12, 1)]);
    query.databases[1].since = time(came);
    query.end = time("2026-12-30T09:10:00Z");
    let reply = asked(&source, &query).await;
    let counts = [
        &database(&reply, 12).slow_queries.current,
        &server(&reply, 1).slow_queries.current,
        &reply.series[0].current,
    ];
    for count in counts {
        assert_eq!(
            (count.value, count.coverage),
            (Some(1.0), Coverage::Incomplete),
            "{count:?}"
        );
        assert!(count.reasons.contains(&Reason::MissedScrapes), "{count:?}");
    }
    let hour = bucket(&reply.series[0], "2026-12-30T08:00:00Z");
    assert_eq!(
        hour,
        (Some(1.0), Coverage::Incomplete, vec![Reason::MissedScrapes])
    );
    assert_eq!(bucket(&reply.series[0], "2026-12-30T09:00:00Z").0, None);
    assert_eq!(database(&reply, 11).slow_queries.current.value, Some(0.0));
}

#[tokio::test]
async fn a_slow_query_seen_between_two_hours_is_kept() {
    between_hours(Backend::StandIn).await;
}

/// MySQL does not say where a prepared statement ran. The server has it, and from then on no database has a number, which is not zero.
/// A day later they have their counters again, of which nobody knows when they grew.
async fn unplaced(backend: Backend) {
    let hidden = at("2026-12-29T14:30:00Z")..at("2026-12-30T07:30:00Z");
    let fleet = Fleet::default().with(Shown {
        unplaced: Some(hidden),
        ..Shown::new(1, "database-1", 100.0, |_| 10.0)
            .with([11])
            .slow("2026-12-29T12:10:30Z", Some(11), 2)
            .slow("2026-12-29T14:29:30Z", None, 1)
            // The agent counts those of the database for the server meanwhile.
            .slow("2026-12-29T20:10:30Z", None, 4)
            .slow("2026-12-30T07:40:30Z", Some(11), 1)
            .slow("2026-12-30T09:10:30Z", Some(11), 1)
    });
    let source = backend.store(fleet.world(START)).await;
    let reply = asked(&source, &fleet.ask(Period::Day, &[(11, 1)])).await;
    let all = &server(&reply, 1).slow_queries.current;
    assert_eq!(all.value, Some(9.0), "{all:?}");
    let own = &database(&reply, 11).slow_queries;
    assert_eq!(own.current.value, Some(4.0));
    assert_eq!(
        reasons(&own.current),
        [Reason::UnknownStart, Reason::NotTold]
    );
    assert_eq!(own.previous.coverage, Coverage::Complete);
}

#[tokio::test]
async fn a_server_that_does_not_say_where_a_slow_query_was_has_no_zero_for_its_databases() {
    unplaced(Backend::StandIn).await;
}

/// A server that took the place of a deleted one, on another machine, has none of its numbers.
async fn replaced(backend: Backend) {
    let came = "2026-12-30T07:20:00Z";
    let former = Shown {
        there: at(LONG_AGO)..at("2026-12-30T07:10:00Z"),
        ..Shown::new(3, "database-1", 100.0, |_| 99.0)
            .with([12])
            .slow("2026-12-30T05:10:30Z", Some(12), 7)
    };
    let new = Shown {
        there: at(came)..i64::MAX,
        tells: Some(at(came)),
        databases: vec![(13, at(came))],
        ..Shown::new(4, "database-2", 50.0, |_| 10.0).slow("2026-12-30T09:10:30Z", Some(13), 1)
    };
    let fleet = Fleet::default().with(former).with(new);
    let source = backend.store(fleet.world(START)).await;
    let mut query = fleet.ask(Period::Day, &[(13, 4)]);
    query.servers.remove(0);
    query.servers[0].since = time(came);
    query.databases[0].since = time(came);
    let reply = asked(&source, &query).await;
    let own = server(&reply, 4);
    assert_eq!(own.connections.current.value, Some(0.2));
    assert_eq!((own.highest.unwrap().value, own.limit), (0.2, Some(50.0)));
    assert_eq!(values(&own.slow_queries), [None, Some(1.0)]);
    assert_eq!(reply.series[0].current.value, Some(1.0));
    assert_eq!(
        values(&database(&reply, 13).slow_queries),
        [None, Some(1.0)]
    );
}

#[tokio::test]
async fn a_server_in_the_place_of_another_has_its_own_numbers() {
    replaced(Backend::StandIn).await;
}

#[tokio::test]
async fn database_servers_show_their_share_and_their_slow_queries() {
    shares_and_sums(Backend::StandIn).await;
}

#[tokio::test]
async fn what_was_not_measured_of_a_database_server_is_no_zero() {
    gaps(Backend::StandIn).await;
}

#[tokio::test]
async fn a_database_server_that_does_not_tell_its_slow_queries_says_so() {
    untold(Backend::StandIn).await;
}

#[tokio::test]
async fn a_young_database_counts_from_its_beginning() {
    young(Backend::StandIn).await;
}

#[tokio::test]
async fn slow_queries_from_an_unknown_time_are_not_new() {
    lost_counts(Backend::StandIn).await;
}

/// The scenarios find the same in the Prometheus in `ORBIT_TEST_PROMETHEUS`.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn database_servers_are_the_same_from_a_real_prometheus() {
    let real = Backend::Prometheus;
    futures::join!(
        shares_and_sums(real),
        gaps(real),
        untold(real),
        young(real),
        lost_counts(real),
        between_hours(real),
        unplaced(real),
        replaced(real)
    );
}

/// Each query that fails takes only its own numbers with it.
#[tokio::test]
async fn one_query_about_databases_that_fails_takes_only_its_own_numbers() {
    let fleet = two();
    let (inner, _) = stand_in(fleet.world(START)).await;
    let unread = BTreeSet::from([Reason::Unavailable]);
    // What fails, and whether the shares, the highest ones, the limits and the slow queries are left.
    for (fails, known) in [
        ("sum_over_time", [false, true, true, true]),
        ("max_over_time", [true, false, true, true]),
        ("max by (server) (last_over_time", [true, true, false, true]),
        ("sum by (server, database)", [true, true, true, false]),
    ] {
        let client = hardened_client(PATIENCE, PATIENCE).build().unwrap();
        let inner = inner.clone();
        let partly = get(async move |uri: axum::http::Uri, Params(p): Parameters| {
            if p.get("query").is_some_and(|query| query.contains(fails)) {
                return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
            }
            let answer = client.get(format!("{inner}{uri}")).send().await.unwrap();
            (StatusCode::OK, answer.bytes().await.unwrap().to_vec())
        });
        let source = Source {
            url: serve(Router::new().fallback(partly)).await,
            _server: None,
        };
        let reply = asked(&source, &fleet.ask(Period::Day, &TWO)).await;
        let main = server(&reply, 3);
        let slow = database(&reply, 12).slow_queries.current.value;
        let found = [
            main.connections.current.value.is_some(),
            main.highest.is_some(),
            main.limit.is_some(),
            slow.is_some(),
        ];
        assert_eq!(found, known, "{fails}");
        assert_eq!(reply.series[0].current.value.is_some(), known[3], "{fails}");
        let servers = known[..3].contains(&false);
        assert_eq!(reply.servers.reasons == unread, servers, "{fails}");
        assert_eq!(reply.databases.reasons == unread, !known[3], "{fails}");
        assert_eq!(
            (reply.servers.found.len(), reply.databases.found.len()),
            (2, 3)
        );
    }
}

/// However Prometheus fails, and however much is asked, the answer has every bucket and says why there is nothing in it.
#[tokio::test]
async fn a_failing_prometheus_leaves_the_database_servers_as_gaps() {
    let gone = Source {
        url: "http://127.0.0.1:1".into(),
        _server: None,
    };
    let fleet = two();
    let reply = asked(&gone, &fleet.ask(Period::Week, &TWO)).await;
    assert_eq!(reply.series[0].buckets.len(), 56);
    assert!(reply.counts().all(|one| one.value.is_none()));
    assert_eq!(reply.servers.reasons, BTreeSet::from([Reason::Unavailable]));
    let mut many = fleet.ask(Period::Day, &TWO);
    let one = many.servers[0].clone();
    many.servers = (0..=MAX_SERVERS as i64)
        .map(|id| Asked { id, ..one.clone() })
        .collect();
    let reply = asked(&gone, &many).await;
    assert_eq!(reply.databases.reasons, BTreeSet::from([Reason::TooLarge]));
    many.servers.clear();
    many.databases.clear();
    let reply = asked(&gone, &many).await;
    assert_eq!((reply.series.len(), reply.counts().count()), (0, 0));
}

/// At most fifty databases are listed, and the sum has all. However many there are, the node asks as often, and only about the servers
/// of the question.
#[tokio::test]
async fn fifty_of_51_databases_are_listed_and_all_are_counted() {
    let mut main = Shown::new(1, "database-1", 100.0, |_| 10.0).with(1..=51);
    for id in 1..=51 {
        main = main.slow("2026-12-30T08:10:30Z", Some(id), id as u64);
    }
    let other = Shown::new(2, "elsewhere", 100.0, |_| 99.0).with([99]).slow(
        "2026-12-30T08:10:30Z",
        Some(99),
        500,
    );
    let fleet = Fleet::default().with(main).with(other);
    let (url, queries) = stand_in(fleet.world(START)).await;
    let source = Source { url, _server: None };
    let databases: Vec<_> = (1..=51).map(|id| (id, 1)).collect();
    let mut query = fleet.ask(Period::Day, &databases);
    query.servers.truncate(1);
    let reply = asked(&source, &query).await;
    let order: Vec<_> = reply.databases.found.iter().map(|one| one.id).collect();
    assert_eq!((order.len(), reply.databases.more), (50, true));
    assert_eq!(order, (2..=51).rev().collect::<Vec<_>>());
    assert_eq!(reply.series[0].current.value, Some(1326.0));
    let many = std::mem::take(&mut *queries.lock().unwrap()).len();
    query.databases.truncate(1);
    asked(&source, &query).await;
    let queries = queries.lock().unwrap();
    assert_eq!(queries.len(), many);
    for query in queries.iter() {
        assert!(
            !query.contains("elsewhere") && !query.contains("server=~"),
            "{query}"
        );
    }
}

/// A month of ten servers and 130 databases on a real Prometheus: every slow query is found once in every period, in less than four
/// seconds.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn a_month_of_ten_database_servers_is_read_in_time_from_a_real_prometheus() {
    let start = "2026-10-31T22:00:00Z";
    // The same numbers in every run.
    let mut seed = 7_u64;
    let mut dice = move |sides: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % sides
    };
    let (mut fleet, mut databases, mut sent) = (Fleet::default(), Vec::new(), Vec::new());
    for id in 1..=10_i64 {
        let used = move |t: i64| 10.0 + ((t / 60 + id * 37) % 50) as f64;
        let machine = ["database-1", "database-2", "database-3"][id as usize % 3];
        let own: Vec<_> = (0..13).map(|at| id * 100 + at).collect();
        databases.extend(own.iter().map(|one| (*one, id)));
        let mut server = Shown::new(id, machine, 100.0, used).with(own.clone());
        for minute in (at(start)..at(NOW) - 120).step_by(1800) {
            let (database, count) = (own[dice(13) as usize], 1 + dice(3));
            server.slow.push((minute + 10, Some(database), count));
            sent.push((minute + 10, id, count));
        }
        fleet = fleet.with(server);
    }
    let source = Backend::Prometheus.store(fleet.world(start)).await;
    for period in [Period::Month, Period::Week, Period::Day] {
        let query = fleet.ask(period, &databases);
        let began = std::time::Instant::now();
        let reply = answer(&source.url, &query, orbit_proto::dashboard::BUDGET).await;
        let took = began.elapsed();
        println!("{period:?}: {took:?}");
        assert_eq!(reply.fault(&query), None);
        assert!(took < Duration::from_secs(4), "{period:?} took {took:?}");
        let window = query.current();
        let own = |id: Option<i64>| {
            let inside = window.start.timestamp()..window.end.timestamp();
            let own = sent
                .iter()
                .filter(|(t, one, _)| inside.contains(t) && id.is_none_or(|id| id == *one));
            Some(own.map(|(.., count)| *count as f64).sum::<f64>())
        };
        let total = &reply.series[0];
        assert_eq!(
            (total.current.value, total.current.coverage),
            (own(None), Coverage::Complete)
        );
        assert_eq!(
            (reply.databases.found.len(), reply.databases.more),
            (50, true)
        );
        assert_eq!(reply.servers.found.len(), 10);
        for one in &reply.servers.found {
            assert_eq!(one.slow_queries.current.value, own(Some(one.id)));
            assert_eq!(one.highest.unwrap().value, 0.59);
            assert!(near(one.connections.current.value, 0.345) || period == Period::Day);
        }
    }
}
