//! Observes and changes the host APT package database and source indexes.

use rustix::fs::{fstat, openat2, FileType, Mode, OFlags, ResolveFlags, CWD};
use rustix::io::Errno;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::package::{package_ok, pin_available, plan_install_argv, plan_name, read, version_ok};
use crate::{bounded, invalid, parse, strings, Failure, System};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

/// The first line of the APT version banner.
#[derive(Debug, Serialize)]
pub struct ManagerVersion {
    version: String,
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
#[derive(Debug, Serialize)]
pub struct Plan {
    candidate: Option<String>,
    install: Vec<Install>,
    remove: Vec<String>,
}

#[derive(Debug, Serialize)]
struct Install {
    package: String,
    version: String,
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
                None => candidate(system, &package)?,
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

fn candidate(system: &impl System, package: &str) -> Result<Option<String>, Failure> {
    let argv = strings(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "/usr/bin/apt-cache",
        "policy",
        "--",
        package,
    ]);
    let stdout = system
        .run_clean(Duration::from_secs(30), &argv)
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
    let source_file = match openat2(
        CWD,
        system.path(&source_list),
        OFlags::PATH | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_SYMLINKS,
    ) {
        Ok(file) => file,
        Err(Errno::NOENT) => {
            return Err(Failure::new(
                "apt.source_missing",
                "APT source list is missing",
            ))
        }
        Err(_) => return Err(failed()),
    };
    if FileType::from_raw_mode(fstat(&source_file).map_err(|_| failed())?.st_mode)
        != FileType::RegularFile
    {
        return Err(failed());
    }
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

fn default_source(path: &str) -> bool {
    path == "/etc/apt/sources.list"
        || path
            .strip_prefix("/etc/apt/sources.list.d/")
            .is_some_and(|name| {
                name.bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
                    && matches!(
                        Path::new(name)
                            .extension()
                            .and_then(std::ffi::OsStr::to_str),
                        Some("list" | "sources")
                    )
            })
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
