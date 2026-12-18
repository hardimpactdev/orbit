//! The `dns` role: the fleet's private DNS as its own service, `<prefix>-dns.service` running the standalone
//! `orbit-dns` build the Gateway pins, on the node that holds `vpn`.
//!
//! Until this role took it, the agent served port 53 itself (`orbit_agent_vpn::dns`). The move is one state machine,
//! [`handover`], run when `node.converge` applies the role with an `orbit-dns` pin:
//!
//! 1. Stage: download the pinned build through the Gateway's grant, check its SHA-256 and that it runs, then flip
//!    `/opt/<prefix>/dns/current` to it and write the unit. A failure here changes nothing that serves.
//! 2. Stop the in-process listener with [`Dns::stop_for_handover`], which releases the sockets and keeps
//!    `<state>/vpn/dns.json`: the service answers from that file, and `vpn.converge` keeps writing it.
//! 3. Start the service and prove it owns port 53 and answers the zone over UDP and TCP.
//! 4. On any failure in 2 or 3, stop and disable the service, restore the previous build link and serve in-process
//!    again ([`Dns::resume_after_handover`]); the role fails with the cause.
//!
//! Without a pin (the Gateway holds no verified build yet) or before the first zone, the role changes nothing and the
//! agent keeps serving; the unit's drift keeps the role out of sync, so the next converge tries again.
//!
//! At startup the agent leaves port 53 alone when the service is active and owns it ([`start_in_process`]); in every
//! other case it serves in-process as before, so an upgrade in any order never leaves the hub without DNS.

use std::{
    collections::BTreeSet,
    fs,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use orbit_agent_vpn::dns::{Dns, PORT, Published};
use orbit_proto::{ActionError, dns_binary::DnsBinaryPin};
use serde_json::{Value, json};

use super::{Owned, Settings, Step, check, render};

const UNIT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/systemd/orbit-dns.service"
));

/// How long a started service has to own port 53 and answer.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long the agent waits at startup for an enabled service to own port 53.
const STARTUP_WAIT: Duration = Duration::from_secs(5);
/// The largest `orbit-dns` build accepted.
const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;

/// `<prefix>-dns.service`.
pub fn unit_name(prefix: &str) -> String {
    format!("{prefix}-dns.service")
}

pub fn unit(s: &Settings) -> String {
    unit_name(&s.prefix)
}

/// The folder holding one folder per staged build: `/opt/<prefix>/dns`.
pub fn versions(s: &Settings) -> String {
    format!("{}/dns", s.opt())
}

/// The link to the build the unit runs.
pub fn current(s: &Settings) -> String {
    format!("{}/current", versions(s))
}

/// The binary the unit runs, through [`current`].
pub fn binary(s: &Settings) -> String {
    format!("{}/{}", current(s), orbit_proto::dns_binary::BINARY)
}

/// The zone file the service answers from: the agent's own `vpn/dns.json`.
pub fn zone(s: &Settings) -> String {
    format!("{}/vpn/dns.json", s.state)
}

pub fn render_unit(s: &Settings) -> String {
    render(
        UNIT,
        &[
            ("prefix", &s.prefix),
            ("binary", &binary(s)),
            ("zone", &zone(s)),
        ],
    )
}

/// The role's plan. The handover carries it out ([`apply`]), never the step runner: the service may start only once
/// the in-process listener let go of the port. The steps give the role its digest and drift: the unit file and the
/// running service.
pub fn install(s: &Settings) -> Vec<Step> {
    vec![
        Step::File {
            owned: Owned::root(check::unit_file(&unit(s)), 0o644),
            content: render_unit(s),
            check: None,
        },
        Step::Service {
            unit: unit(s),
            restart_when: vec![current(s)],
            reload_when: Vec::new(),
        },
    ]
}

/// Removes the service and its builds (node removal; the Gateway never removes `dns` alone).
pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::Remove { path: versions(s) },
    ]
}

/// What a handover did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// No `orbit-dns` pin: the agent keeps serving.
    NoPin,
    /// The build is staged, and no zone is saved yet: the agent keeps serving once one comes.
    NoZone,
    /// The service already owned port 53 and answered.
    Serving,
    /// Port 53 moved to the service, or the service moved to a new build.
    HandedOver,
}

impl Outcome {
    fn name(self) -> &'static str {
        match self {
            Self::NoPin => "no_pin",
            Self::NoZone => "no_zone",
            Self::Serving => "serving",
            Self::HandedOver => "handed_over",
        }
    }

    /// Why port 53 stays with the agent, when it does.
    fn problem(self) -> Option<&'static str> {
        match self {
            Self::NoPin => Some(
                "dns.pin_missing: the Gateway sent no verified orbit-dns build; the agent keeps serving private DNS",
            ),
            Self::NoZone => Some(
                "dns.zone_missing: no private DNS zone is saved yet; the agent serves it once vpn.converge sends one",
            ),
            Self::Serving | Self::HandedOver => None,
        }
    }
}

/// `<prefix>-dns.service` on the host.
pub trait Service {
    /// Downloads, checks and links the pinned build and writes the unit; answers whether anything changed. Nothing that
    /// serves changes before this succeeds.
    fn stage(&mut self, pin: &DnsBinaryPin) -> Result<bool, String>;
    /// Enables the unit and (re)starts it.
    fn start(&mut self) -> Result<(), String>;
    /// Stops and disables the unit and puts back the build link [`Service::stage`] replaced.
    fn stop(&mut self) -> Result<(), String>;
    /// Whether the unit is active and its process holds port 53 over UDP and TCP.
    fn serving(&mut self) -> bool;
    /// Waits until the unit owns port 53 and answers `published` over UDP and TCP.
    fn verify(&mut self, published: &Published) -> Result<(), String>;
}

/// The agent's own listener ([`Dns`]).
pub trait InProcess {
    fn handed_over(&self) -> bool;
    fn saved(&self) -> Result<Option<Published>, String>;
    fn stop_for_handover(&self) -> Result<(), String>;
    fn resume(&self) -> Result<(), String>;
}

impl InProcess for Dns {
    fn handed_over(&self) -> bool {
        self.is_handed_over()
    }

    fn saved(&self) -> Result<Option<Published>, String> {
        self.saved_zone()
    }

    fn stop_for_handover(&self) -> Result<(), String> {
        Dns::stop_for_handover(self)
    }

    fn resume(&self) -> Result<(), String> {
        self.resume_after_handover()
    }
}

/// Moves port 53 from the agent to the service, or rolls back so the agent serves it again.
///
/// # Errors
///
/// `dns.pin_invalid`, `dns.stage_failed` and `dns.zone_invalid` change nothing that serves. `dns.handover_failed`
/// follows a rollback and says whether the agent serves again.
pub fn handover(
    service: &mut impl Service,
    dns: &impl InProcess,
    pin: Option<&DnsBinaryPin>,
) -> Result<Outcome, String> {
    let Some(pin) = pin else {
        if !dns.handed_over() {
            return Ok(Outcome::NoPin);
        }
        if service.serving() {
            return Ok(Outcome::Serving);
        }
        // Handed over to a service that no longer serves: the agent takes the port back until the next pin.
        dns.resume().map_err(|e| {
            format!("dns.resume_failed: orbit-dns does not serve and the agent could not: {e}")
        })?;
        return Ok(Outcome::NoPin);
    };
    pin.validate()
        .map_err(|e| format!("dns.pin_invalid: {e}"))?;
    let staged = service
        .stage(pin)
        .map_err(|e| format!("dns.stage_failed: {e}"))?;
    let Some(published) = dns.saved().map_err(|e| format!("dns.zone_invalid: {e}"))? else {
        return Ok(if dns.handed_over() && service.serving() {
            Outcome::Serving
        } else {
            Outcome::NoZone
        });
    };
    if !staged && dns.handed_over() && service.serving() {
        return match service.verify(&published) {
            Ok(()) => Ok(Outcome::Serving),
            Err(cause) => Err(rollback(service, dns, &cause)),
        };
    }
    if let Err(cause) = dns.stop_for_handover() {
        return Err(rollback(service, dns, &cause));
    }
    if let Err(cause) = service.start().and_then(|()| service.verify(&published)) {
        return Err(rollback(service, dns, &cause));
    }
    Ok(Outcome::HandedOver)
}

/// Stops the service and serves in-process again; the message names the cause and what came back.
fn rollback(service: &mut impl Service, dns: &impl InProcess, cause: &str) -> String {
    let stopped = service.stop();
    let resumed = dns.resume();
    let mut message = format!("dns.handover_failed: {cause}");
    if let Err(err) = stopped {
        message.push_str(&format!("; stopping orbit-dns failed: {err}"));
    }
    match resumed {
        Ok(()) => message.push_str("; the agent serves private DNS again"),
        Err(err) => message.push_str(&format!(
            "; the agent could not serve private DNS again: {err}"
        )),
    }
    tracing::error!(error = %message, "private DNS handover rolled back");
    message
}

/// `node.converge` for `dns`: the handover with the real service, then the role's mark.
///
/// # Errors
///
/// The handover's error, or the mark could not be written.
pub fn apply(
    s: &Settings,
    dns: &Dns,
    pin: Option<&DnsBinaryPin>,
    steps: &[Step],
) -> Result<(Vec<Value>, Vec<String>), ActionError> {
    let outcome = handover(&mut SystemService::new(s), dns, pin).map_err(ActionError::from)?;
    crate::executor::role::record_applied(s, "dns", &check::plan_digest(steps))
        .map_err(ActionError::from)?;
    let report = vec![json!({
        "step": format!("{} handover", unit(s)),
        "changed": outcome == Outcome::HandedOver,
        "outcome": outcome.name(),
    })];
    Ok((
        report,
        outcome.problem().map(str::to_owned).into_iter().collect(),
    ))
}

/// The agent's listener at startup: it leaves port 53 alone when `owned_by_service` says `<prefix>-dns.service` holds
/// it, and serves the saved zone otherwise.
pub fn start_in_process(
    runtime: tokio::runtime::Handle,
    state: &str,
    port: u16,
    owned_by_service: impl FnOnce() -> bool,
) -> Dns {
    let handed_over = owned_by_service();
    if handed_over {
        tracing::info!("private DNS: orbit-dns.service owns port 53, the agent does not listen");
    }
    Dns::start_with(runtime, state, port, handed_over)
}

/// Whether `<prefix>-dns.service` is active and owns port 53. An enabled unit gets a few seconds at boot, which starts
/// it beside the agent; a node without the unit answers at once.
pub fn service_owns_port(prefix: &str) -> bool {
    let unit = unit_name(prefix);
    if systemctl(&["is-enabled", "--quiet", &unit]).is_err() {
        return false;
    }
    let deadline = Instant::now() + STARTUP_WAIT;
    loop {
        if unit_owns_port(&unit, PORT) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// The real service: systemd, the Gateway's download grant and `/proc`.
pub struct SystemService {
    unit: String,
    unit_file: String,
    unit_content: String,
    versions: PathBuf,
    current: PathBuf,
    /// Where [`Self::current`] pointed before [`Service::stage`] moved it, for [`Service::stop`].
    previous: Option<Option<PathBuf>>,
}

impl SystemService {
    pub fn new(s: &Settings) -> Self {
        Self {
            unit: unit(s),
            unit_file: check::unit_file(&unit(s)),
            unit_content: render_unit(s),
            versions: PathBuf::from(versions(s)),
            current: PathBuf::from(current(s)),
            previous: None,
        }
    }
}

impl Service for SystemService {
    fn stage(&mut self, pin: &DnsBinaryPin) -> Result<bool, String> {
        let folder = self.versions.join(&pin.commit);
        let binary = folder.join(orbit_proto::dns_binary::BINARY);
        let mut changed = stage_binary(pin, &self.versions, &binary)?;
        let version = super::runner::command(&[&binary.to_string_lossy(), "--version"])
            .map_err(|e| format!("orbit-dns --version: {e}"))?;
        if !version
            .trim_start()
            .starts_with(orbit_proto::dns_binary::BINARY)
        {
            return Err(format!("orbit-dns --version answered {:?}", version.trim()));
        }
        let target = PathBuf::from(&pin.commit);
        let linked = fs::read_link(&self.current).ok();
        if linked.as_deref() != Some(target.as_path()) {
            relink(&self.current, &target)?;
            self.previous = Some(linked);
            changed = true;
        }
        if fs::read(&self.unit_file).ok().as_deref() != Some(self.unit_content.as_bytes()) {
            let mode = orbit_host::FileMode {
                owner: None,
                mode: 0o644,
            };
            orbit_host::file_publish(
                Path::new(&self.unit_file),
                self.unit_content.as_bytes(),
                mode,
            )
            .map_err(|e| format!("write {}: {e}", self.unit_file))?;
            systemctl(&["daemon-reload"])?;
            changed = true;
        }
        Ok(changed)
    }

    fn start(&mut self) -> Result<(), String> {
        systemctl(&["enable", "--", &self.unit])?;
        systemctl(&["restart", "--", &self.unit])
    }

    fn stop(&mut self) -> Result<(), String> {
        let stopped = systemctl(&["disable", "--now", "--", &self.unit]);
        if let Some(previous) = self.previous.take() {
            let restored = match previous {
                Some(target) => relink(&self.current, &target),
                None => match fs::remove_file(&self.current) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(format!("remove {}: {e}", self.current.display())),
                },
            };
            restored?;
        }
        stopped
    }

    fn serving(&mut self) -> bool {
        systemctl(&["is-active", "--quiet", "--", &self.unit]).is_ok()
            && unit_owns_port(&self.unit, PORT)
    }

    fn verify(&mut self, published: &Published) -> Result<(), String> {
        let address = SocketAddr::new(published.listen, PORT);
        let deadline = Instant::now() + VERIFY_TIMEOUT;
        loop {
            let attempt = if unit_owns_port(&self.unit, PORT) {
                orbit_agent_vpn::dns::probe(address, &published.zone, Duration::from_secs(2))
            } else {
                Err(format!("{} does not own port {PORT}", self.unit))
            };
            match attempt {
                Ok(()) => return Ok(()),
                Err(err) if Instant::now() >= deadline => return Err(err),
                Err(_) => std::thread::sleep(Duration::from_millis(250)),
            }
        }
    }
}

/// Downloads the pinned build to `binary` unless it is there with the pinned digest; answers whether it downloaded.
/// Errors never carry the grant URL.
fn stage_binary(pin: &DnsBinaryPin, versions: &Path, binary: &Path) -> Result<bool, String> {
    use orbit_agent_tools::agent_install::runtime::sha256_file;
    use orbit_host::download::{Download, Transport};
    use std::os::unix::fs::PermissionsExt;

    if sha256_file(binary).is_ok_and(|found| found == pin.sha256) {
        return Ok(false);
    }
    fs::create_dir_all(versions).map_err(|e| format!("create {}: {e}", versions.display()))?;
    let part = versions.join(format!(".download-{}", uuid::Uuid::new_v4()));
    let result = (|| {
        orbit_host::download::fetch(
            &Download {
                url: &pin.url,
                timeout: Duration::from_secs(300),
                max_bytes: MAX_BINARY_BYTES,
                transport: Transport::Https,
            },
            &part,
        )
        .map_err(|e| {
            format!(
                "download orbit-dns: {}",
                orbit_redact::redact_credentials(&e)
            )
        })?;
        let found = sha256_file(&part).map_err(|e| format!("read orbit-dns: {e}"))?;
        if found != pin.sha256 {
            return Err("downloaded orbit-dns checksum mismatch".to_owned());
        }
        fs::set_permissions(&part, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("set orbit-dns mode: {e}"))?;
        let folder = binary.parent().ok_or("orbit-dns binary has no folder")?;
        fs::create_dir_all(folder).map_err(|e| format!("create {}: {e}", folder.display()))?;
        fs::rename(&part, binary).map_err(|e| format!("publish orbit-dns: {e}"))?;
        Ok(true)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

/// Points `link` at `target` through a new link and a rename, so it never goes missing.
fn relink(link: &Path, target: &Path) -> Result<(), String> {
    let folder = link.parent().ok_or("link has no folder")?;
    let next = folder.join(format!(".current-{}", uuid::Uuid::new_v4()));
    std::os::unix::fs::symlink(target, &next)
        .and_then(|()| fs::rename(&next, link))
        .map_err(|e| {
            let _ = fs::remove_file(&next);
            format!("link {}: {e}", link.display())
        })
}

fn systemctl(args: &[&str]) -> Result<(), String> {
    let mut argv = vec!["systemctl"];
    argv.extend_from_slice(args);
    super::runner::command(&argv).map(drop)
}

/// Whether the main process of `unit` holds a TCP listener and a UDP socket on `port`.
fn unit_owns_port(unit: &str, port: u16) -> bool {
    let Ok(pid) =
        super::runner::command(&["systemctl", "show", "-p", "MainPID", "--value", "--", unit])
    else {
        return false;
    };
    let Ok(pid) = pid.trim().parse::<u32>() else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    let sockets = socket_inodes(Path::new(&format!("/proc/{pid}/fd")));
    let table =
        |name: &str| fs::read_to_string(format!("/proc/{pid}/net/{name}")).unwrap_or_default();
    owns_port(
        &sockets,
        &[table("tcp"), table("tcp6")],
        &[table("udp"), table("udp6")],
        port,
    )
}

/// The inodes of the sockets in a process's `fd` folder (`socket:[<inode>]` links).
fn socket_inodes(fds: &Path) -> BTreeSet<u64> {
    let Ok(entries) = fs::read_dir(fds) else {
        return BTreeSet::new();
    };
    entries
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .filter_map(|target| {
            target
                .to_str()?
                .strip_prefix("socket:[")?
                .strip_suffix(']')?
                .parse()
                .ok()
        })
        .collect()
}

/// Whether `sockets` holds a TCP listener on `port` in `tcp` tables and a UDP socket on it in `udp` tables, read in
/// `/proc/net/{tcp,tcp6,udp,udp6}` form.
fn owns_port(sockets: &BTreeSet<u64>, tcp: &[String], udp: &[String], port: u16) -> bool {
    let held = |tables: &[String], listen_only: bool| {
        tables
            .iter()
            .flat_map(|table| table.lines().skip(1))
            .filter_map(|line| {
                let fields: Vec<&str> = line.split_whitespace().collect();
                let local_port = fields.get(1)?.rsplit_once(':')?.1;
                let local_port = u16::from_str_radix(local_port, 16).ok()?;
                let state = *fields.get(3)?;
                let inode: u64 = fields.get(9)?.parse().ok()?;
                (local_port == port && (!listen_only || state == "0A")).then_some(inode)
            })
            .any(|inode| sockets.contains(&inode))
    };
    held(tcp, true) && held(udp, false)
}

#[cfg(test)]
#[path = "dns_tests.rs"]
mod tests;
