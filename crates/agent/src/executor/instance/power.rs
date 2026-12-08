//! `instance.sleep`, `instance.wake` and `instance.activity`: development Instance hibernation, as Orbit's app-dev
//! nodes sleep and wake containers (ADR 0261, 0266).
//!
//! A sleeping Instance keeps its Route. Its Caddy site holds a wake handler (see `route.rs`): while the Instance's asleep
//! marker exists, a visit first goes to the Gateway's activation endpoint, which sends `instance.wake` and answers once
//! the Instance runs; Caddy then proxies the visit as usual. The work itself is [`orbit_power`], the old agent's power
//! crate.
//!
//! - Sleep: when the Instance has a Route (`route`), refuse unless Caddy's loaded configuration sends a marked visit to
//!   the activation endpoint; then the marker, the swap limits opened, an Incus freeze, a plan of the resident memory,
//!   and a reclaim into swap. When the memory does not fit in swap the container is stopped instead.
//! - Wake: read the planned memory back from swap, unfreeze, close the swap limits, wait until the web port answers,
//!   and remove the marker. A container that sleep stopped is booted first.
//! - Activity: the time of each Instance's last visit, from its Caddy access log.

use std::sync::OnceLock;
use std::time::{Duration, UNIX_EPOCH};

use orbit_power::{Paths, Power, WebProbe};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::super::roles::{Settings, caddy, egress};
use super::{Context, address, container_name, parse, project, start_container, wait_systemd};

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
struct SleepParams {
    instance_id: u64,
    /// Whether Caddy publishes a wake site for the Instance. Only then must its loaded configuration send a marked
    /// visit to the wake handler before the sleep; an Instance without a Route has no visit to wake it. The Gateway
    /// sends it only when false, so a sleep without it checks the wake handler.
    #[serde(default = "yes")]
    route: bool,
    /// The address the Gateway records as the container's upstream. The sleep reserves it on the NIC first, so a
    /// container that sleep stops boots with it again.
    #[serde(default)]
    address: Option<String>,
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
    if p.route {
        power.require_sleep_route(&id).map_err(|e| e.to_string())?;
    }
    if let Some(ip) = &p.address {
        super::pin_address(&project(&ctx.roles), &container_name(p.instance_id), ip)?;
    }
    let receipt = power
        .sleep(&id, orbit_proto::action::INSTANCE_SLEEP)
        .map_err(|e| e.to_string())?;
    serde_json::to_value(receipt).map_err(|e| e.to_string())
}

#[derive(Debug, Deserialize)]
struct WakeParams {
    instance_id: u64,
    /// Whether the Instance serves web traffic; without it the wake does not wait for the web port.
    #[serde(default = "yes")]
    web: bool,
    /// How long to wait for the web port; 30 seconds when absent.
    #[serde(default)]
    ready_seconds: Option<u64>,
    /// The address the Gateway records as the container's upstream. A wake that boots the container reserves it on the
    /// NIC first and refuses (`instance.address_changed`) when the container comes up with another.
    #[serde(default)]
    address: Option<String>,
    /// Keep the asleep marker: the Gateway renders the Instance's stale Process units next, then wakes it again to
    /// check the web and release visitors. Such a wake waits for systemd instead of the web port.
    #[serde(default)]
    hold_marker: bool,
}

impl WakeParams {
    /// How the wake checks the container: a held wake leaves readiness and the asleep marker to the wake after it.
    fn probe(&self) -> WebProbe {
        if self.hold_marker {
            WebProbe::Lifecycle
        } else if self.web {
            WebProbe::Required
        } else {
            WebProbe::NotConfigured
        }
    }
}

fn yes() -> bool {
    true
}

/// Brings an existing development container to Running through `orbit_power`: restores and unfreezes a Frozen
/// container, or discards stale sleep state and boots a Stopped one, then finishes the wake to close swap limits and
/// remove the asleep marker. Either way the running container passes `check` (its recorded address) before the wake
/// stands; a container that fails it is parked (`park`: stopped, its marker back) so it never serves at a wrong address
/// and the next wake boots and checks it again. A resumed container then runs `after_resume`: it thawed without a boot,
/// so what a converge wrote while it was frozen still has to reach its running units. Answers
/// `("resumed"|"booted", receipt)`.
fn wake_with<T>(
    mut wake_once: impl FnMut() -> Result<T, String>,
    boot: impl FnOnce() -> Result<(), String>,
    check: impl FnOnce() -> Result<(), String>,
    park: impl FnOnce(),
    after_resume: impl FnOnce(),
) -> Result<(&'static str, T), String> {
    match wake_once() {
        Ok(receipt) => {
            check().inspect_err(|_| park())?;
            after_resume();
            Ok(("resumed", receipt))
        }
        // Sleep stopped a container whose memory did not fit in swap: boot it, then finish the wake.
        Err(e) if e == "instance.container_stopped" => {
            boot()?;
            check().inspect_err(|_| park())?;
            let receipt = wake_once()?;
            Ok(("booted", receipt))
        }
        Err(e) => Err(e),
    }
}

/// Wakes Instance `instance_id` through `orbit_power`, booting a Stopped container first when sleep stopped it.
/// Waits for DHCP only when `probe` requires the web port, or when `pin` names the address the container must keep: a
/// boot reserves it on the NIC first, and a resumed or booted container that holds another address is stopped again and
/// refused (`instance.address_changed`).
fn wake_container(
    ctx: &Context,
    instance_id: u64,
    probe: WebProbe,
    ready: Option<Duration>,
    pin: Option<&str>,
) -> Result<(&'static str, orbit_power::WakeReceipt), String> {
    let id = checked_id(instance_id)?;
    let power = power(&ctx.roles)?;
    let lock = power.lock(&id);
    let _held = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let project = project(&ctx.roles);
    let name = container_name(instance_id);
    let marker = power.marker_path(&id);
    let asleep = marker.exists();
    wake_with(
        || power.wake(&id, probe, ready).map_err(|e| e.to_string()),
        || {
            // A boot reads the container's node-bound files: they name this node's gateway, wherever the container
            // or its image was made.
            super::rebind::rewrite(&ctx.roles, &project, &name, None)?;
            if let Some(ip) = pin {
                super::pin_address(&project, &name, ip)?;
            }
            start_container(&project, &name, None)?;
            if probe == WebProbe::Required && pin.is_none() {
                address(&project, &name)?;
            }
            Ok(())
        },
        || match pin {
            Some(ip) => check_address(&project, &name, ip),
            None => Ok(()),
        },
        || {
            if let Err(error) =
                super::incus::ensure(&project, &name, 120, json!({"state": "stopped"}))
            {
                tracing::warn!(container = %name, %error, "stop after an address mismatch failed");
            }
            if asleep && let Err(error) = std::fs::write(&marker, b"") {
                tracing::warn!(container = %name, %error, "asleep marker restore failed");
            }
        },
        // As Orbit's wake runs its maintenance after the outcome: a failure is logged, the wake stands, and the next
        // converge that finds the container running repairs the manager environment.
        || {
            let s = &ctx.roles;
            let deferrals = s.conn_deferrals();
            match egress::refresh_woken_container(&s.prefix, &deferrals, &project, &name) {
                Ok(true) => {
                    tracing::info!(container = %name, "egress NO_PROXY refreshed after wake")
                }
                // The manager is current, but a restart an earlier attach or converge deferred may still be due.
                Ok(false) => {
                    if let Err(error) = super::conn::refresh_proxy(&deferrals, &project, &name) {
                        tracing::warn!(container = %name, %error, "conn-server NO_PROXY refresh after wake failed");
                    }
                }
                Err(error) => {
                    tracing::warn!(container = %name, %error, "egress NO_PROXY refresh after wake failed");
                }
            }
        },
    )
}

/// The running container holds `ip`, the address the Gateway records, and its NIC reserves it: a container that was
/// running unpinned keeps it from now on. Refuses (`instance.address_changed`) a container that holds another address,
/// which is not pinned, as the `app-dev` converge leaves it.
fn check_address(project: &str, name: &str, ip: &str) -> Result<(), String> {
    let got = address(project, name)?;
    if got != ip {
        return Err(format!(
            "instance.address_changed: container {name} came up with {got}, not {ip}"
        ));
    }
    super::pin_address(project, name, ip)
}

/// Wakes an existing development container through `orbit_power` (unfreezing a Frozen container, or discarding stale
/// sleep state, booting a Stopped one and removing its asleep marker) without requiring the app's HTTP port to answer,
/// then waits until systemd inside the container is ready. `pin` names the address a boot reserves and must keep, as
/// [`wake`]'s `address` does.
pub fn ensure_awake(ctx: &Context, instance_id: u64, pin: Option<&str>) -> Result<(), String> {
    awake(ctx, instance_id, pin, Marker::Release)
}

/// What a wake does with the asleep marker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marker {
    /// Remove it: visitors reach the app.
    Release,
    /// Keep it: the Gateway renders the Instance's stale Process units, then wakes it again to release visitors.
    Hold,
}

impl Marker {
    pub(super) fn probe(self) -> WebProbe {
        match self {
            Self::Release => WebProbe::NotConfigured,
            Self::Hold => WebProbe::Lifecycle,
        }
    }
}

/// [`ensure_awake`], with the asleep marker kept or removed as `marker` says.
pub fn awake(
    ctx: &Context,
    instance_id: u64,
    pin: Option<&str>,
    marker: Marker,
) -> Result<(), String> {
    let _ = wake_container(ctx, instance_id, marker.probe(), None, pin)?;
    wait_systemd(&project(&ctx.roles), &container_name(instance_id))
}

/// Wakes an existing development container through `orbit_power` as [`ensure_awake`] does, without waiting for systemd:
/// for a caller that stops the container next.
pub fn wake_headless(ctx: &Context, instance_id: u64) -> Result<(), String> {
    wake_container(ctx, instance_id, WebProbe::NotConfigured, None, None).map(|_| ())
}

/// Params [`WakeParams`]. Answers `{wake: "resumed"|"booted", restore, reason, processes, pages_read, ...}`. A failed
/// wake keeps the marker, so Caddy keeps visitors away from an app that does not answer; so does a `hold_marker` wake,
/// until the Gateway wakes the running container again.
pub fn wake(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: WakeParams = parse(params)?;
    let _ = checked_id(p.instance_id)?;
    if p.ready_seconds
        .is_some_and(|s| s == 0 || s > MAX_READY_SECONDS)
    {
        return Err(format!("params.ready_seconds is 1 to {MAX_READY_SECONDS}"));
    }
    let ready = p.ready_seconds.map(Duration::from_secs);
    let (how, receipt) =
        wake_container(ctx, p.instance_id, p.probe(), ready, p.address.as_deref())?;
    if p.hold_marker {
        wait_systemd(&project(&ctx.roles), &container_name(p.instance_id))?;
    }
    let mut answer = serde_json::to_value(receipt).map_err(|e| e.to_string())?;
    answer["wake"] = json!(how);
    Ok(answer)
}

#[derive(Debug, Deserialize)]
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
        let p: WakeParams = parse(&json!({"instance_id": 3, "address": "10.253.0.30"})).unwrap();
        assert_eq!(p.address.as_deref(), Some("10.253.0.30"));
        // A field this agent does not know is ignored: a Gateway with a newer order shape still wakes it.
        assert!(parse::<WakeParams>(&json!({"instance_id": 3, "extra": 1})).is_ok());
        assert!(parse::<SleepParams>(&json!({"instance_id": 3, "extra": 1})).is_ok());
        let probe = |v: Value| parse::<WakeParams>(&v).unwrap().probe();
        assert_eq!(probe(json!({"instance_id": 3})), WebProbe::Required);
        assert_eq!(
            probe(json!({"instance_id": 3, "web": false})),
            WebProbe::NotConfigured
        );
        // A held wake keeps the asleep marker whether or not the Instance serves web.
        for web in [true, false] {
            assert_eq!(
                probe(json!({"instance_id": 3, "web": web, "hold_marker": true})),
                WebProbe::Lifecycle
            );
        }
        assert_eq!(Marker::Release.probe(), WebProbe::NotConfigured);
        assert_eq!(Marker::Hold.probe(), WebProbe::Lifecycle);
        assert_eq!(
            checked_id(0).unwrap_err(),
            "params.instance_id must be positive"
        );
    }

    /// The Gateway says when the Instance has no Route; a sleep without one skips the wake-handler check. A sleep that
    /// does not say checks it.
    #[test]
    fn sleep_params_carry_the_route() {
        let p: SleepParams = parse(&json!({"instance_id": 3, "route": false})).unwrap();
        assert!(!p.route);
        assert!(
            parse::<SleepParams>(&json!({"instance_id": 3, "route": true}))
                .unwrap()
                .route
        );
        assert!(
            parse::<SleepParams>(&json!({"instance_id": 3}))
                .unwrap()
                .route
        );
        let p: SleepParams =
            parse(&json!({"instance_id": 3, "route": true, "address": "10.253.0.30"})).unwrap();
        assert_eq!(p.address.as_deref(), Some("10.253.0.30"));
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

    #[test]
    fn wake_with_resumes_frozen_without_booting_and_boots_stopped_then_finishes_wake() {
        // Frozen (or already Running): power.wake succeeds on the first call; boot is never called, the address is
        // checked, and the resumed container runs its after-resume refresh once.
        let events = std::cell::RefCell::new(Vec::new());
        let (how, receipt) = wake_with(
            || Ok("complete"),
            || {
                events.borrow_mut().push("boot");
                Ok(())
            },
            || {
                events.borrow_mut().push("check");
                Ok(())
            },
            || events.borrow_mut().push("park"),
            || events.borrow_mut().push("refresh"),
        )
        .unwrap();
        assert_eq!((how, receipt), ("resumed", "complete"));
        assert_eq!(*events.borrow(), ["check", "refresh"]);

        // Stopped-asleep: first wake discards stale plan and returns instance.container_stopped;
        // boot starts the container, the address is checked, and the second wake clears the asleep marker.
        let events = std::cell::RefCell::new(Vec::new());
        let stopped = std::cell::Cell::new(true);
        let (how, receipt) = wake_with(
            || {
                if stopped.get() {
                    events.borrow_mut().push("wake:stopped");
                    Err("instance.container_stopped".into())
                } else {
                    events.borrow_mut().push("wake:finish");
                    Ok("not_needed")
                }
            },
            || {
                events.borrow_mut().push("boot");
                stopped.set(false);
                Ok(())
            },
            || {
                events.borrow_mut().push("check");
                Ok(())
            },
            || events.borrow_mut().push("park"),
            || events.borrow_mut().push("refresh"),
        )
        .unwrap();
        assert_eq!((how, receipt), ("booted", "not_needed"));
        assert_eq!(
            *events.borrow(),
            ["wake:stopped", "boot", "check", "wake:finish"]
        );

        // Any other error propagates without attempting a boot.
        let mut boots = 0;
        let err = wake_with::<()>(
            || Err("instance.container_frozen_unmanaged".into()),
            || {
                boots += 1;
                Ok(())
            },
            || panic!("a failed wake checks nothing"),
            || panic!("a failed wake parks nothing"),
            || panic!("a failed wake never refreshes"),
        )
        .unwrap_err();
        assert_eq!(err, "instance.container_frozen_unmanaged");
        assert_eq!(boots, 0);
    }

    /// A container at another address than the recorded one is stopped again (parked) and the wake fails, on the boot
    /// path and on the running path alike: it never serves at the wrong address, and the next wake boots and checks it.
    #[test]
    fn a_wake_at_another_address_parks_the_container_and_fails() {
        let changed = || -> Result<(), String> {
            Err("instance.address_changed: container instance-3 came up with 10.253.0.9, not 10.253.0.30".into())
        };
        // Boot path: the second wake (which would remove the marker) never runs.
        let events = std::cell::RefCell::new(Vec::new());
        let err = wake_with(
            || {
                let first = events.borrow().is_empty();
                events.borrow_mut().push("wake");
                if first {
                    Err("instance.container_stopped".into())
                } else {
                    Ok(())
                }
            },
            || {
                events.borrow_mut().push("boot");
                Ok(())
            },
            changed,
            || events.borrow_mut().push("park"),
            || events.borrow_mut().push("refresh"),
        )
        .unwrap_err();
        assert!(err.starts_with("instance.address_changed"), "{err}");
        assert_eq!(*events.borrow(), ["wake", "boot", "park"]);

        // Running path: a container that already runs is checked too, and parked without its refresh.
        let events = std::cell::RefCell::new(Vec::new());
        let err = wake_with(
            || {
                events.borrow_mut().push("wake");
                Ok(())
            },
            || panic!("a running container is not booted"),
            changed,
            || events.borrow_mut().push("park"),
            || events.borrow_mut().push("refresh"),
        )
        .unwrap_err();
        assert!(err.starts_with("instance.address_changed"), "{err}");
        assert_eq!(*events.borrow(), ["wake", "park"]);
    }
}
