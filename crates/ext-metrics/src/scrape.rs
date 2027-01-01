//! The configuration of Prometheus, with the rule on what it keeps of cAdvisor.
//!
//! cAdvisor matches cgroups by prefix only. On a node that hosts Instances it therefore reports every group inside them too, which
//! is most of what it reports. Prometheus drops those while it reads a scrape, all but the units of Orbit's own Processes. What it
//! keeps, it keeps under the names and labels that cAdvisor gives it. A cAdvisor that reads no Instances has none of that, and keeps
//! all it reports.

use std::net::SocketAddr;

use orbit_extension::{PROCESS_CPU, PROCESS_MEMORY, PROCESS_UNIT, SCRAPE_SECONDS};

use crate::DISCOVERY_PATH;

/// The CPU and memory metrics of cAdvisor that dashboards and pages use, by cgroup.
const CGROUP_METRICS: [&str; 4] = [
    "container_cpu_usage_seconds_total",
    "container_memory_usage_bytes",
    "container_memory_working_set_bytes",
    "container_spec_memory_limit_bytes",
];
/// What the machine has of both.
const MACHINE_METRICS: [&str; 2] = ["machine_cpu_cores", "machine_memory_bytes"];

/// Discovery puts it on a target that reads what is inside Instances. Prometheus drops labels that start so before it scrapes, so no
/// series ever has it.
pub(super) const READS_INSTANCES: &str = "__orbit_reads_instances";

/// Matches what to keep of a cAdvisor that reads Instances, by `__name__`, `id` and `name`. It has to match all of it.
fn kept() -> String {
    let cgroups = CGROUP_METRICS.join("|");
    let machine = MACHINE_METRICS.join("|");
    // Only a container of the node's own Docker has a name, so one inside an Instance is none, whatever its group is called. An
    // Instance's own group is at the top, and a name with a slash cannot exist there.
    let node = "/;";
    let instance = r"/lxc\.payload\.[^/]+;";
    let docker = r"/[^;]*docker[-/][0-9a-f]{64}(?:\.scope)?;[^;]+";
    // Of what is inside an Instance only the service of a Process, and of that only what is read of it.
    let (used, process) = (
        format!("(?:{PROCESS_CPU}|{PROCESS_MEMORY})"),
        format!(r"/lxc\.payload\.[^/]+{PROCESS_UNIT}[0-9]+-[a-z0-9-]+\.service;"),
    );
    format!("(?:{cgroups});(?:{node}|{instance}|{docker})|{used};{process}|(?:{machine});;")
}

/// `prometheus.yml` for the discovery feed of `hub`. Every target is in one of the two jobs: all but the exporters that read
/// Instances keep every sample. The `job` label comes from discovery. The Dashboard counts
/// scrapes by the interval, which is the same for every target.
pub(super) fn config(hub: SocketAddr) -> String {
    let job = |name: &str, targets: &str| {
        format!(
            "  - job_name: {name}\n    http_sd_configs:\n      - url: http://{hub}/api/v1{DISCOVERY_PATH}\n        refresh_interval: 30s\n    relabel_configs:\n      - source_labels: [{READS_INSTANCES}]\n        regex: 'true'\n        action: {targets}\n"
        )
    };
    format!(
        "global:\n  scrape_interval: {SCRAPE_SECONDS}s\nscrape_configs:\n{}{}    metric_relabel_configs:\n      - source_labels: [__name__, id, name]\n        regex: '{}'\n        action: keep\n",
        job("orbit", "drop"),
        job("orbit-instances", "keep"),
        kept()
    )
}

#[cfg(test)]
mod tests;
