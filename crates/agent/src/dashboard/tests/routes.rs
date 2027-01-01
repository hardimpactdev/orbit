//! The requests to Routes, from what the machines counted for each. [`Tallies`] has the counters of every machine, which begin at zero
//! when a Route comes there, and go on until it left.

use std::{collections::BTreeMap, ops::Range};

use orbit_proto::dashboard::routes::{self as wire, DomainRequests, MAX_ROUTES, Query, Route};

use super::{super::routes::answer, *};

const REQUESTS: &str = "orbit_route_requests_total";
const FAILURES: &str = "orbit_route_failures_total";
const START: &str = "2026-12-28T10:30:00Z";

/// What the fixed queries about Routes find at `t`.
pub(super) fn evaluate(
    world: &World,
    expression: &str,
    t: i64,
) -> Option<Vec<(String, String, f64)>> {
    let form = |form: &'static str| parts(expression, form);
    let number = |text: &str| text.parse::<i64>().unwrap();
    let last =
        |samples: &[(i64, f64)], t: i64, range: i64| Some(within(samples, t, range).last()?.1);
    let least = |samples: &[(i64, f64)], t: i64, range: i64| {
        let own = within(samples, t, range).iter().map(|(_, value)| *value);
        own.reduce(f64::min)
    };
    let sums = |selector: &str, of: &Reading| {
        let mut sums: BTreeMap<String, f64> = BTreeMap::new();
        for (series, samples) in world.select(selector) {
            let (_, id) = series.split_once("route=\"").unwrap();
            let id = id.split('"').next().unwrap();
            if let Some(value) = of(samples) {
                *sums.entry(id.to_owned()).or_default() += value;
            }
        }
        let sums = sums.into_iter();
        sums.map(|(id, sum)| ("route".to_owned(), id, sum))
            .collect::<Vec<_>>()
    };
    const GROWN: &str = "sum by (route) ((last_over_time(SERIES[Nms]) - (last_over_time(SERIES[Nms] offset Nms) or min_over_time(SERIES[Nms]))) unless resets(SERIES[Nms]) > 0)";
    let (grown, positive) = match expression.strip_suffix(" > 0") {
        Some(grown) if expression.starts_with("sum by (route)") => (grown, true),
        _ => (expression, false),
    };
    if let Some(p) = parts(grown, GROWN) {
        let (length, near) = (number(&p[1]), number(&p[3]));
        let mut found = sums(&p[0], &|samples| {
            let now = last(samples, t, length)?;
            let before = last(samples, t - length, near);
            let before = before.or_else(|| least(samples, t, length))?;
            (resets(within(samples, t, number(&p[8]))) == 0).then_some(now - before)
        });
        found.retain(|(_, _, grown)| !positive || *grown > 0.0);
        return Some(found);
    }
    if let Some(p) =
        form("count_over_time((count by (route) (last_over_time(SERIES[Nms])))[Nms:Nms])")
    {
        let (range, length) = (number(&p[1]), number(&p[2]));
        let first = (t - length).div_euclid(range) + 1;
        let mut minutes: BTreeMap<String, f64> = BTreeMap::new();
        for minute in first..=t.div_euclid(range) {
            for (_, id, _) in sums(&p[0], &|samples| last(samples, minute * range, range)) {
                *minutes.entry(id).or_default() += 1.0;
            }
        }
        let minutes = minutes.into_iter();
        return Some(
            minutes
                .map(|(id, count)| ("route".into(), id, count))
                .collect(),
        );
    }
    let began = |p: &[String], above: f64| {
        sums(&p[0], &|samples| {
            let length = number(&p[1]);
            let own = least(samples, t, length)?;
            let new = last(samples, t - length, number(&p[3])).is_none();
            (new && own >= above).then_some(1.0)
        })
    };
    if let Some(p) = form(
        "count by (route) (last_over_time(SERIES[Nms]) unless last_over_time(SERIES[Nms] offset Nms))",
    ) {
        return Some(began(&p, 0.0));
    }
    if let Some(p) = form(
        "count by (route) (min_over_time(SERIES[Nms]) > 0 unless last_over_time(SERIES[Nms] offset Nms))",
    ) {
        return Some(began(&p, 1.0));
    }
    let p = form("count by (route) (resets(SERIES[Nms]) > 0)")?;
    Some(sums(&p[0], &|samples| {
        (resets(within(samples, t, number(&p[1]))) > 0).then_some(1.0)
    }))
}

/// What one machine counted for one Route: when, how many, and how many of these failed.
struct Tally {
    there: Range<i64>,
    counted: Vec<(i64, u64, u64)>,
}

/// The counters of all machines by machine and Route, and the second of the minute at which each machine is scraped.
#[derive(Default)]
struct Tallies {
    of: BTreeMap<(&'static str, i64), Tally>,
    seconds: BTreeMap<&'static str, i64>,
    down: Vec<(&'static str, Range<i64>)>,
}

impl Tallies {
    /// `machine` has Route `id` from `from` on.
    fn on(mut self, machine: &'static str, id: i64, from: &str) -> Self {
        let there = at(from)..i64::MAX;
        let counted = Vec::new();
        self.of.insert((machine, id), Tally { there, counted });
        self
    }

    /// The Route is gone there, and its counter ten minutes later.
    fn left(mut self, machine: &'static str, id: i64, time: &str) -> Self {
        self.of.get_mut(&(machine, id)).unwrap().there.end = at(time) + 600;
        self
    }

    fn counts(mut self, machine: &'static str, id: i64, time: &str, all: u64, failed: u64) -> Self {
        let tally = self.of.get_mut(&(machine, id)).unwrap();
        tally.counted.push((at(time), all, failed));
        self
    }

    fn scraped_at(mut self, machine: &'static str, second: i64) -> Self {
        self.seconds.insert(machine, second);
        self
    }

    fn down(mut self, machine: &'static str, from: &str, to: &str) -> Self {
        self.down.push((machine, at(from)..at(to)));
        self
    }

    /// What Prometheus has of it since `start`.
    fn world(self, start: &str) -> World {
        let mut world = World::default();
        for ((machine, id), mut tally) in self.of {
            tally.counted.sort_unstable();
            let second = self.seconds.get(machine).copied().unwrap_or(17);
            let times = (at(start) + second..at(NOW) + 120).step_by(60);
            let times = times.filter(|t| {
                let mut down = self.down.iter();
                tally.there.contains(t)
                    && !down.any(|(name, down)| *name == machine && down.contains(t))
            });
            let (mut next, mut all, mut failed) = (0, 0, 0);
            let (mut requests, mut failures) = (Vec::new(), Vec::new());
            for t in times {
                while let Some((_, more, broken)) = tally.counted.get(next).filter(|one| one.0 <= t)
                {
                    (all, failed, next) = (all + more, failed + broken, next + 1);
                }
                requests.push((t, all as f64));
                failures.push((t, failed as f64));
            }
            let labels = format!(
                "{{job=\"node_exporter\",instance=\"{machine}:9100\",node=\"{machine}\",route=\"{id}\"}}"
            );
            world.series.push((format!("{REQUESTS}{labels}"), requests));
            world.series.push((format!("{FAILURES}{labels}"), failures));
        }
        world
    }
}

fn route(id: i64) -> Route {
    Route {
        id,
        since: DateTime::UNIX_EPOCH,
    }
}

fn added(id: i64, since: &str) -> Route {
    Route {
        id,
        since: since.parse().unwrap(),
    }
}

fn ask(period: Period, routes: impl IntoIterator<Item = Route>) -> Query {
    Query {
        routes: routes.into_iter().collect(),
        end: NOW.parse().unwrap(),
        period,
    }
}

async fn asked(source: &Source, query: &Query) -> wire::Reply {
    let reply = answer(&source.url, query, PATIENCE).await;
    assert_eq!(reply.fault(query), None, "{reply:?}");
    reply
}

async fn day(
    backend: Backend,
    tallies: Tallies,
    routes: impl IntoIterator<Item = Route>,
) -> wire::Reply {
    let source = backend.store(tallies.world(START)).await;
    asked(&source, &ask(Period::Day, routes)).await
}

fn one(reply: &wire::Reply, id: i64) -> &DomainRequests {
    let found = reply.domains.found.iter().find(|one| one.id == id);
    found.unwrap()
}

/// The requests and failures of both windows of one Route.
fn values(reply: &wire::Reply, id: i64) -> [[Option<f64>; 2]; 2] {
    let one = one(reply, id);
    [&one.requests, &one.failed].map(|both| [both.previous.value, both.current.value])
}

fn some(values: [[u32; 2]; 2]) -> [[Option<f64>; 2]; 2] {
    values.map(|both| both.map(|value| Some(f64::from(value))))
}

fn reasons(count: &Count) -> Vec<Reason> {
    count.reasons.iter().copied().collect()
}

/// Both groups of all Routes.
fn rows(reply: &wire::Reply) -> [&Series; 2] {
    let [total, failed] = &reply.series[..] else {
        panic!("{:?}", reply.series)
    };
    assert_eq!((&*total.group, &*failed.group), ("total", "failed"));
    [total, failed]
}

const LONG_AGO: &str = "2026-10-01T00:00:00Z";

/// The sums of every Route on every machine, over time and in both windows.
async fn sums(backend: Backend) {
    let tallies = Tallies::default()
        .on("edge", 1, LONG_AGO)
        .on("app", 2, LONG_AGO)
        .on("app", 3, LONG_AGO)
        .on("app", 9, LONG_AGO)
        .counts("edge", 1, "2026-12-29T09:10:30Z", 4, 0)
        .counts("edge", 1, "2026-12-29T12:00:30Z", 20, 0)
        .counts("edge", 1, "2026-12-30T10:20:30Z", 6, 2)
        .counts("app", 2, "2026-12-29T09:10:30Z", 10, 0)
        .counts("app", 2, "2026-12-29T12:00:30Z", 20, 0)
        .counts("app", 2, "2026-12-29T15:30:30Z", 6, 6)
        // Nobody asked about this one.
        .counts("app", 9, "2026-12-29T15:30:30Z", 99, 99);
    let reply = day(backend, tallies, [1, 2, 3].map(route)).await;
    let [total, failed] = rows(&reply);
    let windows = |series: &Series| [series.previous.value, series.current.value];
    assert_eq!(windows(total), [Some(14.0), Some(52.0)]);
    assert_eq!(windows(failed), [Some(0.0), Some(8.0)]);
    for count in [&total.current, &total.previous, &failed.current] {
        assert_eq!(count.coverage, Coverage::Complete, "{count:?}");
    }
    let change = total.change.unwrap();
    assert_eq!((change.difference, change.ratio), (38.0, Some(38.0 / 14.0)));
    assert_eq!(failed.change.unwrap().ratio, None);
    let hour = |series: &Series, start: &str| bucket(series, start).0;
    assert_eq!(hour(total, "2026-12-29T12:00:00Z"), Some(40.0));
    assert_eq!(hour(failed, "2026-12-29T15:00:00Z"), Some(6.0));
    assert_eq!(hour(total, "2026-12-29T16:00:00Z"), Some(0.0));
    assert_eq!(hour(total, "2026-12-30T10:00:00Z"), Some(6.0));
    assert_eq!(total.earlier[22].value, Some(14.0));
    // Those with most failures first. That nobody asked for one is known.
    let order: Vec<_> = reply.domains.found.iter().map(|one| one.id).collect();
    assert_eq!((order, reply.domains.more), (vec![2, 1, 3], false));
    assert_eq!(values(&reply, 1), some([[4, 26], [0, 2]]));
    assert_eq!(values(&reply, 2), some([[10, 26], [0, 6]]));
    assert_eq!(values(&reply, 3), some([[0, 0], [0, 0]]));
    assert_eq!(
        reply.newest_scrape,
        Some("2026-12-30T10:41:17Z".parse().unwrap())
    );
}

/// A Route that moved within the hour has both parts at once, with no other request before or after (F4). One whose Router changed
/// keeps what the former one counted (F6), and machines that are scraped at other seconds around the end of an hour each count what
/// they have once (F3).
async fn moves(backend: Backend) {
    let tallies = Tallies::default()
        .on("a", 1, LONG_AGO)
        .counts("a", 1, "2026-12-29T14:10:30Z", 7, 7)
        .left("a", 1, "2026-12-29T14:20:00Z")
        .on("b", 1, "2026-12-29T14:20:00Z")
        .counts("b", 1, "2026-12-29T14:30:30Z", 8, 0)
        .on("old", 2, LONG_AGO)
        .counts("old", 2, "2026-12-29T09:10:30Z", 12, 2)
        .counts("old", 2, "2026-12-29T13:10:30Z", 12, 2)
        .left("old", 2, "2026-12-29T18:00:00Z")
        .on("new", 2, "2026-12-29T18:00:00Z")
        .counts("new", 2, "2026-12-29T20:10:30Z", 3, 0)
        .scraped_at("old", 50)
        .scraped_at("new", 10)
        .on("old", 3, LONG_AGO)
        .counts("old", 3, "2026-12-29T12:59:30Z", 1, 1)
        .on("new", 4, LONG_AGO)
        .counts("new", 4, "2026-12-29T12:59:30Z", 1, 1);
    let reply = day(backend, tallies, [1, 2, 3, 4].map(route)).await;
    assert_eq!(values(&reply, 1), some([[0, 15], [0, 7]]));
    assert_eq!(values(&reply, 2), some([[12, 15], [2, 2]]));
    assert_eq!(values(&reply, 3), some([[0, 1], [0, 1]]));
    assert_eq!(values(&reply, 4), some([[0, 1], [0, 1]]));
    let [total, failed] = rows(&reply);
    let whole = |value| (Some(value), Coverage::Complete, vec![]);
    assert_eq!(bucket(total, "2026-12-29T14:00:00Z"), whole(15.0));
    assert_eq!(bucket(failed, "2026-12-29T14:00:00Z"), whole(7.0));
    assert_eq!(
        total.current.coverage,
        Coverage::Complete,
        "{:?}",
        total.current
    );
    let change = one(&reply, 2).requests.change.unwrap();
    assert_eq!(change.difference, 3.0);
    // The request just before the hour is in the hour of the scrape that has it, and in no other.
    assert_eq!(bucket(total, "2026-12-29T12:00:00Z"), whole(1.0));
    assert_eq!(bucket(total, "2026-12-29T13:00:00Z"), whole(13.0));
}

/// What nobody counted is a gap that says why, and never zero.
async fn gaps(backend: Backend) {
    let tallies = Tallies::default()
        // Nothing is scraped from 13 to half past 15, and for three minutes at 18. The counter goes on.
        .on("app", 1, LONG_AGO)
        .down("app", "2026-12-29T13:00:00Z", "2026-12-29T15:30:00Z")
        .down("app", "2026-12-29T17:58:30Z", "2026-12-29T18:01:30Z")
        .counts("app", 1, "2026-12-29T12:10:30Z", 3, 0)
        .counts("app", 1, "2026-12-29T14:10:30Z", 50, 1)
        .counts("app", 1, "2026-12-29T15:40:30Z", 4, 0)
        .counts("app", 1, "2026-12-29T17:59:30Z", 2, 0)
        // Added at half past 20.
        .on("edge", 2, "2026-12-29T20:31:00Z")
        .counts("edge", 2, "2026-12-29T20:31:30Z", 2, 0);
    let routes = [route(1), added(2, "2026-12-29T20:30:00Z"), route(3)];
    let source = backend.store(tallies.world(START)).await;
    let reply = asked(&source, &ask(Period::Day, routes.clone())).await;
    assert_eq!(values(&reply, 1), some([[0, 9], [0, 0]]));
    let site = &one(&reply, 1).requests;
    let missed = [Reason::Absent, Reason::UnknownStart];
    assert_eq!(reasons(&site.current), missed);
    assert_eq!(site.change, None, "a tenth of the day is missing");
    assert_eq!(values(&reply, 2), [[None, Some(2.0)], [None, Some(0.0)]]);
    assert_eq!(reasons(&one(&reply, 2).requests.previous), [Reason::Absent]);
    // A machine that counts nothing.
    assert_eq!(values(&reply, 3), [[None, None], [None, None]]);
    assert_eq!(reasons(&one(&reply, 3).failed.current), [Reason::Absent]);
    let order: Vec<_> = reply.domains.found.iter().map(|one| one.id).collect();
    assert_eq!(order, [1, 2, 3], "what is not known is last");

    let reply = asked(&source, &ask(Period::Day, routes.into_iter().take(2))).await;
    let [total, failed] = rows(&reply);
    for series in [total, failed] {
        let gap = (None, Coverage::Gap, vec![Reason::Absent]);
        assert_eq!(bucket(series, "2026-12-29T14:00:00Z"), gap);
    }
    let zero = (Some(0.0), Coverage::Complete, vec![]);
    assert_eq!(bucket(total, "2026-12-29T16:00:00Z"), zero);
    // A few missing scrapes lose nothing, also around the end of an hour.
    let (before, after) = ("2026-12-29T17:00:00Z", "2026-12-29T18:00:00Z");
    assert_eq!(bucket(total, before), zero);
    assert_eq!(
        bucket(total, after),
        (Some(2.0), Coverage::Complete, vec![])
    );
    // The hour in which a Route was added misses nothing.
    let new = (Some(2.0), Coverage::Complete, vec![]);
    assert_eq!(bucket(total, "2026-12-29T20:00:00Z"), new);
}

/// A Route that was added while nothing was scraped is not known, however well the hour was observed before (F5). A quiet one is zero.
/// Counters that were lost say so.
async fn unseen(backend: Backend) {
    let tallies = Tallies::default()
        .on("app", 1, "2026-12-30T10:26:00Z")
        .on("app", 2, LONG_AGO)
        .down("app", "2026-12-30T10:20:00Z", "2026-12-30T11:00:00Z")
        .on("edge", 3, "2026-12-30T10:26:00Z")
        .on("edge", 4, LONG_AGO)
        .counts("edge", 4, "2026-12-29T12:10:30Z", 5, 5);
    let mut world = tallies.world(START);
    // The machine of Route 4 lost its ledger at 15, and counts from zero.
    for (_, samples) in world
        .series
        .iter_mut()
        .filter(|(name, _)| name.contains("route=\"4\""))
    {
        let lost = at("2026-12-29T15:00:00Z");
        samples
            .iter_mut()
            .filter(|(t, _)| *t > lost)
            .for_each(|(_, value)| *value = 0.0);
    }
    let source = backend.store(world).await;
    let since = "2026-12-30T10:25:00Z";
    let routes = [added(1, since), route(2), added(3, since), route(4)];
    let reply = asked(&source, &ask(Period::Day, routes)).await;
    assert_eq!(values(&reply, 1), [[None, None], [None, None]]);
    assert_eq!(reasons(&one(&reply, 1).requests.current), [Reason::Absent]);
    assert_eq!(values(&reply, 3), [[None, Some(0.0)], [None, Some(0.0)]]);
    let quiet = &one(&reply, 2).requests.current;
    assert_eq!(
        (quiet.value, reasons(quiet)),
        (Some(0.0), vec![Reason::MissedScrapes])
    );
    assert_eq!(values(&reply, 4), some([[0, 5], [0, 5]]));
    assert_eq!(reasons(&one(&reply, 4).requests.current), [Reason::Reset]);

    let reply = asked(&source, &ask(Period::Day, [added(1, since)])).await;
    for series in rows(&reply) {
        let gap = (None, Coverage::Gap, vec![Reason::Absent]);
        assert_eq!(bucket(series, "2026-12-30T10:00:00Z"), gap);
    }
}

#[tokio::test]
async fn requests_to_routes_add_up_by_route() {
    sums(Backend::StandIn).await;
}

#[tokio::test]
async fn a_route_keeps_what_every_machine_counted_for_it() {
    moves(Backend::StandIn).await;
}

#[tokio::test]
async fn requests_to_routes_that_nobody_counted_are_gaps() {
    gaps(Backend::StandIn).await;
    unseen(Backend::StandIn).await;
}

/// The scenarios find the same in the Prometheus in `ORBIT_TEST_PROMETHEUS`.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn requests_to_routes_are_the_same_from_a_real_prometheus() {
    let real = Backend::Prometheus;
    futures::join!(sums(real), moves(real), gaps(real), unseen(real));
}

/// At most fifty are listed, by failures, then requests, then age. All are in the sums, and however many there are, the node asks as
/// often.
#[tokio::test]
async fn fifty_of_51_routes_are_listed_and_all_are_counted() {
    let time = "2026-12-30T08:10:30Z";
    let mut tallies = Tallies::default();
    for id in 1..=51 {
        let failed = match id {
            7 => 2,
            3 | 9 => 1,
            _ => 0,
        };
        let all = u64::try_from(id).unwrap();
        tallies = tallies
            .on("app", id, LONG_AGO)
            .counts("app", id, time, all, failed);
    }
    let (url, queries) = stand_in(tallies.world(START)).await;
    let source = Source { url, _server: None };
    let reply = asked(&source, &ask(Period::Day, (1..=51).map(route))).await;
    let order: Vec<_> = reply.domains.found.iter().map(|one| one.id).collect();
    assert_eq!((order.len(), reply.domains.more), (50, true));
    assert_eq!(order[..5], [7, 9, 3, 51, 50]);
    assert!(!order.contains(&1), "the one with least is left out");
    assert_eq!(rows(&reply)[0].current.value, Some(1326.0));
    let many = std::mem::take(&mut *queries.lock().unwrap()).len();
    let reply = asked(&source, &ask(Period::Day, [route(1)])).await;
    assert_eq!(rows(&reply)[0].current.value, Some(1.0));
    let asked = queries.lock().unwrap();
    assert_eq!(asked.len(), many);
    assert!(
        asked.iter().all(|query| query.contains("route=\"1\"")),
        "{asked:?}"
    );
}

/// However Prometheus fails, and however much is asked, the answer has every bucket and says why there is nothing in it.
#[tokio::test]
async fn a_failing_prometheus_leaves_the_requests_to_routes_as_gaps() {
    let gone = Source {
        url: "http://127.0.0.1:1".into(),
        _server: None,
    };
    let reply = asked(&gone, &ask(Period::Week, [route(1)])).await;
    assert_eq!(rows(&reply)[1].buckets.len(), 56);
    assert!(reply.counts().all(|one| one.value.is_none()));
    assert_eq!(reply.domains.reasons, BTreeSet::from([Reason::Unavailable]));
    let many = 0..=i64::try_from(MAX_ROUTES).unwrap();
    let reply = asked(&gone, &ask(Period::Day, many.map(route))).await;
    assert_eq!(reply.domains.reasons, BTreeSet::from([Reason::TooLarge]));
    let reply = asked(&gone, &ask(Period::Day, [])).await;
    assert_eq!((reply.series.len(), reply.counts().count()), (0, 0));
}

/// When only the failures cannot be read, the requests and the Routes stay, and the other way round.
#[tokio::test]
async fn one_query_that_fails_takes_only_its_own_row() {
    async fn refuse(
        Params(p): Parameters,
        State((url, name)): State<(String, &'static str)>,
    ) -> Result<String, StatusCode> {
        let grown = format!("sum by (route) ((last_over_time({name}");
        if p.get("query").is_some_and(|asked| asked.contains(&grown)) {
            return Err(StatusCode::INTERNAL_SERVER_ERROR);
        }
        let path = if p.contains_key("query") {
            "query_range"
        } else {
            "series"
        };
        let client = hardened_client(PATIENCE, PATIENCE).build().unwrap();
        let request = client.get(format!("{url}/api/v1/{path}")).query(&p);
        Ok(request.send().await.unwrap().text().await.unwrap())
    }
    let tallies = Tallies::default()
        .on("app", 1, LONG_AGO)
        .on("app", 2, LONG_AGO)
        .counts("app", 2, "2026-12-30T08:10:30Z", 3, 2);
    let (url, _) = stand_in(tallies.world(START)).await;
    for (name, all, broken) in [(FAILURES, Some(3.0), None), (REQUESTS, None, Some(2.0))] {
        let router = Router::new()
            .route("/api/v1/{*path}", get(refuse))
            .with_state((url.clone(), name));
        let source = Source {
            url: serve(router).await,
            _server: None,
        };
        let reply = asked(&source, &ask(Period::Day, [route(1), route(2)])).await;
        for (series, value) in rows(&reply).into_iter().zip([all, broken]) {
            assert_eq!(series.current.value, value);
            assert_eq!(series.change.is_some(), value.is_some());
            let missing: &[_] = if value.is_some() {
                &[]
            } else {
                &[Reason::Unavailable]
            };
            assert_eq!(reasons(&series.current), missing);
        }
        let order: Vec<_> = reply.domains.found.iter().map(|one| one.id).collect();
        assert_eq!(order, [2, 1]);
        let windows = |value: Option<f64>| [value.map(|_| 0.0), value];
        assert_eq!(values(&reply, 2), [windows(all), windows(broken)]);
        assert_eq!(reply.domains.reasons, BTreeSet::from([Reason::Unavailable]));
    }
}

/// A month of 90 Routes on a real Prometheus: every request is found once in every period, and well within the time that an answer may
/// take.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn a_month_of_ninety_routes_is_read_in_time_from_a_real_prometheus() {
    let start = "2026-11-30T22:00:00Z";
    // The same numbers in every run.
    let mut seed = 7_u64;
    let mut dice = move |sides: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % sides
    };
    let mut tallies = Tallies::default();
    let mut sent = Vec::new();
    for id in 1..=90 {
        tallies = tallies.on("app", id, LONG_AGO);
        for minute in (at(start)..at(NOW) - 120).step_by(60) {
            if dice(4) == 0 {
                let (all, failed) = (1 + dice(3), u64::from(dice(20) == 0));
                sent.push((minute + 10, id, all, failed));
                let tally = tallies.of.get_mut(&("app", id)).unwrap();
                tally.counted.push((minute + 10, all, failed));
            }
        }
    }
    let source = Backend::Prometheus.store(tallies.world(start)).await;
    for period in [Period::Month, Period::Week, Period::Day] {
        let query = ask(period, (1..=90).map(route));
        let began = std::time::Instant::now();
        let reply = answer(&source.url, &query, orbit_proto::dashboard::BUDGET).await;
        let took = began.elapsed();
        println!("{period:?}: {took:?}");
        assert_eq!(reply.fault(&query), None);
        assert!(took < Duration::from_secs(5), "{period:?} took {took:?}");
        let window = query.current();
        let inside = |t: i64| t >= window.start.timestamp() && t < window.end.timestamp();
        let own = |id: Option<i64>| {
            let own = sent
                .iter()
                .filter(|(t, one, ..)| inside(*t) && id.is_none_or(|id| id == *one));
            own.fold((0.0, 0.0), |sum, (_, _, all, failed)| {
                (sum.0 + *all as f64, sum.1 + *failed as f64)
            })
        };
        let now =
            |requests: &Count, failed: &Count| (requests.value.unwrap(), failed.value.unwrap());
        let [total, failed] = rows(&reply);
        assert_eq!(now(&total.current, &failed.current), own(None));
        assert_eq!((reply.domains.found.len(), reply.domains.more), (50, true));
        for one in &reply.domains.found {
            assert_eq!(
                now(&one.requests.current, &one.failed.current),
                own(Some(one.id))
            );
        }
    }
}
