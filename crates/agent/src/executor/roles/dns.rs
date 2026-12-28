//! The `dns` role: the fleet's private DNS as its own service, `<prefix>-dns.service` running the standalone
//! `orbit-dns` build the Hub pins, on the node that holds `dns`, with or without `vpn`. The Orbit Agent never serves
//! DNS and never binds port 53: it stages the build, publishes the zone file the service answers from, and verifies the
//! service's answers.
//!
//! The role has four parts, each serialized by the role lock:
//!
//! - **Install** ([`apply`], from `node.converge` or `role.add` with an `orbit-dns` pin): [`activate`] downloads the
//!   pinned build through the Hub's grant, checks its SHA-256 and that it runs, flips `/opt/<prefix>/dns/current`
//!   to it and writes the unit, then (re)starts the service when a zone is saved and proves it owns port 53 and answers
//!   the zone over UDP and TCP. A failed start or verification puts the previous build back ([`Service::revert`]);
//!   the Orbit Agent never takes the port.
//! - **Publish** ([`converge`], the `dns.converge` order): saves the zone in `<state>/vpn/dns.json` for the WireGuard
//!   address and the optional LAN address, then verifies over UDP and TCP on every address that the service answers
//!   the newly published zone ([`publish`]). On a cold install (the build staged, no zone yet) the first zone starts
//!   the service. A zone that does not verify is replaced by the previous one again.
//! - **Verify**: the answers, never only a running unit; a stale answer of the previous zone fails.
//! - **Retire** ([`retire`], `role.remove dns`): stops and disables the service, checks its process is gone, and only
//!   then deletes `vpn/dns.json` and the builds. `orbit-dns` keeps serving its last zone when only the file goes, so
//!   the order matters; every step is idempotent, so a crash between any two is finished by the next removal.
//!
//! Without a pin (the Hub holds no verified build yet) or before the first zone, the install starts nothing; the
//! role is recorded installed but never applied (an empty mark), so it stays out of sync and the next converge tries
//! again. Neither outcome counts as verified.

use std::{
    collections::BTreeSet,
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use orbit_agent_vpn::dns::{PORT, Published, ZoneFile};
use orbit_proto::{ActionError, dns_binary::DnsBinaryPin};
use orbit_vpn_zone::Zone;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Owned, Settings, Step, check, render};

const UNIT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/systemd/orbit-dns.service"
));

/// How long a started service has to own port 53 and answer, and a reloading one to answer a new zone.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a stopped service has to let its process exit.
const EXIT_TIMEOUT: Duration = if cfg!(test) {
    Duration::from_millis(300)
} else {
    Duration::from_secs(10)
};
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

/// The role's plan. [`activate`] carries it out ([`apply`]), never the step runner: the service starts only once a
/// zone is saved, and only behind a verification. The steps give the role its digest and drift: the unit file and the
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

/// The LAN address the published zone serves on, when it names a private IPv4 one: the firewall opens port 53 there
/// for that address's subnet only.
pub fn published_lan(s: &Settings) -> Option<Ipv4Addr> {
    let bytes = fs::read(zone(s)).ok()?;
    match serde_json::from_slice::<Published>(&bytes).ok()?.lan? {
        IpAddr::V4(lan) if lan.is_private() => Some(lan),
        _ => None,
    }
}

/// Removes the unit file and the builds: the last step of [`retire`], after the service stopped and the zone went.
pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::Remove { path: versions(s) },
    ]
}

/// What an install did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// No `orbit-dns` pin, and no service serving: nothing serves private DNS on this node yet.
    NoPin,
    /// The build is staged, and no zone is saved yet: the first `dns.converge` starts the service.
    NoZone,
    /// The service owns port 53 and answers the saved zone.
    Serving,
}

impl Outcome {
    /// The name the Hub reads. `serving` is the one success; an older Hub also accepts `handed_over`, which this
    /// Orbit Agent no longer answers.
    fn name(self) -> &'static str {
        match self {
            Self::NoPin => "no_pin",
            Self::NoZone => "no_zone",
            Self::Serving => "serving",
        }
    }

    /// Why the service does not serve yet, when it does not.
    fn problem(self) -> Option<&'static str> {
        match self {
            Self::NoPin => Some(
                "dns.pin_missing: the Hub sent no verified orbit-dns build; orbit-dns.service is not installed",
            ),
            Self::NoZone => Some(
                "dns.zone_missing: no private DNS zone is saved yet; orbit-dns.service starts with the first dns.converge",
            ),
            Self::Serving => None,
        }
    }
}

/// `<prefix>-dns.service` on the host.
pub trait Service {
    /// Downloads, checks and links the pinned build and writes the unit; answers whether anything changed. Nothing that
    /// serves changes before this succeeds.
    fn stage(&mut self, pin: &DnsBinaryPin) -> Result<bool, String>;
    /// Whether a build is staged: the unit file is written and the linked build is there.
    fn staged(&mut self) -> bool;
    /// Enables the unit and (re)starts it.
    fn start(&mut self) -> Result<(), String>;
    /// Undoes a failed start: puts back the build link [`Service::stage`] replaced and restarts that build, or, with no
    /// previous build, stops and disables the unit. Answers whether a previous build runs again.
    fn revert(&mut self) -> Result<bool, String>;
    /// Whether the unit is active and its process holds port 53 over UDP and TCP.
    fn serving(&mut self) -> bool;
    /// Waits until the unit owns port 53 and answers `published` over UDP and TCP on every address of it. With
    /// `previous`, the names whose answer changed are asked first, so a stale answer never verifies.
    fn verify(&mut self, published: &Published, previous: Option<&Zone>) -> Result<(), String>;
    /// Stops and disables the unit for good (retirement); the build link stays as it is.
    fn retire(&mut self) -> Result<(), String>;
    /// Whether the unit's process is gone: inactive, with no main process.
    fn exited(&mut self) -> bool;
}

/// Installs the pinned build and, once a zone is saved, (re)starts the service and verifies it. Answers the outcome
/// and whether the service was (re)started.
///
/// # Errors
///
/// `dns.pin_invalid`, `dns.stage_failed` and `dns.zone_invalid` change nothing that serves. `dns.service_failed`
/// follows a [`Service::revert`] and says what runs now; the Orbit Agent never binds port 53 instead.
pub fn activate(
    service: &mut impl Service,
    file: &ZoneFile,
    pin: Option<&DnsBinaryPin>,
) -> Result<(Outcome, bool), String> {
    let Some(pin) = pin else {
        return Ok((
            if service.serving() {
                Outcome::Serving
            } else {
                Outcome::NoPin
            },
            false,
        ));
    };
    pin.validate()
        .map_err(|e| format!("dns.pin_invalid: {e}"))?;
    let staged = service
        .stage(pin)
        .map_err(|e| format!("dns.stage_failed: {e}"))?;
    let Some(published) = file.saved().map_err(|e| format!("dns.zone_invalid: {e}"))? else {
        return Ok((
            if service.serving() {
                Outcome::Serving
            } else {
                Outcome::NoZone
            },
            false,
        ));
    };
    if !staged && service.serving() {
        return service
            .verify(&published, None)
            .map(|()| (Outcome::Serving, false))
            .map_err(|cause| format!("dns.verify_failed: {cause}"));
    }
    if let Err(cause) = service
        .start()
        .and_then(|()| service.verify(&published, None))
    {
        return Err(revert(service, &format!("dns.service_failed: {cause}")));
    }
    Ok((Outcome::Serving, true))
}

/// Reverts a failed start; the message names the cause and what runs now.
fn revert(service: &mut impl Service, cause: &str) -> String {
    let mut message = cause.to_owned();
    match service.revert() {
        Ok(true) => message.push_str("; the previous orbit-dns build runs again"),
        Ok(false) => message.push_str("; orbit-dns.service is stopped"),
        Err(err) => message.push_str(&format!("; reverting orbit-dns failed: {err}")),
    }
    message.push_str("; the Orbit Agent never serves port 53");
    tracing::error!(error = %message, "orbit-dns start reverted");
    message
}

/// `node.converge` for `dns`: [`activate`] with the real service, then the role's mark.
///
/// # Errors
///
/// The install's error, or the mark could not be written.
pub fn apply(
    s: &Settings,
    pin: Option<&DnsBinaryPin>,
    steps: &[Step],
) -> Result<(Vec<Value>, Vec<String>), ActionError> {
    let (outcome, started) = activate(&mut SystemService::new(s), &ZoneFile::new(&s.state), pin)
        .map_err(ActionError::from)?;
    // Deferred (no pin, no zone) is installed but never verified: an empty mark keeps the role out of sync.
    let digest = if outcome.problem().is_some() {
        String::new()
    } else {
        check::plan_digest(steps)
    };
    crate::executor::role::record_applied(s, "dns", &digest).map_err(ActionError::from)?;
    let report = vec![json!({
        "step": format!("{} install", unit(s)),
        "changed": started,
        "outcome": outcome.name(),
    })];
    Ok((
        report,
        outcome.problem().map(str::to_owned).into_iter().collect(),
    ))
}

/// `dns.converge`: params [`Published`] `{"listen", "lan"?, "zone"}`. On the `dns` role holder, under the role lock:
/// publishes and verifies the zone ([`publish`]), then lets the firewall follow the LAN address.
///
/// # Errors
///
/// `dns.input_invalid`, `vpn.dns_zone_invalid` and `dns.role_missing` change nothing; `dns.service_missing` keeps the
/// zone saved for the service; `dns.verify_failed` follows a restore of the previous zone.
pub fn converge(ctx: &crate::executor::Context, params: &Value) -> Result<Value, String> {
    let published =
        Published::deserialize(params).map_err(|e| format!("dns.input_invalid: {e}"))?;
    published.zone.validate()?;
    let _lock = crate::executor::role::lock(&ctx.roles)?;
    let s = ctx.roles.effective();
    if !Path::new(&format!("{}/dns", s.role_marks())).exists() {
        return Err("dns.role_missing: add the dns role first".into());
    }
    let out = publish(
        &mut SystemService::new(&s),
        &ZoneFile::new(&s.state),
        published,
    )?;
    crate::executor::firewall::sync(&ctx.roles, &crate::executor::firewall::Sent::Nothing)?;
    Ok(out)
}

/// Saves `published` and proves `<prefix>-dns.service` answers it on every address. A staged service that does not run
/// yet (the cold install's first zone, or a service that stopped) is started first. When the answers do not verify,
/// the previous zone is saved again, a service started here is reverted, and the error says so.
///
/// # Errors
///
/// `dns.service_missing` when no build is staged (the zone stays saved for the service the next pinned install
/// starts), a save error, or `dns.verify_failed`.
pub fn publish(
    service: &mut impl Service,
    file: &ZoneFile,
    published: Published,
) -> Result<Value, String> {
    let previous = file.saved().ok().flatten();
    let mut out = file.apply(published.clone())?;
    let cold = !service.serving();
    if cold && !service.staged() {
        return Err(
            "dns.service_missing: no orbit-dns build is staged (the dns role needs a verified orbit-dns pin); the \
             zone is saved for orbit-dns.service and the Orbit Agent never serves it"
                .into(),
        );
    }
    let served = if cold { service.start() } else { Ok(()) }
        .and_then(|()| service.verify(&published, previous.as_ref().map(|p| &p.zone)));
    if let Err(cause) = served {
        let restored = file.restore(previous);
        let mut message = format!("dns.verify_failed: {cause}");
        match restored {
            Ok(()) => message.push_str("; the previous zone is saved again"),
            Err(err) => {
                message.push_str(&format!("; the previous zone could not be restored: {err}"))
            }
        }
        if cold {
            message = revert(service, &message);
        }
        tracing::error!(error = %message, "private DNS publication rolled back");
        return Err(message);
    }
    out["served_by"] = json!("orbit-dns");
    out["started"] = json!(cold);
    Ok(out)
}

/// Retires the role's private DNS: stops and disables the service, waits until its process has exited, then deletes
/// `vpn/dns.json` and finally runs `remove` (the unit file and builds). Each step does nothing when already done, so a
/// crash anywhere is finished by running it again; the zone file is never deleted while the service may still serve
/// it.
///
/// # Errors
///
/// `dns.retire_failed` naming the step; the steps after it did not run.
pub fn retire(
    service: &mut impl Service,
    file: &ZoneFile,
    remove: impl FnOnce() -> Result<Vec<Value>, String>,
) -> Result<Value, String> {
    service
        .retire()
        .map_err(|e| format!("dns.retire_failed: stopping orbit-dns: {e}"))?;
    let deadline = Instant::now() + EXIT_TIMEOUT;
    while !service.exited() {
        if Instant::now() >= deadline {
            return Err(
                "dns.retire_failed: orbit-dns still runs after its stop; vpn/dns.json is kept"
                    .into(),
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let withdrawn = file
        .withdraw()
        .map_err(|e| format!("dns.retire_failed: {e}"))?;
    let steps = remove().map_err(|e| format!("dns.retire_failed: {e}"))?;
    Ok(json!({"service_stopped": true, "zone_withdrawn": withdrawn, "steps": steps}))
}

/// The real service: systemd, the Hub's download grant and `/proc`.
pub struct SystemService {
    unit: String,
    unit_file: String,
    unit_content: String,
    versions: PathBuf,
    current: PathBuf,
    /// Where [`Self::current`] pointed before [`Service::stage`] moved it, for [`Service::revert`].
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

    fn staged(&mut self) -> bool {
        Path::new(&self.unit_file).exists()
            && self.current.join(orbit_proto::dns_binary::BINARY).is_file()
    }

    fn revert(&mut self) -> Result<bool, String> {
        match self.previous.take() {
            Some(Some(target)) => {
                relink(&self.current, &target)?;
                systemctl(&["restart", "--", &self.unit]).map(|()| true)
            }
            Some(None) => {
                let stopped = systemctl(&["disable", "--now", "--", &self.unit]);
                match fs::remove_file(&self.current) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(format!("remove {}: {e}", self.current.display())),
                }
                stopped.map(|()| false)
            }
            None => systemctl(&["disable", "--now", "--", &self.unit]).map(|()| false),
        }
    }

    fn serving(&mut self) -> bool {
        systemctl(&["is-active", "--quiet", "--", &self.unit]).is_ok()
            && unit_owns_port(&self.unit, PORT)
    }

    fn verify(&mut self, published: &Published, previous: Option<&Zone>) -> Result<(), String> {
        let deadline = Instant::now() + VERIFY_TIMEOUT;
        loop {
            let attempt = if unit_owns_port(&self.unit, PORT) {
                published.listeners().into_iter().try_for_each(|address| {
                    orbit_agent_vpn::dns::verify_answers(
                        SocketAddr::new(address, PORT),
                        &published.zone,
                        previous,
                        Duration::from_secs(2),
                    )
                })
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

    fn retire(&mut self) -> Result<(), String> {
        if !Path::new(&self.unit_file).exists() {
            // Never installed, or already removed by an earlier retirement.
            return Ok(());
        }
        systemctl(&["disable", "--now", "--", &self.unit])
    }

    fn exited(&mut self) -> bool {
        let pid = super::runner::command(&[
            "systemctl",
            "show",
            "-p",
            "MainPID",
            "--value",
            "--",
            &self.unit,
        ]);
        let no_process = pid.map_or(true, |pid| {
            pid.trim().parse::<u32>().is_ok_and(|pid| pid == 0)
        });
        no_process && systemctl(&["is-active", "--quiet", "--", &self.unit]).is_err()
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
