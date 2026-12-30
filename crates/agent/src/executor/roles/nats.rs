//! The `nats` role: the fleet's NATS broker on the node that holds it.
//!
//! The Hub sends the broker's whole configuration ([`BrokerConfig`]) in the sealed `role.add` and `node.converge`
//! orders of the `nats` node. The role runs it as `nats-server.service` from the pinned `nats-server` release, and
//! keeps nats-server's own names (the `nats` user, `/etc/nats`, the JetStream store [`STORE_DIR`]), which the Hub's
//! broker already uses. A broker that already runs under them is adopted in place.
//!
//! The agent reaches its own orders through this broker, so the role restarts a running one for a single change: which
//! of the Hub's users it admits, as the Hub rotates its user, because `nats-server` refuses to reload a config whose
//! auth callout lets in others. The Hub, this agent and every other one reconnect on their own. One
//! [`Step::NatsBroker`] carries the whole role, in this order:
//!
//! 1. Refuse with `role.prerequisite_conflict`, before anything changes, when the Hub pins another `nats-server`
//!    than this agent verifies, or another store than [`STORE_DIR`].
//! 2. Read the host: the unit, its main process and the config it reads, its listeners and any other process on
//!    the broker's ports, and the store's owner. [`decide`] refuses with `role.prerequisite_conflict` a foreign
//!    unit or port owner, a store owned by someone else, and any change a running broker takes only on a restart: a
//!    listener, its JetStream store, its config file or its authorization issuer. A broker that admits none of the
//!    Hub's users is refused too, since the Hub could not have sent the order through it.
//! 3. Install the pinned binary from its SHA-256-checked archive. A running broker must run that same binary
//!    (compared by SHA-256), or the role refuses: a new binary needs a restart.
//! 4. Make the config folder and the store only when missing. An existing store is never moved, wiped, chowned or
//!    made again.
//! 5. Stage the candidate config (and the WebSocket leaf's PEM) beside the live files and check it with
//!    `nats-server -t -c <candidate>`. A failed check leaves the live files alone. Otherwise the live files are kept
//!    as `.previous`, the candidate replaces them, and a running broker gets SIGHUP, or restarts when the Hub's users
//!    changed; a stopped one starts. When the signal or the start fails, the previous files come back, and a broker that
//!    did not restart on the new ones starts on them. Unchanged files send no signal. A pending restart leaves a mark
//!    (`nats.conf.restart`) until the broker ran it, so a role that was cut off in between restarts the broker on the
//!    next converge, although the files match by then.
//!
//! The leaf's private key stays in [`orbit_proto::nats::Secret`]: plans, reports and errors show at most its
//! SHA-256, and the PEM is written `0640 root:nats`.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use orbit_broker_inspect::{callout_users, has_token, store_dir, value_of};
use orbit_proto::ActionError;
use orbit_proto::nats::{BrokerConfig, NATS_SERVER_VERSION, STORE_DIR, Secret, ServerBinary};
use orbit_proto::role_settings::LinuxArchitecture;
use orbit_proto::rpc::{BrokerInspect, BrokerInspection};

use super::{Owned, Settings, Step, prerequisites::conflict, render};

const UNIT_TEMPLATE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/systemd/nats-server.service"
));

// The broker's names, its paths and the handoff primitives live in the agent library, so the Hub runs the same code
// in-process for a local agentless Hub.
#[cfg(test)]
pub(crate) use orbit_agent::broker_handoff::{
    CONFIG, KEPT_UNIT_FILE, PEM, SourceExport, import_store, masked,
};
pub use orbit_agent::broker_handoff::{
    Handoff, Paths, Service, SourceRestart, UNIT, USER, activate_broker, export_store,
    fence_source, marker, pull_import, receive, report_accepted, restart_fenced_source,
    retire_source, serve_source, source_identity, store_populated, wait_exit,
};

/// What [`Step::NatsBroker`] carries out.
#[derive(Clone, PartialEq)]
pub struct Broker {
    /// The Hub's config, `None` when it sent none (the node has no WireGuard address yet).
    pub config: Option<BrokerConfig>,
    /// The Linux architecture of this node, which selects the verified `nats-server` pin and archive layout.
    pub arch: LinuxArchitecture,
    /// The pinned binary, `/opt/<prefix>/nats-server/<version>/nats-server`.
    pub binary: String,
    /// The release archive in the node's download cache.
    pub archive: String,
    /// The binary's path in the archive.
    pub source: String,
    /// The unit file's content.
    pub unit: String,
    pub paths: Paths,
}

/// The plan digest hashes this form ([`super::check::plan_digest`]): a rotated leaf changes the digest through the
/// SHA-256 of its certificate and key, while neither PEM ever appears. The rendered `nats.conf` counts too, so a broker
/// whose agent renders the same fields differently is out of sync until a converge reloads it.
impl fmt::Debug for Broker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let config = self.config.as_ref().map(|c| {
            let websocket = c.websocket.as_ref().map(|ws| {
                (
                    ws.listen,
                    orbit_proto::pki::sha256_hex(ws.certificate.as_bytes()),
                    orbit_proto::pki::sha256_hex(ws.key.expose().as_bytes()),
                )
            });
            (
                c.listen,
                &c.store_dir,
                &c.authorization,
                websocket,
                &c.server,
                orbit_proto::pki::sha256_hex(c.render(&self.paths.pem).as_bytes()),
            )
        });
        f.debug_struct("Broker")
            .field("config", &config)
            .field("arch", &self.arch)
            .field("binary", &self.binary)
            .field("archive", &self.archive)
            .field("source", &self.source)
            .field("unit", &self.unit)
            .field("paths", &self.paths)
            .finish()
    }
}

impl Broker {
    pub fn of(s: &Settings) -> Self {
        let arch = s.effective().linux_arch();
        let version = NATS_SERVER_VERSION;
        let folder = release_folder(version, arch);
        let binary = format!("{}/nats-server/{version}/nats-server", s.opt());
        let paths = Paths::default();
        Self {
            config: s.broker.clone(),
            arch,
            unit: render(
                UNIT_TEMPLATE,
                &[("binary", &binary), ("config", &paths.config)],
            ),
            binary,
            archive: format!("{}/{folder}.tar.gz", s.cache()),
            source: format!("{folder}/nats-server"),
            paths,
        }
    }

    /// A short, secret-free description for role reports.
    pub fn describe(&self) -> String {
        match &self.config {
            Some(c) => format!("nats broker {}", c.listen),
            None => "nats broker".into(),
        }
    }
}

/// The one top folder of the `nats-server` release archive for `arch` ([`ServerBinary::pinned_for`]), which holds
/// `nats-server` beside its license and readme.
pub(in crate::executor::roles) fn release_folder(version: &str, arch: LinuxArchitecture) -> String {
    let target = match arch {
        LinuxArchitecture::X86_64 => "linux-amd64",
        LinuxArchitecture::Aarch64 => "linux-arm64",
    };
    format!("nats-server-v{version}-{target}")
}

pub fn install(s: &Settings) -> Vec<Step> {
    vec![Step::NatsBroker(Box::new(Broker::of(s)))]
}

/// What the role reads from the host before it changes anything.
pub(crate) use orbit_broker_inspect::Observed;

/// What [`decide`] allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The running broker to adopt in place; `None` when no broker runs and the role starts one.
    pub running: Option<u32>,
    /// The broker's existing `server_name`, kept so its identity and JetStream placement stay.
    pub server_name: Option<String>,
    /// The running broker's auth callout lets in other users than the Hub's config, which it takes only on a restart.
    pub restart: bool,
}

/// The listeners the Hub's config asks for.
fn listeners(config: &BrokerConfig) -> BTreeSet<SocketAddr> {
    let mut out = BTreeSet::from([config.listen]);
    out.extend(config.websocket.as_ref().map(|ws| ws.listen));
    out
}

/// Refuses a config this agent does not run before the host is read.
fn check_config(config: &BrokerConfig, arch: LinuxArchitecture) -> Result<(), ActionError> {
    let pinned = ServerBinary::pinned_for(arch);
    if config.server != pinned {
        return Err(conflict(format_args!(
            "the Hub pins nats-server {} ({}), but this agent installs only {} ({})",
            config.server.version, config.server.sha256, pinned.version, pinned.sha256
        )));
    }
    if config.store_dir != STORE_DIR {
        return Err(conflict(format_args!(
            "the Hub asks for the JetStream store at {}, not {STORE_DIR}",
            config.store_dir
        )));
    }
    Ok(())
}

/// Whether the host's broker can be adopted or started as `config` asks without a restart, a foreign owner or a moved
/// store. Pure, so every refusal is tested without a host.
pub(crate) fn decide(
    config: &BrokerConfig,
    paths: &Paths,
    o: &Observed,
) -> Result<Plan, ActionError> {
    if let Some((addr, pid)) = o.foreign.first() {
        let owner = pid.map_or("a process outside this host's view".to_owned(), |pid| {
            format!("process {pid}")
        });
        return Err(conflict(format_args!(
            "{addr} is held by {owner}, not by {UNIT}"
        )));
    }
    if let Some(unit) = &o.unit_file
        && !runs_nats_server(unit)
    {
        return Err(conflict(format_args!(
            "{} runs something other than nats-server",
            paths.unit_file
        )));
    }
    if let Some(owner) = &o.store_owner
        && owner != USER
    {
        return Err(conflict(format_args!(
            "the JetStream store {} is owned by {owner}, not {USER}",
            paths.store
        )));
    }
    let server_name = o
        .config
        .as_deref()
        .and_then(|text| value_of(text, "server_name"));
    let Some(pid) = o.main_pid else {
        // A stopped broker's leftover config: starting ours must not take its JetStream data elsewhere.
        if let Some(text) = &o.config
            && has_token(text, "jetstream")
            && store_dir(text).as_deref() != Some(config.store_dir.as_str())
        {
            return Err(conflict(format_args!(
                "{} keeps JetStream at {}, not {}",
                paths.config,
                store_dir(text)
                    .as_deref()
                    .unwrap_or("nats-server's default"),
                config.store_dir
            )));
        }
        return Ok(Plan {
            running: None,
            server_name,
            restart: false,
        });
    };
    if o.config_arg.as_deref() != Some(paths.config.as_str()) {
        return Err(conflict(format_args!(
            "the running broker reads {}, not {}; switching needs a restart",
            o.config_arg.as_deref().unwrap_or("no config file"),
            paths.config
        )));
    }
    let Some(text) = &o.config else {
        return Err(conflict(format_args!(
            "the running broker's config {} cannot be read",
            paths.config
        )));
    };
    let store = store_dir(text);
    if store.as_deref() != Some(config.store_dir.as_str()) {
        return Err(conflict(format_args!(
            "the running broker keeps JetStream at {}, not {}; moving the store needs a restart",
            store.as_deref().unwrap_or("nats-server's default"),
            config.store_dir
        )));
    }
    let auth = &config.authorization;
    let users = auth.users();
    if value_of(text, "issuer").as_deref() != Some(auth.issuer.as_str())
        || !users.iter().any(|user| has_token(text, user))
    {
        return Err(conflict(
            "the running broker's authorization does not admit the fleet's issuer and a user of the Hub",
        ));
    }
    let restart = callout_users(text) != users.into_iter().map(str::to_owned).collect();
    let want = listeners(config);
    if o.listeners != want {
        let show = |set: &BTreeSet<SocketAddr>| {
            set.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        };
        return Err(conflict(format_args!(
            "the running broker listens on [{}], not [{}]; changing listeners needs a restart",
            show(&o.listeners),
            show(&want)
        )));
    }
    Ok(Plan {
        running: Some(pid),
        server_name,
        restart,
    })
}

/// Whether a unit file's `ExecStart=` runs a `nats-server` binary.
fn runs_nats_server(unit: &str) -> bool {
    unit.lines()
        .filter_map(|line| line.trim().strip_prefix("ExecStart="))
        .any(|exec| {
            exec.trim_start_matches(['-', '@', '+', '!', ':'])
                .split_whitespace()
                .next()
                .is_some_and(|program| program.rsplit('/').next() == Some("nats-server"))
        })
}

/// The config text the broker reads: the Hub's config, after the broker's existing `server_name`.
fn config_text(config: &BrokerConfig, pem: &str, server_name: Option<&str>) -> String {
    let mut text = String::from(
        "# Managed by Orbit. The nats role rewrites this file and reloads the broker with SIGHUP.\n",
    );
    if let Some(name) = server_name {
        let name = serde_json::to_string(name).expect("a string serializes");
        text.push_str(&format!("server_name: {name}\n"));
    }
    text + &config.render(pem)
}

/// What the role does on the host. [`System`] is the node; tests use a fake.
pub(crate) trait Host {
    fn observe(&self, config: &BrokerConfig, paths: &Paths) -> Result<Observed, String>;
    /// Makes the `nats` system user when missing.
    fn ensure_user(&self) -> Result<bool, String>;
    /// Installs the pinned binary from its checked archive and returns whether it changed and its SHA-256.
    fn install_binary(
        &self,
        broker: &Broker,
        server: &ServerBinary,
    ) -> Result<(bool, String), ActionError>;
    /// The SHA-256 of a running process's executable.
    fn exe_sha256(&self, pid: u32) -> Result<String, String>;
    /// Makes a folder only when it is missing; an existing one is left as it is.
    fn dir(&self, dir: &Owned) -> Result<bool, String>;
    /// Writes a file with its owner and mode when any differs.
    fn write(&self, file: &Owned, content: &[u8]) -> Result<bool, String>;
    /// `nats-server -t -c <candidate>`.
    fn validate(&self, binary: &str, candidate: &str) -> Result<(), String>;
    fn daemon_reload(&self) -> Result<(), String>;
    /// SIGHUP to the unit's main process: how the role changes a running broker whose users stay.
    fn reload(&self) -> Result<(), String>;
    /// Restarts the running broker, for another set of the Hub's users.
    fn restart(&self) -> Result<(), String>;
    /// Enables the unit and starts it when stopped; a running unit keeps running.
    fn start(&self) -> Result<(), String>;

    fn read(&self, path: &str) -> Option<Vec<u8>> {
        fs::read(path).ok()
    }
    fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        fs::rename(from, to).map_err(|e| format!("rename {from} to {to}: {e}"))
    }
    fn remove(&self, path: &str) {
        let _ = fs::remove_file(path);
    }
}

/// Carries out the role ([`Step::NatsBroker`]).
pub(crate) fn apply(b: &Broker, host: &impl Host) -> Result<bool, ActionError> {
    let config = b.config.as_ref().ok_or_else(|| {
        conflict("the Hub sent no broker config: the node needs a WireGuard address first")
    })?;
    check_config(config, b.arch)?;
    let observed = host
        .observe(config, &b.paths)
        .map_err(|e| format!("read the broker: {e}"))?;
    let plan = decide(config, &b.paths, &observed)?;
    let mut changed = host.ensure_user()?;
    let (binary_changed, sha256) = host.install_binary(b, &config.server)?;
    changed |= binary_changed;
    if let Some(pid) = plan.running {
        let running = host
            .exe_sha256(pid)
            .map_err(|e| format!("read the running broker's binary: {e}"))?;
        if running != sha256 {
            return Err(conflict(format_args!(
                "the running broker is not nats-server {NATS_SERVER_VERSION} ({running}); replacing it needs a restart"
            )));
        }
    }
    changed |= host.dir(&Owned::new(&b.paths.etc, "root", USER, 0o750))?;
    // Made only when missing: an existing store is never moved, wiped or made again.
    changed |= host.dir(&Owned::new(&b.paths.store, USER, USER, 0o700))?;
    if host.write(&Owned::root(&b.paths.unit_file, 0o644), b.unit.as_bytes())? {
        // Reloads systemd only: a running broker keeps running and takes the unit at its next start.
        host.daemon_reload()?;
        changed = true;
    }
    // The files alone do not tell what the running broker read: an earlier restart may not have happened.
    let owed = host.read(&restart_mark(&b.paths)).is_some();
    let after = if plan.running.is_some() && (plan.restart || owed) {
        After::Restart
    } else if plan.running.is_some() {
        After::Signal
    } else {
        After::Start
    };
    let mut published = publish(b, config, &plan, after, host)?;
    if !published && after == After::Restart {
        host.restart()
            .map_err(|e| format!("restart the broker on its current config: {e}"))?;
        published = true;
    }
    if owed || after == After::Restart {
        host.remove(&restart_mark(&b.paths));
    }
    if !published && plan.running.is_none() {
        host.start()?;
        changed = true;
    } else if plan.running.is_some() {
        // Enables a running unit; it keeps running.
        host.start()?;
    }
    Ok(changed || published)
}

/// The file that says the running broker still has to restart on the published config.
fn restart_mark(paths: &Paths) -> String {
    format!("{}.restart", paths.config)
}

/// What follows a published config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    /// SIGHUP to the running broker.
    Signal,
    /// Restart the running broker.
    Restart,
    /// Start the stopped broker.
    Start,
    /// Nothing: a passive install leaves the broker stopped.
    Nothing,
}

/// Stages, checks and publishes the config and PEM, then does `after`. Restores the previous files when that fails.
/// Returns whether the files changed.
fn publish(
    b: &Broker,
    config: &BrokerConfig,
    plan: &Plan,
    after: After,
    host: &impl Host,
) -> Result<bool, ActionError> {
    let p = &b.paths;
    let text = config_text(config, &p.pem, plan.server_name.as_deref());
    let pem = config
        .websocket
        .as_ref()
        .map(|ws| Secret::new(format!("{}{}", ws.certificate, ws.key.expose())));
    let pem_current = pem
        .as_ref()
        .is_none_or(|pem| host.read(&p.pem).as_deref() == Some(pem.expose().as_bytes()));
    if pem_current && host.read(&p.config).as_deref() == Some(text.as_bytes()) {
        return Ok(false);
    }
    let file = |path: &str| Owned::new(path, "root", USER, 0o640);
    let (config_candidate, pem_candidate) = (
        format!("{}.candidate", p.config),
        format!("{}.candidate", p.pem),
    );
    let staged = (|| {
        let checked_pem = match &pem {
            Some(pem) => {
                host.write(&file(&pem_candidate), pem.expose().as_bytes())?;
                &pem_candidate
            }
            None => &p.pem,
        };
        host.write(
            &file(&config_candidate),
            config_text(config, checked_pem, plan.server_name.as_deref()).as_bytes(),
        )?;
        host.validate(&b.binary, &config_candidate)
            .map_err(|e| format!("the candidate config fails nats-server -t: {e}"))
    })();
    host.remove(&config_candidate);
    if let Err(error) = staged {
        host.remove(&pem_candidate);
        return Err(error.into());
    }
    if after == After::Restart {
        host.write(&file(&restart_mark(p)), b"")?;
    }
    // Keep the live files for a rollback, then publish the PEM before the config that names it.
    let mut previous = Vec::new();
    for path in [&p.pem, &p.config] {
        let kept = match host.read(path) {
            Some(bytes) => {
                host.write(&file(&format!("{path}.previous")), &bytes)?;
                true
            }
            None => false,
        };
        previous.push((path.as_str(), kept));
    }
    let published = (|| {
        if pem.is_some() {
            host.rename(&pem_candidate, &p.pem)?;
        }
        host.write(&file(&p.config), text.as_bytes())?;
        match after {
            After::Signal => host.reload(),
            After::Restart => host.restart(),
            After::Start => host.start(),
            After::Nothing => Ok(()),
        }
    })();
    if let Err(error) = published {
        host.remove(&pem_candidate);
        for (path, kept) in previous {
            if kept {
                let _ = host.rename(&format!("{path}.previous"), path);
            } else if path == p.config || pem.is_some() {
                host.remove(path);
            }
        }
        if after == After::Restart
            && let Err(again) = host.restart()
        {
            return Err(format!(
                "publish the broker config: {error}; the previous config is back, but the broker does not start on it: {again}"
            )
            .into());
        }
        if after == After::Restart {
            host.remove(&restart_mark(p));
        }
        return Err(
            format!("publish the broker config: {error}; the previous config is back").into(),
        );
    }
    Ok(true)
}

/// The host read in [`orbit_broker_inspect::observe`], for the role's own paths.
fn observe_with(
    ports: &BTreeSet<u16>,
    paths: &Paths,
    proc_root: &Path,
    main_pid: Option<u32>,
) -> Result<Observed, String> {
    let store_uid = crate::executor::accounts::uid(USER).ok();
    orbit_broker_inspect::observe(ports, &paths.inspected(), proc_root, main_pid, store_uid)
}

/// Answers the Hub's installed-broker probe ([`BrokerInspect`]) with [`orbit_broker_inspect::inspect`]: the same host
/// read as [`Host::observe`], plus the running executable, its arguments and public config facts. Reads only; never
/// signals, writes or starts anything.
pub(crate) fn inspect(call: &BrokerInspect) -> Result<BrokerInspection, String> {
    let main_pid = super::check::read_unit(UNIT).and_then(|u| u.main_pid);
    inspect_with(call, &Paths::default(), Path::new("/proc"), main_pid)
}

fn inspect_with(
    call: &BrokerInspect,
    paths: &Paths,
    proc_root: &Path,
    main_pid: Option<u32>,
) -> Result<BrokerInspection, String> {
    let store_uid = crate::executor::accounts::uid(USER).ok();
    orbit_broker_inspect::inspect(call, &paths.inspected(), proc_root, main_pid, store_uid)
}

/// The node.
pub(crate) struct System;

impl Host for System {
    fn observe(&self, config: &BrokerConfig, paths: &Paths) -> Result<Observed, String> {
        let main_pid = super::check::read_unit(UNIT).and_then(|u| u.main_pid);
        let ports = listeners(config).iter().map(SocketAddr::port).collect();
        observe_with(&ports, paths, Path::new("/proc"), main_pid)
    }

    fn ensure_user(&self) -> Result<bool, String> {
        super::runner::user(USER, STORE_DIR)
    }

    fn install_binary(
        &self,
        b: &Broker,
        server: &ServerBinary,
    ) -> Result<(bool, String), ActionError> {
        use orbit_agent_tools::agent_install::runtime::sha256_file;
        use orbit_agent_tools::tarball;

        let missing =
            |e: &dyn fmt::Display| conflict(format_args!("nats-server {}: {e}", server.version));
        super::runner::fetch(&server.url, &server.sha256, Path::new(&b.archive))
            .map_err(|e| missing(&e))?;
        let binary = Path::new(&b.binary);
        let folder = binary.parent().ok_or("the binary has no folder")?;
        let root = folder.parent().ok_or("the binary's folder has no parent")?;
        fs::create_dir_all(folder).map_err(|e| format!("create {}: {e}", folder.display()))?;
        let scratch = tempfile::Builder::new()
            .prefix(".unpack-")
            .tempdir_in(root)
            .map_err(|e| format!("create a folder in {}: {e}", root.display()))?;
        let input = tarball::ReleaseInput {
            url: server.url.clone(),
            sha256: server.sha256.clone(),
            source: b.source.clone(),
            unit: None,
            manifest: None,
        };
        let unpacked = tarball::unpack(
            &input,
            Path::new(&b.archive),
            scratch.path(),
            tarball::Symlinks::Reject,
        )
        .map_err(|e| missing(&e))?;
        let sha256 = sha256_file(&unpacked).map_err(|e| format!("read nats-server: {e}"))?;
        if sha256_file(binary).is_ok_and(|have| have == sha256) {
            return Ok((false, sha256));
        }
        fs::set_permissions(&unpacked, fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("set nats-server's mode: {e}"))?;
        fs::rename(&unpacked, binary).map_err(|e| format!("publish nats-server: {e}"))?;
        Ok((true, sha256))
    }

    fn exe_sha256(&self, pid: u32) -> Result<String, String> {
        orbit_agent_tools::agent_install::runtime::sha256_file(Path::new(&format!(
            "/proc/{pid}/exe"
        )))
        .map_err(|e| e.to_string())
    }

    fn dir(&self, dir: &Owned) -> Result<bool, String> {
        if fs::symlink_metadata(&dir.path).is_ok() {
            return Ok(false);
        }
        host_ensure(orbit_host::FileEnsure::Directory {
            path: dir.path.clone(),
            owner: owner(dir),
        })
    }

    fn write(&self, file: &Owned, content: &[u8]) -> Result<bool, String> {
        host_ensure(orbit_host::FileEnsure::File {
            path: file.path.clone(),
            content,
            owner: owner(file),
        })
    }

    fn validate(&self, binary: &str, candidate: &str) -> Result<(), String> {
        super::runner::command(&[binary, "-t", "-c", candidate]).map(drop)
    }

    fn daemon_reload(&self) -> Result<(), String> {
        super::runner::manager()
    }

    fn reload(&self) -> Result<(), String> {
        // `systemctl kill` sends SIGHUP to the main process even when an adopted unit has no `ExecReload=`.
        super::runner::command(&[
            "systemctl",
            "kill",
            "--kill-whom=main",
            "--signal=SIGHUP",
            UNIT,
        ])
        .map(drop)
    }

    fn restart(&self) -> Result<(), String> {
        super::runner::command(&["systemctl", "restart", UNIT]).map(drop)
    }

    fn start(&self) -> Result<(), String> {
        orbit_host::unit_ensure(
            &orbit_host::NodeSystem::new(),
            &orbit_host::UnitEnsure {
                unit: UNIT.into(),
                enabled: true,
                state: orbit_host::UnitState::Running,
                budget_ms: 60_000,
            },
        )
        .map(drop)
        .map_err(|f| format!("{}: {}", f.code, f.detail))
    }
}

fn owner(o: &Owned) -> orbit_host::Owner {
    orbit_host::Owner {
        user: o.owner.clone(),
        group: o.group.clone(),
        mode: format!("{:04o}", o.mode),
    }
}

fn host_ensure(request: orbit_host::FileEnsure<'_>) -> Result<bool, String> {
    orbit_host::file_ensure(&orbit_host::NodeSystem::new(), request)
        .map(orbit_host::Changes::changed)
        .map_err(|f| format!("{}: {}", f.code, f.detail))
}

/// `broker.passive_install`: installs the pinned binary, the unit and the validated config with `server_name` (or the
/// host's own), and leaves the broker stopped and disabled. Refuses a host whose broker runs or whose store already
/// holds data, since the import must never replace either.
pub(crate) fn passive_install(
    b: &Broker,
    server_name: Option<&str>,
    host: &impl Host,
) -> Result<bool, ActionError> {
    let config = b
        .config
        .as_ref()
        .ok_or_else(|| conflict("the passive install names no broker config"))?;
    check_config(config, b.arch)?;
    let observed = host
        .observe(config, &b.paths)
        .map_err(|e| format!("read the broker: {e}"))?;
    let mut plan = decide(config, &b.paths, &observed)?;
    if let Some(pid) = plan.running {
        return Err(conflict(format_args!(
            "a broker already runs here as process {pid}; a passive install never takes one over"
        )));
    }
    if store_populated(Path::new(&b.paths.store)).map_err(ActionError::from)? {
        return Err(conflict(format_args!(
            "the JetStream store {} already holds data; the handoff never overwrites it",
            b.paths.store
        )));
    }
    if let Some(name) = server_name {
        plan.server_name = Some(name.to_owned());
    }
    let mut changed = host.ensure_user()?;
    changed |= host.install_binary(b, &config.server)?.0;
    changed |= host.dir(&Owned::new(&b.paths.etc, "root", USER, 0o750))?;
    if host.write(&Owned::root(&b.paths.unit_file, 0o644), b.unit.as_bytes())? {
        // Reloads systemd only; the unit stays stopped and disabled.
        host.daemon_reload()?;
        changed = true;
    }
    Ok(publish(b, config, &plan, After::Nothing, host)? || changed)
}

impl Service for System {
    fn unit_pid(&self) -> Result<Option<u32>, String> {
        Ok(super::check::read_unit(UNIT).and_then(|u| u.main_pid))
    }

    fn unit_mask(&self) -> Result<(), String> {
        super::runner::command(&["systemctl", "mask", UNIT]).map(drop)
    }

    fn unit_unmask(&self) -> Result<(), String> {
        super::runner::command(&["systemctl", "unmask", UNIT]).map(drop)
    }

    fn unit_stop(&self) -> Result<(), String> {
        super::runner::command(&["systemctl", "stop", UNIT]).map(drop)
    }

    fn unit_reload(&self) -> Result<(), String> {
        super::runner::manager()
    }

    fn unit_start(&self) -> Result<(), String> {
        <Self as Host>::start(self)
    }

    fn wait_exit(&self, pid: u32, budget: std::time::Duration) -> Result<(), String> {
        wait_exit(pid, budget)
    }

    fn own_store(&self, path: &Path) -> Result<(), String> {
        let path = path.to_str().ok_or("the store path is not UTF-8")?;
        super::runner::command(&[
            "chown",
            "-R",
            "--no-dereference",
            &format!("{USER}:{USER}"),
            path,
        ])
        .map(drop)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use chrono::Utc;
    use orbit_broker_inspect::effective_config;
    use orbit_proto::hub_switch::{
        BrokerHandoffSide, BrokerHandoffStage, BrokerHandoffStep, BrokerManifest,
    };
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use uuid::Uuid;

    use orbit_broker_inspect::config_arg;
    use orbit_proto::nats::{Authorization, Websocket};

    use super::*;

    const KEY_BODY: &str = "MC4CAQAwBQYDK2VwBCIEIJ+nATSsecretbytes";
    const SEED: &str = "SUAMLK2ZNL35WSMW37E7UD4VZ7ELPKW7DHC3BWBSD2GCZ7IUQQXZIORRBU";
    const CERT: &str = "-----BEGIN CERTIFICATE-----\nMIIBpublicleaf\n-----END CERTIFICATE-----\n";

    fn key() -> String {
        format!("-----BEGIN PRIVATE KEY-----\n{KEY_BODY}\n-----END PRIVATE KEY-----\n")
    }

    fn config(websocket: bool) -> BrokerConfig {
        BrokerConfig {
            listen: "10.44.0.9:4222".parse().unwrap(),
            store_dir: STORE_DIR.into(),
            authorization: Authorization {
                issuer: "AISSUER".into(),
                hub: Some("UGATEWAY".into()),
                former: None,
            },
            websocket: websocket.then(|| Websocket {
                listen: "10.44.0.9:4223".parse().unwrap(),
                certificate: CERT.into(),
                key: Secret::new(key()),
            }),
            server: ServerBinary::pinned(),
        }
    }

    fn settings(broker: Option<BrokerConfig>) -> Settings {
        let mut s = super::super::tests::settings("orbit");
        s.broker = broker;
        s
    }

    /// The config a compatible running broker reads: the Hub's own render, with an identity of its own.
    fn live(config: &BrokerConfig) -> String {
        config_text(config, PEM, Some("hub-broker"))
    }

    fn running(config: &BrokerConfig) -> Observed {
        Observed {
            unit_file: Some("[Service]\nExecStart=/opt/orbit-runtime/current/bin/nats-server -c /etc/nats/nats.conf\n".into()),
            main_pid: Some(41),
            config_arg: Some(CONFIG.into()),
            config: Some(live(config)),
            listeners: listeners(config),
            foreign: Vec::new(),
            store_owner: Some(USER.into()),
        }
    }

    #[test]
    fn plans_debug_and_reports_never_show_pem_or_seed_text() {
        let steps = install(&settings(Some(config(true))));
        for debug in [format!("{steps:?}"), format!("{steps:#?}")] {
            for secret in [
                "PRIVATE KEY",
                KEY_BODY,
                "BEGIN CERTIFICATE",
                "MIIBpublicleaf",
                SEED,
            ] {
                assert!(!debug.contains(secret), "{secret} in {debug}");
            }
            assert!(debug.contains(&orbit_proto::pki::sha256_hex(key().as_bytes())));
            let rendered = config(true).render(PEM);
            assert!(debug.contains(&orbit_proto::pki::sha256_hex(rendered.as_bytes())));
        }
        let what = super::super::runner::describe(&steps[0]);
        assert_eq!(what, "nats broker 10.44.0.9:4222");
        // A rotated key changes the plan digest without showing either key.
        let mut rotated = config(true);
        rotated.websocket.as_mut().unwrap().key =
            Secret::new(key().replace("secretbytes", "otherbytes"));
        assert_ne!(
            super::super::check::plan_digest(&steps),
            super::super::check::plan_digest(&install(&settings(Some(rotated))))
        );
    }

    #[test]
    fn the_unit_reloads_with_sighup_and_runs_the_pinned_binary() {
        let b = Broker::of(&settings(None));
        assert!(
            b.unit.contains("ExecReload=/bin/kill -HUP $MAINPID\n"),
            "{}",
            b.unit
        );
        assert!(b.unit.contains(&format!(
            "ExecStart=/opt/orbit/nats-server/{NATS_SERVER_VERSION}/nats-server -c /etc/nats/nats.conf\n"
        )));
        assert!(b.unit.contains("User=nats\n"));
        assert!(runs_nats_server(&b.unit));
        assert_eq!(
            b.archive,
            format!("/var/cache/orbit/nats-server-v{NATS_SERVER_VERSION}-linux-amd64.tar.gz")
        );
        assert_eq!(b.paths.store, STORE_DIR);
    }

    #[test]
    fn arm64_broker_selects_linux_arm64_release_and_checks_arm64_pin() {
        let s = settings(None).with_role_settings(&orbit_proto::RoleSettings {
            linux_architecture: Some(LinuxArchitecture::Aarch64),
            ..Default::default()
        });
        let b = Broker::of(&s);
        assert_eq!(b.arch, LinuxArchitecture::Aarch64);
        assert_eq!(
            b.archive,
            format!("/var/cache/orbit/nats-server-v{NATS_SERVER_VERSION}-linux-arm64.tar.gz")
        );
        assert_eq!(
            b.source,
            format!("nats-server-v{NATS_SERVER_VERSION}-linux-arm64/nats-server")
        );
        let mut arm64_cfg = config(false);
        arm64_cfg.server = ServerBinary::pinned_for(LinuxArchitecture::Aarch64);
        assert!(check_config(&arm64_cfg, LinuxArchitecture::Aarch64).is_ok());
        assert!(check_config(&config(false), LinuxArchitecture::Aarch64).is_err());
    }

    #[test]
    fn decide_installs_on_an_empty_host_and_adopts_a_compatible_broker_keeping_its_identity() {
        let c = config(true);
        let p = Paths::default();
        assert_eq!(
            decide(&c, &p, &Observed::default()).unwrap(),
            Plan {
                running: None,
                server_name: None,
                restart: false,
            }
        );
        assert_eq!(
            decide(&c, &p, &running(&c)).unwrap(),
            Plan {
                running: Some(41),
                server_name: Some("hub-broker".into()),
                restart: false,
            }
        );
    }

    #[test]
    fn decide_refuses_foreign_owners_and_every_restart_requiring_change() {
        let c = config(true);
        let p = Paths::default();
        let refused = |o: Observed, needle: &str| {
            let error = decide(&c, &p, &o).unwrap_err();
            assert_eq!(error.code(), "role.prerequisite_conflict", "{error}");
            assert!(error.message().contains(needle), "{error}");
        };
        let mut o = Observed::default();
        o.foreign
            .push(("10.44.0.9:4222".parse().unwrap(), Some(77)));
        refused(o, "held by process 77");

        let mut o = running(&c);
        o.unit_file = Some("[Service]\nExecStart=/usr/bin/redis-server\n".into());
        refused(o, "something other than nats-server");

        let o = Observed {
            store_owner: Some("uid 0".into()),
            ..Observed::default()
        };
        refused(o, "owned by uid 0");

        let mut o = running(&c);
        o.listeners = BTreeSet::from([
            "0.0.0.0:4222".parse().unwrap(),
            "10.44.0.9:4223".parse().unwrap(),
        ]);
        refused(o, "changing listeners needs a restart");

        // Adding the WebSocket listener to a running broker needs a restart too.
        let mut o = running(&config(false));
        o.config = Some(live(&c));
        refused(o, "changing listeners needs a restart");

        let mut o = running(&c);
        o.config = Some(live(&c).replace(STORE_DIR, "/srv/nats-store"));
        refused(o, "moving the store needs a restart");

        let mut o = running(&c);
        o.config = Some("listen: 10.44.0.9:4222\njetstream: enabled\n".into());
        refused(o, "nats-server's default");

        let mut o = running(&c);
        o.config = Some(live(&c).replace("AISSUER", "AOTHER"));
        refused(o, "authorization");

        let mut o = running(&c);
        o.config_arg = Some("/etc/nats-server.conf".into());
        refused(o, "switching needs a restart");

        // A stopped broker's leftover store elsewhere is never taken over or moved.
        let o = Observed {
            config: Some("jetstream { store_dir: \"/tmp/nats\" }\n".into()),
            ..Observed::default()
        };
        refused(o, "keeps JetStream at /tmp/nats");
    }

    /// A host in a scratch folder: real files, recorded commands.
    struct Fake {
        observed: Observed,
        exe: String,
        validate: Result<(), String>,
        reload: Result<(), String>,
        /// Why the next restart fails; the one after it works.
        restart_error: RefCell<Option<String>>,
        calls: RefCell<Vec<String>>,
        owners: RefCell<BTreeMap<String, (String, u32)>>,
    }

    impl Fake {
        fn new(observed: Observed) -> Self {
            Self {
                observed,
                exe: "pinned".into(),
                validate: Ok(()),
                reload: Ok(()),
                restart_error: RefCell::default(),
                calls: RefCell::default(),
                owners: RefCell::default(),
            }
        }

        fn called(&self, what: &str) -> usize {
            self.calls
                .borrow()
                .iter()
                .filter(|c| c.starts_with(what))
                .count()
        }
    }

    impl Host for Fake {
        fn observe(&self, _: &BrokerConfig, _: &Paths) -> Result<Observed, String> {
            self.calls.borrow_mut().push("observe".into());
            Ok(self.observed.clone())
        }
        fn ensure_user(&self) -> Result<bool, String> {
            self.calls.borrow_mut().push("user".into());
            Ok(false)
        }
        fn install_binary(
            &self,
            _: &Broker,
            _: &ServerBinary,
        ) -> Result<(bool, String), ActionError> {
            self.calls.borrow_mut().push("binary".into());
            Ok((false, "pinned".into()))
        }
        fn exe_sha256(&self, _: u32) -> Result<String, String> {
            Ok(self.exe.clone())
        }
        fn dir(&self, dir: &Owned) -> Result<bool, String> {
            if Path::new(&dir.path).exists() {
                return Ok(false);
            }
            self.calls.borrow_mut().push(format!("mkdir {}", dir.path));
            fs::create_dir_all(&dir.path).unwrap();
            Ok(true)
        }
        fn write(&self, file: &Owned, content: &[u8]) -> Result<bool, String> {
            self.owners.borrow_mut().insert(
                file.path.clone(),
                (format!("{}:{}", file.owner, file.group), file.mode),
            );
            if fs::read(&file.path).is_ok_and(|have| have == content) {
                return Ok(false);
            }
            self.calls.borrow_mut().push(format!("write {}", file.path));
            fs::write(&file.path, content).unwrap();
            Ok(true)
        }
        fn validate(&self, _: &str, candidate: &str) -> Result<(), String> {
            let text = fs::read_to_string(candidate).unwrap();
            self.calls.borrow_mut().push(format!("validate {text}"));
            self.validate.clone()
        }
        fn daemon_reload(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("daemon-reload".into());
            Ok(())
        }
        fn reload(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("sighup".into());
            self.reload.clone()
        }
        fn restart(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("restart".into());
            self.restart_error.take().map_or(Ok(()), Err)
        }
        fn start(&self) -> Result<(), String> {
            self.calls.borrow_mut().push("start".into());
            Ok(())
        }
    }

    fn broker(dir: &Path, config: BrokerConfig) -> Broker {
        let mut b = Broker::of(&settings(Some(config)));
        let at = |name: &str| dir.join(name).to_str().unwrap().to_owned();
        b.paths = Paths {
            etc: at("etc"),
            config: at("etc/nats.conf"),
            pem: at("etc/ws.pem"),
            unit_file: at("nats-server.service"),
            store: at("store"),
        };
        b
    }

    /// A compatible running broker in the scratch folder: unit, config and PEM already as the role writes them.
    fn adopted(dir: &Path, c: &BrokerConfig) -> (Broker, Fake) {
        let b = broker(dir, c.clone());
        fs::create_dir_all(&b.paths.etc).unwrap();
        fs::create_dir_all(b.paths.store.clone() + "/jetstream/ORBIT").unwrap();
        fs::write(
            b.paths.store.clone() + "/jetstream/ORBIT/stream.dat",
            "events",
        )
        .unwrap();
        fs::write(&b.paths.unit_file, &b.unit).unwrap();
        fs::write(
            &b.paths.config,
            config_text(c, &b.paths.pem, Some("hub-broker")),
        )
        .unwrap();
        let ws = c.websocket.as_ref().unwrap();
        fs::write(
            &b.paths.pem,
            format!("{}{}", ws.certificate, ws.key.expose()),
        )
        .unwrap();
        let mut o = running(c);
        o.config_arg = Some(b.paths.config.clone());
        o.config = Some(config_text(c, &b.paths.pem, Some("hub-broker")));
        (b, Fake::new(o))
    }

    #[test]
    fn an_unchanged_adopted_broker_gets_no_signal_and_no_restart() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(true);
        let (b, host) = adopted(dir.path(), &c);
        assert!(!apply(&b, &host).unwrap());
        assert_eq!(host.called("sighup"), 0);
        assert_eq!(host.called("validate"), 0);
        assert_eq!(host.called("write"), 0);
        assert_eq!(host.called("mkdir"), 0);
        assert_eq!(
            fs::read_to_string(b.paths.store.clone() + "/jetstream/ORBIT/stream.dat").unwrap(),
            "events"
        );
    }

    #[test]
    fn a_rotated_leaf_is_validated_published_and_reloaded_with_one_sighup() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(true);
        let (b, host) = adopted(dir.path(), &c);
        let old_pem = fs::read_to_string(&b.paths.pem).unwrap();
        let mut rotated = c.clone();
        rotated.websocket.as_mut().unwrap().key =
            Secret::new(key().replace("secretbytes", "rotatedbytes"));
        let b = Broker {
            config: Some(rotated),
            ..b
        };
        assert!(apply(&b, &host).unwrap());
        let calls = host.calls.borrow().clone();
        let validate = calls
            .iter()
            .position(|c| c.starts_with("validate"))
            .unwrap();
        let sighup = calls.iter().position(|c| c == "sighup").unwrap();
        assert!(validate < sighup, "{calls:?}");
        // The candidate names the staged PEM, and the identity stays.
        assert!(calls[validate].contains("ws.pem.candidate"), "{calls:?}");
        assert!(
            calls[validate].contains("server_name: \"hub-broker\""),
            "{calls:?}"
        );
        assert_eq!(host.called("sighup"), 1);
        assert_eq!(
            host.called("start"),
            1,
            "enable only: unit_ensure keeps a running unit running"
        );
        assert!(
            fs::read_to_string(&b.paths.pem)
                .unwrap()
                .contains("rotatedbytes")
        );
        assert_eq!(
            fs::read_to_string(b.paths.pem.clone() + ".previous").unwrap(),
            old_pem
        );
        assert!(!Path::new(&(b.paths.pem.clone() + ".candidate")).exists());
        assert!(!Path::new(&(b.paths.config.clone() + ".candidate")).exists());
        let owners = host.owners.borrow();
        // The live PEM is the staged one renamed into place, so it keeps the staged owner and mode.
        let staged_pem = b.paths.pem.clone() + ".candidate";
        for path in [&staged_pem, &b.paths.config] {
            assert_eq!(owners[path], ("root:nats".to_owned(), 0o640), "{path}");
        }
        // No secret in what the role reports.
        assert!(!format!("{calls:?}").contains(KEY_BODY));
    }

    #[test]
    fn a_failed_validation_keeps_the_live_config_and_sends_no_signal() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(true);
        let (b, mut host) = adopted(dir.path(), &c);
        let before = fs::read_to_string(&b.paths.config).unwrap();
        host.validate = Err("nats-server: config error".into());
        let pem_before = fs::read_to_string(&b.paths.pem).unwrap();
        let mut changed = c.clone();
        changed.websocket.as_mut().unwrap().certificate = CERT.replace("publicleaf", "badleaf");
        let b = Broker {
            config: Some(changed),
            ..b
        };
        let error = apply(&b, &host).unwrap_err();
        assert!(error.message().contains("fails nats-server -t"), "{error}");
        assert!(!error.message().contains(KEY_BODY));
        assert_eq!(host.called("sighup"), 0);
        assert_eq!(fs::read_to_string(&b.paths.config).unwrap(), before);
        assert_eq!(fs::read_to_string(&b.paths.pem).unwrap(), pem_before);
        assert!(!Path::new(&(b.paths.pem.clone() + ".candidate")).exists());
        assert!(!Path::new(&(b.paths.config.clone() + ".candidate")).exists());
        assert!(!Path::new(&(b.paths.config.clone() + ".previous")).exists());
    }

    #[test]
    fn a_failed_sighup_restores_the_previous_config() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(true);
        let (b, mut host) = adopted(dir.path(), &c);
        let (config_before, pem_before) = (
            fs::read_to_string(&b.paths.config).unwrap(),
            fs::read_to_string(&b.paths.pem).unwrap(),
        );
        host.reload = Err("systemctl exited with 1".into());
        let mut rotated = c.clone();
        rotated.websocket.as_mut().unwrap().certificate = CERT.replace("publicleaf", "newleaf");
        let b = Broker {
            config: Some(rotated),
            ..b
        };
        let error = apply(&b, &host).unwrap_err();
        assert!(
            error.message().contains("the previous config is back"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&b.paths.config).unwrap(), config_before);
        assert_eq!(fs::read_to_string(&b.paths.pem).unwrap(), pem_before);
    }

    /// `nats-server` refuses to reload other callout users, so the Hub's rotation restarts the broker, only then, and a
    /// restart that fails brings the broker back on the config it ran.
    #[test]
    fn a_rotated_hub_user_restarts_the_running_broker_and_a_failed_restart_restores_it() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = config(true);
        let (b, mut host) = adopted(dir.path(), &legacy);
        let before = fs::read_to_string(&b.paths.config).unwrap();
        let mut both = legacy.clone();
        both.authorization.former = both.authorization.hub.replace("UHUB".into());
        let b = Broker {
            config: Some(both.clone()),
            ..b
        };
        host.restart_error
            .replace(Some("systemctl exited with 1".into()));
        let error = apply(&b, &host).unwrap_err();
        assert!(
            error.message().contains("the previous config is back"),
            "{error}"
        );
        assert_eq!(fs::read_to_string(&b.paths.config).unwrap(), before);
        assert_eq!(host.called("restart"), 2);

        assert!(apply(&b, &host).unwrap());
        assert_eq!((host.called("restart"), host.called("sighup")), (3, 0));
        let text = fs::read_to_string(&b.paths.config).unwrap();
        assert!(text.contains("auth_users: [ UHUB, UGATEWAY ]"), "{text}");

        assert!(!Path::new(&restart_mark(&b.paths)).exists());

        // A role cut off before the restart finds matching files, and restarts the broker all the same, once.
        host.observed.config = Some(text.clone());
        fs::write(restart_mark(&b.paths), "").unwrap();
        assert!(apply(&b, &host).unwrap());
        assert_eq!(host.called("restart"), 4);
        assert!(!apply(&b, &host).unwrap());
        assert_eq!((host.called("restart"), host.called("sighup")), (4, 0));

        // Retiring the former user restarts it once more. A broker that admits none of the Hub's users is not its own.
        let mut hub = both;
        hub.authorization.former = None;
        let mut o = running(&hub);
        o.config = Some(text);
        let paths = Paths::default();
        let plan = decide(&hub, &paths, &o).unwrap();
        assert!(plan.restart);
        o.config = Some(before);
        let error = decide(&hub, &paths, &o).unwrap_err();
        assert!(error.message().contains("a user of the Hub"), "{error}");
    }

    #[test]
    fn refusals_change_nothing_on_the_host() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(true);
        // Another pinned binary than this agent verifies.
        let mut other = c.clone();
        other.server.sha256 = "0".repeat(64);
        let (b, host) = adopted(dir.path(), &c);
        let error = apply(
            &Broker {
                config: Some(other),
                ..b.clone()
            },
            &host,
        )
        .unwrap_err();
        assert_eq!(error.code(), "role.prerequisite_conflict");
        assert!(host.calls.borrow().is_empty(), "{:?}", host.calls.borrow());

        // Another store than the canonical one.
        let mut moved = c.clone();
        moved.store_dir = "/srv/nats".into();
        let error = apply(
            &Broker {
                config: Some(moved),
                ..b.clone()
            },
            &host,
        )
        .unwrap_err();
        assert_eq!(error.code(), "role.prerequisite_conflict");

        // No config from the Hub yet.
        let error = apply(
            &Broker {
                config: None,
                ..b.clone()
            },
            &host,
        )
        .unwrap_err();
        assert_eq!(error.code(), "role.prerequisite_conflict");

        // A running broker on another binary needs a restart: refused before any file is written.
        let mut host = Fake::new(host.observed.clone());
        host.exe = "older".into();
        let mut rotated = c.clone();
        rotated.websocket.as_mut().unwrap().certificate = CERT.replace("publicleaf", "newleaf");
        let error = apply(
            &Broker {
                config: Some(rotated),
                ..b.clone()
            },
            &host,
        )
        .unwrap_err();
        assert_eq!(error.code(), "role.prerequisite_conflict");
        assert!(error.message().contains("needs a restart"), "{error}");
        assert_eq!(host.called("write"), 0);
        assert_eq!(host.called("sighup"), 0);
    }

    #[test]
    fn a_fresh_host_gets_its_folders_unit_and_config_then_one_start() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(false);
        let b = broker(dir.path(), c.clone());
        let host = Fake::new(Observed::default());
        assert!(apply(&b, &host).unwrap());
        assert_eq!(host.called("mkdir"), 2);
        assert_eq!(host.called("daemon-reload"), 1);
        assert_eq!(host.called("start"), 1);
        assert_eq!(host.called("sighup"), 0);
        assert_eq!(
            fs::read_to_string(&b.paths.config).unwrap(),
            config_text(&c, &b.paths.pem, None)
        );
        assert!(!Path::new(&b.paths.pem).exists());
        assert_eq!(
            host.owners.borrow()[&b.paths.unit_file],
            ("root:root".to_owned(), 0o644)
        );
    }

    #[test]
    fn the_config_reader_follows_includes_and_finds_store_identity_and_authorization() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("nats.conf"),
            "# store_dir: /wrong\nserver_name: hub\nlisten: 0.0.0.0:4222\njetstream { store_dir: \"/var/lib/nats\" }\ninclude nats-auth.conf\n",
        )
        .unwrap();
        fs::write(
            dir.path().join("nats-auth.conf"),
            "authorization { auth_callout { issuer: AISSUER, account: ORBIT, auth_users: [ UGATEWAY ] } }\n",
        )
        .unwrap();
        let text = effective_config(&dir.path().join("nats.conf")).unwrap();
        assert_eq!(store_dir(&text).as_deref(), Some("/var/lib/nats"));
        assert_eq!(value_of(&text, "server_name").as_deref(), Some("hub"));
        assert_eq!(value_of(&text, "issuer").as_deref(), Some("AISSUER"));
        assert!(has_token(&text, "UGATEWAY") && !has_token(&text, "UGATE"));
        assert_eq!(
            config_arg(b"/opt/orbit-runtime/current/bin/nats-server\0-c\0/etc/nats/nats.conf\0"),
            Some("/etc/nats/nats.conf".into())
        );
        assert_eq!(
            config_arg(b"nats-server\0--config=/x.conf\0"),
            Some("/x.conf".into())
        );
    }

    #[test]
    fn listeners_and_their_owners_come_from_proc() {
        let proc = tempfile::tempdir().unwrap();
        fs::create_dir_all(proc.path().join("net")).unwrap();
        // 10.44.0.9:4222 (LISTEN, inode 100), 0.0.0.0:4223 (LISTEN, inode 200), an established socket.
        fs::write(
            proc.path().join("net/tcp"),
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             0: 09002C0A:107E 00000000:0000 0A 00000000:00000000 00:00000000 00000000   0 0 100 1\n\
             1: 00000000:107F 00000000:0000 0A 00000000:00000000 00:00000000 00000000   0 0 200 1\n\
             2: 09002C0A:107E 0A002C0A:D431 01 00000000:00000000 00:00000000 00000000   0 0 300 1\n",
        )
        .unwrap();
        // [::ffff:10.44.0.9]:4224 (inode 400).
        fs::write(
            proc.path().join("net/tcp6"),
            "  sl  local_address rem_address st\n\
             0: 0000000000000000FFFF000009002C0A:1080 00000000000000000000000000000000:0000 0A 0:0 0:0 0 0 0 400 1\n",
        )
        .unwrap();
        for (pid, inode) in [(41, 100), (77, 200), (41, 400)] {
            let fd = proc.path().join(format!("{pid}/fd"));
            fs::create_dir_all(&fd).unwrap();
            std::os::unix::fs::symlink(format!("socket:[{inode}]"), fd.join(inode.to_string()))
                .unwrap();
        }
        let mut c = config(true);
        c.websocket.as_mut().unwrap().listen = "10.44.0.9:4223".parse().unwrap();
        let missing = proc.path().join("missing").to_str().unwrap().to_owned();
        let o = observe_with(
            &listeners(&c).iter().map(SocketAddr::port).collect(),
            &Paths {
                etc: missing.clone(),
                config: missing.clone(),
                pem: missing.clone(),
                unit_file: missing.clone(),
                store: missing,
            },
            proc.path(),
            Some(41),
        )
        .unwrap();
        assert_eq!(
            o.listeners,
            BTreeSet::from([
                "10.44.0.9:4222".parse().unwrap(),
                "10.44.0.9:4224".parse().unwrap()
            ])
        );
        assert_eq!(o.foreign, vec![("0.0.0.0:4223".parse().unwrap(), Some(77))]);
        assert_eq!(o.store_owner, None);
    }

    /// The broker unit as the handoff drives it: records each call, links the unit file to `/dev/null` on mask, and
    /// stops a real child process on stop so the fence's wait for exit is real.
    pub(crate) struct FakeService {
        pub unit_file: String,
        pub child: std::sync::Mutex<Option<std::process::Child>>,
        pub running: std::sync::Mutex<Option<u32>>,
        pub calls: std::sync::Mutex<Vec<String>>,
        /// Whether stop ends the process.
        pub stop_kills: bool,
    }

    impl FakeService {
        pub(crate) fn new(unit_file: &str) -> Self {
            Self {
                unit_file: unit_file.into(),
                child: std::sync::Mutex::new(None),
                running: std::sync::Mutex::new(None),
                calls: std::sync::Mutex::default(),
                stop_kills: true,
            }
        }

        /// A running broker: a real `sleep` the stop ends.
        pub(crate) fn running(unit_file: &str) -> Self {
            let service = Self::new(unit_file);
            let child = std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap();
            *service.running.lock().unwrap() = Some(child.id());
            *service.child.lock().unwrap() = Some(child);
            service
        }

        pub(crate) fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn call(&self, what: &str) {
            self.calls.lock().unwrap().push(what.into());
        }
    }

    impl Drop for FakeService {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.lock().unwrap().take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    impl Service for FakeService {
        fn unit_pid(&self) -> Result<Option<u32>, String> {
            Ok(*self.running.lock().unwrap())
        }
        fn unit_mask(&self) -> Result<(), String> {
            self.call("mask");
            let _ = fs::remove_file(&self.unit_file);
            std::os::unix::fs::symlink("/dev/null", &self.unit_file).map_err(|e| e.to_string())
        }
        fn unit_unmask(&self) -> Result<(), String> {
            self.call("unmask");
            if fs::read_link(&self.unit_file).is_ok() {
                fs::remove_file(&self.unit_file).map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        fn unit_stop(&self) -> Result<(), String> {
            self.call("stop");
            if self.stop_kills {
                if let Some(child) = self.child.lock().unwrap().as_mut() {
                    // SIGTERM, as systemd stops it; the fence must still wait for the exit itself.
                    std::process::Command::new("kill")
                        .arg(child.id().to_string())
                        .status()
                        .unwrap();
                }
                *self.running.lock().unwrap() = None;
            }
            Ok(())
        }
        fn unit_reload(&self) -> Result<(), String> {
            self.call("daemon-reload");
            Ok(())
        }
        fn unit_start(&self) -> Result<(), String> {
            self.call("start");
            if masked(&Paths {
                unit_file: self.unit_file.clone(),
                ..Paths::default()
            }) {
                return Err(format!("{UNIT} is masked"));
            }
            *self.running.lock().unwrap() = Some(4242);
            Ok(())
        }
        fn wait_exit(&self, pid: u32, budget: std::time::Duration) -> Result<(), String> {
            self.call("wait-exit");
            wait_exit(pid, budget)?;
            self.call("exited");
            Ok(())
        }
        fn own_store(&self, path: &Path) -> Result<(), String> {
            self.call(&format!(
                "own {}",
                path.file_name().unwrap().to_string_lossy()
            ));
            Ok(())
        }
    }

    pub(crate) const OP: Uuid = Uuid::from_u128(0x3a4a);

    pub(crate) fn step() -> BrokerHandoffStep {
        BrokerHandoffStep {
            operation_id: OP,
            step_id: "relocate-nats:fence".into(),
        }
    }

    pub(crate) fn stage(side: BrokerHandoffSide) -> BrokerHandoffStage {
        BrokerHandoffStage {
            operation_id: OP,
            step_id: "relocate-nats:stage".into(),
            key: orbit_proto::hub_switch::HandoffKey::new(base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                orbit_agent::broker_handoff::transfer::test_support::KEY,
            )),
            deadline: Utc::now() + chrono::Duration::seconds(600),
            side,
        }
    }

    pub(crate) fn source_side() -> BrokerHandoffSide {
        BrokerHandoffSide::Source {
            listen: "127.0.0.1:4290".parse().unwrap(),
            puller: "127.0.0.2".parse().unwrap(),
        }
    }

    /// A fenced source in `dir`: a staged handoff, a running broker with a populated store, fenced.
    pub(crate) fn fenced_source(dir: &Path) -> (Paths, Handoff, FakeService) {
        let at = |name: &str| dir.join(name).to_str().unwrap().to_owned();
        let paths = Paths {
            etc: at("etc"),
            config: at("etc/nats.conf"),
            pem: at("etc/ws.pem"),
            unit_file: at("nats-server.service"),
            store: at("store"),
        };
        fs::create_dir_all(&paths.etc).unwrap();
        fs::write(
            &paths.unit_file,
            "[Service]\nExecStart=/opt/nats-server\nRestart=always\n",
        )
        .unwrap();
        fs::write(
            &paths.config,
            "server_name: \"hub-broker\"\nlisten: 10.6.0.1:4222\n",
        )
        .unwrap();
        orbit_agent::broker_handoff::transfer::test_support::populate(Path::new(&paths.store));
        let handoff = Handoff::new(dir.join("handoff"));
        handoff
            .save_stage(&stage(source_side()), Utc::now())
            .unwrap();
        let service = FakeService::running(&paths.unit_file);
        fence_source(
            &paths,
            &handoff,
            &step(),
            &service,
            std::time::Duration::from_secs(10),
        )
        .unwrap();
        (paths, handoff, service)
    }

    #[test]
    fn passive_install_leaves_the_broker_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let c = config(true);
        let b = broker(dir.path(), c.clone());
        let host = Fake::new(Observed::default());
        assert!(passive_install(&b, Some("hub-broker"), &host).unwrap());
        // Installed, validated and published, and never started or signalled.
        assert_eq!(host.called("start"), 0, "{:?}", host.calls.borrow());
        assert_eq!(host.called("sighup"), 0);
        assert_eq!(host.called("binary"), 1);
        assert_eq!(host.called("daemon-reload"), 1);
        assert_eq!(host.called("validate"), 1);
        let live = fs::read_to_string(&b.paths.config).unwrap();
        assert_eq!(live, config_text(&c, &b.paths.pem, Some("hub-broker")));
        assert!(
            live.starts_with("# Managed by Orbit.")
                && live.contains("server_name: \"hub-broker\"\n")
        );
        assert!(fs::read_to_string(&b.paths.pem).unwrap().contains(KEY_BODY));
        assert_eq!(fs::read_to_string(&b.paths.unit_file).unwrap(), b.unit);
        // The store is left to the import: never made empty here.
        assert!(!Path::new(&b.paths.store).exists());
        // Replaying changes nothing and still starts nothing.
        assert!(!passive_install(&b, Some("hub-broker"), &host).unwrap());
        assert_eq!(host.called("start"), 0);

        // A running broker or a store with data is never taken over.
        let (adopted_b, running) = adopted(&dir.path().join("x"), &c);
        let error = passive_install(&adopted_b, None, &running).unwrap_err();
        assert_eq!(error.code(), "role.prerequisite_conflict");
        let populated = tempfile::tempdir().unwrap();
        let b = broker(populated.path(), c);
        fs::create_dir_all(b.paths.store.clone() + "/jetstream").unwrap();
        let error = passive_install(&b, None, &Fake::new(Observed::default())).unwrap_err();
        assert!(error.message().contains("already holds data"), "{error}");
    }

    #[test]
    fn fence_masks_and_waits_for_exit() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, handoff, service) = fenced_source(dir.path());
        let calls = service.calls();
        assert_eq!(calls, ["mask", "stop", "wait-exit", "exited"], "{calls:?}");
        // Masked, not just disabled: the unit is a link to /dev/null, so Restart=always cannot bring it back.
        assert!(masked(&paths));
        assert!(handoff.marked(marker::FENCED));
        assert!(
            fs::read_to_string(handoff.dir().join(KEPT_UNIT_FILE))
                .unwrap()
                .contains("Restart=always")
        );
        // The process really exited before the fence returned.
        let pid = service.child.lock().unwrap().as_ref().unwrap().id();
        let mut child = service.child.lock().unwrap().take().unwrap();
        assert_eq!(
            child.try_wait().unwrap().map(|s| s.success()),
            Some(false),
            "pid {pid}"
        );
        assert_eq!(service.unit_start(), Err(format!("{UNIT} is masked")));
        // A replay changes nothing.
        let again = fence_source(
            &paths,
            &handoff,
            &step(),
            &service,
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        assert!(again.replay);

        // A process that does not exit fails the fence: nothing is exported from a store still in use.
        let dir = tempfile::tempdir().unwrap();
        let unit = dir.path().join("unit").to_str().unwrap().to_owned();
        let paths = Paths {
            unit_file: unit.clone(),
            store: dir.path().join("store").to_str().unwrap().into(),
            config: dir.path().join("nats.conf").to_str().unwrap().into(),
            ..Paths::default()
        };
        fs::write(&unit, "[Service]\n").unwrap();
        let handoff = Handoff::new(dir.path().join("handoff"));
        handoff
            .save_stage(&stage(source_side()), Utc::now())
            .unwrap();
        let mut stuck = FakeService::running(&unit);
        stuck.stop_kills = false;
        let err = fence_source(
            &paths,
            &handoff,
            &step(),
            &stuck,
            std::time::Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(err.contains("has not exited"), "{err}");
        let err = export_store(&paths, &handoff, &step(), &stuck).unwrap_err();
        assert!(err.contains("never copied"), "{err}");
        // A fence needs its stage, made while the old broker ran.
        let unstaged = Handoff::new(dir.path().join("none"));
        assert!(
            fence_source(
                &paths,
                &unstaged,
                &step(),
                &stuck,
                std::time::Duration::ZERO
            )
            .is_err()
        );
    }

    #[test]
    fn export_import_round_trip_keeps_streams_and_ack_floors() {
        use orbit_agent::broker_handoff::transfer::test_support::tree;
        let dir = tempfile::tempdir().unwrap();
        let (paths, handoff, service) = fenced_source(dir.path());
        let before = tree(Path::new(&paths.store));
        let manifest = export_store(&paths, &handoff, &step(), &service).unwrap();
        assert_eq!(manifest.server_name.as_deref(), Some("hub-broker"));
        let names: Vec<_> = manifest
            .streams
            .iter()
            .map(|s| (s.stream.as_str(), s.consumers.clone()))
            .collect();
        assert_eq!(
            names,
            [
                ("EMPTY", vec![]),
                ("KV_presence", vec!["watch".to_owned()]),
                ("ORDERS", vec!["node-a".to_owned()]),
            ]
        );
        // A replay answers the same export.
        assert_eq!(
            export_store(&paths, &handoff, &step(), &service).unwrap(),
            manifest
        );

        // The destination, passive and stopped, imports the archive into an absent store.
        let dest = tempfile::tempdir().unwrap();
        let dest_paths = Paths {
            store: dest.path().join("nats").to_str().unwrap().into(),
            unit_file: dest.path().join("unit").to_str().unwrap().into(),
            ..Paths::default()
        };
        let dest_handoff = Handoff::new(dest.path().join("handoff"));
        let destination = BrokerHandoffSide::Destination {
            source: "127.0.0.1:4290".parse().unwrap(),
            certificate_sha256: "a".repeat(64),
        };
        dest_handoff
            .save_stage(&stage(destination), Utc::now())
            .unwrap();
        let dest_service = FakeService::new(&dest_paths.unit_file);
        // Activation before the import is refused: the broker stays stopped.
        assert!(activate_broker(&dest_handoff, &step(), &dest_service, Utc::now()).is_err());
        assert!(
            import_store(
                &dest_paths,
                &dest_handoff,
                &step(),
                &handoff.archive(),
                &manifest,
                &dest_service
            )
            .unwrap()
        );
        // Every stream, KV bucket, sequence block and consumer state (ack floor, pending), byte and mode for byte.
        assert_eq!(tree(Path::new(&dest_paths.store)), before);
        assert!(
            fs::read_to_string(
                dest.path()
                    .join("nats/jetstream/ORBIT/streams/ORDERS/obs/node-a/o.dat")
            )
            .unwrap()
            .contains("ack_floor=41 pending=42,43")
        );
        assert_eq!(dest_service.calls(), ["own store"]);
        // No staging is left beside the store.
        let left: Vec<_> = fs::read_dir(dest.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            left.iter().all(|name| !name.starts_with(".nats-import")),
            "{left:?}"
        );
        assert!(
            !import_store(
                &dest_paths,
                &dest_handoff,
                &step(),
                &handoff.archive(),
                &manifest,
                &dest_service
            )
            .unwrap(),
            "a replay imports nothing"
        );
        // Only now does the broker start, after recording that the destination accepts writes.
        assert!(activate_broker(&dest_handoff, &step(), &dest_service, Utc::now()).unwrap());
        assert!(dest_handoff.marked(marker::ACCEPTED));
        assert_eq!(
            dest_service.calls().last().map(String::as_str),
            Some("start")
        );

        // Unrelated data is never overwritten: an import into a store that holds data is refused.
        let other = tempfile::tempdir().unwrap();
        let other_paths = Paths {
            store: other.path().join("nats").to_str().unwrap().into(),
            ..dest_paths.clone()
        };
        fs::create_dir_all(other.path().join("nats")).unwrap();
        fs::write(other.path().join("nats/unrelated"), "keep").unwrap();
        let other_handoff = Handoff::new(other.path().join("handoff"));
        other_handoff
            .save_stage(
                &stage(BrokerHandoffSide::Destination {
                    source: "127.0.0.1:4290".parse().unwrap(),
                    certificate_sha256: "a".repeat(64),
                }),
                Utc::now(),
            )
            .unwrap();
        let err = import_store(
            &other_paths,
            &other_handoff,
            &step(),
            &handoff.archive(),
            &manifest,
            &FakeService::new(&dest_paths.unit_file),
        )
        .unwrap_err();
        assert!(err.contains("never overwrites"), "{err}");
        assert_eq!(
            fs::read_to_string(other.path().join("nats/unrelated")).unwrap(),
            "keep"
        );

        // Retiring the source removes the staged archive and keeps it masked.
        assert!(retire_source(&paths, &handoff, &step(), &service).unwrap());
        assert!(!handoff.archive().exists() && masked(&paths));
    }

    #[test]
    fn a_fenced_source_restarts_only_until_its_archive_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let (paths, handoff, service) = fenced_source(dir.path());
        assert_eq!(handoff.source_restart(), SourceRestart::Allowed);
        // The export is served: the destination may accept writes, so the source never restarts.
        let export = SourceExport::new(handoff.clone());
        orbit_agent::broker_handoff::transfer::Exported::serving(&export).unwrap();
        assert!(matches!(
            restart_fenced_source(&paths, &handoff, &service).unwrap(),
            SourceRestart::Forbidden(_)
        ));
        assert!(!service.calls().contains(&"start".to_owned()));

        // Before any byte left, a rollback restarts it and revokes the export first.
        let dir = tempfile::tempdir().unwrap();
        let (paths, handoff, service) = fenced_source(dir.path());
        assert_eq!(
            restart_fenced_source(&paths, &handoff, &service).unwrap(),
            SourceRestart::Allowed
        );
        assert!(!masked(&paths));
        assert!(
            fs::read_to_string(&paths.unit_file)
                .unwrap()
                .contains("Restart=always")
        );
        assert_eq!(service.calls()[4..], ["unmask", "daemon-reload", "start"]);
        let export = SourceExport::new(handoff.clone());
        assert!(orbit_agent::broker_handoff::transfer::Exported::serving(&export).is_err());
        assert_eq!(
            restart_fenced_source(&paths, &handoff, &service).unwrap(),
            SourceRestart::NotFenced
        );
    }

    /// Serves a cut archive on the first transfer and the whole one afterwards, as a dropped WireGuard connection.
    struct CutOnce {
        source: SourceExport,
        cut: std::path::PathBuf,
        served: std::sync::Mutex<usize>,
    }

    impl orbit_agent::broker_handoff::transfer::Exported for CutOnce {
        fn exported(&self) -> Option<(BrokerManifest, std::path::PathBuf)> {
            let (manifest, archive) = self.source.exported()?;
            let first = *self.served.lock().unwrap() == 0;
            Some((manifest, if first { self.cut.clone() } else { archive }))
        }
        fn serving(&self) -> Result<(), String> {
            *self.served.lock().unwrap() += 1;
            self.source.serving()
        }
        fn accepted(&self) -> Result<(), String> {
            self.source.accepted()
        }
        fn done(&self) -> bool {
            self.source.done()
        }
    }

    #[test]
    fn a_cut_transfer_is_pulled_again_and_the_destination_activates() {
        use orbit_agent::broker_handoff::transfer::{self, test_support::tree};
        let dir = tempfile::tempdir().unwrap();
        let (paths, handoff, service) = fenced_source(dir.path());
        let before = tree(Path::new(&paths.store));
        export_store(&paths, &handoff, &step(), &service).unwrap();
        let whole = fs::read(handoff.archive()).unwrap();
        let cut = dir.path().join("cut.bin");
        fs::write(&cut, &whole[..whole.len() / 2]).unwrap();

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let identity = transfer::Identity::generate(addr.ip()).unwrap();
        let fingerprint = identity.fingerprint().unwrap();
        let exported = CutOnce {
            source: SourceExport::new(handoff.clone()),
            cut,
            served: std::sync::Mutex::new(0),
        };
        let serve = transfer::Serve {
            operation: OP,
            key: zeroize::Zeroizing::new(transfer::test_support::KEY),
            puller: "127.0.0.1".parse().unwrap(),
            deadline: Utc::now() + chrono::Duration::seconds(60),
            identity,
        };
        let server = std::thread::spawn(move || {
            transfer::serve(listener, &serve, &exported).map(|()| *exported.served.lock().unwrap())
        });

        let dest = tempfile::tempdir().unwrap();
        let dest_paths = Paths {
            store: dest.path().join("nats").to_str().unwrap().into(),
            unit_file: dest.path().join("unit").to_str().unwrap().into(),
            ..Paths::default()
        };
        let dest_handoff = Handoff::new(dest.path().join("handoff"));
        let side = BrokerHandoffSide::Destination {
            source: addr,
            certificate_sha256: fingerprint,
        };
        dest_handoff.save_stage(&stage(side), Utc::now()).unwrap();
        let dest_service = FakeService::new(&dest_paths.unit_file);
        // The first transfer is cut after the source marked it served: only a retry recovers the fleet's broker.
        receive(&dest_paths, &dest_handoff, &step(), &dest_service).unwrap();
        assert_eq!(
            server.join().unwrap().unwrap(),
            2,
            "the archive was served twice"
        );
        assert_eq!(tree(Path::new(&dest_paths.store)), before);
        assert!(dest_handoff.marked(marker::IMPORTED) && dest_handoff.marked(marker::ACCEPTED));
        assert_eq!(dest_service.calls(), ["own store", "start"]);
        // The source heard that the destination accepts writes, and never restarts.
        assert!(handoff.marked(marker::ACCEPTED));
        assert!(matches!(
            handoff.source_restart(),
            SourceRestart::Forbidden(_)
        ));
    }

    #[test]
    fn inspect_reports_public_facts_and_never_the_pem_key_or_secret_args() {
        let root = tempfile::tempdir().unwrap();
        let proc = root.path().join("proc");
        fs::create_dir_all(proc.join("net")).unwrap();
        fs::write(
            proc.join("net/tcp"),
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             0: 09002C0A:107E 00000000:0000 0A 00000000:00000000 00:00000000 00000000   0 0 100 1\n",
        )
        .unwrap();
        fs::create_dir_all(proc.join("41/fd")).unwrap();
        std::os::unix::fs::symlink("socket:[100]", proc.join("41/fd/3")).unwrap();
        let binary = root.path().join("nats-server");
        fs::write(&binary, b"binary").unwrap();
        std::os::unix::fs::symlink(&binary, proc.join("41/exe")).unwrap();
        let conf = root.path().join("nats.conf");
        let pem = root.path().join("ws.pem");
        fs::write(
            proc.join("41/cmdline"),
            format!(
                "nats-server\0-c\0{}\0--pass\0hunter2-secret\0--auth=tok-secret\0",
                conf.display()
            ),
        )
        .unwrap();
        let cert = "-----BEGIN CERTIFICATE-----\nPUBLIC\n-----END CERTIFICATE-----";
        fs::write(
            &pem,
            format!("{cert}\n-----BEGIN PRIVATE KEY-----\nKEYBYTES\n-----END PRIVATE KEY-----\n"),
        )
        .unwrap();
        let mut c = config(true);
        let former = "UA6KOMQ67XOE3FHE37W4OXADVXVYISBNLTBUT2LSY5VFKAIJ7CRDR2RZ";
        c.authorization.hub = Some(former.into());
        fs::write(
            &conf,
            config_text(&c, pem.to_str().unwrap(), Some("hub-broker")),
        )
        .unwrap();
        let unit_file = root.path().join("nats-server.service");
        fs::write(
            &unit_file,
            format!(
                "[Service]\nExecStart={} -c {}\n",
                binary.display(),
                conf.display()
            ),
        )
        .unwrap();
        let paths = Paths {
            config: conf.display().to_string(),
            unit_file: unit_file.display().to_string(),
            store: root.path().join("store").display().to_string(),
            ..Paths::default()
        };
        let got = inspect_with(
            &BrokerInspect {
                ports: vec![4222, 4223],
            },
            &paths,
            &proc,
            Some(41),
        )
        .unwrap();
        assert_eq!(got.exec_start.as_deref(), binary.to_str());
        assert_eq!(got.executable.as_deref(), binary.to_str());
        assert_eq!(
            got.executable_sha256,
            Some(orbit_proto::pki::sha256_hex(b"binary"))
        );
        assert_eq!(got.config_path.as_deref(), conf.to_str());
        assert_eq!(got.server_name.as_deref(), Some("hub-broker"));
        assert!(got.jetstream);
        assert_eq!(got.store_dir.as_deref(), Some(STORE_DIR));
        assert_eq!(got.issuer.as_deref(), Some("AISSUER"));
        assert_eq!(got.users, vec![former.to_owned()]);
        assert_eq!(got.websocket_cert_file.as_deref(), pem.to_str());
        assert_eq!(
            got.websocket_certificate_sha256,
            Some(orbit_proto::pki::sha256_hex(cert.as_bytes()))
        );
        assert_eq!(got.listeners, vec!["10.44.0.9:4222".parse().unwrap()]);
        assert!(got.foreign.is_empty());
        let json = serde_json::to_string(&got).unwrap();
        for secret in ["hunter2", "tok-secret", "KEYBYTES", "PRIVATE KEY", "PUBLIC"] {
            assert!(!json.contains(secret), "{secret} leaked: {json}");
        }
        assert!(
            got.args.contains(&"--auth=[REDACTED]".to_owned()),
            "{:?}",
            got.args
        );
    }

    /// A legacy Hub's unit runs `<runtime>/current/bin/nats-server`, `current` being a symlink to a release: the
    /// inspection resolves it as the kernel names the running executable.
    #[test]
    fn inspect_resolves_a_symlinked_runtime_release_in_exec_start() {
        let root = tempfile::tempdir().unwrap();
        let release = root.path().join("runtime/2026.12.1/bin");
        fs::create_dir_all(&release).unwrap();
        let binary = release.join("nats-server");
        fs::write(&binary, b"binary").unwrap();
        let current = root.path().join("runtime/current");
        std::os::unix::fs::symlink(root.path().join("runtime/2026.12.1"), &current).unwrap();
        let unit_file = root.path().join("nats-server.service");
        let literal = current.join("bin/nats-server");
        fs::write(
            &unit_file,
            format!("[Service]\nExecStart={} -c {CONFIG}\n", literal.display()),
        )
        .unwrap();
        let proc = root.path().join("proc");
        fs::create_dir_all(proc.join("net")).unwrap();
        fs::write(proc.join("net/tcp"), "  sl  local_address\n").unwrap();
        fs::create_dir_all(proc.join("41/fd")).unwrap();
        std::os::unix::fs::symlink(&binary, proc.join("41/exe")).unwrap();
        let paths = Paths {
            unit_file: unit_file.display().to_string(),
            config: root.path().join("absent.conf").display().to_string(),
            store: root.path().join("store").display().to_string(),
            ..Paths::default()
        };
        let got = inspect_with(
            &BrokerInspect { ports: vec![4222] },
            &paths,
            &proc,
            Some(41),
        )
        .unwrap();
        let real = fs::canonicalize(&binary).unwrap().display().to_string();
        assert_eq!(got.exec_start.as_deref(), literal.to_str());
        assert_eq!(got.exec_start_resolved.as_deref(), Some(real.as_str()));
        assert_eq!(got.executable, got.exec_start_resolved);
    }
}
