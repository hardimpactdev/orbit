//! Caddy's binary, taken out of Caddy's pinned Debian package without installing the package, so a node's own
//! `caddy.service` (the distribution's or another Orbit's) stays untouched.
//!
//! `dpkg-deb --fsys-tarfile` decodes the package's file tree, and the bounded tar reader unpacks it under a sibling
//! staging name ([`super::super::runtime::stage`]): it refuses an escaping path, a link, a path named twice and an
//! entry cut short. Only `usr/bin/caddy` is kept, as `<versions>/<version>/caddy`, and only once it runs and reports
//! the pinned version. The version folder is renamed into place last, so a failure leaves the live binary as it was.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path};
use std::time::Duration;

use orbit_agent_tools::tarball::{self, Symlinks};
use orbit_command::{BoundedCommand, Overflow};

use super::super::runtime::stage::{self, Existing, Staged};

/// The Debian package tool, named by its full path and run with an explicit argument list.
const DPKG_DEB: &str = "/usr/bin/dpkg-deb";
/// The most bytes of error output `dpkg-deb` may print before its process group is killed.
const MAX_STDERR_BYTES: usize = 64 * 1024;
/// The most characters of `dpkg-deb`'s error output an error quotes.
const QUOTED_STDERR_CHARS: usize = 2048;
/// How long the version check may run.
const VERSION_CHECK_LIMIT: Duration = Duration::from_secs(60);
/// How often the version check is tried again while the new binary is still busy (ETXTBSY).
const BUSY_RETRIES: u32 = 10;
/// The `PATH` the decoder and the version check run with: system folders only.
const SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// The executable's path inside the package.
const PACKAGED: &str = "usr/bin/caddy";

/// Whether an executable file is at `binary`. Only [`install`] publishes one there, once it ran and reported its version.
pub(in crate::executor::roles) fn installed(binary: &Path) -> bool {
    fs::symlink_metadata(binary)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Takes Caddy `version` out of the package `deb` to `binary` (`<versions>/<version>/caddy`). An executable file
/// already at `binary` is kept. Returns whether it changed anything.
///
/// # Errors
///
/// Fails, leaving `binary` as it was, when the paths are not of that shape, the package does not decode or unpack
/// safely, lacks `usr/bin/caddy`, the binary does not run or reports another version, or the folder cannot be
/// published.
pub(in crate::executor::roles) fn install(
    deb: &Path,
    binary: &Path,
    version: &str,
) -> Result<bool, String> {
    let plain = Path::new(version).components().collect::<Vec<_>>();
    if !matches!(plain.as_slice(), [Component::Normal(_)]) || version.starts_with('.') {
        return Err(format!("Caddy version {version:?} is no folder name"));
    }
    let dir = binary.parent().filter(|dir| {
        binary.file_name().is_some_and(|name| name == "caddy")
            && dir.file_name().is_some_and(|name| name == version)
    });
    let Some(dir) = dir.filter(|_| binary.is_absolute() && deb.is_absolute()) else {
        return Err(format!(
            "Caddy {version}: {} is not <versions>/{version}/caddy, or {} is not absolute",
            binary.display(),
            deb.display()
        ));
    };
    if installed(binary) {
        return Ok(false);
    }
    let io = |what: &str, error: io::Error| format!("Caddy {version}: {what}: {error}");
    let stage = Staged::new(dir).map_err(|e| io("stage", e))?;
    let unpack = stage.path().join(".unpack");
    fs::create_dir(&unpack).map_err(|e| io("stage", e))?;
    decode(deb, &unpack)
        .map_err(|e| format!("the Caddy {version} package does not unpack: {e}"))?;
    let packaged = unpack.join(PACKAGED);
    if !fs::symlink_metadata(&packaged).is_ok_and(|meta| meta.is_file()) {
        return Err(format!("the Caddy {version} package has no {PACKAGED}"));
    }
    let staged = stage.path().join("caddy");
    fs::rename(&packaged, &staged).map_err(|e| io("install", e))?;
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o755))
        .map_err(|e| io("install", e))?;
    fs::remove_dir_all(&unpack).map_err(|e| io("install", e))?;
    prove_version(&staged, version)?;
    stage::seal(stage.path()).map_err(|e| io("set ownership and modes", e))?;
    // A version folder without an executable binary holds an interrupted earlier install; it is exchanged whole.
    stage
        .publish(Existing::Replace)
        .map_err(|e| io("publish", e))?;
    Ok(true)
}

/// Unpacks the file tree of the package `deb` into the empty folder `folder`: `dpkg-deb --fsys-tarfile` decodes it as
/// a bounded run ([`BoundedCommand`]), and the bounded tar reader unpacks what it printed with no links.
fn decode(deb: &Path, folder: &Path) -> Result<(), String> {
    decode_with(&[DPKG_DEB], deb, folder, DECODE)
}

/// The bounds of one decoder run.
#[derive(Debug, Clone, Copy)]
struct Bounds {
    /// How long the decoder may run before its whole process group is killed.
    time: Duration,
    /// The most bytes of file tree it may print before its whole process group is killed.
    bytes: usize,
}

/// `dpkg-deb`'s bounds: the pinned package's tree is about 51 MB and decodes in about a second.
const DECODE: Bounds = Bounds {
    time: Duration::from_secs(300),
    bytes: 256 * 1024 * 1024,
};

/// Runs the decoder `argv` with `--fsys-tarfile <deb>` appended, in a process group of its own that is killed whole and
/// reaped at the time or output bound, so neither a stalled decoder nor a descendant that keeps its output open can
/// hold the step. The tree is unpacked only once the decoder has exited cleanly.
fn decode_with(argv: &[&str], deb: &Path, folder: &Path, bounds: Bounds) -> Result<(), String> {
    let Some((program, leading)) = argv.split_first() else {
        return Err("no decoder".into());
    };
    let mut command = BoundedCommand::new(program, bounds.time);
    command
        .args(leading)
        .arg("--fsys-tarfile")
        .arg(deb)
        .env_clear()
        .env("PATH", SYSTEM_PATH)
        .env("LC_ALL", "C")
        .stdout_limit(bounds.bytes)
        .stderr_limit(MAX_STDERR_BYTES)
        .on_overflow(Overflow::Kill);
    let output = command.run().map_err(|error| match error {
        orbit_command::Error::TimedOut(_) => {
            format!("dpkg-deb did not finish within {} s", bounds.time.as_secs())
        }
        orbit_command::Error::OutputLimit(_) => format!(
            "dpkg-deb printed more than {} bytes of file tree or {MAX_STDERR_BYTES} of errors",
            bounds.bytes
        ),
        error => format!("dpkg-deb: {error}"),
    })?;
    if !output.success() {
        let said = output.stderr_lossy();
        let said: String = said.trim().chars().take(QUOTED_STDERR_CHARS).collect();
        return Err(if said.is_empty() {
            format!("dpkg-deb {}", output.status)
        } else {
            format!("dpkg-deb {}: {said}", output.status)
        });
    }
    tarball::unpack_tar_stream(output.stdout.as_slice(), folder, Symlinks::Reject)
        .map_err(|e| e.to_string())
}

/// Runs the staged binary's `version` with a cleared environment and a scratch home, and compares the version it
/// prints first (`v<version> h1:<sum>`) with the pin.
fn prove_version(staged: &Path, version: &str) -> Result<(), String> {
    let scratch = tempfile::Builder::new()
        .prefix("orbit-caddy-check-")
        .tempdir()
        .map_err(|e| format!("Caddy {version}: scratch home: {e}"))?;
    let mut attempt = 0;
    let output = loop {
        let mut command = BoundedCommand::new(staged, VERSION_CHECK_LIMIT);
        command
            .arg("version")
            .env_clear()
            .env("PATH", SYSTEM_PATH)
            .env("HOME", scratch.path())
            .discard_stderr();
        match command.run() {
            // A process another thread forks while the binary is still open for writing holds it open until that
            // child execs; executing it in that window fails with ETXTBSY, so it is tried again shortly.
            Err(orbit_command::Error::Spawn(error))
                if error.raw_os_error() == Some(libc::ETXTBSY) && attempt < BUSY_RETRIES =>
            {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(20 * u64::from(attempt)));
            }
            Err(error) => return Err(format!("Caddy {version} does not run: {error}")),
            Ok(output) => break output,
        }
    };
    if !output.success() {
        return Err(format!("Caddy {version} does not run"));
    }
    let stdout = output.stdout_lossy();
    let got = stdout.split_whitespace().next().unwrap_or_default();
    if got != format!("v{version}") {
        return Err(format!(
            "the Caddy {version} package holds {:?}",
            stdout.trim()
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(in crate::executor::roles) mod tests;
