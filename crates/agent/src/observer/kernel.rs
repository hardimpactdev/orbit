//! Linux kernel facts from procfs, dpkg and the local Ubuntu security archive.

mod security;

use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use orbit_command::BoundedCommand;
use orbit_proto::state::KernelObservation;

use super::packages::DPKG_STATUS;

// State reads already run on the blocking pool. Share one budget across all
// subprocesses on a cache miss, including dpkg comparisons.
const BUDGET: Duration = Duration::from_secs(4);
const RETRY: chrono::Duration = chrono::Duration::minutes(15);
const MAX_FILE: usize = 64 * 1024 * 1024;

/// Facts derived from files, good while the files' change times are the same and until `expires`.
pub(super) struct Cached<T> {
    pub(super) stamps: Vec<(i64, i64)>,
    pub(super) sampled: DateTime<Utc>,
    pub(super) expires: DateTime<Utc>,
    pub(super) facts: T,
}

impl<T> Cached<T> {
    pub(super) fn current(&self, stamps: &[(i64, i64)], now: DateTime<Utc>) -> Option<&T> {
        (self.stamps == stamps && (self.sampled..self.expires).contains(&now))
            .then_some(&self.facts)
    }
}

impl Cached<KernelObservation> {
    fn reuse(
        &self,
        running: Option<&str>,
        stamps: &[(i64, i64)],
        now: DateTime<Utc>,
    ) -> Option<KernelObservation> {
        let facts = self
            .current(stamps, now)
            .filter(|facts| facts.running_release.as_deref() == running)?;
        Some(KernelObservation {
            observed_at: Some(timestamp(now)),
            ..facts.clone()
        })
    }
}

/// Read the active release independently, even on guests without a kernel package.
pub(super) fn observe() -> Option<KernelObservation> {
    static CACHE: Mutex<Option<Cached<KernelObservation>>> = Mutex::new(None);
    let running = fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let mut cache = CACHE.lock().expect("kernel cache lock poisoned");
    let now = Utc::now();
    let stamps = stamps();
    if let Some(last) = cache.as_ref()
        && let Some(stamps) = stamps.as_deref()
        && let Some(facts) = last.reuse(running.as_deref(), stamps, now)
    {
        return Some(facts);
    }

    let deadline = Instant::now() + BUDGET;
    let status = read_file(Path::new(DPKG_STATUS), MAX_FILE);
    let installed = status
        .as_deref()
        .and_then(|db| newest(db, running.as_deref(), None, deadline));
    if running.is_none() && installed.is_none() {
        return None;
    }
    let mut facts = KernelObservation {
        running_release: running,
        installed_release: installed.map(|image| image.release.to_owned()),
        installed_version: installed.map(|image| image.version.to_owned()),
        observed_at: Some(timestamp(now)),
        ..Default::default()
    };
    let mut expires = now + RETRY;
    if let Some(image) = installed
        && let Some(check) = security::check(image, now, deadline)
    {
        facts.security_update_available = Some(check.target.is_some());
        facts.security_update_version = check.target;
        facts.security_checked_at = Some(timestamp(now));
        expires = expires.min(check.expires);
    }
    *cache = stamps.map(|stamps| Cached {
        stamps,
        sampled: now,
        expires,
        facts: facts.clone(),
    });
    Some(facts)
}

fn timestamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Secs, true)
}

// APT replaces lists atomically. Also watch in-place edits to the security
// lists and sources, without retaining repository names in the cache.
fn stamps() -> Option<Vec<(i64, i64)>> {
    stamps_of(
        &[
            DPKG_STATUS,
            "/etc/os-release",
            security::KEYRING,
            "/etc/apt/sources.list",
        ],
        &[security::LISTS, "/etc/apt/sources.list.d"],
        |dir, name| dir != security::LISTS || name.contains("-security_"),
    )
}

/// The change times of `files`, of `dirs` and of the entries of `dirs` that `watched` names. None for a folder too large
/// to watch.
pub(super) fn stamps_of(
    files: &[&str],
    dirs: &[&str],
    watched: impl Fn(&str, &str) -> bool,
) -> Option<Vec<(i64, i64)>> {
    let stamp = |path: &Path| {
        fs::metadata(path)
            .map(|m| (m.ctime(), m.ctime_nsec()))
            .unwrap_or_default()
    };
    let mut stamps: Vec<_> = files.iter().map(|path| stamp(Path::new(path))).collect();
    for dir in dirs {
        stamps.push(stamp(Path::new(dir)));
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for (i, entry) in entries.enumerate() {
            if i >= 512 {
                return None;
            }
            let entry = entry.ok()?;
            if watched(dir, &entry.file_name().to_string_lossy()) {
                stamps.push(stamp(&entry.path()));
            }
        }
    }
    stamps.sort_unstable();
    Some(stamps)
}

fn read_file(path: &Path, limit: usize) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > limit as u64 {
        return None;
    }
    let mut text = String::new();
    file.take(limit as u64 + 1).read_to_string(&mut text).ok()?;
    (text.len() <= limit).then_some(text)
}

fn command(program: &str, deadline: Instant) -> BoundedCommand {
    let mut cmd = BoundedCommand::new(program, BUDGET);
    cmd.deadline(deadline).env_clear().env("LC_ALL", "C");
    cmd
}

fn newer(version: &str, than: &str, deadline: Instant) -> Option<bool> {
    let mut cmd = command("/usr/bin/dpkg", deadline);
    cmd.args(["--compare-versions", version, "gt", than]);
    let result = cmd.run().ok()?;
    // dpkg can warn about a malformed version and still return a comparison.
    if !result.stderr.is_empty() {
        return None;
    }
    match result.code()? {
        0 => Some(true),
        1 => Some(false),
        _ => None,
    }
}

fn field<'a>(stanza: &'a str, prefix: &str) -> Option<&'a str> {
    stanza
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .map(str::trim)
}

#[derive(Clone, Copy, Debug)]
struct Image<'a> {
    release: &'a str,
    version: &'a str,
    arch: &'a str,
    signed: bool,
}

fn track(release: &str) -> Option<(&str, &str)> {
    let (series, tail) = release.split_once('-')?;
    let (abi, flavour) = tail.split_once('-')?;
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (series.split('.').count() == 3
        && series.split('.').all(numeric)
        && numeric(abi)
        && !flavour.is_empty())
    .then_some((series, flavour))
}

/// The same versioned image names appear in dpkg status and Packages.
/// A missing running release only permits an unambiguous installed track.
fn newest<'a>(
    records: &'a str,
    running: Option<&str>,
    archive_arch: Option<&str>,
    deadline: Instant,
) -> Option<Image<'a>> {
    let mut tracked = match running {
        Some(release) => Some(track(release)?),
        None => None,
    };
    let mut best: Option<Image<'_>> = None;
    for stanza in records.split("\n\n") {
        let Some(name) = stanza
            .strip_prefix("Package: linux-image-")
            .and_then(|s| s.lines().next())
        else {
            continue;
        };
        let release = name.strip_prefix("unsigned-").unwrap_or(name);
        let Some(series) = track(release) else {
            continue;
        };
        if running.is_some() && tracked != Some(series) {
            continue;
        }
        let signed = name == release
            && field(stanza, "Source: ").and_then(|s| s.split_whitespace().next())
                == Some("linux-signed");
        if archive_arch.is_some() {
            if name != release {
                continue;
            }
            if !signed {
                return None;
            }
        } else if !matches!(
            field(stanza, "Status: "),
            Some("install ok installed" | "hold ok installed")
        ) {
            continue;
        }
        let image = Image {
            release,
            version: field(stanza, "Version: ")?,
            arch: field(stanza, "Architecture: ")?,
            signed,
        };
        if tracked.is_some_and(|t| t != series)
            || archive_arch.is_some_and(|arch| image.arch != arch)
            || !image
                .version
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit)
            || image.arch.is_empty()
        {
            return None;
        }
        tracked = Some(series);
        if let Some(old) = best {
            if old.arch != image.arch {
                return None;
            }
            if !newer(image.version, old.version, deadline)? {
                continue;
            }
        }
        best = Some(image);
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observer::packages::candidates;

    #[test]
    fn cached_checks_keep_their_time_and_expire_on_input_changes() {
        let sampled = DateTime::UNIX_EPOCH;
        let now = sampled + chrono::Duration::seconds(30);
        let cached = Cached {
            stamps: vec![(1, 0), (2, 0)],
            sampled,
            expires: sampled + RETRY,
            facts: KernelObservation {
                security_update_available: Some(false),
                security_checked_at: Some(timestamp(sampled)),
                ..Default::default()
            },
        };
        let facts = cached.reuse(None, &cached.stamps, now).unwrap();
        assert_eq!(facts.observed_at, Some(timestamp(now)));
        assert_eq!(facts.security_checked_at, Some(timestamp(sampled)));
        assert!(cached.reuse(None, &[(1, 0), (2, 1)], now).is_none());
        assert!(cached.reuse(None, &cached.stamps, cached.expires).is_none());

        // The package candidates follow the same rule: a later read of the same files leaves their check time alone.
        let cached = Cached {
            stamps: cached.stamps,
            sampled,
            expires: cached.expires,
            facts: candidates::tests::captured(sampled),
        };
        let found = cached.current(&[(1, 0), (2, 0)], now).unwrap();
        for (arch, version) in [("amd64", "1.0-2"), ("i386", "1.0-1")] {
            let candidate = found.candidate("libfoo", arch, "1.0-1").unwrap().unwrap();
            assert_eq!(candidate.version, version, "{arch}");
            assert_eq!(candidate.checked_at, Some(sampled), "{arch}");
        }
        assert!(cached.current(&[(1, 0), (2, 1)], now).is_none());
        assert!(cached.current(&cached.stamps, cached.expires).is_none());
    }

    #[test]
    fn noble_keeps_the_newest_fully_installed_image_on_the_running_track() {
        let status = "Package: linux-image-6.8.0-100-generic
Status: hold ok installed
Architecture: amd64
Source: linux-signed
Version: 6.8.0-100.100

Package: linux-image-6.8.0-99-generic
Status: install ok installed
Architecture: amd64
Source: linux-signed
Version: 6.8.0-99.99

Package: linux-image-6.8.0-101-generic
Status: install ok unpacked
Architecture: amd64
Version: 6.8.0-101.101

Package: linux-image-6.8.0-102-generic
Status: deinstall ok config-files
Architecture: amd64
Version: 6.8.0-102.102

Package: linux-image-6.8.0-1030-aws
Status: install ok installed
Architecture: amd64
Version: 6.8.0-1030.32

Package: linux-image-6.14.0-37-generic
Status: install ok installed
Architecture: amd64
Source: linux-signed-hwe-6.14
Version: 6.14.0-37.37~24.04.1

Package: linux-image-generic
Status: install ok installed
Architecture: amd64
Version: 6.8.0-100.100";
        let deadline = Instant::now() + BUDGET;
        let installed = newest(status, Some("6.8.0-99-generic"), None, deadline).unwrap();
        assert_eq!(installed.release, "6.8.0-100-generic");
        assert_eq!(installed.version, "6.8.0-100.100");
        assert!(newest(status, None, None, deadline).is_none());
        assert!(newest(status, Some("7.0.0-44-generic"), None, deadline).is_none());
    }
}
