//! The `nats` role: the fleet's NATS broker on the node that holds it.
//!
//! The Hub sends the broker's whole configuration ([`BrokerConfig`]) in the sealed `role.add` and `node.converge`
//! orders of the `nats` node. The role runs it as `nats-server.service` from the pinned `nats-server` release, and
//! keeps nats-server's own names (the `nats` user, `/etc/nats`, the JetStream store [`STORE_DIR`]), which the Hub's
//! broker already uses. A broker that already runs under them is adopted in place.
//!
//! The agent reaches its own orders through this broker, so the role never restarts a running one. One
//! [`Step::NatsBroker`] carries the whole role, in this order:
//!
//! 1. Refuse with `role.prerequisite_conflict`, before anything changes, when the Hub pins another `nats-server`
//!    than this agent verifies, or another store than [`STORE_DIR`].
//! 2. Read the host: the unit, its main process and the config it reads, its listeners and any other process on
//!    the broker's ports, and the store's owner. [`decide`] refuses with `role.prerequisite_conflict` a foreign
//!    unit or port owner, a store owned by someone else, and any change a running broker takes only on a restart: a
//!    listener, its JetStream store, its config file or its authorization issuer.
//! 3. Install the pinned binary from its SHA-256-checked archive. A running broker must run that same binary
//!    (compared by SHA-256), or the role refuses: a new binary needs a restart.
//! 4. Make the config folder and the store only when missing. An existing store is never moved, wiped, chowned or
//!    made again.
//! 5. Stage the candidate config (and the WebSocket leaf's PEM) beside the live files and check it with
//!    `nats-server -t -c <candidate>`. A failed check leaves the live files alone. Otherwise the live files are kept
//!    as `.previous`, the candidate replaces them, and a running broker gets SIGHUP; a stopped one starts. When the
//!    signal or the start fails, the previous files come back. Unchanged files send no signal.
//!
//! The leaf's private key stays in [`orbit_proto::nats::Secret`]: plans, reports and errors show at most its
//! SHA-256, and the PEM is written `0640 root:nats`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use orbit_proto::ActionError;
use orbit_proto::nats::{BrokerConfig, NATS_SERVER_VERSION, STORE_DIR, Secret, ServerBinary};
use orbit_proto::rpc::{BrokerInspect, BrokerInspection};

use super::{Owned, Settings, Step, prerequisites::conflict, render};

const UNIT_TEMPLATE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/systemd/nats-server.service"
));

/// The broker's unit, named as nats-server names it.
pub const UNIT: &str = "nats-server.service";
/// The user and group the broker runs as.
pub const USER: &str = "nats";
/// The broker's config folder, file and WebSocket leaf PEM.
pub const ETC: &str = "/etc/nats";
pub const CONFIG: &str = "/etc/nats/nats.conf";
pub const PEM: &str = "/etc/nats/ws.pem";

/// The live files the role writes and the store it keeps. Tests point them at a scratch folder.
#[derive(Debug, Clone, PartialEq)]
pub struct Paths {
    pub etc: String,
    pub config: String,
    pub pem: String,
    pub unit_file: String,
    pub store: String,
}

impl Default for Paths {
    fn default() -> Self {
        Self {
            etc: ETC.into(),
            config: CONFIG.into(),
            pem: PEM.into(),
            unit_file: super::check::unit_file(UNIT),
            store: STORE_DIR.into(),
        }
    }
}

/// What [`Step::NatsBroker`] carries out.
#[derive(Clone, PartialEq)]
pub struct Broker {
    /// The Hub's config, `None` when it sent none (the node has no WireGuard address yet).
    pub config: Option<BrokerConfig>,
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
/// SHA-256 of its certificate and key, while neither PEM ever appears.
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
            )
        });
        f.debug_struct("Broker")
            .field("config", &config)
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
        let version = NATS_SERVER_VERSION;
        let binary = format!("{}/nats-server/{version}/nats-server", s.opt());
        let paths = Paths::default();
        Self {
            config: s.broker.clone(),
            unit: render(
                UNIT_TEMPLATE,
                &[("binary", &binary), ("config", &paths.config)],
            ),
            binary,
            archive: format!("{}/nats-server-v{version}-linux-amd64.tar.gz", s.cache()),
            source: format!("nats-server-v{version}-linux-amd64/nats-server"),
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

pub fn install(s: &Settings) -> Vec<Step> {
    vec![Step::NatsBroker(Box::new(Broker::of(s)))]
}

/// What the role reads from the host before it changes anything.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Observed {
    /// The unit file at [`Paths::unit_file`], when present.
    pub unit_file: Option<String>,
    /// The unit's live main process.
    pub main_pid: Option<u32>,
    /// The config file the main process was started with (`-c`/`--config`).
    pub config_arg: Option<String>,
    /// The live config at [`Paths::config`] with its includes, when present.
    pub config: Option<String>,
    /// The TCP listeners of the main process.
    pub listeners: BTreeSet<SocketAddr>,
    /// Listeners on the broker's ports held by another process (`None` when no process here holds the socket).
    pub foreign: Vec<(SocketAddr, Option<u32>)>,
    /// The owner of an existing store folder.
    pub store_owner: Option<String>,
}

/// What [`decide`] allows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    /// The running broker to adopt in place; `None` when no broker runs and the role starts one.
    pub running: Option<u32>,
    /// The broker's existing `server_name`, kept so its identity and JetStream placement stay.
    pub server_name: Option<String>,
}

/// The listeners the Hub's config asks for.
fn listeners(config: &BrokerConfig) -> BTreeSet<SocketAddr> {
    let mut out = BTreeSet::from([config.listen]);
    out.extend(config.websocket.as_ref().map(|ws| ws.listen));
    out
}

/// Refuses a config this agent does not run before the host is read.
fn check_config(config: &BrokerConfig) -> Result<(), ActionError> {
    let pinned = ServerBinary::pinned();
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
    if value_of(text, "issuer").as_deref() != Some(auth.issuer.as_str())
        || !has_token(text, &auth.gateway)
    {
        return Err(conflict(
            "the running broker's authorization does not admit the fleet's issuer and Gateway user",
        ));
    }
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
    /// SIGHUP to the unit's main process: the only way the role changes a running broker.
    fn reload(&self) -> Result<(), String>;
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
    check_config(config)?;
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
    let published = publish(b, config, &plan, host)?;
    if !published && plan.running.is_none() {
        host.start()?;
        changed = true;
    } else if plan.running.is_some() {
        // Enables a running unit; it keeps running.
        host.start()?;
    }
    Ok(changed || published)
}

/// Stages, checks and publishes the config and PEM, then reloads a running broker with SIGHUP or starts a stopped
/// one. Restores the previous files when that fails. Returns whether the files changed.
fn publish(
    b: &Broker,
    config: &BrokerConfig,
    plan: &Plan,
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
        match plan.running {
            Some(_) => host.reload(),
            None => host.start(),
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
        return Err(
            format!("publish the broker config: {error}; the previous config is back").into(),
        );
    }
    Ok(true)
}

/// The value of the first `key` in nats-server config text: `key: value`, `key = value` or `key value`, quoted or
/// bare. Comments (`#`, `//`) are skipped.
fn value_of(text: &str, key: &str) -> Option<String> {
    for line in text.lines() {
        let line = strip_comment(line);
        let mut from = 0;
        while let Some(at) = line[from..].find(key).map(|at| at + from) {
            from = at + key.len();
            let before = line[..at].chars().next_back();
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let rest = &line[from..];
            if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let rest = rest
                .trim_start()
                .trim_start_matches([':', '='])
                .trim_start();
            let value = match rest.chars().next() {
                Some(q @ ('"' | '\'')) => rest[1..].split(q).next().unwrap_or(""),
                Some(_) => rest
                    .split(|c: char| c.is_whitespace() || matches!(c, ',' | '}' | ';' | ']'))
                    .next()
                    .unwrap_or(""),
                None => "",
            };
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

/// The JetStream store a config names (`store_dir`, or its `storedir` spelling).
fn store_dir(text: &str) -> Option<String> {
    value_of(text, "store_dir").or_else(|| value_of(text, "storedir"))
}

/// Whether `token` appears as a whole word outside comments.
fn has_token(text: &str, token: &str) -> bool {
    text.lines().any(|line| {
        let line = strip_comment(line);
        line.match_indices(token).any(|(at, _)| {
            let word = |c: char| c.is_alphanumeric() || c == '_';
            !line[..at].chars().next_back().is_some_and(word)
                && !line[at + token.len()..].chars().next().is_some_and(word)
        })
    })
}

fn strip_comment(line: &str) -> &str {
    let line = line.trim();
    if line.starts_with('#') || line.starts_with("//") {
        ""
    } else {
        line
    }
}

/// The config at `path` with each `include` line replaced by the file it names (relative to `path`'s folder).
fn effective_config(path: &Path) -> Option<String> {
    fn expand(path: &Path, depth: u8, out: &mut String) -> Option<()> {
        let text = fs::read_to_string(path).ok()?;
        for line in text.lines() {
            let included = strip_comment(line)
                .strip_prefix("include")
                .filter(|rest| rest.starts_with(char::is_whitespace))
                .map(|rest| rest.trim().trim_end_matches(';').trim_matches(['"', '\'']));
            match included {
                Some(name) if depth < 8 => {
                    let folder = path.parent().unwrap_or(Path::new("/"));
                    expand(&folder.join(name), depth + 1, out)?;
                }
                _ => {
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        Some(())
    }
    let mut out = String::new();
    expand(path, 0, &mut out).map(|()| out)
}

/// The `-c`/`--config` argument of a NUL-separated command line.
fn config_arg(cmdline: &[u8]) -> Option<String> {
    let args: Vec<String> = cmdline
        .split(|b| *b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect();
    args.iter()
        .enumerate()
        .find_map(|(i, arg)| match arg.as_str() {
            "-c" | "--config" | "-config" => args.get(i + 1).cloned(),
            other => other
                .strip_prefix("-c=")
                .or_else(|| other.strip_prefix("--config="))
                .map(str::to_owned),
        })
}

/// The listening TCP sockets in `/proc/net/tcp` (or `tcp6` with `v6`) text, with their inodes.
fn parse_listeners(text: &str, v6: bool) -> Vec<(SocketAddr, u64)> {
    const LISTEN: &str = "0A";
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if fields.len() < 10 || fields[3] != LISTEN {
                return None;
            }
            let (ip, port) = fields[1].split_once(':')?;
            let port = u16::from_str_radix(port, 16).ok()?;
            let word = |hex: &str| u32::from_str_radix(hex, 16).ok().map(u32::to_le_bytes);
            let ip = if v6 {
                if ip.len() != 32 {
                    return None;
                }
                let mut bytes = [0u8; 16];
                for (i, chunk) in bytes.chunks_mut(4).enumerate() {
                    chunk.copy_from_slice(&word(&ip[i * 8..i * 8 + 8])?);
                }
                let ip = Ipv6Addr::from(bytes);
                ip.to_ipv4_mapped().map_or(IpAddr::V6(ip), IpAddr::V4)
            } else {
                IpAddr::V4(Ipv4Addr::from(word(ip)?))
            };
            Some((SocketAddr::new(ip, port), fields[9].parse().ok()?))
        })
        .collect()
}

/// The process holding each socket inode in `wanted`, from the `fd` links under `proc_root`.
fn socket_owners(proc_root: &Path, wanted: &BTreeSet<u64>) -> std::io::Result<BTreeMap<u64, u32>> {
    let mut owners = BTreeMap::new();
    for pid_dir in super::proc_pids(proc_root)? {
        let Some(pid) = pid_dir
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Some(fds) = super::proc_entry(pid_dir.join("fd"), |dir| {
            fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()
        })?
        else {
            continue;
        };
        for fd in fds {
            let Ok(link) = fs::read_link(fd.path()) else {
                continue;
            };
            let inode = link
                .to_str()
                .and_then(|l| l.strip_prefix("socket:["))
                .and_then(|l| l.strip_suffix(']'))
                .and_then(|n| n.parse::<u64>().ok());
            if let Some(inode) = inode.filter(|i| wanted.contains(i)) {
                owners.insert(inode, pid);
            }
        }
    }
    Ok(owners)
}

/// Reads the host as [`Observed`] from `proc_root`, given the unit's main process.
fn observe_with(
    ports: &BTreeSet<u16>,
    paths: &Paths,
    proc_root: &Path,
    main_pid: Option<u32>,
) -> Result<Observed, String> {
    let mut sockets = Vec::new();
    for (file, v6) in [("net/tcp", false), ("net/tcp6", true)] {
        match fs::read_to_string(proc_root.join(file)) {
            Ok(text) => sockets.extend(parse_listeners(&text, v6)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && v6 => {}
            Err(e) => return Err(format!("read {}: {e}", proc_root.join(file).display())),
        }
    }
    let inodes = sockets.iter().map(|(_, inode)| *inode).collect();
    let owners = socket_owners(proc_root, &inodes).map_err(|e| format!("read sockets: {e}"))?;
    let mut observed = Observed {
        unit_file: fs::read_to_string(&paths.unit_file).ok(),
        main_pid,
        config_arg: main_pid
            .and_then(|pid| fs::read(proc_root.join(format!("{pid}/cmdline"))).ok())
            .and_then(|cmdline| config_arg(&cmdline)),
        config: effective_config(Path::new(&paths.config)),
        store_owner: match fs::metadata(&paths.store) {
            Ok(meta) if crate::executor::accounts::uid(USER) == Ok(meta.uid()) => {
                Some(USER.to_owned())
            }
            Ok(meta) => Some(format!("uid {}", meta.uid())),
            Err(_) => None,
        },
        ..Observed::default()
    };
    for (addr, inode) in sockets {
        let owner = owners.get(&inode).copied();
        if owner.is_some() && owner == main_pid {
            observed.listeners.insert(addr);
        } else if ports.contains(&addr.port()) {
            observed.foreign.push((addr, owner));
        }
    }
    Ok(observed)
}

/// Answers the Hub's installed-broker probe ([`BrokerInspect`]): the same host read as [`Host::observe`], plus the
/// running executable, its arguments and public config facts. Reads only; never signals, writes or starts anything.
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
    let ports = call.ports.iter().copied().collect();
    let o = observe_with(&ports, paths, proc_root, main_pid)?;
    let process = |entry: &str| main_pid.map(|pid| proc_root.join(format!("{pid}/{entry}")));
    let exe = process("exe");
    let text = o.config.as_deref().unwrap_or("");
    let websocket_cert_file = value_of(text, "cert_file");
    let exec_start = o.unit_file.as_deref().and_then(exec_program);
    Ok(BrokerInspection {
        unit: UNIT.to_owned(),
        exec_start_resolved: exec_start
            .as_deref()
            .and_then(|program| fs::canonicalize(program).ok())
            .map(|path| path.display().to_string()),
        exec_start,
        main_pid,
        executable: exe
            .as_ref()
            .and_then(|exe| fs::read_link(exe).ok())
            .map(|path| path.display().to_string()),
        executable_sha256: exe
            .and_then(|exe| orbit_agent_tools::agent_install::runtime::sha256_file(&exe).ok()),
        args: process("cmdline")
            .and_then(|cmdline| fs::read(cmdline).ok())
            .map(|cmdline| redacted_args(&cmdline))
            .unwrap_or_default(),
        config_path: o.config_arg,
        config_sha256: o
            .config
            .as_deref()
            .map(|text| orbit_proto::pki::sha256_hex(text.as_bytes())),
        server_name: value_of(text, "server_name"),
        jetstream: has_token(text, "jetstream"),
        store_dir: store_dir(text),
        store_owner: o.store_owner,
        issuer: value_of(text, "issuer"),
        users: nkey_users(text),
        websocket_certificate_sha256: websocket_cert_file
            .as_deref()
            .and_then(|path| fs::read_to_string(path).ok())
            .and_then(|pem| {
                first_certificate(&pem).map(|c| orbit_proto::pki::sha256_hex(c.as_bytes()))
            }),
        websocket_cert_file,
        listeners: o.listeners.into_iter().collect(),
        foreign: o.foreign.into_iter().map(|(addr, _)| addr).collect(),
    })
}

/// The program a unit file's `ExecStart=` runs.
fn exec_program(unit: &str) -> Option<String> {
    unit.lines()
        .filter_map(|line| line.trim().strip_prefix("ExecStart="))
        .find_map(|exec| {
            exec.trim_start_matches(['-', '@', '+', '!', ':'])
                .split_whitespace()
                .next()
                .map(str::to_owned)
        })
}

/// A NUL-separated command line with the value of each secret-bearing nats-server flag replaced.
fn redacted_args(cmdline: &[u8]) -> Vec<String> {
    const SECRET: &[&str] = &["--user", "--pass", "--auth", "--routes", "--cluster"];
    let mut out = Vec::new();
    let mut hide_next = false;
    for arg in cmdline.split(|b| *b == 0).filter(|a| !a.is_empty()) {
        let arg = String::from_utf8_lossy(arg);
        if std::mem::take(&mut hide_next) {
            out.push(orbit_redact::REDACTED.to_owned());
            continue;
        }
        let flag = arg.split_once('=').map_or(arg.as_ref(), |(flag, _)| flag);
        let secret = SECRET.iter().any(|s| flag == *s || flag == &s[1..]);
        match (secret, arg.split_once('=')) {
            (true, Some((flag, _))) => out.push(format!("{flag}={}", orbit_redact::REDACTED)),
            (true, None) => {
                hide_next = true;
                out.push(arg.into_owned());
            }
            (false, _) => out.push(orbit_redact::redact_credentials(&arg)),
        }
    }
    out
}

/// The nkey user public keys a config names: 56-character base32 words starting with `U`.
fn nkey_users(text: &str) -> Vec<String> {
    let users: BTreeSet<String> = text
        .lines()
        .map(strip_comment)
        .flat_map(|line| line.split(|c: char| !c.is_ascii_alphanumeric()))
        .filter(|word| {
            word.len() == 56
                && word.starts_with('U')
                && word
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || (b'2'..=b'7').contains(&b))
        })
        .map(str::to_owned)
        .collect();
    users.into_iter().collect()
}

/// The first certificate block of a PEM file that may also hold the key; the key is never returned.
fn first_certificate(pem: &str) -> Option<&str> {
    const END: &str = "-----END CERTIFICATE-----";
    let start = pem.find("-----BEGIN CERTIFICATE-----")?;
    let end = pem[start..].find(END)? + start + END.len();
    Some(&pem[start..end])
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

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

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
                gateway: "UGATEWAY".into(),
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
    fn decide_installs_on_an_empty_host_and_adopts_a_compatible_broker_keeping_its_identity() {
        let c = config(true);
        let p = Paths::default();
        assert_eq!(
            decide(&c, &p, &Observed::default()).unwrap(),
            Plan {
                running: None,
                server_name: None
            }
        );
        assert_eq!(
            decide(&c, &p, &running(&c)).unwrap(),
            Plan {
                running: Some(41),
                server_name: Some("hub-broker".into())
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
        let gateway = "UA6KOMQ67XOE3FHE37W4OXADVXVYISBNLTBUT2LSY5VFKAIJ7CRDR2RZ";
        c.authorization.gateway = gateway.into();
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
        assert_eq!(got.users, vec![gateway.to_owned()]);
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
