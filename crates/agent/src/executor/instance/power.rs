//! `instance.sleep`, `instance.wake` and `instance.activity`: development Instance hibernation, as Orbit's app-dev
//! nodes sleep and wake containers (ADR 0261, 0266).
//!
//! A sleeping Instance keeps its Route. Its Caddy site holds a wake handler (see `route.rs`): while the Instance's asleep
//! marker exists, a visit first goes to the Gateway's activation endpoint, which sends `instance.wake` and answers once
//! the Instance runs; Caddy then proxies the visit as usual. The work itself is [`orbit_power`], the old agent's power
//! crate.
//!
//! - Sleep: refuse unless Caddy's loaded configuration sends a marked visit to the activation endpoint; then the marker,
//!   the swap limits opened, an Incus freeze, a plan of the resident memory, and a reclaim into swap. When the memory
//!   does not fit in swap the container is stopped instead.
//! - Wake: read the planned memory back from swap, unfreeze, close the swap limits, wait until the web port answers,
//!   and remove the marker. A container that sleep stopped is booted first.
//! - Activity: the time of each Instance's last visit, from its Caddy access log.

use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

use orbit_power::{Paths, Power, WebProbe};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::super::roles::{Settings, caddy};
use super::{Context, address, container_name, parse, project, start_container};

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
}

/// Params [`SleepParams`]. Answers the sleep receipt: `{sleep: "frozen"|"stopped", plan, reason, processes, ...}`.
pub fn sleep(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: SleepParams = parse(params)?;
    let id = checked_id(p.instance_id)?;
    let power = power(&ctx.roles)?;
    let lock = power.lock(&id);
    let _held = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !power.target_exists(&id) {
        return Err(format!(
            "container {} not found",
            container_name(p.instance_id)
        ));
    }
    power.require_sleep_route(&id).map_err(|e| e.to_string())?;
    let receipt = power
        .sleep(&id, orbit_proto::action::INSTANCE_SLEEP)
        .map_err(|e| e.to_string())?;
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WakeParams {
    instance_id: u64,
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

/// Params [`WakeParams`]. Answers `{wake: "resumed"|"booted", restore, reason, processes, pages_read, ...}`. A failed
/// wake keeps the marker, so Caddy keeps visitors away from an app that does not answer.
pub fn wake(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: WakeParams = parse(params)?;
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
    let (how, receipt) = match power.wake(&id, probe, ready) {
        Ok(receipt) => ("resumed", receipt),
        // Sleep stopped a container whose memory did not fit in swap: boot it, then finish the wake.
        Err(e) if e.to_string() == "instance.container_stopped" => {
            let project = project(&ctx.roles);
            let name = container_name(p.instance_id);
            start_container(&project, &name)?;
            address(&project, &name)?;
            let receipt = power.wake(&id, probe, ready).map_err(|e| e.to_string())?;
            ("booted", receipt)
        }
        Err(e) => return Err(e.to_string()),
    };
    let mut answer = serde_json::to_value(receipt).map_err(|e| e.to_string())?;
    answer["wake"] = json!(how);
    Ok(answer)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityParams {
    instance_ids: Vec<u64>,
}

/// Params [`ActivityParams`]. Answers `{times: {"<id>": <unix seconds>|null}}`: when each Instance's Caddy access log
/// last changed, or null when it has none. A visit that woke the Instance is not logged; the Gateway counts the wake.
pub fn activity(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: ActivityParams = parse(params)?;
    if p.instance_ids.len() > 1000 {
        return Err("params.instance_ids holds at most 1,000 ids".into());
    }
    let dir = caddy::hibernation(&ctx.roles);
    let mut times = Map::new();
    for id in p.instance_ids {
        let id = checked_id(id)?;
        times.insert(
            id.clone(),
            json!(modified(&format!("{dir}/app-instance-{id}.log"))),
        );
    }
    Ok(json!({"times": times}))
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
        assert!(parse::<WakeParams>(&json!({"instance_id": 3, "extra": 1})).is_err());
        assert_eq!(
            checked_id(0).unwrap_err(),
            "params.instance_id must be positive"
        );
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
