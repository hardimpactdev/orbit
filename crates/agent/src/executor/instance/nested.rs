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
//! - The fleet check ([`check`]) waits for the inner Incus, starts the named guests that are not running and requires
//!   the health URL's answer. A default whose fleet fails takes no seed, so the previous pair stays.

use std::time::{Duration, Instant};

use orbit_incus::Session;
use orbit_incus::{DeviceRequest, Local, PoolQuery, State, VolumeCopyScope, VolumeRequest};
use orbit_proto::ActionError;
use orbit_proto::nested_fleet::{self, FleetCheck, NestedFleet};
use serde_json::{Value, json};

use super::incus::{self, incus_error};

/// The inner Incus and `curl` in the container; a command there runs with an empty environment.
const INCUS: &str = "/usr/bin/incus";
const CURL: &str = "/usr/bin/curl";

const UNHEALTHY: &str = "instance.nested_fleet_unhealthy";
const UNPAIRED: &str = "instance.default_seed_unpaired";

/// How long one volume request may take: a copy of a large inner volume is a local clone, but the pool may be busy.
const VOLUME_SECONDS: u64 = 600;

fn deadline(secs: u64) -> Instant {
    Instant::now() + Duration::from_secs(secs)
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

/// The keys a nested container gets before its first start: nesting, the interceptions an inner Incus needs, an
/// isolated map wide enough for its guests, and the Project's memory and swap limits.
pub fn container_config(fleet: &NestedFleet) -> std::collections::BTreeMap<String, String> {
    [
        ("security.nesting", "true"),
        ("security.syscalls.intercept.mknod", "true"),
        ("security.syscalls.intercept.setxattr", "true"),
        ("security.idmap.isolated", "true"),
        ("security.idmap.size", nested_fleet::IDMAP_SIZE),
        ("limits.memory", fleet.memory()),
        ("limits.memory.swap", fleet.swap()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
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

/// The container's snapshots as the seed rules read them: a `seed-` or `next-` name counts only when the inner volume
/// holds it too. Every other name passes.
pub fn paired(container: Vec<String>, volume: &[String]) -> Vec<String> {
    container
        .into_iter()
        .filter(|name| {
            !(name.starts_with("seed-") || name.starts_with("next-")) || volume.contains(name)
        })
        .collect()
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

    fn names(&self, local: &Local) -> Result<Vec<String>, ActionError> {
        Ok(local
            .volume_names(&self.project, &self.pool, deadline(60))
            .map_err(incus_error)?)
    }

    /// A default's empty inner volume, made once; a repeat converges its keys.
    pub fn ensure_empty(&self, fleet: &NestedFleet) -> Result<(), ActionError> {
        let driver = orbit_incus::pool_read(&PoolQuery {
            pool: self.pool.clone(),
            timeout_ms: 30_000,
            socket: None,
        })
        .map_err(incus_error)?
        .driver;
        orbit_incus::volume_ensure(&VolumeRequest {
            project: self.project.clone(),
            pool: self.pool.clone(),
            name: self.volume(),
            state: State::Present,
            timeout_ms: VOLUME_SECONDS * 1000,
            config: volume_config(&driver, fleet)?,
            ..VolumeRequest::default()
        })
        .map_err(incus_error)?;
        Ok(())
    }

    /// A copy's inner volume: `inner-<default>/<snapshot>` copied as this Instance's own. A volume an earlier run left
    /// without its container goes first, so the copy is always of this seed. Refuses a seed whose volume half is gone.
    pub fn copy_from(&self, default_id: u64, snapshot: &str) -> Result<(), ActionError> {
        let local = Local::default();
        let source = nested_fleet::volume(default_id);
        let halves = local
            .volume_snapshot_list(&self.project, &self.pool, &source, deadline(60))
            .map_err(|f| {
                ActionError::coded(UNPAIRED, format_args!("{source}: {}", incus_error(f)))
            })?;
        if !halves.iter().any(|s| s == snapshot) {
            return Err(ActionError::coded(
                UNPAIRED,
                format_args!("{source} has no snapshot {snapshot}"),
            ));
        }
        if self.names(&local)?.contains(&self.volume()) {
            self.remove()?;
        }
        local
            .volume_copy_local(
                &self.project,
                &self.pool,
                &format!("{source}/{snapshot}"),
                &self.volume(),
                VolumeCopyScope::VolumeOnly,
                deadline(VOLUME_SECONDS),
            )
            .map_err(incus_error)?;
        Ok(())
    }

    /// Attaches the volume and sets the nesting keys on the stopped container `name`. A repeat changes nothing.
    pub fn configure(&self, name: &str, fleet: &NestedFleet) -> Result<(), ActionError> {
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
            config: container_config(fleet),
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
        orbit_incus::device_ensure(&DeviceRequest {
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
        let changed = orbit_incus::volume_ensure(&VolumeRequest {
            project: self.project.clone(),
            pool: self.pool.clone(),
            name: self.volume(),
            state: State::Absent,
            timeout_ms: VOLUME_SECONDS * 1000,
            with_snapshots: true,
            ..VolumeRequest::default()
        })
        .map_err(incus_error)?;
        Ok(changed > 0)
    }
}

/// The guests `incus list --format csv --columns ns` lists as running.
pub fn running(listed: &str) -> Vec<&str> {
    listed
        .lines()
        .filter_map(|line| line.trim().strip_suffix(",RUNNING"))
        .collect()
}

/// The named guests that are not running, and any the inner Incus does not hold.
fn stopped<'a>(fleet: &'a NestedFleet, listed: &str) -> (Vec<&'a str>, Vec<&'a str>) {
    let known: Vec<&str> = listed
        .lines()
        .filter_map(|line| line.trim().split(',').next())
        .collect();
    let up = running(listed);
    let missing = fleet
        .guests
        .iter()
        .map(String::as_str)
        .filter(|g| !known.contains(g))
        .collect();
    let down = fleet
        .guests
        .iter()
        .map(String::as_str)
        .filter(|g| known.contains(g) && !up.contains(g))
        .collect();
    (down, missing)
}

fn unhealthy(check: &str, detail: impl std::fmt::Display) -> ActionError {
    ActionError::coded(UNHEALTHY, format_args!("{check}: {detail}"))
}

fn list(project: &str, name: &str) -> Result<String, ActionError> {
    incus::exec(
        project,
        name,
        30,
        &[INCUS, "list", "--format", "csv", "--columns", "ns"],
    )
    .map_err(|e| unhealthy("list", e))
}

/// The fleet check: the inner Incus is ready, every named guest runs (one that is stopped is started), the health URL
/// answers 2xx, and then every Project check passes in order (such as converging the inner nodes onto the runtime the
/// steps built, and proving each runs it). Each command has its own bound; `curl` retries a refused or failed answer itself.
pub fn check(project: &str, name: &str, fleet: &NestedFleet) -> Result<Value, ActionError> {
    incus::exec(
        project,
        name,
        90,
        &[INCUS, "admin", "waitready", "--timeout", "80"],
    )
    .map_err(|e| unhealthy("incus", e))?;
    let (down, missing) = stopped(fleet, &list(project, name)?);
    if !missing.is_empty() {
        return Err(unhealthy(
            "guests",
            format_args!("the inner Incus has no {}", missing.join(", ")),
        ));
    }
    if !down.is_empty() {
        let mut argv = vec![INCUS, "start"];
        argv.extend(&down);
        incus::exec(project, name, 180, &argv).map_err(|e| unhealthy("start", e))?;
        let (still, _) = stopped(fleet, &list(project, name)?);
        if !still.is_empty() {
            return Err(unhealthy(
                "guests",
                format_args!("{} did not start", still.join(", ")),
            ));
        }
    }
    if let Some(url) = &fleet.health_url {
        incus::exec(
            project,
            name,
            200,
            &[
                CURL,
                "--fail",
                "--silent",
                "--show-error",
                "--noproxy",
                "*",
                "--retry",
                "30",
                "--retry-connrefused",
                "--retry-all-errors",
                "--retry-delay",
                "2",
                "--retry-max-time",
                "180",
                "--max-time",
                "5",
                "--output",
                "/dev/null",
                "--",
                url,
            ],
        )
        .map_err(|e| unhealthy("health", e))?;
    }
    let mut passed = Vec::with_capacity(fleet.checks.len());
    for c in &fleet.checks {
        run_check(project, name, c)?;
        passed.push(c.name.as_str());
    }
    Ok(json!({
        "guests": fleet.guests,
        "started": down,
        "health_url": fleet.health_url,
        "checks": passed,
    }))
}

/// The environment a fleet check runs with: a root login's search path, and nothing from the agent.
const CHECK_ENV: [(&str, &str); 2] = [
    (
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    ),
    ("HOME", "/root"),
];

/// One of the Project's fleet checks, as root in the workspace; it must exit 0 within its bound.
fn run_check(project: &str, name: &str, check: &FleetCheck) -> Result<(), ActionError> {
    let session = Session {
        cwd: Some(super::WORKSPACE),
        environment: &CHECK_ENV,
        ..Session::default()
    };
    incus::exec_in(
        project,
        name,
        check.timeout_seconds,
        &session,
        &["/bin/sh", "-c", &check.command],
    )
    .map(drop)
    .map_err(|e| unhealthy(&format!("check {}", check.name), e))
}

/// Stops the named guests that run, for a consistent seed pair; answers them so [`start`] brings them back.
pub fn stop(project: &str, name: &str, fleet: &NestedFleet) -> Result<Vec<String>, ActionError> {
    let listed = list(project, name)?;
    let up = running(&listed);
    let stopping: Vec<&str> = fleet
        .guests
        .iter()
        .map(String::as_str)
        .filter(|g| up.contains(g))
        .collect();
    if !stopping.is_empty() {
        let mut argv = vec![INCUS, "stop", "--timeout", "120"];
        argv.extend(&stopping);
        incus::exec(project, name, 180, &argv).map_err(|e| {
            ActionError::coded(
                "instance.container_seed_failed",
                format_args!("stop the inner fleet: {e}"),
            )
        })?;
    }
    Ok(stopping.into_iter().map(str::to_owned).collect())
}

/// Starts the guests [`stop`] stopped.
pub fn start(project: &str, name: &str, guests: &[String]) -> Result<(), ActionError> {
    if guests.is_empty() {
        return Ok(());
    }
    let mut argv = vec![INCUS, "start"];
    argv.extend(guests.iter().map(String::as_str));
    incus::exec(project, name, 180, &argv)
        .map(drop)
        .map_err(|e| unhealthy("start", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fleet() -> NestedFleet {
        NestedFleet {
            guests: vec!["gateway".into(), "app-dev".into(), "app-prod".into()],
            health_url: None,
            checks: Vec::new(),
            inner_size: Some("64GiB".into()),
            memory: None,
            swap: None,
        }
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
    fn the_container_gets_nesting_and_the_projects_limits() {
        let config = container_config(&fleet());
        assert_eq!(config["security.nesting"], "true");
        assert_eq!(config["security.idmap.size"], nested_fleet::IDMAP_SIZE);
        assert_eq!(config["limits.memory"], nested_fleet::DEFAULT_MEMORY);
        // Every key passes the Incus client's closed list for an existing instance.
        for (key, value) in &config {
            assert!(orbit_incus::config_admitted(key, value), "{key}={value}");
        }
        let device = device("orbit-instances", 7);
        assert_eq!(device["source"], "inner-7");
        assert_eq!(device["path"], "/srv/inner-pool");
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
    }

    #[test]
    fn stopped_and_missing_guests_are_told_apart() {
        let listed = "gateway,RUNNING\napp-dev,STOPPED\nother,RUNNING\n";
        let f = fleet();
        let (down, missing) = stopped(&f, listed);
        assert_eq!(down, ["app-dev"]);
        assert_eq!(missing, ["app-prod"]);
        assert_eq!(running(listed), ["gateway", "other"]);
    }
}
