//! Builds the cache that a development default passes to copies in its seed snapshot.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use orbit_incus::{FileKind, FileOwner, FilePath, Local, LocalCommand};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::{AGENT_UID, APP_GID, WORKSPACE, incus};
use crate::executor::roles::{Settings, instances, pins, runtime};

// Set by Incus backup preparation, and retained across deploys and transfers.
const ADOPTED_SEED: &str = "user.orbit.seed-archive";
const BUILD_LIMIT: Duration = Duration::from_secs(600);
const FILE_LIMIT: Duration = Duration::from_secs(30);
const SCAN_LIMIT: Duration = Duration::from_secs(120);
const HOME: &str = "/home/agent";
const CACHE: &str = "/home/agent/.cache";
const PRIORITY: &[&str] = &["/usr/bin/nice", "-n", "19", "/usr/bin/ionice", "-c", "3"];

/// Source classification from the Gateway's Project type. A monorepo can have a PHP root or application.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Policy {
    #[default]
    Skip,
    Php,
    Composer,
}

/// A warm index whose seed still needs to be published.
#[derive(Debug)]
pub(super) struct Pending(pub(super) String);

pub(super) fn index(
    settings: &Settings,
    project: &str,
    name: &str,
    application: &str,
    policy: Policy,
) -> Result<Option<Pending>, String> {
    let guest = Container {
        local: Local::default(),
        project,
        name,
        application,
    };
    // The index is built with the PHP minor the container runs; a container without PHP has none.
    let selection = super::selection(project, name)?;
    let Some(minor) = selection.php.as_deref() else {
        return Ok(None);
    };
    let php = format!("{}/php", runtime::php_bin(&runtime::root(settings), minor));
    let build = pins::php(minor).map_or(minor, |m| m.version);
    let phpactor = runtime::phpactor(settings);
    ensure(
        &guest,
        application,
        policy,
        &Php {
            binary: &php,
            build,
        },
        &phpactor,
        &instances::path_for(settings, &selection),
    )
}

pub(super) fn seeded(project: &str, name: &str, pending: Pending) -> Result<(), String> {
    let path = FilePath::new(project, name, &pending.0).map_err(|error| error.code.to_owned())?;
    Local::default()
        .delete_file(path, Instant::now() + FILE_LIMIT)
        .map(drop)
        .map_err(|error| error.code.into())
}

trait Guest {
    fn config(&self) -> Result<BTreeMap<String, String>, String>;
    fn regular_file(&self, path: &str) -> Result<bool, String>;
    fn fingerprint(&self, path: &str) -> Result<Option<Vec<u8>>, String>;
    fn remove(&self, path: &str) -> Result<(), String>;
    fn save(&self, path: &str, digest: &[u8]) -> Result<(), String>;
    fn exec(
        &self,
        argv: &[&str],
        stdin: Option<&[u8]>,
        deadline: Instant,
        max_output: usize,
    ) -> Result<Vec<u8>, String>;
}

struct Container<'a> {
    local: Local,
    project: &'a str,
    name: &'a str,
    application: &'a str,
}

impl Container<'_> {
    fn file<'a>(&'a self, path: &'a str) -> Result<FilePath<'a>, String> {
        FilePath::new(self.project, self.name, path).map_err(|error| error.code.into())
    }
}

impl Guest for Container<'_> {
    fn config(&self) -> Result<BTreeMap<String, String>, String> {
        incus::instance(self.project, self.name)
            .map_err(|_| "could not read seed adoption metadata".to_owned())?
            .map(|instance| instance.config)
            .ok_or_else(|| "the container is missing".into())
    }

    fn regular_file(&self, path: &str) -> Result<bool, String> {
        self.local
            .stat_file(self.file(path)?, Instant::now() + FILE_LIMIT)
            .map(|info| info.is_some_and(|info| info.kind == FileKind::File))
            .map_err(|error| error.code.into())
    }

    fn fingerprint(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
        let mut bytes = [0; 64];
        let mut destination = bytes.as_mut_slice();
        let present = self
            .local
            .get_file(
                self.file(path)?,
                &mut destination,
                Instant::now() + FILE_LIMIT,
            )
            .map_err(|error| error.code.to_owned())?;
        let length = 64 - destination.len();
        Ok(present.map(|_| bytes[..length].to_vec()))
    }

    fn remove(&self, path: &str) -> Result<(), String> {
        self.local
            .delete_file(self.file(path)?, Instant::now() + FILE_LIMIT)
            .map(drop)
            .map_err(|error| error.code.into())
    }

    fn save(&self, path: &str, digest: &[u8]) -> Result<(), String> {
        let owner = FileOwner {
            uid: AGENT_UID,
            gid: APP_GID,
            mode: 0o600,
        };
        self.local
            .put_file(
                self.file(path)?,
                owner,
                digest.len() as u64,
                digest,
                Instant::now() + FILE_LIMIT,
            )
            .map_err(|error| error.code.into())
    }

    fn exec(
        &self,
        argv: &[&str],
        stdin: Option<&[u8]>,
        deadline: Instant,
        max_output: usize,
    ) -> Result<Vec<u8>, String> {
        let argv = orbit_host::strings(argv);
        let command = LocalCommand {
            argv: &argv,
            uid: AGENT_UID,
            gid: APP_GID,
            cwd: self.application,
            stdin,
            max_output,
        };
        let result = self
            .local
            .exec(self.project, self.name, &command, deadline)
            .map_err(|error| error.code.to_owned())?;
        if result.code != 0 {
            // Phpactor and source tools can print project data. Keep their output out of logs.
            return Err(format!("{} exited with {}", argv[0], result.code));
        }
        Ok(result.stdout)
    }
}

/// The PHP an index is built with: its binary and the patch release it is, which the index's fingerprint names.
struct Php<'a> {
    binary: &'a str,
    build: &'a str,
}

fn ensure(
    guest: &impl Guest,
    application: &str,
    policy: Policy,
    php: &Php<'_>,
    phpactor: &str,
    path: &str,
) -> Result<Option<Pending>, String> {
    if policy == Policy::Skip || guest.config()?.contains_key(ADOPTED_SEED) {
        return Ok(None);
    }
    if policy == Policy::Composer
        && !guest.regular_file(&format!("{WORKSPACE}/composer.json"))?
        && (application == WORKSPACE
            || !guest.regular_file(&format!("{application}/composer.json"))?)
    {
        return Ok(None);
    }

    let index = index_dir(guest, application)?;
    let marker = format!("{index}/.orbit-fingerprint");
    let pending = Pending(format!("{index}/.orbit-pending-seed"));
    let digest = source_fingerprint(guest, application, php.build)?;
    if guest.fingerprint(&marker)?.as_deref() == Some(digest.as_bytes()) {
        return Ok(guest.regular_file(&pending.0)?.then_some(pending));
    }

    guest.remove(&marker)?;
    let home = format!("HOME={HOME}");
    let cache = format!("XDG_CACHE_HOME={CACHE}");
    let path = format!("PATH={path}");
    let mut argv = PRIORITY.to_vec();
    argv.extend([
        "/usr/bin/env",
        "-i",
        &home,
        &cache,
        "USER=agent",
        "LOGNAME=agent",
        &path,
        php.binary,
        phpactor,
        "index:build",
        "--reset",
        "--no-interaction",
        "--quiet",
        // Keep the managed cache at Phpactor's default location. One worker lets Incus kill the entire build.
        r#"--config-extra={"indexer.index_path":"%cache%/index/%project_id%","indexer.parallel_workers":1}"#,
    ]);
    guest.exec(&argv, None, Instant::now() + BUILD_LIMIT, 64 * 1024)?;
    // Publish the fingerprint only after recording that the next seed needs to carry this index.
    guest.save(&pending.0, b"")?;
    guest.save(&marker, digest.as_bytes())?;
    Ok(Some(pending))
}

fn index_dir(guest: &impl Guest, application: &str) -> Result<String, String> {
    // Phpactor names its default index after the application's basename and the first six MD5 digits of its path.
    let path_hash = guest.exec(
        &["/usr/bin/md5sum"],
        Some(application.as_bytes()),
        Instant::now() + FILE_LIMIT,
        128,
    )?;
    let project_id = path_hash
        .get(..6)
        .and_then(|hex| std::str::from_utf8(hex).ok())
        .filter(|hex| hex.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("could not derive the Phpactor project ID")?;
    let name = application
        .rsplit('/')
        .next()
        .ok_or("invalid application path")?;
    Ok(format!("{CACHE}/phpactor/index/{name}-{project_id}"))
}

fn source_fingerprint(
    guest: &impl Guest,
    application: &str,
    php_build: &str,
) -> Result<String, String> {
    // Hash the PHP files on disk, including generated files and Composer dependencies. GNU sha256sum emits NUL
    // delimiters so unusual filenames and different directory enumeration orders still produce a stable digest.
    let mut argv = PRIORITY.to_vec();
    argv.extend([
        "/usr/bin/find",
        ".",
        "-name",
        ".git",
        "-prune",
        "-o",
        "-type",
        "f",
        "(",
        "-name",
        "*.php",
        "-o",
        "-name",
        "*.phar",
        "-o",
        "-name",
        "composer.json",
        "-o",
        "-name",
        "composer.lock",
        "-o",
        "-name",
        ".phpactor*",
        "-o",
        "-path",
        "*/.phpactor/*",
        "-o",
        "-name",
        ".gitignore",
        ")",
        "-exec",
        "/usr/bin/sha256sum",
        "--zero",
        "--",
        "{}",
        "+",
    ]);
    let files = guest.exec(&argv, None, Instant::now() + SCAN_LIMIT, 16 * 1024 * 1024)?;
    let mut entries: Vec<_> = files.split(|byte| *byte == 0).collect();
    entries.sort_unstable();
    let mut digest = Sha256::new();
    for part in [application, runtime::PHPACTOR.sha256, php_build] {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    for entry in entries {
        digest.update(entry);
        digest.update([0]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;

    const MARKER: &str = "/home/agent/.cache/phpactor/index/workspace-123abc/.orbit-fingerprint";
    const PENDING: &str = "/home/agent/.cache/phpactor/index/workspace-123abc/.orbit-pending-seed";

    #[derive(Default)]
    struct Fake {
        config: BTreeMap<String, String>,
        composer: bool,
        files: Vec<u8>,
        marker: RefCell<Option<Vec<u8>>>,
        pending: Cell<bool>,
        calls: RefCell<Vec<&'static str>>,
        build_limit: Cell<Duration>,
        build_error: Option<&'static str>,
    }

    impl Guest for Fake {
        fn config(&self) -> Result<BTreeMap<String, String>, String> {
            self.calls.borrow_mut().push("config");
            Ok(self.config.clone())
        }

        fn regular_file(&self, path: &str) -> Result<bool, String> {
            if path == PENDING {
                self.calls.borrow_mut().push("pending");
                return Ok(self.pending.get());
            }
            assert_eq!(path, "/srv/workspace/composer.json");
            self.calls.borrow_mut().push("composer");
            Ok(self.composer)
        }

        fn fingerprint(&self, path: &str) -> Result<Option<Vec<u8>>, String> {
            assert_eq!(path, MARKER);
            self.calls.borrow_mut().push("fingerprint");
            Ok(self.marker.borrow().clone())
        }

        fn remove(&self, path: &str) -> Result<(), String> {
            assert_eq!(path, MARKER);
            self.calls.borrow_mut().push("remove");
            self.marker.replace(None);
            Ok(())
        }

        fn save(&self, path: &str, digest: &[u8]) -> Result<(), String> {
            if path == PENDING {
                self.calls.borrow_mut().push("stage");
                self.pending.set(true);
                return Ok(());
            }
            assert_eq!(path, MARKER);
            self.calls.borrow_mut().push("save");
            self.marker.replace(Some(digest.to_vec()));
            Ok(())
        }

        fn exec(
            &self,
            argv: &[&str],
            stdin: Option<&[u8]>,
            deadline: Instant,
            _max_output: usize,
        ) -> Result<Vec<u8>, String> {
            if argv == ["/usr/bin/md5sum"] {
                assert_eq!(stdin, Some(WORKSPACE.as_bytes()));
                return Ok(b"123abc087fdaed30332fae59feba34dd  -\n".to_vec());
            }
            assert_eq!(
                &argv[..6],
                &["/usr/bin/nice", "-n", "19", "/usr/bin/ionice", "-c", "3"]
            );
            if argv.contains(&"/usr/bin/find") {
                self.calls.borrow_mut().push("scan");
                return Ok(self.files.clone());
            }
            assert!(
                argv.windows(3)
                    .any(|args| args == ["/runtime/php", "/runtime/phpactor.phar", "index:build"])
            );
            assert!(stdin.is_none());
            self.calls.borrow_mut().push("build");
            self.build_limit
                .set(deadline.saturating_duration_since(Instant::now()));
            match self.build_error {
                Some(error) => Err(error.into()),
                None => Ok(Vec::new()),
            }
        }
    }

    fn ensure_index(guest: &Fake, policy: Policy) -> Result<Option<Pending>, String> {
        ensure(
            guest,
            WORKSPACE,
            policy,
            &Php {
                binary: "/runtime/php",
                build: "8.5.13",
            },
            "/runtime/phpactor.phar",
            "/runtime:/usr/bin",
        )
    }

    #[test]
    fn an_unchanged_source_fingerprint_skips_the_build() {
        let mut guest = Fake {
            files: b"hash-b  ./b.php\0hash-a  ./a.php\0".to_vec(),
            ..Fake::default()
        };
        assert!(ensure_index(&guest, Policy::Php).unwrap().is_some());
        assert_eq!(
            *guest.calls.borrow(),
            [
                "config",
                "scan",
                "fingerprint",
                "remove",
                "build",
                "stage",
                "save"
            ]
        );
        assert_eq!(guest.marker.borrow().as_ref().unwrap().len(), 64);

        guest.calls.get_mut().clear();
        guest.files = b"hash-a  ./a.php\0hash-b  ./b.php\0".to_vec();
        assert!(
            ensure_index(&guest, Policy::Php).unwrap().is_some(),
            "resume publishing the seed without rebuilding"
        );
        guest.pending.set(false);
        assert!(ensure_index(&guest, Policy::Php).unwrap().is_none());
        assert_eq!(
            *guest.calls.borrow(),
            ["config", "scan", "fingerprint", "pending"].repeat(2)
        );

        guest.files = b"hash-a  ./a.php\0changed  ./b.php\0".to_vec();
        assert!(ensure_index(&guest, Policy::Php).unwrap().is_some());
    }

    #[test]
    fn the_index_exec_receives_a_killing_deadline_of_600_seconds() {
        let guest = Fake {
            marker: RefCell::new(Some(b"old-fingerprint".to_vec())),
            build_error: Some("incus.operation_timeout"),
            ..Fake::default()
        };
        assert_eq!(
            ensure_index(&guest, Policy::Php).unwrap_err(),
            "incus.operation_timeout"
        );
        assert!(
            (Duration::from_secs(599)..=Duration::from_secs(600))
                .contains(&guest.build_limit.get())
        );
        assert!(
            guest.marker.borrow().is_none(),
            "a timeout must leave no success fingerprint"
        );
        assert!(!guest.calls.borrow().contains(&"save"));
    }

    #[test]
    fn the_durable_adoption_marker_preserves_the_existing_index() {
        let guest = Fake {
            config: BTreeMap::from([(ADOPTED_SEED.into(), "archive-digest".into())]),
            marker: RefCell::new(Some(b"adopted-fingerprint".to_vec())),
            ..Fake::default()
        };
        assert!(ensure_index(&guest, Policy::Php).unwrap().is_none());
        assert_eq!(*guest.calls.borrow(), ["config"]);
        assert_eq!(
            guest.marker.borrow().as_deref(),
            Some(b"adopted-fingerprint".as_slice())
        );
    }

    #[test]
    fn non_php_projects_and_monorepos_without_composer_do_not_scan_or_index() {
        let mut guest = Fake::default();
        assert!(ensure_index(&guest, Policy::Skip).unwrap().is_none());
        assert!(guest.calls.borrow().is_empty());
        assert!(ensure_index(&guest, Policy::Composer).unwrap().is_none());
        assert_eq!(*guest.calls.borrow(), ["config", "composer"]);
        guest.composer = true;
        assert!(ensure_index(&guest, Policy::Composer).unwrap().is_some());
    }
}
