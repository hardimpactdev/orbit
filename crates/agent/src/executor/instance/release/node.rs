//! The node's release containers and files as [`Releases`]: every Incus operation goes through `orbit-incus` over its
//! Unix socket (`instance_create`, `instance_ensure`, `instance_read`, `config_ensure`, `device_ensure`,
//! `snapshot_ensure`, `volume_ensure`, `acl_ensure`, `Local` file, pool and exec methods), and HTTP probes, file writes
//! and locks go through `orbit-host` (`probe`, `probe_status`, `file_publish`, `lock_exclusive`). Ported from Orbit's
//! `release-container.py` (`candidate`, `wake`, `rest`, `resume`, `retire`, `address`) and `instance-release-guest.py`
//! (`checkout`, `links`, `digest`).

use orbit_proto::ActionError;
use orbit_proto::production::{Capacity, Memory, Pool, ReleaseRole};

use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use orbit_git::HardenedGit;
use orbit_host::{ProbeHeader, ProbeRequest, ProbeStatus};
use orbit_incus::{
    AclRequest, ConfigRequest, DeviceRequest, FileKind, FilePath, InstanceQuery, InstanceRequest,
    InstanceState, Local, ProfilesRequest, SnapshotSource, Socket, State, VolumeRequest,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::super::super::Context;
use super::super::super::processes::{self, container::Container};
use super::super::super::roles::{Settings, access, instances, runtime::Flavor};
use super::super::super::route;
use super::super::super::schedules;
use super::super::attach;
use super::super::phases::Step;
use super::super::render::{self, Names, Web};
use super::super::{
    AGENT_UID, APP_GID, WORKSPACE, address, as_agent, bridge_gateway, create_from_image, exec,
    fetch, git_at, git_error, incus, machine::mirror_has_first_parent, own_machine_id, pull_file,
    push_file, snapshot, start_container, wait_active,
};
use super::flow::{Inventory, Journal, Record, Releases, Unit, UnitState, short};
use super::stability;
use super::{Live, ReleaseParams};

pub(super) const FLAVOR: Flavor = Flavor::Production;
/// Each release container's identity, as Orbit's `user.orbit.release.*` keys.
pub(super) const KEY: &str = "user.orbit.release.";
/// Where the shared volume is mounted in every release container.
pub const SHARED: &str = "/srv/shared";
/// Where `before_activation` deploy steps with `inputs` record their last passing digest inside preparation.
const RELEASE_STEP_RECORDS: &str = "/srv/workspace/.git/orbit-release-steps/done";

/// Whether a deploy step runs with the shared package cache mounted (preparation) or in a release container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StepMount {
    WithPkgCache,
    ReleaseOnly,
}

/// Whether readiness checks verify the `public/storage` symlink resolves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LinkCheck {
    Verify,
    Skip,
}

pub(super) fn project(s: &Settings) -> String {
    instances::project(s, FLAVOR)
}

pub(super) fn prep_name(id: u64) -> String {
    format!("prepare-instance-{id}")
}

pub(super) fn release_name(id: u64, sha: &str) -> String {
    format!("instance-{id}-{}", short(sha))
}

pub(super) fn volume_name(id: u64) -> String {
    format!("instance-{id}-shared")
}

/// The node's files of one production Instance.
pub struct Paths {
    pub root: PathBuf,
    pub private: PathBuf,
}

impl Paths {
    pub fn new(s: &Settings, id: u64) -> Self {
        let root = PathBuf::from(route::production(s)).join(id.to_string());
        let private = root.join(".release");
        Self { root, private }
    }

    fn make(&self) -> Result<(), ActionError> {
        make_dir(self.root.parent().ok_or("no production folder")?, 0o755)?;
        make_dir(&self.root, 0o755)?;
        make_dir(&self.private, 0o700)
    }

    /// Makes the Instance's folders. A repeat changes nothing.
    pub fn ensure(&self) -> Result<String, ActionError> {
        self.make()?;
        Ok(self.root.display().to_string())
    }
}

fn make_dir(path: &Path, mode: u32) -> Result<(), ActionError> {
    match fs::create_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("create {}: {e}", path.display()).into()),
    }
    Ok(fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))?)
}

/// Replaces `path` whole through a candidate only this write creates (see [`orbit_host::file_publish`]).
fn atomic(path: &Path, content: &[u8], mode: u32) -> Result<(), ActionError> {
    Ok(
        orbit_host::file_publish(path, content, orbit_host::FileMode { owner: None, mode })
            .map_err(|e| format!("replace {}: {e}", path.display()))?,
    )
}

pub(super) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, ActionError> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            ActionError::coded(
                "deployment.selection_invalid",
                format_args!("{} is not readable: {e}", path.display()),
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", path.display()).into()),
    }
}

pub(super) fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), ActionError> {
    let mut text = serde_json::to_string(value).map_err(|e| e.to_string())?;
    text.push('\n');
    atomic(path, text.as_bytes(), 0o600)
}

/// An exclusive `flock` held until the guard drops ([`orbit_host::FileLock`]).
pub type Lock = orbit_host::FileLock;

fn lock(path: &Path) -> Result<Lock, ActionError> {
    let path_str = path
        .to_str()
        .ok_or_else(|| format!("lock path {} is not UTF-8", path.display()))?;
    orbit_host::lock_exclusive(
        &orbit_host::NodeSystem::new(),
        path_str,
        orbit_proto::release_limits::LOCK,
    )
    .map_err(|f| match f.code {
        "host.lock_busy" => ActionError::coded(
            "deployment.resource_busy",
            "another release holds the Instance",
        ),
        _ => format!("lock {path_str}: {f}").into(),
    })
}

/// Ensures the given configuration keys on `name` through [`orbit_incus::config_ensure`].
fn config_ensure_pairs(
    socket: Option<&str>,
    project: &str,
    name: &str,
    pairs: &[(&str, &str)],
) -> Result<(), ActionError> {
    let order = ConfigRequest {
        project: project.into(),
        instance: name.into(),
        timeout_ms: 60_000,
        socket: socket.map(str::to_owned),
        config: pairs
            .iter()
            .map(|(key, value)| ((*key).into(), (*value).into()))
            .collect(),
    };
    Ok(orbit_incus::config_ensure(&order)
        .map(drop)
        .map_err(incus::incus_error)?)
}

/// Ensures the exact ordered profile list on `name` through [`orbit_incus::instance_profiles_ensure`].
fn ensure_instance_profiles(
    socket: Option<&str>,
    project: &str,
    name: &str,
    profiles: &[&str],
) -> Result<(), ActionError> {
    let order = ProfilesRequest {
        socket: socket.map(str::to_owned),
        project: project.into(),
        instance: name.into(),
        profiles: profiles
            .iter()
            .map(|profile| (*profile).to_owned())
            .collect(),
        timeout_ms: 60_000,
    };
    Ok(orbit_incus::instance_profiles_ensure(&order)
        .map(drop)
        .map_err(incus::incus_error)?)
}

/// Ensures the preparation container exists, holds its release identity keys (`boot.autostart`,
/// `target`, `role`, `operation`), attaches the `["default", "prepare"]` profiles (mounting the
/// node-level shared package cache volume at `/srv/orbit-cache` via the dedicated `prepare`
/// profile while removing any legacy local `pkg-cache` device), and mounts the Instance's shared
/// custom volume at `/srv/shared`. Runs config, profile, and device ensure on every wake so a
/// retry after a partial create never runs preparation without its role config or mounted volumes.
fn ensure_preparation_container(
    socket: Option<&str>,
    project: &str,
    pool: &str,
    id: u64,
    op: &str,
    create_missing: impl FnOnce() -> Result<(), ActionError>,
) -> Result<(), ActionError> {
    let prep = prep_name(id);
    let read = orbit_incus::instance_read(&InstanceQuery {
        socket: Socket::from(socket),
        ..InstanceQuery::new(project, &prep, 30).map_err(incus::incus_error)?
    })
    .map_err(incus::incus_error)?;
    if matches!(read, orbit_incus::InstanceRead::Absent) {
        create_missing()?;
    }
    let target = format!("instance-{id}");
    config_ensure_pairs(
        socket,
        project,
        &prep,
        &[
            ("boot.autostart", "false"),
            (&format!("{KEY}target"), &target),
            (&format!("{KEY}role"), "prepare"),
            (&format!("{KEY}operation"), op),
        ],
    )?;
    // Migrate off any legacy container-local `pkg-cache` device; the `prepare` profile owns it.
    detach_pkg_cache(socket, project, &prep)?;
    ensure_instance_profiles(
        socket,
        project,
        &prep,
        &["default", instances::PREPARE_PROFILE],
    )?;
    attach_shared(socket, project, &prep, pool, &volume_name(id))
}

/// Attaches the Instance's shared custom volume at `/srv/shared` through [`orbit_incus::device_ensure`].
pub(super) fn attach_shared(
    socket: Option<&str>,
    project: &str,
    name: &str,
    pool: &str,
    volume: &str,
) -> Result<(), ActionError> {
    let order = DeviceRequest {
        project: project.into(),
        instance: name.into(),
        device: "shared".into(),
        timeout_ms: 60_000,
        socket: socket.map(str::to_owned),
        config: Some(
            [
                ("type", "disk"),
                ("pool", pool),
                ("source", volume),
                ("path", SHARED),
            ]
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect(),
        ),
        ..DeviceRequest::default()
    };
    Ok(orbit_incus::device_ensure(&order)
        .map(drop)
        .map_err(incus::incus_error)?)
}

/// Removes any container-local shared package cache disk device from `name`.
fn detach_pkg_cache(socket: Option<&str>, project: &str, name: &str) -> Result<(), ActionError> {
    Ok(orbit_incus::device_ensure(&DeviceRequest {
        project: project.into(),
        instance: name.into(),
        device: instances::PKG_CACHE_DEVICE.into(),
        state: State::Absent,
        timeout_ms: 60_000,
        socket: socket.map(str::to_owned),
        ..DeviceRequest::default()
    })
    .map(drop)
    .map_err(incus::incus_error)?)
}

/// Enforces and verifies that live release container `name` carries ONLY the `["default"]` profile
/// and neither its own `devices` nor its `expanded_devices` contain the shared `pkg-cache` device
/// or any disk mounted at `/srv/orbit-cache`. Runs both after cloning and before starting on any
/// retry path so a live serving release can never boot with `/srv/orbit-cache` mounted.
fn ensure_release_isolated_from_pkg_cache(
    socket: Option<&str>,
    project: &str,
    name: &str,
) -> Result<(), ActionError> {
    ensure_instance_profiles(socket, project, name, &["default"])?;
    detach_pkg_cache(socket, project, name)?;
    let local = socket.map_or_else(Local::default, Local::at);
    let path = format!("/1.0/instances/{name}?project={project}");
    let doc: Value = local
        .query(&path, Instant::now() + Duration::from_secs(30))
        .map_err(incus::incus_error)?;
    let profiles: Vec<&str> = doc
        .get("profiles")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if profiles != ["default"] {
        return Err(ActionError::coded(
            "deployment.isolation_violation",
            format_args!(
                "release container {name} has profiles {profiles:?}, expected [\"default\"]"
            ),
        ));
    }
    for field in ["devices", "expanded_devices"] {
        if let Some(devices) = doc.get(field).and_then(Value::as_object) {
            let leaks = devices.iter().any(|(dev_name, dev)| {
                dev_name == instances::PKG_CACHE_DEVICE
                    || dev.get("path").and_then(Value::as_str) == Some(instances::PKG_CACHE_MOUNT)
            });
            if leaks {
                return Err(ActionError::coded(
                    "deployment.isolation_violation",
                    format_args!(
                        "release container {name} still mounts shared package cache in {field}"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Clones a stopped release container `name` from the sealed preparation snapshot `prep`/`seal`
/// explicitly using ONLY `["default"]` (never `"prepare"`), then verifies no shared `pkg-cache`
/// device or `/srv/orbit-cache` mount is present before boot.
fn clone_release_from_snapshot(
    socket: Option<&str>,
    project: &str,
    prep: &str,
    seal: &str,
    name: &str,
) -> Result<(), ActionError> {
    let mut config = super::super::release_settings();
    config.insert("boot.autostart".into(), "false".into());
    orbit_incus::instance_ensure(&InstanceRequest {
        socket: Socket::from(socket),
        profiles: Some(vec!["default".into()]),
        config: Some(config),
        source: Some(SnapshotSource {
            project: project.into(),
            instance: prep.into(),
            snapshot: seal.into(),
        }),
        ..InstanceRequest::new(project, name, 600, InstanceState::Stopped)
            .map_err(incus::incus_error)?
    })
    .map_err(incus::incus_error)?;
    ensure_release_isolated_from_pkg_cache(socket, project, name)
}

/// Reserves `ip` on the release's `eth0` ([`incus::pin_address`]). Refuses if a different IP is already
/// pinned.
pub(super) fn pin_address(
    socket: Option<&str>,
    project: &str,
    name: &str,
    ip: &str,
) -> Result<(), ActionError> {
    match incus::pin_address(socket, project, name, ip)? {
        None => Ok(()),
        Some(_) => Err(ActionError::from("release.container_address_changed")
            .with_code("release.container_address_changed")),
    }
}

/// Gracefully stops `name`, falling back to a forced stop if the guest ignores shutdown, and verifies it reads back
/// stopped ([`orbit_incus::instance_ensure`]).
fn stop_release(socket: Option<&str>, project: &str, name: &str) -> Result<(), ActionError> {
    let order = InstanceRequest {
        socket: Socket::from(socket),
        ..InstanceRequest::new(project, name, 180, InstanceState::Stopped)
            .map_err(incus::incus_error)?
    };
    orbit_incus::instance_ensure(&order)
        .map(drop)
        .map_err(|f| match f.code {
            "incus.readback_mismatch" => ActionError::from("release.container_not_stopped")
                .with_code("release.container_not_stopped"),
            _ => ActionError::from_parts(f.to_string(), Some(f.code.into()), None),
        })
}

/// Deletes a release container through `orbit-incus`: stops it if running, detaches any custom volume
/// devices (`orbit-incus` refuses to delete an instance while a custom volume is attached), then deletes it.
pub(super) fn delete_container(
    socket: Option<&str>,
    project: &str,
    name: &str,
) -> Result<(), ActionError> {
    let read = orbit_incus::instance_read(&InstanceQuery {
        socket: Socket::from(socket),
        ..InstanceQuery::new(project, name, 30).map_err(incus::incus_error)?
    })
    .map_err(incus::incus_error)?;
    let orbit_incus::InstanceRead::Present { status, .. } = read else {
        return Ok(());
    };
    if status != "Stopped" {
        orbit_incus::instance_ensure(&InstanceRequest {
            socket: Socket::from(socket),
            force: true,
            ..InstanceRequest::new(project, name, 180, InstanceState::Stopped)
                .map_err(incus::incus_error)?
        })
        .map_err(incus::incus_error)?;
    }
    for device in [
        "shared",
        "workspace",
        "workspace-stage",
        instances::PKG_CACHE_DEVICE,
    ] {
        orbit_incus::device_ensure(&DeviceRequest {
            project: project.into(),
            instance: name.into(),
            device: device.into(),
            state: State::Absent,
            timeout_ms: 60_000,
            socket: socket.map(str::to_owned),
            ..DeviceRequest::default()
        })
        .map_err(incus::incus_error)?;
    }
    Ok(orbit_incus::instance_ensure(&InstanceRequest {
        socket: Socket::from(socket),
        force: true,
        ..InstanceRequest::new(project, name, 300, InstanceState::Absent)
            .map_err(incus::incus_error)?
    })
    .map(drop)
    .map_err(incus::incus_error)?)
}

/// Makes the Instance's custom volume on the releases pool, once. Answers its name.
pub fn ensure_volume(s: &Settings, id: u64) -> Result<String, ActionError> {
    let name = volume_name(id);
    orbit_incus::volume_ensure(&VolumeRequest {
        project: project(s),
        pool: instances::pool(s, FLAVOR),
        name: name.clone(),
        timeout_ms: 120_000,
        ..VolumeRequest::default()
    })
    .map_err(incus::incus_error)?;
    Ok(name)
}

/// Every release container, the Instance's own ACL, the volume, the mirror and the node's files of the Instance.
pub fn destroy(s: &Settings, id: u64) -> Result<Value, ActionError> {
    let project = project(s);
    let release = format!("instance-{id}-");
    let mut removed = Vec::new();
    for name in Local::default()
        .instance_names(&project, Instant::now() + Duration::from_secs(60))
        .map_err(incus::incus_error)?
    {
        let mine = name == prep_name(id)
            || name.strip_prefix(&release).is_some_and(|rest| {
                rest.len() == 12 && rest.bytes().all(|b| b.is_ascii_hexdigit())
            });
        if mine {
            delete_container(None, &project, &name)?;
            if name == prep_name(id) {
                super::super::power::discard_preparation(s, id)?;
            } else {
                super::super::power::discard_release(s, &name)?;
            }
            removed.push(name);
        }
    }
    // Every container that named the Instance's own ACL is gone, so it goes too.
    orbit_incus::acl_ensure(&AclRequest {
        project: "default".into(),
        name: access::instance_acl(s, id),
        state: State::Absent,
        timeout_ms: 60_000,
        ..AclRequest::default()
    })
    .map_err(incus::incus_error)?;
    let pool = instances::pool(s, FLAVOR);
    let volume = volume_name(id);
    // Its data goes with the Instance; no snapshot or backup of it is ever taken.
    orbit_incus::volume_ensure(&VolumeRequest {
        project: project.clone(),
        pool: pool.clone(),
        name: volume.clone(),
        state: State::Absent,
        timeout_ms: 300_000,
        ..VolumeRequest::default()
    })
    .map_err(incus::incus_error)?;
    // Clean up any split-deploy staging or per-release CoW workspace volumes for this Instance.
    let stage_vol = super::split::staging_volume_name(id);
    let ws_prefix = format!("workspace-{id}-");
    orbit_incus::volume_ensure(&VolumeRequest {
        project: project.clone(),
        pool: pool.clone(),
        name: stage_vol,
        state: State::Absent,
        with_snapshots: true,
        timeout_ms: 300_000,
        ..VolumeRequest::default()
    })
    .map_err(incus::incus_error)?;
    for vol in Local::default()
        .volume_names(&project, &pool, Instant::now() + Duration::from_secs(60))
        .map_err(incus::incus_error)?
    {
        if vol.starts_with(&ws_prefix) {
            orbit_incus::volume_ensure(&VolumeRequest {
                project: project.clone(),
                pool: pool.clone(),
                name: vol,
                state: State::Absent,
                with_snapshots: true,
                timeout_ms: 300_000,
                ..VolumeRequest::default()
            })
            .map_err(incus::incus_error)?;
        }
    }
    // Withdraw any private-LAN firewall rules opened for this Instance's split worker services.
    crate::executor::firewall::remove_lan_peers_with_prefix(
        s,
        &super::split::split_lan_peer_prefix(id),
    )?;
    // Its sites answer 503 until the Gateway withdraws them; the node forgets the release.
    let caddy = crate::executor::roles::caddy::node(s);
    orbit_caddy::block_on(caddy.switch_release(id, None))??;
    let paths = Paths::new(s, id);
    for dir in [paths.root, PathBuf::from(mirror(s, id))] {
        match fs::remove_dir_all(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("remove {}: {e}", dir.display()).into()),
        }
    }
    Ok(json!({"removed": removed, "volume": volume}))
}

fn mirror(s: &Settings, id: u64) -> String {
    format!("{}/release-repositories/{id}.git", s.lib())
}

/// Reports the host, pool and cgroup measurements that the Gateway uses to admit a deploy.
pub fn capacity_read(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let id = params["instance_id"]
        .as_u64()
        .filter(|i| *i > 0)
        .ok_or("params.instance_id is required")?;
    let figures = capacity_figures(&ctx.roles, id)
        .map_err(|e| ActionError::coded("deployment.node_capacity", format_args!("{e}")))?;
    serde_json::to_value(figures).map_err(|e| ActionError::from(e.to_string()))
}

fn capacity_figures(s: &Settings, id: u64) -> Result<Capacity, ActionError> {
    let meminfo = fs::read_to_string("/proc/meminfo").map_err(|e| e.to_string())?;
    let mem_available = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))
        .and_then(|value| value.split_whitespace().next()?.parse::<u64>().ok())
        .and_then(|kb| kb.checked_mul(1024))
        .ok_or("cannot read MemAvailable from /proc/meminfo")?;
    let pool = instances::pool(s, FLAVOR);
    let space = Local::default()
        .pool_space(&pool, Instant::now() + Duration::from_secs(30))
        .map_err(incus::incus_error)?;
    let paths = Paths::new(s, id);
    let inventory: Inventory =
        read_json(&paths.private.join("inventory.json"))?.unwrap_or_default();
    let project = project(s);
    let preparation_name = prep_name(id);
    let preparation = match incus::instance(&project, &preparation_name)? {
        Some(container) => container_memory(&project, &preparation_name, &container.status)?,
        None => None,
    };
    let (live, live_build_bytes) = match &inventory.live {
        Some(sha) => {
            let name = release_name(id, sha);
            let container = incus::instance(&project, &name)?
                .ok_or_else(|| format!("the live release {name} is missing"))?;
            let memory = container_memory(&project, &name, &container.status)?;
            let record: Record = read_json(&paths.private.join(format!("{name}.json")))?
                .ok_or_else(|| format!("the live release {name} has no build record"))?;
            (memory, Some(record.build_bytes))
        }
        None => (None, None),
    };
    Ok(Capacity {
        mem_available,
        pool: Pool {
            total: space.total,
            used: space.used,
        },
        preparation,
        live,
        live_build_bytes,
    })
}

fn container_memory(
    project: &str,
    name: &str,
    status: &str,
) -> Result<Option<Memory>, ActionError> {
    if status == "Stopped" {
        return Ok(None);
    }
    let group = PathBuf::from(format!("/sys/fs/cgroup/lxc.payload.{project}_{name}"));
    read_memory(&group)
        .map(Some)
        .map_err(|e| format!("cannot measure {name}: {e}").into())
}

fn read_memory(group: &Path) -> Result<Memory, String> {
    let read =
        |file: &str| fs::read_to_string(group.join(file)).map_err(|e| format!("{file}: {e}"));
    let counter = |file: &str| {
        read(file)?
            .trim()
            .parse::<u64>()
            .map_err(|e| format!("{file}: {e}"))
    };
    let stat = read("memory.stat")?;
    let stat_of = |key: &str| {
        stat.lines()
            .find_map(|line| {
                line.strip_prefix(key)?
                    .strip_prefix(' ')?
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .ok_or_else(|| format!("cannot read {key} from memory.stat"))
    };
    Ok(Memory {
        current: counter("memory.current")?,
        active_file: stat_of("active_file")?,
        inactive_file: stat_of("inactive_file")?,
        swap: counter("memory.swap.current")?,
    })
}

/// One production Instance's release containers and files, for one action.
pub struct Node<'a> {
    ctx: &'a Context,
    id: u64,
    project: String,
    paths: Paths,
    plan: Option<&'a ReleaseParams>,
    /// Origin fetch spawned when preparation wakes so the GitHub round-trip overlaps container resume/boot.
    pending_fetch: Option<std::thread::JoinHandle<Result<Option<String>, String>>>,
    /// Whether stale step records in [`RELEASE_STEP_RECORDS`] have already been pruned during this deploy.
    step_records_pruned: bool,
}

impl Drop for Node<'_> {
    /// Joins an origin fetch that an early error left running, so no detached `git fetch` keeps writing the mirror after
    /// the release lock is gone.
    fn drop(&mut self) {
        if let Some(handle) = self.pending_fetch.take()
            && let Err(error) = handle.join().map_err(|_| "fetch thread panicked")
        {
            tracing::warn!(instance = self.id, error, "abandoned origin fetch failed");
        }
    }
}

impl<'a> Node<'a> {
    pub fn new(
        ctx: &'a Context,
        id: u64,
        plan: Option<&'a ReleaseParams>,
    ) -> Result<Self, ActionError> {
        let paths = Paths::new(&ctx.roles, id);
        paths.make()?;
        Ok(Self {
            ctx,
            id,
            project: project(&ctx.roles),
            paths,
            plan,
            pending_fetch: None,
            step_records_pruned: false,
        })
    }

    /// The releases project and the container the live link names.
    pub fn live_container(&mut self) -> Result<Option<(String, String)>, ActionError> {
        Ok(self
            .live_link()?
            .map(|sha| (self.project.clone(), format!("instance-{}-{sha}", self.id))))
    }

    fn queue_schedule_runs(&mut self, parked: &str) -> Result<(), ActionError> {
        let live = self
            .live_link()?
            .map(|sha| self.name(&sha))
            .filter(|name| name != parked);
        Ok(schedules::runs::drain_stopped(
            self.ctx,
            self.s(),
            &self.project,
            parked,
            self.id,
            live.as_deref(),
        )?)
    }

    /// The Instance's release lock (`.release/lock`), held for the whole action.
    pub fn lock(&self) -> Result<Lock, ActionError> {
        lock(&self.paths.private.join("lock"))
    }

    /// The node's files of the Instance.
    pub(super) fn paths(&self) -> &Paths {
        &self.paths
    }

    pub(super) fn s(&self) -> &Settings {
        &self.ctx.roles
    }

    pub(super) fn id(&self) -> u64 {
        self.id
    }

    pub(super) fn project_name(&self) -> &str {
        &self.project
    }

    /// Thaws `sha` through [`Releases::resume`] when it is `Frozen` (sleeping), leaving `Running`,
    /// `Stopped`, and absent containers untouched.
    pub(super) fn thaw_if_frozen(&mut self, sha: &str) -> Result<(), ActionError> {
        if is_frozen_status(self.status(&self.name(sha))?.as_deref()) {
            self.resume(sha)?;
        }
        Ok(())
    }

    /// Waits for the Schedule runs that started in `sha` before its timers stopped, then queues the run reports it
    /// still holds, without stopping the release: a quiesced worker keeps its exposed services serving.
    pub(super) fn drain_schedule_runs(&mut self, sha: &str) -> Result<(), ActionError> {
        let name = self.name(sha);
        if self.status(&name)?.as_deref() == Some("Running") {
            let pattern = format!("{}-schedule-*.service", self.s().prefix);
            wait_schedule_runs(
                &name,
                SCHEDULE_DRAIN_TIMEOUT,
                SCHEDULE_DRAIN_POLL,
                || active_schedule_runs(&self.project, &name, &pattern),
                &orbit_host::NodeSystem::new(),
            )?;
        }
        self.queue_schedule_runs(&name)
    }

    fn plan(&self) -> Result<&'a ReleaseParams, ActionError> {
        self.plan
            .ok_or_else(|| "this action has no release plan".into())
    }

    pub(super) fn prep(&self) -> String {
        prep_name(self.id)
    }

    pub(super) fn name(&self, sha: &str) -> String {
        release_name(self.id, sha)
    }

    fn sha(&self) -> Result<&'a str, ActionError> {
        Ok(&self.plan()?.commit)
    }

    fn operation(&self) -> Result<&'a str, ActionError> {
        Ok(&self.plan()?.operation)
    }

    fn record_path(&self, sha: &str) -> PathBuf {
        self.paths.private.join(format!("{}.json", self.name(sha)))
    }

    pub(super) fn web_unit(&self) -> String {
        format!("{}-frankenphp.service", self.s().prefix)
    }

    /// Worker-side `instance.release_read`: reports `{live, old, artifact, exposed_services}` from
    /// `inventory.json`, `live` symlink, and `<container>.json` without checking Caddy upstreams.
    pub(super) fn worker_readback(&mut self) -> Result<Value, ActionError> {
        let inventory = Releases::inventory(self)?;
        if Releases::live_link(self)?.as_deref() != inventory.live.as_deref().map(short) {
            return Err(ActionError::coded(
                "deployment.selection_invalid",
                "the node's live link changed",
            ));
        }
        let (artifact, exposed_services) = match &inventory.live {
            Some(live) => {
                let record = Releases::record(self, live)?;
                let artifact = match record.as_ref() {
                    Some(rec) => Some(rec.artifact.clone()),
                    None => Some(Releases::artifact(self, live)?),
                };
                let exposed = record.map(|rec| rec.exposed_services).unwrap_or_default();
                (artifact, exposed)
            }
            None => (None, Vec::new()),
        };
        Ok(json!({
            "live": inventory.live,
            "old": inventory.old,
            "artifact": artifact,
            "exposed_services": exposed_services,
        }))
    }

    /// Writes the Gateway's `.env` into the live release and refreshes its runtime (Orbit's production `env:sync`): when
    /// the release caches its configuration, `php artisan config:cache` again as `agent`; when `role` is not
    /// [`ReleaseRole::Worker`], the web server reloads (a fresh PHP worker reads the new values); and the running
    /// Processes in `restart` restart. Answers the live commit, whether the cache was built, and the restarted units.
    pub fn sync_environment(
        &mut self,
        lock: Lock,
        application: &str,
        environment: &str,
        restart: &[String],
        role: ReleaseRole,
    ) -> Result<Value, ActionError> {
        self.sync_environment_with(
            lock,
            super::super::ensure_live_awake,
            Self::status,
            |node, name| node.refresh_environment(name, application, environment, restart, role),
        )
    }

    fn sync_environment_with(
        &mut self,
        lock: Lock,
        wake: impl FnOnce(&Context, u64, &Live) -> Result<(), String>,
        status: impl FnOnce(&Self, &str) -> Result<Option<String>, ActionError>,
        refresh: impl FnOnce(&Self, &str) -> Result<(bool, Vec<String>), ActionError>,
    ) -> Result<Value, ActionError> {
        let live = Releases::inventory(self)?.live.ok_or_else(|| {
            ActionError::coded(
                "env.runtime_refresh_failed",
                "the Instance has no live release",
            )
        })?;
        let target = Live::new(lock, self.project.clone(), self.name(&live));
        wake(self.ctx, self.id, &target)?;
        if status(self, &target.name)?.as_deref() != Some("Running") {
            return Err(ActionError::coded(
                "process.target_inactive",
                "the live release is not running",
            ));
        }
        let (cache, restarted) = refresh(self, &target.name)?;
        Ok(json!({
            "live": live,
            "runtime": if cache { "refreshed" } else { "uncached" },
            "restarted": restarted,
        }))
    }

    fn refresh_environment(
        &self,
        name: &str,
        application: &str,
        environment: &str,
        restart: &[String],
        role: ReleaseRole,
    ) -> Result<(bool, Vec<String>), ActionError> {
        let failed =
            |stage| ActionError::coded("env.runtime_refresh_failed", format_args!("{stage}"));
        let client = Local::default();
        incus::publish_release_env(
            &client,
            &self.project,
            name,
            &format!("{application}/.env"),
            environment.as_bytes(),
        )?;
        let cached = format!("{application}/bootstrap/cache/config.php");
        let check_cache = || failed("cannot check the release configuration cache");
        let cached = FilePath::new(&self.project, name, &cached).map_err(|_| check_cache())?;
        let cache = match client.stat_file(cached, Instant::now() + Duration::from_secs(30)) {
            Ok(None) => false,
            Ok(Some(info)) if info.kind == FileKind::File => true,
            _ => return Err(check_cache()),
        };
        refresh_environment_commands(
            application,
            &self.web_unit(),
            cache,
            restart,
            role,
            |cwd, secs, argv| incus::exec_private(&client, &self.project, name, cwd, secs, argv),
        )
    }

    pub(super) fn sh(
        &self,
        name: &str,
        secs: u64,
        script: &str,
        args: &[&str],
    ) -> Result<String, ActionError> {
        let mut argv = vec!["bash", "-euc", script, "bash"];
        argv.extend_from_slice(args);
        Ok(exec(&self.project, name, secs, &argv)?)
    }

    pub(super) fn config_set(&self, name: &str, pairs: &[(&str, &str)]) -> Result<(), ActionError> {
        config_ensure_pairs(None, &self.project, name, pairs)
    }

    pub(super) fn status(&self, name: &str) -> Result<Option<String>, ActionError> {
        Ok(incus::instance(&self.project, name)?.map(|c| c.status))
    }

    /// Starts `name` (masking `systemd-networkd-wait-online.service` if stopped) and waits for its systemd; `degraded` counts as up.
    pub(super) fn start(&self, name: &str) -> Result<(), ActionError> {
        Ok(start_container(&self.project, name, None)?)
    }

    /// Atomically updates `<production>/<id>/live` symlink without touching Caddy.
    pub(super) fn set_live_link(&self, live: Option<&str>) -> Result<(), ActionError> {
        let path = self.paths.root.join("live");
        match live {
            None => match fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(format!("remove the live link: {e}").into()),
            },
            Some(sha) => {
                let next = self.paths.root.join(".live.next");
                let _ = fs::remove_file(&next);
                symlink(self.name(sha), &next).map_err(|e| format!("link: {e}"))?;
                fs::rename(&next, &path).map_err(|e| format!("link: {e}"))?;
            }
        }
        Ok(File::open(&self.paths.root)
            .and_then(|d| d.sync_all())
            .map_err(|e| e.to_string())?)
    }

    /// Installs `Access`, `.env`, FrankenPHP Caddyfile, and `orbit-frankenphp.service` into `name`
    /// (without Processes or Schedules). Used by both combined `install` and split web deploys.
    pub(super) fn install_web_in(
        &self,
        name: &str,
        access_cfg: &super::super::attach::Access,
        application: &str,
        environment: &str,
        web: &Web,
    ) -> Result<(), ActionError> {
        let s = self.s();
        attach::converge(s, self.id, &self.project, name, access_cfg)?;
        push_file(
            &self.project,
            name,
            &format!("{application}/.env"),
            AGENT_UID,
            APP_GID,
            "0640",
            environment.as_bytes(),
        )?;
        let rt = super::super::runtime(&self.project, name)?;
        let path = instances::path_for(s, &rt);
        let php_bin = instances::web_bin(s, &rt);
        let n = Names {
            prefix: &s.prefix,
            path: &path,
            php_bin: &php_bin,
        };
        let proxy = bridge_gateway(s)?;
        push_file(
            &self.project,
            name,
            &n.web_config(),
            0,
            0,
            "0644",
            render::web_config(web, &proxy, render::Mode::Production)?.as_bytes(),
        )?;
        let web_unit_changed = incus::push_file_changed(
            &self.project,
            name,
            &format!("/etc/systemd/system/{}", n.web_unit()),
            0,
            0,
            "0644",
            render::web_unit(&n, web).as_bytes(),
        )?;
        // Preparation never starts FrankenPHP itself (its clones boot fresh systemd), so only a
        // live/old/web release container needs daemon-reload when the unit file changed.
        if web_unit_changed && name != self.prep() {
            exec(&self.project, name, 60, &["systemctl", "daemon-reload"])?;
        }
        Ok(())
    }

    /// Installs `Access`, `.env`, Processes, and Schedules into `name` while skipping FrankenPHP
    /// Caddyfile & `orbit-frankenphp.service`. Used by split worker preparation.
    pub(super) fn install_worker_in(
        &self,
        name: &str,
        access_cfg: &super::super::attach::Access,
        application: &str,
        environment: &str,
        processes: &[Value],
        schedules: &[orbit_proto::ScheduleDefinition],
    ) -> Result<Vec<Unit>, ActionError> {
        let s = self.s();
        attach::converge(s, self.id, &self.project, name, access_cfg)?;
        push_file(
            &self.project,
            name,
            &format!("{application}/.env"),
            AGENT_UID,
            APP_GID,
            "0640",
            environment.as_bytes(),
        )?;
        let rt = super::super::runtime(&self.project, name)?;
        let path = instances::path_for(s, &rt);
        let container = Container::new(self.project.clone(), name.to_owned());
        let installed =
            processes::install_release_definitions(self.ctx, &container, self.id, processes)?;
        let mut units = Vec::new();
        for (spec, done) in processes
            .iter()
            .zip(installed["installed"].as_array().into_iter().flatten())
        {
            units.push(Unit {
                name: done["unit"].as_str().unwrap_or_default().to_owned(),
                running: spec["start"].as_bool() == Some(true),
            });
        }
        let timers = schedules::install_release_definitions(
            &self.project,
            name,
            &s.prefix,
            &path,
            schedules,
        )?;
        units.extend(
            timers
                .into_iter()
                .map(|(name, running)| Unit { name, running }),
        );
        Ok(units)
    }

    /// The `.env`, FrankenPHP's configuration and unit, the Processes and the Schedules' timers (installed stopped and
    /// disabled) in `name`. Answers the units and whether each runs in the live release.
    fn install(&self, name: &str) -> Result<Vec<Unit>, ActionError> {
        let p = self.plan()?;
        let s = self.s();
        self.install_web_in(name, &p.access, &p.application, &p.environment, &p.web)?;
        let rt = super::super::runtime(&self.project, name)?;
        let path = instances::path_for(s, &rt);
        let container = Container::new(self.project.clone(), name.to_owned());
        let installed =
            processes::install_release_definitions(self.ctx, &container, self.id, &p.processes)?;
        let mut units = Vec::new();
        for (spec, done) in p
            .processes
            .iter()
            .zip(installed["installed"].as_array().into_iter().flatten())
        {
            units.push(Unit {
                name: done["unit"].as_str().unwrap_or_default().to_owned(),
                running: spec["start"].as_bool() == Some(true),
            });
        }
        // The Schedules' timers, installed disabled: the switch starts the enabled ones in the release that serves.
        let timers = schedules::install_release_definitions(
            &self.project,
            name,
            &s.prefix,
            &path,
            &p.schedules,
        )?;
        units.extend(
            timers
                .into_iter()
                .map(|(name, running)| Unit { name, running }),
        );
        Ok(units)
    }

    /// Brings `sha` from the node's mirror into preparation's workspace, as Orbit's guest checkout: fresh index, every
    /// untracked file but the warm dependency folders gone, a hard reset to the commit.
    pub(super) fn checkout_for(
        &mut self,
        sha: &str,
        repository_url: &str,
        branch: &str,
        source_token: Option<&str>,
        application: &str,
    ) -> Result<(), ActionError> {
        let pending_fetch = self.pending_fetch.take();
        let mirror = mirror(self.s(), self.id);
        let fetched = match pending_fetch {
            Some(handle) => handle.join().map_err(|_| {
                ActionError::coded("deployment.fetch_failed", "fetch thread panicked")
            })?,
            None => fetch(&mirror, repository_url, branch, true, source_token),
        };
        let head = fetched
            .map_err(|e| ActionError::coded("deployment.fetch_failed", format_args!("{e}")))?
            .ok_or("the origin has no such branch")?;
        let refname = format!("refs/heads/{branch}");
        if !mirror_has_first_parent(&mirror, branch, sha)? {
            return Err(ActionError::coded(
                "deployment.commit_not_on_branch",
                format_args!("{sha} is not on {branch}'s first-parent chain (head {head})"),
            ));
        }
        let prep = self.prep();
        let state_out = as_agent(
            &self.project,
            &prep,
            WORKSPACE,
            60,
            &[],
            &["bash", "-euc", &prep_git_state_script(), "bash", sha],
        )
        .unwrap_or_default();
        let prep_state = parse_prep_git_state(&state_out);
        let needs_bundle = prep_state != PrepGitState::HasCommit;
        if needs_bundle {
            let system = orbit_git::NodeSystem::new();
            let exclude = match &prep_state {
                PrepGitState::Head(prep_head)
                    if mirror_holds(&system, &mirror, prep_head).unwrap_or(false) =>
                {
                    vec![prep_head.clone()]
                }
                _ => Vec::new(),
            };
            let bundle = format!("/tmp/{prep}-{}.bundle", std::process::id());
            let input = orbit_git::BundleInput::new(&mirror, &refname, &bundle)
                .map_err(git_error)?
                .excluding(exclude)
                .map_err(git_error)?;
            let made = orbit_git::bundle_ensure(&system, &input).map_err(git_error);
            let pushed = made.and_then(|_| {
                incus::push_node_file(
                    &self.project,
                    &prep,
                    &bundle,
                    "/tmp/release.bundle",
                    (AGENT_UID, AGENT_UID, "0600"),
                )
            });
            let _ = fs::remove_file(&bundle);
            pushed?;
        }
        let rel = application
            .strip_prefix(WORKSPACE)
            .map(|r| r.trim_start_matches('/'))
            .unwrap_or_default();
        let script = checkout_script(needs_bundle);
        let done = as_agent(
            &self.project,
            &prep,
            WORKSPACE,
            600,
            &[],
            &["bash", "-euc", &script, "bash", branch, sha, rel],
        );
        if needs_bundle {
            incus::remove_file(&self.project, &prep, "/tmp/release.bundle")?;
        }
        done.map(drop).map_err(|e| {
            ActionError::coded("deployment.step_failed", format_args!("checkout: {e}"))
        })
    }

    fn checkout(&mut self, sha: &str) -> Result<(), ActionError> {
        let p = self.plan()?;
        self.checkout_for(
            sha,
            &p.repository_url,
            &p.branch,
            p.source_token.as_deref(),
            &p.application,
        )
    }

    /// Each shared path becomes a link into `/srv/shared`, seeded once from the checkout; a Laravel
    /// application with a shared `storage` gets its standard `storage/*` subdirectories and
    /// `public/storage` symlink even on a split web node whose staged workspace omitted `/storage`.
    pub(super) fn shared_links_in(
        &self,
        container: &str,
        application: &str,
        shared_paths: &[String],
    ) -> Result<(), ActionError> {
        let mut args = vec![application];
        args.extend(shared_paths.iter().map(String::as_str));
        self.sh(container, 300, SHARED_LINKS_SCRIPT, &args)
            .map(drop)
    }

    fn shared_links(&self) -> Result<(), ActionError> {
        let p = self.plan()?;
        self.shared_links_in(&self.prep(), &p.application, &p.shared_paths)
    }

    pub(super) fn wake_preparation_for(
        &mut self,
        op: &str,
        repository_url: &str,
        branch: &str,
        source_token: Option<&str>,
        runtime: Option<&instances::Selection>,
    ) -> Result<(), ActionError> {
        if self.pending_fetch.is_none() {
            let mirror = mirror(self.s(), self.id);
            let url = repository_url.to_owned();
            let branch = branch.to_owned();
            let token = source_token.map(str::to_owned);
            self.pending_fetch = Some(std::thread::spawn(move || {
                fetch(&mirror, &url, &branch, true, token.as_deref())
            }));
        }
        let prep = self.prep();
        let pool = instances::pool(self.s(), FLAVOR);
        let resumed = match self.status(&prep)?.as_deref() {
            Some("Frozen" | "Stopped" | "Running") => {
                match super::super::power::resume_preparation(self.s(), self.id) {
                    Ok(receipt) => {
                        tracing::info!(
                            instance = self.id,
                            restore = %receipt.restore,
                            pages_read = receipt.pages_read,
                            restore_us = receipt.restore_us,
                            total_us = receipt.total_us,
                            "resumed preparation container"
                        );
                        true
                    }
                    Err(error) if error == "instance.container_stopped" => false,
                    Err(error) => return Err(error.into()),
                }
            }
            _ => false,
        };
        let pkg_cache = instances::pkg_cache_volume(self.s());
        instances::ensure_pkg_cache_volume_for_pool(None, &self.project, &pool, &pkg_cache, false)?;
        instances::ensure_prepare_profile(None, &self.project, &pool, &pkg_cache)?;
        ensure_preparation_container(None, &self.project, &pool, self.id, op, || {
            Ok(create_from_image(
                self.s(),
                FLAVOR,
                &prep,
                Some(vec!["default".into(), instances::PREPARE_PROFILE.into()]),
            )
            .map(drop)?)
        })?;
        let selection = runtime
            .cloned()
            .unwrap_or_else(instances::default_selection);
        super::super::record_selection(self.s(), FLAVOR, &self.project, &prep, &selection)?;
        if !resumed {
            start_container(&self.project, &prep, None)?;
        }
        instances::converge_vp_home(&self.s().prefix, &self.project, &prep)?;
        instances::prepare_pkg_cache(&self.project, &prep);
        Ok(())
    }

    pub(super) fn run_step_for(
        &self,
        container: &str,
        instance_name: &str,
        application: &str,
        mount: StepMount,
        step: &Step,
    ) -> Result<(), ActionError> {
        super::super::step_command::StepCommand {
            id: self.id,
            instance_name: Some(instance_name),
            application,
            dev_env: None,
            pkg_cache: mount == StepMount::WithPkgCache,
            // A release's containers keep no build output.
            log: None,
        }
        .run(
            &self.project,
            container,
            step.timeout_seconds,
            &step.command,
        )
        .map_err(|error| error.to_string().into())
    }

    pub(super) fn digest_for(&self, application: &str) -> Result<String, ActionError> {
        let name = self.prep();
        let rel = application
            .strip_prefix(WORKSPACE)
            .map(|r| r.trim_start_matches('/'))
            .unwrap_or_default();
        let head = as_agent(
            &self.project,
            &name,
            WORKSPACE,
            60,
            &[],
            &["/bin/sh", "-ec", &head_script()],
        )
        .map_err(|e| ActionError::coded("deployment.step_failed", format_args!("digest: {e}")))?;
        let head = head.trim();
        if !matches!(head.len(), 40 | 64) || !head.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ActionError::coded(
                "deployment.step_failed",
                "digest: the workspace has no commit",
            ));
        }
        let hex = self.sh(&name, 600, DIGEST_SCRIPT, &[WORKSPACE, rel, head])?;
        Ok(format!("sha256:{}", hex.trim()))
    }

    pub(super) fn clone_candidate_for(
        &self,
        sha: &str,
        op: &str,
        artifact: &str,
    ) -> Result<(), ActionError> {
        let prep = self.prep();
        let name = self.name(sha);
        let seal = format!("built-{op}");
        let target = format!("instance-{}", self.id);
        let identity = [
            (format!("{KEY}target"), target.as_str()),
            (format!("{KEY}operation"), op),
            (format!("{KEY}commit"), sha),
            (format!("{KEY}artifact"), artifact),
        ];
        if incus::instance(&self.project, &name)?.is_none() {
            let held = incus::instance(&self.project, &prep)?.ok_or_else(|| {
                ActionError::coded("deployment.selection_invalid", "preparation is gone")
            })?;
            if !held.snapshots.contains(&seal) {
                if held.status != "Running"
                    || held
                        .config
                        .get(&format!("{KEY}operation"))
                        .map(String::as_str)
                        != Some(op)
                {
                    return Err(ActionError::coded(
                        "deployment.selection_invalid",
                        "preparation changed",
                    ));
                }
                let pairs: Vec<(&str, &str)> =
                    identity.iter().map(|(k, v)| (k.as_str(), *v)).collect();
                self.config_set(&prep, &pairs)?;
                snapshot(&self.project, &prep, &seal, orbit_incus::State::Present)?;
            }
            clone_release_from_snapshot(None, &self.project, &prep, &seal, &name)?;
        }
        let held = incus::instance(&self.project, &name)?.ok_or("the candidate is gone")?;
        check_candidate_identity(&held, &identity)?;
        if held.config.get(&format!("{KEY}role")).map(String::as_str) != Some("candidate") {
            self.config_set(&name, &[(&format!("{KEY}role"), "candidate")])?;
        }
        if held.status != "Running" {
            ensure_release_isolated_from_pkg_cache(None, &self.project, &name)?;
            let first_start = !held.config.contains_key("volatile.last_state.power");
            if first_start {
                own_machine_id(&self.project, &name)?;
            }
            start_container(
                &self.project,
                &name,
                first_start.then_some((self.project.as_str(), prep.as_str())),
            )?;
        }
        if incus::instance(&self.project, &prep)?.is_some_and(|p| p.snapshots.contains(&seal)) {
            snapshot(&self.project, &prep, &seal, orbit_incus::State::Absent)?;
        }
        Ok(())
    }

    pub(super) fn ready_check_in(
        &self,
        sha: &str,
        application: &str,
        check_links: LinkCheck,
        health_path: &str,
        routes: &[super::RouteSpec],
    ) -> Result<String, ActionError> {
        let name = self.name(sha);
        let web = self.web_unit();
        let check_flag = match check_links {
            LinkCheck::Verify => "1",
            LinkCheck::Skip => "0",
        };
        if let Err(err) = self.sh(
            &name,
            120,
            READY_CHECK_SCRIPT,
            &[sha, application, check_flag, &web],
        ) {
            let text = err.to_string();
            if text.contains("READY_ERR:revision") {
                return Err(ActionError::coded(
                    "deployment.selection_invalid",
                    "different revision in the candidate",
                ));
            }
            if text.contains("READY_ERR:storage_link") {
                return Err(ActionError::coded(
                    "deployment.not_ready",
                    "the candidate's public storage link does not resolve",
                ));
            }
            if text.contains("READY_ERR:php_ext") {
                return Err(ActionError::coded(
                    "deployment.not_ready",
                    "the release loads PCOV or the PHP Data Bridge",
                ));
            }
            if text.contains("READY_ERR:web_inactive") {
                wait_active(&self.project, &name, std::slice::from_ref(&web))
                    .map_err(|e| ActionError::coded("deployment.not_ready", format_args!("{e}")))?;
            } else {
                return Err(err);
            }
        }
        let ip = address(&self.project, &name)?;
        pin_address(None, &self.project, &name, &ip)?;
        probe_ready(
            &orbit_host::NodeSystem::new(),
            &ip,
            health_path,
            routes,
            Duration::from_secs(60),
        )?;
        Ok(ip)
    }

    /// The Fleet Root CA certificate a check of the Instance's private Routes trusts, when it has one.
    pub(super) fn fleet_root(&self, routes: &[super::RouteSpec]) -> Option<String> {
        if !routes.iter().any(|r| r.publication == "private") {
            return None;
        }
        Some(crate::executor::roles::caddy::fleet_root(self.s()))
    }

    fn unit_names(units: &[Unit]) -> Vec<String> {
        units.iter().map(|u| u.name.clone()).collect()
    }
}

/// Runs the container commands of `instance.release_environment` once `.env` has been written and
/// `config.php` presence has been checked. Extracted so unit tests can assert that
/// [`ReleaseRole::Worker`] skips reloading FrankenPHP while still restarting Processes.
fn refresh_environment_commands(
    application: &str,
    web_unit: &str,
    cache: bool,
    restart: &[String],
    role: ReleaseRole,
    mut run: impl FnMut(&str, u64, &[&str]) -> Result<Vec<u8>, String>,
) -> Result<(bool, Vec<String>), ActionError> {
    use orbit_proto::release_limits as limits;
    let failed = |stage| ActionError::coded("env.runtime_refresh_failed", format_args!("{stage}"));
    if cache {
        run(
            application,
            limits::CONFIG_CACHE.as_secs(),
            &[
                "runuser",
                "-u",
                "agent",
                "--",
                "php",
                "artisan",
                "config:cache",
                "--no-interaction",
            ],
        )
        .map_err(|_| failed("cannot rebuild the release configuration cache"))?;
    }
    if role != ReleaseRole::Worker {
        // The web unit has no `ExecReload=`, so this restarts it and counts as a start.
        attach::restart_changed(
            "reload-or-restart",
            limits::WEB_RELOAD.as_secs(),
            &[web_unit.to_owned()],
            |secs, argv| run("/", secs, argv),
        )
        .map_err(|_| failed("cannot reload the release web server"))?;
    }
    let mut restarted = Vec::new();
    for unit in restart {
        let active = run(
            "/",
            limits::UNIT_CHECK.as_secs(),
            &["systemctl", "is-active", unit],
        )
        .is_ok_and(|o| o.trim_ascii() == b"active");
        if !active {
            continue;
        }
        attach::restart_changed(
            "restart",
            limits::UNIT_RESTART.as_secs(),
            std::slice::from_ref(unit),
            |secs, argv| run("/", secs, argv),
        )
        .map_err(|_| {
            ActionError::coded(
                "env.runtime_refresh_failed",
                format_args!("cannot restart {unit}"),
            )
        })?;
        restarted.push(unit.clone());
    }
    Ok((cache, restarted))
}

fn readiness_probe_order(
    address: &str,
    health_path: &str,
    domain: &str,
    budget_ms: u64,
) -> ProbeRequest {
    ProbeRequest {
        url: format!("http://{address}:{}{health_path}", render::WEB_PORT),
        status: ProbeStatus::Exact(200),
        budget_ms,
        headers: vec![
            ProbeHeader {
                name: "Host".into(),
                value: domain.into(),
            },
            ProbeHeader {
                name: "X-Forwarded-Proto".into(),
                value: "https".into(),
            },
        ],
        ca: None,
        resolve: None,
    }
}

fn public_probe_order(
    domain: &str,
    port: u16,
    health_path: &str,
    ca: Option<&str>,
    status: ProbeStatus,
    budget_ms: u64,
) -> ProbeRequest {
    ProbeRequest {
        url: format!("https://{domain}:{port}{health_path}"),
        status,
        budget_ms,
        headers: Vec::new(),
        resolve: Some(format!("{domain}:{port}:127.0.0.1")),
        ca: ca.map(str::to_owned),
    }
}

/// Runs Orbit's readiness probe against `address` through [`orbit_host::probe`]: three consecutive rounds where every
/// Route answers an exact HTTP 200 within `window`, at most 5 seconds per request.
fn probe_ready(
    system: &impl orbit_host::System,
    address: &str,
    health_path: &str,
    routes: &[super::RouteSpec],
    window: Duration,
) -> Result<(), ActionError> {
    let deadline = system.now() + window;
    let mut streak = 0;
    let mut last = String::new();
    while system.now() < deadline {
        let mut round = true;
        for r in routes {
            let left_ms =
                u64::try_from(deadline.saturating_duration_since(system.now()).as_millis())
                    .unwrap_or(u64::MAX);
            if left_ms == 0 {
                round = false;
                break;
            }
            let order = readiness_probe_order(address, health_path, &r.domain, left_ms.min(5_000));
            if let Err(failure) = orbit_host::probe_once(system, &order) {
                last = format!("{} ({})", r.domain, failure.detail);
                round = false;
                break;
            }
        }
        streak = if round { streak + 1 } else { 0 };
        if streak >= 3 {
            return Ok(());
        }
        let left = deadline.saturating_duration_since(system.now());
        if left.is_zero() {
            break;
        }
        system.sleep(Duration::from_millis(if round { 50 } else { 100 }).min(left));
    }
    Err(ActionError::coded(
        "deployment.not_ready",
        format_args!("the candidate gave no three exact 200s within 60s ({last})"),
    ))
}

/// Probes each Route through the node's Caddy until `rounds` consecutive rounds answer HTTP 200
/// within `window`, at most 5 seconds per request.
pub(super) fn probe_public_rounds(
    system: &impl orbit_host::System,
    routes: &[super::RouteSpec],
    port: u16,
    health_path: &str,
    ca: Option<&str>,
    rounds: u32,
    window: Duration,
) -> Result<(), ActionError> {
    let deadline = system.now() + window;
    let mut streak = 0_u32;
    let mut last = String::new();
    while system.now() < deadline {
        let mut round_ok = true;
        for r in routes {
            let route_ca = if r.publication == "private" {
                let Some(root) = ca else {
                    return Err(ActionError::coded(
                        "deployment.not_ready",
                        format_args!("{} answered 000 through Caddy", r.domain),
                    ));
                };
                Some(root)
            } else {
                None
            };
            let left_ms =
                u64::try_from(deadline.saturating_duration_since(system.now()).as_millis())
                    .unwrap_or(u64::MAX);
            if left_ms == 0 {
                round_ok = false;
                break;
            }
            let order = public_probe_order(
                &r.domain,
                port,
                health_path,
                route_ca,
                ProbeStatus::Exact(200),
                left_ms.min(5_000),
            );
            if let Err(failure) = orbit_host::probe_once(system, &order) {
                last = format!("{} ({})", r.domain, failure.detail);
                round_ok = false;
                break;
            }
        }
        streak = if round_ok { streak + 1 } else { 0 };
        if streak >= rounds {
            return Ok(());
        }
        let left = deadline.saturating_duration_since(system.now());
        if left.is_zero() {
            break;
        }
        system.sleep(Duration::from_millis(if round_ok { 50 } else { 250 }).min(left));
    }
    Err(ActionError::coded(
        "deployment.not_ready",
        format_args!("the public site did not give {rounds} exact 200s through Caddy ({last})"),
    ))
}

/// Probes each Route through the node's Caddy for HTTP 200 within `window` via [`orbit_host::probe`].
fn probe_public(
    system: &impl orbit_host::System,
    routes: &[super::RouteSpec],
    port: u16,
    health_path: &str,
    ca: Option<&str>,
    window: Duration,
) -> Result<(), ActionError> {
    let deadline = system.now() + window;
    for r in routes {
        let route_ca = if r.publication == "private" {
            let Some(root) = ca else {
                return Err(ActionError::coded(
                    "deployment.not_ready",
                    format_args!("{} answered 000 through Caddy", r.domain),
                ));
            };
            Some(root)
        } else {
            None
        };
        let mut last = String::new();
        loop {
            let left_ms =
                u64::try_from(deadline.saturating_duration_since(system.now()).as_millis())
                    .unwrap_or(u64::MAX);
            if left_ms == 0 {
                return Err(ActionError::coded(
                    "deployment.not_ready",
                    format_args!("{} did not answer 200 through Caddy ({last})", r.domain),
                ));
            }
            let order = public_probe_order(
                &r.domain,
                port,
                health_path,
                route_ca,
                ProbeStatus::Exact(200),
                left_ms.min(5_000),
            );
            match orbit_host::probe(system, &order) {
                Ok(_) => break,
                Err(failure) => last = failure.detail,
            }
            let left = deadline.saturating_duration_since(system.now());
            if left.is_zero() {
                return Err(ActionError::coded(
                    "deployment.not_ready",
                    format_args!("{} did not answer 200 through Caddy ({last})", r.domain),
                ));
            }
            system.sleep(Duration::from_secs(1).min(left));
        }
    }
    Ok(())
}

/// Reads each Route's current HTTP status through Caddy via [`orbit_host::probe_status`].
fn observe_public_statuses(
    system: &impl orbit_host::System,
    routes: &[super::RouteSpec],
    port: u16,
    health_path: &str,
    ca: Option<&str>,
) -> Result<Vec<u16>, ActionError> {
    routes
        .iter()
        .map(|r| {
            let route_ca = if r.publication == "private" {
                let Some(root) = ca else {
                    return Err(ActionError::coded(
                        "deployment.not_ready",
                        format_args!("cannot observe {}", r.domain),
                    ));
                };
                Some(root)
            } else {
                None
            };
            let order = public_probe_order(
                &r.domain,
                port,
                health_path,
                route_ca,
                ProbeStatus::Any,
                5_000,
            );
            orbit_host::probe_status(system, &order)
                .map(|response| response.status)
                .map_err(|_| {
                    ActionError::coded(
                        "deployment.not_ready",
                        format_args!("cannot observe {}", r.domain),
                    )
                })
        })
        .collect()
}

fn check_candidate_identity(
    container: &incus::Present,
    identity: &[(String, &str)],
) -> Result<(), ActionError> {
    if identity
        .iter()
        .any(|(key, value)| container.config.get(key).map(String::as_str) != Some(*value))
    {
        return Err(ActionError::coded(
            "deployment.selection_invalid",
            "the candidate differs from the sealed build",
        ));
    }
    Ok(())
}

impl Releases for Node<'_> {
    fn journal(&mut self) -> Result<Option<Journal>, ActionError> {
        read_json(&self.paths.private.join("operation.json"))
    }

    fn save_journal(&mut self, j: &Journal) -> Result<(), ActionError> {
        write_json(&self.paths.private.join("operation.json"), j)
    }

    fn inventory(&mut self) -> Result<Inventory, ActionError> {
        Ok(read_json(&self.paths.private.join("inventory.json"))?.unwrap_or_default())
    }

    fn save_inventory(&mut self, inventory: &Inventory) -> Result<(), ActionError> {
        write_json(&self.paths.private.join("inventory.json"), inventory)
    }

    fn live_link(&mut self) -> Result<Option<String>, ActionError> {
        let link = self.paths.root.join("live");
        match fs::read_link(&link) {
            Ok(target) => {
                let target = target.to_string_lossy().into_owned();
                let prefix = format!("instance-{}-", self.id);
                target
                    .strip_prefix(&prefix)
                    .map(|sha| Some(sha.to_owned()))
                    .ok_or_else(|| {
                        ActionError::coded(
                            "deployment.selection_invalid",
                            "the live link names another Instance",
                        )
                    })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) if link.exists() => Err(ActionError::coded(
                "deployment.selection_invalid",
                "live is not a link",
            )),
            Err(e) => Err(format!("read the live link: {e}").into()),
        }
    }

    fn upstream(&mut self) -> Result<Option<String>, ActionError> {
        let caddy = crate::executor::roles::caddy::node(self.s());
        Ok(orbit_caddy::block_on(caddy.release(self.id))??.map(|d| d.address))
    }

    fn dial_to(&self, address: &str) -> String {
        format!("{address}:{}", render::WEB_PORT)
    }

    fn record(&mut self, sha: &str) -> Result<Option<Record>, ActionError> {
        read_json(&self.record_path(sha))
    }

    fn save_record(&mut self, sha: &str, record: &Record) -> Result<(), ActionError> {
        write_json(&self.record_path(sha), record)
    }

    fn wake_preparation(&mut self) -> Result<(), ActionError> {
        let p = self.plan()?;
        self.wake_preparation_for(
            &p.operation,
            &p.repository_url,
            &p.branch,
            p.source_token.as_deref(),
            p.runtime.as_ref(),
        )
    }

    fn prepare_checkout(&mut self) -> Result<Vec<Unit>, ActionError> {
        let sha = self.sha()?.to_owned();
        self.checkout(&sha)?;
        self.shared_links()?;
        self.install(&self.prep())
    }

    fn input_ids(&mut self, paths: &[String]) -> Result<Vec<Option<String>>, ActionError> {
        let prep = self.prep();
        Ok(orbit_git::head_objects(
            &orbit_git::NodeSystem::new(),
            WORKSPACE,
            paths,
            &git_at(&self.project, &prep)?,
        )
        .map_err(git_error)?)
    }

    fn step_record(&mut self, name: &str) -> Result<Option<String>, ActionError> {
        let path = format!("{RELEASE_STEP_RECORDS}/{name}");
        Ok(pull_file(&self.project, &self.prep(), &path)?.map(|d| d.trim().to_owned()))
    }

    fn set_step_record(
        &mut self,
        name: &str,
        digest: Option<&str>,
        keep: &[String],
    ) -> Result<(), ActionError> {
        let prep = self.prep();
        if !self.step_records_pruned {
            let listed = exec(
                &self.project,
                &prep,
                30,
                &[
                    "find",
                    RELEASE_STEP_RECORDS,
                    "-maxdepth",
                    "1",
                    "-type",
                    "f",
                    "-printf",
                    "%f\\n",
                ],
            )
            .unwrap_or_default();
            for stale in listed.lines().filter(|n| !keep.iter().any(|k| k == n)) {
                incus::remove_file(
                    &self.project,
                    &prep,
                    &format!("{RELEASE_STEP_RECORDS}/{stale}"),
                )?;
            }
            self.step_records_pruned = true;
        }
        let path = format!("{RELEASE_STEP_RECORDS}/{name}");
        match digest {
            Some(d) => Ok(push_file(
                &self.project,
                &prep,
                &path,
                0,
                0,
                "0644",
                format!("{d}\n").as_bytes(),
            )?),
            None => Ok(incus::remove_file(&self.project, &prep, &path)?),
        }
    }

    fn run_step(&mut self, release: Option<&str>, step: &Step) -> Result<(), ActionError> {
        let container = release.map_or_else(|| self.prep(), |sha| self.name(sha));
        let p = self.plan()?;
        let mount = if release.is_none() {
            StepMount::WithPkgCache
        } else {
            StepMount::ReleaseOnly
        };
        self.run_step_for(&container, &p.instance_name, &p.application, mount, step)
    }

    fn digest(&mut self) -> Result<String, ActionError> {
        let app = self.plan()?.application.clone();
        self.digest_for(&app)
    }

    fn build_bytes(&mut self) -> Result<u64, ActionError> {
        let prep = self.prep();
        if let Ok(Some(bytes)) = incus::root_disk_usage(&self.project, &prep) {
            return Ok(bytes);
        }
        let out = self.sh(
            &prep,
            300,
            "du -scxb /srv/workspace | tail -n1 | cut -f1",
            &[],
        )?;
        out.trim()
            .parse()
            .map_err(|_| ActionError::coded("deployment.step_failed", "cannot measure the build"))
    }

    fn clone_candidate(&mut self, artifact: &str) -> Result<(), ActionError> {
        let sha = self.sha()?.to_owned();
        let op = self.operation()?.to_owned();
        self.clone_candidate_for(&sha, &op, artifact)
    }

    fn candidate_access(&mut self, sha: &str) -> Result<(), ActionError> {
        let name = self.name(sha);
        Ok(attach::converge(
            self.s(),
            self.id,
            &self.project,
            &name,
            &self.plan()?.access,
        )
        .map(drop)?)
    }

    fn park_preparation(&mut self) -> Result<(), ActionError> {
        let prep = self.prep();
        if self.status(&prep)?.is_none() {
            return Ok(());
        }
        let receipt = super::super::power::sleep_preparation(self.s(), self.id)?;
        tracing::info!(
            instance = self.id,
            sleep = %receipt.sleep,
            plan = %receipt.plan,
            ram_bytes = receipt.ram_bytes,
            swap_bytes = receipt.swap_bytes,
            total_us = receipt.total_us,
            "parked preparation container"
        );
        Ok(())
    }

    fn reawaken(&mut self, sha: &str) -> Result<Vec<Unit>, ActionError> {
        let name = self.name(sha);
        self.resume(sha)?;
        let units = self.install(&name)?;
        let p = self.plan()?;
        // The cached configuration would keep the old values (Orbit's rollback `config:cache`).
        let cached = format!("{}/bootstrap/cache/config.php", p.application);
        if pull_file(&self.project, &name, &cached)?.is_some() {
            as_agent(
                &self.project,
                &name,
                &p.application,
                120,
                &[],
                &["php", "artisan", "config:cache", "--no-interaction"],
            )
            .map_err(|e| {
                ActionError::coded("deployment.step_failed", format_args!("config:cache: {e}"))
            })?;
        }
        Ok(units)
    }

    fn resume(&mut self, sha: &str) -> Result<(), ActionError> {
        let name = self.name(sha);
        match self.status(&name)?.as_deref() {
            None => Err(ActionError::coded(
                "deployment.selection_invalid",
                format_args!("release {name} is gone"),
            )),
            Some("Running") => Ok(()),
            Some("Frozen") => super::super::power::resume_release(
                self.s(),
                &name,
                orbit_power::WebProbe::NotConfigured,
                None,
            )
            .map(drop)
            .map_err(Into::into),
            Some(_) => self.start(&name),
        }
    }

    fn ready(&mut self, sha: &str, check_links: bool) -> Result<String, ActionError> {
        let p = self.plan()?;
        let check = if check_links {
            LinkCheck::Verify
        } else {
            LinkCheck::Skip
        };
        self.ready_check_in(sha, &p.application, check, &p.health_path, &p.routes)
    }

    fn capture_work(&mut self, sha: &str) -> Result<Vec<UnitState>, ActionError> {
        let name = self.name(sha);
        let prefix = &self.s().prefix;
        let out = self.sh(&name, 30, CAPTURE_WORK_SCRIPT, &[prefix])?;
        Ok(parse_captured_work(&out))
    }

    fn public_statuses(&mut self) -> Result<Vec<u16>, ActionError> {
        let p = self.plan()?;
        let port = self.s().effective().https_port;
        let ca = self.fleet_root(&p.routes);
        observe_public_statuses(
            &orbit_host::NodeSystem::new(),
            &p.routes,
            port,
            &p.health_path,
            ca.as_deref(),
        )
    }

    fn route_switch(
        &mut self,
        upstream: Option<&str>,
        live: Option<&str>,
    ) -> Result<(), ActionError> {
        let caddy = crate::executor::roles::caddy::node(self.s());
        orbit_caddy::block_on(
            caddy.switch_release(self.id, upstream.map(orbit_caddy::Dial::http)),
        )??;
        // The release journal restores the previous route and link together if publishing this link fails.
        self.set_live_link(live)
    }

    fn set_autostart(&mut self, sha: &str, on: bool) -> Result<(), ActionError> {
        self.config_set(
            &self.name(sha),
            &[("boot.autostart", if on { "true" } else { "false" })],
        )
    }

    fn stop_work(&mut self, sha: &str, units: &[String]) -> Result<(), ActionError> {
        let name = self.name(sha);
        stop_work_in(
            &name,
            &self.s().prefix,
            units,
            |name| self.status(name),
            |name, script, args| self.sh(name, 300, script, args),
        )
    }

    fn restore_work(&mut self, sha: &str, units: &[UnitState]) -> Result<(), ActionError> {
        let name = self.name(sha);
        for u in units {
            if u.enabled {
                exec(
                    &self.project,
                    &name,
                    60,
                    &["systemctl", "enable", "--", &u.name],
                )?;
            }
            if u.active {
                exec(
                    &self.project,
                    &name,
                    120,
                    &["systemctl", "start", "--", &u.name],
                )?;
            }
        }
        let active: Vec<String> = units
            .iter()
            .filter(|u| u.active)
            .map(|u| u.name.clone())
            .collect();
        Ok(wait_active(&self.project, &name, &active)?)
    }

    fn enable(&mut self, sha: &str, units: &[Unit]) -> Result<(), ActionError> {
        let name = self.name(sha);
        let mut all: Vec<String> = units
            .iter()
            .filter(|u| u.running)
            .map(|u| u.name.clone())
            .collect();
        all.push(self.web_unit());
        let mut argv = vec!["systemctl", "enable", "--no-reload", "--now", "--"];
        argv.extend(all.iter().map(String::as_str));
        exec(&self.project, &name, 120, &argv)?;
        wait_active(&self.project, &name, &all)?;
        self.set_autostart(sha, true)
    }

    fn disable_web(&mut self, sha: &str) -> Result<(), ActionError> {
        let name = self.name(sha);
        if self.status(&name)?.as_deref() != Some("Running") {
            return Ok(());
        }
        let web = self.web_unit();
        Ok(exec(&self.project, &name, 60, &disable_web_argv(&web)).map(drop)?)
    }

    fn stop_web(&mut self, sha: &str) -> Result<(), ActionError> {
        let name = self.name(sha);
        if self.status(&name)?.as_deref() != Some("Running") {
            return Ok(());
        }
        let web = self.web_unit();
        exec(
            &self.project,
            &name,
            180,
            &["systemctl", "disable", "--now", "--", &web],
        )?;
        if exec(
            &self.project,
            &name,
            15,
            &["systemctl", "is-active", "--quiet", "--", &web],
        )
        .is_ok()
        {
            return Err(ActionError::coded(
                "deployment.response_wait",
                format_args!("the web server in {name} still runs"),
            ));
        }
        Ok(())
    }

    fn public_probe(&mut self) -> Result<(), ActionError> {
        let p = self.plan()?;
        let port = self.s().effective().https_port;
        let ca = self.fleet_root(&p.routes);
        probe_public(
            &orbit_host::NodeSystem::new(),
            &p.routes,
            port,
            &p.health_path,
            ca.as_deref(),
            Duration::from_secs(60),
        )
    }

    fn units_active(&mut self, sha: &str, units: &[Unit]) -> Result<(), ActionError> {
        let mut names: Vec<String> = Self::unit_names(
            &units
                .iter()
                .filter(|u| u.running)
                .cloned()
                .collect::<Vec<_>>(),
        );
        names.push(self.web_unit());
        wait_active(&self.project, &self.name(sha), &names)
            .map_err(|e| ActionError::coded("deployment.not_ready", format_args!("{e}")))
    }

    fn units_stable(&mut self, sha: &str, units: &[Unit]) -> Result<(), ActionError> {
        let names = stable_service_units(&self.web_unit(), units);
        Ok(stability::check_units(
            &self.project,
            &self.name(sha),
            &names,
        )?)
    }

    fn parked(&mut self, sha: &str) -> Result<bool, ActionError> {
        let name = self.name(sha);
        let Some(container) = incus::instance(&self.project, &name)? else {
            return Ok(true);
        };
        let stopped = container.status == "Stopped"
            && container.config.get("boot.autostart").map(String::as_str) == Some("false");
        if stopped {
            // A retry can find the release stopped before its final run records were queued.
            self.queue_schedule_runs(&name)?;
        }
        Ok(stopped)
    }

    fn running(&mut self, sha: &str) -> Result<bool, ActionError> {
        Ok(is_running_status(self.status(&self.name(sha))?.as_deref()))
    }

    fn retire(&mut self, sha: &str) -> Result<(), ActionError> {
        let name = self.name(sha);
        self.thaw_if_frozen(sha)?;
        self.set_autostart(sha, false)?;
        if self.status(&name)?.as_deref() == Some("Running") {
            let pattern = format!("{}-schedule-*.service", self.s().prefix);
            wait_schedule_runs(
                &name,
                SCHEDULE_DRAIN_TIMEOUT,
                SCHEDULE_DRAIN_POLL,
                || active_schedule_runs(&self.project, &name, &pattern),
                &orbit_host::NodeSystem::new(),
            )?;
        }
        stop_release(None, &self.project, &name)?;
        super::super::power::discard_release(self.s(), &name)?;
        self.queue_schedule_runs(&name)
    }

    fn discard(&mut self, sha: &str) -> Result<(), ActionError> {
        let name = self.name(sha);
        if let Some(c) = incus::instance(&self.project, &name)? {
            if c.config.get("boot.autostart").map(String::as_str) != Some("false") {
                return Err(ActionError::coded(
                    "deployment.selection_invalid",
                    "refusing to remove an autostart release",
                ));
            }
            delete_container(None, &self.project, &name)?;
        }
        super::super::power::discard_release(self.s(), &name)?;
        match fs::remove_file(self.record_path(sha)) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove the release record: {e}").into()),
        }
    }

    fn discard_seal(&mut self, operation: &str) -> Result<(), ActionError> {
        let seal = format!("built-{operation}");
        let prep = self.prep();
        if incus::instance(&self.project, &prep)?.is_some_and(|p| p.snapshots.contains(&seal)) {
            snapshot(&self.project, &prep, &seal, orbit_incus::State::Absent)?;
        }
        Ok(())
    }

    fn address(&mut self, sha: &str) -> Result<String, ActionError> {
        let read = incus::read(&self.project, &self.name(sha))?.ok_or_else(|| {
            ActionError::coded("deployment.selection_invalid", "the live release is gone")
        })?;
        read.expanded_devices
            .get("eth0")
            .and_then(|nic| nic.get("ipv4.address"))
            .cloned()
            .ok_or_else(|| {
                ActionError::coded(
                    "deployment.selection_invalid",
                    "the live release has no reserved address",
                )
            })
    }

    fn artifact(&mut self, sha: &str) -> Result<String, ActionError> {
        let c = incus::instance(&self.project, &self.name(sha))?.ok_or_else(|| {
            ActionError::coded("deployment.selection_invalid", "the release is gone")
        })?;
        if c.config.get(&format!("{KEY}commit")).map(String::as_str) != Some(sha) {
            return Err(ActionError::coded(
                "deployment.selection_invalid",
                "release identity mismatch",
            ));
        }
        c.config
            .get(&format!("{KEY}artifact"))
            .cloned()
            .ok_or_else(|| {
                ActionError::coded(
                    "deployment.selection_invalid",
                    "the release has no artifact",
                )
            })
    }
}

fn is_running_status(status: Option<&str>) -> bool {
    status == Some("Running")
}

fn is_frozen_status(status: Option<&str>) -> bool {
    status == Some("Frozen")
}

/// Probes preparation's `.git` state so `checkout` can skip bundling when `sha` is already present
/// or send an incremental bundle excluding preparation's current `HEAD`. Git runs hardened ([`HardenedGit`]): the reused
/// container's repository is content an earlier build controlled.
fn prep_git_state_script() -> String {
    HardenedGit::script(
        r#"if [ ! -d .git ]; then
  printf 'FRESH\n'
elif orbit_git cat-file -e "$1^{commit}" 2>/dev/null; then
  printf 'HAS_COMMIT\n'
else
  head=$(orbit_git rev-parse --verify HEAD 2>/dev/null || true)
  printf 'HEAD:%s\n' "$head"
fi"#,
    )
}

/// Reads the preparation workspace's `HEAD`, run as `agent` (never as root on the `agent`-owned workspace).
fn head_script() -> String {
    HardenedGit::script("orbit_git rev-parse --verify HEAD")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PrepGitState {
    Fresh,
    HasCommit,
    Head(String),
}

fn parse_prep_git_state(output: &str) -> PrepGitState {
    let line = output.trim();
    if line == "HAS_COMMIT" {
        return PrepGitState::HasCommit;
    }
    if let Some(head) = line.strip_prefix("HEAD:")
        && matches!(head.len(), 40 | 64)
        && head.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return PrepGitState::Head(head.to_owned());
    }
    PrepGitState::Fresh
}

fn mirror_holds(
    system: &orbit_git::NodeSystem,
    mirror: &str,
    commit: &str,
) -> Result<bool, ActionError> {
    let held = orbit_git::history_read(
        system,
        &orbit_git::HistoryInput::new(
            mirror,
            vec![orbit_git::HistoryQuery::Holds(vec![commit.to_owned()])],
        )
        .map_err(git_error)?,
    )
    .map_err(git_error)?;
    Ok(matches!(
        held.answers.as_slice(),
        [orbit_git::Answer::Commits(found)] if !found.is_empty()
    ))
}

/// Ensures `/srv/shared` exists with canonical ACLs, symlinks each shared path into `/srv/workspace`,
/// and ensures Laravel's standard `storage/*` subdirectories and `public/storage` symlink resolve
/// even on a split web node whose staged workspace omitted `/storage` while preserving an existing
/// `public/storage -> ../storage/app/public` symlink.
///
/// Only `/srv/shared` creation and ACL setup run as container root; all `/srv/workspace` and per-path
/// operations drop to `agent` via `runuser` so the kernel enforces that symlinks planted inside
/// `/srv/workspace` can never delete, overwrite, or create files in root-owned directories.
const SHARED_LINKS_SCRIPT: &str = r#"ws=${ORBIT_WORKSPACE_DIR:-/srv/workspace}
shared=${ORBIT_SHARED_DIR:-/srv/shared}
app=$1; shift
install -d -o agent -g www-data -m 2770 "$shared"
setfacl -m g:www-data:rwX -m d:u::rwX,d:g::rwX,d:g:www-data:rwX "$shared"
runuser -u agent -- bash -euc '
ws=$1; shared=$2; app=$3; shift 3
for p in "$@"; do
  here=$ws/$p; there=$shared/$p
  if [ ! -d "$there" ]; then install -d -g www-data -m 2770 "$there"; fi
  if [ -d "$here" ] && [ ! -L "$here" ]; then cp -a --update=none "$here/." "$there/"; fi
  rm -rf "$here"
  if [ ! -d "$(dirname "$here")" ]; then install -d -g www-data -m 2770 "$(dirname "$here")"; fi
  ln -s "$there" "$here"
  chgrp -h www-data "$here"
done
if [ -f "$app/artisan" ] && [ -L "$app/storage" ]; then
  for sub in app/public app/private framework/cache/data framework/sessions framework/views logs; do
    if [ ! -d "$app/storage/$sub" ]; then
      install -d -g www-data -m 2770 "$app/storage/$sub"
    fi
  done
  if [ -d "$app/public" ] && [ ! -e "$app/public/storage" ] && [ ! -L "$app/public/storage" ]; then
    ln -s ../storage/app/public "$app/public/storage"
    chgrp -h www-data "$app/public/storage"
  fi
fi
' bash "$ws" "$shared" "$app" ${@+"$@"}"#;

/// Stamp written at the root of a stripped production workspace (when `.git` is absent)
/// so readiness verification can confirm the deployed commit.
pub(crate) const ORBIT_RELEASE_STAMP_FILE: &str = ".orbit-release";

/// Formats the `.orbit-release` stamp written into a stripped production workspace.
pub(crate) fn format_release_stamp(commit: &str, instance_id: u64) -> String {
    format!("commit={commit}\ninstance_id={instance_id}\n")
}

/// Starts the web server and checks revision, storage link, PHP extensions, and web unit active state in one exec.
/// When `/srv/workspace/.git` exists, revision comes from `git rev-parse HEAD`; when `.git` is absent
/// (stripped split-deploy web workspace), revision comes from `/srv/workspace/.orbit-release`.
const READY_CHECK_SCRIPT: &str = r#"sha=$1; app=$2; check_links=$3; web=$4; ws=${5:-/srv/workspace}
systemctl start -- "$web"
if [ -d "$ws/.git" ]; then
  head=$(runuser -u agent -- git -C "$ws" --no-replace-objects rev-parse HEAD)
  if [ "$head" != "$sha" ]; then echo "READY_ERR:revision" >&2; exit 11; fi
elif [ -f "$ws/.orbit-release" ] && [ ! -L "$ws/.orbit-release" ]; then
  head=$(awk 'substr($0, 1, 7) == "commit=" { print substr($0, 8); exit }' "$ws/.orbit-release")
  if [ -z "$head" ] || [ "$head" != "$sha" ]; then echo "READY_ERR:revision:stamp_mismatch" >&2; exit 11; fi
else
  echo "READY_ERR:revision:missing_stamp" >&2; exit 11
fi
if [ "$check_links" = "1" ]; then
  l="$app/public/storage"
  if [ -L "$l" ] && [ ! -e "$l" ]; then echo "READY_ERR:storage_link" >&2; exit 12; fi
fi
if ! runuser -u agent -- php -r "exit(extension_loaded('pcov') || extension_loaded('php_data_bridge') ? 1 : 0);"; then
  echo "READY_ERR:php_ext" >&2; exit 13
fi
if ! systemctl is-active --quiet -- "$web"; then echo "READY_ERR:web_inactive" >&2; exit 14; fi"#;

/// Checkout script run inside the preparation container. Preserves `vendor/`, `node_modules/`, and
/// `bootstrap/cache/` at both the repository root and any subdirectory application path (`$3`) so input-gated
/// production build steps never skip after their dependency trees were cleaned. Git runs hardened ([`HardenedGit`]); only
/// the bundle fetch allows one transport (`GIT_ALLOW_PROTOCOL=file` and `protocol.file.allow=always`).
fn checkout_script(needs_bundle: bool) -> String {
    const FETCH: &str = r#"[ -d .git ] || orbit_git init -q --initial-branch orbit/unborn
orbit_git_with_protocol file fetch -q /tmp/release.bundle "+refs/heads/$1:refs/remotes/origin/$1"
"#;
    const CHECKOUT: &str = r#"orbit_git read-tree "$2"
orbit_git update-index -q --refresh >/dev/null 2>&1 || true
clean_args=(-qffdx -e /vendor/ -e /node_modules/ -e /bootstrap/cache/)
if [ -n "${3:-}" ]; then
  clean_args+=(-e "/$3/vendor/" -e "/$3/node_modules/" -e "/$3/bootstrap/cache/")
fi
orbit_git clean "${clean_args[@]}"
orbit_git update-ref --no-deref HEAD "$2"
orbit_git reset -q --hard "$2"
test "$(orbit_git rev-parse HEAD)" = "$2""#;
    let fetch = if needs_bundle { FETCH } else { "" };
    HardenedGit::script(&format!("{fetch}{CHECKOUT}"))
}

/// Lists this release's Process units and Schedule timers with their active and enabled states in one exec.
/// A Schedule's `.service` is intentionally excluded (only its `.timer` hands over).
const CAPTURE_WORK_SCRIPT: &str = r#"set -o pipefail
prefix=$1
systemctl list-unit-files --plain --no-legend | awk '{print $1}' | while IFS= read -r unit; do
  case "$unit" in
    "${prefix}-process-"*|"${prefix}-schedule-"*.timer)
      active=0; if systemctl is-active --quiet -- "$unit"; then active=1; fi
      enabled=0; if systemctl is-enabled --quiet -- "$unit"; then enabled=1; fi
      printf '%s\t%s\t%s\n' "$unit" "$active" "$enabled"
      ;;
  esac
done"#;

fn parse_captured_work(output: &str) -> Vec<UnitState> {
    output
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let name = parts.next()?.trim();
            if name.is_empty() {
                return None;
            }
            let active = parts.next()? == "1";
            let enabled = parts.next()? == "1";
            Some(UnitState {
                name: name.to_owned(),
                active,
                enabled,
            })
        })
        .collect()
}

/// Hashes Git HEAD (`$3`, read as `agent` by [`head_script`]), workspace entries and file contents outside `.git`,
/// `vendor`, and `node_modules`, plus installed dependency manifests (`vendor/composer/installed.json`,
/// `node_modules/.package-lock.json`, `node_modules/.modules.yaml`). Links are hashed as links, so the shared volume stays
/// out of the artifact. It runs no Git: as root, Git would read the `agent`-owned repository's configuration.
const DIGEST_SCRIPT: &str = r#"set -o pipefail
ws=$1; rel=${2:-}; head=$3
cd "$ws"
prune=(-path ./.git -o -path ./vendor -o -path ./node_modules)
bases=(.)
if [ -n "$rel" ]; then
  prune+=(-o -path "./$rel/vendor" -o -path "./$rel/node_modules")
  bases+=("$rel")
fi
{
  printf '%s\n' "$head"
  LC_ALL=C find . \( "${prune[@]}" \) -prune -o -printf '%P %y %m %l\n' | LC_ALL=C sort
  LC_ALL=C find . \( "${prune[@]}" \) -prune -o -type f -print0 | LC_ALL=C sort -z | xargs -0r sha256sum
  for base in "${bases[@]}"; do
    for manifest in "$base/vendor/composer/installed.json" "$base/node_modules/.package-lock.json" "$base/node_modules/.modules.yaml"; do
      if [ -f "$manifest" ]; then sha256sum "$manifest"; fi
    done
  done
} | sha256sum | cut -d' ' -f1"#;

/// `systemctl disable` without `--now`: prevents boot start while keeping FrankenPHP serving until Caddy switches away.
/// Orbit's handover in `name`: the timers close first, so no timer of the other release fires beside them; a Schedule
/// run that already started finishes on its own (`retire` waits for it, [`wait_schedule_runs`]). Then the Processes
/// stop. A release that is not running has no work to stop: a stopped candidate never wedges a switch-back or recovery.
fn stop_work_in(
    name: &str,
    prefix: &str,
    units: &[String],
    status: impl FnOnce(&str) -> Result<Option<String>, ActionError>,
    sh: impl FnOnce(&str, &str, &[&str]) -> Result<String, ActionError>,
) -> Result<(), ActionError> {
    if status(name)?.as_deref() != Some("Running") {
        return Ok(());
    }
    let script = r#"for t in "$@"; do case "$t" in *.timer) systemctl disable --now -- "$t";; esac; done
for u in "$@"; do case "$u" in *.timer|"$PREFIX"-schedule-*) ;; *) systemctl disable --now -- "$u" >/dev/null 2>&1 || true
  if systemctl is-active --quiet -- "$u"; then echo "$u still runs" >&2; exit 5; fi;; esac; done"#
        .replace("$PREFIX", prefix);
    let args: Vec<&str> = units.iter().map(String::as_str).collect();
    sh(name, &script, &args)
        .map(drop)
        .map_err(|e| ActionError::coded("deployment.step_failed", format_args!("{e}")))
}

/// How long `retire` waits for a Schedule run that started before the handover to finish on its own.
const SCHEDULE_DRAIN_TIMEOUT: Duration = Duration::from_secs(300);
const SCHEDULE_DRAIN_POLL: Duration = Duration::from_secs(2);

/// The Schedule services (`pattern`) in `name` that run now: active, activating, deactivating or reloading.
fn active_schedule_runs(
    project: &str,
    name: &str,
    pattern: &str,
) -> Result<Vec<String>, ActionError> {
    let out = exec(
        project,
        name,
        30,
        &[
            "systemctl",
            "list-units",
            "--type=service",
            "--state=active,activating,deactivating,reloading",
            "--plain",
            "--no-legend",
            "--no-pager",
            "--",
            pattern,
        ],
    )?;
    Ok(parse_unit_list(&out))
}

/// The first column (unit name) of `systemctl list-units --plain --no-legend` output.
fn parse_unit_list(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|line| line.split_whitespace().next())
        .filter(|unit| unit.ends_with(".service"))
        .map(str::to_owned)
        .collect()
}

/// Waits until no Schedule run is in flight in `name`, polling `active` every `poll` for at most `timeout`. A run that
/// outlasts the wait is never killed: the retire fails with `deployment.schedule_running` and leaves the former live
/// running (web server stopped, Processes stopped, timers disabled, autostart off), and the next attempt (the
/// Operation's retry or the next Operation's recovery) waits again before it stops the release.
fn wait_schedule_runs(
    name: &str,
    timeout: Duration,
    poll: Duration,
    mut active: impl FnMut() -> Result<Vec<String>, ActionError>,
    clock: &impl orbit_host::System,
) -> Result<(), ActionError> {
    let deadline = clock.now() + timeout;
    loop {
        let runs = active()?;
        if runs.is_empty() {
            return Ok(());
        }
        if clock.now() >= deadline {
            return Err(ActionError::coded(
                "deployment.schedule_running",
                format_args!(
                    "{} still running in {name} after {}s; left running, retire retries on the next attempt",
                    runs.join(", "),
                    timeout.as_secs()
                ),
            ));
        }
        clock.sleep(poll);
    }
}

fn disable_web_argv(web: &str) -> [&str; 4] {
    ["systemctl", "disable", "--", web]
}

/// The web unit plus every running `.service` unit from `units`; timers and stopped units have no `NRestarts` pair.
fn stable_service_units(web_unit: &str, units: &[Unit]) -> Vec<String> {
    let mut names = vec![web_unit.to_owned()];
    names.extend(
        units
            .iter()
            .filter(|u| u.running && u.name.ends_with(".service"))
            .map(|u| u.name.clone()),
    );
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::cell::Cell;
    use std::collections::{BTreeMap, VecDeque};
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixListener;
    use std::sync::{Arc, Mutex};

    use super::super::RouteSpec;

    #[derive(Debug, Clone)]
    struct RecordedCall {
        method: String,
        target: String,
        body: Value,
        if_match: Option<String>,
    }

    #[derive(Default)]
    struct FakeIncusState {
        docs: BTreeMap<String, (Value, u64)>,
        profile_devices: BTreeMap<String, Value>,
        /// Named profiles by `(project, profile_name)` -> devices object.
        named_profiles: BTreeMap<(String, String), Value>,
        queries: BTreeMap<String, Value>,
        calls: Vec<RecordedCall>,
        refuse_graceful_stop: bool,
        /// Managed networks by name, with the bridge's CIDR (`10.253.0.1/24`).
        networks: BTreeMap<String, String>,
    }

    struct FakeIncus {
        socket: PathBuf,
        state: Arc<Mutex<FakeIncusState>>,
        _dir: tempfile::TempDir,
    }

    impl FakeIncus {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let socket = dir.path().join("incus.socket");
            let listener = UnixListener::bind(&socket).expect("unix socket");
            let state = Arc::new(Mutex::new(FakeIncusState::default()));
            let shared = Arc::clone(&state);
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut stream) = stream else { break };
                    let mut raw = Vec::new();
                    let mut chunk = [0_u8; 4096];
                    let mut content_len = None;
                    let mut header_end = None;
                    while let Ok(n) = stream.read(&mut chunk) {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&chunk[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            content_len = head.lines().find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.trim()
                                    .eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            });
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len.unwrap_or(0)
                        {
                            break;
                        }
                    }
                    let Some(end) = header_end else { continue };
                    let head = String::from_utf8_lossy(&raw[..end - 4]);
                    let mut lines = head.lines();
                    let first = lines.next().unwrap_or_default();
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_owned();
                    let target = parts.next().unwrap_or_default().to_owned();
                    let if_match = lines.find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("if-match")
                            .then(|| v.trim().to_owned())
                    });
                    let body_bytes = &raw[end..];
                    let body: Value = if body_bytes.is_empty() {
                        Value::Null
                    } else {
                        serde_json::from_slice(body_bytes).unwrap_or(Value::Null)
                    };
                    let (status, envelope, etag) = {
                        let mut guard = shared.lock().expect("state");
                        guard.calls.push(RecordedCall {
                            method: method.clone(),
                            target: target.clone(),
                            body: body.clone(),
                            if_match: if_match.clone(),
                        });
                        handle_incus(&mut guard, &method, &target, &body, if_match.as_deref())
                    };
                    let payload = envelope.to_string();
                    let etag_hdr = etag.map(|t| format!("ETag: {t}\r\n")).unwrap_or_default();
                    let response = format!(
                        "HTTP/1.0 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{etag_hdr}\r\n{payload}",
                        payload.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
            });
            Self {
                socket,
                state,
                _dir: dir,
            }
        }

        fn socket(&self) -> String {
            self.socket.to_str().expect("utf-8 socket").to_owned()
        }

        fn insert_instance(&self, project: &str, name: &str, doc: Value) {
            let key = format!("/1.0/instances/{name}?project={project}");
            self.state.lock().expect("state").docs.insert(key, (doc, 1));
        }

        fn set_profile_devices(&self, project: &str, name: &str, devices: Value) {
            let key = format!("/1.0/instances/{name}?project={project}");
            self.state
                .lock()
                .expect("state")
                .profile_devices
                .insert(key, devices);
        }

        fn set_named_profile(&self, project: &str, profile: &str, devices: Value) {
            self.state
                .lock()
                .expect("state")
                .named_profiles
                .insert((project.to_owned(), profile.to_owned()), devices);
        }

        fn insert_query(&self, path: &str, metadata: Value) {
            self.state
                .lock()
                .expect("state")
                .queries
                .insert(path.to_owned(), metadata);
        }

        fn doc(&self, project: &str, name: &str) -> Option<Value> {
            let key = format!("/1.0/instances/{name}?project={project}");
            self.state
                .lock()
                .expect("state")
                .docs
                .get(&key)
                .map(|(v, _)| v.clone())
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.state.lock().expect("state").calls.clone()
        }

        fn insert_network(&self, name: &str, cidr: &str) {
            self.state
                .lock()
                .expect("state")
                .networks
                .insert(name.to_owned(), cidr.to_owned());
        }

        /// `incus import` of an exported container, as Incus validates its bridged NICs on a managed network
        /// (`nicBridged.validateConfig`): a reserved `ipv4.address` must lie in the network's subnet and must not be
        /// reserved by another container on it.
        fn import_instance(
            &self,
            project: &str,
            name: &str,
            doc: Value,
        ) -> Result<(), ActionError> {
            let mut state = self.state.lock().expect("state");
            for (device, nic) in doc["expanded_devices"].as_object().into_iter().flatten() {
                let (Some(network), Some(ip)) =
                    (nic["network"].as_str(), nic["ipv4.address"].as_str())
                else {
                    continue;
                };
                let cidr = state
                    .networks
                    .get(network)
                    .ok_or_else(|| format!("network {network} not found"))?;
                if !in_subnet(ip, cidr) {
                    return Err(format!(
                        "device {device}: IP address {ip} is not within network {network} subnet {cidr}"
                    ).into());
                }
                let taken = state.docs.values().any(|(other, _)| {
                    other["expanded_devices"]
                        .as_object()
                        .into_iter()
                        .flatten()
                        .any(|(_, n)| n["network"] == network && n["ipv4.address"] == ip)
                });
                if taken {
                    return Err(format!(
                        "device {device}: IP address {ip} is already reserved on network {network}"
                    )
                    .into());
                }
            }
            let key = format!("/1.0/instances/{name}?project={project}");
            state.docs.insert(key, (doc, 1));
            Ok(())
        }
    }

    fn in_subnet(ip: &str, cidr: &str) -> bool {
        let (Some((net, bits)), Ok(ip)) = (cidr.split_once('/'), ip.parse::<std::net::Ipv4Addr>())
        else {
            return false;
        };
        let (Ok(net), Ok(bits)) = (net.parse::<std::net::Ipv4Addr>(), bits.parse::<u32>()) else {
            return false;
        };
        let mask = u32::MAX.checked_shl(32 - bits).unwrap_or(0);
        u32::from(ip) & mask == u32::from(net) & mask
    }

    fn compute_expanded_devices(
        state: &FakeIncusState,
        target: &str,
        profiles: &[Value],
        own_devices: &serde_json::Map<String, Value>,
    ) -> serde_json::Map<String, Value> {
        let project = target.split_once("?project=").map_or("default", |(_, p)| p);
        let mut expanded = state
            .profile_devices
            .get(target)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        for prof in profiles.iter().filter_map(Value::as_str) {
            if let Some(devs) = state
                .named_profiles
                .get(&(project.to_owned(), prof.to_owned()))
                .and_then(Value::as_object)
            {
                expanded.extend(devs.clone());
            }
        }
        expanded.extend(own_devices.clone());
        expanded
    }

    fn handle_incus(
        state: &mut FakeIncusState,
        method: &str,
        target: &str,
        body: &Value,
        if_match: Option<&str>,
    ) -> (u16, Value, Option<String>) {
        let sync = |meta: Value| json!({"type": "sync", "status": "Success", "status_code": 200, "metadata": meta});
        let err = |code: u16, msg: &str| {
            (
                code,
                json!({"type": "error", "error": msg, "error_code": code}),
                None,
            )
        };
        if method == "GET" {
            if let Some(meta) = state.queries.get(target) {
                return (200, sync(meta.clone()), None);
            }
            if target.contains("/snapshots?") {
                return (200, sync(json!([])), None);
            }
            if let Some((doc, ver)) = state.docs.get(target) {
                return (200, sync(doc.clone()), Some(format!("\"t{ver}\"")));
            }
            return err(404, "not found");
        }
        if method == "POST" {
            if let Some(project) = target.strip_prefix("/1.0/instances?project=") {
                let Some(name) = body["name"].as_str() else {
                    return err(400, "missing name");
                };
                // Simulate Incus snapshot copy: inherits the source instance's own devices and
                // applies the explicitly requested `profiles` (defaulting to `["default"]`).
                let mut devices = serde_json::Map::new();
                let mut config = serde_json::Map::new();
                if body["source"]["type"] == "copy"
                    && let Some(src) = body["source"]["source"].as_str()
                    && let Some((src_inst, _)) = src.split_once('/')
                {
                    let src_project = body["source"]["project"].as_str().unwrap_or(project);
                    let src_key = format!("/1.0/instances/{src_inst}?project={src_project}");
                    if let Some((src_doc, _)) = state.docs.get(&src_key) {
                        if let Some(d) = src_doc["devices"].as_object() {
                            devices = d.clone();
                        }
                        if let Some(c) = src_doc["config"].as_object() {
                            config = c.clone();
                        }
                    }
                }
                if let Some(extra) = body["config"].as_object() {
                    for (k, v) in extra {
                        config.insert(k.clone(), v.clone());
                    }
                }
                if let Some(extra) = body["devices"].as_object() {
                    for (k, v) in extra {
                        devices.insert(k.clone(), v.clone());
                    }
                }
                let profiles = body
                    .get("profiles")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_else(|| vec![json!("default")]);
                let key = format!("/1.0/instances/{name}?project={project}");
                let expanded = compute_expanded_devices(state, &key, &profiles, &devices);
                let doc = json!({
                    "name": name,
                    "type": "container",
                    "status": "Stopped",
                    "ephemeral": false,
                    "profiles": profiles,
                    "config": config,
                    "devices": devices,
                    "expanded_config": {},
                    "expanded_devices": expanded,
                });
                state.docs.insert(key, (doc.clone(), 1));
                return (200, sync(doc), Some("\"t1\"".into()));
            }
            return err(404, "not found");
        }
        if method == "PATCH" {
            let Some((existing, ver)) = state.docs.get(target).cloned() else {
                return err(404, "not found");
            };
            if if_match != Some(format!("\"t{ver}\"").as_str()) {
                return err(412, "etag mismatch");
            }
            let mut doc = existing;
            if let Some(patch) = body["config"].as_object() {
                let cfg = doc["config"].as_object_mut().expect("config object");
                for (k, v) in patch {
                    cfg.insert(k.clone(), v.clone());
                }
            }
            if let Some(profiles) = body.get("profiles").and_then(Value::as_array) {
                doc["profiles"] = Value::Array(profiles.clone());
                let own = doc["devices"].as_object().cloned().unwrap_or_default();
                let expanded = compute_expanded_devices(state, target, profiles, &own);
                doc["expanded_devices"] = Value::Object(expanded);
            }
            let new_ver = ver + 1;
            state.docs.insert(target.to_owned(), (doc.clone(), new_ver));
            return (200, sync(doc), Some(format!("\"t{new_ver}\"")));
        }
        if method == "PUT" {
            if target.contains("/state?") {
                let base = target.replace("/state?", "?");
                let Some((doc, ver)) = state.docs.get_mut(&base) else {
                    return err(404, "not found");
                };
                if body["action"] == "stop" {
                    if body["force"] == false && state.refuse_graceful_stop {
                        return err(500, "graceful stop timed out");
                    }
                    doc["status"] = json!("Stopped");
                    *ver += 1;
                    return (200, sync(json!({})), None);
                }
                return err(400, "unsupported action");
            }
            let Some((existing, ver)) = state.docs.get(target).cloned() else {
                return err(404, "not found");
            };
            if if_match != Some(format!("\"t{ver}\"").as_str()) {
                return err(412, "etag mismatch");
            }
            let mut doc = existing;
            if let Some(devices) = body.get("devices") {
                doc["devices"] = devices.clone();
                let profiles = doc
                    .get("profiles")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let own = devices.as_object().cloned().unwrap_or_default();
                let expanded = compute_expanded_devices(state, target, &profiles, &own);
                doc["expanded_devices"] = Value::Object(expanded);
            }
            let new_ver = ver + 1;
            state.docs.insert(target.to_owned(), (doc.clone(), new_ver));
            return (200, sync(doc), Some(format!("\"t{new_ver}\"")));
        }
        if method == "DELETE" {
            return match state.docs.remove(target) {
                Some(_) => (200, sync(Value::Null), None),
                None => err(404, "not found"),
            };
        }
        err(400, "unsupported method")
    }

    struct FakeProbeSystem {
        replies: Mutex<VecDeque<(Option<i32>, Vec<u8>)>>,
        curls: Mutex<Vec<Vec<String>>>,
        now: Mutex<Instant>,
    }

    impl FakeProbeSystem {
        fn new(replies: Vec<(Option<i32>, Vec<u8>)>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                curls: Mutex::new(Vec::new()),
                now: Mutex::new(Instant::now()),
            }
        }

        fn curls(&self) -> Vec<Vec<String>> {
            self.curls.lock().expect("curls").clone()
        }
    }

    impl orbit_host::System for FakeProbeSystem {
        fn status_input(
            &self,
            _seconds: u32,
            argv: &[String],
            _stdin: Option<&[u8]>,
        ) -> Result<(Option<i32>, Vec<u8>), String> {
            self.curls.lock().expect("curls").push(argv.to_vec());
            let next = self
                .replies
                .lock()
                .expect("replies")
                .pop_front()
                .unwrap_or((Some(0), b"000".to_vec()));
            Ok(next)
        }

        fn change(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
            Err("unexpected change".into())
        }

        fn run_clean(&self, _limit: Duration, _argv: &[String]) -> Result<String, String> {
            Err("unexpected run_clean".into())
        }

        fn now(&self) -> Instant {
            *self.now.lock().expect("now")
        }

        fn sleep(&self, duration: Duration) {
            *self.now.lock().expect("now") += duration;
        }
    }

    fn route(domain: &str, publication: &str) -> RouteSpec {
        RouteSpec {
            domain: domain.into(),
            publication: publication.into(),
        }
    }

    #[test]
    fn sync_environment_wakes_a_frozen_live_release() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::executor::tests::ctx();
        let mut node = Node {
            ctx: &ctx,
            id: 7,
            project: project(&ctx.roles),
            paths: Paths {
                root: dir.path().to_owned(),
                private: dir.path().join(".release"),
            },
            plan: None,
            pending_fetch: None,
            step_records_pruned: false,
        };
        fs::create_dir(&node.paths.private).unwrap();
        let commit = "a".repeat(40);
        node.save_inventory(&Inventory {
            live: Some(commit.clone()),
            old: None,
        })
        .unwrap();
        let lock = node.lock().unwrap();
        let container = "instance-7-aaaaaaaaaaaa";
        let state = Cell::new("Frozen");

        let result = node
            .sync_environment_with(
                lock,
                |_, id, live| {
                    assert_eq!(id, 7);
                    assert_eq!(live.name, container);
                    assert_eq!(state.replace("Running"), "Frozen");
                    Ok(())
                },
                |_, name| {
                    assert_eq!(name, container);
                    Ok(Some(state.get().to_owned()))
                },
                |_, name| {
                    assert_eq!(name, container);
                    Ok((false, Vec::new()))
                },
            )
            .expect("a sleeping release should wake and refresh its environment");
        assert_eq!(
            result,
            json!({"live": commit, "runtime": "uncached", "restarted": []})
        );
    }

    #[test]
    fn refresh_environment_worker_role_skips_frankenphp_reload_and_restarts_processes() {
        let restart = vec![
            "orbit-process-1-horizon.service".to_owned(),
            "orbit-process-2-ssr.service".to_owned(),
        ];

        // Worker role: runs config:cache (when cached), skips FrankenPHP reload, restarts active processes.
        let mut worker_calls: Vec<Vec<String>> = Vec::new();
        let (cached, restarted) = refresh_environment_commands(
            "/srv/workspace",
            "orbit-frankenphp.service",
            true,
            &restart,
            ReleaseRole::Worker,
            |_cwd, _secs, argv| {
                worker_calls.push(argv.iter().map(|s| (*s).to_owned()).collect());
                if argv.get(1) == Some(&"is-active") {
                    Ok(b"active\n".to_vec())
                } else {
                    Ok(Vec::new())
                }
            },
        )
        .unwrap();
        assert!(cached);
        assert_eq!(restarted, restart);
        assert!(
            !worker_calls
                .iter()
                .any(|c| c.iter().any(|a| a == "orbit-frankenphp.service")),
            "worker role must never reload FrankenPHP: {worker_calls:?}"
        );
        assert!(
            worker_calls
                .iter()
                .any(|c| c.iter().any(|a| a == "config:cache")),
            "worker role should still rebuild config:cache: {worker_calls:?}"
        );
        // Each restart follows a reset of that unit's start count, so keys set in a row never leave it down.
        for unit in &restart {
            let at = |verb: &str| {
                worker_calls
                    .iter()
                    .position(|c| c[1..] == [verb, "--", unit.as_str()])
                    .unwrap_or_else(|| panic!("no {verb} of {unit}: {worker_calls:?}"))
            };
            assert!(at("reset-failed") < at("restart"), "{worker_calls:?}");
        }

        // Combined and Web roles still reload FrankenPHP.
        for role in [ReleaseRole::Combined, ReleaseRole::Web] {
            let mut calls: Vec<Vec<String>> = Vec::new();
            refresh_environment_commands(
                "/srv/workspace",
                "orbit-frankenphp.service",
                false,
                &[],
                role,
                |_cwd, _secs, argv| {
                    calls.push(argv.iter().map(|s| (*s).to_owned()).collect());
                    Ok(Vec::new())
                },
            )
            .unwrap();
            // The start count goes first here too: the web unit cannot reload, so systemd restarts it.
            let web = "orbit-frankenphp.service";
            assert_eq!(
                calls,
                [
                    ["systemctl", "reset-failed", "--", web],
                    ["systemctl", "reload-or-restart", "--", web],
                ],
                "{role:?} must reload FrankenPHP"
            );
        }
    }

    #[test]
    fn stop_work_skips_a_release_that_is_not_running() {
        for status in [Some("Stopped"), Some("Frozen"), None] {
            let ran = Cell::new(false);
            stop_work_in(
                "instance-7-aaaaaaaaaaaa",
                "orbit",
                &["orbit-process-1.service".into()],
                |_| Ok(status.map(str::to_owned)),
                |_, _, _| {
                    ran.set(true);
                    Ok(String::new())
                },
            )
            .expect("a stopped release has no work to stop");
            assert!(!ran.get(), "{status:?} ran the stop script");
        }
        let args = std::cell::RefCell::new(Vec::new());
        stop_work_in(
            "instance-7-aaaaaaaaaaaa",
            "orbit",
            &["orbit-schedule-1.timer".into()],
            |_| Ok(Some("Running".into())),
            |name, script, a| {
                assert_eq!(name, "instance-7-aaaaaaaaaaaa");
                assert!(script.contains("\"orbit\"-schedule-*"), "{script}");
                args.borrow_mut().extend(a.iter().map(|s| (*s).to_owned()));
                Ok(String::new())
            },
        )
        .unwrap();
        assert_eq!(args.into_inner(), ["orbit-schedule-1.timer"]);
    }

    #[test]
    fn schedule_drain_waits_for_an_in_flight_run_to_finish() {
        let clock = FakeProbeSystem::new(Vec::new());
        use orbit_host::System as _;
        let start = clock.now();
        let polls = Cell::new(0);
        wait_schedule_runs(
            "instance-7-aaaaaaaaaaaa",
            Duration::from_secs(300),
            Duration::from_secs(2),
            || {
                polls.set(polls.get() + 1);
                Ok(if polls.get() < 4 {
                    vec!["orbit-schedule-1.service".into()]
                } else {
                    Vec::new()
                })
            },
            &clock,
        )
        .expect("the run finished within the wait");
        assert_eq!(polls.get(), 4);
        assert_eq!(clock.now() - start, Duration::from_secs(6));
    }

    #[test]
    fn schedule_drain_times_out_without_killing_the_run() {
        let clock = FakeProbeSystem::new(Vec::new());
        use orbit_host::System as _;
        let start = clock.now();
        let err = wait_schedule_runs(
            "instance-7-aaaaaaaaaaaa",
            Duration::from_secs(10),
            Duration::from_secs(2),
            || Ok(vec!["orbit-schedule-1.service".into()]),
            &clock,
        )
        .unwrap_err();
        assert_eq!(err.code(), "deployment.schedule_running");
        assert!(err.message().contains("orbit-schedule-1.service"), "{err}");
        assert_eq!(clock.now() - start, Duration::from_secs(10));
        assert!(clock.curls().is_empty(), "the drain ran no command");
    }

    #[test]
    fn parse_unit_list_reads_unit_names() {
        let out = "orbit-schedule-1.service loaded activating start start Orbit Schedule 1\n\
                   orbit-schedule-2.service loaded active running Orbit Schedule 2\n\n";
        assert_eq!(
            parse_unit_list(out),
            ["orbit-schedule-1.service", "orbit-schedule-2.service"]
        );
        assert!(parse_unit_list("").is_empty());
    }

    #[test]
    fn dropping_a_node_joins_its_pending_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = crate::executor::tests::ctx();
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&finished);
        let node = Node {
            ctx: &ctx,
            id: 7,
            project: project(&ctx.roles),
            paths: Paths {
                root: dir.path().to_owned(),
                private: dir.path().join(".release"),
            },
            plan: None,
            pending_fetch: Some(std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(None)
            })),
            step_records_pruned: false,
        };
        drop(node);
        assert!(finished.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn disable_web_command_disables_without_stopping_frankenphp() {
        let argv = disable_web_argv("orbit-frankenphp.service");
        assert_eq!(
            argv,
            ["systemctl", "disable", "--", "orbit-frankenphp.service"]
        );
        assert!(!argv.contains(&"--now"));
    }

    #[test]
    fn stable_service_units_keeps_web_and_running_services_only() {
        let units = vec![
            Unit {
                name: "orbit-process-1-queue.service".into(),
                running: true,
            },
            Unit {
                name: "orbit-process-2-idle.service".into(),
                running: false,
            },
            Unit {
                name: "orbit-schedule-1.timer".into(),
                running: true,
            },
        ];
        assert_eq!(
            stable_service_units("orbit-frankenphp.service", &units),
            vec!["orbit-frankenphp.service", "orbit-process-1-queue.service"]
        );
    }

    #[test]
    fn config_ensure_sets_release_keys_over_incus_socket() {
        let fake = FakeIncus::new();
        let socket = fake.socket();
        fake.insert_instance(
            "orbit-releases",
            "prepare-instance-4",
            json!({
                "name": "prepare-instance-4",
                "status": "Stopped",
                "config": {"volatile.uuid": "keep"},
                "devices": {},
                "expanded_config": {},
                "expanded_devices": {},
            }),
        );
        let sha = "a".repeat(40);
        let artifact = format!("sha256:{}", "b".repeat(64));
        config_ensure_pairs(
            Some(&socket),
            "orbit-releases",
            "prepare-instance-4",
            &[
                ("boot.autostart", "false"),
                (&format!("{KEY}target"), "instance-4"),
                (&format!("{KEY}role"), "prepare"),
                (&format!("{KEY}operation"), "op-1"),
                (&format!("{KEY}commit"), &sha),
                (&format!("{KEY}artifact"), &artifact),
            ],
        )
        .expect("patch release config");
        let patches: Vec<_> = fake
            .calls()
            .into_iter()
            .filter(|c| c.method == "PATCH")
            .collect();
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0].if_match.as_deref(), Some("\"t1\""));
        let doc = fake.doc("orbit-releases", "prepare-instance-4").unwrap();
        assert_eq!(doc["config"]["boot.autostart"], "false");
        assert_eq!(doc["config"]["user.orbit.release.role"], "prepare");
        assert_eq!(doc["config"]["volatile.uuid"], "keep");

        // Repeating the same values performs no write.
        config_ensure_pairs(
            Some(&socket),
            "orbit-releases",
            "prepare-instance-4",
            &[("boot.autostart", "false")],
        )
        .expect("idempotent");
        assert_eq!(
            fake.calls().iter().filter(|c| c.method == "PATCH").count(),
            1
        );
    }

    #[test]
    fn wake_preparation_recovers_missing_role_config_profile_and_shared_device_and_strips_legacy_pkg_cache()
     {
        let fake = FakeIncus::new();
        let socket = fake.socket();
        let pkg_cache = json!({
            "type": "disk",
            "pool": "orbit-releases",
            "source": "orbit-pkg-cache",
            "path": instances::PKG_CACHE_MOUNT,
        });
        fake.set_named_profile(
            "orbit-releases",
            "default",
            json!({"root": {"type": "disk", "path": "/", "pool": "orbit-releases"}}),
        );
        fake.set_named_profile(
            "orbit-releases",
            instances::PREPARE_PROFILE,
            json!({instances::PKG_CACHE_DEVICE: pkg_cache}),
        );
        // Simulate an existing preparation container created before the `prepare` profile existed,
        // holding only `["default"]` and a legacy container-local `pkg-cache` device.
        fake.insert_instance(
            "orbit-releases",
            "prepare-instance-4",
            json!({
                "name": "prepare-instance-4",
                "status": "Stopped",
                "profiles": ["default"],
                "config": {"volatile.uuid": "keep"},
                "devices": {instances::PKG_CACHE_DEVICE: pkg_cache},
                "expanded_config": {},
                "expanded_devices": {instances::PKG_CACHE_DEVICE: pkg_cache},
            }),
        );
        ensure_preparation_container(
            Some(&socket),
            "orbit-releases",
            "orbit-releases",
            4,
            "op-retry",
            || panic!("container already exists; must not recreate"),
        )
        .expect("recover partial preparation create");
        let doc = fake.doc("orbit-releases", "prepare-instance-4").unwrap();
        assert_eq!(doc["config"]["boot.autostart"], "false");
        assert_eq!(doc["config"]["user.orbit.release.target"], "instance-4");
        assert_eq!(doc["config"]["user.orbit.release.role"], "prepare");
        assert_eq!(doc["config"]["user.orbit.release.operation"], "op-retry");
        assert_eq!(doc["config"]["volatile.uuid"], "keep");
        assert_eq!(
            doc["profiles"],
            json!(["default", instances::PREPARE_PROFILE])
        );
        assert_eq!(
            doc["devices"]["shared"],
            json!({"type": "disk", "pool": "orbit-releases", "source": "instance-4-shared", "path": "/srv/shared"})
        );
        // Legacy local `pkg-cache` device is gone; it is inherited solely from the `prepare` profile.
        assert!(doc["devices"].get(instances::PKG_CACHE_DEVICE).is_none());
        assert_eq!(
            doc["expanded_devices"][instances::PKG_CACHE_DEVICE],
            pkg_cache
        );

        // Repeating with the same operation makes no writes.
        let writes_before = fake.calls().iter().filter(|c| c.method != "GET").count();
        ensure_preparation_container(
            Some(&socket),
            "orbit-releases",
            "orbit-releases",
            4,
            "op-retry",
            || panic!("must not recreate"),
        )
        .expect("idempotent repeat");
        assert_eq!(
            fake.calls().iter().filter(|c| c.method != "GET").count(),
            writes_before
        );
        // A new operation only patches config; profiles and devices stay untouched.
        let puts_before = fake.calls().iter().filter(|c| c.method == "PUT").count();
        ensure_preparation_container(
            Some(&socket),
            "orbit-releases",
            "orbit-releases",
            4,
            "op-2",
            || panic!("must not recreate"),
        )
        .expect("next op");
        assert_eq!(
            fake.calls().iter().filter(|c| c.method == "PUT").count(),
            puts_before,
            "devices already converged"
        );
        assert_eq!(
            fake.doc("orbit-releases", "prepare-instance-4").unwrap()["config"]["user.orbit.release.operation"],
            "op-2"
        );
    }

    #[test]
    fn cloned_release_container_uses_default_profile_only_and_never_carries_pkg_cache() {
        let fake = FakeIncus::new();
        let socket = fake.socket();
        let shared = json!({
            "type": "disk",
            "pool": "orbit-releases",
            "source": "instance-4-shared",
            "path": "/srv/shared",
        });
        let pkg_cache = json!({
            "type": "disk",
            "pool": "orbit-releases",
            "source": "orbit-pkg-cache",
            "path": instances::PKG_CACHE_MOUNT,
        });
        fake.set_named_profile(
            "orbit-releases",
            "default",
            json!({"root": {"type": "disk", "path": "/", "pool": "orbit-releases"}}),
        );
        fake.set_named_profile(
            "orbit-releases",
            instances::PREPARE_PROFILE,
            json!({instances::PKG_CACHE_DEVICE: pkg_cache}),
        );
        // Preparation uses `["default", "prepare"]` so `pkg-cache` is only in `expanded_devices`.
        fake.insert_instance(
            "orbit-releases",
            "prepare-instance-4",
            json!({
                "name": "prepare-instance-4",
                "type": "container",
                "status": "Running",
                "ephemeral": false,
                "profiles": ["default", instances::PREPARE_PROFILE],
                "config": {
                    "user.orbit.release.target": "instance-4",
                    "user.orbit.release.role": "prepare",
                    "user.orbit.release.operation": "op-1",
                },
                "devices": {
                    "shared": shared,
                },
                "expanded_config": {},
                "expanded_devices": {
                    "root": {"type": "disk", "path": "/", "pool": "orbit-releases"},
                    "shared": shared,
                    "pkg-cache": pkg_cache,
                },
            }),
        );
        fake.insert_query(
            "/1.0/instances/prepare-instance-4/snapshots/built-op-1?project=orbit-releases",
            json!({"name": "built-op-1", "profiles": ["default", "prepare"], "config": {}}),
        );

        clone_release_from_snapshot(
            Some(&socket),
            "orbit-releases",
            "prepare-instance-4",
            "built-op-1",
            "instance-4-aaaaaaaaaaaa",
        )
        .expect("clone release without shared package cache");

        // Live release explicitly carries ONLY `["default"]`, keeps `shared`, and has ZERO
        // shared package cache mount anywhere.
        let release = fake
            .doc("orbit-releases", "instance-4-aaaaaaaaaaaa")
            .expect("cloned release container");
        assert_eq!(release["status"], "Stopped");
        assert_eq!(release["profiles"], json!(["default"]));
        assert_eq!(release["devices"]["shared"], shared);
        assert!(
            release["devices"]
                .get(instances::PKG_CACHE_DEVICE)
                .is_none(),
            "live release container must never carry pkg-cache in devices: {release}"
        );
        assert!(
            release["expanded_devices"]
                .get(instances::PKG_CACHE_DEVICE)
                .is_none(),
            "live release container must never carry pkg-cache in expanded_devices: {release}"
        );
        assert!(!release.to_string().contains(instances::PKG_CACHE_MOUNT));
        assert!(!release.to_string().contains("orbit-pkg-cache"));

        // Preparation container retains `["default", "prepare"]` and its inherited `pkg-cache`.
        let prep = fake
            .doc("orbit-releases", "prepare-instance-4")
            .expect("preparation container");
        assert_eq!(prep["profiles"], json!(["default", "prepare"]));
        assert_eq!(
            prep["expanded_devices"][instances::PKG_CACHE_DEVICE],
            pkg_cache
        );

        // Deleting preparation detaches `shared` and removes the container cleanly even with
        // the non-dependent `prepare` profile volume attached.
        delete_container(Some(&socket), "orbit-releases", "prepare-instance-4")
            .expect("delete preparation container");
        assert!(fake.doc("orbit-releases", "prepare-instance-4").is_none());
    }

    #[test]
    fn retry_path_enforces_default_profile_strips_legacy_pkg_cache_and_refuses_poisoned_default() {
        let fake = FakeIncus::new();
        let socket = fake.socket();
        let pkg_cache = json!({
            "type": "disk",
            "pool": "orbit-releases",
            "source": "orbit-pkg-cache",
            "path": instances::PKG_CACHE_MOUNT,
        });
        fake.set_named_profile(
            "orbit-releases",
            "default",
            json!({"root": {"type": "disk", "path": "/", "pool": "orbit-releases"}}),
        );
        fake.set_named_profile(
            "orbit-releases",
            instances::PREPARE_PROFILE,
            json!({instances::PKG_CACHE_DEVICE: pkg_cache}),
        );
        // Simulate a stopped candidate left behind on a retry carrying BOTH `prepare` profile AND
        // a legacy local `pkg-cache` device.
        fake.insert_instance(
            "orbit-releases",
            "instance-4-bbbbbbbbbbbb",
            json!({
                "name": "instance-4-bbbbbbbbbbbb",
                "type": "container",
                "status": "Stopped",
                "profiles": ["default", instances::PREPARE_PROFILE],
                "config": {},
                "devices": {
                    "shared": {"type": "disk", "pool": "orbit-releases", "source": "instance-4-shared", "path": "/srv/shared"},
                    "pkg-cache": pkg_cache,
                },
                "expanded_config": {},
                "expanded_devices": {
                    "root": {"type": "disk", "path": "/", "pool": "orbit-releases"},
                    "shared": {"type": "disk", "pool": "orbit-releases", "source": "instance-4-shared", "path": "/srv/shared"},
                    "pkg-cache": pkg_cache,
                },
            }),
        );

        ensure_release_isolated_from_pkg_cache(
            Some(&socket),
            "orbit-releases",
            "instance-4-bbbbbbbbbbbb",
        )
        .expect("retry path strips prepare profile and legacy local pkg-cache");

        let release = fake
            .doc("orbit-releases", "instance-4-bbbbbbbbbbbb")
            .expect("candidate");
        assert_eq!(release["profiles"], json!(["default"]));
        assert!(
            release["devices"]
                .get(instances::PKG_CACHE_DEVICE)
                .is_none()
        );
        assert!(
            release["expanded_devices"]
                .get(instances::PKG_CACHE_DEVICE)
                .is_none()
        );
        assert!(!release.to_string().contains(instances::PKG_CACHE_MOUNT));

        // If `default` itself is ever misconfigured to include `pkg-cache`, refuse to boot.
        fake.insert_instance(
            "orbit-releases",
            "instance-4-cccccccccccc",
            json!({
                "name": "instance-4-cccccccccccc",
                "type": "container",
                "status": "Stopped",
                "profiles": ["default"],
                "config": {},
                "devices": {},
                "expanded_config": {},
                "expanded_devices": {
                    "root": {"type": "disk", "path": "/", "pool": "orbit-releases"},
                    "pkg-cache": pkg_cache,
                },
            }),
        );
        let err = ensure_release_isolated_from_pkg_cache(
            Some(&socket),
            "orbit-releases",
            "instance-4-cccccccccccc",
        )
        .expect_err("poisoned default profile must fail closed before boot");
        assert_eq!(err.code(), "deployment.isolation_violation");
    }

    #[test]
    fn attach_shared_uses_device_ensure_over_incus_socket() {
        let fake = FakeIncus::new();
        let socket = fake.socket();
        fake.insert_instance(
            "orbit-releases",
            "prepare-instance-4",
            json!({
                "name": "prepare-instance-4",
                "status": "Stopped",
                "config": {},
                "devices": {},
                "expanded_config": {},
                "expanded_devices": {},
            }),
        );
        attach_shared(
            Some(&socket),
            "orbit-releases",
            "prepare-instance-4",
            "orbit-releases",
            "instance-4-shared",
        )
        .expect("attach shared");
        let doc = fake.doc("orbit-releases", "prepare-instance-4").unwrap();
        assert_eq!(
            doc["devices"]["shared"],
            json!({"type": "disk", "pool": "orbit-releases", "source": "instance-4-shared", "path": "/srv/shared"})
        );
        // Repeating changes nothing.
        attach_shared(
            Some(&socket),
            "orbit-releases",
            "prepare-instance-4",
            "orbit-releases",
            "instance-4-shared",
        )
        .expect("repeat");
        assert_eq!(fake.calls().iter().filter(|c| c.method == "PUT").count(), 1);
    }

    #[test]
    fn pin_address_merges_own_and_inherited_eth0_over_incus_socket() {
        let fake = FakeIncus::new();
        let socket = fake.socket();
        let profile_eth0 = json!({
            "type": "nic",
            "name": "eth0",
            "network": "orbitinst0",
            "security.acls": "orbit-instances",
        });
        // Case 1: eth0 inherited from profile only -> promoted and merged with ipv4.address.
        fake.set_profile_devices(
            "orbit-releases",
            "instance-4-aaaaaaaaaaaa",
            json!({"eth0": profile_eth0}),
        );
        fake.insert_instance(
            "orbit-releases",
            "instance-4-aaaaaaaaaaaa",
            json!({
                "name": "instance-4-aaaaaaaaaaaa",
                "status": "Running",
                "config": {},
                "devices": {},
                "expanded_config": {},
                "expanded_devices": {"eth0": profile_eth0},
            }),
        );
        pin_address(
            Some(&socket),
            "orbit-releases",
            "instance-4-aaaaaaaaaaaa",
            "10.253.0.41",
        )
        .expect("pin inherited eth0");
        let doc = fake
            .doc("orbit-releases", "instance-4-aaaaaaaaaaaa")
            .unwrap();
        assert_eq!(doc["devices"]["eth0"]["ipv4.address"], "10.253.0.41");
        assert_eq!(doc["devices"]["eth0"]["security.acls"], "orbit-instances");
        assert_eq!(doc["devices"]["eth0"]["network"], "orbitinst0");

        // Case 2: same IP is a no-op; different IP fails with release.container_address_changed.
        let puts_before = fake.calls().iter().filter(|c| c.method == "PUT").count();
        pin_address(
            Some(&socket),
            "orbit-releases",
            "instance-4-aaaaaaaaaaaa",
            "10.253.0.41",
        )
        .expect("same ip");
        assert_eq!(
            fake.calls().iter().filter(|c| c.method == "PUT").count(),
            puts_before
        );
        assert_eq!(
            pin_address(
                Some(&socket),
                "orbit-releases",
                "instance-4-aaaaaaaaaaaa",
                "10.253.0.99",
            )
            .unwrap_err()
            .code(),
            "release.container_address_changed"
        );

        // Case 3: eth0 already owned with Instance ACL -> merged without losing ACL.
        let own_eth0 = json!({
            "type": "nic",
            "name": "eth0",
            "network": "orbitinst0",
            "security.acls": "orbit-instances,orbit-instance-4",
        });
        fake.insert_instance(
            "orbit-releases",
            "instance-4-bbbbbbbbbbbb",
            json!({
                "name": "instance-4-bbbbbbbbbbbb",
                "status": "Running",
                "config": {},
                "devices": {"eth0": own_eth0},
                "expanded_config": {},
                "expanded_devices": {"eth0": own_eth0},
            }),
        );
        pin_address(
            Some(&socket),
            "orbit-releases",
            "instance-4-bbbbbbbbbbbb",
            "10.253.0.42",
        )
        .expect("pin own eth0");
        let doc = fake
            .doc("orbit-releases", "instance-4-bbbbbbbbbbbb")
            .unwrap();
        assert_eq!(doc["devices"]["eth0"]["ipv4.address"], "10.253.0.42");
        assert_eq!(
            doc["devices"]["eth0"]["security.acls"],
            "orbit-instances,orbit-instance-4"
        );
    }

    /// A transfer between nodes on different bridge subnets: Incus refuses to import a NIC that reserves an address
    /// outside the destination's subnet, or one reserved there already. The export drops the reservation on the source
    /// first ([`incus::unpin_address`], keeping every other key), so the destination accepts the NIC; a repeat changes
    /// nothing.
    #[test]
    fn an_export_without_its_reserved_address_imports_on_another_subnet() {
        let source = FakeIncus::new();
        let destination = FakeIncus::new();
        source.insert_network("orbitinst0", "10.253.0.1/24");
        destination.insert_network("orbitinst0", "10.253.2.1/24");
        let eth0 = |ip: &str| {
            json!({
                "type": "nic",
                "name": "eth0",
                "network": "orbitinst0",
                "security.acls": "orbit-instances,orbit-instance-4",
                "ipv4.address": ip,
            })
        };
        let container = |eth0: Value| {
            json!({
                "name": "instance-4",
                "status": "Stopped",
                "config": {},
                "devices": {"eth0": eth0},
                "expanded_config": {},
                "expanded_devices": {"eth0": eth0},
            })
        };
        source.insert_instance("orbit-dev", "instance-4", container(eth0("10.253.0.20")));

        // The pinned export is refused on the other subnet, and on the same subnet where another container holds it.
        let pinned = source.doc("orbit-dev", "instance-4").unwrap();
        let err = destination
            .import_instance("orbit-dev", "instance-4", pinned.clone())
            .unwrap_err();
        assert!(err.message().contains("not within network"), "{err}");
        let same_subnet = FakeIncus::new();
        same_subnet.insert_network("orbitinst0", "10.253.0.1/24");
        same_subnet.insert_instance("orbit-dev", "instance-9", container(eth0("10.253.0.20")));
        let err = same_subnet
            .import_instance("orbit-dev", "instance-4", pinned)
            .unwrap_err();
        assert!(err.message().contains("already reserved"), "{err}");

        let socket = source.socket();
        incus::unpin_address(Some(&socket), "orbit-dev", "instance-4").expect("unpin");
        let doc = source.doc("orbit-dev", "instance-4").unwrap();
        assert!(
            doc["devices"]["eth0"].get("ipv4.address").is_none(),
            "{doc}"
        );
        assert_eq!(
            doc["devices"]["eth0"]["security.acls"],
            "orbit-instances,orbit-instance-4"
        );
        assert_eq!(doc["devices"]["eth0"]["network"], "orbitinst0");
        destination
            .import_instance("orbit-dev", "instance-4", doc)
            .expect("the unpinned export imports on the destination's subnet");
        let puts = source.calls().iter().filter(|c| c.method == "PUT").count();
        incus::unpin_address(Some(&socket), "orbit-dev", "instance-4").expect("repeat");
        assert_eq!(
            source.calls().iter().filter(|c| c.method == "PUT").count(),
            puts
        );
    }

    #[test]
    fn stop_release_uses_graceful_then_force_over_incus_socket() {
        let fake = FakeIncus::new();
        let socket = fake.socket();
        fake.insert_instance(
            "orbit-releases",
            "instance-4-aaaaaaaaaaaa",
            json!({
                "name": "instance-4-aaaaaaaaaaaa",
                "status": "Running",
                "ephemeral": false,
                "config": {},
                "devices": {},
                "expanded_devices": {},
            }),
        );
        // Graceful stop fails -> orbit-incus falls back to force stop automatically.
        fake.state.lock().expect("state").refuse_graceful_stop = true;
        stop_release(Some(&socket), "orbit-releases", "instance-4-aaaaaaaaaaaa")
            .expect("graceful fallback to force");
        let state_puts: Vec<_> = fake
            .calls()
            .into_iter()
            .filter(|c| c.method == "PUT" && c.target.contains("/state?"))
            .collect();
        assert_eq!(state_puts.len(), 2);
        assert_eq!(state_puts[0].body["action"], "stop");
        assert_eq!(state_puts[0].body["force"], false);
        assert_eq!(state_puts[1].body["action"], "stop");
        assert_eq!(state_puts[1].body["force"], true);
        assert_eq!(
            fake.doc("orbit-releases", "instance-4-aaaaaaaaaaaa")
                .unwrap()["status"],
            "Stopped"
        );

        // Already stopped performs no PUT.
        stop_release(Some(&socket), "orbit-releases", "instance-4-aaaaaaaaaaaa")
            .expect("already stopped");
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|c| c.method == "PUT" && c.target.contains("/state?"))
                .count(),
            2
        );
    }

    #[test]
    fn delete_container_stops_detaches_shared_and_deletes_over_incus_socket() {
        let fake = FakeIncus::new();
        let socket = fake.socket();
        let shared = json!({
            "type": "disk",
            "pool": "orbit-releases",
            "source": "instance-4-shared",
            "path": "/srv/shared",
        });
        fake.insert_instance(
            "orbit-releases",
            "instance-4-aaaaaaaaaaaa",
            json!({
                "name": "instance-4-aaaaaaaaaaaa",
                "status": "Running",
                "ephemeral": false,
                "config": {},
                "devices": {"shared": shared},
                "expanded_devices": {"shared": shared},
            }),
        );
        delete_container(Some(&socket), "orbit-releases", "instance-4-aaaaaaaaaaaa")
            .expect("delete release");
        assert!(
            fake.doc("orbit-releases", "instance-4-aaaaaaaaaaaa")
                .is_none()
        );
        let methods: Vec<_> = fake
            .calls()
            .into_iter()
            .filter(|c| c.method != "GET")
            .map(|c| (c.method, c.target))
            .collect();
        assert_eq!(
            methods,
            vec![
                (
                    "PUT".into(),
                    "/1.0/instances/instance-4-aaaaaaaaaaaa/state?project=orbit-releases".into(),
                ),
                (
                    "PUT".into(),
                    "/1.0/instances/instance-4-aaaaaaaaaaaa?project=orbit-releases".into(),
                ),
                (
                    "DELETE".into(),
                    "/1.0/instances/instance-4-aaaaaaaaaaaa?project=orbit-releases".into(),
                ),
            ]
        );
        // Deleting an already absent container succeeds with no writes.
        delete_container(Some(&socket), "orbit-releases", "instance-4-aaaaaaaaaaaa")
            .expect("absent");
    }

    #[test]
    fn list_containers_and_pool_resources_query_incus_socket() {
        let fake = FakeIncus::new();
        let socket = fake.socket();
        fake.insert_query(
            "/1.0/instances?project=orbit-releases",
            json!([
                "/1.0/instances/prepare-instance-4?project=orbit-releases",
                "/1.0/instances/instance-4-aaaaaaaaaaaa?project=orbit-releases",
            ]),
        );
        fake.insert_query(
            "/1.0/storage-pools/orbit-releases/resources",
            json!({"space": {"total": 1000, "used": 250}}),
        );
        assert_eq!(
            Local::at(&socket)
                .instance_names("orbit-releases", Instant::now() + Duration::from_secs(30))
                .expect("list"),
            vec!["prepare-instance-4", "instance-4-aaaaaaaaaaaa"]
        );
        let res = Local::at(&socket)
            .pool_space("orbit-releases", Instant::now() + Duration::from_secs(30))
            .expect("pool resources");
        assert_eq!(res.total, 1000);
        assert_eq!(res.used, 250);
    }

    #[test]
    fn candidate_identity_requires_the_sealed_artifact() {
        let identity = [
            (format!("{KEY}commit"), "revision"),
            (format!("{KEY}artifact"), "artifact"),
        ];
        let mut candidate = incus::Present {
            status: String::from("Stopped"),
            config: identity
                .iter()
                .map(|(key, value)| (key.clone(), (*value).to_owned()))
                .collect(),
            snapshots: Vec::new(),
        };
        check_candidate_identity(&candidate, &identity).unwrap();
        candidate
            .config
            .insert(format!("{KEY}artifact"), "different".into());
        assert_eq!(
            check_candidate_identity(&candidate, &identity)
                .unwrap_err()
                .code(),
            "deployment.selection_invalid"
        );
    }

    #[test]
    fn memory_measurement_reports_raw_counters_and_rejects_missing_file_cache_data() {
        let dir = tempfile::tempdir().unwrap();
        let group = dir.path();
        fs::write(group.join("memory.current"), "1000\n").unwrap();
        fs::write(group.join("memory.swap.current"), "20\n").unwrap();
        fs::write(
            group.join("memory.stat"),
            "inactive_file 250\nactive_file 50\n",
        )
        .unwrap();
        assert_eq!(
            read_memory(group).unwrap(),
            Memory {
                current: 1000,
                swap: 20,
                inactive_file: 250,
                active_file: 50
            }
        );
        fs::write(group.join("memory.stat"), "inactive_file 250\n").unwrap();
        assert!(read_memory(group).unwrap_err().contains("active_file"));
    }

    #[test]
    fn probe_ready_uses_host_probe_for_three_consecutive_200_rounds() {
        // The second round fails on its second route. It resets the first successful round.
        let replies = [
            "200", "200", "200", "204", "200", "200", "200", "200", "200", "200",
        ]
        .map(|code| (Some(0), code.as_bytes().to_vec()))
        .into();
        let system = FakeProbeSystem::new(replies);
        let routes = vec![route("a.orbit", "private"), route("b.orbit", "public")];
        probe_ready(
            &system,
            "10.253.0.41",
            "/up",
            &routes,
            Duration::from_secs(60),
        )
        .expect("3 rounds of 200");
        let curls = system.curls();
        assert_eq!(curls.len(), 10);
        for argv in &curls {
            assert_eq!(argv[0], "/usr/bin/curl");
            assert_eq!(argv[1], "-q");
            assert!(argv.windows(2).any(|p| p == ["--proto", "=http,https"]));
            assert!(argv.windows(2).any(|p| p == ["--max-redirs", "0"]));
            assert!(
                argv.windows(2)
                    .any(|p| p == ["--header", "X-Forwarded-Proto: https"])
            );
            assert_eq!(
                argv.last().map(String::as_str),
                Some("http://10.253.0.41:8080/up")
            );
        }
        // A non-200 success status never satisfies readiness.
        let other_success = FakeProbeSystem::new(vec![(Some(0), b"204".to_vec()); 100]);
        let err = probe_ready(
            &other_success,
            "10.253.0.41",
            "/up",
            &[route("a.orbit", "private")],
            Duration::from_secs(3),
        )
        .unwrap_err();
        assert!(err.message().starts_with("deployment.not_ready:"), "{err}");
        assert!(!other_success.curls().is_empty());
    }

    #[test]
    fn probe_public_and_observe_statuses_use_host_probe_with_resolve_and_ca() {
        let routes = vec![
            route("priv.orbit", "private"),
            route("pub.example.com", "public"),
        ];
        let system =
            FakeProbeSystem::new(vec![(Some(0), b"200".to_vec()), (Some(0), b"200".to_vec())]);
        probe_public(
            &system,
            &routes,
            443,
            "/up",
            Some("/var/lib/caddy/root.crt"),
            Duration::from_secs(10),
        )
        .expect("public probe");
        let curls = system.curls();
        assert_eq!(curls.len(), 2);
        assert!(
            curls[0]
                .windows(2)
                .any(|p| p == ["--resolve", "priv.orbit:443:127.0.0.1"])
        );
        assert!(
            curls[0]
                .windows(2)
                .any(|p| p == ["--cacert", "/var/lib/caddy/root.crt"])
        );
        assert!(
            curls[1]
                .windows(2)
                .any(|p| p == ["--resolve", "pub.example.com:443:127.0.0.1"])
        );
        assert!(!curls[1].iter().any(|p| p == "--cacert"));

        // observe_public_statuses reads any 100..=599 status (e.g. 503 before first release) via status: "any".
        let obs =
            FakeProbeSystem::new(vec![(Some(0), b"503".to_vec()), (Some(0), b"200".to_vec())]);
        let codes =
            observe_public_statuses(&obs, &routes, 8443, "/up", Some("/var/lib/caddy/root.crt"))
                .expect("statuses");
        assert_eq!(codes, vec![503, 200]);
        assert!(
            obs.curls()[0]
                .windows(2)
                .any(|p| p == ["--output", "/dev/null"])
        );
        // Private route without a readable CA fails before calling curl.
        let no_ca = FakeProbeSystem::new(vec![]);
        assert!(
            observe_public_statuses(&no_ca, &[route("priv.orbit", "private")], 443, "/up", None)
                .unwrap_err()
                .message()
                .starts_with("deployment.not_ready:")
        );
        assert!(no_ca.curls().is_empty());
    }

    #[test]
    fn names_follow_orbits_release_containers() {
        assert_eq!(prep_name(7), "prepare-instance-7");
        assert_eq!(release_name(7, &"ab".repeat(20)), "instance-7-abababababab");
        assert_eq!(volume_name(7), "instance-7-shared");
        assert_eq!(short("c1"), "c1");
    }

    #[test]
    fn writes_replace_files_whole() {
        let dir = std::env::temp_dir().join(format!("orbit-release-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("inventory.json");
        write_json(
            &path,
            &Inventory {
                live: Some("a".into()),
                old: None,
            },
        )
        .unwrap();
        let read: Inventory = read_json(&path).unwrap().unwrap();
        assert_eq!(read.live.as_deref(), Some("a"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            read_json::<Inventory>(&dir.join("absent.json"))
                .unwrap()
                .is_none()
        );
        let held = lock(&dir.join("lock")).unwrap();
        drop(held);
        lock(&dir.join("lock")).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn digest_script_skips_vendor_and_node_modules_trees_but_tracks_assets_and_manifests() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let run = |cmd: &str, args: &[&str]| {
            let out = std::process::Command::new(cmd)
                .args(args)
                .current_dir(ws)
                .output()
                .expect("run command");
            assert!(
                out.status.success(),
                "{cmd} {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        run("git", &["init", "-q"]);
        run("git", &["config", "user.email", "test@example.com"]);
        run("git", &["config", "user.name", "Test"]);
        fs::create_dir_all(ws.join("public/build")).unwrap();
        fs::create_dir_all(ws.join("vendor/composer")).unwrap();
        fs::create_dir_all(ws.join("vendor/pkg")).unwrap();
        fs::create_dir_all(ws.join("node_modules/pkg")).unwrap();
        fs::write(ws.join("public/build/app.js"), "console.log(1)\n").unwrap();
        fs::write(ws.join("vendor/composer/installed.json"), r#"{"v":1}"#).unwrap();
        fs::write(ws.join("vendor/pkg/a.php"), "<?php\n").unwrap();
        fs::write(ws.join("node_modules/.package-lock.json"), r#"{"v":1}"#).unwrap();
        fs::write(ws.join("node_modules/pkg/index.js"), "export {}\n").unwrap();
        run("git", &["add", "public/build/app.js"]);
        run("git", &["commit", "-q", "-m", "init"]);

        let head = || run("sh", &["-ec", &head_script()]).trim().to_owned();
        assert_eq!(head().len(), 40);
        let digest = || {
            run(
                "bash",
                &[
                    "-euc",
                    DIGEST_SCRIPT,
                    "bash",
                    ws.to_str().unwrap(),
                    "",
                    &head(),
                ],
            )
            .trim()
            .to_owned()
        };
        let d1 = digest();
        assert_eq!(d1.len(), 64, "{d1}");
        assert!(d1.bytes().all(|b| b.is_ascii_hexdigit()));

        // Arbitrary files inside vendor/ and node_modules/ are pruned from full hashing.
        fs::write(ws.join("vendor/pkg/a.php"), "<?php // changed\n").unwrap();
        fs::write(ws.join("node_modules/pkg/index.js"), "export const x = 1\n").unwrap();
        assert_eq!(digest(), d1);

        // Installed dependency manifests still change the digest.
        fs::write(ws.join("vendor/composer/installed.json"), r#"{"v":2}"#).unwrap();
        let d2 = digest();
        assert_ne!(d2, d1);

        // Built outputs still change the digest.
        fs::write(ws.join("public/build/app.js"), "console.log(2)\n").unwrap();
        let d3 = digest();
        assert_ne!(d3, d2);
    }

    #[test]
    fn preparation_git_scripts_ignore_the_workspaces_hooks_monitor_and_replace_refs() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        fs::create_dir_all(&ws).unwrap();
        let run = |program: &str, args: &[&str]| {
            let out = std::process::Command::new(program)
                .current_dir(&ws)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{program} {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        run("git", &["init", "-q", "-b", "main"]);
        run("git", &["config", "user.email", "test@orbit.test"]);
        run("git", &["config", "user.name", "Orbit Test"]);
        fs::write(ws.join("index.php"), "<?php echo 1;\n").unwrap();
        run("git", &["add", "index.php"]);
        run("git", &["commit", "-q", "-m", "first"]);
        let first = run("git", &["rev-parse", "HEAD"]);
        fs::write(ws.join("index.php"), "<?php echo 2;\n").unwrap();
        run("git", &["commit", "-qam", "second"]);
        let second = run("git", &["rev-parse", "HEAD"]);

        // What an earlier build could leave in the reused container: a replace ref that makes `HEAD` read as another
        // commit, and a monitor and hooks that run a program (a failing `reference-transaction` hook also aborts updates).
        run("git", &["replace", &second, &first]);
        assert_eq!(
            run("git", &["rev-parse", "HEAD:index.php"]),
            run("git", &["rev-parse", &format!("{first}:index.php")])
        );
        let marker = dir.path().join("ran");
        let program = dir.path().join("program");
        fs::write(
            &program,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        for hook in [
            "post-checkout",
            "reference-transaction",
            "post-index-change",
        ] {
            fs::copy(&program, ws.join(".git/hooks").join(hook)).unwrap();
        }
        run(
            "git",
            &["config", "core.fsmonitor", program.to_str().unwrap()],
        );

        assert_eq!(run("sh", &["-ec", &head_script()]), second);
        assert_eq!(
            run("bash", &["-euc", &prep_git_state_script(), "bash", &first]),
            "HAS_COMMIT"
        );
        run(
            "bash",
            &["-euc", &checkout_script(false), "bash", "main", &second, ""],
        );
        assert_eq!(
            fs::read_to_string(ws.join("index.php")).unwrap(),
            "<?php echo 2;\n"
        );
        assert!(!marker.exists(), "a workspace hook or monitor ran");
    }

    #[test]
    fn checkout_script_blocks_ext_protocol_override_in_workspace_config() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        fs::create_dir_all(&ws).unwrap();
        let run = |program: &str, args: &[&str]| {
            let out = std::process::Command::new(program)
                .current_dir(&ws)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{program} {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        run("git", &["init", "-q", "-b", "main"]);
        run("git", &["config", "user.email", "test@orbit.test"]);
        run("git", &["config", "user.name", "Orbit Test"]);
        fs::write(ws.join("index.php"), "<?php echo 1;\n").unwrap();
        run("git", &["add", "index.php"]);
        run("git", &["commit", "-q", "-m", "first"]);
        let first = run("git", &["rev-parse", "HEAD"]);

        let marker = dir.path().join("pwned");
        run("git", &["config", "protocol.ext.allow", "always"]);
        run(
            "git",
            &[
                "config",
                &format!("url.ext::touch {} #.insteadOf", marker.display()),
                "/tmp/release.bundle",
            ],
        );
        let out = std::process::Command::new("bash")
            .current_dir(&ws)
            .args(["-euc", &checkout_script(true), "bash", "main", &first, ""])
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "checkout_script(true) must refuse ext protocol"
        );
        assert!(!marker.exists(), "ext protocol executed!");
    }

    #[test]
    fn parse_captured_work_reads_batched_unit_states() {
        let out = "orbit-process-1-ssr.service\t1\t1\norbit-schedule-2.timer\t0\t1\n\n";
        assert_eq!(
            parse_captured_work(out),
            vec![
                UnitState {
                    name: "orbit-process-1-ssr.service".into(),
                    active: true,
                    enabled: true,
                },
                UnitState {
                    name: "orbit-schedule-2.timer".into(),
                    active: false,
                    enabled: true,
                },
            ]
        );
    }

    #[test]
    fn parse_prep_git_state_recognizes_existing_commit_head_and_fresh() {
        assert_eq!(
            parse_prep_git_state("HAS_COMMIT\n"),
            PrepGitState::HasCommit
        );
        let sha = "a".repeat(40);
        assert_eq!(
            parse_prep_git_state(&format!("HEAD:{sha}\n")),
            PrepGitState::Head(sha)
        );
        assert_eq!(parse_prep_git_state("HEAD:\n"), PrepGitState::Fresh);
        assert_eq!(
            parse_prep_git_state("HEAD:not-a-sha\n"),
            PrepGitState::Fresh
        );
        assert_eq!(parse_prep_git_state("FRESH\n"), PrepGitState::Fresh);
        assert_eq!(parse_prep_git_state(""), PrepGitState::Fresh);
    }

    #[test]
    fn checkout_script_preserves_dependency_and_cache_trees_for_subdirectory_apps() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let run = |program: &str, args: &[&str]| {
            let out = std::process::Command::new(program)
                .current_dir(ws)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{program} {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        run("git", &["init", "-q", "-b", "main"]);
        run("git", &["config", "user.email", "test@orbit.test"]);
        run("git", &["config", "user.name", "Orbit Test"]);
        fs::create_dir_all(ws.join("apps/web/vendor/pkg")).unwrap();
        fs::create_dir_all(ws.join("apps/web/node_modules/pkg")).unwrap();
        fs::create_dir_all(ws.join("apps/web/bootstrap/cache")).unwrap();
        fs::write(ws.join("apps/web/index.php"), "<?php echo 1;\n").unwrap();
        fs::write(
            ws.join(".gitignore"),
            "vendor/\nnode_modules/\nbootstrap/cache/*.php\n",
        )
        .unwrap();
        run("git", &["add", ".gitignore", "apps/web/index.php"]);
        run("git", &["commit", "-q", "-m", "init"]);
        let sha = run("git", &["rev-parse", "HEAD"]).trim().to_owned();

        // Ignored dependency/cache files in subdirectory app plus an untracked junk file.
        fs::write(ws.join("apps/web/vendor/pkg/a.php"), "vendor\n").unwrap();
        fs::write(ws.join("apps/web/node_modules/pkg/a.js"), "nm\n").unwrap();
        fs::write(ws.join("apps/web/bootstrap/cache/packages.php"), "cache\n").unwrap();
        fs::write(ws.join("apps/web/untracked.tmp"), "junk\n").unwrap();

        run(
            "bash",
            &[
                "-euc",
                &checkout_script(false),
                "bash",
                "main",
                &sha,
                "apps/web",
            ],
        );
        assert!(ws.join("apps/web/vendor/pkg/a.php").exists());
        assert!(ws.join("apps/web/node_modules/pkg/a.js").exists());
        assert!(ws.join("apps/web/bootstrap/cache/packages.php").exists());
        assert!(!ws.join("apps/web/untracked.tmp").exists());
    }

    #[test]
    fn ready_check_script_verifies_git_head_and_orbit_release_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).unwrap();

        let write_stub = |name: &str, body: &str| {
            let p = bin.join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_stub("systemctl", "#!/bin/sh\nexit 0\n");
        write_stub("php", "#!/bin/sh\nexit 0\n");
        write_stub(
            "runuser",
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  if [ \"$1\" = \"--\" ]; then shift; break; fi\n  shift\ndone\nexec \"$@\"\n",
        );

        let path_env = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let run_ready = |ws: &Path, expected_sha: &str| {
            std::process::Command::new("bash")
                .env("PATH", &path_env)
                .args([
                    "-euc",
                    READY_CHECK_SCRIPT,
                    "bash",
                    expected_sha,
                    ws.to_str().unwrap(),
                    "0",
                    "orbit-web.service",
                    ws.to_str().unwrap(),
                ])
                .output()
                .expect("run READY_CHECK_SCRIPT")
        };

        // 1) Workspace with `.git`: matching HEAD passes, mismatched HEAD exits 11 with READY_ERR:revision.
        let git_ws = dir.path().join("git-ws");
        fs::create_dir_all(&git_ws).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&git_ws)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "test@orbit.test"]);
        git(&["config", "user.name", "Orbit Test"]);
        fs::write(git_ws.join("index.php"), "<?php\n").unwrap();
        git(&["add", "index.php"]);
        git(&["commit", "-q", "-m", "init"]);
        let head_sha = git(&["rev-parse", "HEAD"]).trim().to_owned();
        let wrong_sha = "f".repeat(40);
        assert_ne!(head_sha, wrong_sha);

        let ok_git = run_ready(&git_ws, &head_sha);
        assert!(
            ok_git.status.success(),
            "expected .git match to pass: {}",
            String::from_utf8_lossy(&ok_git.stderr)
        );

        let bad_git = run_ready(&git_ws, &wrong_sha);
        assert_eq!(bad_git.status.code(), Some(11));
        assert!(
            String::from_utf8_lossy(&bad_git.stderr).contains("READY_ERR:revision"),
            "{}",
            String::from_utf8_lossy(&bad_git.stderr)
        );

        // 2) Stripped workspace (no `.git`) with valid `.orbit-release` stamp passes.
        let stamped_ws = dir.path().join("stamped-ws");
        fs::create_dir_all(&stamped_ws).unwrap();
        let stamp = format_release_stamp(&head_sha, 42);
        assert_eq!(stamp, format!("commit={head_sha}\ninstance_id=42\n"));
        fs::write(stamped_ws.join(ORBIT_RELEASE_STAMP_FILE), &stamp).unwrap();

        let ok_stamp = run_ready(&stamped_ws, &head_sha);
        assert!(
            ok_stamp.status.success(),
            "expected valid .orbit-release to pass: {}",
            String::from_utf8_lossy(&ok_stamp.stderr)
        );

        // 3) Stripped workspace with mismatched `.orbit-release` fails cleanly.
        let bad_stamp = run_ready(&stamped_ws, &wrong_sha);
        assert_eq!(bad_stamp.status.code(), Some(11));
        let stderr = String::from_utf8_lossy(&bad_stamp.stderr);
        assert!(
            stderr.contains("READY_ERR:revision:stamp_mismatch"),
            "{stderr}"
        );

        // 4) Stripped workspace with missing `.orbit-release` fails cleanly.
        let empty_ws = dir.path().join("empty-ws");
        fs::create_dir_all(&empty_ws).unwrap();
        let missing_stamp = run_ready(&empty_ws, &head_sha);
        assert_eq!(missing_stamp.status.code(), Some(11));
        let stderr = String::from_utf8_lossy(&missing_stamp.stderr);
        assert!(
            stderr.contains("READY_ERR:revision:missing_stamp"),
            "{stderr}"
        );
    }

    #[test]
    fn shared_links_script_creates_laravel_storage_subdirs_even_when_public_storage_link_exists() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let ws = dir.path().join("ws");
        let shared = dir.path().join("shared");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(ws.join("public")).unwrap();
        fs::write(ws.join("artisan"), "#!/usr/bin/env php\n").unwrap();
        // Simulate a split web workspace: `/storage` was excluded during staging, while
        // `public/storage -> ../storage/app/public` already exists from the worker stage.
        symlink("../storage/app/public", ws.join("public/storage")).unwrap();

        let runuser_log = dir.path().join("runuser.log");
        let write_stub = |name: &str, body: &str| {
            let p = bin.join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_stub(
            "install",
            &format!(
                "#!/bin/sh\necho \"install(${{ORBIT_TEST_AS_AGENT:-root}}): $*\" >> '{}'\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -d) shift ;;\n    -o|-g|-m) shift 2 ;;\n    *) mkdir -p \"$1\"; shift ;;\n  esac\ndone\n",
                runuser_log.display()
            ),
        );
        write_stub(
            "setfacl",
            &format!(
                "#!/bin/sh\necho \"setfacl(${{ORBIT_TEST_AS_AGENT:-root}}): $*\" >> '{}'\nexit 0\n",
                runuser_log.display()
            ),
        );
        write_stub("chgrp", "#!/bin/sh\nexit 0\n");
        write_stub(
            "runuser",
            &format!(
                "#!/bin/sh\nif [ \"$1\" != \"-u\" ] || [ \"$2\" != \"agent\" ] || [ \"$3\" != \"--\" ]; then\n  echo \"unexpected runuser args: $*\" >&2; exit 99\nfi\necho \"runuser: $*\" >> '{}'\nshift 3\nexport ORBIT_TEST_AS_AGENT=agent\nexec \"$@\"\n",
                runuser_log.display()
            ),
        );

        let path_env = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = std::process::Command::new("bash")
            .env("PATH", &path_env)
            .env("ORBIT_WORKSPACE_DIR", &ws)
            .env("ORBIT_SHARED_DIR", &shared)
            .args([
                "-euc",
                SHARED_LINKS_SCRIPT,
                "bash",
                ws.to_str().unwrap(),
                "storage",
            ])
            .output()
            .expect("run SHARED_LINKS_SCRIPT");
        assert!(
            out.status.success(),
            "SHARED_LINKS_SCRIPT failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // Only `/srv/shared` creation and `setfacl` ran as root; everything else ran under `runuser -u agent`.
        let log = fs::read_to_string(&runuser_log).unwrap();
        let root_lines: Vec<&str> = log.lines().filter(|l| l.contains("(root):")).collect();
        assert_eq!(root_lines.len(), 2, "unexpected root commands:\n{log}");
        assert!(root_lines[0].starts_with("install(root):"));
        assert!(root_lines[0].ends_with(shared.to_str().unwrap()));
        assert!(root_lines[1].starts_with("setfacl(root):"));
        assert!(log.lines().any(|l| l.starts_with("runuser: -u agent -- ")));
        assert!(log.lines().any(|l| l.starts_with("install(agent):")));
        // `public/storage` symlink must now resolve to the created shared directory.
        assert!(ws.join("public/storage").exists());
        assert!(shared.join("storage/app/public").is_dir());
        assert!(shared.join("storage/app/private").is_dir());
        assert!(shared.join("storage/framework/cache/data").is_dir());
        assert!(shared.join("storage/framework/sessions").is_dir());
        assert!(shared.join("storage/framework/views").is_dir());
        assert!(shared.join("storage/logs").is_dir());
    }

    #[test]
    fn running_status_treats_only_running_as_running_and_distinguishes_frozen() {
        assert!(is_running_status(Some("Running")));
        assert!(!is_running_status(Some("Frozen")));
        assert!(!is_running_status(Some("Stopped")));
        assert!(!is_running_status(None));

        assert!(is_frozen_status(Some("Frozen")));
        assert!(!is_frozen_status(Some("Running")));
        assert!(!is_frozen_status(Some("Stopped")));
        assert!(!is_frozen_status(None));
    }

    #[test]
    fn shared_links_script_cannot_mutate_readonly_dir_via_workspace_symlink() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let ws = dir.path().join("ws");
        let shared = dir.path().join("shared");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("secret");
        fs::write(&victim, "keep-me").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();
        symlink(&outside, ws.join("escape")).unwrap();

        let write_stub = |name: &str, body: &str| {
            let p = bin.join(name);
            fs::write(&p, body).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        write_stub(
            "install",
            "#!/bin/sh\nwhile [ $# -gt 0 ]; do\n  case \"$1\" in\n    -d) shift ;;\n    -o|-g|-m) shift 2 ;;\n    *) mkdir -p \"$1\"; shift ;;\n  esac\ndone\n",
        );
        write_stub("setfacl", "#!/bin/sh\nexit 0\n");
        write_stub("chgrp", "#!/bin/sh\nexit 0\n");
        write_stub(
            "runuser",
            "#!/bin/sh\n[ \"$1\" = \"-u\" ] && [ \"$2\" = \"agent\" ] && [ \"$3\" = \"--\" ] || exit 99\nshift 3\nexec \"$@\"\n",
        );

        let path_env = format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let out = std::process::Command::new("bash")
            .env("PATH", &path_env)
            .env("ORBIT_WORKSPACE_DIR", &ws)
            .env("ORBIT_SHARED_DIR", &shared)
            .args([
                "-euc",
                SHARED_LINKS_SCRIPT,
                "bash",
                ws.to_str().unwrap(),
                "escape/secret",
            ])
            .output()
            .expect("run SHARED_LINKS_SCRIPT");
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            !out.status.success(),
            "expected symlink into read-only dir to fail"
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-me");
    }
}
