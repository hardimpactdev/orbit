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

/// The configuration `update-ca-certificates` reads its system sources from: part of the host, not of Orbit.
const CONF: &str = "/etc/ca-certificates.conf";

/// The bundle `update-ca-certificates` builds from every trusted certificate: the effective trust, part of the host.
const BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

/// Places or removes the certificate and verifies the effect with `openssl verify`. For `present`, after a change or a
/// failed read-back it runs the plain `update-ca-certificates`, and `openssl rehash` of the hash folder when the read-back
/// still fails. It counts as converged when the bundle (`-CAfile`) and the folder lookup (`-CApath`) both trust the named
/// source and no hash entry resolves to it under another subject's hash. For `absent`, after a change it runs the plain
/// updater and checks that the bundle does not trust the certificate. Answers `1` on a change or repair and `0` on a repeat.
///
/// # Errors
///
/// `host.input_invalid` for a name outside `<name>.crt` or an owner outside its shape, `host.content_missing` for a blob
/// the executor did not read, `trust.source_mismatch` when `absent` finds other bytes under the name (nothing changes),
/// `trust.store_unsupported` when `/etc/ca-certificates.conf` is missing or holds no active line (nothing changes),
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
    // With its configuration missing or without an active line, the plain updater runs as `--fresh` and drops every link
    // into the configured folders, a client's alias too: that store is not one this action serves, so it changes nothing.
    let conf = system.path(CONF);
    let active = match std::fs::read_to_string(&conf) {
        Ok(text) => text.lines().map(str::trim).any(|line| !line.is_empty() && !line.starts_with('#')),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(failed(format!("{}: {error}", conf.display()))),
    };
    if !active {
        return Err(Failure::new("trust.store_unsupported", format!("{} is missing or lists no certificate", conf.display())));
    }
    let dest = system.path(&format!("{STORE}{name}"));
    let bytes = certificate.bytes(system)?;
    one_certificate(&bytes).ok_or_else(|| failed(format!("{name} is not exactly one PEM certificate")))?;
    // openssl reads a copy this run creates, before anything changes: it names the subject's hash and is what `verify` checks.
    let (candidate, mut stream) = fs::scratch(&dest, "candidate", |path| std::fs::File::options().write(true).create_new(true).custom_flags(fs::NOFOLLOW).mode(0o600).open(path))
        .map_err(|error| failed(error.to_string()))?;
    let result = stream.write_all(&bytes).and_then(|()| stream.sync_all()).map_err(|error| failed(error.to_string())).and_then(|()| converge(system, &input, &dest, &candidate, &bytes));
    let _ = std::fs::remove_file(&candidate);
    result
}

fn converge(system: &impl System, input: &Input, dest: &std::path::Path, candidate: &std::path::Path, bytes: &[u8]) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("trust.ensure_failed", detail);
    let unconverged = |detail: &str| Failure::new("trust.not_converged", detail.to_owned());
    let candidate = candidate.to_string_lossy();
    let hash = system.run(30, &strings(&["/usr/bin/openssl", "x509", "-noout", "-subject_hash", "-in", &candidate])).map_err(failed)?.trim().to_owned();
    if hash.len() != 8 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(failed("openssl gave no subject hash".to_owned()));
    }
    let bundle = system.path(BUNDLE).to_string_lossy().into_owned();
    let folder = system.path(TRUSTED).to_string_lossy().into_owned();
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
    let update = |argv: &[&str]| system.run(60, &strings(argv)).map_err(failed);
    match input {
        Input::Present { owner, .. } => {
            let ids = owner.ids(system, "trust.ensure_failed")?;
            let source = dest.to_string_lossy().into_owned();
            // Trusted by the bundle and by openssl's own folder lookup, whichever file there supplies the certificate, and no
            // hash entry that resolves to the source under another subject's hash: the read-back only reads.
            let current = || hash_entries_current(std::path::Path::new(&folder), dest, &hash).map_err(|error| failed(error.to_string()));
            let held = || Ok::<bool, Failure>(trusted()? && verify(&["-no-CAfile", "-no-CAstore", "-CApath", &folder], &source)? && current()?);
            let changed = fs::ensure(dest, bytes, ids).map_err(|error| failed(error.to_string()))?;
            if !changed && held()? {
                return Ok(0);
            }
            // The plain updater, as main and Swamp run it on every root install, then at most one rehash of the hash entries
            // alone when the read-back still fails: openssl recalculates every `XXXXXXXX.N` and leaves links of other names.
            update(&["/usr/sbin/update-ca-certificates"])?;
            if !held()? {
                update(&["/usr/bin/openssl", "rehash", &folder])?;
            }
            if !held()? {
                return Err(unconverged("the update left the certificate untrusted by the bundle or the hash folder"));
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
            update(&["/usr/sbin/update-ca-certificates"])?;
            if trusted()? {
                return Err(unconverged("the update left the certificate trusted"));
            }
            Ok(1)
        }
    }
}

/// Whether every hash entry `XXXXXXXX.N` in `folder` that resolves to `dest` carries `hash`, the source's subject hash: an
/// entry left from a replaced root under the same name holds the source under its old subject's hash.
fn hash_entries_current(folder: &std::path::Path, dest: &std::path::Path, hash: &str) -> std::io::Result<bool> {
    let dest = std::fs::canonicalize(dest)?;
    let entries = match std::fs::read_dir(folder) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        entries => entries?,
    };
    for entry in entries {
        let path = entry?.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else { continue };
        let Some((prefix, index)) = name.split_once('.') else { continue };
        let hashed = prefix.len() == 8 && prefix.chars().all(|c| c.is_ascii_hexdigit()) && !index.is_empty() && index.chars().all(|c| c.is_ascii_digit());
        if hashed && prefix != hash && std::fs::canonicalize(&path).is_ok_and(|target| target == dest) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The base64 body of `bytes` when they are exactly one PEM certificate block, with nothing but blank space around it.
fn one_certificate(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    let body = text.strip_prefix("-----BEGIN CERTIFICATE-----")?.strip_suffix("-----END CERTIFICATE-----")?;
    let body: String = body.split_whitespace().collect();
    (!body.is_empty() && body.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))).then_some(body)
}
