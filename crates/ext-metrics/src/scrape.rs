//! The configuration of Prometheus, with the rule on what it keeps of cAdvisor.
//!
//! cAdvisor matches cgroups by prefix only. On a node that hosts Instances it therefore reports every group inside them too, which
//! is most of what it reports. Prometheus drops those while it reads a scrape. What it keeps, it keeps under the names and labels
//! that cAdvisor gives it.

use std::net::SocketAddr;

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

/// A step of `metric_relabel_configs`. Its expression has to match the whole of the joined labels.
struct Relabel {
    labels: &'static [&'static str],
    regex: String,
    then: Then,
}

enum Then {
    /// Sets [`MARK`], or removes it when empty.
    Mark(&'static str),
    Drop,
}

/// Prometheus promises never to use a label that starts so.
const MARK: &str = "__tmp_drop";

/// Marks every sample of cAdvisor, takes the mark off those to keep, and drops the rest. Other jobs stay as they are.
fn rules() -> [Relabel; 3] {
    let cgroups = CGROUP_METRICS.join("|");
    let machine = MACHINE_METRICS.join("|");
    // By `id` and `name`. Only a container of the node's own Docker has a name, so one inside an Instance is none, whatever
    // its group is called. An Instance's own group is at the top, and a name with a slash cannot exist there.
    let node = "/;";
    let instance = r"/lxc\.payload\.[^/]+;";
    let docker = r"/[^;]*docker[-/][0-9a-f]{64}(?:\.scope)?;[^;]+";
    [
        Relabel {
            labels: &["job"],
            regex: "cadvisor".into(),
            then: Then::Mark("drop"),
        },
        Relabel {
            labels: &["job", "__name__", "id", "name"],
            regex: format!(
                "cadvisor;(?:(?:{cgroups});(?:{node}|{instance}|{docker})|(?:{machine});;)"
            ),
            then: Then::Mark(""),
        },
        Relabel {
            labels: &[MARK],
            regex: "drop".into(),
            then: Then::Drop,
        },
    ]
}

/// `prometheus.yml` for the discovery feed of `hub`.
pub(super) fn config(hub: SocketAddr) -> String {
    let rules = rules().map(|rule| {
        let Relabel { regex, .. } = &rule;
        let labels = rule.labels.join(", ");
        let then = match rule.then {
            Then::Mark(value) => format!("target_label: {MARK}\n        replacement: '{value}'"),
            Then::Drop => "action: drop".into(),
        };
        format!("      - source_labels: [{labels}]\n        regex: '{regex}'\n        {then}\n")
    });
    format!(
        "scrape_configs:\n  - job_name: orbit\n    http_sd_configs:\n      - url: http://{hub}/api/v1{DISCOVERY_PATH}\n        refresh_interval: 30s\n    metric_relabel_configs:\n{}",
        rules.concat()
    )
}

#[cfg(test)]
mod tests;
