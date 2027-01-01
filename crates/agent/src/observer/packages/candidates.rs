//! The version apt would install now of each installed package, and the archives that offer it. `apt-cache policy` applies
//! the node's own pins, for each architecture apart. It reads the lists apt last fetched and fetches nothing.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_agent::package_evidence::public_origin;
use orbit_command::BoundedCommand;
use orbit_proto::packages::{Candidate, Origin};

use super::DPKG_STATUS;
use crate::observer::kernel::{Cached, stamps_of};

const LISTS: &str = "/var/lib/apt/lists";
const SOURCES: &str = "/etc/apt/sources.list.d";
const PREFERENCES: &str = "/etc/apt/preferences.d";
const BUDGET: Duration = Duration::from_secs(30);
const MAX_OUTPUT: usize = 32 * 1024 * 1024;
/// Apt's answer depends on its files alone; this bounds what a missed change can cost.
const EXPIRES: chrono::Duration = chrono::Duration::hours(1);

/// One package of one architecture in `apt-cache policy`.
#[derive(Debug, Default, PartialEq)]
struct Policy {
    candidate: Option<String>,
    /// Each version an archive offers, with the archives.
    offered: BTreeMap<String, Vec<Origin>>,
}

/// Apt's answer for the installed packages, by package and architecture.
#[derive(Debug, Default)]
pub struct Candidates {
    policies: BTreeMap<(String, String), Policy>,
    /// When apt last replaced each release file in its lists, by file name. Apt keeps the server's time as the modification
    /// time, so this is the change time.
    indexes: BTreeMap<String, DateTime<Utc>>,
}

impl Candidates {
    /// The archives that offer exactly `version`; none once they moved on to a newer one.
    pub fn provenance(&self, package: &str, architecture: &str, version: &str) -> Vec<Origin> {
        self.policy(package, architecture)
            .and_then(|policy| policy.offered.get(version).cloned())
            .unwrap_or_default()
    }

    /// What apt would install over `installed`: nothing when apt said nothing of the package, and `Some(None)` when it
    /// answered and no archive offers a version. Apt then only names what is installed already.
    #[allow(clippy::option_option)]
    pub fn candidate(
        &self,
        package: &str,
        architecture: &str,
        installed: &str,
    ) -> Option<Option<Candidate>> {
        let policy = self.policy(package, architecture)?;
        Some(policy.candidate.as_ref().and_then(|version| {
            let provenance = policy.offered.get(version)?;
            Some(Candidate {
                version: version.clone(),
                // Each of these indexes offers this version, so the newest of them confirmed it last.
                checked_at: provenance
                    .iter()
                    .filter_map(|origin| self.checked_at(origin))
                    .max(),
                provenance: if version == installed {
                    Vec::new()
                } else {
                    provenance.clone()
                },
            })
        }))
    }

    /// When apt last replaced the index of exactly this suite. Other suites of the same archive are fetched apart, so
    /// theirs say nothing of it.
    fn checked_at(&self, origin: &Origin) -> Option<DateTime<Utc>> {
        let (_, archive) = origin.origin.split_once("://")?;
        let (suite, component) = origin.channel.as_deref()?.rsplit_once('/')?;
        if suite.is_empty() || component.is_empty() {
            return None;
        }
        let index = list_name(&format!("{}/dists/{suite}", archive.trim_end_matches('/')));
        ["InRelease", "Release"]
            .iter()
            .find_map(|file| self.indexes.get(&format!("{index}_{file}")))
            .copied()
    }

    fn policy(&self, package: &str, architecture: &str) -> Option<&Policy> {
        self.policies
            .get(&(package.to_owned(), architecture.to_owned()))
    }
}

/// Reads the candidates of `installed` (package, architecture), or answers from the last read while apt's files are the
/// same. `native` is dpkg's own architecture.
pub fn read(installed: &[(String, String)], native: &str) -> Option<Arc<Candidates>> {
    static CACHE: Mutex<Option<Cached<Arc<Candidates>>>> = Mutex::new(None);
    let mut cache = CACHE.lock().expect("candidate cache lock poisoned");
    refresh(
        &mut cache,
        stamps_of(
            &[DPKG_STATUS, "/etc/apt/sources.list", "/etc/apt/preferences"],
            &[LISTS, SOURCES, PREFERENCES],
            |_, _| true,
        ),
        Utc::now(),
        || ask(installed, native),
    )
}

/// Keeps the last good answer when apt gives none: each candidate in it still says when it was checked.
fn refresh(
    cache: &mut Option<Cached<Arc<Candidates>>>,
    stamps: Option<Vec<(i64, i64)>>,
    now: DateTime<Utc>,
    ask: impl FnOnce() -> Option<Candidates>,
) -> Option<Arc<Candidates>> {
    if let (Some(last), Some(stamps)) = (cache.as_ref(), &stamps)
        && let Some(facts) = last.current(stamps, now)
    {
        return Some(Arc::clone(facts));
    }
    let Some(facts) = ask().map(Arc::new) else {
        return cache.as_ref().map(|last| Arc::clone(&last.facts));
    };
    *cache = Some(Cached {
        // A read whose files could not be watched is never reused.
        expires: if stamps.is_some() { now + EXPIRES } else { now },
        stamps: stamps.unwrap_or_default(),
        sampled: now,
        facts: Arc::clone(&facts),
    });
    Some(facts)
}

fn ask(installed: &[(String, String)], native: &str) -> Option<Candidates> {
    if installed.is_empty() {
        return None;
    }
    let mut apt = BoundedCommand::new("/usr/bin/apt-cache", BUDGET);
    apt.env_clear()
        .env("LC_ALL", "C")
        .stdout_limit(MAX_OUTPUT)
        // Without these, apt writes its cache files.
        .args([
            "-o",
            "Dir::Cache::pkgcache=",
            "-o",
            "Dir::Cache::srcpkgcache=",
        ])
        .args(["policy", "--"])
        .args(
            installed
                .iter()
                .map(|(name, arch)| format!("{name}:{arch}")),
        );
    // Apt's own words can quote a source with its login, so a failure is logged without them.
    let output = match apt.run() {
        Ok(output) if output.success() => output,
        Ok(output) => {
            tracing::warn!(code = ?output.code(), "apt-cache policy failed; keeping the last candidates");
            return None;
        }
        Err(error) => {
            tracing::warn!(
                timeout = error.is_timeout(),
                "apt-cache policy did not run; keeping the last candidates"
            );
            return None;
        }
    };
    Some(Candidates {
        policies: parse(std::str::from_utf8(&output.stdout).ok()?, installed, native),
        indexes: indexes(Path::new(LISTS)),
    })
}

/// Apt heads a package of the native architecture, or of `all`, with its bare name, and any other with its architecture.
fn parse(
    text: &str,
    installed: &[(String, String)],
    native: &str,
) -> BTreeMap<(String, String), Policy> {
    let mut found: BTreeMap<&str, Policy> = BTreeMap::new();
    let mut current: Option<(&str, Option<&str>)> = None;
    for line in text.lines() {
        if let Some(head) = line.strip_suffix(':').filter(|head| !head.starts_with(' ')) {
            found.insert(head, Policy::default());
            current = Some((head, None));
            continue;
        }
        let Some((head, version)) = &mut current else {
            continue;
        };
        let Some(policy) = found.get_mut(head) else {
            continue;
        };
        if let Some(candidate) = line.strip_prefix("  Candidate: ") {
            policy.candidate = (candidate != "(none)").then(|| candidate.to_owned());
        } else if let Some(source) = line.strip_prefix("        ") {
            // `500 http://archive.ubuntu.com/ubuntu resolute/main amd64 Packages`
            let mut words = source.split_whitespace().skip(1);
            if let (Some(version), Some(origin)) = (*version, words.next().and_then(public_origin))
            {
                policy
                    .offered
                    .entry(version.to_owned())
                    .or_default()
                    .push(Origin {
                        origin,
                        channel: words.next().map(str::to_owned),
                    });
            }
        } else if let Some(row) = line.strip_prefix(" *** ").or(line.strip_prefix("     ")) {
            *version = row.split_whitespace().next();
        }
    }
    installed
        .iter()
        .filter_map(|(name, arch)| {
            let head = if arch == native || arch == "all" {
                name.clone()
            } else {
                format!("{name}:{arch}")
            };
            Some(((name.clone(), arch.clone()), found.remove(head.as_str())?))
        })
        .collect()
}

/// The name apt gives the list of a URL without its scheme (`URItoFileName`).
fn list_name(url: &str) -> String {
    url.chars()
        .map(|c| match c {
            '/' => "_".to_owned(),
            '\\' | '|' | '{' | '}' | '[' | ']' | '<' | '>' | '"' | '^' | '~' | '_' | '=' | '!'
            | '@' | '#' | '$' | '%' | '&' | '*' => format!("%{:02x}", u32::from(c)),
            c => c.to_string(),
        })
        .collect()
}

fn indexes(lists: &Path) -> BTreeMap<String, DateTime<Utc>> {
    std::fs::read_dir(lists)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let meta = entry.metadata().ok()?;
            (name.ends_with("Release") && meta.is_file())
                .then(|| Some((name, DateTime::from_timestamp(meta.ctime(), 0)?)))?
        })
        .collect()
}

#[cfg(test)]
pub(in crate::observer) mod tests {
    use super::*;

    /// Captured from `apt-cache policy` of apt 3 on Ubuntu, with a synthetic login in the last source.
    const POLICY: &str = "\
libfoo:
  Installed: 1.0-1
  Candidate: 1.0-2
  Version table:
     1.0-2 500 (phased 20%)
        500 http://archive.ubuntu.com/ubuntu resolute-updates/main amd64 Packages
        500 http://security.ubuntu.com/ubuntu resolute-security/main amd64 Packages
 *** 1.0-1 500
        500 http://archive.ubuntu.com/ubuntu resolute/main amd64 Packages
        100 /var/lib/dpkg/status
libfoo:i386:
  Installed: 1.0-1
  Candidate: 1.0-1
  Version table:
 *** 1.0-1 500
        500 http://archive.ubuntu.com/ubuntu resolute/main i386 Packages
        100 /var/lib/dpkg/status
local:
  Installed: 3
  Candidate: 3
  Version table:
 *** 3 100
        100 /var/lib/dpkg/status
vendor:
  Installed: 1
  Candidate: 2
  Version table:
     2 500
        500 https://robot:synthetic-secret@packages.example/apt stable/main amd64 Packages
 *** 1 100
        100 /var/lib/dpkg/status
";

    pub(in crate::observer) fn captured(checked_at: DateTime<Utc>) -> Candidates {
        let installed = [
            ("libfoo", "amd64"),
            ("libfoo", "i386"),
            ("local", "all"),
            ("vendor", "amd64"),
            ("gone", "i386"),
        ]
        .map(|(name, arch)| (name.to_owned(), arch.to_owned()));
        Candidates {
            policies: parse(POLICY, &installed, "amd64"),
            indexes: ["resolute", "resolute-updates"]
                .map(|suite| {
                    (
                        format!("archive.ubuntu.com_ubuntu_dists_{suite}_InRelease"),
                        checked_at,
                    )
                })
                .into(),
        }
    }

    #[test]
    fn policy_keeps_architectures_apart_and_drops_logins() {
        let at = DateTime::UNIX_EPOCH;
        let found = captured(at);
        let version = |name: &str, arch: &str, installed: &str| {
            found
                .candidate(name, arch, installed)
                .map(|offer| offer.map(|c| c.version))
        };
        let offers = |version: &str| Some(Some(version.to_owned()));
        assert_eq!(version("libfoo", "amd64", "1.0-1"), offers("1.0-2"));
        assert_eq!(version("libfoo", "i386", "1.0-1"), offers("1.0-1"));
        // No archive offers `local`, which apt did answer. It said nothing of `gone`.
        assert_eq!(version("local", "all", "3"), Some(None));
        assert_eq!(version("gone", "i386", "1"), None);

        let newer = found
            .candidate("libfoo", "amd64", "1.0-1")
            .unwrap()
            .unwrap();
        assert_eq!(newer.checked_at, Some(at));
        assert_eq!(newer.provenance.len(), 2);
        assert_eq!(
            newer.provenance[1].channel.as_deref(),
            Some("resolute-security/main")
        );
        let same = found.candidate("libfoo", "i386", "1.0-1").unwrap().unwrap();
        assert!(same.provenance.is_empty());

        // Apt never fetched an index of this origin here, so its age is unknown. Its login is gone.
        let vendor = found.candidate("vendor", "amd64", "1").unwrap().unwrap();
        assert_eq!(vendor.checked_at, None);
        assert_eq!(vendor.provenance[0].origin, "https://packages.example/apt");
        assert!(found.provenance("vendor", "amd64", "1").is_empty());
        assert!(!format!("{found:?}").contains("synthetic-secret"));
    }

    #[test]
    fn a_failed_refresh_keeps_the_last_candidates_with_their_age() {
        let checked = DateTime::UNIX_EPOCH;
        let now = checked + chrono::Duration::days(3);
        let mut cache = None;
        let candidate = |found: &Candidates| {
            found
                .candidate("libfoo", "amd64", "1.0-1")
                .unwrap()
                .unwrap()
        };
        assert!(refresh(&mut cache, Some(vec![(1, 0)]), now, || None).is_none());

        let first = refresh(&mut cache, Some(vec![(1, 0)]), now, || {
            Some(captured(checked))
        })
        .unwrap();
        assert_eq!(candidate(&first).checked_at, Some(checked));
        let unread = || panic!("apt's files did not change");
        refresh(
            &mut cache,
            Some(vec![(1, 0)]),
            now + chrono::Duration::minutes(1),
            unread,
        )
        .unwrap();

        // The lists changed, and apt fails: the stale candidate stays, and still says when it was checked.
        let later = now + chrono::Duration::minutes(2);
        let stale = refresh(&mut cache, Some(vec![(2, 0)]), later, || None).unwrap();
        assert_eq!(candidate(&stale), candidate(&first));
        // The failure is not remembered as an answer.
        let fresh = refresh(&mut cache, Some(vec![(2, 0)]), later, || {
            Some(captured(later))
        })
        .unwrap();
        assert_eq!(candidate(&fresh).checked_at, Some(later));
    }

    #[test]
    fn a_suite_that_was_not_refreshed_does_not_take_its_siblings_time() {
        let at = |day| DateTime::UNIX_EPOCH + chrono::Duration::days(day);
        let mut found = captured(at(1));
        let checked = |found: &Candidates, arch: &str| {
            found
                .candidate("libfoo", arch, "1.0-1")
                .unwrap()
                .unwrap()
                .checked_at
        };
        // `i386` is offered by `resolute` alone, `amd64` by `resolute-updates` and another archive's `resolute-security`.
        found.indexes.insert(
            "archive.ubuntu.com_ubuntu_dists_resolute-updates_InRelease".into(),
            at(9),
        );
        found.indexes.insert(
            "archive.ubuntu.com_ubuntu_dists_resolute-backports_InRelease".into(),
            at(9),
        );
        assert_eq!(checked(&found, "i386"), Some(at(1)));
        assert_eq!(checked(&found, "amd64"), Some(at(9)));
        found.indexes.insert(
            "archive.ubuntu.com_ubuntu_dists_resolute_InRelease".into(),
            at(5),
        );
        assert_eq!(checked(&found, "i386"), Some(at(5)));
        // Without its own index the time is unknown, whatever the siblings have.
        found
            .indexes
            .remove("archive.ubuntu.com_ubuntu_dists_resolute_InRelease");
        assert_eq!(checked(&found, "i386"), None);
    }

    #[test]
    fn a_list_is_named_as_apt_names_it() {
        assert_eq!(
            list_name("packages.example:8080/~me/a_b/dists/stable/updates"),
            "packages.example:8080_%7eme_a%5fb_dists_stable_updates"
        );
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "a_dists_x_InRelease",
            "a_dists_x_main_binary-amd64_Packages",
        ] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        assert_eq!(
            indexes(dir.path()).keys().collect::<Vec<_>>(),
            ["a_dists_x_InRelease"]
        );
    }
}
