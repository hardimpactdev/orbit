//! database: Docker, which the node's PostgreSQL server runs in. As in Orbit, the role installs only Docker;
//! `database:server:create` runs the server ([`run_server`]): image `postgres:18` at a pinned digest, data volume at
//! `/var/lib/postgresql`, restart `unless-stopped`, peer auth on the socket and SCRAM on TCP, published on the node's
//! private address and, when the node has it, the Instance bridge's address. The container, image and volume go through
//! `orbit-docker`.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Settings, Step, pins};

/// Orbit's `DatabaseServerProcess::POSTGRES_INITDB_ARGS`.
const INITDB_ARGS: &str = "--auth-local=peer --auth-host=scram-sha-256";

pub fn container(s: &Settings) -> String {
    format!("{}-postgres", s.prefix)
}

pub fn volume(s: &Settings) -> String {
    format!("{}-postgres-data", s.prefix)
}

/// The folder that holds the first start's password file for the moment the container is created: on the node's
/// tmpfs, never on its disk.
pub fn first_start_dir(s: &Settings) -> String {
    format!("/run/{}/postgres", s.prefix)
}

pub fn install(_s: &Settings) -> Vec<Step> {
    vec![
        Step::Packages(vec!["docker.io|docker-ce".into()]),
        Step::Service {
            unit: "docker.service".into(),
            restart_when: vec![],
            reload: false,
        },
    ]
}

/// The node's PostgreSQL server container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub container: String,
    pub volume: String,
    pub image: String,
    pub port: u16,
}

pub fn server(s: &Settings) -> Server {
    Server {
        container: container(s),
        volume: volume(s),
        image: pins::POSTGRES_IMAGE.into(),
        port: s.postgres_port,
    }
}

/// The label that marks the data volume as the database server's, so a purge removes only that volume.
fn volume_labels() -> Value {
    json!({"orbit.role": "database"})
}

/// The container order: the pinned image, the data volume, the port on each of `binds` and the restart policy; with
/// `env`, the first start's password file.
pub fn container_order(server: &Server, binds: &[Ipv4Addr], env: Option<&str>) -> Value {
    let ports: Vec<Value> = binds
        .iter()
        .map(|ip| json!({"host_ip": ip.to_string(), "host_port": server.port, "container_port": 5432}))
        .collect();
    let mut order = json!({
        "name": server.container, "state": "running", "image": server.image, "create": true,
        "mounts": [{"type": "volume", "source": server.volume, "target": "/var/lib/postgresql"}],
        "ports": ports,
        "restart": "unless-stopped", "timeout_seconds": 300,
    });
    if let Some(env) = env {
        order["env"] = json!(env);
    }
    order
}

/// The first start's environment: the admin password and the initdb arguments.
pub fn first_start_env(password: &str) -> String {
    format!("POSTGRES_PASSWORD={password}\nPOSTGRES_INITDB_ARGS={INITDB_ARGS}\n")
}

fn docker(f: orbit_docker::Failure) -> String {
    format!("{}: {}", f.code, f.detail)
}

/// Whether the server container exists.
pub fn present(server: &Server) -> bool {
    orbit_docker::container_read(&json!({"name": server.container, "timeout_seconds": 30})).is_ok()
}

/// Runs the server, as Orbit's `database_server.create` steps do: the data volume and the pinned image, then the
/// container on `binds`. A missing container starts once with `first_start` (a 0600 password file that the caller
/// removes at once), which initializes the data when the volume is empty. The image ignores the password when the
/// volume already holds a cluster (a server destroyed and made again keeps its volume), so `set_admin` then sets the
/// admin password over the local socket; `check` logs in, and the container is made again without the file, so
/// `docker inspect` never shows the password. An existing container is kept and converged to the binds. Answers
/// whether anything changed.
pub fn run_server(
    server: &Server,
    binds: &[Ipv4Addr],
    first_start: impl FnOnce() -> Result<FirstStart, String>,
    set_admin: impl FnOnce() -> Result<(), String>,
    check: impl Fn() -> Result<(), String>,
) -> Result<bool, String> {
    let at = *binds
        .first()
        .ok_or("the server needs an address to publish on")?;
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
    if !present(server) {
        let file = first_start()?;
        let created =
            orbit_docker::container_ensure(&container_order(server, binds, Some(file.path())));
        drop(file);
        changes += created.map_err(docker)?;
        ready(SocketAddr::from((at, server.port)))?;
        set_admin()?;
        check()?;
        changes += orbit_docker::container_ensure(&json!({
            "name": server.container, "state": "absent", "force": true, "timeout_seconds": 60,
        }))
        .map_err(docker)?;
    }
    changes +=
        orbit_docker::container_ensure(&container_order(server, binds, None)).map_err(docker)?;
    ready(SocketAddr::from((at, server.port)))?;
    check()?;
    Ok(changes > 0)
}

/// The first start's password file. Dropping it removes it.
pub struct FirstStart {
    path: String,
}

impl FirstStart {
    /// Writes `content` to a new 0600 file in `dir` (made 0700, root's).
    pub fn write(dir: &str, content: &str) -> Result<Self, String> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .map_err(|e| format!("create {dir}: {e}"))?;
        let path = format!("{dir}/first-start-{}.env", uuid::Uuid::new_v4());
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("write {path}: {e}"))?;
        let file = Self { path };
        f.write_all(content.as_bytes())
            .map_err(|e| format!("write {}: {e}", file.path))?;
        Ok(file)
    }

    pub fn path(&self) -> &str {
        &self.path
    }
}

impl Drop for FirstStart {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Removes the server container. The data volume goes only with `purge`.
pub fn remove(server: &Server, purge: bool) -> Result<bool, String> {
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

/// Waits until PostgreSQL itself answers at `address`. A TCP connect is not enough: Docker's port proxy accepts it
/// before the server listens, and the image's first start serves only its socket while it initializes. The server
/// answers a protocol `SSLRequest` with one byte, `S` or `N`; nothing else does.
fn ready(address: SocketAddr) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !answers(&address) {
        if Instant::now() >= deadline {
            return Err(format!(
                "PostgreSQL did not answer at {address} within 120s"
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// Whether a PostgreSQL server answers an `SSLRequest` at `address`.
fn answers(address: &SocketAddr) -> bool {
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

/// Removes the server container. The data volume stays unless `purge`, so a new server on the node finds its data.
pub fn uninstall(s: &Settings, purge: bool) -> Vec<Step> {
    vec![Step::PostgresRemove {
        server: server(s),
        purge,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn the_role_installs_only_docker() {
        let s = settings("orbit-omega");
        let steps = install(&s);
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0], Step::Packages(vec!["docker.io|docker-ce".into()]));
        assert!(matches!(&steps[1], Step::Service { unit, .. } if unit == "docker.service"));
        let server = server(&s);
        assert_eq!(server.container, "orbit-omega-postgres");
        assert_eq!(server.volume, "orbit-omega-postgres-data");
        assert!(server.image.starts_with("postgres@sha256:"));
    }

    #[test]
    fn the_container_publishes_on_the_binds_and_takes_the_password_only_first() {
        let s = settings("orbit");
        let binds: [Ipv4Addr; 2] = ["10.0.0.7".parse().unwrap(), "10.253.0.1".parse().unwrap()];
        let first = container_order(&server(&s), &binds, Some("/run/orbit/postgres/f.env"));
        assert_eq!(first["env"], "/run/orbit/postgres/f.env");
        assert_eq!(
            first["ports"],
            json!([{"host_ip": "10.0.0.7", "host_port": 5432, "container_port": 5432},
                   {"host_ip": "10.253.0.1", "host_port": 5432, "container_port": 5432}])
        );
        assert!(!first.to_string().contains("127.0.0.1"));
        assert_eq!(first["restart"], "unless-stopped");
        assert_eq!(first["mounts"][0]["target"], "/var/lib/postgresql");
        assert!(
            container_order(&server(&s), &binds, None)
                .get("env")
                .is_none()
        );
        assert_eq!(
            first_start_env("pw"),
            "POSTGRES_PASSWORD=pw\nPOSTGRES_INITDB_ARGS=--auth-local=peer --auth-host=scram-sha-256\n"
        );
    }

    #[test]
    fn the_first_start_file_is_private_and_goes_when_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("orbit-first-start-{}", uuid::Uuid::new_v4()));
        let dir = dir.to_str().unwrap();
        let file = FirstStart::write(dir, "POSTGRES_PASSWORD=x\n").unwrap();
        let path = file.path().to_owned();
        let meta = std::fs::metadata(&path).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        drop(file);
        assert!(!std::path::Path::new(&path).exists());
        std::fs::remove_dir(dir).unwrap();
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
        assert!(matches!(
            &uninstall(&s, true)[0],
            Step::PostgresRemove { purge: true, .. }
        ));
    }
}
