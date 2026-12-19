//! PHP Data Bridge belongs to a development Instance's classic web service.
//! The node caches the pinned download outside the runtime mounted in production.
//! PHP reads the tarball directly with phar://, so no partly extracted tree is visible.

use std::path::PathBuf;

use sha2::{Digest as _, Sha256};

use super::{incus, render::Web};
use crate::executor::roles::pins::{PHP_DATA_BRIDGE as PIN, PHP_DATA_BRIDGE_VERSION as VERSION};

// Compiled into both static SAPIs, independently of the node's prefix.
const SHARED: &str = "/etc/orbit/php/conf.d/99-orbit-runtime.ini";
const OBSOLETE: &str = "/opt/orbit-runtime/current/php-data-bridge/bridge/prepend.php";
const MARKER: &str = "# Managed by Orbit PHP Data Bridge\n";
const GUARD: &str = include_str!("../../../assets/instances/php-bridge.php");

pub(in crate::executor) fn cache_dir(prefix: &str) -> String {
    format!("/var/cache/{prefix}/php-data-bridge")
}

pub(in crate::executor) fn cache(prefix: &str) -> String {
    format!("{}/{}.tar.gz", cache_dir(prefix), PIN.sha256)
}

// systemd materializes the two non-secret files together in the service's read-only
// credentials directory. Even an old process keeps its guard across a rollback.
// PHP loads php-frankenphp.ini before conf.d, so an application prepend wins.
fn activation(archive: &str, digest: &str) -> String {
    let guard = GUARD
        .replace("__ARCHIVE__", archive)
        .replace("__SHA256__", digest)
        .replace('\\', "\\\\")
        .replace('\n', "\\n");
    format!(
        "{MARKER}[Service]\nEnvironment=PHPRC=%d\n\
         SetCredential=php-frankenphp.ini:auto_prepend_file = \"${{CREDENTIALS_DIRECTORY}}/orbit-bridge.php\"\n\
         SetCredential=orbit-bridge.php:{guard}\n"
    )
}

trait Guest {
    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, String>;
    fn publish(&mut self, path: &str, bytes: &[u8]) -> Result<bool, String>;
    fn remove(&mut self, path: &str) -> Result<(), String>;
    fn active(&self, unit: &str) -> Result<bool, String>;
    fn systemctl(&mut self, args: &[&str]) -> Result<(), String>;
}

struct Container<'a> {
    project: &'a str,
    name: &'a str,
    running: bool,
}

impl Guest for Container<'_> {
    fn read(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
        Ok(incus::pull_file(self.project, self.name, path)?.map(|(bytes, _)| bytes))
    }

    fn publish(&mut self, path: &str, bytes: &[u8]) -> Result<bool, String> {
        incus::push_file_changed(self.project, self.name, path, 0, 0, "0644", bytes)
    }

    fn remove(&mut self, path: &str) -> Result<(), String> {
        incus::remove_file(self.project, self.name, path)
    }

    fn active(&self, unit: &str) -> Result<bool, String> {
        Ok(self.running
            && incus::exec_status(
                self.project,
                self.name,
                30,
                &["systemctl", "is-active", "--quiet", "--", unit],
            )?
            .code
                == 0)
    }

    fn systemctl(&mut self, args: &[&str]) -> Result<(), String> {
        let mut argv = vec!["systemctl"];
        argv.extend_from_slice(args);
        incus::exec(self.project, self.name, 30, &argv).map(drop)
    }
}

pub(super) fn clean_shared(project: &str, name: &str) -> Result<bool, String> {
    let Some((bytes, owner)) = incus::pull_file(project, name, SHARED)? else {
        return Ok(false);
    };
    let cleaned = without_obsolete(&bytes);
    if cleaned == bytes {
        return Ok(false);
    }
    incus::push_file_changed(
        project,
        name,
        SHARED,
        owner.uid,
        owner.gid,
        &owner.mode,
        &cleaned,
    )
}

fn without_obsolete(bytes: &[u8]) -> Vec<u8> {
    bytes
        .split_inclusive(|&b| b == b'\n')
        .filter(|line| {
            let Some((key, value)) = std::str::from_utf8(line)
                .ok()
                .and_then(|s| s.split_once('='))
            else {
                return true;
            };
            let value = value.split(';').next().unwrap_or_default().trim();
            key.trim() != "auto_prepend_file" || value.trim_matches(['\'', '"']) != OBSOLETE
        })
        .flatten()
        .copied()
        .collect()
}

/// The create/deploy pipeline owns the restart and port check.
pub(super) fn start(
    prefix: &str,
    project: &str,
    name: &str,
    web: &Web,
    start_units: impl FnOnce(bool) -> Result<(), String>,
) -> Result<(), String> {
    let mut guest = Container {
        project,
        name,
        running: true,
    };
    reconcile(
        &mut guest,
        prefix,
        web.root.is_some(),
        &Release::pinned(prefix),
        |_, changed| start_units(changed),
    )
    .map(drop)
}

/// Called under the Instance lock, only for development projects.
pub(in crate::executor) fn existing(
    prefix: &str,
    project: &str,
    name: &str,
    running: bool,
) -> Result<bool, String> {
    if !name
        .strip_prefix("instance-")
        .is_some_and(|s| s.parse::<u64>().is_ok())
    {
        return Ok(false);
    }
    let cleaned = clean_shared(project, name)?;
    let mut guest = Container {
        project,
        name,
        running,
    };
    let Some(config) = guest.read(&format!("/etc/{prefix}/frankenphp.Caddyfile"))? else {
        return Ok(cleaned);
    };
    let classic = classic_web(&String::from_utf8_lossy(&config));
    let changed = reconcile(
        &mut guest,
        prefix,
        classic,
        &Release::pinned(prefix),
        |guest, changed| {
            if running && (changed || cleaned) {
                guest.systemctl(&["daemon-reload"])?;
                guest.systemctl(&["try-restart", "--", &format!("{prefix}-frankenphp.service")])?;
            }
            Ok(())
        },
    )?;
    Ok(cleaned || changed)
}

fn classic_web(config: &str) -> bool {
    config.starts_with("# Managed by Orbit.\n")
        && config.contains(super::render::DEV_SERVER_PATH)
        && config.lines().any(|line| line.trim() == "frankenphp")
        && config.lines().any(|line| line.trim() == "php_server")
        && !config
            .lines()
            .any(|line| line.split_whitespace().next() == Some("worker"))
}

struct Release<'a> {
    source: PathBuf,
    digest: &'a str,
}

impl Release<'static> {
    fn pinned(prefix: &str) -> Self {
        Self {
            source: cache(prefix).into(),
            digest: PIN.sha256,
        }
    }
}

impl Release<'_> {
    fn matches(&self, bytes: &[u8]) -> bool {
        format!("{:x}", Sha256::digest(bytes)) == self.digest
    }

    fn cached(&self) -> Result<Vec<u8>, String> {
        let bytes = std::fs::read(&self.source).map_err(|e| e.to_string())?;
        if !self.matches(&bytes) {
            return Err("checksum mismatch".into());
        }
        Ok(bytes)
    }
}

fn reconcile<G: Guest>(
    guest: &mut G,
    prefix: &str,
    classic: bool,
    release: &Release<'_>,
    activate: impl FnOnce(&mut G, bool) -> Result<(), String>,
) -> Result<bool, String> {
    let unit = format!("{prefix}-frankenphp.service");
    let path = format!("/etc/systemd/system/{unit}.d/50-php-data-bridge.conf");
    let old = guest.read(&path)?;
    if old
        .as_ref()
        .is_some_and(|bytes| !bytes.starts_with(MARKER.as_bytes()))
    {
        return Err("unmanaged PHP bridge drop-in".into());
    }
    // Never shadow an application's primary ini with PHPRC.
    let enabled = classic
        && guest.read("/etc/orbit/php/php-frankenphp.ini")?.is_none()
        && guest.read("/etc/orbit/php/php.ini")?.is_none();
    let mut repaired = false;
    let desired = if enabled {
        let archive = format!(
            "/etc/{prefix}/php-data-bridge/{VERSION}-{}.tar.gz",
            release.digest
        );
        let config = activation(&archive, release.digest);
        match release.cached() {
            Ok(bytes) => {
                repaired = guest.publish(&archive, &bytes)?;
                Some(config)
            }
            Err(error) => {
                // The old agent may have applied app-dev before the binary swap.
                // Keep only an already selected, independently verified guest release.
                tracing::warn!(%error, "PHP Data Bridge cache drift, converge app-dev to repair");
                let keep = old.as_deref() == Some(config.as_bytes())
                    && guest
                        .read(&archive)?
                        .is_some_and(|bytes| release.matches(&bytes));
                keep.then_some(config)
            }
        }
    } else {
        None
    };
    if desired.as_ref().map(String::as_bytes) == old.as_deref() {
        activate(guest, false)?;
        return Ok(repaired);
    }

    // Only the drop-in selects a release. Keep the previous archive available
    // for the running service and for rollback, including a same-version repin.
    let publish = |guest: &mut G, config: Option<&[u8]>| match config {
        Some(bytes) => guest.publish(&path, bytes).map(drop),
        None => guest.remove(&path),
    };
    let was_active = guest.active(&unit)?;
    publish(guest, desired.as_ref().map(String::as_bytes))?;
    if let Err(error) = activate(guest, true) {
        let rollback = publish(guest, old.as_deref()).and_then(|()| {
            guest.systemctl(&["daemon-reload"])?;
            let action = if was_active { "restart" } else { "try-restart" };
            guest.systemctl(&[action, "--", &unit])
        });
        return Err(match rollback {
            Ok(()) => format!("activate PHP Data Bridge: {error}, previous settings restored"),
            Err(reason) => format!("activate PHP Data Bridge: {error}, rollback: {reason}"),
        });
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, fs};

    #[derive(Default)]
    struct Fake {
        files: BTreeMap<String, Vec<u8>>,
        changes: Vec<String>,
        fail_systemctl: bool,
    }

    impl Guest for Fake {
        fn read(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(self.files.get(path).cloned())
        }

        fn publish(&mut self, path: &str, bytes: &[u8]) -> Result<bool, String> {
            if self.files.get(path).is_some_and(|held| held == bytes) {
                return Ok(false);
            }
            self.files.insert(path.into(), bytes.to_vec());
            self.changes.push(path.into());
            Ok(true)
        }

        fn remove(&mut self, path: &str) -> Result<(), String> {
            self.files.remove(path);
            self.changes.push(format!("remove {path}"));
            Ok(())
        }

        fn active(&self, _: &str) -> Result<bool, String> {
            Ok(true)
        }

        fn systemctl(&mut self, args: &[&str]) -> Result<(), String> {
            self.changes.push(args.join(" "));
            if self.fail_systemctl {
                return Err("reload refused".into());
            }
            Ok(())
        }
    }

    #[test]
    fn only_a_managed_classic_php_site_is_eligible() {
        use super::super::render::{Mode, web_config};
        let mut web = Web {
            root: Some("/srv/workspace/public".into()),
            application: "/srv/workspace".into(),
            serve: crate::executor::instance::render::Serve::Php,
        };
        let config = web_config(&web, "10.0.0.1", Mode::Development).unwrap();
        assert!(classic_web(&config));
        assert!(!classic_web(&config.replace(
            "php_server {",
            "php_server {\n            worker index.php"
        )));
        assert!(!classic_web(
            &web_config(&web, "10.0.0.1", Mode::Production).unwrap()
        ));
        web.root = None;
        assert!(!classic_web(
            &web_config(&web, "10.0.0.1", Mode::Development).unwrap()
        ));
    }

    #[test]
    fn removes_only_orbits_stale_prepend() {
        let app =
            "memory_limit = 1G\r\nauto_prepend_file = /app/start.php\n; auto_prepend_file = keep\n";
        let ini = format!("{app}auto_prepend_file = {OBSOLETE}\nzend.exception_ignore_args = 1");
        assert_eq!(
            without_obsolete(ini.as_bytes()),
            format!("{app}zend.exception_ignore_args = 1").as_bytes()
        );
        assert_eq!(without_obsolete(app.as_bytes()), app.as_bytes());
    }

    #[test]
    fn upgrade_without_new_role_apply_still_starts_web_units() {
        // The old agent converged before the swap, so the new pin is not cached yet.
        let dir = tempfile::tempdir().unwrap();
        let data = b"fixture";
        let digest = format!("{:x}", Sha256::digest(data));
        let release = Release {
            source: dir.path().join("archive"),
            digest: &digest,
        };
        let mut guest = Fake::default();
        let start = |g: &mut Fake| {
            reconcile(g, "test", true, &release, |g, changed| {
                g.changes.push(format!("start changed={changed}"));
                Ok(())
            })
        };
        assert!(!start(&mut guest).unwrap());
        fs::create_dir(&release.source).unwrap(); // read fails even as root
        assert!(!start(&mut guest).unwrap());
        fs::remove_dir(&release.source).unwrap();
        fs::write(&release.source, b"wrong digest").unwrap();
        assert!(!start(&mut guest).unwrap());
        assert_eq!(guest.changes, ["start changed=false"; 3]);
        assert!(guest.files.is_empty());
        let error = reconcile(&mut guest, "test", true, &release, |_, _| {
            Err("port closed".into())
        });
        assert_eq!(error.unwrap_err(), "port closed");

        fs::write(&release.source, data).unwrap();
        assert!(start(&mut guest).unwrap());
        assert_eq!(guest.changes.last().unwrap(), "start changed=true");
        assert!(!start(&mut guest).unwrap());
    }

    #[test]
    fn verifies_before_activation_repairs_same_version_and_yields_to_app_ini() {
        let dir = tempfile::tempdir().unwrap();
        let data = b"fixture";
        let digest = format!("{:x}", Sha256::digest(data));
        let release = Release {
            source: dir.path().join("archive"),
            digest: &digest,
        };
        let mut guest = Fake::default();
        let apply = |g: &mut Fake| {
            reconcile(g, "test", true, &release, |g, changed| {
                if changed {
                    g.changes.push("activate".into());
                }
                Ok(())
            })
        };
        fs::write(&release.source, data).unwrap();
        assert!(apply(&mut guest).unwrap());
        let archive = guest.changes[0].clone();
        let config = guest.changes[1].clone();
        assert!(archive.ends_with(".tar.gz") && config.ends_with(".conf"));
        assert_eq!(guest.changes[2], "activate");
        guest.changes.clear();
        assert!(!apply(&mut guest).unwrap());
        assert!(guest.changes.is_empty());
        fs::remove_file(&release.source).unwrap();
        assert!(!apply(&mut guest).unwrap());
        fs::write(&release.source, b"bad").unwrap();
        assert!(!apply(&mut guest).unwrap());
        assert!(guest.changes.is_empty());
        assert_eq!(guest.files[&archive], data);
        guest.files.insert(archive.clone(), b"broken".to_vec());
        assert!(apply(&mut guest).unwrap());
        assert!(!guest.files.contains_key(&config));
        assert_eq!(guest.files[&archive], b"broken");
        fs::write(&release.source, data).unwrap();
        assert!(apply(&mut guest).unwrap());
        guest.changes.clear();
        guest.files.insert(archive.clone(), b"broken".to_vec());
        assert!(apply(&mut guest).unwrap());
        guest.files.remove(&archive);
        assert!(apply(&mut guest).unwrap());
        assert_eq!(guest.changes, [archive.clone(), archive.clone()]);
        assert_eq!(guest.files[&archive], data);
        guest.files.insert(
            "/etc/orbit/php/php.ini".into(),
            b"auto_prepend_file=/app/bootstrap.php".to_vec(),
        );
        assert!(apply(&mut guest).unwrap());
        assert!(!guest.files.contains_key(&config));
    }

    #[test]
    fn failed_activation_restores_the_exact_previous_selection() {
        let dir = tempfile::tempdir().unwrap();
        let mut guest = Fake::default();
        let source = dir.path().join("archive");
        let deploy = |g: &mut Fake, data: &[u8], fail| {
            fs::write(&source, data).unwrap();
            let digest = format!("{:x}", Sha256::digest(data));
            let release = Release {
                source: source.clone(),
                digest: &digest,
            };
            reconcile(g, "test", true, &release, |_, _| {
                if fail {
                    Err("restart refused".into())
                } else {
                    Ok(())
                }
            })
        };
        assert!(deploy(&mut guest, b"first", true).is_err());
        assert!(!guest.files.keys().any(|p| p.ends_with(".conf")));
        deploy(&mut guest, b"first", false).unwrap();
        let previous = guest.files.clone();
        assert!(
            deploy(&mut guest, b"second", true)
                .unwrap_err()
                .contains("restored")
        );
        assert!(
            previous
                .iter()
                .all(|(path, data)| guest.files[path] == *data)
        );
        assert_eq!(
            guest.changes.last().unwrap(),
            "restart -- test-frankenphp.service"
        );
        assert!(!deploy(&mut guest, b"first", false).unwrap());

        // Both archives are present. Cache loss must never select the staged second
        // release, even if deactivation and then the rollback reload both fail.
        fs::remove_file(&source).unwrap();
        let second = Release {
            source,
            digest: &format!("{:x}", Sha256::digest(b"second")),
        };
        guest.fail_systemctl = true;
        let error = reconcile(&mut guest, "test", true, &second, |g, changed| {
            assert!(changed);
            assert!(!g.files.keys().any(|p| p.ends_with(".conf")));
            Err("restart refused".into())
        })
        .unwrap_err();
        assert!(error.contains("restart refused") && error.contains("rollback: reload refused"));
        assert!(
            previous
                .iter()
                .all(|(path, data)| guest.files[path] == *data)
        );
    }
}
