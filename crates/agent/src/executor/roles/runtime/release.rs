//! A PHP or Bun patch release, unpacked from its pinned archive into `<root>/{php,bun}/<patch>`.
//!
//! - PHP is the whole static build (`bin/php`, `bin/frankenphp`, `modules/`, its manifests) from a `.tar.gz` that may
//!   hold no links. Before it is published, and again on every converge that finds it, [`super::verify_php`] checks its
//!   executables and modules against the static PHP definition of its minor, and PHP must report the pinned patch.
//! - Bun is the official release `.zip`, whose one folder (`bun-linux-x64`, `bun-linux-x64-baseline`, or
//!   `bun-linux-aarch64` matching the node's Linux architecture) holds `bun`. Only that file is taken, as `bin/bun`,
//!   with `bin/bunx` a relative link to it; it must report the pinned patch.
//!
//! A folder that exists is complete. A new one unpacks under a sibling staging name, is checked, owned by root (when
//! the agent runs as root) and sealed, and is renamed into place last ([`super::stage`]), so a failure or an
//! interrupted run leaves every published folder and live link as it was, and the next run starts the stage afresh.

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use orbit_agent_tools::tarball::{self, Symlinks};
use orbit_agent_tools::zip;
use orbit_command::BoundedCommand;
use orbit_host::System;
use orbit_proto::role_settings::LinuxArchitecture;

use super::stage::{self, Existing, Staged};

/// How long Bun's version check may run.
const VERSION_CHECK_LIMIT: Duration = Duration::from_secs(60);
/// How long PHP's version check may run, in seconds, as [`super::verify_php`] runs PHP.
const PHP_CHECK_SECONDS: u32 = 30;
/// The `PATH` a version check runs with: system folders only, never the runtime's own.
const CHECK_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// The largest `bun` a release zip may unpack to (the 1.x binaries are about 100 MiB).
const MAX_BUN_BYTES: u64 = 512 * 1024 * 1024;

/// A versioned language runtime served per minor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Php,
    Bun,
}

impl Language {
    /// The tool folder under the runtime root, and the name steps describe it by.
    pub fn folder(self) -> &'static str {
        match self {
            Self::Php => "php",
            Self::Bun => "bun",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Php => "PHP",
            Self::Bun => "Bun",
        }
    }
}

/// Unpacks `language` `version` of `minor` from `archive` at `<root>/<language>/<version>`. Returns whether it changed
/// anything. An existing PHP folder is checked again.
///
/// # Errors
///
/// Fails, leaving every published folder as it was, when no verified artifact is pinned for `arch`, the version is no
/// folder name, the archive does not unpack safely or lacks a required file, the release does not run, reports another
/// version or (PHP) lacks a required module, or the folder cannot be published.
pub(in crate::executor::roles) fn install(
    language: Language,
    root: &Path,
    minor: &str,
    version: &str,
    arch: LinuxArchitecture,
    archive: Option<&super::Download>,
    system: &impl System,
) -> Result<bool, String> {
    let label = language.label();
    if !stage::plain_name(version) {
        return Err(format!("{label} version {version:?} is no folder name"));
    }
    let dir = root.join(language.folder()).join(version);
    let io = |what: &str, error: io::Error| format!("{label} {version}: {what}: {error}");
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() => {
            if language == Language::Php {
                check_php(&dir, minor, version, system)?;
            }
            return Ok(false);
        }
        Ok(_) => {
            return Err(format!(
                "{label} {version}: {} is not a folder",
                dir.display()
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io("read", error)),
    }
    let archive = archive.ok_or_else(|| missing_pin_error(language, minor, version, arch))?;
    let archive = archive.obtain()?;
    let stage = Staged::new(&dir).map_err(|e| io("stage", e))?;
    match language {
        Language::Php => {
            tarball::unpack_tree(archive, stage.path(), Symlinks::Reject)
                .map_err(|e| format!("the {label} {version} archive does not unpack: {e}"))?;
        }
        Language::Bun => {
            let bin = stage.path().join("bin");
            fs::create_dir(&bin).map_err(|e| io("stage", e))?;
            let expected = match arch {
                LinuxArchitecture::X86_64 => "bun-linux-x64*/bun",
                LinuxArchitecture::Aarch64 => "bun-linux-aarch64/bun",
            };
            zip::extract_one(
                archive,
                |name| is_bun(name, arch),
                &bin.join("bun"),
                MAX_BUN_BYTES,
            )
            .map_err(|e| format!("the {label} {version} archive has no single {expected}: {e}"))?;
            std::os::unix::fs::symlink("bun", bin.join("bunx")).map_err(|e| io("link bunx", e))?;
        }
    }
    stage::seal(stage.path()).map_err(|e| io("set ownership and modes", e))?;
    match language {
        Language::Php => check_php(stage.path(), minor, version, system)?,
        Language::Bun => prove_bun(stage.path(), version)?,
    }
    stage
        .publish(Existing::Keep)
        .map_err(|e| io("publish", e))?;
    Ok(true)
}

/// Clear error returned when Core YAML has no verified artifact for `arch` yet.
pub(in crate::executor::roles) fn missing_pin_error(
    language: Language,
    minor: &str,
    version: &str,
    arch: LinuxArchitecture,
) -> String {
    format!(
        "{} {minor} ({version}) has no verified linux-{} artifact pinned in core.yaml yet",
        language.label(),
        arch.machine()
    )
}

/// Whether `name` is the Bun binary in a release zip's one folder for `arch`.
fn is_bun(name: &str, arch: LinuxArchitecture) -> bool {
    name.split_once('/').is_some_and(|(top, rest)| {
        let folder_ok = match arch {
            LinuxArchitecture::X86_64 => top.starts_with("bun-linux-x64"),
            LinuxArchitecture::Aarch64 => top == "bun-linux-aarch64",
        };
        folder_ok && rest == "bun"
    })
}

/// The build's modules and FrankenPHP, then the patch PHP itself reports.
fn check_php(dir: &Path, minor: &str, version: &str, system: &impl System) -> Result<(), String> {
    super::verify_php(dir, minor, system)?;
    let argv = [
        dir.join("bin/php").to_string_lossy().into_owned(),
        "-n".to_owned(),
        "-r".to_owned(),
        "echo PHP_VERSION;".to_owned(),
    ];
    let output = system
        .exec(PHP_CHECK_SECONDS, &argv, None)
        .map_err(|_| format!("PHP {version} does not run"))?;
    if !output.success() {
        return Err(format!("PHP {version} does not run"));
    }
    let got = output.stdout();
    if got != version {
        return Err(format!("the PHP {version} archive holds PHP {got}"));
    }
    Ok(())
}

/// Runs the staged `bun --version` with a scratch home and temporary folder, so the check writes nothing into the
/// release or any user's home, and compares what it prints with the pinned patch.
fn prove_bun(staged: &Path, version: &str) -> Result<(), String> {
    let scratch = tempfile::Builder::new()
        .prefix("orbit-bun-check-")
        .tempdir()
        .map_err(|e| format!("Bun {version}: scratch home: {e}"))?;
    let home = scratch.path();
    // Just unpacked: a process another thread forks while the file was still open for writing can refuse it briefly.
    let output = super::tools::run_unpacked(|| {
        let mut command = BoundedCommand::new(staged.join("bin/bun"), VERSION_CHECK_LIMIT);
        command
            .arg("--version")
            .env_clear()
            .env("PATH", CHECK_PATH)
            .env("HOME", home)
            .env("TMPDIR", home)
            .env("BUN_INSTALL", home)
            .env("DO_NOT_TRACK", "1")
            .discard_stderr();
        command
    })
    .map_err(|_| format!("Bun {version} does not run"))?;
    if !output.success() {
        return Err(format!("Bun {version} does not run"));
    }
    let stdout = output.stdout_lossy();
    let got = stdout.trim_end_matches('\n');
    if got != version {
        return Err(format!("the Bun {version} archive holds Bun {got}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
