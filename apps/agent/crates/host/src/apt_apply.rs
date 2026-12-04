use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::{object, parse_plan, plan_remove_argv, Plan};
use crate::package::{package_ok, plan_install_argv, read, version_ok};
use crate::{absolute, invalid, sha256, strings, Failure, System, DIGEST};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    package: String,
    expected: Expected,
    desired: Desired,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Expected {
    // Require the field even when the expected package is absent.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    coordinate: Option<String>,
    held: bool,
}

#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Desired {
    Present {
        version: String,
        archive: Option<Archive>,
    },
    Absent,
}

impl Desired {
    fn coordinate(&self) -> Option<&str> {
        match self {
            Self::Present { version, .. } => Some(version),
            Self::Absent => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Archive {
    path: String,
    sha256: String,
}

const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

/// Applies a single exact-package change after checking the prior state and live resolver plan.
///
/// # Errors
///
/// Invalid input, lock contention, changed prior state, a hold, a wider plan, or a failed package manager call.
pub fn apt_apply(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let Input {
        package,
        expected,
        desired,
    } = object(input)?;
    let wanted = desired.coordinate();
    let archive = match &desired {
        Desired::Present { archive, .. } => archive.as_ref(),
        Desired::Absent => None,
    };
    if !package_ok(&package)
        || expected
            .coordinate
            .as_deref()
            .is_some_and(|version| !version_ok(version))
        || (expected.coordinate.is_none() && expected.held)
        || wanted.is_some_and(|version| !version_ok(version))
        || archive.is_some_and(|archive| {
            !absolute(&archive.path)
                || !archive.path.as_bytes().ends_with(b".deb")
                || !DIGEST.is_match(&archive.sha256)
        })
    {
        return Err(invalid("package coordinate or hold"));
    }

    let deadline = Instant::now() + Duration::from_secs(300);
    let _frontend = lock(system, "/var/lib/dpkg/lock-frontend", deadline)?;
    // Drain an earlier dpkg process that may still hold the database lock after its frontend exited.
    let database = lock(system, "/var/lib/dpkg/lock", deadline)?;
    let installed = read(system, &package)?;
    let prior = installed.as_ref().map(|row| row.version.as_str());
    let held = installed.as_ref().is_some_and(|row| row.held);
    if prior != expected.coordinate.as_deref() || held != expected.held {
        return Err(Failure::new(
            "apt.prior_changed",
            "Installed coordinate or hold changed",
        ));
    }
    if prior == wanted {
        return Ok(0);
    }
    if held {
        return Err(Failure::new("package.held", "Package is held"));
    }

    let local = archive
        .map(|archive| stage_local_archive(system, archive))
        .transpose()?;
    check_plan(
        system,
        &package,
        wanted,
        local.as_ref().map(|(_, path)| path.as_str()),
    )?;
    let mut argv = strings(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "DEBIAN_FRONTEND=noninteractive",
        "DPKG_FRONTEND_LOCKED=true",
        "/usr/bin/dpkg",
    ]);
    let stage = if let Some(local) = local {
        Some(local)
    } else {
        wanted
            .map(|version| stage_archive(system, &package, version))
            .transpose()?
    };
    if let Some((_, archive)) = &stage {
        verify_coordinate(system, archive, &package, wanted.ok_or_else(apply_failed)?)?;
        argv.extend(strings(&["--force-confold", "--install", "--", archive]));
    } else {
        argv.extend(strings(&["--remove", "--", &package]));
    }

    // dpkg takes the inner lock itself. Other frontends still cannot enter.
    drop(database);
    system.change(900, &argv).map_err(|_| apply_failed())?;
    let installed = read(system, &package)?;
    if installed.as_ref().map(|row| row.version.as_str()) != wanted
        || installed.is_some_and(|row| row.held)
    {
        return Err(apply_failed());
    }
    Ok(1)
}

#[derive(Debug)]
struct PackageLock(File);

impl Drop for PackageLock {
    fn drop(&mut self) {
        // A concurrent fork can retain this open file description until exec.
        let _ = set_ofd_lock(&self.0, libc::F_UNLCK);
    }
}

fn set_ofd_lock(file: &File, kind: libc::c_int) -> std::io::Result<()> {
    let request = libc::flock {
        l_type: libc::c_short::try_from(kind).map_err(std::io::Error::other)?,
        l_whence: libc::c_short::try_from(libc::SEEK_SET).map_err(std::io::Error::other)?,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    // SAFETY: file owns the fd and request is a valid flock for the duration of the call.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &request) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

fn lock(system: &impl System, path: &str, deadline: Instant) -> Result<PackageLock, Failure> {
    let busy = || {
        Failure::new(
            "apt.lock_unavailable",
            "Could not acquire the package manager lock",
        )
    };
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o640)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(system.path(path))
        .map_err(|_| busy())?;
    if !file.metadata().map_err(|_| busy())?.is_file() {
        return Err(busy());
    }
    loop {
        // OFD locks conflict with the POSIX locks used by APT and dpkg, including between threads here.
        match set_ofd_lock(&file, libc::F_WRLCK) {
            Ok(()) => return Ok(PackageLock(file)),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EACCES | libc::EAGAIN | libc::EINTR)
                ) && Instant::now() < deadline => {}
            Err(_) => return Err(busy()),
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn check_plan(
    system: &impl System,
    package: &str,
    wanted: Option<&str>,
    archive: Option<&str>,
) -> Result<(), Failure> {
    let scope = || {
        Failure::new(
            "apt.plan_changed",
            "APT plan exceeds the requested package change",
        )
    };
    let argv = match wanted {
        Some(version) => {
            let mut argv = plan_install_argv(package, version);
            if let Some(archive) = archive {
                archive.clone_into(argv.last_mut().ok_or_else(apply_failed)?);
            }
            argv
        }
        None => plan_remove_argv(package),
    };
    let stdout = system
        .run_clean(Duration::from_secs(120), &argv)
        .map_err(|_| apply_failed())?;
    let mut plan = Plan {
        candidate: None,
        install: Vec::new(),
        remove: Vec::new(),
    };
    parse_plan(&stdout, &mut plan)?;
    // An architecture-qualified plan needs a coordinate that this action does not accept.
    if stdout.lines().any(|line| {
        line.starts_with("Purg ")
            || line.strip_prefix("Conf ").is_some_and(|row| {
                wanted.is_none() || row.split_ascii_whitespace().next() != Some(package)
            })
    }) {
        return Err(scope());
    }
    match (wanted, plan.install.as_slice(), plan.remove.as_slice()) {
        (Some(version), [install], [])
            if install.package == package && install.version == version =>
        {
            Ok(())
        }
        (None, [], [remove]) if remove == package => Ok(()),
        _ => Err(scope()),
    }
}

fn stage_local_archive(
    system: &impl System,
    archive: &Archive,
) -> Result<(tempfile::TempDir, String), Failure> {
    let bad = || {
        Failure::new(
            "apt.archive_mismatch",
            "The local archive does not match the signed digest",
        )
    };
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(system.path(&archive.path))
        .map_err(|_| bad())?;
    let metadata = file.metadata().map_err(|_| bad())?;
    if !metadata.is_file() || metadata.len() > MAX_ARCHIVE_BYTES {
        return Err(bad());
    }
    let mut bytes = Vec::new();
    file.take(MAX_ARCHIVE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| bad())?;
    if u64::try_from(bytes.len()).map_or(true, |length| length > MAX_ARCHIVE_BYTES)
        || sha256(&bytes) != archive.sha256
    {
        return Err(bad());
    }
    let dir = tempfile::Builder::new()
        .prefix("apt-apply-")
        .tempdir_in(system.path("/var/tmp"))
        .map_err(|_| apply_failed())?;
    let path = dir.path().join("package.deb");
    std::fs::write(&path, bytes).map_err(|_| apply_failed())?;
    let path = path
        .into_os_string()
        .into_string()
        .map_err(|_| apply_failed())?;
    Ok((dir, path))
}

fn stage_archive(
    system: &impl System,
    package: &str,
    version: &str,
) -> Result<(tempfile::TempDir, String), Failure> {
    let dir = tempfile::Builder::new()
        .prefix("apt-apply-")
        .tempdir_in(system.path("/var/tmp"))
        .map_err(|_| apply_failed())?;
    let path = dir.path().to_str().ok_or_else(apply_failed)?;
    system
        .change(
            300,
            &strings(&[
                "/usr/bin/env",
                "-C",
                path,
                "LC_ALL=C",
                "/usr/bin/apt-get",
                "download",
                "--",
                &format!("{package}={version}"),
            ]),
        )
        .map_err(|_| apply_failed())?;
    let mut entries = dir.path().read_dir().map_err(|_| apply_failed())?;
    let entry = entries
        .next()
        .ok_or_else(apply_failed)?
        .map_err(|_| apply_failed())?;
    if entries.next().is_some() || !entry.file_type().map_err(|_| apply_failed())?.is_file() {
        return Err(apply_failed());
    }
    let archive = entry
        .path()
        .into_os_string()
        .into_string()
        .map_err(|_| apply_failed())?;
    Ok((dir, archive))
}

fn verify_coordinate(
    system: &impl System,
    archive: &str,
    package: &str,
    version: &str,
) -> Result<(), Failure> {
    let coordinate = system
        .run_clean(
            Duration::from_secs(30),
            &strings(&[
                "/usr/bin/env",
                "LC_ALL=C",
                "/usr/bin/dpkg-deb",
                "--show",
                "--showformat=${Package}\t${Version}\n",
                "--",
                archive,
            ]),
        )
        .map_err(|_| apply_failed())?;
    if coordinate != format!("{package}\t{version}\n") {
        return Err(apply_failed());
    }
    Ok(())
}

fn apply_failed() -> Failure {
    Failure::new("apt.apply_failed", "Single-package APT change failed")
}

#[cfg(test)]
#[path = "apt_apply_tests.rs"]
mod tests;
