//! `instance.sleep` and `instance.wake`: development Instance hibernation, and the same paths for the agent's own
//! wake on a visit ([`crate::wake`]).
//!
//! A sleeping Instance keeps its Route. While it sleeps its sites' upstream is the agent's `wake.sock`
//! ([`wake_socket`]), so Caddy sends a visit to the agent, which wakes the Instance on this node and proxies the visit.
//! The work itself is [`orbit_power`]: freeze and swap, then a prefetched resume. Every step runs under the Instance's
//! order hold ([`crate::executor::instance_lock`]) and its power lock, so a sleep, a wake and a swap never interleave.
//!
//! - Sleep: the sites' upstream goes to `wake.sock` first, so no visit reaches a container that is freezing; then the
//!   swap limits opened, an Incus freeze, a plan of the resident memory, and a reclaim into swap. When the memory does
//!   not fit in swap the container is stopped instead. A sleep that fails before the freeze swaps the upstream back.
//! - Wake: read the planned memory back from swap, unfreeze (or boot a container that sleep stopped), write the
//!   container's `instance.env` when the Hub sent a newer one, wait until the web port answers, then swap the
//!   upstream back to the container.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use orbit_power::{Paths, Power, WebProbe};
use orbit_proto::phases::{Phases, State};
use orbit_proto::websocket_apps::InstanceEnv;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::roles::Settings;
use super::super::roles::{instances, runtime::Flavor};
use super::dev_env::DevEnv;
use super::{Context, address, container_name, parse, project_of, start_container, wait_systemd};
use orbit_caddy::{self as caddy, Dial};

/// The restore pool's size: the smallest the power family allows.
const POOL_THREADS: usize = orbit_power::MIN_THREADS;
/// The local Incus API socket.
const INCUS_SOCKET: &str = "/var/lib/incus/unix.socket";
/// The longest wait for the web port that an action may ask for.
const MAX_READY_SECONDS: u64 = 300;

/// The agent's socket that a sleeping Instance's sites proxy to: `/run/<prefix>/wake.sock`.
pub fn wake_socket(s: &Settings) -> String {
    format!("/run/{}/wake.sock", s.prefix)
}

/// The node's one power family, made on first use from the agent's settings.
fn power(s: &Settings) -> Result<&'static Power, String> {
    static POWER: OnceLock<Result<Power, String>> = OnceLock::new();
    POWER
        .get_or_init(|| {
            Power::new(
                POOL_THREADS,
                Paths {
                    state: format!("{}/power", s.state).into(),
                    incus_socket: INCUS_SOCKET.into(),
                    projects: super::dev_projects(s)
                        .into_iter()
                        .chain([instances::project(s, Flavor::Production)])
                        .collect(),
                },
            )
            .map_err(|e| format!("power: {e}"))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Runs `f` under Instance `id`'s power lock.
fn locked<T>(power: &Power, id: &str, f: impl FnOnce() -> T) -> T {
    let lock = power.lock(id);
    let _held = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    f()
}

/// Swaps Instance `instance_id`'s sites to `wake.sock` (`asleep`) or back to the container.
fn swap(s: &Settings, instance_id: u64, asleep: bool) -> Result<(), String> {
    let dial = asleep.then(|| Dial::unix(&wake_socket(s)));
    caddy::block_on(crate::executor::roles::caddy::node(s).swap_upstream(instance_id, dial, None))?
        .map(drop)
}

/// Whether Instance `instance_id`'s sites point at `wake.sock`.
fn swapped(s: &Settings, instance_id: u64) -> Result<bool, String> {
    caddy::block_on(async {
        Ok::<_, String>(
            crate::executor::roles::caddy::node(s)
                .hold()
                .await?
                .state()
                .sleeping
                .contains_key(&instance_id),
        )
    })?
}

#[derive(Debug, Deserialize)]
struct SleepParams {
    instance_id: u64,
    #[serde(default)]
    production: bool,
    /// The address the Hub records as the container's upstream. The sleep reserves it on the NIC first, so a
    /// container that sleep stops boots with it again.
    #[serde(default)]
    address: Option<String>,
    /// Automatic post-lifecycle sleep for an authoritative development default.
    #[serde(default)]
    automatic: bool,
    /// Disables Incus `boot.autostart` on the development default container so host reboots keep it stopped.
    #[serde(default)]
    disable_autostart: bool,
    /// When `automatic` is true and the default was already awake, skips sleep if it has recent HTTP or wake activity.
    #[serde(default)]
    respect_recent_activity: bool,
}

/// Params [`SleepParams`]. Answers the sleep receipt: `{sleep: "frozen"|"stopped", plan, reason, processes, phases,
/// ...}`.
pub fn sleep(ctx: &Context, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    let p: SleepParams = parse(params)?;
    sleep_instance(ctx, &p, false)
}

/// `instance.sleep_frozen`: the sleep of a development Instance that only ever freezes. A container whose memory does
/// not fit in swap is thawed again, its sites swapped back, and the sleep refuses with
/// [`orbit_power::SLEEP_WOULD_STOP`]; a stopped container refuses as `instance.container_inactive`. Params
/// `{"instance_id", "address"?}`. Answers the sleep receipt, always `sleep: "frozen"`.
pub fn sleep_frozen(ctx: &Context, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    let p: SleepParams = parse(params)?;
    if p.production || p.automatic {
        return Err(orbit_proto::ActionError::coded(
            "instance.sleep_unsupported",
            "A freeze-only sleep puts a development Instance to sleep on request only.",
        ));
    }
    let target = Instant::now();
    let phases = Phases::default();
    let id = checked_id(p.instance_id)?;
    let power = power(&ctx.roles)?;
    let result = locked(power, &id, || {
        if !power.target_exists(&id) {
            return Err(format!("container {} not found", container_name(p.instance_id)).into());
        }
        phases.record("target", State::Done, target.elapsed());
        if let Some(ip) = &p.address {
            let project = project_of(&ctx.roles, p.instance_id)?;
            phases.run("pin", || {
                super::pin_address(&project, &container_name(p.instance_id), ip)
            })?;
        }
        sleep_with(
            &phases,
            || swap(&ctx.roles, p.instance_id, true),
            || power.sleep_frozen(&id, orbit_proto::action::INSTANCE_SLEEP_FROZEN),
            || power.target_running(&id),
            || swap(&ctx.roles, p.instance_id, false),
        )
    });
    super::with_phases(result, &phases, Some(p.instance_id), "sleep_frozen")
}

fn sleep_instance(
    ctx: &Context,
    p: &SleepParams,
    idle: bool,
) -> Result<Value, orbit_proto::ActionError> {
    let phases = Phases::default();
    let mut container = None;
    let result = sleep_inner(ctx, p, idle, &phases, &mut container);
    phases.time("owner", || match &container {
        Some((project, name)) => {
            crate::executor::roles::egress::owners::refresh_instance(&ctx.roles, project, name);
        }
        None => crate::executor::roles::egress::owners::refresh(&ctx.roles),
    });
    if idle && result.is_ok() {
        // No Operation keeps the answer of the agent's own sleep.
        tracing::info!(instance_id = p.instance_id, phases = %phases.to_value(), "idle sleep");
    }
    super::with_phases(result, &phases, Some(p.instance_id), "sleep")
}

/// Sets `resolved` to the project and name of the container once it is known, whether or not the sleep then succeeds.
fn sleep_inner(
    ctx: &Context,
    p: &SleepParams,
    idle: bool,
    phases: &Phases,
    resolved: &mut Option<(String, String)>,
) -> Result<Value, orbit_proto::ActionError> {
    if p.production {
        return sleep_live(ctx, p.instance_id, phases, resolved);
    }
    let target = Instant::now();
    let agent_exempt = ctx.hibernation.never_sleep.contains(&p.instance_id);
    if p.automatic {
        if agent_exempt {
            // If a previously auto-slept default is running and now exempted by Agent's never_sleep list,
            // clear boot.autostart=false without ever waking a stopped container.
            if let Ok(project) = project_of(&ctx.roles, p.instance_id)
                && let Ok(Some(present)) =
                    super::incus::instance(&project, &container_name(p.instance_id))
                && present.status == "Running"
                && present.config.get("boot.autostart").map(String::as_str) == Some("false")
                && let Err(err) =
                    super::incus::set_boot_autostart(&project, &container_name(p.instance_id), None)
            {
                tracing::warn!(
                    instance_id = p.instance_id,
                    %err,
                    "clear boot.autostart on agent-exempt running default failed"
                );
            }
            phases.record("target", State::Skipped, target.elapsed());
            return Ok(json!({"skipped": true, "reason": "never_sleep"}));
        }
        if p.respect_recent_activity
            && ctx.recent_use.has_recent_activity(
                &ctx.roles,
                p.instance_id,
                Duration::from_secs(ctx.hibernation.idle_seconds.unsigned_abs()),
            )
        {
            phases.record("target", State::Skipped, target.elapsed());
            return Ok(json!({"skipped": true, "reason": "active_use"}));
        }
    }
    let id = checked_id(p.instance_id)?;
    let power = power(&ctx.roles)?;
    locked(power, &id, || {
        if idle && !power.target_running(&id) {
            return Err(orbit_proto::ActionError::coded(
                "instance.container_inactive",
                "The development container is not running.",
            ));
        }
        if !power.target_exists(&id) {
            return Err(format!("container {} not found", container_name(p.instance_id)).into());
        }
        let project = project_of(&ctx.roles, p.instance_id)?;
        let container = container_name(p.instance_id);
        *resolved = Some((project.clone(), container.clone()));
        phases.record("target", State::Done, target.elapsed());
        if p.disable_autostart && !agent_exempt {
            let _ = phases.run("autostart", || {
                super::incus::set_boot_autostart(&project, &container, Some(false))
            })?;
        }
        if let Some(ip) = &p.address {
            phases.run("pin", || super::pin_address(&project, &container, ip))?;
        }
        sleep_with(
            phases,
            || swap(&ctx.roles, p.instance_id, true),
            || power.sleep(&id, orbit_proto::action::INSTANCE_SLEEP),
            || power.target_running(&id),
            || swap(&ctx.roles, p.instance_id, false),
        )
    })
}

fn sleep_live(
    ctx: &Context,
    instance_id: u64,
    phases: &Phases,
    resolved: &mut Option<(String, String)>,
) -> Result<Value, orbit_proto::ActionError> {
    let target = Instant::now();
    let live = super::live(ctx, instance_id)?.ok_or("instance has no live release")?;
    *resolved = Some((live.project.clone(), live.name.clone()));
    let id = live_power_id(&live.name)?;
    let power = power(&ctx.roles)?;
    locked(power, id, || {
        let at = if power.target_running(id) {
            crate::wake::calendar::read(&ctx.roles.prefix, |args| {
                super::exec(&live.project, &live.name, 10, args)
            })?
        } else {
            caddy::block_on(async {
                let held = crate::executor::roles::caddy::node(&ctx.roles)
                    .hold()
                    .await?;
                let state = held.state();
                if !state.sleeping.contains_key(&instance_id) {
                    return Err(orbit_proto::ActionError::coded(
                        "instance.container_inactive",
                        "The live release is not running.",
                    ));
                }
                Ok(state.wake_at.get(&instance_id).copied())
            })??
        };
        phases.record("target", State::Done, target.elapsed());
        sleep_with(
            phases,
            || {
                caddy::block_on(
                    crate::executor::roles::caddy::node(&ctx.roles).swap_upstream(
                        instance_id,
                        Some(Dial::unix(&wake_socket(&ctx.roles))),
                        at,
                    ),
                )?
                .map(drop)
            },
            || power.sleep(id, orbit_proto::action::INSTANCE_SLEEP),
            || power.target_running(id),
            || swap(&ctx.roles, instance_id, false),
        )
    })
}

fn live_power_id(name: &str) -> Result<&str, String> {
    name.strip_prefix("instance-")
        .ok_or_else(|| "invalid live release name".into())
}

fn prep_power_id(instance_id: u64) -> String {
    format!("prepare-{instance_id}")
}

/// Freezes a production preparation container into swap, or stops it when swap is absent or full.
pub(super) fn sleep_preparation(
    settings: &Settings,
    instance_id: u64,
) -> Result<orbit_power::Receipt, String> {
    let id = prep_power_id(instance_id);
    let power = power(settings)?;
    locked(power, &id, || {
        power
            .sleep(&id, orbit_proto::action::INSTANCE_DEPLOY)
            .map_err(|error| error.to_string())
    })
}

/// Resumes a frozen production preparation container and restores its swap limits.
pub(super) fn resume_preparation(
    settings: &Settings,
    instance_id: u64,
) -> Result<orbit_power::WakeReceipt, String> {
    let id = prep_power_id(instance_id);
    let power = power(settings)?;
    locked(power, &id, || {
        power
            .wake(&id, WebProbe::NotConfigured, None)
            .map_err(|error| error.to_string())
    })
}

/// Drops saved power state for a stopped or deleted preparation container.
pub(super) fn discard_preparation(settings: &Settings, instance_id: u64) -> Result<(), String> {
    let id = prep_power_id(instance_id);
    let power = power(settings)?;
    locked(power, &id, || {
        power
            .discard_stopped(&id)
            .map_err(|error| error.to_string())
    })?;
    match std::fs::remove_dir(format!("{}/power/{id}", settings.state)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("remove preparation sleep state: {e}"))
        }
        _ => Ok(()),
    }
}

/// Drops saved power state for a stopped or deleted release container.
pub(super) fn discard_release(settings: &Settings, name: &str) -> Result<(), String> {
    let id = live_power_id(name)?;
    let power = power(settings)?;
    locked(power, id, || {
        power.discard_stopped(id).map_err(|error| error.to_string())
    })?;
    match std::fs::remove_dir(format!("{}/power/{id}", settings.state)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("remove release sleep state: {e}"))
        }
        _ => Ok(()),
    }
}

/// Resumes a frozen release and restores its swap limits while the caller holds its release lock.
pub(super) fn resume_release(
    settings: &Settings,
    name: &str,
    probe: WebProbe,
    ready: Option<Duration>,
) -> Result<orbit_power::WakeReceipt, String> {
    let id = live_power_id(name)?;
    let power = power(settings)?;
    locked(power, id, || {
        power
            .wake(id, probe, ready)
            .map_err(|error| error.to_string())
    })
}

/// Wakes a selected live release while the caller holds its release lock.
pub(in crate::executor) fn wake_live(
    ctx: &Context,
    instance_id: u64,
    live: &super::Live,
    ready: Option<Duration>,
) -> Result<orbit_power::WakeReceipt, String> {
    let phases = Phases::default();
    wake_live_with_ready(
        ctx,
        instance_id,
        live,
        WebProbe::Required,
        ready,
        &phases,
        None,
    )
    .map(|(_, receipt)| receipt)
}

/// Wakes a live release, and boots it first when it stopped while asleep (an OOM kill, a reboot): the stopped wake
/// discards the stale sleep state, so the release starts and a second wake closes its limits and probes it. Answers
/// `("resumed"|"booted", receipt)`.
fn wake_live_with_ready(
    ctx: &Context,
    instance_id: u64,
    live: &super::Live,
    probe: WebProbe,
    ready: Option<Duration>,
    phases: &Phases,
    on_ready: Option<&mut dyn FnMut()>,
) -> Result<(&'static str, orbit_power::WakeReceipt), String> {
    let woke = phases.run("wake", || {
        wake_release(
            || resume_release(&ctx.roles, &live.name, probe, ready),
            || start_container(&live.project, &live.name, None),
        )
    })?;
    phases.time("owner", || {
        crate::executor::roles::egress::owners::refresh_instance(
            &ctx.roles,
            &live.project,
            &live.name,
        );
    });
    if let Some(cb) = on_ready {
        cb();
    }
    phases.run("caddy", || swap(&ctx.roles, instance_id, false))?;
    Ok(woke)
}

/// [`wake_with`] for a production release: a release keeps no pinned address to check, so nothing parks it.
fn wake_release<T>(
    mut resume: impl FnMut() -> Result<T, String>,
    boot: impl FnOnce() -> Result<(), String>,
) -> Result<(&'static str, T), String> {
    wake_with(|_| resume(), boot, |_| Ok(()), || {})
}

/// Wakes a sleeping release before a caller changes its guest units.
pub(in crate::executor) fn ensure_live_awake(
    ctx: &Context,
    instance_id: u64,
    live: &super::Live,
) -> Result<(), String> {
    if swapped(&ctx.roles, instance_id)? {
        wake_live(ctx, instance_id, live, None)?;
        crate::wake::notify(ctx, instance_id, orbit_proto::PowerState::Awake, Utc::now());
    }
    Ok(())
}

/// Sleeps a routed Instance locally, if its route and idle eligibility still hold.
pub fn sleep_idle(
    ctx: &Context,
    instance_id: u64,
    idle: Duration,
    ip: String,
    production: bool,
    disable_autostart: bool,
) -> Result<Option<DateTime<Utc>>, String> {
    let Some(mut order) = crate::executor::instance_lock::try_hold_idle(instance_id, idle) else {
        return Ok(None);
    };
    let still_routed = caddy::block_on(async {
        let held = crate::executor::roles::caddy::node(&ctx.roles)
            .hold()
            .await?;
        Ok::<_, String>(
            !held.state().sleeping.contains_key(&instance_id)
                && held
                    .state()
                    .sites
                    .values()
                    .filter(|site| site.instance() == Some(instance_id))
                    .any(|site| held.state().idle_address(site) == Some(ip.as_str())),
        )
    })??;
    if !still_routed {
        return Ok(None);
    }
    let params = SleepParams {
        instance_id,
        production,
        address: Some(ip),
        automatic: false,
        disable_autostart: !production && disable_autostart,
        respect_recent_activity: false,
    };
    match sleep_instance(ctx, &params, true) {
        Ok(_) => {
            if production {
                order.preserve_activity();
            }
            Ok(Some(chrono::Utc::now()))
        }
        Err(error)
            if matches!(
                error.code(),
                "instance.container_inactive" | "instance.schedule_running"
            ) =>
        {
            Ok(None)
        }
        Err(error) => {
            if swapped(&ctx.roles, instance_id)? {
                let wake = Wake {
                    probe: WebProbe::Required,
                    ..Wake::headless(Visitors::Release)
                };
                if let Err(restore) = wake_selected(ctx, instance_id, production, wake) {
                    tracing::warn!(instance_id, %error, %restore, "idle sleep failed and the Instance still needs a wake");
                    return Ok(Some(chrono::Utc::now()));
                }
            }
            Err(error.to_string())
        }
    }
}

/// Sleeps an unrouted (headless) authoritative development default locally if it is still running, unrouted, and idle.
pub fn sleep_idle_headless(
    ctx: &Context,
    instance_id: u64,
    idle: Duration,
) -> Result<Option<DateTime<Utc>>, String> {
    let Some(_order) = crate::executor::instance_lock::try_hold_idle(instance_id, idle) else {
        return Ok(None);
    };
    let still_headless = caddy::block_on(async {
        let held = crate::executor::roles::caddy::node(&ctx.roles)
            .hold()
            .await?;
        Ok::<_, String>(
            !held.state().sleeping.contains_key(&instance_id)
                && !held
                    .state()
                    .sites
                    .values()
                    .any(|site| site.instance() == Some(instance_id)),
        )
    })??;
    if !still_headless {
        return Ok(None);
    }
    let params = SleepParams {
        instance_id,
        production: false,
        address: None,
        automatic: true,
        disable_autostart: true,
        respect_recent_activity: false,
    };
    match sleep_instance(ctx, &params, true) {
        Ok(out) if out["skipped"].as_bool() == Some(true) => Ok(None),
        Ok(_) => Ok(Some(chrono::Utc::now())),
        Err(error)
            if matches!(
                error.code(),
                "instance.container_inactive" | "instance.schedule_running"
            ) =>
        {
            Ok(None)
        }
        Err(error) => {
            if swapped(&ctx.roles, instance_id)? {
                let wake = Wake::headless(Visitors::Release);
                if let Err(restore) = wake_selected(ctx, instance_id, false, wake) {
                    tracing::warn!(instance_id, %error, %restore, "headless idle sleep failed and the Instance still needs a wake");
                    return Ok(Some(chrono::Utc::now()));
                }
            }
            Err(error.to_string())
        }
    }
}

/// Parses an Orbit development container name `instance-<id>` into its canonical numeric Instance ID.
pub(crate) fn parse_dev_instance_id(name: &str) -> Option<u64> {
    let id: u64 = name.strip_prefix("instance-")?.parse().ok()?;
    (id > 0 && name == container_name(id)).then_some(id)
}

/// Summary of one running local development container for idle sweep and exempt-autostart convergence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningDevContainer {
    pub project: String,
    pub id: u64,
    pub autostart_disabled: bool,
}

/// Lists currently `Running` local development containers across the node's dev Incus projects.
pub fn running_dev_containers(settings: &Settings) -> Result<Vec<RunningDevContainer>, String> {
    let mut running = Vec::new();
    for project in super::dev_projects(settings) {
        for container in super::incus::list_containers(&project)? {
            if container.status == "Running"
                && let Some(id) = parse_dev_instance_id(&container.name)
            {
                running.push(RunningDevContainer {
                    project: project.clone(),
                    id,
                    autostart_disabled: container.boot_autostart.as_deref() == Some("false"),
                });
            }
        }
    }
    Ok(running)
}

/// Clears `boot.autostart=false` on a currently `Running` container so a newly exempt previously awake default
/// preserves normal last-power-state startup semantics across host reboots. Never wakes or modifies stopped/frozen
/// containers.
pub fn restore_autostart_if_running(
    ctx: &Context,
    project: &str,
    instance_id: u64,
) -> Result<bool, String> {
    let Some(mut order) = crate::executor::instance_lock::try_hold(instance_id) else {
        return Ok(false);
    };
    order.preserve_activity();
    let key = checked_id(instance_id)?;
    let power = power(&ctx.roles)?;
    let name = container_name(instance_id);
    locked(power, &key, || {
        let Some(present) = super::incus::instance(project, &name)? else {
            return Ok(false);
        };
        if present.status != "Running"
            || present.config.get("boot.autostart").map(String::as_str) != Some("false")
        {
            return Ok(false);
        }
        let changed = super::incus::set_boot_autostart(project, &name, None)?;
        if changed {
            tracing::info!(
                instance_id,
                %project,
                "cleared boot.autostart=false on newly exempt running default"
            );
        }
        Ok(changed)
    })
}

/// Pure selection rule for startup/boot recovery: stopped development containers configured with `boot.autostart=false`
/// that are not yet recorded in Caddy's `sleeping` map and not exempted by the Agent's `never_sleep` list need their
/// routes moved to `wake.sock` and Hub notified `asleep`.
fn stopped_defaults_needing_recovery(
    containers: &[super::incus::ListedContainer],
    sleeping: &std::collections::BTreeMap<u64, Dial>,
    agent_never_sleep: &[u64],
) -> Vec<(u64, String)> {
    containers
        .iter()
        .filter(|c| c.status == "Stopped" && c.boot_autostart.as_deref() == Some("false"))
        .filter_map(|c| {
            let id = parse_dev_instance_id(&c.name)?;
            (!sleeping.contains_key(&id) && !agent_never_sleep.contains(&id))
                .then(|| (id, c.name.clone()))
        })
        .collect()
}

/// After a host reboot (or agent start), ensures any stopped non-exempt development default container with
/// `boot.autostart=false` has its Caddy routes pointed at `wake.sock` (and recorded in `state.sleeping` for headless
/// defaults too) and any stale freeze plan discarded, returning the recovered Instance IDs so the caller notifies the
/// Hub `asleep`.
pub fn reconcile_stopped_defaults(ctx: &Context) -> Result<Vec<u64>, String> {
    let sleeping = caddy::block_on(async {
        Ok::<_, String>(
            crate::executor::roles::caddy::node(&ctx.roles)
                .hold()
                .await?
                .state()
                .sleeping
                .clone(),
        )
    })??;
    let power = power(&ctx.roles)?;
    let mut recovered = Vec::new();
    for project in super::dev_projects(&ctx.roles) {
        let containers = super::incus::list_containers(&project)?;
        for (id, name) in
            stopped_defaults_needing_recovery(&containers, &sleeping, &ctx.hibernation.never_sleep)
        {
            let Some(mut order) = crate::executor::instance_lock::try_hold(id) else {
                continue;
            };
            order.preserve_activity();
            let key = checked_id(id)?;
            let done = locked(power, &key, || -> Result<bool, String> {
                let Some(present) = super::incus::instance(&project, &name)? else {
                    return Ok(false);
                };
                if present.status != "Stopped"
                    || present.config.get("boot.autostart").map(String::as_str) != Some("false")
                {
                    return Ok(false);
                }
                if let Err(err) = power.discard_stopped(&key) {
                    tracing::debug!(instance_id = id, %err, "discard stale sleep state on stopped default");
                }
                swap(&ctx.roles, id, true)?;
                Ok(true)
            })?;
            if done {
                tracing::info!(
                    instance_id = id,
                    project = %project,
                    "recovered stopped development default onto wake.sock"
                );
                recovered.push(id);
            }
        }
    }
    Ok(recovered)
}

/// The sleep's order: `to_wake` (phase `caddy`: visits go to `wake.sock`), then `freeze` (phase `power_sleep`). When the
/// freeze fails and the container still runs, `back` swaps the visits back to it; a container left frozen or stopped
/// keeps the swap, so its next visit or the Hub's rollback wake brings it back.
fn sleep_with(
    phases: &Phases,
    to_wake: impl FnOnce() -> Result<(), String>,
    freeze: impl FnOnce() -> std::io::Result<orbit_power::Receipt>,
    running: impl FnOnce() -> bool,
    back: impl FnOnce() -> Result<(), String>,
) -> Result<Value, orbit_proto::ActionError> {
    phases.run("caddy", to_wake)?;
    match phases.run("power_sleep", freeze) {
        Ok(receipt) => serde_json::to_value(receipt).map_err(|e| e.to_string().into()),
        Err(error) => {
            if running() {
                back()?;
            }
            let failure = orbit_proto::ActionError::from(error.to_string());
            if error
                .get_ref()
                .is_some_and(|source| source.is::<orbit_power::IncompleteSleep>())
            {
                return Err(failure.with_code(orbit_power::SLEEP_INCOMPLETE));
            }
            if matches!(
                failure.message(),
                "instance.container_freeze_failed"
                    | "instance.container_frozen_unmanaged"
                    | orbit_power::SLEEP_WOULD_STOP
            ) {
                let code = failure.message().to_owned();
                return Err(failure.with_code(code));
            }
            Err(failure)
        }
    }
}

#[derive(Deserialize)]
struct WakeParams {
    instance_id: u64,
    #[serde(default)]
    production: bool,
    /// Whether the Instance serves web traffic; without it the wake does not wait for the web port.
    #[serde(default = "yes")]
    web: bool,
    /// How long to wait for the web port; 30 seconds when absent.
    #[serde(default)]
    ready_seconds: Option<u64>,
    /// The address the Hub records as the container's upstream. A wake that boots the container reserves it on the
    /// NIC first and refuses (`instance.address_changed`) when the container comes up with another.
    #[serde(default)]
    address: Option<String>,
    /// The container's `instance.env`: written, and the running dev servers restarted when it changed, before visitors
    /// reach the container.
    #[serde(default)]
    dev_env: Option<DevEnv>,
    /// Current websocket projection for an explicit wake; local wakes use the staged one.
    websocket_env: Option<InstanceEnv>,
    /// True for internal Hub lifecycle wakes (`deploy`, `setup`, `clone`, `destroy`), which should not count as
    /// explicit user activity.
    #[serde(default)]
    internal: bool,
    /// When true, clears `boot.autostart=false` so a `never_sleep` default restores normal Incus autostart behavior.
    #[serde(default)]
    restore_autostart: bool,
    /// When true, for a task step that talks to the Instance's Conn Server next, the wake also waits until that server
    /// answers ([`super::conn::ensure_ready`]).
    #[serde(default)]
    conn: bool,
}

impl WakeParams {
    /// How the wake checks the container before it releases visitors.
    fn probe(&self) -> WebProbe {
        if self.web {
            WebProbe::Required
        } else {
            WebProbe::NotConfigured
        }
    }

    fn wake(&self) -> Wake<'_> {
        Wake {
            probe: self.probe(),
            ready: self.ready_seconds.map(Duration::from_secs),
            pin: self.address.as_deref(),
            env: self.dev_env.as_ref(),
            websocket_env: self.websocket_env.as_ref(),
            // With `conn`, `ensure_ready` follows the wake and reconciles Conn Server itself.
            conn: !self.conn,
            ensure_conn: self.conn,
            ..Wake::headless(Visitors::Release)
        }
    }
}

fn yes() -> bool {
    true
}

/// What a wake does with the Instance's sites.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Visitors {
    /// Swap them back to the container: visitors reach the app.
    Release,
    /// Leave them as they are: the Hub renders the Instance's stale Process units, then wakes it again to release
    /// visitors.
    Hold,
}

/// Brings an existing development container to Running through `orbit_power`: restores and unfreezes a Frozen
/// container, or discards stale sleep state and boots a Stopped one, then finishes the wake to close swap limits.
/// Either way the running container passes `check` (its recorded address) before the wake stands; a container that
/// fails it is parked (`park`: stopped) so it never serves at a wrong address and the next wake boots and checks it
/// again. Answers `("resumed"|"booted", outcome)`.
fn wake_with<T>(
    mut wake_once: impl FnMut(bool) -> Result<T, String>,
    boot: impl FnOnce() -> Result<(), String>,
    check: impl FnOnce(Option<&T>) -> Result<(), String>,
    park: impl FnOnce(),
) -> Result<(&'static str, T), String> {
    match wake_once(false) {
        Ok(outcome) => {
            check(Some(&outcome)).inspect_err(|_| park())?;
            Ok(("resumed", outcome))
        }
        // Sleep stopped a container whose memory did not fit in swap: boot it, then finish the wake.
        Err(e) if e == "instance.container_stopped" => {
            boot()?;
            check(None).inspect_err(|_| park())?;
            let outcome = wake_once(true)?;
            Ok(("booted", outcome))
        }
        Err(e) => Err(e),
    }
}

/// Wakes Instance `instance_id` through `orbit_power` under its power lock, booting a Stopped container first when
/// sleep stopped it; `env` is written into the container before the web check, and `visitors` says whether its sites
/// swap back to it. Waits for DHCP only when `probe` requires the web port, or when `pin` names the address the
/// container must keep: a boot reserves it on the NIC first, and a resumed or booted container that holds another
/// address is stopped again and refused (`instance.address_changed`).
fn wake_container(
    ctx: &Context,
    instance_id: u64,
    wake: Wake<'_>,
) -> Result<(&'static str, orbit_power::WakeReceipt), String> {
    let phases = Phases::default();
    let woke = wake_container_with_ready(ctx, instance_id, wake, &phases, None);
    log_wake(instance_id, woke.as_ref().ok(), &phases);
    woke
}

/// Logs what a wake took when no Operation result carries its phases: the agent's own wakes, and those that failed.
fn log_wake(
    instance_id: u64,
    woke: Option<&(&'static str, orbit_power::WakeReceipt)>,
    phases: &Phases,
) {
    let (how, restore) = woke.map_or(("failed", ""), |(how, receipt)| {
        (*how, receipt.restore.as_str())
    });
    tracing::info!(instance_id, how, restore, phases = %phases.to_value(), "instance wake");
}

/// Records its phases in `phases`, also when it fails.
fn wake_container_with_ready(
    ctx: &Context,
    instance_id: u64,
    wake: Wake<'_>,
    phases: &Phases,
    on_ready: Option<&mut dyn FnMut()>,
) -> Result<(&'static str, orbit_power::WakeReceipt), String> {
    let id = checked_id(instance_id)?;
    let power = power(&ctx.roles)?;
    let project = project_of(&ctx.roles, instance_id)?;
    let name = container_name(instance_id);
    let wait = Instant::now();
    let mut result = locked(power, &id, || {
        phases.record("power_lock", State::Done, wait.elapsed());
        let wake_start = Instant::now();
        let env = wake_env(wake.env, pending::read(&ctx.roles, instance_id)?);
        let staged = super::environment::pending_websocket(&ctx.roles, instance_id)?;
        let websocket_env = match (wake.websocket_env, staged.as_ref()) {
            (Some(current), Some(staged))
                if current.values.get("REVERB_APP_ID") == staged.values.get("REVERB_APP_ID")
                    && staged.generation > current.generation =>
            {
                Some(staged)
            }
            (current, staged) => current.or(staged),
        };
        let strict_probe = if wake.probe == WebProbe::NotConfigured {
            WebProbe::NotConfigured
        } else {
            WebProbe::Required
        };
        let resume = |probe| {
            power
                .wake_network(&id, probe, wake.ready)
                .map_err(|e| e.to_string())
        };
        let woke = wake_with(
            |booted| {
                resume(if env.is_some() || websocket_env.is_some() {
                    WebProbe::NotConfigured
                } else if booted {
                    // A freshly booted container must pass a full HTTP readiness probe before visitors reach it.
                    strict_probe
                } else {
                    wake.probe
                })
            },
            || {
                // A boot reads the container's node-bound files: they name this node's gateway, wherever the container
                // or its image was made.
                super::rebind::rewrite(ctx, &project, &name, None)?;
                // Conn never keeps the application down: the next converge tries again.
                if let Err(error) =
                    super::conn::prepare_boot(&ctx.roles.effective(), &project, &name)
                {
                    tracing::warn!(instance_id, %error, "prepare Conn Server before the boot failed");
                }
                if let Some(ip) = wake.pin {
                    super::pin_address(&project, &name, ip)?;
                }
                if project == super::nested_project(&ctx.roles) {
                    // A standalone wake has no fleet order. Use the actual attached disk.
                    let present = super::incus::read(&project, &name)?;
                    let pool = present
                        .as_ref()
                        .and_then(|c| c.expanded_devices.get(orbit_proto::nested_fleet::DEVICE))
                        .and_then(|disk| disk.get("pool"));
                    let stopped = present.as_ref().is_some_and(|c| c.status != "Running");
                    super::nested::unshift_start(
                        &project,
                        &name,
                        None,
                        stopped,
                        pool.map(String::as_str),
                    )?;
                    let boot = std::time::Instant::now();
                    wait_systemd(&project, &name)?;
                    tracing::info!(container = %name, systemd_ms = boot.elapsed().as_millis(), "boot ready");
                } else {
                    start_container(&project, &name, None)?;
                }
                if wake.probe != WebProbe::NotConfigured && wake.pin.is_none() {
                    address(&project, &name)?;
                }
                Ok(())
            },
            |outcome| match wake.pin {
                Some(ip) => match outcome {
                    Some(outcome) => check_address_from(
                        &project,
                        &name,
                        ip,
                        outcome.address,
                        outcome.pinned_address.as_deref(),
                    ),
                    None => check_address(&project, &name, ip),
                },
                None => Ok(()),
            },
            || {
                if let Err(error) =
                    super::incus::ensure(&project, &name, 120, orbit_incus::InstanceState::Stopped)
                {
                    tracing::warn!(container = %name, %error, "stop after an address mismatch failed");
                }
            },
        );
        let state = if woke.is_ok() {
            State::Done
        } else {
            State::Failed
        };
        phases.record("wake", state, wake_start.elapsed());
        phases.time("owner", || {
            crate::executor::roles::egress::owners::refresh_instance(&ctx.roles, &project, &name);
        });
        let woke = woke.and_then(|(how, outcome)| {
            let env_start = Instant::now();
            let mut systemd = Duration::ZERO;
            {
                let mut ready = lazy_systemd(how, || {
                    let wait = Instant::now();
                    let up = phases.run("systemd", || wait_systemd(&project, &name));
                    systemd = wait.elapsed();
                    up
                });
                if let Some(websocket_env) = websocket_env {
                    super::environment::apply_websocket(
                        ctx,
                        instance_id,
                        websocket_env,
                        &mut ready,
                    )?;
                }
                if let Some(env) = &env {
                    // The file and the dev servers follow the domain before any visitor reaches the app.
                    apply_dev_env(ctx, instance_id, &project, &name, env, &mut ready)?;
                }
            }
            // `systemd` is a phase of its own.
            let env_took = env_start.elapsed().saturating_sub(systemd);
            phases.record("env", State::Done, env_took);
            // A frozen Instance was skipped by app-dev. Reconcile before releasing held visits.
            let bridge_changed = wake.probe != WebProbe::NotConfigured
                && phases.run("php_bridge", || {
                    super::php_bridge::existing(&ctx.roles.prefix, &project, &name, true)
                })?;
            if needs_second_resume(
                strict_probe,
                env.is_some() || websocket_env.is_some() || bridge_changed,
            ) {
                phases.run("second_resume", || resume(strict_probe))?;
            }
            Ok((how, outcome.receipt))
        });
        match woke {
            Ok((how, receipt)) => {
                if env.is_some() {
                    pending::drop_kept(&ctx.roles, instance_id)?;
                }
                // Release held visits once the container is awake, web-ready and its mail path is current; keep the power and
                // instance locks while swapping Caddy back and reconciling background config so no sleep can interleave.
                let released_early = on_ready.is_some();
                release_visits(
                    instance_id,
                    || {
                        wake.converge_mail(|| {
                            super::mail_target::after_wake(ctx, &project, &name, instance_id)
                        })
                    },
                    || {
                        if let Some(cb) = on_ready {
                            cb();
                        }
                        if wake.visitors == Visitors::Release {
                            swap(&ctx.roles, instance_id, false)?;
                        }
                        Ok(())
                    },
                )?;
                refresh_resumed(how, instance_id, || {
                    phases.run("runtime_env", || {
                        super::rebind::refresh_running_runtime_env(ctx, &project, &name)
                    })
                });
                if how == "resumed"
                    && let Err(error) = phases.run("model_sync", || {
                        super::rebind::sync_running_model_env_changed(ctx, &project, &name)
                    })
                {
                    if released_early {
                        // Visits are already serving and Caddy is swapped; do not suppress the Awake notice.
                        tracing::warn!(instance_id, %error, "sync running model env after wake failed");
                    } else {
                        return Err(error);
                    }
                }
                Ok((how, receipt))
            }
            Err(error) => {
                // The container got a newer file than the one it holds only if the write ran; keep it for the next wake.
                if let Some(env) = env {
                    pending::keep(&ctx.roles, instance_id, &env)?;
                }
                Err(error)
            }
        }
    });
    if result.is_ok()
        && wake.visitors == Visitors::Release
        && let Err(error) =
            super::github::converge_existing(&ctx.roles.prefix, &project, &name, true)
    {
        tracing::warn!(instance_id, %error, "converge GitHub credentials after wake");
    }
    result = result.and_then(|(how, receipt)| {
        let identity = phases.run("conn", || {
            if wake.ensure_conn {
                super::conn::ensure_ready(
                    &ctx.roles.effective(),
                    &project,
                    &name,
                    instance_id,
                    &ctx.deferred_conn_servers,
                )
            } else {
                Ok(wake.reconcile_conn(how, instance_id, || {
                    super::conn::reconcile_resumed(
                        &ctx.roles.effective(),
                        &project,
                        &name,
                        instance_id,
                        &ctx.deferred_conn_servers,
                    )
                }))
            }
        })?;
        refresh_providers_on_resume(how, phases, || {
            super::rebind::refresh_providers(ctx, &project, &name, instance_id, identity);
        });
        Ok((how, receipt))
    });
    result
}

/// Releases the visits a wake held, after `mail` brought the container's mail path up to date: a switch may have removed
/// the Mailpit it froze with, and the first visit may send mail. A mail path that could not be converged is retried by
/// the next wake or converge and never keeps the application down.
pub(super) fn release_visits(
    instance_id: u64,
    mail: impl FnOnce() -> Result<bool, String>,
    release: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if let Err(error) = mail() {
        tracing::warn!(instance_id, %error, "converge the mail path after wake failed");
    }
    release()
}

/// Refreshes the runtime environment of a container the wake resumed from Frozen: `node.converge` skips a frozen
/// container, so a task instance parked through a converge would otherwise keep the files it froze with (without
/// `ORBIT_TEST_NATS_SERVER`, say). A booted container got this node's files from [`super::rebind::rewrite`] before its
/// boot. Best effort, as the converge's own pass: the next converge writes them into the running container.
fn refresh_resumed(how: &str, instance_id: u64, refresh: impl FnOnce() -> Result<bool, String>) {
    if how != "resumed" {
        return;
    }
    if let Err(error) = refresh() {
        tracing::warn!(instance_id, %error, "refresh the runtime environment after wake failed");
    }
}

// A freshly booted Conn Server discovers its providers at startup.
fn refresh_providers_on_resume(how: &str, phases: &Phases, refresh: impl FnOnce()) {
    if how == "resumed" {
        phases.time("provider_refresh", refresh);
    }
}

fn wake_env(current: Option<&DevEnv>, staged: Option<DevEnv>) -> Option<DevEnv> {
    match (current, staged) {
        (Some(current), Some(staged)) if current.domain == staged.domain => Some(DevEnv {
            app_url: staged.app_url.or_else(|| current.app_url.clone()),
            ..current.clone()
        }),
        (Some(current), _) => Some(current.clone()),
        (None, staged) => staged,
    }
}

fn needs_second_resume(strict_probe: WebProbe, recheck: bool) -> bool {
    strict_probe != WebProbe::NotConfigured && recheck
}

/// A boot has already waited. Share one readiness check across every service change on resume.
fn lazy_systemd<F: FnOnce() -> Result<(), String>>(
    how: &str,
    wait: F,
) -> impl FnMut() -> Result<(), String> + use<F> {
    let mut wait = (how != "booted").then_some(wait);
    move || wait.take().map_or(Ok(()), |wait| wait())
}

fn apply_dev_env(
    ctx: &Context,
    instance_id: u64,
    project: &str,
    name: &str,
    env: &DevEnv,
    ready: &mut dyn FnMut() -> Result<(), String>,
) -> Result<Value, String> {
    let result = super::dev_env::apply_with_ready(
        &ctx.roles.prefix,
        &mut super::dev_env::Incus { project, name },
        env,
        ready,
    )?;
    if let Some(url) = &env.app_url {
        super::dev_env::render(Some(&url.domain))?;
        super::environment::set_route_app_url(
            ctx,
            instance_id,
            &url.application,
            &url.domain,
            ready,
        )?;
    }
    Ok(result)
}

/// How one wake runs.
#[derive(Clone, Copy)]
pub(super) struct Wake<'a> {
    probe: WebProbe,
    ready: Option<Duration>,
    pin: Option<&'a str>,
    env: Option<&'a DevEnv>,
    websocket_env: Option<&'a InstanceEnv>,
    visitors: Visitors,
    /// Whether the wake brings the container's development mail path up to date.
    mail: bool,
    /// Whether the wake reconciles the Conn Server of a container it resumed.
    conn: bool,
    /// A task wake also requires an answer on the published address.
    ensure_conn: bool,
}

impl Wake<'_> {
    /// The start of a container its create is still making. The create picks the Mailpit itself, from the holder the
    /// Hub named with it: the node's stored target may be a holder that is gone by now.
    pub(super) const fn for_create() -> Wake<'static> {
        Wake {
            mail: false,
            conn: false,
            ..Wake::headless(Visitors::Release)
        }
    }

    /// Runs `reconcile` for a container this wake resumed. The Instance is awake and its visits are released by then:
    /// a failure is logged and reported with the node's state, and the next wake or converge tries again.
    fn reconcile_conn(
        &self,
        how: &str,
        instance_id: u64,
        reconcile: impl FnOnce() -> Result<Option<super::conn::RunningConnIdentity>, String>,
    ) -> Option<super::conn::RunningConnIdentity> {
        if !self.conn || how != "resumed" {
            return None;
        }
        reconcile().unwrap_or_else(|error| {
            tracing::warn!(instance_id, %error, "reconcile Conn Server after wake failed");
            None
        })
    }

    /// Runs `converge` when this wake converges the mail path.
    pub(super) fn converge_mail(
        &self,
        converge: impl FnOnce() -> Result<bool, String>,
    ) -> Result<bool, String> {
        if self.mail { converge() } else { Ok(false) }
    }

    pub(super) const fn headless(visitors: Visitors) -> Wake<'static> {
        Wake {
            probe: WebProbe::NotConfigured,
            ready: None,
            pin: None,
            env: None,
            websocket_env: None,
            visitors,
            mail: true,
            conn: true,
            ensure_conn: false,
        }
    }
}

/// The running container holds `ip`, the address the Hub records, and its NIC reserves it: a container that was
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

/// Verifies `ip` and its NIC pin using the network state already read during `orbit_power::Power::wake_network`,
/// falling back to [`check_address`] / [`super::pin_address`] only when the container lacked an address or pin.
fn check_address_from(
    project: &str,
    name: &str,
    ip: &str,
    observed: Option<std::net::IpAddr>,
    pinned: Option<&str>,
) -> Result<(), String> {
    if let Some(got) = observed {
        let got = got.to_string();
        if got != ip {
            return Err(format!(
                "instance.address_changed: container {name} came up with {got}, not {ip}"
            ));
        }
        return match pinned {
            Some(reserved) if reserved == ip => Ok(()),
            Some(other) => Err(format!(
                "instance.address_changed: container {name} reserves {other}, not {ip}"
            )),
            None => super::pin_address(project, name, ip),
        };
    }
    check_address(project, name, ip)
}

/// Wakes an existing development container through `orbit_power` (unfreezing a Frozen container, or discarding stale
/// sleep state and booting a Stopped one) without requiring the app's HTTP port to answer, swaps its sites back, then
/// waits until systemd inside the container is ready. `pin` names the address a boot reserves and must keep, as
/// [`wake`]'s `address` does.
pub fn ensure_awake(ctx: &Context, instance_id: u64, pin: Option<&str>) -> Result<(), String> {
    awake(ctx, instance_id, pin, Visitors::Release)
}

/// [`ensure_awake`], with the sites swapped back or left as `visitors` says.
pub fn awake(
    ctx: &Context,
    instance_id: u64,
    pin: Option<&str>,
    visitors: Visitors,
) -> Result<(), String> {
    let wake = Wake {
        pin,
        ..Wake::headless(visitors)
    };
    wake_and_wait(ctx, instance_id, wake)
}

/// [`ensure_awake`] for a container its create is still making: its mail path waits for the create's own phase.
pub fn ensure_created_awake(ctx: &Context, instance_id: u64) -> Result<(), String> {
    wake_and_wait(ctx, instance_id, Wake::for_create())
}

fn wake_and_wait(ctx: &Context, instance_id: u64, wake: Wake<'_>) -> Result<(), String> {
    let (how, _) = wake_container(ctx, instance_id, wake)?;
    // The boot path already waited for systemd before the readiness probe.
    if how == "booted" {
        return Ok(());
    }
    let t = std::time::Instant::now();
    wait_systemd(
        &project_of(&ctx.roles, instance_id)?,
        &container_name(instance_id),
    )?;
    tracing::info!(
        instance_id,
        how,
        systemd_ms = t.elapsed().as_millis(),
        "wake ready"
    );
    Ok(())
}

/// Wakes an existing development container through `orbit_power` as [`ensure_awake`] does, without waiting for systemd:
/// for a caller that stops the container next, so its Conn Server stays as it is.
pub fn wake_headless(ctx: &Context, instance_id: u64) -> Result<(), String> {
    let wake = Wake {
        conn: false,
        ..Wake::headless(Visitors::Release)
    };
    wake_container(ctx, instance_id, wake).map(|_| ())
}

/// Params [`WakeParams`]. Answers `{wake: "resumed"|"booted", restore, reason, processes, pages_read, phases, ...}`. A
/// failed wake keeps the sites on `wake.sock`, so visitors never reach an app that does not answer.
pub fn wake(ctx: &Context, params: &Value) -> Result<Value, String> {
    let p: WakeParams = parse(params)?;
    let _ = checked_id(p.instance_id)?;
    if p.ready_seconds
        .is_some_and(|s| s == 0 || s > MAX_READY_SECONDS)
    {
        return Err(format!("params.ready_seconds is 1 to {MAX_READY_SECONDS}"));
    }
    let phases = Phases::default();
    let woke = wake_selected_with_ready(ctx, p.instance_id, p.production, p.wake(), &phases, None);
    let restore_autostart = (!p.production && p.restore_autostart).then_some(|| {
        let project = project_of(&ctx.roles, p.instance_id)?;
        super::incus::set_boot_autostart(&project, &container_name(p.instance_id), None).map(drop)
    });
    let answer = answer_wake(p.instance_id, woke, restore_autostart, &phases)?;
    if !p.production && !p.internal {
        ctx.recent_use.record_use(p.instance_id);
    }
    Ok(answer)
}

/// Ends the wake action: `restore_autostart` (phase `autostart`) after a wake that stands, then the answer with its
/// phases. An error of either has no answer, so the phases are logged, without the error's text.
fn answer_wake(
    instance_id: u64,
    woke: Result<(&'static str, orbit_power::WakeReceipt), String>,
    restore_autostart: Option<impl FnOnce() -> Result<(), String>>,
    phases: &Phases,
) -> Result<Value, String> {
    let answer = woke.and_then(|(how, receipt)| {
        if let Some(restore) = restore_autostart {
            phases.run("autostart", restore)?;
        }
        let mut answer = serde_json::to_value(receipt).map_err(|e| e.to_string())?;
        answer["wake"] = json!(how);
        answer["automatic_sleep"] = json!(true);
        answer["phases"] = phases.to_value();
        Ok(answer)
    });
    if answer.is_err() {
        log_wake(instance_id, None, phases);
    }
    answer
}

fn wake_selected(
    ctx: &Context,
    instance_id: u64,
    production: bool,
    wake: Wake<'_>,
) -> Result<(&'static str, orbit_power::WakeReceipt), String> {
    let phases = Phases::default();
    let woke = wake_selected_with_ready(ctx, instance_id, production, wake, &phases, None);
    log_wake(instance_id, woke.as_ref().ok(), &phases);
    woke
}

fn wake_selected_with_ready(
    ctx: &Context,
    instance_id: u64,
    production: bool,
    wake: Wake<'_>,
    phases: &Phases,
    on_ready: Option<&mut dyn FnMut()>,
) -> Result<(&'static str, orbit_power::WakeReceipt), String> {
    if production {
        let live = super::live(ctx, instance_id)
            .map_err(|error| error.to_string())?
            .ok_or("instance has no live release")?;
        return wake_live_with_ready(
            ctx,
            instance_id,
            &live,
            wake.probe,
            wake.ready,
            phases,
            on_ready,
        );
    }
    wake_container_with_ready(ctx, instance_id, wake, phases, on_ready)
}

/// The agent's own wake on a visit to `wake.sock`, under Instance `instance_id`'s order hold, so it never runs beside an
/// order of the Instance. Calls `on_ready` with the container's `host:port` upstream as soon as the container is awake
/// and web-ready (before swapping Caddy back and reconciling background config). The returned guard `G` stays alive
/// until post-wake cleanup finishes and drops before `instance_lock` is released, so callers can serve concurrent visits
/// directly without racing a subsequent sleep. Answers whether it woke the Instance.
pub fn wake_on_visit<G>(
    ctx: &Context,
    instance_id: u64,
    on_ready: impl FnOnce(String) -> G,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, String> {
    let mut order = crate::executor::instance_lock::hold(instance_id);
    // Declared after `order` so `G` always drops before `instance_lock` is released.
    let mut _ready_guard: Option<G> = None;
    let (sleeping, address, upstream, production) = caddy::block_on(async {
        let held = crate::executor::roles::caddy::node(&ctx.roles)
            .hold()
            .await?;
        let state = held.state();
        let address = state
            .sites
            .values()
            .find_map(|site| site.dev_address(instance_id))
            .map(str::to_owned);
        let upstream = if let Some(live) = state.releases.get(&instance_id) {
            Some(live.address.clone())
        } else {
            state
                .sites
                .values()
                .filter(|s| s.instance() == Some(instance_id))
                .find_map(|s| s.upstream.as_deref().and_then(|u| Dial::from_url(u).ok()))
                .map(|dial| dial.address)
        };
        Ok::<_, String>((
            state.sleeping.contains_key(&instance_id),
            address,
            upstream,
            state.releases.contains_key(&instance_id),
        ))
    })??;
    if production {
        // HTTP activity comes from Caddy. Calendar wakes add no activity of their own.
        order.preserve_activity();
    }
    let upstream = upstream.ok_or_else(|| {
        format!("instance.not_routed: Instance {instance_id} has no site on this node")
    })?;
    if !production {
        ctx.recent_use.record_use(instance_id);
    }
    if !sleeping {
        _ready_guard = Some(on_ready(upstream));
        return Ok(None);
    }
    let wake = Wake {
        // A frozen container's web server is already initialized and the visitor's own HTTP request follows
        // immediately, so verify TCP readiness on frozen resumes instead of rendering `GET /` twice. Cold boots
        // still upgrade to `WebProbe::Required`.
        probe: WebProbe::TcpReady,
        pin: address.as_deref(),
        ..Wake::headless(Visitors::Release)
    };
    let mut ready_cb = Some((on_ready, upstream));
    let mut fire_ready = || {
        if let Some((cb, addr)) = ready_cb.take() {
            _ready_guard = Some(cb(addr));
        }
    };
    let phases = Phases::default();
    let woke = wake_selected_with_ready(
        ctx,
        instance_id,
        production,
        wake,
        &phases,
        Some(&mut fire_ready),
    );
    log_wake(instance_id, woke.as_ref().ok(), &phases);
    let (how, receipt) = woke?;
    tracing::info!(
        instance = instance_id,
        wake = how,
        restore = %receipt.restore,
        restore_us = receipt.restore_us,
        total_us = receipt.total_us,
        "woke a sleeping Instance on a visit"
    );
    Ok(Some(chrono::Utc::now()))
}

/// Writes the container's `instance.env` now, or, while the Instance sleeps, keeps it for its next wake: a frozen
/// container takes no file. Answers `{changed, restarted}`, or `{pending: true}`.
pub fn dev_env(ctx: &Context, instance_id: u64, env: &DevEnv) -> Result<Value, String> {
    let id = checked_id(instance_id)?;
    let power = power(&ctx.roles)?;
    locked(power, &id, || {
        if swapped(&ctx.roles, instance_id)? {
            pending::keep(&ctx.roles, instance_id, env)?;
            return Ok(json!({"pending": true}));
        }
        let (project, name) = (
            project_of(&ctx.roles, instance_id)?,
            container_name(instance_id),
        );
        apply_dev_env(ctx, instance_id, &project, &name, env, &mut || Ok(()))
    })
}

/// The `instance.env` a sleeping Instance gets on its next wake, one root-only file per Instance.
mod pending {
    use super::{DevEnv, Settings};

    fn path(s: &Settings, id: u64) -> String {
        format!("{}/dev-env/{id}.json", s.state)
    }

    /// Keeps `env` for Instance `id`'s next wake, replacing an older one.
    pub fn keep(s: &Settings, id: u64, env: &DevEnv) -> Result<(), String> {
        let path = path(s, id);
        let file = std::path::Path::new(&path);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let bytes = serde_json::to_vec(env).map_err(|e| e.to_string())?;
        orbit_host::file_publish(
            file,
            &bytes,
            orbit_host::FileMode {
                owner: None,
                mode: 0o600,
            },
        )
        .map_err(|e| format!("write {path}: {e}"))
    }

    /// Reads the staged change. A wake clears it only after it applies the files.
    pub fn read(s: &Settings, id: u64) -> Result<Option<DevEnv>, String> {
        let path = path(s, id);
        let env = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("read {path}: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("read {path}: {e}")),
        };
        Ok(Some(env))
    }

    /// Drops Instance `id`'s kept `instance.env`.
    pub fn drop_kept(s: &Settings, id: u64) -> Result<(), String> {
        match std::fs::remove_file(path(s, id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(format!("remove: {e}")),
            _ => Ok(()),
        }
    }
}

/// After the container stopped or went: drops Instance `id`'s power state and swaps its sites back.
pub fn power_discard(ctx: &Context, id: u64) -> Result<(), String> {
    let key = checked_id(id)?;
    let power = power(&ctx.roles)?;
    locked(power, &key, || {
        // A removed nested guest can no longer be located with project_of.
        for project in super::dev_projects(&ctx.roles) {
            super::conn::invalidate_providers(&project, &container_name(id));
        }
        power.discard_stopped(&key).map_err(|e| e.to_string())?;
        swap(&ctx.roles, id, false)
    })
}

/// After the container went: drops Instance `id`'s sleep state and its kept `instance.env`, so the node keeps nothing
/// of it.
pub fn power_forget(ctx: &Context, id: u64) -> Result<(), String> {
    power_discard(ctx, id)?;
    super::environment::drop_websocket(&ctx.roles, id)?;
    pending::drop_kept(&ctx.roles, id)?;
    match std::fs::remove_dir(format!("{}/power/{id}", ctx.roles.state)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("remove sleep state: {e}"))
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
    use std::cell::{Cell, RefCell};

    use super::*;

    #[test]
    fn service_changes_share_one_wait_and_headless_wakes_never_resume_twice() {
        for (how, expected) in [("booted", 0), ("resumed", 1)] {
            let calls = Cell::new(0);
            let mut ready = lazy_systemd(how, || {
                calls.set(calls.get() + 1);
                Ok(())
            });
            assert_eq!(calls.get(), 0);
            ready().unwrap();
            ready().unwrap();
            assert_eq!(calls.get(), expected);
        }
        assert!(!needs_second_resume(WebProbe::NotConfigured, true));
        assert!(!needs_second_resume(WebProbe::Required, false));
        assert!(needs_second_resume(WebProbe::Required, true));
    }

    #[test]
    fn wake_params_are_checked() {
        assert!(parse::<WakeParams>(&json!({"instance_id": 3})).unwrap().web);
        let p: WakeParams = parse(&json!({"instance_id": 3, "address": "10.253.0.30"})).unwrap();
        assert_eq!(p.address.as_deref(), Some("10.253.0.30"));
        // A field this agent does not know is ignored: a Hub with a newer order shape still wakes it.
        assert!(parse::<WakeParams>(&json!({"instance_id": 3, "extra": 1})).is_ok());
        assert!(parse::<SleepParams>(&json!({"instance_id": 3, "route": false})).is_ok());
        let probe = |v: Value| parse::<WakeParams>(&v).unwrap().probe();
        assert_eq!(probe(json!({"instance_id": 3})), WebProbe::Required);
        assert_eq!(
            probe(json!({"instance_id": 3, "web": false})),
            WebProbe::NotConfigured
        );
        let p: WakeParams = parse(&json!({"instance_id": 3, "dev_env": {"domain": "a.orbit",
            "dev_servers": [{"process_id": 9, "name": "vite"}]}}))
        .unwrap();
        assert_eq!(p.dev_env.unwrap().domain.as_deref(), Some("a.orbit"));
        // Only a task step's wake also waits for the Conn Server.
        assert!(
            !parse::<WakeParams>(&json!({"instance_id": 3}))
                .unwrap()
                .conn
        );
        assert!(
            parse::<WakeParams>(&json!({"instance_id": 3, "conn": true}))
                .unwrap()
                .conn
        );
        assert_eq!(
            checked_id(0).unwrap_err(),
            "params.instance_id must be positive"
        );
    }

    #[test]
    fn the_wake_socket_is_under_the_agents_run_folder() {
        let s = Settings {
            prefix: "orbit-alt".into(),
            ..crate::executor::tests::ctx().roles
        };
        assert_eq!(wake_socket(&s), "/run/orbit-alt/wake.sock");
    }

    /// Visits go to `wake.sock` before the freeze. A freeze that fails with the container still running swaps them
    /// back; one that leaves it frozen or stopped keeps them on `wake.sock`.
    #[test]
    fn a_sleep_swaps_before_it_freezes_and_back_only_for_a_running_container() {
        let receipt = || orbit_power::Receipt {
            sleep: "frozen".into(),
            plan: "ready".into(),
            reason: None,
            processes: 1,
            mapping_bytes: 0,
            ram_bytes: 0,
            swap_bytes: 0,
            residual_anon_bytes: 0,
            residual_file_bytes: 0,
            total_us: 0,
            reclaim_us: 0,
            swap_subtree: 0,
        };
        let events = RefCell::new(Vec::new());
        let phases = Phases::default();
        let ok = sleep_with(
            &phases,
            || {
                events.borrow_mut().push("to_wake");
                Ok(())
            },
            || {
                events.borrow_mut().push("freeze");
                Ok(receipt())
            },
            || panic!("a sleep that froze reads no status"),
            || panic!("a sleep that froze swaps nothing back"),
        )
        .unwrap();
        assert_eq!(ok["sleep"], "frozen");
        assert_eq!(*events.borrow(), ["to_wake", "freeze"]);
        for phase in ["caddy", "power_sleep"] {
            assert_eq!(phases.to_value()[phase]["state"], "done");
        }

        for (running, swapped_back) in [(true, true), (false, false)] {
            let events = RefCell::new(Vec::new());
            let error = sleep_with(
                &phases,
                || Ok(()),
                || Err(std::io::Error::other("instance.container_freeze_failed")),
                || running,
                || {
                    events.borrow_mut().push("back");
                    Ok(())
                },
            )
            .unwrap_err();
            assert_eq!(error.message(), "instance.container_freeze_failed");
            assert_eq!(events.borrow().contains(&"back"), swapped_back);
        }
        // A swap that failed leaves the container untouched.
        let error = sleep_with(
            &phases,
            || Err("caddy.admin_unreachable".into()),
            || panic!("no freeze without the swap"),
            || true,
            || Ok(()),
        )
        .unwrap_err();
        assert_eq!(error.message(), "caddy.admin_unreachable");
        assert_eq!(phases.to_value()["caddy"]["state"], "failed");
    }

    #[test]
    fn a_sleeping_instances_env_waits_for_its_wake() {
        let dir = tempfile::tempdir().unwrap();
        let s = Settings {
            state: dir.path().display().to_string(),
            ..crate::executor::tests::ctx().roles
        };
        assert!(pending::read(&s, 4).unwrap().is_none());
        let env = DevEnv {
            domain: Some("a.orbit".into()),
            dev_servers: Vec::new(),
            app_url: None,
        };
        pending::keep(&s, 4, &env).unwrap();
        pending::keep(
            &s,
            4,
            &DevEnv {
                domain: Some("b.orbit".into()),
                ..env
            },
        )
        .unwrap();
        // The newest stage stays available until a successful wake clears it.
        assert_eq!(
            pending::read(&s, 4).unwrap().unwrap().domain.as_deref(),
            Some("b.orbit")
        );
        assert!(pending::read(&s, 4).unwrap().is_some());
        pending::drop_kept(&s, 4).unwrap();
        assert!(pending::read(&s, 4).unwrap().is_none());
    }

    #[test]
    fn explicit_and_local_wake_keep_the_app_url_staged_by_a_rename() {
        let desired = DevEnv {
            domain: Some("new.orbit".into()),
            ..DevEnv::default()
        };
        let staged = DevEnv {
            app_url: Some(super::super::dev_env::AppUrl {
                application: "/srv/workspace".into(),
                domain: "new.orbit".into(),
            }),
            ..desired.clone()
        };
        assert_eq!(
            wake_env(None, Some(staged.clone()))
                .unwrap()
                .app_url
                .as_ref()
                .map(|url| url.application.as_str()),
            Some("/srv/workspace")
        );
        assert_eq!(
            wake_env(Some(&desired), Some(staged))
                .unwrap()
                .app_url
                .as_ref()
                .map(|url| url.application.as_str()),
            Some("/srv/workspace")
        );
    }

    /// Only a resumed container's runtime environment is refreshed after the wake (a booted one was rewritten before its
    /// boot), and a failed refresh does not fail the wake.
    #[test]
    fn a_resumed_container_refreshes_its_runtime_environment_and_a_booted_one_does_not() {
        let refreshed = Cell::new(0);
        let refresh = |result: Result<bool, String>| {
            let refreshed = &refreshed;
            move || {
                refreshed.set(refreshed.get() + 1);
                result
            }
        };
        refresh_resumed("resumed", 7, refresh(Ok(true)));
        assert_eq!(refreshed.get(), 1);
        refresh_resumed("resumed", 7, refresh(Err("incus.unreachable".into())));
        assert_eq!(refreshed.get(), 2);
        refresh_resumed("booted", 7, refresh(Ok(true)));
        assert_eq!(refreshed.get(), 2);
    }

    #[test]
    fn only_a_resumed_wake_refreshes_providers() {
        let mut calls = 0;
        let phases = Phases::default();
        refresh_providers_on_resume("booted", &phases, || calls += 1);
        assert_eq!(calls, 0);
        assert_eq!(phases.to_value(), json!({}));
        refresh_providers_on_resume("resumed", &phases, || calls += 1);
        assert_eq!(phases.to_value()["provider_refresh"]["state"], "done");
        assert_eq!(calls, 1);
    }

    /// An Instance frozen across the update that brought QUIC: `instance:wake` sends no `conn`, and a visit has no params.
    #[test]
    fn an_ordinary_wake_migrates_a_resumed_conn_server_once_idle() {
        use super::super::conn::{
            ConnServerReconcileOutcome as Outcome, DeferReason, ReconcileDecision,
            decide_conn_server_reconcile_with_socket as decide, reconcile_recorded,
            tests::live_environment_is_current,
        };
        use orbit_agent::conn_guest::{DeferredConnServerSet, TurnActivity};

        let current = live_environment_is_current(Some("0"));
        let explicit: WakeParams = parse(&json!({"instance_id": 7})).unwrap();
        let visit = Wake::headless(Visitors::Release);
        for wake in [explicit.wake(), visit] {
            for (turns, deferred) in [(TurnActivity::Idle, false), (TurnActivity::Active(1), true)]
            {
                let conn_servers = DeferredConnServerSet::default();
                let decided = Cell::new(None);
                wake.reconcile_conn("resumed", 7, || {
                    reconcile_recorded(&conn_servers, ("p", "instance-7"), || {
                        let (decision, _) = decide(Some("/exe"), "/exe", current, || Ok(turns));
                        decided.set(Some(decision));
                        let target = "active".to_owned();
                        let outcome = match decision {
                            ReconcileDecision::RestartNow => Outcome::Restarted {
                                target,
                                identity: None,
                            },
                            ReconcileDecision::DeferBusy(_) => Outcome::Deferred {
                                identity: None,
                                target,
                                reason: DeferReason::Busy,
                            },
                            other => panic!("{other:?}"),
                        };
                        (Ok(outcome), None)
                    })
                    .map(Outcome::into_identity)
                });
                let wanted = if deferred {
                    ReconcileDecision::DeferBusy(1)
                } else {
                    ReconcileDecision::RestartNow
                };
                assert_eq!(decided.get(), Some(wanted));
                // The background sweep restarts a deferred Conn Server after its turns.
                assert_eq!(!conn_servers.is_empty(), deferred);
            }
        }
    }

    #[test]
    fn a_wake_leaves_conn_server_to_its_boot_create_or_readiness_check() {
        let calls = Cell::new(0);
        let count = || {
            calls.set(calls.get() + 1);
            Err("incus.unreachable".to_owned())
        };
        let with_conn: WakeParams = parse(&json!({"instance_id": 7, "conn": true})).unwrap();
        Wake::headless(Visitors::Hold).reconcile_conn("booted", 7, count);
        Wake::for_create().reconcile_conn("resumed", 7, count);
        with_conn.wake().reconcile_conn("resumed", 7, count);
        assert_eq!(calls.get(), 0);
        // A failure ends in the log: the Instance is awake.
        Wake::headless(Visitors::Hold).reconcile_conn("resumed", 7, count);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn wake_with_resumes_frozen_without_booting_and_boots_stopped_then_finishes_wake() {
        // Frozen (or already Running): power.wake succeeds on the first call; boot is never called
        // and the address is checked.
        let events = RefCell::new(Vec::new());
        let (how, receipt) = wake_with(
            |booted| {
                assert!(!booted);
                Ok("complete")
            },
            || {
                events.borrow_mut().push("boot");
                Ok(())
            },
            |outcome| {
                assert_eq!(outcome, Some(&"complete"));
                events.borrow_mut().push("check");
                Ok(())
            },
            || events.borrow_mut().push("park"),
        )
        .unwrap();
        assert_eq!((how, receipt), ("resumed", "complete"));
        assert_eq!(*events.borrow(), ["check"]);

        // Stopped-asleep: the first wake discards the stale plan and returns instance.container_stopped; boot starts
        // the container, the address is checked, and the second wake finishes with booted=true.
        let events = RefCell::new(Vec::new());
        let stopped = std::cell::Cell::new(true);
        let (how, receipt) = wake_with(
            |booted| {
                if stopped.get() {
                    assert!(!booted);
                    events.borrow_mut().push("wake:stopped");
                    Err("instance.container_stopped".into())
                } else {
                    assert!(booted);
                    events.borrow_mut().push("wake:finish");
                    Ok("not_needed")
                }
            },
            || {
                events.borrow_mut().push("boot");
                stopped.set(false);
                Ok(())
            },
            |outcome| {
                assert!(outcome.is_none());
                events.borrow_mut().push("check");
                Ok(())
            },
            || events.borrow_mut().push("park"),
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
            |_| Err("instance.container_frozen_unmanaged".into()),
            || {
                boots += 1;
                Ok(())
            },
            |_| panic!("a failed wake checks nothing"),
            || panic!("a failed wake parks nothing"),
        )
        .unwrap_err();
        assert_eq!(err, "instance.container_frozen_unmanaged");
        assert_eq!(boots, 0);
    }

    /// A production release that stopped while asleep (an OOM kill, a reboot) boots and wakes, instead of failing every
    /// visit with `instance.container_stopped`; a frozen one only resumes, and other errors never boot.
    #[test]
    fn a_stopped_release_boots_then_wakes() {
        let events = RefCell::new(Vec::new());
        let stopped = std::cell::Cell::new(true);
        let woke = wake_release(
            || {
                if stopped.get() {
                    events.borrow_mut().push("wake:stopped");
                    Err("instance.container_stopped".into())
                } else {
                    events.borrow_mut().push("wake:finish");
                    Ok("receipt")
                }
            },
            || {
                events.borrow_mut().push("boot");
                stopped.set(false);
                Ok(())
            },
        );
        assert_eq!(woke, Ok(("booted", "receipt")));
        assert_eq!(*events.borrow(), ["wake:stopped", "boot", "wake:finish"]);

        let woke = wake_release(|| Ok("receipt"), || panic!("a frozen release never boots"));
        assert_eq!(woke, Ok(("resumed", "receipt")));

        let woke = wake_release::<()>(
            || Err("instance.container_frozen_unmanaged".into()),
            || panic!("another error never boots"),
        );
        assert_eq!(woke, Err("instance.container_frozen_unmanaged".into()));

        let woke = wake_release::<()>(
            || Err("instance.container_stopped".into()),
            || Err("start failed".into()),
        );
        assert_eq!(woke, Err("start failed".into()));
    }

    /// A container at another address than the recorded one is stopped again (parked) and the wake fails, on the boot
    /// path and on the running path alike: it never serves at the wrong address, and the next wake boots and checks it.
    #[test]
    fn a_wake_at_another_address_parks_the_container_and_fails() {
        let changed = |_: Option<&()>| -> Result<(), String> {
            Err("instance.address_changed: container instance-3 came up with 10.253.0.9, not 10.253.0.30".into())
        };
        let events = RefCell::new(Vec::new());
        let err = wake_with(
            |_| {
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
        )
        .unwrap_err();
        assert!(err.starts_with("instance.address_changed"), "{err}");
        assert_eq!(*events.borrow(), ["wake", "boot", "park"]);

        let events = RefCell::new(Vec::new());
        let err = wake_with(
            |_| {
                events.borrow_mut().push("wake");
                Ok(())
            },
            || panic!("a running container is not booted"),
            changed,
            || events.borrow_mut().push("park"),
        )
        .unwrap_err();
        assert!(err.starts_with("instance.address_changed"), "{err}");
        assert_eq!(*events.borrow(), ["wake", "park"]);
    }

    #[test]
    fn check_address_from_verifies_matching_pinned_address_without_incus() {
        let ip = "10.253.2.2".parse().unwrap();
        assert!(
            check_address_from(
                "orbit-instances",
                "instance-11",
                "10.253.2.2",
                Some(ip),
                Some("10.253.2.2")
            )
            .is_ok()
        );
        let mismatch = check_address_from(
            "orbit-instances",
            "instance-11",
            "10.253.2.9",
            Some(ip),
            Some("10.253.2.2"),
        )
        .unwrap_err();
        assert!(
            mismatch.starts_with("instance.address_changed"),
            "{mismatch}"
        );
        let bad_pin = check_address_from(
            "orbit-instances",
            "instance-11",
            "10.253.2.2",
            Some(ip),
            Some("10.253.2.9"),
        )
        .unwrap_err();
        assert!(bad_pin.starts_with("instance.address_changed"), "{bad_pin}");
    }

    /// A wake that stands can still fail afterwards: its phases are logged then too, without the error's text.
    #[test]
    fn a_wake_that_fails_restoring_autostart_logs_its_phases_and_keeps_the_error() {
        let receipt = || {
            Ok((
                "resumed",
                orbit_power::WakeReceipt {
                    restore: "complete".into(),
                    reason: None,
                    processes: 1,
                    pages_read: 0,
                    pages_failed: 0,
                    restore_us: 0,
                    total_us: 0,
                },
            ))
        };
        let log = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(log.reopen().unwrap()))
            .finish();
        let phases = Phases::default();
        phases.time("power_lock", || ());
        let error = "incus.operation_timeout: synthetic-secret";
        let failed = tracing::subscriber::with_default(subscriber, || {
            answer_wake(7, receipt(), Some(|| Err(error.to_owned())), &phases)
        });
        assert_eq!(failed.unwrap_err(), error);
        let logged = std::fs::read_to_string(log.path()).unwrap();
        for part in [
            "how=\"failed\"",
            "power_lock",
            "autostart",
            "\"state\":\"failed\"",
        ] {
            assert!(logged.contains(part), "{part}: {logged}");
        }
        assert!(!logged.contains("synthetic-secret"), "{logged}");

        let phases = Phases::default();
        let answer = answer_wake(7, receipt(), Some(|| Ok(())), &phases).unwrap();
        assert_eq!(answer["wake"], "resumed");
        assert_eq!(answer["restore"], "complete");
        assert_eq!(answer["automatic_sleep"], true);
        assert_eq!(answer["phases"]["autostart"]["state"], "done");
        let none = None::<fn() -> Result<(), String>>;
        let answer = answer_wake(7, receipt(), none, &Phases::default()).unwrap();
        assert_eq!(answer["phases"], json!({}));
    }

    /// A skipped sleep answers what it did before phases, and what its check and the owner refresh took.
    fn assert_skipped(mut answer: Value, reason: &str) {
        let phases = answer.as_object_mut().unwrap().remove("phases").unwrap();
        assert_eq!(answer, json!({"skipped": true, "reason": reason}));
        assert_eq!(phases["target"]["state"], "skipped");
        assert!(phases["owner"]["ms"].is_u64());
        assert!(phases.get("power_sleep").is_none());
    }

    #[test]
    fn automatic_sleep_skips_node_never_sleep_and_active_use_without_touching_incus() {
        let mut ctx = crate::executor::tests::ctx();
        ctx.hibernation.never_sleep = vec![106];
        let skipped = sleep(
            &ctx,
            &json!({
                "instance_id": 106,
                "automatic": true,
                "disable_autostart": true,
                "respect_recent_activity": false,
            }),
        )
        .unwrap();
        assert_skipped(skipped, "never_sleep");

        ctx.recent_use.record_use(200);
        let active = sleep(
            &ctx,
            &json!({
                "instance_id": 200,
                "automatic": true,
                "disable_autostart": true,
                "respect_recent_activity": true,
            }),
        )
        .unwrap();
        assert_skipped(active, "active_use");
    }

    #[test]
    fn stopped_defaults_needing_recovery_selects_only_stopped_autostart_false_not_sleeping() {
        use super::super::incus::ListedContainer;
        let container = |name: &str, status: &str, autostart: Option<&str>| ListedContainer {
            name: name.into(),
            status: status.into(),
            boot_autostart: autostart.map(str::to_owned),
        };
        let containers = vec![
            container("instance-10", "Stopped", Some("false")),
            container("instance-11", "Stopped", Some("false")),
            container("instance-12", "Running", Some("false")),
            container("instance-13", "Frozen", Some("false")),
            container("instance-14", "Stopped", None),
            container("instance-15", "Stopped", Some("true")),
            container("prepare-16", "Stopped", Some("false")),
            container("instance-017", "Stopped", Some("false")),
            container("instance-18", "Stopped", Some("false")),
        ];
        let sleeping =
            std::collections::BTreeMap::from([(11_u64, Dial::unix("/run/orbit/wake.sock"))]);
        // Instance 18 is in Agent's own never_sleep list: recovery skips it and never wakes it.
        let recover = stopped_defaults_needing_recovery(&containers, &sleeping, &[18]);
        assert_eq!(recover, vec![(10, "instance-10".to_owned())]);
    }
}
