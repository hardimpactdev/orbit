//! `package.ensure`: one Debian package at one exact version, or absent. It reads the installed version with `dpkg-query`,
//! installs or removes only that package with a fixed `apt-get` or `dpkg` argv, and reads it back. The install runs only
//! when `apt-get --simulate` of that same argument list would install or upgrade no other package.
//!
//! A package `dpkg-query` reports as `hold ok installed` is installed. At the asked version a present order changes
//! nothing. At any other version, or when the order asks for absence, it fails `package.held` and runs no `apt-get` and no
//! `dpkg --remove`. Repository setup (a source, a keyring, a preference, `apt-get update`) is outside this primitive.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{invalid, parse, strings, Failure, System};

/// How long a `dpkg-query` or `apt-cache` read may take.
const QUERY: Duration = Duration::from_secs(30);
/// How long `apt-get install` may take. It covers `DPkg::Lock::Timeout=300`. The simulation uses the same limit.
const INSTALL_SECONDS: u32 = 900;
/// How long `dpkg --remove` may take.
const REMOVE_SECONDS: u32 = 120;

/// `dpkg-query --showformat`: the package, its three-word status and its version, one row per line.
const SHOW: &str = "--showformat=${Package}\t${Status}\t${Version}\n";

#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Input {
    Present(Present),
    Absent(Absent),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Present {
    package: String,
    version: String,
    #[serde(default)]
    verify_only: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Absent {
    package: String,
}

/// The installed package, from the rows `dpkg-query` answered.
pub(crate) struct Installed {
    pub(crate) version: String,
    /// Any installed row is `hold ok installed`.
    pub(crate) held: bool,
}

/// The package database observation for one package name.
#[derive(Debug, Serialize)]
pub struct PackageRead {
    present: bool,
    coordinate: Option<String>,
    held: bool,
}

/// Reads the installed Debian coordinate and hold state for one package.
///
/// # Errors
///
/// Invalid input or an ambiguous or unreadable package record.
pub fn package_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<PackageRead, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    let Absent { package } = parse(input).map_err(|_| invalid("input"))?;
    if !package_ok(&package) {
        return Err(invalid("package"));
    }
    let failed = || Failure::new("package.read_failed", "package database read failed");
    let installed = read(system, &package).map_err(|_| failed())?;
    if installed
        .as_ref()
        .is_some_and(|row| !version_ok(&row.version))
    {
        return Err(failed());
    }
    Ok(PackageRead {
        present: installed.is_some(),
        held: installed.as_ref().is_some_and(|row| row.held),
        coordinate: installed.map(|row| row.version),
    })
}

/// Converges one Debian package to the order's exact version, or to absent, and answers how many changes it made.
///
/// The input is `{"package", "state": "present", "version"}` or `{"package", "state": "absent"}`. A repeat answers `0`.
/// An unavailable pin answers `package.unavailable` and leaves the installed package. A transaction that would install
/// or upgrade another package answers `package.transaction` before the install. A read-back that is not the pin answers
/// `package.version_mismatch` and removes nothing.
///
/// # Errors
///
/// `host.input_invalid` for an input outside its shape, including a command or an argument list; `package.held` for a
/// held package that is not already at the asked version, or for a removal of a held package; `package.unavailable` for
/// a pin `apt-cache madison` does not list; `package.transaction` for a simulated transaction that would install or
/// upgrade another package; `package.version_mismatch` for a read-back that is not the pin; and `package.ensure_failed`
/// for a read, a change or a removal's read-back that fails.
pub fn package_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if !input.is_object() {
        return Err(invalid("input"));
    }
    match parse(input)? {
        Input::Present(wanted) => {
            if !package_ok(&wanted.package) || !version_ok(&wanted.version) {
                return Err(invalid("package"));
            }
            present(system, &wanted.package, &wanted.version, wanted.verify_only)
        }
        Input::Absent(wanted) => {
            if !package_ok(&wanted.package) {
                return Err(invalid("package"));
            }
            absent(system, &wanted.package)
        }
    }
}

#[expect(clippy::fn_params_excessive_bools, reason = "The verify-only flag is the admitted package request field")]
fn present(
    system: &impl System,
    package: &str,
    version: &str,
    verify_only: bool,
) -> Result<u32, Failure> {
    match read(system, package)? {
        Some(installed) if installed.version == version => Ok(0),
        _ if verify_only => Err(Failure::new(
            "package.version_mismatch",
            "The installed coordinate changed",
        )),
        Some(installed) if installed.held => {
            let found = installed.version;
            Err(Failure::new(
                "package.held",
                format!("{package} is held at {found}"),
            ))
        }
        Some(_) | None => {
            if !pin_available(system, package, version)? {
                return Err(Failure::new(
                    "package.unavailable",
                    format!("{package}={version}"),
                ));
            }
            install(system, package, version)?;
            match read(system, package)? {
                Some(installed) if installed.version == version => Ok(1),
                Some(installed) => {
                    let found = installed.version;
                    Err(Failure::new(
                        "package.version_mismatch",
                        format!("{package} is {found}"),
                    ))
                }
                None => Err(Failure::new(
                    "package.ensure_failed",
                    format!("{package} is absent after install"),
                )),
            }
        }
    }
}

fn absent(system: &impl System, package: &str) -> Result<u32, Failure> {
    match read(system, package)? {
        None => Ok(0),
        Some(installed) if installed.held => {
            let found = installed.version;
            Err(Failure::new(
                "package.held",
                format!("{package} is held at {found}"),
            ))
        }
        Some(_) => {
            remove(system, package)?;
            if read(system, package)?.is_none() {
                Ok(1)
            } else {
                Err(Failure::new(
                    "package.ensure_failed",
                    format!("{package} is still installed"),
                ))
            }
        }
    }
}

/// The installed version, or `None` when the package is not installed. Configuration files left behind count as absent.
pub(crate) fn read(system: &impl System, package: &str) -> Result<Option<Installed>, Failure> {
    let absent = format!("dpkg-query: no packages found matching {package}");
    match system.run_clean(QUERY, &query_argv(package)) {
        Ok(stdout) => parse_rows(package, &stdout),
        Err(detail) if detail == absent => Ok(None),
        Err(detail) => Err(Failure::new(
            "package.ensure_failed",
            format!("dpkg-query: {detail}"),
        )),
    }
}

fn parse_rows(package: &str, stdout: &str) -> Result<Option<Installed>, Failure> {
    let mut found: Option<Installed> = None;
    for line in stdout.lines() {
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split('\t');
        let name = fields.next();
        let status = fields.next();
        let version = fields.next();
        let extra = fields.next();
        let (Some(name), Some(status), Some(version), None) = (name, status, version, extra) else {
            return Err(Failure::new("package.ensure_failed", "dpkg-query row"));
        };
        if name != package {
            return Err(Failure::new("package.ensure_failed", "dpkg-query package"));
        }
        match status {
            "install ok installed" => note_free(&mut found, version)?,
            "hold ok installed" => note_held(&mut found, version)?,
            "deinstall ok config-files"
            | "deinstall ok not-installed"
            | "purge ok config-files"
            | "purge ok not-installed"
            | "unknown ok config-files"
            | "unknown ok not-installed" => {}
            _ => return Err(Failure::new("package.ensure_failed", "dpkg-query status")),
        }
    }
    Ok(found)
}

/// Records one installed row that is not held. Two installed versions of the same package refuse.
fn note_free(found: &mut Option<Installed>, version: &str) -> Result<(), Failure> {
    if let Some(installed) = found {
        return same_version(installed, version);
    }
    *found = Some(Installed {
        version: version.to_owned(),
        held: false,
    });
    Ok(())
}

/// Records one held row. Two installed versions of the same package refuse.
fn note_held(found: &mut Option<Installed>, version: &str) -> Result<(), Failure> {
    if let Some(installed) = found {
        same_version(installed, version)?;
        installed.held = true;
        return Ok(());
    }
    *found = Some(Installed {
        version: version.to_owned(),
        held: true,
    });
    Ok(())
}

fn same_version(installed: &Installed, version: &str) -> Result<(), Failure> {
    if installed.version == version {
        return Ok(());
    }
    versions_differ()
}

fn versions_differ() -> Result<(), Failure> {
    Err(Failure::new(
        "package.ensure_failed",
        "dpkg-query versions differ",
    ))
}

/// Whether `apt-cache madison` lists this exact version in some archive.
pub(crate) fn pin_available(
    system: &impl System,
    package: &str,
    version: &str,
) -> Result<bool, Failure> {
    let stdout = system
        .run_clean(QUERY, &madison_argv(package))
        .map_err(|detail| {
            Failure::new(
                "package.ensure_failed",
                format!("apt-cache madison: {detail}"),
            )
        })?;
    Ok(stdout.lines().any(|line| {
        let mut parts = line.split('|');
        let name = parts.next().map(str::trim);
        let found = parts.next().map(str::trim);
        let archive = parts.next().map(str::trim);
        name == Some(package)
            && found == Some(version)
            && archive.is_some_and(|archive| !archive.is_empty())
    }))
}

fn install(system: &impl System, package: &str, version: &str) -> Result<(), Failure> {
    let stdout = system
        .run_clean(
            Duration::from_secs(u64::from(INSTALL_SECONDS)),
            &apt_argv(package, version, Apt::Simulate),
        )
        .map_err(|detail| {
            Failure::new(
                "package.ensure_failed",
                format!("apt-get --simulate: {detail}"),
            )
        })?;
    transaction(&stdout, package, version)?;
    system
        .change(INSTALL_SECONDS, &apt_argv(package, version, Apt::Install))
        .map_err(|detail| {
            Failure::new(
                "package.ensure_failed",
                format!("apt-get install: {detail}"),
            )
        })?;
    Ok(())
}

/// Refuses a simulated transaction that would install or upgrade any package but the pin, before the host changes.
fn transaction(stdout: &str, package: &str, version: &str) -> Result<(), Failure> {
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix("Inst ") {
            if let Some(other) = other_inst(rest, package)? {
                return Err(Failure::new(
                    "package.transaction",
                    format!("{package}={version} would {other}"),
                ));
            }
        } else if let Some(rest) = line.strip_prefix("Remv ") {
            let name = plan_name(rest)?;
            return Err(Failure::new(
                "package.transaction",
                format!("{package}={version} would remove {name}"),
            ));
        }
    }
    Ok(())
}

/// `upgrade <name>` or `install <name>` when this `Inst` line is not the requested package.
fn other_inst(rest: &str, package: &str) -> Result<Option<String>, Failure> {
    let mut tokens = rest.split_whitespace();
    let Some(token) = tokens.next() else {
        return Err(Failure::new(
            "package.ensure_failed",
            "apt-get --simulate Inst",
        ));
    };
    let name = plan_name(token)?.to_owned();
    if name == package {
        return Ok(None);
    }
    let verb = match tokens.next() {
        Some(token) if token.starts_with('[') && token.ends_with(']') => "upgrade",
        _ => "install",
    };
    Ok(Some(format!("{verb} {name}")))
}

/// The package in an `Inst` or `Remv` token, without an architecture qualifier.
pub(crate) fn plan_name(token: &str) -> Result<&str, Failure> {
    match token.split_once(':') {
        Some((name, arch)) if !name.is_empty() && !arch.is_empty() => Ok(name),
        Some(_) => Err(Failure::new(
            "package.ensure_failed",
            "apt-get --simulate package",
        )),
        None => Ok(token),
    }
}

fn remove(system: &impl System, package: &str) -> Result<(), Failure> {
    system
        .change(REMOVE_SECONDS, &remove_argv(package))
        .map_err(|detail| {
            Failure::new("package.ensure_failed", format!("dpkg --remove: {detail}"))
        })?;
    Ok(())
}

fn query_argv(package: &str) -> Vec<String> {
    strings(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "/usr/bin/dpkg-query",
        "--show",
        SHOW,
        "--",
        package,
    ])
}

fn madison_argv(package: &str) -> Vec<String> {
    strings(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "/usr/bin/apt-cache",
        "madison",
        "--",
        package,
    ])
}

/// Simulate the guarded install, apply it, or report a plan that also includes potential removals.
#[derive(Clone, Copy)]
enum Apt {
    Simulate,
    Plan,
    Install,
}

pub(crate) fn plan_install_argv(package: &str, version: &str) -> Vec<String> {
    apt_argv(package, version, Apt::Plan)
}

fn apt_argv(package: &str, version: &str, mode: Apt) -> Vec<String> {
    let pin = format!("{package}={version}");
    let mut argv = strings(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "DEBIAN_FRONTEND=noninteractive",
        "/usr/bin/apt-get",
        "-o",
        "DPkg::Lock::Timeout=300",
        "-o",
        "Dpkg::Options::=--force-confdef",
        "-o",
        "Dpkg::Options::=--force-confold",
    ]);
    if !matches!(mode, Apt::Install) {
        argv.push("--simulate".to_owned());
    }
    argv.extend(strings(&["install", "--yes", "--no-install-recommends"]));
    if !matches!(mode, Apt::Plan) {
        argv.push("--no-remove".to_owned());
    }
    argv.extend(strings(&["--allow-downgrades", "--"]));
    argv.push(pin);
    argv
}

fn remove_argv(package: &str) -> Vec<String> {
    strings(&[
        "/usr/bin/env",
        "LC_ALL=C",
        "DEBIAN_FRONTEND=noninteractive",
        "/usr/bin/dpkg",
        "--remove",
        "--",
        package,
    ])
}

/// A Debian package name: a lower-case letter or digit, then those or `+`, `-` and `.`, 2 to 255 characters.
pub(crate) fn package_ok(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (2..=255).contains(&name.len())
        && (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|symbol| {
            symbol.is_ascii_lowercase()
                || symbol.is_ascii_digit()
                || matches!(symbol, '+' | '-' | '.')
        })
}

/// One Debian version, compared as text: an optional epoch, then an upstream version that starts with a digit.
pub(crate) fn version_ok(value: &str) -> bool {
    if value.is_empty() || value.len() > 255 {
        return false;
    }
    let (epoch, upstream) = match value.split_once(':') {
        Some((epoch, upstream)) => (Some(epoch), upstream),
        None => (None, value),
    };
    if let Some(epoch) = epoch {
        if !epoch_ok(epoch) {
            return false;
        }
    }
    let mut chars = upstream.chars();
    matches!(chars.next(), Some(symbol) if symbol.is_ascii_digit())
        && chars
            .all(|symbol| symbol.is_ascii_alphanumeric() || matches!(symbol, '.' | '+' | '~' | '-'))
}

/// `0` or a decimal number without a leading zero.
fn epoch_ok(epoch: &str) -> bool {
    !epoch.is_empty()
        && epoch.bytes().all(|byte| byte.is_ascii_digit())
        && (epoch == "0" || !epoch.starts_with('0'))
}
