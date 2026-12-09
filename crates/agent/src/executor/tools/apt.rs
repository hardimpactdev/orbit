//! The `apt` Tool Manager: one Debian package of a Tool, its candidate version, its write and its removal, and the
//! preference file of the apt repository it comes from.
//!
//! Ported from Orbit's Swamp tool programs (`swamp/extensions/behaviors/operations/tools/{native,write,remove}.ts` on
//! hardimpactdev/orbit `main`): the fixed `apt-get`, `apt-cache` and `dpkg` argument lists, the decision before any write
//! (`before`), the candidate read from `apt-cache policy` or `madison`, the removal plan that may remove only the package,
//! and the repository preferences (priority 990 for owned packages, 1 for every other package of its origins). The package
//! write and removal call [`orbit_host::package_ensure`], ported from the old executor's `package.ensure`.

use std::path::PathBuf;

use orbit_host::apt::{
    AptCandidateSource, apt_candidate, apt_index_refresh, apt_manager_version, apt_removal_plan,
};
use orbit_host::{Installed, PackageEnsure, System, package_ensure, package_read};
#[cfg(test)]
use serde_json::json;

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

    pub fn sources(&self, name: &str) -> PathBuf {
        self.path(&format!(
            "etc/apt/sources.list.d/{}-{name}.sources",
            self.prefix
        ))
    }

    pub fn keyring(&self, name: &str) -> PathBuf {
        self.path(&format!("etc/apt/keyrings/{}-{name}.gpg", self.prefix))
    }

    pub fn preferences_file(&self, name: &str) -> PathBuf {
        self.path(&format!(
            "etc/apt/preferences.d/{}-{name}.pref",
            self.prefix
        ))
    }

    pub fn auth(&self, name: &str) -> PathBuf {
        self.path(&format!("etc/apt/auth.conf.d/{}-{name}.conf", self.prefix))
    }

    pub fn manager_version(&self) -> Result<String, ToolError> {
        apt_manager_version(self.system)
            .map_err(|e| ToolError::new("tool.manager_unavailable", first_line(&e)))
    }

    pub fn installed(&self, package: &str) -> Result<Option<Installed>, ToolError> {
        package_read(self.system, package)
            .map_err(|f| ToolError::new("tool.version_probe_failed", f.to_string()))
    }

    pub fn refresh(&self, repository: Option<&Repository>) -> Result<(), ToolError> {
        let path = repository.map(|repo| self.sources(&repo.name));
        apt_index_refresh(self.system, path.as_deref())
            .map_err(|error| ToolError::new("tool.apt_update_failed", first_line(&error)))
    }

    pub fn candidate(
        &self,
        package: &str,
        desired: Option<&str>,
        source: AptCandidateSource<'_>,
    ) -> Result<String, ToolError> {
        let found = apt_candidate(self.system, package, desired, source).map_err(|error| {
            ToolError::new("tool.candidate_version_probe_failed", first_line(&error))
        })?;
        match (desired, found) {
            (_, Some(version)) if safe_version(&version) => Ok(version),
            (_, Some(_)) => Err(ToolError::new(
                "tool.candidate_version_probe_failed",
                "unreadable candidate",
            )),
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
        let input = PackageEnsure::Present {
            package,
            version,
            new_dependencies: true,
        };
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

    /// The packages `apt-get --simulate remove` would remove; a removal runs only when that is the package alone.
    pub fn removal_plan(&self, package: &str) -> Result<Vec<String>, ToolError> {
        apt_removal_plan(self.system, package)
            .map_err(|error| ToolError::new("tool.remove_failed", first_line(&error)))
    }

    /// Removes `package` with `dpkg --remove`, never purging or autoremoving.
    pub fn remove(&self, package: &str) -> Result<(), ToolError> {
        package_ensure(self.system, &PackageEnsure::Absent { package })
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

    /// Writes `repository`'s preference file that prefers `packages`.
    pub fn pin(&self, repository: &Repository, packages: &[String]) -> Result<(), ToolError> {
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

/// The first non-empty line of a command's redacted error, which names the failure without echoing input.
pub fn first_line(text: &str) -> String {
    orbit_redact::redact_credentials(text)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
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

    #[test]
    fn first_line_redacts_before_cutting() {
        let got = first_line(
            "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\n\x1b[31mghp_0123456789abcdefghijABCDEFGHIJ\x1b[0m failed\nsecond",
        );
        assert_eq!(got, "[REDACTED] failed");
    }
}
