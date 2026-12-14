//! Check a locally configured security pocket independently of APT's candidate,
//! pinning and holds. The same binary can also appear in -updates.

use std::path::{Path, PathBuf};
use std::time::Instant;

use chrono::{DateTime, NaiveDateTime, Utc};
use sha2::{Digest, Sha256};

use super::{Image, MAX_FILE, command, field, newer, newest, read_file, track};

pub(super) const KEYRING: &str = "/usr/share/keyrings/ubuntu-archive-keyring.gpg";
pub(super) const LISTS: &str = "/var/lib/apt/lists";
// Ubuntu security InRelease normally has no Valid-Until. Allow two daily
// refresh cycles after the signed publication date, never after Valid-Until.
const MAX_AGE: chrono::Duration = chrono::Duration::hours(48);

pub(super) struct Check {
    pub(super) target: Option<String>,
    pub(super) expires: DateTime<Utc>,
}

pub(super) fn check(image: Image<'_>, now: DateTime<Utc>, deadline: Instant) -> Option<Check> {
    let os = read_file(Path::new("/etc/os-release"), 65536)?;
    let codename = ubuntu(&os, image)?;
    let suite = format!("{codename}-security");
    let mut apt = command("/usr/bin/apt-get", deadline);
    apt.args([
        "-o",
        "Dir::Cache::pkgcache=",
        "-o",
        "Dir::Cache::srcpkgcache=",
        "indextargets",
        "--format",
        "$(TRUSTED) $(FILENAME)",
        "Identifier: Packages",
        "Component: main",
        &format!("Release: {suite}"),
        &format!("Architecture: {}", image.arch),
    ]);
    let output = apt.run().ok()?;
    if !output.success() || !output.stderr.is_empty() {
        return None;
    }
    let (release, packages) = paths(
        std::str::from_utf8(&output.stdout).ok()?,
        &suite,
        image.arch,
    )?;
    // APT's Trusted flag can be forced by sources.list. Verify the signed
    // plaintext ourselves and bind the decompressed bytes to its SHA256.
    let signed = verify(read_file(&release, 1024 * 1024)?, deadline)?;
    let expires = expiry(&signed, codename, now)?;
    let mut cat = command("/usr/lib/apt/apt-helper", deadline);
    cat.arg("cat-file").arg(packages).stdout_limit(MAX_FILE);
    let index = cat.run().ok()?;
    if !index.success()
        || !index.stderr.is_empty()
        || !matches_digest(&signed, &index.stdout, image.arch)
    {
        return None;
    }
    let records = std::str::from_utf8(&index.stdout).ok()?;
    compare(records, image, expires, deadline)
}

fn verify(in_release: String, deadline: Instant) -> Option<String> {
    let mut verify = command("/usr/bin/gpgv", deadline);
    verify
        .args(["--keyring", KEYRING, "--output", "-", "-"])
        .stdin(in_release);
    let output = verify.run().ok()?;
    output
        .success()
        .then(|| String::from_utf8(output.stdout).ok())?
}

fn compare(
    records: &str,
    image: Image<'_>,
    expires: DateTime<Utc>,
    deadline: Instant,
) -> Option<Check> {
    let latest = newest(records, Some(image.release), Some(image.arch), deadline)?;
    let available = newer(latest.version, image.version, deadline)?;
    Some(Check {
        target: available.then(|| latest.version.to_owned()),
        expires,
    })
}

// A generic HWE image can have the same flavour as GA but follow a different
// source and transition to another series. Never infer its track from the name.
fn ubuntu<'a>(os: &'a str, image: Image<'_>) -> Option<&'a str> {
    if !image.signed || field(os, "ID=")?.trim_matches('"') != "ubuntu" {
        return None;
    }
    let codename = field(os, "VERSION_CODENAME=")?.trim_matches('"');
    match (codename, track(image.release)?) {
        ("noble", ("6.8.0", "generic")) | ("resolute", ("7.0.0", "generic")) => Some(codename),
        _ => None,
    }
}

fn paths(targets: &str, suite: &str, arch: &str) -> Option<(PathBuf, PathBuf)> {
    let mut lines = targets.lines();
    let packages = Path::new(lines.next()?.strip_prefix("yes ")?);
    if lines.next().is_some() || packages.parent()? != Path::new(LISTS) {
        return None;
    }
    let file = packages.file_name()?.to_str()?;
    let (base, extension) = file.rsplit_once(&format!("_main_binary-{arch}_Packages"))?;
    if !base.ends_with(&format!("_dists_{suite}"))
        || !matches!(extension, "" | ".lz4" | ".xz" | ".gz" | ".zst" | ".bz2")
    {
        return None;
    }
    Some((
        packages.with_file_name(format!("{base}_InRelease")),
        packages.to_owned(),
    ))
}

fn expiry(signed: &str, codename: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    if field(signed, "Origin: ")? != "Ubuntu"
        || field(signed, "Label: ")? != "Ubuntu"
        || field(signed, "Codename: ")? != codename
        || field(signed, "Suite: ")? != format!("{codename}-security")
    {
        return None;
    }
    let date = |s: &str| {
        NaiveDateTime::parse_from_str(s, "%a, %e %b %Y %T UTC")
            .ok()
            .map(|d| d.and_utc())
    };
    let published = date(field(signed, "Date: ")?)?;
    let mut expires = published + MAX_AGE;
    if let Some(until) = field(signed, "Valid-Until: ") {
        expires = expires.min(date(until)?);
    }
    (published..expires).contains(&now).then_some(expires)
}

fn matches_digest(signed: &str, index: &[u8], arch: &str) -> bool {
    let Some((_, hashes)) = signed.split_once("\nSHA256:\n") else {
        return false;
    };
    let path = format!("main/binary-{arch}/Packages");
    let mut entries = hashes
        .lines()
        .take_while(|line| line.starts_with(' '))
        .filter(|line| line.split_whitespace().next_back() == Some(path.as_str()));
    let Some(entry) = entries.next() else {
        return false;
    };
    entries.next().is_none()
        && entry.split_whitespace().eq([
            &format!("{:x}", Sha256::digest(index)),
            &index.len().to_string(),
            &path,
        ]
        .map(String::as_str))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observer::kernel::BUDGET;

    const INSTALLED: Image<'_> = Image {
        release: "7.0.0-44-generic",
        version: "7.0.0-44.44",
        arch: "amd64",
        signed: true,
    };
    const RELEASE: &str = "Origin: Ubuntu
Label: Ubuntu
Suite: resolute-security
Version: 26.04
Codename: resolute
Date: Mon, 14 Dec 2026  4:17:23 UTC
";
    const INDEX: &str = "Package: linux-image-7.0.0-44-generic
Source: linux-signed
Architecture: amd64
Version: 7.0.0-44.44

Package: linux-image-7.0.0-48-generic
Source: linux-signed
Architecture: amd64
Version: 7.0.0-48.48

Package: linux-image-generic
Source: linux-meta
Architecture: amd64
Version: 7.0.0-48.49
Depends: linux-image-7.0.0-48-generic, linux-modules-7.0.0-48-generic
";

    #[test]
    fn security_compares_the_image_version_to_the_installed_package() {
        let check = |version| {
            compare(
                INDEX,
                Image {
                    version,
                    ..INSTALLED
                },
                DateTime::UNIX_EPOCH,
                Instant::now() + BUDGET,
            )
            .unwrap()
            .target
        };
        assert_eq!(check("7.0.0-44.44").as_deref(), Some("7.0.0-48.48"));
        assert_eq!(check("7.0.0-48.48~rc1").as_deref(), Some("7.0.0-48.48"));
        assert_eq!(check("7.0.0-48.48"), None);
        assert_eq!(check("7.0.0-49.49"), None);
        assert!(compare("", INSTALLED, DateTime::UNIX_EPOCH, Instant::now() + BUDGET).is_none());
    }

    #[test]
    fn only_a_single_configured_trusted_security_pocket_counts() {
        let target = "yes /var/lib/apt/lists/security.ubuntu.com_ubuntu_dists_resolute-security_main_binary-amd64_Packages.lz4";
        let select = |s: &str| paths(s, "resolute-security", "amd64");
        let (release, _) = select(target).unwrap();
        assert!(release.ends_with("security.ubuntu.com_ubuntu_dists_resolute-security_InRelease"));
        assert!(select(&target.replace("-security", "-updates")).is_none());
        assert!(select(&target.replace("yes ", "no ")).is_none());
        assert!(select(&format!("{target}\n{target}")).is_none());
        assert!(select("").is_none());
    }

    #[test]
    fn missing_signature_wrong_pocket_stale_or_changed_lists_are_unknown() {
        let now = "2026-12-14T12:00:00Z".parse().unwrap();
        let fresh = |s: &str| expiry(s, "resolute", now).is_some();
        let sha = format!("{:x}", Sha256::digest(INDEX));
        let signed = format!(
            "{RELEASE}SHA256:\n {sha}  {} main/binary-amd64/Packages\n",
            INDEX.len()
        );
        assert!(fresh(&signed));
        assert!(matches_digest(&signed, INDEX.as_bytes(), "amd64"));
        assert!(!matches_digest(&signed, b"tampered", "amd64"));
        assert!(!fresh(&signed.replace("-security", "-updates")));
        assert!(!fresh(&signed.replace("Ubuntu", "Other")));
        assert!(!fresh(&format!(
            "{RELEASE}Valid-Until: Mon, 14 Dec 2026 06:00:00 UTC\n"
        )));
        assert!(expiry(&signed, "resolute", now + MAX_AGE).is_none());
        assert!(expiry(&signed, "resolute", now - MAX_AGE).is_none());
        assert!(verify(signed, Instant::now() + BUDGET).is_none());
    }

    #[test]
    fn no_cross_series_or_flavour_security_guess() {
        let os = "ID=ubuntu\nVERSION_CODENAME=noble";
        assert!(ubuntu(os, INSTALLED).is_none());
        let noble = Image {
            release: "6.8.0-100-generic",
            ..INSTALLED
        };
        assert_eq!(ubuntu(os, noble), Some("noble"));
        assert!(
            ubuntu(
                os,
                Image {
                    signed: false,
                    ..noble
                }
            )
            .is_none()
        );
        assert!(
            ubuntu(
                os,
                Image {
                    release: "6.8.0-1030-aws",
                    ..noble
                }
            )
            .is_none()
        );
    }

    #[test]
    #[ignore = "requires a freshly indexed Ubuntu Resolute amd64 guest"]
    fn resolute_local_archive() {
        let result = check(INSTALLED, Utc::now(), Instant::now() + BUDGET).unwrap();
        assert!(result.target.is_some());
    }
}
