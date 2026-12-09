//! Linux resource sampling shared by the node state observer and the live RPC.

use std::{
    collections::BTreeMap,
    fs, io,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chrono::Utc;
use orbit_incus::Local;
use orbit_proto::{
    metrics::{
        ByteUsage, ContainerRuntime, ContainerUsage, DiskUsage, Load, NodeMetrics, Pressure, Stall,
        StoragePoolUsage,
    },
    role_settings::is_incus_name,
};
use serde::Deserialize;

/// Local runtimes have a shorter budget than the enclosing RPC so host metrics can still be returned.
const RUNTIME_BUDGET: Duration = Duration::from_millis(450);

/// Incus projects and pools belonging to this Orbit and its Docker process name prefix and labels.
#[derive(Debug, Default)]
pub struct Sources {
    pub projects: Vec<String>,
    pub pools: Vec<String>,
    pub docker_prefix: String,
    pub docker_labels: BTreeMap<String, String>,
}

/// Shares the preceding CPU counters between periodic and on-demand samples.
#[derive(Debug, Default)]
pub struct Sampler {
    cpus: Mutex<BTreeMap<u32, CpuSample>>,
    disk_read: Arc<tokio::sync::Mutex<()>>,
}

impl Sampler {
    /// Primes the CPU counters so the first sample can report interval usage.
    #[must_use]
    pub fn new() -> Self {
        Self {
            cpus: Mutex::new(cpu_samples(
                &fs::read_to_string("/proc/stat").unwrap_or_default(),
            )),
            disk_read: Arc::default(),
        }
    }

    /// Reads host and managed container usage without waiting for another CPU interval.
    ///
    /// # Errors
    ///
    /// Returns an error when the required host counters are unavailable.
    pub async fn sample(self: &Arc<Self>, sources: Sources) -> Result<NodeMetrics, String> {
        let host = Arc::clone(self);
        let host = tokio::task::spawn_blocking(move || host.host_sample());
        let incus =
            tokio::task::spawn_blocking(move || incus_usage(sources.projects, sources.pools));
        let docker = docker_usage(&sources.docker_prefix, &sources.docker_labels);
        let disks = self.disk_sample();
        let (host, incus, docker, disks) = tokio::join!(host, incus, docker, disks);
        let mut sample = host
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())?;
        let (mut containers, pools) = incus.map_err(|error| error.to_string())?;
        containers.extend(docker);
        containers.sort_unstable_by(|a, b| {
            (&a.runtime, &a.project, &a.name).cmp(&(&b.runtime, &b.project, &b.name))
        });
        sample.disks = disks;
        sample.storage_pools = pools;
        sample.containers = containers;
        Ok(sample)
    }

    async fn disk_sample(&self) -> Vec<DiskUsage> {
        // Keep the permit with statvfs. If a mount hangs, later reads cannot queue more syscalls.
        let read = async {
            let permit = Arc::clone(&self.disk_read).lock_owned().await;
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                disks()
            })
            .await
            .unwrap_or_default()
        };
        tokio::time::timeout(RUNTIME_BUDGET, read)
            .await
            .unwrap_or_default()
    }

    fn host_sample(&self) -> io::Result<NodeMetrics> {
        let observed_at = Utc::now();
        let cores = {
            let mut last = self
                .cpus
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut current = cpu_samples(&fs::read_to_string("/proc/stat")?);
            for (id, cpu) in &mut current {
                if let Some(previous) = last.get(id) {
                    cpu.ratio = cpu.busy_ratio(previous);
                }
            }
            let ratios = current.values().map(|cpu| cpu.ratio).collect();
            *last = current;
            ratios
        };
        let meminfo = fs::read_to_string("/proc/meminfo")?;
        let bytes = |key| -> io::Result<u64> {
            meminfo
                .lines()
                .find_map(|line| line.strip_prefix(key))
                .and_then(|value| value.split_ascii_whitespace().next()?.parse::<u64>().ok())
                .and_then(|kib| kib.checked_mul(1024))
                .ok_or_else(|| io::Error::other(format!("missing {key} in /proc/meminfo")))
        };
        let memory = usage(bytes("MemTotal:")?, bytes("MemAvailable:")?);
        let swap = usage(bytes("SwapTotal:")?, bytes("SwapFree:")?);
        let avg = fs::read_to_string("/proc/loadavg")?;
        let mut avg = avg.split_ascii_whitespace();
        let mut next = || {
            avg.next()
                .and_then(|value| value.parse::<f64>().ok())
                .ok_or_else(|| io::Error::other("invalid /proc/loadavg"))
        };
        let load = Load {
            one: next()?,
            five: next()?,
            fifteen: next()?,
        };
        let uptime_seconds = fs::read_to_string("/proc/uptime")?
            .split('.')
            .next()
            .and_then(|seconds| seconds.parse().ok())
            .ok_or_else(|| io::Error::other("invalid /proc/uptime"))?;
        let pressure = Pressure {
            cpu: stall("cpu"),
            memory: stall("memory"),
            io: stall("io"),
        };

        Ok(NodeMetrics {
            observed_at,
            cores,
            memory,
            swap,
            load,
            uptime_seconds,
            pressure,
            disks: Vec::new(),
            storage_pools: Vec::new(),
            containers: Vec::new(),
        })
    }
}

#[derive(Debug)]
struct CpuSample {
    busy: u64,
    idle: u64,
    ratio: Option<f64>,
}

impl CpuSample {
    fn busy_ratio(&self, previous: &Self) -> Option<f64> {
        let busy = self.busy.checked_sub(previous.busy)?;
        let idle = self.idle.checked_sub(previous.idle)?;
        let elapsed = busy + idle;
        if elapsed == 0 {
            previous.ratio
        } else {
            Some(busy as f64 / elapsed as f64)
        }
    }
}

fn cpu_samples(text: &str) -> BTreeMap<u32, CpuSample> {
    text.lines()
        .filter_map(|line| {
            let mut columns = line.split_ascii_whitespace();
            let id = columns.next()?.strip_prefix("cpu")?.parse().ok()?;
            // Guest time is already counted in user and nice. I/O wait is treated as idle.
            let fields: Vec<u64> = columns
                .take(8)
                .map(str::parse)
                .collect::<Result<_, _>>()
                .ok()?;
            let &[user, nice, system, idle, wait, irq, softirq, steal] = fields.as_slice() else {
                return None;
            };
            Some((
                id,
                CpuSample {
                    busy: user + nice + system + irq + softirq + steal,
                    idle: idle + wait,
                    ratio: None,
                },
            ))
        })
        .collect()
}

fn usage(total: u64, free: u64) -> ByteUsage {
    ByteUsage {
        used: total.saturating_sub(free),
        total,
    }
}

fn stall(resource: &str) -> Stall {
    let some_avg10 = fs::read_to_string(format!("/proc/pressure/{resource}"))
        .ok()
        .and_then(|contents| {
            contents
                .lines()
                .find(|line| line.starts_with("some "))?
                .split_ascii_whitespace()
                .find_map(|field| field.strip_prefix("avg10="))?
                .parse()
                .ok()
        });
    Stall { some_avg10 }
}

fn disks() -> Vec<DiskUsage> {
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    mounts
        .lines()
        .filter_map(|line| {
            let (mount, filesystem, source) = mount_info(line)?;
            if mount != "/" && filesystem != "zfs" && !source.starts_with("/dev/") {
                return None;
            }
            let mount = mount
                .replace("\\040", " ")
                .replace("\\011", "\t")
                .replace("\\012", "\n")
                .replace("\\134", "\\");
            let stat = rustix::fs::statvfs(mount.as_str()).ok()?;
            Some(DiskUsage {
                mount,
                filesystem: filesystem.to_owned(),
                space: usage(stat.f_blocks * stat.f_frsize, stat.f_bfree * stat.f_frsize),
            })
        })
        .collect()
}

fn mount_info(line: &str) -> Option<(&str, &str, &str)> {
    let (left, right) = line.split_once(" - ")?;
    let mount = left.split_ascii_whitespace().nth(4)?;
    let mut fields = right.split_ascii_whitespace();
    Some((mount, fields.next()?, fields.next()?))
}

fn incus_usage(
    projects: Vec<String>,
    mut pools: Vec<String>,
) -> (Vec<ContainerUsage>, Vec<StoragePoolUsage>) {
    let deadline = Instant::now() + RUNTIME_BUDGET;
    let local = Local::default();
    let mut containers = Vec::new();
    for project in projects.into_iter().filter(|name| is_incus_name(name)) {
        let path = format!("/1.0/instances?recursion=2&project={project}");
        if let Ok(Some(instances)) = local.query_optional::<Vec<IncusInstance>>(&path, deadline) {
            containers.extend(
                instances
                    .into_iter()
                    .filter_map(|item| item.usage(&project)),
            );
        }
    }
    pools.sort_unstable();
    pools.dedup();
    let pools = pools
        .into_iter()
        .filter(|name| is_incus_name(name))
        .filter_map(|name| {
            #[derive(Deserialize)]
            struct Pool {
                driver: String,
            }
            let pool: Pool = local
                .query(&format!("/1.0/storage-pools/{name}"), deadline)
                .ok()?;
            let space = local.pool_space(&name, deadline).ok()?;
            Some(StoragePoolUsage {
                name,
                driver: pool.driver,
                space: ByteUsage {
                    used: space.used,
                    total: space.total,
                },
            })
        })
        .collect();
    (containers, pools)
}

#[derive(Deserialize)]
struct IncusInstance {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    state: Option<IncusState>,
}

#[derive(Deserialize)]
struct IncusState {
    cpu: Option<IncusUsage>,
    memory: Option<IncusUsage>,
    disk: Option<BTreeMap<String, IncusUsage>>,
}

#[derive(Deserialize)]
struct IncusUsage {
    usage: Option<i64>,
}

impl IncusUsage {
    fn available(self) -> Option<u64> {
        self.usage.and_then(|usage| u64::try_from(usage).ok())
    }
}

impl IncusInstance {
    fn usage(self, project: &str) -> Option<ContainerUsage> {
        if self.kind != "container" || !matches!(self.status.as_str(), "Running" | "Frozen") {
            return None;
        }
        let state = self.state?;
        let disk_used_bytes = state.disk.and_then(|disks| {
            disks
                .into_values()
                .filter_map(IncusUsage::available)
                .reduce(u64::saturating_add)
        });
        Some(ContainerUsage {
            runtime: ContainerRuntime::Incus,
            project: Some(project.to_owned()),
            name: self.name,
            cpu_usage_ns: state.cpu.and_then(IncusUsage::available),
            memory_used_bytes: state.memory.and_then(IncusUsage::available),
            disk_used_bytes,
        })
    }
}

async fn docker_usage(prefix: &str, labels: &BTreeMap<String, String>) -> Vec<ContainerUsage> {
    if prefix.is_empty() {
        return Vec::new();
    }
    let Ok(client) = orbit_docker::Client::new(orbit_docker::SOCKET, Duration::from_secs(1)) else {
        return Vec::new();
    };
    client
        .running_usage(labels, prefix, RUNTIME_BUDGET)
        .await
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_metrics_cpu_uses_interval_ticks_and_excludes_guest_double_counting() {
        let previous = cpu_samples("cpu 0 0 0 0 0 0 0 0\ncpu0 20 0 0 80 0 0 0 0 10 0");
        let sample = cpu_samples("cpu0 50 0 0 140 10 0 0 0 20 0");
        assert_eq!(sample[&0].busy_ratio(&previous[&0]), Some(0.3));
    }

    #[test]
    fn node_metrics_incus_includes_frozen_container_usage() {
        let item: IncusInstance = serde_json::from_str(
            r#"{
            "name": "orbit-i1", "type": "container", "status": "Frozen",
            "state": {"cpu":{"usage":105}, "memory":{"usage":2048},
                "disk": {"root": {"usage":4096}, "unavailable": {"usage":-1}}}
        }"#,
        )
        .unwrap();
        let usage = item.usage("orbit-instances").unwrap();
        assert_eq!(usage.cpu_usage_ns, Some(105));
        assert_eq!(usage.memory_used_bytes, Some(2048));
        assert_eq!(usage.disk_used_bytes, Some(4096));
    }
}
