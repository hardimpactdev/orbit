//! Typed host reads for Debian package management.

use std::path::Path;
use std::time::Duration;

use crate::{strings, System};

/// How long a read (`apt-cache`, `apt-get --version`, a simulation) may take.
const READ: Duration = Duration::from_secs(120);
/// How long `apt-get update` may take.
const UPDATE_SECONDS: u32 = 300;

/// The package indexes and installed state to consider during a candidate read.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum AptCandidateSource<'a> {
    /// All configured sources and the installed package state.
    All,
    /// All configured sources, ignoring the installed version.
    AllIgnoringInstalled,
    /// One repository source file, ignoring the installed version.
    SourceList(&'a Path),
}

/// Reads the first line of `apt-get --version`.
///
/// # Errors
/// The version command fails or prints no version.
pub fn apt_manager_version(system: &impl System) -> Result<String, String> {
    let output = system.run_clean(
        READ,
        &strings(&["/usr/bin/env", "LC_ALL=C", "/usr/bin/apt-get", "--version"]),
    )?;
    output
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "apt-get printed no version".into())
}

fn source_options(source: &Path) -> Vec<String> {
    vec![
        "-o".into(),
        format!("Dir::Etc::sourcelist={}", source.display()),
        "-o".into(),
        "Dir::Etc::sourceparts=-".into(),
    ]
}

/// Refreshes all package indexes or the index for a single source file.
///
/// # Errors
/// Apt fails to refresh the requested indexes.
pub fn apt_index_refresh(system: &impl System, source: Option<&Path>) -> Result<(), String> {
    let mut argv = strings(&["/usr/bin/env", "LC_ALL=C", "/usr/bin/apt-get"]);
    if let Some(source) = source {
        argv.extend(source_options(source));
    }
    argv.extend(strings(&[
        "-o",
        "APT::Get::List-Cleanup=false",
        "update",
        "--error-on=any",
    ]));
    system.change(UPDATE_SECONDS, &argv).map(|_| ())
}

/// Reads the candidate version, or checks whether an exact version is offered by the source.
///
/// # Errors
/// The cache command fails or does not report a single policy candidate.
pub fn apt_candidate(
    system: &impl System,
    package: &str,
    desired: Option<&str>,
    source: AptCandidateSource<'_>,
) -> Result<Option<String>, String> {
    let mut argv = strings(&["/usr/bin/env", "LC_ALL=C", "/usr/bin/apt-cache"]);
    if let AptCandidateSource::SourceList(source) = source {
        argv.extend(source_options(source));
    }
    if !matches!(source, AptCandidateSource::All) {
        argv.extend(strings(&[
            "-o",
            "Dir::State::status=/dev/null",
            "-o",
            "Dir::Cache::pkgcache=",
            "-o",
            "Dir::Cache::srcpkgcache=",
        ]));
    }
    argv.extend(strings(&[
        if desired.is_some() {
            "madison"
        } else {
            "policy"
        },
        "--",
        package,
    ]));
    let text = system.run_clean(READ, &argv)?;
    match desired {
        Some(exact) => Ok(madison_lists(&text, package, exact).then(|| exact.to_owned())),
        None => policy_candidate(&text),
    }
}

/// Lists the packages a simulated removal would remove, without architecture qualifiers.
///
/// # Errors
/// Apt fails to simulate the removal.
pub fn apt_removal_plan(system: &impl System, package: &str) -> Result<Vec<String>, String> {
    let text = system.run_clean(
        READ,
        &strings(&[
            "/usr/bin/env",
            "LC_ALL=C",
            "/usr/bin/apt-get",
            "--simulate",
            "remove",
            "--",
            package,
        ]),
    )?;
    Ok(removal_packages(&text))
}

/// Whether `apt-cache madison` lists `package` at exactly `version` in some archive.
pub(crate) fn madison_lists(text: &str, package: &str, version: &str) -> bool {
    text.lines().any(|line| {
        let mut parts = line.split('|').map(str::trim);
        parts.next() == Some(package)
            && parts.next() == Some(version)
            && parts.next().is_some_and(|archive| !archive.is_empty())
    })
}

/// The one `Candidate:` line of `apt-cache policy`; `None` for `(none)`.
fn policy_candidate(text: &str) -> Result<Option<String>, String> {
    let found: Vec<&str> = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Candidate:"))
        .map(str::trim)
        .collect();
    match found.as_slice() {
        ["(none)"] => Ok(None),
        [version] if !version.contains(char::is_whitespace) && !version.is_empty() => {
            Ok(Some((*version).to_owned()))
        }
        _ => Err("apt-cache policy gave no single candidate".into()),
    }
}

/// The package of each `Remv` line of a simulated removal, without its architecture.
fn removal_packages(text: &str) -> Vec<String> {
    let mut packages: Vec<String> = Vec::new();
    for line in text.lines() {
        let Some(rest) = line.trim_start().strip_prefix("Remv ") else {
            continue;
        };
        let Some(token) = rest.split_whitespace().next() else {
            continue;
        };
        let name = token.split(':').next().unwrap_or(token).to_owned();
        if !packages.contains(&name) {
            packages.push(name);
        }
    }
    packages
}

#[cfg(test)]
mod tests {
    use super::{madison_lists, policy_candidate, removal_packages};

    #[test]
    fn candidates_come_from_policy_or_madison() {
        let policy = "ripgrep:\n  Installed: (none)\n  Candidate: 14.1.1-1\n  Version table:\n";
        assert_eq!(policy_candidate(policy).unwrap(), Some("14.1.1-1".into()));
        assert_eq!(policy_candidate("x:\n  Candidate: (none)\n").unwrap(), None);
        assert_eq!(
            policy_candidate("").unwrap_err(),
            "apt-cache policy gave no single candidate"
        );
        assert_eq!(
            policy_candidate("  Candidate: 1\n  Candidate: 2\n").unwrap_err(),
            "apt-cache policy gave no single candidate"
        );
        let madison = "   jq | 1.7.1-3build1 | http://archive.ubuntu.com/ubuntu resolute/main amd64 Packages\n   jq | 1.7.1-3 |\n";
        assert!(madison_lists(madison, "jq", "1.7.1-3build1"));
        assert!(
            !madison_lists(madison, "jq", "1.7.1-3"),
            "a version with no archive is not offered"
        );
        assert!(!madison_lists(madison, "jqx", "1.7.1-3build1"));
    }

    #[test]
    fn a_removal_plan_names_each_package_once_without_architecture() {
        let text = "Reading package lists...\nRemv jq [1.7.1-3]\nRemv libjq1:amd64 [1.7.1-3]\nRemv jq [1.7.1-3]\n";
        assert_eq!(
            removal_packages(text),
            vec!["jq".to_string(), "libjq1".to_string()]
        );
        assert_eq!(
            removal_packages("Nothing to remove\n"),
            Vec::<String>::new()
        );
    }
}
