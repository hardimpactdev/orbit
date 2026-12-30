//! Caddy, the web server in front of Instances and the websocket server.
//!
//! The agent takes the binary out of Caddy's pinned Debian package and runs it as `<prefix>-caddy.service`, with its
//! admin API on a Unix socket only, so it never touches a node's own Caddy. Caddy starts from the configuration it
//! saved last (`--resume`), or from the role's base configuration on its first start; the agent then loads the
//! node's whole configuration through the admin socket ([`orbit_caddy`]).

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use super::{Owned, Secret, Settings, Step, pins, render, runtime::Download};
use orbit_caddy::config::KeyPair;
use orbit_caddy::{self as caddy, Authority, Base, State};

const UNIT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/systemd/caddy.service"
));

pub(super) mod binary;

pub fn user(s: &Settings) -> String {
    format!("{}-caddy", s.prefix)
}

pub fn unit(s: &Settings) -> String {
    format!("{}-caddy.service", s.prefix)
}

/// Caddy's admin socket.
pub fn admin_socket(s: &Settings) -> String {
    format!("/run/{}-caddy/admin.sock", s.prefix)
}

pub fn binary(s: &Settings) -> String {
    format!("{}/caddy/{}/caddy", s.opt(), pins::CADDY_VERSION)
}

/// The folder of the Fleet Root CA certificate and the node's intermediate CA (`root.crt`, `intermediate.crt`,
/// `intermediate.key`) in Caddy's storage, which only Caddy's user and root read.
pub fn pki_dir(s: &Settings) -> String {
    format!("{}/caddy/orbit-ca", s.lib())
}

/// The Fleet Root CA certificate on the node: Caddy's PKI app reads it, and a check of a private site trusts it.
pub fn fleet_root(s: &Settings) -> String {
    format!("{}/root.crt", pki_dir(s))
}

fn intermediate(s: &Settings) -> String {
    format!("{}/intermediate.crt", pki_dir(s))
}

fn intermediate_key(s: &Settings) -> String {
    format!("{}/intermediate.key", pki_dir(s))
}

/// The Orbit authority (`caddy::build::AUTHORITY`) when the node holds its PKI: the Fleet Root CA (its certificate alone) and the node's
/// intermediate (certificate and key), which signs. Without one, Caddy makes its own.
fn authority(s: &Settings) -> Option<Authority> {
    s.pki.as_ref().map(|_| Authority {
        root: KeyPair {
            certificate: fleet_root(s),
            private_key: None,
            format: "pem_file".into(),
        },
        intermediate: Some(KeyPair {
            certificate: intermediate(s),
            private_key: Some(intermediate_key(s)),
            format: "pem_file".into(),
        }),
    })
}

/// The configuration Caddy starts from before it saved one of its own.
pub fn base_config(s: &Settings) -> String {
    format!("{}/caddy/caddy.json", s.etc())
}

/// What the node's Caddy configuration takes from the settings: the admin socket, the storage folder and the ports
/// (`caddy_http_port` and `caddy_https_port` while Caddy runs behind another web server on the same host).
pub fn base(s: &Settings) -> Base {
    let s = s.effective();
    Base {
        admin_socket: admin_socket(&s),
        storage: format!("{}/caddy", s.lib()),
        http_port: s.http_port,
        https_port: s.https_port,
        varnish_port: s.varnish_port,
        varnish_origin_port: s.varnish_origin_port,
        authority: authority(&s),
        root_sha256: s.pki.as_ref().map(orbit_proto::pki::NodePki::root_sha256),
    }
}

/// Where the agent keeps the state the node's Caddy configuration is built from.
pub fn state_file(s: &Settings) -> String {
    format!("{}/caddy.json", s.state)
}

/// The node's Caddy that a role step changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub admin_socket: String,
    pub state: String,
    pub base: Box<Base>,
}

impl Target {
    pub fn of(s: &Settings) -> Self {
        let s = s.effective();
        Self {
            admin_socket: admin_socket(&s),
            state: state_file(&s),
            base: Box::new(base(&s)),
        }
    }

    fn node(&self) -> &'static caddy::Caddy {
        caddy::node_at(&self.admin_socket, (*self.base).clone(), &self.state)
    }
}

/// The process-wide Caddy client for this node's effective role settings.
pub fn node(s: &Settings) -> &'static caddy::Caddy {
    let target = Target::of(s);
    caddy::node_at(&target.admin_socket, *target.base, &target.state)
}

/// A change a role makes to the node's Caddy through its admin socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// Loads the whole configuration for the agent's state, after Caddy started or its settings changed. Caddy reads
    /// again the files the configuration names (a new intermediate at the same paths) when one of `reread_when`
    /// changed in this run.
    Load {
        target: Target,
        reread_when: Vec<String>,
    },
    /// Drops Reverb's listener when the websocket role is removed.
    RemoveWebsocket(Target),
    /// Forgets every site once Caddy is removed.
    Forget(Target),
    /// Tightens `wake.sock` ownership and mode (`root:<prefix>-caddy` `0660` when `<prefix>-caddy` exists, `0600`
    /// otherwise) so Caddy can connect even when `orbit-agent` started before the Caddy role created `<prefix>-caddy`.
    TightenWakeSocket { socket: String, group: String },
}

impl Change {
    /// Short secret-free description for role step logs and drift reports.
    pub(super) fn describe(&self) -> String {
        match self {
            Self::Load { target: t, .. } => format!("caddy load {}", t.admin_socket),
            Self::RemoveWebsocket(t) => format!("caddy drop websocket listener {}", t.admin_socket),
            Self::Forget(t) => format!("caddy forget {}", t.state),
            Self::TightenWakeSocket { socket, .. } => format!("tighten wake socket {socket}"),
        }
    }

    /// The paths this step names, for the prefix check.
    #[cfg(test)]
    pub(super) fn names(&self) -> Vec<String> {
        match self {
            Self::Load { target: t, .. } | Self::RemoveWebsocket(t) | Self::Forget(t) => {
                vec![t.admin_socket.clone(), t.state.clone()]
            }
            Self::TightenWakeSocket { socket, group } => vec![socket.clone(), group.clone()],
        }
    }

    /// Carries the change out; `changed` are the paths this run changed.
    pub(super) fn apply(&self, changed: &HashSet<String>) -> Result<bool, String> {
        match self {
            Self::TightenWakeSocket { socket, group } => {
                crate::wake::tighten_permissions(Path::new(socket), group)
                    .map_err(|error| format!("tighten wake socket {socket}: {error}"))
            }
            Self::Load {
                target,
                reread_when,
            } => caddy::block_on(async {
                let reread = reread_when.iter().any(|p| changed.contains(p));
                target.node().bootstrap(reread).await.map(|_| true)
            })?,
            Self::RemoveWebsocket(t) => caddy::block_on(async {
                t.node()
                    .set_listener(None)
                    .await
                    .map(|a| a != caddy::Applied::Unchanged)
            })?,
            Self::Forget(t) => caddy::block_on(async {
                let mut held = t.node().hold().await?;
                let changed = *held.state() != State::default();
                held.forget()?;
                Ok(changed)
            })?,
        }
    }
}

/// The Caddy that serves this node's sites: Orbit's own `<prefix>-caddy`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Server {
    pub unit: String,
    /// The user Caddy runs as.
    pub user: String,
    /// The group that reads the site files and certificates.
    pub group: String,
    pub binary: String,
    /// The Caddy user's home: Caddy's storage lives under it.
    pub home: String,
}

impl Server {
    /// A systemd drop-in named `name` for this Caddy's unit. A role adds its settings to Caddy through one.
    pub fn dropin(&self, name: &str) -> String {
        format!("{}/{name}.conf", self.dropin_dir())
    }

    /// The unit's drop-in folder. Other drop-ins may live in it, so a role never removes it.
    pub fn dropin_dir(&self) -> String {
        format!("/etc/systemd/system/{}.d", self.unit)
    }
}

/// The Caddy that serves the node's sites.
pub fn server(s: &Settings) -> Server {
    Server {
        unit: unit(s),
        user: user(s),
        group: user(s),
        binary: binary(s),
        home: format!("{}/caddy", s.lib()),
    }
}

fn versions_dir(s: &Settings) -> String {
    format!("{}/caddy", s.opt())
}

fn cache_dir(s: &Settings) -> String {
    format!("{}/caddy", s.cache())
}

/// Caddy's pinned Debian package, in the cache folder [`prune`] empties.
fn package(s: &Settings) -> Download {
    let arch = s.effective().linux_arch();
    let pin = pins::caddy_deb(arch);
    let deb_arch = match arch {
        orbit_proto::role_settings::LinuxArchitecture::X86_64 => "amd64",
        orbit_proto::role_settings::LinuxArchitecture::Aarch64 => "arm64",
    };
    Download::at(
        pin.url,
        pin.sha256,
        format!(
            "{}/caddy_{}_linux_{deb_arch}.deb",
            cache_dir(s),
            pins::CADDY_VERSION
        ),
    )
}

/// The base configuration: the admin socket, the storage, the ports and no sites. Caddy only reads it on its very
/// first start; after that it resumes the configuration the agent loaded last.
pub fn base_config_content(s: &Settings) -> String {
    let mut text = serde_json::to_string_pretty(&caddy::build::config(&base(s), &State::default()))
        .expect("the configuration serializes");
    text.push('\n');
    text
}

pub fn install(s: &Settings) -> Vec<Step> {
    let effective = s.effective();
    install_for(&effective, &server(&effective))
}

/// The install steps for the Caddy `server` that serves the node's sites.
pub fn install_for(s: &Settings, server: &Server) -> Vec<Step> {
    let user = user(s);
    let conf = format!("{}/caddy", s.etc());
    let unit_path = format!("/etc/systemd/system/{}", unit(s));
    let bin = binary(s);
    let mut steps = vec![
        Step::Packages(vec!["ca-certificates".into(), "curl".into()]),
        Step::CaddyBinary {
            package: package(s),
            binary: bin.clone(),
            version: pins::CADDY_VERSION.into(),
        },
        Step::User {
            name: user.clone(),
            home: server.home.clone(),
        },
        Step::Caddy(Change::TightenWakeSocket {
            socket: crate::executor::instance::wake_socket(s),
            group: user.clone(),
        }),
        Step::Dir(Owned::root(s.etc(), 0o755)),
        Step::Dir(Owned::root(conf, 0o755)),
        Step::Dir(Owned::root(s.lib(), 0o755)),
        Step::Dir(Owned::new(server.home.clone(), &user, &user, 0o750)),
        // The asleep markers and access logs a sleeping Instance's wake once read; Caddy's counters date visits now.
        Step::Remove {
            path: format!("{}/caddy/hibernation", s.lib()),
        },
    ];
    // Caddy's own `local` authority (`<storage>/pki`) signed private sites before the node held the Fleet Root CA; no
    // site uses it now, so its root and key go. The PKI files come before the configuration that names them. A new
    // intermediate at the same paths makes Caddy read them again, so it signs with it.
    steps.push(Step::Remove {
        path: format!("{}/caddy/pki", s.lib()),
    });
    let reread_when = match pki_steps(s) {
        Some((pki, reread_when)) => {
            steps.extend(pki);
            reread_when
        }
        None => {
            steps.push(Step::Remove { path: pki_dir(s) });
            Vec::new()
        }
    };
    steps.extend([
        Step::File {
            owned: Owned::new(base_config(s), "root", &user, 0o640),
            content: base_config_content(s),
            check: None,
        },
        Step::File {
            owned: Owned::root(unit_path.clone(), 0o644),
            content: render(
                UNIT,
                &[
                    ("prefix", &s.prefix),
                    ("caddy", &bin),
                    ("config", &base_config(s)),
                ],
            ),
            check: None,
        },
        // A new pin or unit runs a new binary, which only a restart starts. Caddy resumes its last configuration.
        Step::Service {
            unit: unit(s),
            restart_when: vec![bin, unit_path],
            reload_when: vec![],
        },
        Step::Caddy(Change::Load {
            target: Target::of(s),
            reread_when,
        }),
        Step::CaddyPrune {
            versions_dir: versions_dir(s),
            keep_version: pins::CADDY_VERSION.into(),
            cache_dir: cache_dir(s),
        },
    ]);
    steps
}

/// The steps that put the node's PKI into Caddy's storage, and the files whose change makes Caddy read them again;
/// `None` when the node holds no PKI.
fn pki_steps(s: &Settings) -> Option<(Vec<Step>, Vec<String>)> {
    let pki = s.pki.as_ref()?;
    let user = user(s);
    let steps = vec![
        Step::Dir(Owned::new(pki_dir(s), &user, &user, 0o750)),
        Step::File {
            owned: Owned::new(fleet_root(s), &user, &user, 0o644),
            content: pki.root.clone(),
            check: None,
        },
        Step::File {
            owned: Owned::new(intermediate(s), &user, &user, 0o644),
            content: pki.intermediate.clone(),
            check: None,
        },
        Step::KeyFile {
            owned: Owned::new(intermediate_key(s), &user, &user, 0o600),
            content: Secret(pki.key.clone()),
        },
    ];
    Some((
        steps,
        vec![fleet_root(s), intermediate(s), intermediate_key(s)],
    ))
}

/// `pki.renew`: the PKI steps of [`install_for`] and Caddy's load, which reads the new intermediate again. Nothing else
/// of the role runs. `None` when the node holds no PKI.
pub fn renew(s: &Settings) -> Option<Vec<Step>> {
    let s = s.effective();
    let (mut steps, reread_when) = pki_steps(&s)?;
    steps.push(Step::Caddy(Change::Load {
        target: Target::of(&s),
        reread_when,
    }));
    Some(steps)
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![
        Step::RemoveUnit { unit: unit(s) },
        Step::Caddy(Change::Forget(Target::of(s))),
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
        Step::Caddy(Change::TightenWakeSocket {
            socket: crate::executor::instance::wake_socket(s),
            group: user(s),
        }),
    ]
}

/// Strict dotted-numeric version directory name (such as `2.11.7` or `2.10.0`).
fn is_caddy_version_dir(name: &str) -> bool {
    let mut parts = name.split('.');
    let Some(first) = parts.next() else {
        return false;
    };
    let Some(second) = parts.next() else {
        return false;
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    digits(first) && digits(second) && parts.all(digits)
}

fn referenced_versions(versions_dir: &Path, exes: &[PathBuf]) -> BTreeSet<String> {
    let mut keep = BTreeSet::new();
    for exe in exes {
        let Some(raw) = exe.to_str() else { continue };
        let cleaned = raw.strip_suffix(" (deleted)").unwrap_or(raw);
        let Ok(rel) = Path::new(cleaned).strip_prefix(versions_dir) else {
            continue;
        };
        if let Some(Component::Normal(first)) = rel.components().next()
            && let Some(ver) = first.to_str()
            && !ver.starts_with('.')
        {
            keep.insert(ver.to_owned());
        }
    }
    keep
}

fn prune_in(
    versions_dir: &Path,
    keep_version: &str,
    cache_dir: &Path,
    referenced: &BTreeSet<String>,
) -> bool {
    let mut changed = false;

    match fs::read_dir(versions_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(error) => {
                        tracing::warn!(dir = %versions_dir.display(), error = %error, "failed reading caddy versions directory entry");
                        continue;
                    }
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if !is_caddy_version_dir(&name)
                    || name == keep_version
                    || referenced.contains(&name)
                {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_dir() {
                    continue;
                }
                match fs::remove_dir_all(&path) {
                    Ok(()) => {
                        tracing::info!(version = %name, path = %path.display(), "pruned old caddy version");
                        changed = true;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(version = %name, path = %path.display(), error = %error, "failed to prune old caddy version");
                    }
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(dir = %versions_dir.display(), error = %error, "failed reading caddy versions directory");
        }
    }

    match fs::read_dir(cache_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(error) => {
                        tracing::warn!(dir = %cache_dir.display(), error = %error, "failed reading caddy cache directory entry");
                        continue;
                    }
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("caddy_") || !name.ends_with(".deb") {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.is_dir() {
                    continue;
                }
                match fs::remove_file(&path) {
                    Ok(()) => {
                        tracing::info!(path = %path.display(), "pruned cached caddy deb");
                        changed = true;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(path = %path.display(), error = %error, "failed to prune cached caddy deb");
                    }
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(dir = %cache_dir.display(), error = %error, "failed reading caddy cache directory");
        }
    }

    changed
}

/// Best-effort pruning of old Caddy versions no process runs and of every cached Caddy package: the binary is installed
/// and Caddy runs by now, and the next pin downloads its own.
/// Fails closed (skips pruning with a warning) when `/proc` cannot be read.
pub(super) fn prune(
    versions_dir: &Path,
    keep_version: &str,
    cache_dir: &Path,
) -> Result<bool, String> {
    prune_with(versions_dir, keep_version, cache_dir, Path::new("/proc"))
}

fn prune_with(
    versions_dir: &Path,
    keep_version: &str,
    cache_dir: &Path,
    proc_root: &Path,
) -> Result<bool, String> {
    let exes = match super::proc_exes(proc_root) {
        Ok(exes) => exes,
        Err(error) => {
            tracing::warn!(
                proc_root = %proc_root.display(),
                %error,
                "skipping caddy prune: cannot read running processes"
            );
            return Ok(false);
        }
    };
    let referenced = referenced_versions(versions_dir, &exes);
    Ok(prune_in(versions_dir, keep_version, cache_dir, &referenced))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn the_base_configuration_uses_the_prefix_and_the_coexistence_ports() {
        let mut s = settings("orbit-alt");
        s.http_port = 8081;
        s.https_port = 8444;
        let config: serde_json::Value = serde_json::from_str(&base_config_content(&s)).unwrap();
        assert_eq!(
            config["admin"]["listen"],
            "unix//run/orbit-alt-caddy/admin.sock|0600"
        );
        assert_eq!(config["storage"]["root"], "/var/lib/orbit-alt/caddy");
        assert_eq!(config["apps"]["http"]["http_port"], 8081);
        assert_eq!(config["apps"]["http"]["https_port"], 8444);
        assert_eq!(
            config["apps"]["http"]["servers"]["orbit"]["trusted_proxies"]["ranges"],
            serde_json::json!(["127.0.0.1/32", "::1/128"])
        );
        let default: serde_json::Value =
            serde_json::from_str(&base_config_content(&settings("orbit"))).unwrap();
        assert!(default["apps"]["http"]["servers"]["orbit"]["trusted_proxies"].is_null());
    }

    fn pki() -> orbit_proto::pki::NodePki {
        orbit_proto::pki::NodePki {
            root: "ROOT PEM".into(),
            intermediate: "INTERMEDIATE PEM".into(),
            key: zeroize::Zeroizing::new("THE KEY".into()),
        }
    }

    #[test]
    fn the_node_pki_is_caddys_orbit_authority_and_a_new_intermediate_reloads_it() {
        let mut s = settings("orbit");
        let pki = pki();
        let authority = format!("orbit-{}", pki.root_sha256());
        s.pki = Some(pki);
        let config: serde_json::Value = serde_json::from_str(&base_config_content(&s)).unwrap();
        assert_eq!(
            config["apps"]["pki"]["certificate_authorities"][authority.as_str()],
            serde_json::json!({
                "name": "Orbit",
                "install_trust": false,
                "root": {"certificate": "/var/lib/orbit/caddy/orbit-ca/root.crt", "format": "pem_file"},
                "intermediate": {"certificate": "/var/lib/orbit/caddy/orbit-ca/intermediate.crt",
                    "private_key": "/var/lib/orbit/caddy/orbit-ca/intermediate.key", "format": "pem_file"},
            })
        );
        let steps = install(&s);
        let key = steps
            .iter()
            .position(|st| matches!(st, Step::KeyFile { owned, .. } if owned.path == "/var/lib/orbit/caddy/orbit-ca/intermediate.key" && owned.owner == "orbit-caddy" && owned.mode == 0o600))
            .expect("the key file");
        let load = steps
            .iter()
            .position(|st| matches!(st, Step::Caddy(Change::Load { .. })))
            .unwrap();
        assert!(key < load);
        assert!(steps.iter().any(|st| matches!(st, Step::File { owned, content, .. } if owned.path == "/var/lib/orbit/caddy/orbit-ca/root.crt" && content == "ROOT PEM")));
        // A new intermediate at the same paths makes Caddy read it again.
        assert!(steps.iter().any(
            |st| matches!(st, Step::Caddy(Change::Load { reread_when, .. })
            if reread_when.contains(&"/var/lib/orbit/caddy/orbit-ca/intermediate.key".to_owned()))
        ));
        // No plan digest or log line holds the key.
        assert!(!format!("{steps:?}").contains("THE KEY"));
        // Caddy's own local authority goes.
        assert!(steps.contains(&Step::Remove {
            path: "/var/lib/orbit/caddy/pki".into()
        }));
        // Without a PKI the node keeps no CA files, and Caddy makes the authority itself.
        let bare = settings("orbit");
        let config: serde_json::Value = serde_json::from_str(&base_config_content(&bare)).unwrap();
        assert_eq!(
            config["apps"]["pki"]["certificate_authorities"]["orbit"],
            serde_json::json!({"name": "Orbit", "install_trust": false})
        );
        assert!(install(&bare).contains(&Step::Remove {
            path: "/var/lib/orbit/caddy/orbit-ca".into()
        }));
    }

    #[test]
    fn a_renewal_writes_only_the_pki_and_has_caddy_read_it_again() {
        let mut s = settings("orbit");
        assert_eq!(renew(&s), None);
        s.pki = Some(pki());
        let steps = renew(&s).unwrap();
        let install = install(&s);
        // The same PKI steps as the install, in the same order, then the load that reads them again.
        let (load, files) = steps.split_last().unwrap();
        assert!(files.iter().all(|st| install.contains(st)), "{files:?}");
        assert_eq!(files.len(), 4);
        assert!(matches!(load, Step::Caddy(Change::Load { reread_when, .. })
            if reread_when.len() == 3 && reread_when.contains(&"/var/lib/orbit/caddy/orbit-ca/intermediate.crt".to_owned())));
        assert!(install.contains(load));
        assert!(!format!("{steps:?}").contains("THE KEY"));
    }

    #[test]
    fn install_runs_the_pinned_binary_resuming_its_last_configuration() {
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
        let binary = format!("/opt/orbit/caddy/{}/caddy", pins::CADDY_VERSION);
        assert!(unit.contains(&format!(
            "ExecStart={binary} run --resume --config /etc/orbit/caddy/caddy.json\n"
        )));
        // Caddy's environment holds a role's tokens: it is never printed. Changes go through the admin socket.
        assert!(!unit.contains("--environ"));
        assert!(!unit.contains("ExecReload"));
        assert!(!unit.contains("EnvironmentFile"));
        // Every node's Caddy comes back after a crash or an out-of-memory kill.
        assert!(unit.contains("Restart=on-failure\nRestartSec=2\n"));
        // Systemd hardening: drop CAP_NET_ADMIN, bound capabilities to CAP_NET_BIND_SERVICE, and keep admin.sock private.
        assert!(!unit.contains("CAP_NET_ADMIN"));
        assert!(unit.contains("AmbientCapabilities=CAP_NET_BIND_SERVICE\n"));
        assert!(unit.contains("CapabilityBoundingSet=CAP_NET_BIND_SERVICE\n"));
        assert!(unit.contains("NoNewPrivileges=true\n"));
        assert!(unit.contains("ProtectHome=true\n"));
        assert!(unit.contains("RuntimeDirectoryMode=0700\n"));
        assert!(unit.contains("UMask=0077\n"));
        let user_step = steps
            .iter()
            .position(|st| matches!(st, Step::User { name, .. } if name == "orbit-caddy"))
            .expect("user step");
        let wake_step = steps
            .iter()
            .position(|st| {
                matches!(
                    st,
                    Step::Caddy(Change::TightenWakeSocket { socket, group })
                        if socket == "/run/orbit/wake.sock" && group == "orbit-caddy"
                )
            })
            .expect("wake socket tighten step");
        let service_step = steps
            .iter()
            .position(
                |st| matches!(st, Step::Service { unit, .. } if unit == "orbit-caddy.service"),
            )
            .expect("service step");
        assert!(user_step < wake_step && wake_step < service_step);
        let uninstall_steps = uninstall(&s);
        let remove_user_step = uninstall_steps
            .iter()
            .position(|st| matches!(st, Step::RemoveUser { name } if name == "orbit-caddy"))
            .expect("remove user step");
        let uninstall_wake_step = uninstall_steps
            .iter()
            .position(|st| {
                matches!(
                    st,
                    Step::Caddy(Change::TightenWakeSocket { socket, group })
                        if socket == "/run/orbit/wake.sock" && group == "orbit-caddy"
                )
            })
            .expect("uninstall wake socket tighten step");
        assert!(remove_user_step < uninstall_wake_step);
        assert!(steps.contains(&Step::Service {
            unit: "orbit-caddy.service".into(),
            restart_when: vec![binary, "/etc/systemd/system/orbit-caddy.service".into()],
            reload_when: vec![],
        }));
        // Once Caddy runs, the agent loads the node's whole configuration, then prunes old versions and every deb.
        assert_eq!(
            steps.get(steps.len() - 2),
            Some(&Step::Caddy(Change::Load {
                target: Target::of(&s),
                reread_when: vec![],
            }))
        );
        assert_eq!(
            steps.last(),
            Some(&Step::CaddyPrune {
                versions_dir: "/opt/orbit/caddy".into(),
                keep_version: pins::CADDY_VERSION.into(),
                cache_dir: "/var/cache/orbit/caddy".into(),
            })
        );
        // Only the binary step can download the package, once it finds the version absent.
        assert!(!steps.iter().any(|st| matches!(st, Step::Fetch { .. })));
        let pin = pins::CADDY_DEB;
        assert!(steps.contains(&Step::CaddyBinary {
            package: Download::at(
                pin.url,
                pin.sha256,
                format!(
                    "/var/cache/orbit/caddy/caddy_{}_linux_amd64.deb",
                    pins::CADDY_VERSION
                ),
            ),
            binary: super::binary(&s),
            version: pins::CADDY_VERSION.into(),
        }));
        assert_eq!(Target::of(&s).state, format!("{}/caddy.json", s.state));
        assert!(steps.contains(&Step::Remove {
            path: "/var/lib/orbit/caddy/hibernation".into()
        }));
    }

    #[test]
    fn arm64_install_selects_verified_arm64_caddy_deb() {
        let s = settings("orbit").with_role_settings(&orbit_proto::RoleSettings {
            linux_architecture: Some(orbit_proto::role_settings::LinuxArchitecture::Aarch64),
            ..Default::default()
        });
        let steps = install(&s);
        let pin = pins::CADDY_DEB_LINUX_ARM64;
        assert!(steps.contains(&Step::CaddyBinary {
            package: Download::at(
                pin.url,
                pin.sha256,
                format!(
                    "/var/cache/orbit/caddy/caddy_{}_linux_arm64.deb",
                    pins::CADDY_VERSION
                ),
            ),
            binary: super::binary(&s),
            version: pins::CADDY_VERSION.into(),
        }));
    }

    #[test]
    fn prune_in_removes_old_caddy_versions_and_every_caddy_deb_while_preserving_unrelated_dirs() {
        assert!(is_caddy_version_dir(pins::CADDY_VERSION));
        assert!(is_caddy_version_dir("2.11.7"));
        for bad in [
            "custom",
            "2.9.1-bak",
            "v2.9.1",
            "123",
            "2..9",
            ".2.9",
            "2.9.",
            "",
        ] {
            assert!(!is_caddy_version_dir(bad), "{bad} must not match");
        }

        let dir = tempfile::tempdir().unwrap();
        let versions = dir.path().join("opt/orbit/caddy");
        let cache = dir.path().join("var/cache/orbit/caddy");
        fs::create_dir_all(versions.join("2.10.0")).unwrap();
        fs::create_dir_all(versions.join("2.9.1")).unwrap();
        fs::create_dir_all(versions.join("2.8.4")).unwrap();
        fs::create_dir_all(versions.join(".stage")).unwrap();
        fs::create_dir_all(versions.join("custom-dir")).unwrap();
        fs::create_dir_all(versions.join("2.8.4-backup")).unwrap();
        fs::create_dir_all(versions.join("v2.8.4")).unwrap();
        fs::write(versions.join("README"), b"keep").unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("caddy_2.10.0_linux_amd64.deb"), b"current").unwrap();
        fs::write(cache.join("caddy_2.9.1_linux_amd64.deb"), b"old").unwrap();
        fs::write(cache.join("other_1.0.0.deb"), b"keep").unwrap();
        fs::write(cache.join("notes.txt"), b"keep").unwrap();

        let referenced = referenced_versions(&versions, &[versions.join("2.9.1/caddy")]);
        assert_eq!(referenced, BTreeSet::from(["2.9.1".to_owned()]));

        assert!(prune_in(&versions, "2.10.0", &cache, &referenced,));
        assert!(versions.join("2.10.0").is_dir());
        assert!(versions.join("2.9.1").is_dir());
        assert!(versions.join(".stage").is_dir());
        assert!(versions.join("custom-dir").is_dir());
        assert!(versions.join("2.8.4-backup").is_dir());
        assert!(versions.join("v2.8.4").is_dir());
        assert!(versions.join("README").is_file());
        assert!(!versions.join("2.8.4").exists());

        assert!(cache.is_dir());
        assert!(!cache.join("caddy_2.10.0_linux_amd64.deb").exists());
        assert!(cache.join("other_1.0.0.deb").is_file());
        assert!(cache.join("notes.txt").is_file());
        assert!(!cache.join("caddy_2.9.1_linux_amd64.deb").exists());

        // Second pass is a no-op.
        assert!(!prune_in(&versions, "2.10.0", &cache, &referenced,));
    }

    #[test]
    fn caddy_prune_fails_closed_when_proc_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let versions = dir.path().join("opt/orbit/caddy");
        let cache = dir.path().join("var/cache/orbit/caddy");
        fs::create_dir_all(versions.join("2.10.0")).unwrap();
        fs::create_dir_all(versions.join("2.8.4")).unwrap();
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("caddy_2.8.4_linux_amd64.deb"), b"old").unwrap();
        fs::write(cache.join("caddy_2.10.0_linux_amd64.deb"), b"current").unwrap();

        let missing_proc = dir.path().join("no-proc");
        assert_eq!(
            prune_with(&versions, "2.10.0", &cache, &missing_proc,),
            Ok(false)
        );
        assert!(versions.join("2.8.4").is_dir());
        assert!(cache.join("caddy_2.8.4_linux_amd64.deb").is_file());
        assert!(cache.join("caddy_2.10.0_linux_amd64.deb").is_file());
    }
}
