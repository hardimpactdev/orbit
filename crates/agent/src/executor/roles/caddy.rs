//! Caddy, the web server in front of Instances and the websocket server.
//!
//! Orbit installs Caddy's pinned Debian package and runs its `caddy.service`. Here the agent
//! takes the binary out of that same package and runs it as `<prefix>-caddy.service`, with an
//! admin socket instead of port 2019, so it never touches a node's own Caddy.

use super::{Owned, Settings, Step, fetch, pins, render, script};

const CADDYFILE: &str = include_str!("../../../../../node/caddy/Caddyfile");
const UNIT: &str = include_str!("../../../../../node/systemd/caddy.service");
const BINARY: &str = include_str!("../../../../../node/scripts/caddy-binary.sh");

pub fn user(s: &Settings) -> String {
    format!("{}-caddy", s.prefix)
}

pub fn unit(s: &Settings) -> String {
    format!("{}-caddy.service", s.prefix)
}

/// The folder of the Instances' asleep markers and access logs: Caddy's wake handler checks a marker, writes each
/// Instance's access log here, and the agent dates an Instance's last visit by that log.
pub fn hibernation(s: &Settings) -> String {
    format!("{}/caddy/hibernation", s.lib())
}

/// Caddy's admin socket.
pub fn admin_socket(s: &Settings) -> String {
    format!("/run/{}-caddy/admin.sock", s.prefix)
}

pub fn binary(s: &Settings) -> String {
    format!("{}/caddy/{}/caddy", s.opt(), pins::CADDY_VERSION)
}

fn deb(s: &Settings) -> String {
    format!(
        "{}/caddy/caddy_{}_linux_amd64.deb",
        s.cache(),
        pins::CADDY_VERSION
    )
}

/// The base Caddyfile: global options and the import of the sites folder.
pub fn caddyfile(s: &Settings) -> String {
    render(
        CADDYFILE,
        &[
            ("prefix", &s.prefix),
            ("http_port", &s.http_port.to_string()),
            ("https_port", &s.https_port.to_string()),
        ],
    )
}

pub fn install(s: &Settings) -> Vec<Step> {
    let user = user(s);
    let conf = format!("{}/caddy", s.etc());
    let caddyfile_path = format!("{conf}/Caddyfile");
    let unit_path = format!("/etc/systemd/system/{}", unit(s));
    let bin = binary(s);
    vec![
        Step::Packages(vec!["ca-certificates".into(), "curl".into()]),
        fetch(&pins::CADDY_DEB, deb(s)),
        script("caddy-binary", BINARY, vec![deb(s), bin.clone()]),
        Step::User {
            name: user.clone(),
            home: format!("{}/caddy", s.lib()),
        },
        Step::Dir(Owned::root(s.etc(), 0o755)),
        Step::Dir(Owned::root(conf.clone(), 0o755)),
        Step::Dir(Owned::root(format!("{conf}/sites"), 0o755)),
        Step::Dir(Owned::root(s.lib(), 0o755)),
        Step::Dir(Owned::new(
            format!("{}/caddy", s.lib()),
            &user,
            &user,
            0o750,
        )),
        Step::Dir(Owned::new(hibernation(s), &user, &user, 0o750)),
        Step::File {
            owned: Owned::new(caddyfile_path.clone(), "root", &user, 0o640),
            content: caddyfile(s),
            check: Some(vec![
                bin.clone(),
                "validate".into(),
                "--config".into(),
                "{}".into(),
                "--adapter".into(),
                "caddyfile".into(),
            ]),
        },
        Step::File {
            owned: Owned::root(unit_path, 0o644),
            content: render(UNIT, &[("prefix", &s.prefix), ("caddy", &bin)]),
            check: None,
        },
        Step::Service {
            unit: unit(s),
            restart_when: vec![caddyfile_path],
            reload: true,
        },
    ]
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::Remove {
            path: format!("{}/caddy", s.etc()),
        },
        Step::Remove {
            path: format!("{}/caddy", s.opt()),
        },
        Step::Remove {
            path: format!("{}/caddy", s.lib()),
        },
        Step::Remove {
            path: format!("{}/caddy", s.cache()),
        },
        Step::RemoveUser { name: user(s) },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn caddyfile_uses_prefix_and_ports() {
        let mut s = settings("orbit-omega");
        s.http_port = 8081;
        s.https_port = 8444;
        let file = caddyfile(&s);
        assert!(file.contains("admin unix//run/orbit-omega-caddy/admin.sock"));
        assert!(file.contains("http_port 8081"));
        assert!(file.contains("https_port 8444"));
        assert!(file.contains("import /etc/orbit-omega/caddy/sites/*.caddy"));
    }

    #[test]
    fn install_runs_the_pinned_binary_under_its_own_unit() {
        let s = settings("orbit");
        let steps = install(&s);
        let unit = steps
            .iter()
            .find_map(|st| match st {
                Step::File { owned, content, .. }
                    if owned.path == "/etc/systemd/system/orbit-caddy.service" =>
                {
                    Some(content.clone())
                }
                _ => None,
            })
            .expect("unit file");
        assert!(unit.contains("User=orbit-caddy"));
        assert!(unit.contains("ExecStart=/opt/orbit/caddy/2.11.7/caddy run"));
        assert!(steps.contains(&Step::Service {
            unit: "orbit-caddy.service".into(),
            restart_when: vec!["/etc/orbit/caddy/Caddyfile".into()],
            reload: true,
        }));
        // Caddy writes the Instances' access logs beside the asleep markers.
        assert!(steps.contains(&Step::Dir(Owned::new(
            "/var/lib/orbit/caddy/hibernation",
            "orbit-caddy",
            "orbit-caddy",
            0o750
        ))));
    }
}
