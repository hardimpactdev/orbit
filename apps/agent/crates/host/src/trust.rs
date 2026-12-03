//! `ca.trust.ensure`: one certificate in the host's trust store. Lifted from the root trust step of `route.publish_site`;
//! the file's name comes from input, and only the store's own folder is fixed here.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use serde::Deserialize;

use crate::fs;
use crate::{invalid, parse, strings, BlobRef, Failure, Owner, System};

/// The folder `update-ca-certificates` reads local certificates from: part of the host, not of Orbit.
const STORE: &str = "/usr/local/share/ca-certificates/";

/// Where `update-ca-certificates` links each certificate it trusts, as `<name>.pem`: the effective trust, part of the host.
const TRUSTED: &str = "/etc/ssl/certs/";

#[derive(Debug, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    /// The certificate under `name` in the store, with its owner and mode.
    Present { name: String, certificate: BlobRef, owner: Owner },
    /// No certificate under `name`, and `certificate` trusted by no other path either.
    Absent { name: String, certificate: BlobRef },
    /// Add one certificate to an admitted existing bundle inside an Incus guest.
    GuestBundle { at: crate::at::At, path: String, certificate: BlobRef, from_sha256: String },
    /// Add one module block to one NSS module configuration file inside a stopped guest.
    GuestNss {
        at: crate::at::At,
        path: String,
        home: String,
        package: String,
        version: String,
        entry: String,
        owner: crate::at::Ids,
    },
}

/// The bundle `update-ca-certificates` builds from every trusted certificate: the effective trust, part of the host.
const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// Places or removes the certificate, runs the plain `update-ca-certificates` after a change (never `--fresh`, which would
/// rebuild every consumer's links), and verifies the effect with `openssl verify -CAfile <bundle>`: trusted, with a
/// subject-hash link to a file that holds it, for `present`; not trusted for `absent`. Answers `1` on a change and `0` on
/// a repeat.
///
/// # Errors
///
/// `host.input_invalid` for a name outside `<name>.crt` or an owner outside its shape, `host.content_missing` for a blob
/// the executor did not read, `trust.source_mismatch` when `absent` finds other bytes under the name (nothing changes),
/// `trust.not_converged` when the update leaves the trust other than asked, and `trust.ensure_failed` for content that is
/// not exactly one PEM certificate openssl reads, or a failed write or update.
pub fn trust_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if !crate::at::objects(input, &[&["at"], &["at", "instance"], &["owner"], &["certificate"], &["certificate", "blob"]]) {
        return Err(invalid("at and certificate are objects"));
    }
    let input: Input = parse(input)?;
    match &input {
        Input::GuestBundle { at, path, certificate, from_sha256 } => {
            return guest_bundle(system, at, path, certificate, from_sha256);
        }
        Input::GuestNss { at, path, home, package, version, entry, owner } => {
            return guest_nss(system, at, path, home, package, version, entry, owner);
        }
        _ => {}
    }
    let (name, certificate) = match &input {
        Input::Present { name, certificate, .. } | Input::Absent { name, certificate } => (name, certificate),
        Input::GuestBundle { .. } | Input::GuestNss { .. } => return Err(invalid("guest bundle")),

    };
    let stem = name.strip_suffix(".crt").unwrap_or_default();
    if stem.is_empty() || !stem.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) || stem.starts_with('.') {
        return Err(invalid("name"));
    }
    if let Input::Present { owner, .. } = &input {
        if !owner.valid() {
            return Err(invalid("owner"));
        }
    }
    let failed = |detail: String| Failure::new("trust.ensure_failed", detail);
    let dest = system.path(&format!("{STORE}{name}"));
    let bytes = certificate.bytes(system)?;
    let body = one_certificate(&bytes).ok_or_else(|| failed(format!("{name} is not exactly one PEM certificate")))?;
    // openssl reads a copy this run creates, before anything changes: it names the subject's hash and is what `verify` checks.
    let (candidate, mut stream) = fs::scratch(&dest, "candidate", |path| std::fs::File::options().write(true).create_new(true).custom_flags(fs::NOFOLLOW).mode(0o600).open(path))
        .map_err(|error| failed(error.to_string()))?;
    let result = stream.write_all(&bytes).and_then(|()| stream.sync_all()).map_err(|error| failed(error.to_string())).and_then(|()| converge(system, &input, &dest, &candidate, &bytes, &body));
    let _ = std::fs::remove_file(&candidate);
    result
}

/// Add one certificate to one existing bundle without booting the guest.
const DPKG_STATUS: &str = "/var/lib/dpkg/status";

fn guest_bundle(
    system: &impl System,
    at: &crate::at::At,
    path: &str,
    certificate: &BlobRef,
    expected: &str,
) -> Result<u32, Failure> {
    use crate::at::{Held, Kind};

    let failed = |detail: String| Failure::new("trust.ensure_failed", detail);
    if !at.valid() || !crate::bounded(path) || !crate::DIGEST.is_match(expected) {
        return Err(invalid("guest bundle path, at or from_sha256"));
    }
    let certificate = certificate.bytes(system)?;
    let body = one_certificate(&certificate).ok_or_else(|| failed("the source is not one PEM certificate".into()))?;
    let parsed = system.exec(30, &strings(&["/usr/bin/openssl", "x509", "-noout", "-subject_hash"]), Some(&certificate))
        .map_err(|_| failed("cannot validate the certificate".into()))?;
    if parsed.code != Some(0) {
        return Err(failed("cannot validate the certificate".into()));
    }
    let read = || -> Result<(Vec<u8>, Held), Failure> {
        if at.kind_within(system, path, Some(crate::read::STAGED)).map_err(failed)? != Some(Kind::File) {
            return Err(failed("the guest bundle is not a regular file".into()));
        }
        at.archived(system, path, Some(crate::read::STAGED), |copy| {
            let (uid, gid, mode) = system.owner_of(copy)?;
            let bytes = std::fs::read(copy).map_err(|error| error.to_string())?;
            let held = Held { sha256: crate::sha256(&bytes), uid, gid, mode };
            Ok((bytes, held))
        }).map_err(failed)?.ok_or_else(|| failed("the guest bundle disappeared".into()))
    };
    check_stopped(system, at)?;
    let (mut bytes, held) = read()?;
    let text = std::str::from_utf8(&bytes).map_err(|_| failed("the guest bundle is not UTF-8".into()))?;
    if contains_certificate(text, &body) {
        return Ok(0);
    }
    if held.sha256 != expected {
        return Err(Failure::new("trust.source_mismatch", "the guest bundle changed"));
    }
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    bytes.extend(certificate);
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    if u64::try_from(bytes.len()).map_or(true, |length| length >= crate::read::STAGED) {
        return Err(failed("the new guest bundle exceeds the read limit".into()));
    }
    if read()?.1 != held {
        return Err(Failure::new("trust.source_mismatch", "the guest bundle changed before the write"));
    }
    check_stopped(system, at)?;
    at.push(system, path, &bytes, held.uid, held.gid, held.mode).map_err(failed)?;
    let (_, after) = read()?;
    let expected = Held { sha256: crate::sha256(&bytes), ..held };
    if after != expected {
        return Err(Failure::new("trust.not_converged", "the guest bundle did not read back"));
    }
    Ok(1)
}

fn check_stopped(system: &impl System, at: &crate::at::At) -> Result<(), Failure> {
    let failed = || Failure::new("trust.ensure_failed", "the guest is not verified stopped");
    let reply = crate::at::At::query_local(system, std::time::Duration::from_secs(10), &at.state())
        .map_err(|_| failed())?;
    let state: serde_json::Value = serde_json::from_str(&reply).map_err(|_| failed())?;
    if state["status"] != "Stopped" {
        return Err(failed());
    }
    Ok(())
}

#[expect(clippy::too_many_arguments, reason = "each admitted operand belongs to one NSS module configuration file")]
fn guest_nss(
    system: &impl System,
    at: &crate::at::At,
    path: &str,
    home: &str,
    package: &str,
    version: &str,
    entry: &str,
    owner: &crate::at::Ids,
) -> Result<u32, Failure> {
    use crate::at::Kind;
    let failed = |detail: String| Failure::new("trust.ensure_failed", detail);
    let Some(mode) = owner.bits().filter(|mode| *mode == 0o600) else {
        return Err(invalid("NSS file mode"));
    };
    let Some(module) = entry.lines().next().and_then(|line| line.strip_prefix("library=")) else {
        return Err(invalid("NSS module block"));
    };
    if !at.valid() || !crate::bounded(path) || !crate::bounded(home)
        || Path::new(path).parent().is_none_or(|parent| !parent.starts_with(home))
        || !crate::bounded(module) || module.contains(char::is_whitespace)
        || entry.len() > 4096 || entry.contains(['\0', '\r'])
        || !(1..=128).contains(&package.len())
        || !package.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+.-".contains(&b))
        || !(1..=128).contains(&version.len()) || version.chars().any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err(invalid("NSS module"));
    }
    check_stopped(system, at)?;
    match at.kind(system, home).map_err(failed)? {
        None => return Ok(0),
        Some(Kind::Folder) => {}
        _ => return Err(failed("the guest home is not a directory".into())),
    }
    // Read the package status in place through Incus, refusing oversized files before dependence on their contents.
    if at
        .kind_within(system, DPKG_STATUS, Some(4 * 1024 * 1024 + 1))
        .map_err(failed)?
        != Some(Kind::File)
    {
        return Err(failed(
            "the guest package status is not a regular file".into(),
        ));
    }
    let status = at
        .archived(system, DPKG_STATUS, Some(4 * 1024 * 1024 + 1), |file| {
            std::fs::read_to_string(file).map_err(|error| error.to_string())
        })
        .map_err(failed)?
        .ok_or_else(|| failed("the package status is absent".into()))?;
    if !installed_package(&status, package, version) {
        return Err(Failure::new("trust.package_version_mismatch", "the admitted trust module package is not installed"));
    }
    let read = || -> Result<Option<Vec<u8>>, Failure> {
        match at.kind_within(system, path, Some(crate::read::STAGED)).map_err(failed)? {
            None => Ok(None),
            Some(Kind::File) => at.archived(system, path, Some(crate::read::STAGED), |copy| {
                std::fs::read(copy).map_err(|error| error.to_string())
            }).map_err(failed),
            _ => Err(failed("the NSS configuration is not a regular file".into())),
        }
    };
    let before = read()?;
    let held = before.as_deref().map(std::str::from_utf8).transpose()
        .map_err(|_| failed("the NSS configuration is not UTF-8".into()))?
        .unwrap_or_default();
    let first = entry.lines().next().unwrap_or_default();
    if held.lines().any(|line| line == first) {
        return Ok(0);
    }
    let separator = if held.is_empty() || held.ends_with("\n\n") { "" }
        else if held.ends_with('\n') { "\n" } else { "\n\n" };
    let bytes = format!("{held}{separator}{entry}").into_bytes();
    if u64::try_from(bytes.len()).map_or(true, |length| length >= crate::read::STAGED)
        || read()? != before
    {
        return Err(Failure::new(
            "trust.source_mismatch",
            "the NSS configuration changed or exceeds its bound",
        ));
    }
    check_stopped(system, at)?;
    at.push(system, path, &bytes, owner.uid, owner.gid, mode).map_err(failed)?;
    let held = at.held(system, path).map_err(failed)?;
    if held.is_none_or(|held| held.sha256 != crate::sha256(&bytes) || held.uid != owner.uid
        || held.gid != owner.gid || held.mode != mode) {
        return Err(Failure::new("trust.not_converged", "the NSS configuration did not read back"));
    }
    Ok(1)
}

fn installed_package(status: &str, name: &str, expected: &str) -> bool {
    status.split("\n\n").any(|paragraph| {
        let field = |key| paragraph.lines().find_map(|line| line.strip_prefix(key));
        field("Package: ") == Some(name) && field("Version: ") == Some(expected)
            && field("Status: ") == Some("install ok installed")
    })
}

fn contains_certificate(bundle: &str, body: &str) -> bool {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    bundle.split(BEGIN).skip(1).filter_map(|block| block.split_once(END)).any(|(held, _)| {
        held.chars().filter(|ch| !ch.is_whitespace()).eq(body.chars())
    })
}

fn converge(system: &impl System, input: &Input, dest: &std::path::Path, candidate: &std::path::Path, bytes: &[u8], body: &str) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("trust.ensure_failed", detail);
    let unconverged = |detail: &str| Failure::new("trust.not_converged", detail.to_owned());
    let candidate = candidate.to_string_lossy();
    let hash = system.run(30, &strings(&["/usr/bin/openssl", "x509", "-noout", "-subject_hash", "-in", &candidate])).map_err(failed)?.trim().to_owned();
    if hash.len() != 8 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(failed("openssl gave no subject hash".to_owned()));
    }
    let bundle = system.path(BUNDLE).to_string_lossy().into_owned();
    // Trust in the named bundle only: openssl's default folder and store stay out. Only a conclusive answer counts; a
    // timeout, a command that cannot start or any other failure fails the action.
    let trusted = || match system.run(30, &strings(&["/usr/bin/openssl", "verify", "-no-CApath", "-no-CAstore", "-CAfile", &bundle, &candidate])) {
        Ok(out) if out.trim_end().ends_with(": OK") => Ok(true),
        Err(detail) if detail.contains("verification failed") => Ok(false),
        Ok(out) => Err(failed(format!("openssl verify gave no answer: {out}"))),
        Err(detail) => Err(failed(format!("openssl verify: {detail}"))),
    };
    let hashed = || (0..10).any(|index| std::fs::read(system.path(&format!("{TRUSTED}{hash}.{index}"))).is_ok_and(|held| one_certificate(&held).as_deref() == Some(body)));
    let update = || system.run(60, &strings(&["/usr/sbin/update-ca-certificates"])).map_err(failed);
    match input {
        Input::GuestBundle { .. } | Input::GuestNss { .. } => Err(invalid("guest bundle")),
        Input::Present { owner, .. } => {
            let ids = owner.ids(system, "trust.ensure_failed")?;
            let changed = fs::ensure(dest, bytes, ids).map_err(|error| failed(error.to_string()))?;
            let held = || Ok::<bool, Failure>(trusted()? && hashed());
            if !changed && held()? {
                return Ok(0);
            }
            update()?;
            if !held()? {
                return Err(unconverged("the update left the certificate untrusted or without its subject-hash link"));
            }
            Ok(1)
        }
        Input::Absent { .. } => {
            // Only the source that holds this certificate goes; other bytes under the name are someone else's.
            let removed = match fs::read(dest).map_err(|error| failed(error.to_string()))? {
                Some((held, _)) if held != bytes => return Err(Failure::new("trust.source_mismatch", format!("{} holds another certificate", dest.display()))),
                Some(_) => {
                    std::fs::remove_file(dest).map_err(|error| failed(error.to_string()))?;
                    true
                }
                None => false,
            };
            if !removed && !trusted()? {
                return Ok(0);
            }
            update()?;
            if trusted()? {
                return Err(unconverged("the update left the certificate trusted"));
            }
            Ok(1)
        }
    }
}

/// The base64 body of `bytes` when they are exactly one PEM certificate block, with nothing but blank space around it.
fn one_certificate(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    let body = text.strip_prefix("-----BEGIN CERTIFICATE-----")?.strip_suffix("-----END CERTIFICATE-----")?;
    let body: String = body.split_whitespace().collect();
    (!body.is_empty() && body.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))).then_some(body)
}


#[cfg(test)]
mod tests {
    use super::{contains_certificate, installed_package, one_certificate};

    #[test]
    fn package_status_requires_one_installed_record_at_the_admitted_version() {
        let status = "Package: example\nStatus: deinstall ok config-files\nVersion: 1.0\n\nPackage: example\nStatus: install ok installed\nVersion: 2:1.5-2\n";
        assert!(installed_package(status, "example", "2:1.5-2"));
        assert!(!installed_package(status, "example", "1.0"));
        assert!(!installed_package(status, "another", "2:1.5-2"));
    }

    #[test]
    fn bundle_matches_one_exact_certificate_with_reflowed_pem() {
        let cert = one_certificate(b"-----BEGIN CERTIFICATE-----\nYXNkZg==\n-----END CERTIFICATE-----").expect("certificate");
        assert!(contains_certificate("-----BEGIN CERTIFICATE-----\nYWJjZA==\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\nYXNk\nZg==\n-----END CERTIFICATE-----", &cert));
        assert!(!contains_certificate("-----BEGIN CERTIFICATE-----\nYXNkZg==XX\n-----END CERTIFICATE-----", &cert));
        assert!(!contains_certificate("YXNkZg==", &cert));
    }
}
