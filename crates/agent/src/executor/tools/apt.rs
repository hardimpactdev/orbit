//! The `apt` Tool Manager: one Debian package of a Tool, its candidate version, its write and its removal, and the
//! preference file of the apt repository it comes from.
//!
//! Ported from Orbit's Swamp tool programs (`swamp/extensions/behaviors/operations/tools/{native,write,remove}.ts` on
//! hardimpactdev/orbit `main`): the fixed `apt-get`, `apt-cache` and `dpkg` argument lists, the decision before any write
//! (`before`), the candidate read from `apt-cache policy` or `madison`, the removal plan that may remove only the package,
//! and the repository preferences (priority 990 for owned packages, 1 for every other package of its origins). The package
//! write and removal call [`orbit_host::package_ensure`], ported from the old executor's `package.ensure`.

use std::path::PathBuf;
use std::time::Duration;

use orbit_host::{Installed, PackageEnsure, System, package_ensure, package_read, strings};
#[cfg(test)]
use serde_json::json;

use super::repository::Repository;
use super::{ToolError, write_file};

/// How long a read (`apt-cache`, `apt-get --version`, a simulation) may take.
const READ: Duration = Duration::from_secs(120);
/// How long `apt-get update` may take.
const UPDATE_SECONDS: u32 = 300;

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

    /// `apt-get --version`'s first line.
    pub fn manager_version(&self) -> Result<String, ToolError> {
        let out = self
            .system
            .run_clean(
                READ,
                &strings(&["/usr/bin/env", "LC_ALL=C", "/usr/bin/apt-get", "--version"]),
            )
            .map_err(|e| {
                ToolError::new(
                    "tool.manager_unavailable",
                    format!("apt-get --version: {e}"),
                )
            })?;
        out.lines()
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| ToolError::new("tool.manager_unavailable", "apt-get printed no version"))
    }

    pub fn installed(&self, package: &str) -> Result<Option<Installed>, ToolError> {
        package_read(self.system, package)
            .map_err(|f| ToolError::new("tool.version_probe_failed", f.to_string()))
    }

    /// Options that make apt read only one Orbit repository's source file and no installed state, so a candidate comes
    /// from that repository alone.
    fn only(&self, repository: Option<&Repository>) -> Vec<String> {
        let Some(repository) = repository else {
            return Vec::new();
        };
        let sources = self.sources(&repository.name);
        vec![
            "-o".into(),
            format!("Dir::Etc::sourcelist={}", sources.display()),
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

    /// `apt-get update`: every source, or only `repository`'s source file.
    pub fn refresh(&self, repository: Option<&Repository>) -> Result<(), ToolError> {
        let mut argv = strings(&["/usr/bin/env", "LC_ALL=C", "/usr/bin/apt-get"]);
        if let Some(repository) = repository {
            argv.extend([
                "-o".into(),
                format!(
                    "Dir::Etc::sourcelist={}",
                    self.sources(&repository.name).display()
                ),
                "-o".into(),
                "Dir::Etc::sourceparts=-".into(),
            ]);
        }
        argv.extend(strings(&[
            "-o",
            "APT::Get::List-Cleanup=false",
            "update",
            "--error-on=any",
        ]));
        self.system
            .change(UPDATE_SECONDS, &argv)
            .map(|_| ())
            .map_err(|e| ToolError::new("tool.apt_update_failed", first_line(&e)))
    }

    /// The version a write would install: the exact `desired` when `apt-cache madison` lists it, or the candidate
    /// `apt-cache policy` names.
    pub fn candidate(
        &self,
        package: &str,
        desired: Option<&str>,
        repository: Option<&Repository>,
    ) -> Result<String, ToolError> {
        let mut argv = strings(&["/usr/bin/env", "LC_ALL=C", "/usr/bin/apt-cache"]);
        argv.extend(self.only(repository));
        argv.extend(strings(&[
            if desired.is_some() {
                "madison"
            } else {
                "policy"
            },
            "--",
            package,
        ]));
        let text = self
            .system
            .run_clean(READ, &argv)
            .map_err(|e| ToolError::new("tool.candidate_version_probe_failed", first_line(&e)))?;
        match desired {
            Some(exact) => {
                if madison_lists(&text, package, exact) {
                    Ok(exact.to_owned())
                } else {
                    Err(ToolError::new(
                        "tool.desired_version_unavailable",
                        format!("{package}={exact} is not offered"),
                    ))
                }
            }
            None => match policy_candidate(&text)? {
                Some(version) if safe_version(&version) => Ok(version),
                Some(_) => Err(ToolError::new(
                    "tool.candidate_version_probe_failed",
                    "unreadable candidate",
                )),
                None => Err(ToolError::new(
                    "tool.candidate_version_unavailable",
                    format!("apt offers no candidate for {package}"),
                )),
            },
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
        let text = self
            .system
            .run_clean(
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
            )
            .map_err(|e| ToolError::new("tool.remove_failed", first_line(&e)))?;
        Ok(removal_packages(&text))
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

/// Whether `apt-cache madison` lists `package` at exactly `version` in some archive.
pub fn madison_lists(text: &str, package: &str, version: &str) -> bool {
    text.lines().any(|line| {
        let mut parts = line.split('|').map(str::trim);
        parts.next() == Some(package)
            && parts.next() == Some(version)
            && parts.next().is_some_and(|archive| !archive.is_empty())
    })
}

/// The one `Candidate:` line of `apt-cache policy`; `None` for `(none)`.
pub fn policy_candidate(text: &str) -> Result<Option<String>, ToolError> {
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
        _ => Err(ToolError::new(
            "tool.candidate_version_probe_failed",
            "apt-cache policy gave no single candidate",
        )),
    }
}

/// The package of each `Remv` line of a simulated removal, without its architecture.
pub fn removal_packages(text: &str) -> Vec<String> {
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
    fn candidates_come_from_policy_or_madison() {
        let policy = "ripgrep:\n  Installed: (none)\n  Candidate: 14.1.1-1\n  Version table:\n";
        assert_eq!(policy_candidate(policy).unwrap(), Some("14.1.1-1".into()));
        assert_eq!(policy_candidate("x:\n  Candidate: (none)\n").unwrap(), None);
        assert_eq!(
            policy_candidate("").unwrap_err().code,
            "tool.candidate_version_probe_failed"
        );
        assert_eq!(
            policy_candidate("  Candidate: 1\n  Candidate: 2\n")
                .unwrap_err()
                .code,
            "tool.candidate_version_probe_failed"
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
        assert!(removal_packages("Nothing to remove\n").is_empty());
    }

    #[test]
    fn first_line_redacts_before_cutting() {
        let got = first_line(
            "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\n\x1b[31mghp_0123456789abcdefghijABCDEFGHIJ\x1b[0m failed\nsecond",
        );
        assert_eq!(got, "[REDACTED] failed");
    }
}
