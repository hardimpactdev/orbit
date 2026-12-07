//! database: a PostgreSQL server in Docker, as Orbit runs a database server: image
//! `postgres:18` at a pinned digest, data volume at `/var/lib/postgresql`, restart
//! `unless-stopped`, peer auth on the socket and SCRAM on TCP. The root password is generated on
//! the node, kept in a 0600 file and given to the first start only. The container, image and
//! volume go through `orbit-docker` ([`converge`], [`remove`]).

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Owned, Settings, Step, pins};

/// Orbit's `DatabaseServerProcess::POSTGRES_INITDB_ARGS`.
const INITDB_ARGS: &str = "--auth-local=peer --auth-host=scram-sha-256";

pub fn container(s: &Settings) -> String {
    format!("{}-postgres", s.prefix)
}

pub fn volume(s: &Settings) -> String {
    format!("{}-postgres-data", s.prefix)
}

fn conf(s: &Settings) -> String {
    format!("{}/postgres", s.etc())
}

/// The root password file: `POSTGRES_PASSWORD` plus the initdb arguments.
pub fn env_file(s: &Settings) -> String {
    format!("{}/root.env", conf(s))
}

pub fn install(s: &Settings) -> Vec<Step> {
    vec![
        Step::Packages(vec!["docker.io|docker-ce".into()]),
        Step::Service {
            unit: "docker.service".into(),
            restart_when: vec![],
            reload: false,
        },
        Step::Dir(Owned::root(s.etc(), 0o755)),
        Step::Dir(Owned::root(conf(s), 0o700)),
        Step::SecretFile {
            owned: Owned::root(env_file(s), 0o600),
            template: format!(
                "POSTGRES_PASSWORD={{{{secret}}}}\nPOSTGRES_INITDB_ARGS={INITDB_ARGS}\n"
            ),
        },
        Step::Postgres(server(s)),
    ]
}

/// The server container the role runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub container: String,
    pub volume: String,
    pub image: String,
    pub port: u16,
    pub env_file: String,
}

pub fn server(s: &Settings) -> Server {
    Server {
        container: container(s),
        volume: volume(s),
        image: pins::POSTGRES_IMAGE.into(),
        port: s.postgres_port,
        env_file: env_file(s),
    }
}

/// The label that marks the data volume as the database role's, so a purge removes only that volume.
fn volume_labels() -> Value {
    json!({"orbit.role": "database"})
}

/// The container order: the pinned image, the data volume, the port on the node's loopback and the restart policy; with
/// `env`, the root password file for the first start.
pub fn container_order(server: &Server, env: bool) -> Value {
    let mut order = json!({
        "name": server.container, "state": "running", "image": server.image, "create": true,
        "mounts": [{"type": "volume", "source": server.volume, "target": "/var/lib/postgresql"}],
        "ports": [{"host_ip": "127.0.0.1", "host_port": server.port, "container_port": 5432}],
        "restart": "unless-stopped", "timeout_seconds": 300,
    });
    if env {
        order["env"] = json!(server.env_file);
    }
    order
}

/// Runs the server: the data volume and the pinned image, then the container. A missing container starts once with the
/// root password file, which initializes the data, and is then made again without it, so `docker inspect` never shows the
/// password. Answers whether anything changed.
pub fn converge(server: &Server) -> Result<bool, String> {
    let docker = |f: orbit_docker::Failure| format!("{}: {}", f.code, f.detail);
    let mut changes = orbit_docker::volume_ensure(&json!({
        "name": server.volume, "state": "present", "labels": volume_labels(), "timeout_seconds": 60,
    }))
    .map_err(docker)?;
    let (name, digest) = server
        .image
        .rsplit_once('@')
        .ok_or("the PostgreSQL image is not pinned")?;
    changes += orbit_docker::image_ensure(&json!({
        "name": name, "digest": digest, "state": "present", "timeout_seconds": 600,
    }))
    .map_err(docker)?;
    let present =
        orbit_docker::container_read(&json!({"name": server.container, "timeout_seconds": 30}))
            .is_ok();
    if !present {
        changes +=
            orbit_docker::container_ensure(&container_order(server, true)).map_err(docker)?;
        ready(server.port)?;
        changes += orbit_docker::container_ensure(&json!({
            "name": server.container, "state": "absent", "force": true, "timeout_seconds": 60,
        }))
        .map_err(docker)?;
    }
    changes += orbit_docker::container_ensure(&container_order(server, false)).map_err(docker)?;
    ready(server.port)?;
    Ok(changes > 0)
}

/// Removes the server container. The data volume goes only with `purge`.
pub fn remove(server: &Server, purge: bool) -> Result<bool, String> {
    let docker = |f: orbit_docker::Failure| format!("{}: {}", f.code, f.detail);
    // Without Docker there is no server to remove.
    if !std::path::Path::new("/var/run/docker.sock").exists() {
        return Ok(false);
    }
    let mut changes = orbit_docker::container_ensure(&json!({
        "name": server.container, "state": "absent", "force": true, "timeout_seconds": 60,
    }))
    .map_err(docker)?;
    if purge {
        changes += orbit_docker::volume_ensure(&json!({
            "name": server.volume, "state": "absent", "labels": volume_labels(), "timeout_seconds": 60,
        }))
        .map_err(docker)?;
    }
    Ok(changes > 0)
}

/// Waits until PostgreSQL itself answers on the node's loopback port. A TCP connect is not enough: Docker's port proxy
/// accepts it before the server listens, and the image's first start serves only its socket while it initializes. The
/// server answers a protocol `SSLRequest` with one byte, `S` or `N`; nothing else does.
fn ready(port: u16) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    let address = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    while !answers(&address) {
        if Instant::now() >= deadline {
            return Err(format!(
                "PostgreSQL did not answer on port {port} within 120s"
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// Whether a PostgreSQL server answers an `SSLRequest` at `address`.
fn answers(address: &std::net::SocketAddr) -> bool {
    use std::io::{Read, Write};
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(address, Duration::from_secs(1))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    // Length 8, then the SSLRequest code 80877103.
    let request = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
    let mut reply = [0u8; 1];
    stream.write_all(&request).is_ok()
        && stream.read_exact(&mut reply).is_ok()
        && matches!(reply[0], b'S' | b'N')
}

/// Removes the server container. The data volume and the root password stay unless `purge`,
/// so adding the role again finds its data.
pub fn uninstall(s: &Settings, purge: bool) -> Vec<Step> {
    let mut steps = vec![Step::PostgresRemove {
        server: server(s),
        purge,
    }];
    if purge {
        steps.push(Step::Remove { path: conf(s) });
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn install_runs_postgres_18_with_a_generated_password() {
        let s = settings("orbit-omega");
        let steps = install(&s);
        assert_eq!(steps[0], Step::Packages(vec!["docker.io|docker-ce".into()]));
        let Some(Step::SecretFile { owned, template }) = steps.get(4) else {
            panic!("{steps:?}")
        };
        assert_eq!(owned.path, "/etc/orbit-omega/postgres/root.env");
        assert_eq!(owned.mode, 0o600);
        assert!(template.starts_with("POSTGRES_PASSWORD={{secret}}\n"));
        assert!(template.contains("--auth-host=scram-sha-256"));
        let Some(Step::Postgres(server)) = steps.last() else {
            panic!("{steps:?}")
        };
        assert_eq!(server.container, "orbit-omega-postgres");
        assert_eq!(server.volume, "orbit-omega-postgres-data");
        assert!(server.image.starts_with("postgres@sha256:"));
        assert_eq!(server.env_file, "/etc/orbit-omega/postgres/root.env");
    }

    #[test]
    fn the_container_publishes_on_loopback_restarts_and_takes_the_password_only_first() {
        let s = settings("orbit");
        let first = container_order(&server(&s), true);
        assert_eq!(first["env"], "/etc/orbit/postgres/root.env");
        assert_eq!(
            first["ports"],
            json!([{"host_ip": "127.0.0.1", "host_port": 5432, "container_port": 5432}])
        );
        assert_eq!(first["restart"], "unless-stopped");
        assert_eq!(first["mounts"][0]["target"], "/var/lib/postgresql");
        assert!(container_order(&server(&s), false).get("env").is_none());
    }

    #[test]
    fn only_a_server_that_answers_the_protocol_counts_as_ready() {
        use std::io::{Read, Write};
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = silent.local_addr().unwrap();
        // A proxy that accepts and closes, as Docker's does before the server listens.
        std::thread::spawn(move || {
            for stream in silent.incoming().take(1) {
                drop(stream);
            }
        });
        assert!(!answers(&address));
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            let mut request = [0u8; 8];
            stream.read_exact(&mut request).unwrap();
            assert_eq!(request, [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]);
            stream.write_all(b"N").unwrap();
        });
        assert!(answers(&address));
    }

    #[test]
    fn removal_keeps_data_unless_purged() {
        let s = settings("orbit");
        let kept = uninstall(&s, false);
        assert_eq!(kept.len(), 1);
        let Step::PostgresRemove { purge, .. } = &kept[0] else {
            panic!("{kept:?}")
        };
        assert!(!purge);
        let purged = uninstall(&s, true);
        assert!(purged.contains(&Step::Remove {
            path: "/etc/orbit/postgres".into()
        }));
    }
}
