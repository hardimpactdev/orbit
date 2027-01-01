//! database: Docker, which the node's PostgreSQL, MySQL and Valkey servers run in. As in Orbit,
//! the role installs only Docker; `database:server:create` runs each server ([`run_server`]) from
//! its pinned image digest (`postgres:18`, `mysql:8.4` or `valkey/valkey:8.1`), with its own data
//! volume `<prefix>-<slug>-data`, restart `unless-stopped`, published on the node's private
//! address and, when the node has it, the Instance bridge's address. Containers, images and
//! volumes go through `orbit-docker`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::time::{Duration, Instant};

use orbit_docker::{Failure, Mount, MountKind, Port, Restart, Spec};

use orbit_docker::reconcile::{self as docker, State};

/// PostgreSQL 18 (`postgres:18`), pinned to its multi-platform index digest.
const POSTGRES_IMAGE: &str =
    "postgres@sha256:64c8b0d31e4ab6ea665e8426ea406a94bf52de3c05b3a4a8bf713704eefa9328";
/// The major version [`POSTGRES_IMAGE`] runs.
const POSTGRES_MAJOR: &str = "18";

/// MySQL 8.4 (`mysql:8.4`), pinned to its multi-platform index digest.
const MYSQL_IMAGE: &str =
    "mysql@sha256:dda33f32f0a2dce4cdbf3ffc3ea4db2a99d8f3fa4f22ad41986995f5b9fa46e5";
/// The release tag [`MYSQL_IMAGE`] runs.
const MYSQL_TAG: &str = "8.4";

/// Valkey 8.1 (`valkey/valkey:8.1`), pinned to its multi-platform index digest.
const VALKEY_IMAGE: &str =
    "valkey/valkey@sha256:640c5e62cea04b6d6f2084232651d0cc70362d31f4f805e7be94dbed6855e8f2";
/// The release tag [`VALKEY_IMAGE`] runs.
const VALKEY_TAG: &str = "8.1";

/// PostgreSQL's. Only what it loads at its start can count its statements. A container that was made with another command keeps that
/// until a person restarts it: a converge compares the image and the labels, and restarts no server for this.
const POSTGRES_COMMAND: &[&str] = &[
    "postgres",
    "-c",
    "wal_level=logical",
    "-c",
    "shared_preload_libraries=pg_stat_statements",
];

/// Valkey's managed server command (`DatabaseServerProcess::valkeyData`).
const VALKEY_COMMAND: &[&str] = &[
    "valkey-server",
    "--appendonly",
    "yes",
    "--dir",
    "/data",
    "--aclfile",
    "/data/users.acl",
];

/// Supported database server engines, named by Orbit's `DatabaseDriver` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    Pgsql,
    Mysql,
    Redis,
}

impl Driver {
    pub fn parse(driver: &str) -> Option<Self> {
        match driver {
            "pgsql" => Some(Self::Pgsql),
            "mysql" => Some(Self::Mysql),
            "redis" => Some(Self::Redis),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pgsql => "pgsql",
            Self::Mysql => "mysql",
            Self::Redis => "redis",
        }
    }

    /// The longest database name the engine takes: PostgreSQL identifiers hold 63 bytes, MySQL
    /// schema names 64. Every database action checks names with this one rule.
    pub const fn database_name_max(self) -> usize {
        match self {
            Self::Pgsql | Self::Redis => 63,
            Self::Mysql => 64,
        }
    }

    /// The longest login name the engine takes: PostgreSQL 63 bytes, MySQL 32.
    pub const fn login_name_max(self) -> usize {
        match self {
            Self::Pgsql | Self::Redis => 63,
            Self::Mysql => 32,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Pgsql => "PostgreSQL",
            Self::Mysql => "MySQL",
            Self::Redis => "Valkey",
        }
    }

    pub const fn pinned_tag(self) -> &'static str {
        match self {
            Self::Pgsql => POSTGRES_MAJOR,
            Self::Mysql => MYSQL_TAG,
            Self::Redis => VALKEY_TAG,
        }
    }

    pub const fn image(self) -> &'static str {
        match self {
            Self::Pgsql => POSTGRES_IMAGE,
            Self::Mysql => MYSQL_IMAGE,
            Self::Redis => VALKEY_IMAGE,
        }
    }

    pub const fn container_port(self) -> u16 {
        match self {
            Self::Pgsql => 5432,
            Self::Mysql => 3306,
            Self::Redis => 6379,
        }
    }

    pub const fn mount_target(self) -> &'static str {
        match self {
            Self::Pgsql => "/var/lib/postgresql",
            Self::Mysql => "/var/lib/mysql",
            Self::Redis => "/data",
        }
    }

    pub const fn command(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Pgsql => Some(POSTGRES_COMMAND),
            Self::Mysql => None,
            Self::Redis => Some(VALKEY_COMMAND),
        }
    }

    pub const fn working_dir(self) -> Option<&'static str> {
        match self {
            Self::Pgsql | Self::Mysql => None,
            Self::Redis => Some("/data"),
        }
    }
}

/// Each server runs in its own container named after its slug so PostgreSQL, MySQL and Valkey
/// servers can share a database node.
pub fn container(prefix: &str, slug: &str) -> String {
    format!("{}-db-{slug}", prefix)
}

/// Orbit's `DatabaseServerProcess::volume`: each server keeps its data in its own volume, named
/// after its slug. The volume outlives the server, so a server made again under the same slug
/// finds its data.
pub fn volume(prefix: &str, slug: &str) -> String {
    format!("{}-{slug}-data", prefix)
}

/// The kernel setting that lets Docker publish a server on an address the node does not hold yet.
/// The file that names the servers the Hub records active on this node, one slug each: `<state>/database-servers.json`.
/// Only these servers are watched and started again; a server whose create failed, or that the Hub does not know,
/// is left as it is.
pub fn active_servers_file(state: &str) -> String {
    format!("{state}/database-servers.json")
}

/// The active servers [`active_servers_file`] names, or `None` when no converge or server create wrote it yet.
pub fn read_active(path: &str) -> Result<Option<BTreeSet<String>>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("read {path}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {path}: {e}")),
    }
}

/// Takes the lock of the active servers file `path`, which every change of the list holds.
fn lock_active(path: &str) -> Result<orbit_host::FileLock, String> {
    if let Some(folder) = Path::new(path).parent() {
        std::fs::create_dir_all(folder).map_err(|e| format!("create {}: {e}", folder.display()))?;
    }
    orbit_host::lock_exclusive(
        &orbit_host::NodeSystem::new(),
        &format!("{path}.lock"),
        orbit_host::LOCK_WAIT,
    )
    .map_err(|f| format!("{}: {}", f.code, f.detail))
}

/// Changes the active servers [`active_servers_file`] names under its own lock, so a converge and a server action do
/// not lose each other's change. A missing file starts empty. The file is replaced whole.
pub fn update_active(path: &str, change: impl FnOnce(&mut BTreeSet<String>)) -> Result<(), String> {
    let _lock = lock_active(path)?;
    let before = read_active(path)?;
    let mut active = before.clone().unwrap_or_default();
    change(&mut active);
    if before.as_ref() == Some(&active) {
        return Ok(());
    }
    let bytes = serde_json::to_vec(&active).map_err(|e| e.to_string())?;
    orbit_atomic_file::Publish::new(0o644)
        .write(std::path::Path::new(path), &bytes)
        .map_err(|e| format!("write {path}: {e}"))
}

/// What `node.converge` learns of each server the Hub records on the node: its slug and whether the Hub
/// records it `active`, `pending` (a server action runs; it records its own outcome) or anything else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    Active,
    Pending,
    Inactive,
}

impl Recorded {
    pub fn of(status: &str) -> Self {
        match status {
            "active" => Self::Active,
            // A transfer's own actions record where the server runs.
            "pending" | "transferring" => Self::Pending,
            _ => Self::Inactive,
        }
    }
}

/// Makes the active servers match the Hub's records: an active server is in, a pending one keeps what its own
/// action records, and every other server, listed or not, is out.
pub fn sync_active(path: &str, servers: &[(&str, Recorded)]) -> Result<(), String> {
    update_active(path, |active| {
        active.retain(|slug| {
            servers
                .iter()
                .any(|(s, r)| s == slug && *r == Recorded::Pending)
        });
        active.extend(
            servers
                .iter()
                .filter(|(_, r)| *r == Recorded::Active)
                .map(|(s, _)| (*s).to_owned()),
        );
    })
}

/// One server container of the role, as [`server_containers`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerContainer {
    pub id: String,
    pub name: String,
    pub running: bool,
}

/// One container as [`server_containers`] reads it: its labels and whether it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerState {
    pub id: String,
    pub labels: BTreeMap<String, String>,
    pub running: bool,
}

/// What [`server_containers`] and [`start_stopped`] need of Docker.
pub trait Containers {
    fn read(&self, name: &str) -> Result<Option<ContainerState>, String>;
    fn start(&self, id: &str) -> Result<bool, String>;
}

pub struct Docker;

impl Containers for Docker {
    fn read(&self, name: &str) -> Result<Option<ContainerState>, String> {
        if !Path::new(orbit_docker::SOCKET).exists() {
            return Ok(None);
        }
        docker::run(
            orbit_proto::database_limits::CONTAINER_COMMAND,
            async |client| client.inspect(name).await,
        )
        .map(|found| {
            found.map(|meta| ContainerState {
                id: meta.id,
                running: meta.status == "running",
                labels: meta.labels,
            })
        })
        .map_err(|error| error.to_string())
    }

    fn start(&self, id: &str) -> Result<bool, String> {
        match docker::run(
            orbit_proto::database_limits::CONTAINER_COMMAND,
            async |client| client.start(id).await,
        ) {
            Ok(started) => Ok(started),
            Err(error) if error.status == Some(404) => Ok(false),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// The container of each server in `active`, by slug: only the one named `<prefix>-db-<slug>` that carries the role's
/// labels for that slug. A stand-in a replace keeps aside has another name and is never read. A server without a
/// container is left out.
pub fn server_containers(
    docker: &impl Containers,
    prefix: &str,
    active: &BTreeSet<String>,
) -> Result<BTreeMap<String, ServerContainer>, String> {
    let mut out = BTreeMap::new();
    for slug in active {
        let name = format!("{prefix}-db-{slug}");
        let Some(container) = docker.read(&name)? else {
            continue;
        };
        let label = |key: &str| container.labels.get(key).map(String::as_str);
        if label("orbit.role") != Some("database")
            || label("orbit.prefix") != Some(prefix)
            || label("orbit.database.server") != Some(slug.as_str())
        {
            continue;
        }
        out.insert(
            slug.clone(),
            ServerContainer {
                id: container.id,
                name,
                running: container.running,
            },
        );
    }
    Ok(out)
}

/// Starts each container of a server in `active` that is down, on the binds it has, and answers whether it started
/// any. A container a concurrent destroy removed is gone, not an error.
pub fn start_stopped(
    docker: &impl Containers,
    prefix: &str,
    active: &BTreeSet<String>,
) -> Result<bool, String> {
    let mut started = false;
    for (slug, container) in server_containers(docker, prefix, active)? {
        if container.running {
            continue;
        }
        if docker
            .start(&container.id)
            .map_err(|e| format!("database server {slug}: {e}"))?
        {
            tracing::info!(%slug, "started a database server container that was down");
            started = true;
        }
    }
    Ok(started)
}

/// One database server container and its data volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Server {
    pub driver: Driver,
    pub container: String,
    pub volume: String,
    /// The node's name prefix, which the container and volume labels carry.
    pub prefix: String,
    /// The server's slug, which names its container and volume.
    pub slug: String,
    pub image: String,
    pub port: u16,
    /// Names the restart by a person that the container is made anew for. Without one, a container that has the right image and labels
    /// stays as it is.
    pub restart: Option<String>,
}

pub fn server(prefix: &str, driver: Driver, slug: &str, port: u16) -> Server {
    Server {
        driver,
        container: container(prefix, slug),
        volume: volume(prefix, slug),
        prefix: prefix.to_owned(),
        slug: slug.into(),
        image: driver.image().into(),
        port,
        restart: None,
    }
}

fn role_labels(prefix: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("orbit.role".into(), "database".into()),
        ("orbit.prefix".into(), prefix.into()),
    ])
}

fn volume_labels(server: &Server) -> BTreeMap<String, String> {
    let mut labels = role_labels(&server.prefix);
    labels.insert("orbit.database.server".into(), server.slug.clone());
    labels
}

fn container_labels(server: &Server) -> BTreeMap<String, String> {
    let mut labels = volume_labels(server);
    labels.insert(
        "orbit.database.driver".into(),
        server.driver.as_str().into(),
    );
    labels
}

fn mount(server: &Server) -> Mount {
    Mount {
        kind: MountKind::Volume,
        source: server.volume.clone(),
        target: server.driver.mount_target().into(),
        read_only: false,
    }
}

pub(crate) fn spec(server: &Server, binds: &[Ipv4Addr]) -> Spec {
    let binds: BTreeSet<_> = binds.iter().copied().collect();
    let mut labels = container_labels(server);
    let layout = binds
        .iter()
        .map(|ip| format!("{ip}:{}", server.port))
        .collect::<Vec<_>>();
    labels.insert("orbit.database.binds".into(), layout.join(","));
    if let Some(restart) = &server.restart {
        labels.insert("orbit.database.restart".into(), restart.clone());
    }
    Spec {
        image: server.image.clone(),
        command: server
            .driver
            .command()
            .map(|command| command.iter().map(ToString::to_string).collect()),
        working_dir: server.driver.working_dir().map(str::to_owned),
        mounts: vec![mount(server)],
        ports: binds
            .into_iter()
            .map(|ip| Port {
                host_ip: ip.into(),
                host_port: server.port,
                container_port: server.driver.container_port(),
            })
            .collect(),
        labels,
        restart: Restart::UnlessStopped,
        ..Default::default()
    }
}

pub struct Init<'a> {
    pub script: &'static str,
    pub secret: &'a [u8],
}

const INIT_DIR: &str = "/run/orbit-init";
const INIT_DONE: &str = "orbit-init-complete\n";

/// Initializes the volume in a one-shot container and starts the server.
pub fn run_server(
    server: &Server,
    binds: &[Ipv4Addr],
    init: Init<'_>,
    check: impl FnOnce(SocketAddr) -> Result<(), String>,
) -> Result<bool, String> {
    let address = SocketAddr::from((
        *binds.first().ok_or("database requires a bind address")?,
        server.port,
    ));
    let owner = container_labels(server);
    docker::within(Duration::from_secs(600), async |client| {
        client.ensure_image(&server.image).await
    })
    .map_err(|error| error.to_string())?;
    let (changes, held) = docker::run(Duration::from_secs(180), async |client| {
        let found = client.inspect(&server.container).await?;
        if found
            .as_ref()
            .is_some_and(|meta| !docker::owns(meta, &owner))
        {
            return Err(Failure::new("database.server_container_not_owned"));
        }
        client
            .ensure_volume(&server.volume, &volume_labels(server))
            .await?;
        if found.is_none() {
            let name = format!("{}.init", server.container);
            let mut labels = owner.clone();
            labels.insert("orbit.database.init".into(), "true".into());
            if let Some(stale) = client.inspect(&name).await? {
                if !docker::owns(&stale, &labels) {
                    return Err(Failure::new("database.server_container_not_owned"));
                }
                client.remove(&stale).await?;
            }
            client
                .initialize(
                    &name,
                    Spec {
                        image: server.image.clone(),
                        entrypoint: Some(vec!["/bin/bash".into(), "-eu".into(), "-c".into()]),
                        command: Some(vec![init.script.into()]),
                        working_dir: server.driver.working_dir().map(str::to_owned),
                        mounts: vec![mount(server)],
                        labels,
                        ..Default::default()
                    },
                    INIT_DIR,
                    init.secret,
                    INIT_DONE,
                )
                .await?;
        }
        docker::converge(
            &client,
            &server.container,
            spec(server, binds),
            State::Running,
            &owner,
        )
        .await
    })
    .map_err(|error| error.to_string())?;
    let ready = ready(server.driver, address).and_then(|()| check(address));
    if let Some(held) = held {
        docker::run(Duration::from_secs(60), async |client| {
            if ready.is_ok() {
                held.commit(&client).await
            } else {
                held.restore(&client).await
            }
        })
        .map_err(|error| error.to_string())?;
    }
    ready?;
    Ok(changes > 0)
}

/// Reports whether the managed container `container` exists in Docker.
pub fn container_exists(container: &str) -> Result<bool, String> {
    docker::run(Duration::from_secs(30), async |client| {
        Ok(client.inspect(container).await?.is_some())
    })
    .map_err(|error| error.to_string())
}

/// Removes the labelled server by immutable ID and preserves the volume.
pub fn remove(server: &Server) -> Result<bool, String> {
    let owner = container_labels(server);
    docker::run(
        orbit_proto::database_limits::CONTAINER_REMOVE,
        async |client| {
            let mut removed = false;
            for name in [
                &server.container,
                &format!("{}.init", server.container),
                &restore_container(server),
            ] {
                if let Some(found) = client.inspect(name).await? {
                    if !docker::owns(&found, &owner) {
                        return Err(Failure::new("database.server_container_not_owned"));
                    }
                    removed |= client.remove(&found).await?;
                }
            }
            Ok(removed)
        },
    )
    .map_err(|error| error.to_string())
}

/// The stand-in container a transfer import restores the data volume through, never started: `<container>.restore`.
fn restore_container(server: &Server) -> String {
    format!("{}.restore", server.container)
}

/// The directory a volume archive extracts under: the parent of the mount target, since the archive's entries are
/// named from the mount target's last component.
fn archive_parent(driver: Driver) -> &'static str {
    Path::new(driver.mount_target())
        .parent()
        .and_then(Path::to_str)
        .unwrap_or("/")
}

/// Stops the server's own container: the cold write boundary for PostgreSQL, MySQL and Valkey alike. A stopped
/// container stays stopped.
pub fn stop(server: &Server) -> Result<(), String> {
    let owner = container_labels(server);
    docker::run(
        orbit_proto::database_limits::CONTAINER_REMOVE,
        async |client| {
            let found = client
                .inspect(&server.container)
                .await?
                .ok_or(Failure::new("database.server_container_missing"))?;
            if !docker::owns(&found, &owner) {
                return Err(Failure::new("database.server_container_not_owned"));
            }
            client.stop(&found.id).await.map(drop)
        },
    )
    .map_err(|error| error.to_string())
}

/// Writes the tar archive of the stopped server's data volume into the new private file `file`. A running container
/// is refused: only a stopped one holds a consistent volume.
pub fn archive_volume(server: &Server, file: &Path) -> Result<(), String> {
    use futures::TryStreamExt as _;
    use std::io::Write as _;

    let owner = container_labels(server);
    docker::run(
        orbit_proto::database_limits::SERVER_TRANSFER,
        async |client| {
            let found = client
                .inspect(&server.container)
                .await?
                .ok_or(Failure::new("database.server_container_missing"))?;
            if !docker::owns(&found, &owner) {
                return Err(Failure::new("database.server_container_not_owned"));
            }
            if State::from_status(&found.status) == State::Running {
                return Err(Failure::new("database.server_running"));
            }
            let write = |_| Failure::new("database.server_transfer_write_failed");
            let mut out = private_file(file).map_err(write)?;
            let archive = client.archive(&found.id, server.driver.mount_target());
            futures::pin_mut!(archive);
            while let Some(chunk) = archive.try_next().await? {
                out.write_all(&chunk).map_err(write)?;
            }
            out.sync_all().map_err(write)
        },
    )
    .map_err(|error| error.to_string())
}

/// Creates `<prefix>-<slug>-data` with the server's labels and extracts the archive `file` into it through a
/// stand-in container that never starts and goes afterwards.
pub fn restore_volume(server: &Server, file: &Path) -> Result<(), String> {
    let archive = std::fs::File::open(file).map_err(|e| format!("open {}: {e}", file.display()))?;
    docker::within(Duration::from_secs(600), async |client| {
        client.ensure_image(&server.image).await
    })
    .map_err(|error| error.to_string())?;
    let mut labels = container_labels(server);
    labels.insert("orbit.database.restore".into(), "true".into());
    let name = restore_container(server);
    docker::run(
        orbit_proto::database_limits::SERVER_TRANSFER,
        async |client| {
            client
                .ensure_volume(&server.volume, &volume_labels(server))
                .await?;
            if let Some(stale) = client.inspect(&name).await? {
                if !docker::owns(&stale, &labels) {
                    return Err(Failure::new("database.server_container_not_owned"));
                }
                client.remove(&stale).await?;
            }
            let id = client
                .create(
                    &name,
                    Spec {
                        image: server.image.clone(),
                        mounts: vec![mount(server)],
                        labels: labels.clone(),
                        restart: Restart::No,
                        ..Default::default()
                    },
                )
                .await?;
            let extracted = client
                .extract(&id, archive_parent(server.driver), chunks(archive))
                .await;
            let removed = client.remove_id(&id).await;
            extracted?;
            removed.map(drop)
        },
    )
    .map_err(|error| error.to_string())
}

/// Whether the node holds any container of the server (its own, its init or restore stand-in) or its data volume.
pub fn present(server: &Server) -> Result<bool, String> {
    docker::run(
        orbit_proto::database_limits::CONTAINER_COMMAND,
        async |client| {
            for name in [
                &server.container,
                &format!("{}.init", server.container),
                &restore_container(server),
            ] {
                if client.inspect(name).await?.is_some() {
                    return Ok(true);
                }
            }
            Ok(client.volume_labels(&server.volume).await?.is_some())
        },
    )
    .map_err(|error| error.to_string())
}

/// Removes the server's containers by their inspected ids and then its data volume. Either one that does not carry
/// the server's labels is refused and stays. Answers whether anything went.
pub fn discard(server: &Server) -> Result<bool, String> {
    let mut removed = remove(server)?;
    let owner = volume_labels(server);
    removed |= docker::run(
        orbit_proto::database_limits::CONTAINER_REMOVE,
        async |client| {
            let Some(labels) = client.volume_labels(&server.volume).await? else {
                return Ok(false);
            };
            if !owner
                .iter()
                .all(|(key, value)| labels.get(key) == Some(value))
            {
                return Err(Failure::new("docker.volume_not_owned"));
            }
            client.remove_volume(&server.volume).await
        },
    )
    .map_err(|error| error.to_string())?;
    Ok(removed)
}

/// Creates `path` for this node's agent alone; an existing file is refused.
pub fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// The file's bytes in 1 MiB chunks.
fn chunks(
    file: std::fs::File,
) -> impl futures::Stream<Item = std::io::Result<Vec<u8>>> + Send + 'static {
    futures::stream::try_unfold(file, async |mut file| {
        use std::io::Read as _;
        let mut chunk = vec![0u8; 1 << 20];
        let read = file.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        chunk.truncate(read);
        Ok(Some((chunk, file)))
    })
}

/// Removes the role's labelled containers and, when requested, its volumes.
pub fn remove_all(prefix: &str, purge: bool) -> Result<bool, String> {
    if !Path::new(orbit_docker::SOCKET).exists() {
        return Ok(false);
    }
    let labels = role_labels(prefix);
    docker::run(
        orbit_proto::database_limits::CONTAINER_REMOVE,
        async |client| {
            let mut changed = false;
            for name in client.containers(&labels).await? {
                if let Some(found) = client.inspect(&name).await?
                    && docker::owns(&found, &labels)
                {
                    changed |= client.remove(&found).await?;
                }
            }
            if purge {
                for volume in client.volumes(&labels).await? {
                    changed |= client.remove_volume(&volume).await?;
                }
            }
            Ok(changed)
        },
    )
    .map_err(|error| error.to_string())
}

/// Waits until the engine itself answers its protocol at `address`. A TCP connect alone is not
/// enough because Docker's port proxy accepts before the daemon listens.
pub fn ready(driver: Driver, address: SocketAddr) -> Result<(), String> {
    let limit = orbit_proto::database_limits::SERVER_READY;
    let deadline = Instant::now() + limit;
    while !answers(driver, &address) {
        if Instant::now() >= deadline {
            return Err(format!(
                "{} did not answer at {address} within {}s",
                driver.as_str(),
                limit.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

/// A `StartupMessage` of protocol 3.0 for the user `postgres`, after its own length of 23 bytes.
const PGSQL_STARTUP: &[u8] = b"\0\0\0\x17\0\x03\0\0user\0postgres\0\0";

/// Whether `driver` answers its wire protocol at `address`.
fn answers(driver: Driver, address: &SocketAddr) -> bool {
    match driver {
        Driver::Pgsql => answers_pgsql(address),
        Driver::Mysql => answers_mysql(address),
        Driver::Redis => answers_valkey(address),
    }
}

/// PostgreSQL answers a login with `R`, its request for authentication. While it starts up it refuses with an error,
/// although it does answer an `SSLRequest` then.
fn answers_pgsql(address: &SocketAddr) -> bool {
    use std::io::{Read, Write};
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(address, Duration::from_secs(1))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut reply = [0u8; 1];
    stream.write_all(PGSQL_STARTUP).is_ok()
        && stream.read_exact(&mut reply).is_ok()
        && reply[0] == b'R'
}

/// MySQL sends an initial handshake packet immediately on connect: 3-byte length, sequence `0`,
/// protocol version `10` (`0x0a`).
fn answers_mysql(address: &SocketAddr) -> bool {
    use std::io::Read;
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(address, Duration::from_secs(1))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut header = [0u8; 5];
    if stream.read_exact(&mut header).is_err() {
        return false;
    }
    let len = u32::from(header[0]) | (u32::from(header[1]) << 8) | (u32::from(header[2]) << 16);
    len > 0 && header[3] == 0 && header[4] == 10
}

/// Valkey answers RESP `PING` with `+PONG` (open) or `-NOAUTH` (password required).
fn answers_valkey(address: &SocketAddr) -> bool {
    use std::io::{BufRead, BufReader, Write};
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(address, Duration::from_secs(1))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    if stream.write_all(b"*1\r\n$4\r\nPING\r\n").is_err() {
        return false;
    }
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).is_ok()
        && (line.starts_with("+PONG") || line.starts_with("-NOAUTH"))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn slugs(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn the_active_servers_follow_the_hubs_records() {
        let dir = std::env::temp_dir().join(format!("orbit-db-active-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("database-servers.json");
        let path = path.to_str().unwrap();
        assert_eq!(read_active(path), Ok(None));
        update_active(path, |a| {
            a.insert("new".into());
            a.insert("gone".into());
            a.insert("was-active".into());
            a.insert("moving".into());
        })
        .unwrap();
        sync_active(
            path,
            &[
                ("pg", Recorded::Active),
                ("new", Recorded::Pending),
                ("creating", Recorded::Pending),
                ("moving", Recorded::of("transferring")),
                ("was-active", Recorded::Inactive),
            ],
        )
        .unwrap();
        assert_eq!(read_active(path), Ok(Some(slugs(&["moving", "new", "pg"]))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn readiness_probes_verify_each_engines_wire_protocol() {
        use std::io::{Read, Write};

        // Silent proxy fails all three.
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = silent.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in silent.incoming().take(3) {
                drop(stream);
            }
        });
        assert!(!answers(Driver::Pgsql, &addr));
        assert!(!answers(Driver::Mysql, &addr));
        assert!(!answers(Driver::Redis, &addr));

        // PostgreSQL StartupMessage -> an error while it starts up, then a request for authentication
        let pg = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let pg_addr = pg.local_addr().unwrap();
        std::thread::spawn(move || {
            for reply in [b"E", b"R"] {
                let (mut s, _) = pg.accept().unwrap();
                let mut req = [0u8; 23];
                s.read_exact(&mut req).unwrap();
                assert_eq!(&req, PGSQL_STARTUP);
                s.write_all(reply).unwrap();
            }
        });
        assert!(!answers(Driver::Pgsql, &pg_addr));
        assert!(answers(Driver::Pgsql, &pg_addr));

        // MySQL initial handshake packet: length 12, seq 0, protocol 10
        let my = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let my_addr = my.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = my.accept().unwrap();
            s.write_all(&[12, 0, 0, 0, 10, b'8', b'.', b'4', b'.', b'0', 0])
                .unwrap();
        });
        assert!(answers(Driver::Mysql, &my_addr));

        // Valkey PING -> -NOAUTH
        let vk = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let vk_addr = vk.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = vk.accept().unwrap();
            let mut req = [0u8; 14];
            s.read_exact(&mut req).unwrap();
            assert_eq!(&req, b"*1\r\n$4\r\nPING\r\n");
            s.write_all(b"-NOAUTH Authentication required.\r\n")
                .unwrap();
        });
        assert!(answers(Driver::Redis, &vk_addr));
    }

    #[test]
    fn managed_postgres_starts_with_logical_wal_and_counts_statements() {
        let server = server("orbit-test", Driver::Pgsql, "test-db", 5432);
        let body = spec(&server, &[Ipv4Addr::LOCALHOST]);
        assert_eq!(
            body.command,
            Some(vec![
                "postgres".into(),
                "-c".into(),
                "wal_level=logical".into(),
                "-c".into(),
                "shared_preload_libraries=pg_stat_statements".into(),
            ])
        );
    }

    #[test]
    fn permanent_database_specs_have_no_bootstrap_environment() {
        for driver in [Driver::Pgsql, Driver::Mysql, Driver::Redis] {
            let server = server("orbit-test", driver, "test-db", 12345);
            let body = spec(&server, &[Ipv4Addr::LOCALHOST]);
            assert!(body.environment.is_empty());
            assert!(body.entrypoint.is_none());
            assert_eq!(body.restart, Restart::UnlessStopped);
            assert_eq!(body.mounts[0].target, driver.mount_target());
            assert!(body.labels.contains_key("orbit.database.binds"));
        }
    }
}
