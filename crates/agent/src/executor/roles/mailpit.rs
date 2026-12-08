//! Mailpit, the development mail catcher of an app-dev node: every development Instance's mail ends up here.
//!
//! Orbit ran one Mailpit per node as a node Docker Process named `mailpit` (`instances.mailpit`, default
//! `mailpit:1025`), published on the Instance bridge's own address, and each container's loopback mail proxies
//! (`orbit-mail-1025`, `orbit-mail-2525`) forward to it (`DevelopmentMail.php`). Here the app-dev role installs it
//! itself, as the release Tool `mailpit` from its pinned upstream tarball, and runs it as `<prefix>-mailpit.service`:
//!
//! - SMTP on the bridge's own address at `ORBIT_MAILPIT_SMTP_PORT` (default 1025), which only the node's containers
//!   reach. The bridge's address is chosen when the container host converges, so [`bind`] reads it then and writes it
//!   into `/etc/<prefix>/mailpit.env`, with a ufw rule `<bridge>-mail` on a node whose ufw is active.
//! - The web UI and API on the node's loopback at `ORBIT_MAILPIT_UI_PORT` (default 8025). The Gateway records a Route
//!   for it; `route.caddy_converge` serves that Route like any other, with upstream `127.0.0.1:<ui port>`.
//!
//! On a node shared with the running Orbit, which has its own Mailpit on 1025, the two ports are set to free ones.

use super::{Owned, Settings, Step, instances, pins, render};

const UNIT: &str = include_str!("../../../../../node/systemd/mailpit.service");

/// The release Tool's package name: `/opt/<prefix>/tools/mailpit`, linked at `/opt/<prefix>/tools/bin/mailpit`.
pub const PACKAGE: &str = "mailpit";

pub fn user(s: &Settings) -> String {
    format!("{}-mailpit", s.prefix)
}

pub fn unit(s: &Settings) -> String {
    format!("{}-mailpit.service", s.prefix)
}

/// The settings file the unit reads: both addresses and the database.
pub fn environment_file(s: &Settings) -> String {
    format!("{}/mailpit.env", s.etc())
}

/// Mailpit's data folder, which holds its database.
pub fn data(s: &Settings) -> String {
    format!("{}/mailpit", s.lib())
}

/// The release Tool's link, which the unit runs.
pub fn binary(s: &Settings) -> String {
    format!("{}/tools/bin/{PACKAGE}", s.opt())
}

/// What [`Step::MailpitBind`] needs: the bridge whose address SMTP listens on, and the settings file it writes.
#[derive(Debug, Clone, PartialEq)]
pub struct Bind {
    pub bridge: String,
    pub smtp_port: u16,
    pub ui_port: u16,
    pub database: String,
    pub file: Owned,
}

/// The settings file for SMTP on `gateway`, the bridge's own address. Any SMTP login is accepted, so a Project whose
/// `.env` keeps placeholder credentials still delivers here.
pub fn environment(bind: &Bind, gateway: &str) -> String {
    format!(
        "# Managed by Orbit. role.add rewrites this file from the Instance bridge {bridge}.\n\
         MP_SMTP_BIND_ADDR={gateway}:{smtp}\n\
         MP_UI_BIND_ADDR=127.0.0.1:{ui}\n\
         MP_DATABASE={database}/mailpit.db\n\
         MP_SMTP_AUTH_ACCEPT_ANY=true\n\
         MP_SMTP_AUTH_ALLOW_INSECURE=true\n\
         MP_DISABLE_VERSION_CHECK=true\n",
        bridge = bind.bridge,
        smtp = bind.smtp_port,
        ui = bind.ui_port,
        database = bind.database,
    )
}

/// The ufw rule that lets the node's containers reach SMTP on the bridge's address (comment `<bridge>-mail`, which
/// `mailpit::uninstall` and the container host's removal remove).
pub fn ufw_rule(bind: &Bind, gateway: &str) -> (&'static str, Vec<String>) {
    instances::bridge_tcp_rule(&bind.bridge, gateway, "mail", bind.smtp_port)
}

pub fn install(s: &Settings) -> Vec<Step> {
    let effective = s.effective();
    let s = &effective;
    let user = user(s);
    let unit_path = format!("/etc/systemd/system/{}", unit(s));
    let file = environment_file(s);
    let binary = binary(s);
    vec![
        Step::User {
            name: user.clone(),
            home: data(s),
        },
        Step::Dir(Owned::root(s.etc(), 0o755)),
        Step::Dir(Owned::root(s.lib(), 0o755)),
        Step::Dir(Owned::new(data(s), &user, &user, 0o750)),
        Step::Release {
            prefix: s.prefix.clone(),
            package: PACKAGE.into(),
            version: pins::MAILPIT_VERSION.into(),
            artifact: pins::MAILPIT_TARBALL,
            source: "mailpit".into(),
        },
        Step::MailpitBind(Bind {
            bridge: instances::bridge(s),
            smtp_port: s.mailpit_smtp_port,
            ui_port: s.mailpit_ui_port,
            database: data(s),
            file: Owned::new(file.clone(), "root", &user, 0o640),
        }),
        Step::File {
            owned: Owned::root(unit_path, 0o644),
            content: render(UNIT, &[("prefix", &s.prefix), ("mailpit", &binary)]),
            check: None,
        },
        Step::Service {
            unit: unit(s),
            restart_when: vec![file, binary],
            reload_when: vec![],
        },
    ]
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::BridgeFirewall(instances::BridgeFirewall {
            bridge: instances::bridge(s),
            tag: "mail",
            state: instances::BridgeFirewallState::Absent,
        }),
        Step::Remove {
            path: environment_file(s),
        },
        Step::Remove { path: binary(s) },
        Step::Remove {
            path: format!("{}/tools/{PACKAGE}", s.opt()),
        },
        Step::Remove { path: data(s) },
        Step::RemoveUser { name: user(s) },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn mailpit_runs_the_release_tool_with_the_bridge_and_loopback_addresses() {
        let mut s = settings("orbit-omega");
        s.mailpit_smtp_port = 1125;
        s.mailpit_ui_port = 8125;
        let steps = install(&s);
        let bind = steps
            .iter()
            .find_map(|st| match st {
                Step::MailpitBind(b) => Some(b.clone()),
                _ => None,
            })
            .expect("a bind step");
        assert_eq!(bind.bridge, "orbitomegainst0");
        assert_eq!(bind.file.path, "/etc/orbit-omega/mailpit.env");
        let env = environment(&bind, "10.253.4.1");
        assert!(env.contains("MP_SMTP_BIND_ADDR=10.253.4.1:1125\n"));
        assert!(env.contains("MP_UI_BIND_ADDR=127.0.0.1:8125\n"));
        assert!(env.contains("MP_DATABASE=/var/lib/orbit-omega/mailpit/mailpit.db\n"));
        assert!(steps.contains(&Step::Release {
            prefix: "orbit-omega".into(),
            package: "mailpit".into(),
            version: pins::MAILPIT_VERSION.into(),
            artifact: pins::MAILPIT_TARBALL,
            source: "mailpit".into(),
        }));
        let unit = steps
            .iter()
            .find_map(|st| match st {
                Step::File { owned, content, .. } if owned.path.ends_with("mailpit.service") => {
                    Some(content.clone())
                }
                _ => None,
            })
            .expect("a unit");
        assert!(unit.contains("ExecStart=/opt/orbit-omega/tools/bin/mailpit\n"));
        assert!(unit.contains("User=orbit-omega-mailpit\n"));
        assert!(unit.contains("EnvironmentFile=/etc/orbit-omega/mailpit.env\n"));
        // SMTP binds the bridge's address: the unit pulls the socket-activated Incus into the boot and starts after
        // it, and restarts should the address still come late.
        assert!(
            unit.contains("\nWants=network-online.target incus.service\n"),
            "{unit}"
        );
        assert!(
            unit.contains("\nAfter=network-online.target incus.service\n"),
            "{unit}"
        );
        assert!(unit.contains("\nStartLimitIntervalSec=0\n"), "{unit}");
        assert!(unit.contains("\nRestart=always\n"), "{unit}");
        // The service restarts when its settings or its binary change.
        assert!(steps.contains(&Step::Service {
            unit: "orbit-omega-mailpit.service".into(),
            restart_when: vec![
                "/etc/orbit-omega/mailpit.env".into(),
                "/opt/orbit-omega/tools/bin/mailpit".into()
            ],
            reload_when: vec![],
        }));
    }

    #[test]
    fn the_mail_rule_admits_only_smtp_on_the_bridge_address() {
        let s = settings("orbit");
        let Some(Step::MailpitBind(bind)) = install(&s)
            .into_iter()
            .find(|st| matches!(st, Step::MailpitBind(_)))
        else {
            panic!("no bind step");
        };
        assert_eq!(
            ufw_rule(&bind, "10.253.0.1"),
            (
                "mail",
                "allow in on orbitinst0 to 10.253.0.1 port 1025 proto tcp"
                    .split(' ')
                    .map(str::to_owned)
                    .collect()
            )
        );
        assert!(
            uninstall(&s).contains(&Step::BridgeFirewall(instances::BridgeFirewall {
                bridge: "orbitinst0".into(),
                tag: "mail",
                state: instances::BridgeFirewallState::Absent,
            }))
        );
    }
}
