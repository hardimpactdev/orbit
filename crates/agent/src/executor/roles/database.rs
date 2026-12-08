//! database: Docker, which the node's PostgreSQL, MySQL and Valkey servers run in. As in Orbit,
//! the role installs only Docker; `database:server:create` runs each server ([`run_server`]) from
//! its pinned image digest (`postgres:18`, `mysql:8.4` or `valkey/valkey:8.1`), with its own data
//! volume `<prefix>-<slug>-data`, restart `unless-stopped`, published on the node's private
//! address and, when the node has it, the Instance bridge's address. Containers, images and
//! volumes go through `orbit-docker`.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Owned, Settings, Step, instances, pins};

/// Orbit's `DatabaseServerProcess::POSTGRES_INITDB_ARGS`.
const INITDB_ARGS: &str = "--auth-local=peer --auth-host=scram-sha-256";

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
            Self::Pgsql => pins::POSTGRES_MAJOR,
            Self::Mysql => pins::MYSQL_TAG,
            Self::Redis => pins::VALKEY_TAG,
        }
    }

    pub const fn image(self) -> &'static str {
        match self {
            Self::Pgsql => pins::POSTGRES_IMAGE,
            Self::Mysql => pins::MYSQL_IMAGE,
            Self::Redis => pins::VALKEY_IMAGE,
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
            Self::Pgsql | Self::Mysql => None,
            Self::Redis => Some(VALKEY_COMMAND),
        }
    }

    pub const fn working_dir(self) -> Option<&'static str> {
        match self {
            Self::Pgsql | Self::Mysql => None,
            Self::Redis => Some("/data"),
        }
    }

    /// Whether this engine initializes an empty data volume via a one-shot startup env file.
    pub const fn uses_first_start_env(self) -> bool {
        matches!(self, Self::Pgsql | Self::Mysql)
    }

    /// Whether `name` is a first-start variable for this engine, as Orbit's `has_startup_env`
    /// reads it. A container carrying one is never left running.
    pub fn startup_variable(self, name: &str) -> bool {
        match self {
            Self::Pgsql => matches!(
                name,
                "POSTGRES_PASSWORD" | "POSTGRES_PASSWORD_FILE" | "POSTGRES_INITDB_ARGS"
            ),
            Self::Mysql => matches!(name, "MYSQL_ROOT_PASSWORD" | "MYSQL_ROOT_PASSWORD_FILE"),
            Self::Redis => false,
        }
    }

    /// First-start environment file contents for SQL engines; `None` for Valkey.
    pub fn first_start_env(self, password: &str) -> Option<String> {
        match self {
            Self::Pgsql => Some(format!(
                "POSTGRES_PASSWORD={password}\nPOSTGRES_INITDB_ARGS={INITDB_ARGS}\n"
            )),
            Self::Mysql => Some(format!("MYSQL_ROOT_PASSWORD={password}\n")),
            Self::Redis => None,
        }
    }

    /// Whether the data folder under a volume's `path` holds an initialized database cluster, as
    /// Orbit's `configured/database.rs::startup_env` checks.
    pub fn initialized(self, path: &Path) -> Result<bool, String> {
        match self {
            Self::Pgsql => {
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
            Self::Mysql => {
                let marker = path.join("mysql");
                match std::fs::symlink_metadata(&marker) {
                    Ok(meta) if meta.is_dir() => Ok(true),
                    Ok(_) => Err(format!(
                        "database.server_data_invalid: {} is not a MySQL system directory",
                        marker.display()
                    )),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(e) => Err(format!("read {}: {e}", marker.display())),
                }
            }
            Self::Redis => Ok(true),
        }
    }
}

/// Each server runs in its own container named after its slug so PostgreSQL, MySQL and Valkey
/// servers can share a database node.
pub fn container(s: &Settings, slug: &str) -> String {
    format!("{}-db-{slug}", s.prefix)
}

/// Pre-multi-engine PostgreSQL container name (`<prefix>-postgres`), before per-slug containers
/// (`<prefix>-db-<slug>`). Used only to adopt/rename or remove an existing container cleanly.
pub fn legacy_postgres_container(prefix: &str) -> String {
    format!("{prefix}-postgres")
}

/// Whether `meta` (inspected from `<prefix>-postgres`) belongs to the PostgreSQL server `slug`
/// under `prefix` (by its dedicated `<prefix>-<slug>-data` volume mount or matching labels).
pub fn legacy_postgres_belongs_to(
    meta: &orbit_docker::ContainerMeta,
    prefix: &str,
    slug: &str,
) -> bool {
    if meta
        .labels
        .get("orbit.role")
        .is_some_and(|v| v != "database")
        || meta.labels.get("orbit.prefix").is_some_and(|v| v != prefix)
        || meta
            .labels
            .get("orbit.database.server")
            .is_some_and(|v| v != slug)
        || meta
            .labels
            .get("orbit.database.driver")
            .is_some_and(|v| v != "pgsql")
    {
        return false;
    }
    let expected_volume = format!("{prefix}-{slug}-data");
    let mounts_server_volume = meta
        .volume_mounts
        .iter()
        .any(|(src, target)| src == &expected_volume && target == Driver::Pgsql.mount_target());
    let labelled_for_server = meta.labels.get("orbit.role").map(String::as_str) == Some("database")
        && meta.labels.get("orbit.prefix").map(String::as_str) == Some(prefix)
        && meta.labels.get("orbit.database.server").map(String::as_str) == Some(slug);
    mounts_server_volume || labelled_for_server
}

/// Whether `meta` (inspected from `<prefix>-postgres`) belongs to any PostgreSQL server owned by
/// this node's `prefix` (for `role.remove("database")`).
pub fn legacy_postgres_belongs_to_prefix(meta: &orbit_docker::ContainerMeta, prefix: &str) -> bool {
    if meta
        .labels
        .get("orbit.role")
        .is_some_and(|v| v != "database")
        || meta.labels.get("orbit.prefix").is_some_and(|v| v != prefix)
        || meta
            .labels
            .get("orbit.database.driver")
            .is_some_and(|v| v != "pgsql")
    {
        return false;
    }
    let prefix_dash = format!("{prefix}-");
    let legacy_vol = format!("{prefix}-postgres");
    let mounts_owned_volume = meta.volume_mounts.iter().any(|(src, target)| {
        target == Driver::Pgsql.mount_target()
            && ((src.starts_with(&prefix_dash) && src.ends_with("-data")) || src == &legacy_vol)
    });
    let labelled = meta.labels.get("orbit.role").map(String::as_str) == Some("database")
        && meta.labels.get("orbit.prefix").map(String::as_str) == Some(prefix);
    mounts_owned_volume || labelled
}

/// Orbit's `DatabaseServerProcess::volume`: each server keeps its data in its own volume, named
/// after its slug. The volume outlives the server, so a server made again under the same slug
/// finds its data.
pub fn volume(s: &Settings, slug: &str) -> String {
    format!("{}-{slug}-data", s.prefix)
}

/// The folder that holds a SQL server's first-start password file for the moment the container is
/// created: on the node's tmpfs, never on its disk.
pub fn first_start_dir(s: &Settings) -> String {
    format!("/run/{}/database", s.prefix)
}

/// Legacy driver-only ufw comment tags before per-server rules (`database-server-<slug>`).
pub const LEGACY_UFW_TAGS: &[&str] = &["database", "database-mysql", "database-valkey"];

/// Prefix for per-server database ufw rule tags (`<bridge>-database-server-<slug>`).
pub const SERVER_UFW_TAG_PREFIX: &str = "database-server-";

/// Legacy driver-only ufw comment tag for `driver`.
pub const fn legacy_ufw_tag(driver: Driver) -> &'static str {
    match driver {
        Driver::Pgsql => "database",
        Driver::Mysql => "database-mysql",
        Driver::Redis => "database-valkey",
    }
}

/// Per-server ufw tag (`database-server-<slug>`), never colliding with legacy driver-only tags.
pub fn ufw_tag_for(slug: &str) -> String {
    format!("{SERVER_UFW_TAG_PREFIX}{slug}")
}

/// The ufw rule that lets Instance containers reach one database server on the bridge's address
/// (comment `<bridge>-database-server-<slug>`).
pub fn ufw_rule_for(s: &Settings, gateway: &str, slug: &str, port: u16) -> (String, Vec<String>) {
    instances::bridge_tcp_rule_owned(&instances::bridge(s), gateway, ufw_tag_for(slug), port)
}

/// Admits the per-server ufw bridge rule for `slug` on `port`, and migrates away a legacy
/// driver-only rule for `driver` when it targets that same port.
pub fn admit_server_ufw(
    s: &Settings,
    gateway: &str,
    slug: &str,
    driver: Driver,
    port: u16,
    ufw: &str,
) -> Result<bool, String> {
    let bridge = instances::bridge(s);
    let mut changed = instances::admit(&bridge, vec![ufw_rule_for(s, gateway, slug, port)], ufw)?;
    if instances::revoke_if_port_matches(&bridge, legacy_ufw_tag(driver), port, ufw)? {
        changed = true;
    }
    Ok(changed)
}

/// Removes the per-server ufw bridge rule for `slug` (`<bridge>-database-server-<slug>`).
pub fn revoke_server_ufw(s: &Settings, slug: &str, ufw: &str) -> Result<bool, String> {
    instances::revoke(&instances::bridge(s), &ufw_tag_for(slug), ufw)
}

/// Converges the per-server ufw bridge rules to the Gateway's records, then migrates away the old driver-only rules
/// (`database`, `database-mysql`, `database-valkey`). `servers` is every server the Gateway records on the node, with
/// its port and status, as the converge read them at its start; `active` is the node's active servers file
/// ([`active_servers_file`]).
///
/// A server in the snapshot that the active list names gets its rule: only a server that runs and answers is
/// reachable from Instances. The rule of a server stays when the active list names it now, when the snapshot records
/// it pending, or when its create runs ([`begin_create`]): a create that finished or started during a long converge
/// is not in the snapshot, and its create admits its own rule. Every other per-server rule goes: a server whose create
/// failed (its port may belong to another host service) and a server the Gateway does not record.
///
/// The active list and the running creates are read, and the rules revoked, under the active list's lock, which a
/// create takes once it holds its own lock and a create and a destroy take to record their outcome. So a create
/// either shows as running or admits its rule after the revoke.
pub fn converge_servers_ufw(
    s: &Settings,
    gateway: &str,
    servers: &[(&str, u16, Recorded)],
    active: &str,
    ufw: &str,
) -> Result<bool, String> {
    let _lock = lock_active(active)?;
    let live = read_active(active)?.unwrap_or_default();
    let creating = creating(active)?;
    let bridge = instances::bridge(s);
    let rules: Vec<(String, Vec<String>)> = servers
        .iter()
        .filter(|(slug, _, _)| live.contains(*slug))
        .map(|&(slug, port, _)| ufw_rule_for(s, gateway, slug, port))
        .collect();
    let keep: BTreeSet<&str> = live
        .iter()
        .chain(&creating)
        .map(String::as_str)
        .chain(
            servers
                .iter()
                .filter(|(_, _, recorded)| *recorded == Recorded::Pending)
                .map(|(slug, _, _)| *slug),
        )
        .collect();
    let mut changed = instances::revoke_prefix_except(&bridge, SERVER_UFW_TAG_PREFIX, &keep, ufw)?;
    if !rules.is_empty() && instances::admit(&bridge, rules, ufw)? {
        changed = true;
    }
    for &legacy in LEGACY_UFW_TAGS {
        if instances::revoke(&bridge, legacy, ufw)? {
            changed = true;
        }
    }
    Ok(changed)
}

/// The active servers among `active` whose bridge rule ufw lacks, on a node whose Instance bridge exists and whose ufw
/// is active; [`converge_servers_ufw`] adds them again. Empty where no rule is needed.
pub fn servers_without_bridge_rule(
    prefix: &str,
    active: &BTreeSet<String>,
    ufw: &str,
) -> Result<BTreeSet<String>, String> {
    let bridge = instances::bridge_for_prefix(prefix);
    if active.is_empty() || super::access::bridge_gateway_for(&bridge)?.is_none() {
        return Ok(BTreeSet::new());
    }
    missing_bridge_rules(&bridge, active, ufw)
}

/// The servers among `active` whose rule `<bridge>-database-server-<slug>` ufw lacks; empty when ufw is absent or
/// inactive, as [`instances::admit`] then adds none.
fn missing_bridge_rules(
    bridge: &str,
    active: &BTreeSet<String>,
    ufw: &str,
) -> Result<BTreeSet<String>, String> {
    let Some(comments) = instances::active_comments(ufw)? else {
        return Ok(BTreeSet::new());
    };
    Ok(active
        .iter()
        .filter(|slug| !comments.contains(&format!("{bridge}-{}", ufw_tag_for(slug))))
        .cloned()
        .collect())
}

/// The kernel setting that lets Docker publish a server on an address the node does not hold yet.
const NONLOCAL_BIND: &str = "net.ipv4.ip_nonlocal_bind";

/// The sysctl file that keeps [`NONLOCAL_BIND`] on across a reboot: `/etc/sysctl.d/60-<prefix>-nonlocal-bind.conf`.
pub fn nonlocal_bind_file(s: &Settings) -> String {
    format!("/etc/sysctl.d/60-{}-nonlocal-bind.conf", s.prefix)
}

/// The role's Docker drop-in: `/etc/systemd/system/docker.service.d/<prefix>-database.conf`.
pub fn docker_dropin(s: &Settings) -> String {
    format!(
        "/etc/systemd/system/docker.service.d/{}-database.conf",
        s.prefix
    )
}

/// Docker starts at boot after Incus has brought up the Instance bridge its servers publish on. Incus is
/// socket-activated, so `After=` alone orders nothing: `Wants=` puts it in the boot. On a node without Incus both lines
/// name a unit that does not exist, and systemd ignores them.
const DOCKER_DROPIN: &str = "# Managed by Orbit. The database role writes this file.\n\
[Unit]\n\
# Database servers publish on the Instance bridge's address, which Incus brings up.\n\
Wants=incus.service\n\
After=incus.service\n";

/// Docker, a kernel setting and a drop-in so the servers come back after a reboot, and every server container
/// running. Docker restores each container at boot (restart `unless-stopped`) and does not retry a failed bind, so:
///
/// - `net.ipv4.ip_nonlocal_bind = 1` lets a server bind the Instance bridge's address before Incus brings it up, as
///   Orbit's node kernel policy sets it on every node;
/// - the drop-in starts Docker after Incus where the node has it;
/// - the last step starts a server container that is down anyway, and the drift check names each one.
pub fn install(s: &Settings) -> Vec<Step> {
    vec![
        Step::Sysctl {
            owned: Owned::root(nonlocal_bind_file(s), 0o644),
            key: NONLOCAL_BIND.into(),
            value: "1".into(),
        },
        Step::Packages(vec!["docker.io|docker-ce".into()]),
        Step::DropIn {
            owned: Owned::root(docker_dropin(s), 0o644),
            content: DOCKER_DROPIN.into(),
        },
        Step::Service {
            unit: "docker.service".into(),
            restart_when: vec![],
            reload_when: vec![],
        },
        Step::DatabaseServersRunning {
            prefix: s.prefix.clone(),
            active: active_servers_file(s),
        },
    ]
}

/// The file that names the servers the Gateway records active on this node, one slug each: `<state>/database-servers.json`.
/// Only these servers are watched and started again; a server whose create failed, or that the Gateway does not know,
/// is left as it is.
pub fn active_servers_file(s: &Settings) -> String {
    format!("{}/database-servers.json", s.state)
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

/// Takes the lock of the active servers file `path`, which every change of the list and [`converge_servers_ufw`] hold.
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
    let staged = format!("{path}.new");
    let bytes = serde_json::to_vec(&active).map_err(|e| e.to_string())?;
    std::fs::write(&staged, bytes).map_err(|e| format!("write {staged}: {e}"))?;
    std::fs::rename(&staged, path).map_err(|e| format!("rename {staged}: {e}"))
}

/// The folder of the locks that running server creates hold, next to the active servers file `path`.
fn creates_dir(path: &str) -> String {
    format!("{path}.creating")
}

/// Marks a `database_server.create` of `slug` as running until the returned lock drops, so [`converge_servers_ufw`]
/// keeps the bridge rule the create admits. The lock is a `flock`, so a create that dies leaves no mark.
///
/// The create takes its own lock first and then passes through the active list's lock: a converge that holds the
/// active list's lock either sees the create's lock, or the create admits its rule only after the converge revoked.
pub fn begin_create(path: &str, slug: &str) -> Result<orbit_host::FileLock, String> {
    let dir = creates_dir(path);
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {dir}: {e}"))?;
    let lock = orbit_host::lock_exclusive(
        &orbit_host::NodeSystem::new(),
        &format!("{dir}/{slug}.lock"),
        orbit_host::LOCK_WAIT,
    )
    .map_err(|f| format!("{}: {}", f.code, f.detail))?;
    drop(lock_active(path)?);
    Ok(lock)
}

/// The servers whose create runs ([`begin_create`]): each lock in [`creates_dir`] that another holder keeps.
fn creating(path: &str) -> Result<BTreeSet<String>, String> {
    let dir = creates_dir(path);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(e) => return Err(format!("read {dir}: {e}")),
    };
    let mut running = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("read {dir}: {e}"))?;
        let name = entry.file_name();
        let Some(slug) = name.to_str().and_then(|n| n.strip_suffix(".lock")) else {
            continue;
        };
        let lock = format!("{dir}/{slug}.lock");
        match orbit_host::lock_exclusive(&orbit_host::NodeSystem::new(), &lock, Duration::ZERO) {
            Ok(_free) => {}
            Err(f) if f.code == "host.lock_busy" => {
                running.insert(slug.to_owned());
            }
            Err(f) => return Err(format!("{}: {}", f.code, f.detail)),
        }
    }
    Ok(running)
}

/// What `node.converge` learns of each server the Gateway records on the node: its slug and whether the Gateway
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
            "pending" => Self::Pending,
            _ => Self::Inactive,
        }
    }
}

/// Makes the active servers match the Gateway's records: an active server is in, a pending one keeps what its own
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
    pub name: String,
    pub running: bool,
}

/// One container as [`server_containers`] reads it: its labels and whether it runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContainerState {
    pub labels: BTreeMap<String, String>,
    pub running: bool,
}

/// What [`server_containers`] and [`start_stopped`] need of Docker.
pub trait Containers {
    /// The container named `name`, or `None` when there is none (or no Docker).
    fn read(&self, name: &str) -> Result<Option<ContainerState>, String>;
    /// Whether the container `name` still carries a first-start variable of `driver`.
    fn in_first_start(&self, name: &str, driver: Driver) -> Result<bool, String>;
    /// Starts the container `name` again; `false` when it is gone.
    fn restart(&self, name: &str) -> Result<bool, String>;
}

impl Containers for Docker {
    fn read(&self, name: &str) -> Result<Option<ContainerState>, String> {
        if !Path::new("/var/run/docker.sock").exists() {
            return Ok(None);
        }
        let read = orbit_docker::container_read(&json!({
            "name": name,
            "labels": ["orbit.role", "orbit.prefix", "orbit.database.server", "orbit.database.driver"],
            "timeout_seconds": 30,
        }));
        match read {
            Ok(c) => Ok(Some(ContainerState {
                running: c.status == "running",
                labels: c.labels.unwrap_or_default(),
            })),
            Err(f) if f.code == "docker.container_missing" => Ok(None),
            Err(f) => Err(docker(f)),
        }
    }

    fn in_first_start(&self, name: &str, driver: Driver) -> Result<bool, String> {
        let names =
            orbit_docker::container_env_names(&json!({"name": name, "timeout_seconds": 30}))
                .map_err(docker)?;
        Ok(names.is_some_and(|names| names.iter().any(|n| driver.startup_variable(n))))
    }

    fn restart(&self, name: &str) -> Result<bool, String> {
        match orbit_docker::container_restart(&json!({
            "name": name,
            "timeout_seconds": orbit_proto::database_limits::CONTAINER_COMMAND.as_secs(),
        })) {
            Ok(_) => Ok(true),
            Err(f) if f.code == "docker.container_missing" => Ok(false),
            Err(f) => Err(docker(f)),
        }
    }
}

/// The container of each server in `active`, by slug: only the one named `<prefix>-db-<slug>` that carries the role's
/// labels for that slug. A stand-in a replace keeps aside has another name and is never read. A server without a
/// container, or whose stopped container still carries a first-start variable (`database_server.create` owns it until
/// it scrubs it), is left out.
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
        if !container.running
            && let Some(driver) = label("orbit.database.driver").and_then(Driver::parse)
            && docker.in_first_start(&name, driver)?
        {
            continue;
        }
        out.insert(
            slug.clone(),
            ServerContainer {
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
            .restart(&container.name)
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
}

pub fn server(s: &Settings, driver: Driver, slug: &str, port: u16) -> Server {
    Server {
        driver,
        container: container(s, slug),
        volume: volume(s, slug),
        prefix: s.prefix.clone(),
        slug: slug.into(),
        image: driver.image().into(),
        port,
    }
}

/// The labels every container and data volume of this node's database role carries, so role
/// removal cleans up only those resources.
fn role_labels(prefix: &str) -> Value {
    json!({"orbit.role": "database", "orbit.prefix": prefix})
}

/// The role's labels and the server's slug (carried on the server's volume).
pub fn volume_labels(server: &Server) -> Value {
    let mut labels = role_labels(&server.prefix);
    labels["orbit.database.server"] = json!(server.slug);
    labels
}

/// Whether the container carries every label [`container_labels`] writes for the server `slug` of `driver` under
/// `prefix`: only then may `database_server.destroy` remove it.
pub fn server_container_owned(
    meta: &orbit_docker::ContainerMeta,
    prefix: &str,
    driver: Driver,
    slug: &str,
) -> bool {
    let label = |name: &str| meta.labels.get(name).map(String::as_str);
    label("orbit.role") == Some("database")
        && label("orbit.prefix") == Some(prefix)
        && label("orbit.database.server") == Some(slug)
        && label("orbit.database.driver") == Some(driver.as_str())
}

/// The container's labels: role, prefix, server slug and engine driver.
fn container_labels(server: &Server) -> Value {
    let mut labels = volume_labels(server);
    labels["orbit.database.driver"] = json!(server.driver.as_str());
    labels
}

/// The container order: pinned image, data volume, published ports on `binds`, labels, restart
/// policy, and optional command/working_dir/first-start env file.
pub fn container_order(server: &Server, binds: &[Ipv4Addr], env: Option<&str>) -> Value {
    let container_port = server.driver.container_port();
    let ports: Vec<Value> = binds
        .iter()
        .map(|ip| {
            json!({
                "host_ip": ip.to_string(),
                "host_port": server.port,
                "container_port": container_port,
            })
        })
        .collect();
    let mut order = json!({
        "name": server.container,
        "state": "running",
        "image": server.image,
        "create": true,
        "mounts": [{"type": "volume", "source": server.volume, "target": server.driver.mount_target()}],
        "ports": ports,
        "labels": container_labels(server),
        "restart": "unless-stopped",
        "timeout_seconds": 300,
    });
    if let Some(command) = server.driver.command() {
        order["command"] = json!(command);
    }
    if let Some(working_dir) = server.driver.working_dir() {
        order["working_dir"] = json!(working_dir);
    }
    if let Some(env) = env {
        order["env"] = json!(env);
    }
    order
}

/// Resolves the host mountpoint path of a server's owned Docker volume.
pub fn volume_path(server: &Server) -> Result<PathBuf, String> {
    orbit_docker::volume_path(&json!({
        "name": server.volume,
        "labels": volume_labels(server),
        "timeout_seconds": 30,
    }))
    .map_err(docker)
}

/// Restarts a server's container through `orbit-docker`.
pub fn restart(server: &Server) -> Result<String, String> {
    orbit_docker::container_restart(&json!({
        "name": server.container,
        "timeout_seconds": orbit_proto::database_limits::CONTAINER_COMMAND.as_secs(),
    }))
    .map_err(docker)
}

fn docker(f: orbit_docker::Failure) -> String {
    format!("{}: {}", f.code, f.detail)
}

/// What [`run_server`] needs of the node.
pub trait Node {
    /// The data volume and the pinned image; answers the number of changes.
    fn prepare(&self, server: &Server) -> Result<u32, String>;
    /// Adopts a legacy `<prefix>-postgres` container belonging to `server` onto `server.container`
    /// (renaming it in place when `server.container` is absent, or removing the duplicate legacy
    /// container when `server.container` already exists).
    fn adopt_legacy_postgres(&self, server: &Server) -> Result<u32, String>;
    /// The names of the container's environment variables, or `None` when there is no container.
    fn env_names(&self, server: &Server) -> Result<Option<Vec<String>>, String>;
    /// Whether the data volume already holds an initialized cluster.
    fn initialized(&self, server: &Server) -> Result<bool, String>;
    /// Converges the running container on `binds`, with the first start's env file when given.
    fn run(&self, server: &Server, binds: &[Ipv4Addr], env: Option<&str>) -> Result<u32, String>;
    /// Removes the container; its volume stays.
    fn remove(&self, server: &Server) -> Result<u32, String>;
    /// Waits until the engine answers its protocol at `address`.
    fn ready(&self, driver: Driver, address: SocketAddr) -> Result<(), String>;
}

/// Adopts a pre-rename `<prefix>-postgres` container belonging to PostgreSQL server `slug` onto
/// `<prefix>-db-<slug>` (used by both `database_server.create` and `node.converge`).
pub fn adopt_legacy_postgres_server(prefix: &str, slug: &str) -> Result<u32, String> {
    if !Path::new("/var/run/docker.sock").exists() {
        return Ok(0);
    }
    let legacy = legacy_postgres_container(prefix);
    let current = format!("{prefix}-db-{slug}");
    let Some(meta) = orbit_docker::container_meta(&json!({
        "name": legacy,
        "timeout_seconds": 30,
    }))
    .map_err(docker)?
    else {
        return Ok(0);
    };
    if !legacy_postgres_belongs_to(&meta, prefix, slug) {
        return Ok(0);
    }
    let current_exists = orbit_docker::container_meta(&json!({
        "name": current,
        "timeout_seconds": 30,
    }))
    .map_err(docker)?
    .is_some();
    if current_exists {
        orbit_docker::container_ensure(&json!({
            "name": legacy,
            "state": "absent",
            "force": true,
            "timeout_seconds": 60,
        }))
        .map_err(docker)
    } else {
        let renamed = orbit_docker::container_rename(&json!({
            "name": legacy,
            "new_name": current,
            "timeout_seconds": 30,
        }))
        .map_err(docker)?;
        Ok(u32::from(renamed))
    }
}

/// The node's own Docker Engine.
pub struct Docker;

impl Node for Docker {
    fn prepare(&self, server: &Server) -> Result<u32, String> {
        let mut changes = orbit_docker::volume_ensure(&json!({
            "name": server.volume,
            "state": "present",
            "labels": volume_labels(server),
            "timeout_seconds": 60,
        }))
        .map_err(docker)?;
        let (name, digest) = server
            .image
            .rsplit_once('@')
            .ok_or("the database image is not pinned")?;
        changes += orbit_docker::image_ensure(&json!({
            "name": name,
            "digest": digest,
            "state": "present",
            "timeout_seconds": 600,
        }))
        .map_err(docker)?;
        Ok(changes)
    }

    fn adopt_legacy_postgres(&self, server: &Server) -> Result<u32, String> {
        if server.driver != Driver::Pgsql {
            return Ok(0);
        }
        adopt_legacy_postgres_server(&server.prefix, &server.slug)
    }

    fn env_names(&self, server: &Server) -> Result<Option<Vec<String>>, String> {
        orbit_docker::container_env_names(&json!({"name": server.container, "timeout_seconds": 30}))
            .map_err(docker)
    }

    fn initialized(&self, server: &Server) -> Result<bool, String> {
        let path = volume_path(server)?;
        server.driver.initialized(&path)
    }

    fn run(&self, server: &Server, binds: &[Ipv4Addr], env: Option<&str>) -> Result<u32, String> {
        orbit_docker::container_ensure(&container_order(server, binds, env)).map_err(docker)
    }

    fn remove(&self, server: &Server) -> Result<u32, String> {
        orbit_docker::container_ensure(&json!({
            "name": server.container,
            "state": "absent",
            "force": true,
            "timeout_seconds": 60,
        }))
        .map_err(docker)
    }

    fn ready(&self, driver: Driver, address: SocketAddr) -> Result<(), String> {
        ready(driver, address)
    }
}

/// Runs a SQL server (`pgsql` or `mysql`), as Orbit's `database_server.create` steps do, and
/// answers whether anything changed:
///
/// 1. Ensures the server's data volume and pinned image.
/// 2. Scrubs any container that still carries a first-start variable (`POSTGRES_PASSWORD`,
///    `POSTGRES_INITDB_ARGS`, `MYSQL_ROOT_PASSWORD`), so `docker inspect` never shows the password
///    after this call.
/// 3. With no container and an empty volume, runs one first start with `first_start` (a 0600
///    password file removed immediately), waits for readiness, runs `check`, and removes that
///    container (even on failure).
/// 4. Starts the container without the password file, waits for readiness, runs `after_start`
///    (PostgreSQL resets the admin password over peer auth), and runs `check`.
pub fn run_server(
    node: &impl Node,
    server: &Server,
    binds: &[Ipv4Addr],
    first_start: impl FnOnce() -> Result<FirstStart, String>,
    after_start: impl FnOnce() -> Result<(), String>,
    check: impl Fn() -> Result<(), String>,
) -> Result<bool, String> {
    let at = SocketAddr::from((
        *binds
            .first()
            .ok_or("the server needs an address to publish on")?,
        server.port,
    ));
    let mut changes = node.prepare(server)?;
    changes += node.adopt_legacy_postgres(server)?;
    let present = match node.env_names(server)? {
        Some(names)
            if names
                .iter()
                .any(|name| server.driver.startup_variable(name)) =>
        {
            changes += node.remove(server)?;
            false
        }
        found => found.is_some(),
    };
    if server.driver.uses_first_start_env() && !present && !node.initialized(server)? {
        let file = first_start()?;
        let created = node.run(server, binds, Some(file.path()));
        drop(file);
        let first = created.and_then(|created| {
            changes += created;
            node.ready(server.driver, at)?;
            check()
        });
        changes += node.remove(server)?;
        first?;
    }
    changes += node.run(server, binds, None)?;
    node.ready(server.driver, at)?;
    after_start()?;
    check()?;
    Ok(changes > 0)
}

/// Runs a Valkey server (`redis`): prepares its volume and image, invokes `before_start` (writes
/// `/data/users.acl` when the container is not yet running), converges the container without any
/// environment secrets, waits for Valkey readiness, runs `after_start` (reconciles live ACL and
/// reloads or restarts if needed), and verifies with `check`.
pub fn run_valkey_server(
    node: &impl Node,
    server: &Server,
    binds: &[Ipv4Addr],
    before_start: impl FnOnce(bool) -> Result<(), String>,
    after_start: impl FnOnce() -> Result<(), String>,
    check: impl FnOnce() -> Result<(), String>,
) -> Result<bool, String> {
    let at = SocketAddr::from((
        *binds
            .first()
            .ok_or("the server needs an address to publish on")?,
        server.port,
    ));
    let mut changes = node.prepare(server)?;
    let present = node.env_names(server)?.is_some();
    before_start(present)?;
    changes += node.run(server, binds, None)?;
    node.ready(Driver::Redis, at)?;
    after_start()?;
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

/// Removes every database server container owned by this node's database role and every
/// per-server bridge ufw rule. With `purge`, removes every data volume labelled with the role
/// and prefix too.
pub fn remove_all(prefix: &str, purge: bool) -> Result<bool, String> {
    let mut ufw_changed = instances::revoke_prefix(
        &instances::bridge_for_prefix(prefix),
        SERVER_UFW_TAG_PREFIX,
        "ufw",
    )?;
    // Without Docker there is no server to remove.
    if !Path::new("/var/run/docker.sock").exists() {
        return Ok(ufw_changed);
    }
    let labels = role_labels(prefix);
    let mut changes = 0_u32;
    let containers =
        orbit_docker::container_names(&json!({"labels": labels, "timeout_seconds": 60}))
            .map_err(docker)?;
    for name in containers {
        changes += orbit_docker::container_ensure(&json!({
            "name": name,
            "state": "absent",
            "force": true,
            "timeout_seconds": 60,
        }))
        .map_err(docker)?;
    }
    let legacy = legacy_postgres_container(prefix);
    if let Some(meta) = orbit_docker::container_meta(&json!({
        "name": legacy,
        "timeout_seconds": 30,
    }))
    .map_err(docker)?
        && legacy_postgres_belongs_to_prefix(&meta, prefix)
    {
        changes += orbit_docker::container_ensure(&json!({
            "name": legacy,
            "state": "absent",
            "force": true,
            "timeout_seconds": 60,
        }))
        .map_err(docker)?;
    }
    if purge {
        let volumes = orbit_docker::volume_names(&json!({"labels": labels, "timeout_seconds": 60}))
            .map_err(docker)?;
        for name in volumes {
            changes += orbit_docker::volume_ensure(&json!({
                "name": name,
                "state": "absent",
                "labels": labels,
                "timeout_seconds": 60,
            }))
            .map_err(docker)?;
        }
    }
    if changes > 0 {
        ufw_changed = true;
    }
    Ok(ufw_changed)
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

/// Whether `driver` answers its wire protocol at `address`.
fn answers(driver: Driver, address: &SocketAddr) -> bool {
    match driver {
        Driver::Pgsql => answers_pgsql(address),
        Driver::Mysql => answers_mysql(address),
        Driver::Redis => answers_valkey(address),
    }
}

/// PostgreSQL answers an `SSLRequest` with one byte, `S` or `N`.
fn answers_pgsql(address: &SocketAddr) -> bool {
    use std::io::{Read, Write};
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(address, Duration::from_secs(1))
    else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let request = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
    let mut reply = [0u8; 1];
    stream.write_all(&request).is_ok()
        && stream.read_exact(&mut reply).is_ok()
        && matches!(reply[0], b'S' | b'N')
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

/// Removes every server container of the role and its bridge ufw rules. Data volumes stay unless
/// `purge`.
pub fn uninstall(s: &Settings, purge: bool) -> Vec<Step> {
    let bridge = instances::bridge(s);
    vec![
        Step::DatabaseRemove {
            prefix: s.prefix.clone(),
            purge,
        },
        Step::BridgeFirewall(instances::BridgeFirewall {
            bridge: bridge.clone(),
            tag: "database",
            state: instances::BridgeFirewallState::Absent,
        }),
        Step::BridgeFirewall(instances::BridgeFirewall {
            bridge: bridge.clone(),
            tag: "database-mysql",
            state: instances::BridgeFirewallState::Absent,
        }),
        Step::BridgeFirewall(instances::BridgeFirewall {
            bridge,
            tag: "database-valkey",
            state: instances::BridgeFirewallState::Absent,
        }),
        Step::Remove {
            path: docker_dropin(s),
        },
        // Only the role's own file goes. The live kernel value stays until the next boot: another file under
        // /etc/sysctl.d may still ask for it.
        Step::Remove {
            path: nonlocal_bind_file(s),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    /// Docker as the server container steps see it: containers by name, which still carry a first-start variable, and
    /// which a concurrent destroy removes before their restart.
    #[derive(Default)]
    struct FakeDocker {
        containers: BTreeMap<String, ContainerState>,
        first_start: BTreeSet<String>,
        gone: BTreeSet<String>,
        restarted: std::cell::RefCell<Vec<String>>,
    }

    impl FakeDocker {
        fn with(mut self, name: &str, slug: &str, running: bool) -> Self {
            let labels = BTreeMap::from([
                ("orbit.role".to_owned(), "database".to_owned()),
                ("orbit.prefix".to_owned(), "orbit".to_owned()),
                ("orbit.database.server".to_owned(), slug.to_owned()),
                ("orbit.database.driver".to_owned(), "pgsql".to_owned()),
            ]);
            self.containers
                .insert(name.to_owned(), ContainerState { labels, running });
            self
        }
    }

    impl Containers for FakeDocker {
        fn read(&self, name: &str) -> Result<Option<ContainerState>, String> {
            Ok(self.containers.get(name).cloned())
        }

        fn in_first_start(&self, name: &str, _driver: Driver) -> Result<bool, String> {
            Ok(self.first_start.contains(name))
        }

        fn restart(&self, name: &str) -> Result<bool, String> {
            if self.gone.contains(name) {
                return Ok(false);
            }
            self.restarted.borrow_mut().push(name.to_owned());
            Ok(true)
        }
    }

    fn slugs(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    /// A server whose create failed left a stopped container behind; the Gateway does not record it active, so it is
    /// neither drift nor started again. The live server next to it still is.
    #[test]
    fn a_failed_servers_stopped_container_is_neither_drift_nor_restarted() {
        let docker = FakeDocker::default().with("orbit-db-pg", "pg", false).with(
            "orbit-db-broken",
            "broken",
            false,
        );
        let active = slugs(&["pg"]);
        let read = server_containers(&docker, "orbit", &active).unwrap();
        assert_eq!(read.keys().collect::<Vec<_>>(), ["pg"]);
        assert!(start_stopped(&docker, "orbit", &active).unwrap());
        assert_eq!(*docker.restarted.borrow(), ["orbit-db-pg"]);

        let docker = FakeDocker::default().with("orbit-db-broken", "broken", false);
        assert!(
            server_containers(&docker, "orbit", &slugs(&[]))
                .unwrap()
                .is_empty()
        );
        assert!(!start_stopped(&docker, "orbit", &slugs(&[])).unwrap());
        assert!(docker.restarted.borrow().is_empty());
    }

    /// A replace keeps its stand-ins (`s<id>`, `b<id>`) with the server's labels; they never stand for the live
    /// container, so a running server is never drift and its stopped stand-in never starts.
    #[test]
    fn a_stand_in_never_shadows_the_live_container() {
        let docker = FakeDocker::default()
            .with("orbit-db-pg", "pg", true)
            .with("s0123abcd", "pg", false)
            .with("b4567ef01", "pg", false);
        let active = slugs(&["pg"]);
        let read = server_containers(&docker, "orbit", &active).unwrap();
        assert_eq!(
            read,
            BTreeMap::from([(
                "pg".to_owned(),
                ServerContainer {
                    name: "orbit-db-pg".into(),
                    running: true
                }
            )])
        );
        assert!(!start_stopped(&docker, "orbit", &active).unwrap());
        assert!(docker.restarted.borrow().is_empty());
    }

    /// A destroy that removes the container between the read and the restart leaves nothing to start: not an error.
    #[test]
    fn a_container_gone_before_its_restart_is_not_an_error() {
        let mut docker = FakeDocker::default().with("orbit-db-pg", "pg", false);
        docker.gone.insert("orbit-db-pg".into());
        assert_eq!(start_stopped(&docker, "orbit", &slugs(&["pg"])), Ok(false));
    }

    /// A container named for an active server that is not this server's, or still in its first start, is left out.
    #[test]
    fn a_foreign_or_first_start_container_is_left_out() {
        let mut docker = FakeDocker::default()
            .with("orbit-db-pg", "other", false)
            .with("orbit-db-my", "my", false);
        docker.first_start.insert("orbit-db-my".into());
        assert!(
            server_containers(&docker, "orbit", &slugs(&["pg", "my"]))
                .unwrap()
                .is_empty()
        );
    }

    /// The Gateway's records decide the active servers: active is in, pending keeps what its action recorded, every
    /// other server is out. A server create and destroy record their own outcome.
    #[test]
    fn the_active_servers_follow_the_gateways_records() {
        let dir = std::env::temp_dir().join(format!("orbit-db-active-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("database-servers.json");
        let path = path.to_str().unwrap();
        assert_eq!(read_active(path), Ok(None));
        update_active(path, |a| {
            a.insert("new".into());
            a.insert("gone".into());
            a.insert("was-active".into());
        })
        .unwrap();
        sync_active(
            path,
            &[
                ("pg", Recorded::Active),
                ("new", Recorded::Pending),
                ("creating", Recorded::Pending),
                ("was-active", Recorded::Inactive),
            ],
        )
        .unwrap();
        assert_eq!(read_active(path), Ok(Some(slugs(&["new", "pg"]))));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_role_installs_docker_and_pins_all_three_engines() {
        let s = settings("orbit-omega");
        let steps = install(&s);
        assert_eq!(steps.len(), 5);
        assert_eq!(steps[1], Step::Packages(vec!["docker.io|docker-ce".into()]));
        assert!(matches!(&steps[3], Step::Service { unit, .. } if unit == "docker.service"));

        let pg = server(&s, Driver::Pgsql, "main-pg", 5432);
        assert_eq!(pg.container, "orbit-omega-db-main-pg");
        assert!(pg.image.starts_with("postgres@sha256:"));

        let my = server(&s, Driver::Mysql, "main-my", 3306);
        assert_eq!(my.container, "orbit-omega-db-main-my");
        assert!(my.image.starts_with("mysql@sha256:"));

        let vk = server(&s, Driver::Redis, "main-vk", 6379);
        assert_eq!(vk.container, "orbit-omega-db-main-vk");
        assert!(vk.image.starts_with("valkey/valkey@sha256:"));
    }

    /// A fake `ufw` in `dir` that keeps its rules in `dir/rules`, one `ufw allow ... comment '<c>'` line each, and
    /// answers as an active ufw.
    fn fake_ufw(dir: &Path) -> String {
        use std::os::unix::fs::PermissionsExt as _;

        let ufw_path = dir.join("ufw");
        let script = format!(
            r#"#!/bin/sh
d={}
touch "$d/rules"
case "$*" in
status) echo 'Status: active' ;;
"show added") cat "$d/rules" ;;
"status numbered")
  echo 'Status: active'
  n=0
  while IFS= read -r l; do
    n=$((n+1))
    c=${{l##*comment \'}}
    echo "[ $n] x ALLOW IN y # ${{c%\'}}"
  done < "$d/rules" ;;
"--force delete "[0-9]*) sed -i "${{3}}d" "$d/rules" ;;
allow*)
  out=ufw
  while [ $# -gt 0 ]; do
    if [ "$1" = "comment" ]; then out="$out comment '$2'"; shift 2; else out="$out $1"; shift; fi
  done
  echo "$out" >> "$d/rules" ;;
esac
"#,
            dir.display()
        );
        std::fs::write(&ufw_path, script).unwrap();
        std::fs::set_permissions(&ufw_path, std::fs::Permissions::from_mode(0o755)).unwrap();
        ufw_path.to_str().unwrap().to_owned()
    }

    /// Only a server the node runs is reachable from Instances: a failed server's port may belong to another host
    /// service. A pending server whose create still runs keeps what its create admitted.
    #[test]
    fn converge_opens_the_bridge_only_for_active_servers() {
        let dir = tempfile::tempdir().unwrap();
        let ufw = fake_ufw(dir.path());
        let s = settings("orbit");
        let rules_file = dir.path().join("rules");
        // A failed server's rule from its create, a creating server's rule, and one of a server the Gateway forgot.
        std::fs::write(
            &rules_file,
            "\
ufw allow in on orbitinst0 to 10.253.0.1 port 5433 proto tcp comment 'orbitinst0-database-server-broken'
ufw allow in on orbitinst0 to 10.253.0.1 port 5434 proto tcp comment 'orbitinst0-database-server-creating'
ufw allow in on orbitinst0 to 10.253.0.1 port 5435 proto tcp comment 'orbitinst0-database-server-gone'
ufw allow in on orbitinst0 to 10.253.0.1 port 8443 proto tcp comment 'orbitinst0-websocket'
",
        )
        .unwrap();
        let active = dir.path().join("database-servers.json");
        let active = active.to_str().unwrap();
        update_active(active, |a| {
            a.insert("main".into());
        })
        .unwrap();
        assert!(
            converge_servers_ufw(
                &s,
                "10.253.0.1",
                &[
                    ("main", 5432, Recorded::Active),
                    ("broken", 5433, Recorded::Inactive),
                    ("creating", 5434, Recorded::Pending),
                    ("idle", 5436, Recorded::Pending),
                ],
                active,
                &ufw,
            )
            .unwrap()
        );
        let rules = std::fs::read_to_string(&rules_file).unwrap();
        assert!(
            rules.contains("port 5432 proto tcp comment 'orbitinst0-database-server-main'"),
            "{rules}"
        );
        assert!(!rules.contains("database-server-broken"), "{rules}");
        assert!(!rules.contains("database-server-gone"), "{rules}");
        assert!(
            rules.contains("comment 'orbitinst0-database-server-creating'"),
            "{rules}"
        );
        assert!(!rules.contains("database-server-idle"), "{rules}");
        assert!(rules.contains("comment 'orbitinst0-websocket'"), "{rules}");
    }

    /// A long `node.converge` read the Gateway's servers at its start. A create that finished since is active but not
    /// in that snapshot, and a create that runs now has opened its rule: both rules stay. A failed server's rule goes.
    #[test]
    fn converge_keeps_the_rules_of_creates_that_finished_or_run_during_it() {
        let dir = tempfile::tempdir().unwrap();
        let ufw = fake_ufw(dir.path());
        let s = settings("orbit");
        let rules_file = dir.path().join("rules");
        std::fs::write(
            &rules_file,
            "\
ufw allow in on orbitinst0 to 10.253.0.1 port 5432 proto tcp comment 'orbitinst0-database-server-main'
ufw allow in on orbitinst0 to 10.253.0.1 port 5433 proto tcp comment 'orbitinst0-database-server-broken'
ufw allow in on orbitinst0 to 10.253.0.1 port 5434 proto tcp comment 'orbitinst0-database-server-finished'
ufw allow in on orbitinst0 to 10.253.0.1 port 5435 proto tcp comment 'orbitinst0-database-server-running'
",
        )
        .unwrap();
        let active = dir.path().join("database-servers.json");
        let active = active.to_str().unwrap();
        update_active(active, |a| {
            a.insert("main".into());
        })
        .unwrap();
        let snapshot = [
            ("main", 5432, Recorded::Active),
            ("broken", 5433, Recorded::Inactive),
        ];

        // `finished` became active after the snapshot; `running` is still being created.
        drop(begin_create(active, "finished").unwrap());
        update_active(active, |a| {
            a.insert("finished".into());
        })
        .unwrap();
        let running = begin_create(active, "running").unwrap();

        converge_servers_ufw(&s, "10.253.0.1", &snapshot, active, &ufw).unwrap();
        let rules = std::fs::read_to_string(&rules_file).unwrap();
        assert!(
            rules.contains("comment 'orbitinst0-database-server-main'"),
            "{rules}"
        );
        assert!(
            rules.contains("comment 'orbitinst0-database-server-finished'"),
            "{rules}"
        );
        assert!(
            rules.contains("comment 'orbitinst0-database-server-running'"),
            "{rules}"
        );
        assert!(!rules.contains("database-server-broken"), "{rules}");

        // The create of `running` fails and ends without recording it active: the next converge closes its rule.
        drop(running);
        converge_servers_ufw(&s, "10.253.0.1", &snapshot, active, &ufw).unwrap();
        let rules = std::fs::read_to_string(&rules_file).unwrap();
        assert!(!rules.contains("database-server-running"), "{rules}");
        assert!(
            rules.contains("comment 'orbitinst0-database-server-finished'"),
            "{rules}"
        );
    }

    /// An active server whose bridge rule is gone is named, so drift makes `node.converge` add it again.
    #[test]
    fn an_active_server_without_its_bridge_rule_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let ufw = fake_ufw(dir.path());
        std::fs::write(
            dir.path().join("rules"),
            "ufw allow in on orbitinst0 to 10.253.0.1 port 5432 proto tcp comment 'orbitinst0-database-server-main'\n",
        )
        .unwrap();
        assert_eq!(
            missing_bridge_rules("orbitinst0", &slugs(&["main", "vk"]), &ufw),
            Ok(slugs(&["vk"]))
        );
        assert_eq!(
            missing_bridge_rules("orbitinst0", &slugs(&["main"]), &ufw),
            Ok(BTreeSet::new())
        );
    }

    #[test]
    fn per_server_ufw_rules_do_not_overwrite_each_other_and_migrate_legacy_driver_rules() {
        let dir = tempfile::tempdir().unwrap();
        let ufw = fake_ufw(dir.path());
        let ufw = ufw.as_str();

        let s = settings("orbit");
        let rules_file = dir.path().join("rules");

        // Seed legacy driver-only rules (5432 for pgsql, 3306 for mysql, 6379 for valkey)
        // plus an unrelated websocket rule that must stay intact.
        std::fs::write(
            &rules_file,
            "\
ufw allow in on orbitinst0 to 10.253.0.1 port 8443 proto tcp comment 'orbitinst0-websocket'
ufw allow in on orbitinst0 to 10.253.0.1 port 5432 proto tcp comment 'orbitinst0-database'
ufw allow in on orbitinst0 to 10.253.0.1 port 3306 proto tcp comment 'orbitinst0-database-mysql'
ufw allow in on orbitinst0 to 10.253.0.1 port 6379 proto tcp comment 'orbitinst0-database-valkey'
",
        )
        .unwrap();

        // Two PostgreSQL servers on different ports keep both rules without overwriting each other.
        assert!(admit_server_ufw(&s, "10.253.0.1", "pg-a", Driver::Pgsql, 5432, ufw).unwrap());
        assert!(admit_server_ufw(&s, "10.253.0.1", "pg-b", Driver::Pgsql, 5433, ufw).unwrap());
        // A server literally named "mysql" does not collide with the legacy "database-mysql" tag.
        assert!(admit_server_ufw(&s, "10.253.0.1", "mysql", Driver::Mysql, 3307, ufw).unwrap());

        let after_admit = std::fs::read_to_string(&rules_file).unwrap();
        assert!(
            after_admit.contains("port 5432 proto tcp comment 'orbitinst0-database-server-pg-a'")
        );
        assert!(
            after_admit.contains("port 5433 proto tcp comment 'orbitinst0-database-server-pg-b'")
        );
        assert!(
            after_admit.contains("port 3307 proto tcp comment 'orbitinst0-database-server-mysql'")
        );
        // Matching-port legacy pgsql rule (5432) migrated away; non-matching-port mysql (3306) stayed until converge.
        assert!(!after_admit.contains("comment 'orbitinst0-database'\n"));
        assert!(after_admit.contains("comment 'orbitinst0-database-mysql'\n"));

        // Converge keeps all active servers (including custom ports) and migrates remaining legacy driver rules.
        let all_active = dir.path().join("database-servers.json");
        let all_active = all_active.to_str().unwrap();
        update_active(all_active, |a| {
            a.extend(["pg-a", "pg-b", "mysql"].map(String::from))
        })
        .unwrap();
        assert!(
            converge_servers_ufw(
                &s,
                "10.253.0.1",
                &[
                    ("pg-a", 5432, Recorded::Active),
                    ("pg-b", 5433, Recorded::Active),
                    ("mysql", 3307, Recorded::Active),
                ],
                all_active,
                ufw,
            )
            .unwrap()
        );
        let after_converge = std::fs::read_to_string(&rules_file).unwrap();
        assert!(after_converge.contains("comment 'orbitinst0-database-server-pg-a'"));
        assert!(after_converge.contains("comment 'orbitinst0-database-server-pg-b'"));
        assert!(after_converge.contains("comment 'orbitinst0-database-server-mysql'"));
        assert!(!after_converge.contains("comment 'orbitinst0-database'\n"));
        assert!(!after_converge.contains("comment 'orbitinst0-database-mysql'\n"));
        assert!(!after_converge.contains("comment 'orbitinst0-database-valkey'\n"));
        assert!(after_converge.contains("comment 'orbitinst0-websocket'"));

        // Destroying pg-b removes only pg-b's rule.
        assert!(revoke_server_ufw(&s, "pg-b", ufw).unwrap());
        let after_destroy = std::fs::read_to_string(&rules_file).unwrap();
        assert!(after_destroy.contains("comment 'orbitinst0-database-server-pg-a'"));
        assert!(!after_destroy.contains("comment 'orbitinst0-database-server-pg-b'"));
        assert!(after_destroy.contains("comment 'orbitinst0-database-server-mysql'"));

        // Role uninstall prefix revoke clears all remaining database-server-* rules without touching websocket.
        assert!(instances::revoke_prefix("orbitinst0", SERVER_UFW_TAG_PREFIX, ufw).unwrap());
        let after_uninstall = std::fs::read_to_string(&rules_file).unwrap();
        assert!(!after_uninstall.contains("database-server-"));
        assert!(after_uninstall.contains("comment 'orbitinst0-websocket'"));
    }

    #[test]
    fn each_server_keeps_its_data_in_its_own_volume() {
        let s = settings("orbit-omega");
        let one = server(&s, Driver::Pgsql, "main-pg", 5432);
        assert_eq!(one.volume, "orbit-omega-main-pg-data");
        assert_eq!(
            server(&s, Driver::Mysql, "other", 3306).volume,
            "orbit-omega-other-data"
        );
        assert_eq!(
            volume_labels(&one),
            json!({"orbit.role": "database", "orbit.prefix": "orbit-omega", "orbit.database.server": "main-pg"})
        );
    }

    #[test]
    fn volume_initialization_markers_match_pgsql_and_mysql() {
        let pg_dir = tempfile::tempdir().unwrap();
        assert_eq!(Driver::Pgsql.initialized(pg_dir.path()), Ok(false));
        let pg_data = pg_dir.path().join(pins::POSTGRES_MAJOR).join("docker");
        std::fs::create_dir_all(&pg_data).unwrap();
        std::fs::write(pg_data.join("PG_VERSION"), "").unwrap();
        assert!(Driver::Pgsql.initialized(pg_dir.path()).is_err());
        std::fs::write(pg_data.join("PG_VERSION"), "18\n").unwrap();
        assert_eq!(Driver::Pgsql.initialized(pg_dir.path()), Ok(true));

        let my_dir = tempfile::tempdir().unwrap();
        assert_eq!(Driver::Mysql.initialized(my_dir.path()), Ok(false));
        std::fs::write(my_dir.path().join("mysql"), "not-a-dir").unwrap();
        assert!(Driver::Mysql.initialized(my_dir.path()).is_err());
        std::fs::remove_file(my_dir.path().join("mysql")).unwrap();
        std::fs::create_dir(my_dir.path().join("mysql")).unwrap();
        assert_eq!(Driver::Mysql.initialized(my_dir.path()), Ok(true));

        let vk_dir = tempfile::tempdir().unwrap();
        assert_eq!(Driver::Redis.initialized(vk_dir.path()), Ok(true));
    }

    /// A node whose Docker holds at most one container, as the calls leave it.
    #[derive(Default)]
    struct FakeNode {
        container: std::cell::RefCell<Option<Vec<String>>>,
        legacy_postgres: std::cell::RefCell<Option<Vec<String>>>,
        data: std::cell::Cell<bool>,
        fail_ready: std::cell::Cell<bool>,
        calls: std::cell::RefCell<Vec<String>>,
    }

    impl Node for FakeNode {
        fn prepare(&self, _: &Server) -> Result<u32, String> {
            Ok(0)
        }
        fn adopt_legacy_postgres(&self, server: &Server) -> Result<u32, String> {
            if server.driver != Driver::Pgsql {
                return Ok(0);
            }
            if let Some(legacy) = self.legacy_postgres.borrow_mut().take() {
                self.calls.borrow_mut().push("adopt legacy".into());
                let mut current = self.container.borrow_mut();
                if current.is_none() {
                    *current = Some(legacy);
                }
                return Ok(1);
            }
            Ok(0)
        }
        fn env_names(&self, _: &Server) -> Result<Option<Vec<String>>, String> {
            Ok(self.container.borrow().clone())
        }
        fn initialized(&self, _: &Server) -> Result<bool, String> {
            Ok(self.data.get())
        }
        fn run(&self, server: &Server, _: &[Ipv4Addr], env: Option<&str>) -> Result<u32, String> {
            let names = match (server.driver, env) {
                (Driver::Pgsql, Some(_)) => {
                    vec!["POSTGRES_PASSWORD".into(), "POSTGRES_INITDB_ARGS".into()]
                }
                (Driver::Mysql, Some(_)) => vec!["MYSQL_ROOT_PASSWORD".into()],
                _ => vec!["PATH".into()],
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
        fn ready(&self, driver: Driver, _: SocketAddr) -> Result<(), String> {
            if self.fail_ready.replace(false) {
                return Err(format!("{} did not answer", driver.as_str()));
            }
            if self
                .container
                .borrow()
                .as_ref()
                .is_some_and(|n| n.iter().any(|name| driver.startup_variable(name)))
            {
                self.data.set(true);
            }
            Ok(())
        }
    }

    impl FakeNode {
        fn create(&self, driver: Driver) -> Result<bool, String> {
            let s = settings("orbit");
            let binds: [Ipv4Addr; 1] = ["10.0.0.7".parse().unwrap()];
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path().to_str().unwrap().to_owned();
            let srv = server(&s, driver, "db", driver.container_port());
            let env_body = driver.first_start_env("pw").unwrap();
            run_server(
                self,
                &srv,
                &binds,
                || FirstStart::write(&dir, &env_body),
                || {
                    self.calls.borrow_mut().push("after start".into());
                    Ok(())
                },
                || Ok(()),
            )
        }

        fn carries_password(&self, driver: Driver) -> bool {
            self.container
                .borrow()
                .as_ref()
                .is_some_and(|names| names.iter().any(|n| driver.startup_variable(n)))
        }
    }

    #[test]
    fn pgsql_and_mysql_scrub_first_start_passwords_on_every_path() {
        for driver in [Driver::Pgsql, Driver::Mysql] {
            let node = FakeNode::default();
            assert!(node.create(driver).unwrap());
            assert_eq!(
                *node.calls.borrow(),
                ["first start", "remove", "run", "after start"]
            );
            assert!(!node.carries_password(driver));

            // Initialized volume skips first start.
            let existing = FakeNode::default();
            existing.data.set(true);
            assert!(existing.create(driver).unwrap());
            assert_eq!(*existing.calls.borrow(), ["run", "after start"]);
            assert!(!existing.carries_password(driver));

            // Failed first start removes container.
            let failing = FakeNode::default();
            failing.fail_ready.set(true);
            assert!(failing.create(driver).is_err());
            assert!(!failing.carries_password(driver));

            // Retry scrubs leftover startup env container.
            let leftover = FakeNode::default();
            *leftover.container.borrow_mut() = Some(vec![match driver {
                Driver::Pgsql => "POSTGRES_PASSWORD".into(),
                Driver::Mysql => "MYSQL_ROOT_PASSWORD".into(),
                Driver::Redis => unreachable!(),
            }]);
            leftover.data.set(true);
            assert!(leftover.create(driver).unwrap());
            assert_eq!(*leftover.calls.borrow(), ["remove", "run", "after start"]);
            assert!(!leftover.carries_password(driver));
        }
    }

    #[test]
    fn legacy_postgres_container_is_matched_by_volume_and_labels_and_adopted_on_create() {
        use std::collections::BTreeMap;

        // Pre-rename container had no labels, only the dedicated volume mount.
        let unlabelled = orbit_docker::ContainerMeta {
            id: "c".repeat(64),
            volume_mounts: vec![("orbit-main-data".into(), "/var/lib/postgresql".into())],
            labels: BTreeMap::new(),
        };
        assert!(legacy_postgres_belongs_to(&unlabelled, "orbit", "main"));
        assert!(!legacy_postgres_belongs_to(&unlabelled, "orbit", "other"));
        assert!(!legacy_postgres_belongs_to(
            &unlabelled,
            "orbit-omega",
            "main"
        ));
        assert!(legacy_postgres_belongs_to_prefix(&unlabelled, "orbit"));
        assert!(!legacy_postgres_belongs_to_prefix(
            &unlabelled,
            "orbit-omega"
        ));

        // Conflicting label blocks adoption even if volume matches.
        let wrong_label = orbit_docker::ContainerMeta {
            id: "c".repeat(64),
            volume_mounts: vec![("orbit-main-data".into(), "/var/lib/postgresql".into())],
            labels: BTreeMap::from([("orbit.database.server".into(), "other".into())]),
        };
        assert!(!legacy_postgres_belongs_to(&wrong_label, "orbit", "main"));

        // Matching labels identify the server too.
        let labelled = orbit_docker::ContainerMeta {
            id: "c".repeat(64),
            volume_mounts: vec![],
            labels: BTreeMap::from([
                ("orbit.role".into(), "database".into()),
                ("orbit.prefix".into(), "orbit".into()),
                ("orbit.database.server".into(), "main".into()),
            ]),
        };
        assert!(legacy_postgres_belongs_to(&labelled, "orbit", "main"));
        assert!(!legacy_postgres_belongs_to(&labelled, "orbit", "other"));

        // run_server adopts a legacy PostgreSQL container (including scrubbing startup env).
        let node = FakeNode::default();
        *node.legacy_postgres.borrow_mut() = Some(vec!["POSTGRES_PASSWORD".into()]);
        node.data.set(true);
        assert!(node.create(Driver::Pgsql).unwrap());
        assert_eq!(
            *node.calls.borrow(),
            ["adopt legacy", "remove", "run", "after start"]
        );
        assert!(node.legacy_postgres.borrow().is_none());
        assert!(!node.carries_password(Driver::Pgsql));
    }

    #[test]
    fn container_orders_match_each_engine_ports_mounts_and_command() {
        let s = settings("orbit");
        let binds: [Ipv4Addr; 2] = ["10.0.0.7".parse().unwrap(), "10.253.0.1".parse().unwrap()];

        let pg = container_order(
            &server(&s, Driver::Pgsql, "pg", 5432),
            &binds,
            Some("/run/orbit/database/f.env"),
        );
        assert_eq!(pg["env"], "/run/orbit/database/f.env");
        assert_eq!(
            pg["ports"],
            json!([
                {"host_ip": "10.0.0.7", "host_port": 5432, "container_port": 5432},
                {"host_ip": "10.253.0.1", "host_port": 5432, "container_port": 5432}
            ])
        );
        assert_eq!(pg["mounts"][0]["target"], "/var/lib/postgresql");
        assert_eq!(pg["mounts"][0]["source"], "orbit-pg-data");
        assert!(pg.get("command").is_none());

        let my = container_order(&server(&s, Driver::Mysql, "my", 23306), &binds, None);
        assert_eq!(my["ports"][0]["host_port"], 23306);
        assert_eq!(my["ports"][0]["container_port"], 3306);
        assert_eq!(my["mounts"][0]["target"], "/var/lib/mysql");
        assert_eq!(my["mounts"][0]["source"], "orbit-my-data");
        assert!(my.get("env").is_none());

        let vk = container_order(&server(&s, Driver::Redis, "vk", 26379), &binds, None);
        assert_eq!(vk["ports"][0]["host_port"], 26379);
        assert_eq!(vk["ports"][0]["container_port"], 6379);
        assert_eq!(vk["mounts"][0]["target"], "/data");
        assert_eq!(vk["mounts"][0]["source"], "orbit-vk-data");
        assert_eq!(vk["working_dir"], "/data");
        assert_eq!(vk["command"], json!(VALKEY_COMMAND));
        assert!(vk.get("env").is_none());
    }

    #[test]
    fn first_start_env_matches_each_engine() {
        assert_eq!(
            Driver::Pgsql.first_start_env("pw").as_deref(),
            Some(
                "POSTGRES_PASSWORD=pw\nPOSTGRES_INITDB_ARGS=--auth-local=peer --auth-host=scram-sha-256\n"
            )
        );
        assert_eq!(
            Driver::Mysql.first_start_env("pw").as_deref(),
            Some("MYSQL_ROOT_PASSWORD=pw\n")
        );
        assert_eq!(Driver::Redis.first_start_env("pw"), None);
    }

    #[test]
    fn the_first_start_file_is_private_and_goes_when_dropped() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("orbit-first-start-{}", uuid::Uuid::new_v4()));
        let dir = dir.to_str().unwrap();
        let file = FirstStart::write(dir, "MYSQL_ROOT_PASSWORD=x\n").unwrap();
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

        // PostgreSQL SSLRequest -> 'N'
        let pg = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let pg_addr = pg.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = pg.accept().unwrap();
            let mut req = [0u8; 8];
            s.read_exact(&mut req).unwrap();
            assert_eq!(req, [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f]);
            s.write_all(b"N").unwrap();
        });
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
    fn removal_keeps_data_unless_purged() {
        let s = settings("orbit");
        let kept = uninstall(&s, false);
        assert_eq!(kept.len(), 6);
        assert_eq!(
            kept[0],
            Step::DatabaseRemove {
                prefix: "orbit".into(),
                purge: false
            }
        );
        assert_eq!(
            kept[1],
            Step::BridgeFirewall(instances::BridgeFirewall {
                bridge: "orbitinst0".into(),
                tag: "database",
                state: instances::BridgeFirewallState::Absent,
            })
        );
        assert_eq!(
            kept[2],
            Step::BridgeFirewall(instances::BridgeFirewall {
                bridge: "orbitinst0".into(),
                tag: "database-mysql",
                state: instances::BridgeFirewallState::Absent,
            })
        );
        assert_eq!(
            kept[3],
            Step::BridgeFirewall(instances::BridgeFirewall {
                bridge: "orbitinst0".into(),
                tag: "database-valkey",
                state: instances::BridgeFirewallState::Absent,
            })
        );
        assert_eq!(
            uninstall(&s, true)[0],
            Step::DatabaseRemove {
                prefix: "orbit".into(),
                purge: true
            }
        );
    }

    /// A server bound to the Instance bridge comes back after a reboot: the kernel lets Docker bind the bridge's address
    /// before Incus brings it up, Docker starts after Incus, and the role starts a server container that is down.
    #[test]
    fn servers_come_back_after_a_reboot() {
        let s = settings("orbit-omega");
        let steps = install(&s);
        assert_eq!(
            steps[0],
            Step::Sysctl {
                owned: Owned::root("/etc/sysctl.d/60-orbit-omega-nonlocal-bind.conf", 0o644),
                key: "net.ipv4.ip_nonlocal_bind".into(),
                value: "1".into(),
            }
        );
        let at = |want: &dyn Fn(&Step) -> bool| steps.iter().position(want).unwrap();
        let dropin = at(&|st| matches!(st, Step::DropIn { .. }));
        let Step::DropIn { owned, content } = &steps[dropin] else {
            unreachable!()
        };
        assert_eq!(
            owned.path,
            "/etc/systemd/system/docker.service.d/orbit-omega-database.conf"
        );
        assert!(content.contains("\n[Unit]\n"), "{content}");
        assert!(content.contains("\nWants=incus.service\n"), "{content}");
        assert!(content.contains("\nAfter=incus.service\n"), "{content}");
        let docker = at(&|st| matches!(st, Step::Service { unit, .. } if unit == "docker.service"));
        let running = at(&|st| {
            *st == Step::DatabaseServersRunning {
                prefix: "orbit-omega".into(),
                active: active_servers_file(&s),
            }
        });
        assert!(dropin < docker && docker < running, "{steps:?}");

        // Removing the role takes its own files and nothing else under /etc/sysctl.d.
        let removed = uninstall(&s, false);
        for path in [
            "/etc/systemd/system/docker.service.d/orbit-omega-database.conf",
            "/etc/sysctl.d/60-orbit-omega-nonlocal-bind.conf",
        ] {
            assert!(
                removed.contains(&Step::Remove { path: path.into() }),
                "{path}"
            );
        }
        assert!(!removed.iter().any(
            |st| matches!(st, Step::Remove { path } if path == "/etc/sysctl.d/60-orbit-nonlocal-bind.conf")
        ));
    }
}
