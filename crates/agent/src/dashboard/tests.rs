use std::{
    collections::BTreeMap,
    fmt::Write as _,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router, extract::Query as Params, extract::State, http::StatusCode, routing::get,
};
use orbit_proto::dashboard::{Coverage, Machine, Period, Reach, Scope, Series};
use regex::Regex;
use serde_json::{Value, json};
use uuid::Uuid;

use super::*;

const NOW: &str = "2026-12-30T10:42:05Z";
const DEPLOYS: &str = "orbit_production_deploys_total";
const OPERATIONS: &str = "orbit_operations_total";
const EPOCH: &str = "orbit_counter_epoch_start_timestamp_seconds";
const PATIENCE: Duration = Duration::from_secs(60);

fn at(text: &str) -> i64 {
    text.parse::<DateTime<Utc>>().unwrap().timestamp()
}

fn query(scope: Scope, period: Period) -> Query {
    Query {
        scope,
        epoch: LATER,
        reach: match scope {
            Scope::Project { id } => Reach {
                projects: vec![id],
                ..Reach::default()
            },
            Scope::Node { id } => Reach {
                machines: vec![machine(id, "app-dev", 9)],
                ..Reach::default()
            },
            Scope::Granted => Reach::default(),
        },
        end: NOW.parse().unwrap(),
        period,
    }
}

/// A machine at `10.44.0.<host>` that was there all along.
fn machine(id: Uuid, name: &str, host: u8) -> Machine {
    Machine {
        id,
        name: name.into(),
        address: Some([10, 44, 0, host].into()),
        since: DateTime::UNIX_EPOCH,
    }
}

const PROJECT: Scope = Scope::Project { id: 7 };
const NODE: Scope = Scope::Node {
    id: Uuid::from_u128(9),
};

/// The epochs of the Hub's counters before and after a restore.
const EARLIER: Uuid = Uuid::from_u128(0xe1);
const LATER: Uuid = Uuid::from_u128(0xe2);

mod databases;
mod kinds;
mod machines;
mod processes;
mod projects;
mod reach;
mod routes;
mod runs;

/// What Prometheus stored: the samples of each series, by time.
#[derive(Clone, Default)]
struct World {
    scrapes: Vec<i64>,
    series: Vec<(String, Vec<(i64, f64)>)>,
}

impl World {
    /// Scrapes once a minute, 17 seconds past it, from `start` until past [`NOW`], except while `down`.
    fn new(start: &str, down: impl Fn(i64) -> bool) -> Self {
        let scrapes = (at(start) + 17..at(NOW) + 120).step_by(60);
        Self {
            scrapes: scrapes.filter(|t| !down(*t)).collect(),
            series: Vec::new(),
        }
    }

    /// Adds a series whose samples `value` gives, none where it was not there.
    fn with(self, name: &str, labels: &str, value: impl Fn(i64) -> Option<f64>) -> Self {
        self.of("event-counters\",instance=\"hub", name, labels, value)
    }

    /// As [`Self::with`], of the exporter of a machine.
    fn exports(self, name: &str, labels: &str, value: impl Fn(i64) -> Option<f64>) -> Self {
        self.of("node_exporter", name, labels, value)
    }

    fn of(
        mut self,
        job: &str,
        name: &str,
        labels: &str,
        value: impl Fn(i64) -> Option<f64>,
    ) -> Self {
        let samples = self.scrapes.iter().filter_map(|&t| Some((t, value(t)?)));
        // The scenarios call the epochs `e1` and `e2`.
        let labels = labels
            .replace("\"e1\"", &format!("\"{}\"", EARLIER.simple()))
            .replace("\"e2\"", &format!("\"{}\"", LATER.simple()));
        let name = format!("{name}{{job=\"{job}\",{labels}}}");
        self.series.push((name, samples.collect()));
        self
    }

    /// The counters of one epoch that lasts through all scrapes.
    fn one_epoch(self) -> Self {
        self.with(EPOCH, "epoch=\"e2\"", |_| Some(1.0))
    }

    /// The labels and samples of the series that `selector` finds, as Prometheus matches labels: all of a value.
    fn select(&self, selector: &str) -> Vec<&(String, Vec<(i64, f64)>)> {
        let (name, labels) = selector.split_once('{').unwrap();
        let labels = labels.trim_end_matches('}').split(',');
        let labels: Vec<_> = labels
            .map(|label| {
                let one = |by| Some((label.split_once(by)?, by == "=~"));
                match one("=~").or_else(|| one("!~")) {
                    None => (label, None),
                    Some(((name, pattern), is)) => (name, Some((whole_value(pattern), is))),
                }
            })
            .collect();
        let matches = |series: &str| {
            let (own, rest) = series.split_once('{').unwrap();
            if own != name {
                return false;
            }
            let own_labels: Vec<_> = rest.trim_end_matches('}').split(',').collect();
            labels.iter().all(|(label, pattern)| match pattern {
                // An empty value is that of a label that is not there.
                None => match label.strip_suffix("=\"\"") {
                    Some(name) => {
                        let (name, is) = match name.strip_suffix('!') {
                            Some(name) => (name, true),
                            None => (name, false),
                        };
                        let name = format!("{name}=");
                        own_labels.iter().any(|own| own.starts_with(&name)) == is
                    }
                    None => own_labels.contains(label),
                },
                Some((pattern, is)) => {
                    let found = own_labels.iter().any(|own| {
                        let value = own.strip_prefix(label).and_then(|v| v.strip_prefix('='));
                        value.is_some_and(|value| pattern.is_match(value))
                    });
                    found == *is
                }
            })
        };
        self.series
            .iter()
            .filter(|(series, _)| matches(series))
            .collect()
    }

    fn open_metrics(&self) -> String {
        let mut text = String::new();
        for (name, kind) in [
            ("orbit_production_deploys", "counter"),
            ("orbit_operations", "counter"),
            (EPOCH, "gauge"),
        ] {
            writeln!(text, "# TYPE {name} {kind}").unwrap();
            for (series, samples) in self.series.iter().filter(|(s, _)| s.starts_with(name)) {
                for (t, value) in samples {
                    writeln!(text, "{series} {value} {t}").unwrap();
                }
            }
        }
        let mut others: Vec<_> = self.series.iter().collect();
        others.retain(|(series, _)| {
            let known = ["orbit_production_deploys", "orbit_operations", EPOCH];
            !known.iter().any(|name| series.starts_with(name))
        });
        others.sort_by_key(|(series, _)| series.split('{').next().unwrap().to_owned());
        for family in others.chunk_by(|(a, _), (b, _)| a.split('{').next() == b.split('{').next()) {
            let name = family[0].0.split('{').next().unwrap();
            writeln!(text, "# TYPE {name} unknown").unwrap();
            for (series, samples) in family {
                for (t, value) in samples {
                    writeln!(text, "{series} {value} {t}").unwrap();
                }
            }
        }
        text + "# EOF\n"
    }
}

/// Finds a quoted value that is all of `pattern`. Each is read once: a query has many hours.
fn whole_value(pattern: &str) -> Regex {
    static READ: Mutex<Option<HashMap<String, Regex>>> = Mutex::new(None);
    let mut read = READ.lock().unwrap();
    let read = read.get_or_insert_default().entry(pattern.to_owned());
    let found = read.or_insert_with(|| {
        let pattern = pattern.trim_matches('"');
        Regex::new(&format!("^\"(?:{pattern})\"$")).unwrap()
    });
    found.clone()
}

/// The samples in the `range` milliseconds up to `t`, without the one at its start. Prometheus has taken them on whole seconds.
fn within(samples: &[(i64, f64)], t: i64, range: i64) -> &[(i64, f64)] {
    let from = samples.partition_point(|(at, _)| at * 1000 <= t - range);
    &samples[from..samples.partition_point(|(at, _)| at * 1000 <= t).max(from)]
}

fn resets(samples: &[(i64, f64)]) -> usize {
    samples.windows(2).filter(|w| w[1].1 < w[0].1).count()
}

/// `increase` as Prometheus 3 extrapolates it.
fn increase(samples: &[(i64, f64)], t: i64, range: i64) -> Option<f64> {
    let [first, .., last] = samples else {
        return None;
    };
    let lost: f64 = samples
        .windows(2)
        .filter(|w| w[1].1 < w[0].1)
        .map(|w| w[0].1)
        .sum();
    let delta = last.1 - first.1 + lost;
    let sampled = ((last.0 - first.0) * 1000) as f64;
    let between = sampled / (samples.len() - 1) as f64;
    let edge = |gap: i64| {
        let gap = gap as f64;
        if gap >= between * 1.1 {
            between / 2.0
        } else {
            gap
        }
    };
    let mut start = edge(first.0 * 1000 - (t - range));
    if delta > 0.0 {
        start = start.min(sampled * first.1 / delta);
    }
    Some(delta * (sampled + start + edge(t - last.0 * 1000)) / sampled)
}

/// What a function makes of the samples of one series.
type Reading<'a> = dyn Fn(&[(i64, f64)]) -> Option<f64> + 'a;

/// The parts of `expression` in the places of `form`, if it has that form. Each is read once: a query has many hours.
fn parts(expression: &str, form: &'static str) -> Option<Vec<String>> {
    type Read = HashMap<(String, &'static str), Option<Vec<String>>>;
    static READ: Mutex<Option<Read>> = Mutex::new(None);
    let mut read = READ.lock().unwrap();
    let read = read.get_or_insert_default();
    let parse = || {
        let pattern = regex::escape(form)
            .replace("LABEL", r"([\w, ]+)")
            .replace("SERIES", r"(\w+\{[^}]*\})")
            .replace("HOUR", r"(increase.+?)")
            .replace("N", r"(\d+)");
        let found = Regex::new(&format!("^{pattern}$")).unwrap();
        let found = found.captures(expression)?;
        let parts = found.iter().skip(1);
        Some(parts.map(|p| p.unwrap().as_str().to_owned()).collect())
    };
    let key = (expression.to_owned(), form);
    read.entry(key).or_insert_with(parse).clone()
}

/// What each series of a histogram went up in the `length` of the hour that `expression` is about, up to `t`: nothing when its
/// count went back, or when the hour has a minute that no scrape is near.
fn measured<'a>(world: &'a World, expression: &str, t: i64, length: i64) -> Vec<(&'a str, f64)> {
    let number = |text: &str| text.parse::<i64>().unwrap();
    let range = length + 60_000;
    let (own, seen) = expression
        .split_once(" and on () ")
        .unwrap_or((expression, ""));
    if let Some((minutes, all)) = seen.rsplit_once(" >= ") {
        assert_eq!(number(all), length / 60_000);
        let minutes = evaluate(world, minutes, t);
        if minutes.iter().all(|(.., seen)| *seen < number(all) as f64) {
            return Vec::new();
        }
    } else {
        assert!(length < 60_000, "{expression}");
    }
    let form = "increase(SERIES[Nms]) unless ignoring (le) resets(SERIES[Nms]) > 0";
    let p = parts(own, form).unwrap_or_else(|| panic!("no hour of a window: {own}"));
    assert_eq!((number(&p[1]), number(&p[3])), (range, range));
    // The labels of a series but for the name and the bound.
    let whose = |series: &str| {
        let (_, labels) = series.split_once('{').unwrap();
        let labels = labels.trim_end_matches('}').split(',');
        let labels = labels.filter(|label| !label.starts_with("le="));
        labels.map(str::to_owned).collect::<BTreeSet<_>>()
    };
    let back = world.select(&p[2]).into_iter();
    let back = back.filter(|(_, samples)| resets(within(samples, t, range)) > 0);
    let back: Vec<_> = back.map(|(series, _)| whose(series)).collect();
    let found = world
        .select(&p[0])
        .into_iter()
        .filter_map(|(series, samples)| {
            let value = increase(within(samples, t, range), t, range)?;
            let value = value * length as f64 / range as f64;
            (back.is_empty() || !back.contains(&whose(series))).then_some((&**series, value))
        });
    found.collect()
}

/// What a fixed query finds at `t`, by group. A query of any other form is none of this module's.
fn evaluate(world: &World, expression: &str, t: i64) -> Vec<(String, String, f64)> {
    // Several queries in one: each says in a label which it is.
    if let Some(parts) = expression.strip_prefix("label_replace(") {
        let parts = parts.split(" or label_replace(");
        let found = parts.flat_map(|part| {
            let (own, label) = part.rsplit_once(", \"part\", \"").unwrap();
            let label = label.strip_suffix("\", \"\", \"\")").unwrap();
            // One that is read at a time of its own, and shown at a single step.
            let found = match own.strip_prefix("last_over_time((") {
                None => evaluate(world, own, t),
                Some(alone) => {
                    let (own, times) = alone.split_once(")[1ms:1ms] @ ").unwrap();
                    let (at, step) = times.split_once(") and on() (vector(time()) == ").unwrap();
                    let time = |text: &str| (text.parse::<f64>().unwrap() * 1000.0).round() as i64;
                    if time(step.strip_suffix(')').unwrap()) == t {
                        evaluate(world, own, time(at))
                    } else {
                        Vec::new()
                    }
                }
            };
            let found = found.into_iter();
            found.map(move |(names, group, value)| {
                if names.is_empty() {
                    ("part".to_owned(), label.to_owned(), value)
                } else {
                    (format!("{names}, part"), format!("{group}\n{label}"), value)
                }
            })
        });
        return found.collect();
    }
    // One that leaves out the hours without anything.
    if let Some(all) = expression.strip_suffix(" * 3600000 / 3660000 > 0") {
        let all = evaluate(world, &format!("{all} * 3600000 / 3660000"), t);
        return all.into_iter().filter(|(.., value)| *value > 0.0).collect();
    }
    let form = |form: &'static str| parts(expression, form);
    let number = |text: &str| text.parse::<i64>().unwrap();
    let label = |series: &str, name: &str| {
        let labels = series
            .split(['{', ',', '}'])
            .filter_map(|l| l.split_once('='));
        let mut value = |name: &str| {
            let (_, value) = labels.clone().find(|(own, _)| *own == name).unwrap();
            value.trim_matches('"').to_owned()
        };
        let values: Vec<_> = name.split(", ").map(&mut value).collect();
        values.join("\n")
    };
    // Adds up by group what `of` finds in the samples of each series.
    let grouped = |group: &str, selector: &str, of: &Reading| {
        let mut sums: Vec<(String, String, f64)> = Vec::new();
        for (series, samples) in world.select(selector) {
            let Some(value) = of(samples) else { continue };
            let own = if group.is_empty() {
                String::new()
            } else {
                label(series, group)
            };
            match sums.iter_mut().find(|(_, seen, _)| *seen == own) {
                Some((_, _, sum)) => *sum += value,
                None => sums.push((group.to_owned(), own, value)),
            }
        }
        sums
    };
    if let Some(p) =
        form("sum by (LABEL) (increase(SERIES[Nms]) unless resets(SERIES[Nms]) > 0) * N / N")
    {
        assert_eq!((&p[1], &p[2], &p[2]), (&p[3], &p[4], &p[6]));
        let range = number(&p[2]);
        let mut sums = grouped(&p[0], &p[1], &|samples| {
            let samples = within(samples, t, range);
            increase(samples, t, range).filter(|_| resets(samples) == 0)
        });
        for (_, _, sum) in &mut sums {
            *sum = *sum * number(&p[5]) as f64 / range as f64;
        }
        return sums;
    }
    // All hours of a window in one number: the whole ones, and then the one it ends in.
    if let Some(p) = form(
        "sum by (LABEL) (label_replace(sum_over_time((HOUR)[Nms:3600000ms] offset Nms) * 3600000 / 3660000, \"span\", \"hours\", \"\", \"\") or (HOUR) * N / N)",
    ) {
        let (hour, last) = (3_600_000, number(&p[3]));
        assert_eq!((t - last) % hour, 0);
        assert_eq!((number(&p[5]), number(&p[6])), (last, last + 60_000));
        let whole = (0..number(&p[2]) / hour).map(|ago| (&p[1], t - last - ago * hour, hour));
        let mut sums: BTreeMap<String, f64> = BTreeMap::new();
        for (own, at, length) in whole.chain([(&p[4], t, last)]) {
            for (series, value) in measured(world, own, at, length) {
                *sums.entry(label(series, &p[0])).or_default() += value;
            }
        }
        let sums = sums.into_iter();
        return sums.map(|(own, sum)| (p[0].clone(), own, sum)).collect();
    }
    if let Some(p) = form("count by (LABEL) (resets(SERIES[Nms]) > 0)") {
        return grouped(&p[0], &p[1], &|samples| {
            (resets(within(samples, t, number(&p[2]))) > 0).then_some(1.0)
        });
    }
    if let Some(p) = form(
        "count by (LABEL) (min_over_time(SERIES[Nms]) > 0 unless last_over_time(SERIES[Nms] offset Nms))",
    ) {
        return grouped(&p[0], &p[1], &|samples| {
            let own = within(samples, t, number(&p[2]));
            let least = own.iter().map(|(_, value)| *value).reduce(f64::min)?;
            let before = within(samples, t - number(&p[5]), number(&p[4]));
            (least > 0.0 && before.is_empty()).then_some(1.0)
        });
    }
    // Two counts of scrapes added up: without one of them there is no sum.
    let scrapes = |samples: &[(i64, f64)], p: &[String]| {
        let whole = within(samples, t - number(&p[1]), number(&p[0])).len();
        (whole as f64, within(samples, t, number(&p[3])).len() as f64)
    };
    let both = |whole: f64, last: f64| (whole > 0.0 && last > 0.0).then_some(whole + last);
    if let Some(p) =
        form("sum(count_over_time(SERIES[Nms] offset Nms)) + sum(count_over_time(SERIES[Nms]))")
    {
        assert_eq!(p[0], p[3]);
        let counts = world.select(&p[0]).into_iter();
        let counts = counts.map(|(_, samples)| scrapes(samples, &p[1..]));
        let (whole, last) = counts.fold((0.0, 0.0), |sum, one| (sum.0 + one.0, sum.1 + one.1));
        let sum = both(whole, last);
        return Vec::from_iter(sum.map(|sum| (String::new(), String::new(), sum)));
    }
    if let Some(p) = form(
        "max by (LABEL) (count_over_time(SERIES[Nms] offset Nms)) + max by (LABEL) (count_over_time(SERIES[Nms]))",
    ) {
        assert_eq!((&p[0], &p[1]), (&p[4], &p[5]));
        let mut most: HashMap<String, (f64, f64)> = HashMap::new();
        for (series, samples) in world.select(&p[1]) {
            let parts = [&p[1..4], &p[5..]].concat();
            let one = scrapes(samples, &parts[1..]);
            let most = most.entry(label(series, &p[0])).or_default();
            *most = (most.0.max(one.0), most.1.max(one.1));
        }
        let sums = most.into_iter();
        let sums = sums.filter_map(|(own, (w, l))| Some((p[0].clone(), own, both(w, l)?)));
        return sums.collect();
    }
    if let Some(p) = form("count by (LABEL) (count_over_time(SERIES[Nms]))") {
        return grouped(&p[0], &p[1], &|samples| {
            (!within(samples, t, number(&p[2])).is_empty()).then_some(1.0)
        });
    }
    if let Some(p) = form("count_over_time(count(last_over_time(SERIES[5m]))[Nms:60s])") {
        let series = world.select(&p[0]);
        let seen = |minute: i64| {
            series
                .iter()
                .any(|(_, s)| !within(s, minute, 300_000).is_empty())
        };
        let start = (t - number(&p[1])).div_euclid(60_000) + 1;
        let minutes = (start..=t.div_euclid(60_000)).map(|minute| minute * 60_000);
        let count = minutes.filter(|m| seen(*m)).count();
        return Vec::from_iter((count > 0).then(|| (String::new(), String::new(), count as f64)));
    }
    if let Some(p) = form("sum(count_over_time(SERIES[Nms]))") {
        let counts = world.select(&p[0]).into_iter();
        let counts = counts.map(|(_, samples)| within(samples, t, number(&p[1])).len());
        let count = counts.sum::<usize>();
        return Vec::from_iter((count > 0).then(|| (String::new(), String::new(), count as f64)));
    }
    if let Some(p) = form("max(timestamp(SERIES))") {
        let newest = world.select(&p[0]).into_iter();
        let newest = newest
            .filter_map(|(_, s)| Some(within(s, t, 300_000).last()?.0))
            .max();
        return Vec::from_iter(newest.map(|at| (String::new(), String::new(), at as f64)));
    }
    if let Some(found) = runs::evaluate(world, expression, t) {
        return found;
    }
    if let Some(found) = processes::evaluate(world, expression, t) {
        return found;
    }
    if let Some(found) = routes::evaluate(world, expression, t) {
        return found;
    }
    if let Some(found) = databases::evaluate(world, expression, t) {
        return found;
    }
    machines::evaluate(world, expression, t)
        .unwrap_or_else(|| panic!("not one of the fixed queries: {expression}"))
}

/// A server that only answers `GET`, and what it was asked.
async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    url
}

type Asked = Arc<Mutex<Vec<String>>>;
type Parameters = Params<HashMap<String, String>>;

/// A Prometheus that stored `world`.
async fn stand_in(world: World) -> (String, Asked) {
    async fn series(
        State((world, asked)): State<(Arc<World>, Asked)>,
        Params(p): Parameters,
    ) -> Json<Value> {
        asked.lock().unwrap().push(p["match[]"].clone());
        let limit = p["limit"].parse().unwrap();
        let time = |name: &str| (p[name].parse::<f64>().unwrap() * 1000.0).round() as i64;
        let (start, end) = (time("start"), time("end"));
        let found = world.select(&p["match[]"]).into_iter();
        let found = found.filter(|(_, samples)| !within(samples, end, end - start).is_empty());
        let found = found.take(limit);
        Json(
            json!({"status": "success", "data": found.map(|(name, _)| json!({"series": name})).collect::<Vec<_>>()}),
        )
    }
    async fn range(
        State((world, asked)): State<(Arc<World>, Asked)>,
        Params(p): Parameters,
    ) -> Json<Value> {
        asked.lock().unwrap().push(p["query"].clone());
        let time = |name: &str| (p[name].parse::<f64>().unwrap() * 1000.0).round() as i64;
        let mut lines: HashMap<(String, String), Vec<Value>> = HashMap::new();
        for t in (time("start")..=time("end")).step_by(usize::try_from(time("step")).unwrap()) {
            for (label, group, value) in evaluate(&world, &p["query"], t) {
                let line = lines.entry((label, group)).or_default();
                line.push(json!([t as f64 / 1000.0, value.to_string()]));
            }
        }
        let result = lines.into_iter().map(|((label, group), values)| {
            let metric = if label.is_empty() {
                json!({})
            } else {
                json!(
                    Iterator::zip(label.split(", "), group.split('\n')).collect::<HashMap<_, _>>()
                )
            };
            json!({"metric": metric, "values": values})
        });
        Json(
            json!({"status": "success", "data": {"resultType": "matrix", "result": result.collect::<Vec<_>>()}}),
        )
    }
    let asked = Asked::default();
    let router = Router::new()
        .route("/api/v1/series", get(series))
        .route("/api/v1/query_range", get(range))
        .with_state((Arc::new(world), Arc::clone(&asked)));
    (serve(router).await, asked)
}

/// Where the scenarios read their samples from: the stand-in, or the Prometheus in `ORBIT_TEST_PROMETHEUS`.
#[derive(Clone, Copy)]
enum Backend {
    StandIn,
    Prometheus,
}

/// Something that answers as Prometheus does, until it is dropped.
struct Source {
    url: String,
    _server: Option<(Server, tempfile::TempDir)>,
}

struct Server(std::process::Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Source {
    async fn ask(&self, query: &Query) -> Reply {
        answer(&self.url, query, PATIENCE).await
    }
}

impl Backend {
    async fn store(self, world: World) -> Source {
        match self {
            Self::StandIn => Source {
                url: stand_in(world).await.0,
                _server: None,
            },
            Self::Prometheus => prometheus(&world).await,
        }
    }
}

/// The stand-in with the samples of `world`, which fails every query that has `fails` in it.
async fn broken(world: World, fails: &'static str) -> Source {
    let (inner, _) = stand_in(world).await;
    let client = hardened_client(PATIENCE, PATIENCE).build().unwrap();
    let partly = get(async move |uri: axum::http::Uri, Params(p): Parameters| {
        if p.get("query").is_some_and(|query| query.contains(fails)) {
            return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
        }
        let answer = client.get(format!("{inner}{uri}")).send().await.unwrap();
        (StatusCode::OK, answer.bytes().await.unwrap().to_vec())
    });
    Source {
        url: serve(Router::new().fallback(partly)).await,
        _server: None,
    }
}

/// A real Prometheus that has the samples of `world`.
async fn prometheus(world: &World) -> Source {
    let bin = std::env::var("ORBIT_TEST_PROMETHEUS").expect("a Prometheus release folder");
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).display().to_string();
    std::fs::write(path("samples"), world.open_metrics()).unwrap();
    std::fs::write(path("config"), "global: {}\n").unwrap();
    let made = std::process::Command::new(format!("{bin}/promtool"))
        .args(["tsdb", "create-blocks-from", "openmetrics"])
        .args(["--max-block-duration=31d", "--quiet"])
        .args([path("samples"), path("data")])
        .output()
        .unwrap();
    assert!(made.status.success(), "{made:?}");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = port.local_addr().unwrap().to_string();
    drop(port);
    let server = std::process::Command::new(format!("{bin}/prometheus"))
        .arg(format!("--config.file={}", path("config")))
        .arg(format!("--storage.tsdb.path={}", path("data")))
        .arg("--storage.tsdb.retention.time=3650d")
        .arg(format!("--web.listen-address={address}"))
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let server = Server(server);
    let url = format!("http://{address}");
    let client = hardened_client(PATIENCE, PATIENCE).build().unwrap();
    for _ in 0..300 {
        let ready = client.get(format!("{url}/-/ready")).send().await;
        if ready.is_ok_and(|answer| answer.status() == StatusCode::OK) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Source {
        url,
        _server: Some((server, dir)),
    }
}

fn group<'a>(reply: &'a Reply, name: &str) -> &'a Series {
    let found = reply.series.iter().find(|one| one.group == name);
    found.unwrap()
}

fn near(value: Option<f64>, expected: f64) -> bool {
    value.is_some_and(|value| (value - expected).abs() < 1e-4)
}

/// The value and reasons of the bucket of `series` that starts at `start`.
fn bucket(series: &Series, start: &str) -> (Option<f64>, Coverage, Vec<Reason>) {
    let start: DateTime<Utc> = start.parse().unwrap();
    let found = series.buckets.iter().find(|b| b.window.start == start);
    let count = &found.unwrap().count;
    (
        count.value,
        count.coverage,
        count.reasons.iter().copied().collect(),
    )
}

/// Every period has all of its buckets. Both windows end at the same point of their last bucket, and what the node adds up
/// over them compares.
async fn windows(backend: Backend) {
    // One deploy every ten minutes since long ago, two while the current day runs.
    let since = at("2026-10-31T00:00:00Z");
    let deploys = move |t: i64| {
        let doubled = (t - at("2026-12-29T11:00:00Z")).max(0) / 600;
        Some((1000 + (t - since) / 600 + doubled) as f64)
    };
    let world = World::new("2026-10-31T00:00:00Z", |_| false)
        .one_epoch()
        .with(
            DEPLOYS,
            "epoch=\"e2\",project_id=\"7\",result=\"succeeded\"",
            deploys,
        )
        .with(
            DEPLOYS,
            "epoch=\"e2\",project_id=\"7\",result=\"failed\"",
            |_| Some(0.0),
        );
    let source = backend.store(world).await;
    for (period, buckets, step, before, from) in [
        (
            Period::Day,
            24,
            1,
            "2026-12-28T11:00:00Z",
            "2026-12-29T11:00:00Z",
        ),
        (
            Period::Week,
            56,
            3,
            "2026-12-16T12:00:00Z",
            "2026-12-23T12:00:00Z",
        ),
        (
            Period::Month,
            30,
            24,
            "2026-11-01T00:00:00Z",
            "2026-12-01T00:00:00Z",
        ),
    ] {
        let query = query(PROJECT, period);
        let reply = source.ask(&query).await;
        assert_eq!(reply.fault(&query), None);
        let time = |text: &str| text.parse::<DateTime<Utc>>().unwrap();
        // Both windows end at the same point of their last bucket, a period apart.
        let end = time(NOW);
        assert_eq!(
            reply.current,
            Window {
                start: time(from),
                end
            }
        );
        let length = time(from) - time(before);
        assert_eq!(
            reply.previous,
            Window {
                start: time(before),
                end: end - length
            }
        );
        assert_eq!(reply.newest_scrape, Some(time("2026-12-30T10:41:17Z")));

        let series = group(&reply, "succeeded");
        assert_eq!(series.buckets.len(), buckets, "{period:?}");
        for (i, bucket) in series.buckets.iter().enumerate() {
            let start = time(from) + TimeDelta::hours(step) * i32::try_from(i).unwrap();
            let last = i + 1 == buckets;
            let whole = start + TimeDelta::hours(step);
            assert_eq!(
                bucket.window,
                Window {
                    start,
                    end: if last { end } else { whole }
                }
            );
            assert_eq!(bucket.partial, last, "{period:?} {i}");
            assert_eq!(
                bucket.count.coverage,
                Coverage::Complete,
                "{period:?} {i}: {bucket:?}"
            );
        }
        // The totals are what the node added up, with their fractions.
        let sum: f64 = series.buckets.iter().filter_map(|b| b.count.value).sum();
        assert!(near(series.current.value, sum));
        let counted = |window: Window| {
            let seen = |t: DateTime<Utc>| deploys(t.timestamp()).unwrap();
            seen(window.end) - seen(window.start)
        };
        let (now, then) = (
            series.current.value.unwrap(),
            series.previous.value.unwrap(),
        );
        assert!(
            (now - counted(reply.current)).abs() < 1.5,
            "{period:?} {now}"
        );
        assert!(
            (then - counted(reply.previous)).abs() < 1.5,
            "{period:?} {then}"
        );
        let change = series.change.unwrap();
        assert!(near(Some(change.difference), now - then));
        assert!(near(change.ratio, now / then - 1.0));

        // A counter that stood at zero all along did count nothing, and that has no share.
        let failed = group(&reply, "failed");
        assert_eq!(failed.current.value, Some(0.0));
        assert_eq!(failed.change.unwrap().ratio, None);
    }
}

/// One day with everything that keeps a bucket from being complete, after a complete one. A node keeps its identity over a
/// restore, so what it counted in both epochs is its own.
async fn gaps(backend: Backend) {
    let steps = |changes: &[(&str, f64)], t: i64| {
        let past = changes.iter().rfind(|(from, _)| t >= at(from));
        past.map(|(_, value)| *value)
    };
    let missed = at("2026-12-29T14:20:17Z");
    let down = at("2026-12-29T16:10:00Z")..at("2026-12-29T16:25:00Z");
    let restore = at("2026-12-29T20:30:00Z");
    let world = World::new("2026-12-28T09:00:00Z", |t| t == missed || down.contains(&t))
        .with(EPOCH, "epoch=\"e1\"", |t| (t < restore).then_some(1.0))
        .with(EPOCH, "epoch=\"e2\"", |t| (t >= restore).then_some(2.0))
        .with(
            OPERATIONS,
            "epoch=\"e1\",kind=\"node.converge\",node=\"00000000-0000-0000-0000-000000000009\",status=\"succeeded\"",
            |t| {
                let changes = [
                    ("2026-12-28T00:00:00Z", 50.0),
                    // First seen by the scrape right after the hour: it belongs to neither hour alone.
                    ("2026-12-29T13:00:10Z", 51.0),
                    ("2026-12-29T14:30:00Z", 53.0),
                    // During the hole.
                    ("2026-12-29T16:15:00Z", 60.0),
                ];
                steps(&changes, t).filter(|_| t < restore)
            },
        )
        // The restored counter starts at zero, and one that does not start there brings a balance.
        .with(
            OPERATIONS,
            "epoch=\"e2\",kind=\"node.converge\",node=\"00000000-0000-0000-0000-000000000009\",status=\"succeeded\"",
            |t| {
                steps(
                    &[("2026-12-29T20:30:00Z", 0.0), ("2026-12-29T20:40:00Z", 2.0)],
                    t,
                )
            },
        )
        .with(
            OPERATIONS,
            "epoch=\"e2\",kind=\"node.converge\",node=\"00000000-0000-0000-0000-000000000009\",status=\"failed\"",
            |t| {
                steps(
                    &[
                        ("2026-12-29T20:30:00Z", 500.0),
                        ("2026-12-29T20:45:00Z", 501.0),
                    ],
                    t,
                )
            },
        )
        .with(
            OPERATIONS,
            "epoch=\"e1\",kind=\"node.converge\",node=\"00000000-0000-0000-0000-000000000009\",status=\"failed\"",
            |t| {
                let changes = [
                    // First seen above zero.
                    ("2026-12-29T12:20:00Z", 40.0),
                    ("2026-12-29T12:30:00Z", 41.0),
                    // Goes back to a balance of 30, and on from there.
                    ("2026-12-29T18:30:00Z", 30.0),
                    ("2026-12-29T18:40:00Z", 31.0),
                ];
                steps(&changes, t).filter(|_| t < restore)
            },
        );
    let query = query(NODE, Period::Day);
    let source = backend.store(world).await;
    let reply = source.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let (succeeded, failed) = (group(&reply, "succeeded"), group(&reply, "failed"));

    let whole = |series: &Series, start: &str, expected: f64| {
        let (value, coverage, reasons) = bucket(series, start);
        assert!(near(value, expected), "{start}: {value:?}");
        assert_eq!((coverage, reasons), (Coverage::Complete, vec![]), "{start}");
    };
    whole(succeeded, "2026-12-29T12:00:00Z", 0.0);
    whole(succeeded, "2026-12-29T13:00:00Z", 1.0);
    // One missed scrape: what the counter gained is known, and the hour is marked.
    let (value, coverage, reasons) = bucket(succeeded, "2026-12-29T14:00:00Z");
    assert!(near(value, 2.0), "{value:?}");
    assert_eq!(
        (coverage, reasons),
        (Coverage::Incomplete, vec![Reason::MissedScrapes])
    );
    // A quarter of an hour without scrapes: the seven it gained are not spread over it.
    let gap = (None, Coverage::Gap, vec![Reason::MissedScrapes]);
    assert_eq!(bucket(succeeded, "2026-12-29T16:00:00Z"), gap);
    whole(succeeded, "2026-12-29T17:00:00Z", 0.0);
    // After the restore only what the new epoch counted. The estimate keeps its fraction, and so does the total below.
    let (value, coverage, reasons) = bucket(succeeded, "2026-12-29T20:00:00Z");
    assert!(near(value, 2.01582), "{value:?}");
    assert_eq!(
        (coverage, reasons),
        (Coverage::Incomplete, vec![Reason::Restored])
    );

    // Scraped, but without this counter: that is no zero.
    let absent = (None, Coverage::Gap, vec![Reason::Absent]);
    assert_eq!(bucket(failed, "2026-12-29T11:00:00Z"), absent);
    // Neither the balance of 40 nor that of 500 is new.
    for (start, reasons) in [
        (
            "2026-12-29T12:00:00Z",
            vec![Reason::Absent, Reason::UnknownStart],
        ),
        (
            "2026-12-29T20:00:00Z",
            vec![Reason::UnknownStart, Reason::Restored],
        ),
    ] {
        let (value, coverage, found) = bucket(failed, start);
        assert!(
            value.is_some_and(|value| value > 0.9 && value < 1.2),
            "{start}: {value:?}"
        );
        assert_eq!(
            (coverage, found),
            (Coverage::Incomplete, reasons),
            "{start}"
        );
    }
    let reset = (None, Coverage::Gap, vec![Reason::Reset]);
    assert_eq!(bucket(failed, "2026-12-29T18:00:00Z"), reset);

    // The totals hold what was seen and say that it is not all. The day before has no deploy that failed, and is no zero.
    assert!(near(succeeded.current.value, 5.01582), "{succeeded:?}");
    assert_eq!(succeeded.current.coverage, Coverage::Incomplete);
    assert_eq!(succeeded.previous, Count::new(Some(0.0), BTreeSet::new()));
    assert_eq!(succeeded.change, None);
    assert_eq!(
        failed.previous,
        Count::new(None, BTreeSet::from([Reason::Absent]))
    );
    assert_eq!(failed.change, None);

    // Prometheus keeps less than the month before: this month is known in part, the last one not at all.
    let query = Query {
        period: Period::Month,
        ..query
    };
    let reply = source.ask(&query).await;
    let succeeded = group(&reply, "succeeded");
    let unseen = Count::new(None, BTreeSet::from([Reason::MissedScrapes]));
    assert_eq!(succeeded.previous, unseen);
    assert_eq!(bucket(succeeded, "2026-12-27T00:00:00Z"), gap);
    let (value, coverage, _) = bucket(succeeded, "2026-12-28T00:00:00Z");
    assert_eq!((value, coverage), (Some(0.0), Coverage::Incomplete));
    let (value, coverage, _) = bucket(succeeded, "2026-12-30T00:00:00Z");
    assert_eq!((value, coverage), (Some(0.0), Coverage::Complete));
    assert_eq!(
        (succeeded.current.coverage, succeeded.change),
        (Coverage::Incomplete, None)
    );

    // The other way round, a complete day after one that misses much is not compared either.
    let quiet = World::new("2026-12-29T09:00:00Z", |_| false).one_epoch();
    let labels = "epoch=\"e1\",kind=\"node.converge\",node=\"00000000-0000-0000-0000-000000000009\",status=\"succeeded\"";
    let quiet = quiet.with(OPERATIONS, labels, |_| Some(3.0));
    let query = Query {
        period: Period::Day,
        ..query
    };
    let reply = backend.store(quiet).await.ask(&query).await;
    let succeeded = group(&reply, "succeeded");
    assert_eq!(succeeded.current, Count::new(Some(0.0), BTreeSet::new()));
    assert_ne!(succeeded.previous.coverage, Coverage::Complete);
    assert_eq!(succeeded.change, None);
}

/// As many hours of a window may miss a scrape as are at most 5% of it. The others stand for them, so that under even activity the
/// change is the one without the gaps. One hour more gives none, and so do a restored database and a time before the counters.
async fn short_gaps(backend: Backend) {
    // Six deploys an hour, and twelve in the current window.
    let even = |start: i64| {
        move |t: i64| Some(((t - at("2026-12-01T00:00:00Z")) + (t - start).max(0)) as f64 / 600.0)
    };
    let labels = "epoch=\"e2\",project_id=\"7\",result=\"succeeded\"";
    for (period, most) in [(Period::Day, 1), (Period::Week, 8)] {
        let query = query(PROJECT, period);
        let (now, before) = (query.current().start, query.previous().start);
        let start = now.timestamp();
        let ask = async |world: World| {
            let world = world.with(DEPLOYS, labels, even(start));
            let reply = backend.store(world).await.ask(&query).await;
            assert_eq!(reply.fault(&query), None);
            group(&reply, "succeeded").clone()
        };
        let control = ask(World::new("2026-12-01T00:00:00Z", |_| false).one_epoch()).await;
        let expected = control.change.unwrap();
        for window in [now, before] {
            for (missed, compared) in [(most, true), (most + 1, false)] {
                // Fifty minutes of every other hour.
                let down = move |t: i64| {
                    let past = t - window.timestamp();
                    let (hour, second) = (past.div_euclid(7200), past.rem_euclid(7200));
                    (0..missed).contains(&hour) && (300..3300).contains(&second)
                };
                let series = ask(World::new("2026-12-01T00:00:00Z", down).one_epoch()).await;
                let case = format!("{period:?} {window} {missed}: {:?}", series.change);
                let (short, other) = if window == now {
                    (&series.current, &series.previous)
                } else {
                    (&series.previous, &series.current)
                };
                assert_eq!(short.coverage, Coverage::Incomplete, "{case}");
                assert_eq!(short.reasons, BTreeSet::from([Reason::MissedScrapes]));
                assert_eq!(other.coverage, Coverage::Complete, "{case}");
                assert_eq!(series.change.is_some(), compared, "{case}");
                if let Some(change) = series.change {
                    let error = (change.difference - expected.difference).abs();
                    assert!(
                        error < 0.001 * expected.difference,
                        "{case}, not {expected:?}"
                    );
                }
            }
        }
        // One hour with a restore takes the comparison, though it is only one.
        let restore = start + 2 * 3600 + 1800;
        let restored = World::new("2026-12-01T00:00:00Z", |_| false)
            .with(EPOCH, "epoch=\"e1\"", |t| (t < restore).then_some(1.0))
            .with(EPOCH, "epoch=\"e2\"", |t| (t >= restore).then_some(2.0));
        let series = ask(restored).await;
        assert_eq!(series.current.reasons, BTreeSet::from([Reason::Restored]));
        assert_eq!(series.change, None);
        // The first period: nothing was counted in the one before.
        let first = DateTime::from_timestamp(start - 300, 0).unwrap();
        let first = World::new(&first.to_rfc3339(), |_| false).one_epoch();
        let series = ask(first).await;
        assert_eq!(series.current.coverage, Coverage::Complete);
        assert_eq!((series.previous.value, series.change), (None, None));
    }
}

#[tokio::test]
async fn dashboard_compares_by_the_complete_hours_across_short_gaps() {
    short_gaps(Backend::StandIn).await;
}

/// The Operations of a node go on in another epoch after a restore. No hour has both epochs when nothing was scraped around the
/// restore or when it was between the windows, and there is no change all the same. An outage alone keeps none away.
async fn epochs(backend: Backend) {
    let mut query = query(NODE, Period::Week);
    query.reach.fleet = true;
    let node = "kind=\"node.converge\",node=\"00000000-0000-0000-0000-000000000009\"";
    let outage = at("2026-12-28T09:45:00Z")..at("2026-12-28T10:15:00Z");
    let never = i64::MAX;
    for (name, down, restore, counts, times) in [
        ("nothing", 0..0, never, true, true),
        ("an outage", outage.clone(), never, true, false),
        (
            "an outage with a restore",
            outage.clone(),
            outage.start,
            false,
            false,
        ),
        // The previous window ends at 10:42:05 and the current one starts at 12:00.
        (
            "a restore between",
            0..0,
            at("2026-12-23T11:30:00Z"),
            false,
            false,
        ),
    ] {
        let mut world = World::new("2026-12-01T00:00:00Z", |t| down.contains(&t));
        for (epoch, from, to) in [("e1", 0, restore), ("e2", restore, never)] {
            let own = |t: i64| (from..to).contains(&t);
            let since = from.max(at("2026-12-01T00:00:00Z"));
            let count = move |t: i64| own(t).then(|| (t - since) as f64 / 600.0);
            world = world
                .with(EPOCH, &format!("epoch=\"{epoch}\""), |t| {
                    own(t).then_some(1.0)
                })
                .with(
                    OPERATIONS,
                    &format!("epoch=\"{epoch}\",{node},status=\"succeeded\""),
                    count,
                );
            for bound in ["5.0", "+Inf"] {
                let labels = format!("epoch=\"{epoch}\",kind=\"node.converge\",le=\"{bound}\"");
                world = world.with("orbit_operation_duration_seconds_bucket", &labels, count);
            }
        }
        // An epoch without a sample is no series.
        world.series.retain(|(_, samples)| !samples.is_empty());
        let reply = backend.store(world).await.ask(&query).await;
        let of = |metric, group: &str| {
            let mut all = reply.series.iter();
            let found = all.find(|one| one.metric == metric && one.group == group);
            found.unwrap()
        };
        let operations = of(Metric::Operations, "succeeded");
        assert_eq!(
            operations.change.is_some(),
            counts,
            "{name}: {operations:?}"
        );
        for group in ["p50", "p95"] {
            let series = of(Metric::OperationSeconds, group);
            assert!(series.current.value.is_some() && series.previous.value.is_some());
            assert_eq!(series.change.is_some(), times, "{name}: {series:?}");
        }
        // What is known of each window stays. The outage says the same with a restore as without one, which is in no hour.
        assert_eq!(operations.previous.coverage, Coverage::Complete, "{name}");
        let missed = [Reason::MissedScrapes, Reason::UnknownStart];
        let missed = missed.into_iter().filter(|_| !down.is_empty());
        let reasons = missed.collect::<BTreeSet<_>>();
        assert_eq!(operations.current.reasons, reasons, "{name}");
        assert_eq!(reply.fault(&query), None, "{name}");
    }
}

#[tokio::test]
async fn dashboard_compares_nothing_across_an_epoch_that_no_hour_shows() {
    epochs(Backend::StandIn).await;
}

/// As [`dashboard_windows_are_the_same_from_a_real_prometheus`].
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_compares_the_same_across_gaps_with_a_real_prometheus() {
    futures::join!(short_gaps(Backend::Prometheus), epochs(Backend::Prometheus));
}

#[tokio::test]
async fn dashboard_windows_end_at_the_next_utc_boundary_and_follow_an_equal_previous_one() {
    windows(Backend::StandIn).await;
}

#[tokio::test]
async fn dashboard_marks_what_was_not_observed_and_compares_no_window_that_misses_much() {
    gaps(Backend::StandIn).await;
}

/// The stand-in reads the queries as Prometheus does: `ORBIT_TEST_PROMETHEUS` names the folder of an unpacked release.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_windows_are_the_same_from_a_real_prometheus() {
    windows(Backend::Prometheus).await;
}

/// As [`dashboard_windows_are_the_same_from_a_real_prometheus`].
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_marks_the_same_from_a_real_prometheus() {
    gaps(Backend::Prometheus).await;
}

/// A resource gets its own counters only. A node's are found by its identity, so one that took its name later gets none.
#[tokio::test]
async fn dashboard_filters_on_the_identity_before_it_groups() {
    let (node, successor) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let steady =
        |pace: i64| move |t: i64| Some((10 + (t - at("2026-12-28T00:00:00Z")) / pace) as f64);
    let operations = |id: &str| {
        format!("epoch=\"e2\",kind=\"node.converge\",node=\"{id}\",status=\"succeeded\"")
    };
    let world = World::new("2026-12-28T00:00:00Z", |_| false)
        .one_epoch()
        .with(
            DEPLOYS,
            "epoch=\"e2\",project_id=\"7\",result=\"succeeded\"",
            steady(600),
        )
        .with(
            DEPLOYS,
            "epoch=\"e2\",project_id=\"77\",result=\"succeeded\"",
            steady(60),
        )
        .with(OPERATIONS, &operations(&node.to_string()), steady(1200))
        .with(OPERATIONS, &operations("app-dev"), steady(60));
    let (url, asked) = stand_in(world).await;
    let ask = async |scope: Scope| answer(&url, &query(scope, Period::Day), PATIENCE).await;
    let total = |reply: &Reply| group(reply, "succeeded").current.clone();

    let near = |count: Count, expected: f64| {
        assert_eq!(count.coverage, Coverage::Complete);
        let value = count.value.unwrap();
        assert!((value - expected).abs() < 1.5, "{value}");
    };
    near(total(&ask(PROJECT).await), 142.0);
    near(total(&ask(Scope::Node { id: node }).await), 71.0);
    let nothing = Count::new(None, BTreeSet::from([Reason::Absent]));
    assert_eq!(total(&ask(Scope::Node { id: successor }).await), nothing);
    assert_eq!(total(&ask(Scope::Project { id: 8 }).await), nothing);

    let asked = asked.lock().unwrap();
    let mut increases = 0;
    for expression in asked.iter().filter(|asked| !asked.contains(EPOCH)) {
        let selectors = expression.matches("{job=\"").count();
        let filters =
            expression.matches("project_id=\"").count() + expression.matches(",node=").count();
        assert_eq!(selectors, filters, "{expression}");
        if expression.contains("project_id") {
            let epoch = format!("epoch=\"{}\",project_id=\"", LATER.simple());
            assert_eq!(
                expression.matches(&epoch).count(),
                selectors,
                "{expression}"
            );
        }
        increases += usize::from(expression.contains("(increase("));
    }
    assert!(increases > 0);
}

/// However Prometheus fails, the answer has every bucket and says why there is nothing in it.
#[tokio::test]
async fn dashboard_answers_a_failing_prometheus_with_gaps() {
    let failing = |status: u16, kind: &str, error: &str| {
        let body = json!({"status": "error", "errorType": kind, "error": error});
        let answer = move || async move { (StatusCode::from_u16(status).unwrap(), Json(body)) };
        let empty = get(|| async { Json(json!({"status": "success", "data": []})) });
        Router::new()
            .route("/api/v1/series", empty)
            .route("/api/v1/query_range", get(answer))
    };
    let of_series = |count: usize, filler: usize| {
        let body = json!({"status": "success", "data": vec!["x".repeat(filler); count]});
        Router::new().route("/api/v1/series", get(|| async move { Json(body) }))
    };
    let stuck = get(|| async { std::future::pending::<()>().await });
    let long = "query processing would load too many samples into memory in query execution";
    for (router, reason) in [
        (failing(503, "timeout", "query timed out"), Reason::TimedOut),
        (failing(422, "execution", long), Reason::TooLarge),
        (
            failing(422, "execution", "synthetic-hunter2"),
            Reason::Unavailable,
        ),
        (of_series(MAX_SERIES + 1, 1), Reason::TooLarge),
        (of_series(1, MAX_BODY), Reason::TooLarge),
        (
            Router::new().route("/api/v1/series", stuck),
            Reason::TimedOut,
        ),
        (Router::new(), Reason::Unavailable),
    ] {
        let stuck = reason == Reason::TimedOut;
        let url = serve(router).await;
        let query = query(PROJECT, Period::Week);
        // Only what never answers has to run out of time. The others say what is wrong, however busy this machine is.
        let budget = if stuck {
            Duration::from_millis(500)
        } else {
            PATIENCE
        };
        let reply = answer(&url, &query, budget).await;
        assert_eq!(reply, Reply::gap(&query, reason));
        assert!(!serde_json::to_string(&reply).unwrap().contains("hunter"));
    }
}

/// A restore turns the Project numbers back, so a later Project can get the number that an earlier one had. It gets none of what
/// that one counted, also not for a time that only the earlier one was there.
async fn reuse(backend: Backend) {
    let restore = at("2026-12-29T20:30:00Z");
    let created = at("2026-12-29T21:10:00Z");
    let labels = |epoch: &str, result: &str| {
        format!("epoch=\"{epoch}\",project_id=\"7\",result=\"{result}\"")
    };
    let world = World::new("2026-10-31T00:00:00Z", |_| false)
        .with(EPOCH, "epoch=\"e1\"", |t| (t < restore).then_some(1.0))
        .with(EPOCH, "epoch=\"e2\"", |t| (t >= restore).then_some(2.0))
        .with(DEPLOYS, &labels("e1", "succeeded"), |t| {
            (t < restore).then_some(((t - at("2026-10-31T00:00:00Z")) / 600) as f64)
        })
        .with(DEPLOYS, &labels("e2", "succeeded"), |t| {
            let count = if t < at("2026-12-29T22:20:00Z") {
                0.0
            } else {
                2.0
            };
            (t >= created).then_some(count)
        });
    let source = backend.store(world).await;
    let restored: DateTime<Utc> = DateTime::from_timestamp(restore, 0).unwrap();
    for (end, period) in [
        // Before the later Project was there at all.
        ("2026-12-29T18:00:00Z", Period::Day),
        ("2026-12-29T18:00:00Z", Period::Month),
        (NOW, Period::Day),
        (NOW, Period::Month),
    ] {
        let query = Query {
            end: end.parse().unwrap(),
            ..query(PROJECT, period)
        };
        let reply = source.ask(&query).await;
        let series = group(&reply, "succeeded");
        assert_eq!(series.previous.value, None, "{end} {period:?}");
        assert_eq!(series.change, None);
        for bucket in series.buckets.iter().filter(|b| b.window.end <= restored) {
            assert_eq!(bucket.count.value, None, "{end} {period:?}: {bucket:?}");
        }
        let own = (end == NOW).then_some(2.0);
        let total = series.current.value;
        assert!(
            total.map(f64::round) == own,
            "{end} {period:?}: {total:?} is not {own:?}"
        );
    }
}

#[tokio::test]
async fn dashboard_keeps_a_project_apart_from_an_earlier_one_with_its_number() {
    reuse(Backend::StandIn).await;
}

/// That the Hub was scraped says nothing about a counter that came later: a window it began in is not complete, though it
/// started at zero. One that stood at zero all along is.
async fn beginnings(backend: Backend) {
    let created = at("2026-12-28T11:30:00Z");
    let world = World::new("2026-12-28T09:00:00Z", |_| false)
        .one_epoch()
        .with(
            DEPLOYS,
            "epoch=\"e2\",project_id=\"7\",result=\"succeeded\"",
            |t| {
                let deploys = [created + 600, at("2026-12-29T15:00:00Z")];
                let count = deploys.iter().filter(|at| t >= **at).count();
                (t >= created).then_some(count as f64)
            },
        )
        .with(
            DEPLOYS,
            "epoch=\"e2\",project_id=\"8\",result=\"succeeded\"",
            |_| Some(0.0),
        );
    let source = backend.store(world).await;
    let ask = async |scope| source.ask(&query(scope, Period::Day)).await;
    let reply = ask(PROJECT).await;
    let series = group(&reply, "succeeded");
    assert!(
        series.previous.value.is_some_and(|v| v > 0.9 && v < 1.1),
        "{series:?}"
    );
    assert_eq!(series.previous.coverage, Coverage::Incomplete);
    assert_eq!(series.previous.reasons, BTreeSet::from([Reason::Absent]));
    assert_eq!(series.current.coverage, Coverage::Complete);
    // The hour it began in is left out with its deploy, and the others had none.
    let change = series.change.unwrap();
    assert!(near(Some(change.difference), series.current.value.unwrap()));
    assert_eq!(change.ratio, None);

    let reply = ask(Scope::Project { id: 8 }).await;
    let series = group(&reply, "succeeded");
    let zero = Count::new(Some(0.0), BTreeSet::new());
    assert_eq!((&series.current, &series.previous), (&zero, &zero));
    assert_eq!(series.change.map(|change| change.difference), Some(0.0));
}

#[tokio::test]
async fn dashboard_leaves_out_the_hour_that_a_counter_began_in() {
    beginnings(Backend::StandIn).await;
}

/// Just past a boundary the new bucket is there: with what its first scrape saw, or as a gap before that scrape.
async fn first_moments(backend: Backend) {
    let midnight = "2026-12-30T00:00:00Z";
    let world = World::new("2026-10-30T00:00:00Z", |_| false)
        .one_epoch()
        .with(
            DEPLOYS,
            "epoch=\"e2\",project_id=\"7\",result=\"succeeded\"",
            |t| Some(if t >= at(midnight) { 4.0 } else { 3.0 }),
        );
    let source = backend.store(world).await;
    for (end, partial, seen) in [
        (midnight, false, true),
        ("2026-12-30T00:00:00.250Z", true, false),
        ("2026-12-30T00:00:05Z", true, false),
        ("2026-12-30T00:00:59Z", true, true),
        ("2026-12-30T00:01:30Z", true, true),
    ] {
        for (period, buckets) in [(Period::Day, 24), (Period::Week, 56), (Period::Month, 30)] {
            let query = Query {
                end: end.parse().unwrap(),
                ..query(PROJECT, period)
            };
            let reply = source.ask(&query).await;
            assert_eq!(reply.fault(&query), None);
            assert_eq!(reply.current.end, query.end);
            let step = period.bucket();
            assert_eq!(query.end - reply.previous.end, step * buckets);
            let series = group(&reply, "succeeded");
            assert_eq!(series.buckets.len(), usize::try_from(buckets).unwrap());
            let last = series.buckets.last().unwrap();
            assert_eq!(
                (last.partial, last.count.value.is_some()),
                (partial, seen),
                "{end} {last:?}"
            );
            if partial {
                assert_eq!(
                    last.window.start,
                    midnight.parse::<DateTime<Utc>>().unwrap()
                );
                assert_eq!(last.count.value.is_some_and(|value| value > 0.0), seen);
                let pending = (!seen).then_some(Reason::Pending);
                assert_eq!(last.count.reasons, pending.into_iter().collect());
            }
            // The seconds without a scrape are next to nothing of either window.
            assert!(series.change.is_some(), "{end} {series:?}");
        }
    }
}

#[tokio::test]
async fn dashboard_shows_a_bucket_from_its_first_moment() {
    first_moments(Backend::StandIn).await;
}

/// As [`dashboard_windows_are_the_same_from_a_real_prometheus`].
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_tells_resources_and_moments_apart_with_a_real_prometheus() {
    futures::join!(
        reuse(Backend::Prometheus),
        beginnings(Backend::Prometheus),
        first_moments(Backend::Prometheus)
    );
}

/// Midnight, which every period has a bucket boundary at, and the day before it.
const MIDNIGHT: &str = "2026-12-30T00:00:00Z";
const DAY: i64 = 24 * 3600;

/// A Project whose counter goes from 3 to 4 at midnight, without the scrape at `missing`: of all counters, or of this one only.
fn one_scrape_less(missing: Option<i64>, only_its_own: bool) -> World {
    World::new("2026-12-27T22:00:00Z", |t| {
        !only_its_own && Some(t) == missing
    })
    .one_epoch()
    .with(
        DEPLOYS,
        "epoch=\"e2\",project_id=\"7\",result=\"succeeded\"",
        |t| (Some(t) != missing).then_some(if t >= at(MIDNIGHT) { 4.0 } else { 3.0 }),
    )
}

/// The scrape that was due in the last seconds of a window counts as much as any other, on either side. The bucket stays there.
async fn last_seconds(backend: Backend) {
    let query = Query {
        end: "2026-12-30T00:01:30Z".parse().unwrap(),
        ..query(PROJECT, Period::Day)
    };
    let due = at("2026-12-30T00:01:17Z");
    let ask = async |missing| {
        let source = backend.store(one_scrape_less(missing, false)).await;
        source.ask(&query).await
    };
    let (full, now, before) = futures::join!(ask(None), ask(Some(due)), ask(Some(due - DAY)));
    let control = group(&full, "succeeded");
    assert_eq!(control.current.coverage, Coverage::Complete);
    assert_eq!(control.previous.coverage, Coverage::Complete);
    assert!(control.change.is_some());
    let missed = BTreeSet::from([Reason::MissedScrapes]);
    for (reply, current, previous) in [
        (&now, Coverage::Incomplete, Coverage::Complete),
        (&before, Coverage::Complete, Coverage::Incomplete),
    ] {
        let series = group(reply, "succeeded");
        assert_eq!(series.current.coverage, current, "{:?}", series.current);
        assert_eq!(series.previous.coverage, previous, "{:?}", series.previous);
        assert!(series.change.is_some(), "all other hours are complete");
        let last = series.buckets.last().unwrap();
        assert!(last.partial && last.count.value.is_some());
        let reasons = if current == Coverage::Incomplete {
            &missed
        } else {
            &BTreeSet::new()
        };
        assert_eq!(&last.count.reasons, reasons);
    }
}

#[tokio::test]
async fn dashboard_misses_a_scrape_that_was_due_in_the_last_seconds() {
    last_seconds(Backend::StandIn).await;
}

/// As [`dashboard_windows_are_the_same_from_a_real_prometheus`].
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_misses_the_same_scrape_with_a_real_prometheus() {
    last_seconds(Backend::Prometheus).await;
}

/// Ends a day's window at many seconds after midnight, over a history without the scrape at `missing`.
async fn sweep(missing: Option<i64>, only_its_own: bool) {
    let source = Backend::StandIn
        .store(one_scrape_less(missing, only_its_own))
        .await;
    let reason = if only_its_own {
        Reason::Absent
    } else {
        Reason::MissedScrapes
    };
    for past in [
        0, 5, 16, 17, 18, 30, 59, 60, 76, 77, 78, 90, 119, 120, 137, 150,
    ] {
        let query = Query {
            end: DateTime::from_timestamp(at(MIDNIGHT) + past, 0).unwrap(),
            ..query(PROJECT, Period::Day)
        };
        let reply = source.ask(&query).await;
        assert_eq!(reply.fault(&query), None);
        let series = group(&reply, "succeeded");
        let case = format!("{past} s, without {missing:?}, own {only_its_own}: {series:?}");
        let within = |window: Window| {
            let from = window.start.timestamp() - 60;
            missing.is_some_and(|t| from < t && t <= window.end.timestamp())
        };
        // After midnight the first scrape is due at 17 seconds.
        let begun = (1..17).contains(&past);
        for (count, window) in [
            (&series.current, reply.current),
            (&series.previous, reply.previous),
        ] {
            assert_eq!(count.reasons.contains(&reason), within(window), "{case}");
            let complete = !begun && !within(window);
            assert_eq!(count.coverage == Coverage::Complete, complete, "{case}");
        }
        // It costs each window an hour at most, and the minutes of the one in progress.
        assert!(series.change.is_some(), "{case}");
        assert_eq!(series.buckets.last().unwrap().partial, past > 0, "{case}");
    }
}

/// Wherever a window ends, one missing scrape between the last one before the window and its end is noticed, and one that is not
/// due yet is not. So it is for the scrape as a whole, and for the counter that was asked about alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dashboard_notices_each_missing_scrape_around_the_end_of_a_window() {
    let first = at("2026-12-29T23:57:17Z");
    let near = (first..at(MIDNIGHT) + 240).step_by(60);
    let missing = near.flat_map(|t| [Some(t), Some(t - DAY)]).chain([None]);
    let mut sweeps = tokio::task::JoinSet::new();
    for missing in missing {
        sweeps.spawn(sweep(missing, false));
        sweeps.spawn(sweep(missing, true));
    }
    assert_eq!(sweeps.join_all().await.len(), 30);
}
