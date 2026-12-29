//! A nested-fleet Instance: a development container that runs its own Incus and inner fleet, with that fleet on its own
//! custom volume `inner-<id>` mounted at [`orbit_proto::nested_fleet::MOUNT`].
//!
//! - A default gets an empty inner volume; a copy gets a copy of its default's `inner-<default>/seed-<commit>`, so it
//!   holds its own storage and never shares a block or a subvolume with its default or another copy.
//! - Before the first start the volume is attached and the container gets its nesting keys ([`container_config`]).
//!   Only this path sets them: an Instance's create or copy never does, and the node's project admits them only on a
//!   node whose settings name `nested_fleet`.
//! - The seed is a pair: `seed-<commit>` of the container and of its inner volume. The volume's half is taken first
//!   and renamed first; [`paired`] counts a seed or `next-` only when both halves hold it, so a half-taken pair is
//!   retaken on the next run and a copy never starts from one.
//! - A nested default can be staged from a matched pair the fan-out tooling keeps ([`Source`]): the newest `base-*`
//!   snapshot both halves hold, copied as the Instance's own container and volume. The source is never changed.
//! - The fleet phase ([`super::fleet`]) brings the inner fleet onto the Instance's commit and proves it before any seed.

use std::{
    cell::Cell,
    sync::Mutex,
    time::{Duration, Instant},
};

use orbit_incus::{
    DeviceRequest, Failure, Local, PoolQuery, State, VolumeCopyScope, VolumeRequest,
};
use orbit_proto::ActionError;
use orbit_proto::create_failure::SNAPSHOT_MISSING;
use orbit_proto::nested_fleet::{self, NestedFleet};
use orbit_proto::phases::{Phases, millis};
use orbit_proto::replica::ZfsLock;
use serde_json::Value;

use super::incus::incus_error;

const UNPAIRED: &str = "instance.default_seed_unpaired";

/// How long one volume request may take: a copy of a large inner volume is a local clone, but the pool may be busy.
const VOLUME_SECONDS: u64 = 600;

fn deadline(secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(secs)
}

pub(super) fn pool_driver(
    pool: &str,
    socket: Option<&str>,
) -> Result<String, orbit_incus::Failure> {
    Ok(orbit_incus::pool_read(&PoolQuery {
        pool: pool.into(),
        timeout_ms: 30_000,
        socket: socket.map(str::to_owned),
    })?
    .driver)
}

thread_local! {
    /// The [`zfs_lock_scope`] this thread runs in, with what its lock uses took so far.
    static ZFS_LOCK_SCOPE: Cell<Option<(Duration, Duration)>> = const { Cell::new(None) };
}

/// Runs `work` and answers how long the [`zfs_volume_lock`] uses it made on this thread waited for the lock and held
/// it, together.
pub(super) fn zfs_lock_scope<T>(work: impl FnOnce() -> T) -> (T, ZfsLock) {
    ZFS_LOCK_SCOPE.set(Some((Duration::ZERO, Duration::ZERO)));
    let result = work();
    let (wait, hold) = ZFS_LOCK_SCOPE.take().unwrap_or_default();
    let lock = ZfsLock {
        wait_ms: millis(wait),
        hold_ms: millis(hold),
    };
    (result, lock)
}

// Linux assigns /dev/zdN numbers across all ZFS pools on the host.
static ZFS_VOLUME: Mutex<()> = Mutex::new(());

/// Serialize local zvol activation with Incus deactivation after btrfstune.
/// Strict leaf: take after any instance, power or role lock. Never hold it
/// across a guest readiness wait or a relayed transfer.
pub(super) fn zfs_volume_lock<T>(
    driver: &str,
    pool: &str,
    operation: &str,
    run: impl FnOnce() -> T,
) -> T {
    if driver != "zfs" {
        return run();
    }
    let start = Instant::now();
    let guard = ZFS_VOLUME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let locked = Instant::now();
    let result = run();
    drop(guard);
    let (wait, hold) = (locked.duration_since(start), locked.elapsed());
    if let Some((waited, held)) = ZFS_LOCK_SCOPE.get() {
        ZFS_LOCK_SCOPE.set(Some((waited + wait, held + hold)));
    }
    tracing::info!(
        pool,
        operation,
        zfs_lock_wait_ms = millis(wait),
        zfs_lock_hold_ms = millis(hold),
        "ZFS volume operation"
    );
    result
}

/// Keep the wait-online mask and the caller's systemd wait outside the host-wide ZFS lock.
pub(super) fn unshift_start(
    project: &str,
    name: &str,
    unshift: Option<(&str, &str)>,
    stopped: bool,
    inner_pool: Option<&str>,
) -> Result<(), String> {
    let Some(pool) = inner_pool.filter(|_| stopped) else {
        return super::unshift_start(project, name, unshift, stopped);
    };
    let driver = pool_driver(pool, None).map_err(incus_error)?;
    super::incus::mask_wait_online(project, name)?;
    zfs_volume_lock(&driver, pool, "start", || {
        // Already masked above.
        super::unshift_start(project, name, unshift, false)
    })
}

/// The inner volume's configuration on a pool of `driver`: on btrfs a plain subvolume, on ZFS a block volume formatted
/// btrfs (the inner Incus runs a btrfs pool on it). Both are shifted, so a copy whose container has another isolated
/// ID map reads the same owners.
///
/// # Errors
///
/// `instance.nested_fleet_pool_unsupported` for any other driver.
pub fn volume_config(
    driver: &str,
    fleet: &NestedFleet,
) -> Result<std::collections::BTreeMap<String, String>, ActionError> {
    let pairs: Vec<(&str, &str)> = match driver {
        "btrfs" => vec![("security.shifted", "true")],
        "zfs" => vec![
            ("security.shifted", "true"),
            ("size", fleet.inner_size()),
            ("zfs.block_mode", "true"),
            ("block.filesystem", "btrfs"),
            ("block.mount_options", "user_subvol_rm_allowed,discard"),
        ],
        other => {
            return Err(ActionError::coded(
                "instance.nested_fleet_pool_unsupported",
                format_args!("an inner volume needs a btrfs or ZFS pool, not {other}"),
            ));
        }
    };
    Ok(pairs
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect())
}

/// A writable copy's Incus limit and the same limit in bytes for admission.
pub(super) struct FeatureMemory {
    pub limit: String,
    pub bytes: u64,
}

impl FeatureMemory {
    /// Resolve from the destination's applied settings on each probe, copy and retry.
    pub fn resolve(settings: &super::Settings, fleet: &NestedFleet) -> Result<Self, ActionError> {
        let applied = settings
            .effective()
            .role_settings
            .filter(|rs| rs.hosts_nested_fleet() && rs.validate().is_ok())
            .ok_or_else(|| {
                ActionError::coded(
                    "instance.nested_fleet_unavailable",
                    "The node needs valid applied nested fleet settings.",
                )
            })?;
        let requested = fleet.memory();
        let bytes = memory_bytes(requested)?;
        if let Some(cap) = applied.nested_memory_cap_gib
            && u64::from(cap) * super::GIB < bytes
        {
            return Ok(Self {
                limit: format!("{cap}GiB"),
                bytes: u64::from(cap) * super::GIB,
            });
        }
        Ok(Self {
            limit: requested.to_owned(),
            bytes,
        })
    }

    /// A retry must never raise an existing limit, even after the operator clears the cap.
    pub fn for_start(self, current: Option<&str>, running: bool) -> Result<String, ActionError> {
        if let Some(limit) = current
            && memory_bytes(limit)? <= self.bytes
        {
            return Ok(limit.to_owned());
        }
        if running {
            return Err(ActionError::coded(
                "instance.replica_capacity",
                "The running copy exceeds its memory limit. Stop it before retrying.",
            ));
        }
        Ok(self.limit)
    }
}

fn memory_bytes(limit: &str) -> Result<u64, ActionError> {
    orbit_incus::parse_size_bytes(limit)
        .filter(|n| *n > 0)
        .ok_or_else(|| {
            ActionError::coded("instance.replica_capacity", "Invalid nested memory limit.")
        })
}

/// The keys a stopped nested container gets before boot. Swap remains the Project's separate limit.
fn container_config(
    fleet: &NestedFleet,
    memory: &str,
    cpus: &str,
) -> std::collections::BTreeMap<String, String> {
    [
        ("security.nesting", "true"),
        ("security.syscalls.intercept.mknod", "true"),
        ("security.syscalls.intercept.setxattr", "true"),
        ("security.idmap.isolated", "true"),
        ("security.idmap.size", nested_fleet::IDMAP_SIZE),
        ("limits.cpu", cpus),
        ("limits.memory", memory),
        ("limits.memory.swap", fleet.swap()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

/// Sets the nested container `name`'s `limits.cpu`, in any state: Incus applies it to a running container at once.
/// Answers whether it changed. A running container keeps its memory limit, which only a start may lower.
///
/// # Errors
///
/// The Incus failure.
pub(crate) fn ensure_cpus(
    socket: Option<&str>,
    project: &str,
    name: &str,
    cpus: &str,
) -> Result<bool, String> {
    orbit_incus::config_ensure(&orbit_incus::ConfigRequest {
        project: project.to_owned(),
        instance: name.to_owned(),
        config: [("limits.cpu".to_owned(), cpus.to_owned())].into(),
        timeout_ms: 60_000,
        socket: socket.map(str::to_owned),
    })
    .map(|changes| changes > 0)
    .map_err(incus_error)
}

/// What a nested container's copy gets of its own, in place of its source's.
pub(super) struct Own<'a> {
    /// The pool of its inner volume.
    pub pool: &'a str,
    pub memory: String,
    pub cpus: String,
}

/// The inner volume's disk device.
pub fn device(pool: &str, id: u64) -> std::collections::BTreeMap<String, String> {
    [
        ("type", "disk".to_owned()),
        ("pool", pool.to_owned()),
        ("source", nested_fleet::volume(id)),
        ("path", nested_fleet::MOUNT.to_owned()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect()
}

/// The container's snapshots as the seed rules read them: a `seed-`, `next-` or `prev-` name counts only when the inner
/// volume holds it too. Every other name passes.
pub fn paired(container: Vec<String>, volume: &[String]) -> Vec<String> {
    container
        .into_iter()
        .filter(|name| !super::phases::seed_like(name) || volume.contains(name))
        .collect()
}

/// How the seed halves of a nested Instance are put right before the seed rules read them ([`reconcile`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Repair {
    /// Container halves to rename, completing a rename whose volume half moved (the volume always moves first).
    pub complete: Vec<(String, String)>,
    /// Halves with no twin, which no seed can use: removed from the container, and from the volume.
    pub drop_container: Vec<String>,
    pub drop_volume: Vec<String>,
}

/// What a run cut off between a pair's two halves left: every rename whose volume half moved is completed on the
/// container (`seed`→`prev`, `next`→`seed`, `prev`→`seed`), then every seed-rule half without a twin goes. A whole pair is
/// never touched, so the previous good pair stays whatever was cut off.
pub fn reconcile(container: &[String], volume: &[String]) -> Repair {
    const MOVES: [(&str, &str); 3] = [("next-", "seed-"), ("prev-", "seed-"), ("seed-", "prev-")];
    let seedish = |n: &&String| super::phases::seed_like(n);
    let mut c: Vec<String> = container.iter().filter(seedish).cloned().collect();
    let v: Vec<String> = volume.iter().filter(seedish).cloned().collect();
    let mut repair = Repair::default();
    let volume_only: Vec<String> = v.iter().filter(|n| !c.contains(n)).cloned().collect();
    for to in &volume_only {
        let Some((to_prefix, commit)) = to.split_at_checked(5) else {
            continue;
        };
        let from = MOVES
            .iter()
            .filter(|(_, t)| *t == to_prefix)
            .map(|(f, _)| format!("{f}{commit}"))
            .find(|f| c.contains(f) && !v.contains(f));
        if let Some(from) = from {
            c.retain(|n| n != &from);
            c.push(to.clone());
            repair.complete.push((from, to.clone()));
        }
    }
    repair.drop_container = c.iter().filter(|n| !v.contains(n)).cloned().collect();
    repair.drop_volume = v.iter().filter(|n| !c.contains(n)).cloned().collect();
    repair
}

/// A matched pair a nested default is staged from: a container in another Incus project whose `base-*` snapshots each
/// have a twin of the same name on the custom volume its `inner-pool` device attaches (the fan-out tooling's base). The
/// node's settings name it; the stage only reads it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct Source {
    pub project: String,
    pub instance: String,
}

/// The newest whole pair of a [`Source`], as [`Source::newest_pair`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pair {
    pub snapshot: String,
    pub pool: String,
    pub volume: String,
}

const STAGE_SOURCE: &str = "instance.nested_source_unpaired";

impl Source {
    /// Checks the names an order carries.
    pub fn check(&self) -> Result<(), ActionError> {
        if nested_fleet::valid_source(&format!("{}/{}", self.project, self.instance)) {
            Ok(())
        } else {
            Err(ActionError::coded(
                "params.adopt",
                "must name <project>/<instance> outside the default project",
            ))
        }
    }

    /// The newest `base-*` snapshot whose `inner-pool` device names a volume that holds a snapshot of the same name.
    pub fn newest_pair(&self) -> Result<Pair, ActionError> {
        let local = Local::default();
        let path = |rest: &str| {
            format!(
                "/1.0/instances/{}{rest}?project={}&recursion=1",
                self.instance, self.project
            )
        };
        let snapshots: Vec<Value> =
            local
                .query(&path("/snapshots"), deadline(60))
                .map_err(|f| {
                    ActionError::coded(
                        STAGE_SOURCE,
                        format_args!("{}: {}", self.instance, incus_error(f)),
                    )
                })?;
        let mut tried = Vec::new();
        for snapshot in newest_first(&snapshots) {
            let Some(device) = snapshot["devices"].get(nested_fleet::DEVICE) else {
                tried.push(format!(
                    "{}: no {} device",
                    snapshot["name"],
                    nested_fleet::DEVICE
                ));
                continue;
            };
            let (Some(name), Some(pool), Some(volume)) = (
                snapshot["name"].as_str(),
                device["pool"].as_str(),
                device["source"].as_str(),
            ) else {
                continue;
            };
            let halves = local
                .volume_snapshot_list(&self.project, pool, volume, deadline(60))
                .map_err(|f| {
                    ActionError::coded(STAGE_SOURCE, format_args!("{volume}: {}", incus_error(f)))
                })?;
            if halves.iter().any(|h| h == name) {
                return Ok(Pair {
                    snapshot: name.to_owned(),
                    pool: pool.to_owned(),
                    volume: volume.to_owned(),
                });
            }
            tried.push(format!("{name}: {volume} has no twin"));
        }
        Err(ActionError::coded(
            STAGE_SOURCE,
            format_args!(
                "{}/{} has no base-* snapshot paired with its inner volume ({})",
                self.project,
                self.instance,
                tried.join("; ")
            ),
        ))
    }
}

/// The `base-*` snapshots of a `recursion=1` snapshot list, newest name first (the fan-out tooling names them
/// `base-<YYYYMMDD-HHMM>-<sha>`).
fn newest_first(snapshots: &[Value]) -> Vec<&Value> {
    let mut base: Vec<&Value> = snapshots
        .iter()
        .filter(|s| s["name"].as_str().is_some_and(|n| n.starts_with("base-")))
        .collect();
    base.sort_by(|a, b| b["name"].as_str().cmp(&a["name"].as_str()));
    base
}

/// Refuses a volume `source` whose snapshots `halves` lack `snapshot`. Only a list the node read proves that they do.
fn paired_half(
    halves: Result<Vec<String>, Failure>,
    source: &str,
    snapshot: &str,
) -> Result<(), ActionError> {
    let halves = halves
        .map_err(|f| ActionError::coded(UNPAIRED, format_args!("{source}: {}", incus_error(f))))?;
    if halves.iter().any(|s| s == snapshot) {
        return Ok(());
    }
    Err(ActionError::coded(
        UNPAIRED,
        format_args!("{source} has no snapshot {snapshot}"),
    )
    .with_step(SNAPSHOT_MISSING))
}

/// One nested Instance's inner volume on the node.
#[derive(Debug, Clone)]
pub struct Inner {
    pub project: String,
    pub pool: String,
    pub id: u64,
}

impl Inner {
    fn volume(&self) -> String {
        nested_fleet::volume(self.id)
    }

    /// Where the volume is mounted on the node while its container runs, with the owners it holds on disk.
    pub fn mount(&self) -> String {
        super::rootfs::custom_volume(&self.pool, &self.project, &self.volume())
    }

    fn names(&self, local: &Local) -> Result<Vec<String>, ActionError> {
        Ok(local
            .volume_names(&self.project, &self.pool, deadline(60))
            .map_err(incus_error)?)
    }

    /// A default's empty inner volume, made once; a repeat converges its keys.
    pub fn ensure_empty(&self, fleet: &NestedFleet) -> Result<(), ActionError> {
        let driver = pool_driver(&self.pool, None).map_err(incus_error)?;
        let request = VolumeRequest {
            project: self.project.clone(),
            pool: self.pool.clone(),
            name: self.volume(),
            state: State::Present,
            timeout_ms: VOLUME_SECONDS * 1000,
            config: volume_config(&driver, fleet)?,
            ..VolumeRequest::default()
        };
        zfs_volume_lock(&driver, &self.pool, "ensure", || {
            orbit_incus::volume_ensure(&request)
        })
        .map_err(incus_error)?;
        Ok(())
    }

    /// Grows a default's inner volume to the fleet's size where the pool gives it one (ZFS) and the volume is smaller:
    /// one made before the Project's size, or the default, grew. Answers the size before and after, or none when it
    /// changed nothing. Incus grows the block volume and then its btrfs file system, also while the container runs.
    /// A larger volume is never shrunk.
    ///
    /// A replica's ZFS refresh takes the live volume only at exactly the fleet's size (`replica::inner`), so a default
    /// left smaller would send its whole inner volume at every refresh.
    ///
    /// # Errors
    ///
    /// `instance.nested_fleet_unhealthy` when Incus does not grow the volume.
    pub fn grow(&self, fleet: &NestedFleet) -> Result<Option<(String, String)>, ActionError> {
        self.grow_at(&Local::default(), None, fleet)
    }

    pub(super) fn grow_at(
        &self,
        local: &Local,
        socket: Option<&str>,
        fleet: &NestedFleet,
    ) -> Result<Option<(String, String)>, ActionError> {
        let driver = pool_driver(&self.pool, socket).map_err(incus_error)?;
        // Only a pool that sizes the volume has a size to grow.
        let Some(wanted) = volume_config(&driver, fleet)?.remove("size") else {
            return Ok(None);
        };
        let name = self.volume();
        let failed = |detail: std::fmt::Arguments<'_>| {
            ActionError::coded(super::fleet::UNHEALTHY, format_args!("storage: {detail}"))
        };
        let path = format!(
            "/1.0/storage-pools/{}/volumes/custom/{name}?project={}",
            self.pool, self.project
        );
        let read = || {
            local
                .query_tagged::<Value>(&path, deadline(30))
                .map_err(incus_error)
        };
        let (mut volume, tag) =
            read()?.ok_or_else(|| failed(format_args!("the pool has no {name}")))?;
        let size = |volume: &Value| {
            volume["config"]["size"]
                .as_str()
                .and_then(orbit_incus::parse_size_bytes)
        };
        // A volume that names no size cannot be shown to be smaller.
        let (Some(have), Some(want)) = (size(&volume), orbit_incus::parse_size_bytes(&wanted))
        else {
            return Ok(None);
        };
        if have >= want {
            return Ok(None);
        }
        let before = volume["config"]["size"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        // The block volume is thin: growing it reserves no pool space, and neither does making it at this size.
        volume["config"]["size"] = Value::String(wanted.clone());
        let body = serde_json::json!({
            "config": volume["config"],
            "description": volume["description"].as_str().unwrap_or_default(),
        });
        zfs_volume_lock(&driver, &self.pool, "grow", || {
            local.change(
                "PUT",
                &path,
                Some(&body),
                tag.as_deref(),
                deadline(VOLUME_SECONDS),
            )
        })
        .map_err(|e| {
            failed(format_args!(
                "cannot grow {name} from {before} to {wanted}: {e}"
            ))
        })?;
        if read()?.and_then(|(volume, _)| size(&volume)) != Some(want) {
            return Err(failed(format_args!(
                "{name} did not grow from {before} to {wanted}"
            )));
        }
        tracing::info!(volume = %name, from = %before, to = %wanted, "inner volume grown");
        Ok(Some((before, wanted)))
    }

    /// A copy's inner volume: `inner-<default>/<snapshot>` copied as this Instance's own. A volume an earlier run left
    /// without its container goes first, so the copy is always of this seed. Refuses a seed whose volume half is gone.
    pub fn copy_from(&self, default_id: u64, snapshot: &str) -> Result<(), ActionError> {
        self.copy_snapshot(&nested_fleet::volume(default_id), snapshot)
    }

    pub fn copy_snapshot(&self, source: &str, snapshot: &str) -> Result<(), ActionError> {
        let local = Local::default();
        let halves = local.volume_snapshot_list(&self.project, &self.pool, source, deadline(60));
        paired_half(halves, source, snapshot)?;
        if self.names(&local)?.contains(&self.volume()) {
            self.remove()?;
        }
        let driver = pool_driver(&self.pool, None).map_err(incus_error)?;
        zfs_volume_lock(&driver, &self.pool, "volume_copy_local", || {
            local.volume_copy_local(
                &self.project,
                &self.pool,
                &format!("{source}/{snapshot}"),
                &self.volume(),
                VolumeCopyScope::VolumeOnly,
                deadline(VOLUME_SECONDS),
            )
        })
        .map_err(incus_error)?;
        Ok(())
    }

    /// A staged default's inner volume: the source pair's volume half copied as this Instance's own. A volume an
    /// earlier run left without its container goes first.
    pub fn copy_from_source(&self, source: &Source, pair: &Pair) -> Result<(), ActionError> {
        let local = Local::default();
        if self.names(&local)?.contains(&self.volume()) {
            self.remove()?;
        }
        let driver = pool_driver(&self.pool, None).map_err(incus_error)?;
        zfs_volume_lock(&driver, &self.pool, "volume_copy_from", || {
            local.volume_copy_from(
                &source.project,
                &pair.pool,
                &format!("{}/{}", pair.volume, pair.snapshot),
                &self.project,
                &self.pool,
                &self.volume(),
                deadline(VOLUME_SECONDS),
            )
        })
        .map_err(incus_error)?;
        Ok(())
    }

    /// Attaches the volume and sets the nesting keys on the stopped container `name`. A repeat changes nothing.
    pub fn configure(
        &self,
        name: &str,
        fleet: &NestedFleet,
        memory: &str,
        cpus: &str,
    ) -> Result<(), ActionError> {
        orbit_incus::device_ensure(&DeviceRequest {
            project: self.project.clone(),
            instance: name.to_owned(),
            device: nested_fleet::DEVICE.to_owned(),
            state: State::Present,
            timeout_ms: 60_000,
            config: Some(device(&self.pool, self.id)),
            ..DeviceRequest::default()
        })
        .map_err(incus_error)?;
        orbit_incus::config_ensure(&orbit_incus::ConfigRequest {
            project: self.project.clone(),
            instance: name.to_owned(),
            config: container_config(fleet, memory, cpus),
            timeout_ms: 60_000,
            socket: None,
        })
        .map_err(incus_error)?;
        Ok(())
    }

    /// The inner volume's snapshot names.
    pub fn snapshots(&self) -> Result<Vec<String>, ActionError> {
        Ok(Local::default()
            .volume_snapshot_list(&self.project, &self.pool, &self.volume(), deadline(60))
            .map_err(incus_error)?)
    }

    pub fn snapshot_create(&self, name: &str) -> Result<(), ActionError> {
        let local = Local::default();
        // A half an earlier run left under this name goes first.
        local
            .volume_snapshot_delete(
                &self.project,
                &self.pool,
                &self.volume(),
                name,
                deadline(300),
            )
            .map_err(incus_error)?;
        Ok(local
            .volume_snapshot_create(
                &self.project,
                &self.pool,
                &self.volume(),
                name,
                deadline(300),
            )
            .map_err(incus_error)?)
    }

    /// Renames `from` to `to`, replacing a `to` half that is there.
    pub fn snapshot_rename(&self, from: &str, to: &str) -> Result<(), ActionError> {
        let local = Local::default();
        local
            .volume_snapshot_delete(&self.project, &self.pool, &self.volume(), to, deadline(300))
            .map_err(incus_error)?;
        Ok(local
            .volume_snapshot_rename(
                &self.project,
                &self.pool,
                &self.volume(),
                from,
                to,
                deadline(300),
            )
            .map_err(incus_error)?)
    }

    pub fn snapshot_delete(&self, name: &str) -> Result<(), ActionError> {
        Ok(Local::default()
            .volume_snapshot_delete(
                &self.project,
                &self.pool,
                &self.volume(),
                name,
                deadline(300),
            )
            .map_err(incus_error)?)
    }

    /// Detaches the volume from the container `name` (when the container is there), so its delete is not refused.
    pub fn detach(&self, name: &str) -> Result<(), ActionError> {
        self.detach_at(name, None)
    }

    pub(super) fn detach_at(&self, name: &str, socket: Option<&str>) -> Result<(), ActionError> {
        orbit_incus::device_ensure(&DeviceRequest {
            socket: socket.map(str::to_owned),
            project: self.project.clone(),
            instance: name.to_owned(),
            device: nested_fleet::DEVICE.to_owned(),
            state: State::Absent,
            timeout_ms: 60_000,
            ..DeviceRequest::default()
        })
        .map_err(incus_error)?;
        Ok(())
    }

    /// Deletes the volume with its snapshots; a volume that is gone counts as removed.
    pub fn remove(&self) -> Result<bool, ActionError> {
        self.remove_at(None)
    }

    pub(super) fn remove_at(&self, socket: Option<&str>) -> Result<bool, ActionError> {
        let driver = match pool_driver(&self.pool, socket) {
            Err(e) if e.code == "incus.pool_missing" => return Ok(false),
            result => result.map_err(incus_error)?,
        };
        let request = VolumeRequest {
            socket: socket.map(str::to_owned),
            project: self.project.clone(),
            pool: self.pool.clone(),
            name: self.volume(),
            state: State::Absent,
            timeout_ms: VOLUME_SECONDS * 1000,
            with_snapshots: true,
            ..VolumeRequest::default()
        };
        let changed = zfs_volume_lock(&driver, &self.pool, "remove", || {
            orbit_incus::volume_ensure(&request)
        })
        .map_err(incus_error)?;
        Ok(changed > 0)
    }
}

/// A capability held only until the create returns. A matching source marker alone never grants it.
#[derive(Debug)]
pub(super) struct FreshTask {
    project: String,
    name: String,
    marker: String,
    uuid: String,
}

impl FreshTask {
    pub(super) fn copy(order: &orbit_incus::InstanceRequest) -> Result<Self, String> {
        let marker = order.source.as_ref().ok_or("missing task source")?.marker();
        Ok(Self {
            project: order.project.clone(),
            name: order.name.clone(),
            marker,
            uuid: order.copy_new().map_err(incus_error)?,
        })
    }

    pub(super) fn rollback(
        self,
        settings: &super::Settings,
        inner: &Inner,
        fleet: &NestedFleet,
        outer: &mut impl Outer,
        socket: Option<&str>,
        phases: &Phases,
    ) -> Result<(), ActionError> {
        use orbit_incus::{InstanceQuery, InstanceRead, InstanceRequest, InstanceState, Origin};

        let unsafe_target = || {
            ActionError::coded(
                "instance.nested_detach_unsafe",
                "the failed task copy could not be verified",
            )
        };
        if self.project != inner.project || self.name != super::container_name(inner.id) {
            return Err(unsafe_target());
        }
        let query = InstanceQuery {
            socket: socket.into(),
            expanded: true,
            ..InstanceQuery::new(&self.project, &self.name, 30).map_err(incus_error)?
        };
        let verify = || {
            let InstanceRead::Present {
                status,
                config,
                snapshots,
                expanded: Some(expanded),
                ..
            } = orbit_incus::instance_read(&query).map_err(incus_error)?
            else {
                return Err(unsafe_target());
            };
            if expanded.kind != "container"
                || expanded.ephemeral
                || !snapshots.is_empty()
                || config.get("volatile.uuid") != Some(&self.uuid)
                || config.get("user.source_snapshot") != Some(&self.marker)
                || config.get(super::github::RESTRICTED).map(String::as_str) != Some("true")
                || !expanded.disks.iter().any(|d| {
                    d.key == nested_fleet::DEVICE
                        && d.origin == Origin::Instance
                        && d.pool.as_ref() == Some(&inner.pool)
                        && d.source.as_ref() == Some(&inner.volume())
                        && d.path.as_deref() == Some(nested_fleet::MOUNT)
                })
            {
                return Err(unsafe_target());
            }
            Ok(status)
        };
        if !matches!(verify()?.as_str(), "Running" | "Stopped")
            || !quiesce(outer, Some(fleet))?
            || verify()? != "Stopped"
        {
            return Err(unsafe_target());
        }
        inner.detach_at(&self.name, socket)?;
        let order = InstanceRequest::new(&self.project, &self.name, 300, InstanceState::Absent)
            .map_err(incus_error)?;
        super::remove_development(settings, inner.id, Some(order), Some(inner), socket, phases)?;
        Ok(())
    }
}

/// What a cold detach of the inner volume needs from the Instance container.
pub(super) trait Outer {
    /// The container's status; none when it is gone.
    fn status(&mut self) -> Result<Option<String>, String>;
    /// Stops the inner guests of `fleet`, nodes before the Hub.
    fn stop_guests(&mut self, fleet: &NestedFleet) -> Result<(), ActionError>;
    /// Stops the container (graceful, then forced) and waits for Incus's answer.
    fn stop(&mut self) -> Result<(), String>;
}

/// Brings the container to a confirmed stop before its inner volume comes off: a volume detached from a running
/// container is unplugged under its mounted filesystem (on ZFS a block device), which Incus cannot finish and leaves the
/// pool stuck. A running container's inner guests stop first (when the fleet is known), then the container, and its
/// state is read back. Answers whether the container is there (stopped) for the detach; `false` when it is gone. Fails
/// closed (`instance.nested_detach_unsafe`) when the state cannot be read, the container is in any other state, or a
/// stop fails or does not hold: nothing is detached, and the destroy or create can be retried.
pub(super) fn quiesce(
    o: &mut impl Outer,
    fleet: Option<&NestedFleet>,
) -> Result<bool, ActionError> {
    let refuse = |why: String| {
        ActionError::coded(
            "instance.nested_detach_unsafe",
            format_args!("{why}; the inner volume stays attached and nothing is deleted"),
        )
    };
    let status = o
        .status()
        .map_err(|e| refuse(format!("the container's state is unknown: {e}")))?;
    match status.as_deref() {
        None => return Ok(false),
        Some("Stopped") => return Ok(true),
        Some("Running") => {}
        Some(other) => {
            return Err(refuse(format!(
                "the container is {other}; wake or stop it, then retry"
            )));
        }
    }
    if let Some(fleet) = fleet {
        o.stop_guests(fleet)
            .map_err(|e| refuse(format!("its inner guests did not stop: {e}")))?;
    }
    o.stop()
        .map_err(|e| refuse(format!("the container did not stop: {e}")))?;
    match o
        .status()
        .map_err(|e| {
            refuse(format!(
                "the container's state is unknown after its stop: {e}"
            ))
        })?
        .as_deref()
    {
        Some("Stopped") => Ok(true),
        Some(other) => Err(refuse(format!("the container is {other} after its stop"))),
        None => Err(refuse("the container went away during its stop".into())),
    }
}

/// The real container, through the typed Incus client.
pub(super) struct Running<'a> {
    pub project: &'a str,
    pub name: &'a str,
}

impl Outer for Running<'_> {
    fn status(&mut self) -> Result<Option<String>, String> {
        Ok(super::incus::instance(self.project, self.name)?.map(|c| c.status))
    }

    fn stop_guests(&mut self, fleet: &NestedFleet) -> Result<(), ActionError> {
        let mut inside = super::fleet::Container {
            project: self.project,
            name: self.name,
        };
        // A destroy or a failed create's cleanup: a partly provisioned fleet still stops safely.
        let start = Instant::now();
        let result = super::fleet::stop_for_teardown(&mut inside, fleet).map(drop);
        tracing::info!(
            container = self.name,
            phase = "guests",
            elapsed_ms = start.elapsed().as_millis(),
            ok = result.is_ok(),
            "nested cleanup"
        );
        result
    }

    fn stop(&mut self) -> Result<(), String> {
        let order = orbit_incus::InstanceRequest::new(
            self.project,
            self.name,
            300,
            orbit_incus::InstanceState::Stopped,
        )
        .map_err(incus_error)?;
        let start = Instant::now();
        let result = orbit_incus::instance_ensure(&order);
        tracing::info!(
            container = self.name,
            phase = "stop",
            elapsed_ms = start.elapsed().as_millis(),
            ok = result.is_ok(),
            "nested cleanup"
        );
        result.map(drop).map_err(incus_error)
    }
}

#[cfg(test)]
mod tests {

    /// A container's states, read in turn, and what each stop does.
    #[derive(Default)]
    struct Box_ {
        states: Vec<Option<&'static str>>,
        unreadable: bool,
        guests_fail: bool,
        stop_fails: bool,
        ran: Vec<&'static str>,
    }

    impl Outer for Box_ {
        fn status(&mut self) -> Result<Option<String>, String> {
            self.ran.push("status");
            if self.unreadable {
                return Err("incus did not answer".into());
            }
            let s = if self.states.len() > 1 {
                self.states.remove(0)
            } else {
                self.states[0]
            };
            Ok(s.map(str::to_owned))
        }
        fn stop_guests(&mut self, _fleet: &NestedFleet) -> Result<(), ActionError> {
            self.ran.push("guests");
            if self.guests_fail {
                return Err(ActionError::coded("x", "app-dev did not stop"));
            }
            Ok(())
        }
        fn stop(&mut self) -> Result<(), String> {
            self.ran.push("stop");
            if self.stop_fails {
                return Err("timed out".into());
            }
            Ok(())
        }
    }

    fn quiesce_fleet() -> NestedFleet {
        serde_json::from_value(
            serde_json::json!({"api": "http://10.232.2.11:8080", "nodes": ["app-dev"]}),
        )
        .unwrap()
    }

    /// Only a snapshot list the node read proves that the replica's inner half is gone.
    #[test]
    fn an_unread_snapshot_list_confirms_no_missing_half() {
        use orbit_proto::create_failure::confirmed_cause;

        let check = |halves| super::paired_half(halves, "replica-1", "seed-a");
        check(Ok(vec!["seed-b".into(), "seed-a".into()])).unwrap();
        let absent = check(Ok(vec!["seed-b".into()])).unwrap_err();
        let failure = orbit_incus::Failure {
            code: "incus.api_failed",
            detail: "500".into(),
        };
        let unread = check(Err(failure)).unwrap_err();
        for (error, confirmed) in [(absent, true), (unread, false)] {
            let error = error.in_phase("container");
            assert_eq!(error.code(), super::UNPAIRED);
            assert_eq!(confirmed_cause(&error).is_some(), confirmed, "{error}");
        }
    }

    /// A running container stops its guests, then itself, and is read back stopped before any detach.
    #[test]
    fn a_running_container_stops_guests_then_itself_before_the_detach() {
        let mut o = Box_ {
            states: vec![Some("Running"), Some("Stopped")],
            ..Box_::default()
        };
        assert!(quiesce(&mut o, Some(&quiesce_fleet())).unwrap());
        assert_eq!(o.ran, ["status", "guests", "stop", "status"]);
    }

    /// A stopped or missing container is a retry that goes on; nothing is stopped again.
    #[test]
    fn a_stopped_or_missing_container_goes_on_without_a_stop() {
        let mut stopped = Box_ {
            states: vec![Some("Stopped")],
            ..Box_::default()
        };
        assert!(quiesce(&mut stopped, Some(&quiesce_fleet())).unwrap());
        let mut gone = Box_ {
            states: vec![None],
            ..Box_::default()
        };
        assert!(!quiesce(&mut gone, None).unwrap());
        assert_eq!(stopped.ran, ["status"]);
        assert_eq!(gone.ran, ["status"]);
    }

    /// Every unsafe case fails closed before a detach: an unknown or frozen state, guests or the container that do not
    /// stop, and a container still running after its stop.
    #[test]
    fn every_unsafe_case_fails_closed() {
        let cases = [
            Box_ {
                states: vec![Some("Running")],
                unreadable: true,
                ..Box_::default()
            },
            Box_ {
                states: vec![Some("Frozen")],
                ..Box_::default()
            },
            Box_ {
                states: vec![Some("Running")],
                guests_fail: true,
                ..Box_::default()
            },
            Box_ {
                states: vec![Some("Running")],
                stop_fails: true,
                ..Box_::default()
            },
            Box_ {
                states: vec![Some("Running"), Some("Running")],
                ..Box_::default()
            },
        ];
        for mut o in cases {
            let err = quiesce(&mut o, Some(&quiesce_fleet())).unwrap_err();
            assert_eq!(err.code(), "instance.nested_detach_unsafe", "{err}");
            assert!(err.message().contains("stays attached"), "{err}");
        }
        // A guest that does not stop never lets the container stop.
        let mut o = Box_ {
            states: vec![Some("Running")],
            guests_fail: true,
            ..Box_::default()
        };
        let _ = quiesce(&mut o, Some(&quiesce_fleet()));
        assert!(!o.ran.contains(&"stop"));
    }

    use super::*;

    fn fleet() -> NestedFleet {
        NestedFleet {
            api: "http://10.232.2.11:8080".into(),
            hub: "hub".into(),
            nodes: vec!["app-dev".into(), "app-prod".into()],
            inner_size: Some("64GiB".into()),
            memory: None,
            swap: None,
        }
    }

    /// A default's inner volume of `size` on the fake's pool of `driver`, attached to its container.
    fn sized(
        fake: &orbit_incus::fake::Fake,
        driver: &str,
        size: Option<&str>,
    ) -> (Inner, Local, String) {
        let inner = Inner {
            project: "nested".into(),
            pool: "pool".into(),
            id: 7,
        };
        fake.insert(
            "/1.0/storage-pools/pool",
            serde_json::json!({"name":"pool","driver":driver,"config":{}}),
        );
        let path = "/1.0/storage-pools/pool/volumes/custom/inner-7?project=nested".to_owned();
        // A staged default's volume is a copy: `volume_ensure` would refuse its `user.source`.
        let mut volume = serde_json::json!({"name":"inner-7","type":"custom","content_type":"filesystem",
            "description":"the fleet",
            "config":{"user.source":"base/inner-base","security.shifted":"true","block.filesystem":"btrfs"},
            "used_by":["/1.0/instances/instance-7?project=nested"]});
        if let Some(size) = size {
            volume["config"]["size"] = size.into();
        }
        fake.insert(&path, volume);
        (inner, Local::at(&fake.socket()), path)
    }

    fn puts(fake: &orbit_incus::fake::Fake) -> Vec<orbit_incus::fake::Call> {
        let mut calls = fake.calls();
        calls.retain(|call| call.method != "GET");
        calls
    }

    #[test]
    fn a_default_smaller_than_the_fleets_size_grows_to_it_while_attached() {
        let fake = orbit_incus::fake::Fake::new();
        let (inner, local, path) = sized(&fake, "zfs", Some("30GiB"));
        let grow = || inner.grow_at(&local, Some(&fake.socket()), &fleet());
        assert_eq!(grow().unwrap(), Some(("30GiB".into(), "64GiB".into())));
        // One write, under the tag of the read, that changes the size and nothing else.
        let writes = puts(&fake);
        assert_eq!(writes.len(), 1);
        assert_eq!(
            (writes[0].method.as_str(), &writes[0].target),
            ("PUT", &path)
        );
        assert!(writes[0].if_match.is_some());
        let mut config = fake.doc(&path).unwrap()["config"].clone();
        assert_eq!(config["size"], "64GiB");
        config.as_object_mut().unwrap().remove("size");
        assert_eq!(
            config,
            serde_json::json!({"user.source":"base/inner-base","security.shifted":"true","block.filesystem":"btrfs"})
        );
        assert_eq!(fake.doc(&path).unwrap()["description"], "the fleet");
        // A repeat finds the size and writes nothing.
        assert_eq!(grow().unwrap(), None);
        assert_eq!(puts(&fake).len(), 1);
    }

    #[test]
    fn grow_never_shrinks_and_leaves_what_has_no_size() {
        // A larger volume, a pool that sizes no volume, and a volume that names no size.
        for (driver, size) in [
            ("zfs", Some("128GiB")),
            ("zfs", Some("64GiB")),
            ("zfs", Some("68719476736")),
            ("btrfs", Some("30GiB")),
            ("zfs", None),
        ] {
            let fake = orbit_incus::fake::Fake::new();
            let (inner, local, path) = sized(&fake, driver, size);
            let before = fake.doc(&path).unwrap();
            assert_eq!(
                inner
                    .grow_at(&local, Some(&fake.socket()), &fleet())
                    .unwrap(),
                None,
                "{driver} {size:?}"
            );
            assert!(puts(&fake).is_empty(), "{driver} {size:?}");
            assert_eq!(fake.doc(&path).unwrap(), before);
        }
    }

    /// The block volume is thin, so the growth asks the pool for no space, as making a volume of that size asks for
    /// none. What counts is that Incus grew it: a volume that keeps its size after the write fails the phase.
    #[test]
    fn grow_reads_no_pool_space_and_fails_when_the_volume_keeps_its_size() {
        let fake = orbit_incus::fake::Fake::new();
        let (inner, local, path) = sized(&fake, "zfs", Some("30GiB"));
        let kept = fake.doc(&path).unwrap();
        fake.answer_after_write(&path, kept);
        let err = inner
            .grow_at(&local, Some(&fake.socket()), &fleet())
            .unwrap_err();
        assert_eq!(err.code(), super::super::fleet::UNHEALTHY);
        assert!(
            err.message()
                .contains("storage: inner-7 did not grow from 30GiB to 64GiB"),
            "{err}"
        );
        assert!(
            fake.calls()
                .iter()
                .all(|call| !call.target.contains("/resources"))
        );
    }

    #[test]
    fn zfs_volume_lock_serializes_different_pools_and_bypasses_other_drivers() {
        let (events, observed) = std::sync::mpsc::channel();
        let (release, done) = std::sync::mpsc::channel();
        std::thread::scope(move |scope| {
            let first = events.clone();
            scope.spawn(move || {
                zfs_volume_lock("zfs", "pool-a", "migrate", || {
                    first.send("entered").unwrap();
                    done.recv().unwrap();
                    first.send("pool-a").unwrap();
                });
            });
            assert_eq!(observed.recv().unwrap(), "entered");
            assert!(ZFS_VOLUME.try_lock().is_err());
            scope.spawn(move || {
                events.send("waiting").unwrap();
                zfs_volume_lock("zfs", "pool-b", "restore", || {
                    events.send("pool-b").unwrap();
                });
            });
            assert_eq!(observed.recv().unwrap(), "waiting");
            for driver in ["btrfs", "dir"] {
                zfs_volume_lock(driver, "pool-b", "copy", || {
                    assert!(ZFS_VOLUME.try_lock().is_err());
                });
            }
            release.send(()).unwrap();
            assert_eq!(observed.recv().unwrap(), "pool-a");
            assert_eq!(observed.recv().unwrap(), "pool-b");
        });
    }

    #[test]
    fn a_scope_adds_up_lock_waits_and_holds_and_other_drivers_record_none() {
        let pause = Duration::from_millis(30);
        let (events, observed) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                zfs_volume_lock("zfs", "pool-a", "migrate", || {
                    events.send(()).unwrap();
                    std::thread::sleep(pause);
                });
            });
            observed.recv().unwrap();
            let (answer, lock) = zfs_lock_scope(|| {
                for operation in ["remove", "restore"] {
                    zfs_volume_lock("zfs", "pool-b", operation, || std::thread::sleep(pause));
                }
                7
            });
            assert_eq!(answer, 7);
            assert!(lock.wait_ms > 0, "{lock:?}");
            assert!(lock.hold_ms >= 60, "{lock:?}");
        });
        // btrfs neither takes the lock nor counts as a use of it, and no use leaks into the next scope.
        let held = ZFS_VOLUME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ((), lock) = zfs_lock_scope(|| {
            zfs_volume_lock("btrfs", "pool-b", "copy", || std::thread::sleep(pause))
        });
        drop(held);
        assert_eq!(lock, ZfsLock::default());
    }

    #[test]
    fn the_inner_volume_is_shifted_and_on_zfs_a_btrfs_block_volume() {
        let f = fleet();
        let btrfs = volume_config("btrfs", &f).unwrap();
        assert_eq!(btrfs.len(), 1);
        assert_eq!(btrfs["security.shifted"], "true");
        let zfs = volume_config("zfs", &f).unwrap();
        assert_eq!(zfs["zfs.block_mode"], "true");
        assert_eq!(zfs["block.filesystem"], "btrfs");
        assert_eq!(zfs["size"], "64GiB");
        assert_eq!(
            volume_config("dir", &f).unwrap_err().code(),
            "instance.nested_fleet_pool_unsupported"
        );
    }

    #[test]
    fn reconfigure_never_raises_a_project_or_existing_limit_and_keeps_swap() {
        let mut settings = crate::executor::roles::tests::settings("orbit");
        settings.role_settings = Some(orbit_proto::RoleSettings {
            nested_fleet: Some(true),
            nested_memory_cap_gib: Some(10),
            ..Default::default()
        });
        let mut f = fleet();
        f.swap = Some("3GiB".into());
        for (request, existing, wanted) in [
            (None, None, "10GiB"),
            (Some("32GiB"), Some("32GiB"), "10GiB"),
            (Some("8192MiB"), Some("10GiB"), "8192MiB"),
            (Some("1TiB"), Some("6GiB"), "6GiB"),
        ] {
            f.memory = request.map(str::to_owned);
            let memory = FeatureMemory::resolve(&settings, &f)
                .unwrap()
                .for_start(existing, false)
                .unwrap();
            let config = container_config(&f, &memory, "8");
            assert_eq!(config["limits.memory"], wanted);
            assert_eq!(config["limits.memory.swap"], "3GiB");
            assert!(orbit_incus::config_admitted("limits.memory", wanted));
        }
        let memory = FeatureMemory::resolve(&settings, &f).unwrap();
        assert!(memory.for_start(Some("32GiB"), true).is_err());
        settings
            .role_settings
            .as_mut()
            .unwrap()
            .nested_memory_cap_gib = Some(0);
        assert!(FeatureMemory::resolve(&settings, &f).is_err());
    }

    #[test]
    fn the_inner_volume_is_mounted_under_its_project_and_id_on_the_node() {
        let inner = Inner {
            project: "orbit-nested".into(),
            pool: "orbit-instances".into(),
            id: 416,
        };
        assert_eq!(
            inner.mount(),
            "/var/lib/incus/storage-pools/orbit-instances/custom/orbit-nested_inner-416"
        );
    }

    #[test]
    fn the_container_gets_nesting_and_the_projects_limits() {
        let config = container_config(&fleet(), fleet().memory(), &super::super::nested_cpus(16));
        assert_eq!(config["security.nesting"], "true");
        assert_eq!(config["security.idmap.size"], nested_fleet::IDMAP_SIZE);
        assert_eq!(config["limits.memory"], nested_fleet::DEFAULT_MEMORY);
        assert_eq!(config["limits.cpu"], "8");
        // Every key passes the Incus client's closed list for an existing instance.
        for (key, value) in &config {
            assert!(orbit_incus::config_admitted(key, value), "{key}={value}");
        }
        let device = device("orbit-instances", 7);
        assert_eq!(device["source"], "inner-7");
        assert_eq!(device["path"], "/srv/inner-pool");
    }

    #[test]
    fn a_nested_containers_cpus_follow_the_host_up_to_eight() {
        for (host, wanted) in [(16, "8"), (8, "8"), (6, "6"), (4, "4"), (1, "1"), (0, "1")] {
            let cpus = super::super::nested_cpus(host);
            assert_eq!(cpus, wanted, "{host}");
            assert!(orbit_incus::config_admitted("limits.cpu", &cpus));
        }
    }

    /// A container made before the limit gets it in place, keeps every other key, and a repeat writes nothing.
    #[test]
    fn ensure_cpus_changes_an_existing_containers_limit_once() {
        let fake = orbit_incus::fake::Fake::new();
        let path = "/1.0/instances/instance-7?project=orbit-nested";
        fake.insert(
            path,
            serde_json::json!({
                "name": "instance-7", "status": "Running", "type": "container",
                "config": {"limits.cpu": "4", "limits.memory": "12GiB"},
            }),
        );
        let ensure = || ensure_cpus(Some(&fake.socket()), "orbit-nested", "instance-7", "8");
        assert_eq!(ensure(), Ok(true));
        assert_eq!(
            fake.doc(path).unwrap()["config"],
            serde_json::json!({"limits.cpu": "8", "limits.memory": "12GiB"})
        );
        assert_eq!(ensure(), Ok(false));
        let writes = fake.calls().iter().filter(|c| c.method != "GET").count();
        assert_eq!(writes, 1);
    }

    /// A seed or `next-` counts only when both halves hold it; a half-taken pair is invisible, so it is retaken.
    #[test]
    fn only_whole_pairs_count_as_seeds() {
        let container = vec![
            "seed-c1".to_owned(),
            "next-c2".to_owned(),
            "seed-c0".to_owned(),
            "other".to_owned(),
        ];
        let volume = ["seed-c1".to_owned(), "seed-c9".to_owned()];
        assert_eq!(paired(container, &volume), ["seed-c1", "other"]);
        assert!(paired(vec!["prev-c1".to_owned()], &[]).is_empty());
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|n| (*n).to_owned()).collect()
    }

    /// Each cut a nested take, rename or delete can leave, put right without losing the whole pair.
    #[test]
    fn orphan_halves_are_completed_or_dropped_and_whole_pairs_stay() {
        // seed→prev cut after the volume half: the container follows, so prev-c1 is whole again.
        let r = reconcile(&names(&["seed-c1", "keep"]), &names(&["prev-c1"]));
        assert_eq!(r.complete, [("seed-c1".to_owned(), "prev-c1".to_owned())]);
        assert!(r.drop_container.is_empty() && r.drop_volume.is_empty());
        // next→seed cut after the volume half, with the old pair aside as prev: both stay, the new one completes.
        let r = reconcile(
            &names(&["next-c1", "prev-c1"]),
            &names(&["seed-c1", "prev-c1"]),
        );
        assert_eq!(r.complete, [("next-c1".to_owned(), "seed-c1".to_owned())]);
        // A take cut after its volume half, and a delete cut after its container half: both halves go.
        let r = reconcile(
            &names(&["seed-c1"]),
            &names(&["seed-c1", "next-c2", "seed-c0"]),
        );
        assert!(r.complete.is_empty());
        assert_eq!(r.drop_volume, ["next-c2", "seed-c0"]);
        // A whole pair is never touched.
        assert_eq!(
            reconcile(&names(&["seed-c1"]), &names(&["seed-c1"])),
            Repair::default()
        );
    }

    #[test]
    fn a_stage_source_offers_its_base_snapshots_newest_first() {
        let snapshots = serde_json::json!([
            {"name": "base-20261210-0900-aaa"},
            {"name": "manual"},
            {"name": "base-20261212-0800-bbb"},
        ]);
        let names: Vec<&str> = newest_first(snapshots.as_array().unwrap())
            .into_iter()
            .filter_map(|s| s["name"].as_str())
            .collect();
        assert_eq!(names, ["base-20261212-0800-bbb", "base-20261210-0900-aaa"]);
        let source = Source {
            project: "default".into(),
            instance: "orbit-base".into(),
        };
        assert_eq!(source.check().unwrap_err().code(), "params.adopt");
    }
}
