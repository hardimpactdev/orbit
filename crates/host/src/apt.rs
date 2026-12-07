//! Observes and changes the host APT package database and source indexes.
//!
//! Ported from `apps/agent/crates/host/src/apt.rs` on `feat/gateway-rust-migration`. Every APT
//! source, keyring and preference read verifies its path under the system root with `openat2`
//! (`ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH`) and `FileType::RegularFile` before reading
//! or handing it to `apt-get` / `apt-cache`.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

use rustix::fs::{fstat, openat2, FileType, Mode, OFlags, ResolveFlags, CWD};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::package::{package_ok, pin_available, plan_install_argv, plan_name, read, version_ok};
use crate::{bounded, invalid, parse, strings, Failure, System};

/// Maximum bytes [`apt_file_read`] reads from one APT source, keyring, or preference file.
const MAX_APT_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

/// The first line of the APT version banner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManagerVersion {
    /// The validated `apt <version> ...` banner line.
    pub version: String,
}

/// Reads the host APT version.
///
/// # Errors
///
/// Invalid input, a failed command or an invalid version banner.
pub fn apt_manager_version(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<ManagerVersion, Failure> {
    let Empty {} = object(input)?;
    let failed = || Failure::new("apt.manager_version_failed", "APT version read failed");
    let argv = strings(&["/usr/bin/env", "LC_ALL=C", "/usr/bin/apt-get", "--version"]);
    let stdout = system
        .run_clean(Duration::from_secs(30), &argv)
        .map_err(|_| failed())?;
    let version = stdout.lines().next().ok_or_else(failed)?;
    if !version
        .strip_prefix("apt ")
        .and_then(|line| line.split_ascii_whitespace().next())
        .is_some_and(version_ok)
        || version.len() > 256
        || version.chars().any(char::is_control)
    {
        return Err(failed());
    }
    Ok(ManagerVersion {
        version: version.to_owned(),
    })
}

#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Present {
        package: String,
        version: Option<String>,
    },
    Absent {
        package: String,
    },
}

/// Exact APT candidate and the package actions reported by the resolver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Plan {
    /// Resolved candidate version, or `None` when no candidate or exact pin is offered.
    pub candidate: Option<String>,
    /// Packages `apt-get --simulate` would install or upgrade.
    pub install: Vec<Install>,
    /// Packages `apt-get --simulate` would remove or purge.
    pub remove: Vec<String>,
}

/// One package and version reported by an `Inst` line in a simulated APT plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Install {
    /// Package name, optionally architecture-qualified.
    pub package: String,
    /// Target version reported by the resolver.
    pub version: String,
}

/// Simulates installation of an exact pin or the default candidate, or simulates removal.
///
/// # Errors
///
/// Invalid input or a failed or unreadable APT query or simulation.
pub fn apt_plan(system: &impl System, input: &serde_json::Value) -> Result<Plan, Failure> {
    let mut plan = Plan {
        candidate: None,
        install: Vec::new(),
        remove: Vec::new(),
    };
    let argv = match object(input)? {
        Request::Present { package, version } => {
            if !package_ok(&package) || version.as_deref().is_some_and(|value| !version_ok(value)) {
                return Err(invalid("package or version"));
            }
            plan.candidate = match version {
                Some(version) => pin_available(system, &package, &version)
                    .map_err(|_| plan_failed())?
                    .then_some(version),
                None => candidate(system, &package, &[])?,
            };
            let Some(pin) = &plan.candidate else {
                return Ok(plan);
            };
            plan_install_argv(&package, pin)
        }
        Request::Absent { package } => {
            if !package_ok(&package) {
                return Err(invalid("package"));
            }
            plan_remove_argv(&package)
        }
    };
    let stdout = system
        .run_clean(Duration::from_secs(120), &argv)
        .map_err(|_| plan_failed())?;
    parse_plan(&stdout, &mut plan)?;
    Ok(plan)
}

/// Which APT sources and installed state [`apt_candidate`] evaluates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AptCandidateSource<'a> {
    /// All configured sources with the host's installed package state.
    All,
    /// All configured sources, ignoring the installed package state so a lower-version archive
    /// candidate beats a package that came from an unpinned custom repository.
    AllIgnoringInstalled,
    /// Only one verified regular system source file under `/etc/apt/sources.list.d/`, ignoring
    /// the installed package state.
    SourceList(&'a str),
}

/// Reads the candidate version for `package` (or checks whether `desired` is listed by
/// `apt-cache madison`) under [`AptCandidateSource`].
///
/// For [`AptCandidateSource::SourceList`], the source file is verified with `openat2`
/// (`ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH`) and `FileType::RegularFile` before
/// invoking `apt-cache`.
///
/// # Errors
///
/// Invalid package, version or source path (`host.input_invalid`), missing source file
/// (`apt.source_missing`), symlinked or non-regular source file (`apt.plan_failed`), or a failed
/// or unreadable `apt-cache` invocation (`apt.plan_failed`).
pub fn apt_candidate(
    system: &impl System,
    package: &str,
    desired: Option<&str>,
    source: AptCandidateSource<'_>,
) -> Result<Option<String>, Failure> {
    if !package_ok(package) || desired.is_some_and(|v| !version_ok(v)) {
        return Err(invalid("package or version"));
    }
    let options = match source {
        AptCandidateSource::All => Vec::new(),
        AptCandidateSource::AllIgnoringInstalled => strings(&[
            "-o",
            "Dir::State::status=/dev/null",
            "-o",
            "Dir::Cache::pkgcache=",
            "-o",
            "Dir::Cache::srcpkgcache=",
        ]),
        AptCandidateSource::SourceList(source_list) => {
            if !bounded(source_list) || !default_source(source_list) {
                return Err(invalid("source_list"));
            }
            verify_regular_file(system, source_list, "apt.source_missing", plan_failed)?;
            vec![
                "-o".into(),
                format!(
                    "Dir::Etc::sourcelist={}",
                    system.path(source_list).display()
                ),
                "-o".into(),
                "Dir::Etc::sourceparts=-".into(),
                "-o".into(),
                "Dir::State::status=/dev/null".into(),
                "-o".into(),
                "Dir::Cache::pkgcache=".into(),
                "-o".into(),
                "Dir::Cache::srcpkgcache=".into(),
            ]
        }
    };
    match desired {
        Some(exact) => {
            let mut argv = strings(&["/usr/bin/env", "LC_ALL=C", "/usr/bin/apt-cache"]);
            argv.extend(options);
            argv.extend(strings(&["madison", "--", package]));
            let stdout = system
                .run_clean(Duration::from_secs(120), &argv)
                .map_err(|_| plan_failed())?;
            Ok(madison_lists(&stdout, package, exact).then(|| exact.to_owned()))
        }
        None => candidate(system, package, &options),
    }
}

fn madison_lists(text: &str, package: &str, version: &str) -> bool {
    text.lines().any(|line| {
        let mut parts = line.split('|').map(str::trim);
        parts.next() == Some(package)
            && parts.next() == Some(version)
            && parts.next().is_some_and(|archive| !archive.is_empty())
    })
}

/// Checks whether an APT configuration file (`/etc/apt/sources.list`, `/etc/apt/sources.list.d/*.{list,sources}`,
/// `/etc/apt/keyrings/*.gpg`, or `/etc/apt/preferences.d/*.pref`) exists as a regular file without
/// following any symlink under the system root.
///
/// # Errors
///
/// `host.input_invalid` when `path` is outside the allowed APT system locations, or
/// `apt.file_invalid` when the path traverses a symlink, is not a regular file, or cannot be
/// inspected.
pub fn apt_file_present(system: &impl System, path: &str) -> Result<bool, Failure> {
    if !bounded(path) || !allowed_apt_file(path) {
        return Err(invalid("apt_file"));
    }
    match open_apt_path(system, path, OFlags::PATH | OFlags::CLOEXEC)? {
        Some(fd) => {
            let mode = fstat(&fd).map_err(|_| file_invalid(path))?.st_mode;
            if FileType::from_raw_mode(mode) != FileType::RegularFile {
                return Err(file_invalid(path));
            }
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Reads an APT configuration file (source, keyring, or preferences) using `openat2` with
/// `ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH`, verifying it is a regular file within the
/// size bound. Returns `Ok(None)` when the file or its parent directory does not exist.
///
/// # Errors
///
/// `host.input_invalid` when `path` is outside the allowed APT system locations, or
/// `apt.file_invalid` when the path traverses a symlink, is not a regular file, exceeds the size
/// limit, or cannot be read.
pub fn apt_file_read(system: &impl System, path: &str) -> Result<Option<Vec<u8>>, Failure> {
    if !bounded(path) || !allowed_apt_file(path) {
        return Err(invalid("apt_file"));
    }
    let Some(fd) = open_apt_path(system, path, OFlags::RDONLY | OFlags::CLOEXEC)? else {
        return Ok(None);
    };
    let stat = fstat(&fd).map_err(|_| file_invalid(path))?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(file_invalid(path));
    }
    let mut bytes = Vec::new();
    File::from(fd)
        .take(MAX_APT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| file_invalid(path))?;
    if u64::try_from(bytes.len()).is_ok_and(|len| len > MAX_APT_FILE_BYTES) {
        return Err(file_invalid(path));
    }
    Ok(Some(bytes))
}

fn open_apt_path(
    system: &impl System,
    path: &str,
    flags: OFlags,
) -> Result<Option<rustix::fd::OwnedFd>, Failure> {
    let root_fd = openat2(
        CWD,
        system.root(),
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::empty(),
    )
    .map_err(|_| file_invalid(path))?;
    let relative = path.trim_start_matches('/');
    match openat2(
        &root_fd,
        relative,
        flags,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
    ) {
        Ok(fd) => Ok(Some(fd)),
        Err(Errno::NOENT) => Ok(None),
        Err(_) => Err(file_invalid(path)),
    }
}

fn verify_regular_file(
    system: &impl System,
    path: &str,
    missing_code: &'static str,
    failed: impl Fn() -> Failure,
) -> Result<(), Failure> {
    let root_fd = openat2(
        CWD,
        system.root(),
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::empty(),
    )
    .map_err(|_| failed())?;
    let relative = path.trim_start_matches('/');
    let file = match openat2(
        &root_fd,
        relative,
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
    ) {
        Ok(file) => file,
        Err(Errno::NOENT) => {
            return Err(Failure::new(missing_code, "APT source list is missing"));
        }
        Err(_) => return Err(failed()),
    };
    if FileType::from_raw_mode(fstat(&file).map_err(|_| failed())?.st_mode) != FileType::RegularFile
    {
        return Err(failed());
    }
    Ok(())
}

fn file_invalid(path: &str) -> Failure {
    Failure::new(
        "apt.file_invalid",
        format!("{path} is not a regular file without symlinks"),
    )
}

fn parse_plan(stdout: &str, plan: &mut Plan) -> Result<(), Failure> {
    for line in stdout.lines() {
        if let Some(row) = line.strip_prefix("Inst ") {
            let (package, rest) = plan_row(row)?;
            let rest = if let Some(old) = rest.strip_prefix('[') {
                old.split_once(']').ok_or_else(plan_failed)?.1.trim_start()
            } else {
                rest
            };
            let version = rest
                .strip_prefix('(')
                .and_then(|fields| fields.split([' ', ')']).next())
                .filter(|value| version_ok(value))
                .ok_or_else(plan_failed)?;
            plan.install.push(Install {
                package: package.to_owned(),
                version: version.to_owned(),
            });
        } else if let Some(row) = line
            .strip_prefix("Remv ")
            .or_else(|| line.strip_prefix("Purg "))
        {
            plan.remove.push(plan_row(row)?.0.to_owned());
        }
    }
    Ok(())
}

fn plan_remove_argv(package: &str) -> Vec<String> {
    // Exact-name patterns disable APT's legacy regex and trailing +/− interpretation.
    strings(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "/usr/bin/apt-get",
        "--simulate",
        "remove",
        "--",
        &format!("?exact-name({package})"),
    ])
}

fn plan_row(row: &str) -> Result<(&str, &str), Failure> {
    let (token, rest) = row.split_once(' ').unwrap_or((row, ""));
    let name = plan_name(token).map_err(|_| plan_failed())?;
    if !package_ok(name)
        || token.split_once(':').is_some_and(|(_, arch)| {
            arch.len() > 32
                || !arch
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        })
    {
        return Err(plan_failed());
    }
    Ok((token, rest.trim_start()))
}

fn plan_failed() -> Failure {
    Failure::new("apt.plan_failed", "APT candidate or simulation failed")
}

fn candidate(
    system: &impl System,
    package: &str,
    options: &[String],
) -> Result<Option<String>, Failure> {
    let mut argv = strings(&["/usr/bin/env", "LC_ALL=C", "/usr/bin/apt-cache"]);
    argv.extend(options.iter().cloned());
    argv.extend(strings(&["policy", "--", package]));
    let stdout = system
        .run_clean(Duration::from_secs(120), &argv)
        .map_err(|_| plan_failed())?;
    if stdout.trim().is_empty() {
        return Ok(None);
    }
    let mut candidates = stdout
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("Candidate: "));
    let candidate = candidates.next().ok_or_else(plan_failed)?;
    if candidates.next().is_some() {
        return Err(plan_failed());
    }
    match candidate {
        "(none)" => Ok(None),
        version if version_ok(version) => Ok(Some(version.to_owned())),
        _ => Err(plan_failed()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallRequest {
    packages: Vec<Package>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Package {
    name: String,
    minimum_version: Option<String>,
}

/// Installs APT's candidates in one resolver transaction, with removals forbidden.
///
/// # Errors
///
/// Invalid package names, failed APT transaction, missing packages or a version below its bound.
pub fn apt_candidates_install(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<u32, Failure> {
    let InstallRequest { packages } = object(input)?;
    let mut names = std::collections::BTreeSet::new();
    if !(1..=32).contains(&packages.len())
        || packages.iter().any(|package| {
            !package_ok(&package.name)
                || package.name.ends_with(['+', '-'])
                || !names.insert(&package.name)
                || package
                    .minimum_version
                    .as_deref()
                    .is_some_and(|version| !version_ok(version))
        })
    {
        return Err(invalid("packages"));
    }
    let failed = || {
        Failure::new(
            "apt.candidates_install_failed",
            "APT candidate installation failed",
        )
    };
    let mut argv = apt_command();
    argv.extend(strings(&[
        "--no-remove",
        "install",
        "--yes",
        "--no-install-recommends",
        "--",
    ]));
    argv.extend(packages.iter().map(|package| package.name.clone()));
    system.change(900, &argv).map_err(|_| failed())?;
    for package in packages {
        let installed = read(system, &package.name)?.ok_or_else(failed)?;
        if let Some(minimum) = package.minimum_version {
            system
                .run_clean(
                    Duration::from_secs(10),
                    &strings(&[
                        "/usr/bin/dpkg",
                        "--compare-versions",
                        &installed.version,
                        "ge",
                        &minimum,
                    ]),
                )
                .map_err(|_| {
                    Failure::new(
                        "apt.minimum_version",
                        "Installed package is below its minimum version",
                    )
                })?;
        }
    }

    Ok(1)
}

fn apt_command() -> Vec<String> {
    strings(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "DEBIAN_FRONTEND=noninteractive",
        "NEEDRESTART_MODE=l",
        "/usr/bin/apt-get",
    ])
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Refresh {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    source_list: Option<String>,
    #[serde(default)]
    require_package_index: bool,
}

/// Refreshes the configured APT sources, or one file in APT's standard system source locations.
///
/// # Errors
///
/// Invalid source path, an unavailable or non-regular source, or a failed refresh.
pub fn apt_index_refresh(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let Refresh {
        source_list,
        require_package_index,
    } = object(input)?;
    let failed = || {
        Failure::new(
            "apt.index_refresh_failed",
            "APT source index refresh failed",
        )
    };
    let Some(source_list) = source_list else {
        if require_package_index {
            return Err(invalid("require_package_index"));
        }
        let mut argv = apt_command();
        argv.extend(strings(&["-o", "APT::Update::Error-Mode=any", "update"]));
        system.change(300, &argv).map_err(|_| failed())?;

        return Ok(1);
    };
    if !bounded(&source_list) || !default_source(&source_list) {
        return Err(invalid("source_list"));
    }
    verify_regular_file(system, &source_list, "apt.source_missing", failed)?;
    let source = format!("Dir::Etc::sourcelist={source_list}");
    let argv = strings(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "DEBIAN_FRONTEND=noninteractive",
        "/usr/bin/apt-get",
        "-o",
        &source,
        "-o",
        "Dir::Etc::sourceparts=-",
        "-o",
        "APT::Get::List-Cleanup=false",
        "update",
        "--error-on=any",
    ]);
    system.change(300, &argv).map_err(|_| failed())?;
    if require_package_index && !has_package_index(system, &source).map_err(|_| failed())? {
        return Err(failed());
    }
    Ok(1)
}

fn has_package_index(system: &impl System, source: &str) -> Result<bool, String> {
    let output = system.run_clean(
        Duration::from_secs(30),
        &strings(&[
            "/usr/bin/env",
            "LC_ALL=C",
            "/usr/bin/apt-get",
            "-o",
            source,
            "-o",
            "Dir::Etc::sourceparts=-",
            "indextargets",
            "--format",
            "$(FILENAME)",
            "Created-By: Packages",
        ]),
    )?;
    let lists = system.path("/var/lib/apt/lists");
    Ok(output.lines().any(|filename| {
        let path = Path::new(filename);
        path.strip_prefix(&lists).is_ok_and(|name| {
            name.components().count() == 1
                && matches!(
                    name.components().next(),
                    Some(std::path::Component::Normal(_))
                )
                && std::fs::symlink_metadata(path)
                    .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
        })
    }))
}

fn valid_apt_filename(name: &str, extensions: &[&str]) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains('/')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
        && Path::new(name)
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|ext| extensions.contains(&ext))
}

fn default_source(path: &str) -> bool {
    path == "/etc/apt/sources.list"
        || path
            .strip_prefix("/etc/apt/sources.list.d/")
            .is_some_and(|name| valid_apt_filename(name, &["list", "sources"]))
}

fn allowed_apt_file(path: &str) -> bool {
    default_source(path)
        || path
            .strip_prefix("/etc/apt/keyrings/")
            .is_some_and(|name| valid_apt_filename(name, &["gpg"]))
        || path
            .strip_prefix("/etc/apt/preferences.d/")
            .is_some_and(|name| valid_apt_filename(name, &["pref"]))
}

fn object<T: serde::de::DeserializeOwned>(input: &serde_json::Value) -> Result<T, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    parse(input).map_err(|_| invalid("input"))
}

#[path = "apt_apply.rs"]
mod apply;
pub use apply::apt_apply;

#[cfg(test)]
#[path = "apt_tests.rs"]
mod tests;
