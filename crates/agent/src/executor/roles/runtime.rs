//! The runtime folder: static PHP (with FrankenPHP), Composer, Phpactor, Node.js and Vite+ (`vp`).
//!
//! Layout:
//! - `<root>/<version>/{php/<php>/bin/{php,frankenphp},composer/composer.phar,phpactor/phpactor.phar,node/node-v<node>-linux-x64/...,vite-plus/vp,vite-plus-home,bin/{composer,node,npm,npx,vp}}`
//! - `<root>/vite-plus/<vp-home-id>` (the read-only Vite+ home that `vite-plus-home` links to)
//! - `<root>/current` pointing at `<version>`
//!
//! Development Instances mount the node's folder read-only at the same path, so `node:converge` gives them a new
//! version by flipping `current`. Production releases never mount it: the release image carries its own copy of the
//! version it was built with ([`super::instances::ImageBuild`]), so a converge never changes the runtime under a release
//! or a retained one.
//!
//! The Vite+ home comes from the pinned `vp` release archive alone: `vp` installs its `vite-plus` package from the
//! `vp-install-lock.yaml` inside that archive, with the pnpm version the binary pins and the pinned Node, and every
//! package is checked against the lock's integrity hash. No host npm and no lock file of our own.
//!
//! A version names its pins, so a new pin builds a new version beside the old one and `current` flips to it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use orbit_host::System;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::{Owned, Settings, Step, fetch, pins, script};

const BUILD: &str = include_str!("../../../../../node/scripts/runtime-build.sh");

/// Phpactor 2026.11.22.0, installed as a PHAR and run with the pinned PHP.
pub(in crate::executor) const PHPACTOR: pins::Artifact = pins::Artifact {
    url: "https://github.com/phpactor/phpactor/releases/download/2026.11.22.0/phpactor.phar",
    sha256: "1ae84e18348754a94ad28b14d3ec341aded0d2c082be61e155bc33fc42690659",
};

/// Development Instances (`app-dev`) or production releases (`app-prod`). Names the container host's project and pool;
/// both build their runtime from the same folder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Flavor {
    #[default]
    Development,
    Production,
}

/// `/opt/<prefix>-runtime`.
pub fn root(s: &Settings) -> String {
    format!("/opt/{}-runtime", s.prefix)
}

fn short_digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update(part.as_bytes());
        hash.update(b"\n");
    }
    let digest = hash.finalize();
    digest[..6].iter().map(|b| format!("{b:02x}")).collect()
}

/// The folder version: 12 hex characters of the SHA-256 of every pinned part in the folder.
pub fn version() -> String {
    short_digest(&[
        pins::STATIC_PHP.sha256,
        pins::COMPOSER.sha256,
        PHPACTOR.sha256,
        pins::NODE.sha256,
        pins::VP_CLI.sha256,
    ])
}

/// The Phpactor PHAR inside a development container's read-only runtime mount.
pub(in crate::executor) fn phpactor(s: &Settings) -> String {
    format!("{}/current/phpactor/phpactor.phar", root(s))
}

/// The Vite+ home's folder name under `<root>/vite-plus/`: 12 hex characters of the SHA-256 of the `vp` release (which
/// carries the lock of its `vite-plus` package) and the Node release.
pub fn vite_plus_home_id() -> String {
    short_digest(&[pins::VP_CLI.sha256, pins::NODE.sha256])
}

/// `<root>/vite-plus/<vp-home-id>`, the read-only Vite+ home of the current version.
pub fn vite_plus_home(s: &Settings) -> String {
    format!("{}/vite-plus/{}", root(s), vite_plus_home_id())
}

fn cache(s: &Settings) -> String {
    format!("{}/runtime-parts", s.cache())
}

fn cached(s: &Settings, sha256: &str) -> String {
    format!("{}/{sha256}", cache(s))
}

fn current_cache_files() -> Vec<String> {
    vec![
        pins::STATIC_PHP.sha256.into(),
        pins::COMPOSER.sha256.into(),
        pins::NODE.sha256.into(),
        pins::VP_CLI.sha256.into(),
    ]
}

pub fn install(s: &Settings) -> Vec<Step> {
    let root = root(s);
    let current = version();
    let cache_dir = cache(s);
    let php = cached(s, pins::STATIC_PHP.sha256);
    let composer = cached(s, pins::COMPOSER.sha256);
    let node = cached(s, pins::NODE.sha256);
    let vp_cli = cached(s, pins::VP_CLI.sha256);
    vec![
        Step::Packages(vec![
            "ca-certificates".into(),
            "curl".into(),
            "xz-utils".into(),
        ]),
        fetch(&pins::STATIC_PHP, php.clone()),
        fetch(&pins::COMPOSER, composer.clone()),
        fetch(&pins::NODE, node.clone()),
        fetch(&pins::VP_CLI, vp_cli.clone()),
        Step::Dir(Owned::root(cache_dir.clone(), 0o755)),
        script(
            "runtime-build",
            BUILD,
            vec![
                root.clone(),
                current.clone(),
                php,
                pins::PHP_VERSION.into(),
                composer,
                node,
                pins::NODE_VERSION.into(),
                vp_cli,
                pins::VITE_PLUS_VERSION.into(),
                vite_plus_home_id(),
            ],
        ),
        fetch(
            &PHPACTOR,
            format!("{root}/{current}/phpactor/phpactor.phar"),
        ),
        Step::RuntimeCheck {
            version_dir: format!("{root}/{current}"),
        },
        Step::Link {
            path: format!("{root}/current"),
            target: current.clone(),
        },
        Step::RuntimePrune {
            root,
            current,
            cache_dir,
            keep_cache_files: current_cache_files(),
        },
    ]
}

const PHP_DEFINITION: &str = include_str!("../../../../../tools/static-php/definition.json");
const MBREGEX_PROBE: &str =
    r#"exit(function_exists('mb_split') && mb_split('\s+', 'a  b') === ['a', 'b'] ? 0 : 1);"#;

#[derive(Deserialize)]
struct PhpBuild {
    without: Vec<String>,
    cli_extensions: Vec<String>,
    versions: BTreeMap<String, PhpRelease>,
}

#[derive(Deserialize)]
struct PhpRelease {
    extensions: Vec<String>,
    #[cfg(test)]
    url: String,
}

enum RuntimeFile {
    Executable,
    Data,
}

fn check_regular(path: &Path, file: RuntimeFile) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("runtime layout: {}: {error}", path.display()))?;
    if !metadata.is_file()
        || (matches!(file, RuntimeFile::Executable) && metadata.permissions().mode() & 0o111 == 0)
    {
        return Err(format!(
            "runtime layout: {} is not a usable file",
            path.display()
        ));
    }
    Ok(())
}

fn modules(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Checks the built PHP layout and required modules before the runtime is switched.
pub(super) fn verify_tree(dir: &Path, system: &impl System) -> Result<(), String> {
    let build: PhpBuild = serde_json::from_str(PHP_DEFINITION)
        .map_err(|error| format!("static PHP definition: {error}"))?;
    let release = build
        .versions
        .get(pins::PHP_VERSION)
        .ok_or("runtime PHP pin has no static PHP definition")?;
    let php_root = dir.join("php").join(pins::PHP_VERSION);
    let php = php_root.join("bin/php");
    check_regular(&php, RuntimeFile::Executable)?;
    check_regular(&php_root.join("bin/frankenphp"), RuntimeFile::Executable)?;
    check_regular(&dir.join("composer/composer.phar"), RuntimeFile::Executable)?;
    check_regular(&dir.join("phpactor/phpactor.phar"), RuntimeFile::Data)?;
    let php = php.to_string_lossy();
    let run = |args: &[&str]| {
        let argv = std::iter::once(php.as_ref())
            .chain(args.iter().copied())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let output = system
            .exec(30, &argv, None)
            .map_err(|_| "cannot run the pinned PHP binary")?;
        if !output.success() {
            return Err("pinned PHP runtime check failed");
        }
        Ok(output.stdout())
    };

    let static_modules = modules(&run(&["-n", "-m"])?);
    let excluded =
        |module: &String| build.without.contains(module) || build.cli_extensions.contains(module);
    let mismatched = release
        .extensions
        .iter()
        .filter(|module| static_modules.contains(*module) == excluded(module))
        .collect::<Vec<_>>();
    if !mismatched.is_empty() {
        return Err(format!(
            "runtime PHP static module mismatch: {mismatched:?}"
        ));
    }
    for extension in &build.cli_extensions {
        let module = php_root.join("modules").join(format!("{extension}.so"));
        check_regular(&module, RuntimeFile::Data)?;
        let option = format!("extension={}", module.display());
        if !modules(&run(&["-n", "-d", &option, "-m"])?).contains(extension) {
            return Err(format!("runtime PHP cannot load CLI extension {extension}"));
        }
    }
    run(&["-n", "-r", MBREGEX_PROBE]).map_err(|_| "runtime PHP lacks working mb_split")?;
    Ok(())
}

pub fn uninstall(s: &Settings) -> Vec<Step> {
    vec![Step::Remove { path: root(s) }]
}

/// Removes the downloaded parts, once no runtime folder needs them.
pub fn uninstall_cache(s: &Settings) -> Vec<Step> {
    vec![Step::Remove { path: cache(s) }]
}

#[derive(Debug, Default, PartialEq, Eq)]
struct RuntimeRefs {
    versions: BTreeSet<String>,
    vp_home_ids: BTreeSet<String>,
}

impl RuntimeRefs {
    fn extend(&mut self, other: Self) {
        self.versions.extend(other.versions);
        self.vp_home_ids.extend(other.vp_home_ids);
    }

    fn record_path(&mut self, root: &Path, raw: &str) {
        let cleaned = raw.strip_suffix(" (deleted)").unwrap_or(raw);
        let Ok(rel) = Path::new(cleaned).strip_prefix(root) else {
            return;
        };
        let mut parts = rel.components().filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        });
        let Some(first) = parts.next() else {
            return;
        };
        if first == "vite-plus" {
            if let Some(id) = parts.next()
                && !id.starts_with('.')
            {
                self.vp_home_ids.insert(id.to_owned());
            }
        } else if first != "current" && !first.starts_with('.') {
            self.versions.insert(first.to_owned());
        }
    }
}

fn refs_from_exes(root: &Path, exes: &[PathBuf]) -> RuntimeRefs {
    let mut refs = RuntimeRefs::default();
    for exe in exes {
        if let Some(raw) = exe.to_str() {
            refs.record_path(root, raw);
        }
    }
    refs
}

fn refs_from_instances_json(root: &Path, instances: &[Value]) -> RuntimeRefs {
    let mut refs = RuntimeRefs::default();
    for instance in instances {
        for key in ["devices", "expanded_devices"] {
            let Some(devices) = instance.get(key).and_then(Value::as_object) else {
                continue;
            };
            for device in devices.values() {
                if device.get("type").and_then(Value::as_str) != Some("disk") {
                    continue;
                }
                if let Some(source) = device.get("source").and_then(Value::as_str) {
                    refs.record_path(root, source);
                }
            }
        }
        for key in ["config", "expanded_config"] {
            let Some(config) = instance.get(key).and_then(Value::as_object) else {
                continue;
            };
            for value in config.values().filter_map(Value::as_str) {
                for segment in value.split(':') {
                    refs.record_path(root, segment);
                }
            }
        }
    }
    refs
}

fn refs_from_incus_at(socket: &Path, root: &Path) -> Result<RuntimeRefs, String> {
    if !socket.exists() {
        return Ok(RuntimeRefs::default());
    }
    let Some(socket_str) = socket.to_str() else {
        return Err(format!(
            "incus socket path {} is not UTF-8",
            socket.display()
        ));
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let value = orbit_incus::Local::at(socket_str)
        .query::<Value>("/1.0/instances?all-projects=true&recursion=1", deadline)
        .map_err(|error| format!("{}: {}", error.code, error.detail))?;
    let instances = value
        .as_array()
        .ok_or_else(|| "unexpected non-array instances response from Incus".to_owned())?;
    Ok(refs_from_instances_json(root, instances))
}

fn linked_vp_home_id(version_dir: &Path) -> Option<String> {
    let target = fs::read_link(version_dir.join("vite-plus-home")).ok()?;
    if target.parent()?.file_name()?.to_str()? != "vite-plus" {
        return None;
    }
    target.file_name()?.to_str().map(str::to_owned)
}

fn prune_runtime_tree(
    root: &Path,
    current: &str,
    current_vp_home_id: &str,
    refs: &RuntimeRefs,
) -> bool {
    let mut keep_versions = refs.versions.clone();
    keep_versions.insert(current.to_owned());
    if let Ok(target) = fs::read_link(root.join("current"))
        && let Some(name) = target.file_name().and_then(|s| s.to_str())
    {
        keep_versions.insert(name.to_owned());
    }

    let mut changed = false;
    let mut retained_dirs = Vec::new();
    match fs::read_dir(root) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(error) => {
                        tracing::warn!(root = %root.display(), error = %error, "failed reading runtime directory entry");
                        continue;
                    }
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if !super::is_lower_hex_12(&name) {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.is_dir() {
                    continue;
                }
                if keep_versions.contains(&name) {
                    retained_dirs.push(path);
                    continue;
                }
                match fs::remove_dir_all(&path) {
                    Ok(()) => {
                        tracing::info!(version = %name, path = %path.display(), "pruned superseded runtime version");
                        changed = true;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(version = %name, path = %path.display(), error = %error, "failed to prune superseded runtime version");
                        retained_dirs.push(path);
                    }
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
        Err(error) => {
            tracing::warn!(root = %root.display(), error = %error, "failed to read runtime root for pruning");
            return false;
        }
    }

    let mut keep_vp_ids = refs.vp_home_ids.clone();
    keep_vp_ids.insert(current_vp_home_id.to_owned());
    for dir in &retained_dirs {
        if let Some(id) = linked_vp_home_id(dir) {
            keep_vp_ids.insert(id);
        }
    }

    let vp_root = root.join("vite-plus");
    match fs::read_dir(&vp_root) {
        Ok(entries) => {
            for entry in entries {
                let entry = match entry {
                    Ok(e) => e,
                    Err(error) => {
                        tracing::warn!(root = %vp_root.display(), error = %error, "failed reading vite-plus directory entry");
                        continue;
                    }
                };
                let name = entry.file_name().to_string_lossy().into_owned();
                if !super::is_lower_hex_12(&name) || keep_vp_ids.contains(&name) {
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
                        tracing::info!(id = %name, path = %path.display(), "pruned superseded vite-plus home");
                        changed = true;
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        tracing::warn!(id = %name, path = %path.display(), error = %error, "failed to prune superseded vite-plus home");
                    }
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(root = %vp_root.display(), error = %error, "failed to read vite-plus root for pruning");
        }
    }

    changed
}

fn prune_cache_dir(cache_dir: &Path, keep_files: &BTreeSet<String>) -> bool {
    let entries = match fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return false,
        Err(error) => {
            tracing::warn!(dir = %cache_dir.display(), error = %error, "failed to read runtime parts cache for pruning");
            return false;
        }
    };
    let mut changed = false;
    for entry in entries {
        let entry = match entry {
            Ok(e) => e,
            Err(error) => {
                tracing::warn!(dir = %cache_dir.display(), error = %error, "failed reading runtime parts cache entry");
                continue;
            }
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if keep_files.contains(&name) {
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
                tracing::info!(path = %path.display(), "pruned stale runtime cache artifact");
                changed = true;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(path = %path.display(), error = %error, "failed to prune stale runtime cache artifact");
            }
        }
    }
    changed
}

/// Best-effort pruning of superseded runtime versions, unreferenced Vite+ homes, and stale cached
/// downloads. Fails closed (skips pruning with a warning) if `/proc` or Incus instance references
/// cannot be read so live versions are never deleted on inspection errors.
pub(super) fn prune(
    root: &Path,
    current: &str,
    cache_dir: &Path,
    keep_cache_files: &[String],
) -> Result<bool, String> {
    prune_with(
        root,
        current,
        &vite_plus_home_id(),
        cache_dir,
        keep_cache_files,
        Path::new("/proc"),
        Path::new(orbit_incus::DEFAULT_SOCKET),
    )
}

fn prune_with(
    root: &Path,
    current: &str,
    current_vp_home_id: &str,
    cache_dir: &Path,
    keep_cache_files: &[String],
    proc_root: &Path,
    incus_socket: &Path,
) -> Result<bool, String> {
    let exes = match super::proc_exes(proc_root) {
        Ok(exes) => exes,
        Err(error) => {
            tracing::warn!(
                proc_root = %proc_root.display(),
                %error,
                "skipping runtime prune: cannot read running processes"
            );
            return Ok(false);
        }
    };
    let incus_refs = match refs_from_incus_at(incus_socket, root) {
        Ok(refs) => refs,
        Err(error) => {
            tracing::warn!(
                socket = %incus_socket.display(),
                %error,
                "skipping runtime prune: cannot inspect incus instances"
            );
            return Ok(false);
        }
    };
    let mut refs = refs_from_exes(root, &exes);
    refs.extend(incus_refs);
    let tree_changed = prune_runtime_tree(root, current, current_vp_home_id, &refs);
    let keep: BTreeSet<String> = keep_cache_files.iter().cloned().collect();
    let cache_changed = prune_cache_dir(cache_dir, &keep);
    Ok(tree_changed || cache_changed)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    use super::*;
    use crate::executor::roles::tests::settings;

    #[test]
    fn one_runtime_folder_follows_orbit_names() {
        let s = settings("orbit-omega");
        assert_eq!(root(&s), "/opt/orbit-omega-runtime");
        assert_eq!(
            vite_plus_home(&s),
            format!("/opt/orbit-omega-runtime/vite-plus/{}", vite_plus_home_id())
        );
    }

    /// The Vite+ home follows the `vp` release and Node alone: no lock file of our own goes into it.
    #[test]
    fn the_vite_plus_home_follows_the_vp_release_and_node() {
        assert_eq!(
            vite_plus_home_id(),
            short_digest(&[pins::VP_CLI.sha256, pins::NODE.sha256])
        );
        assert!(!BUILD.contains("npm ci"), "the build must not run npm");
        assert!(
            !BUILD.contains("package-lock"),
            "the build must not read a lock of ours"
        );
    }

    #[test]
    fn install_fetches_php_composer_node_vp_and_phpactor_then_flips_current() {
        let s = settings("orbit");
        let steps = install(&s);
        assert_eq!(
            steps[0],
            Step::Packages(vec![
                "ca-certificates".into(),
                "curl".into(),
                "xz-utils".into(),
            ])
        );
        let fetched: Vec<&str> = steps
            .iter()
            .filter_map(|st| match st {
                Step::Fetch { url, .. } => Some(url.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            fetched,
            [
                pins::STATIC_PHP.url,
                pins::COMPOSER.url,
                pins::NODE.url,
                pins::VP_CLI.url,
                PHPACTOR.url,
            ]
        );
        assert!(
            !steps.iter().any(|st| matches!(st, Step::File { .. })),
            "no vendored file goes onto the node"
        );
        let Some(Step::Script { name, args, .. }) = steps.get(steps.len() - 5) else {
            panic!("{steps:?}")
        };
        assert_eq!(*name, "runtime-build");
        assert_eq!(args[0], "/opt/orbit-runtime");
        assert_eq!(args[1], version());
        assert_eq!(args[3], pins::PHP_VERSION);
        assert_eq!(args[6], pins::NODE_VERSION);
        assert_eq!(args[8], pins::VITE_PLUS_VERSION);
        assert_eq!(args[9], vite_plus_home_id());
        // The agent lives in its own folder: a runtime version never carries it.
        assert_eq!(args.len(), 10);
        assert!(!args.iter().any(|a| a.contains("orbit-agent")), "{args:?}");
        assert_eq!(
            steps.get(steps.len() - 2),
            Some(&Step::Link {
                path: "/opt/orbit-runtime/current".into(),
                target: version(),
            })
        );
        assert_eq!(
            steps.last(),
            Some(&Step::RuntimePrune {
                root: "/opt/orbit-runtime".into(),
                current: version(),
                cache_dir: "/var/cache/orbit/runtime-parts".into(),
                keep_cache_files: current_cache_files(),
            })
        );
    }

    #[test]
    fn phpactor_is_verified_in_the_runtime_version_before_it_becomes_current() {
        let s = settings("orbit");
        let steps = super::super::app_dev::install(&s);
        let install = steps.iter().position(|step| {
            matches!(step, Step::Fetch { url, sha256, dest }
                if url.ends_with("/2026.11.22.0/phpactor.phar")
                    && sha256 == "1ae84e18348754a94ad28b14d3ec341aded0d2c082be61e155bc33fc42690659"
                    && dest == &format!("/opt/orbit-runtime/{}/phpactor/phpactor.phar", version()))
        });
        let publish = steps.iter().position(|step| {
            matches!(step, Step::Link { path, target }
                if path == "/opt/orbit-runtime/current" && target == &version())
        });
        assert!(
            install
                .zip(publish)
                .is_some_and(|(install, publish)| install < publish)
        );
        assert_eq!(
            phpactor(&s),
            "/opt/orbit-runtime/current/phpactor/phpactor.phar"
        );
    }

    #[test]
    fn the_agent_folder_is_apart_from_the_runtime_folder() {
        let s = settings("orbit-omega");
        assert_eq!(s.agent_folder(), "/opt/orbit-omega-agent");
        assert_ne!(s.agent_folder(), root(&s));
    }

    fn write_exec(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_runtime_with_missing_php_modules_cannot_be_published() {
        struct BrokenPhp;
        impl System for BrokenPhp {
            fn exec(
                &self,
                _: u32,
                argv: &[String],
                _: Option<&[u8]>,
            ) -> Result<orbit_host::Exit, String> {
                assert_eq!(&argv[1..], ["-n", "-m"]);
                Ok(orbit_host::Exit {
                    code: Some(0),
                    stdout: b"[PHP Modules]\nCore\nmbstring\n".to_vec(),
                    stderr: Vec::new(),
                })
            }
            fn change(&self, _: u32, _: &[String]) -> Result<String, String> {
                panic!("runtime verification must not change host state")
            }
            fn run_clean(&self, _: std::time::Duration, _: &[String]) -> Result<String, String> {
                panic!("unexpected runtime verification command")
            }
        }

        let dir = tempfile::tempdir().unwrap();
        for path in [
            format!("php/{}/bin/php", pins::PHP_VERSION),
            format!("php/{}/bin/frankenphp", pins::PHP_VERSION),
            "composer/composer.phar".into(),
            "phpactor/phpactor.phar".into(),
        ] {
            let path = dir.path().join(path);
            write_exec(&path, "fixture");
        }
        let error = verify_tree(dir.path(), &BrokenPhp).unwrap_err();
        assert!(
            error.starts_with("runtime PHP static module mismatch"),
            "{error}"
        );
        assert!(error.contains("pdo_pgsql"));
    }

    #[test]
    fn pinned_static_php_url_matches_definition() {
        let build: PhpBuild = serde_json::from_str(PHP_DEFINITION).unwrap();
        let release = build.versions.get(pins::PHP_VERSION).unwrap();
        assert_eq!(pins::STATIC_PHP.url, release.url);
    }

    fn tar(args: &[&str], archive: &Path, dir: &Path, member: &str) {
        assert!(
            Command::new("tar")
                .args(args)
                .arg(archive)
                .arg("-C")
                .arg(dir)
                .arg(member)
                .status()
                .unwrap()
                .success()
        );
    }

    /// Runs `runtime-build.sh` with stubbed PHP, Composer, Node and vp archives. The stub `vp` does what `vp`'s own
    /// setup does (installs `vite-plus` into `<home>/<version>` and links `bin/vp`), and records the Node version it
    /// was asked to install with and its `HOME`. The stub `npm` fails, so any npm use fails the build.
    #[test]
    fn runtime_build_sets_up_vite_plus_with_vp_alone() {
        let dir = std::env::temp_dir().join(format!("orbit-rt-build-{}", uuid::Uuid::new_v4()));
        let src = dir.join("src");
        let root = dir.join("opt/orbit-runtime");
        let record = dir.join("vp-setup");
        fs::create_dir_all(&src).unwrap();

        let php_src = src.join("php");
        write_exec(&php_src.join("bin/php"), "#!/bin/sh\necho php\n");
        write_exec(
            &php_src.join("bin/frankenphp"),
            "#!/bin/sh\necho frankenphp\n",
        );
        let php_archive = dir.join("php.tar.gz");
        tar(&["-czf"], &php_archive, &php_src, ".");

        let composer = dir.join("composer.phar");
        write_exec(&composer, "#!/bin/sh\necho composer\n");

        let node_ver = pins::NODE_VERSION;
        let node_src = src.join("node");
        let node_bin = node_src.join(format!("node-v{node_ver}-linux-x64/bin"));
        write_exec(
            &node_bin.join("node"),
            &format!("#!/bin/sh\necho v{node_ver}\n"),
        );
        write_exec(&node_bin.join("npm"), "#!/bin/sh\nexit 1\n");
        write_exec(&node_bin.join("npx"), "#!/bin/sh\nexit 1\n");
        let node_archive = dir.join("node.tar.xz");
        tar(
            &["-cJf"],
            &node_archive,
            &node_src,
            &format!("node-v{node_ver}-linux-x64"),
        );

        let vp_ver = pins::VITE_PLUS_VERSION;
        let vp_src = src.join("vp");
        write_exec(
            &vp_src.join("vp"),
            &format!(
                r#"#!/bin/sh
set -eu
if [ -n "${{VP_SELF_SETUP_SHELL:-}}" ]; then
    printf '%s %s %s\n' "$VP_SETUP_NODE_VERSION" "$HOME" "${{VP_SELF_SETUP_NO_MODIFY_PATH:-}}" > {record}
    mkdir -p "$VP_HOME/{vp_ver}/bin" "$VP_HOME/{vp_ver}/node_modules/vite-plus" "$VP_HOME/bin"
    cp "$0" "$VP_HOME/{vp_ver}/bin/vp"
    : > "$VP_HOME/{vp_ver}/bin/.vp-setup-complete"
    printf '{{"name":"vite-plus"}}\n' > "$VP_HOME/{vp_ver}/node_modules/vite-plus/package.json"
    ln -s {vp_ver} "$VP_HOME/current"
    ln -s "$VP_HOME/current/bin/vp" "$VP_HOME/bin/vp"
    exit 0
fi
case "$1 $2" in
"env default")
    printf '{{"defaultNodeVersion":"%s"}}\n' "$3" > "$VP_HOME/config.json"
    ;;
"env exec")
    ver=$(sed -n 's/.*"defaultNodeVersion":"\([^"]*\)".*/\1/p' "$VP_HOME/config.json")
    exec "$VP_HOME/js_runtime/node/$ver/bin/$3" "$4"
    ;;
*) echo "vp $*" ;;
esac
"#,
                record = record.display()
            ),
        );
        let vp_archive = dir.join("vp.tar.gz");
        tar(&["-czf"], &vp_archive, &vp_src, "vp");

        let ver = version();
        let home_id = vite_plus_home_id();
        let run = || {
            Command::new("sh")
                .args(["-c", BUILD, "sh"])
                .args([
                    root.to_str().unwrap(),
                    &ver,
                    php_archive.to_str().unwrap(),
                    pins::PHP_VERSION,
                    composer.to_str().unwrap(),
                    node_archive.to_str().unwrap(),
                    node_ver,
                    vp_archive.to_str().unwrap(),
                    vp_ver,
                    &home_id,
                ])
                .output()
                .unwrap()
        };

        let out = run();
        assert!(
            out.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "changed");

        // vp's setup ran with the pinned Node, without touching the shell profile, in a scratch HOME it removed.
        let recorded = fs::read_to_string(&record).unwrap();
        let fields: Vec<&str> = recorded.split_whitespace().collect();
        assert_eq!(fields[0], node_ver);
        assert_eq!(fields[2], "1");
        assert!(!Path::new(fields[1]).exists(), "scratch HOME stays");

        std::os::unix::fs::symlink(&ver, root.join("current")).unwrap();
        let current = root.join("current");
        for bin in ["composer", "node", "npm", "npx", "vp"] {
            let path = current.join("bin").join(bin);
            let meta = fs::metadata(&path).unwrap_or_else(|e| panic!("missing {bin}: {e}"));
            assert!(meta.is_file(), "{bin} must resolve to a regular file");
            assert_ne!(
                meta.permissions().mode() & 0o111,
                0,
                "{bin} must be executable"
            );
        }
        assert!(
            current
                .join(format!("php/{}/bin/frankenphp", pins::PHP_VERSION))
                .is_file()
        );
        assert_eq!(
            fs::read_link(current.join("bin/vp")).unwrap(),
            Path::new("../vite-plus-home/bin/vp")
        );
        let vp_home = root.join("vite-plus").join(&home_id);
        assert!(vp_home.join(".complete").is_file());
        assert!(
            vp_home
                .join(format!("{vp_ver}/node_modules/vite-plus/package.json"))
                .is_file()
        );
        assert!(
            vp_home
                .join(format!("js_runtime/node/{node_ver}/bin/node"))
                .is_file()
        );
        assert!(
            fs::read_to_string(vp_home.join("config.json"))
                .unwrap()
                .contains(node_ver)
        );

        // A second run reports unchanged.
        let again = run();
        assert!(again.status.success());
        assert_eq!(String::from_utf8_lossy(&again.stdout).trim(), "unchanged");

        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn prune_runtime_tree_keeps_current_referenced_linked_vp_homes_and_unrelated_dirs() {
        assert!(super::super::is_lower_hex_12(&version()));
        assert!(super::super::is_lower_hex_12(&vite_plus_home_id()));

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("opt/orbit-runtime");
        let vp = root.join("vite-plus");
        let cur_ver = "aaaaaaaaaaa1";
        let ref_ver = "bbbbbbbbbbb2";
        let old_ver = "ccccccccccc3";
        let vp_cur = "11111111111a";
        let vp_ref = "22222222222b";
        let vp_old = "33333333333c";
        let vp_direct = "44444444444d";

        for d in [
            cur_ver,
            ref_ver,
            old_ver,
            ".stage",
            "custom-notes",
            "ABCDEF012345",
            "short1",
            "0123456789abcd",
        ] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        for d in [
            vp_cur,
            vp_ref,
            vp_old,
            vp_direct,
            "custom-vp",
            "ABCDEF012345",
            "short",
        ] {
            fs::create_dir_all(vp.join(d)).unwrap();
        }

        std::os::unix::fs::symlink(cur_ver, root.join("current")).unwrap();
        std::os::unix::fs::symlink(
            vp.join(vp_cur),
            root.join(format!("{cur_ver}/vite-plus-home")),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            format!("../vite-plus/{vp_ref}"),
            root.join(format!("{ref_ver}/vite-plus-home")),
        )
        .unwrap();
        std::os::unix::fs::symlink(
            vp.join(vp_old),
            root.join(format!("{old_ver}/vite-plus-home")),
        )
        .unwrap();

        let mut refs = RuntimeRefs::default();
        refs.versions.insert(ref_ver.into());
        refs.vp_home_ids.insert(vp_direct.into());

        assert!(prune_runtime_tree(&root, cur_ver, vp_cur, &refs));
        assert!(root.join(cur_ver).is_dir());
        assert!(root.join(ref_ver).is_dir());
        assert!(root.join(".stage").is_dir());
        assert!(root.join("current").is_symlink());
        assert!(!root.join(old_ver).exists());
        // Unrelated or non-12-lower-hex directories must never be deleted.
        for unrelated in ["custom-notes", "ABCDEF012345", "short1", "0123456789abcd"] {
            assert!(root.join(unrelated).is_dir(), "{unrelated} must stay");
        }

        assert!(vp.join(vp_cur).is_dir());
        assert!(vp.join(vp_ref).is_dir());
        assert!(vp.join(vp_direct).is_dir());
        assert!(!vp.join(vp_old).exists());
        for unrelated in ["custom-vp", "ABCDEF012345", "short"] {
            assert!(vp.join(unrelated).is_dir(), "vp/{unrelated} must stay");
        }

        // Second pass is a no-op.
        assert!(!prune_runtime_tree(&root, cur_ver, vp_cur, &refs));
    }

    #[test]
    fn runtime_prune_fails_closed_when_proc_or_incus_inspection_fails() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("opt/orbit-runtime");
        let cache_dir = dir.path().join("runtime-parts");
        let cur_ver = "aaaaaaaaaaa1";
        let old_ver = "ccccccccccc3";
        fs::create_dir_all(root.join(cur_ver)).unwrap();
        fs::create_dir_all(root.join(old_ver)).unwrap();
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(cache_dir.join("stale"), b"old").unwrap();

        // 1. Unreadable/missing `/proc` skips pruning completely.
        let missing_proc = dir.path().join("no-proc");
        let absent_socket = dir.path().join("no-incus.sock");
        assert_eq!(
            prune_with(
                &root,
                cur_ver,
                "11111111111a",
                &cache_dir,
                &[],
                &missing_proc,
                &absent_socket,
            ),
            Ok(false)
        );
        assert!(
            root.join(old_ver).is_dir(),
            "must not prune when /proc fails"
        );
        assert!(cache_dir.join("stale").is_file());

        // 2. Incus socket present but query fails (404 / error) skips pruning completely.
        let proc_dir = dir.path().join("proc");
        fs::create_dir_all(&proc_dir).unwrap();
        let fake = orbit_incus::fake::Fake::new();
        assert_eq!(
            prune_with(
                &root,
                cur_ver,
                "11111111111a",
                &cache_dir,
                &[],
                &proc_dir,
                Path::new(&fake.socket()),
            ),
            Ok(false)
        );
        assert!(
            root.join(old_ver).is_dir(),
            "must not prune when incus query fails"
        );

        // 3. Incus returns malformed non-array JSON -> still fails closed.
        fake.insert(
            "/1.0/instances?all-projects=true&recursion=1",
            serde_json::json!({"not": "an array"}),
        );
        assert_eq!(
            prune_with(
                &root,
                cur_ver,
                "11111111111a",
                &cache_dir,
                &[],
                &proc_dir,
                Path::new(&fake.socket()),
            ),
            Ok(false)
        );
        assert!(root.join(old_ver).is_dir());

        // 4. Once both `/proc` and Incus succeed, unreferenced 12-hex old version is pruned.
        fake.insert(
            "/1.0/instances?all-projects=true&recursion=1",
            serde_json::json!([]),
        );
        assert_eq!(
            prune_with(
                &root,
                cur_ver,
                "11111111111a",
                &cache_dir,
                &[],
                &proc_dir,
                Path::new(&fake.socket()),
            ),
            Ok(true)
        );
        assert!(!root.join(old_ver).exists());
        assert!(root.join(cur_ver).is_dir());
    }

    #[test]
    fn prune_cache_dir_removes_stale_files_and_keeps_directory_and_pins() {
        let dir = tempfile::tempdir().unwrap();
        let cache_dir = dir.path().join("runtime-parts");
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(cache_dir.join("keep-sha"), b"ok").unwrap();
        fs::write(cache_dir.join("stale-sha"), b"old").unwrap();

        let keep = BTreeSet::from(["keep-sha".to_owned()]);
        assert!(prune_cache_dir(&cache_dir, &keep));
        assert!(cache_dir.is_dir());
        assert!(cache_dir.join("keep-sha").is_file());
        assert!(!cache_dir.join("stale-sha").exists());
        assert!(!prune_cache_dir(&cache_dir, &keep));
    }

    #[test]
    fn refs_from_exes_and_instances_detect_pinned_versions_and_ignore_root_mount() {
        let root = Path::new("/opt/orbit-runtime");
        let exes = vec![
            PathBuf::from("/opt/orbit-runtime/ver111/php/8.4/bin/frankenphp"),
            PathBuf::from("/opt/orbit-runtime/vite-plus/vp111/1.10.0/bin/vp (deleted)"),
            PathBuf::from("/opt/orbit-runtime/current/bin/node"),
            PathBuf::from("/usr/bin/systemd"),
        ];
        let exe_refs = refs_from_exes(root, &exes);
        assert_eq!(exe_refs.versions, BTreeSet::from(["ver111".to_owned()]));
        assert_eq!(exe_refs.vp_home_ids, BTreeSet::from(["vp111".to_owned()]));

        let instances = vec![
            serde_json::json!({
                "devices": {
                    "runtime": {"type": "disk", "source": "/opt/orbit-runtime", "path": "/opt/orbit-runtime"}
                },
                "expanded_config": {
                    "environment.PATH": "/opt/orbit-runtime/current/bin:/usr/bin",
                    "environment.VP_HOME": "/var/lib/orbit/vite-plus-home"
                }
            }),
            serde_json::json!({
                "expanded_devices": {
                    "pinned": {"type": "disk", "source": "/opt/orbit-runtime/ver222", "path": "/opt/orbit-runtime/ver222"}
                },
                "config": {
                    "environment.VP_HOME": "/opt/orbit-runtime/vite-plus/vp222"
                }
            }),
        ];
        let incus_refs = refs_from_instances_json(root, &instances);
        assert_eq!(incus_refs.versions, BTreeSet::from(["ver222".to_owned()]));
        assert_eq!(incus_refs.vp_home_ids, BTreeSet::from(["vp222".to_owned()]));
    }
}
