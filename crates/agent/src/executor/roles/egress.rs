//! The egress proxy of an Instance container host: `orbit-agent proxy` running as
//! `<prefix>-proxy` on port 3128 of the Instance bridge's gateway address in its own systemd unit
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

use orbit_host::{FileEnsure, UnitEnsure, UnitState};
use orbit_proxy::UpstreamProxy;

use super::{Owned, Settings, Step, check, runner};

/// The TCP port `orbit-proxy` listens on at the Instance bridge's gateway address.
pub const PORT: u16 = 3128;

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

/// The static `NO_PROXY` / `no_proxy` bypass list baked into every container: loopback, the
/// bridge gateway address, and Orbit's private routing TLDs.
pub fn no_proxy(gateway: &str) -> String {
    let mut list = format!("localhost,127.0.0.1,::1,{gateway}");
    for domain in orbit_proxy::DEFAULT_PRIVATE_TLDS {
        list.push_str(",.");
        list.push_str(domain);
    }
    list
}

/// Everything [`converge`] needs to configure `<prefix>-proxy.service` once the bridge address is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub prefix: String,
    projects: Vec<String>,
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
        let mut projects = crate::executor::instance::dev_projects(s);
        projects.push(super::instances::project(
            s,
            super::runtime::Flavor::Production,
        ));
        Self {
            prefix: s.prefix.clone(),
            projects,
            user: user(s),
            unit: unit(s),
            current: current(s),
            binary: binary(s),
            port: PORT,
            upstream_proxy,
        }
    }

    /// The paths whose change asks the running proxy to restart: its unit file in `unit_dir` and the agent's
    /// `current` link, so a self-update also moves the proxy to the new binary.
    pub fn restart_paths(&self, unit_dir: &str) -> Vec<String> {
        vec![format!("{unit_dir}/{}", self.unit), self.current.clone()]
    }
}

/// Preparatory steps before `Step::InstanceHost`: create the dedicated `<prefix>-proxy` system user.
pub fn prerequisites(s: &Settings) -> Vec<Step> {
    vec![Step::User {
        name: user(s),
        home: format!("{}/proxy", s.lib()),
    }]
}

/// Removal steps when the container host role leaves: stop and remove `<prefix>-proxy.service`
/// and remove the dedicated system user.
pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::Remove {
            path: format!("/run/{}", user(s)),
        },
        Step::RemoveUser { name: user(s) },
    ]
}

/// Renders the hardened systemd unit running `orbit-agent proxy` on `<gateway>:<port>`.
pub fn render_proxy_unit(cfg: &Config, gateway: &str, cidr: &str) -> String {
    let upstream = match &cfg.upstream_proxy {
        Some(parent) => format!(" --upstream-proxy {parent}"),
        None => String::new(),
    };
    format!(
        "[Unit]\n\
         Description=Orbit Instance egress proxy\n\
         After=network-online.target incus.service\n\
         Wants=network-online.target incus.service\n\
         StartLimitIntervalSec=0\n\
         \n\
         [Service]\n\
         User={user}\n\
         Group={user}\n\
         Environment=ORBIT_PROXY_OWNER_DIR=/run/{user}\n\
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
    if !started {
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

/// Converges `<prefix>-proxy.service` (cleaning up any legacy `<prefix>-instance-egress*.service`
/// units on upgraded nodes first), then verifies that `orbit-proxy` is listening on
/// `<gateway>:<port>` and active.
pub fn converge(cfg: &Config, gateway: &str, cidr: &str) -> Result<bool, String> {
    owners::converge(cfg, gateway, cidr)?;
    let mut changed = cleanup_legacy(&cfg.prefix)?;
    let system = orbit_host::NodeSystem::new();
    let host_err = |f: orbit_host::Failure| format!("{}: {}", f.code, f.detail);

    let proxy_unit_path = format!("/etc/systemd/system/{}", cfg.unit);
    let unit_changed = runner::write_file(
        &Owned::root(&proxy_unit_path, 0o644),
        render_proxy_unit(cfg, gateway, cidr).as_bytes(),
        None,
    )?;

    let clock = check::Clock::now();
    let mut ops = UnitActions {
        read_unit: check::read_unit,
        daemon_reload: runner::manager,
        unit_ensure: |unit: &str| {
            orbit_host::unit_ensure(
                &system,
                &UnitEnsure {
                    unit: unit.into(),
                    enabled: true,
                    state: UnitState::Running,
                    budget_ms: 60_000,
                },
            )
            .map(orbit_host::Changes::changed)
            .map_err(host_err)
        },
        restart_unit: |unit: &str| runner::command(&["systemctl", "restart", unit]).map(drop),
    };
    changed |= converge_unit(
        &cfg.unit,
        &proxy_unit_path,
        &cfg.current,
        &cfg.binary,
        unit_changed,
        &clock,
        &mut ops,
    )?;

    wait_listener(gateway, cfg.port, Duration::from_secs(30))?;
    require_active(&cfg.unit)?;
    Ok(changed)
}

/// Waits for `<gateway>:<port>` to accept TCP connections.
fn wait_listener(gateway: &str, port: u16, timeout: Duration) -> Result<(), String> {
    let ip: Ipv4Addr = gateway
        .parse()
        .map_err(|_| format!("invalid bridge gateway IPv4 address: {gateway}"))?;
    let addr = SocketAddr::new(IpAddr::V4(ip), port);
    let deadline = Instant::now() + timeout;
    loop {
        if TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "instance.host_unavailable: egress proxy did not listen on {gateway}:{port} within {}s",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn require_active(proxy_unit: &str) -> Result<(), String> {
    require_active_with("systemctl", proxy_unit)
}

fn require_active_with(systemctl: &str, proxy_unit: &str) -> Result<(), String> {
    let mut command = orbit_command::BoundedCommand::new(systemctl, Duration::from_secs(30));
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
        assert!(require_active_with(&active, "orbit-proxy.service").is_ok());
        assert!(require_active_with(&failed, "orbit-proxy.service").is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
