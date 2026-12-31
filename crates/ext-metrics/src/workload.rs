use std::{collections::BTreeMap, net::SocketAddr};

use orbit_extension::{
    DockerProcess, DockerRestart, DockerStartup, DockerVolume, HealthCheck, PROMETHEUS_PORT,
    ProcessFacts, Secret, StartProcess,
};

use crate::{scrape, store::Stack};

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
            Self::Prometheus => PROMETHEUS_PORT,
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
                BTreeMap::from([(PROMETHEUS_CONFIG.into(), scrape::config(hub))]),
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
                // A configuration that Prometheus refuses never replaces the one it runs with.
                check_command: matches!(self, Self::Prometheus).then(|| {
                    ["/bin/promtool", "check", "config", PROMETHEUS_CONFIG]
                        .map(String::from)
                        .into()
                }),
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
#[cfg(target_os = "linux")]
mod loopback;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn docker_specs_provision_loopback_services_and_checked_in_dashboards() {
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
        assert_eq!(
            startup.check_command.as_deref(),
            Some(
                ["/bin/promtool", "check", "config", PROMETHEUS_CONFIG]
                    .map(String::from)
                    .as_slice()
            )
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
        // The Metrics node asks this Prometheus on its loopback address only, and answers the Dashboard from it.
        assert!(flags.contains(&format!("--web.listen-address=127.0.0.1:{PROMETHEUS_PORT}")));
        #[cfg(target_os = "linux")]
        Box::pin(loopback::assert_answers_the_dashboard()).await;
    }
}
