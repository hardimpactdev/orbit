//! How busy the machines are, from the `node_exporter` of each.
//!
//! One query asks about all machines, however many there are. The exporters' series hold no identity but the name and the
//! WireGuard address that the machine had at the time. Both have to match, and what is from before the machine was added counts
//! for none: a name and an address can have been another machine's.
//!
//! CPU and memory are read in the buckets of the period. The volumes are read as the period ends, with the week before it.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::SocketAddrV4,
};

use chrono::{DateTime, TimeDelta, Utc};
use futures::{future::try_join_all, join, try_join};
use orbit_proto::{
    dashboard::{
        Count, Disk, Forecast, Machine, MachineUse, Metric, NoForecast, Query, Reason, Series,
        Volume, Window,
    },
    metrics::NODE_EXPORTER_JOB,
};

use super::{Line, Load, Prometheus, Run, SCRAPE, number, runs};

/// The most series of CPU time: one for each mode of each thread. A month of that many takes most of the time an answer has.
const MAX_CPU_SERIES: usize = 4000;
const MAX_VOLUMES: usize = 1000;
/// The file systems that keep their data over a restart.
const PERSISTENT: &str = "ext[234]|xfs|btrfs|zfs|f2fs|bcachefs|apfs|hfs";
/// The labels that lead to a machine.
const MACHINE: [&str; 2] = ["node", "instance"];
/// How much of a volume's past a forecast takes.
const WEEK: TimeDelta = TimeDelta::days(7);
/// Later than this a forecast says no more than that the volume hardly grows.
const FARTHEST: f64 = 365.0 * 24.0 * 3600.0;

/// How busy each machine that `query` reaches is, in their order.
pub(super) async fn read(prometheus: &Prometheus<'_>, query: &Query) -> Vec<MachineUse> {
    let machines = &query.reach.machines;
    if machines.iter().all(|machine| machine.address.is_none()) {
        let gap = |one| MachineUse::gap(query, one, Reason::MissedScrapes);
        return machines.iter().map(gap).collect();
    }
    let (scrapes, volumes, memory, cpu) = join!(
        prometheus.part("machine scrapes", scrapes(prometheus, query)),
        prometheus.part("volumes", volumes(prometheus, query)),
        prometheus.part("memory", measure(prometheus, query, Measure::Memory)),
        prometheus.part("CPU time", async {
            let series = selector("node_cpu_seconds_total", query, "");
            prometheus
                .check_size(&series, MAX_CPU_SERIES, query)
                .await?;
            measure(prometheus, query, Measure::Cpu).await
        }),
    );
    let uses = machines.iter().map(|machine| {
        let series = |metric: Metric, found: &Result<Found, Reason>| {
            Series::build(query, metric, metric.groups()[0], |window| {
                // A bucket is one part, and a window has all of its buckets.
                let parts = window.split(query.period.bucket()).into_iter();
                let parts = parts.map(|part| {
                    let count = match (&scrapes, found) {
                        (_, Err(reason)) | (Err(reason), _) => gap(*reason),
                        (Ok((scrapes, _)), Ok(found)) => count(machine, scrapes, found, part),
                    };
                    (part, count)
                });
                Count::mean(&parts.collect::<Vec<_>>())
            })
        };
        let newest = scrapes.as_ref().ok();
        let newest = newest.and_then(|(_, newest)| newest.get(&machine.id).copied());
        let disk = match &volumes {
            Err(reason) => Disk::gap(*reason),
            Ok(volumes) => disk(machine, volumes, newest, query.current().end),
        };
        MachineUse {
            id: machine.id,
            newest_scrape: newest,
            cpu: series(Metric::Cpu, &cpu),
            memory: series(Metric::Memory, &memory),
            disk,
        }
    });
    uses.collect()
}

fn gap(reason: Reason) -> Count {
    Count::new(None, BTreeSet::from([reason]))
}

/// The series `name` of the machines of `query`, which `and` narrows down.
///
/// A character that a name can only have had long ago matches any other here. [`exporter`] compares the whole name.
fn selector(name: &str, query: &Query, and: &str) -> String {
    let machines = query.reach.machines.iter();
    let machines = machines.filter_map(|machine| Some((&machine.name, machine.address?)));
    let (names, addresses): (Vec<_>, Vec<_>) = machines
        .map(|(name, address)| {
            let plain = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            let name = name.replace(|c| !plain(c), ".");
            (name, address.to_string().replace('.', "[.]"))
        })
        .unzip();
    let (names, addresses) = (names.join("|"), addresses.join("|"));
    format!(
        "{name}{{job=\"{NODE_EXPORTER_JOB}\",node=~\"{names}\",instance=~\"(?:{addresses}):[0-9]+\"{and}}}"
    )
}

/// The exporter that `line` is from: the name of its machine and its address.
fn exporter(line: &Line) -> Result<Exporter, Reason> {
    let label = |name| line.metric.get(name).ok_or(Reason::Unavailable);
    let address = label("instance")?.parse();
    Ok((
        label("node")?.clone(),
        address.map_err(|_| Reason::Unavailable)?,
    ))
}

type Exporter = (String, SocketAddrV4);

/// Whether `exporter` is one of `machine`. It can be at another port than before.
fn is_of(machine: &Machine, (name, address): &Exporter) -> bool {
    *name == machine.name && Some(*address.ip()) == machine.address
}

/// What one bucket has for each exporter, by its end in milliseconds.
type Found = HashMap<i64, Vec<(Exporter, f64)>>;

/// The scrapes of each bucket.
struct Scrapes {
    /// Those of its whole minutes and the one before it.
    whole: Found,
    /// Those of the last minute before its end.
    last: Found,
}

/// The value of `machine` in `window`, and what it lacks.
fn count(machine: &Machine, scrapes: &Scrapes, found: &Found, window: Window) -> Count {
    // The bucket in which the machine was added can have another one's samples too.
    if window.start < machine.since {
        return gap(Reason::MissedScrapes);
    }
    let own = |found: &Found| {
        let all = found.get(&window.end.timestamp_millis());
        let own = all.into_iter().flatten();
        let own = own.filter(|(exporter, _)| is_of(machine, exporter));
        own.cloned().collect::<Vec<_>>()
    };
    let (whole, last) = (own(&scrapes.whole), own(&scrapes.last));
    let seen: f64 = whole.iter().map(|(_, scrapes)| scrapes).sum();
    let due = ((window.end - window.start).num_milliseconds() / SCRAPE + 1) as f64;
    let mut reasons = BTreeSet::new();
    if seen < due || last.is_empty() {
        reasons.insert(Reason::MissedScrapes);
    }
    // An exporter that moved to another port has a series at each. The one that was scraped more often says more.
    let scraped = |exporter: &Exporter| {
        let own = whole.iter().find(|(one, _)| one == exporter);
        own.map_or(0.0, |(_, scrapes)| *scrapes)
    };
    let value = own(found)
        .into_iter()
        .max_by(|(a, _), (b, _)| scraped(a).total_cmp(&scraped(b)))
        .map(|(_, value)| value)
        .filter(|_| seen * 2.0 >= due);
    if value.is_none() && reasons.is_empty() {
        let begun = due > 1.0;
        reasons.insert(if begun {
            Reason::Absent
        } else {
            Reason::Pending
        });
    }
    Count::new(value, reasons)
}

/// What is read of each machine in every bucket.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Measure {
    Whole,
    Last,
    Cpu,
    Memory,
}

impl Measure {
    /// The query, for buckets that are `length` milliseconds long.
    fn expression(self, query: &Query, length: i64) -> String {
        let by = MACHINE.join(", ");
        let of = |name: &str| selector(name, query, "");
        let scrapes = of("node_exporter_build_info");
        match self {
            Self::Whole => {
                let (whole, left) = ((length / SCRAPE + 1) * SCRAPE, length % SCRAPE);
                format!("sum by ({by}) (count_over_time({scrapes}[{whole}ms] offset {left}ms))")
            }
            Self::Last => format!("sum by ({by}) (count_over_time({scrapes}[{SCRAPE}ms]))"),
            // By mode, so that the share is of the time that was counted: a machine that is off counts none.
            Self::Cpu => format!(
                "sum by ({by}, mode) (increase({}[{}ms]))",
                of("node_cpu_seconds_total"),
                length + SCRAPE
            ),
            Self::Memory => {
                let mean = |name: &str| {
                    let series = of(&format!("node_memory_{name}_bytes"));
                    format!("sum by ({by}) (avg_over_time({series}[{length}ms]))")
                };
                format!(
                    "1 - {} / {} or ({} - {} + {} + {}) / {}",
                    mean("MemAvailable"),
                    mean("MemTotal"),
                    mean("internal"),
                    mean("purgeable"),
                    mean("wired"),
                    mean("compressed"),
                    mean("total")
                )
            }
        }
    }
}

/// What `measure` finds in every bucket of both windows.
async fn measure(
    prometheus: &Prometheus<'_>,
    query: &Query,
    measure: Measure,
) -> Result<Found, Reason> {
    let step = query.period.bucket();
    let windows = [query.current(), query.previous()].into_iter();
    let asks = windows.flat_map(|window| runs(window, step));
    let load = if measure == Measure::Cpu {
        Load::Heavy
    } else {
        Load::Light
    };
    let asks = asks.map(|run| prometheus.range(measure.expression(query, run.length), run, load));
    let lines = try_join_all(asks).await?.into_iter().flatten();
    if measure == Measure::Cpu {
        return busy(lines);
    }
    let mut found = Found::new();
    for line in lines {
        let exporter = exporter(&line)?;
        for (at, value) in &line.values {
            let own = found.entry(millis(*at)).or_default();
            own.push((exporter.clone(), number(value)?));
        }
    }
    Ok(found)
}

fn millis(at: f64) -> i64 {
    (at * 1000.0).round() as i64
}

/// The share of its CPU time in which a machine worked, from the time of each mode.
fn busy(lines: impl Iterator<Item = Line>) -> Result<Found, Reason> {
    // All of the time, and what of it was idle once that is known.
    let mut times: HashMap<(i64, Exporter), (f64, Option<f64>)> = HashMap::new();
    for line in lines {
        let exporter = exporter(&line)?;
        let mode = line.metric.get("mode").ok_or(Reason::Unavailable)?;
        for (at, value) in &line.values {
            let value = number(value)?;
            let (all, idle) = times.entry((millis(*at), exporter.clone())).or_default();
            *all += value;
            if mode == "idle" || mode == "iowait" {
                *idle.get_or_insert(0.0) += value;
            }
        }
    }
    let mut found = Found::new();
    for ((at, exporter), (all, idle)) in times {
        if let Some(idle) = idle.filter(|_| all > 0.0) {
            let busy = (1.0 - idle / all).clamp(0.0, 1.0);
            found.entry(at).or_default().push((exporter, busy));
        }
    }
    Ok(found)
}

type Newest = HashMap<uuid::Uuid, DateTime<Utc>>;

/// The scrapes of every bucket, and the newest one of each machine.
async fn scrapes(prometheus: &Prometheus<'_>, query: &Query) -> Result<(Scrapes, Newest), Reason> {
    let newest = format!(
        "max by ({}) (timestamp({}))",
        MACHINE.join(", "),
        selector("node_exporter_build_info", query, "")
    );
    let (whole, last, lines) = try_join!(
        measure(prometheus, query, Measure::Whole),
        measure(prometheus, query, Measure::Last),
        prometheus.range(newest, Run::moment(query.current().end), Load::Light),
    )?;
    let mut newest = Newest::new();
    for line in &lines {
        let exporter = exporter(line)?;
        let machines = query.reach.machines.iter();
        for machine in machines.filter(|machine| is_of(machine, &exporter)) {
            let at = line.values.first().ok_or(Reason::Unavailable)?;
            let at = DateTime::from_timestamp_millis(millis(number(&at.1)?));
            let at = at.ok_or(Reason::Unavailable)?;
            if at >= machine.since {
                let newest = newest.entry(machine.id).or_insert(at);
                *newest = at.max(*newest);
            }
        }
    }
    Ok((Scrapes { whole, last }, newest))
}

/// One file system of an exporter, by its device and mount point.
type Mount = (Exporter, String, String);
type Mounts = BTreeMap<Mount, f64>;

/// The volumes as the period ends, and what the week before says about them.
struct Volumes {
    size: Mounts,
    free: Mounts,
    available: Mounts,
    /// Those whose size changed.
    resized: Mounts,
    /// How many hours of the week have a scrape of it.
    hours: Mounts,
    /// How many bytes less are available each second.
    growth: Mounts,
}

async fn volumes(prometheus: &Prometheus<'_>, query: &Query) -> Result<Volumes, Reason> {
    let of = |what: &str| {
        let name = format!("node_filesystem_{what}");
        selector(&name, query, &format!(",fstype=~\"{PERSISTENT}\""))
    };
    let (size, available) = (of("size_bytes"), of("avail_bytes"));
    prometheus.check_size(&size, MAX_VOLUMES, query).await?;
    let read = async |expression: String| {
        let run = Run::moment(query.current().end);
        let lines = prometheus.range(expression, run, Load::Light).await?;
        let mounts = lines.iter().map(|line| {
            let label = |name| line.metric.get(name).cloned().ok_or(Reason::Unavailable);
            let (_, value) = line.values.first().ok_or(Reason::Unavailable)?;
            let mount = (exporter(line)?, label("device")?, label("mountpoint")?);
            Ok((mount, number(value)?))
        });
        mounts.collect::<Result<Mounts, Reason>>()
    };
    let (size, free, available, resized, hours, growth) = try_join!(
        read(format!(
            "{size} unless on (node, instance, device, mountpoint) {} == 1",
            of("readonly")
        )),
        read(of("free_bytes")),
        read(available.clone()),
        read(format!("changes({size}[7d]) > 0")),
        read(format!(
            "count_over_time(count_over_time({size}[1h])[7d:1h])"
        )),
        read(format!("-deriv({available}[7d])")),
    )?;
    Ok(Volumes {
        size,
        free,
        available,
        resized,
        hours,
        growth,
    })
}

/// The fullest volume of `machine` at `end`, whose exporter was scraped at `newest`.
fn disk(
    machine: &Machine,
    volumes: &Volumes,
    newest: Option<DateTime<Utc>>,
    end: DateTime<Utc>,
) -> Disk {
    if newest.is_none() {
        return Disk::gap(Reason::MissedScrapes);
    }
    let own = volumes.size.iter();
    let own = own.filter(|((exporter, ..), _)| is_of(machine, exporter));
    let own = own.filter_map(|(mount, &size)| {
        let (free, available) = (volumes.free.get(mount)?, *volumes.available.get(mount)?);
        // What root keeps for itself is neither in use nor available.
        let used = size - free;
        let share = used / (used + available);
        share.is_finite().then_some((mount, size, available, share))
    });
    // One device can be mounted at several points: then the first of them stands for it.
    let fullest = own.reduce(|most, one| if one.3 > most.3 { one } else { most });
    let Some((mount, size_bytes, available_bytes, used)) = fullest else {
        return Disk::gap(Reason::Absent);
    };
    let whole = volumes.hours.get(mount).copied().unwrap_or(0.0) >= WEEK.num_hours() as f64;
    let growth = volumes.growth.get(mount).copied().unwrap_or(0.0);
    let forecast = if volumes.resized.contains_key(mount) {
        Err(NoForecast::Resized)
    } else if !whole || machine.since > end - WEEK {
        Err(NoForecast::MissingHistory)
    } else {
        let left = available_bytes / growth;
        let grows = growth > 0.0 && left <= FARTHEST;
        grows.then_some(left).ok_or(NoForecast::NotGrowing)
    };
    let forecast = match forecast {
        Ok(left) => Forecast::Full {
            at: end + TimeDelta::seconds(left as i64),
        },
        Err(reason) => Forecast::None { reason },
    };
    Disk {
        fullest: Some(Volume {
            mountpoint: mount.2.clone(),
            size_bytes,
            available_bytes,
            used,
            forecast,
        }),
        reasons: BTreeSet::new(),
    }
}
