//! `firewall.*`: Orbit's host firewall policy and operator rules in the node's own nftables table (crate
//! `orbit-firewall`).
//!
//! The table is `<prefix>_firewall` in the `inet` family, with `-` in the name prefix written as `_`: `orbit_firewall`,
//! or `orbit_omega_firewall` on a node shared with another Orbit installation. The rules file is in
//! `/var/lib/<prefix>/agent/firewall`. The agent touches no other table.
//!
//! - On pure Orbit nodes (no external active `ufw`), the table enforces default-drop `input` and `forward` with
//!   Orbit's lockout floor, role ports, Incus bridge host services, and Docker DNAT guardrails (keeping WAN locked out
//!   of managed database ports).
//! - On shared hosts where an external active `ufw` owns host policy (such as Beast), the table runs in coexistence
//!   mode (`policy accept`) so only explicit operator rules drop.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use orbit_firewall::kernel::NodeNetfilter;
use orbit_firewall::policy::{HostPolicy, PolicyMode, Protocol, ServicePort};
use orbit_firewall::rules::{self, Verdict};
use orbit_firewall::store::{self, Firewall};
use orbit_proto::firewall::{IdentityInput, Mutation, Report, RuleInput, TransportPorts};
use serde::Deserialize as _;
use serde_json::Value;

use super::{Context, role, roles};

// Includes mode detection and reading the last transport settings in the same critical section as the action.
static LOCK: Mutex<()> = Mutex::new(());

/// The `inet` table the agent owns for this name prefix.
pub fn table(prefix: &str) -> String {
    format!("{}_firewall", prefix.replace('-', "_"))
}

/// Parses `Port <n>` directives from an `sshd_config` file.
pub fn parse_sshd_ports(config: &str) -> Vec<u16> {
    let mut ports = Vec::new();
    for raw in config.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else {
            continue;
        };
        if !key.eq_ignore_ascii_case("port") {
            continue;
        }
        if let Some(port) = parts
            .next()
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|&p| p > 0)
        {
            ports.push(port);
        }
    }
    ports
}

/// Reads SSH ports from `etc_ssh/sshd_config` and `etc_ssh/sshd_config.d/*.conf`, always including port 22.
fn ssh_ports_from_disk(etc_ssh: &Path) -> Vec<u16> {
    let mut ports = BTreeSet::from([22u16]);
    if let Ok(raw) = std::env::var("ORBIT_SSH_PORT")
        && let Ok(port) = raw.parse::<u16>()
        && port > 0
    {
        ports.insert(port);
    }
    if let Ok(text) = fs::read_to_string(etc_ssh.join("sshd_config")) {
        ports.extend(parse_sshd_ports(&text));
    }
    if let Ok(entries) = fs::read_dir(etc_ssh.join("sshd_config.d")) {
        let mut paths: Vec<_> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("conf"))
            .collect();
        paths.sort();
        for path in paths {
            if let Ok(text) = fs::read_to_string(path) {
                ports.extend(parse_sshd_ports(&text));
            }
        }
    }
    ports.into_iter().collect()
}

/// Computes the node's [`HostPolicy`] from its effective role settings, installed role marks, and detected mode.
pub fn host_policy_for(
    settings: &roles::Settings,
    mode: PolicyMode,
    ssh_ports: Vec<u16>,
    ports: TransportPorts,
) -> HostPolicy {
    if mode == PolicyMode::Coexist {
        return HostPolicy::coexist();
    }
    let effective = settings.effective();
    let mut ssh: BTreeSet<u16> = ssh_ports.into_iter().filter(|&p| p > 0).collect();
    if ssh.is_empty() {
        ssh.insert(22);
    }
    let wireguard_interface = orbit_firewall::policy::valid_interface(&effective.prefix)
        .then(|| effective.prefix.clone());
    let incus_bridge = Some(roles::instances::bridge(&effective));
    let bridge_input_ports = vec![
        roles::egress::PORT,
        effective.mailpit_smtp_port,
        roles::access::INSTANCE_REVERB_PORT,
    ];
    let mut role_ports = Vec::new();
    for installed in role::installed_roles(&effective.role_marks()) {
        match installed.as_str() {
            "gateway" => {
                for (label, port) in [("nats", ports.nats), ("nats-agent", Some(ports.agent_nats))]
                {
                    if let Some(port) = port {
                        role_ports.push(ServicePort {
                            label: label.into(),
                            protocol: Protocol::Tcp,
                            port: port.get(),
                        });
                    }
                }
            }
            "ingress" | "app-dev" | "app-prod" | "websocket" => {
                role_ports.push(ServicePort {
                    label: "http".into(),
                    protocol: Protocol::Tcp,
                    port: effective.http_port,
                });
                role_ports.push(ServicePort {
                    label: "https".into(),
                    protocol: Protocol::Tcp,
                    port: effective.https_port,
                });
                role_ports.push(ServicePort {
                    label: "https-quic".into(),
                    protocol: Protocol::Udp,
                    port: effective.https_port,
                });
            }
            // `database` ports are never opened to WAN; they are reached via Incus bridge -> Docker
            // (guarded by Incus NIC ACLs), WireGuard -> Docker DNAT, host-local, or explicit operator allow rules.
            _ => {}
        }
    }
    HostPolicy {
        mode: PolicyMode::Enforce,
        ssh_ports: ssh.into_iter().collect(),
        wireguard_interface,
        wireguard_ports: ports.wireguard.into_iter().map(NonZeroU16::get).collect(),
        incus_bridge,
        bridge_input_ports,
        role_ports,
    }
}

fn detected_mode(status: io::Result<bool>) -> Result<PolicyMode, String> {
    match status {
        Ok(true) => Ok(PolicyMode::Coexist),
        Ok(false) => Ok(PolicyMode::Enforce),
        Err(err) => Err(format!("firewall.mode_unknown: {err}")),
    }
}

/// Before the first firewall order, use the node's installed transport configuration.
fn initial_ports(settings: &roles::Settings, wg_config: &Path) -> Result<TransportPorts, String> {
    let ports = settings.firewall_ports;
    if ports.wireguard.is_some() {
        return Ok(ports);
    }
    let wireguard = match fs::read_to_string(wg_config) {
        Ok(config) => {
            let config = zeroize::Zeroizing::new(config);
            let listen = config
                .lines()
                .map(|line| line.split('#').next().unwrap_or("").trim())
                .skip_while(|line| *line != "[Interface]")
                .skip(1)
                .take_while(|line| !line.starts_with('['))
                .filter_map(|line| line.split_once('='))
                .filter(|(key, _)| key.trim() == "ListenPort")
                .map(|(_, value)| value.trim().parse::<NonZeroU16>());
            listen
                .last()
                .transpose()
                .map_err(|_| "firewall.input_invalid: invalid WireGuard ListenPort")?
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(format!(
                "firewall.store_failed: cannot read WireGuard listen port: {err}"
            ));
        }
    };
    Ok(TransportPorts { wireguard, ..ports })
}

fn with_firewall<T>(
    roles: &roles::Settings,
    ports: Option<TransportPorts>,
    run: impl FnOnce(Firewall<NodeNetfilter>) -> Result<T, orbit_firewall::Failure>,
) -> Result<T, String> {
    let _guard = LOCK.lock().expect("firewall lock is poisoned");
    let mode = detected_mode(orbit_firewall::ufw_shim::is_active())?;
    let dir = PathBuf::from(&roles.state).join("firewall");
    let policy = if mode == PolicyMode::Coexist {
        HostPolicy::coexist()
    } else {
        let effective_ports = match ports {
            Some(ports) => ports,
            None => match store::stored_ports(&dir).map_err(|err| err.to_string())? {
                Some(ports) => ports,
                None => initial_ports(roles, &super::vpn::Host::system(&roles.prefix).config())?,
            },
        };
        host_policy_for(
            roles,
            mode,
            ssh_ports_from_disk(Path::new("/etc/ssh")),
            effective_ports,
        )
    };
    run(Firewall {
        netfilter: NodeNetfilter,
        table: table(&roles.prefix),
        dir,
        policy,
        ports,
    })
    .map_err(|err| err.to_string())
}

fn ensure(ctx: &Context, action: Verdict, params: &Value) -> Result<Value, String> {
    let input = Mutation::<RuleInput>::deserialize(params).map_err(|_| "firewall.input_invalid")?;
    let rule = rules::rule_input(action, input.rule)?;
    with_firewall(&ctx.roles, Some(input.ports), |fw| fw.ensure(rule))
}

/// `firewall.allow`.
pub fn allow(ctx: &Context, params: &Value) -> Result<Value, String> {
    ensure(ctx, Verdict::Allow, params)
}

/// `firewall.deny`.
pub fn deny(ctx: &Context, params: &Value) -> Result<Value, String> {
    ensure(ctx, Verdict::Deny, params)
}

/// `firewall.remove`.
pub fn remove(ctx: &Context, params: &Value) -> Result<Value, String> {
    let input =
        Mutation::<IdentityInput>::deserialize(params).map_err(|_| "firewall.input_invalid")?;
    let identity = rules::identity_input(input.rule)?;
    with_firewall(&ctx.roles, Some(input.ports), |fw| fw.remove(identity))
}

/// `firewall.list`.
pub fn list(ctx: &Context) -> Result<Report, String> {
    with_firewall(&ctx.roles, None, |fw| fw.list())
}

/// Loads the node's table and saved operator rules before connecting to NATS.
pub fn restore(roles: &roles::Settings) {
    match with_firewall(roles, None, |fw| fw.restore()) {
        Ok(None) => {}
        Ok(Some(changed)) => tracing::info!(changed, "firewall rules restored"),
        Err(err) => tracing::error!(%err, "firewall restore failed"),
    }
}

/// Re-converges pure-node host policy after a role or settings change.
pub fn sync(roles: &roles::Settings) -> Result<(), String> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        tracing::debug!("skipping firewall sync without root privileges");
        return Ok(());
    }
    with_firewall(roles, None, |fw| {
        if fw.policy.mode == PolicyMode::Coexist {
            return Ok(());
        }
        fw.sync().map(drop)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_ports() -> TransportPorts {
        TransportPorts {
            nats: NonZeroU16::new(4252),
            agent_nats: NonZeroU16::new(4253).unwrap(),
            wireguard: NonZeroU16::new(51821),
        }
    }

    #[test]
    fn ufw_status_error_has_no_policy_mode() {
        assert_eq!(detected_mode(Ok(false)).unwrap(), PolicyMode::Enforce);
        assert_eq!(detected_mode(Ok(true)).unwrap(), PolicyMode::Coexist);
        assert_eq!(
            detected_mode(Err(io::Error::other("ufw exited with exit status: 4"))).unwrap_err(),
            "firewall.mode_unknown: ufw exited with exit status: 4"
        );
    }

    #[test]
    fn first_boot_uses_local_nats_and_wireguard_configuration() {
        let mut settings = roles::tests::settings("orbit");
        settings.firewall_ports.agent_nats = NonZeroU16::new(4253).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("orbit.conf");
        assert_eq!(initial_ports(&settings, &config).unwrap().wireguard, None);
        fs::write(
            &config,
            "[Interface]\nListenPort = 51821 # configured\n[Peer]\n",
        )
        .unwrap();
        let ports = initial_ports(&settings, &config).unwrap();
        assert_eq!(ports.agent_nats.get(), 4253);
        assert_eq!(ports.wireguard.unwrap().get(), 51821);
    }

    #[test]
    fn the_table_follows_the_name_prefix() {
        assert_eq!(table("orbit"), "orbit_firewall");
        assert_eq!(table("orbit-omega"), "orbit_omega_firewall");
        assert!(orbit_firewall::policy::table_name(&table(&"a-".repeat(13))));
    }

    #[test]
    fn parse_sshd_ports_reads_directives_and_ignores_comments() {
        let cfg = "\
# Port 9999
Port 2222
  port   2200 # custom
PermitRootLogin no
Port 0
Port invalid
";
        assert_eq!(parse_sshd_ports(cfg), vec![2222, 2200]);
    }

    #[test]
    fn ingress_opens_its_configured_caddy_ports() {
        let dir = tempfile::tempdir().unwrap();
        let mut settings = roles::tests::settings("orbit");
        settings.state = dir.path().to_string_lossy().into_owned();
        fs::create_dir_all(settings.role_marks()).unwrap();
        fs::write(format!("{}/ingress", settings.role_marks()), "digest").unwrap();
        let settings = settings.with_role_settings(&orbit_proto::RoleSettings {
            caddy_http_port: Some(8081),
            caddy_https_port: Some(8444),
            ..Default::default()
        });

        let policy = host_policy_for(&settings, PolicyMode::Enforce, vec![22], test_ports());
        let ports: Vec<_> = policy
            .role_ports
            .iter()
            .map(|p| (p.protocol, p.port))
            .collect();
        assert_eq!(
            ports,
            [
                (Protocol::Tcp, 8081),
                (Protocol::Tcp, 8444),
                (Protocol::Udp, 8444)
            ]
        );
    }

    #[test]
    fn host_policy_maps_installed_roles_without_exposing_database_ports_to_wan() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = roles::tests::settings("orbit");
        s.state = dir.path().to_string_lossy().into_owned();
        s.http_port = 80;
        s.https_port = 443;
        s.mailpit_smtp_port = 1125;
        let marks = s.role_marks();
        fs::create_dir_all(&marks).unwrap();
        for r in ["gateway", "app-dev", "database", "vpn"] {
            fs::write(format!("{marks}/{r}"), "digest").unwrap();
        }

        let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22, 2222], test_ports());
        assert_eq!(policy.mode, PolicyMode::Enforce);
        assert_eq!(policy.ssh_ports, vec![22, 2222]);
        assert_eq!(policy.wireguard_interface.as_deref(), Some("orbit"));
        assert_eq!(policy.wireguard_ports, vec![51821]);
        assert_eq!(policy.incus_bridge.as_deref(), Some("orbitinst0"));
        assert_eq!(policy.bridge_input_ports, vec![3128, 1125, 8443]);
        assert_eq!(
            policy.role_ports,
            vec![
                ServicePort {
                    label: "http".into(),
                    protocol: Protocol::Tcp,
                    port: 80,
                },
                ServicePort {
                    label: "https".into(),
                    protocol: Protocol::Tcp,
                    port: 443,
                },
                ServicePort {
                    label: "https-quic".into(),
                    protocol: Protocol::Udp,
                    port: 443,
                },
                ServicePort {
                    label: "nats".into(),
                    protocol: Protocol::Tcp,
                    port: 4252,
                },
                ServicePort {
                    label: "nats-agent".into(),
                    protocol: Protocol::Tcp,
                    port: 4253,
                },
            ]
        );
        assert!(
            !policy
                .role_ports
                .iter()
                .any(|p| p.port == 5432 || p.port == 3306 || p.port == 6379),
            "database ports must never be exposed via public role ports"
        );
        assert!(
            !policy.role_ports.iter().any(|p| p.port == 53),
            "private DNS must stay on WireGuard interface, never WAN"
        );

        let coexist = host_policy_for(&s, PolicyMode::Coexist, vec![22], test_ports());
        assert_eq!(coexist, HostPolicy::coexist());
    }
}
