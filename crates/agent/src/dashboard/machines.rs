//! How busy the machines are, from the `node_exporter` of each.
//!
//! One query asks about all machines, however many there are. The exporters' series hold no identity but the name and the
//! WireGuard address that the machine had at the time. Both have to match, and what is from before the machine was added counts
//! for none: a name and an address can have been another machine's.
//!
//! An exporter can answer without one of its collectors, so CPU and memory each count as observed by samples of their own. One that
//! moved to another port has a series at each, and both count for what they saw.
//!
//! CPU and memory are read in the buckets of the period. The volumes are read as the period ends, with the week before it.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    net::SocketAddrV4,
};

use chrono::{DateTime, TimeDelta, Utc};
use futures::{future::try_join_all, join, try_join};
use orbit_incus::STORAGE_POOLS;
use orbit_proto::{
    dashboard::{
        Change, Count, Disk, Forecast, Machine, MachineUse, Metric, NoForecast, Query, Reason,
        Series, Volume, Window,
    },
    metrics::NODE_EXPORTER_JOB,
};

use super::{HOUR, Line, Load, Prometheus, Run, SCRAPE, both, number, runs};

/// The most series of CPU time: one for each mode of each thread. A month of that many takes most of the time an answer has.
const MAX_CPU_SERIES: usize = 4000;
/// The most volumes in the week before the end, which is all that is read of them in any period.
pub(super) const MAX_VOLUMES: usize = 1000;
/// The file systems on a disk of the machine, which keep their data over a restart. The others are in memory, on the network, over
/// other ones, or can never be written.
const PERSISTENT: &str = "ext[234]|xfs|btrfs|zfs|f2fs|bcachefs|jfs|nilfs2|reiserfs|vfat|msdos|exfat|ntfs3?|fuseblk|apfs|hfs(?:plus)?|ufs";
/// What Incus mounts under a storage pool, each with its snapshots. It is on the pool's space and comes and goes with the Instances, so
/// it is no disk of the machine. The pool itself is one where it is mounted.
const IN_POOL: &str = "(?:containers|virtual-machines|custom)(?:-snapshots)?";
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
        prometheus.part("memory", memory(prometheus, query)),
        prometheus.part("CPU time", cpu(prometheus, query)),
    );
    let uses = machines.iter().map(|machine| {
        let series = |metric: Metric, found: &Result<Measured, Reason>| {
            // A bucket is one part, and a window has all of its buckets.
            let parts = |window: Window| {
                let parts = window.split(query.period.bucket()).into_iter();
                let parts = parts.map(|part| {
                    let count = match (&scrapes, found) {
                        (_, Err(reason)) | (Err(reason), _) => gap(*reason),
                        (Ok((scrapes, _)), Ok(found)) => count(machine, scrapes, found, part),
                    };
                    (part, count)
                });
                parts.collect::<Vec<_>>()
            };
            let mean = |window| Count::mean(&parts(window));
            Series {
                change: Change::between_means(&parts(query.previous()), &parts(query.current())),
                ..Series::build(query, metric, metric.groups()[0], mean)
            }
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

/// What each bucket has of every exporter, by its end in milliseconds.
type Found<T> = HashMap<i64, Vec<(Exporter, T)>>;

/// How often something was sampled in each bucket.
struct Samples {
    /// In its whole minutes and the one before it.
    whole: Found<f64>,
    /// In the last minute before its end.
    last: Found<f64>,
}

/// A share of something in each bucket, and how often that was sampled.
struct Measured {
    /// How much of it, and of how much. At each port these are of what was sampled there, so they add up.
    shares: Found<(f64, f64)>,
    samples: Samples,
    /// Why there are no shares of the buckets in which an exporter moved, if they could not be read.
    moved: Option<Reason>,
}

/// The ports at which the exporter of `machine` was sampled in the bucket that ends at `at`.
fn ports(machine: &Machine, samples: &Samples, at: i64) -> BTreeSet<u16> {
    let seen = own(machine, &samples.whole, at).chain(own(machine, &samples.last, at));
    seen.map(|((_, address), _)| address.port()).collect()
}

/// The share that `machine` has in `window`, and what it lacks.
fn count(machine: &Machine, scrapes: &Samples, measured: &Measured, window: Window) -> Count {
    // The bucket in which the machine was added can have another one's samples too.
    if window.start < machine.since {
        return gap(Reason::MissedScrapes);
    }
    let at = window.end.timestamp_millis();
    let sum = |found: &Found<f64>| own(machine, found, at).map(|(_, n)| n).sum::<f64>();
    let due = ((window.end - window.start).num_milliseconds() / SCRAPE + 1) as f64;
    let (scraped, scraped_last) = (sum(&scrapes.whole), sum(&scrapes.last));
    let samples = &measured.samples;
    let (sampled, sampled_last) = (sum(&samples.whole), sum(&samples.last));
    let moved = ports(machine, samples, at).len() > 1;

    let reasons = [
        (scraped < due || scraped_last == 0.0, Reason::MissedScrapes),
        (
            sampled < scraped.min(due) || (sampled_last == 0.0 && scraped_last > 0.0),
            Reason::Absent,
        ),
        (moved, Reason::Moved),
    ];
    let reasons = reasons.into_iter();
    let mut reasons: BTreeSet<_> = reasons
        .filter_map(|(found, reason)| found.then_some(reason))
        .chain(measured.moved.filter(|_| moved))
        .collect();
    let shares = own(machine, &measured.shares, at);
    let (some, all) = shares.fold((0.0, 0.0), |sum, (_, one)| (sum.0 + one.0, sum.1 + one.1));
    let value = (all > 0.0 && sampled * 2.0 >= due).then(|| (some / all).clamp(0.0, 1.0));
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

/// What `found` has of `machine` in the bucket that ends at `at`, for each port of its exporter.
fn own<'a, T: Copy>(
    machine: &'a Machine,
    found: &'a Found<T>,
    at: i64,
) -> impl Iterator<Item = (&'a Exporter, T)> {
    let all = found.get(&at).into_iter().flatten();
    let own = all.filter(|(exporter, _)| is_of(machine, exporter));
    own.map(|(exporter, value)| (exporter, *value))
}

/// What the samples are of.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    /// The exporter itself, which answers each scrape with it.
    Exporter,
    Cpu,
    Memory,
}

/// The parts of memory that each platform's use is made of. A sample has all of its platform's.
const LINUX: &[&str] = &["MemAvailable", "MemTotal"];
const MACOS: &[&str] = &["internal", "purgeable", "wired", "compressed", "total"];

impl Source {
    const fn load(self) -> Load {
        match self {
            Self::Exporter | Self::Memory => Load::Light,
            Self::Cpu => Load::Heavy,
        }
    }

    /// The query for how often it was sampled in the `range` milliseconds that end `offset` before each bucket does.
    fn samples(self, query: &Query, range: i64, offset: i64) -> String {
        let count =
            |series: String| format!("count_over_time({series}[{range}ms] offset {offset}ms)");
        let by = MACHINE.join(", ");
        match self {
            Self::Exporter => {
                let series = selector("node_exporter_build_info", query, "");
                format!("sum by ({by}) ({})", count(series))
            }
            // Every thread and mode is sampled at once.
            Self::Cpu => {
                let series = selector("node_cpu_seconds_total", query, ",mode=\"idle\"");
                format!("max by ({by}) ({})", count(series))
            }
            Self::Memory => {
                let parts = [LINUX, MACOS].concat().into_iter().map(|part| {
                    let series = selector(&format!("node_memory_{part}_bytes"), query, "");
                    format!(
                        "label_replace({}, \"part\", \"{part}\", \"\", \"\")",
                        count(series)
                    )
                });
                let parts: Vec<_> = parts.collect();
                format!("sum by ({by}, part) ({})", parts.join(" or "))
            }
        }
    }

    /// The counts in `lines` for each exporter. Of the memory it is that of the part with the fewest.
    fn count(self, lines: Vec<Line>) -> Result<Found<f64>, Reason> {
        if self != Self::Memory {
            return values(lines);
        }
        let mut parts: HashMap<(i64, Exporter), HashMap<String, f64>> = HashMap::new();
        for line in lines {
            let exporter = exporter(&line)?;
            let part = line.metric.get("part").ok_or(Reason::Unavailable)?;
            for (at, value) in &line.values {
                let own = parts.entry((millis(*at), exporter.clone())).or_default();
                own.insert(part.clone(), number(value)?);
            }
        }
        let mut found = Found::new();
        for ((at, exporter), parts) in parts {
            let fewest = |platform: &[&str]| {
                let counts = platform.iter().map(|part| parts.get(*part).copied());
                let counts: Option<Vec<_>> = counts.collect();
                counts?.into_iter().reduce(f64::min)
            };
            if let Some(count) = fewest(LINUX).or_else(|| fewest(MACOS)) {
                found.entry(at).or_default().push((exporter, count));
            }
        }
        Ok(found)
    }

    async fn sampled(self, prometheus: &Prometheus<'_>, query: &Query) -> Result<Samples, Reason> {
        let whole = |length: i64| {
            let range = (length / SCRAPE + 1) * SCRAPE;
            self.samples(query, range, length % SCRAPE)
        };
        let last = |_| self.samples(query, SCRAPE, 0);
        let (whole, last) = try_join!(
            buckets(prometheus, query, self.load(), whole),
            buckets(prometheus, query, self.load(), last),
        )?;
        Ok(Samples {
            whole: self.count(whole)?,
            last: self.count(last)?,
        })
    }
}

/// What `expression` finds in every bucket of both windows. It gets the length of a bucket in milliseconds.
async fn buckets(
    prometheus: &Prometheus<'_>,
    query: &Query,
    load: Load,
    expression: impl Fn(i64) -> String,
) -> Result<Vec<Line>, Reason> {
    let step = query.period.bucket();
    let windows = [query.current(), query.previous()].into_iter();
    let asks = windows.flat_map(|window| runs(window, step));
    let asks = asks.map(|run| prometheus.range(expression(run.length), run, load));
    Ok(try_join_all(asks).await?.into_iter().flatten().collect())
}

/// The one value that each exporter has in a bucket.
fn values(lines: Vec<Line>) -> Result<Found<f64>, Reason> {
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

/// The share of memory in use. That of each port counts by how often it was sampled there.
async fn memory(prometheus: &Prometheus<'_>, query: &Query) -> Result<Measured, Reason> {
    let used = |length: i64| {
        let mean = |part: &str| {
            let series = selector(&format!("node_memory_{part}_bytes"), query, "");
            let by = MACHINE.join(", ");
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
    };
    let source = Source::Memory;
    let (used, times, samples) = try_join!(
        buckets(prometheus, query, source.load(), used),
        buckets(prometheus, query, source.load(), |length| source
            .samples(query, length, 0)),
        source.sampled(prometheus, query),
    )?;
    let times = source.count(times)?;
    let mut shares = Found::new();
    for (at, used) in values(used)? {
        let times = times.get(&at).into_iter().flatten();
        let times: HashMap<_, _> = times.map(|(exporter, times)| (exporter, *times)).collect();
        let used = used.into_iter().filter_map(|(exporter, share)| {
            let times = *times.get(&exporter)?;
            Some((exporter, (share * times, times)))
        });
        shares.insert(at, used.collect());
    }
    Ok(Measured {
        shares,
        samples,
        moved: None,
    })
}

/// The share of CPU time in which a machine worked. It is of the time that was counted: a machine that is off counts none.
async fn cpu(prometheus: &Prometheus<'_>, query: &Query) -> Result<Measured, Reason> {
    let series = selector("node_cpu_seconds_total", query, "");
    prometheus
        .check_size(&series, MAX_CPU_SERIES, both(query))
        .await?;
    let by = MACHINE.join(", ");
    let modes = |length: i64| {
        let range = length + SCRAPE;
        format!("sum by ({by}, mode) (increase({series}[{range}ms]))")
    };
    let (modes, samples) = try_join!(
        buckets(prometheus, query, Source::Cpu.load(), modes),
        Source::Cpu.sampled(prometheus, query),
    )?;
    let mut measured = Measured {
        shares: busy(modes)?,
        samples,
        moved: None,
    };
    let moves = Moves::find(query, &measured.samples);
    if !moves.runs.is_empty() {
        // The other buckets stay when these cannot be read.
        let again = prometheus.part("CPU time of moved exporters", moves.read(prometheus, query));
        let again = again.await.unwrap_or_else(|reason| {
            measured.moved = Some(reason);
            Found::new()
        });
        moves.replace(&mut measured.shares, again);
    }
    Ok(measured)
}

/// The buckets in which exporters moved from one port to another.
///
/// While an exporter is at another port, the CPU time of its machine goes on. When it comes back, `increase` over the bucket has
/// that time in it as well, unless the machine started again and lost it. So these buckets are read again, from one scrape at a
/// port to the next: each port has what was seen there and nothing else.
struct Moves {
    machines: Vec<Machine>,
    /// Who moved in which bucket, by its end in milliseconds.
    by_bucket: HashMap<i64, Vec<Machine>>,
    /// The same buckets, those that follow each other together.
    runs: Vec<Run>,
}

impl Moves {
    fn find(query: &Query, samples: &Samples) -> Self {
        let step = query.period.bucket();
        let mut moves = Self {
            machines: Vec::new(),
            by_bucket: HashMap::new(),
            runs: Vec::new(),
        };
        let windows = [query.current(), query.previous()].into_iter();
        for part in windows.flat_map(|window| window.split(step)) {
            let at = part.end.timestamp_millis();
            let machines = query.reach.machines.iter();
            let moved = machines.filter(|machine| ports(machine, samples, at).len() > 1);
            let moved: Vec<_> = moved.cloned().collect();
            if moved.is_empty() {
                continue;
            }
            for machine in &moved {
                if !moves.machines.contains(machine) {
                    moves.machines.push(machine.clone());
                }
            }
            moves.by_bucket.insert(at, moved);
            let length = (part.end - part.start).num_milliseconds();
            match moves.runs.last_mut() {
                Some(run) if run.length == length && run.last == part.start => run.last = part.end,
                _ => moves.runs.push(Run {
                    first: part.end,
                    last: part.end,
                    length,
                    step: step.num_seconds(),
                }),
            }
        }
        moves
    }

    /// The CPU time that passed from each scrape at a port to the next one there.
    ///
    /// Every minute looks at the two scrapes before it. `increase` makes the two minutes it looks at of the one between them, for
    /// all modes and ports alike, which leaves their shares as they are.
    async fn read(
        &self,
        prometheus: &Prometheus<'_>,
        query: &Query,
    ) -> Result<Found<(f64, f64)>, Reason> {
        let mut own = query.clone();
        own.reach.machines.clone_from(&self.machines);
        let series = selector("node_cpu_seconds_total", &own, "");
        let by = MACHINE.join(", ");
        let two = 2 * SCRAPE;
        let asks = self.runs.iter().map(|&run| {
            let length = run.length;
            let modes = format!(
                "sum by ({by}, mode) (sum_over_time(increase({series}[{two}ms])[{length}ms:60s]))"
            );
            prometheus.range(modes, run, Source::Cpu.load())
        });
        busy(try_join_all(asks).await?.into_iter().flatten().collect())
    }

    /// Puts what was read `again` in the place of the shares of those who moved.
    fn replace(&self, shares: &mut Found<(f64, f64)>, mut again: Found<(f64, f64)>) {
        for (at, machines) in &self.by_bucket {
            let moved =
                |exporter: &Exporter| machines.iter().any(|machine| is_of(machine, exporter));
            let own = shares.entry(*at).or_default();
            own.retain(|(exporter, _)| !moved(exporter));
            let again = again.remove(at).unwrap_or_default().into_iter();
            own.extend(again.filter(|(exporter, _)| moved(exporter)));
        }
    }
}

fn millis(at: f64) -> i64 {
    (at * 1000.0).round() as i64
}

/// How much of its CPU time an exporter saw the machine work, and all of that time, from the time of each mode.
fn busy(lines: Vec<Line>) -> Result<Found<(f64, f64)>, Reason> {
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
        if let Some(idle) = idle {
            let own = found.entry(at).or_default();
            own.push((exporter, (all - idle, all)));
        }
    }
    Ok(found)
}

type Newest = HashMap<uuid::Uuid, DateTime<Utc>>;

/// The scrapes of every bucket, and the newest one of each machine.
async fn scrapes(prometheus: &Prometheus<'_>, query: &Query) -> Result<(Samples, Newest), Reason> {
    let newest = format!(
        "max by ({}) (timestamp({}))",
        MACHINE.join(", "),
        selector("node_exporter_build_info", query, "")
    );
    let (samples, lines) = try_join!(
        Source::Exporter.sampled(prometheus, query),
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
    Ok((samples, newest))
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
    let disks =
        format!(",fstype=~\"{PERSISTENT}\",mountpoint!~\"{STORAGE_POOLS}/[^/]+/{IN_POOL}/.+\"");
    let of = |what: &str| selector(&format!("node_filesystem_{what}"), query, &disks);
    let (size, available) = (of("size_bytes"), of("avail_bytes"));
    let end = query.current().end;
    // The first of the week's hours that are looked at begins up to an hour before the week.
    let start = end - WEEK - HOUR;
    let week = Window { start, end };
    prometheus.check_size(&size, MAX_VOLUMES, week).await?;
    let read = async |expression: String| {
        let run = Run::moment(end);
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
