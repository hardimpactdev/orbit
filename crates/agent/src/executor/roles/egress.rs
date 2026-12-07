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

use super::{Owned, Settings, Step, instances, runner, script};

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
    changed |= ruleset_changed;

    let table_unit_path = format!("/etc/systemd/system/{}", cfg.table_unit);
    let table_unit_changed = runner::write_file(
        &Owned::root(&table_unit_path, 0o644),
        render_table_unit(cfg).as_bytes(),
        None,
    )?;
    changed |= table_unit_changed;

    if table_unit_changed {
        runner::manager()?;
    }

    // Never restart the table unit: stopping it deletes the table. Start it when stopped, and
    // verify the live kernel table with `nft list table` (as Orbit's instance-host.yml does): if
    // the table was deleted or flushed while the oneshot unit stayed active, or the ruleset file
    // changed while the unit was already started, re-apply the ruleset atomically in place.
    let table_started = orbit_host::unit_ensure(
        &system,
        &json!({"unit": cfg.table_unit, "enabled": true, "state": "running", "budget_ms": 60_000}),
    )
    .map_err(host_err)?
        > 0;
    changed |= table_started;
    let table_live = table_present(&cfg.table);
    if should_reload_table(ruleset_changed, table_started, table_live) {
        runner::command(&[nft_bin(), "--file", &cfg.ruleset_path])?;
        changed = true;
    }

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
    changed |= squid_changed;

    let proxy_unit_path = format!("/etc/systemd/system/{}", cfg.unit);
    let proxy_unit_changed = runner::write_file(
        &Owned::root(&proxy_unit_path, 0o644),
        render_proxy_unit(cfg).as_bytes(),
        None,
    )?;
    changed |= proxy_unit_changed;

    if proxy_unit_changed {
        runner::manager()?;
    }

    let proxy_started = orbit_host::unit_ensure(
        &system,
        &json!({"unit": cfg.unit, "enabled": true, "state": "running", "budget_ms": 60_000}),
    )
    .map_err(host_err)?
        > 0;
    changed |= proxy_started;
    if !proxy_started && (proxy_unit_changed || squid_changed) {
        runner::command(&["systemctl", "restart", &cfg.unit])?;
        changed = true;
    }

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

        assert!(!table_present_with(&nft_missing, "orbit_omega_instance_egress"));
        assert!(!table_present_with(&nft_flushed, "orbit_omega_instance_egress"));
        assert!(table_present_with(&nft_present, "orbit_omega_instance_egress"));

        let err = require_active_with(
            &systemctl_ok,
            &nft_missing,
            "t.service",
            "p.service",
            "orbit_omega_instance_egress",
        )
        .unwrap_err();
        assert!(err.contains("orbit_omega_instance_egress is missing"), "{err}");

        let err = require_active_with(
            &systemctl_ok,
            &nft_flushed,
            "t.service",
            "p.service",
            "orbit_omega_instance_egress",
        )
        .unwrap_err();
        assert!(err.contains("orbit_omega_instance_egress is missing"), "{err}");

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
}
