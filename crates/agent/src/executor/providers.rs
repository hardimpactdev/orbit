//! Linux host Conn maintenance. The observer only inspects. A node order
//! publishes the same four releases as the app roles under their role lock.

mod rollout;

use super::roles::{self, runtime};
use chrono::{DateTime, Utc};
use orbit_agent::{
    conn_guest::{
        self, AdoptionCheck,
        host::{self, HostConnServer, HostSystem, RunAs, SYSTEMD_UNIT},
    },
    provider_cli::{self, Pin, Target},
};
use orbit_atomic_file::Publish;
use orbit_command::BoundedCommand;
use orbit_proto::provider_cli::{HostUse, Report};
use std::{
    collections::BTreeSet,
    fs,
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV4},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const PENDING: &str = "conn.provider_refresh_pending";
const UNAVAILABLE: &str = "conn.host_conn_server_unavailable";
/// Work is running.
const BUSY: &str = "conn.host_conn_server_busy";
/// The process or its release link changed during the pass, or systemd is starting or stopping the service.
const CHANGED: &str = "conn.host_conn_server_changed";
/// The server changed during the idle check, which proves neither idle nor running work.
const INCONCLUSIVE: &str = "conn.host_conn_server_check_inconclusive";
const CHECK_FAILED: &str = "conn.host_conn_server_check_failed";
const RESTART: &str = "conn.host_conn_server_restart_failed";
const IDENTITY: &str = "conn.host_conn_server_identity_failed";

/// The restart waits for a later pass. Nothing failed that a person has to repair.
pub(super) fn defers(code: &str) -> bool {
    matches!(code, BUSY | CHANGED | INCONCLUSIVE | CHECK_FAILED)
}

/// Why the service's process was not accepted. `check` is a fixed name for the log, never a value that was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Unready {
    code: &'static str,
    check: &'static str,
}

impl Unready {
    fn unavailable(check: &'static str) -> Self {
        Self {
            code: UNAVAILABLE,
            check,
        }
    }

    fn unless(met: bool, code: &'static str, check: &'static str) -> Result<(), Self> {
        if met {
            Ok(())
        } else {
            Err(Self { code, check })
        }
    }

    fn log(self, step: &'static str) -> &'static str {
        tracing::warn!(
            step,
            check = self.check,
            code = self.code,
            "the restarted host Conn Server was not accepted"
        );
        self.code
    }
}

impl From<Unready> for &'static str {
    fn from(problem: Unready) -> Self {
        problem.code
    }
}

// Conn captures login-shell PATH at startup and again on source-control
// discovery, and agent tools or PTYs also invoke SHELL with -lc, -c, -ic or no
// arguments. Keep the managed runtime bin on PATH for every invocation without
// duplicating it, and after profile evaluation in login command shells preserve
// per-container runtime tools under `$root/*` ahead of `$bin` while moving
// `$bin` to the front whenever it is missing, duplicated, or shadowed.
pub(crate) const LOGIN: &str = r#"#!/bin/sh
SHELL=${ORBIT_CONN_SHELL:-/bin/bash}
export SHELL
unset ORBIT_CONN_SHELL
root=${0%/*}
bin=$root/bin
case ":${PATH:-}:" in
    *":$bin:"*) ;;
    *) PATH="$bin${PATH:+:$PATH}"; export PATH ;;
esac
if [ "$#" -ge 2 ] && { [ "$1" = -ilc ] || [ "$1" = -lc ]; }; then
    flag=$1
    cmd=$2
    shift 2
    exec "$SHELL" "$flag" "_orbit_r='$root'; _orbit_b='$bin'; _orbit_p=\${PATH:-}; _orbit_ok=0; _orbit_s=0; _orbit_seen=0
if [ -n \"\$_orbit_p\" ]; then
    while :; do
        case \"\$_orbit_p\" in
            *:*) _orbit_e=\${_orbit_p%%:*}; _orbit_p=\${_orbit_p#*:}; _orbit_more=1 ;;
            *) _orbit_e=\$_orbit_p; _orbit_more=0 ;;
        esac
        if [ \"\$_orbit_e\" = \"\$_orbit_b\" ]; then
            if [ \"\$_orbit_seen\" = 0 ] && [ \"\$_orbit_s\" = 0 ]; then _orbit_ok=1; else _orbit_ok=0; fi
            _orbit_seen=1
        elif [ \"\$_orbit_seen\" = 0 ]; then
            case \"\$_orbit_e\" in \"\$_orbit_r\"/*) ;; *) _orbit_s=1 ;; esac
        fi
        if [ \"\$_orbit_more\" = 0 ]; then break; fi
    done
fi
if [ \"\$_orbit_ok\" = 0 ]; then
    _orbit_p=\${PATH:-}; _orbit_n=\$_orbit_b
    if [ -n \"\$_orbit_p\" ]; then
        while :; do
            case \"\$_orbit_p\" in
                *:*) _orbit_e=\${_orbit_p%%:*}; _orbit_p=\${_orbit_p#*:}; _orbit_more=1 ;;
                *) _orbit_e=\$_orbit_p; _orbit_more=0 ;;
            esac
            if [ \"\$_orbit_e\" != \"\$_orbit_b\" ]; then _orbit_n=\"\$_orbit_n:\$_orbit_e\"; fi
            if [ \"\$_orbit_more\" = 0 ]; then break; fi
        done
    fi
    PATH=\$_orbit_n; export PATH
fi
unset _orbit_r _orbit_b _orbit_p _orbit_ok _orbit_s _orbit_seen _orbit_e _orbit_n _orbit_more
$cmd" "$@"
fi
exec "$SHELL" "$@"
"#;

fn path_first(root: &str, path: &str) -> String {
    let bin = runtime::shared_bin(root);
    std::iter::once(bin.as_str())
        .chain(path.split(':').filter(|p| *p != bin))
        .collect::<Vec<_>>()
        .join(":")
}

pub(super) struct ConnServer {
    conn_server: HostConnServer,
    user: bool,
    configured_path: Option<String>,
    shell: Option<String>,
}

impl ConnServer {
    fn scoped(conn_server: HostConnServer, scope: RunAs) -> Self {
        Self {
            conn_server,
            user: matches!(scope, RunAs::Owner(_)),
            configured_path: None,
            shell: None,
        }
    }
}

fn discover(host: &dyn HostSystem) -> Result<Option<ConnServer>, &'static str> {
    let mut units = host.descriptors();
    let Some(unit) = units.pop() else {
        return Ok(None);
    };
    if !units.is_empty() {
        return Err("conn.host_conn_server_ambiguous");
    }
    let unit = unit.map_err(|_| UNAVAILABLE)?;
    let conn_server = host::resolve(host, &unit).map_err(|_| "conn.host_conn_server_missing")?;
    let env = |name: &str| {
        unit.environment
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
    };
    if unit
        .program
        .iter()
        .any(|arg| arg.starts_with("PATH=") || arg.starts_with("SHELL="))
    {
        return Err(UNAVAILABLE);
    }
    Ok(Some(ConnServer {
        conn_server,
        user: matches!(unit.user, RunAs::Owner(_)),
        configured_path: env("PATH"),
        shell: env("SHELL"),
    }))
}

struct Login {
    path: String,
    shell: String,
    original_shell: String,
}

impl Login {
    fn render(&self) -> String {
        format!(
            "PATH='{}'\nSHELL='{}'\nORBIT_CONN_SHELL='{}'\n",
            self.path, self.shell, self.original_shell
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Process {
    pid: u32,
    /// When systemd started it, to the second below.
    started: DateTime<Utc>,
    executable: PathBuf,
    listener: Listener,
    path: String,
    shell: String,
    original_shell: Option<String>,
    needs_reload: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Listener {
    bind: Option<Ipv4Addr>,
    port: Option<u16>,
}

/// A listening TCP socket in a process's network namespace.
struct Socket {
    ip: Ipv4Addr,
    port: u16,
    owned: bool,
}

// The namespace socket table also contains other services, so join LISTEN rows
// to the actual process's descriptors before trusting one.
fn owned_sockets(dir: &Path) -> Result<BTreeSet<u64>, &'static str> {
    let mut owned = BTreeSet::new();
    for entry in fs::read_dir(dir.join("fd")).map_err(|_| UNAVAILABLE)? {
        let target =
            fs::read_link(entry.map_err(|_| UNAVAILABLE)?.path()).map_err(|_| UNAVAILABLE)?;
        if let Some(inode) = target
            .to_str()
            .and_then(|link| link.strip_prefix("socket:[")?.strip_suffix(']'))
        {
            owned.insert(inode.parse::<u64>().map_err(|_| UNAVAILABLE)?);
        }
    }
    Ok(owned)
}

/// The IPv4 address a socket table names in hexadecimal. An IPv6 socket has one when it is mapped, or listens on all
/// addresses.
fn socket_ip(hex: &str) -> Result<Option<Ipv4Addr>, &'static str> {
    let word = |at: usize| {
        hex.get(at..at + 8)
            .and_then(|word| u32::from_str_radix(word, 16).ok())
            .map(u32::to_ne_bytes)
            .ok_or(UNAVAILABLE)
    };
    if hex.len() == 8 {
        return Ok(Some(word(0)?.into()));
    }
    let mut bytes = [0; 16];
    for (i, part) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        *part = word(i * 8)?;
    }
    let ip = Ipv6Addr::from(bytes);
    Ok(if ip.is_unspecified() {
        Some(Ipv4Addr::UNSPECIFIED)
    } else {
        ip.to_ipv4_mapped()
    })
}

fn listening(table: &str, owned: &BTreeSet<u64>) -> Result<Vec<Socket>, &'static str> {
    let mut sockets = Vec::new();
    for row in table.lines().skip(1) {
        let fields: Vec<_> = row.split_ascii_whitespace().collect();
        if fields.len() < 10 {
            return Err(UNAVAILABLE);
        }
        if fields[3] != "0A" {
            continue;
        }
        let (ip, port) = fields[1].split_once(':').ok_or(UNAVAILABLE)?;
        let port = u16::from_str_radix(port, 16).map_err(|_| UNAVAILABLE)?;
        let inode = fields[9].parse::<u64>().map_err(|_| UNAVAILABLE)?;
        if let Some(ip) = socket_ip(ip)? {
            sockets.push(Socket {
                ip,
                port,
                owned: owned.contains(&inode),
            });
        }
    }
    Ok(sockets)
}

// Conn Server chooses a free port at startup when the unit omits it.
fn implicit_port(dir: &Path, bind: Ipv4Addr, dial: Ipv4Addr) -> Result<u16, &'static str> {
    let owned = owned_sockets(dir)?;
    let table = fs::read_to_string(dir.join("net/tcp")).map_err(|_| UNAVAILABLE)?;
    let mut selected = None;
    let mut conflicts = BTreeSet::new();
    for Socket { ip, port, owned } in listening(&table, &owned)? {
        if ip == bind && owned {
            if selected.replace(port).is_some() {
                return Err(UNAVAILABLE);
            }
        } else if ip == bind || ip.is_unspecified() || ip == dial {
            conflicts.insert(port);
        }
    }
    selected
        .filter(|port| *port != 0 && !conflicts.contains(port))
        .ok_or(UNAVAILABLE)
}

/// Whether the process in `dir`, and no other, listens where a request to `at` arrives. systemd can hand Conn Server a
/// socket that accepts IPv4 and IPv6, which only the IPv6 table lists. Another process's IPv6 socket is no conflict: it
/// may take IPv6 only, beside an IPv4 listener on the same port.
fn owns_port(dir: &Path, at: SocketAddrV4) -> Result<bool, &'static str> {
    let owned = owned_sockets(dir)?;
    let table = fs::read_to_string(dir.join("net/tcp")).map_err(|_| UNAVAILABLE)?;
    let mut sockets = listening(&table, &owned)?;
    match fs::read_to_string(dir.join("net/tcp6")) {
        Ok(table) => sockets.extend(listening(&table, &owned)?.into_iter().filter(|s| s.owned)),
        // The kernel runs without IPv6.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(UNAVAILABLE),
    }
    sockets.retain(|s| s.port == at.port() && (s.ip == *at.ip() || s.ip.is_unspecified()));
    Ok(!sockets.is_empty() && sockets.iter().all(|s| s.owned))
}

impl Listener {
    // Read the running command and environment so systemd drop-ins and env files
    // have already taken effect. Never include either in a diagnostic.
    fn parse(args: &[&str], host: Option<&str>, port: Option<&str>) -> Result<Self, &'static str> {
        let flag = |name: &str| {
            let mut value = None;
            let mut words = args.iter();
            while let Some(&word) = words.next() {
                if word == name {
                    value = Some(*words.next().ok_or(UNAVAILABLE)?);
                } else if let Some(raw) = word.strip_prefix(name).and_then(|v| v.strip_prefix('='))
                {
                    value = Some(raw);
                }
            }
            Ok::<_, &'static str>(value)
        };
        let (bind, port) = if let Some(listen) = flag("--listen")? {
            let at = listen.parse::<SocketAddrV4>().map_err(|_| UNAVAILABLE)?;
            (Some(*at.ip()), Some(at.port()))
        } else {
            let bind = flag("--host")?
                .or(host)
                .map(|name| match name {
                    "localhost" => Ok(Ipv4Addr::LOCALHOST),
                    _ => name.parse().map_err(|_| UNAVAILABLE),
                })
                .transpose()?;
            let port = flag("--port")?
                .or(port)
                .map(str::parse)
                .transpose()
                .map_err(|_| UNAVAILABLE)?;
            (bind, port)
        };
        if port == Some(0) {
            return Err(UNAVAILABLE);
        }
        Ok(Self { bind, port })
    }

    fn local_ip(self, vpn: impl FnOnce() -> Option<Ipv4Addr>) -> Result<Ipv4Addr, &'static str> {
        match self.bind {
            Some(ip) if ip.is_unspecified() => Ok(Ipv4Addr::LOCALHOST),
            Some(ip) if ip.is_loopback() => Ok(ip),
            _ => vpn()
                .filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
                .ok_or(UNAVAILABLE),
        }
    }

    fn at(
        self,
        ip: Ipv4Addr,
        implicit: impl FnOnce(Ipv4Addr, Ipv4Addr) -> Result<u16, &'static str>,
    ) -> Result<SocketAddrV4, &'static str> {
        let bind = self.bind.unwrap_or(ip);
        if !bind.is_unspecified() && bind != ip {
            return Err(UNAVAILABLE);
        }
        let port = match self.port {
            Some(port) => port,
            None => implicit(bind, ip)?,
        };
        Ok(SocketAddrV4::new(ip, port))
    }
}

trait Manager {
    #[cfg(test)]
    fn local_listener(&self, at: SocketAddrV4) -> SocketAddrV4 {
        at
    }
    fn process(&self, service: &ConnServer) -> Result<Option<Process>, Unready>;
    fn control(&self, service: &ConnServer, args: &[&str]) -> Result<String, &'static str>;
}

struct Systemd;

impl Manager for Systemd {
    fn control(&self, service: &ConnServer, args: &[&str]) -> Result<String, &'static str> {
        let mut command = BoundedCommand::new("systemctl", Duration::from_secs(90));
        if service.user {
            command.arg("--user").arg(format!(
                "--machine={}@.host",
                service.conn_server.account.name
            ));
        }
        // systemctl prints timestamps in its own time zone.
        command.args(args).env("TZ", "UTC").sensitive();
        let out = command.run().map_err(|_| UNAVAILABLE)?;
        if !out.success() {
            return Err(UNAVAILABLE);
        }
        Ok(out.stdout_lossy())
    }

    fn process(&self, service: &ConnServer) -> Result<Option<Process>, Unready> {
        let out = self
            .control(
                service,
                &[
                    "show",
                    "--property=ActiveState,MainPID,FragmentPath,NeedDaemonReload,ExecMainStartTimestamp",
                    SYSTEMD_UNIT,
                ],
            )
            .map_err(|_| Unready::unavailable("systemctl show"))?;
        let prop = |key: &'static str| {
            out.lines()
                .find_map(|line| {
                    line.split_once('=')
                        .filter(|(k, _)| *k == key)
                        .map(|(_, v)| v)
                })
                .ok_or(Unready::unavailable(key))
        };
        if Path::new(prop("FragmentPath")?) != service.conn_server.source {
            return Err(Unready::unavailable("FragmentPath"));
        }
        match prop("ActiveState")? {
            "inactive" | "failed" => return Ok(None),
            "active" => {}
            _ => {
                return Err(Unready {
                    code: CHANGED,
                    check: "ActiveState",
                });
            }
        }
        let pid = prop("MainPID")?
            .parse::<u32>()
            .ok()
            .filter(|n| *n != 0)
            .ok_or(Unready::unavailable("MainPID"))?;
        read_process(
            service,
            pid,
            conn_guest::systemd_time(prop("ExecMainStartTimestamp")?)
                .ok_or(Unready::unavailable("ExecMainStartTimestamp"))?,
            Path::new("/proc"),
            match prop("NeedDaemonReload")? {
                "yes" => true,
                "no" => false,
                _ => return Err(Unready::unavailable("NeedDaemonReload")),
            },
        )
        .map(Some)
    }
}

fn read_process(
    service: &ConnServer,
    pid: u32,
    started: DateTime<Utc>,
    root: &Path,
    needs_reload: bool,
) -> Result<Process, Unready> {
    let dir = root.join(pid.to_string());
    let entry = fs::metadata(&dir).map_err(|_| Unready::unavailable("process entry"))?;
    if entry.uid() != service.conn_server.account.uid {
        return Err(Unready::unavailable("owner"));
    }
    let executable = fs::read_link(dir.join("exe")).map_err(|_| Unready::unavailable("program"))?;
    let unread = || Unready::unavailable("command line");
    let command = zeroize::Zeroizing::new(fs::read(dir.join("cmdline")).map_err(|_| unread())?);
    let args = std::str::from_utf8(&command)
        .map_err(|_| unread())?
        .strip_suffix('\0')
        .ok_or_else(unread)?
        .split('\0')
        .skip(1)
        .collect::<Vec<_>>();
    let bytes = zeroize::Zeroizing::new(
        fs::read(dir.join("environ")).map_err(|_| Unready::unavailable("environment"))?,
    );
    let value = |key: &'static str| {
        bytes
            .split(|b| *b == 0)
            .find_map(|pair| pair.strip_prefix(key.as_bytes())?.strip_prefix(b"="))
            .map(|b| {
                std::str::from_utf8(b)
                    .map(str::to_owned)
                    .map_err(|_| Unready::unavailable(key))
            })
            .transpose()
    };
    let named = |name| Ok::<_, Unready>(value(name)?.filter(|v| !v.is_empty()));
    let listener = Listener::parse(
        &args,
        named("CONN_HOST")?.as_deref(),
        named("CONN_PORT")?.as_deref(),
    )
    .map_err(|_| Unready::unavailable("listener"))?;
    Ok(Process {
        pid,
        started,
        executable,
        listener,
        path: value("PATH")?.ok_or(Unready::unavailable("PATH"))?,
        shell: value("SHELL")?.unwrap_or_default(),
        original_shell: value("ORBIT_CONN_SHELL")?,
        needs_reload,
    })
}

/// Whether the server at `at` accepts a session issued on this service's state and names its environment. The release
/// that runs and the one that replaces it both answer this. Ask only a process that holds the port, since the session
/// goes to whoever does.
fn serves(at: SocketAddrV4, service: &ConnServer) -> bool {
    let result =
        conn_guest::with_provider_session(at, &|args| service.conn_server.cli(args), |token| {
            conn_guest::session_environment(at, token)
        });
    let reason = match &result {
        Ok(id) if *id == service.conn_server.environment_id => return true,
        Ok(_) => "environment ID mismatch",
        Err(reason) => reason.as_str(),
    };
    tracing::warn!(reason, "host Conn Server identity check failed");
    false
}

pub(super) struct PreparedRefresh {
    service: ConnServer,
    was_running: bool,
    install_failed: bool,
}

#[derive(Clone)]
pub(crate) struct Host<'a> {
    root: String,
    opt: PathBuf,
    startup_timeout: Duration,
    vpn: orbit_agent_vpn::Host,
    cache: String,
    conn_server: Option<orbit_proto::conn_server::ConnServerIdentity>,
    systemd: PathBuf,
    pending: PathBuf,
    host: &'a dyn HostSystem,
    manager: &'a dyn Manager,
    target: Target,
    /// This platform's releases of the Hub's approved set. `None` until a Hub sends one: the host then keeps the CLIs
    /// it has.
    pins: Option<[Pin; 4]>,
    inspect: runtime::Inspect,
}

impl Host<'_> {
    pub fn live(s: &roles::Settings) -> Host<'static> {
        let effective = s.effective();
        let target = Target::from_linux_arch(effective.linux_arch());
        Host {
            root: runtime::root(s),
            opt: "/opt".into(),
            startup_timeout: Duration::from_secs(30),
            vpn: orbit_agent_vpn::Host::system(s.wireguard_interface(), &s.prefix),
            #[cfg(not(test))]
            cache: runtime::cache(s),
            #[cfg(test)]
            cache: format!("{}/runtime-parts", s.state),
            conn_server: s.conn_server.clone(),
            systemd: "/etc/systemd".into(),
            pending: Path::new(&s.state).join("provider-refresh.pending"),
            #[cfg(not(test))]
            host: &host::LiveHost { user: None },
            #[cfg(test)]
            host: &tests::Absent,
            inspect: runtime::Inspect::system(),
            manager: &Systemd,
            target,
            pins: provider_cli::load_approved(Path::new(&s.state))
                .and_then(|set| target.try_pins(&set).ok()),
        }
    }

    /// This host activating the approved `set` an order carries, in place of the one it held.
    pub(super) fn approving(&self, set: &orbit_proto::provider_cli::ApprovedSet) -> Self {
        let mut host = self.clone();
        host.pins = self.target.try_pins(set).ok();
        host
    }

    fn endpoint_at(&self, process: &Process, ip: Ipv4Addr) -> Result<SocketAddrV4, &'static str> {
        process.listener.at(ip, |bind, dial| {
            implicit_port(
                &self.inspect.proc_root.join(process.pid.to_string()),
                bind,
                dial,
            )
        })
    }

    fn address(&self, process: &Process) -> Result<SocketAddrV4, &'static str> {
        let ip = process
            .listener
            .local_ip(|| self.vpn.address().ok().flatten().map(|addr| addr.ip))?;
        self.endpoint_at(process, ip)
    }

    /// Whether `process` itself holds the socket its address leads to. A configured port alone does not say who
    /// answers there while the process starts.
    fn listens(&self, process: &Process) -> bool {
        let dir = self.inspect.proc_root.join(process.pid.to_string());
        self.address(process)
            .and_then(|at| owns_port(&dir, at))
            .unwrap_or(false)
    }

    fn endpoint(&self, process: &Process) -> Result<SocketAddrV4, &'static str> {
        let at = self.address(process)?;
        #[cfg(test)]
        let at = self.manager.local_listener(at);
        Ok(at)
    }

    fn process(&self, service: &ConnServer) -> Result<Option<Process>, Unready> {
        let process = self.manager.process(service)?;
        if let Some(current) = &process
            && !service
                .conn_server
                .binary
                .canonicalize()
                .is_ok_and(|binary| current.executable == binary)
        {
            return Err(Unready::unavailable("program"));
        }
        Ok(process)
    }

    /// The process `accept` takes after a restart. systemctl returns before the service program runs, so systemd's own
    /// start program, a root-owned entry and a server that does not listen yet are all "not ready" until the timeout.
    fn restarted(
        &self,
        service: &ConnServer,
        accept: impl Fn(&Process) -> Result<(), Unready>,
    ) -> Result<Process, Unready> {
        let identity = |check| Unready {
            code: IDENTITY,
            check,
        };
        let deadline = Instant::now() + self.startup_timeout;
        loop {
            let look = || self.process(service).map_err(|p| identity(p.check));
            let judged = match look() {
                // systemd runs nothing and starts nothing by itself.
                Ok(None) => {
                    return Err(Unready {
                        code: RESTART,
                        check: "ActiveState",
                    });
                }
                // An answer counts only while the process that was judged still serves.
                Ok(Some(next)) => accept(&next).and_then(|()| match look()? {
                    Some(current) if current == next => Ok(next),
                    _ => Err(identity("process changed")),
                }),
                Err(problem) => Err(problem),
            };
            match judged {
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(250));
                }
                judged => return judged,
            }
        }
    }

    fn idle(
        &self,
        service: &ConnServer,
        process: &Process,
        at: SocketAddrV4,
    ) -> Result<(), &'static str> {
        let idle =
            conn_guest::with_provider_session(at, &|args| service.conn_server.cli(args), |token| {
                conn_guest::idle_for_adoption(at, token, process.started)
            });
        let (code, reason) = match &idle {
            Ok(AdoptionCheck::Active) => return Err(BUSY),
            Ok(AdoptionCheck::Idle) => match self.process(service) {
                Ok(Some(current)) if current == *process && self.endpoint(process) == Ok(at) => {
                    return Ok(());
                }
                Ok(_) => (CHANGED, "the process changed during the check"),
                Err(problem) => (problem.code, problem.check),
            },
            Ok(AdoptionCheck::Inconclusive) => {
                (INCONCLUSIVE, "the server's state changed during the check")
            }
            Err(error) => {
                let code = match error.as_str() {
                    "conn.provider_auth_failed" | "conn.provider_logout_failed" => UNAVAILABLE,
                    _ => CHECK_FAILED,
                };
                (code, error.as_str())
            }
        };
        tracing::warn!(
            code,
            reason,
            "the idle check of the host Conn Server did not prove it idle"
        );
        Err(code)
    }

    // Registration always dials WireGuard, even for a wildcard service.
    // Use the running unit's environment and socket ownership just as for adoption.
    pub(crate) fn registration_conn_server(
        &self,
        ip: Ipv4Addr,
    ) -> Result<Option<HostConnServer>, String> {
        let Some((conn_server, scope)) = host::discover_with_scope(self.host)? else {
            return Ok(None);
        };
        let mut service = ConnServer::scoped(conn_server, scope);
        let unready = "conn.unready: cannot resolve the host Conn Server on WireGuard";
        let process = self
            .process(&service)
            .map_err(|_| unready)?
            .ok_or(unready)?;
        service.conn_server.port = self.endpoint_at(&process, ip).map_err(|_| unready)?.port();
        Ok(Some(service.conn_server))
    }

    pub(super) fn relay_prompt(
        &self,
        environment: &str,
    ) -> Result<orbit_agent::conn_relay::Session, String> {
        let (conn_server, scope) = host::locate_with_scope(self.host, environment)?;
        let service = ConnServer::scoped(conn_server, scope);
        let process = self
            .process(&service)
            .map_err(|problem| problem.code)?
            .ok_or(UNAVAILABLE)?;
        let address = self.endpoint(&process)?;
        conn_guest::relay_session(
            &|args| service.conn_server.cli(args),
            format!("http://{address}"),
            orbit_agent::conn_relay::Access::Prompt,
        )
    }

    /// Whether every CLI of the approved set is installed and active. Without a set there is nothing to activate.
    pub(super) fn installed(&self) -> bool {
        let root = Path::new(&self.root);
        self.pins.iter().flatten().all(|pin| {
            let name = pin.cli.folder();
            provider_cli::installed(root, pin.cli, &pin.version, &pin.artifact.sha256)
                && fs::read_link(root.join(name).join("current"))
                    .is_ok_and(|v| v == Path::new(&pin.version))
                && fs::read_link(root.join("bin").join(name))
                    .is_ok_and(|v| v == Path::new(&pin.cli.bin_target()))
        })
    }

    /// Whether the machine's own Conn Server uses the managed CLIs: any user or system service provider maintenance
    /// adopts, whether or not the Hub can replace its Conn Server. Publishing the CLIs is not enough. A busy service keeps
    /// its earlier environment, and the pending marker stays until it was refreshed.
    fn conn_use(&self) -> Option<HostUse> {
        if !Target::native().is_some_and(Target::is_linux) {
            return None;
        }
        let managed = match discover(self.host) {
            Ok(None) => return None,
            Ok(Some(service)) => {
                !self.pending.exists() && self.drift(&service).is_ok_and(|drift| !drift)
            }
            Err(_) => false,
        };
        Some(if managed {
            HostUse::Managed
        } else {
            HostUse::Pending
        })
    }

    /// What the machine reports about its provider CLIs, when an app role (`app`) or its own Conn Server runs them. No
    /// other machine is kept current.
    pub(crate) fn report_clis(&self, state: &Path, app: bool) -> Option<Report> {
        let host = self.conn_use();
        (app || host.is_some()).then(|| provider_cli::report(state, Path::new(&self.root), host))
    }

    fn provider_paths(&self, service: &ConnServer) -> (PathBuf, PathBuf, String) {
        let scope = if service.user { "user" } else { "system" };
        let folder = self.systemd.join(scope).join("conn-server.service.d");
        let file = if service.user {
            "orbit-provider-%U.env"
        } else {
            "orbit-provider.env"
        };
        let config = folder.join(file);
        let dropin = format!("[Service]\nEnvironmentFile=-{}\n", config.display());
        (
            folder.join(file.replace("%U", &service.conn_server.account.uid.to_string())),
            folder.join("99-orbit-provider.conf"),
            dropin,
        )
    }

    fn login(
        &self,
        service: &ConnServer,
        process: Option<&Process>,
    ) -> Result<Login, &'static str> {
        let mut path = process
            .map(|p| p.path.clone())
            .or_else(|| service.configured_path.clone())
            .ok_or(UNAVAILABLE)?;
        // Local drop-ins may add entries absent from the base unit.
        if let Some(configured) = &service.configured_path {
            for entry in configured.split(':') {
                if !path.split(':').any(|p| p == entry) {
                    path.push(':');
                    path.push_str(entry);
                }
            }
        }
        let shell = service
            .shell
            .as_deref()
            .or_else(|| process.and_then(|p| p.original_shell.as_deref().or(Some(&p.shell))))
            .filter(|s| !s.is_empty())
            .unwrap_or("/bin/bash");
        if !shell.starts_with('/')
            || shell == format!("{}/conn-login", self.root)
            || [path.as_str(), shell]
                .iter()
                .any(|s| s.contains(['\n', '\r', '\'']))
        {
            return Err(UNAVAILABLE);
        }
        Ok(Login {
            path: path_first(&self.root, &path),
            shell: format!("{}/conn-login", self.root),
            original_shell: shell.to_owned(),
        })
    }

    // EnvironmentFile takes precedence over Environment, including the user's
    // existing files. The user manager expands %U to its own uid. Never write
    // through a user-owned parent directory as root.
    fn files(
        &self,
        service: &ConnServer,
        process: Option<&Process>,
    ) -> Result<[(PathBuf, String, u32); 3], &'static str> {
        let (config, dropin, contents) = self.provider_paths(service);
        Ok([
            (
                Path::new(&self.root).join("conn-login"),
                LOGIN.into(),
                0o755,
            ),
            (config, self.login(service, process)?.render(), 0o644),
            (dropin, contents, 0o644),
        ])
    }

    fn managed_path(&self, p: &Process) -> bool {
        p.path.split(':').next() == Some(&runtime::shared_bin(&self.root))
    }

    fn managed_shell(&self, p: &Process) -> bool {
        p.shell == format!("{}/conn-login", self.root)
    }

    fn correct(&self, p: &Process) -> bool {
        self.managed_path(p) && self.managed_shell(p) && !p.needs_reload
    }

    fn drift(&self, service: &ConnServer) -> Result<bool, &'static str> {
        let process = self.process(service)?;
        Ok(process.as_ref().is_some_and(|p| !self.correct(p))
            || self
                .files(service, process.as_ref())?
                .iter()
                .any(|(path, data, mode)| {
                    fs::read(path).ok().as_deref() != Some(data.as_bytes())
                        || !fs::symlink_metadata(path)
                            .is_ok_and(|m| m.is_file() && m.mode() & 0o777 == *mode)
                }))
    }

    /// Without an approved set there is none: published releases wait for the Hub's order.
    pub fn needs_work(&self) -> bool {
        if !Target::native().is_some_and(Target::is_linux) || self.pins.is_none() {
            return false;
        }
        if self.pending.exists() {
            return true;
        }
        match discover(self.host) {
            Ok(None) => false,
            Err(_) => true,
            Ok(Some(service)) => {
                !self.installed()
                    || self.drift(&service).unwrap_or(true)
                    || self.has_disposable_parts()
            }
        }
    }

    pub(crate) fn has_disposable_parts(&self) -> bool {
        runtime::disposable_parts(
            Path::new(&self.root),
            Path::new(&self.cache),
            &[self.conn_server.as_ref()],
        )
        .next()
        .is_some()
    }

    pub(super) fn reclaim_parts(&self, planned: &roles::Settings, persisted: &roles::Settings) {
        runtime::reclaim_parts(
            Path::new(&self.root),
            Path::new(&self.cache),
            &[planned.conn_server.as_ref(), persisted.conn_server.as_ref()],
        );
    }

    // Publish the login files and reload systemd under the role lock. Leave
    // the pending marker until Conn Server adoption and provider refresh succeed.
    pub(super) fn prepare(
        &self,
        run: &mut roles::Run,
        requested: bool,
        changed: bool,
        app_attempted: bool,
    ) -> Result<Option<PreparedRefresh>, &'static str> {
        if !Target::native().is_some_and(Target::is_linux) {
            return Ok(None);
        }
        let mark_pending = || {
            orbit_atomic_file::publish_file_if_changed(&self.pending, b"pending\n", 0o600)
                .map_err(|_| PENDING)
        };
        let service = match discover(self.host) {
            Ok(Some(service)) => service,
            Ok(None) => {
                // The service was removed. Report a missed request once, but
                // leave no work for the next observation of this host.
                let pending = self.pending.try_exists().map_err(|_| PENDING)?;
                if pending {
                    fs::remove_file(&self.pending).map_err(|_| PENDING)?;
                }
                if requested || pending {
                    return Err("conn.host_conn_server_missing");
                }
                return Ok(None);
            }
            Err(problem) => {
                // An unreadable or ambiguous descriptor is not proof of removal.
                if requested || changed {
                    mark_pending()?;
                }
                return Err(problem);
            }
        };
        // The service keeps the CLIs it runs until the Hub sends a set.
        let Some(pins) = &self.pins else {
            return Ok(None);
        };
        let install = !self.installed();
        if !install && !changed && !self.pending.exists() && !self.drift(&service)? {
            return Ok(None);
        }
        // The marker says the service still has to take up published CLIs. A failed install is recorded and retried on
        // its own, so it neither leaves a marker behind nor holds up a refresh that an earlier run still owes.
        let owed = self.pending.try_exists().map_err(|_| PENDING)?;
        mark_pending()?;
        let failed =
            install && (app_attempted || run.providers(&self.root, &self.cache, pins).is_err());
        if failed {
            // The caller records this even when a busy service stops the refresh below.
            run.provider_failure
                .get_or_insert_with(|| "the approved provider CLIs are not active".into());
        }
        if failed && !changed && !run.provider_changed && !owed {
            fs::remove_file(&self.pending).map_err(|_| PENDING)?;
            return Err(orbit_proto::provider_cli::INSTALL_FAILED);
        }
        if install && !failed && !app_attempted {
            runtime::prune_providers(Path::new(&self.root), &self.inspect, pins);
        }
        let process = self.process(&service)?;
        let mut written = false;
        for (path, data, mode) in self.files(&service, process.as_ref())? {
            written |= Publish::new(mode)
                .create_parent(0o755)
                .write_if_changed(&path, data.as_bytes())
                .map_err(|_| UNAVAILABLE)?;
        }
        if written || process.as_ref().is_some_and(|p| p.needs_reload) {
            self.manager.control(&service, &["daemon-reload"])?;
        }
        Ok(Some(PreparedRefresh {
            service,
            was_running: process.is_some(),
            install_failed: failed,
        }))
    }

    pub(super) fn finish(&self, prepared: PreparedRefresh) -> Result<(), &'static str> {
        let service = &prepared.service;
        match self.process(service)? {
            Some(current) => self.refresh(service, &current)?,
            None if prepared.was_running => return Err(PENDING),
            None => {}
        }
        fs::remove_file(&self.pending).map_err(|_| PENDING)?;
        if prepared.install_failed {
            return Err(orbit_proto::provider_cli::INSTALL_FAILED);
        }
        Ok(())
    }

    fn refresh(&self, service: &ConnServer, process: &Process) -> Result<(), &'static str> {
        let conn_server = &service.conn_server;
        if process.needs_reload {
            return Err(PENDING);
        }
        let at = self.endpoint(process)?;
        let cli = |args: &[&str]| conn_server.cli(args);
        if !self.listens(process) || !serves(at, service) {
            return Err(UNAVAILABLE);
        }
        let serving_pid = if self.correct(process) {
            process.pid
        } else {
            if conn_server.binary == self.opt.join("conn-server/current/conn-server") {
                self.verified_release(process)?;
            }
            self.idle(service, process, at)?;
            self.manager
                .control(service, &["try-restart", SYSTEMD_UNIT])
                .map_err(|code| {
                    let check = "systemctl try-restart";
                    Unready { code, check }.log("provider refresh")
                })?;
            self.restarted(service, |next| {
                let need = |met, check| Unready::unless(met, IDENTITY, check);
                need(next.pid != process.pid, "MainPID")?;
                need(next.listener == process.listener, "listener")?;
                need(self.managed_path(next), "PATH")?;
                need(self.managed_shell(next), "SHELL")?;
                need(!next.needs_reload, "NeedDaemonReload")?;
                need(self.endpoint(next) == Ok(at), "port")?;
                need(self.listens(next), "port owner")?;
                need(serves(at, service), "environment ID")
            })
            .map_err(|problem| {
                problem.log("provider refresh");
                PENDING
            })?
            .pid
        };
        conn_guest::with_provider_session(at, &cli, |token| {
            conn_guest::refresh_providers_if_needed(
                at,
                token,
                &provider_cli::active_drivers(Path::new(&self.root)),
                true,
            )
        })
        .map_err(|_| PENDING)?;
        // A successful RPC belongs only to the process we authenticated.
        let current = self.process(service)?.ok_or(PENDING)?;
        if current.pid != serving_pid || !self.correct(&current) || self.endpoint(&current)? != at {
            return Err(PENDING);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
