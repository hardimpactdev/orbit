//! The requests to Routes, as the Caddy of each machine counts them. [`Fleet`] sends every request through the machines on its way,
//! and each of them counts it until its configuration is loaded anew.

use std::collections::BTreeMap;

use orbit_proto::dashboard::routes::{self as wire, DomainRequests, MAX_ROUTES, Query, Route};

use super::{super::routes::answer, *};

const REQUESTS: &str = "caddy_http_requests_total";
const DURATIONS: &str = "caddy_http_request_duration_seconds_count";
const LOADED: &str = "caddy_config_last_reload_success_timestamp_seconds";

/// What a query makes of one series and its samples.
type Finding<'a> = dyn Fn(&str, &[(i64, f64)]) -> Option<f64> + 'a;

/// What the fixed queries about Routes find at `t`.
pub(super) fn evaluate(
    world: &World,
    expression: &str,
    t: i64,
) -> Option<Vec<(String, String, f64)>> {
    let form = |form: &'static str| parts(expression, form);
    let number = |text: &str| text.parse::<i64>().unwrap();
    let label = |series: &str, name: &str| {
        let (_, rest) = series.split_once(&format!("{name}=\"")).unwrap();
        rest.split('"').next().unwrap().to_owned()
    };
    let last = |samples: &[(i64, f64)], t: i64| Some(within(samples, t, SCRAPE).last()?.1);
    let sums = |labels: &str, selector: &str, of: &Finding| {
        let mut sums: BTreeMap<String, f64> = BTreeMap::new();
        for (series, samples) in world.select(selector) {
            if let Some(value) = of(series, samples) {
                let own: Vec<_> = labels.split(", ").map(|name| label(series, name)).collect();
                *sums.entry(own.join("\n")).or_default() += value;
            }
        }
        let sums = sums.into_iter();
        sums.map(|(own, sum)| (labels.to_owned(), own, sum))
            .collect::<Vec<_>>()
    };
    let looks = |length: i64| {
        let first = (t - length).div_euclid(SCRAPE) + 1;
        (first..=t.div_euclid(SCRAPE)).map(|minute| minute * SCRAPE)
    };
    // When the Caddy that `series` is of loaded its configuration, as the scrape of that minute has it.
    let loaded = |series: &str, selector: &str, t: i64| {
        let own = label(series, "instance");
        let all = world.select(selector).into_iter();
        let mut all = all.filter(|(one, _)| label(one, "instance") == own);
        all.find_map(|(_, samples)| last(samples, t))
    };
    if let Some(p) = form("sum by (LABEL) (last_over_time(SERIES[Nms]))") {
        assert_eq!(number(&p[2]), SCRAPE);
        return Some(sums(&p[0], &p[1], &|_, samples| last(samples, t)));
    }
    if let Some(p) = form(
        "sum by (LABEL) (sum_over_time((last_over_time(SERIES[Nms] offset Nms) and on (node, instance) (last_over_time(SERIES[Nms] offset Nms) unless last_over_time(SERIES[Nms]) == last_over_time(SERIES[Nms] offset Nms)))[Nms:Nms]))",
    ) {
        return Some(sums(&p[0], &p[1], &|series, samples| {
            let found = looks(number(&p[12])).filter_map(|t| {
                let before = loaded(series, &p[4], t - SCRAPE)?;
                let value = last(samples, t - SCRAPE)?;
                (loaded(series, &p[4], t) != Some(before)).then_some(value)
            });
            found.reduce(|a, b| a + b)
        }));
    }
    if let Some(p) = form(
        "sum by (LABEL) (sum_over_time((last_over_time(SERIES[Nms]) and on (node, instance) (last_over_time(SERIES[Nms]) unless last_over_time(SERIES[Nms] offset Nms)))[Nms:Nms]))",
    ) {
        return Some(sums(&p[0], &p[1], &|series, samples| {
            let found = looks(number(&p[8])).filter_map(|t| {
                loaded(series, &p[3], t)?;
                let returned = loaded(series, &p[3], t - SCRAPE).is_none();
                last(samples, t).filter(|_| returned)
            });
            found.reduce(|a, b| a + b)
        }));
    }
    let scrapes = |p: &[String], began: bool| {
        sums(&p[0], &p[1], &|_, samples| {
            let both = looks(number(&p[6]))
                .filter_map(|t| Some((last(samples, t)?, last(samples, t - SCRAPE)?)));
            let count = both.filter(|(now, was)| !began || now != was).count();
            (count > 0).then_some(count as f64)
        })
    };
    if let Some(p) = form(
        "sum by (LABEL) (count_over_time((last_over_time(SERIES[Nms]) and last_over_time(SERIES[Nms] offset Nms))[Nms:Nms]))",
    ) {
        return Some(scrapes(&p, false));
    }
    if let Some(p) = form(
        "sum by (LABEL) (count_over_time((last_over_time(SERIES[Nms]) != last_over_time(SERIES[Nms] offset Nms))[Nms:Nms]))",
    ) {
        return Some(scrapes(&p, true));
    }
    let p = form("max by (LABEL) (timestamp(SERIES))")?;
    if !p[1].starts_with(LOADED) {
        return None;
    }
    let newest = |_: &str, samples: &[(i64, f64)]| {
        let (at, _) = within(samples, t, 300_000).last()?;
        Some(*at as f64)
    };
    Some(sums(&p[0], &p[1], &newest))
}

/// One machine with a Caddy.
#[derive(Clone)]
struct Caddy {
    /// When it loaded its configurations.
    loads: Vec<i64>,
    /// When it is not scraped.
    down: Vec<std::ops::Range<i64>>,
}

/// The machines, and the requests that passed them.
#[derive(Default)]
struct Fleet {
    machines: BTreeMap<&'static str, Caddy>,
    /// By machine, domain and code.
    requests: BTreeMap<(&'static str, String, u16), Vec<i64>>,
    /// Whether Caddy counts only the handler that matters, as it does since 2.11.9.
    plain: bool,
}

impl Fleet {
    /// The machines with these names, which run since before everything.
    fn of(names: &[&'static str]) -> Self {
        let caddy = Caddy {
            loads: vec![at("2026-10-01T00:00:00Z")],
            down: Vec::new(),
        };
        Self {
            machines: names.iter().map(|name| (*name, caddy.clone())).collect(),
            ..Self::default()
        }
    }

    fn loads(mut self, machine: &str, time: &str) -> Self {
        self.load(machine, at(time));
        self
    }

    fn load(&mut self, machine: &str, time: i64) {
        self.machines.get_mut(machine).unwrap().loads.push(time);
    }

    fn down(mut self, machine: &str, from: &str, to: &str) -> Self {
        let caddy = self.machines.get_mut(machine).unwrap();
        caddy.down.push(at(from)..at(to));
        self
    }

    /// Sends `count` requests to `domain` in one second, through all of `way`.
    fn sends(
        mut self,
        time: &str,
        count: usize,
        domain: &str,
        way: &[&'static str],
        code: u16,
    ) -> Self {
        self.send(at(time), count, domain, way, code);
        self
    }

    fn send(&mut self, time: i64, count: usize, domain: &str, way: &[&'static str], code: u16) {
        for machine in way {
            let place = (*machine, domain.to_owned(), code);
            let own = self.requests.entry(place).or_default();
            own.extend(std::iter::repeat_n(time, count));
        }
    }

    /// What Prometheus has of it since `start`.
    fn world(mut self, start: &str) -> World {
        let mut world = World::new(start, |_| false);
        for caddy in self.machines.values_mut() {
            caddy.loads.sort_unstable();
        }
        let begun = |caddy: &Caddy, t: i64| {
            let loads = caddy.loads.partition_point(|load| *load <= t);
            caddy.loads[loads - 1]
        };
        let job = |machine: &str| {
            let host = self.machines.keys().position(|name| *name == machine);
            let host = host.unwrap() + 2;
            format!("caddy\",instance=\"10.44.0.{host}:19101\",node=\"{machine}")
        };
        let up = |caddy: &Caddy, t: i64| !caddy.down.iter().any(|down| down.contains(&t));
        for (machine, caddy) in &self.machines {
            // The time has a fraction, as Caddy's has.
            let loaded = |t| up(caddy, t).then(|| begun(caddy, t) as f64 + 0.25);
            world = world.of(&job(machine), LOADED, "x=\"\"", loaded);
        }
        let mut totals: BTreeMap<(&str, String), Vec<i64>> = BTreeMap::new();
        let counted = |caddy: &Caddy, times: &[i64], t: i64| {
            let since = begun(caddy, t);
            let all = times.partition_point(|one| *one <= t);
            let count = all - times.partition_point(|one| *one < since).min(all);
            (up(caddy, t) && count > 0).then_some(count as f64)
        };
        for ((machine, domain, code), mut times) in std::mem::take(&mut self.requests) {
            times.sort_unstable();
            let caddy = &self.machines[machine];
            totals
                .entry((machine, domain.clone()))
                .or_default()
                .extend(&times);
            // No query asks for the others.
            if self.plain && code < 500 {
                continue;
            }
            let labels = format!(
                "code=\"{code}\",handler=\"subroute\",host=\"{domain}\",method=\"GET\",server=\"orbit\""
            );
            world = world.of(&job(machine), DURATIONS, &labels, |t| {
                counted(caddy, &times, t)
            });
        }
        for ((machine, domain), mut times) in totals {
            times.sort_unstable();
            let caddy = &self.machines[machine];
            // Caddy can count each handler that a request passes, and Varnish asks for it again on a listener of its own.
            let handlers = [
                ("subroute", "orbit"),
                ("reverse_proxy", "orbit"),
                ("reverse_proxy", "edge_cache_origin"),
            ];
            let handlers = &handlers[..if self.plain { 1 } else { 3 }];
            for (handler, server) in handlers {
                let labels = format!("handler=\"{handler}\",host=\"{domain}\",server=\"{server}\"");
                world = world.of(&job(machine), REQUESTS, &labels, |t| {
                    counted(caddy, &times, t)
                });
            }
        }
        world
    }
}

fn route(id: i64, domain: &str, places: &[&str]) -> Route {
    Route {
        id,
        domain: domain.into(),
        places: places.iter().map(|&place| place.into()).collect(),
        since: DateTime::UNIX_EPOCH,
    }
}

fn ask(period: Period, routes: Vec<Route>) -> Query {
    Query {
        routes,
        end: NOW.parse().unwrap(),
        period,
    }
}

async fn asked(source: &Source, query: &Query) -> wire::Reply {
    let reply = answer(&source.url, query, PATIENCE).await;
    assert_eq!(reply.fault(query), None, "{reply:?}");
    reply
}

fn one(reply: &wire::Reply, id: i64) -> &DomainRequests {
    let found = reply.domains.found.iter().find(|one| one.id == id);
    found.unwrap()
}

fn values(both: &Compared) -> [Option<f64>; 2] {
    [both.previous.value, both.current.value]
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

const SHOP: &str = "shop.example";
const PRIVATE: &str = "feature-a.shop.test";

/// A public Route on the ingress node, a private one behind a Router, and one that nobody visits.
fn published() -> Vec<Route> {
    vec![
        route(1, SHOP, &["edge"]),
        route(2, PRIVATE, &["router", "app"]),
        route(3, "quiet.test", &["app"]),
    ]
}

/// However many machines and handlers a request passes, it is one. What failed on the way is a failure of the Route, also when the
/// machine behind never saw it.
async fn once(backend: Backend) {
    let way = ["router", "app"];
    let world = Fleet::of(&["edge", "router", "app"])
        .sends("2026-12-29T09:10:30Z", 4, SHOP, &["edge"], 200)
        .sends("2026-12-29T09:10:31Z", 10, PRIVATE, &way, 200)
        .sends("2026-12-29T12:00:30Z", 20, SHOP, &["edge"], 200)
        .sends("2026-12-30T10:20:30Z", 1, SHOP, &["edge"], 101)
        .sends("2026-12-30T10:20:31Z", 3, SHOP, &["edge"], 404)
        .sends("2026-12-30T10:20:32Z", 2, SHOP, &["edge"], 503)
        .sends("2026-12-29T12:00:31Z", 20, PRIVATE, &way, 200)
        .sends("2026-12-29T15:30:30Z", 1, PRIVATE, &way, 500)
        // The machine behind is gone, so the Router answers.
        .sends("2026-12-29T15:31:30Z", 5, PRIVATE, &["router"], 502)
        // What Caddy has no Route for.
        .sends("2026-12-29T15:31:30Z", 9, "_other", &["edge"], 200)
        .sends(
            "2026-12-29T15:31:30Z",
            7,
            "invented.example",
            &["edge"],
            500,
        )
        // A dot is no wildcard.
        .sends("2026-12-29T15:31:30Z", 7, "shopxexample", &["edge"], 500)
        .world("2026-12-28T10:30:00Z");
    let source = backend.store(world).await;
    let query = ask(Period::Day, published());
    let reply = asked(&source, &query).await;

    let [total, failed] = rows(&reply);
    assert_eq!(total.current.value, Some(52.0));
    assert_eq!(total.previous.value, Some(14.0));
    assert_eq!(failed.current.value, Some(8.0));
    assert_eq!(failed.previous.value, Some(0.0));
    for series in [total, failed] {
        assert_eq!(series.current.coverage, Coverage::Complete);
        assert_eq!(series.previous.coverage, Coverage::Complete);
    }
    let change = total.change.unwrap();
    assert_eq!((change.difference, change.ratio), (38.0, Some(38.0 / 14.0)));
    assert_eq!(failed.change.unwrap().ratio, None);
    let hour = |series: &Series, start: &str| bucket(series, start).0;
    assert_eq!(hour(total, "2026-12-29T12:00:00Z"), Some(40.0));
    assert_eq!(hour(total, "2026-12-29T15:00:00Z"), Some(6.0));
    assert_eq!(hour(failed, "2026-12-29T15:00:00Z"), Some(6.0));
    assert_eq!(hour(total, "2026-12-29T16:00:00Z"), Some(0.0));
    assert_eq!(hour(total, "2026-12-30T10:00:00Z"), Some(6.0));
    assert_eq!(total.earlier[22].value, Some(14.0));

    // Those with most failures first.
    let order: Vec<_> = reply.domains.found.iter().map(|one| one.id).collect();
    assert_eq!((order, reply.domains.more), (vec![2, 1, 3], false));
    let numbers = |id| {
        (
            values(&one(&reply, id).requests),
            values(&one(&reply, id).failed),
        )
    };
    let some = |a, b| [Some(a), Some(b)];
    assert_eq!(numbers(1), (some(4.0, 26.0), some(0.0, 2.0)));
    assert_eq!(numbers(2), (some(10.0, 26.0), some(0.0, 6.0)));
    // That nobody asked is known.
    assert_eq!(numbers(3), (some(0.0, 0.0), some(0.0, 0.0)));
    assert_eq!(
        reply.newest_scrape,
        Some("2026-12-30T10:41:17Z".parse().unwrap())
    );
    // The unknown hosts change nothing, and the answer has no text of any host.
    let text = serde_json::to_string(&reply).unwrap();
    for host in ["invented", "other", "shop"] {
        assert!(!text.contains(host), "{host}");
    }
}

/// A Route keeps its numbers when it goes to another machine, also within an hour, and there and back.
async fn moves(backend: Backend) {
    let world = Fleet::of(&["a", "b", "router"])
        // From `a` to `b` at 20 past 14, with requests on both in that hour.
        .sends("2026-12-29T09:10:30Z", 5, "moved.test", &["a"], 200)
        .sends("2026-12-29T13:10:30Z", 6, "moved.test", &["a"], 500)
        .sends("2026-12-29T14:10:30Z", 7, "moved.test", &["a"], 500)
        .loads("a", "2026-12-29T14:20:00Z")
        .sends("2026-12-29T14:30:30Z", 8, "moved.test", &["b"], 200)
        .sends("2026-12-29T20:10:30Z", 9, "moved.test", &["b"], 200)
        // From `a` to `b` and back.
        .sends("2026-12-29T12:10:30Z", 1, "returned.test", &["a"], 200)
        .sends("2026-12-29T16:10:30Z", 2, "returned.test", &["a"], 200)
        .sends("2026-12-29T16:40:30Z", 4, "returned.test", &["b"], 200)
        .sends("2026-12-29T18:10:30Z", 8, "returned.test", &["b"], 200)
        .sends("2026-12-29T19:10:30Z", 16, "returned.test", &["a"], 200)
        // Behind one Router all the time.
        .sends(
            "2026-12-29T12:10:30Z",
            3,
            "behind.test",
            &["router", "a"],
            200,
        )
        .sends(
            "2026-12-29T12:40:30Z",
            3,
            "behind.test",
            &["router", "b"],
            200,
        )
        .sends(
            "2026-12-29T15:40:30Z",
            3,
            "behind.test",
            &["router", "b"],
            200,
        )
        // The Router came in front of `b` at 17.
        .sends("2026-12-29T16:40:30Z", 2, "joined.test", &["b"], 200)
        .sends("2026-12-29T17:05:30Z", 1, "joined.test", &["b"], 200)
        .sends(
            "2026-12-29T17:15:30Z",
            5,
            "joined.test",
            &["router", "b"],
            200,
        )
        .sends(
            "2026-12-29T18:15:30Z",
            5,
            "joined.test",
            &["router", "b"],
            200,
        )
        .world("2026-12-28T10:30:00Z");
    let source = backend.store(world).await;
    let routes = vec![
        route(1, "moved.test", &["b"]),
        route(2, "returned.test", &["a"]),
        route(3, "behind.test", &["router", "b"]),
        route(4, "joined.test", &["router", "b"]),
    ];
    let reply = asked(&source, &ask(Period::Day, routes)).await;
    let found = |id| &one(&reply, id).requests;
    assert_eq!(values(found(1)), [Some(5.0), Some(30.0)]);
    assert_eq!(values(&one(&reply, 1).failed), [Some(0.0), Some(13.0)]);
    assert_eq!(values(found(2)), [Some(0.0), Some(31.0)]);
    assert_eq!(values(found(3)), [Some(0.0), Some(9.0)]);
    // `a` began again when the first Route left it.
    assert_eq!(reasons(&found(2).current), [Reason::Reset]);
    assert_eq!(reasons(&found(3).current), []);
    // The one request before the Router cannot be told from those after it. That is said, and nothing counts twice.
    assert_eq!(values(found(4)), [Some(0.0), Some(12.0)]);
    assert_eq!(reasons(&found(4).current), [Reason::Moved]);
    assert_eq!(rows(&reply)[0].current.value, Some(82.0));
}

/// Caddy forgets its counters with each change of its configuration. What it counts after that is all new, whatever it stood at
/// before, and only what came between the last scrape and the change is lost.
async fn beginnings_again(backend: Backend) {
    let routes = || {
        vec![
            route(1, "busy.test", &["app"]),
            route(2, "rare.test", &["app"]),
            route(3, "other.test", &["edge"]),
        ]
    };
    let world = Fleet::of(&["app", "edge"])
        .sends("2026-12-29T12:10:30Z", 3, "busy.test", &["app"], 500)
        .loads("app", "2026-12-29T12:20:20Z")
        // More than before, in the same minute, so that the counter never goes down.
        .sends("2026-12-29T12:20:40Z", 5, "busy.test", &["app"], 500)
        // The same again: it was not there for a while, and has the number it had.
        .loads("app", "2026-12-29T13:20:20Z")
        .sends("2026-12-29T13:50:40Z", 5, "busy.test", &["app"], 500)
        // The first request ever, after the change and before the scrape.
        .loads("app", "2026-12-29T14:58:20Z")
        .sends("2026-12-29T14:58:40Z", 1, "rare.test", &["app"], 200)
        // Scraped at 17 past the minute and changed at 50 past: these two are in no scrape.
        .sends("2026-12-29T16:30:30Z", 2, "busy.test", &["app"], 200)
        .loads("app", "2026-12-29T16:30:50Z")
        .sends("2026-12-29T16:31:30Z", 4, "busy.test", &["app"], 200)
        .sends("2026-12-29T09:31:30Z", 2, "busy.test", &["app"], 200)
        .world("2026-12-28T10:30:00Z");
    let source = backend.store(world).await;
    let reply = asked(&source, &ask(Period::Day, routes())).await;
    let busy = one(&reply, 1);
    assert_eq!(values(&busy.requests), [Some(2.0), Some(17.0)]);
    assert_eq!(values(&busy.failed), [Some(0.0), Some(13.0)]);
    assert_eq!(values(&one(&reply, 2).requests), [Some(0.0), Some(1.0)]);
    // It is said for every Route of the machine, as nobody knows whom it lost, and for no other.
    for id in [1, 2] {
        assert_eq!(reasons(&one(&reply, id).requests.current), [Reason::Reset]);
        assert_eq!(reasons(&one(&reply, id).requests.previous), []);
    }
    assert_eq!(reasons(&one(&reply, 3).requests.current), []);
    let [total, _] = rows(&reply);
    let is = |start, value, reasons: &[Reason]| {
        let coverage = if reasons.is_empty() {
            Coverage::Complete
        } else {
            Coverage::Incomplete
        };
        let expected = (Some(value), coverage, reasons.to_vec());
        assert_eq!(bucket(total, start), expected, "{start}");
    };
    is("2026-12-29T12:00:00Z", 8.0, &[Reason::Reset]);
    is("2026-12-29T13:00:00Z", 5.0, &[Reason::Reset]);
    is("2026-12-29T14:00:00Z", 1.0, &[Reason::Reset]);
    is("2026-12-29T15:00:00Z", 0.0, &[]);
    is("2026-12-29T16:00:00Z", 4.0, &[Reason::Reset]);
    // Four minutes of a day are little enough to compare it.
    let change = busy.requests.change.unwrap();
    assert!((change.difference - 15.0).abs() < 0.1, "{change:?}");

    // A machine that begins again every ten minutes misses a tenth.
    let mut fleet = Fleet::of(&["app", "edge"]);
    let day = at("2026-12-29T11:00:00Z");
    for load in (day..at(NOW)).step_by(600) {
        fleet.load("app", load + 20);
    }
    fleet.send(day + 90, 3, "busy.test", &["app"], 200);
    let source = backend.store(fleet.world("2026-12-28T10:30:00Z")).await;
    let reply = asked(&source, &ask(Period::Day, routes())).await;
    assert_eq!(values(&one(&reply, 1).requests), [Some(0.0), Some(3.0)]);
    assert_eq!(one(&reply, 1).requests.change, None);
    assert!(one(&reply, 3).requests.change.is_some());
}

/// What nobody observed is a gap that says why, and takes nothing from the others.
async fn unobserved(backend: Backend) {
    let world = Fleet::of(&["app", "edge"])
        .down("app", "2026-12-29T13:00:00Z", "2026-12-29T15:30:00Z")
        .sends("2026-12-29T12:10:30Z", 3, "site.test", &["app"], 200)
        // Nobody saw these, though the counter goes on.
        .sends("2026-12-29T14:10:30Z", 50, "site.test", &["app"], 200)
        .sends("2026-12-29T15:40:30Z", 4, "site.test", &["app"], 200)
        .sends("2026-12-29T18:10:30Z", 7, "new.test", &["edge"], 200)
        .sends("2026-12-29T22:10:30Z", 2, "new.test", &["edge"], 200)
        .world("2026-12-28T10:30:00Z");
    let source = backend.store(world).await;
    let since = Route {
        since: "2026-12-29T20:30:00Z".parse().unwrap(),
        ..route(2, "new.test", &["edge"])
    };
    let routes = vec![
        route(1, "site.test", &["app"]),
        since,
        route(3, "mac.test", &["mac"]),
    ];
    let reply = asked(&source, &ask(Period::Day, routes)).await;
    let site = one(&reply, 1);
    assert_eq!(values(&site.requests), [Some(0.0), Some(7.0)]);
    assert_eq!(reasons(&site.requests.current), [Reason::MissedScrapes]);
    assert_eq!(site.requests.change, None, "a tenth of the day is missing");
    // Its domain had seven requests before, which were another Route's.
    let new = one(&reply, 2);
    assert_eq!(values(&new.requests), [None, Some(2.0)]);
    assert_eq!(reasons(&new.requests.previous), [Reason::Absent]);
    assert_eq!(new.requests.change, None);
    let mac = one(&reply, 3);
    for both in [&mac.requests, &mac.failed] {
        assert_eq!(values(both), [None, None]);
        assert_eq!(reasons(&both.current), [Reason::MissedScrapes]);
    }
    let order: Vec<_> = reply.domains.found.iter().map(|one| one.id).collect();
    assert_eq!(order, [1, 2, 3], "what is not known is last");

    // The outage by itself: a gap while nothing is scraped, and no zero.
    let reply = asked(
        &source,
        &ask(Period::Day, vec![route(1, "site.test", &["app"])]),
    )
    .await;
    let [total, failed] = rows(&reply);
    for series in [total, failed] {
        let gap = (None, Coverage::Gap, vec![Reason::MissedScrapes]);
        assert_eq!(bucket(series, "2026-12-29T14:00:00Z"), gap);
    }
    let part = (Some(4.0), Coverage::Incomplete, vec![Reason::MissedScrapes]);
    assert_eq!(bucket(total, "2026-12-29T15:00:00Z"), part);
    let zero = (Some(0.0), Coverage::Complete, vec![]);
    assert_eq!(bucket(total, "2026-12-29T16:00:00Z"), zero);
}

#[tokio::test]
async fn a_request_to_a_route_counts_once_on_all_its_machines_and_handlers() {
    once(Backend::StandIn).await;
}

#[tokio::test]
async fn a_route_that_moved_keeps_its_requests() {
    moves(Backend::StandIn).await;
}

#[tokio::test]
async fn requests_to_routes_survive_a_caddy_that_begins_again() {
    beginnings_again(Backend::StandIn).await;
}

#[tokio::test]
async fn requests_to_routes_that_nobody_observed_are_gaps() {
    unobserved(Backend::StandIn).await;
}

/// The scenarios find the same in the Prometheus in `ORBIT_TEST_PROMETHEUS`.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn requests_to_routes_are_the_same_from_a_real_prometheus() {
    futures::join!(
        once(Backend::Prometheus),
        moves(Backend::Prometheus),
        beginnings_again(Backend::Prometheus),
        unobserved(Backend::Prometheus)
    );
}

/// At most fifty domains are listed, by failures, then requests, then name. All are in the sums, and however many there are, the
/// node asks as often.
#[tokio::test]
async fn fifty_of_51_domains_are_listed_and_all_are_counted() {
    let domain = |id: i64| format!("site-{id}.test");
    let mut fleet = Fleet::of(&["app"]);
    let time = at("2026-12-30T08:10:30Z");
    for id in 1..=51 {
        let all = usize::try_from(id).unwrap();
        fleet.send(time, all, &domain(id), &["app"], 200);
    }
    fleet.send(time, 2, &domain(7), &["app"], 500);
    fleet.send(time, 1, &domain(3), &["app"], 502);
    fleet.send(time, 1, &domain(9), &["app"], 599);
    let (url, queries) = stand_in(fleet.world("2026-12-28T10:30:00Z")).await;
    let source = Source { url, _server: None };
    let routes = (1..=51).map(|id| route(id, &domain(id), &["app"]));
    let query = ask(Period::Day, routes.collect());
    let reply = asked(&source, &query).await;
    let order: Vec<_> = reply.domains.found.iter().map(|one| one.id).collect();
    assert_eq!((order.len(), reply.domains.more), (50, true));
    assert_eq!(order[..5], [7, 9, 3, 51, 50]);
    assert!(!order.contains(&1), "the one with least is left out");
    assert_eq!(rows(&reply)[0].current.value, Some(1330.0));
    let many = std::mem::take(&mut *queries.lock().unwrap()).len();
    let few = ask(Period::Day, vec![route(1, &domain(1), &["app"])]);
    let reply = asked(&source, &few).await;
    assert_eq!((reply.domains.found.len(), reply.domains.more), (1, false));
    assert_eq!(rows(&reply)[0].current.value, Some(1.0));
    let asked = queries.lock().unwrap();
    assert_eq!(asked.len(), many);
    // The question decides which series are read at all.
    let counters = asked.iter().filter(|query| query.contains("caddy_http"));
    assert!(counters.clone().count() > 2);
    for query in counters {
        assert!(query.contains("host=~\"site-1[.]test\""), "{query}");
    }
}

/// However Prometheus fails, and however much is asked, the answer has every bucket and says why there is nothing in it.
#[tokio::test]
async fn a_failing_prometheus_leaves_the_requests_to_routes_as_gaps() {
    let gone = Source {
        url: "http://127.0.0.1:1".into(),
        _server: None,
    };
    let reply = asked(&gone, &ask(Period::Week, published())).await;
    assert_eq!(rows(&reply)[1].buckets.len(), 56);
    assert!(reply.counts().all(|one| one.value.is_none()));
    assert_eq!(reply.domains.reasons, BTreeSet::from([Reason::Unavailable]));
    let routes = 0..=i64::try_from(MAX_ROUTES).unwrap();
    let routes = routes.map(|id| route(id, &format!("site-{id}.test"), &["app"]));
    let reply = asked(&gone, &ask(Period::Day, routes.collect())).await;
    assert_eq!(reply.domains.reasons, BTreeSet::from([Reason::TooLarge]));
    let reply = asked(&gone, &ask(Period::Day, Vec::new())).await;
    assert_eq!((reply.series.len(), reply.counts().count()), (0, 0));
    assert_eq!(reply.domains, wire::Domains::default());

    // The failures alone cannot be read: the requests stay.
    async fn refuse(
        Params(p): Parameters,
        State(url): State<String>,
    ) -> Result<String, StatusCode> {
        let asked = p.get("query").or_else(|| p.get("match[]")).unwrap();
        if asked.contains(DURATIONS) {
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
    let fleet = Fleet::of(&["edge", "router", "app"]);
    let fleet = fleet.sends("2026-12-30T08:10:30Z", 3, SHOP, &["edge"], 500);
    let (url, _) = stand_in(fleet.world("2026-12-28T10:30:00Z")).await;
    let router = Router::new()
        .route("/api/v1/{*path}", get(refuse))
        .with_state(url);
    let source = Source {
        url: serve(router).await,
        _server: None,
    };
    let reply = asked(&source, &ask(Period::Day, published())).await;
    let [total, failed] = rows(&reply);
    assert_eq!(
        (total.current.value, failed.current.value),
        (Some(3.0), None)
    );
    assert_eq!(reasons(&failed.current), [Reason::Unavailable]);
    assert_eq!(reply.domains.reasons, BTreeSet::from([Reason::Unavailable]));
    assert_eq!(
        (reply.domains.found.len(), reply.domains.found[0].id),
        (3, 1)
    );
}

/// A month of 90 domains on three machines that begin again thirty times a day, from a real Prometheus: every request is found once
/// in every period, and well within the time that an answer may take.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn a_month_of_ninety_domains_is_read_in_time_from_a_real_prometheus() {
    let start = "2026-11-30T22:00:00Z";
    let mut fleet = Fleet::of(&["edge", "router", "app"]);
    fleet.plain = true;
    // The same numbers in every run.
    let mut seed = 7_u64;
    let mut dice = move |sides: u64| {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (seed >> 33) % sides
    };
    let routes: Vec<_> = (0..90)
        .map(|id| match id % 3 {
            0 => route(id, &format!("site-{id}.example"), &["edge"]),
            _ => route(id, &format!("feature-{id}.shop.test"), &["router", "app"]),
        })
        .collect();
    let mut sent: Vec<(i64, usize, bool)> = Vec::new();
    for minute in (at(start)..at(NOW) - 120).step_by(60) {
        // Just after a scrape, so that nothing is lost.
        for machine in ["edge", "router", "app"] {
            if dice(48) == 0 {
                fleet.load(machine, minute + 18);
            }
        }
        for (id, route) in routes.iter().enumerate() {
            if dice(4) == 0 {
                let count = 1 + dice(3) as usize;
                let failed = dice(20) == 0;
                let code = if failed { 502 } else { 200 };
                let way: &[&str] = if id % 3 == 0 {
                    &["edge"]
                } else {
                    &["router", "app"]
                };
                fleet.send(minute + 30, count, &route.domain, way, code);
                sent.extend(std::iter::repeat_n((minute + 30, id, failed), count));
            }
        }
    }
    let source = Backend::Prometheus.store(fleet.world(start)).await;
    for period in [Period::Month, Period::Week, Period::Day] {
        let query = ask(period, routes.clone());
        let began = std::time::Instant::now();
        let reply = answer(&source.url, &query, orbit_proto::dashboard::BUDGET).await;
        let took = began.elapsed();
        println!("{period:?}: {} requests in {took:?}", sent.len());
        assert_eq!(reply.fault(&query), None);
        assert!(took < Duration::from_secs(5), "{period:?} took {took:?}");
        let window = query.current();
        // A request counts in the minute of the scrape that has it, which begins up to a minute later.
        let inside = |t: i64| {
            let seen = (t + 43).div_euclid(60) * 60;
            seen >= window.start.timestamp() && seen < window.end.timestamp()
        };
        let all = sent.iter().filter(|(t, ..)| inside(*t));
        let failed = all.clone().filter(|(.., failed)| *failed).count();
        let [total, broken] = rows(&reply);
        assert_eq!(total.current.value, Some(all.clone().count() as f64));
        assert_eq!(broken.current.value, Some(failed as f64));
        assert_eq!((reply.domains.found.len(), reply.domains.more), (50, true));
        for one in &reply.domains.found {
            let own = all.clone().filter(|(_, id, _)| *id as i64 == one.id);
            assert_eq!(one.requests.current.value, Some(own.count() as f64));
        }
    }
}
