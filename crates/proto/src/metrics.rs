//! Resource usage reported by the node observer and by the live metrics RPC.

use std::net::Ipv4Addr;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const NODE_EXPORTER_PORT: u16 = 9100;
pub const CADDY_METRICS_PORT: u16 = 19101;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaddyMetricsListener {
    pub scraper: Ipv4Addr,
    pub port: u16,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ExporterConverge {
    pub wireguard_ip: Ipv4Addr,
    #[serde(default = "node_exporter_port")]
    pub port: u16,
    pub caddy_metrics: Option<CaddyMetricsListener>,
}

const fn node_exporter_port() -> u16 {
    NODE_EXPORTER_PORT
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ExporterConverged {
    pub docker_available: bool,
    pub caddy_metrics_configured: bool,
}

/// The listener and routed Instances Caddy currently serves.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaddyMetricsTargets {
    pub listener: CaddyMetricsListener,
    pub instances: Vec<u64>,
}

/// Selects the source of a node resource sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetricsRead {
    /// Read the last published resource sample from node state.
    Recorded,
    /// Ask the agent to take a new sample.
    Live,
}

/// One sample from the node's host and container runtimes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeMetrics {
    pub observed_at: DateTime<Utc>,
    /// Busy ratio from 0 to 1 for each logical CPU, in CPU order. A new CPU has no preceding sample.
    pub cores: Vec<Option<f64>>,
    pub memory: ByteUsage,
    pub swap: ByteUsage,
    pub load: Load,
    pub uptime_seconds: u64,
    pub pressure: Pressure,
    pub disks: Vec<DiskUsage>,
    pub storage_pools: Vec<StoragePoolUsage>,
    pub containers: Vec<ContainerUsage>,
}

/// Used and total capacity, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteUsage {
    pub used: u64,
    pub total: u64,
}

/// Host load averages over one, five, and fifteen minutes.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Load {
    pub one: f64,
    pub five: f64,
    pub fifteen: f64,
}

/// Linux pressure stall information.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Pressure {
    pub cpu: Stall,
    pub memory: Stall,
    pub io: Stall,
}

/// Percentage of time at least one task stalled, averaged over ten seconds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Stall {
    pub some_avg10: Option<f64>,
}

/// Filesystem space at a local mount point, including mounted ZFS datasets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskUsage {
    pub mount: String,
    pub filesystem: String,
    #[serde(flatten)]
    pub space: ByteUsage,
}

/// Space in an Incus storage pool, as measured by its driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoragePoolUsage {
    pub name: String,
    pub driver: String,
    #[serde(flatten)]
    pub space: ByteUsage,
}

/// The runtime owning a container's reported resource usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContainerRuntime {
    Incus,
    Docker,
}

/// Resource usage of a managed container that still holds resources.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerUsage {
    pub runtime: ContainerRuntime,
    pub name: String,
    /// Incus project, when applicable.
    pub project: Option<String>,
    /// Cumulative CPU time since the container started.
    pub cpu_usage_ns: Option<u64>,
    pub memory_used_bytes: Option<u64>,
    /// Container disk usage where the runtime reports it.
    pub disk_used_bytes: Option<u64>,
}
