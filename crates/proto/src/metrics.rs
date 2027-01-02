//! Exporter configuration and Caddy scrape targets.

use std::net::{Ipv4Addr, SocketAddrV4};

use serde::{Deserialize, Serialize};

pub const NODE_EXPORTER_PORT: u16 = 9100;
pub const CADDY_METRICS_PORT: u16 = 19101;
/// Where Prometheus listens on the node that runs Metrics, on the loopback address only.
pub const PROMETHEUS_PORT: u16 = 19090;
/// How often Prometheus scrapes each target, in seconds.
pub const SCRAPE_SECONDS: i64 = 60;
/// The Prometheus job that scrapes the Hub's event counters.
pub const EVENT_COUNTERS_JOB: &str = "event-counters";
/// The Prometheus job that scrapes the message bus through the Hub.
pub const BUS_JOB: &str = "bus";

/// Whether `label` can be a name in the Hub's event counters, such as a command, a node or a model, and not free text. It has nothing
/// that a query would have to escape.
#[must_use]
pub fn is_label(label: &str) -> bool {
    (1..=100).contains(&label.len())
        && label
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.:/@+[]".contains(&c))
}

/// Where the agent of a Linux node writes what it measures itself, for the `node_exporter` to show. The native one's package reads this
/// folder by itself.
pub const TEXTFILE_DIRECTORY: &str = "/var/lib/prometheus/node-exporter";

/// The arguments of the `node_exporter` that runs in Docker, which sees the node under [`crate::docker::HOST_ROOT`].
#[must_use]
pub fn node_exporter_arguments(address: SocketAddrV4) -> Vec<String> {
    let root = crate::docker::HOST_ROOT;
    vec![
        format!("--path.rootfs={root}"),
        format!("--web.listen-address={address}"),
        format!("--collector.textfile.directory={root}{TEXTFILE_DIRECTORY}"),
    ]
}

/// The Prometheus job that scrapes the `node_exporter` of every node.
pub const NODE_EXPORTER_JOB: &str = "node_exporter";
/// The Prometheus job that scrapes the cAdvisor of every node.
pub const CADVISOR_JOB: &str = "cadvisor";
/// The metrics of cAdvisor that the CPU and memory of a Process are read from.
pub const PROCESS_CPU: &str = "container_cpu_usage_seconds_total";
pub const PROCESS_MEMORY: &str = "container_memory_working_set_bytes";
/// The cgroup of the service of an Orbit Process, below that of the Instance it is in. `<id>` follows.
pub const PROCESS_UNIT: &str = "/system[.]slice/orbit-process-";
/// The port of the native cAdvisor, or the first free one after it when node_exporter is there. The one that runs in Docker has
/// another, so both can run while one takes over.
pub const NATIVE_CADVISOR_PORT: u16 = 19104;
/// Has cAdvisor read what is under every Instance's own cgroup, `/lxc.payload.<Incus project>_<container>`.
const INSTANCES_ARGUMENT: &str = "--raw_cgroup_prefix_whitelist=/lxc.payload.";

/// What cAdvisor reads beside the node itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CadvisorReads {
    /// The containers of the node's Docker.
    Docker,
    /// Those, and the Instances. cAdvisor matches cgroups by prefix only, so the groups inside an Instance come along, and
    /// Prometheus drops them.
    Instances,
}

/// The arguments of cAdvisor, in Docker and native.
#[must_use]
pub fn cadvisor_arguments(address: SocketAddrV4, reads: CadvisorReads) -> Vec<String> {
    let mut arguments = vec![
        format!("--listen_ip={}", address.ip()),
        format!("--port={}", address.port()),
        "--enable_metrics=cpu,memory".into(),
        "--store_container_labels=false".into(),
        // Leaves out the systemd units of the node.
        "--docker_only=true".into(),
    ];
    if reads == CadvisorReads::Instances {
        arguments.push(INSTANCES_ARGUMENT.into());
    }
    arguments
}

/// Whether a cAdvisor with these `arguments` was told to read the Instances ([`cadvisor_arguments`]).
#[must_use]
pub fn reads_instances(arguments: &[String]) -> bool {
    arguments
        .iter()
        .any(|argument| argument == INSTANCES_ARGUMENT)
}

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
    /// Docker did not answer when the Hub asked, so cAdvisor is not prepared. The agent refuses the order before any change when
    /// Docker answers by now: the exporter that the order would move keeps serving.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub without_docker: bool,
}

const fn node_exporter_port() -> u16 {
    NODE_EXPORTER_PORT
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ExporterConverged {
    pub docker_available: bool,
    pub caddy_metrics_configured: bool,
}

/// The native cAdvisor of a node that hosts Instances and has no Docker.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct CadvisorConverge {
    pub wireguard_ip: Ipv4Addr,
    pub port: u16,
}

/// The listener and routed Instances Caddy currently serves.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaddyMetricsTargets {
    pub listener: CaddyMetricsListener,
    pub instances: Vec<u64>,
}

/// Shared join key for a page reported by Plausible, an edge request and a visit wake.
/// Keep path case and trailing slashes. Never put the URL or query in a time series.
#[must_use]
pub fn page_key(path: &str) -> String {
    use sha2::{Digest, Sha256};
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let digest = Sha256::digest(path.as_bytes());
    format!("{digest:x}")[..24].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_keys_match_across_query_variants_without_merging_distinct_pages() {
        assert_eq!(page_key("/"), "8a5edab282632443219e051e");
        assert_eq!(page_key("/news?a=1"), page_key("/news#section"));
        assert_ne!(page_key("/news"), page_key("/News"));
        assert_ne!(page_key("/news"), page_key("/news/"));
    }
}
