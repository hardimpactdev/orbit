use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
};

use orbit_extension::{
    DockerProcess, DockerRestart, DockerStartup, DockerVolume, HealthCheck, HostResult,
    ProcessFacts, PrometheusConfigure, Refusal, Secret, StartProcess,
};

use crate::{DISCOVERY_PATH, store::Stack};

// Docker Hub manifest digests for Prometheus v3.8.1 and Grafana 12.3.1.
const PROMETHEUS_IMAGE: &str =
    "prom/prometheus@sha256:2b6f734e372c1b4717008f7d0a0152316aedd4d13ae17ef1e3268dbfaf68041b";
const GRAFANA_IMAGE: &str =
    "grafana/grafana@sha256:2175aaa91c96733d86d31cf270d5310b278654b03f5718c59de12a865380a31f";
const PROMETHEUS_CONFIG: &str = "/etc/prometheus/prometheus.yml";
/// Where the control group of every Incus container on a node starts. `<project>_` comes before the container's name in any
/// project but the default, and the name of an Instance's container holds the ID of the Instance.
pub(super) const INSTANCE_CGROUPS: &str = "/lxc.payload.";
/// What Prometheus stores of cAdvisor's control groups: the node, each container that the node's own Docker runs, and
/// of each Incus container as a whole the measures named here. It drops everything else before storing: what runs inside an
/// Instance, and the node's systemd units. Series without a control group, such as `machine_*`, are not its concern.
///
/// The first step marks every control group but the root that is no named Docker container, the next two take the mark off
/// again. An earlier cAdvisor can report a Docker container without its name.
const SCRAPE_RULE: &str = r#"    metric_relabel_configs:
      - source_labels: [job, __name__, id, name]
        regex: cadvisor;container_[^;]+;/.+;
        target_label: __tmp_drop
        replacement: "1"
      - source_labels: [job, __name__, id, name]
        regex: cadvisor;container_[^;]+;/(?:docker/|system\.slice/docker-)[0-9a-f]{64}(?:\.scope)?;
        target_label: __tmp_drop
        replacement: ""
      - source_labels: [job, __name__, id, name]
        regex: cadvisor;container_(?:cpu_usage_seconds_total|memory_usage_bytes|memory_working_set_bytes);/lxc\.payload\.[^/]+;
        target_label: __tmp_drop
        replacement: ""
      - source_labels: [__tmp_drop]
        regex: "1"
        action: drop
"#;
const DASHBOARDS: &str = "/etc/grafana/provisioning/dashboards";

#[derive(Clone, Copy)]
pub(super) enum Workload {
    Prometheus,
    Grafana,
}

impl Workload {
    pub(super) const ALL: [Self; 2] = [Self::Prometheus, Self::Grafana];

    pub(super) fn slug(self) -> &'static str {
        match self {
            Self::Prometheus => "prometheus",
            Self::Grafana => "grafana",
        }
    }

    pub(super) fn name(self, placement: &Stack) -> String {
        format!("metrics-{}-{}", self.slug(), placement.deployment)
    }

    /// The order that gets the running Prometheus `process` to load the configuration it would be made with now.
    pub(super) fn prometheus_configure(
        process: &ProcessFacts,
        hub: SocketAddr,
    ) -> HostResult<PrometheusConfigure> {
        let process_id = u64::try_from(process.id)
            .map_err(|_| Refusal::new(500, "internal", "The Process ID is invalid."))?;
        Ok(PrometheusConfigure {
            process_id,
            name: process.name.clone(),
            address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, Self::Prometheus.port()),
            path: PROMETHEUS_CONFIG.into(),
            content: prometheus_config(hub),
        })
    }

    fn port(self) -> u16 {
        match self {
            Self::Prometheus => 19090,
            Self::Grafana => 13000,
        }
    }

    pub(super) fn address(self) -> String {
        format!("127.0.0.1:{}", self.port())
    }

    pub(super) fn url(self) -> String {
        format!("http://{}", self.address())
    }

    pub(super) fn running(process: &ProcessFacts) -> bool {
        process.status == "active" && process.runtime_status.as_deref() == Some("running")
    }

    pub(super) fn spec(self, placement: &Stack, hub: SocketAddr, prefix: &str) -> DockerProcess {
        let (image, data, command, files, environment) = match self {
            Self::Prometheus => (
                PROMETHEUS_IMAGE,
                "/prometheus",
                Some(vec![
                    format!("--config.file={PROMETHEUS_CONFIG}"),
                    "--storage.tsdb.path=/prometheus".into(),
                    // Leave room for today and DST around the last 30 complete calendar days.
                    "--storage.tsdb.retention.time=32d".into(),
                    "--storage.tsdb.retention.size=20GB".into(),
                    format!("--web.listen-address={}", self.address()),
                ]),
                BTreeMap::from([(PROMETHEUS_CONFIG.into(), prometheus_config(hub))]),
                BTreeMap::new(),
            ),
            Self::Grafana => (
                GRAFANA_IMAGE,
                "/var/lib/grafana",
                None,
                grafana_files(),
                BTreeMap::from([
                    // Read-only access for peers admitted by `metrics:grafana:authorize`.
                    ("GF_AUTH_ANONYMOUS_ENABLED".into(), Secret::new("true")),
                    ("GF_AUTH_ANONYMOUS_ORG_ROLE".into(), Secret::new("Viewer")),
                    ("GF_SERVER_HTTP_ADDR".into(), Secret::new("127.0.0.1")),
                    (
                        "GF_SERVER_HTTP_PORT".into(),
                        Secret::new(self.port().to_string()),
                    ),
                    (
                        "GF_SERVER_ROOT_URL".into(),
                        Secret::new(format!("https://{}", placement.domain)),
                    ),
                ]),
            ),
        };
        DockerProcess {
            node: placement.node.clone(),
            name: self.name(placement),
            image: image.into(),
            environment,
            ports: Vec::new(),
            volumes: vec![DockerVolume {
                source: format!("{prefix}-metrics-{}", self.slug()),
                target: data.into(),
                read_only: false,
            }],
            start: StartProcess::Running,
            restart_policy: Some(DockerRestart::UnlessStopped),
            health_check: matches!(self, Self::Grafana).then(|| HealthCheck {
                command: vec![
                    "wget".into(),
                    "-q".into(),
                    "-O".into(),
                    "/dev/null".into(),
                    format!("{}/api/health", self.url()),
                ],
                timeout_seconds: Some(60),
            }),
            startup: Some(DockerStartup {
                command,
                files,
                host_network: true,
                host_inspection: None,
                healthcheck_command: None,
            }),
        }
    }
}

fn prometheus_config(hub: SocketAddr) -> String {
    format!(
        "scrape_configs:\n  - job_name: orbit\n    http_sd_configs:\n      - url: http://{hub}/api/v1{DISCOVERY_PATH}\n        refresh_interval: 30s\n{SCRAPE_RULE}"
    )
}

fn grafana_files() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            "/etc/grafana/provisioning/datasources/orbit.yml".into(),
            format!(
                "apiVersion: 1\nprune: true\ndatasources:\n  - name: Orbit Prometheus\n    type: prometheus\n    uid: orbit-prometheus\n    access: proxy\n    isDefault: true\n    url: {}\n",
                Workload::Prometheus.url()
            ),
        ),
        (
            format!("{DASHBOARDS}/orbit.yml"),
            format!(
                "apiVersion: 1\nproviders:\n  - name: Orbit\n    folder: Orbit\n    type: file\n    options:\n      path: {DASHBOARDS}\n"
            ),
        ),
        (
            format!("{DASHBOARDS}/orbit-metrics.json"),
            include_str!("../dashboards/orbit-metrics.json").into(),
        ),
        (
            format!("{DASHBOARDS}/orbit-sites.json"),
            include_str!("../dashboards/orbit-sites.json").into(),
        ),
        (
            format!("{DASHBOARDS}/orbit-prometheus.json"),
            include_str!("../dashboards/orbit-prometheus.json").into(),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The labels of each series in a scrape of cAdvisor, with the job of its target.
    fn scraped(text: &str) -> Vec<BTreeMap<String, String>> {
        let label = regex::Regex::new(r#"([a-z_A-Z0-9]+)="([^"]*)""#).unwrap();
        let series = text.lines().map(|line| {
            let name = line.split(['{', ' ']).next().unwrap();
            let pairs = label.captures_iter(line);
            pairs
                .map(|pair| (pair[1].to_owned(), pair[2].to_owned()))
                .chain([
                    ("__name__".into(), name.into()),
                    ("job".into(), "cadvisor".into()),
                ])
                .collect()
        });
        series.collect()
    }

    /// Applies the scrape's rule as Prometheus does: a regex matches the whole joined value, an empty label is none, and
    /// a dropped series is `None`.
    fn relabel(
        config: &serde_yaml_ng::Value,
        mut labels: BTreeMap<String, String>,
    ) -> Option<BTreeMap<String, String>> {
        let steps = &config["scrape_configs"][0]["metric_relabel_configs"];
        for step in steps.as_sequence().expect("a scrape rule") {
            let sources = step["source_labels"].as_sequence().unwrap().iter();
            let values: Vec<_> = sources
                .map(|label| labels.get(label.as_str().unwrap()).map_or("", |v| v))
                .collect();
            let pattern = format!("^(?s:{})$", step["regex"].as_str().unwrap());
            if !regex::Regex::new(&pattern)
                .unwrap()
                .is_match(&values.join(";"))
            {
                continue;
            }
            match step["action"].as_str() {
                Some("drop") => return None,
                None => {
                    let target = step["target_label"].as_str().unwrap().to_owned();
                    match step["replacement"].as_str().unwrap() {
                        "" => drop(labels.remove(&target)),
                        value => drop(labels.insert(target, value.into())),
                    }
                }
                Some(action) => panic!("unknown action {action}"),
            }
        }
        Some(labels)
    }

    #[test]
    fn prometheus_keeps_the_node_its_docker_containers_and_whole_instances_only() {
        let hub = "10.44.0.7:8080".parse().unwrap();
        let config = serde_yaml_ng::from_str(&prometheus_config(hub)).unwrap();
        // Recorded from cAdvisor 0.60.5 for every control group, shortened, with other names and IDs.
        let before = scraped(include_str!("../testdata/cadvisor.prom"));
        let after: Vec<_> = before
            .iter()
            .filter_map(|series| relabel(&config, series.clone()))
            .collect();
        // Nothing that stays is changed, so its history goes on.
        assert!(after.iter().all(|series| before.contains(series)));

        let group = |series: &BTreeMap<String, String>| series.get("id").cloned();
        let of = |all: &[BTreeMap<String, String>], id: Option<&str>| -> Vec<String> {
            let all = all.iter().filter(|series| group(series).as_deref() == id);
            all.map(|series| series["__name__"].clone()).collect()
        };
        let docker = format!("/system.slice/docker-{}.scope", "a1".repeat(32));
        let instances = [
            "/lxc.payload.orbit-instances_instance-101",
            // Any project and container name that Incus takes.
            "/lxc.payload.team.a_b_x--9-Z",
        ];
        let mut groups: Vec<_> = after.iter().filter_map(group).collect();
        groups.sort_unstable();
        groups.dedup();
        assert_eq!(groups, ["/", instances[0], instances[1], &docker]);
        // The node and its Docker containers keep every measure, and so do series without a control group.
        for id in [Some("/"), Some(docker.as_str()), None] {
            assert!(!of(&before, id).is_empty(), "{id:?}");
            assert_eq!(of(&after, id), of(&before, id), "{id:?}");
        }
        for id in instances {
            assert_eq!(
                of(&after, Some(id)),
                [
                    "container_cpu_usage_seconds_total",
                    "container_memory_usage_bytes",
                    "container_memory_working_set_bytes",
                ],
                "{id}"
            );
        }
        // The sample holds what has to go.
        for inside in [
            "/init.scope",
            "/system.slice/cron.service",
            "/user.slice",
            &format!("/system.slice/docker-{}.scope", "b2".repeat(32)),
            "/lxc.payload.orbit-instances_instance-102",
        ] {
            let id = format!("{}{inside}", instances[0]);
            assert!(!of(&before, Some(&id)).is_empty(), "{id}");
        }
    }

    #[test]
    fn the_scrape_rule_tells_control_groups_apart_by_their_place() {
        let hub = "10.44.0.7:8080".parse().unwrap();
        let config = serde_yaml_ng::from_str(&prometheus_config(hub)).unwrap();
        let id = "0f".repeat(32);
        let stays = |job: &str, group: &str, name: &str| {
            let labels = [
                ("__name__", "container_memory_usage_bytes"),
                ("job", job),
                ("id", group),
                ("name", name),
            ];
            let labels = labels.map(|(label, value)| (label.to_owned(), value.to_owned()));
            relabel(&config, labels.into()).is_some()
        };
        for group in [
            "/",
            "/lxc.payload.instance-7",
            "/lxc.payload.orbit-releases_instance-7-abcdef012345",
            "/lxc.payload.a;b_c",
            // A Docker container that an earlier cAdvisor reports without its name.
            &format!("/docker/{id}"),
            &format!("/system.slice/docker-{id}.scope"),
        ] {
            assert!(stays("cadvisor", group, ""), "{group}");
        }
        // Docker containers have their name wherever Docker puts them.
        assert!(stays(
            "cadvisor",
            &format!("/other.slice/docker-{id}.scope"),
            "web"
        ));
        for group in [
            "/lxc.payload.a/lxc.payload.b".to_owned(),
            "/system.slice/lxc.payload.a".to_owned(),
            "/lxc.payloadx.a".to_owned(),
            "/lxc.monitor.a".to_owned(),
            format!("/lxc.payload.a/docker/{id}"),
            format!("/lxc.payload.a/system.slice/docker-{id}.scope"),
            format!("/system.slice/docker-{id}.scope/init.scope"),
            "/system.slice/docker.service".to_owned(),
        ] {
            assert!(!stays("cadvisor", &group, ""), "{group}");
            assert!(stays("node_exporter", &group, ""), "{group}");
        }
    }

    #[test]
    fn docker_specs_provision_loopback_services_and_checked_in_dashboards() {
        let stack = Stack {
            node_id: "services-id".into(),
            node: "services".into(),
            domain: "metrics.orbit".into(),
            deployment: "fixture".into(),
            route_id: None,
            readiness: crate::store::Readiness::Initializing,
        };
        let hub = "10.44.0.7:8080".parse().expect("fixture address");
        let prometheus = Workload::Prometheus.spec(&stack, hub, "orbit");
        let grafana = Workload::Grafana.spec(&stack, hub, "orbit");
        for spec in [&prometheus, &grafana] {
            assert!(spec.image.contains("@sha256:"));
            assert_eq!(spec.node, "services");
            assert_eq!(spec.ports, []);
            assert!(
                spec.startup
                    .as_ref()
                    .is_some_and(|startup| startup.host_network && startup.valid_files())
            );
            assert_eq!(spec.start, StartProcess::Running);
            assert_eq!(spec.restart_policy, Some(DockerRestart::UnlessStopped));
        }
        let startup = prometheus.startup.expect("Prometheus config");
        let flags = startup.command.expect("Prometheus flags");
        assert!(flags.contains(&"--storage.tsdb.retention.time=32d".into()));
        assert!(flags.contains(&"--storage.tsdb.retention.size=20GB".into()));
        assert!(
            startup.files[PROMETHEUS_CONFIG]
                .contains("http://10.44.0.7:8080/api/v1/metrics/discovery")
        );
        assert_eq!(prometheus.volumes[0].target, "/prometheus");
        assert_eq!(grafana.volumes[0].target, "/var/lib/grafana");
        assert!(
            !grafana
                .environment
                .contains_key("GF_SECURITY_ADMIN_PASSWORD")
        );
        assert_eq!(
            grafana.environment["GF_SERVER_ROOT_URL"].expose(),
            "https://metrics.orbit"
        );
        assert_eq!(
            grafana.environment["GF_AUTH_ANONYMOUS_ENABLED"].expose(),
            "true"
        );
        assert_eq!(
            grafana.environment["GF_AUTH_ANONYMOUS_ORG_ROLE"].expose(),
            "Viewer"
        );
        assert!(
            prometheus
                .environment
                .keys()
                .all(|key| !key.starts_with("GF_AUTH_ANONYMOUS_"))
        );
        let files = grafana.startup.expect("Grafana files").files;
        for name in [
            "orbit-metrics.json",
            "orbit-prometheus.json",
            "orbit-sites.json",
        ] {
            let dashboard: serde_json::Value =
                serde_json::from_str(&files[&format!("{DASHBOARDS}/{name}")])
                    .expect("dashboard JSON");
            assert!(dashboard["uid"].is_string(), "{name}");
            assert_eq!(
                dashboard["panels"][0]["datasource"]["uid"],
                "orbit-prometheus"
            );
        }
    }
}
