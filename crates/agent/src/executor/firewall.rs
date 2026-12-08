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
use std::path::Path;

use orbit_firewall::kernel::NodeNetfilter;
use orbit_firewall::policy::{HostPolicy, PolicyMode, Protocol, ServicePort};
use orbit_firewall::rules::Verdict;
use orbit_firewall::store::Firewall;
use serde_json::Value;

use super::{Context, role, roles};

/// The NATS client port on a `gateway` node.
pub const NATS_PORT: u16 = 4222;
/// The WireGuard UDP listen port.
pub const WIREGUARD_PORT: u16 = 51820;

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
            "gateway" => role_ports.push(ServicePort {
                label: "nats".into(),
                protocol: Protocol::Tcp,
                port: NATS_PORT,
            }),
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
            // `vpn` WireGuard UDP 51820 is in the lockout floor and private DNS :53 is reachable on the WG interface.
            _ => {}
        }
    }
    HostPolicy {
        mode: PolicyMode::Enforce,
        ssh_ports: ssh.into_iter().collect(),
        wireguard_interface,
        wireguard_ports: vec![WIREGUARD_PORT],
        incus_bridge,
        bridge_input_ports,
        role_ports,
    }
}

fn detected_mode(status: std::io::Result<bool>) -> Result<PolicyMode, String> {
    match status {
        Ok(true) => Ok(PolicyMode::Coexist),
        Ok(false) => Ok(PolicyMode::Enforce),
        Err(err) => Err(format!("firewall.mode_unknown: {err}")),
    }
}

fn firewall_for(roles: &roles::Settings) -> Result<Firewall<NodeNetfilter>, String> {
    let mode = detected_mode(orbit_firewall::ufw_shim::is_active())?;
    let policy = host_policy_for(roles, mode, ssh_ports_from_disk(Path::new("/etc/ssh")));
    Ok(Firewall {
        netfilter: NodeNetfilter,
        table: table(&roles.prefix),
        dir: format!("{}/firewall", roles.state).into(),
        policy,
    })
}

fn firewall(ctx: &Context) -> Result<Firewall<NodeNetfilter>, String> {
    firewall_for(&ctx.roles)
}

/// `firewall.allow`.
pub fn allow(ctx: &Context, params: &Value) -> Result<Value, String> {
    firewall(ctx)?
        .ensure(Verdict::Allow, params)
        .map_err(|e| e.to_string())
}

/// `firewall.deny`.
pub fn deny(ctx: &Context, params: &Value) -> Result<Value, String> {
    firewall(ctx)?
        .ensure(Verdict::Deny, params)
        .map_err(|e| e.to_string())
}

/// `firewall.remove`.
pub fn remove(ctx: &Context, params: &Value) -> Result<Value, String> {
    firewall(ctx)?.remove(params).map_err(|e| e.to_string())
}

/// `firewall.list`.
pub fn list(ctx: &Context, _params: &Value) -> Result<Value, String> {
    firewall(ctx)?.list().map_err(|e| e.to_string())
}

/// At agent start, BEFORE connecting to NATS: loads the node's firewall table and any saved operator rules into the
/// kernel, since nftables forgets its tables at reboot.
pub fn restore(roles: &roles::Settings) {
    match firewall_for(roles).and_then(|fw| fw.restore().map_err(|err| err.to_string())) {
        Ok(None) => {}
        Ok(Some(changed)) => tracing::info!(changed, "firewall rules restored"),
        Err(err) => tracing::error!(%err, "firewall restore failed"),
    }
}

/// Re-converges the node's firewall table after role or role-settings changes on pure Orbit nodes.
/// Skips silently on coexistence hosts (external UFW) or when invoked unprivileged (unit tests).
pub fn sync(roles: &roles::Settings) -> Result<(), String> {
    // SAFETY: geteuid has no preconditions and cannot fail.
    if unsafe { libc::geteuid() } != 0 {
        tracing::debug!("skipping firewall sync without root privileges");
        return Ok(());
    }
    let fw = firewall_for(roles)?;
    if fw.policy.mode == PolicyMode::Coexist {
        return Ok(());
    }
    fw.sync().map(drop).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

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

        let policy = host_policy_for(&settings, PolicyMode::Enforce, vec![22]);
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

        let policy = host_policy_for(&s, PolicyMode::Enforce, vec![22, 2222]);
        assert_eq!(policy.mode, PolicyMode::Enforce);
        assert_eq!(policy.ssh_ports, vec![22, 2222]);
        assert_eq!(policy.wireguard_interface.as_deref(), Some("orbit"));
        assert_eq!(policy.wireguard_ports, vec![51820]);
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
                    port: 4222,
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

        let coexist = host_policy_for(&s, PolicyMode::Coexist, vec![22]);
        assert_eq!(coexist, HostPolicy::coexist());
    }
}
