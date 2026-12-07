//! Caddy, the web server in front of Instances and the websocket server.
//!
//! Orbit installs Caddy's pinned Debian package and runs its `caddy.service`. Here the agent
//! takes the binary out of that same package and runs it as `<prefix>-caddy.service`, with an
//! admin socket instead of port 2019, so it never touches a node's own Caddy.

use std::collections::HashSet;
use std::fs;
use std::path::Path;

use orbit_host::{CaddyReload, FileLock, LOCK_WAIT, NodeSystem, Read, System};
use serde_json::{Value, json};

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

/// Orbit's root-owned Caddy publication lock: `/run/lock/<prefix>/caddy.lock` (a `0600` file in a `0700` root-owned
/// directory, ported from `apps/agent/src/commands/caddy.rs`).
pub fn lock_path(s: &Settings) -> String {
    format!("/run/lock/{}/caddy.lock", s.prefix)
}

/// Holds Orbit's root-owned Caddy publication lock (`/run/lock/<prefix>/caddy.lock`) until the returned guard drops.
pub fn lock(s: &Settings) -> Result<FileLock, String> {
    let system = NodeSystem::new();
    let (uid, gid) = system.root_ids();
    orbit_host::lock_private(&system, &lock_path(s), uid, gid, LOCK_WAIT)
        .map_err(|f| format!("caddy.publication_lock_failed: {f}"))
}

/// A Caddy configuration or unit step executed under Orbit's root-owned Caddy publication lock
/// (`/run/lock/<prefix>/caddy.lock`), through `orbit_host::caddy_publish` / `caddy_sites_publish`.
#[derive(Debug, Clone, PartialEq)]
pub enum Publish {
    /// Publishes the main `Caddyfile` with a revision guard, validating as the Caddy user before swapping. With
    /// [`CaddyReload::None`], the role's [`Publish::Service`] step decides restart vs. reload from marked changes.
    Caddyfile {
        owned: Owned,
        content: String,
        server: Server,
        lock: String,
        reload: CaddyReload,
    },
    /// Publishes one site file in `sites/` through `caddy_sites_publish`, validating against the live Caddyfile before
    /// swapping.
    Site {
        owned: Owned,
        sites_dir: String,
        name: String,
        content: String,
        server: Server,
        lock: String,
        reload: CaddyReload,
    },
    /// Enables, starts, restarts, or reloads the serving Caddy unit under `lock`, following the same
    /// `restart_when`/`reload_when`/staleness rules as `Step::Service`.
    Service {
        unit: String,
        restart_when: Vec<String>,
        reload_when: Vec<String>,
        lock: String,
    },
    /// Removes named site files from `sites/` under `lock`, runs `daemon-reload` if any path in `reload_when`
    /// changed (such as a removed drop-in), validates the remaining config, and reloads the serving Caddy if active.
    RemoveSites {
        sites_dir: String,
        names: Vec<String>,
        server: Server,
        lock: String,
        reload_when: Vec<String>,
    },
    /// Stops and removes the managed Caddy unit and `<etc>/caddy` under `lock` so uninstall never races with a Route
    /// or TLS publish.
    Uninstall {
        unit: String,
        conf_dir: String,
        lock: String,
    },
}

impl Publish {
    /// Short secret-free description for role step logs and drift reports.
    pub(super) fn describe(&self) -> String {
        match self {
            Self::Caddyfile { owned, .. } | Self::Site { owned, .. } => {
                format!("file {}", owned.path)
            }
            Self::Service { unit, .. } => format!("service {unit}"),
            Self::RemoveSites { names, .. } => format!("remove caddy sites {}", names.join(" ")),
            Self::Uninstall { unit, .. } => format!("remove caddy {unit}"),
        }
    }

    /// Path marked changed in the role runner when this step mutates a file.
    pub(super) fn changed_path(&self) -> Option<&str> {
        match self {
            Self::Caddyfile { owned, .. } | Self::Site { owned, .. } => Some(&owned.path),
            Self::Service { .. } | Self::RemoveSites { .. } | Self::Uninstall { .. } => None,
        }
    }
}

/// `orbit_host::System` with in-memory blob storage for Caddy publication.
pub(crate) trait PublishSystem: System {
    fn put_blob(&mut self, bytes: Vec<u8>) -> Value;
}

impl PublishSystem for NodeSystem {
    fn put_blob(&mut self, bytes: Vec<u8>) -> Value {
        self.blob(bytes)
    }
}

fn host_error(failure: orbit_host::Failure) -> String {
    format!("{}: {}", failure.code, failure.detail)
}

fn owner_json(o: &Owned) -> Value {
    json!({"user": o.owner, "group": o.group, "mode": format!("{:04o}", o.mode)})
}

/// Executes a non-service [`Publish`] role step on the real host (`Publish::Service` is handled by `Run` so it shares
/// `units_dirty` and `restart_when`/`reload_when` checks).
pub(super) fn run_publish(action: &Publish, changed: &HashSet<String>) -> Result<bool, String> {
    let mut system = NodeSystem::new();
    run_publish_with(&mut system, action, changed)
}

/// Executes a non-service [`Publish`] role step against `system` (used by tests with a scratch root).
pub(crate) fn run_publish_with<S: PublishSystem>(
    system: &mut S,
    action: &Publish,
    changed: &HashSet<String>,
) -> Result<bool, String> {
    match action {
        Publish::Caddyfile {
            owned,
            content,
            server,
            lock,
            reload,
        } => {
            let guard = match orbit_host::file_read(system, &json!({"path": owned.path}))
                .map_err(host_error)?
            {
                Read::Absent => json!({"state": "absent"}),
                Read::Present {
                    kind: "file",
                    sha256: Some(sha256),
                    ..
                } => json!({"state": "present", "sha256": sha256}),
                _ => return Err(format!("{} is not a regular file", owned.path)),
            };
            let blob = system.put_blob(content.as_bytes().to_vec());
            let promoted = orbit_host::caddy_publish(
                system,
                &json!({
                    "path": owned.path,
                    "lock": lock,
                    "content": blob,
                    "guard": guard,
                    "owner": owner_json(owned),
                    "validator_user": server.user,
                    "binary": server.binary,
                    "home": server.home,
                    "env": server.env_entries(),
                    "unit": server.unit,
                    "replace": "if_different",
                    "reload": reload.as_str(),
                }),
            )
            .map_err(host_error)?;
            Ok(promoted > 0)
        }
        Publish::Site {
            owned,
            sites_dir,
            name,
            content,
            server,
            lock,
            reload,
        } => {
            let blob = system.put_blob(content.as_bytes().to_vec());
            let mut desired = serde_json::Map::new();
            desired.insert(name.clone(), blob);
            let out = orbit_host::caddy_sites_publish(
                system,
                &json!({
                    "caddyfile": server.caddyfile,
                    "sites_dir": sites_dir,
                    "lock": lock,
                    "prefixes": [name],
                    "desired": Value::Object(desired),
                    "owner": owner_json(owned),
                    "validator_user": server.user,
                    "binary": server.binary,
                    "home": server.home,
                    "env": server.env_entries(),
                    "unit": server.unit,
                    "reload": reload.as_str(),
                }),
            )
            .map_err(host_error)?;
            Ok(!out.changed.is_empty() || out.reloaded)
        }
        Publish::Service { .. } => {
            unreachable!("Publish::Service runs inside roles::runner::Run")
        }
        Publish::RemoveSites {
            sites_dir,
            names,
            server,
            lock,
            reload_when,
        } => {
            let (uid, gid) = system.root_ids();
            let held =
                orbit_host::lock_private(system, lock, uid, gid, LOCK_WAIT).map_err(host_error)?;
            let reload_triggered = reload_when.iter().any(|p| changed.contains(p));
            if reload_triggered
                && reload_when
                    .iter()
                    .any(|p| p.starts_with("/etc/systemd/system/"))
            {
                orbit_host::manager_ensure(system, &json!({"reloaded": true, "budget_ms": 60_000}))
                    .map_err(host_error)?;
            }
            let sites_local = system.path(sites_dir);
            let existing: Vec<&String> = names
                .iter()
                .filter(|name| fs::symlink_metadata(sites_local.join(name)).is_ok())
                .collect();
            if existing.is_empty() {
                if reload_triggered {
                    return orbit_host::caddy_reload_locked(
                        system,
                        &server.unit,
                        lock,
                        CaddyReload::IfActive,
                        &held,
                    )
                    .map_err(host_error);
                }
                return Ok(false);
            }
            if system.path(&server.caddyfile).is_file() && sites_local.is_dir() {
                let reload = if reload_triggered {
                    CaddyReload::IfActive
                } else {
                    CaddyReload::IfChangedAndActive
                };
                let out = orbit_host::caddy_sites_publish_locked(
                    system,
                    &json!({
                        "caddyfile": server.caddyfile,
                        "sites_dir": sites_dir,
                        "lock": lock,
                        "prefixes": names,
                        "desired": {},
                        "owner": {"user": "root", "group": server.group, "mode": "0640"},
                        "validator_user": server.user,
                        "binary": server.binary,
                        "home": server.home,
                        "env": server.env_entries(),
                        "unit": server.unit,
                        "reload": reload.as_str(),
                    }),
                    &held,
                )
                .map_err(host_error)?;
                Ok(!out.removed.is_empty() || out.reloaded)
            } else {
                for name in existing {
                    let path = sites_local.join(name);
                    match fs::remove_file(&path) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("remove {}: {e}", path.display())),
                    }
                }
                Ok(true)
            }
        }
        Publish::Uninstall {
            unit,
            conf_dir,
            lock,
        } => {
            let (uid, gid) = system.root_ids();
            let _held =
                orbit_host::lock_private(system, lock, uid, gid, LOCK_WAIT).map_err(host_error)?;
            let unit_path = format!("/etc/systemd/system/{unit}");
            let mut mutated = false;
            if system.path(&unit_path).exists() {
                orbit_host::unit_ensure(
                    system,
                    &json!({"unit": unit, "enabled": false, "state": "stopped", "budget_ms": 60_000}),
                )
                .map_err(host_error)?;
                orbit_host::file_ensure(system, &json!({"state": "absent", "path": unit_path}))
                    .map_err(host_error)?;
                orbit_host::manager_ensure(system, &json!({"reloaded": true, "budget_ms": 60_000}))
                    .map_err(host_error)?;
                mutated = true;
            }
            if Path::new(&system.path(conf_dir)).exists() {
                let removed = orbit_host::file_ensure(
                    system,
                    &json!({"state": "absent", "path": conf_dir, "recursive": true}),
                )
                .map_err(host_error)?
                    > 0;
                mutated |= removed;
            }
            Ok(mutated)
        }
    }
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

    /// Validation environment entries formatted as `KEY=VALUE` for `orbit_host::caddy_publish`.
    pub fn env_entries(&self) -> Vec<String> {
        self.env()
            .into_iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect()
    }
}

fn managed_server(s: &Settings) -> Server {
    Server {
        unit: unit(s),
        caddyfile: format!("{}/caddy/Caddyfile", s.etc()),
        user: user(s),
        group: user(s),
        binary: binary(s),
        home: format!("{}/caddy", s.lib()),
        adopted: false,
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
        .unwrap_or_else(|| managed_server(s))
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

/// The base Caddyfile: global options and the import of the sites folder. When `http_port` is
/// not 80 (Omega behind a front Caddy on the same host), loopback is trusted for forwarded
/// headers so upstreams see the front Caddy's `X-Forwarded-Proto: https`.
pub fn caddyfile(s: &Settings) -> String {
    let effective = s.effective();
    let s = &effective;
    let extra_options = if s.http_port != 80 {
        "\n\tservers {\n\t\ttrusted_proxies static 127.0.0.1/32 ::1/128\n\t}"
    } else {
        ""
    };
    render(
        CADDYFILE,
        &[
            ("prefix", &s.prefix),
            ("http_port", &s.http_port.to_string()),
            ("https_port", &s.https_port.to_string()),
            ("extra_options", extra_options),
        ],
    )
}

pub fn install(s: &Settings) -> Vec<Step> {
    let effective = s.effective();
    install_for(&effective, &server(&effective))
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
        Step::Caddy(Publish::Caddyfile {
            owned: Owned::new(caddyfile_path.clone(), "root", &user, 0o640),
            content: caddyfile(s),
            server: managed_server(s),
            lock: lock_path(s),
            reload: CaddyReload::None,
        }),
        Step::File {
            owned: Owned::root(unit_path, 0o644),
            content: render(UNIT, &[("prefix", &s.prefix), ("caddy", &bin)]),
            check: None,
        },
        // A new pin or unit runs a new binary, which only a restart starts; a new Caddyfile reloads.
        // Both run under Orbit's root-owned Caddy publication lock.
        Step::Caddy(Publish::Service {
            unit: unit(s),
            restart_when: vec![bin],
            reload_when: vec![caddyfile_path],
            lock: lock_path(s),
        }),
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
        Step::Caddy(Publish::Uninstall {
            unit: unit(s),
            conf_dir: format!("{}/caddy", s.etc()),
            lock: lock_path(s),
        }),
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
        assert!(file.contains("trusted_proxies static 127.0.0.1/32 ::1/128"));
        assert!(file.contains("import /etc/orbit-omega/caddy/sites/*.caddy"));
        let default = caddyfile(&settings("orbit"));
        assert!(!default.contains("trusted_proxies"));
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
        // A role's settings for Caddy come in drop-ins, the same for an adopted Caddy.
        assert!(!unit.contains("EnvironmentFile"));
        assert!(steps.iter().any(|st| matches!(
            st,
            Step::Caddy(Publish::Caddyfile { owned, lock, reload: CaddyReload::None, .. })
                if owned.path == "/etc/orbit/caddy/Caddyfile"
                    && lock == "/run/lock/orbit/caddy.lock"
        )));
        // The binary (and the unit file, always) restarts Caddy; the Caddyfile only reloads it, under the lock.
        assert!(steps.contains(&Step::Caddy(Publish::Service {
            unit: "orbit-caddy.service".into(),
            restart_when: vec!["/opt/orbit/caddy/2.11.7/caddy".into()],
            reload_when: vec!["/etc/orbit/caddy/Caddyfile".into()],
            lock: "/run/lock/orbit/caddy.lock".into(),
        })));
        // Caddy writes the Instances' access logs beside the asleep markers.
        assert!(steps.contains(&Step::Dir(Owned::new(
            "/var/lib/orbit/caddy/hibernation",
            "orbit-caddy",
            "orbit-caddy",
            0o750
        ))));
    }
}
