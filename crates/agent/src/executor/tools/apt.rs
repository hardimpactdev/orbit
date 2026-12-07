//! The `apt` Tool Manager: one Debian package of a Tool, its candidate version, its write and its removal, and the
//! preference file of the apt repository it comes from.
//!
//! Ported from Orbit's Swamp tool programs (`swamp/extensions/behaviors/operations/tools/{native,write,remove}.ts` on
//! hardimpactdev/orbit `main`): the fixed `apt-get`, `apt-cache` and `dpkg` argument lists, the decision before any write
//! (`before`), the candidate read from `apt-cache policy` or `madison`, the removal plan that may remove only the package,
//! and the repository preferences (priority 990 for owned packages, 1 for every other package of its origins). The package
//! write and removal call [`orbit_host::package_ensure`], ported from the old executor's `package.ensure`.

use orbit_host::{
    AptCandidateSource, Installed, System, apt_candidate, apt_file_present, apt_index_refresh,
    apt_manager_version, apt_plan, package_ensure, package_read,
};
use serde_json::json;
use std::path::PathBuf;

use super::repository::Repository;
use super::{ToolError, write_file};

/// A Debian package name as a Tool names it: 2 to 128 characters, lower-case letters, digits and `+.-`, starting with a
/// letter or digit and holding at least one letter. From the old agent's `tools_apt.rs`.
pub fn valid_package(name: &str) -> bool {
    (2..=128).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+.-".contains(&b))
        && name.bytes().any(|b| b.is_ascii_lowercase())
}

/// Printable text of at most 255 bytes without spaces, from the old agent's `tool_output.rs`.
pub fn safe_version(value: &str) -> bool {
    !value.is_empty() && value.len() <= 255 && !value.bytes().any(|b| b < 33 || b == 127)
}

/// What a Tool write does: install a new Tool, update an owned one, or converge a registered one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Install,
    Update,
    Converge,
}

/// Which sources and installed package state [`Apt::candidate`] evaluates.
#[derive(Clone, Copy)]
pub enum CandidateSource<'a> {
    /// All configured sources with the host's installed package state.
    All,
    /// All configured sources, ignoring the installed package state so a lower-version archive
    /// candidate beats a package that came from an unpinned custom repository.
    AllIgnoringInstalled,
    /// Only one Orbit repository's `.sources` file, ignoring the installed package state.
    Repository(&'a Repository),
}

/// The node's apt: commands through `system`, files under `root` (`/` on a node), names with the agent's `prefix`.
pub struct Apt<'a, S: System> {
    pub system: &'a S,
    pub root: PathBuf,
    pub prefix: String,
    /// Restarts and checks a Tool's Processes after a write.
    pub checks: &'a dyn super::Checks,
    /// The packages no Tool writes ([`super::reserved`]).
    pub reserved: super::reserved::Reserved,
}

impl<S: System> Apt<'_, S> {
    pub fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    pub fn sources_abs(&self, name: &str) -> String {
        format!("/etc/apt/sources.list.d/{}-{name}.sources", self.prefix)
    }

    pub fn keyring_abs(&self, name: &str) -> String {
        format!("/etc/apt/keyrings/{}-{name}.gpg", self.prefix)
    }

    pub fn preferences_abs(&self, name: &str) -> String {
        format!("/etc/apt/preferences.d/{}-{name}.pref", self.prefix)
    }

    pub fn sources(&self, name: &str) -> PathBuf {
        self.path(self.sources_abs(name).trim_start_matches('/'))
    }

    pub fn keyring(&self, name: &str) -> PathBuf {
        self.path(self.keyring_abs(name).trim_start_matches('/'))
    }

    pub fn preferences_file(&self, name: &str) -> PathBuf {
        self.path(self.preferences_abs(name).trim_start_matches('/'))
    }

    pub fn auth(&self, name: &str) -> PathBuf {
        self.path(&format!("etc/apt/auth.conf.d/{}-{name}.conf", self.prefix))
    }

    /// `apt-get --version`'s first line, validated by [`orbit_host::apt_manager_version`].
    pub fn manager_version(&self) -> Result<String, ToolError> {
        apt_manager_version(self.system, &json!({}))
            .map(|v| v.version)
            .map_err(|f| ToolError::new("tool.manager_unavailable", f.detail))
    }

    pub fn installed(&self, package: &str) -> Result<Option<Installed>, ToolError> {
        package_read(self.system, package)
            .map_err(|f| ToolError::new("tool.version_probe_failed", f.to_string()))
    }

    /// `apt-get update`: every source, or only `repository`'s `openat2`-verified source file
    /// via [`orbit_host::apt_index_refresh`].
    pub fn refresh(&self, repository: Option<&Repository>) -> Result<(), ToolError> {
        let source_list = repository.map(|repo| self.sources_abs(&repo.name));
        apt_index_refresh(self.system, &json!({"source_list": source_list}))
            .map(|_| ())
            .map_err(|f| ToolError::new("tool.apt_update_failed", f.detail))
    }

    /// The version a write would install: the exact `desired` when `apt-cache madison` lists it, or
    /// the candidate `apt-cache policy` names, using [`orbit_host::apt_candidate`] (which checks
    /// any named `.sources` file via `openat2`).
    pub fn candidate(
        &self,
        package: &str,
        desired: Option<&str>,
        source: CandidateSource<'_>,
    ) -> Result<String, ToolError> {
        let source_path;
        let host_source = match source {
            CandidateSource::All => AptCandidateSource::All,
            CandidateSource::AllIgnoringInstalled => AptCandidateSource::AllIgnoringInstalled,
            CandidateSource::Repository(repo) => {
                source_path = self.sources_abs(&repo.name);
                AptCandidateSource::SourceList(&source_path)
            }
        };
        let found = apt_candidate(self.system, package, desired, host_source).map_err(|f| {
            let code = if f.code == "apt.source_missing" {
                "tool.repository_failed"
            } else {
                "tool.candidate_version_probe_failed"
            };
            ToolError::new(code, f.detail)
        })?;
        match (desired, found) {
            (_, Some(version)) => Ok(version),
            (Some(exact), None) => Err(ToolError::new(
                "tool.desired_version_unavailable",
                format!("{package}={exact} is not offered"),
            )),
            (None, None) => Err(ToolError::new(
                "tool.candidate_version_unavailable",
                format!("apt offers no candidate for {package}"),
            )),
        }
    }

    /// Installs `package` at `version`, with new dependencies but no upgrade or removal of another package.
    pub fn write(&self, package: &str, version: &str) -> Result<(), ToolError> {
        let input = json!({"state": "present", "package": package, "version": version, "new_dependencies": true});
        package_ensure(self.system, &input)
            .map(|_| ())
            .map_err(|f| {
                let code = match f.code {
                    "package.held" => "tool.package_held",
                    "package.unavailable" => "tool.desired_version_unavailable",
                    "package.transaction" => "tool.transaction_unsafe",
                    "package.version_mismatch" => "tool.installed_version_mismatch",
                    _ => "tool.write_failed",
                };
                ToolError::new(code, f.detail)
            })
    }

    /// The packages `apt-get --simulate remove` would remove via [`orbit_host::apt_plan`]; a
    /// removal runs only when that is the package alone.
    pub fn removal_plan(&self, package: &str) -> Result<Vec<String>, ToolError> {
        let plan = apt_plan(self.system, &json!({"state": "absent", "package": package}))
            .map_err(|f| ToolError::new("tool.remove_failed", f.detail))?;
        let mut packages: Vec<String> = Vec::new();
        for token in plan.remove {
            let name = token.split(':').next().unwrap_or(&token).to_owned();
            if !packages.contains(&name) {
                packages.push(name);
            }
        }
        Ok(packages)
    }

    /// Removes `package` with `dpkg --remove`, never purging or autoremoving.
    pub fn remove(&self, package: &str) -> Result<(), ToolError> {
        package_ensure(self.system, &json!({"state": "absent", "package": package}))
            .map(|_| ())
            .map_err(|f| {
                let code = if f.code == "package.held" {
                    "tool.package_held"
                } else {
                    "tool.remove_failed"
                };
                ToolError::new(code, f.detail)
            })
    }

    /// Checks any existing preference file via `openat2(NO_SYMLINKS)` and writes `repository`'s
    /// preference file that prefers `packages`.
    pub fn pin(&self, repository: &Repository, packages: &[String]) -> Result<(), ToolError> {
        apt_file_present(self.system, &self.preferences_abs(&repository.name)).map_err(|f| {
            ToolError::new(
                "tool.repository_failed",
                format!("preferences: {}", f.detail),
            )
        })?;
        write_file(
            &self.preferences_file(&repository.name),
            preferences(repository, packages).as_bytes(),
            0o644,
        )
        .map_err(|e| ToolError::new("tool.repository_failed", format!("preferences: {e}")))
    }
}

/// The origin apt matches `Pin: origin` against: the URI's host as written, an IPv6 literal without its brackets.
pub fn origin(uri: &str) -> String {
    let Some((_, rest)) = uri.split_once("://") else {
        return String::new();
    };
    let host = if let Some(inner) = rest.strip_prefix('[') {
        inner.split(']').next().unwrap_or_default()
    } else {
        rest.split(['/', ':', '?', '#']).next().unwrap_or_default()
    };
    host.to_ascii_lowercase()
}

/// A repository's preferences: priority 990 for `packages`, and 1 for every other package from its origins.
pub fn preferences(repository: &Repository, packages: &[String]) -> String {
    let mut hosts: Vec<String> = Vec::new();
    for uri in &repository.uris {
        let host = origin(uri);
        if !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
        .iter()
        .map(|host| {
            let preferred = if packages.is_empty() {
                String::new()
            } else {
                format!(
                    "Package: {}\nPin: origin \"{host}\"\nPin-Priority: 990\n\n",
                    packages.join(" ")
                )
            };
            format!("{preferred}Package: *\nPin: origin \"{host}\"\nPin-Priority: 1\n")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first line of a command's error, which names the failure without echoing input.
pub fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(500)
        .collect()
}

/// The packages a repository prefers while a write of `package` has not verified it: only those Orbit already owns.
pub fn held_packages(owned: &[String], package: &str, package_owned: bool) -> Vec<String> {
    owned
        .iter()
        .filter(|name| package_owned || name.as_str() != package)
        .cloned()
        .collect()
}

/// The packages a repository prefers once `package` is verified installed from it.
pub fn confirmed_packages(owned: &[String], package: &str) -> Vec<String> {
    let mut packages = owned.to_vec();
    if !packages.iter().any(|name| name == package) {
        packages.push(package.to_owned());
    }
    packages
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repository(uris: &[&str]) -> Repository {
        serde_json::from_value(json!({
            "name": "rex",
            "uris": uris,
            "suites": ["stable"],
            "components": ["main"],
            "signing_key": {"url": "https://apt.example.com/key.asc", "fingerprint": "A".repeat(40)},
        }))
        .unwrap()
    }

    #[test]
    fn package_names_follow_the_old_agent_rule() {
        for ok in ["jq", "ripgrep", "g++", "libc6", "python3.12", "0ad"] {
            assert!(valid_package(ok), "{ok}");
        }
        for bad in ["x", "UPPER", "123", "-jq", "jq;rm", "a b", &"a".repeat(129)] {
            assert!(!valid_package(bad), "{bad}");
        }
    }

    #[test]
    fn origin_is_the_host_as_written() {
        assert_eq!(origin("https://Apt.Example.com/rex"), "apt.example.com");
        assert_eq!(origin("http://apt.example.com:8080/x"), "apt.example.com");
        assert_eq!(origin("https://[0:0:0:0:0:0:0:1]/repo"), "0:0:0:0:0:0:0:1");
        assert_eq!(origin("not a uri"), "");
    }

    #[test]
    fn preferences_prefer_owned_packages_and_pin_the_rest_low() {
        let repo = repository(&[
            "https://a.example/x",
            "https://a.example/y",
            "https://b.example/",
        ]);
        assert_eq!(
            preferences(&repo, &["rex".into(), "rex-tools".into()]),
            "Package: rex rex-tools\nPin: origin \"a.example\"\nPin-Priority: 990\n\nPackage: *\nPin: origin \"a.example\"\nPin-Priority: 1\n\nPackage: rex rex-tools\nPin: origin \"b.example\"\nPin-Priority: 990\n\nPackage: *\nPin: origin \"b.example\"\nPin-Priority: 1\n"
        );
        assert_eq!(
            preferences(&repository(&["https://a.example/x"]), &[]),
            "Package: *\nPin: origin \"a.example\"\nPin-Priority: 1\n"
        );
    }

    #[test]
    fn a_write_holds_an_unowned_package_out_until_it_is_verified() {
        let owned = vec!["rex".to_string(), "other".to_string()];
        assert_eq!(
            held_packages(&owned, "rex", false),
            vec!["other".to_string()]
        );
        assert_eq!(held_packages(&owned, "rex", true), owned);
        assert_eq!(
            confirmed_packages(&["other".into()], "rex"),
            vec!["other".to_string(), "rex".to_string()]
        );
    }

}
