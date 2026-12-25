//! One-shot run of the host's agent app in a disposable guest. Only the work
//! phase can fetch or write. Verification observes the next boot as-is.
//! The host passes the Hub's approved set in [`PROVIDER_CLIS`]; the guest
//! installs and verifies exactly those releases.

use std::{path::Path, process::ExitCode};

use orbit_agent::{conn_guest::host::HostConnServer, provider_cli};
use orbit_command::BoundedCommand;
use orbit_proto::provider_cli::ApprovedSet;

use super::{Job, LOGIN, Manager, Outcome, Pin, Target, UNAVAILABLE, host, launchd, releases};
use crate::cli::{ProviderFailure, ProviderPhase};
use crate::macos::{host::effective_uid, vmpal::guest};

/// The environment variable carrying the approved set's JSON into the guest.
pub(crate) const PROVIDER_CLIS: &str = "ORBIT_PROVIDER_CLIS";

pub(crate) fn provider_guest(phase: ProviderPhase) -> ExitCode {
    match run(phase) {
        Ok(changed) => {
            println!("{}", if changed { "updated" } else { "verified" });
            ExitCode::SUCCESS
        }
        Err(failure) => ExitCode::from(failure.code()),
    }
}

type Step<T> = Result<T, ProviderFailure>;

fn probe(program: &str, args: &[&str]) -> Option<String> {
    let mut command = BoundedCommand::new(program, std::time::Duration::from_secs(30));
    command.args(args).sensitive();
    let output = command.run().ok()?;
    output
        .success()
        .then(|| output.stdout_lossy().trim().to_owned())
}

fn run(phase: ProviderPhase) -> Step<bool> {
    use ProviderFailure::{Approved, ConnServer, ConnSignature, Guest};
    use orbit_agent::conn_guest::{self, host::HostSystem};
    let uid = effective_uid();
    if uid == 0
        || Target::native() != Some(Target::DarwinArm64)
        || probe("/usr/sbin/sysctl", &["-n", "kern.hv_vmm_present"]).as_deref() != Some("1")
    {
        return Err(Guest);
    }
    let set = std::env::var(PROVIDER_CLIS)
        .ok()
        .and_then(|json| serde_json::from_str::<ApprovedSet>(&json).ok())
        .filter(|set| set.validate().is_ok())
        .ok_or(Approved)?;
    let account = host::account_by_uid(uid).map_err(|_| Guest)?;
    let root = account.home.join(".orbit-runtime");
    let label = guest::GUEST_CONN_LAUNCH_AGENT;
    let source = account
        .home
        .join(format!("Library/LaunchAgents/{label}.plist"));
    let binary = guest::provider_server(&account.home).ok_or(ConnServer)?;
    if binary != Path::new(guest::GUEST_CONN_LEGACY_BINARY) {
        let app = binary
            .ancestors()
            .nth(3)
            .and_then(Path::to_str)
            .ok_or(ConnSignature)?;
        probe(
            "/usr/bin/codesign",
            &["--verify", "--deep", "--strict", app],
        )
        .ok_or(ConnSignature)?;
    }
    // A guest LaunchAgent can use a wrapper to source model.env. Verify
    // the actual exec'd image and listener, not argv[0] from the plist.
    let state_dir = Path::new(guest::GUEST_CONN_STATE).join("userdata");
    let environment_id = host::LiveHost::default()
        .environment_id(&state_dir)
        .ok()
        .flatten()
        .ok_or(ConnServer)?;
    let job = Job::guest(
        HostConnServer {
            source,
            binary,
            account,
            state_dir,
            environment_id,
            port: conn_guest::PORT,
            listen_host: None,
        },
        label,
    )
    .map_err(|_| ConnServer)?;
    let manager = launchd::Launchd(Path::new("/bin/launchctl"));
    let listener = probe(
        "/usr/sbin/lsof",
        &[
            "-nP",
            "-t",
            &format!("-iTCP:{}", conn_guest::PORT),
            "-sTCP:LISTEN",
        ],
    )
    .ok_or(ConnServer)?;
    let process = manager.process(&job).map_err(|_| ConnServer)?;
    if listener != process.pid.to_string() {
        return Err(ConnServer);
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

/// Conn Server as the refresh found it: its process and its launchd definition for the runtime `root`.
fn station(
    job: &Job,
    manager: &dyn Manager,
    root: &Path,
    at: std::net::SocketAddrV4,
) -> Outcome<(launchd::Process, launchd::Plan)> {
    manager.enabled(job)?;
    let process = manager.process(job)?;
    let environment = orbit_agent::conn_guest::environment(at).map_err(|_| UNAVAILABLE)?;
    if environment.id != job.station.environment_id {
        return Err(UNAVAILABLE);
    }
    job.guest_starts_on_load()?;
    let plan = job.plan(root, &process)?;
    Ok((process, plan))
}

fn install(
    root: &Path,
    pins: &[Pin; 4],
    fetch: fn(&Pin, &Path) -> Outcome<()>,
    changed: &mut bool,
) -> Outcome<()> {
    releases::prepare(root)?;
    for pin in pins {
        releases::activate(root, pin, fetch, changed)?;
    }
    Ok(())
}

pub(super) fn maintain(
    job: &Job,
    manager: &dyn Manager,
    phase: ProviderPhase,
    root: &Path,
    pins: [Pin; 4],
    fetch: fn(&Pin, &Path) -> Outcome<()>,
) -> Step<bool> {
    use ProviderFailure::{ConnServer, Install, Providers, Restarted, Startup, Version};
    use orbit_agent::conn_guest;
    use std::net::{Ipv4Addr, SocketAddrV4};
    let at = SocketAddrV4::new(Ipv4Addr::LOCALHOST, job.station.port);
    let (before, plan) = station(job, manager, root, at).map_err(|_| ConnServer)?;
    let login = root.join("conn-login");
    let login_ready = releases::executable(&login)
        && std::fs::read(&login).ok().as_deref() == Some(LOGIN.as_bytes());
    let mut changed = false;
    match phase {
        ProviderPhase::Install => {
            install(root, &pins, fetch, &mut changed).map_err(|_| Install)?;
            if !login_ready {
                orbit_atomic_file::publish_file(&login, LOGIN.as_bytes(), 0o755)
                    .map_err(|_| Startup)?;
                changed = true;
            }
            plan.stage_guest(job).map_err(|_| Startup)?;
            changed |= plan.changed();
        }
        ProviderPhase::Verify => {
            if !login_ready || plan.changed() || !plan.matches(&before) {
                return Err(Startup);
            }
            for pin in &pins {
                if !releases::ready(root, pin) || provider_cli::verify_active(root, pin).is_err() {
                    return Err(Version);
                }
            }
            let drivers: Vec<_> = pins
                .iter()
                .map(|pin| (pin.cli.driver(), pin.version.clone()))
                .collect();
            conn_guest::with_provider_session(at, &|args| job.station.cli(args), |token| {
                conn_guest::verify_template_providers(at, token, &drivers)
            })
            .map_err(|_| Providers)?;
        }
    }
    if !manager.process(job).is_ok_and(|process| process == before) {
        return Err(Restarted);
    }
    Ok(changed)
}
