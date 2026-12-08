//! The egress proxy of an Instance container host: Squid as `<prefix>-egress` on port 3128 of the
//! Instance bridge's gateway address, and its own nftables table `<prefix>_instance_egress` that
//! keeps it off the node itself, WireGuard, private IPv4 ranges, and all of IPv6.
//!
//! Ported from Orbit's `apps/gateway/app/Domain/Instances/InstanceEgress.php` and
//! `swamp/ansible/tasks/instance-egress.yml` (`feat/gateway-rust-migration`), with every unit,
//! user, config, directory, and nftables table prefixed so a shared node (such as Beast) never
//! collides with another Orbit installation's `proxy` user or `orbit_instance_egress` table.

use std::net::Ipv4Addr;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

use super::{Owned, Settings, Step, check, instances, runner, script};

const MASK_SCRIPT: &str = include_str!("../../../../../node/scripts/squid-mask.sh");

/// The TCP port Squid listens on at the Instance bridge's gateway address.
pub const PORT: u16 = 3128;

/// systemd-resolved's stub resolver: the proxy's only DNS path.
pub const RESOLVER: &str = "127.0.0.53";

/// IPv4 ranges that are not the public internet: this network, private, CGNAT, loopback,
/// link-local, special, benchmark, multicast, and reserved (`InstanceEgress::PrivateV4`).
pub const PRIVATE_V4: &[&str] = &[
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.0.0.0/24",
    "192.168.0.0/16",
    "198.18.0.0/15",
    "224.0.0.0/4",
    "240.0.0.0/4",
];

/// Private routing TLDs Squid refuses before looking them up.
pub const DEFAULT_PRIVATE_DOMAINS: &[&str] = &["orbit", "omega", "test", "prod"];

/// Dedicated system user running Squid (`<prefix>-egress`).
pub fn user(s: &Settings) -> String {
    format!("{}-egress", s.prefix)
}

/// Folder holding `egress.nft`.
pub fn directory(s: &Settings) -> String {
    format!("{}/instance-egress", s.etc())
}

/// Path to the nftables ruleset file.
pub fn ruleset_path(s: &Settings) -> String {
    format!("{}/egress.nft", directory(s))
}

/// Path to the Squid configuration inside `/etc/squid` (the directory Squid's AppArmor profile lets
/// it read).
pub fn config_path(s: &Settings) -> String {
    format!("/etc/squid/{}-instance-egress.conf", s.prefix)
}

/// Systemd service running Squid.
pub fn unit(s: &Settings) -> String {
    format!("{}-instance-egress.service", s.prefix)
}

/// Systemd oneshot service loading the nftables table early at boot.
pub fn table_unit(s: &Settings) -> String {
    format!("{}-instance-egress-table.service", s.prefix)
}

/// nftables `inet` table name (`<prefix>_instance_egress` with `-` replaced by `_`).
pub fn table(s: &Settings) -> String {
    format!("{}_instance_egress", s.prefix.replace('-', "_"))
}

/// Alphanumeric Squid service name (`-n`), so two Squid instances on a shared host (such as Beast)
/// never collide on `/dev/shm/squid-*.shm` IPC segments.
pub fn service_name(s: &Settings) -> String {
    let base: String = s
        .prefix
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect();
    format!("{base}egress")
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

/// The base `NO_PROXY` / `no_proxy` bypass list every container starts with
/// (`InstanceEgress::environment`): loopback and the bridge's gateway address.
pub fn base_no_proxy(gateway: &str) -> String {
    format!("localhost,127.0.0.1,::1,{gateway}")
}

/// Composes a container's `NO_PROXY` / `no_proxy` value (`InstanceNodeServiceTargets::proxyEnvironment`):
/// the base list (`localhost,127.0.0.1,::1,<gateway>`), plus any distinct attached server hosts,
/// plus any distinct private hostnames (such as `reverb.omega`).
pub fn compose_no_proxy<'a>(
    gateway: &str,
    hosts: impl IntoIterator<Item = &'a str>,
    private_names: impl IntoIterator<Item = &'a str>,
) -> String {
    let mut entries = vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
        "::1".to_owned(),
        gateway.to_owned(),
    ];
    for item in hosts.into_iter().chain(private_names) {
        if !item.is_empty() && !entries.iter().any(|existing| existing == item) {
            entries.push(item.to_owned());
        }
    }
    entries.join(",")
}

/// The two container drop-ins that override the image's base `NO_PROXY` / `no_proxy` for systemd
/// units and login shells (Orbit's `instance_node_services.py` `proxy_files` and `start.rs`
/// `manager_proxy`), sorting after `90-<prefix>-runtime.*`.
pub fn container_proxy_files(prefix: &str, no_proxy: &str) -> [(String, String); 2] {
    let marker = "# Managed by Orbit: instance egress proxy bypass.\n";
    let assignments = format!("NO_PROXY={no_proxy} no_proxy={no_proxy}");
    [
        (
            format!("/etc/systemd/system.conf.d/99-{prefix}-egress-proxy.conf"),
            format!("{marker}[Manager]\nDefaultEnvironment={assignments}\n"),
        ),
        (
            format!("/etc/profile.d/99-{prefix}-egress-proxy.sh"),
            format!("{marker}export {assignments}\n"),
        ),
    ]
}

/// Parses Orbit-managed `/etc/hosts` lines (`<address> <name> # <prefix>`) into `(address, name)`
/// pairs, for re-composing `NO_PROXY` on existing containers during converge.
pub fn managed_hosts_entries(content: &str, prefix: &str) -> Vec<(String, String)> {
    let marker = format!(" # {prefix}");
    content
        .lines()
        .filter_map(|line| {
            let body = line.strip_suffix(&marker)?;
            let mut parts = body.split_whitespace();
            let addr = parts.next()?;
            let name = parts.next()?;
            Some((addr.to_owned(), name.to_owned()))
        })
        .collect()
}

/// Updates one container's `NO_PROXY` / `no_proxy` bypass everywhere processes read it:
/// 1. Incus container `environment.NO_PROXY` / `environment.no_proxy` (for `incus exec`),
/// 2. `/etc/systemd/system.conf.d/99-<prefix>-egress-proxy.conf` and `/etc/profile.d/99-<prefix>-egress-proxy.sh`,
/// 3. when `running`, systemd's live manager environment (`systemctl set-environment`).
///
/// Answers whether anything changed.
pub fn converge_container_proxy(
    prefix: &str,
    project: &str,
    name: &str,
    no_proxy: &str,
    running: bool,
) -> Result<bool, String> {
    use crate::executor::instance::incus;

    let mut changed = orbit_incus::config_ensure(&json!({
        "project": project,
        "instance": name,
        "config": {
            "environment.NO_PROXY": no_proxy,
            "environment.no_proxy": no_proxy,
        },
        "timeout_ms": 60_000,
    }))
    .map_err(incus::incus_error)?
        > 0;
    for (path, content) in container_proxy_files(prefix, no_proxy) {
        if incus::push_file_changed(project, name, &path, 0, 0, "0644", content.as_bytes())? {
            changed = true;
        }
    }
    if running {
        let shown = incus::exec(project, name, 30, &["systemctl", "show-environment"])?;
        if !manager_env_matches(&shown, no_proxy) {
            let upper = format!("NO_PROXY={no_proxy}");
            let lower = format!("no_proxy={no_proxy}");
            incus::exec(
                project,
                name,
                30,
                &["systemctl", "set-environment", &upper, &lower],
            )?;
            changed = true;
        }
    }
    Ok(changed)
}

pub(crate) fn manager_env_matches(show_environment: &str, no_proxy: &str) -> bool {
    let upper = format!("NO_PROXY={no_proxy}");
    let lower = format!("no_proxy={no_proxy}");
    let mut has_upper = false;
    let mut has_lower = false;
    for line in show_environment.lines() {
        if line == upper {
            has_upper = true;
        } else if line == lower {
            has_lower = true;
        }
    }
    has_upper && has_lower
}

/// Try-restarts every active `<prefix>-*.service` unit in a running container so units pick up
/// updated environment or proxy settings. Answers the restarted unit names.
pub fn refresh_container_units(
    prefix: &str,
    project: &str,
    name: &str,
) -> Result<Vec<String>, String> {
    use crate::executor::instance::incus;

    let pattern = format!("{prefix}-*.service");
    let listed = incus::exec(
        project,
        name,
        30,
        &[
            "systemctl",
            "list-units",
            "--plain",
            "--no-legend",
            "--state=active",
            "--",
            &pattern,
        ],
    )?;
    let units: Vec<String> = listed
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    if !units.is_empty() {
        let mut argv = vec!["systemctl", "try-restart", "--"];
        argv.extend(units.iter().map(String::as_str));
        incus::exec(project, name, 120, &argv)?;
    }
    Ok(units)
}

/// An upstream parent proxy for nested fleet nodes (`http://<ip>:<port>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parent {
    pub host: Ipv4Addr,
    pub port: u16,
}

impl Parent {
    /// Parses a plain IPv4 HTTP proxy URL (`http://<ipv4>:<port>`) into a [`Parent`].
    pub fn parse(raw: &str) -> Option<Self> {
        if !orbit_host::plain_proxy(raw) {
            return None;
        }
        let rest = raw.strip_prefix("http://")?;
        let (host, port) = rest.rsplit_once(':')?;
        let host: Ipv4Addr = host.parse().ok()?;
        let port: u16 = port.parse().ok().filter(|p| *p > 0)?;
        Some(Self { host, port })
    }
}

/// Everything [`converge`] needs to configure the egress proxy once the bridge address is known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    pub prefix: String,
    pub user: String,
    pub directory: String,
    pub ruleset_path: String,
    pub config_path: String,
    pub unit: String,
    pub table_unit: String,
    pub table: String,
    pub service_name: String,
    pub port: u16,
    pub private_domains: Vec<String>,
    pub parent: Option<Parent>,
}

impl Config {
    pub fn from_settings(s: &Settings) -> Self {
        let parent = s.instance_proxy.as_deref().and_then(Parent::parse);
        Self {
            prefix: s.prefix.clone(),
            user: user(s),
            directory: directory(s),
            ruleset_path: ruleset_path(s),
            config_path: config_path(s),
            unit: unit(s),
            table_unit: table_unit(s),
            table: table(s),
            service_name: service_name(s),
            port: PORT,
            private_domains: DEFAULT_PRIVATE_DOMAINS
                .iter()
                .map(|d| (*d).to_owned())
                .collect(),
            parent,
        }
    }
}

/// Preparatory steps before `Step::InstanceHost`: mask the stock `squid.service`, install
/// `squid` and `nftables`, and create the dedicated `<prefix>-egress` system user.
pub fn prerequisites(s: &Settings) -> Vec<Step> {
    vec![
        script("squid-mask", MASK_SCRIPT, vec![]),
        Step::Packages(vec!["squid".into(), "nftables".into()]),
        Step::User {
            name: user(s),
            home: format!("{}/egress", s.lib()),
        },
    ]
}

/// Removal steps when the container host role leaves: stop and remove both units (stopping the
/// table unit deletes the nftables table), delete the config and ruleset folder, and remove the
/// dedicated system user. Never unmasks stock `squid.service` or removes the `squid` package.
pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::RemoveUnit {
            unit: table_unit(s),
        },
        Step::Remove {
            path: config_path(s),
        },
        Step::Remove {
            path: format!("{}.new", config_path(s)),
        },
        Step::Remove { path: directory(s) },
        Step::RemoveUser { name: user(s) },
    ]
}

/// Renders Squid's configuration (`InstanceEgress::squid`).
pub fn render_squid(cfg: &Config, gateway: &str, cidr: &str) -> String {
    let domains = cfg
        .private_domains
        .iter()
        .map(|d| format!(".{d}"))
        .collect::<Vec<_>>()
        .join(" ");
    let to_localhost = if cfg.parent.is_none() {
        "http_access deny to_localhost\n"
    } else {
        ""
    };
    let forward = match &cfg.parent {
        None => String::new(),
        Some(p) => format!(
            "\ncache_peer {} parent {} 0 no-query no-digest default\nnever_direct allow all\n",
            p.host, p.port
        ),
    };
    format!(
        "# Managed by Orbit: the Instance egress proxy.\n\
         http_port {gateway}:{port}\n\
         dns_nameservers {RESOLVER}\n\
         hosts_file none\n\
         pid_filename none\n\
         netdb_filename none\n\
         pinger_enable off\n\
         visible_hostname {prefix}-egress\n\
         cache_log /dev/null\n\
         cache deny all\n\
         cache_mem 0 MB\n\
         digest_generation off\n\
         coredump_dir none\n\
         via off\n\
         forwarded_for delete\n\
         httpd_suppress_version_string on\n\
         shutdown_lifetime 2 seconds\n\
         logformat orbit %>a %rm %ru %>Hs %<a %<st\n\
         access_log syslog:daemon.info orbit\n\
         \n\
         acl bridge src {cidr}\n\
         acl private_name dstdomain {domains}\n\
         http_access deny !bridge\n\
         http_access deny manager\n\
         {to_localhost}\
         http_access deny private_name\n\
         http_access allow bridge\n\
         http_access deny all\n\
         {forward}",
        port = cfg.port,
        prefix = cfg.prefix,
    )
}

/// Renders the egress proxy's nftables table (`InstanceEgress::ruleset`).
///
/// The table replaces itself atomically (`table ...; delete table ...; table ... { ... }`) so
/// reloads never leave a window without rules.
pub fn render_ruleset(cfg: &Config, bridge: &str, gateway: &str) -> String {
    let v4 = PRIVATE_V4.join(", ");
    let parent_rule = match &cfg.parent {
        None => String::new(),
        Some(p) => format!("\n\t\tip daddr {} tcp dport {} return", p.host, p.port),
    };
    // Guard both the plain `orbit` WireGuard interface (on shared hosts like Beast) and `<prefix>`.
    let wg_rule = if cfg.prefix == "orbit" {
        r#"oifname "orbit" counter reject"#.to_owned()
    } else {
        format!(r#"oifname {{ "orbit", "{}" }} counter reject"#, cfg.prefix)
    };
    format!(
        "# Managed by Orbit: the Instance egress proxy.\n\
         table inet {table}\n\
         delete table inet {table}\n\
         table inet {table} {{\n\
         \tset private_v4 {{\n\
         \t\ttype ipv4_addr\n\
         \t\tflags interval\n\
         \t\telements = {{ {v4} }}\n\
         \t}}\n\
         \tchain input {{\n\
         \t\ttype filter hook input priority filter - 10; policy accept;\n\
         \t\tip daddr {gateway} tcp dport {port} iifname != \"{bridge}\" counter reject with tcp reset\n\
         \t}}\n\
         \tchain output {{\n\
         \t\ttype filter hook output priority filter - 10; policy accept;\n\
         \t\tmeta skuid \"{user}\" jump squid_out\n\
         \t}}\n\
         \tchain squid_out {{\n\
         \t\tct state != new return\n\
         \t\tip daddr {RESOLVER} meta l4proto {{ tcp, udp }} th dport 53 return{parent_rule}\n\
         \t\tfib daddr type local counter reject\n\
         \t\t{wg_rule}\n\
         \t\tip daddr @private_v4 counter reject\n\
         \t\tmeta nfproto ipv6 counter reject\n\
         \t}}\n\
         }}\n",
        table = cfg.table,
        port = cfg.port,
        user = cfg.user,
    )
}

/// Renders the oneshot systemd unit that loads the nftables table early at boot.
///
/// `PartOf=nftables.service` and `ReloadPropagatedFrom=nftables.service` ensure that reloading
/// `nftables.service` (`flush ruleset`) re-applies our table immediately, and stopping
/// `nftables.service` stops this unit (which stops Squid through `BindsTo`).
pub fn render_table_unit(cfg: &Config) -> String {
    format!(
        "[Unit]\n\
         Description=Orbit Instance egress proxy: its nftables table\n\
         DefaultDependencies=no\n\
         After=local-fs.target nftables.service\n\
         Before=network-pre.target wg-quick@{prefix}.service docker.service incus.service {unit}\n\
         Wants=network-pre.target\n\
         PartOf=nftables.service\n\
         ReloadPropagatedFrom=nftables.service\n\
         \n\
         [Service]\n\
         Type=oneshot\n\
         RemainAfterExit=yes\n\
         ExecStart=/usr/sbin/nft --file {ruleset}\n\
         ExecReload=/usr/sbin/nft --file {ruleset}\n\
         ExecStop=-/usr/sbin/nft delete table inet {table}\n\
         \n\
         [Install]\n\
         WantedBy=sysinit.target\n",
        prefix = cfg.prefix,
        unit = cfg.unit,
        ruleset = cfg.ruleset_path,
        table = cfg.table,
    )
}

/// Renders the hardened systemd unit running Squid bound to its nftables table.
pub fn render_proxy_unit(cfg: &Config) -> String {
    format!(
        "[Unit]\n\
         Description=Orbit Instance egress proxy\n\
         After=network-online.target incus.service {table_unit}\n\
         Wants=network-online.target\n\
         BindsTo={table_unit}\n\
         PartOf={table_unit}\n\
         \n\
         [Service]\n\
         User={user}\n\
         Group={user}\n\
         ExecStartPre=+/usr/sbin/nft list table inet {table}\n\
         ExecStart=/usr/sbin/squid -N -n {service_name} -d 1 -f {config}\n\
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
        table_unit = cfg.table_unit,
        user = cfg.user,
        table = cfg.table,
        service_name = cfg.service_name,
        config = cfg.config_path,
    )
}

/// The UFW rule admitting containers on `bridge` to Squid at `<gateway>:<port>` (comment
/// `<bridge>-egress`, removed by `instance-host-remove.sh` when the bridge goes).
pub fn ufw_rule(bridge: &str, gateway: &str, port: u16) -> (&'static str, Vec<String>) {
    let port = port.to_string();
    (
        "egress",
        [
            "allow", "in", "on", bridge, "proto", "tcp", "from", "any", "to", gateway, "port",
            &port,
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect(),
    )
}

/// File changes written during one [`converge`] call before reconciling the egress units.
#[derive(Debug, Default, Clone, Copy)]
struct FileChanges {
    ruleset: bool,
    table_unit: bool,
    squid: bool,
    proxy_unit: bool,
}

/// Callbacks for [`converge_units`], so unit tests exercise `NeedDaemonReload`, stale unit/config
/// detection, and idempotence without touching systemd or nftables.
struct UnitActions<R, D, E, T, N, S> {
    read_unit: R,
    daemon_reload: D,
    unit_ensure: E,
    table_present: T,
    reload_table: N,
    restart_unit: S,
}

/// Reconciles the egress table and proxy systemd units and live nftables table after writing
/// files, mirroring `runner.rs` and `check.rs`:
/// - reads both unit states BEFORE any `daemon-reload` (which clears `NeedDaemonReload`);
/// - runs `daemon-reload` once if either unit file changed or either unit reports `need_reload`;
/// - ensures the table unit is running (never restarting it, as stopping deletes the table) and
///   re-applies the ruleset in place if the live kernel table is missing or the ruleset changed;
/// - ensures the proxy unit is running, restarting an already-running proxy whenever its config or
///   unit file changed in this call OR `check::stale` flags it (either `need_reload` or a unit or
///   config file newer than `started_us`).
fn converge_units<R, D, E, T, N, S>(
    table_unit: &str,
    proxy_unit: &str,
    proxy_unit_path: &str,
    config_path: &str,
    files: FileChanges,
    clock: &check::Clock,
    ops: &mut UnitActions<R, D, E, T, N, S>,
) -> Result<bool, String>
where
    R: FnMut(&str) -> Option<check::Unit>,
    D: FnMut() -> Result<(), String>,
    E: FnMut(&str) -> Result<bool, String>,
    T: FnMut() -> bool,
    N: FnMut() -> Result<(), String>,
    S: FnMut(&str) -> Result<(), String>,
{
    let mut changed = files.ruleset || files.table_unit || files.squid || files.proxy_unit;

    let table_before = (ops.read_unit)(table_unit);
    let proxy_before = (ops.read_unit)(proxy_unit);
    if files.table_unit
        || files.proxy_unit
        || table_before.as_ref().is_some_and(|u| u.need_reload)
        || proxy_before.as_ref().is_some_and(|u| u.need_reload)
    {
        (ops.daemon_reload)()?;
        changed = true;
    }

    // Never restart the table unit: stopping it deletes the table. Start it when stopped, and
    // verify the live kernel table with `nft list table` (as Orbit's instance-host.yml does): if
    // the table was deleted or flushed while the oneshot unit stayed active, or the ruleset file
    // changed while the unit was already started, re-apply the ruleset atomically in place.
    let table_started = (ops.unit_ensure)(table_unit)?;
    changed |= table_started;
    let table_live = (ops.table_present)();
    if should_reload_table(files.ruleset, table_started, table_live) {
        (ops.reload_table)()?;
        changed = true;
    }

    let proxy_started = (ops.unit_ensure)(proxy_unit)?;
    changed |= proxy_started;
    if !proxy_started {
        let proxy_restart = [proxy_unit_path.to_owned(), config_path.to_owned()];
        let proxy_stale = proxy_before
            .as_ref()
            .is_some_and(|u| check::stale(u, &proxy_restart, clock));
        if files.proxy_unit || files.squid || proxy_stale {
            (ops.restart_unit)(proxy_unit)?;
            changed = true;
        }
    }

    Ok(changed)
}

/// Converges the nftables table, Squid configuration, both systemd units, and the bridge UFW
/// rule, then verifies that Squid is listening on `<gateway>:<port>` and both units are active.
pub fn converge(cfg: &Config, bridge: &str, gateway: &str, cidr: &str) -> Result<bool, String> {
    let mut changed = false;
    let system = orbit_host::NodeSystem::new();
    let host_err = |f: orbit_host::Failure| format!("{}: {}", f.code, f.detail);

    if orbit_host::file_ensure(
        &system,
        &json!({
            "state": "directory",
            "path": cfg.directory,
            "owner": {"user": "root", "group": "root", "mode": "0755"},
        }),
    )
    .map_err(host_err)?
        > 0
    {
        changed = true;
    }

    let ruleset = render_ruleset(cfg, bridge, gateway);
    let ruleset_changed = runner::write_file(
        &Owned::root(&cfg.ruleset_path, 0o644),
        ruleset.as_bytes(),
        Some(&["nft".into(), "--check".into(), "--file".into(), "{}".into()]),
    )?;

    let table_unit_path = format!("/etc/systemd/system/{}", cfg.table_unit);
    let table_unit_changed = runner::write_file(
        &Owned::root(&table_unit_path, 0o644),
        render_table_unit(cfg).as_bytes(),
        None,
    )?;

    let squid = render_squid(cfg, gateway, cidr);
    let squid_changed = runner::write_file(
        &Owned::root(&cfg.config_path, 0o644),
        squid.as_bytes(),
        Some(&[
            "squid".into(),
            "-k".into(),
            "parse".into(),
            "-n".into(),
            cfg.service_name.clone(),
            "-f".into(),
            "{}".into(),
        ]),
    )?;

    let proxy_unit_path = format!("/etc/systemd/system/{}", cfg.unit);
    let proxy_unit_changed = runner::write_file(
        &Owned::root(&proxy_unit_path, 0o644),
        render_proxy_unit(cfg).as_bytes(),
        None,
    )?;

    let files = FileChanges {
        ruleset: ruleset_changed,
        table_unit: table_unit_changed,
        squid: squid_changed,
        proxy_unit: proxy_unit_changed,
    };
    let clock = check::Clock::now();
    let mut ops = UnitActions {
        read_unit: check::read_unit,
        daemon_reload: runner::manager,
        unit_ensure: |unit: &str| {
            orbit_host::unit_ensure(
                &system,
                &json!({"unit": unit, "enabled": true, "state": "running", "budget_ms": 60_000}),
            )
            .map(|n| n > 0)
            .map_err(host_err)
        },
        table_present: || table_present(&cfg.table),
        reload_table: || runner::command(&[nft_bin(), "--file", &cfg.ruleset_path]).map(drop),
        restart_unit: |unit: &str| runner::command(&["systemctl", "restart", unit]).map(drop),
    };
    changed |= converge_units(
        &cfg.table_unit,
        &cfg.unit,
        &proxy_unit_path,
        &cfg.config_path,
        files,
        &clock,
        &mut ops,
    )?;

    if instances::admit(bridge, vec![ufw_rule(bridge, gateway, cfg.port)], "ufw")? {
        changed = true;
    }

    wait_listener(gateway, cfg.port, Duration::from_secs(30))?;
    require_active(&cfg.table_unit, &cfg.unit, &cfg.table)?;
    Ok(changed)
}

fn nft_bin() -> &'static str {
    if std::path::Path::new("/usr/sbin/nft").exists() {
        "/usr/sbin/nft"
    } else {
        "nft"
    }
}

/// Whether `converge` must apply the ruleset file in place: whenever the live kernel table is
/// missing (even if the oneshot `RemainAfterExit` unit stayed active), or when the ruleset file
/// changed and the unit was already started.
pub(crate) fn should_reload_table(
    ruleset_changed: bool,
    table_started: bool,
    table_live: bool,
) -> bool {
    !table_live || (ruleset_changed && !table_started)
}

/// Whether the live kernel holds the egress nftables `inet` table with its three chains
/// (`input`, `output`, `squid_out`).
pub fn table_present(table: &str) -> bool {
    table_present_with(nft_bin(), table)
}

pub(crate) fn table_present_with(nft: &str, table: &str) -> bool {
    let Ok(out) = Command::new(nft)
        .args(["list", "table", "inet", table])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let body = String::from_utf8_lossy(&out.stdout);
    body.contains("chain input")
        && body.contains("chain output")
        && body.contains("chain squid_out")
}

/// Waits for `<gateway>:<port>` to appear in `ss -H -ltn4` (without connecting over `lo`, which
/// the egress nftables input chain intentionally rejects).
fn wait_listener(gateway: &str, port: u16, timeout: Duration) -> Result<(), String> {
    let deadline = Instant::now() + timeout;
    let sport = format!(":{port}");
    loop {
        let out = Command::new("ss")
            .args(["-H", "-ltn4", "src", gateway, "sport", "=", &sport])
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("ss: {e}"))?;
        if out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "instance.host_unavailable: egress proxy did not listen on {gateway}:{port} within {}s",
                timeout.as_secs()
            ));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn require_active(table_unit: &str, proxy_unit: &str, table: &str) -> Result<(), String> {
    require_active_with("systemctl", nft_bin(), table_unit, proxy_unit, table)
}

fn require_active_with(
    systemctl: &str,
    nft: &str,
    table_unit: &str,
    proxy_unit: &str,
    table: &str,
) -> Result<(), String> {
    let out = Command::new(systemctl)
        .args(["is-active", table_unit, proxy_unit])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("systemctl is-active: {e}"))?;
    let lines: Vec<&str> = std::str::from_utf8(&out.stdout)
        .unwrap_or("")
        .lines()
        .map(str::trim)
        .collect();
    if lines != ["active", "active"] {
        return Err(format!(
            "instance.host_unavailable: the egress proxy or its nftables table is not running ({lines:?})"
        ));
    }
    if !table_present_with(nft, table) {
        return Err(format!(
            "instance.host_unavailable: the egress nftables table inet {table} is missing"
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
        let s = settings("orbit-omega");
        assert_eq!(user(&s), "orbit-omega-egress");
        assert_eq!(directory(&s), "/etc/orbit-omega/instance-egress");
        assert_eq!(
            ruleset_path(&s),
            "/etc/orbit-omega/instance-egress/egress.nft"
        );
        assert_eq!(
            config_path(&s),
            "/etc/squid/orbit-omega-instance-egress.conf"
        );
        assert_eq!(unit(&s), "orbit-omega-instance-egress.service");
        assert_eq!(table_unit(&s), "orbit-omega-instance-egress-table.service");
        assert_eq!(table(&s), "orbit_omega_instance_egress");
        assert_eq!(service_name(&s), "orbitomegaegress");
    }

    #[test]
    fn real_node_ruleset_and_squid_block_private_ranges_and_go_direct() {
        let s = settings("orbit-omega");
        let cfg = Config::from_settings(&s);
        assert!(cfg.parent.is_none());

        let nft = render_ruleset(&cfg, "orbitomegainst0", "10.253.2.1");
        assert!(nft.contains("table inet orbit_omega_instance_egress"));
        assert!(nft.contains("delete table inet orbit_omega_instance_egress"));
        assert!(nft.contains(r#"meta skuid "orbit-omega-egress" jump squid_out"#));
        assert!(nft.contains(r#"ip daddr 10.253.2.1 tcp dport 3128 iifname != "orbitomegainst0" counter reject with tcp reset"#));
        assert!(
            nft.contains(r#"ip daddr 127.0.0.53 meta l4proto { tcp, udp } th dport 53 return"#)
        );
        assert!(nft.contains(r#"oifname { "orbit", "orbit-omega" } counter reject"#));
        assert!(nft.contains("fib daddr type local counter reject"));
        assert!(nft.contains("ip daddr @private_v4 counter reject"));
        assert!(nft.contains("meta nfproto ipv6 counter reject"));
        assert!(nft.contains("10.0.0.0/8"));
        assert!(nft.contains("192.168.0.0/16"));

        let squid = render_squid(&cfg, "10.253.2.1", "10.253.2.0/24");
        assert!(squid.contains("http_port 10.253.2.1:3128"));
        assert!(squid.contains("acl bridge src 10.253.2.0/24"));
        assert!(squid.contains("acl private_name dstdomain .orbit .omega .test .prod"));
        assert!(squid.contains("http_access deny to_localhost"));
        assert!(squid.contains("http_access deny private_name"));
        assert!(!squid.contains("cache_peer"));
        assert!(!squid.contains("never_direct"));
    }

    #[test]
    fn nested_node_chains_to_parent_proxy_and_allows_it_in_nftables() {
        let mut s = settings("orbit");
        s.instance_proxy = Some("http://10.253.0.1:3128".into());
        let cfg = Config::from_settings(&s);
        assert_eq!(
            cfg.parent,
            Some(Parent {
                host: "10.253.0.1".parse().unwrap(),
                port: 3128,
            })
        );

        let nft = render_ruleset(&cfg, "orbitinst0", "10.253.1.1");
        assert!(nft.contains("ip daddr 10.253.0.1 tcp dport 3128 return"));
        assert!(nft.contains(r#"oifname "orbit" counter reject"#));

        let squid = render_squid(&cfg, "10.253.1.1", "10.253.1.0/24");
        assert!(squid.contains("cache_peer 10.253.0.1 parent 3128 0 no-query no-digest default"));
        assert!(squid.contains("never_direct allow all"));
        assert!(!squid.contains("http_access deny to_localhost"));
    }

    #[test]
    fn proxy_unit_binds_to_table_unit_and_checks_table_before_start() {
        let s = settings("orbit-omega");
        let cfg = Config::from_settings(&s);
        let u = render_proxy_unit(&cfg);
        assert!(u.contains("BindsTo=orbit-omega-instance-egress-table.service"));
        assert!(u.contains("User=orbit-omega-egress"));
        assert!(
            u.contains("ExecStartPre=+/usr/sbin/nft list table inet orbit_omega_instance_egress")
        );
        assert!(u.contains(
            "ExecStart=/usr/sbin/squid -N -n orbitomegaegress -d 1 -f /etc/squid/orbit-omega-instance-egress.conf"
        ));
        assert!(u.contains("NoNewPrivileges=true"));
        assert!(u.contains("ProtectSystem=strict"));

        let tu = render_table_unit(&cfg);
        assert!(tu.contains("PartOf=nftables.service"));
        assert!(tu.contains("ReloadPropagatedFrom=nftables.service"));
        assert!(tu.contains(
            "ExecStart=/usr/sbin/nft --file /etc/orbit-omega/instance-egress/egress.nft"
        ));
        assert!(
            tu.contains("ExecStop=-/usr/sbin/nft delete table inet orbit_omega_instance_egress")
        );
        assert!(u.contains("PartOf=orbit-omega-instance-egress-table.service"));
    }

    #[test]
    fn missing_or_flushed_egress_table_triggers_reload_and_fails_require_active() {
        use std::os::unix::fs::PermissionsExt;

        // Even when the ruleset file is unchanged and the RemainAfterExit unit is still active,
        // a missing live table forces a reload.
        assert!(should_reload_table(false, false, false));
        assert!(should_reload_table(false, true, false));
        assert!(should_reload_table(true, false, true));
        assert!(!should_reload_table(false, false, true));
        assert!(!should_reload_table(false, true, true));

        let dir = std::env::temp_dir().join(format!("orbit-egress-nft-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let write_stub = |name: &str, body: &str| {
            let path = dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path.display().to_string()
        };
        let systemctl_ok = write_stub("systemctl", "printf 'active\\nactive\\n'");
        let nft_missing = write_stub("nft-missing", "exit 1");
        let nft_flushed = write_stub(
            "nft-flushed",
            "printf 'table inet orbit_omega_instance_egress {\\n}\\n'",
        );
        let nft_present = write_stub(
            "nft-present",
            "printf 'table inet orbit_omega_instance_egress {\\n  chain input {}\\n  chain output {}\\n  chain squid_out {}\\n}\\n'",
        );

        assert!(!table_present_with(
            &nft_missing,
            "orbit_omega_instance_egress"
        ));
        assert!(!table_present_with(
            &nft_flushed,
            "orbit_omega_instance_egress"
        ));
        assert!(table_present_with(
            &nft_present,
            "orbit_omega_instance_egress"
        ));

        let err = require_active_with(
            &systemctl_ok,
            &nft_missing,
            "t.service",
            "p.service",
            "orbit_omega_instance_egress",
        )
        .unwrap_err();
        assert!(
            err.contains("orbit_omega_instance_egress is missing"),
            "{err}"
        );

        let err = require_active_with(
            &systemctl_ok,
            &nft_flushed,
            "t.service",
            "p.service",
            "orbit_omega_instance_egress",
        )
        .unwrap_err();
        assert!(
            err.contains("orbit_omega_instance_egress is missing"),
            "{err}"
        );

        assert!(
            require_active_with(
                &systemctl_ok,
                &nft_present,
                "t.service",
                "p.service",
                "orbit_omega_instance_egress",
            )
            .is_ok()
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parent_parse_rejects_non_ipv4_or_credentialed_proxies() {
        assert!(Parent::parse("http://10.253.0.1:3128").is_some());
        assert!(Parent::parse("http://user:pass@10.253.0.1:3128").is_none());
        assert!(Parent::parse("https://10.253.0.1:3128").is_none());
        assert!(Parent::parse("http://proxy.local:3128").is_none());
        assert!(Parent::parse("http://10.253.0.1:0").is_none());
    }

    #[test]
    fn no_proxy_composition_includes_loopback_gateway_attached_hosts_and_private_names() {
        assert_eq!(proxy_host("http://10.253.2.1:3128"), Some("10.253.2.1"));
        assert_eq!(proxy_host("http://user:pass@10.253.2.1:3128"), None);
        assert_eq!(
            base_no_proxy("10.253.2.1"),
            "localhost,127.0.0.1,::1,10.253.2.1"
        );
        // Local gateway endpoints deduplicate; remote hosts and private websocket names append once.
        assert_eq!(
            compose_no_proxy(
                "10.253.2.1",
                ["10.253.2.1", "10.44.0.8", "10.44.0.8"],
                ["reverb.omega", "reverb.omega"],
            ),
            "localhost,127.0.0.1,::1,10.253.2.1,10.44.0.8,reverb.omega"
        );
        let files = container_proxy_files(
            "orbit-omega",
            "localhost,127.0.0.1,::1,10.253.2.1,reverb.omega",
        );
        assert_eq!(
            files[0].0,
            "/etc/systemd/system.conf.d/99-orbit-omega-egress-proxy.conf"
        );
        assert!(files[0].1.contains(
            "DefaultEnvironment=NO_PROXY=localhost,127.0.0.1,::1,10.253.2.1,reverb.omega no_proxy=localhost,127.0.0.1,::1,10.253.2.1,reverb.omega"
        ));
        assert_eq!(files[1].0, "/etc/profile.d/99-orbit-omega-egress-proxy.sh");
        assert!(files[1].1.contains(
            "export NO_PROXY=localhost,127.0.0.1,::1,10.253.2.1,reverb.omega no_proxy=localhost,127.0.0.1,::1,10.253.2.1,reverb.omega"
        ));
    }

    #[test]
    fn converge_repairs_stale_egress_units_when_files_already_match_and_is_idempotent() {
        use std::collections::BTreeMap;

        let dir = std::env::temp_dir().join(format!("orbit-egress-stale-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let proxy_unit_path = dir.join("orbit-instance-egress.service");
        let config_path = dir.join("orbit-instance-egress.conf");
        std::fs::write(&proxy_unit_path, b"[Unit]\n").unwrap();
        std::fs::write(&config_path, b"http_port 10.253.0.1:3128\n").unwrap();

        let clock = check::Clock::now();
        // A start time safely after the files on disk (fresh) and safely before (stale).
        let fresh_start = u64::try_from(clock.monotonic_us + 60_000_000).unwrap();
        let stale_start = u64::try_from((clock.monotonic_us - 60_000_000).max(1)).unwrap();

        let table = "orbit-instance-egress-table.service";
        let proxy = "orbit-instance-egress.service";
        let run = |units: &mut BTreeMap<String, check::Unit>| -> (bool, Vec<String>) {
            let units_cell = std::cell::RefCell::new(units);
            let log = std::cell::RefCell::new(Vec::new());
            let mut ops = UnitActions {
                read_unit: |u: &str| units_cell.borrow().get(u).cloned(),
                daemon_reload: || {
                    log.borrow_mut().push("daemon-reload".into());
                    for state in units_cell.borrow_mut().values_mut() {
                        state.need_reload = false;
                    }
                    Ok(())
                },
                unit_ensure: |_: &str| Ok(false),
                table_present: || true,
                reload_table: || {
                    log.borrow_mut().push("nft-reload".into());
                    Ok(())
                },
                restart_unit: |u: &str| {
                    log.borrow_mut().push(format!("restart:{u}"));
                    if let Some(state) = units_cell.borrow_mut().get_mut(u) {
                        state.started_us = fresh_start;
                    }
                    Ok(())
                },
            };
            let changed = converge_units(
                table,
                proxy,
                proxy_unit_path.to_str().unwrap(),
                config_path.to_str().unwrap(),
                FileChanges::default(),
                &clock,
                &mut ops,
            )
            .unwrap();
            (changed, log.into_inner())
        };

        // Case 1: files already match, proxy is older than its Squid config -> restarts proxy,
        // and a second converge does nothing.
        let mut units = BTreeMap::from([
            (
                table.to_owned(),
                check::Unit {
                    running: true,
                    need_reload: false,
                    started_us: fresh_start,
                },
            ),
            (
                proxy.to_owned(),
                check::Unit {
                    running: true,
                    need_reload: false,
                    started_us: stale_start,
                },
            ),
        ]);
        let (changed, log) = run(&mut units);
        assert!(changed);
        assert_eq!(log, vec![format!("restart:{proxy}")]);
        let (changed, log) = run(&mut units);
        assert!(!changed);
        assert!(log.is_empty(), "{log:?}");

        // Case 2: files already match, both units have NeedDaemonReload=yes -> daemon-reload runs
        // once, table unit is never restarted, proxy unit restarts even though daemon-reload
        // already cleared NeedDaemonReload, and a second converge does nothing.
        units.get_mut(table).unwrap().need_reload = true;
        units.get_mut(proxy).unwrap().need_reload = true;
        let (changed, log) = run(&mut units);
        assert!(changed);
        assert_eq!(
            log,
            vec!["daemon-reload".to_owned(), format!("restart:{proxy}")]
        );
        let (changed, log) = run(&mut units);
        assert!(!changed);
        assert!(log.is_empty(), "{log:?}");

        // Case 3: only table unit has NeedDaemonReload=yes -> daemon-reload runs once, neither
        // unit restarts, and a second converge does nothing.
        units.get_mut(table).unwrap().need_reload = true;
        let (changed, log) = run(&mut units);
        assert!(changed);
        assert_eq!(log, vec!["daemon-reload".to_owned()]);
        let (changed, log) = run(&mut units);
        assert!(!changed);
        assert!(log.is_empty(), "{log:?}");

        std::fs::remove_dir_all(&dir).ok();
    }
}
