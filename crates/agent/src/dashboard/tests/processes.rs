//! Processes over time. [`Fleet`] has what the machines measured: the restarts that an agent counted, and the CPU and memory of cAdvisor.

use orbit_proto::{
    dashboard::processes::{self as wire, MAX_PROCESSES, Process, ProcessUse, Query},
    metrics::{PROCESS_CPU, PROCESS_MEMORY},
};

use super::{super::processes::answer, *};

const RESTARTS: &str = "orbit_process_restarts_total";
const START: &str = "2026-12-28T10:30:00Z";
const LONG_AGO: &str = "2026-10-01T00:00:00Z";

/// What the fixed queries about Processes find at `t`.
pub(super) fn evaluate(
    world: &World,
    expression: &str,
    t: i64,
) -> Option<Vec<(String, String, f64)>> {
    let number = |text: &str| text.parse::<i64>().unwrap();
    // What is found in each short span, added up.
    if let Some(each) = expression.strip_prefix("sum_over_time((max by") {
        let (each, rest) = each.rsplit_once(")[").unwrap();
        let (length, step) = rest.strip_suffix("ms])")?.split_once("ms:")?;
        let (length, step) = (number(length), number(step));
        let mut sums: BTreeMap<String, f64> = BTreeMap::new();
        for tick in (t - length).div_euclid(step) + 1..=t.div_euclid(step) {
            for (_, place, count) in evaluate(world, &format!("max by{each}"), tick * step)? {
                *sums.entry(place).or_default() += count;
            }
        }
        let sums = sums.into_iter();
        return Some(
            sums.map(|(place, sum)| ("process, node".into(), place, sum))
                .collect(),
        );
    }
    let highest = |samples: &[(i64, f64)]| samples.iter().map(|one| one.1).reduce(f64::max);
    // What one function finds in the samples of a series.
    let apply = |expression: &str, samples: &[(i64, f64)]| -> Option<f64> {
        let form = |form: &'static str| parts(expression, form);
        if let Some(p) = form("max_over_time(rate(SERIES[Nms])[Nms:Nms])") {
            let (range, length, step) = (number(&p[1]), number(&p[2]), number(&p[3]));
            let first = (t - length).div_euclid(step) + 1;
            let rates = (first..=t.div_euclid(step)).filter_map(|at| {
                let own = within(samples, at * step, range);
                Some((at, increase(own, at * step, range)? * 1000.0 / range as f64))
            });
            return highest(&rates.collect::<Vec<_>>());
        }
        let (function, rest) = expression.split_once("_over_time(")?;
        let p = parts(rest, "SERIES[Nms])")?;
        let own = within(samples, t, number(&p[1]));
        match function {
            "max" => highest(own),
            "min" => own.iter().map(|one| one.1).reduce(f64::min),
            "last" => Some(own.last()?.1),
            "count" => (!own.is_empty()).then_some(own.len() as f64),
            "sum" => own.iter().map(|one| one.1).reduce(|a, b| a + b),
            _ => None,
        }
    };
    let label = |series: &str, name: &str| {
        let (_, labels) = series.split_once('{').unwrap();
        let mut labels = labels.trim_end_matches('}').split(',');
        let value = labels.find_map(|one| one.strip_prefix(name)?.strip_prefix('='));
        value.unwrap().trim_matches('"').to_owned()
    };
    let (by, inner) = expression.split_once(" by (")?;
    let (labels, inner) = inner.split_once(", node) (")?;
    let inner = inner.strip_suffix(')')?;
    if !(by == "max" && labels == "process" || by == "sum" && labels == "job") {
        return None;
    }
    let mut found: BTreeMap<String, f64> = BTreeMap::new();
    let selector = Regex::new(r"[a-z_]+\{[^}]*\}").unwrap();
    for part in inner.split(" or ") {
        // Where the ID is read from, when it is in a name.
        let (own, named) = match part.strip_prefix("label_replace(") {
            None => (part, None),
            Some(part) => {
                let (own, label) = part.split_once(", \"process\", \"$1\", \"").unwrap();
                let (label, rest) = label.split_once("\", \"").unwrap();
                // Prometheus matches all of a value.
                let pattern = rest.strip_suffix("\")").unwrap();
                (
                    own,
                    Some((label, Regex::new(&format!("^(?:{pattern})$")).unwrap())),
                )
            }
        };
        for (series, samples) in world.select(selector.find(own).unwrap().as_str()) {
            let Some(value) = apply(own, samples) else {
                continue;
            };
            let whose = match &named {
                None => label(series, labels),
                Some((name, pattern)) => {
                    let name = label(series, name);
                    pattern.captures(&name).expect("an ID")[1].to_owned()
                }
            };
            let place = format!("{whose}\n{}", label(series, "node"));
            let held = found.entry(place).or_insert(match by {
                "max" => value,
                _ => 0.0,
            });
            *held = match by {
                "max" => held.max(value),
                _ => *held + value,
            };
        }
    }
    let names = format!("{labels}, node");
    let found = found.into_iter();
    Some(
        found
            .map(|(place, value)| (names.clone(), place, value))
            .collect(),
    )
}

/// Whether a time is in one of `spans`, each of which is read once.
fn during(spans: &[(&str, &str)]) -> impl Fn(i64) -> bool + use<> {
    let spans = spans.iter().map(|(from, to)| at(from)..at(to));
    let spans: Vec<_> = spans.collect();
    move |t| spans.iter().any(|span| span.contains(&t))
}

/// What is measured of the Processes, one after the other.
struct Fleet {
    world: World,
    /// When nothing is scraped of node `app`.
    down: Vec<(&'static str, &'static str)>,
}

/// One Process of a [`Fleet`], and what it does.
#[derive(Clone)]
struct Runs {
    /// Its unit in an Instance, or its container.
    group: String,
    id: i64,
    node: &'static str,
    /// From when to when it is there.
    there: (&'static str, &'static str),
    /// When its Instance is frozen.
    asleep: Vec<(&'static str, &'static str)>,
    /// When it was started again by itself.
    restarts: Vec<&'static str>,
    /// The share of a core that it uses, but for a time in which it uses another one.
    cpu: f64,
    busy: Option<(&'static str, &'static str, f64)>,
    memory: f64,
    /// A scrape that found more memory.
    large: Option<(&'static str, f64)>,
}

impl Runs {
    fn restarted(&self) -> Vec<i64> {
        self.restarts.iter().map(|time| at(time)).collect()
    }
}

/// Process `id` called `queue` in Instance `instance`, which is always there.
fn queue(instance: i64, id: i64) -> Runs {
    Runs {
        group: format!(
            "id=\"/lxc.payload.orbit-instances_instance-{instance}/system.slice/orbit-process-{id}-queue.service\""
        ),
        id,
        node: "app",
        there: (LONG_AGO, "2027-02-01T00:00:00Z"),
        asleep: Vec::new(),
        restarts: Vec::new(),
        cpu: 0.25,
        busy: None,
        memory: 1000.0,
        large: None,
    }
}

/// Process `id` called `cache` in the container `hash` of Docker.
fn cache(id: i64, hash: &str) -> Runs {
    Runs {
        group: format!(
            "name=\"orbit-process-{id}-cache\",id=\"/system.slice/docker-{hash}.scope\""
        ),
        ..queue(0, id)
    }
}

impl Fleet {
    fn new(down: &[(&'static str, &'static str)]) -> Self {
        let fleet = Self {
            world: World::new(START, |_| false),
            down: down.to_vec(),
        };
        let world = ["cadvisor", "node_exporter"]
            .into_iter()
            .fold(fleet.world, |world, job| {
                ["app", "edge"].into_iter().fold(world, |world, node| {
                    let down = during(down);
                    let up = move |t| Some(f64::from(u8::from(node != "app" || !down(t))));
                    world.of(job, "up", &format!("node=\"{node}\""), up)
                })
            });
        Self { world, ..fleet }
    }

    /// Adds the counter of `runs`, which its agent has while it sees the Process, and what cAdvisor has.
    fn with(self, runs: &Runs) -> Self {
        self.counted(runs).measured(runs)
    }

    fn scraped(&self, runs: &Runs) -> impl Fn(i64) -> bool + use<> {
        let (down, there, node) = (during(&self.down), during(&[runs.there]), runs.node);
        move |t| there(t) && (node != "app" || !down(t))
    }

    fn counted(mut self, runs: &Runs) -> Self {
        let scraped = self.scraped(runs);
        let labels = format!("node=\"{}\",process=\"{}\"", runs.node, runs.id);
        let (asleep, restarts) = (during(&runs.asleep), runs.restarted());
        self.world = self.world.exports(RESTARTS, &labels, |t| {
            let counted = restarts.iter().filter(|time| **time <= t).count();
            (scraped(t) && !asleep(t)).then_some(counted as f64)
        });
        self
    }

    /// The CPU time of a frozen group stands still, and it begins anew with each restart.
    fn measured(mut self, runs: &Runs) -> Self {
        let scraped = self.scraped(runs);
        let labels = format!("node=\"{}\",{}", runs.node, runs.group);
        let mut used = BTreeMap::new();
        let mut time = 0.0;
        let (asleep, restarts) = (during(&runs.asleep), runs.restarted());
        let busy = runs.busy.map(|(from, to, busy)| (at(from), at(to), busy));
        for &t in &self.world.scrapes {
            let cpu = match busy {
                Some((from, to, busy)) if (from..to).contains(&t) => busy,
                _ => runs.cpu,
            };
            if restarts.iter().any(|one| (t - 59..=t).contains(one)) {
                time = 0.0;
            } else if !asleep(t) {
                time += cpu * 60.0;
            }
            used.insert(t, time);
        }
        self.world = self.world.of("cadvisor", PROCESS_CPU, &labels, |t| {
            scraped(t).then(|| used[&t])
        });
        let large = runs.large.map(|(time, bytes)| (at(time), bytes));
        self.world = self.world.of("cadvisor", PROCESS_MEMORY, &labels, |t| {
            let large = large.filter(|(time, _)| (*time..time + 60).contains(&t));
            scraped(t).then(|| large.map_or(runs.memory, |(_, bytes)| bytes))
        });
        self
    }
}

fn process(id: i64, instance: Option<i64>) -> Process {
    Process {
        id,
        instance,
        since: LONG_AGO.parse().unwrap(),
    }
}

fn ask(period: Period, processes: impl IntoIterator<Item = Process>) -> Query {
    Query {
        processes: processes.into_iter().collect(),
        end: NOW.parse().unwrap(),
        period,
    }
}

async fn asked(source: &Source, query: &Query) -> wire::Reply {
    let reply = answer(&source.url, query, PATIENCE).await;
    assert_eq!(reply.fault(query), None, "{reply:?}");
    reply
}

fn one(reply: &wire::Reply, id: i64) -> &ProcessUse {
    let mut found = reply.processes.found.iter();
    found.find(|one| one.id == id).unwrap()
}

/// Restarts, CPU and memory of Process `id` in the previous window and in the current one.
fn values(reply: &wire::Reply, id: i64) -> [[Option<f64>; 2]; 3] {
    let one = one(reply, id);
    let all = [&one.restarts, &one.cpu.compared, &one.memory.compared];
    all.map(|both| [both.previous.value, both.current.value].map(|value| value.map(thousandth)))
}

fn thousandth(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn some(values: [[f64; 2]; 3]) -> [[Option<f64>; 2]; 3] {
    values.map(|both| both.map(Some))
}

fn why(count: &Count) -> Vec<Reason> {
    count.reasons.iter().copied().collect()
}

fn listed(reply: &wire::Reply) -> Vec<i64> {
    reply.processes.found.iter().map(|one| one.id).collect()
}

fn leaders(rows: &[wire::OverTime]) -> Vec<i64> {
    rows.iter().map(|one| one.id).collect()
}

/// The totals, the highest and when it was, over time and against the period before.
async fn totals(backend: Backend) {
    let (yesterday, today) = ("2026-12-28T15:20:30Z", "2026-12-29T15:20:30Z");
    let restarted = Runs {
        restarts: vec![
            yesterday,
            today,
            "2026-12-29T15:40:30Z",
            "2026-12-30T10:20:30Z",
        ],
        ..queue(42, 1)
    };
    let busy = Runs {
        // Two cores for ten minutes, and one and a half the day before.
        busy: Some(("2026-12-30T03:10:00Z", "2026-12-30T03:20:00Z", 2.0)),
        ..queue(43, 2)
    };
    let large = Runs {
        large: Some(("2026-12-30T05:30:00Z", 9000.0)),
        ..cache(3, "c3")
    };
    let fleet = Fleet::new(&[])
        .with(&restarted)
        .with(&busy)
        .with(&large)
        // Nobody asked about this one, which has most of all.
        .with(&Runs {
            cpu: 9.0,
            memory: 99_000.0,
            restarts: vec![today; 9],
            ..queue(42, 9)
        });
    let source = backend.store(fleet.world).await;
    let of = [process(1, Some(42)), process(2, Some(43)), process(3, None)];
    let reply = asked(&source, &ask(Period::Day, of)).await;
    assert_eq!(
        values(&reply, 1),
        some([[1.0, 3.0], [0.25, 0.25], [1000.0, 1000.0]])
    );
    assert_eq!(
        values(&reply, 2),
        some([[0.0, 0.0], [0.25, 2.0], [1000.0, 1000.0]])
    );
    assert_eq!(
        values(&reply, 3),
        some([[0.0, 0.0], [0.25, 0.25], [1000.0, 9000.0]])
    );
    let time = |text: &str| Some(text.parse::<DateTime<Utc>>().unwrap());
    assert_eq!(one(&reply, 2).cpu.at, time("2026-12-30T03:00:00Z"));
    assert_eq!(one(&reply, 3).memory.at, time("2026-12-30T05:00:00Z"));
    assert!(reply.counts().all(|one| one.coverage == Coverage::Complete));
    let [total] = &reply.series[..] else {
        panic!("{:?}", reply.series)
    };
    assert_eq!(
        [total.previous.value, total.current.value],
        [Some(1.0), Some(3.0)]
    );
    assert_eq!(total.change.unwrap().ratio, Some(2.0));
    assert_eq!(bucket(total, "2026-12-29T15:00:00Z").0, Some(2.0));
    assert_eq!(bucket(total, "2026-12-29T16:00:00Z").0, Some(0.0));
    assert_eq!(bucket(total, "2026-12-30T10:00:00Z").0, Some(1.0));

    // The leader of each measure is first in one of them.
    assert_eq!(
        (listed(&reply), reply.processes.more),
        (vec![1, 2, 3], false)
    );
    assert_eq!(leaders(&reply.cpu)[0], 2);
    assert_eq!(leaders(&reply.memory), [3, 1, 2]);
    let cpu = &reply.cpu[0].series;
    assert_eq!((cpu.metric, &*cpu.group), (Metric::ProcessCpu, "highest"));
    assert!(near(bucket(cpu, "2026-12-30T03:00:00Z").0, 2.0));
    assert!(near(bucket(cpu, "2026-12-30T04:00:00Z").0, 0.25));
    assert!(near(cpu.change.map(|one| one.difference), 1.75));
    assert_eq!(reply.memory[0].series.change.unwrap().difference, 8000.0);
    assert_eq!(reply.newest_scrape, time("2026-12-30T10:41:17Z"));
}

/// A Process goes on in another container and on another machine. One with the name of a removed one starts with nothing.
async fn successors(backend: Backend) {
    let changed = "2026-12-29T20:10:00Z";
    let gone = ("2026-10-01T00:00:00Z", changed);
    let new = (changed, "2027-02-01T00:00:00Z");
    let moved = Runs {
        restarts: vec!["2026-12-29T18:20:30Z"],
        there: gone,
        ..queue(42, 2)
    };
    let fleet = Fleet::new(&[])
        // An update gave the cache another container. Its agent counts on.
        .counted(&Runs {
            restarts: vec!["2026-12-29T18:20:30Z"],
            ..cache(1, "a1")
        })
        .measured(&Runs {
            there: gone,
            cpu: 0.5,
            ..cache(1, "a1")
        })
        .measured(&Runs {
            there: new,
            memory: 3000.0,
            ..cache(1, "b2")
        })
        // What was parked beside it is no Process.
        .measured(&Runs {
            group: "name=\"orbit-process-1-cache.previous\",id=\"/docker/c3\"".into(),
            cpu: 7.0,
            ..cache(1, "c3")
        })
        // An Instance moved, and its counter began anew there.
        .with(&moved)
        .with(&Runs {
            node: "edge",
            restarts: vec!["2026-12-29T20:30:30Z"],
            there: new,
            ..moved.clone()
        })
        // The queue of Instance 44 was removed while it was busy, and made again.
        .with(&Runs {
            cpu: 3.0,
            memory: 8000.0,
            restarts: vec!["2026-12-29T18:20:30Z"],
            there: gone,
            ..queue(44, 3)
        })
        .with(&Runs {
            there: new,
            ..queue(44, 4)
        })
        // A guest has a unit with the ID of another one's Process.
        .measured(&Runs {
            cpu: 5.0,
            ..queue(42, 4)
        });
    let source = backend.store(fleet.world).await;
    let added = Process {
        since: changed.parse().unwrap(),
        ..process(4, Some(44))
    };
    let of = [process(1, None), process(2, Some(42)), added];
    let reply = asked(&source, &ask(Period::Day, of)).await;
    assert_eq!(
        values(&reply, 1),
        some([[0.0, 1.0], [0.5, 0.5], [1000.0, 3000.0]])
    );
    // Ten scrapes of the hour had the old container and fifty the new one.
    for level in [&one(&reply, 1).cpu, &one(&reply, 1).memory] {
        for window in [&level.compared.previous, &level.compared.current] {
            assert_eq!(why(window), [], "{window:?}");
        }
    }
    assert_eq!(leaders(&reply.cpu)[0], 1);
    let hour = bucket(&reply.cpu[0].series, "2026-12-29T20:00:00Z");
    assert!(near(hour.0, 0.5));
    assert_eq!((hour.1, hour.2), (Coverage::Complete, vec![]));
    assert_eq!(values(&reply, 2)[0], [Some(0.0), Some(2.0)]);
    assert_eq!(one(&reply, 2).restarts.current.coverage, Coverage::Complete);
    let fresh = values(&reply, 4);
    assert_eq!(
        fresh,
        [[None, Some(0.0)], [None, Some(0.25)], [None, Some(1000.0)]]
    );
    assert_eq!(why(&one(&reply, 4).cpu.compared.previous), [Reason::Absent]);
    assert_eq!(
        reply.series[0].current.value,
        Some(3.0),
        "the removed one is in no total"
    );
    assert!(reply.series[0].change.is_some());
}

/// Two containers of a Process that are there at once are one scrape, so they do not hide that half an hour has none. cAdvisor says
/// when it measured, which moves by seconds around the full minute and takes nothing away.
async fn overlaps(backend: Backend) {
    let mut fleet = Fleet::new(&[("2026-12-30T01:00:00Z", "2026-12-30T02:30:00Z")]);
    for (at, time) in fleet.world.scrapes.iter_mut().enumerate() {
        *time += if at % 2 == 0 { -14 } else { -20 };
    }
    let fleet = fleet
        .with(&cache(1, "a1"))
        .measured(&cache(1, "b2"))
        .with(&cache(2, "c3"));
    let source = backend.store(fleet.world).await;
    let of = [process(1, None), process(2, None)];
    let reply = asked(&source, &ask(Period::Day, of)).await;
    let rows = reply.cpu.iter().chain(&reply.memory);
    for row in rows.map(|row| &row.series) {
        for (hour, why) in [
            ("2026-12-29T23:00:00Z", &[][..]),
            ("2026-12-30T02:00:00Z", &[Reason::MissedScrapes]),
            ("2026-12-30T03:00:00Z", &[]),
        ] {
            let (value, _, reasons) = bucket(row, hour);
            assert_eq!((value.is_some(), &*reasons), (true, why), "{hour}");
        }
    }
    assert_eq!((reply.cpu.len(), reply.memory.len()), (2, 2));
}

/// A name can look like the start of another Process. The ID is the first one, of a container as of a unit.
async fn names(backend: Backend) {
    let named = |runs: Runs, own: &str, name: &str| Runs {
        group: runs.group.replace(own, name),
        ..runs
    };
    let late = ("2026-12-29T20:00:00Z", "2027-02-01T00:00:00Z");
    let fleet = Fleet::new(&[])
        .with(&Runs {
            cpu: 0.5,
            memory: 5000.0,
            ..named(cache(1, "a1"), "-1-cache", "-1-orbit-process-2-worker")
        })
        .with(&Runs {
            there: late,
            ..cache(2, "b2")
        })
        .with(&Runs {
            cpu: 0.75,
            memory: 7000.0,
            ..named(queue(42, 3), "-3-queue", "-3-orbit-process-4-worker")
        })
        .with(&Runs {
            there: late,
            ..queue(42, 4)
        });
    let source = backend.store(fleet.world).await;
    let of = [(1, None), (2, None), (3, Some(42)), (4, Some(42))];
    let of = of.map(|(id, instance)| process(id, instance));
    let reply = asked(&source, &ask(Period::Day, of)).await;
    for (id, cpu, memory, why_not) in [
        (1, 0.5, 5000.0, &[][..]),
        (2, 0.25, 1000.0, &[Reason::Absent]),
        (3, 0.75, 7000.0, &[]),
        (4, 0.25, 1000.0, &[Reason::Absent]),
    ] {
        let found = values(&reply, id);
        assert_eq!(
            (found[1][1], found[2][1]),
            (Some(cpu), Some(memory)),
            "{id}"
        );
        let one = one(&reply, id);
        assert_eq!(why(&one.cpu.compared.current), why_not, "{id}");
        assert_eq!(why(&one.memory.compared.current), why_not, "{id}");
    }
    assert_eq!(leaders(&reply.cpu), [3, 1, 2, 4]);
    assert_eq!(leaders(&reply.memory), [3, 1, 2, 4]);
    assert_eq!(listed(&reply), [3, 1, 2, 4]);
}

/// What nobody measured is a gap that says why, and never zero.
async fn gaps(backend: Backend) {
    let nap = ("2026-12-29T12:00:00Z", "2026-12-29T20:30:00Z");
    let down = ("2026-12-30T01:00:00Z", "2026-12-30T02:30:00Z");
    let fleet = Fleet::new(&[down])
        // Awake but for a nap. It restarted before it, and as it woke.
        .with(&Runs {
            asleep: vec![nap],
            restarts: vec!["2026-12-29T11:20:30Z", "2026-12-29T20:30:30Z"],
            ..queue(42, 1)
        })
        // Frozen all the time.
        .with(&Runs {
            asleep: vec![(LONG_AGO, "2027-02-01T00:00:00Z")],
            ..queue(43, 2)
        })
        // Its agent is older, and so nobody knows whether its Instance sleeps.
        .measured(&queue(44, 3))
        .measured(&cache(4, "d4"))
        // The Hub's history lacks where this counter began.
        .with(&Runs {
            there: ("2026-12-29T15:10:00Z", "2027-02-01T00:00:00Z"),
            restarts: vec!["2026-12-29T14:00:00Z", "2026-12-29T15:30:30Z"],
            ..queue(45, 5)
        });
    let source = backend.store(fleet.world).await;
    let of = [
        (1, Some(42)),
        (2, Some(43)),
        (3, Some(44)),
        (4, None),
        (5, Some(45)),
        (6, None),
    ];
    let of = of.map(|(id, instance)| process(id, instance));
    let reply = asked(&source, &ask(Period::Day, of.clone())).await;
    let absent = vec![Reason::Absent];
    for id in [2, 3, 6] {
        assert_eq!(values(&reply, id), [[None; 2]; 3], "{id}");
        let one = one(&reply, id);
        assert_eq!(why(&one.cpu.compared.current), absent, "{id}");
        assert_eq!(
            (why(&one.restarts.current), one.cpu.at),
            (absent.clone(), None),
            "{id}"
        );
    }
    let docker = values(&reply, 4);
    assert_eq!((docker[0], docker[1]), ([None; 2], [Some(0.25); 2]));
    assert_eq!(values(&reply, 1)[0], [Some(0.0), Some(2.0)]);
    assert_eq!(values(&reply, 5)[0], [None, Some(1.0)]);
    assert_eq!(
        why(&one(&reply, 5).restarts.current),
        [Reason::MissedScrapes, Reason::Absent, Reason::UnknownStart]
    );

    let reply = asked(&source, &ask(Period::Day, of.into_iter().take(1))).await;
    let nothing = |reason| (None, Coverage::Gap, vec![reason]);
    for series in [
        &reply.series[0],
        &reply.cpu[0].series,
        &reply.memory[0].series,
    ] {
        assert_eq!(
            bucket(series, "2026-12-29T14:00:00Z"),
            nothing(Reason::Absent)
        );
        assert_eq!(
            bucket(series, "2026-12-30T01:00:00Z"),
            nothing(Reason::MissedScrapes)
        );
        let (value, _, reasons) = bucket(series, "2026-12-29T20:00:00Z");
        assert_eq!((value.is_some(), reasons), (true, absent.clone()));
        let (value, _, reasons) = bucket(series, "2026-12-30T02:00:00Z");
        assert_eq!(
            (value.is_some(), reasons),
            (true, vec![Reason::MissedScrapes])
        );
        assert_eq!(series.change, None, "a third of the day is missing");
    }
}

/// The hour that has just begun is pending until something of it is measured.
async fn begins(backend: Backend) {
    let source = backend
        .store(Fleet::new(&[]).with(&queue(42, 1)).world)
        .await;
    for (seconds, restarts, cpu) in [(5, false, false), (90, true, false), (330, true, true)] {
        let end = at("2026-12-30T10:00:00Z") + seconds;
        let end = DateTime::from_timestamp(end, 0).unwrap();
        let query = Query {
            end,
            ..ask(Period::Day, [process(1, Some(42))])
        };
        let reply = asked(&source, &query).await;
        for (series, known) in [
            (&reply.series[0], restarts),
            (&reply.cpu[0].series, cpu),
            (&reply.memory[0].series, restarts),
        ] {
            let last = &series.buckets.last().unwrap().count;
            assert_eq!(last.value.is_some(), known, "{seconds}: {last:?}");
            let pending: &[_] = if known { &[] } else { &[Reason::Pending] };
            assert_eq!(why(last), pending, "{seconds}");
            assert!(series.change.is_some(), "{seconds}");
        }
    }
}

#[tokio::test]
async fn processes_add_up_and_have_their_highest() {
    totals(Backend::StandIn).await;
}

#[tokio::test]
async fn a_process_goes_on_and_has_nothing_of_a_removed_one() {
    successors(Backend::StandIn).await;
}

#[tokio::test]
async fn a_process_has_all_scrapes_of_its_containers_and_each_once() {
    overlaps(Backend::StandIn).await;
}

#[tokio::test]
async fn a_process_is_told_by_the_first_id_in_its_name() {
    names(Backend::StandIn).await;
}

#[tokio::test]
async fn processes_that_nobody_measured_are_gaps() {
    gaps(Backend::StandIn).await;
    begins(Backend::StandIn).await;
}

/// The scenarios find the same in the Prometheus in `ORBIT_TEST_PROMETHEUS`.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn processes_are_the_same_from_a_real_prometheus() {
    let real = Backend::Prometheus;
    futures::join!(
        totals(real),
        successors(real),
        overlaps(real),
        names(real),
        gaps(real),
        begins(real)
    );
}

/// At most fifty are listed, with all who lead in restarts, CPU or memory. All are in the total, and however many there are, the node
/// asks as often.
#[tokio::test]
async fn fifty_of_51_processes_are_listed_with_every_leader() {
    let mut fleet = Fleet::new(&[]);
    for id in 1..=51 {
        let size = id as f64;
        // The later ones have more memory. The first ones restarted or are busy.
        let restarts = if id == 2 {
            vec!["2026-12-30T03:00:30Z"; 4]
        } else {
            vec!["2026-12-30T04:00:30Z"]
        };
        let cpu = if id == 3 { 0.9 } else { 0.01 };
        fleet = fleet.with(&Runs {
            restarts,
            cpu,
            memory: size * 10.0,
            ..queue(id, id)
        });
    }
    let (url, queries) = stand_in(fleet.world).await;
    let source = Source { url, _server: None };
    let all = (1..=51).map(|id| process(id, Some(id)));
    let reply = asked(&source, &ask(Period::Day, all)).await;
    let order = listed(&reply);
    assert_eq!((order.len(), reply.processes.more), (50, true));
    assert_eq!(order[..3], [2, 3, 51]);
    assert_eq!(leaders(&reply.cpu)[0], 3);
    assert_eq!(leaders(&reply.memory), [51, 50, 49, 48, 47]);
    assert_eq!(reply.series[0].current.value, Some(54.0));
    let many = std::mem::take(&mut *queries.lock().unwrap()).len();
    let reply = asked(&source, &ask(Period::Day, [process(7, Some(7))])).await;
    assert_eq!((listed(&reply), reply.processes.more), (vec![7], false));
    assert_eq!(reply.series[0].current.value, Some(1.0));
    let asked = queries.lock().unwrap();
    assert_eq!(asked.len(), many);
    let own =
        |query: &String| query.contains("process=\"7\"") || query.contains("orbit-process-(?:7)-");
    assert!(
        asked
            .iter()
            .all(|query| own(query) || query.contains("(up{")),
        "{asked:?}"
    );
}

/// One query that fails takes only its own numbers with it, and none of them leaves an answer without its buckets.
#[tokio::test]
async fn one_query_about_processes_that_fails_takes_only_its_own_numbers() {
    let fleet = Fleet::new(&[]).with(&queue(42, 1)).with(&cache(2, "a1"));
    let unread = BTreeSet::from([Reason::Unavailable]);
    // Whether the restarts, the CPU and the memory of a queue in an Instance and of a Docker Process are known.
    for (fails, queue, cache) in [
        ("rate(", [true, false, true], [true, false, true]),
        (
            "max_over_time(container_memory",
            [true, true, false],
            [true, true, false],
        ),
        (
            "last_over_time(orbit_process",
            [false, true, true],
            [false, true, true],
        ),
        // Without the looks nobody knows whether an Instance slept.
        (
            "count_over_time(orbit_process",
            [true, false, false],
            [true, true, true],
        ),
        // Without the scrapes of cAdvisor the numbers stay, and nobody knows whether they are of all the time.
        ("count_over_time(container", [true; 3], [true; 3]),
        ("(up{", [true; 3], [true; 3]),
    ] {
        let source = broken(fleet.world.clone(), fails).await;
        let of = [process(1, Some(42)), process(2, None)];
        let reply = asked(&source, &ask(Period::Day, of)).await;
        for (id, known) in [(1, queue), (2, cache)] {
            let found = values(&reply, id).map(|both| both[1].is_some());
            assert_eq!(found, known, "{fails} {id}");
            if fails == "count_over_time(container" {
                let one = one(&reply, id);
                for level in [&one.cpu.compared, &one.memory.compared] {
                    assert_eq!(why(&level.current), [Reason::Unavailable], "{id}");
                    assert_eq!(level.change, None, "{id}");
                }
            }
        }
        assert_eq!(reply.series[0].current.value.is_some(), queue[0], "{fails}");
        assert_eq!(reply.processes.reasons, unread, "{fails}");
    }
    let gone = Source {
        url: "http://127.0.0.1:1".into(),
        _server: None,
    };
    let reply = asked(&gone, &ask(Period::Week, [process(1, None)])).await;
    assert_eq!(reply.series[0].buckets.len(), 56);
    assert!(reply.counts().all(|one| one.reasons == unread));
    let many = (0..=MAX_PROCESSES as i64).map(|id| process(id, None));
    let reply = asked(&gone, &ask(Period::Day, many)).await;
    assert_eq!(reply.processes.reasons, BTreeSet::from([Reason::TooLarge]));
}

/// A month of the live fleet's 100 Processes, and as many as a question may have, on a real Prometheus.
#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn a_month_of_processes_is_read_in_time_from_a_real_prometheus() {
    let mut world = World::new("2026-11-30T22:00:00Z", |_| false);
    for (job, node) in [("cadvisor", "app"), ("node_exporter", "app")] {
        world = world.of(job, "up", &format!("node=\"{node}\""), |_| Some(1.0));
    }
    let mut fleet = Fleet {
        world,
        down: Vec::new(),
    };
    let instance = |id: i64| (id > 17).then_some(id / 3);
    for id in 1..=100 {
        let own = instance(id).map_or_else(|| cache(id, &format!("{id:064x}")), |of| queue(of, id));
        let restarts = if id % 9 == 0 {
            vec!["2026-12-10T03:00:30Z", "2026-12-30T04:00:30Z"]
        } else {
            Vec::new()
        };
        let busy = Some((
            "2026-12-12T03:10:00Z",
            "2026-12-12T03:20:00Z",
            1.0 + id as f64 / 100.0,
        ));
        fleet = fleet.with(&Runs {
            restarts,
            busy,
            memory: 1e6 * id as f64,
            ..own
        });
    }
    let source = Backend::Prometheus.store(fleet.world).await;
    for (period, most) in [
        (Period::Month, 100),
        (Period::Week, 100),
        (Period::Day, 100),
        (Period::Month, MAX_PROCESSES as i64),
    ] {
        let query = ask(period, (1..=most).map(|id| process(id, instance(id))));
        let began = std::time::Instant::now();
        let reply = answer(&source.url, &query, orbit_proto::dashboard::BUDGET).await;
        let took = began.elapsed();
        println!("{period:?} of {most}: {took:?}");
        assert_eq!(reply.fault(&query), None);
        assert_eq!(reply.processes.reasons, BTreeSet::new());
        // The live fleet has a hundred. As many as there may be have the time of any answer.
        let limit = if most > 100 {
            orbit_proto::dashboard::BUDGET
        } else {
            Duration::from_secs(4)
        };
        assert!(took < limit, "{period:?} of {most} took {took:?}");
        let month = period == Period::Month;
        assert_eq!(
            reply.series[0].current.value,
            Some(if month { 22.0 } else { 11.0 })
        );
        assert_eq!(leaders(&reply.memory), [100, 99, 98, 97, 96]);
        assert!(near(
            reply.cpu[0].series.current.value,
            if month { 2.0 } else { 0.25 }
        ));
        assert_eq!(
            (reply.processes.found.len(), reply.processes.more),
            (50, true)
        );
    }
}
