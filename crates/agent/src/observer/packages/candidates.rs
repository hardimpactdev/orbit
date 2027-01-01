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
    /// When apt last fetched an index of each origin.
    fetched: BTreeMap<String, DateTime<Utc>>,
}

impl Candidates {
    /// The archives that offer exactly `version`; none once they moved on to a newer one.
    pub fn provenance(&self, package: &str, architecture: &str, version: &str) -> Vec<Origin> {
        self.policy(package, architecture)
            .and_then(|policy| policy.offered.get(version).cloned())
            .unwrap_or_default()
    }

    /// What apt would install over `installed`. A version that no archive offers is not a candidate: apt then only names
    /// what is installed already.
    pub fn candidate(
        &self,
        package: &str,
        architecture: &str,
        installed: &str,
    ) -> Option<Candidate> {
        let policy = self.policy(package, architecture)?;
        let version = policy.candidate.clone()?;
        let provenance = policy.offered.get(&version)?;
        Some(Candidate {
            checked_at: provenance
                .iter()
                .filter_map(|origin| self.fetched.get(&origin.origin))
                .max()
                .copied(),
            provenance: if version == installed {
                Vec::new()
            } else {
                provenance.clone()
            },
            version,
        })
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
    let policies = parse(std::str::from_utf8(&output.stdout).ok()?, installed, native);
    let fetched = fetched(Path::new(LISTS), &policies);
    Some(Candidates { policies, fetched })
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

/// When apt last replaced a release file of each origin that `policies` name. Apt keeps the server's time as the
/// modification time, so this is the change time. One failed origin keeps its own time while others move on.
fn fetched(
    lists: &Path,
    policies: &BTreeMap<(String, String), Policy>,
) -> BTreeMap<String, DateTime<Utc>> {
    let releases: Vec<(String, DateTime<Utc>)> = std::fs::read_dir(lists)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let meta = entry.metadata().ok()?;
            (name.ends_with("Release") && meta.is_file())
                .then(|| Some((name, DateTime::from_timestamp(meta.ctime(), 0)?)))?
        })
        .collect();
    let origins: std::collections::BTreeSet<&str> = policies
        .values()
        .flat_map(|policy| policy.offered.values().flatten())
        .map(|origin| origin.origin.as_str())
        .collect();
    origins
        .into_iter()
        .filter_map(|origin| {
            let (_, rest) = origin.split_once("://")?;
            let prefix = format!("{}_", rest.trim_end_matches('/').replace('/', "_"));
            let at = releases
                .iter()
                .filter(|(name, _)| name.starts_with(&prefix))
                .map(|(_, at)| *at)
                .max()?;
            Some((origin.to_owned(), at))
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
            fetched: BTreeMap::from([("http://archive.ubuntu.com/ubuntu".into(), checked_at)]),
        }
    }

    #[test]
    fn policy_keeps_architectures_apart_and_drops_logins() {
        let at = DateTime::UNIX_EPOCH;
        let found = captured(at);
        let version = |name: &str, arch: &str, installed: &str| {
            found.candidate(name, arch, installed).map(|c| c.version)
        };
        assert_eq!(
            version("libfoo", "amd64", "1.0-1").as_deref(),
            Some("1.0-2")
        );
        assert_eq!(version("libfoo", "i386", "1.0-1").as_deref(), Some("1.0-1"));
        // Only dpkg knows `local`, and apt said nothing of `gone`.
        assert_eq!(version("local", "all", "3"), None);
        assert_eq!(version("gone", "i386", "1"), None);

        let newer = found.candidate("libfoo", "amd64", "1.0-1").unwrap();
        assert_eq!(newer.checked_at, Some(at));
        assert_eq!(newer.provenance.len(), 2);
        assert_eq!(
            newer.provenance[1].channel.as_deref(),
            Some("resolute-security/main")
        );
        let same = found.candidate("libfoo", "i386", "1.0-1").unwrap();
        assert!(same.provenance.is_empty());

        // Apt never fetched an index of this origin here, so its age is unknown. Its login is gone.
        let vendor = found.candidate("vendor", "amd64", "1").unwrap();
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
        let candidate = |found: &Candidates| found.candidate("libfoo", "amd64", "1.0-1").unwrap();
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
    fn each_origin_keeps_the_time_of_its_own_index() {
        let dir = tempfile::tempdir().unwrap();
        let name = "archive.ubuntu.com_ubuntu_dists_resolute_InRelease";
        std::fs::write(dir.path().join(name), "").unwrap();
        std::fs::write(
            dir.path()
                .join("packages.example_apt_dists_stable_main_binary-amd64_Packages"),
            "",
        )
        .unwrap();
        let times = fetched(dir.path(), &captured(DateTime::UNIX_EPOCH).policies);
        assert_eq!(
            times.keys().collect::<Vec<_>>(),
            ["http://archive.ubuntu.com/ubuntu"]
        );
    }
}
