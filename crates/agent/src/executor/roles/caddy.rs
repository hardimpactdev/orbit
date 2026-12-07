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

/// The Caddy that serves this node's sites: `<prefix>-caddy`, or the node's own Caddy once Orbit adopted it
/// (`caddy.adopt`). Both import the same sites folder, `<etc>/caddy/sites`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Server {
    pub unit: String,
    pub caddyfile: String,
    /// The user Caddy runs as; `caddy validate` runs as it too.
    pub user: String,
    /// The group that reads the site files and certificates.
    pub group: String,
    pub binary: String,
    /// The Caddy user's home: Caddy's default storage lives under it.
    pub home: String,
    pub adopted: bool,
}

impl Server {
    /// A systemd drop-in named `name` for this Caddy's unit. A role adds its settings to whichever Caddy serves the
    /// node through one, so the adopted unit and `<prefix>-caddy` get them the same way.
    pub fn dropin(&self, name: &str) -> String {
        format!("{}/{name}.conf", self.dropin_dir())
    }

    /// Caddy's storage folder: `<lib>/caddy` for `<prefix>-caddy` (its Caddyfile names it), and for an adopted Caddy the
    /// folder its Caddyfile's global options name, else Caddy's default under its user's home.
    pub fn storage(&self) -> Result<String, String> {
        if !self.adopted {
            return Ok(self.home.clone());
        }
        let text = std::fs::read_to_string(&self.caddyfile)
            .map_err(|e| format!("read {}: {e}", self.caddyfile))?;
        let parsed = crate::executor::adopt::caddyfile::parse(&text)
            .map_err(|e| format!("{}: {e}", self.caddyfile))?;
        Ok(crate::executor::adopt::storage(
            &parsed.preamble,
            &self.home,
        ))
    }

    /// The root certificate of Caddy's local authority, which signs its `tls internal` sites.
    pub fn authority_root(&self) -> Result<String, String> {
        Ok(format!(
            "{}/pki/authorities/local/root.crt",
            self.storage()?
        ))
    }

    /// The unit's drop-in folder. Other drop-ins may live in it, so a role never removes it.
    pub fn dropin_dir(&self) -> String {
        format!("/etc/systemd/system/{}.d", self.unit)
    }

    /// The environment `caddy validate` and `caddy adapt` run with, so they see the Caddy user's own folders.
    pub fn env(&self) -> Vec<(&'static str, String)> {
        if self.adopted {
            vec![("HOME", self.home.clone())]
        } else {
            vec![
                ("XDG_CONFIG_HOME", self.home.clone()),
                ("XDG_DATA_HOME", self.home.clone()),
            ]
        }
    }
}

/// The adoption record: which of the node's own Caddy Orbit took over (`caddy.adopt` writes it).
pub fn adopted_record(s: &Settings) -> String {
    format!("{}/adopted-caddy/adopted.json", s.lib())
}

/// The Caddy that serves the node's sites now.
pub fn server(s: &Settings) -> Server {
    std::fs::read(adopted_record(s))
        .ok()
        .and_then(|b| serde_json::from_slice::<Server>(&b).ok())
        .filter(|a| a.adopted)
        .unwrap_or_else(|| Server {
            unit: unit(s),
            caddyfile: format!("{}/caddy/Caddyfile", s.etc()),
            user: user(s),
            group: user(s),
            binary: binary(s),
            home: format!("{}/caddy", s.lib()),
            adopted: false,
        })
}

/// Whether the node serves its sites with an adopted Caddy. Its Caddy role then installs nothing that would run a
/// second Caddy beside it.
pub fn adopted(s: &Settings) -> bool {
    server(s).adopted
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
    install_for(s, &server(s))
}

/// The install steps for the Caddy `server` that serves the node's sites.
pub fn install_for(s: &Settings, server: &Server) -> Vec<Step> {
    if server.adopted {
        return adopted_install(s, server);
    }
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
        // A new pin or unit runs a new binary, which only a restart starts; a new Caddyfile reloads.
        Step::Service {
            unit: unit(s),
            restart_when: vec![bin],
            reload_when: vec![caddyfile_path],
        },
    ]
}

/// On a node whose own Caddy Orbit adopted: only the folders Orbit's sites and certificates live in. The adopted Caddy
/// keeps its own binary, unit and Caddyfile; `caddy.adopt` made that Caddyfile import the sites folder.
fn adopted_install(s: &Settings, server: &Server) -> Vec<Step> {
    let conf = format!("{}/caddy", s.etc());
    vec![
        Step::Dir(Owned::root(s.etc(), 0o755)),
        Step::Dir(Owned::root(conf.clone(), 0o755)),
        Step::Dir(Owned::root(format!("{conf}/sites"), 0o755)),
        Step::Dir(Owned::root(s.lib(), 0o755)),
        Step::Dir(Owned::new(
            format!("{}/caddy", s.lib()),
            &server.user,
            &server.group,
            0o750,
        )),
        Step::Dir(Owned::new(
            hibernation(s),
            &server.user,
            &server.group,
            0o750,
        )),
    ]
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    // An adopted Caddy serves the node's own sites too; only `caddy.adopt_restore` ends the adoption.
    if adopted(s) {
        return Vec::new();
    }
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
    fn the_local_authority_lives_in_the_serving_caddys_storage() {
        let s = settings("orbit");
        assert_eq!(
            server(&s).authority_root().unwrap(),
            "/var/lib/orbit/caddy/pki/authorities/local/root.crt"
        );
        let dir = tempfile::tempdir().unwrap();
        let caddyfile = dir.path().join("Caddyfile");
        let adopted = |preamble: &str| {
            std::fs::write(
                &caddyfile,
                format!("{preamble}import /etc/orbit/caddy/sites/*.caddy\n"),
            )
            .unwrap();
            Server {
                unit: "caddy.service".into(),
                caddyfile: caddyfile.to_string_lossy().into_owned(),
                user: "caddy".into(),
                group: "caddy".into(),
                binary: "/usr/bin/caddy".into(),
                home: "/var/lib/caddy".into(),
                adopted: true,
            }
            .authority_root()
            .unwrap()
        };
        // Caddy's default storage under its user's home, or the folder the global options name.
        assert_eq!(
            adopted(""),
            "/var/lib/caddy/.local/share/caddy/pki/authorities/local/root.crt"
        );
        assert_eq!(
            adopted("{\n\tstorage file_system /srv/caddy\n}\n\n"),
            "/srv/caddy/pki/authorities/local/root.crt"
        );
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
        // The binary (and the unit file, always) restarts Caddy; the Caddyfile only reloads it.
        // A role's settings for Caddy come in drop-ins, the same for an adopted Caddy.
        assert!(!unit.contains("EnvironmentFile"));
        assert!(steps.contains(&Step::Service {
            unit: "orbit-caddy.service".into(),
            restart_when: vec!["/opt/orbit/caddy/2.11.7/caddy".into()],
            reload_when: vec!["/etc/orbit/caddy/Caddyfile".into()],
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
