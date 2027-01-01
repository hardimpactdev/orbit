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
    Compared, Count, Coverage, Forecast, Machine, MachineUse, Metric, Models, NoForecast, Omission,
    Period, Query, Reach, Reason, Reply, Scope,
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
const MACHINES: [&str; 10] = [
    "linux",
    "mac",
    "resized",
    "young",
    "flat",
    "shrinking",
    "uefi",
    "moved",
    "sparse",
    "returned",
];

fn at(text: &str) -> f64 {
    let at = text.parse::<DateTime<Utc>>().unwrap().timestamp();
    f64::from(u32::try_from(at).unwrap())
}

/// What only the query about exporters that moved has.
const AGAIN: &str = "sum_over_time(increase(";

/// What only the queries about the lists of Projects and kinds have, each of which is several in one.
const LISTS: &str = "label_replace(";

/// The labels and value of each series that answers `query`, the same at any time.
fn answer(query: &str) -> Vec<(Value, f64)> {
    if let Some(parts) = query.strip_prefix(LISTS) {
        let parts = parts.split(" or label_replace(");
        // An END on the hour leaves no hour in progress, which would be read at a time of its own.
        assert!(!query.contains('@'), "{query}");
        let found = parts.flat_map(|part| {
            let (own, label) = part.rsplit_once(", \"part\", \"").unwrap();
            let label = label.strip_suffix("\", \"\", \"\")").unwrap();
            let mut found = answer(own);
            for (labels, _) in &mut found {
                labels["part"] = json!(label);
            }
            found
        });
        return found.collect();
    }
    // How many milliseconds the first range of the query has.
    let range = Regex::new(r"\[(\d+)ms").unwrap();
    let range = range.captures(query).map(|found| found[1].to_owned());
    let range: f64 = range.map_or(0.0, |range| range.parse().unwrap());
    let minutes = range / 60_000.0;
    let has = |text: &str| query.contains(text);
    // The times by kind are added up in Prometheus, which looks there for the hours without a hole.
    if has("orbit_counter_epoch_start") && !has("orbit_operation_duration_seconds") {
        let epoch = has("by (epoch)");
        return vec![(
            if epoch {
                json!({"epoch": "e"})
            } else {
                json!({})
            },
            match () {
                () if has("timestamp(") => at(END) - 20.0,
                () if has(":60s]") => minutes,
                () if has("+ sum(") => minutes + 1.0,
                () if has("sum(count_over_time(") => minutes,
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
    let found = if has("by (project_id)") {
        // Project 7 counts as much as its totals, and Project 8 more. Another one is not asked about.
        let [own, more] = if has("orbit_task_results_total{") && has("result=\"completed\"") {
            [7.0, 9.0]
        } else {
            assert!(has("orbit_production_deploys_total{") && has("result=\"succeeded\""));
            [5.0, 6.0]
        };
        let both = has("project_id=~\"7|8\"");
        assert!(both || has("project_id=\"7\""), "{query}");
        of(
            "project_id",
            &[("7", own), ("8", more)][..if both { 2 } else { 1 }],
        )
    } else if has("orbit_operations_total") && has("by (kind") {
        // Of each kind on the first machine, and in the rest of the fleet a third one. An hour without any is left out.
        let ran: &[_] = &[
            ("process.start", "succeeded", 2.0),
            ("process.start", "failed", 1.0),
            ("tool.update", "succeeded", 1.0),
            ("tool.update", "failed", 1.0),
            ("instance.create", "failed", 4.0),
        ];
        let ran = &ran[..if own { 4 } else { 5 }];
        if observed {
            of(
                "kind",
                &ran.iter()
                    .map(|one| (one.0, 1.0))
                    .step_by(2)
                    .collect::<Vec<_>>(),
            )
        } else {
            assert!(query.ends_with(" > 0"), "{query}");
            let labels = |kind, status| json!({"kind": kind, "status": status});
            let ran = ran.iter();
            ran.map(|(kind, status, count)| (labels(kind, status), *count))
                .collect()
        }
    } else if has("orbit_operation_duration_seconds") && has("by (kind") {
        // Read once for the whole day: ten of each kind.
        let kinds = [
            ("process.start", "1.0", 5.0),
            ("tool.update", "5.0", 30.0),
            ("instance.create", "60.0", 450.0),
        ];
        if has("_bucket{") {
            let bounds = ["1.0", "5.0", "15.0", "30.0", "60.0", "+Inf"];
            let all = kinds.iter().flat_map(|(kind, bound, _)| {
                let most = |bound: &str| bound.parse::<f64>().unwrap();
                bounds.map(|le| {
                    let count = if most(le) < most(bound) { 0.0 } else { 10.0 };
                    (json!({"kind": kind, "le": le}), count)
                })
            });
            all.collect()
        } else {
            let sum = has("_sum{");
            of(
                "kind",
                &kinds.map(|(kind, _, all)| (kind, if sum { all } else { 10.0 })),
            )
        }
    } else if has("orbit_operations_total") {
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
    } else if has("orbit_merge_to_production_seconds_bucket") {
        let merges = [("60.0", 0.0), ("180.0", 4.0), ("+Inf", 4.0)];
        of(
            "le",
            &merges.map(|(bound, count)| (bound, if count > 0.0 { others + count } else { 0.0 })),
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
    // Whether the query reads file systems of a type.
    let again = has(AGAIN);
    let types = Regex::new("fstype=~\"([^\"]+)\"").unwrap();
    let types = types
        .captures(query)
        .map(|found| format!("^(?:{})$", &found[1]));
    let types = types.map(|types| Regex::new(&types).unwrap());
    let stored = |fstype: &str| types.as_ref().is_some_and(|types| types.is_match(fstype));
    let mut found = Vec::new();
    for (i, name) in MACHINES.into_iter().enumerate() {
        let host = i + 1;
        // One exporter was at the port of Docker for half of every bucket, and at that of the host for the other.
        // Another one was at that of the host for the second third only, and then back.
        let ports: &[(u16, f64)] = match name {
            "moved" => &[(19100, 0.5), (9100, 0.5)],
            "returned" => &[(19100, 2.0 / 3.0), (9100, 1.0 / 3.0)],
            _ => &[(9100, 1.0)],
        };
        for &(port, part) in ports {
            let own = json!({"node": name, "instance": format!("10.44.0.{host}:{port}")});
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
                    minutes * part
                };
                found.push((own, scrapes));
            } else if has("node_cpu_seconds_total") && has("count_over_time(") {
                assert!(has("mode=\"idle\""), "{query}");
                found.push((own, minutes * part));
            } else if has("node_cpu_seconds_total") {
                // In use for a quarter of the time on the first machine, and for a tenth on the others.
                let busy = match (name, port) {
                    ("linux", _) => 0.25,
                    ("moved" | "returned", 9100) => 0.8,
                    // At the end the CPU time at this port spans that at the other one. From scrape to scrape it does not.
                    ("returned", _) if !again => 0.4,
                    ("moved" | "returned", _) => 0.2,
                    _ => 0.1,
                };
                let time = if (name, port) == ("returned", 19100) && !again {
                    1.0
                } else {
                    part
                };
                for (mode, share) in [
                    ("user", busy * 0.8),
                    ("system", busy * 0.2),
                    ("idle", (1.0 - busy) * 0.6),
                    ("iowait", (1.0 - busy) * 0.4),
                ] {
                    found.push((
                        with(json!({"mode": mode})),
                        share * minutes * time * 60.0 * 8.0,
                    ));
                }
            } else if has("node_memory_") && has("count_over_time(") {
                // One collector gave a single sample of each part, while its exporter answered every scrape.
                let samples = if name == "sparse" {
                    1.0
                } else {
                    minutes * part
                };
                let memory: &[&str] = if name == "mac" {
                    &["internal", "purgeable", "wired", "compressed", "total"]
                } else {
                    &["MemAvailable", "MemTotal"]
                };
                for part in memory {
                    found.push((with(json!({"part": part})), samples));
                }
            } else if has("node_memory_") {
                // Prometheus does this division, over what each platform has.
                assert!(has("node_memory_MemAvailable_bytes") && has("node_memory_wired_bytes"));
                let used = match (name, port) {
                    ("mac", _) => 0.6,
                    ("moved" | "returned", 19100) => 0.2,
                    ("moved" | "returned", _) => 0.8,
                    _ => 0.5,
                };
                found.push((own, used));
            } else {
                assert!(has("node_filesystem_") && has("fstype=~"), "{query}");
                // The boot partition of a UEFI machine can be the fullest. What is in memory is no volume.
                let volumes: &[_] = if name == "uefi" {
                    &[
                        ("/", "ext4", 60.0),
                        ("/boot/efi", "vfat", 14.0),
                        ("/run", "tmpfs", 1.0),
                    ]
                } else {
                    &[("/", "ext4", 60.0), ("/data", "xfs", 14.0)]
                };
                for &(mountpoint, _, left) in volumes.iter().filter(|one| stored(one.1)) {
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
    }
    found
}

type Asked = Arc<Mutex<Vec<String>>>;

/// A query with these words is one that Prometheus fails at.
type Fails = Option<&'static str>;

async fn serve(fails: Fails) -> (String, Asked) {
    async fn range(
        State((asked, fails)): State<(Asked, Fails)>,
        Parameters(asks): Parameters<HashMap<String, String>>,
    ) -> Json<Value> {
        if fails.is_some_and(|words| asks["query"].contains(words)) {
            return Json(json!({"status": "error", "errorType": "timeout", "error": "synthetic"}));
        }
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
        .with_state((Arc::clone(&asked), fails));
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
            projects: if fleet { vec![7, 8] } else { vec![7] },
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

/// What the Metrics node answers to `query` with the Prometheus at `url`.
async fn asked_of(url: &str, query: &Query) -> Reply {
    let budget = Duration::from_secs(30);
    Box::pin(orbit_agent::dashboard::answer(url, query, budget)).await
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
    let (url, asked) = serve(None).await;
    let ask = async |query: &Query| {
        let reply = asked_of(&url, query).await;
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
        (Metric::DeliveredMerges, "matched", 4.0),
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
    for reply in [&fleet, &own] {
        let median = total(reply, Metric::MergeToProductionSeconds, "p50");
        assert!(near(Some(median), 120.0));
    }
    assert!(near(Some(total(&fleet, Metric::Tokens, "input")), 60.0));
    let models = fleet.models.as_ref().unwrap();
    assert_eq!(models.reasons, BTreeSet::new());
    let [model] = &*models.found else {
        panic!("{models:?}")
    };
    assert_eq!((&*model.provider, &*model.model), ("synthetic", "one"));
    assert!(near(model.current.value, 240.0));

    // Each Project has the good results of the day, the one with most first. A part of the fleet has its own only.
    for (reply, asked, expected) in [
        (&fleet, &all, &[(8, 9.0, 6.0), (7, 7.0, 5.0)][..]),
        (&own, &some, &[(7, 7.0, 5.0)]),
    ] {
        let projects = reply.projects.as_ref().unwrap();
        assert_eq!(
            (projects.more, &projects.reasons),
            (false, &BTreeSet::new())
        );
        assert_eq!(projects.found.len(), expected.len());
        for (one, (id, tasks, deploys)) in projects.found.iter().zip(expected) {
            assert_eq!(one.id, *id);
            for (both, count) in [
                (&one.completed_tasks, tasks),
                (&one.succeeded_deploys, deploys),
            ] {
                assert!(near(both.current.value, 24.0 * count), "{both:?}");
                assert!(near(both.previous.value, 24.0 * count), "{both:?}");
                assert!(near(both.change.map(|change| change.difference), 0.0));
            }
        }
        // One query for each of the two counters and windows.
        let about = asked.iter().filter(|asked| asked.starts_with(LISTS));
        let about = about.filter(|asked| asked.contains("by (project_id)"));
        assert_eq!(about.count(), 4);
    }

    // The kinds with most failures come first, of two with as many the slower one. A part of the fleet has those of its machine
    // without a time.
    for (reply, asked, queries, expected) in [
        (
            &fleet,
            &all,
            4,
            &[
                ("instance.create", 4.0, 4.0, 45.0),
                ("tool.update", 2.0, 1.0, 3.0),
                ("process.start", 3.0, 1.0, 0.5),
            ][..],
        ),
        (
            &own,
            &some,
            2,
            &[
                ("process.start", 3.0, 1.0, 0.0),
                ("tool.update", 2.0, 1.0, 0.0),
            ],
        ),
    ] {
        let kinds = reply.operation_kinds.as_ref().unwrap();
        assert_eq!((kinds.more, &kinds.reasons), (false, &BTreeSet::new()));
        let names: Vec<_> = kinds.found.iter().map(|one| &*one.kind).collect();
        assert_eq!(names, expected.iter().map(|one| one.0).collect::<Vec<_>>());
        let whole = |both: &Compared, value| {
            assert!(near(both.current.value, value), "{both:?}");
            assert!(near(both.previous.value, value), "{both:?}");
            assert!(near(both.change.map(|change| change.difference), 0.0));
        };
        let refused = Compared::gap(Reason::FleetAccessRequired);
        for (one, (_, finished, failed, median)) in kinds.found.iter().zip(expected) {
            whole(&one.finished, 24.0 * finished);
            whole(&one.failed, 24.0 * failed);
            if reply.models.is_some() {
                whole(&one.p50, *median);
            } else {
                assert_eq!((&one.p50, &one.p95), (&refused, &refused));
            }
        }
        if reply.models.is_some() {
            whole(&kinds.mean, 485.0 / 30.0);
        } else {
            assert_eq!(kinds.mean, refused);
        }
        let about = asked.iter().filter(|asked| asked.contains("by (kind"));
        assert_eq!(about.count(), queries);
    }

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
    assert_eq!((own.series.len(), &own.models), (10, &None));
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

    // One query is about every machine: all of them take as many as one.
    let about_machines = |asked: &[String]| {
        let own = asked
            .iter()
            .filter(|asked| asked.contains("node_exporter") && !asked.contains(AGAIN));
        own.count()
    };
    assert!(about_machines(&all) > 0);
    assert_eq!(about_machines(&all), about_machines(&some));
    // Two of them moved in every hour. One query for each window reads the CPU time of both again, and of no other.
    let again: Vec<_> = all.iter().filter(|asked| asked.contains(AGAIN)).collect();
    assert_eq!(again.len(), 2, "{again:?}");
    assert!(
        again
            .iter()
            .all(|asked| asked.contains("node=~\"moved|returned\""))
    );
    assert!(!some.iter().any(|asked| asked.contains(AGAIN)));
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
    // Half of a bucket at each port is the mean of both, and what passed between them is not known.
    let moved = machine("moved");
    for series in [&moved.cpu, &moved.memory] {
        assert!(near(series.current.value, 0.5), "{series:?}");
        assert_eq!(series.current.reasons, BTreeSet::from([Reason::Moved]));
        assert_eq!(series.change, None);
    }
    // Back at its first port, whose CPU time went on, each port counts for the time that it was used.
    let returned = machine("returned");
    for series in [&returned.cpu, &returned.memory] {
        assert!(near(series.current.value, 0.4), "{series:?}");
        assert_eq!(series.current.reasons, BTreeSet::from([Reason::Moved]));
        assert_eq!(series.change, None);
    }
    // A single sample is no hour of memory, however often the exporter answered. Its CPU time is as good as ever.
    let sparse = machine("sparse");
    let absent = Count::new(None, BTreeSet::from([Reason::Absent]));
    assert_eq!(
        (&sparse.memory.current, sparse.memory.change),
        (&absent, None)
    );
    assert_eq!(sparse.cpu.current.coverage, Coverage::Complete);
    assert!(sparse.cpu.change.is_some());

    // The fullest volume of each, and a forecast only where a whole week of the same size grows.
    let volume = |name| machine(name).disk.fullest.as_ref().unwrap();
    for name in MACHINES {
        let fullest = if name == "uefi" { "/boot/efi" } else { "/data" };
        assert_eq!(volume(name).mountpoint, fullest);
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

    // Tokens by model that cannot be read are a gap with its reason, beside the tokens by type.
    let (partly, _) = serve(Some("by (provider, model)")).await;
    let query = question(Asks::Fleet, 1, Period::Day);
    let reply = asked_of(&partly, &query).await;
    assert_eq!(reply.fault(&query), None);
    assert_eq!(reply.models, Some(Models::gap(Reason::TimedOut)));
    assert!(near(Some(total(&reply, Metric::Tokens, "input")), 60.0));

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
