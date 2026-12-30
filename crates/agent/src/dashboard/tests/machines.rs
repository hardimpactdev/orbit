//! What the exporters of the machines say, with everything that keeps a value or a forecast from being one.

use orbit_proto::dashboard::{Disk, Forecast, MachineUse, NoForecast};

use super::*;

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
    if let Some(p) = form("sum by (LABEL) (count_over_time(SERIES[Nms]))") {
        return Some(grouped(&p[0], &p[1], &|s| {
            some(within(s, t, number(&p[2])))
        }));
    }
    if let Some(p) = form("sum by (LABEL) (increase(SERIES[Nms]))") {
        let range = number(&p[2]);
        return Some(grouped(&p[0], &p[1], &|s| {
            increase(within(s, t, range), t, range)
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

impl World {
    /// A machine called `name` at `10.44.0.<host>`, which is up when `up` says so and works `busy` of its time.
    fn machine(
        self,
        name: &str,
        host: u8,
        up: impl Fn(i64) -> bool,
        busy: impl Fn(i64) -> f64,
    ) -> Self {
        let own = format!("node=\"{name}\",instance=\"10.44.0.{host}:9100\"");
        let mut world = self.exports(
            "node_exporter_build_info",
            &format!("{own},version=\"1\""),
            |t| up(t).then_some(1.0),
        );
        // CPU time goes on only while the machine is on, and starts again when it does.
        let mut spent = HashMap::new();
        let (mut worked, mut rested) = (0.0, 0.0);
        for t in (at(START)..at(NOW) + 180).step_by(60).map(|t| t + 17) {
            if up(t) {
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
    assert_eq!(linux.cpu.change, None);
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
    assert_eq!(change, None, "the current window is not complete");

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
