use std::{collections::BTreeMap, net::SocketAddr};

use orbit_extension::{
    DockerProcess, DockerRestart, DockerStartup, DockerVolume, ProcessFacts, Secret, StartProcess,
};

use crate::{
    DISCOVERY_PATH,
    store::{Credentials, Stack},
};

// Docker Hub manifest digests for Prometheus v3.8.1 and Grafana 12.3.1.
const PROMETHEUS_IMAGE: &str =
    "prom/prometheus@sha256:2b6f734e372c1b4717008f7d0a0152316aedd4d13ae17ef1e3268dbfaf68041b";
const GRAFANA_IMAGE: &str =
    "grafana/grafana@sha256:2175aaa91c96733d86d31cf270d5310b278654b03f5718c59de12a865380a31f";
const PROMETHEUS_CONFIG: &str = "/etc/prometheus/prometheus.yml";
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

    pub(super) fn spec(
        self,
        placement: &Stack,
        gateway: SocketAddr,
        prefix: &str,
        credentials: &Credentials,
    ) -> DockerProcess {
        let (image, data, command, files, environment) = match self {
            Self::Prometheus => (
                PROMETHEUS_IMAGE,
                "/prometheus",
                Some(vec![
                    format!("--config.file={PROMETHEUS_CONFIG}"),
                    "--storage.tsdb.path=/prometheus".into(),
                    "--storage.tsdb.retention.time=7d".into(),
                    format!("--web.listen-address={}", self.address()),
                ]),
                BTreeMap::from([(
                    PROMETHEUS_CONFIG.into(),
                    format!(
                        "scrape_configs:\n  - job_name: orbit\n    http_sd_configs:\n      - url: http://{gateway}/api/v1{DISCOVERY_PATH}\n        refresh_interval: 30s\n"
                    ),
                )]),
                BTreeMap::new(),
            ),
            Self::Grafana => (
                GRAFANA_IMAGE,
                "/var/lib/grafana",
                None,
                grafana_files(),
                BTreeMap::from([
                    (
                        "GF_SECURITY_ADMIN_USER".into(),
                        credentials.username.clone(),
                    ),
                    (
                        "GF_SECURITY_ADMIN_PASSWORD".into(),
                        credentials.password.clone(),
                    ),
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
            health_check: None,
            startup: Some(DockerStartup {
                command,
                files,
                host_network: true,
            }),
        }
    }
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
            format!("{DASHBOARDS}/orbit-prometheus.json"),
            include_str!("../dashboards/orbit-prometheus.json").into(),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_specs_provision_loopback_services_and_checked_in_dashboards() {
        let stack = Stack {
            node: "services".into(),
            domain: "metrics.orbit".into(),
            deployment: "fixture".into(),
            route_id: None,
        };
        let credentials = Credentials {
            username: Secret::new("admin"),
            password: Secret::new("fixture-password"),
        };
        let gateway = "10.44.0.7:8080".parse().expect("fixture address");
        let prometheus = Workload::Prometheus.spec(&stack, gateway, "orbit", &credentials);
        let grafana = Workload::Grafana.spec(&stack, gateway, "orbit", &credentials);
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
        assert!(
            startup
                .command
                .expect("Prometheus flags")
                .contains(&"--storage.tsdb.retention.time=7d".into())
        );
        assert!(
            startup.files[PROMETHEUS_CONFIG]
                .contains("http://10.44.0.7:8080/api/v1/metrics/discovery")
        );
        assert_eq!(prometheus.volumes[0].target, "/prometheus");
        assert_eq!(grafana.volumes[0].target, "/var/lib/grafana");
        assert_eq!(
            grafana.environment["GF_SECURITY_ADMIN_PASSWORD"].expose(),
            "fixture-password"
        );
        assert_eq!(
            grafana.environment["GF_SERVER_ROOT_URL"].expose(),
            "https://metrics.orbit"
        );
        let files = grafana.startup.expect("Grafana files").files;
        assert!(
            files
                .values()
                .all(|contents| !contents.contains("fixture-password"))
        );
        for name in ["orbit-metrics.json", "orbit-prometheus.json"] {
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
