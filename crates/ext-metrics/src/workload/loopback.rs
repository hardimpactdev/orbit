//! A Prometheus on the loopback address that gives synthetic answers to the Metrics node's fixed queries, and what the node
//! makes of them for the Dashboard.

use std::{
    collections::{BTreeSet, HashMap},
    net::Ipv4Addr,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Query as Parameters, State},
    routing::get,
};
use chrono::{DateTime, Utc};
use orbit_extension::dashboard::{
    Count, Coverage, Forecast, Machine, MachineUse, Metric, NoForecast, Omission, Period, Query,
    Reach, Reason, Reply, Scope,
};
use regex::Regex;
use serde_json::{Value, json};
use uuid::Uuid;

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const END: &str = "2026-12-30T10:00:00Z";
/// Prometheus has nothing from before that: enough for two days, and not for a month.
const HISTORY: &str = "2026-12-20T00:00:00Z";
const OWN: Uuid = Uuid::from_u128(1);

/// The machines, and what is special about the volume of each.
const MACHINES: [&str; 6] = ["linux", "mac", "resized", "young", "flat", "shrinking"];

fn at(text: &str) -> f64 {
    let at = text.parse::<DateTime<Utc>>().unwrap().timestamp();
    f64::from(u32::try_from(at).unwrap())
}

/// The labels and value of each series that answers `query`, the same at any time.
fn answer(query: &str) -> Vec<(Value, f64)> {
    // How many milliseconds the first range of the query has.
    let range = Regex::new(r"\[(\d+)ms").unwrap();
    let range = range.captures(query).map(|found| found[1].to_owned());
    let range: f64 = range.map_or(0.0, |range| range.parse().unwrap());
    let minutes = range / 60_000.0;
    let has = |text: &str| query.contains(text);
    if has("orbit_counter_epoch_start") {
        return vec![(
            json!({}),
            match () {
                () if has("timestamp(") => at(END) - 20.0,
                () if has(":60s]") => minutes,
                () if has("+ sum(") => minutes + 1.0,
                () => 1.0,
            },
        )];
    }
    if has("node_exporter") {
        return machines(query, minutes);
    }
    if has("resets(") && !has("increase(") || has("min_over_time(") {
        return Vec::new();
    }
    let observed = has("+ max by");
    let of = |label: &str, groups: &[(&str, f64)]| {
        let groups = groups.iter();
        let groups = groups.map(|(group, count)| (json!({label: group}), *count));
        groups.collect::<Vec<_>>()
    };
    let own = has(&format!("node=\"{OWN}\"")) || has("project_id=\"7\"");
    // The rest of the fleet counts a hundred more of each.
    let others = if own { 0.0 } else { 100.0 };
    let found = if has("orbit_operations_total") {
        of(
            "status",
            &[
                ("succeeded", others + 3.0),
                ("failed", others + 2.0),
                ("cancelled", others + 1.0),
            ],
        )
    } else if has("orbit_production_deploys_total") {
        of(
            "result",
            &[("succeeded", others + 5.0), ("failed", others + 4.0)],
        )
    } else if has("orbit_task_results_total") {
        of(
            "result",
            &[("completed", others + 7.0), ("cancelled", others + 6.0)],
        )
    } else if has("orbit_operation_duration_seconds_bucket") {
        of("le", &[("5.0", 5.0), ("15.0", 10.0), ("+Inf", 10.0)])
    } else if has("by (provider, model)") {
        vec![(json!({"provider": "synthetic", "model": "one"}), 10.0)]
    } else if has("_tokens_total") {
        let types = ["input", "output", "other_input", "other_output"];
        of("type", &types.map(|kind| (kind, 2.5)))
    } else {
        panic!("not a query about any counter: {query}")
    };
    let found = found.into_iter();
    let found = found.map(|(labels, count)| (labels, if observed { minutes + 1.0 } else { count }));
    found.collect()
}

fn machines(query: &str, minutes: f64) -> Vec<(Value, f64)> {
    let has = |text: &str| query.contains(text);
    let mut found = Vec::new();
    for (i, name) in MACHINES.into_iter().enumerate() {
        let host = i + 1;
        let own = json!({"node": name, "instance": format!("10.44.0.{host}:9100")});
        let with = |more: Value| {
            let mut labels = own.clone();
            labels
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            labels
        };
        if has("node_exporter_build_info") {
            let scrapes = if has("timestamp(") {
                at(END) - 30.0
            } else {
                minutes
            };
            found.push((own, scrapes));
        } else if has("node_cpu_seconds_total") {
            // In use for a quarter of the time on the first machine, and for a tenth on the others.
            let busy = if name == "linux" { 0.25 } else { 0.1 };
            for (mode, share) in [
                ("user", busy * 0.8),
                ("system", busy * 0.2),
                ("idle", (1.0 - busy) * 0.6),
                ("iowait", (1.0 - busy) * 0.4),
            ] {
                found.push((with(json!({"mode": mode})), share * minutes * 60.0 * 8.0));
            }
        } else if has("node_memory_") {
            // Prometheus does this division, over what each platform has.
            assert!(has("node_memory_MemAvailable_bytes") && has("node_memory_wired_bytes"));
            found.push((own, if name == "mac" { 0.6 } else { 0.5 }));
        } else {
            assert!(has("node_filesystem_") && has("fstype=~"), "{query}");
            for (mountpoint, left) in [("/", 60.0), ("/data", 14.0)] {
                let labels = with(json!({"device": mountpoint, "mountpoint": mountpoint}));
                let value = if has("changes(") {
                    if name != "resized" {
                        continue;
                    }
                    1.0
                } else if has("[7d:1h]") {
                    if name == "young" { 167.0 } else { 168.0 }
                } else if has("-deriv(") {
                    match name {
                        "flat" => 0.0,
                        "shrinking" => -GIB / 86400.0,
                        _ => 2.0 * GIB / 86400.0,
                    }
                } else if has("_size_bytes") {
                    100.0 * GIB
                } else {
                    left * GIB
                };
                found.push((labels, value));
            }
        }
    }
    found
}

type Asked = Arc<Mutex<Vec<String>>>;

async fn serve() -> (String, Asked) {
    async fn range(
        State(asked): State<Asked>,
        Parameters(asks): Parameters<HashMap<String, String>>,
    ) -> Json<Value> {
        asked.lock().unwrap().push(asks["query"].clone());
        let number = |name: &str| asks[name].parse::<f64>().unwrap();
        let (start, end, step) = (number("start"), number("end"), number("step"));
        let times = std::iter::successors(Some(start), |t| Some(t + step));
        let times = times.take_while(|t| *t <= end);
        let times: Vec<_> = times.filter(|t| *t > at(HISTORY)).collect();
        let lines = answer(&asks["query"]).into_iter().map(|(labels, value)| {
            let values = times.iter().map(|t| json!([t, value.to_string()]));
            json!({"metric": labels, "values": values.collect::<Vec<_>>()})
        });
        let result: Vec<_> = lines.filter(|_| !times.is_empty()).collect();
        Json(json!({"status": "success", "data": {"resultType": "matrix", "result": result}}))
    }
    let asked = Asked::default();
    let series = get(|| async { Json(json!({"status": "success", "data": []})) });
    let router = Router::new()
        .route("/api/v1/series", series)
        .route("/api/v1/query_range", get(range))
        .with_state(Arc::clone(&asked));
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0));
    let listener = listener.await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, asked)
}

/// Who asks: a caller with access to all, or to one Project and the first machine.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Asks {
    Fleet,
    Part,
}

fn question(asks: Asks, machines: usize, period: Period) -> Query {
    let fleet = asks == Asks::Fleet;
    let machines = MACHINES[..machines].iter().zip(1_u8..);
    Query {
        scope: Scope::Granted,
        epoch: Uuid::from_u128(0xe),
        reach: Reach {
            fleet,
            projects: if fleet { Vec::new() } else { vec![7] },
            machines: machines
                .map(|(name, host)| Machine {
                    id: Uuid::from_u128(host.into()),
                    name: (*name).into(),
                    address: Some(Ipv4Addr::new(10, 44, 0, host)),
                    since: DateTime::UNIX_EPOCH,
                })
                .collect(),
        },
        end: END.parse().unwrap(),
        period,
    }
}

/// How many of `metric` and `group` there are in the current window.
fn total(reply: &Reply, metric: Metric, group: &str) -> f64 {
    let mut series = reply.series.iter();
    let series = series.find(|one| one.metric == metric && one.group == group);
    series.unwrap().current.value.unwrap()
}

fn near(value: Option<f64>, expected: f64) -> bool {
    value.is_some_and(|value| (value - expected).abs() < 1e-6)
}

/// The answers for the whole fleet and for a part of it, over a day that is complete and a month that is not.
pub(super) async fn assert_answers_the_dashboard() {
    let (url, asked) = serve().await;
    let ask = async |query: &Query| {
        let reply = orbit_agent::dashboard::answer(&url, query, Duration::from_secs(30)).await;
        assert_eq!(reply.fault(query), None);
        let asked = std::mem::take(&mut *asked.lock().unwrap());
        (reply, asked)
    };

    // Each result is a series of its own, and 24 hours of each are the day.
    let (fleet, all) = ask(&question(Asks::Fleet, MACHINES.len(), Period::Day)).await;
    let (own, some) = ask(&question(Asks::Part, 1, Period::Day)).await;
    for (metric, group, count) in [
        (Metric::Operations, "succeeded", 3.0),
        (Metric::Operations, "failed", 2.0),
        (Metric::Operations, "cancelled", 1.0),
        (Metric::ProductionDeploys, "succeeded", 5.0),
        (Metric::ProductionDeploys, "failed", 4.0),
        (Metric::TaskResults, "completed", 7.0),
        (Metric::TaskResults, "cancelled", 6.0),
    ] {
        let found = |reply| Some(total(reply, metric, group));
        assert!(near(found(&own), 24.0 * count), "{metric:?} {group}");
        assert!(
            near(found(&fleet), 24.0 * (100.0 + count)),
            "{metric:?} {group}"
        );
    }
    for series in &fleet.series {
        assert_eq!(series.buckets.len(), 24);
        assert_eq!(series.current.coverage, Coverage::Complete, "{series:?}");
        assert!(
            series
                .change
                .is_some_and(|change| change.difference.abs() < 1e-6)
        );
    }
    assert!(near(
        Some(total(&fleet, Metric::OperationSeconds, "p50")),
        5.0
    ));
    assert!(near(
        Some(total(&fleet, Metric::OperationSeconds, "p95")),
        14.0
    ));
    assert!(near(Some(total(&fleet, Metric::Tokens, "input")), 60.0));
    let [model] = &*fleet.models else {
        panic!("{:?}", fleet.models)
    };
    assert_eq!((&*model.provider, &*model.model), ("synthetic", "one"));
    assert!(near(model.current.value, 240.0));

    // A part of the fleet gets no total that others are in, and the node never asks for one.
    assert_eq!(fleet.omitted, []);
    assert_eq!(
        own.omitted,
        [
            Omission::MultiNodeOperations,
            Omission::OperationSeconds,
            Omission::Tokens
        ]
    );
    assert_eq!((own.series.len(), own.models.len()), (7, 0));
    let fleet_only = |asked: &String| asked.contains("_tokens_") || asked.contains("_duration_");
    assert!(all.iter().any(fleet_only) && !some.iter().any(fleet_only));
    for query in &some {
        let filter = [
            format!("node=\"{OWN}\""),
            "project_id=\"7\"".into(),
            "node=~\"linux\"".into(),
            "orbit_counter_epoch_start".into(),
        ];
        assert!(
            filter.iter().any(|filter| query.contains(filter)),
            "{query}"
        );
    }

    // One query is about every machine: six of them take as many as one.
    let about_machines = |asked: &[String]| {
        let own = asked.iter().filter(|asked| asked.contains("node_exporter"));
        own.count()
    };
    assert!(about_machines(&all) > 0);
    assert_eq!(about_machines(&all), about_machines(&some));
    let machine = |name: &str| -> &MachineUse {
        let place = MACHINES.iter().position(|one| *one == name);
        &fleet.machines[place.unwrap()]
    };
    for (name, cpu, memory) in [("linux", 0.25, 0.5), ("mac", 0.1, 0.6)] {
        let machine = machine(name);
        assert!(near(machine.cpu.current.value, cpu), "{machine:?}");
        assert!(near(machine.memory.current.value, memory), "{machine:?}");
        assert_eq!(machine.cpu.current.coverage, Coverage::Complete);
        assert_eq!(machine.cpu.buckets.len(), 24);
    }
    // The fullest volume of each, and a forecast only where a whole week of the same size grows.
    let volume = |name| machine(name).disk.fullest.as_ref().unwrap();
    for name in MACHINES {
        assert_eq!(volume(name).mountpoint, "/data");
        assert!(near(Some(volume(name).used), 0.86), "{name}");
    }
    let week = END.parse::<DateTime<Utc>>().unwrap() + chrono::TimeDelta::days(7);
    for name in ["linux", "mac"] {
        assert_eq!(volume(name).forecast, Forecast::Full { at: week });
    }
    for (name, reason) in [
        ("resized", NoForecast::Resized),
        ("young", NoForecast::MissingHistory),
        ("flat", NoForecast::NotGrowing),
        ("shrinking", NoForecast::NotGrowing),
    ] {
        assert_eq!(volume(name).forecast, Forecast::None { reason }, "{name}");
    }

    // A month that Prometheus knows a third of has gaps, and no change from the one before.
    let (month, _) = ask(&question(Asks::Fleet, 1, Period::Month)).await;
    let missed = Count::new(None, BTreeSet::from([Reason::MissedScrapes]));
    let series = month.series.iter();
    let machines = month.machines.iter();
    let machines = machines.flat_map(|machine| [&machine.cpu, &machine.memory]);
    for series in series.chain(machines) {
        assert_eq!(series.buckets.len(), 30);
        assert_eq!(series.buckets[0].count, missed, "{series:?}");
        assert_eq!(series.buckets[29].count.coverage, Coverage::Complete);
        assert_eq!(series.current.coverage, Coverage::Incomplete);
        assert_eq!((&series.previous, series.change), (&missed, None));
    }
}
