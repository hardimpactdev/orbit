use std::{collections::BTreeMap, net::Ipv4Addr};

use orbit_extension::{
    DockerPort, DockerProcess, DockerRestart, DockerStartup, DockerVolume, HealthCheck,
    ProcessFacts, Secret, StartProcess,
};

use crate::store::{Runtime, Stack};

// The PostgreSQL 16 Alpine and ClickHouse 24.12 Alpine indexes from Plausible CE's Compose stack.
const POSTGRES_IMAGE: &str =
    "postgres@sha256:a0aa83bb6b608d6d3471e79745b6be0fd25f09d1ae6a2ad87bb4b0074816ffbf";
const CLICKHOUSE_IMAGE: &str = "clickhouse/clickhouse-server@sha256:cd450891db46cc6ffe313ca2b0fb7dbfb897a6873ca74a724cbe050a2cf62621";
const POSTGRES_PORT: u16 = 15432;
const CLICKHOUSE_PORT: u16 = 18123;
const PLAUSIBLE_PORT: u16 = 18000;
const DB: &str = "plausible";
pub(super) const UPSTREAM: &str = "http://127.0.0.1:18000";
/// Plausible CE's `DISABLE_REGISTRATION`, pinned so a changed upstream default cannot reopen sign-up.
const REGISTRATION: &str = "invite_only";

#[derive(Clone, Copy)]
pub(super) enum Workload {
    Postgres,
    Clickhouse,
    Plausible,
}

impl Workload {
    pub(super) const ALL: [Self; 3] = [Self::Postgres, Self::Clickhouse, Self::Plausible];

    fn slug(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::Clickhouse => "clickhouse",
            Self::Plausible => "plausible",
        }
    }

    pub(super) fn name(self, placement: &Stack) -> String {
        format!("analytics-{}-{}", self.slug(), placement.deployment)
    }

    pub(super) fn running(process: &ProcessFacts) -> bool {
        process.status == "active" && process.runtime_status.as_deref() == Some("running")
    }

    pub(super) fn spec(self, placement: &Stack, runtime: &Runtime, prefix: &str) -> DockerProcess {
        let (image, data, environment, ports, startup, health) = match self {
            Self::Postgres => (
                POSTGRES_IMAGE,
                "/var/lib/postgresql/data",
                BTreeMap::from([
                    ("POSTGRES_DB".into(), Secret::new(DB)),
                    ("POSTGRES_USER".into(), Secret::new(DB)),
                    ("POSTGRES_PASSWORD".into(), runtime.postgres_password.clone()),
                ]),
                vec![loopback_port(POSTGRES_PORT, 5432)],
                Some(DockerStartup {
                    command: None,
                    files: BTreeMap::new(),
                    host_network: false,
                    host_inspection: None,
                    healthcheck_command: None,
                    check_command: None,
                }),
                vec!["pg_isready".into(), "-h".into(), "127.0.0.1".into(), "-U".into(), DB.into()],
            ),
            Self::Clickhouse => (
                CLICKHOUSE_IMAGE,
                "/var/lib/clickhouse",
                BTreeMap::from([
                    ("CLICKHOUSE_DB".into(), Secret::new(DB)),
                    ("CLICKHOUSE_USER".into(), Secret::new(DB)),
                    ("CLICKHOUSE_PASSWORD".into(), runtime.clickhouse_password.clone()),
                ]),
                vec![loopback_port(CLICKHOUSE_PORT, 8123)],
                Some(DockerStartup {
                    command: None,
                    files: BTreeMap::from([
                        ("/etc/clickhouse-server/config.d/ipv4-only.xml".into(),
                         "<clickhouse><listen_host replace=\"replace\">0.0.0.0</listen_host></clickhouse>".into()),
                        ("/etc/clickhouse-server/config.d/low-resources.xml".into(),
                         "<clickhouse><mark_cache_size>524288000</mark_cache_size></clickhouse>".into()),
                    ]),
                    host_network: false,
                    host_inspection: None,
                    healthcheck_command: None,
                    check_command: None,
                }),
                web_health("http://127.0.0.1:8123/ping"),
            ),
            Self::Plausible => (
                runtime.image.as_str(),
                "/var/lib/plausible",
                BTreeMap::from([
                    ("BASE_URL".into(), Secret::new(format!("https://{}", placement.domain))),
                    ("LISTEN_IP".into(), Secret::new("127.0.0.1")),
                    ("HTTP_PORT".into(), Secret::new(PLAUSIBLE_PORT.to_string())),
                    ("TMPDIR".into(), Secret::new("/var/lib/plausible/tmp")),
                    // Every WireGuard peer reaches the private Route. After the owner registers, only invited
                    // accounts may sign up. Plausible still opens `/register` while it has no user at all, so
                    // the operator claims the owner account right after `analytics:enable`.
                    ("DISABLE_REGISTRATION".into(), Secret::new(REGISTRATION)),
                    ("SECRET_KEY_BASE".into(), runtime.secret_key_base.clone()),
                    ("DATABASE_URL".into(), Secret::new(format!(
                        "postgres://{DB}:{}@127.0.0.1:{POSTGRES_PORT}/{DB}",
                        runtime.postgres_password.expose()
                    ))),
                    ("CLICKHOUSE_DATABASE_URL".into(), Secret::new(format!(
                        "http://{DB}:{}@127.0.0.1:{CLICKHOUSE_PORT}/{DB}",
                        runtime.clickhouse_password.expose()
                    ))),
                ]),
                Vec::new(),
                Some(DockerStartup {
                    command: Some(vec![
                        "sh".into(),
                        "-c".into(),
                        "/entrypoint.sh db createdb && /entrypoint.sh db migrate && exec /entrypoint.sh run".into(),
                    ]),
                    files: BTreeMap::new(),
                    host_network: true,
                    host_inspection: None,
                    healthcheck_command: None,
                    check_command: None,
                }),
                web_health(&format!("{UPSTREAM}/api/health")),
            ),
        };
        DockerProcess {
            node: placement.node.clone(),
            name: self.name(placement),
            image: image.into(),
            environment,
            ports,
            volumes: vec![DockerVolume {
                source: format!("{prefix}-analytics-{}", self.slug()),
                target: data.into(),
                read_only: false,
            }],
            start: StartProcess::Running,
            restart_policy: Some(DockerRestart::UnlessStopped),
            health_check: Some(HealthCheck {
                command: health,
                timeout_seconds: Some(120),
            }),
            startup,
        }
    }
}

fn loopback_port(published: u16, container: u16) -> DockerPort {
    DockerPort {
        host: Ipv4Addr::LOCALHOST,
        published,
        container,
    }
}

fn web_health(url: &str) -> Vec<String> {
    ["wget", "-q", "-O", "/dev/null", url]
        .map(str::to_owned)
        .into()
}

#[cfg(test)]
mod tests {
    use super::{UPSTREAM, Workload};
    use crate::{
        image,
        store::{Runtime, Stack},
    };
    use orbit_extension::Secret;

    #[test]
    fn workloads_pin_images_keep_data_and_listen_on_loopback() {
        let stack = Stack {
            node: "services".into(),
            domain: "analytics.orbit".into(),
            deployment: "test".into(),
            route_id: None,
        };
        let runtime = Runtime {
            version: image::INITIAL_VERSION,
            image: image::INITIAL_IMAGE.into(),
            secret_key_base: Secret::new("app-secret"),
            postgres_password: Secret::new("pg-secret"),
            clickhouse_password: Secret::new("ch-secret"),
        };
        let [pg, ch, app] = Workload::ALL.map(|workload| workload.spec(&stack, &runtime, "orbit"));
        for process in [&pg, &ch, &app] {
            assert!(process.image.contains("@sha256:"));
            assert!(process.ports.iter().all(|port| port.host.is_loopback()));
            assert_eq!(process.volumes.len(), 1);
            assert!(process.volumes[0].source.starts_with("orbit-analytics-"));
        }
        let env = app.environment;
        assert_eq!(env["BASE_URL"].expose(), "https://analytics.orbit");
        assert_eq!(env["LISTEN_IP"].expose(), "127.0.0.1");
        assert_eq!(env["DISABLE_REGISTRATION"].expose(), "invite_only");
        assert!(
            env["DATABASE_URL"]
                .expose()
                .contains(&format!("@127.0.0.1:{}/", pg.ports[0].published))
        );
        assert!(
            env["CLICKHOUSE_DATABASE_URL"]
                .expose()
                .contains(&format!("@127.0.0.1:{}/", ch.ports[0].published))
        );
        assert_eq!(
            app.health_check.unwrap().command.last().unwrap(),
            &format!("{UPSTREAM}/api/health")
        );
        assert!(app.startup.unwrap().host_network);
    }
}
