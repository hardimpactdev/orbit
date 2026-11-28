//! `ca.trust.ensure`: one certificate in the host's trust store. Lifted from the root trust step of `route.publish_site`;
//! the file's name comes from input, and only the store's own folder is fixed here.

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;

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
}

/// The bundle `update-ca-certificates` builds from every trusted certificate: the effective trust, part of the host.
const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// Places or removes the certificate, runs the plain `update-ca-certificates` after a change (never `--fresh`, which would
/// rebuild every consumer's links), and verifies the effect with `openssl verify`: for `present`, trusted by the bundle
/// (`-CAfile`) and by the folder lookup (`-CApath`) through the source's own name and hash links; for `absent`, not trusted
/// by the bundle. When the source's own links no longer lead to its bytes, `present` removes exactly those links, found by
/// `readlink`, before the update, and puts them back when the update or the read-back fails. Answers `1` on a change or
/// repair and `0` on a repeat.
///
/// # Errors
///
/// `host.input_invalid` for a name outside `<name>.crt` or an owner outside its shape, `host.content_missing` for a blob
/// the executor did not read, `trust.source_mismatch` when `absent` finds other bytes under the name (nothing changes),
/// `trust.not_converged` when the update leaves the trust other than asked, and `trust.ensure_failed` for content that is
/// not exactly one PEM certificate openssl reads, or a failed write or update.
pub fn trust_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    let input: Input = parse(input)?;
    let (name, certificate) = match &input {
        Input::Present { name, certificate, .. } | Input::Absent { name, certificate } => (name, certificate),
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

fn converge(system: &impl System, input: &Input, dest: &std::path::Path, candidate: &std::path::Path, bytes: &[u8], body: &str) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("trust.ensure_failed", detail);
    let unconverged = |detail: &str| Failure::new("trust.not_converged", detail.to_owned());
    let candidate = candidate.to_string_lossy();
    let hash = system.run(30, &strings(&["/usr/bin/openssl", "x509", "-noout", "-subject_hash", "-in", &candidate])).map_err(failed)?.trim().to_owned();
    if hash.len() != 8 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(failed("openssl gave no subject hash".to_owned()));
    }
    let bundle = system.path(BUNDLE).to_string_lossy().into_owned();
    let folder = system.path(TRUSTED);
    let folder_arg = folder.to_string_lossy().into_owned();
    // Trust in the named bundle only: openssl's default folder and store stay out. Only a conclusive answer counts; a
    // timeout, a command that cannot start or any other failure fails the action.
    let verify = |store: &[&str], file: &str| {
        let argv: Vec<&str> = ["/usr/bin/openssl", "verify"].into_iter().chain(store.iter().copied()).chain([file]).collect();
        match system.run(30, &strings(&argv)) {
            Ok(out) if out.trim_end().ends_with(": OK") => Ok(true),
            Err(detail) if detail.contains("verification failed") => Ok(false),
            Ok(out) => Err(failed(format!("openssl verify gave no answer: {out}"))),
            Err(detail) => Err(failed(format!("openssl verify: {detail}"))),
        }
    };
    let trusted = || verify(&["-no-CApath", "-no-CAstore", "-CAfile", &bundle], &candidate);
    let update = || system.run(60, &strings(&["/usr/sbin/update-ca-certificates"])).map_err(failed);
    match input {
        Input::Present { owner, .. } => {
            let ids = owner.ids(system, "trust.ensure_failed")?;
            let source = dest.to_string_lossy().into_owned();
            // The folder lookup as openssl does it, then this source's own links: a name link that leads to the source, and a
            // hash link under the subject's hash that leads to that name link, which the lookup reaches and which holds the bytes.
            let linked = || {
                let (names, hashes) = own_links(&folder, dest).map_err(|error| failed(error.to_string()))?;
                let reached = |path: &std::path::Path| {
                    let index = path.file_name().and_then(|name| name.to_str()).and_then(|name| name.strip_prefix(&format!("{hash}."))).and_then(|index| index.parse::<u32>().ok());
                    index.is_some_and(|index| (0..index).all(|earlier| std::fs::metadata(folder.join(format!("{hash}.{earlier}"))).is_ok()))
                        && std::fs::read(path).is_ok_and(|held| one_certificate(&held).as_deref() == Some(body))
                };
                Ok::<bool, Failure>(!names.is_empty() && !hashes.is_empty() && hashes.iter().all(|(path, _)| reached(path)))
            };
            let held = || Ok::<bool, Failure>(trusted()? && verify(&["-no-CAfile", "-no-CAstore", "-CApath", &folder_arg], &source)? && linked()?);
            let changed = fs::ensure(dest, bytes, ids).map_err(|error| failed(error.to_string()))?;
            if !changed && held()? {
                return Ok(0);
            }
            // Links that still lead to the bytes stay, so a mode or bundle repair unlinks nothing. Otherwise only this source's
            // own links go, recorded first: the plain update then adds the name link again and rehashes.
            let removed = if linked()? { Vec::new() } else { unlink(&folder, dest).map_err(|error| failed(error.to_string()))? };
            let result = update().and_then(|_| if held()? { Ok(1) } else { Err(unconverged("the update left the certificate untrusted or without its subject-hash link")) });
            match result {
                Err(failure) if !removed.is_empty() => Err(match restore(&removed) {
                    Ok(()) => failure,
                    Err(error) => Failure::new(failure.code, format!("{}; restoring its links: {error}", failure.detail)),
                }),
                result => result,
            }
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

/// A link in the trusted folder: its path and its target exactly as `readlink` gives it.
type Link = (std::path::PathBuf, std::path::PathBuf);

/// The source's own links, by `readlink` alone and never by subject: the name links whose target resolves to `dest`, and
/// the hash links whose target resolves to one of those. Other sources' links are never among them, even with the same
/// subject or when stale.
fn own_links(folder: &std::path::Path, dest: &std::path::Path) -> std::io::Result<(Vec<Link>, Vec<Link>)> {
    let mut links = Vec::new();
    let entries = match std::fs::read_dir(folder) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        entries => entries?,
    };
    for entry in entries {
        let path = entry?.path();
        match std::fs::read_link(&path) {
            Ok(target) => links.push((path, target)),
            Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidInput) => {}
            Err(error) => return Err(error),
        }
    }
    let names: Vec<Link> = links.iter().filter(|(_, target)| folder.join(target) == dest).cloned().collect();
    let hashes = links.into_iter().filter(|(_, target)| names.iter().any(|(name, _)| folder.join(target) == *name)).collect();
    Ok((names, hashes))
}

/// Removes the source's own links and answers what it removed, so a failed order can put them back.
fn unlink(folder: &std::path::Path, dest: &std::path::Path) -> std::io::Result<Vec<Link>> {
    let (names, hashes) = own_links(folder, dest)?;
    let mut removed = Vec::new();
    for link in hashes.into_iter().chain(names) {
        if let Err(error) = std::fs::remove_file(&link.0) {
            restore(&removed)?;
            return Err(error);
        }
        removed.push(link);
    }
    Ok(removed)
}

/// Puts removed links back as they were: a link already back with its target stays, anything else under its name goes.
fn restore(removed: &[Link]) -> std::io::Result<()> {
    for (path, target) in removed {
        if std::fs::read_link(path).is_ok_and(|now| now == *target) {
            continue;
        }
        match std::fs::remove_file(path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        std::os::unix::fs::symlink(target, path)?;
    }
    Ok(())
}

/// The base64 body of `bytes` when they are exactly one PEM certificate block, with nothing but blank space around it.
fn one_certificate(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    let body = text.strip_prefix("-----BEGIN CERTIFICATE-----")?.strip_suffix("-----END CERTIFICATE-----")?;
    let body: String = body.split_whitespace().collect();
    (!body.is_empty() && body.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))).then_some(body)
}
