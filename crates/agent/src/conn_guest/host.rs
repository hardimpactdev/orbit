//! The host Node's own Conn Server, reached through its CLI.
//!
//! A Node may run one Conn Server for its user: a systemd unit on Linux, a launchd job on macOS. Orbit never installed
//! it, so the Orbit Agent finds it from what the host itself runs. The service's descriptor (the unit file or the job's
//! plist) names the binary, the account it runs as and how it names its state folder. The folder's `environment-id`
//! file says which Conn environment it serves, and every order names that environment: a Conn Server serving another one
//! is never touched.
//!
//! [`locate`] answers a [`HostConnServer`]; [`HostConnServer::cli`] runs its CLI as the Conn Server's account against its state
//! folder. Host session issuance ([`session_issue`]) and host self-registration ([`super::register`]) use them. No token enters a
//! command line, a log or an error.

use std::ffi::{CStr, CString};
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use orbit_command::BoundedCommand;
use serde::Deserialize;
use serde_json::Value;
use zeroize::Zeroizing;

use super::{Cli, issue_sealed, text};

/// Runs a located Conn Server's CLI with the given arguments and answers its standard output ([`HostConnServer::cli`] on a
/// live host).
pub type ConnServerCli<'a> =
    &'a dyn Fn(&HostConnServer, &[&str]) -> Result<Zeroizing<String>, String>;

/// The systemd unit a Linux host Conn Server runs as.
pub const SYSTEMD_UNIT: &str = "conn-server.service";
/// The launchd job labels a macOS host Conn Server runs as: Conn Server, Conn Server under its earlier label, then an upstream
/// server, whose CLI takes the same `auth session` commands.
pub const LAUNCHD_LABELS: [&str; 3] = [
    "dev.hardimpact.conn.server",
    "com.nckrtl.conn-server",
    "com.t3tools.t3code.service",
];
/// The file in a Conn Server's state folder that names its environment.
pub const ENVIRONMENT_ID_FILE: &str = "environment-id";
/// The prefix of the subject the Hub issues a held session under; 32 lowercase hex digits follow.
pub const ORBIT_HELD_PREFIX: &str = "orbit-held-";
/// How long one CLI call may take.
const CLI_LIMIT: Duration = Duration::from_secs(30);
/// The longest CLI answer read.
const CLI_OUTPUT_LIMIT: usize = 1024 * 1024;
/// The `PATH` the CLI runs with.
const CLI_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// A subject the Conn Server counts as held by the Orbit Hub: `orbit-held-` and 32 lowercase hex digits, as
/// `conn-server`'s `auth::is_hub_held_subject` reads it.
#[must_use]
pub fn orbit_held_subject(subject: &str) -> bool {
    subject.strip_prefix(ORBIT_HELD_PREFIX).is_some_and(|id| {
        id.len() == 32
            && id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// An environment id as the Hub and the Conn Server name it.
#[must_use]
pub fn environment_id(id: &str) -> bool {
    id.len() <= 128 && text(id)
}

/// An account on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

/// What a host Conn Server's service descriptor says, before any account or file on the host is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Descriptor {
    /// The unit file or plist it came from, for errors.
    pub source: PathBuf,
    /// The command the service runs, its program first.
    pub program: Vec<String>,
    /// The environment the service sets.
    pub environment: Vec<(String, String)>,
    /// The account the service runs as.
    pub user: RunAs,
}

/// Whose service a descriptor is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunAs {
    /// A per-user service (a systemd user unit or a launchd agent): the account owning it.
    Owner(Account),
    /// A system service naming its account (`User=`, `UserName`), or root when it names none.
    Named(Option<String>),
}

/// A host Conn Server found on this Node and verified to serve the environment an order named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConnServer {
    /// The descriptor it was found from.
    pub source: PathBuf,
    /// The binary the service runs, absolute.
    pub binary: PathBuf,
    /// The account the service runs as.
    pub account: Account,
    /// The Conn Server's state folder, absolute.
    pub state_dir: PathBuf,
    /// The environment its state folder names.
    pub environment_id: String,
    /// The descriptor's port or initial default. Linux registration resolves the
    /// running listener before using this field, since the default can be occupied.
    pub port: u16,
    /// The host its descriptor tells it to listen on, as written; `None` when it names none. macOS dials
    /// [`HostConnServer::address`]. Linux reads the running listener instead.
    pub listen_host: Option<String>,
}

/// What [`locate`] reads from the host. [`LiveHost`] reads the real one.
pub trait HostSystem {
    /// The descriptors of every host Conn Server installed on this Node; one that cannot be read is an `Err` naming it.
    fn descriptors(&self) -> Vec<Result<Descriptor, String>>;
    /// The account named `name`.
    ///
    /// # Errors
    /// No such account.
    fn account(&self, name: &str) -> Result<Account, String>;
    /// Whether `path` is an executable file.
    fn executable(&self, path: &Path) -> bool;
    /// The environment id in a state folder's [`ENVIRONMENT_ID_FILE`], `None` when there is none.
    ///
    /// # Errors
    /// The file exists but cannot be read.
    fn environment_id(&self, state_dir: &Path) -> Result<Option<String>, String>;
}

/// The host Conn Server on this Node that serves `environment`.
///
/// # Errors
/// - `conn.host_station_missing` when no host Conn Server is installed, or none can be resolved;
/// - `conn.environment_mismatch` when the installed Conn Servers serve other environments;
/// - `conn.host_station_ambiguous` when more than one serves it.
pub fn locate(host: &dyn HostSystem, environment: &str) -> Result<HostConnServer, String> {
    locate_with_scope(host, environment).map(|(conn_server, _)| conn_server)
}

/// As [`locate`], retaining which service manager owns the selected descriptor.
///
/// # Errors
/// The same environment and discovery errors as [`locate`].
pub fn locate_with_scope(
    host: &dyn HostSystem,
    environment: &str,
) -> Result<(HostConnServer, RunAs), String> {
    if !environment_id(environment) {
        return Err("params: environment_id is not valid".into());
    }
    let descriptors = host.descriptors();
    if descriptors.is_empty() {
        return Err(
            "conn.host_station_missing: no host Conn Server is installed on this node".into(),
        );
    }
    let mut found = Vec::new();
    let mut others = Vec::new();
    let mut unresolved = Vec::new();
    for descriptor in descriptors {
        let conn_server =
            descriptor.and_then(|d| resolve(host, &d).map(|conn_server| (conn_server, d.user)));
        match conn_server {
            Ok((conn_server, scope)) if conn_server.environment_id == environment => {
                found.push((conn_server, scope))
            }
            Ok((conn_server, _)) => others.push(conn_server.environment_id),
            Err(error) => unresolved.push(error),
        }
    }
    match found.len() {
        1 => Ok(found.remove(0)),
        0 if !others.is_empty() => Err(format!(
            "conn.environment_mismatch: the host Conn Server on this node serves {}, not {environment}",
            others.join(", ")
        )),
        0 => Err(format!(
            "conn.host_station_missing: no host Conn Server on this node can be used: {}",
            unresolved.join("; ")
        )),
        _ => Err(format!(
            "conn.host_station_ambiguous: {} host Conn Servers on this node serve {environment}: {}",
            found.len(),
            found
                .iter()
                .map(|(s, _)| s.source.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// The Conn Server one descriptor names: its binary, account, state folder and environment.
///
/// # Errors
/// The descriptor names no executable binary, an unknown account or no usable state folder, or the folder names no
/// environment.
pub fn resolve(host: &dyn HostSystem, d: &Descriptor) -> Result<HostConnServer, String> {
    let source = d.source.display();
    let (program, args, wrapper_env) = unwrap_env(&d.program);
    let program = program.ok_or_else(|| format!("{source} names no program"))?;
    let binary = PathBuf::from(program);
    if !binary.is_absolute() || !host.executable(&binary) {
        return Err(format!(
            "{source} runs {program}, which is not an executable file"
        ));
    }
    let account = match &d.user {
        RunAs::Owner(account) => account.clone(),
        RunAs::Named(name) => host.account(name.as_deref().unwrap_or("root"))?,
    };
    let env = |key: &str| {
        wrapper_env
            .iter()
            .rev()
            .chain(d.environment.iter().rev())
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    let state_dirs = state_dirs(args, &env, &account.home)
        .ok_or_else(|| format!("{source} names no absolute state folder"))?;
    let mut served = None;
    for dir in &state_dirs {
        // A folder that cannot be read stops the search: the server may well run on it.
        if let Some(id) = host.environment_id(dir)?.filter(|id| environment_id(id)) {
            served = Some((dir.clone(), id));
            break;
        }
    }
    let (state_dir, environment_id) = served.ok_or_else(|| {
        let files: Vec<String> = state_dirs
            .iter()
            .map(|dir| dir.join(ENVIRONMENT_ID_FILE).display().to_string())
            .collect();
        format!("{source}: {} names no environment", files.join(" or "))
    })?;
    let port =
        listen_port(args, &env).ok_or_else(|| format!("{source} names no valid listening port"))?;
    Ok(HostConnServer {
        source: d.source.clone(),
        binary,
        account,
        state_dir,
        environment_id,
        port,
        listen_host: listen_host(args, &env),
    })
}

/// The one host Conn Server installed on this Node, whatever environment it serves, for self-registration. `None` when no
/// host Conn Server is installed. Only host service descriptors are read, so an Instance's Conn Server is never found.
///
/// # Errors
/// - `conn.host_station_missing` when Conn Servers are installed but none can be resolved;
/// - `conn.host_station_ambiguous` when more than one resolves.
pub fn discover(host: &dyn HostSystem) -> Result<Option<HostConnServer>, String> {
    Ok(discover_with_scope(host)?.map(|(conn_server, _)| conn_server))
}

/// As [`discover`], retaining which service manager owns the selected descriptor.
///
/// # Errors
/// The same discovery errors as [`discover`].
pub fn discover_with_scope(
    host: &dyn HostSystem,
) -> Result<Option<(HostConnServer, RunAs)>, String> {
    let descriptors = host.descriptors();
    if descriptors.is_empty() {
        return Ok(None);
    }
    let mut found = Vec::new();
    let mut unresolved = Vec::new();
    for descriptor in descriptors {
        match descriptor.and_then(|d| resolve(host, &d).map(|conn_server| (conn_server, d.user))) {
            Ok(conn_server) => found.push(conn_server),
            Err(error) => unresolved.push(error),
        }
    }
    match found.len() {
        1 => Ok(found.pop()),
        0 => Err(format!(
            "conn.host_station_missing: no host Conn Server on this node can be used: {}",
            unresolved.join("; ")
        )),
        _ => Err(format!(
            "conn.host_station_ambiguous: {} host Conn Servers are installed on this node: {}",
            found.len(),
            found
                .iter()
                .map(|(s, _)| s.source.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// The value of the last of `names` in `args`, as `--name value` or `--name=value`.
fn flag_value(args: &[String], names: &[&str]) -> Option<String> {
    let mut value = None;
    let mut words = args.iter();
    while let Some(word) = words.next() {
        for name in names {
            if word == name {
                value = words.next().cloned();
            } else if let Some(v) = word.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
                value = Some(v.to_owned());
            }
        }
    }
    value.filter(|v| !v.trim().is_empty() && !v.starts_with('-'))
}

/// The port as `conn-server`'s CLI reads it: `--listen host:port`, else `--port`, else `$CONN_PORT`, else the older
/// `$T3CODE_PORT`, else the default. `None` for a value that is not a port.
fn listen_port(args: &[String], env: &dyn Fn(&str) -> Option<String>) -> Option<u16> {
    let raw = match flag_value(args, &["--listen"]) {
        Some(listen) => listen.rsplit_once(':')?.1.to_owned(),
        None => match flag_value(args, &["--port"])
            .or_else(|| env("CONN_PORT"))
            .or_else(|| env("T3CODE_PORT"))
        {
            Some(port) => port,
            None => return Some(super::PORT),
        },
    };
    raw.trim().parse::<u16>().ok().filter(|p| *p > 0)
}

/// The listen host with the same precedence as [`listen_port`]: `--listen host:port`, else `--host`, else
/// `$CONN_HOST`, else the older `$T3CODE_HOST`.
fn listen_host(args: &[String], env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    match flag_value(args, &["--listen"]) {
        Some(listen) => listen.rsplit_once(':').map(|(host, _)| host.to_owned()),
        None => flag_value(args, &["--host"])
            .or_else(|| env("CONN_HOST"))
            .or_else(|| env("T3CODE_HOST")),
    }
}

/// The program, its arguments and the environment an `env [NAME=value…]` wrapper sets.
fn unwrap_env(program: &[String]) -> (Option<&str>, &[String], Vec<(String, String)>) {
    let wrapped = program
        .first()
        .is_some_and(|p| p == "env" || p.ends_with("/env"));
    if !wrapped {
        return (
            program.first().map(String::as_str),
            program.get(1..).unwrap_or(&[]),
            Vec::new(),
        );
    }
    let mut env = Vec::new();
    for (i, word) in program.iter().enumerate().skip(1) {
        match assignment(word) {
            Some(pair) => env.push(pair),
            None => return (Some(word), program.get(i + 1..).unwrap_or(&[]), env),
        }
    }
    (None, &[], env)
}

/// `NAME=value` as a pair, when the name is a variable name.
fn assignment(word: &str) -> Option<(String, String)> {
    let (name, value) = word.split_once('=')?;
    let valid = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    valid.then(|| (name.to_owned(), value.to_owned()))
}

/// The state folders the service may run on, in the order they are tried: `--state-dir`, else `<--base-dir>/userdata`
/// (also `--home-dir`), else `$CONN_HOME/userdata`, else the older `$T3CODE_HOME/userdata`. A service that names none
/// runs on `$HOME/.conn/userdata`, or on `$HOME/.t3/userdata` while its Conn Server still has the upstream defaults. `~`
/// expands to the home; a relative folder is refused, as the service's working folder is not known.
fn state_dirs(
    args: &[String],
    env: &dyn Fn(&str) -> Option<String>,
    account_home: &Path,
) -> Option<Vec<PathBuf>> {
    let flag = |names: &[&str]| flag_value(args, names);
    let home = env("HOME").map_or_else(|| account_home.to_owned(), PathBuf::from);
    let expand = |raw: String| match raw.strip_prefix('~') {
        Some("") => home.clone(),
        Some(rest) if rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(raw),
    };
    let named = flag(&["--base-dir", "--home-dir"])
        .or_else(|| env("CONN_HOME"))
        .or_else(|| env("T3CODE_HOME"));
    let raw = if let Some(dir) = flag(&["--state-dir"]) {
        vec![expand(dir)]
    } else if let Some(base) = named {
        vec![expand(base).join("userdata")]
    } else {
        [".conn", ".t3"]
            .map(|base| home.join(base).join("userdata"))
            .into()
    };
    raw.iter()
        .map(|dir| dir.is_absolute().then(|| normalize(dir)))
        .collect()
}

/// `.` and `..` resolved by name, as the server resolves its folder; symlinks are not followed.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

impl HostConnServer {
    /// Where this host reaches the Conn Server: the address its descriptor names, or loopback when it names none or
    /// listens on all addresses. `None` for a host that is not an IPv4 address. The caller must check that the
    /// address belongs to this machine before it sends a bearer there.
    #[must_use]
    pub fn address(&self) -> Option<SocketAddrV4> {
        let host = self.listen_host.as_deref().unwrap_or("localhost").trim();
        let ip = if host == "localhost" {
            Ipv4Addr::LOCALHOST
        } else {
            match host.trim_matches(['[', ']']).parse().ok()? {
                ip if IpAddr::is_unspecified(&ip) => Ipv4Addr::LOCALHOST,
                IpAddr::V4(ip) => ip,
                IpAddr::V6(_) => return None,
            }
        };
        Some(SocketAddrV4::new(ip, self.port))
    }

    /// Runs the Conn Server's CLI with `args` and `--state-dir <folder>`, as the Conn Server's account, and answers its
    /// standard output. The arguments carry no secret; the output may, so it is held zeroized.
    ///
    /// # Errors
    /// `conn.host_station_unavailable` when the agent cannot act as the account, or the CLI fails.
    pub fn cli(&self, args: &[&str]) -> Result<Zeroizing<String>, String> {
        let mut command = std::process::Command::new(&self.binary);
        command
            .args(args)
            .arg("--state-dir")
            .arg(&self.state_dir)
            .env_clear()
            .env("HOME", &self.account.home)
            .env("USER", &self.account.name)
            .env("LOGNAME", &self.account.name)
            .env("PATH", CLI_PATH)
            .current_dir(&self.account.home);
        // SAFETY: `geteuid` only reads the calling process's effective user id.
        let euid = unsafe { libc::geteuid() };
        if euid == 0 {
            use std::os::unix::process::CommandExt as _;
            // Dropping from root also drops root's supplementary groups.
            command.uid(self.account.uid).gid(self.account.gid);
        } else if euid != self.account.uid {
            return Err(format!(
                "conn.host_station_unavailable: the agent runs as uid {euid} and cannot act as {}",
                self.account.name
            ));
        }
        let mut bounded = BoundedCommand::from_std(command, CLI_LIMIT);
        bounded.output_limit(CLI_OUTPUT_LIMIT).sensitive();
        let output = bounded.run().map_err(|e| {
            format!(
                "conn.host_station_unavailable: {} could not run: {e}",
                self.binary.display()
            )
        })?;
        let stdout = Zeroizing::new(output.stdout.clone());
        let mut output = output;
        zeroize::Zeroize::zeroize(&mut output.stdout);
        if !output.success() {
            // stderr names the failure; the CLI never writes a token there.
            return Err(format!(
                "conn.host_station_unavailable: `{}` exited {}: {}",
                args.iter().take(3).copied().collect::<Vec<_>>().join(" "),
                output
                    .code()
                    .map_or_else(|| "on a signal".to_owned(), |c| c.to_string()),
                output.stderr_lossy()
            ));
        }
        String::from_utf8(stdout.to_vec())
            .map(Zeroizing::new)
            .map_err(|_| "conn.host_station_unavailable: the CLI's answer is not text".into())
    }
}

/// The params of `conn.host_session_issue`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostIssueParams {
    /// The environment the host Conn Server must serve; any other is refused.
    pub environment_id: String,
    /// `orbit-held-<32 lowercase hex>`, one per held session, so a resent order never leaves two.
    pub subject: String,
    /// The client label the server shows, such as `mac via Orbit`.
    pub label: String,
    /// The X25519 key the token is sealed to.
    pub seal_to: String,
}

impl HostIssueParams {
    /// # Errors
    /// The environment, subject, label or key is not valid.
    pub fn check(&self) -> Result<(), String> {
        if environment_id(&self.environment_id)
            && orbit_held_subject(&self.subject)
            && text(&self.label)
            && orbit_proto::seal::contributory(&self.seal_to)
        {
            Ok(())
        } else {
            Err("params: environment_id, subject, label or seal_to is not valid".into())
        }
    }
}

/// `conn.host_session_issue`: a session of the host Conn Server serving `p.environment_id` that lasts until revoked,
/// issued under `p.subject` with the server's default scopes and sealed to `p.seal_to`. A session an earlier run left
/// under the subject goes first. `run` runs the located Conn Server's CLI ([`HostConnServer::cli`] on a live host). Answers
/// `{session_id, sealed}`.
///
/// # Errors
/// The params are invalid, no host Conn Server serves the environment, or the CLI or sealing failed.
pub fn session_issue(
    host: &dyn HostSystem,
    run: ConnServerCli<'_>,
    p: &HostIssueParams,
) -> Result<Value, String> {
    p.check()?;
    let conn_server = locate(host, &p.environment_id)?;
    let cli: Cli<'_> = &|args| run(&conn_server, args);
    issue_sealed(cli, &p.subject, &p.label, &p.seal_to)
}

/// [`session_issue`] parsed from an order's params, on the live host.
///
/// # Errors
/// As [`session_issue`].
pub fn session_issue_action(host: &dyn HostSystem, params: &Value) -> Result<Value, String> {
    let p: HostIssueParams =
        serde_json::from_value(params.clone()).map_err(|e| format!("params: {e}"))?;
    session_issue(host, &|conn_server, args| conn_server.cli(args), &p)
}

/// An action's error with the code its message leads with (`conn.host_station_missing: …`), so a client can branch.
#[must_use]
pub fn action_error(message: String) -> orbit_proto::ActionError {
    match message.split_once(": ") {
        Some((code, detail))
            if !code.is_empty()
                && code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'.' || b == b'_') =>
        {
            orbit_proto::ActionError::coded(code, detail)
        }
        _ => orbit_proto::ActionError::from(message),
    }
}

// --- Descriptors -----------------------------------------------------------------------------------------------------

/// The `[Service]` of a systemd unit as a [`Descriptor`]. `%h` and `%u` expand for `owner`; `EnvironmentFile=` lines
/// are read with `read`, and a missing optional one (`-path`) is skipped.
///
/// # Errors
/// The unit has no `ExecStart=`, or a required environment file cannot be read.
pub fn parse_systemd_unit(
    source: &Path,
    unit: &str,
    owner: Option<&Account>,
    read: &dyn Fn(&Path) -> Option<String>,
) -> Result<Descriptor, String> {
    let specifier = |value: &str| {
        let Some(owner) = owner else {
            return value.replace("%%", "%");
        };
        value
            .replace("%h", &owner.home.to_string_lossy())
            .replace("%u", &owner.name)
            .replace("%%", "%")
    };
    let mut in_service = false;
    let mut exec = None;
    let mut user = None;
    let mut environment = Vec::new();
    for line in join_continuations(unit) {
        let line = line.trim();
        if line.starts_with('#') || line.starts_with(';') || line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_service = line == "[Service]";
            continue;
        }
        if !in_service {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "ExecStart" if value.is_empty() => exec = None,
            "ExecStart" => {
                let value = value.trim_start_matches(['@', '-', ':', '+', '!']);
                exec = Some(split_words(&specifier(value)));
            }
            "User" => user = Some(specifier(value)).filter(|u| !u.is_empty()),
            "Environment" => {
                environment.extend(
                    split_words(&specifier(value))
                        .iter()
                        .filter_map(|w| assignment(w)),
                );
            }
            "EnvironmentFile" => {
                let (optional, path) = match value.strip_prefix('-') {
                    Some(path) => (true, path),
                    None => (false, value),
                };
                let path = PathBuf::from(specifier(path));
                match read(&path) {
                    Some(text) => environment.extend(parse_env_file(&text)),
                    None if optional => {}
                    None => {
                        return Err(format!(
                            "{}: cannot read {}",
                            source.display(),
                            path.display()
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    let program = exec
        .filter(|p| !p.is_empty())
        .ok_or_else(|| format!("{} has no ExecStart", source.display()))?;
    Ok(Descriptor {
        source: source.to_owned(),
        program,
        environment,
        user: match owner {
            Some(owner) => RunAs::Owner(owner.clone()),
            None => RunAs::Named(user),
        },
    })
}

/// A unit's lines with trailing-backslash continuations joined.
fn join_continuations(unit: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for line in unit.lines() {
        match line.strip_suffix('\\') {
            Some(head) => {
                current.push_str(head);
                current.push(' ');
            }
            None => {
                current.push_str(line);
                out.push(std::mem::take(&mut current));
            }
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// `NAME=value` lines of an environment file; quotes around a value go.
fn parse_env_file(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with(';'))
        .filter_map(|l| {
            let (name, value) = assignment(l.strip_prefix("export ").unwrap_or(l))?;
            let value = value.trim();
            let unquoted = ['"', '\'']
                .iter()
                .find_map(|q| value.strip_prefix(*q).and_then(|v| v.strip_suffix(*q)))
                .unwrap_or(value);
            Some((name, unquoted.to_owned()))
        })
        .collect()
}

/// Words split at whitespace; single and double quotes group, and a backslash escapes the next character.
fn split_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quote = None;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (_, '\\') => {
                if let Some(next) = chars.next() {
                    word.push(next);
                    started = true;
                }
            }
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, c) => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(word);
    }
    words
}

/// A launchd job's plist, read as JSON (`plutil -convert json`), as a [`Descriptor`]. `owner` is the account whose
/// `LaunchAgents` holds it; a daemon's account is its `UserName`.
///
/// # Errors
/// The job has no `ProgramArguments` or `Program`.
pub fn parse_launchd_job(
    source: &Path,
    job: &Value,
    owner: Option<&Account>,
) -> Result<Descriptor, String> {
    let strings = |v: &Value| {
        v.as_array().map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
    };
    let mut program = strings(&job["ProgramArguments"]).unwrap_or_default();
    if let Some(explicit) = job["Program"].as_str() {
        // launchd runs `Program` with `ProgramArguments` as its argv, argv[0] included.
        if program.is_empty() {
            program.push(explicit.to_owned());
        } else {
            program[0] = explicit.to_owned();
        }
    }
    if program.is_empty() {
        return Err(format!("{} has no ProgramArguments", source.display()));
    }
    let environment = job["EnvironmentVariables"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_owned())))
                .collect()
        })
        .unwrap_or_default();
    Ok(Descriptor {
        source: source.to_owned(),
        program,
        environment,
        user: match owner {
            Some(owner) => RunAs::Owner(owner.clone()),
            None => RunAs::Named(job["UserName"].as_str().map(str::to_owned)),
        },
    })
}

// --- The live host ---------------------------------------------------------------------------------------------------

/// The real host: its accounts, files, systemd units and launchd jobs.
#[derive(Debug, Default, Clone)]
pub struct LiveHost {
    /// When set, only this account's per-user services are read (the macOS agent's `primary_user`); otherwise every
    /// account with a home under `/home` or `/Users`, and root.
    pub user: Option<String>,
}

impl LiveHost {
    /// Home root directories to scan on this platform.
    ///
    /// On macOS `/home` is an `autofs` mountpoint whose `read_dir` can hang in the kernel inside VMs;
    /// macOS user homes live only under `/Users`.
    fn home_roots() -> &'static [&'static str] {
        if cfg!(target_os = "macos") {
            &["/Users"]
        } else {
            &["/home"]
        }
    }

    /// The accounts whose per-user services are read.
    fn owners(&self) -> Vec<Account> {
        if let Some(name) = &self.user {
            return account_by_name(name).into_iter().collect();
        }
        let mut owners: Vec<Account> = Self::home_roots()
            .iter()
            .filter_map(|root| std::fs::read_dir(root).ok())
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                use std::os::unix::fs::MetadataExt as _;
                let meta = std::fs::symlink_metadata(entry.path()).ok()?;
                if !meta.is_dir() {
                    return None;
                }
                account_by_uid(meta.uid())
                    .ok()
                    .filter(|a| a.home == entry.path())
            })
            .collect();
        owners.extend(account_by_name("root").ok());
        owners.sort_by_key(|a| a.uid);
        owners.dedup_by_key(|a| a.uid);
        owners
    }
}

/// The Conn Server job definitions in one launchd folder.
fn launchd_plists(folder: &Path) -> impl Iterator<Item = PathBuf> {
    LAUNCHD_LABELS
        .into_iter()
        .map(|label| folder.join(format!("{label}.plist")))
        .filter(|path| path.is_file())
}

fn read_text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

impl HostSystem for LiveHost {
    fn descriptors(&self) -> Vec<Result<Descriptor, String>> {
        let mut out = Vec::new();
        if cfg!(target_os = "macos") {
            let plist = |path: &Path, owner: Option<&Account>| {
                plist_json(path).and_then(|job| parse_launchd_job(path, &job, owner))
            };
            for owner in self.owners() {
                for path in launchd_plists(&owner.home.join("Library/LaunchAgents")) {
                    out.push(plist(&path, Some(&owner)));
                }
            }
            for path in launchd_plists(Path::new("/Library/LaunchDaemons")) {
                out.push(plist(&path, None));
            }
        } else {
            let mut add = |path: &Path, owner: Option<&Account>| {
                match std::fs::symlink_metadata(path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return false,
                    _ => {}
                }
                out.push(
                    read_text(path)
                        .ok_or_else(|| format!("cannot read {}", path.display()))
                        .and_then(|text| parse_systemd_unit(path, &text, owner, &read_text)),
                );
                true
            };
            for folder in [
                "/etc/systemd/system",
                "/run/systemd/system",
                "/usr/local/lib/systemd/system",
                "/usr/lib/systemd/system",
            ] {
                if add(&Path::new(folder).join(SYSTEMD_UNIT), None) {
                    break;
                }
            }
            for owner in self.owners() {
                let path = owner.home.join(".config/systemd/user").join(SYSTEMD_UNIT);
                add(&path, Some(&owner));
            }
        }
        out
    }

    fn account(&self, name: &str) -> Result<Account, String> {
        account_by_name(name)
    }

    fn executable(&self, path: &Path) -> bool {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }

    fn environment_id(&self, state_dir: &Path) -> Result<Option<String>, String> {
        let file = state_dir.join(ENVIRONMENT_ID_FILE);
        match std::fs::read_to_string(&file) {
            Ok(id) => Ok(Some(id.trim().to_owned()).filter(|id| !id.is_empty())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("cannot read {}: {e}", file.display())),
        }
    }
}

/// A plist read as JSON by `plutil`, which reads XML, binary and JSON plists.
fn plist_json(path: &Path) -> Result<Value, String> {
    let mut command = BoundedCommand::new("/usr/bin/plutil", Duration::from_secs(10));
    command
        .args(["-convert", "json", "-o", "-", "--"])
        .arg(path)
        .output_limit(CLI_OUTPUT_LIMIT);
    let output = command
        .run()
        .map_err(|e| format!("{}: plutil: {e}", path.display()))?;
    if !output.success() {
        return Err(format!(
            "{}: plutil: {}",
            path.display(),
            output.stderr_lossy()
        ));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| format!("{}: {e}", path.display()))
}

/// The account named `name`.
///
/// # Errors
/// No such account.
pub fn account_by_name(name: &str) -> Result<Account, String> {
    let c_name = CString::new(name).map_err(|_| format!("no account {name:?}"))?;
    passwd(|pwd, buf, result| {
        // SAFETY: `c_name` is a valid C string; `pwd`, `buf` and `result` point to live storage of the given sizes.
        unsafe { libc::getpwnam_r(c_name.as_ptr(), pwd, buf.as_mut_ptr(), buf.len(), result) }
    })
    .ok_or_else(|| format!("no account {name:?}"))
}

/// The account with `uid`.
///
/// # Errors
/// No such account.
pub fn account_by_uid(uid: u32) -> Result<Account, String> {
    passwd(|pwd, buf, result| {
        // SAFETY: `pwd`, `buf` and `result` point to live storage of the given sizes.
        unsafe { libc::getpwuid_r(uid, pwd, buf.as_mut_ptr(), buf.len(), result) }
    })
    .ok_or_else(|| format!("no account with uid {uid}"))
}

fn passwd(
    lookup: impl Fn(*mut libc::passwd, &mut [libc::c_char], *mut *mut libc::passwd) -> libc::c_int,
) -> Option<Account> {
    let mut size = 4096;
    loop {
        let mut buf = vec![0 as libc::c_char; size];
        // SAFETY: `passwd` is plain data; all-zero is a valid value the lookup overwrites.
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = lookup(&mut pwd, &mut buf, &mut result);
        if rc == libc::ERANGE && size < 1 << 20 {
            size *= 4;
            continue;
        }
        if rc != 0 || result.is_null() || pwd.pw_name.is_null() || pwd.pw_dir.is_null() {
            return None;
        }
        // SAFETY: on success the lookup filled `pw_name` and `pw_dir` with NUL-terminated strings inside `buf`.
        let (name, home) = unsafe { (CStr::from_ptr(pwd.pw_name), CStr::from_ptr(pwd.pw_dir)) };
        return Some(Account {
            name: name.to_string_lossy().into_owned(),
            uid: pwd.pw_uid,
            gid: pwd.pw_gid,
            home: PathBuf::from(home.to_string_lossy().into_owned()),
        });
    }
}

#[cfg(test)]
mod tests;
