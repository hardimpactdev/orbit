//! Native host maintenance serialized with agent Tool writes. A VM's
//! Station and DB Tools have separate owners and never enter this path.

mod launchd;
mod releases;
pub(super) mod template;

use std::{
    fs,
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    time::{Duration, Instant},
};

use orbit_agent::{
    conn_guest::{
        self,
        host::{self, HostSystem},
    },
    provider_cli::{self, Pin, Target},
};
use orbit_agent_tools::agent_install;
use orbit_atomic_file::Publish;
use orbit_proto::provider_cli::HostUse;

use launchd::{Job, Manager};

const BUSY: &str = "conn.host_station_busy";
const CHECK_FAILED: &str = "conn.host_station_check_failed";
const UNAVAILABLE: &str = "conn.host_station_unavailable";
const PENDING: &str = "conn.provider_refresh_pending";
const INSTALL: &str = orbit_proto::provider_cli::INSTALL_FAILED;
/// Where a Mac host's provider CLIs live.
const ROOT: &str = "/opt/orbit-runtime";
/// In the state folder while the host Conn Server still has to take up published CLIs.
const REFRESH_PENDING: &str = "provider-refresh.pending";
type Outcome<T> = Result<T, &'static str>;

// Conn reads the login shell's PATH at startup and on refresh. A login
// profile can prepend Vite+ even if launchd already has the right PATH.
const LOGIN: &str = r#"#!/bin/sh
SHELL=$ORBIT_CONN_SHELL
export SHELL
unset ORBIT_CONN_SHELL
if [ "$#" = 2 ] && [ "$1" = -ilc ]; then
    exec "$SHELL" -ilc "export PATH=\"${0%/*}/bin:\$PATH\"; $2"
fi
exec "$SHELL" "$@"
"#;

// Fleet updates Macs with tool.update. The new agent starts before the
// swap has recorded Installed. Use the existing periodic state trigger,
// independently of scans and network-change events, to reconcile drift
// after confirmation and retry busy hosts without a full Tool order. An
// agent that runs from Orbit.app is no agent Tool and has no version.
pub(super) fn on_state_tick(ctx: &std::sync::Arc<super::nats::MacContext>) {
    if ctx.awaiting_fixed_path {
        return;
    }
    let Ok(guard) = ctx.sync.mutation_lock().try_lock_owned() else {
        return;
    };
    let ctx = std::sync::Arc::clone(ctx);
    tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let state = Path::new(&ctx.state_dir);
        if let Err(problem) = converge_current(state, ctx.runtime_version.as_deref(), || {
            converge(ctx.primary_user.as_deref(), state)
        }) {
            tracing::warn!(problem, "host provider convergence pending");
        }
    });
}

fn converge_current(
    state: &Path,
    running: Option<&str>,
    reconcile: impl FnOnce() -> Outcome<()>,
) -> Outcome<()> {
    if settled(state, running)? {
        reconcile()?;
    }
    Ok(())
}

/// Whether no agent swap runs and `running` is the agent the last one left in place. After a rollback the previous
/// agent runs on and keeps taking orders. Without a record no swap ever ran, and an agent in Orbit.app (no `running`)
/// is not what a swap replaces.
fn settled(state: &Path, running: Option<&str>) -> Outcome<bool> {
    use orbit_proto::InstallOutcome::{Installed, RollbackFailed, RolledBack, Swapping};
    let path = agent_install::record_path(state);
    if !path.try_exists().map_err(|_| PENDING)? {
        return Ok(true);
    }
    let record = super::install_record(state).ok_or(PENDING)?;
    let left = match record.outcome {
        Swapping => return Ok(false),
        Installed => record.version,
        RolledBack | RollbackFailed => record.previous,
    };
    Ok(running.is_none_or(|running| running == left))
}

/// Activates the Hub's approved set the Mac holds. Without one the Mac keeps the CLIs it runs: it installs none and
/// changes neither the job nor its environment.
pub(super) fn converge(primary_user: Option<&str>, state: &Path) -> Outcome<()> {
    if Target::native() != Some(Target::DarwinArm64) {
        return Err("node.unsupported_platform");
    }
    let host = host::LiveHost {
        user: primary_user.map(str::to_owned),
    };
    let pins = provider_cli::approved_pins(state);
    reconcile(
        &host,
        &launchd::Launchd(Path::new("/bin/launchctl")),
        Path::new(ROOT),
        &state.join(REFRESH_PENDING),
        pins.as_ref().map_or(&[][..], |pins| &pins[..]),
        releases::download,
    )
}

/// What the Mac reports about its provider CLIs while it hosts Conn Server. Without one nothing keeps them current.
pub(super) fn report(
    primary_user: Option<&str>,
    state: &Path,
) -> Option<orbit_proto::provider_cli::Report> {
    if Target::native() != Some(Target::DarwinArm64) {
        return None;
    }
    let host = host::LiveHost {
        user: primary_user.map(str::to_owned),
    };
    report_from(
        &host,
        &launchd::Launchd(Path::new("/bin/launchctl")),
        Path::new(ROOT),
        &state.join(REFRESH_PENDING),
    )
}

/// The marker outlives every publish until the serving Conn Server has read the managed CLIs. The process itself shows
/// whether it resolves them, also when no set was ordered yet and nothing keeps the marker.
fn report_from(
    host: &dyn HostSystem,
    manager: &dyn Manager,
    root: &Path,
    pending: &Path,
) -> Option<orbit_proto::provider_cli::Report> {
    let state = pending.parent()?;
    (!host.descriptors().is_empty()).then(|| {
        let managed = || -> Outcome<bool> {
            let job = Job::discover(host)?.ok_or(UNAVAILABLE)?;
            let process = manager.process(&job)?;
            Ok(job.plan(root, &process)?.matches(&process))
        };
        let host = if matches!(pending.try_exists(), Ok(false)) && managed() == Ok(true) {
            HostUse::Managed
        } else {
            HostUse::Pending
        };
        provider_cli::report(state, root, Some(host))
    })
}

fn reconcile(
    host: &dyn HostSystem,
    manager: &dyn Manager,
    root: &Path,
    pending: &Path,
    pins: &[Pin],
    fetch: fn(&Pin, &Path) -> Outcome<()>,
) -> Outcome<()> {
    let Some(job) = Job::discover(host)? else {
        return Ok(());
    };
    let restart = pending.with_file_name("provider-launchd.restart");
    // This also finishes a restart that was interrupted.
    let before = job.current(manager, &restart)?;
    if pins.is_empty() {
        // No set was ordered: the server keeps the CLIs it runs, whatever an earlier agent published.
        return Ok(());
    }
    let plan = job.plan(root, &before)?;
    let login = root.join("conn-login");
    let install = pins.iter().any(|pin| !releases::ready(root, pin));
    let login_changed =
        fs::read(&login).ok().as_deref() != Some(LOGIN.as_bytes()) || !releases::executable(&login);
    let retry = pending.try_exists().map_err(|_| PENDING)?;
    // The install outcome stands on its own: a busy server or a failed refresh later must not hide it.
    let record = |failed: bool| {
        provider_cli::record_outcome(pending.parent().ok_or(PENDING)?, failed.then_some(INSTALL))
            .map_err(|_| PENDING)
    };
    if !install && !login_changed && !retry && !plan.changed() && plan.matches(&before) {
        return record(false);
    }
    if let Err(problem) = releases::prepare(root) {
        record(true)?;
        return Err(problem);
    }
    // Persist the obligation before the first publish, including a partial
    // install, an interrupted link pair, or a successful reload with no RPC.
    orbit_atomic_file::publish_file_if_changed(pending, b"pending\n", 0o600)
        .map_err(|_| PENDING)?;
    let mut changed = false;
    let mut failed = false;
    for pin in pins {
        if releases::activate(root, pin, fetch, &mut changed).is_err() {
            failed = true;
        }
    }
    record(failed)?;
    if failed && !changed && !retry {
        // Re-attempt the missing installs on the next converge, without
        // forcing adoption or a refresh for a change that never happened.
        fs::remove_file(pending).map_err(|_| PENDING)?;
        return Err(INSTALL);
    }
    if login_changed {
        Publish::new(0o755)
            .write(&login, LOGIN.as_bytes())
            .map_err(|_| INSTALL)?;
    }
    let station = &job.station;
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, station.port);
    let serving = || conn_guest::environment(at).is_ok_and(|env| env.id == station.environment_id);
    let cli = |args: &[&str]| station.cli(args);
    let current = manager.process(&job)?;
    if current != before || !serving() || Job::discover(host)?.as_ref() != Some(&job) {
        return Err(BUSY);
    }
    let process = if plan.changed() || !plan.matches(&current) {
        manager.enabled(&job)?;
        let started = current.started()?;
        let idle = conn_guest::with_provider_session(at, &cli, |token| {
            conn_guest::idle_for_adoption(at, token, started)
        });
        match idle {
            Ok(true) if manager.process(&job)? == current => {}
            Ok(_) => return Err(BUSY),
            Err(error) => {
                tracing::warn!(%error, "host Conn Server idle check failed");
                return Err(CHECK_FAILED);
            }
        }
        plan.adopt(manager, &job, &current, &restart)?;
        // bootstrap returns before launchd has necessarily exec'd the new
        // process or Station has bound its port. Never restart on timeout.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(next) = manager.process(&job)
                && next.pid != current.pid
                && plan.matches(&next)
                && serving()
            {
                fs::remove_file(&restart).map_err(|_| PENDING)?;
                break next;
            }
            if Instant::now() >= deadline {
                return Err(PENDING);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    } else {
        current
    };
    let drivers = provider_cli::active_drivers(root);
    conn_guest::with_provider_session(at, &cli, |token| {
        conn_guest::refresh_providers_if_needed(at, token, &drivers, true)
    })
    .map_err(|_| PENDING)?;
    if manager.process(&job)? != process {
        return Err(PENDING);
    }
    fs::remove_file(pending).map_err(|_| PENDING)?;
    if failed {
        return Err(INSTALL);
    }
    releases::prune(root, pins);
    Ok(())
}

#[cfg(test)]
mod tests;
