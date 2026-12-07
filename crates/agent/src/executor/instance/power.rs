//! `instance.sleep`, `instance.wake` and `instance.activity`: development and production Instance hibernation
//! (ADR 0261, 0265, 0266).
//!
//! A sleeping Instance keeps its Route. Its Caddy site holds a wake handler (see `route.rs`): while the Instance's asleep
//! marker exists, a visit first goes to the Gateway's activation endpoint, which sends `instance.wake` and answers once
//! the Instance runs; Caddy then proxies the visit as usual. The work itself is [`orbit_power`], the old agent's power
//! crate.
//!
//! - Sleep: refuse unless Caddy's loaded configuration sends a marked visit to the activation endpoint; then the marker,
//!   the swap limits opened, an Incus freeze, a plan of the resident memory, and a reclaim into swap. When the memory
//!   does not fit in swap, a development container is stopped instead; a production live container stays running and
//!   fails with `instance.container_freeze_failed: swap_full` (ADR 0265).
//! - Wake: read the planned memory back from swap, unfreeze, close the swap limits, wait until the web port answers,
//!   and remove the marker. A stopped container is booted first.
//! - Activity: the time of each Instance's last visit from its Caddy access log, which asleep markers exist, and which
//!   production live containers currently run a Schedule service.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, UNIX_EPOCH};

use orbit_power::{ContainerTarget, Paths, Power, WebProbe};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::super::roles::{Settings, caddy, instances, runtime::Flavor};
use super::super::route;
use super::{Context, address, container_name, incus, parse, project, release, start_container};

/// The restore pool's size: the smallest the power family allows.
const POOL_THREADS: usize = orbit_power::MIN_THREADS;
/// The local Incus API socket.
const INCUS_SOCKET: &str = "/var/lib/incus/unix.socket";
/// The longest wait for the web port that an action may ask for.
const MAX_READY_SECONDS: u64 = 300;

/// The node's one power family, made on first use from the agent's settings.
fn power(s: &Settings) -> Result<&'static Power, String> {
    static POWER: OnceLock<Result<Power, String>> = OnceLock::new();
    POWER
        .get_or_init(|| {
            Power::new(
                POOL_THREADS,
                Paths {
                    state: format!("{}/power", s.state).into(),
                    markers: caddy::hibernation(s).into(),
                    incus_socket: INCUS_SOCKET.into(),
                    projects: vec![project(s)],
                    caddy_admin: caddy::admin_socket(s).into(),
                },
            )
            .map_err(|e| format!("power: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SleepParams {
    instance_id: u64,
    #[serde(default)]
    flavor: Option<String>,
}

fn is_production(flavor: Option<&str>) -> Result<bool, String> {
    match flavor {
        None | Some("development") => Ok(false),
        Some("production") => Ok(true),
        Some(_) => Err("params.flavor must be development or production".into()),
    }
}

/// Params [`SleepParams`]. Answers the sleep receipt: `{sleep: "frozen"|"stopped", plan, reason, processes, ...}`.
pub fn sleep(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: SleepParams = parse(params)?;
    let prod = is_production(p.flavor.as_deref())?;
    let id = checked_id(p.instance_id)?;
    let power = power(&ctx.roles)?;
    let lock = power.lock(&id);
    let _held = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let receipt = if prod {
        let (proj, name) = release::live_container_unlocked(&ctx.roles, p.instance_id)?
            .ok_or_else(|| "instance.no_live_release: the Instance has no live release".to_owned())?;
        if !power.target_at_exists(&proj, &name) {
            return Err(format!("container {name} not found"));
        }
        power.require_sleep_route(&id).map_err(|e| e.to_string())?;
        let target = ContainerTarget::production_live(p.instance_id, proj, name);
        power
            .sleep_target(&target, orbit_proto::action::INSTANCE_SLEEP)
            .map_err(|e| e.to_string())?
    } else {
        if !power.target_exists(&id) {
            return Err(format!(
                "container {} not found",
                container_name(p.instance_id)
            ));
        }
        power.require_sleep_route(&id).map_err(|e| e.to_string())?;
        power
            .sleep(&id, orbit_proto::action::INSTANCE_SLEEP)
            .map_err(|e| e.to_string())?
    };
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WakeParams {
    instance_id: u64,
    #[serde(default)]
    flavor: Option<String>,
    /// Whether the Instance serves web traffic; without it the wake does not wait for the web port.
    #[serde(default = "yes")]
    web: bool,
    /// How long to wait for the web port; 30 seconds when absent.
    #[serde(default)]
    ready_seconds: Option<u64>,
}

fn yes() -> bool {
    true
}

/// Params [`WakeParams`]. Answers `{wake: "resumed"|"booted"|"already_running", restore, reason, processes, pages_read, ...}`.
/// A failed wake keeps the marker, so Caddy keeps visitors away from an app that does not answer.
pub fn wake(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: WakeParams = parse(params)?;
    let prod = is_production(p.flavor.as_deref())?;
    let id = checked_id(p.instance_id)?;
    if p.ready_seconds
        .is_some_and(|s| s == 0 || s > MAX_READY_SECONDS)
    {
        return Err(format!("params.ready_seconds is 1 to {MAX_READY_SECONDS}"));
    }
    let probe = if p.web {
        WebProbe::Required
    } else {
        WebProbe::NotConfigured
    };
    let ready = p.ready_seconds.map(Duration::from_secs);
    let power = power(&ctx.roles)?;
    let lock = power.lock(&id);
    let _held = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let had_marker = power.marker_path(&id).exists();
    let (how, receipt) = if prod {
        let (proj, name) = release::live_container_unlocked(&ctx.roles, p.instance_id)?
            .ok_or_else(|| "instance.no_live_release: the Instance has no live release".to_owned())?;
        let target = ContainerTarget::production_live(p.instance_id, proj.clone(), name.clone());
        match power.wake_target(&target, probe, ready) {
            Ok(receipt) => {
                let how = if receipt.restore == "not_needed" && !had_marker {
                    "already_running"
                } else {
                    "resumed"
                };
                (how, receipt)
            }
            Err(e) if e.to_string() == "instance.container_stopped" => {
                start_container(&proj, &name, None)?;
                address(&proj, &name)?;
                let receipt = power
                    .wake_target(&target, probe, ready)
                    .map_err(|e| e.to_string())?;
                ("booted", receipt)
            }
            Err(e) => return Err(e.to_string()),
        }
    } else {
        match power.wake(&id, probe, ready) {
            Ok(receipt) => ("resumed", receipt),
            // Sleep stopped a container whose memory did not fit in swap: boot it, then finish the wake.
            Err(e) if e.to_string() == "instance.container_stopped" => {
                let project = project(&ctx.roles);
                let name = container_name(p.instance_id);
                start_container(&project, &name, None)?;
                address(&project, &name)?;
                let receipt = power.wake(&id, probe, ready).map_err(|e| e.to_string())?;
                ("booted", receipt)
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let mut answer = serde_json::to_value(receipt).map_err(|e| e.to_string())?;
    answer["wake"] = json!(how);
    Ok(answer)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityParams {
    instance_ids: Vec<u64>,
    #[serde(default)]
    production_ids: Vec<u64>,
}

/// Params [`ActivityParams`]. Answers `{times: {"<id>": <unix seconds>|null}, asleep_markers: [id], active_schedules: [id]}`:
/// when each Instance's Caddy access log last changed, which Instances have an asleep marker on disk, and which
/// production Instances currently have an active Schedule service inside their live container.
pub fn activity(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: ActivityParams = parse(params)?;
    if p.instance_ids.len() > 1000 || p.production_ids.len() > 1000 {
        return Err("params.instance_ids holds at most 1,000 ids".into());
    }
    let dir = caddy::hibernation(&ctx.roles);
    let mut times = Map::new();
    let mut asleep_markers = Vec::new();
    for id in p.instance_ids {
        let key = checked_id(id)?;
        times.insert(
            key.clone(),
            json!(modified(&format!("{dir}/app-instance-{key}.log"))),
        );
        if Path::new(&format!("{dir}/app-instance-{key}.asleep")).exists() {
            asleep_markers.push(id);
        }
    }
    let mut active_schedules = Vec::new();
    for id in p.production_ids {
        let _ = checked_id(id)?;
        if has_active_schedule(&ctx.roles, id) {
            active_schedules.push(id);
        }
    }
    Ok(json!({
        "times": times,
        "asleep_markers": asleep_markers,
        "active_schedules": active_schedules,
    }))
}

/// Parses `systemctl list-units --type=service --state=active,activating,reloading --plain --no-legend --no-pager`
/// output and reports whether any Orbit Schedule service unit is active.
/// Ported from `branch:apps/agent/crates/host/src/unit_active.rs`'s unit-state inspection pattern for container systemd.
fn parse_active_schedule_units(output: &str, prefix: &str) -> bool {
    let unit_prefix = format!("{prefix}-schedule-");
    output.lines().any(|line| {
        line.split_whitespace()
            .next()
            .is_some_and(|unit| unit.starts_with(&unit_prefix) && unit.ends_with(".service"))
    })
}

/// Whether production Instance `id`'s live release container is currently running a Schedule service.
/// Skips stopped/frozen containers without running `incus exec`.
fn has_active_schedule(s: &Settings, id: u64) -> bool {
    let Ok(Some((proj, name))) = release::live_container_unlocked(s, id) else {
        return false;
    };
    let Ok(Some(inst)) = incus::instance(&proj, &name) else {
        return false;
    };
    if inst.status != "Running" {
        return false;
    }
    let pattern = format!("{}-schedule-*.service", s.prefix);
    let Ok(out) = incus::exec(
        &proj,
        &name,
        15,
        &[
            "systemctl",
            "list-units",
            "--type=service",
            "--state=active,activating,reloading",
            "--plain",
            "--no-legend",
            "--no-pager",
            "--",
            &pattern,
        ],
    ) else {
        return false;
    };
    parse_active_schedule_units(&out, &s.prefix)
}

/// Per-Instance power lock, used by production release switch/resume/retire to order with `sleep`/`wake`.
pub(super) fn lock_instance(s: &Settings, id: u64) -> Result<Arc<Mutex<()>>, String> {
    let id = checked_id(id)?;
    Ok(power(s)?.lock(&id))
}

/// Removes Instance `id`'s asleep marker if present. Caller holds [`lock_instance`].
pub(super) fn remove_marker(s: &Settings, id: u64) -> Result<(), String> {
    let id = checked_id(id)?;
    power(s)?.remove_marker(&id).map_err(|e| e.to_string())
}

/// Whether the host currently has at least one active swap area (`/proc/swaps` has a header plus entries).
pub(super) fn has_swap() -> bool {
    std::fs::read_to_string("/proc/swaps")
        .map(|text| text.lines().count() > 1)
        .unwrap_or(false)
}

/// Sleeps preparation container `name` into swap when swap is configured (stopping on swap full);
/// stops it cleanly when the host has no swap (ADR 0265).
pub(super) fn sleep_preparation(
    s: &Settings,
    project: &str,
    name: &str,
    operation: &str,
) -> Result<(), String> {
    let target = ContainerTarget::preparation(project, name);
    if has_swap() {
        power(s)?
            .sleep_target(&target, operation)
            .map(|_| ())
            .map_err(|e| e.to_string())
    } else {
        if incus::instance(project, name)?.is_some_and(|c| c.status != "Stopped") {
            incus::ensure(project, name, 180, json!({"state": "stopped"}))?;
        }
        power(s)?.discard_target(&target).map_err(|e| e.to_string())
    }
}

/// Wakes a frozen preparation container via `orbit-power`, or discards stale state and starts a stopped one.
pub(super) fn wake_preparation(s: &Settings, project: &str, name: &str) -> Result<(), String> {
    let target = ContainerTarget::preparation(project, name);
    let status = incus::instance(project, name)?.map(|c| c.status);
    match status.as_deref() {
        Some("Stopped") => {
            power(s)?
                .discard_target(&target)
                .map_err(|e| e.to_string())?;
            start_container(project, name, None)
        }
        Some("Frozen") | Some("Running") => {
            power(s)?
                .wake_target(&target, WebProbe::NotConfigured, None)
                .map_err(|e| e.to_string())?;
            super::wait_systemd(project, name)
        }
        _ => start_container(project, name, None),
    }
}

/// Discards power state for preparation container `name`.
pub(super) fn discard_preparation(s: &Settings, project: &str, name: &str) -> Result<(), String> {
    let target = ContainerTarget::preparation(project, name);
    power(s)?.discard_target(&target).map_err(|e| e.to_string())
}

/// Wakes a release container for lifecycle work (deploy switch, rollback, retire) under `power.lock(id)` without
/// removing the asleep marker (`WebProbe::Lifecycle`; `route_switch` removes it on handover).
pub(super) fn wake_release_lifecycle(
    s: &Settings,
    instance_id: u64,
    project: &str,
    name: &str,
) -> Result<(), String> {
    let id = checked_id(instance_id)?;
    let p = power(s)?;
    let lock = p.lock(&id);
    let _held = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let target = ContainerTarget::production_live(instance_id, project, name);
    p.wake_target(&target, WebProbe::Lifecycle, None)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Discards power state for a retired or deleted release container.
pub(super) fn discard_release_state(
    s: &Settings,
    instance_id: u64,
    project: &str,
    name: &str,
) -> Result<(), String> {
    let target = ContainerTarget::production_live(instance_id, project, name);
    power(s)?.discard_target(&target).map_err(|e| e.to_string())
}

/// Reports `"asleep"` or `"awake"` for a production live release container.
pub(super) fn release_power_state(s: &Settings, instance_id: u64, name: &str) -> &'static str {
    let marker = Path::new(&caddy::hibernation(s)).join(format!("app-instance-{instance_id}.asleep"));
    if marker.exists() {
        return "asleep";
    }
    let proj = instances::project(s, Flavor::Production);
    if incus::instance(&proj, name)
        .ok()
        .flatten()
        .is_some_and(|c| c.status == "Frozen")
    {
        return "asleep";
    }
    "awake"
}

/// Cleans up power state, asleep marker, and Caddy access logs when a production Instance is destroyed.
pub(super) fn forget_production(s: &Settings, id: u64, removed_containers: &[String]) {
    let Ok(id_str) = checked_id(id) else {
        return;
    };
    let proj = instances::project(s, Flavor::Production);
    if let Ok(p) = power(s) {
        let lock = p.lock(&id_str);
        let _held = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = p.remove_marker(&id_str);
        for name in removed_containers {
            let target = if name.starts_with("prepare-") {
                ContainerTarget::preparation(&proj, name)
            } else {
                ContainerTarget::production_live(id, &proj, name)
            };
            let _ = p.discard_target(&target);
            let _ = std::fs::remove_dir(format!("{}/power/{}", s.state, target.state_key));
        }
    }
    let _ = remove_traces(&format!("{}/power", s.state), &caddy::hibernation(s), &id_str);
}

/// On node boot or agent startup: clears stale asleep markers left behind for production live release containers
/// that Incus auto-started (`boot.autostart=true`, status `Running`). Never touches frozen containers.
pub fn clear_booted_markers(s: &Settings) {
    let prod_root = route::production(s);
    let Ok(entries) = std::fs::read_dir(&prod_root) else {
        return;
    };
    let hibernation = caddy::hibernation(s);
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        let Ok(id) = name.parse::<u64>() else {
            continue;
        };
        if id == 0 {
            continue;
        }
        let marker = Path::new(&hibernation).join(format!("app-instance-{id}.asleep"));
        if !marker.exists() {
            continue;
        }
        let Ok(Some((proj, container))) = release::live_container_unlocked(s, id) else {
            continue;
        };
        let Ok(Some(inst)) = incus::instance(&proj, &container) else {
            continue;
        };
        if inst.status != "Running" {
            continue;
        }
        let cgroup_freeze = format!("/sys/fs/cgroup/lxc.payload.{proj}_{container}/cgroup.freeze");
        if std::fs::read_to_string(&cgroup_freeze)
            .map(|v| v.trim() == "1")
            .unwrap_or(false)
        {
            continue;
        }
        if let Ok(p) = power(s) {
            let id_str = id.to_string();
            let lock = p.lock(&id_str);
            let _held = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let target = ContainerTarget::production_live(id, &proj, &container);
            let _ = p.discard_target(&target);
            let _ = p.remove_marker(&id_str);
            tracing::info!(instance_id = id, container = %container, "cleared stale asleep marker for booted live release");
        }
    }
}

/// A path's modification time in Unix seconds, or `None` when it does not exist (Orbit's `hibernation::times`).
fn modified(path: &str) -> Option<u64> {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
        .filter(|seconds| *seconds > 0)
}

/// After the container stopped or went: drops Instance `id`'s power state and its asleep marker.
pub fn power_discard(ctx: &Context, id: u64) -> Result<(), String> {
    let id = checked_id(id)?;
    let power = power(&ctx.roles)?;
    let lock = power.lock(&id);
    let _held = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    power.discard_stopped(&id).map_err(|e| e.to_string())?;
    match std::fs::remove_file(power.marker_path(&id)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("remove asleep marker: {e}"))
        }
        _ => Ok(()),
    }
}

/// After the container went: drops Instance `id`'s sleep state, its asleep marker and its Caddy access logs, so the
/// node keeps nothing of it.
pub fn power_forget(ctx: &Context, id: u64) -> Result<(), String> {
    power_discard(ctx, id)?;
    remove_traces(
        &format!("{}/power", ctx.roles.state),
        &caddy::hibernation(&ctx.roles),
        &checked_id(id)?,
    )
    .map_err(|e| format!("remove sleep state: {e}"))
}

/// Removes Instance `id`'s empty state folder and its access logs, the rolled ones included.
fn remove_traces(state: &str, hibernation: &str, id: &str) -> std::io::Result<()> {
    match std::fs::remove_dir(format!("{state}/{id}")) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let prefix = format!("app-instance-{id}");
    let entries = match std::fs::read_dir(hibernation) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // `app-instance-7.log` and Caddy's rolled `app-instance-7-<time>.log`, never `app-instance-70.log`.
        let rest = name.strip_prefix(&prefix).unwrap_or_default();
        if name.ends_with(".log") && (rest == ".log" || rest.starts_with('-')) {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn checked_id(id: u64) -> Result<String, String> {
    if id == 0 {
        return Err("params.instance_id must be positive".into());
    }
    Ok(id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_params_are_checked() {
        assert!(parse::<WakeParams>(&json!({"instance_id": 3})).unwrap().web);
        assert_eq!(
            parse::<WakeParams>(&json!({"instance_id": 3, "flavor": "production"}))
                .unwrap()
                .flavor
                .as_deref(),
            Some("production")
        );
        assert_eq!(
            parse::<SleepParams>(&json!({"instance_id": 3, "flavor": "production"}))
                .unwrap()
                .flavor
                .as_deref(),
            Some("production")
        );
        assert!(is_production(Some("production")).unwrap());
        assert!(!is_production(Some("development")).unwrap());
        assert!(!is_production(None).unwrap());
        assert!(is_production(Some("staging")).is_err());
        assert!(parse::<WakeParams>(&json!({"instance_id": 3, "extra": 1})).is_err());
        assert_eq!(
            checked_id(0).unwrap_err(),
            "params.instance_id must be positive"
        );
    }

    #[test]
    fn active_schedule_units_are_detected_from_systemctl_list_output() {
        let active = "orbit-schedule-123e4567-e89b-42d3-a456-426614174000.service loaded active running Orbit schedule\n";
        assert!(parse_active_schedule_units(active, "orbit"));
        assert!(!parse_active_schedule_units(active, "omega"));
        assert!(!parse_active_schedule_units(
            "orbit-process-1-queue.service loaded active running Queue\n",
            "orbit"
        ));
        assert!(!parse_active_schedule_units("", "orbit"));
    }

    #[test]
    fn forgetting_an_instance_removes_only_its_traces() {
        let base = std::env::temp_dir().join(format!("orbit-forget-{}", uuid::Uuid::new_v4()));
        let (state, logs) = (base.join("power"), base.join("hibernation"));
        std::fs::create_dir_all(state.join("7")).unwrap();
        std::fs::create_dir_all(&logs).unwrap();
        for name in [
            "app-instance-7.log",
            "app-instance-7-2026-12-07T12-00-00.000.log",
            "app-instance-70.log",
        ] {
            std::fs::write(logs.join(name), "visit\n").unwrap();
        }
        remove_traces(state.to_str().unwrap(), logs.to_str().unwrap(), "7").unwrap();
        assert!(!state.join("7").exists());
        let left: Vec<String> = std::fs::read_dir(&logs)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, ["app-instance-70.log"]);
        // A repeat finds nothing to remove.
        remove_traces(state.to_str().unwrap(), logs.to_str().unwrap(), "7").unwrap();
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn activity_reads_the_access_log_time() {
        let dir = std::env::temp_dir().join(format!("orbit-activity-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("app-instance-4.log");
        std::fs::write(&log, "visit\n").unwrap();
        let at = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        std::fs::File::options()
            .write(true)
            .open(&log)
            .unwrap()
            .set_modified(at)
            .unwrap();
        assert_eq!(modified(log.to_str().unwrap()), Some(1_800_000_000));
        assert_eq!(
            modified(dir.join("app-instance-5.log").to_str().unwrap()),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
