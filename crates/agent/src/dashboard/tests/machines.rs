//! What the exporters of the machines say, with everything that keeps a value or a forecast from being one.

use orbit_proto::dashboard::{Disk, Forecast, MachineUse, NoForecast};

use super::{super::machines::MAX_VOLUMES, *};

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const START: &str = "2026-12-22T00:00:00Z";

/// What a fixed query about the machines finds at `t`, as [`super::evaluate`]; none for a query of any other form.
pub(super) fn evaluate(
    world: &World,
    expression: &str,
    t: i64,
) -> Option<Vec<(String, String, f64)>> {
    const MOUNT: &str = "node, instance, device, mountpoint";
    let form = |form: &'static str| parts(expression, form);
    let number = |text: &str| text.parse::<i64>().unwrap();
    let grouped = |by: &str, selector: &str, of: &Reading| {
        let mut sums: Vec<(String, String, f64)> = Vec::new();
        for (series, samples) in world.select(selector) {
            let Some(value) = of(samples) else { continue };
            let labels = series
                .split(['{', ',', '}'])
                .filter_map(|l| l.split_once('='));
            let labels: HashMap<_, _> = labels.collect();
            let own = by.split(", ").map(|name| labels[name].trim_matches('"'));
            let own = own.collect::<Vec<_>>().join("\n");
            match sums.iter_mut().find(|(_, seen, _)| *seen == own) {
                Some((_, _, sum)) => *sum += value,
                None => sums.push((by.to_owned(), own, value)),
            }
        }
        sums
    };
    let some = |samples: &[(i64, f64)]| (!samples.is_empty()).then_some(samples.len() as f64);
    let now = |samples: &[(i64, f64)]| Some(within(samples, t, 300_000).last()?.1);
    if let Some(p) = form("sum by (LABEL) (count_over_time(SERIES[Nms] offset Nms))") {
        return Some(grouped(&p[0], &p[1], &|s| {
            some(within(s, t - number(&p[3]), number(&p[2])))
        }));
    }
    if let Some(p) = form("max by (LABEL) (count_over_time(SERIES[Nms] offset Nms))") {
        let mut most: HashMap<String, f64> = HashMap::new();
        for (series, samples) in world.select(&p[1]) {
            let own = grouped(&p[0], series, &|_| Some(0.0)).remove(0).1;
            if let Some(count) = some(within(samples, t - number(&p[3]), number(&p[2]))) {
                let most = most.entry(own).or_default();
                *most = most.max(count);
            }
        }
        let most = most.into_iter();
        return Some(
            most.map(|(own, count)| (p[0].clone(), own, count))
                .collect(),
        );
    }
    if let Some(counts) = expression.strip_prefix("sum by (node, instance, part) (") {
        let mut found = Vec::new();
        for one in counts.strip_suffix(')')?.split(" or ") {
            let p = parts(
                one,
                "label_replace(count_over_time(SERIES[Nms] offset Nms), \"part\", \"LABEL\", \"\", \"\")",
            )?;
            let counts = grouped("node, instance", &p[0], &|s| {
                some(within(s, t - number(&p[2]), number(&p[1])))
            });
            let counts = counts
                .into_iter()
                .map(|(by, own, count)| (format!("{by}, part"), format!("{own}\n{}", p[3]), count));
            found.extend(counts);
        }
        return Some(found);
    }
    if let Some(p) = form("sum by (LABEL) (increase(SERIES[Nms]))") {
        let range = number(&p[2]);
        return Some(grouped(&p[0], &p[1], &|s| {
            increase(within(s, t, range), t, range)
        }));
    }
    if let Some(p) = form("sum by (LABEL) (sum_over_time(increase(SERIES[Nms])[Nms:60s]))") {
        let (range, length) = (number(&p[2]), number(&p[3]));
        let first = (t - length).div_euclid(60_000) + 1;
        let minutes = (first..=t.div_euclid(60_000)).map(|minute| minute * 60_000);
        return Some(grouped(&p[0], &p[1], &|s| {
            let of = |minute| increase(within(s, minute, range), minute, range);
            minutes.clone().filter_map(of).reduce(|a, b| a + b)
        }));
    }
    if let Some(p) = form("max by (LABEL) (timestamp(SERIES))") {
        return Some(grouped(&p[0], &p[1], &|s| {
            Some(within(s, t, 300_000).last()?.0 as f64)
        }));
    }
    if let Some(p) = form(
        "1 - sum by (LABEL) (avg_over_time(SERIES[Nms])) / sum by (LABEL) (avg_over_time(SERIES[Nms])) or (sum by (LABEL) (avg_over_time(SERIES[Nms])) - sum by (LABEL) (avg_over_time(SERIES[Nms])) + sum by (LABEL) (avg_over_time(SERIES[Nms])) + sum by (LABEL) (avg_over_time(SERIES[Nms]))) / sum by (LABEL) (avg_over_time(SERIES[Nms]))",
    ) {
        let mean = |i: usize| -> HashMap<String, f64> {
            let range = number(&p[i * 3 + 2]);
            let means = grouped(&p[i * 3], &p[i * 3 + 1], &|s| {
                let own = within(s, t, range);
                Some(own.iter().map(|(_, value)| value).sum::<f64>() / some(own)?)
            });
            means
                .into_iter()
                .map(|(_, own, mean)| (own, mean))
                .collect()
        };
        let [
            available,
            all,
            internal,
            purgeable,
            wired,
            compressed,
            total,
        ] = [0, 1, 2, 3, 4, 5, 6].map(mean);
        let linux = available
            .iter()
            .map(|(own, free)| (own, 1.0 - free / all[own]));
        let mac = internal.iter().map(|(own, app)| {
            let used = app - purgeable[own] + wired[own] + compressed[own];
            (own, used / total[own])
        });
        let shares = linux.chain(mac);
        let shares = shares.map(|(own, share)| (p[0].clone(), own.clone(), share));
        return Some(shares.collect());
    }
    if let Some(p) = form("SERIES unless on (node, instance, device, mountpoint) SERIES == 1") {
        let mut found = grouped(MOUNT, &p[0], &now);
        let fixed = grouped(MOUNT, &p[1], &now);
        found.retain(|(_, own, _)| {
            !fixed
                .iter()
                .any(|(_, one, value)| one == own && *value == 1.0)
        });
        return Some(found);
    }
    if let Some(p) = form("changes(SERIES[7d]) > 0") {
        return Some(grouped(MOUNT, &p[0], &|s| {
            let own = within(s, t, 7 * DAY * 1000);
            let changes = own.windows(2).filter(|w| w[0].1 != w[1].1).count();
            (changes > 0).then_some(changes as f64)
        }));
    }
    if let Some(p) = form("count_over_time(count_over_time(SERIES[1h])[7d:1h])") {
        const HOUR: i64 = 3_600_000;
        return Some(grouped(MOUNT, &p[0], &|s| {
            let last = t.div_euclid(HOUR);
            let first = (t - 7 * DAY * 1000).div_euclid(HOUR) + 1;
            let seen = (first..=last).filter(|hour| !within(s, hour * HOUR, HOUR).is_empty());
            let hours = seen.count();
            (hours > 0).then_some(hours as f64)
        }));
    }
    if let Some(p) = form("-deriv(SERIES[7d])") {
        return Some(grouped(MOUNT, &p[0], &|s| {
            let own = within(s, t, 7 * DAY * 1000);
            let count = some(own).filter(|count| *count > 1.0)?;
            let mean = |of: &dyn Fn(&(i64, f64)) -> f64| own.iter().map(of).sum::<f64>() / count;
            let (x, y) = (mean(&|s| (s.0 - own[0].0) as f64), mean(&|s| s.1));
            let of = |s: &(i64, f64)| (s.0 - own[0].0) as f64 - x;
            Some(-mean(&|s| of(s) * (s.1 - y)) / mean(&|s| of(s) * of(s)))
        }));
    }
    form("SERIES").map(|p| grouped(MOUNT, &p[0], &now))
}

/// The machines of the scenarios: their names, the last part of their addresses, and what their volume does.
const VOLUMES: [(&str, u8, &str); 5] = [
    ("resized", 21, "vdb"),
    ("late", 22, "vdb"),
    ("steady", 23, "vdb"),
    ("shrinking", 24, "vdb"),
    ("slow", 25, "vdb"),
];

/// From when on an exporter is at a port, and how busy its machine is then.
type Place = (&'static str, u16, f64);

impl World {
    /// A machine called `name` at `10.44.0.<host>`, whose exporter is at one of `places` after the other while the machine is
    /// `on`, and has its CPU time when `measured` says so for the time and port.
    fn places(
        mut self,
        name: &str,
        host: u8,
        places: &[Place],
        on: impl Fn(i64) -> bool,
        measured: impl Fn(i64, u16) -> bool,
    ) -> Self {
        let places: Vec<_> = places
            .iter()
            .map(|&(from, port, busy)| (at(from), port, busy))
            .collect();
        let place = |t: i64| *places.iter().rfind(|(from, ..)| t >= *from).unwrap();
        let ports: BTreeSet<_> = places.iter().map(|(_, port, _)| *port).collect();
        for port in ports {
            let own = format!("node=\"{name}\",instance=\"10.44.0.{host}:{port}\"");
            let up = |t: i64| on(t) && place(t).1 == port;
            let left = |t: i64| up(t).then(|| 10.0 * GIB * (1.0 - place(t).2));
            let before = self.series.len();
            self = self
                .exporter(&own, up, |t| place(t).2, &on)
                .exports("node_memory_MemAvailable_bytes", &own, left)
                .exports("node_memory_MemTotal_bytes", &own, |t| {
                    up(t).then_some(10.0 * GIB)
                });
            for (series, samples) in &mut self.series[before..] {
                if series.starts_with("node_cpu") {
                    samples.retain(|(t, _)| measured(*t, port));
                }
            }
        }
        self
    }

    /// A machine called `name` at `10.44.0.<host>`, which is up when `up` says so and works `busy` of its time.
    fn machine(
        self,
        name: &str,
        host: u8,
        up: impl Fn(i64) -> bool,
        busy: impl Fn(i64) -> f64,
    ) -> Self {
        let own = format!("node=\"{name}\",instance=\"10.44.0.{host}:9100\"");
        self.exporter(&own, &up, busy, &up)
    }

    /// The exporter with the labels `own`, as [`Self::machine`]. While the machine is `on`, its CPU time goes on whether this exporter is up or not, and it
    /// starts again with the machine.
    fn exporter(
        self,
        own: &str,
        up: impl Fn(i64) -> bool,
        busy: impl Fn(i64) -> f64,
        on: impl Fn(i64) -> bool,
    ) -> Self {
        let mut world = self.exports(
            "node_exporter_build_info",
            &format!("{own},version=\"1\""),
            |t| up(t).then_some(1.0),
        );
        // CPU time goes on only while the machine is on, and starts again when it does.
        let mut spent = HashMap::new();
        let (mut worked, mut rested) = (0.0, 0.0);
        for t in (at(START)..at(NOW) + 180).step_by(60).map(|t| t + 17) {
            if on(t) {
                worked += 60.0 * busy(t);
                rested += 60.0 * (1.0 - busy(t));
            } else {
                (worked, rested) = (0.0, 0.0);
            }
            spent.insert(t, (worked, rested));
        }
        for (mode, share) in [
            ("user", 0.75),
            ("system", 0.25),
            ("idle", 0.9),
            ("iowait", 0.1),
        ] {
            for cpu in 0..2 {
                let labels = format!("{own},cpu=\"{cpu}\",mode=\"{mode}\"");
                world = world.exports("node_cpu_seconds_total", &labels, |t| {
                    let (worked, rested) = spent.get(&t).filter(|_| up(t))?;
                    let of = if share == 0.75 || share == 0.25 {
                        worked
                    } else {
                        rested
                    };
                    Some(of * share)
                });
            }
        }
        world
    }

    fn memory(self, name: &str, host: u8, parts: &[(&str, f64)]) -> Self {
        let own = format!("node=\"{name}\",instance=\"10.44.0.{host}:9100\"");
        parts.iter().fold(self, |world, &(part, gib)| {
            let name = format!("node_memory_{part}_bytes");
            world.exports(&name, &own, move |_| Some(gib * GIB))
        })
    }

    /// A file system of 100 GiB with 5 GiB that only root can use, whose available GiB `left` gives.
    fn volume(
        self,
        (name, host): (&str, u8),
        (device, mountpoint, fstype): (&str, &str, &str),
        fixed: bool,
        size: impl Fn(i64) -> f64,
        left: impl Fn(i64) -> Option<f64>,
    ) -> Self {
        let own = format!(
            "node=\"{name}\",instance=\"10.44.0.{host}:9100\",device=\"/dev/{device}\",mountpoint=\"{mountpoint}\",fstype=\"{fstype}\""
        );
        let gib = |t, more: f64| Some((left(t)? + more) * GIB);
        self.exports("node_filesystem_size_bytes", &own, |t| {
            left(t).map(|_| size(t) * GIB)
        })
        .exports("node_filesystem_avail_bytes", &own, |t| gib(t, 0.0))
        .exports("node_filesystem_free_bytes", &own, |t| gib(t, 5.0))
        .exports("node_filesystem_readonly", &own, |t| {
            left(t).map(|_| f64::from(u8::from(fixed)))
        })
    }
}

fn days(t: i64) -> f64 {
    (t - at(START)) as f64 / DAY as f64
}

async fn uses(backend: Backend) {
    let (linux, mac) = (("app-dev", 9), ("studio", 10));
    let off = at("2026-12-29T20:20:00Z")..at("2026-12-29T22:50:00Z");
    let reboot = at("2026-12-30T01:30:00Z")..at("2026-12-30T01:32:00Z");
    let added = at("2026-12-30T04:30:00Z");
    let always = |_: i64| true;
    let root = ("vda1", "/", "ext4");
    let mut world = World::new(START, |_| false)
        .machine(
            linux.0,
            linux.1,
            |t| !reboot.contains(&t),
            |t| {
                if t < at("2026-12-29T11:00:00Z") {
                    0.2
                } else {
                    0.4
                }
            },
        )
        .memory(
            linux.0,
            linux.1,
            &[("MemTotal", 32.0), ("MemAvailable", 8.0), ("MemFree", 1.0)],
        )
        .volume(linux, root, false, |_| 100.0, |_| Some(60.0))
        // Fuller, and grows by 2 GiB each day.
        .volume(
            linux,
            ("vdb", "/data", "xfs"),
            false,
            |_| 100.0,
            |t| Some(28.0 - 2.0 * days(t)),
        )
        // The same device at another place, one that is gone after a restart and one that never changes.
        .volume(
            linux,
            ("vdb", "/mnt", "xfs"),
            false,
            |_| 100.0,
            |t| Some(28.0 - 2.0 * days(t)),
        )
        .volume(
            linux,
            ("shm", "/run", "tmpfs"),
            false,
            |_| 100.0,
            |_| Some(0.5),
        )
        .volume(
            linux,
            ("vdc", "/image", "ext4"),
            true,
            |_| 100.0,
            |_| Some(0.0),
        )
        // A Mac that is off for a while. Its idle time stands still then.
        .machine(mac.0, mac.1, |t| !off.contains(&t), |_| 0.1)
        .memory(
            mac.0,
            mac.1,
            &[
                ("total", 64.0),
                ("internal", 20.0),
                ("purgeable", 4.0),
                ("wired", 6.0),
                ("compressed", 10.0),
                ("free", 1.0),
                ("active", 30.0),
                ("inactive", 25.0),
            ],
        )
        .volume(
            mac,
            ("disk3s5", "/System/Volumes/Data", "apfs"),
            false,
            |_| 100.0,
            |_| Some(50.0),
        )
        // Another machine that nobody asks about, and one that had the name before.
        .machine("other", 11, always, |_| 1.0)
        .machine(linux.0, 77, always, |_| 1.0)
        .volume((linux.0, 77), root, false, |_| 100.0, |_| Some(0.1))
        // An address and a name that were another's until this machine was added.
        .machine("new", 12, always, |t| if t < added { 1.0 } else { 0.3 })
        .volume(
            ("new", 12),
            root,
            false,
            |_| 100.0,
            |t| Some(20.0 - days(t)),
        );
    for (name, host, device) in VOLUMES {
        let growing = |t: i64| Some(40.0 - 2.0 * days(t));
        let left = move |t: i64| match name {
            "late" => growing(t).filter(|_| t > at("2026-12-25T00:00:00Z")),
            "steady" => Some(40.0),
            "shrinking" => Some(20.0 + 2.0 * days(t)),
            "slow" => Some(40.0 - 0.1 * days(t)),
            _ => growing(t),
        };
        let size = move |t: i64| {
            let before = name == "resized" && t < at("2026-12-26T00:00:00Z");
            if before { 90.0 } else { 100.0 }
        };
        world = world.machine(name, host, always, |_| 0.5).volume(
            (name, host),
            (device, "/data", "ext4"),
            false,
            size,
            left,
        );
    }

    let mut query = query(NODE, Period::Day);
    let known = [linux, mac, ("new", 12), ("silent", 13)];
    let known = known
        .into_iter()
        .chain(VOLUMES.map(|(name, host, _)| (name, host)));
    let machines = known.map(|(name, host)| Machine {
        since: if name == "new" {
            DateTime::from_timestamp(added, 0).unwrap()
        } else {
            DateTime::UNIX_EPOCH
        },
        ..machine(Uuid::from_u128(host.into()), name, host)
    });
    query.reach.machines = machines.collect();
    query.reach.machines.push(Machine {
        address: None,
        ..machine(Uuid::from_u128(14), "unreachable", 14)
    });
    let source = backend.store(world).await;
    let reply = source.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let of = |host: u128| -> &MachineUse {
        let mut found = reply.machines.iter();
        found.find(|one| one.id == Uuid::from_u128(host)).unwrap()
    };
    let close = |value: Option<f64>, expected: f64| {
        assert!(
            value.is_some_and(|v| (v - expected).abs() < 0.005),
            "{value:?} is not {expected}"
        );
    };

    // Busy CPU leaves out both kinds of waiting. A reboot takes two scrapes and none of the shares.
    let linux = of(9);
    close(linux.cpu.current.value, 0.4);
    close(linux.cpu.previous.value, 0.2);
    assert_eq!(linux.cpu.previous.coverage, Coverage::Complete);
    // The hour of the reboot is left out, and the others compare.
    assert_eq!(linux.cpu.current.coverage, Coverage::Incomplete);
    let change = linux.cpu.change.unwrap();
    close(Some(change.difference), 0.2);
    let missed = vec![Reason::MissedScrapes];
    let (value, coverage, reasons) = bucket(&linux.cpu, "2026-12-30T01:00:00Z");
    close(value, 0.4);
    assert_eq!((coverage, &reasons), (Coverage::Incomplete, &missed));
    assert_eq!(
        linux.newest_scrape,
        Some("2026-12-30T10:41:17Z".parse().unwrap())
    );
    // Memory is what each platform counts as in use.
    close(linux.memory.current.value, 0.75);
    let mac = of(10);
    close(mac.memory.current.value, 0.5);
    close(mac.cpu.current.value, 0.1);
    let change = mac.memory.change;
    assert_eq!(change, None, "the current window misses three hours");

    // The hour the Mac was off is a gap, and those it was on for most and for less than half of are told apart.
    let gone = (None, Coverage::Gap, missed.clone());
    assert_eq!(bucket(&mac.cpu, "2026-12-29T21:00:00Z"), gone);
    assert_eq!(bucket(&mac.cpu, "2026-12-29T22:00:00Z"), gone);
    assert_eq!(bucket(&mac.cpu, "2026-12-29T20:00:00Z"), gone);
    let (_, coverage, _) = bucket(&mac.cpu, "2026-12-29T19:00:00Z");
    assert_eq!(coverage, Coverage::Complete);

    // Nothing from before it was added is the machine's.
    let new = of(12);
    close(new.cpu.current.value, 0.3);
    assert_eq!(bucket(&new.cpu, "2026-12-30T04:00:00Z"), gone);
    assert_eq!(new.cpu.previous.value, None);
    for silent in [of(13), of(14)] {
        assert_eq!(silent.newest_scrape, None);
        assert_eq!(
            silent.cpu.current,
            Count::new(None, BTreeSet::from([Reason::MissedScrapes]))
        );
        assert_eq!(silent.disk, Disk::gap(Reason::MissedScrapes));
    }
    // It is scraped, and has no memory that is counted.
    assert_eq!(
        of(21).memory.current,
        Count::new(None, BTreeSet::from([Reason::Absent]))
    );

    // The fullest volume that lasts and can be written, without what root keeps.
    let volume = |host| of(host).disk.fullest.clone().unwrap();
    let data = volume(9);
    let left = 28.0 - 2.0 * days(at(NOW));
    assert_eq!((&*data.mountpoint, data.size_bytes), ("/data", 100.0 * GIB));
    assert!((data.available_bytes / GIB - left).abs() < 0.01, "{data:?}");
    assert!((data.used - (95.0 - left) / 95.0).abs() < 0.001, "{data:?}");
    let Forecast::Full { at: full } = data.forecast else {
        panic!("{data:?}")
    };
    let expected = at(NOW) as f64 + left / 2.0 * DAY as f64;
    assert!((full.timestamp() as f64 - expected).abs() < 600.0, "{full}");
    assert_eq!(volume(10).mountpoint, "/System/Volumes/Data");
    for (host, reason) in [
        (10, NoForecast::NotGrowing),
        (12, NoForecast::MissingHistory),
        (21, NoForecast::Resized),
        (22, NoForecast::MissingHistory),
        (23, NoForecast::NotGrowing),
        (24, NoForecast::NotGrowing),
        (25, NoForecast::NotGrowing),
    ] {
        assert_eq!(volume(host).forecast, Forecast::None { reason }, "{host}");
    }
}

#[tokio::test]
async fn dashboard_shows_how_busy_each_machine_is_and_forecasts_only_steady_growth() {
    uses(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_shows_the_same_of_machines_with_a_real_prometheus() {
    uses(Backend::Prometheus).await;
}

/// A machine whose exporter saw `old` mounts come and go before the last week and has `recent` ones in it, beside its root.
fn mounts(old: usize, recent: usize) -> World {
    let mut world = World::new("2026-10-31T00:00:00Z", |_| false).volume(
        ("app-dev", 9),
        ("vda1", "/", "ext4"),
        false,
        |_| 100.0,
        |t| Some(80.0 - 0.5 * (t - at("2026-10-31T00:00:00Z")) as f64 / DAY as f64),
    );
    world = world.exports(
        "node_exporter_build_info",
        "node=\"app-dev\",instance=\"10.44.0.9:9100\",version=\"1\"",
        |_| Some(1.0),
    );
    for i in 0..old + recent {
        let labels = format!(
            "node=\"app-dev\",instance=\"10.44.0.9:9100\",device=\"/dev/s{i}\",mountpoint=\"/mnt/{i}\",fstype=\"ext4\""
        );
        let seen = at(NOW)
            - if i < old {
                8 * DAY + i as i64 * 60
            } else {
                2 * DAY
            };
        world.series.push((
            format!("node_filesystem_size_bytes{{job=\"node_exporter\",{labels}}}"),
            vec![(seen, GIB)],
        ));
    }
    world
}

/// The volumes are read as the period ends and a week before it, so the mounts of the two periods before that count for none of
/// them, and every period has the same.
async fn volumes(backend: Backend) {
    let ask = async |source: &super::Source, period| {
        let query = query(NODE, period);
        let reply = source.ask(&query).await;
        assert_eq!(reply.fault(&query), None);
        reply.machines[0].disk.clone()
    };
    let periods = [Period::Day, Period::Week, Period::Month];
    let (many, full, over) = futures::join!(
        backend.store(mounts(MAX_VOLUMES + 1, 5)),
        // With the root these are the most there may be.
        backend.store(mounts(1, MAX_VOLUMES - 1)),
        backend.store(mounts(1, MAX_VOLUMES)),
    );
    for period in periods {
        let disk = ask(&many, period).await;
        assert_eq!(disk, ask(&many, Period::Day).await, "{period:?}");
        let volume = disk.fullest.unwrap();
        assert_eq!(volume.mountpoint, "/");
        assert!(matches!(volume.forecast, Forecast::Full { .. }));
        assert!(ask(&full, period).await.fullest.is_some(), "{period:?}");
        let refused = Disk::gap(Reason::TooLarge);
        assert_eq!(ask(&over, period).await, refused, "{period:?}");
    }
}

#[tokio::test]
async fn dashboard_reads_the_same_disks_in_every_period() {
    volumes(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_reads_the_same_disks_with_a_real_prometheus() {
    volumes(Backend::Prometheus).await;
}

/// Where Incus has the storage pool of the Instances, which is mounted nowhere itself.
const POOL: &str = "/var/lib/incus/storage-pools/instances";

impl World {
    /// `count` volumes of Instances on a machine, which came and went through the week before [`NOW`]. Every scrape of their time has
    /// a sample: most were there for some hours, and one in twenty for three days. They are nearly full.
    fn instances(mut self, (name, host): (&str, u8), count: i64) -> Self {
        const HOUR: i64 = 3600;
        let kinds = [
            "containers",
            "containers",
            "virtual-machines",
            "custom",
            "containers-snapshots",
        ];
        for i in 0..count {
            let kind = kinds[usize::try_from(i).unwrap() % kinds.len()];
            let life = if i % 20 == 0 { 72 } else { 2 + i % 3 } * HOUR;
            let first = at(NOW) - 7 * DAY + i * 7 * DAY / count;
            let own = format!(
                "node=\"{name}\",instance=\"10.44.0.{host}:9100\",device=\"fast/instances/{kind}/task-{i}\",mountpoint=\"{POOL}/{kind}/task-{i}\",fstype=\"zfs\""
            );
            let scrapes = self.scrapes.iter().copied();
            let scrapes: Vec<_> = scrapes
                .filter(|t| (first..first + life).contains(t))
                .collect();
            for (what, value) in [
                ("size_bytes", 100.0 * GIB),
                ("avail_bytes", GIB),
                ("free_bytes", GIB),
                ("readonly", 0.0),
            ] {
                self.series.push((
                    format!("node_filesystem_{what}{{job=\"node_exporter\",{own}}}"),
                    scrapes.iter().map(|t| (*t, value)).collect(),
                ));
            }
        }
        self
    }
}

/// More volumes of Instances came and went in the week than may be read, and each machine still has its own fullest disk.
async fn instances(backend: Backend) {
    const INSTANCES: i64 = 1500;
    assert!(usize::try_from(INSTANCES).unwrap() > MAX_VOLUMES);
    let (large, small, plain) = (("large", 1), ("small", 2), ("plain", 3));
    let since = at("2026-12-22T00:00:00Z");
    let mut world = World::new(START, |_| false);
    for (name, host) in [large, small, plain] {
        let own = format!("node=\"{name}\",instance=\"10.44.0.{host}:9100\",version=\"1\"");
        world = world.exports("node_exporter_build_info", &own, |_| Some(1.0));
    }
    let growing = |t: i64| Some(30.0 - (t - since) as f64 / DAY as f64);
    for (own, volume, left) in [
        (large, ("nvme0n1p2", "/", "ext4"), 60.0),
        (large, ("nvme0n1p1", "/boot/efi", "vfat"), 90.0),
        (large, ("fast/docker", "/fast/docker", "zfs"), 50.0),
        (large, ("tank", "/tank", "zfs"), 55.0),
        (large, ("tank/movies", "/tank/media/movies", "zfs"), 40.0),
        (
            large,
            ("loop0", "/var/lib/incus/storage-pools/proof", "btrfs"),
            45.0,
        ),
        (small, ("sda2", "/", "ext4"), 70.0),
        (plain, ("sda1", "/boot/efi", "vfat"), 90.0),
    ] {
        world = world.volume(own, volume, false, |_| 100.0, |_| Some(left));
    }
    let world = world
        .volume(large, ("fast", "/fast", "zfs"), false, |_| 100.0, growing)
        .volume(plain, ("sda2", "/", "ext4"), false, |_| 100.0, growing)
        .instances(large, INSTANCES - 300)
        .instances(small, 300);
    let source = backend.store(world).await;
    for period in [Period::Day, Period::Week, Period::Month] {
        let mut query = about(&["large", "small", "plain"]);
        query.period = period;
        let reply = source.ask(&query).await;
        assert_eq!(reply.fault(&query), None);
        let disks = reply.machines.iter().map(|machine| {
            let disk = &machine.disk;
            let volume = disk.fullest.as_ref();
            volume.unwrap_or_else(|| panic!("{period:?}: {disk:?}"))
        });
        let disks: Vec<_> = disks.collect();
        let names: Vec<_> = disks.iter().map(|disk| &*disk.mountpoint).collect();
        assert_eq!(names, ["/fast", "/", "/"], "{period:?}");
        for disk in [disks[0], disks[2]] {
            let left = growing(at(NOW)).unwrap();
            assert!((disk.available_bytes / GIB - left).abs() < 0.01, "{disk:?}");
            let Forecast::Full { at: full } = disk.forecast else {
                panic!("{disk:?}")
            };
            let expected = at(NOW) as f64 + left * DAY as f64;
            assert!((full.timestamp() as f64 - expected).abs() < 600.0, "{full}");
        }
        let reason = NoForecast::NotGrowing;
        assert_eq!(disks[1].forecast, Forecast::None { reason });
    }
}

#[tokio::test]
async fn dashboard_reads_the_disks_of_machines_however_many_instances_came_and_went() {
    instances(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_reads_the_same_disks_beside_instances_with_a_real_prometheus() {
    instances(Backend::Prometheus).await;
}

/// Only what Incus mounts under a pool is no disk of the machine. Each of these is the fullest file system of a machine of its own.
async fn in_pools(backend: Backend) {
    let pools = "/var/lib/incus/storage-pools";
    let mounts = [
        // The volumes of Incus, and what they hold.
        (false, format!("{POOL}/containers/app_instance-1")),
        (false, format!("{POOL}/virtual-machines/app_vm-1")),
        (false, format!("{POOL}/custom/app_shared")),
        (false, format!("{POOL}/containers-snapshots/app_i-1/before")),
        (false, format!("{POOL}/virtual-machines-snapshots/vm/s")),
        (false, format!("{POOL}/custom-snapshots/app_shared/s")),
        (false, format!("{POOL}/containers/app_instance-1/rootfs")),
        // The pools and the folders around them.
        (true, POOL.to_owned()),
        (true, format!("{pools}/containers")),
        (true, format!("{POOL}/containers")),
        (true, "/var/lib/incus".to_owned()),
        (true, pools.to_owned()),
        (true, "/var/lib/incus/disks".to_owned()),
        // What only begins or ends alike.
        (true, format!("{POOL}/containers-old/app_instance-1")),
        (true, format!("{POOL}/customers/app")),
        (true, "/var/lib/incus-old/storage-pools/p/custom/v".into()),
        (true, "/var/lib/incus/storage-pools-old/p/custom/v".into()),
        (true, format!("/mnt{POOL}/containers/app_instance-1")),
        // An Incus with its data elsewhere.
        (true, "/srv/incus/storage-pools/p/containers/i-1".into()),
        (true, "/fast/instances".into()),
    ];
    let names: Vec<_> = (1..=mounts.len()).map(|i| format!("m{i}")).collect();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    let mut world = World::new("2026-12-30T09:00:00Z", |_| false);
    for ((name, host), (_, mount)) in names.iter().zip(1_u8..).zip(&mounts) {
        let own = format!("node=\"{name}\",instance=\"10.44.0.{host}:9100\",version=\"1\"");
        world = world
            .exports("node_exporter_build_info", &own, |_| Some(1.0))
            .volume(
                (name, host),
                ("vda1", "/", "ext4"),
                false,
                |_| 100.0,
                |_| Some(50.0),
            )
            .volume(
                (name, host),
                ("vdb", mount, "zfs"),
                false,
                |_| 100.0,
                |_| Some(5.0),
            );
    }
    let query = about(&names);
    let reply = backend.store(world).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    for (machine, (counts, mount)) in reply.machines.iter().zip(&mounts) {
        let volume = machine.disk.fullest.as_ref().unwrap();
        let expected = if *counts { mount } else { "/" };
        assert_eq!(volume.mountpoint, expected, "{mount}");
    }
}

#[tokio::test]
async fn dashboard_leaves_out_only_what_incus_mounts_under_a_pool() {
    in_pools(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_leaves_out_the_same_with_a_real_prometheus() {
    in_pools(Backend::Prometheus).await;
}

/// The size check counts exactly the volumes that the queries read.
#[tokio::test]
async fn dashboard_checks_the_size_of_the_volumes_it_reads() {
    let (url, asked) = stand_in(World::new("2026-12-30T09:00:00Z", |_| false)).await;
    answer(&url, &about(&["app-dev"]), PATIENCE).await;
    let asked = asked.lock().unwrap();
    let asked = asked.iter().filter(|one| one.contains("node_filesystem_"));
    let asked: Vec<_> = asked.collect();
    assert_eq!(asked.len(), 7, "one check and six reads: {asked:?}");
    let labels = asked.iter().flat_map(|one| {
        let selectors = one.split("node_filesystem_").skip(1);
        selectors.map(|one| &one[one.find('{').unwrap()..=one.find('}').unwrap()])
    });
    let labels: Vec<_> = labels.collect();
    assert_eq!(labels.len(), 8, "sizes are read beside what is read-only");
    assert!(labels[0].contains("fstype=~") && labels[0].contains("mountpoint!~"));
    assert!(labels.iter().all(|one| *one == labels[0]), "{labels:?}");
}

/// However many machines there are, the number of queries is the same.
#[tokio::test]
async fn dashboard_asks_about_all_machines_at_once() {
    let mut counts = Vec::new();
    for machines in [1, 20] {
        let (url, asked) = stand_in(World::new("2026-12-30T09:00:00Z", |_| false)).await;
        let mut query = query(NODE, Period::Day);
        let own = (1..=machines).map(|i| machine(Uuid::from_u128(i.into()), &format!("m{i}"), i));
        query.reach.machines = own.collect();
        let reply = answer(&url, &query, PATIENCE).await;
        assert_eq!(reply.fault(&query), None);
        let asked = asked.lock().unwrap();
        counts.push(
            asked
                .iter()
                .filter(|asked| asked.contains("node_exporter"))
                .count(),
        );
    }
    assert!(counts[0] > 0 && counts[0] == counts[1], "{counts:?}");
}

/// A question about the last day of the machines with these names, at the addresses of their places.
fn about(names: &[&str]) -> Query {
    let mut query = query(NODE, Period::Day);
    let machines = names.iter().zip(1_u8..);
    query.reach.machines = machines
        .map(|(name, host)| machine(Uuid::from_u128(host.into()), name, host))
        .collect();
    query
}

/// A machine whose exporter goes from the port of Docker to that of the host in the middle of an hour, as it starts to work.
async fn moves(backend: Backend) {
    let moved = at("2026-12-29T15:30:00Z");
    let mut world = World::new(START, |_| false);
    for (port, before) in [(19100, true), (9100, false)] {
        let own = format!("node=\"moved\",instance=\"10.44.0.1:{port}\"");
        let up = move |t: i64| (t < moved) == before;
        let share = if before { 0.2 } else { 0.8 };
        let busy = move |t: i64| if t < moved { 0.2 } else { 0.8 };
        world = world
            .exporter(&own, up, busy, |_| true)
            .exports("node_memory_MemTotal_bytes", &own, move |t| {
                up(t).then_some(10.0 * GIB)
            })
            .exports("node_memory_MemAvailable_bytes", &own, move |t| {
                up(t).then_some(10.0 * GIB * (1.0 - share))
            });
    }
    let query = about(&["moved"]);
    let reply = backend.store(world).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let machine = &reply.machines[0];
    for series in [&machine.memory, &machine.cpu] {
        let near = |value: Option<f64>, expected: f64| {
            let found = value.is_some_and(|value| (value - expected).abs() < 0.01);
            assert!(found, "{:?}: {value:?} is not {expected}", series.metric);
        };
        let (value, coverage, reasons) = bucket(series, "2026-12-29T15:00:00Z");
        near(value, 0.5);
        assert_eq!(
            (coverage, reasons),
            (Coverage::Incomplete, vec![Reason::Moved])
        );
        for (start, share) in [("2026-12-29T14:00:00Z", 0.2), ("2026-12-29T17:00:00Z", 0.8)] {
            let (value, coverage, _) = bucket(series, start);
            near(value, share);
            assert_eq!(coverage, Coverage::Complete);
        }
        // Four and a half hours at one share, and the rest of 23 hours and 42 minutes at the other.
        near(series.current.value, (4.5 * 0.2 + 19.2 * 0.8) / 23.7);
        assert_eq!(series.current.coverage, Coverage::Incomplete);
        // Without the hour of the move.
        let change = series.change.map(|change| change.difference);
        near(change, (4.0 * 0.2 + 18.7 * 0.8) / 22.7 - 0.2);
    }
}

#[tokio::test]
async fn dashboard_adds_up_both_ports_of_an_exporter_that_moved() {
    moves(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_adds_up_both_ports_with_a_real_prometheus() {
    moves(Backend::Prometheus).await;
}

/// Exporters that answer every scrape, one of whose collectors gives nothing for most of an hour and for a part of another.
async fn sparse(backend: Backend) {
    let measured = |t: i64| {
        let mostly_out = at("2026-12-29T15:00:00Z")..at("2026-12-29T16:00:00Z");
        let partly_out = at("2026-12-29T17:00:00Z")..at("2026-12-29T17:20:00Z");
        // One sample is left of the first hour, at the half of it.
        !partly_out.contains(&t) && (!mostly_out.contains(&t) || t == mostly_out.start + 1817)
    };
    let mut world = World::new(START, |_| false);
    for (host, name, no_memory) in [(1, "memory", true), (2, "cpu", false)] {
        let own = format!("node=\"{name}\",instance=\"10.44.0.{host}:9100\"");
        world = world.machine(name, host, |_| true, |_| 0.3);
        for (metric, gib) in [("MemTotal", 10.0), ("MemAvailable", 6.0)] {
            let metric = format!("node_memory_{metric}_bytes");
            world = world.exports(&metric, &own, move |t| {
                (!no_memory || measured(t)).then_some(gib * GIB)
            });
        }
        if !no_memory {
            for (series, samples) in &mut world.series {
                if series.starts_with("node_cpu") && series.contains("node=\"cpu\"") {
                    samples.retain(|(t, _)| measured(*t));
                }
            }
        }
    }
    let query = about(&["memory", "cpu"]);
    let reply = backend.store(world).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let [memory, cpu] = &*reply.machines else {
        panic!("{:?}", reply.machines)
    };
    for (lacking, whole) in [(&memory.memory, &memory.cpu), (&cpu.cpu, &cpu.memory)] {
        let gap = (None, Coverage::Gap, vec![Reason::Absent]);
        assert_eq!(bucket(lacking, "2026-12-29T15:00:00Z"), gap);
        let (value, coverage, reasons) = bucket(lacking, "2026-12-29T17:00:00Z");
        assert!(
            value.is_some_and(|value| value > 0.29 && value < 0.41),
            "{value:?}"
        );
        assert_eq!(
            (coverage, reasons),
            (Coverage::Incomplete, vec![Reason::Absent])
        );
        assert_eq!(
            bucket(lacking, "2026-12-29T18:00:00Z").1,
            Coverage::Complete
        );
        assert_eq!(lacking.current.coverage, Coverage::Incomplete);
        assert_eq!(lacking.change, None);
        // What the other collector gave is as good as ever.
        assert_eq!(whole.current.coverage, Coverage::Complete, "{whole:?}");
        assert!(whole.change.is_some());
    }
}

#[tokio::test]
async fn dashboard_measures_the_coverage_of_each_collector() {
    sparse(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_measures_the_same_coverage_with_a_real_prometheus() {
    sparse(Backend::Prometheus).await;
}

/// The boot partition of a UEFI machine is a volume as any other. What is gone after a restart or cannot be written is none.
async fn boot(backend: Backend) {
    let own = ("uefi", 1);
    let world = World::new(START, |_| false)
        .machine(own.0, own.1, |_| true, |_| 0.1)
        .volume(own, ("vda2", "/", "ext4"), false, |_| 100.0, |_| Some(57.0))
        .volume(
            own,
            ("vda1", "/boot/efi", "vfat"),
            false,
            |_| 100.0,
            |_| Some(4.75),
        )
        .volume(
            own,
            ("tmpfs", "/run", "tmpfs"),
            false,
            |_| 100.0,
            |_| Some(0.5),
        )
        .volume(
            own,
            ("overlay", "/merged", "overlay"),
            false,
            |_| 100.0,
            |_| Some(0.5),
        )
        .volume(
            own,
            ("sr0", "/media", "iso9660"),
            true,
            |_| 100.0,
            |_| Some(0.0),
        )
        .volume(
            own,
            ("vdb1", "/fixed", "vfat"),
            true,
            |_| 100.0,
            |_| Some(0.0),
        );
    let query = about(&["uefi"]);
    let reply = backend.store(world).await.ask(&query).await;
    let volume = reply.machines[0].disk.fullest.as_ref().unwrap();
    assert_eq!(volume.mountpoint, "/boot/efi");
    assert!((volume.used - 0.95).abs() < 0.001, "{volume:?}");
}

#[tokio::test]
async fn dashboard_takes_a_full_boot_partition_for_the_fullest_volume() {
    boot(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_takes_the_same_volume_with_a_real_prometheus() {
    boot(Backend::Prometheus).await;
}

/// Machines whose exporters go from port to port and back while they run. Each is at the port of the last change before, and
/// works the share that goes with it. Its CPU time goes on whatever port shows it.
async fn returns(backend: Backend) {
    const PLACES: [(&str, &[Place]); 5] = [
        (
            "back",
            &[
                (START, 9100, 0.2),
                ("2026-12-28T08:00:00Z", 9200, 0.8),
                ("2026-12-28T16:00:00Z", 9100, 0.2),
            ],
        ),
        (
            "swapped",
            &[
                (START, 9100, 0.2),
                ("2026-12-29T15:10:00Z", 9200, 0.8),
                ("2026-12-29T15:20:00Z", 9100, 0.2),
                ("2026-12-29T15:40:00Z", 9200, 0.8),
            ],
        ),
        (
            "onward",
            &[
                (START, 9100, 0.2),
                ("2026-12-29T15:20:00Z", 9200, 0.8),
                ("2026-12-29T15:40:00Z", 9100, 0.2),
                ("2026-12-29T15:50:00Z", 9300, 0.8),
            ],
        ),
        (
            "across",
            &[
                (START, 9100, 0.2),
                ("2026-12-29T14:57:00Z", 9200, 0.8),
                ("2026-12-29T15:20:00Z", 9100, 0.2),
            ],
        ),
        (
            "late",
            &[
                (START, 9100, 0.2),
                ("2026-12-30T10:10:00Z", 9200, 0.8),
                ("2026-12-30T10:41:00Z", 9100, 0.2),
            ],
        ),
    ];
    let mut world = World::new(START, |_| false);
    for ((name, places), host) in PLACES.into_iter().zip(1_u8..) {
        world = world.places(name, host, places, |_| true, |_, _| true);
    }
    let source = backend.store(world).await;
    let day = about(&PLACES.map(|(name, _)| name));
    let month = Query {
        period: Period::Month,
        ..day.clone()
    };
    // Just after a scrape that no whole minute follows any more.
    let late = Query {
        end: "2026-12-30T10:41:50Z".parse().unwrap(),
        ..day.clone()
    };
    let (days, months, lates) =
        futures::join!(source.ask(&day), source.ask(&month), source.ask(&late));
    let near = |value: Option<f64>, expected: f64, about: &str| {
        let found = value.is_some_and(|value| (value - expected).abs() < 0.01);
        assert!(found, "{about}: {value:?} is not {expected}");
    };
    let moved = vec![Reason::Moved];
    for (reply, name, start, cpu, memory) in [
        // Eight hours at each: what the first port shows at the end spans the time at the second.
        (&months, "back", "2026-12-28T00:00:00Z", 0.4, 0.4),
        (&days, "onward", "2026-12-29T15:00:00Z", 0.5, 0.5),
        // Each port shows a part of the time at the other at the end.
        (&days, "swapped", "2026-12-29T15:00:00Z", 0.5, 0.5),
        // The port that the hour ends at was left just before the hour began.
        (&days, "across", "2026-12-29T14:00:00Z", 0.23, 0.23),
        (&days, "across", "2026-12-29T15:00:00Z", 0.4, 0.4),
        (&lates, "late", "2026-12-30T10:00:00Z", 0.65, 0.65),
    ] {
        let place = PLACES.iter().position(|(one, _)| *one == name).unwrap();
        let machine = &reply.machines[place];
        let (value, coverage, reasons) = bucket(&machine.memory, start);
        near(value, memory, &format!("memory of {name}"));
        assert_eq!(
            (coverage, &reasons),
            (Coverage::Incomplete, &moved),
            "{name}"
        );
        let (value, coverage, reasons) = bucket(&machine.cpu, start);
        assert_eq!(&reasons, &moved, "{name}: {value:?}");
        near(value, cpu, &format!("CPU of {name}"));
        assert_eq!(coverage, Coverage::Incomplete);
        // One hour of a day may be left out, and not two. Of the month before nothing is known.
        let compared = !["back", "across"].contains(&name);
        assert_eq!(machine.cpu.change.is_some(), compared, "{name}");
    }
    // One day of eight and a half has twice the share of the others.
    let back = &months.machines[0].cpu.current;
    near(back.value, 0.2 + 0.2 / 8.446, "the month");
    assert!(back.value.unwrap() < 0.227, "{back:?}");
    for (query, reply) in [(&day, &days), (&month, &months), (&late, &lates)] {
        assert_eq!(reply.fault(query), None);
    }
}

#[tokio::test]
async fn dashboard_counts_no_time_twice_when_an_exporter_returns_to_its_port() {
    returns(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_counts_no_time_twice_with_a_real_prometheus() {
    returns(Backend::Prometheus).await;
}

/// A machine that starts again while its exporter is at another port, from which that then returns. What each port saw counts.
async fn restarts(backend: Backend) {
    const BACK: [Place; 3] = [
        (START, 9100, 0.2),
        ("2026-12-28T08:00:00Z", 9200, 0.8),
        ("2026-12-28T16:00:00Z", 9100, 0.2),
    ];
    // Two minutes each: soon after the first switch, half way, an hour before the return, and just before it.
    const RESTARTS: [&str; 4] = [
        "2026-12-28T08:05:00Z",
        "2026-12-28T12:00:00Z",
        "2026-12-28T15:00:00Z",
        "2026-12-28T15:50:00Z",
    ];
    let mut world = World::new(START, |_| false);
    for (restart, host) in RESTARTS.into_iter().zip(1_u8..) {
        let off = at(restart)..at(restart) + 120;
        let name = format!("restart{host}");
        world = world.places(&name, host, &BACK, |t| !off.contains(&t), |_, _| true);
    }
    let query = Query {
        period: Period::Month,
        ..about(&["restart1", "restart2", "restart3", "restart4"])
    };
    let reply = backend.store(world).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    for (restart, machine) in RESTARTS.iter().zip(&reply.machines) {
        for series in [&machine.cpu, &machine.memory] {
            let (value, coverage, reasons) = bucket(series, "2026-12-28T00:00:00Z");
            assert!(
                value.is_some_and(|value| (value - 0.4).abs() < 0.01),
                "{:?} with {restart}: {value:?}",
                series.metric
            );
            assert_eq!(coverage, Coverage::Incomplete);
            assert_eq!(reasons, [Reason::MissedScrapes, Reason::Moved]);
            let window = series.current.value;
            assert!(
                window.is_some_and(|value| value > 0.221 && value < 0.227),
                "{restart}: {window:?}"
            );
        }
    }
}

#[tokio::test]
async fn dashboard_keeps_what_each_port_saw_when_the_machine_starts_again() {
    restarts(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_keeps_what_each_port_saw_with_a_real_prometheus() {
    restarts(Backend::Prometheus).await;
}

/// Exporters that go to another port and back, and answer at one of them without their CPU time.
async fn blind(backend: Backend) {
    const BRIEFLY: [Place; 3] = [
        (START, 9100, 0.2),
        ("2026-12-29T15:10:00Z", 9200, 0.8),
        ("2026-12-29T15:50:00Z", 9100, 0.2),
    ];
    let returned = at(BRIEFLY[2].0);
    let world = World::new(START, |_| false)
        .places("returned", 1, &BRIEFLY, |_| true, |t, _| t < returned)
        .places("between", 2, &BRIEFLY, |_| true, |_, port| port == 9100);
    let query = about(&["returned", "between"]);
    let reply = backend.store(world).await.ask(&query).await;
    assert_eq!(reply.fault(&query), None);
    let near = |value: Option<f64>, expected: f64| {
        let found = value.is_some_and(|value| (value - expected).abs() < 0.01);
        assert!(found, "{value:?} is not {expected}");
    };
    let hour = "2026-12-29T15:00:00Z";
    for machine in &reply.machines {
        let (value, coverage, reasons) = bucket(&machine.memory, hour);
        near(value, 0.6);
        assert_eq!(
            (coverage, reasons),
            (Coverage::Incomplete, vec![Reason::Moved])
        );
    }
    // The ten minutes before and the forty at the other port count, without the ten after the return.
    let returned = &reply.machines[0].cpu;
    let (value, coverage, reasons) = bucket(returned, hour);
    near(value, 0.68);
    assert_eq!(coverage, Coverage::Incomplete);
    assert_eq!(reasons, [Reason::Absent, Reason::Moved]);
    // The other twenty hours of the window are at one share or have no CPU time.
    near(returned.current.value, (4.0 * 0.2 + 0.68) / 5.0);
    // Without the forty minutes less than half of the hour is known.
    let gap = (None, Coverage::Gap, vec![Reason::Absent]);
    assert_eq!(bucket(&reply.machines[1].cpu, hour), gap);
}

#[tokio::test]
async fn dashboard_keeps_the_cpu_time_of_both_ports_when_one_stops_measuring_it() {
    blind(Backend::StandIn).await;
}

#[tokio::test]
#[ignore = "runs a real Prometheus"]
async fn dashboard_keeps_the_same_cpu_time_with_a_real_prometheus() {
    blind(Backend::Prometheus).await;
}

/// Only the buckets in which an exporter moved are read again, and only for its machine. When that takes too long they are
/// gaps, and everything else stays.
#[tokio::test]
async fn dashboard_reads_only_the_buckets_of_a_move_again() {
    const ONCE: [Place; 2] = [(START, 9100, 0.2), ("2026-12-29T15:30:00Z", 9200, 0.8)];
    let world = || {
        World::new(START, |_| false)
            .places("moved", 1, &ONCE, |_| true, |_, _| true)
            .places("still", 2, &ONCE[..1], |_| true, |_, _| true)
    };
    let query = about(&["moved", "still"]);
    let again = |asked: &str| asked.contains("sum_over_time(increase(");
    let (url, asked) = stand_in(world()).await;
    let whole = answer(&url, &query, PATIENCE).await;
    let asked: Vec<_> = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|one| again(one))
        .cloned()
        .collect();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].contains("node=~\"moved\""), "{asked:?}");

    let client = hardened_client(PATIENCE, PATIENCE).build().unwrap();
    let slow = get(async move |uri: axum::http::Uri, Params(p): Parameters| {
        if p.get("query").is_some_and(|query| again(query)) {
            std::future::pending::<()>().await;
        }
        let answer = client.get(format!("{url}{uri}")).send().await.unwrap();
        answer.bytes().await.unwrap()
    });
    let url = serve(Router::new().fallback(slow)).await;
    let late = answer(&url, &query, Duration::from_secs(5)).await;
    assert_eq!(late.fault(&query), None);
    let hour = "2026-12-29T15:00:00Z";
    let gap = (None, Coverage::Gap, vec![Reason::Moved, Reason::TimedOut]);
    assert_eq!(bucket(&late.machines[0].cpu, hour), gap);
    for start in ["2026-12-29T14:00:00Z", "2026-12-29T16:00:00Z"] {
        let own = bucket(&late.machines[0].cpu, start);
        assert_eq!(own.1, Coverage::Complete);
        assert_eq!(own, bucket(&whole.machines[0].cpu, start));
    }
    assert_eq!(late.machines[0].memory, whole.machines[0].memory);
    assert_eq!(late.machines[1], whole.machines[1]);
}
