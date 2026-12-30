//! The egress proxy of an Instance container host: `orbit-agent proxy` running as
//! `<prefix>-proxy` on ports 3128 and 8319 of the Instance bridge gateway in its own systemd unit
//! (`<prefix>-proxy.service`).
//!
//! Process isolation keeps in-flight container downloads (`composer`, `npm`, `apt`) alive across
//! `orbit-agent` upgrades and restarts. Target validation (private TLDs, non-global IPv4, all
//! IPv6, and per-Instance domain policies) happens at the socket boundary inside `orbit-proxy`, so no
//! Squid package or `egress.nft` table is needed.

pub(crate) mod owners;

use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use orbit_agent_tools::agent_install::ProxyHandover;
use orbit_host::{FileEnsure, UnitEnsure, UnitState};
use orbit_proxy::UpstreamProxy;

use super::{Owned, Settings, Step, check, runner};

pub use orbit_proxy::{PORT, no_proxy};

/// Dedicated system user running `<prefix>-proxy.service` (`<prefix>-proxy`).
pub fn user(s: &Settings) -> String {
    format!("{}-proxy", s.prefix)
}

/// Systemd service running `orbit-agent proxy` (`<prefix>-proxy.service`).
pub fn unit(s: &Settings) -> String {
    format!("{}-proxy.service", s.prefix)
}

/// The agent folder's `current` link: a self-update flips it to the new version.
pub fn current(s: &Settings) -> String {
    format!("{}/current", s.agent_folder())
}

/// Stable `orbit-agent` binary path (`<agent folder>/current/bin/orbit-agent`) used by
/// `<prefix>-proxy.service` so agent version swaps never rewrite the proxy unit file.
pub fn binary(s: &Settings) -> String {
    format!("{}/bin/orbit-agent", current(s))
}

/// The proxy URL containers use on their bridge: `http://<gateway>:3128`.
pub fn origin(gateway: &str) -> String {
    format!("http://{gateway}:{PORT}")
}

/// Extracts the host part of a plain `http://<host>:<port>` proxy URL.
pub fn proxy_host(proxy: &str) -> Option<&str> {
    if !orbit_host::plain_proxy(proxy) {
        return None;
    }
    let rest = proxy.strip_prefix("http://")?;
    let (host, _port) = rest.rsplit_once(':')?;
    (!host.is_empty()).then_some(host)
}

/// The node's compiler cache, which `<prefix>-proxy.service` serves to development containers. systemd makes it and
/// gives it to [`user`].
pub fn sccache_dir(s: &Settings) -> String {
    format!("/var/cache/{}", sccache_name(&s.prefix))
}

fn sccache_name(prefix: &str) -> String {
    format!("{prefix}-sccache")
}

/// Everything [`converge`] needs to configure `<prefix>-proxy.service` once the bridge address is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub prefix: String,
    projects: Vec<String>,
    /// Those of [`Config::projects`] that hold development containers.
    dev_projects: Vec<String>,
    /// The guarded bridge the proxy's clients are on.
    bridge: String,
    /// The stable image alias, which starts every image build container's reserved name.
    image: String,
    pub user: String,
    pub unit: String,
    /// The agent folder's `current` link, which the unit runs through [`Config::binary`].
    pub current: String,
    pub binary: String,
    pub port: u16,
    pub upstream_proxy: Option<UpstreamProxy>,
}

impl Config {
    pub fn from_settings(s: &Settings) -> Self {
        let upstream_proxy = s
            .instance_proxy
            .as_deref()
            .and_then(|raw| UpstreamProxy::parse(raw).ok());
        let dev_projects = crate::executor::instance::dev_projects(s);
        let mut projects = dev_projects.clone();
        projects.push(super::instances::project(
            s,
            super::runtime::Flavor::Production,
        ));
        Self {
            prefix: s.prefix.clone(),
            projects,
            dev_projects,
            bridge: super::instances::bridge(s),
            image: super::instances::image(s),
            user: user(s),
            unit: unit(s),
            current: current(s),
            binary: binary(s),
            port: PORT,
            upstream_proxy,
        }
    }

    /// Watch both unit files and the agent's current link for proxy drift.
    pub fn restart_paths(&self, unit_dir: &str) -> Vec<String> {
        vec![
            format!("{unit_dir}/{}", self.unit),
            format!("{unit_dir}/{}.socket", self.user),
            self.current.clone(),
        ]
    }
}

/// Preparatory steps before `Step::InstanceHost`: create the dedicated `<prefix>-proxy` system user.
pub fn prerequisites(s: &Settings) -> Vec<Step> {
    vec![Step::User {
        name: user(s),
        home: format!("{}/proxy", s.lib()),
    }]
}

/// Removal steps when the container host role leaves: stop and remove `<prefix>-proxy.service`, its compiler cache
/// and the dedicated system user.
pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit {
            unit: format!("{}.socket", user(s)),
        },
        Step::RemoveUnit { unit: unit(s) },
        Step::Remove {
            path: format!("/run/{}", user(s)),
        },
        Step::Remove {
            path: sccache_dir(s),
        },
        Step::RemoveUser { name: user(s) },
    ]
}

/// The step when `app-dev` leaves and `app-prod` keeps the proxy: nobody may use the compiler cache any more. The
/// running unit has the folder mounted, so only what is in it goes.
pub fn clear_sccache(s: &Settings) -> Step {
    Step::ClearFolder {
        path: sccache_dir(s),
    }
}

/// One socket unit keeps both TCP queues alive across process replacement.
/// The service pulls it in, so it needs no independent boot enablement.
pub(super) fn render_socket_unit(cfg: &Config, gateway: &str) -> String {
    format!(
        "[Unit]\n\
         Description=Orbit Instance bridge listeners\n\
         [Socket]\n\
         ListenStream={gateway}:{}\n\
         ListenStream={gateway}:{}\n\
         FreeBind=yes\n\
         Backlog=1024\n",
        cfg.port,
        orbit_ai_forwarder::PORT,
    )
}

/// Renders the hardened systemd unit serving both ports on the bridge gateway. Both app roles render the same unit; who
/// may use the compiler cache is decided by the published owners, never here.
pub fn render_proxy_unit(cfg: &Config, gateway: &str, cidr: &str) -> String {
    let upstream = match &cfg.upstream_proxy {
        Some(parent) => format!(" --upstream-proxy {parent}"),
        None => String::new(),
    };
    format!(
        "[Unit]\n\
         Description=Orbit Instance egress proxy\n\
         Requires={user}.socket\n\
         After=network-online.target incus.service\n\
         Wants=network-online.target incus.service\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         User={user}\n\
         Group={user}\n\
         NotifyAccess=all\n\
         ExecReload=/bin/kill -HUP $MAINPID\n\
         TimeoutStopSec=10s\n\
         Environment=ORBIT_PROXY_SERVICES={gateway}:{services}\n\
         Environment=ORBIT_PROXY_OWNER_DIR=/run/{user}\n\
         Environment={sccache_env}=/var/cache/{sccache}\n\
         CacheDirectory={sccache}\n\
         ReadOnlyPaths=-/run/{user}\n\
         ExecStart={binary} proxy --listen {gateway}:{port} --cidr {cidr}{upstream}\n\
         Restart=always\n\
         RestartSec=2\n\
         CapabilityBoundingSet=\n\
         AmbientCapabilities=\n\
         NoNewPrivileges=true\n\
         ProtectSystem=strict\n\
         ProtectHome=true\n\
         PrivateTmp=true\n\
         PrivateDevices=true\n\
         ProtectKernelTunables=true\n\
         ProtectKernelModules=true\n\
         ProtectKernelLogs=true\n\
         ProtectControlGroups=true\n\
         ProtectClock=true\n\
         ProtectHostname=true\n\
         RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX AF_NETLINK\n\
         RestrictNamespaces=true\n\
         RestrictRealtime=true\n\
         LockPersonality=true\n\
         SystemCallArchitectures=native\n\
         \n\
         [Install]\n\
         WantedBy=multi-user.target\n",
        user = cfg.user,
        binary = cfg.binary,
        port = cfg.port,
        services = orbit_ai_forwarder::PORT,
        sccache_env = crate::proxy_cli::SCCACHE_DIR_ENV,
        sccache = sccache_name(&cfg.prefix),
    )
}

/// Legacy Squid/table unit and config paths strictly scoped to `prefix` (never touching any other
/// installation's prefix on a shared host). Host paths sit under `root`, which is `/` in
/// production and a temporary directory in tests.
struct LegacyPaths {
    proxy_unit: String,
    table_unit: String,
    unit_dir: PathBuf,
    squid_config: PathBuf,
    squid_config_new: PathBuf,
    egress_dir: PathBuf,
}

impl LegacyPaths {
    fn under(root: &Path, prefix: &str) -> Self {
        Self {
            proxy_unit: format!("{prefix}-instance-egress.service"),
            table_unit: format!("{prefix}-instance-egress-table.service"),
            unit_dir: root.join("etc/systemd/system"),
            squid_config: root.join(format!("etc/squid/{prefix}-instance-egress.conf")),
            squid_config_new: root.join(format!("etc/squid/{prefix}-instance-egress.conf.new")),
            egress_dir: root.join(format!("etc/{prefix}/instance-egress")),
        }
    }
}

/// Stops, disables, and removes legacy `<prefix>-instance-egress.service` and
/// `<prefix>-instance-egress-table.service` (and their prefix-scoped config/ruleset files) when
/// present on an upgraded node. Never touches any other prefix's units.
fn cleanup_legacy(prefix: &str) -> Result<bool, String> {
    let system = orbit_host::NodeSystem::new();
    let host_err = |f: orbit_host::Failure| format!("{}: {}", f.code, f.detail);
    cleanup_legacy_with(
        &LegacyPaths::under(Path::new("/"), prefix),
        |unit| {
            orbit_host::unit_ensure(
                &system,
                &UnitEnsure {
                    unit: unit.into(),
                    enabled: false,
                    state: UnitState::Stopped,
                    budget_ms: 60_000,
                },
            )
            .map(drop)
            .map_err(host_err)
        },
        runner::manager,
        |path| {
            orbit_host::file_ensure(
                &system,
                FileEnsure::Absent {
                    path: path.into(),
                    recursive: true,
                },
            )
            .map(orbit_host::Changes::changed)
            .map_err(host_err)
        },
    )
}

fn cleanup_legacy_with(
    legacy: &LegacyPaths,
    mut stop_unit: impl FnMut(&str) -> Result<(), String>,
    mut daemon_reload: impl FnMut() -> Result<(), String>,
    mut remove_path: impl FnMut(&str) -> Result<bool, String>,
) -> Result<bool, String> {
    let mut changed = false;
    let mut unit_removed = false;

    // Stop the proxy unit first (frees <gateway>:3128), then the table unit (its ExecStop cleans
    // up the legacy nftables table before we delete its unit file).
    for unit_name in [&legacy.proxy_unit, &legacy.table_unit] {
        let path = legacy.unit_dir.join(unit_name);
        if path.exists() {
            stop_unit(unit_name)?;
            if remove_path(&path.to_string_lossy())? {
                changed = true;
                unit_removed = true;
            }
        }
    }
    if unit_removed {
        daemon_reload()?;
    }
    for path in [
        &legacy.squid_config,
        &legacy.squid_config_new,
        &legacy.egress_dir,
    ] {
        if path.exists() && remove_path(&path.to_string_lossy())? {
            changed = true;
        }
    }
    Ok(changed)
}

/// Callbacks for [`converge_unit`], so unit tests exercise `NeedDaemonReload`, stale unit file
/// detection, and idempotence without touching systemd.
struct UnitActions<R, D, E, S> {
    read_unit: R,
    daemon_reload: D,
    unit_ensure: E,
    restart_unit: S,
}

fn converge_unit<R, D, E, S>(
    proxy_unit: &str,
    unit_file: &str,
    current_link: &str,
    binary: &str,
    unit_changed: bool,
    clock: &check::Clock,
    ops: &mut UnitActions<R, D, E, S>,
) -> Result<bool, String>
where
    R: FnMut(&str) -> Option<check::Unit>,
    D: FnMut() -> Result<(), String>,
    E: FnMut(&str) -> Result<bool, String>,
    S: FnMut(&str) -> Result<(), String>,
{
    let mut changed = unit_changed;
    let before = (ops.read_unit)(proxy_unit);
    if unit_changed || before.as_ref().is_some_and(|u| u.need_reload) {
        (ops.daemon_reload)()?;
        changed = true;
    }

    let started = (ops.unit_ensure)(proxy_unit)?;
    changed |= started;
    // Enabling an already running unit also reports a change. It still
    // needs a reload if the binary or unit changed.
    if !started || before.as_ref().and_then(|u| u.main_pid).is_some() {
        let is_stale = before
            .as_ref()
            .is_some_and(|u| check::proxy_stale(u, unit_file, current_link, binary, clock));
        if unit_changed || is_stale {
            (ops.restart_unit)(proxy_unit)?;
            changed = true;
        }
    }

    Ok(changed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Handover {
    StopForwarder,
    ApplyProxy,
    Probe,
    RemoveForwarder,
    StopCandidate,
    ResumePrevious,
    RestoreUnits,
    StartForwarder,
    StartProxy,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transition {
    Cutover,
    Reload,
    Start,
}

/// The legacy process has exclusive ownership of 8319. Keep its file and
/// enablement intact until the new main PID answers on that address.
fn handover(
    transition: Transition,
    mut run: impl FnMut(Handover) -> Result<(), String>,
) -> Result<(), String> {
    use Handover::*;
    if transition == Transition::Cutover {
        tracing::warn!(
            "stopping the old model forwarder for proxy cutover; active streams may close"
        );
        run(StopForwarder)?;
    }
    if let Err(error) = run(ApplyProxy).and_then(|()| run(Probe)) {
        tracing::warn!(%error, "rolling back proxy handover");
        let mut detail = format!("instance.host_unavailable: {error}");
        let rollback: &[Handover] = match transition {
            Transition::Reload => &[ResumePrevious, RestoreUnits],
            Transition::Start => &[StopCandidate, RestoreUnits, StartProxy],
            Transition::Cutover => &[StopCandidate, RestoreUnits, StartForwarder, StartProxy],
        };
        for &step in rollback {
            if let Err(failure) = run(step) {
                detail.push_str(&format!("; rollback {step:?}: {failure}"));
            }
        }
        return Err(detail);
    }
    if transition == Transition::Cutover {
        run(RemoveForwarder)?;
    }
    Ok(())
}

struct Previous {
    path: String,
    contents: String,
    pid: Option<u32>,
    executable: Option<PathBuf>,
}

impl Previous {
    fn capture(unit: &str) -> Result<Option<Self>, String> {
        let path = format!("/etc/systemd/system/{unit}");
        let contents = match std::fs::read_to_string(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("read {path}: {error}")),
        };
        // An unreadable unit is not evidence that it is stopped. Keep both
        // old services intact unless their rollback state is known.
        let pid = check::read_unit(unit)
            .ok_or_else(|| format!("cannot inspect {unit} before proxy handover"))?
            .main_pid;
        let executable = pid
            .map(|pid| {
                std::fs::read_link(format!("/proc/{pid}/exe"))
                    .map_err(|error| format!("read running {unit}: {error}"))
            })
            .transpose()?;
        Ok(Some(Self {
            path,
            contents,
            pid,
            executable,
        }))
    }

    fn can_reload(&self, desired: &str, binary: &str) -> bool {
        // A successor of a reload runs in the environment and the mounts of the process it replaces, so only a cold
        // start takes a change to these.
        fn fixed_at_start(unit: &str) -> impl Iterator<Item = &str> {
            unit.lines().filter(|line| {
                [
                    "ExecStart=",
                    "Environment=",
                    "CacheDirectory=",
                    "ReadOnlyPaths=",
                ]
                .iter()
                .any(|key| line.starts_with(key))
            })
        }
        // An older updater can start a reload-capable binary under the split
        // unit. Otherwise only an already merged unit understands HUP.
        fixed_at_start(&self.contents).eq(fixed_at_start(desired))
            && (self
                .contents
                .lines()
                .any(|line| line == "ExecReload=/bin/kill -HUP $MAINPID")
                || self.executable.as_ref().is_some_and(|exe| {
                    std::fs::canonicalize(binary).is_ok_and(|current| &current == exe)
                }))
    }

    fn restore(&self) -> Result<(), String> {
        runner::write_file(
            &Owned::root(&self.path, 0o644),
            self.contents.as_bytes(),
            None,
        )
        .map(drop)
    }

    fn rollback_start(&self, cfg: &Config) -> Option<String> {
        let exe = self.executable.as_ref()?;
        let root = Path::new(&cfg.current).parent()?;
        orbit_agent_tools::agent_install::runtime::version_for_root(root, exe)?;
        if std::fs::canonicalize(&cfg.binary).ok().as_ref() == Some(exe) {
            return None;
        }
        let command = self
            .contents
            .lines()
            .find_map(|line| line.strip_prefix("ExecStart="))?;
        command.strip_prefix(&cfg.binary)?.strip_prefix(' ')?;
        // systemd's @ prefix lets us start the previous executable with the
        // original argv[0]. A subsequent HUP therefore follows current again.
        Some(format!(
            "[Service]\nExecStart=\nExecStart=@{} {command}\n",
            exe.display()
        ))
    }

    fn restart(&self, cfg: &Config, unit: &str) -> Result<(), String> {
        let start = || runner::command(&["systemctl", "start", unit]).map(drop);
        let Some(command) = self.rollback_start(cfg) else {
            return start();
        };
        temporary_start(
            Path::new("/run/systemd/system"),
            unit,
            &command,
            || runner::command(&["systemctl", "daemon-reload"]).map(drop),
            start,
        )
    }
}

// Never pin the installed unit. A runtime drop-in selects the old binary for
// this start only, including when the start fails. Reload the original command
// before returning so updater discovery still sees the managed current path.
fn temporary_start(
    root: &Path,
    unit: &str,
    command: &str,
    mut reload: impl FnMut() -> Result<(), String>,
    start: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    use std::io::Write as _;
    let dir = root.join(format!("{unit}.d"));
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut dropin = tempfile::Builder::new()
        .prefix("90-rollback-")
        .suffix(".conf")
        .tempfile_in(&dir)
        .map_err(|e| e.to_string())?;
    dropin
        .write_all(command.as_bytes())
        .map_err(|e| e.to_string())?;
    let result = reload().and_then(|()| start());
    dropin.close().map_err(|e| e.to_string())?;
    reload()?;
    result
}

/// Converge both listeners as one unit. An unchanged service is probed in
/// place, including after an agent-only restart.
pub fn converge(cfg: &Config, gateway: &str, cidr: &str) -> Result<bool, String> {
    use Handover::*;
    owners::converge(cfg, gateway, cidr)?;
    let mut changed = cleanup_legacy(&cfg.prefix)?;
    let old_unit = format!("{}-ai-forwarder.service", cfg.prefix);
    let forwarder = Previous::capture(&old_unit)?;
    let proxy = Previous::capture(&cfg.unit)?;
    let socket_unit = format!("{}.socket", cfg.user);
    let socket = Previous::capture(&socket_unit)?;
    let socket_path = format!("/etc/systemd/system/{socket_unit}");
    let old_pid = proxy.as_ref().and_then(|old| old.pid);
    let path = format!("/etc/systemd/system/{}", cfg.unit);
    let systemctl =
        |action: &str, unit: &str| runner::command(&["systemctl", action, unit]).map(drop);
    let mut modified = false;
    let mut files_changed = false;
    let mut restart_previous = false;
    let mut replacing = None;
    let mut previous_process = None;
    let desired = render_proxy_unit(cfg, gateway, cidr);
    let sockets = render_socket_unit(cfg, gateway);
    let rebind = socket.as_ref().is_some_and(|old| old.contents != sockets);
    let reloadable = old_pid.is_some()
        && !rebind
        && proxy
            .as_ref()
            .is_some_and(|old| old.can_reload(&desired, &cfg.binary));
    let transition = if forwarder.is_some() {
        Transition::Cutover
    } else if reloadable {
        Transition::Reload
    } else {
        Transition::Start
    };
    handover(transition, |step| match step {
        StopForwarder => systemctl("stop", &old_unit),
        ApplyProxy => {
            // An exclusive pre-merge listener must vacate 3128 before systemd
            // can bind it. A live, reloadable process hands down its own queues
            // until the first cold start under the new socket unit.
            if rebind {
                systemctl("stop", &socket_unit)?;
            }
            if old_pid.is_some() && !reloadable {
                systemctl("stop", &cfg.unit)?;
            }
            files_changed =
                runner::write_file(&Owned::root(&socket_path, 0o644), sockets.as_bytes(), None)?;
            files_changed |=
                runner::write_file(&Owned::root(&path, 0o644), desired.as_bytes(), None)?;
            let action = if reloadable { "reload" } else { "restart" };
            let mut ops = UnitActions {
                read_unit: check::read_unit,
                daemon_reload: runner::manager,
                unit_ensure: |unit: &str| {
                    orbit_host::unit_ensure(
                        &orbit_host::NodeSystem::new(),
                        &UnitEnsure {
                            unit: unit.into(),
                            enabled: true,
                            state: UnitState::Running,
                            budget_ms: 15_000,
                        },
                    )
                    .map(orbit_host::Changes::changed)
                    .map_err(|f| format!("{}: {}", f.code, f.detail))
                },
                restart_unit: |unit: &str| {
                    if reloadable && let Some(pid) = old_pid {
                        let previous = ProxyHandover::open(pid).map_err(|e| e.to_string())?;
                        if check::read_unit(unit).and_then(|u| u.main_pid) != Some(pid) {
                            return Err("proxy main process changed before reload".into());
                        }
                        previous_process = Some(previous);
                    }
                    replacing = old_pid;
                    systemctl(action, unit)
                },
            };
            modified = converge_unit(
                &cfg.unit,
                &path,
                &cfg.current,
                &cfg.binary,
                files_changed,
                &check::Clock::now(),
                &mut ops,
            )?;
            Ok(())
        }
        Probe => {
            let expected = std::fs::canonicalize(&cfg.binary).map_err(|e| e.to_string())?;
            wait_listener(cfg, gateway, &expected, |pid| Some(pid) != replacing)?;
            if let Some(previous) = previous_process.take()
                && let Err(error) = previous.commit()
            {
                tracing::warn!(%error, "previous proxy will retire at its handover deadline");
            }
            Ok(())
        }
        RemoveForwarder => runner::run(&[Step::RemoveUnit {
            unit: old_unit.clone(),
        }])
        .map(drop),
        ResumePrevious => {
            // A live reload shares the queues and cgroup with every earlier
            // drain. Never stop either unit to roll it back. The previous PID
            // can reclaim MAINPID even when the candidate cannot process HUP.
            let Some(previous) = previous_process.take() else {
                // Failed before dispatching a reload.
                return Ok(());
            };
            let pid = check::read_unit_with_timeout(&cfg.unit, Duration::from_secs(2))
                .and_then(|u| u.main_pid);
            if pid != old_pid {
                previous
                    .resume()
                    .map_err(|e| format!("resume previous proxy: {e}"))?;
            }
            let exe = proxy
                .as_ref()
                .and_then(|old| old.executable.as_deref())
                .ok_or("missing previous proxy executable")?;
            wait_listener(cfg, gateway, exe, |pid| Some(pid) == old_pid)
        }
        StopCandidate => {
            let pid = check::read_unit(&cfg.unit).and_then(|u| u.main_pid);
            // A failed reload leaves the original process accepting. Do not
            // interrupt it just because the candidate could not bind.
            restart_previous = old_pid.is_none() || pid != old_pid;
            if restart_previous {
                // Stop both in one job so queued clients cannot reactivate a
                // rejected service before its previous unit is back in place.
                if Path::new(&socket_path).exists() {
                    runner::command(&["systemctl", "stop", &cfg.unit, &socket_unit])?;
                } else {
                    systemctl("stop", &cfg.unit)?;
                }
            }
            Ok(())
        }
        RestoreUnits if files_changed => {
            if let Some(old) = &proxy {
                old.restore()?;
            } else {
                runner::run(&[Step::RemoveUnit {
                    unit: cfg.unit.clone(),
                }])?;
            }
            if let Some(old) = &socket {
                old.restore()?;
            } else {
                std::fs::remove_file(&socket_path).map_err(|e| e.to_string())?;
            }
            runner::manager()
        }
        StartForwarder => match &forwarder {
            Some(old) if old.pid.is_some() => old.restart(cfg, &old_unit),
            _ => Ok(()),
        },
        StartProxy if restart_previous => match &proxy {
            Some(old) if old.pid.is_some() => old.restart(cfg, &cfg.unit),
            _ => Ok(()),
        },
        _ => Ok(()),
    })?;
    changed |= modified || forwarder.is_some();
    Ok(changed)
}

fn wait_listener(
    cfg: &Config,
    gateway: &str,
    expected: &Path,
    matches_pid: impl Fn(u32) -> bool,
) -> Result<(), String> {
    use orbit_agent_tools::agent_install::swap;
    let ip: Ipv4Addr = gateway
        .parse()
        .map_err(|_| format!("invalid bridge gateway IPv4 address: {gateway}"))?;
    let addr = SocketAddr::new(IpAddr::V4(ip), cfg.port);
    let deadline = Instant::now() + swap::PROXY_HEALTH_WAIT;
    while Instant::now() < deadline {
        if let Some(pid) = check::read_unit_with_timeout(
            &cfg.unit,
            deadline.saturating_duration_since(Instant::now()),
        )
        .filter(|unit| unit.running)
        .and_then(|unit| unit.main_pid)
            && matches_pid(pid)
            && std::fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .as_deref()
                == Some(expected)
            && TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_ok()
            && swap::services_ready(swap::services_addr(addr), pid)
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                return require_active_with("systemctl", &cfg.unit, remaining);
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!(
        "proxy did not become ready on {addr} and {}",
        swap::services_addr(addr)
    ))
}

fn require_active_with(systemctl: &str, proxy_unit: &str, timeout: Duration) -> Result<(), String> {
    let mut command = orbit_command::BoundedCommand::new(systemctl, timeout);
    command
        .args(["is-active", proxy_unit])
        .output_limit(64 * 1024);
    let out = command
        .run()
        .map_err(|e| format!("systemctl is-active: {e}"))?;
    let state = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if state != "active" {
        return Err(format!(
            "instance.host_unavailable: the egress proxy unit {proxy_unit} is not running ({state:?})"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn proxy_merge_unit_serves_both_ports() {
        let unit = render_proxy_unit(
            &Config::from_settings(&settings("test")),
            "10.1.0.1",
            "10.1.0.0/24",
        );
        let sockets = render_socket_unit(&Config::from_settings(&settings("test")), "10.1.0.1");
        assert!(unit.contains("Requires=test-proxy.socket\n"));
        assert!(sockets.contains("ListenStream=10.1.0.1:3128\nListenStream=10.1.0.1:8319\n"));
        assert!(unit.contains("User=test-proxy\n"));
        assert!(unit.contains(" proxy --listen 10.1.0.1:3128 "));
        assert!(unit.contains("ORBIT_PROXY_SERVICES=10.1.0.1:8319"));
        assert!(unit.contains("ExecReload=/bin/kill -HUP $MAINPID"));
        assert!(!unit.contains("agent.env"));
    }

    #[test]
    fn proxy_merge_unit_and_binary_drift_reload_without_stopping() {
        let cfg = Config::from_settings(&settings("test"));
        let desired = render_proxy_unit(&cfg, "10.1.0.1", "10.1.0.0/24");
        let mut previous = Previous {
            contents: desired.replace("RestartSec=2", "RestartSec=3"),
            path: cfg.unit.clone(),
            executable: Some("/opt/test-agent/v1/bin/orbit-agent".into()),
            pid: Some(23),
        };
        assert!(previous.can_reload(&desired, &cfg.binary));
        previous.contents = previous
            .contents
            .replace("ExecReload=/bin/kill -HUP $MAINPID", "");
        assert!(!previous.can_reload(&desired, &cfg.binary));
    }

    /// A unit from before the compiler cache, or with another folder, starts cold: a reload would keep the old mounts.
    #[test]
    fn a_change_to_what_a_start_fixes_is_no_reload() {
        let cfg = Config::from_settings(&settings("test"));
        let desired = render_proxy_unit(&cfg, "10.1.0.1", "10.1.0.0/24");
        let reloads = |contents: String| {
            Previous {
                contents,
                path: cfg.unit.clone(),
                executable: Some("/opt/test-agent/v1/bin/orbit-agent".into()),
                pid: Some(23),
            }
            .can_reload(&desired, &cfg.binary)
        };
        assert!(reloads(desired.clone()), "only the binary changed");
        for line in [
            "Environment=ORBIT_PROXY_SCCACHE_DIR=/var/cache/test-sccache\n",
            "CacheDirectory=test-sccache\n",
            "ReadOnlyPaths=-/run/test-proxy\n",
        ] {
            assert!(desired.contains(line), "{desired}");
            assert!(!reloads(desired.replace(line, "")), "{line}");
            assert!(!reloads(
                desired.replace(line, &line.replace("test", "other"))
            ));
        }
    }

    #[test]
    fn both_app_roles_render_one_proxy_unit_and_removal_takes_the_compiler_cache() {
        use super::super::{instances, runtime::Flavor};
        let s = settings("orbit-alt");
        let units = [Flavor::Development, Flavor::Production].map(|flavor| {
            instances::install(&s, flavor)
                .into_iter()
                .find_map(|step| match step {
                    Step::InstanceHost(host) => {
                        Some(render_proxy_unit(&host.egress, "10.1.0.1", "10.1.0.0/24"))
                    }
                    _ => None,
                })
                .unwrap()
        });
        assert_eq!(units[0], units[1]);
        let steps = uninstall(&s);
        let position = |wanted: &Step| steps.iter().position(|step| step == wanted).unwrap();
        // The unit holds the folder mounted until it stops.
        assert!(
            position(&Step::RemoveUnit { unit: unit(&s) })
                < position(&Step::Remove {
                    path: "/var/cache/orbit-alt-sccache".into()
                })
        );
    }

    #[test]
    fn proxy_merge_rollback_start_keeps_the_managed_command_for_retries() {
        use std::fs;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for version in ["v1", "v2"] {
            fs::create_dir_all(root.join(version).join("bin")).unwrap();
            fs::write(root.join(version).join("bin/orbit-agent"), version).unwrap();
        }
        let mut cfg = Config::from_settings(&settings("test"));
        cfg.current = root.join("current").display().to_string();
        cfg.binary = format!("{}/bin/orbit-agent", cfg.current);
        std::os::unix::fs::symlink("v2", &cfg.current).unwrap();
        let desired = render_proxy_unit(&cfg, "10.1.0.1", "10.1.0.0/24");
        let v1 = root.join("v1/bin/orbit-agent");
        let previous = Previous {
            contents: desired.clone(),
            path: root.join(&cfg.unit).display().to_string(),
            executable: Some(v1.clone()),
            pid: Some(23),
        };
        let override_start = previous.rollback_start(&cfg).unwrap();
        assert!(override_start.starts_with(&format!(
            "[Service]\nExecStart=\nExecStart=@{} {} proxy --listen ",
            v1.display(),
            cfg.binary
        )));
        for result in [Ok(()), Err("start failed".to_owned())] {
            let mut loaded = Vec::new();
            let start = temporary_start(
                root,
                &cfg.unit,
                &override_start,
                || {
                    let mut files = fs::read_dir(root.join(format!("{}.d", cfg.unit))).unwrap();
                    loaded.push(
                        files
                            .next()
                            .map(|f| fs::read_to_string(f.unwrap().path()).unwrap()),
                    );
                    Ok(())
                },
                || result.clone(),
            );
            assert_eq!(start, result);
            assert_eq!(loaded, [Some(override_start.clone()), None]);
            assert!(previous.can_reload(&desired, &cfg.binary));
        }
    }

    #[test]
    fn proxy_merge_handover_removes_old_unit_after_ready() {
        use Handover::*;
        let mut log = vec![];
        handover(Transition::Cutover, |op| {
            log.push(op);
            Ok(())
        })
        .unwrap();
        assert_eq!(log, [StopForwarder, ApplyProxy, Probe, RemoveForwarder]);
    }

    #[test]
    fn proxy_merge_failed_readiness_keeps_old_unit() {
        use Handover::*;
        let mut removed = false;
        let result = handover(Transition::Cutover, |op| {
            removed |= op == RemoveForwarder;
            if op == Probe {
                Err("probe refused".into())
            } else {
                Ok(())
            }
        });
        assert!(result.unwrap_err().contains("probe refused"));
        assert!(!removed);
    }

    #[test]
    fn proxy_merge_converge_reclaims_previous_pid_without_stopping_either_unit() {
        use Handover::*;
        let mut log = vec![];
        let result = handover(Transition::Reload, |step| {
            log.push(step);
            if step == Probe {
                return Err("promoted PID stopped responding".into());
            }
            Ok(())
        });
        assert!(result.unwrap_err().contains("promoted PID"));
        assert_eq!(log, [ApplyProxy, Probe, ResumePrevious, RestoreUnits]);
    }

    #[test]
    fn proxy_merge_cutover_rolls_back_when_not_ready() {
        use Handover::*;
        let mut log = vec![];
        let result = handover(Transition::Cutover, |op| {
            log.push(op);
            if op == Probe {
                Err("timeout".into())
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(
            log,
            [
                StopForwarder,
                ApplyProxy,
                Probe,
                StopCandidate,
                RestoreUnits,
                StartForwarder,
                StartProxy
            ]
        );
    }

    #[test]
    fn names_use_the_prefix_and_never_collide_with_stock_orbit() {
        let s = settings("orbit-alt");
        assert_eq!(user(&s), "orbit-alt-proxy");
        assert_eq!(unit(&s), "orbit-alt-proxy.service");
        assert_eq!(binary(&s), "/opt/orbit-alt-agent/current/bin/orbit-agent");
    }

    #[test]
    fn proxy_unit_uses_stable_agent_binary_and_hardened_service_without_squid_or_nft() {
        let s = settings("orbit-alt");
        let cfg = Config::from_settings(&s);
        assert!(cfg.upstream_proxy.is_none());

        let u = render_proxy_unit(&cfg, "10.253.2.1", "10.253.2.0/24");
        assert!(
            u.contains("\nWants=network-online.target incus.service\n"),
            "{u}"
        );
        assert!(
            u.contains("\nAfter=network-online.target incus.service\n"),
            "{u}"
        );
        assert!(u.contains("\nStartLimitIntervalSec=0\n"), "{u}");
        assert!(u.contains("User=orbit-alt-proxy\n"), "{u}");
        assert!(u.contains("ReadOnlyPaths=-/run/orbit-alt-proxy\n"));
        assert!(u.contains("Group=orbit-alt-proxy\n"), "{u}");
        assert!(
            u.contains(
                "ExecStart=/opt/orbit-alt-agent/current/bin/orbit-agent proxy --listen 10.253.2.1:3128 --cidr 10.253.2.0/24\n"
            ),
            "{u}"
        );
        assert!(u.contains("NoNewPrivileges=true\n"), "{u}");
        assert!(u.contains("ProtectSystem=strict\n"), "{u}");
        assert!(!u.contains("squid"), "{u}");
        assert!(!u.contains("nft"), "{u}");
        assert!(!u.contains("--upstream-proxy"), "{u}");
    }

    #[test]
    fn nested_node_passes_upstream_proxy_flag_to_orbit_proxy() {
        let mut s = settings("orbit");
        s.instance_proxy = Some("http://10.253.0.1:3128".into());
        let cfg = Config::from_settings(&s);
        assert_eq!(
            cfg.upstream_proxy.as_ref().map(ToString::to_string),
            Some("http://10.253.0.1:3128".to_owned())
        );

        let u = render_proxy_unit(&cfg, "10.253.1.1", "10.253.1.0/24");
        assert!(
            u.contains(
                "ExecStart=/opt/orbit-agent/current/bin/orbit-agent proxy --listen 10.253.1.1:3128 --cidr 10.253.1.0/24 --upstream-proxy http://10.253.0.1:3128\n"
            ),
            "{u}"
        );
    }

    #[test]
    fn cleanup_legacy_stops_only_own_prefix_squid_and_table_units() {
        let root =
            std::env::temp_dir().join(format!("orbit-legacy-egress-{}", uuid::Uuid::new_v4()));
        let legacy = LegacyPaths::under(&root, "orbit-alt");
        let other = LegacyPaths::under(&root, "orbit");
        std::fs::create_dir_all(&legacy.unit_dir).unwrap();
        std::fs::create_dir_all(root.join("etc/squid")).unwrap();
        std::fs::create_dir_all(&legacy.egress_dir).unwrap();
        std::fs::create_dir_all(&other.egress_dir).unwrap();

        // Both our prefix's legacy units and files AND another prefix's (e.g. old Orbit on Beast).
        let unit_dir = &legacy.unit_dir;
        std::fs::write(unit_dir.join(&legacy.proxy_unit), b"legacy squid").unwrap();
        std::fs::write(unit_dir.join(&legacy.table_unit), b"legacy table").unwrap();
        std::fs::write(unit_dir.join(&other.proxy_unit), b"other orbit").unwrap();
        std::fs::write(&legacy.squid_config, b"own squid").unwrap();
        std::fs::write(&other.squid_config, b"other squid").unwrap();
        std::fs::write(legacy.egress_dir.join("egress.nft"), b"own").unwrap();

        let remove = |p: &str| {
            let path = Path::new(p);
            if path.is_dir() {
                std::fs::remove_dir_all(path).unwrap();
            } else {
                std::fs::remove_file(path).unwrap();
            }
        };
        let mut stopped = Vec::new();
        let mut removed = Vec::new();
        let mut reloads = 0;

        let changed = cleanup_legacy_with(
            &legacy,
            |u| {
                stopped.push(u.to_owned());
                Ok(())
            },
            || {
                reloads += 1;
                Ok(())
            },
            |p| {
                removed.push(p.to_owned());
                remove(p);
                Ok(true)
            },
        )
        .unwrap();

        assert!(changed);
        // Stops proxy before table unit so port 3128 frees and table ExecStop runs cleanly.
        assert_eq!(
            stopped,
            vec![
                "orbit-alt-instance-egress.service",
                "orbit-alt-instance-egress-table.service"
            ]
        );
        assert_eq!(reloads, 1);
        let lossy = |p: &Path| p.to_string_lossy().into_owned();
        assert_eq!(
            removed,
            vec![
                lossy(&unit_dir.join(&legacy.proxy_unit)),
                lossy(&unit_dir.join(&legacy.table_unit)),
                lossy(&legacy.squid_config),
                lossy(&legacy.egress_dir),
            ]
        );
        assert!(
            removed.iter().all(|p| Path::new(p).starts_with(&root)),
            "only paths under the injected root: {removed:?}"
        );
        // CRITICAL: another prefix's Squid unit and files must NEVER be touched!
        assert!(unit_dir.join(&other.proxy_unit).exists());
        assert!(other.squid_config.exists());
        assert!(other.egress_dir.exists());
        assert!(
            !stopped.contains(&other.proxy_unit),
            "other prefix's unit never stopped"
        );

        // Second run is a no-op.
        let mut second_reloads = 0;
        let second = cleanup_legacy_with(
            &legacy,
            |_| panic!("should not stop anything"),
            || {
                second_reloads += 1;
                Ok(())
            },
            |p| panic!("should not remove {p}"),
        )
        .unwrap();
        assert!(!second);
        assert_eq!(second_reloads, 0);

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn legacy_paths_are_absolute_host_paths_under_root() {
        let legacy = LegacyPaths::under(Path::new("/"), "orbit-alt");
        assert_eq!(legacy.unit_dir, Path::new("/etc/systemd/system"));
        assert_eq!(
            legacy.squid_config,
            Path::new("/etc/squid/orbit-alt-instance-egress.conf")
        );
        assert_eq!(
            legacy.squid_config_new,
            Path::new("/etc/squid/orbit-alt-instance-egress.conf.new")
        );
        assert_eq!(
            legacy.egress_dir,
            Path::new("/etc/orbit-alt/instance-egress")
        );
    }

    #[test]
    fn prerequisites_install_no_squid_or_nftables_packages() {
        let s = settings("orbit-alt");
        let steps = prerequisites(&s);
        assert_eq!(
            steps,
            vec![Step::User {
                name: "orbit-alt-proxy".into(),
                home: "/var/lib/orbit-alt/proxy".into(),
            }]
        );
    }

    #[test]
    fn static_no_proxy_includes_loopback_gateway_and_private_tlds() {
        assert_eq!(proxy_host("http://10.253.2.1:3128"), Some("10.253.2.1"));
        assert_eq!(proxy_host("http://user:pass@10.253.2.1:3128"), None);
        assert_eq!(
            no_proxy("10.253.2.1"),
            "localhost,127.0.0.1,::1,10.253.2.1,.orbit,.test,.prod"
        );
    }

    #[test]
    fn converge_restarts_proxy_on_unit_change_or_staleness_and_is_idempotent() {
        let dir =
            std::env::temp_dir().join(format!("orbit-proxy-converge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let unit_path = dir.join("orbit-proxy.service");
        std::fs::write(&unit_path, b"[Unit]\n").unwrap();
        let current = dir.join("current");
        std::os::unix::fs::symlink("v1", &current).unwrap();
        let unit_file = unit_path.to_str().unwrap().to_owned();
        let current_link = current.to_str().unwrap().to_owned();
        let binary = current.join("bin/orbit-agent").to_str().unwrap().to_owned();

        let clock = check::Clock::now();
        let fresh_start = u64::try_from(clock.monotonic_us + 60_000_000).unwrap();
        let stale_start = u64::try_from((clock.monotonic_us - 60_000_000).max(1)).unwrap();

        let state = std::cell::RefCell::new(check::Unit {
            running: true,
            need_reload: false,
            started_us: stale_start,
            main_pid: None,
        });
        let run = |unit_changed: bool| -> (bool, Vec<String>) {
            let log = std::cell::RefCell::new(Vec::new());
            let mut ops = UnitActions {
                read_unit: |_: &str| Some(state.borrow().clone()),
                daemon_reload: || {
                    log.borrow_mut().push("daemon-reload".into());
                    state.borrow_mut().need_reload = false;
                    Ok(())
                },
                unit_ensure: |_: &str| Ok(false),
                restart_unit: |u: &str| {
                    log.borrow_mut().push(format!("restart:{u}"));
                    state.borrow_mut().started_us = fresh_start;
                    Ok(())
                },
            };
            let changed = converge_unit(
                "orbit-proxy.service",
                &unit_file,
                &current_link,
                &binary,
                unit_changed,
                &clock,
                &mut ops,
            )
            .unwrap();
            (changed, log.into_inner())
        };

        // Stale unit file -> restarts once, second call is a no-op.
        let (changed, log) = run(false);
        assert!(changed);
        assert_eq!(log, vec!["restart:orbit-proxy.service"]);
        let (changed, log) = run(false);
        assert!(!changed);
        assert!(log.is_empty(), "{log:?}");

        // Unit file edited -> daemon-reload + restart.
        let (changed, log) = run(true);
        assert!(changed);
        assert_eq!(log, vec!["daemon-reload", "restart:orbit-proxy.service"]);

        // An agent self-update flips `current` after the proxy started -> restart onto the new binary.
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(600);
        std::fs::File::options()
            .write(true)
            .open(&unit_path)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();
        state.borrow_mut().started_us = stale_start;
        std::fs::remove_file(&current).unwrap();
        std::os::unix::fs::symlink("v2", &current).unwrap();
        let (changed, log) = run(false);
        assert!(changed);
        assert_eq!(log, vec!["restart:orbit-proxy.service"]);
        let (changed, log) = run(false);
        assert!(!changed);
        assert!(log.is_empty(), "{log:?}");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn require_active_checks_proxy_unit_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("orbit-proxy-active-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_stub = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        };
        let active = write_stub("ok", "printf 'active\\n'");
        let failed = write_stub("bad", "printf 'failed\\n'");
        assert!(
            require_active_with(&active, "orbit-proxy.service", Duration::from_secs(5)).is_ok()
        );
        assert!(
            require_active_with(&failed, "orbit-proxy.service", Duration::from_secs(5)).is_err()
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
