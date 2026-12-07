//! The shared runtime folder that Instances mount: the static PHP build (with FrankenPHP)
//! and Composer, as Orbit builds `/opt/orbit-runtime` from its recipe.
//!
//! Layout: `<root>/<version>/{php/<php>/bin/{php,frankenphp},php/<php>/modules/pcov.so,composer/composer.phar,bin/composer}`,
//! `<root>/current` pointing at the active version, and `<root>/previous` keeping the rollback
//! copy when an upgrade switches versions.
//!
//! Checks ported from the old agent's `apps/agent/src/commands/php_build.rs` and `php_build/`
//! (`feat/gateway-rust-migration` `e3644ad`), adapted to the static PHP runtime:
//! - Artifact SHA-256 verification before anything is unpacked.
//! - Unpacked layout verification (`php`, `frankenphp`, `modules/pcov.so`, `composer.phar`, `bin/composer`).
//! - PHP module verification (`php -n -m` against [`EXPECTED_MODULES`], CLI-only `pcov.so`, and
//!   `mbregex` / `mb_split` when `require_mbregex` is set).
//! - Rollback copy retention (`previous`) and automatic rollback if post-flip verification fails.

use std::collections::BTreeSet;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};

use orbit_host::System;
use sha2::{Digest as _, Sha256};

use super::{Settings, Step, fetch, pins};

/// The 59 static PHP 8.5 modules expected from `php -n -m` (lowercased), matching
/// `tools/static-php/definition.json` without `ffi` (excluded) and `pcov` (CLI-only shared `.so`).
pub const EXPECTED_MODULES: &[&str] = &[
    "bcmath",
    "calendar",
    "core",
    "ctype",
    "curl",
    "date",
    "dom",
    "exif",
    "fileinfo",
    "filter",
    "ftp",
    "gd",
    "gettext",
    "hash",
    "iconv",
    "igbinary",
    "imagick",
    "intl",
    "json",
    "lexbor",
    "libxml",
    "mbstring",
    "mysqli",
    "mysqlnd",
    "openssl",
    "opentelemetry",
    "pcntl",
    "pcre",
    "pdo",
    "pdo_mysql",
    "pdo_pgsql",
    "pdo_sqlite",
    "pgsql",
    "phar",
    "posix",
    "random",
    "readline",
    "redis",
    "reflection",
    "session",
    "shmop",
    "simplexml",
    "sockets",
    "sodium",
    "spl",
    "sqlite3",
    "standard",
    "sysvmsg",
    "sysvsem",
    "sysvshm",
    "tokenizer",
    "uri",
    "xml",
    "xmlreader",
    "xmlwriter",
    "xsl",
    "zend opcache",
    "zip",
    "zlib",
];

/// Modules that must not be statically loaded in `php -n -m` (`pcov` is CLI-only in `modules/`).
pub const FORBIDDEN_STATIC_MODULES: &[&str] = &["ffi", "pcov"];

/// CLI-only shared extensions shipped in `php/<php_version>/modules/<name>.so`.
pub const CLI_SHARED_MODULES: &[&str] = &["pcov"];

/// Probe that exits 0 only when `mbstring` was built with `mbregex` (`mb_split`), matching
/// `tools/static-php/check.py`.
const MBREGEX_PROBE: &str =
    r#"exit(function_exists('mb_split') && mb_split('\s+', 'a  b') === ['a', 'b'] ? 0 : 1);"#;

/// app-dev uses the development folder, app-prod the production one (Orbit leaves the
/// `dev_only` tools out of it; slice 2 ships none of them, so both hold the same parts).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Development,
    Production,
}

/// Inputs for building and verifying one shared runtime folder version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    pub root: String,
    pub version: String,
    pub php_archive: String,
    pub php_sha256: String,
    pub php_version: String,
    pub composer_phar: String,
    pub composer_sha256: String,
    pub require_mbregex: bool,
}

pub fn root(s: &Settings, flavor: Flavor) -> String {
    match flavor {
        Flavor::Development => format!("/opt/{}-runtime", s.prefix),
        Flavor::Production => format!("/opt/{}-production-runtime", s.prefix),
    }
}

/// The folder version: the first 12 characters of each part's SHA-256.
pub fn version() -> String {
    format!(
        "{}-{}",
        &pins::STATIC_PHP.sha256[..12],
        &pins::COMPOSER.sha256[..12]
    )
}

/// The PHP binary in the current runtime folder.
pub fn php(s: &Settings, flavor: Flavor) -> String {
    format!(
        "{}/current/php/{}/bin/php",
        root(s, flavor),
        pins::PHP_VERSION
    )
}

/// Composer in the current runtime folder.
pub fn composer(s: &Settings, flavor: Flavor) -> String {
    format!("{}/current/composer/composer.phar", root(s, flavor))
}

fn cache(s: &Settings) -> String {
    format!("{}/runtime-parts", s.cache())
}

fn cached(s: &Settings, sha256: &str) -> String {
    format!("{}/{sha256}", cache(s))
}

pub fn install(s: &Settings, flavor: Flavor) -> Vec<Step> {
    let root = root(s, flavor);
    let php = cached(s, pins::STATIC_PHP.sha256);
    let composer = cached(s, pins::COMPOSER.sha256);
    vec![
        Step::Packages(vec!["ca-certificates".into(), "curl".into()]),
        fetch(&pins::STATIC_PHP, php.clone()),
        fetch(&pins::COMPOSER, composer.clone()),
        Step::RuntimeBuild(Build {
            root,
            version: version(),
            php_archive: php,
            php_sha256: pins::STATIC_PHP.sha256.into(),
            php_version: pins::PHP_VERSION.into(),
            composer_phar: composer,
            composer_sha256: pins::COMPOSER.sha256.into(),
            require_mbregex: pins::STATIC_PHP_HAS_MBREGEX,
        }),
    ]
}

pub fn uninstall(s: &Settings, flavor: Flavor) -> Vec<Step> {
    vec![Step::Remove {
        path: root(s, flavor),
    }]
}

/// Removes the downloaded parts, once no runtime folder needs them.
pub fn uninstall_cache(s: &Settings) -> Vec<Step> {
    vec![Step::Remove { path: cache(s) }]
}

/// Builds, verifies, and activates the runtime folder on this node. Answers whether anything changed.
pub fn converge(build: &Build) -> Result<bool, String> {
    converge_with(build, &orbit_host::NodeSystem::new())
}

/// A folder removed on drop unless kept.
struct Scratch(Option<PathBuf>);

impl Scratch {
    fn keep(&mut self) {
        self.0 = None;
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_dir_all(path);
        }
    }
}

/// Parses `php -m` output into lowercased module names (matching `php_build/runtime.rs`).
pub(crate) fn parse_modules(output: &str) -> BTreeSet<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('['))
        .map(str::to_lowercase)
        .collect()
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0_u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Whether `name` looks like a runtime version folder (`<12 hex>-<12 hex>`).
fn is_version_dir(name: &str) -> bool {
    let Some((a, b)) = name.split_once('-') else {
        return false;
    };
    let hex12 =
        |s: &str| s.len() == 12 && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
    hex12(a) && hex12(b)
}

fn read_link_target(path: &Path) -> Option<String> {
    fs::read_link(path)
        .ok()
        .map(|target| target.to_string_lossy().into_owned())
}

fn flip_link(root: &Path, name: &str, target: &str) -> Result<(), String> {
    let link = root.join(name);
    let next = root.join(format!(".{name}.next-{}", uuid::Uuid::new_v4().simple()));
    symlink(target, &next).map_err(|e| format!("symlink {}: {e}", next.display()))?;
    if let Err(e) = fs::rename(&next, &link) {
        let _ = fs::remove_file(&next);
        return Err(format!(
            "rename {} -> {}: {e}",
            next.display(),
            link.display()
        ));
    }
    Ok(())
}

/// Checks that `path` is a regular file (never a symlink) and optionally executable.
fn check_regular(path: &Path, executable: bool) -> Result<(), String> {
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("runtime.layout_mismatch: missing {} ({e})", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "runtime.layout_mismatch: {} is not a regular file",
            path.display()
        ));
    }
    if executable && meta.permissions().mode() & 0o111 == 0 {
        return Err(format!(
            "runtime.layout_mismatch: {} is not executable",
            path.display()
        ));
    }
    Ok(())
}

/// Verifies the unpacked layout, PHP static modules, CLI shared extensions, and (when enabled)
/// `mbregex` / `mb_split` inside `dir`.
fn verify_tree<S: System>(dir: &Path, build: &Build, system: &S) -> Result<(), String> {
    let php_root = dir.join("php").join(&build.php_version);
    let php_bin = php_root.join("bin/php");
    let frankenphp_bin = php_root.join("bin/frankenphp");
    let composer_phar = dir.join("composer/composer.phar");
    let composer_link = dir.join("bin/composer");

    check_regular(&php_bin, true)?;
    check_regular(&frankenphp_bin, true)?;
    for ext in CLI_SHARED_MODULES {
        check_regular(&php_root.join("modules").join(format!("{ext}.so")), false)?;
    }
    check_regular(&composer_phar, true)?;
    match fs::read_link(&composer_link) {
        Ok(target) if target == Path::new("../composer/composer.phar") => {}
        Ok(other) => {
            return Err(format!(
                "runtime.layout_mismatch: {} points at {}, not ../composer/composer.phar",
                composer_link.display(),
                other.display()
            ));
        }
        Err(e) => {
            return Err(format!(
                "runtime.layout_mismatch: {} is not a symlink ({e})",
                composer_link.display()
            ));
        }
    }

    let php_arg = php_bin.display().to_string();
    let exit = system
        .exec(30, &[php_arg.clone(), "-n".into(), "-m".into()], None)
        .map_err(|e| format!("runtime.modules_mismatch: cannot run php -m: {e}"))?;
    if !exit.success() {
        return Err(format!(
            "runtime.modules_mismatch: php -n -m exited {:?}: {}",
            exit.code,
            exit.stderr()
        ));
    }
    let loaded = parse_modules(&exit.stdout());
    let missing: Vec<&str> = EXPECTED_MODULES
        .iter()
        .copied()
        .filter(|m| !loaded.contains(*m))
        .collect();
    let forbidden: Vec<&str> = FORBIDDEN_STATIC_MODULES
        .iter()
        .copied()
        .filter(|m| loaded.contains(*m))
        .collect();
    if !missing.is_empty() || !forbidden.is_empty() {
        return Err(format!(
            "runtime.modules_mismatch: missing=[{}] forbidden=[{}]",
            missing.join(", "),
            forbidden.join(", ")
        ));
    }

    for ext in CLI_SHARED_MODULES {
        let so = php_root.join("modules").join(format!("{ext}.so"));
        let ext_exit = system
            .exec(
                30,
                &[
                    php_arg.clone(),
                    "-n".into(),
                    "-d".into(),
                    format!("extension={}", so.display()),
                    "-m".into(),
                ],
                None,
            )
            .map_err(|e| format!("runtime.modules_mismatch: cannot probe {ext}.so: {e}"))?;
        if !ext_exit.success() || !parse_modules(&ext_exit.stdout()).contains(*ext) {
            return Err(format!(
                "runtime.modules_mismatch: php failed to load shared extension {ext}"
            ));
        }
    }

    if build.require_mbregex {
        let regex_exit = system
            .exec(
                30,
                &[php_arg, "-n".into(), "-r".into(), MBREGEX_PROBE.into()],
                None,
            )
            .map_err(|e| format!("runtime.modules_mismatch: cannot probe mbregex: {e}"))?;
        if !regex_exit.success() {
            return Err(
                "runtime.modules_mismatch: php lacks mb_split (mbstring built without mbregex)"
                    .into(),
            );
        }
    }

    Ok(())
}

/// Applies `go-w,a+rX` recursively to a staged tree without following symlinks.
fn normalize_permissions(root: &Path) -> Result<(), String> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let meta =
            fs::symlink_metadata(&path).map_err(|e| format!("stat {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let mut mode = (meta.permissions().mode() & 0o7777) & !0o022 | 0o444;
        if meta.is_dir() || mode & 0o111 != 0 {
            mode |= 0o111;
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod {}: {e}", path.display()))?;
        if meta.is_dir() {
            for entry in
                fs::read_dir(&path).map_err(|e| format!("read_dir {}: {e}", path.display()))?
            {
                let entry = entry.map_err(|e| format!("dir entry: {e}"))?;
                stack.push(entry.path());
            }
        }
    }
    Ok(())
}

pub(crate) fn converge_with<S: System>(build: &Build, system: &S) -> Result<bool, String> {
    let root = PathBuf::from(&build.root);
    let target = root.join(&build.version);
    let current_link = root.join("current");
    let previous = read_link_target(&current_link)
        .filter(|prev| prev != &build.version && !prev.contains('/') && root.join(prev).is_dir());

    // Already active and passes layout + module checks -> unchanged.
    if read_link_target(&current_link).as_deref() == Some(build.version.as_str())
        && target.is_dir()
        && verify_tree(&target, build, system).is_ok()
    {
        return Ok(false);
    }

    // Verify cached artifact digests before unpacking anything.
    let php_archive = Path::new(&build.php_archive);
    let found_php = sha256_file(php_archive)?;
    if found_php != build.php_sha256 {
        return Err(format!(
            "runtime.artifact_digest_mismatch: php archive SHA-256 is {found_php}, expected {}",
            build.php_sha256
        ));
    }
    let composer_src = Path::new(&build.composer_phar);
    let found_composer = sha256_file(composer_src)?;
    if found_composer != build.composer_sha256 {
        return Err(format!(
            "runtime.artifact_digest_mismatch: composer SHA-256 is {found_composer}, expected {}",
            build.composer_sha256
        ));
    }

    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(&root)
        .map_err(|e| format!("create {}: {e}", root.display()))?;

    let run_id = uuid::Uuid::new_v4().simple().to_string();
    let stage_path = root.join(format!(".{}.stage-{run_id}", build.version));
    fs::DirBuilder::new()
        .mode(0o755)
        .create(&stage_path)
        .map_err(|e| format!("create stage {}: {e}", stage_path.display()))?;
    let mut stage = Scratch(Some(stage_path.clone()));

    let php_dir = stage_path.join("php").join(&build.php_version);
    for sub in [
        stage_path.join("bin"),
        php_dir.clone(),
        stage_path.join("composer"),
    ] {
        fs::create_dir_all(&sub).map_err(|e| format!("create {}: {e}", sub.display()))?;
    }
    system
        .change(
            300,
            &[
                "/usr/bin/tar".into(),
                "-xzf".into(),
                build.php_archive.clone(),
                "-C".into(),
                php_dir.display().to_string(),
                "--no-same-owner".into(),
            ],
        )
        .map_err(|e| format!("runtime.layout_mismatch: php archive unpack failed: {e}"))?;

    let composer_dest = stage_path.join("composer/composer.phar");
    fs::copy(composer_src, &composer_dest)
        .map_err(|e| format!("copy composer to {}: {e}", composer_dest.display()))?;
    fs::set_permissions(&composer_dest, fs::Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod composer: {e}"))?;
    symlink("../composer/composer.phar", stage_path.join("bin/composer"))
        .map_err(|e| format!("symlink bin/composer: {e}"))?;

    normalize_permissions(&stage_path)?;
    if rustix::process::geteuid().as_raw() == 0 {
        system
            .change(
                60,
                &[
                    "/usr/bin/chown".into(),
                    "-R".into(),
                    "root:root".into(),
                    stage_path.display().to_string(),
                ],
            )
            .map_err(|e| format!("chown stage: {e}"))?;
    }

    // Verify layout and PHP modules before moving into place or touching `current`.
    verify_tree(&stage_path, build, system)?;

    // Move a damaged existing folder of the same version aside so rollback can restore it if needed.
    let aside = if target.exists() {
        let backup = root.join(format!(".{}.aside-{run_id}", build.version));
        fs::rename(&target, &backup)
            .map_err(|e| format!("move damaged {} aside: {e}", target.display()))?;
        Some(backup)
    } else {
        None
    };

    if let Err(e) = fs::rename(&stage_path, &target) {
        if let Some(backup) = &aside {
            let _ = fs::rename(backup, &target);
        }
        return Err(format!("publish {}: {e}", target.display()));
    }
    stage.keep();

    // Flip `current` atomically and verify through the live `current` link; roll back on failure.
    let activate = (|| -> Result<(), String> {
        flip_link(&root, "current", &build.version)?;
        if read_link_target(&current_link).as_deref() != Some(build.version.as_str()) {
            return Err("current link does not point at the new version".into());
        }
        verify_tree(&current_link, build, system)
    })();

    if let Err(err) = activate {
        let mut rolled_back = true;
        if let Some(prev) = &previous {
            rolled_back &= flip_link(&root, "current", prev).is_ok();
            let _ = fs::remove_dir_all(&target);
            if let Some(backup) = &aside {
                rolled_back &= fs::rename(backup, &target).is_ok();
            }
        } else if let Some(backup) = &aside {
            let _ = fs::remove_dir_all(&target);
            rolled_back &= fs::rename(backup, &target).is_ok();
            rolled_back &= flip_link(&root, "current", &build.version).is_ok();
        } else {
            let _ = fs::remove_file(&current_link);
            let _ = fs::remove_dir_all(&target);
        }
        return if rolled_back {
            Err(format!("runtime.rolled_back: {err}"))
        } else {
            Err(format!("runtime.rollback_failed: {err}"))
        };
    }

    if let Some(backup) = aside {
        let _ = fs::remove_dir_all(backup);
    }

    // Record the rollback copy and prune any older versions beyond current + previous.
    if let Some(prev) = &previous {
        let _ = flip_link(&root, "previous", prev);
    }
    let keep_prev = previous.as_deref().or_else(|| {
        read_link_target(&root.join("previous"))
            .map(|_| "")
            .filter(|_| false)
    });
    let recorded_prev = if keep_prev.is_some() {
        previous.clone()
    } else {
        read_link_target(&root.join("previous"))
    };
    for entry in fs::read_dir(&root).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if is_version_dir(&name)
            && name.as_ref() != build.version.as_str()
            && recorded_prev.as_deref() != Some(name.as_ref())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::Duration;

    use orbit_host::Exit;

    use super::*;
    use crate::executor::roles::tests::settings;

    struct FakeHost {
        modules: RefCell<Vec<String>>,
        pcov_loads: RefCell<bool>,
        mbregex_ok: RefCell<bool>,
        fail_current_verify: RefCell<bool>,
        tar_calls: RefCell<usize>,
    }

    impl Default for FakeHost {
        fn default() -> Self {
            Self {
                modules: RefCell::new(EXPECTED_MODULES.iter().map(|s| (*s).to_owned()).collect()),
                pcov_loads: RefCell::new(true),
                mbregex_ok: RefCell::new(true),
                fail_current_verify: RefCell::new(false),
                tar_calls: RefCell::new(0),
            }
        }
    }

    impl System for FakeHost {
        fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
            Err(format!("unexpected run_clean {argv:?}"))
        }

        fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
            if argv[0] == "/usr/bin/tar" {
                *self.tar_calls.borrow_mut() += 1;
                let out = std::process::Command::new("/usr/bin/tar")
                    .args(&argv[1..])
                    .output()
                    .map_err(|e| e.to_string())?;
                return if out.status.success() {
                    Ok(String::new())
                } else {
                    Err(String::from_utf8_lossy(&out.stderr).into_owned())
                };
            }
            if argv[0] == "/usr/bin/chown" {
                return Ok(String::new());
            }
            Err(format!("unexpected change {argv:?}"))
        }

        fn exec(&self, _: u32, argv: &[String], _: Option<&[u8]>) -> Result<Exit, String> {
            if *self.fail_current_verify.borrow() && argv[0].contains("/current/") {
                return Ok(Exit {
                    code: Some(1),
                    stdout: Vec::new(),
                    stderr: b"broken through current".to_vec(),
                });
            }
            if argv.iter().any(|a| a == "-r") {
                let code = if *self.mbregex_ok.borrow() { 0 } else { 1 };
                return Ok(Exit {
                    code: Some(code),
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                });
            }
            let with_pcov = argv.iter().any(|a| a.starts_with("extension="));
            let mut lines = vec!["[PHP Modules]".to_owned()];
            lines.extend(self.modules.borrow().iter().cloned());
            if with_pcov && *self.pcov_loads.borrow() {
                lines.push("pcov".to_owned());
            }
            lines.push(String::new());
            lines.push("[Zend Modules]".to_owned());
            lines.push("Zend OPcache".to_owned());
            Ok(Exit {
                code: Some(0),
                stdout: lines.join("\n").into_bytes(),
                stderr: Vec::new(),
            })
        }
    }

    fn make_php_archive(
        dir: &Path,
        name: &str,
        include_frankenphp: bool,
        include_pcov: bool,
    ) -> (PathBuf, String) {
        let src = dir.join(format!("src-{name}"));
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::create_dir_all(src.join("modules")).unwrap();
        let php = src.join("bin/php");
        fs::write(&php, format!("#!/bin/sh\necho {name}\n")).unwrap();
        fs::set_permissions(&php, fs::Permissions::from_mode(0o755)).unwrap();
        if include_frankenphp {
            let fp = src.join("bin/frankenphp");
            fs::write(&fp, format!("#!/bin/sh\necho frankenphp-{name}\n")).unwrap();
            fs::set_permissions(&fp, fs::Permissions::from_mode(0o755)).unwrap();
        }
        if include_pcov {
            fs::write(src.join("modules/pcov.so"), b"elf").unwrap();
        }
        let archive = dir.join(format!("{name}.tar.gz"));
        assert!(
            std::process::Command::new("/usr/bin/tar")
                .arg("-czf")
                .arg(&archive)
                .arg("-C")
                .arg(&src)
                .arg(".")
                .status()
                .unwrap()
                .success()
        );
        let sha = sha256_file(&archive).unwrap();
        (archive, sha)
    }

    fn make_composer(dir: &Path, name: &str) -> (PathBuf, String) {
        let path = dir.join(format!("composer-{name}.phar"));
        fs::write(&path, format!("#!/usr/bin/env php\n// {name}\n")).unwrap();
        let sha = sha256_file(&path).unwrap();
        (path, sha)
    }

    fn build_for(
        root: &Path,
        php: (&Path, &str),
        composer: (&Path, &str),
        require_mbregex: bool,
    ) -> Build {
        Build {
            root: root.display().to_string(),
            version: format!("{}-{}", &php.1[..12], &composer.1[..12]),
            php_archive: php.0.display().to_string(),
            php_sha256: php.1.to_owned(),
            php_version: "8.5".into(),
            composer_phar: composer.0.display().to_string(),
            composer_sha256: composer.1.to_owned(),
            require_mbregex,
        }
    }

    #[test]
    fn folders_follow_orbit_names() {
        let s = settings("orbit-omega");
        assert_eq!(root(&s, Flavor::Development), "/opt/orbit-omega-runtime");
        assert_eq!(
            root(&s, Flavor::Production),
            "/opt/orbit-omega-production-runtime"
        );
        assert_eq!(
            php(&s, Flavor::Development),
            "/opt/orbit-omega-runtime/current/php/8.5/bin/php"
        );
    }

    #[test]
    fn install_builds_a_version_with_verified_runtime_step() {
        let s = settings("orbit");
        let steps = install(&s, Flavor::Development);
        let Some(Step::RuntimeBuild(build)) = steps.last() else {
            panic!("{steps:?}")
        };
        assert_eq!(build.root, "/opt/orbit-runtime");
        assert_eq!(build.version, version());
        assert_eq!(build.php_sha256, pins::STATIC_PHP.sha256);
        assert_eq!(build.composer_sha256, pins::COMPOSER.sha256);
        assert_eq!(build.php_version, pins::PHP_VERSION);
        assert!(!build.php_archive.contains("orbit-agent"));
    }

    #[test]
    fn the_agent_folder_is_apart_from_the_runtime_folders() {
        let s = settings("orbit-omega");
        assert_eq!(s.agent_folder(), "/opt/orbit-omega-agent");
        assert_ne!(s.agent_folder(), root(&s, Flavor::Development));
    }

    #[test]
    fn refuses_wrong_artifact_digest_before_unpacking() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("runtime");
        let (php_tar, php_sha) = make_php_archive(tmp.path(), "v1", true, true);
        let (comp, comp_sha) = make_composer(tmp.path(), "v1");
        let host = FakeHost::default();

        let mut bad_php = build_for(&root, (&php_tar, &php_sha), (&comp, &comp_sha), false);
        bad_php.php_sha256 = "0".repeat(64);
        let err = converge_with(&bad_php, &host).unwrap_err();
        assert!(
            err.starts_with("runtime.artifact_digest_mismatch:"),
            "{err}"
        );
        assert_eq!(*host.tar_calls.borrow(), 0);
        assert!(!root.exists());

        let mut bad_comp = build_for(&root, (&php_tar, &php_sha), (&comp, &comp_sha), false);
        bad_comp.composer_sha256 = "1".repeat(64);
        let err = converge_with(&bad_comp, &host).unwrap_err();
        assert!(
            err.starts_with("runtime.artifact_digest_mismatch:"),
            "{err}"
        );
        assert_eq!(*host.tar_calls.borrow(), 0);
    }

    #[test]
    fn refuses_incomplete_layout_and_cleans_stage() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("runtime");
        let (comp, comp_sha) = make_composer(tmp.path(), "v1");
        let host = FakeHost::default();

        // Missing frankenphp
        let (no_fp, sha) = make_php_archive(tmp.path(), "nofp", false, true);
        let build = build_for(&root, (&no_fp, &sha), (&comp, &comp_sha), false);
        let err = converge_with(&build, &host).unwrap_err();
        assert!(err.starts_with("runtime.layout_mismatch:"), "{err}");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

        // Missing modules/pcov.so
        let (no_pcov, sha) = make_php_archive(tmp.path(), "nopcov", true, false);
        let build = build_for(&root, (&no_pcov, &sha), (&comp, &comp_sha), false);
        let err = converge_with(&build, &host).unwrap_err();
        assert!(err.starts_with("runtime.layout_mismatch:"), "{err}");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }

    #[test]
    fn refuses_missing_module_forbidden_static_module_or_missing_mbregex() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("runtime");
        let (php_tar, php_sha) = make_php_archive(tmp.path(), "v1", true, true);
        let (comp, comp_sha) = make_composer(tmp.path(), "v1");
        let build = build_for(&root, (&php_tar, &php_sha), (&comp, &comp_sha), false);

        // Missing expected module (mbstring)
        let host = FakeHost::default();
        host.modules.borrow_mut().retain(|m| m != "mbstring");
        let err = converge_with(&build, &host).unwrap_err();
        assert!(err.starts_with("runtime.modules_mismatch:"), "{err}");
        assert!(err.contains("mbstring"), "{err}");
        assert!(!root.join("current").exists());

        // Forbidden static module (pcov statically loaded without -d)
        let host = FakeHost::default();
        host.modules.borrow_mut().push("pcov".into());
        let err = converge_with(&build, &host).unwrap_err();
        assert!(err.starts_with("runtime.modules_mismatch:"), "{err}");
        assert!(err.contains("pcov"), "{err}");

        // Shared pcov.so fails to load
        let host = FakeHost::default();
        *host.pcov_loads.borrow_mut() = false;
        let err = converge_with(&build, &host).unwrap_err();
        assert!(err.starts_with("runtime.modules_mismatch:"), "{err}");

        // mbregex required but missing
        let host = FakeHost::default();
        *host.mbregex_ok.borrow_mut() = false;
        let mb_build = build_for(&root, (&php_tar, &php_sha), (&comp, &comp_sha), true);
        let err = converge_with(&mb_build, &host).unwrap_err();
        assert!(err.starts_with("runtime.modules_mismatch:"), "{err}");
        assert!(err.contains("mbregex"), "{err}");

        // mbregex required and present -> succeeds
        *host.mbregex_ok.borrow_mut() = true;
        assert_eq!(converge_with(&mb_build, &host), Ok(true));
        // Repeat -> unchanged, no tar runs
        let before_tar = *host.tar_calls.borrow();
        assert_eq!(converge_with(&mb_build, &host), Ok(false));
        assert_eq!(*host.tar_calls.borrow(), before_tar);
    }

    #[test]
    fn keeps_previous_version_prunes_older_and_rolls_back_on_post_flip_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("runtime");
        let host = FakeHost::default();

        let (p0, s0) = make_php_archive(tmp.path(), "v0", true, true);
        let (p1, s1) = make_php_archive(tmp.path(), "v1", true, true);
        let (p2, s2) = make_php_archive(tmp.path(), "v2", true, true);
        let (p3, s3) = make_php_archive(tmp.path(), "v3", true, true);
        let (comp, comp_sha) = make_composer(tmp.path(), "c1");

        let b0 = build_for(&root, (&p0, &s0), (&comp, &comp_sha), false);
        let b1 = build_for(&root, (&p1, &s1), (&comp, &comp_sha), false);
        let b2 = build_for(&root, (&p2, &s2), (&comp, &comp_sha), false);
        let b3 = build_for(&root, (&p3, &s3), (&comp, &comp_sha), false);

        assert_eq!(converge_with(&b0, &host), Ok(true));
        assert_eq!(converge_with(&b1, &host), Ok(true));
        assert_eq!(
            read_link_target(&root.join("current")).as_deref(),
            Some(b1.version.as_str())
        );
        assert_eq!(
            read_link_target(&root.join("previous")).as_deref(),
            Some(b0.version.as_str())
        );
        assert!(root.join(&b0.version).is_dir());

        // Upgrading to b2 keeps b1 as previous and prunes b0.
        assert_eq!(converge_with(&b2, &host), Ok(true));
        assert_eq!(
            read_link_target(&root.join("current")).as_deref(),
            Some(b2.version.as_str())
        );
        assert_eq!(
            read_link_target(&root.join("previous")).as_deref(),
            Some(b1.version.as_str())
        );
        assert!(root.join(&b1.version).is_dir(), "rollback copy stays");
        assert!(!root.join(&b0.version).exists(), "older version pruned");

        // Post-flip check failure during upgrade to b3 rolls back `current` to b2 and removes b3.
        *host.fail_current_verify.borrow_mut() = true;
        let err = converge_with(&b3, &host).unwrap_err();
        assert!(err.starts_with("runtime.rolled_back:"), "{err}");
        assert_eq!(
            read_link_target(&root.join("current")).as_deref(),
            Some(b2.version.as_str())
        );
        assert!(!root.join(&b3.version).exists(), "failed version removed");
        assert!(root.join(&b2.version).is_dir(), "live version intact");
    }
}
