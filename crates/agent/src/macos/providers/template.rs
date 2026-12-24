//! One-shot copy of the running agent in a disposable guest. Only the work
//! phase can fetch or write. Verification observes the next boot as-is.
//! The host passes the Hub's approved set in [`PROVIDER_CLIS`]; the guest
//! installs and verifies exactly those releases.

use std::{path::Path, process::ExitCode};

use orbit_agent::{conn_guest::host::HostStation, provider_cli};
use orbit_command::BoundedCommand;
use orbit_proto::provider_cli::ApprovedSet;

use super::{
    INSTALL, Job, LOGIN, Manager, Outcome, Pin, Target, UNAVAILABLE, host, launchd, releases,
};
use crate::cli::ProviderPhase;
use crate::macos::{host::effective_uid, vmpal::guest};

/// The environment variable carrying the approved set's JSON into the guest.
pub(crate) const PROVIDER_CLIS: &str = "ORBIT_PROVIDER_CLIS";

pub(crate) fn provider_guest(phase: ProviderPhase) -> ExitCode {
    match run(phase) {
        Ok(changed) => {
            println!("{}", if changed { "updated" } else { "verified" });
            ExitCode::SUCCESS
        }
        Err(_) => ExitCode::FAILURE,
    }
}

fn probe(program: &str, args: &[&str]) -> Outcome<String> {
    let mut command = BoundedCommand::new(program, std::time::Duration::from_secs(30));
    command.args(args).sensitive();
    let output = command.run().map_err(|_| UNAVAILABLE)?;
    if !output.success() {
        return Err(UNAVAILABLE);
    }
    Ok(output.stdout_lossy().trim().to_owned())
}

fn run(phase: ProviderPhase) -> Outcome<bool> {
    use orbit_agent::conn_guest::{self, host::HostSystem};
    let uid = effective_uid();
    let set = std::env::var(PROVIDER_CLIS)
        .ok()
        .and_then(|json| serde_json::from_str::<ApprovedSet>(&json).ok())
        .filter(|set| set.validate().is_ok())
        .ok_or(UNAVAILABLE)?;
    if uid == 0
        || Target::native() != Some(Target::DarwinArm64)
        || probe("/usr/sbin/sysctl", &["-n", "kern.hv_vmm_present"])? != "1"
    {
        return Err(UNAVAILABLE);
    }
    let account = host::account_by_uid(uid).map_err(|_| UNAVAILABLE)?;
    let root = account.home.join(".orbit-runtime");
    let label = guest::GUEST_CONN_LAUNCH_AGENT;
    let source = account
        .home
        .join(format!("Library/LaunchAgents/{label}.plist"));
    let binary = guest::provider_server(&account.home).ok_or(UNAVAILABLE)?;
    if binary != Path::new(guest::GUEST_CONN_LEGACY_BINARY) {
        let app = binary
            .ancestors()
            .nth(3)
            .and_then(Path::to_str)
            .ok_or(UNAVAILABLE)?;
        probe(
            "/usr/bin/codesign",
            &["--verify", "--deep", "--strict", app],
        )?;
    }
    // A guest LaunchAgent can use a wrapper to source model.env. Verify
    // the actual exec'd image and listener, not argv[0] from the plist.
    let state_dir = Path::new(guest::GUEST_CONN_STATE).join("userdata");
    let environment_id = host::LiveHost::default()
        .environment_id(&state_dir)
        .map_err(|_| UNAVAILABLE)?
        .ok_or(UNAVAILABLE)?;
    let job = Job::guest(
        HostStation {
            source,
            binary,
            account,
            state_dir,
            environment_id,
            port: conn_guest::PORT,
            listen_host: None,
        },
        label,
    )?;
    let manager = launchd::Launchd(Path::new("/bin/launchctl"));
    let listener = probe(
        "/usr/sbin/lsof",
        &[
            "-nP",
            "-t",
            &format!("-iTCP:{}", conn_guest::PORT),
            "-sTCP:LISTEN",
        ],
    )?;
    if listener != manager.process(&job)?.pid.to_string() {
        return Err(UNAVAILABLE);
    }
    maintain(
        &job,
        &manager,
        phase,
        &root,
        Target::DarwinArm64.pins(&set),
        releases::download,
    )
}

pub(super) fn maintain(
    job: &Job,
    manager: &dyn Manager,
    phase: ProviderPhase,
    root: &Path,
    pins: [Pin; 4],
    fetch: fn(&Pin, &Path) -> Outcome<()>,
) -> Outcome<bool> {
    use orbit_agent::conn_guest;
    use std::net::{Ipv4Addr, SocketAddrV4};
    let station = &job.station;
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, station.port);
    manager.enabled(job)?;
    let before = manager.process(job)?;
    if conn_guest::environment(at).map_err(|_| UNAVAILABLE)?.id != station.environment_id {
        return Err(UNAVAILABLE);
    }
    job.guest_starts_on_load()?;
    let plan = job.plan(root, &before)?;
    let login = root.join("conn-login");
    let login_ready = releases::executable(&login)
        && std::fs::read(&login).ok().as_deref() == Some(LOGIN.as_bytes());
    let mut changed = false;
    match phase {
        ProviderPhase::Install => {
            releases::prepare(root)?;
            for pin in &pins {
                releases::activate(root, pin, fetch, &mut changed)?;
            }
            if !login_ready {
                orbit_atomic_file::publish_file(&login, LOGIN.as_bytes(), 0o755)
                    .map_err(|_| INSTALL)?;
                changed = true;
            }
            plan.stage_guest(job)?;
            changed |= plan.changed();
        }
        ProviderPhase::Verify => {
            if !login_ready || plan.changed() || !plan.matches(&before) {
                return Err(UNAVAILABLE);
            }
            for pin in &pins {
                if !releases::ready(root, pin) {
                    return Err(INSTALL);
                }
                provider_cli::verify_active(root, pin).map_err(|_| INSTALL)?;
            }
            let drivers: Vec<_> = pins
                .iter()
                .map(|pin| (pin.cli.driver(), pin.version.clone()))
                .collect();
            conn_guest::with_provider_session(at, &|args| station.cli(args), |token| {
                conn_guest::verify_template_providers(at, token, &drivers)
            })
            .map_err(|_| UNAVAILABLE)?;
        }
    }
    if manager.process(job)? != before {
        return Err(UNAVAILABLE);
    }
    Ok(changed)
}
