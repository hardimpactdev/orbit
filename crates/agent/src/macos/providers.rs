//! Native host maintenance in the serialized agent Tool converge. A VM's
//! Station and DB Tools have separate owners and never enter this path.

mod launchd;
mod releases;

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
    provider_cli::{Pin, Target},
};
use orbit_atomic_file::Publish;

use launchd::{Job, Manager};

const BUSY: &str = "conn.host_station_busy";
const UNAVAILABLE: &str = "conn.host_station_unavailable";
const PENDING: &str = "conn.provider_refresh_pending";
const INSTALL: &str = "conn.provider_install_failed";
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

pub(super) fn converge(primary_user: Option<&str>, state: &Path) -> Outcome<()> {
    if Target::native() != Some(Target::DarwinArm64) {
        return Err("node.unsupported_platform");
    }
    let host = host::LiveHost {
        user: primary_user.map(str::to_owned),
    };
    reconcile(
        &host,
        &launchd::Launchd,
        Path::new("/opt/orbit-runtime"),
        &state.join("provider-refresh.pending"),
        Target::DarwinArm64.pins(),
        releases::download,
    )
}

fn reconcile(
    host: &dyn HostSystem,
    manager: &dyn Manager,
    root: &Path,
    pending: &Path,
    pins: [Pin; 4],
    fetch: fn(Pin, &Path) -> Outcome<()>,
) -> Outcome<()> {
    let Some(job) = Job::discover(host)? else {
        return Ok(());
    };
    let before = manager.process(&job)?;
    let plan = job.plan(root, &before)?;
    let login = root.join("conn-login");
    let install = pins.iter().any(|pin| !releases::ready(root, *pin));
    let login_changed =
        fs::read(&login).ok().as_deref() != Some(LOGIN.as_bytes()) || !releases::executable(&login);
    let retry = pending.try_exists().map_err(|_| PENDING)?;
    if !install && !login_changed && !retry && !plan.changed() && plan.matches(&before) {
        return Ok(());
    }
    releases::prepare(root)?;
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
        let idle = conn_guest::with_provider_session(at, &cli, |token| {
            conn_guest::idle_for_adoption(at, token)
        });
        if idle != Ok(true) || manager.process(&job)? != current {
            return Err(BUSY);
        }
        plan.adopt(manager, &job, &current)?;
        // bootstrap returns before launchd has necessarily exec'd the new
        // process or Station has bound its port. Never restart on timeout.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Ok(next) = manager.process(&job)
                && next.pid != current.pid
                && plan.matches(&next)
                && serving()
            {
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
    let drivers: Vec<_> = pins
        .iter()
        .filter(|pin| releases::ready(root, **pin))
        .map(|pin| pin.cli.driver())
        .collect();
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
    releases::prune(root, &pins);
    Ok(())
}

#[cfg(test)]
mod tests;
