//! database: Docker, which the node's PostgreSQL server runs in. As in Orbit, the role installs only Docker;
//! `database:server:create` runs the server ([`run_server`]): image `postgres:18` at a pinned digest, the server's own
//! data volume `<prefix>-<slug>-data` at `/var/lib/postgresql`, restart `unless-stopped`, peer auth on the socket and
//! SCRAM on TCP, published on the node's private address and, when the node has it, the Instance bridge's address. The
//! container, image and volume go through `orbit-docker`.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Settings, Step, instances, pins};

/// Orbit's `DatabaseServerProcess::POSTGRES_INITDB_ARGS`.
const INITDB_ARGS: &str = "--auth-local=peer --auth-host=scram-sha-256";

pub fn container(s: &Settings) -> String {
    format!("{}-postgres", s.prefix)
}

/// Orbit's `DatabaseServerProcess::volume`: each server keeps its data in its own volume, named after its slug. The
/// volume outlives the server, so a server made again under the same slug finds its data.
pub fn volume(s: &Settings, slug: &str) -> String {
    format!("{}-{slug}-data", s.prefix)
}

/// The folder that holds the first start's password file for the moment the container is created: on the node's
/// tmpfs, never on its disk.
pub fn first_start_dir(s: &Settings) -> String {
    format!("/run/{}/postgres", s.prefix)
}

/// The ufw rule that lets Instance containers reach PostgreSQL on the bridge's address
/// (comment `<bridge>-database`).
pub fn ufw_rule(s: &Settings, gateway: &str) -> (&'static str, Vec<String>) {
    instances::bridge_tcp_rule(&instances::bridge(s), gateway, "database", s.postgres_port)
}

pub fn install(s: &Settings) -> Vec<Step> {
    vec![
        Step::Packages(vec!["docker.io|docker-ce".into()]),
        Step::Service {
            unit: "docker.service".into(),
            restart_when: vec![],
            reload_when: vec![],
        },
        Step::BridgeFirewall(instances::BridgeFirewall {
            bridge: instances::bridge(s),
            tag: "database",
            state: instances::BridgeFirewallState::Present {
                port: s.postgres_port,
            },
        }),
    ]
}

/// The node's PostgreSQL server container and its data volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub container: String,
    pub volume: String,
    /// The node's name prefix, which the volume's labels carry.
    pub prefix: String,
    /// The server's slug, which names its volume.
    pub slug: String,
    pub image: String,
    pub port: u16,
}

pub fn server(s: &Settings, slug: &str) -> Server {
    Server {
        container: container(s),
        volume: volume(s, slug),
        prefix: s.prefix.clone(),
        slug: slug.into(),
        image: pins::POSTGRES_IMAGE.into(),
        port: s.postgres_port,
    }
}

/// The labels every data volume of this node's database role carries, so a purge removes only those volumes.
fn role_labels(prefix: &str) -> Value {
    json!({"orbit.role": "database", "orbit.prefix": prefix})
}

/// The role's labels and the server's slug.
fn volume_labels(server: &Server) -> Value {
    let mut labels = role_labels(&server.prefix);
    labels["orbit.database.server"] = json!(server.slug);
    labels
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

/// Whether `name` is a variable of the first start, as Orbit's `has_startup_env` reads it: the password, its `_FILE`
/// form, or the initdb arguments. A container that carries one is never left running.
fn startup_variable(name: &str) -> bool {
    matches!(
        name,
        "POSTGRES_PASSWORD" | "POSTGRES_PASSWORD_FILE" | "POSTGRES_INITDB_ARGS"
    )
}

/// Whether the data folder under a volume's `path` holds an initialized cluster: the image's `PGDATA`
/// (`<major>/docker`) has a non-empty `PG_VERSION` file, as Orbit's `startup_env` checks. A missing file is an empty
/// volume; anything else there, or a read that fails otherwise, is an error, never a reason to initialize again.
pub fn initialized(path: &Path) -> Result<bool, String> {
    let marker = path
        .join(pins::POSTGRES_MAJOR)
        .join("docker")
        .join("PG_VERSION");
    match std::fs::symlink_metadata(&marker) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => Ok(true),
        Ok(_) => Err(format!(
            "database.server_data_invalid: {} is not a version file",
            marker.display()
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("read {}: {e}", marker.display())),
    }
}

fn docker(f: orbit_docker::Failure) -> String {
    format!("{}: {}", f.code, f.detail)
}

/// What [`run_server`] needs of the node.
pub trait Node {
    /// The data volume and the pinned image; answers the number of changes.
    fn prepare(&self, server: &Server) -> Result<u32, String>;
    /// The names of the container's environment variables, or `None` when there is no container.
    fn env_names(&self, server: &Server) -> Result<Option<Vec<String>>, String>;
    /// Whether the data volume already holds an initialized cluster.
    fn initialized(&self, server: &Server) -> Result<bool, String>;
    /// Converges the running container on `binds`, with the first start's env file when given.
    fn run(&self, server: &Server, binds: &[Ipv4Addr], env: Option<&str>) -> Result<u32, String>;
    /// Removes the container; its volume stays.
    fn remove(&self, server: &Server) -> Result<u32, String>;
    /// Waits until PostgreSQL answers at `address`.
    fn ready(&self, address: SocketAddr) -> Result<(), String>;
}

/// The node's own Docker Engine.
pub struct Docker;

impl Node for Docker {
    fn prepare(&self, server: &Server) -> Result<u32, String> {
        let mut changes = orbit_docker::volume_ensure(&json!({
            "name": server.volume, "state": "present", "labels": volume_labels(server), "timeout_seconds": 60,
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
        Ok(changes)
    }

    fn env_names(&self, server: &Server) -> Result<Option<Vec<String>>, String> {
        orbit_docker::container_env_names(&json!({"name": server.container, "timeout_seconds": 30}))
            .map_err(docker)
    }

    fn initialized(&self, server: &Server) -> Result<bool, String> {
        let path = orbit_docker::volume_path(&json!({
            "name": server.volume, "labels": volume_labels(server), "timeout_seconds": 30,
        }))
        .map_err(docker)?;
        initialized(&path)
    }

    fn run(&self, server: &Server, binds: &[Ipv4Addr], env: Option<&str>) -> Result<u32, String> {
        orbit_docker::container_ensure(&container_order(server, binds, env)).map_err(docker)
    }

    fn remove(&self, server: &Server) -> Result<u32, String> {
        orbit_docker::container_ensure(&json!({
            "name": server.container, "state": "absent", "force": true, "timeout_seconds": 60,
        }))
        .map_err(docker)
    }

    fn ready(&self, address: SocketAddr) -> Result<(), String> {
        ready(address)
    }
}

/// Runs the server, as Orbit's `database_server.create` steps do, and answers whether anything changed:
///
/// 1. The server's data volume and the pinned image.
/// 2. Orbit's scrub: a container that still carries a first-start variable goes, whatever left it there (a failed
///    start, a failed check, an agent restart), so `docker inspect` never shows the password after this call.
/// 3. With no container and an empty volume, one first start with `first_start` (a 0600 password file that is removed
///    at once) initializes the data; `check` logs in, and the container goes again, also when the start or the check
///    failed.
/// 4. The container without the file, converged to `binds`. `set_password` then sets the admin password over the
///    socket's peer auth, so a volume that already held data (a server made again under its slug, or a retry) takes the
///    Gateway's password, and `check` logs in over TCP.
pub fn run_server(
    node: &impl Node,
    server: &Server,
    binds: &[Ipv4Addr],
    first_start: impl FnOnce() -> Result<FirstStart, String>,
    set_password: impl FnOnce() -> Result<(), String>,
    check: impl Fn() -> Result<(), String>,
) -> Result<bool, String> {
    let at = SocketAddr::from((
        *binds
            .first()
            .ok_or("the server needs an address to publish on")?,
        server.port,
    ));
    let mut changes = node.prepare(server)?;
    let present = match node.env_names(server)? {
        Some(names) if names.iter().any(|name| startup_variable(name)) => {
            changes += node.remove(server)?;
            false
        }
        found => found.is_some(),
    };
    if !present && !node.initialized(server)? {
        let file = first_start()?;
        let created = node.run(server, binds, Some(file.path()));
        drop(file);
        let first = created.and_then(|created| {
            changes += created;
            node.ready(at)?;
            check()
        });
        changes += node.remove(server)?;
        first?;
    }
    changes += node.run(server, binds, None)?;
    node.ready(at)?;
    set_password()?;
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

/// Removes the server container. With `purge`, every data volume of this node's database role goes too.
pub fn remove(container: &str, prefix: &str, purge: bool) -> Result<bool, String> {
    // Without Docker there is no server to remove.
    if !Path::new("/var/run/docker.sock").exists() {
        return Ok(false);
    }
    let mut changes = orbit_docker::container_ensure(&json!({
        "name": container, "state": "absent", "force": true, "timeout_seconds": 60,
    }))
    .map_err(docker)?;
    if purge {
        let labels = role_labels(prefix);
        let volumes = orbit_docker::volume_names(&json!({"labels": labels, "timeout_seconds": 60}))
            .map_err(docker)?;
        for name in volumes {
            changes += orbit_docker::volume_ensure(&json!({
                "name": name, "state": "absent", "labels": labels, "timeout_seconds": 60,
            }))
            .map_err(docker)?;
        }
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

/// Removes the server container and its bridge ufw rule. The data volumes stay unless `purge`, so a server made again
/// finds its data.
pub fn uninstall(s: &Settings, purge: bool) -> Vec<Step> {
    vec![
        Step::PostgresRemove {
            container: container(s),
            prefix: s.prefix.clone(),
            purge,
        },
        Step::BridgeFirewall(instances::BridgeFirewall {
            bridge: instances::bridge(s),
            tag: "database",
            state: instances::BridgeFirewallState::Absent,
        }),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn the_role_installs_docker_and_admits_the_bridge_port() {
        let s = settings("orbit-omega");
        let steps = install(&s);
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[0], Step::Packages(vec!["docker.io|docker-ce".into()]));
        assert!(matches!(&steps[1], Step::Service { unit, .. } if unit == "docker.service"));
        assert_eq!(
            steps[2],
            Step::BridgeFirewall(instances::BridgeFirewall {
                bridge: "orbitomegainst0".into(),
                tag: "database",
                state: instances::BridgeFirewallState::Present { port: 5432 },
            })
        );
        let server = server(&s, "main-pg");
        assert_eq!(server.container, "orbit-omega-postgres");
        assert!(server.image.starts_with("postgres@sha256:"));
    }

    #[test]
    fn each_server_keeps_its_data_in_its_own_volume() {
        let s = settings("orbit-omega");
        let one = server(&s, "main-pg");
        assert_eq!(one.volume, "orbit-omega-main-pg-data");
        assert_eq!(server(&s, "other").volume, "orbit-omega-other-data");
        assert_eq!(
            volume_labels(&one),
            json!({"orbit.role": "database", "orbit.prefix": "orbit-omega", "orbit.database.server": "main-pg"})
        );
    }

    #[test]
    fn a_volume_counts_as_initialized_only_with_a_pg_version_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(initialized(dir.path()), Ok(false));
        let data = dir.path().join(pins::POSTGRES_MAJOR).join("docker");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("PG_VERSION"), "").unwrap();
        assert!(initialized(dir.path()).is_err());
        std::fs::write(data.join("PG_VERSION"), "18\n").unwrap();
        assert_eq!(initialized(dir.path()), Ok(true));
    }

    /// A node whose Docker holds at most one container, as the calls leave it.
    #[derive(Default)]
    struct FakeNode {
        /// The container's environment variable names, when there is one.
        container: std::cell::RefCell<Option<Vec<String>>>,
        /// Whether the volume holds an initialized cluster; a first start that is ready initializes it.
        data: std::cell::Cell<bool>,
        /// Whether the next readiness wait fails.
        fail_ready: std::cell::Cell<bool>,
        calls: std::cell::RefCell<Vec<String>>,
    }

    impl Node for FakeNode {
        fn prepare(&self, _: &Server) -> Result<u32, String> {
            Ok(0)
        }
        fn env_names(&self, _: &Server) -> Result<Option<Vec<String>>, String> {
            Ok(self.container.borrow().clone())
        }
        fn initialized(&self, _: &Server) -> Result<bool, String> {
            Ok(self.data.get())
        }
        fn run(&self, _: &Server, _: &[Ipv4Addr], env: Option<&str>) -> Result<u32, String> {
            let names = match env {
                Some(_) => vec!["POSTGRES_PASSWORD".into(), "POSTGRES_INITDB_ARGS".into()],
                None => vec!["PATH".into()],
            };
            let mut container = self.container.borrow_mut();
            if container.as_ref() == Some(&names) {
                return Ok(0);
            }
            self.calls
                .borrow_mut()
                .push(if env.is_some() { "first start" } else { "run" }.into());
            *container = Some(names);
            Ok(1)
        }
        fn remove(&self, _: &Server) -> Result<u32, String> {
            self.calls.borrow_mut().push("remove".into());
            Ok(u32::from(self.container.borrow_mut().take().is_some()))
        }
        fn ready(&self, _: SocketAddr) -> Result<(), String> {
            if self.fail_ready.replace(false) {
                return Err("PostgreSQL did not answer".into());
            }
            if self
                .container
                .borrow()
                .as_ref()
                .is_some_and(|n| n[0] == "POSTGRES_PASSWORD")
            {
                self.data.set(true);
            }
            Ok(())
        }
    }

    impl FakeNode {
        fn create(&self) -> Result<bool, String> {
            let s = settings("orbit");
            let binds: [Ipv4Addr; 1] = ["10.0.0.7".parse().unwrap()];
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path().to_str().unwrap().to_owned();
            run_server(
                self,
                &server(&s, "pg"),
                &binds,
                || FirstStart::write(&dir, "POSTGRES_PASSWORD=pw\n"),
                || {
                    self.calls.borrow_mut().push("set password".into());
                    Ok(())
                },
                || Ok(()),
            )
        }

        fn carries_password(&self) -> bool {
            self.container
                .borrow()
                .as_ref()
                .is_some_and(|names| names.iter().any(|n| startup_variable(n)))
        }
    }

    #[test]
    fn an_empty_volume_starts_once_with_the_password_and_runs_without_it() {
        let node = FakeNode::default();
        assert!(node.create().unwrap());
        assert_eq!(
            *node.calls.borrow(),
            ["first start", "remove", "run", "set password"]
        );
        assert!(!node.carries_password());
    }

    #[test]
    fn a_volume_with_data_runs_without_the_password_and_takes_it_over_the_socket() {
        let node = FakeNode::default();
        node.data.set(true);
        assert!(node.create().unwrap());
        assert_eq!(*node.calls.borrow(), ["run", "set password"]);
        assert!(!node.carries_password());
    }

    #[test]
    fn a_failed_first_start_never_leaves_the_password_in_a_container() {
        let node = FakeNode::default();
        node.fail_ready.set(true);
        assert!(node.create().is_err());
        assert!(!node.carries_password());
    }

    #[test]
    fn a_retry_scrubs_a_container_that_still_carries_the_password() {
        // An earlier attempt stopped after creating the first-start container (an agent restart, say).
        let node = FakeNode::default();
        *node.container.borrow_mut() = Some(vec![
            "POSTGRES_PASSWORD".into(),
            "POSTGRES_INITDB_ARGS".into(),
        ]);
        node.data.set(true);
        assert!(node.create().unwrap());
        assert_eq!(*node.calls.borrow(), ["remove", "run", "set password"]);
        assert!(!node.carries_password());
    }

    #[test]
    fn a_running_server_is_kept_and_takes_the_password_again() {
        let node = FakeNode::default();
        *node.container.borrow_mut() = Some(vec!["PATH".into()]);
        node.data.set(true);
        assert!(!node.create().unwrap());
        assert_eq!(*node.calls.borrow(), ["set password"]);
    }

    #[test]
    fn the_container_publishes_on_the_binds_and_takes_the_password_only_first() {
        let s = settings("orbit");
        let binds: [Ipv4Addr; 2] = ["10.0.0.7".parse().unwrap(), "10.253.0.1".parse().unwrap()];
        let first = container_order(&server(&s, "pg"), &binds, Some("/run/orbit/postgres/f.env"));
        assert_eq!(first["env"], "/run/orbit/postgres/f.env");
        assert_eq!(
            first["ports"],
            json!([{"host_ip": "10.0.0.7", "host_port": 5432, "container_port": 5432},
                   {"host_ip": "10.253.0.1", "host_port": 5432, "container_port": 5432}])
        );
        assert!(!first.to_string().contains("127.0.0.1"));
        assert_eq!(first["restart"], "unless-stopped");
        assert_eq!(first["mounts"][0]["target"], "/var/lib/postgresql");
        assert_eq!(first["mounts"][0]["source"], "orbit-pg-data");
        assert!(
            container_order(&server(&s, "pg"), &binds, None)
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
        assert_eq!(kept.len(), 2);
        let Step::PostgresRemove { purge, .. } = &kept[0] else {
            panic!("{kept:?}")
        };
        assert!(!purge);
        assert_eq!(
            kept[1],
            Step::BridgeFirewall(instances::BridgeFirewall {
                bridge: "orbitinst0".into(),
                tag: "database",
                state: instances::BridgeFirewallState::Absent,
            })
        );
        assert!(matches!(
            &uninstall(&s, true)[0],
            Step::PostgresRemove { purge: true, .. }
        ));
    }
}
