//! Installs one immutable, digest-pinned HTTPS artifact at an absent or digest-pinned destination,
//! in-process without spawning `curl`.
//!
//! Ported from `apps/agent/crates/host/src/download.rs` (`feat/gateway-rust-migration` `e3644ad`),
//! replacing the `curl` subprocess with an in-process `reqwest` client over `rustls` (`ring`):
//! HTTPS only, no redirects unless explicitly host-allowlisted, a 256 MiB cap, SHA-256 verified
//! before atomic publication.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read as _, Seek as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::blocking::Client;
use reqwest::header::LOCATION;
use reqwest::redirect::Policy;
use rustix::fs::{Mode, OFlags, RenameFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{absolute, fs, invalid, parse, Failure, Ids, Owner, System, DIGEST};

const FAILED: &str = "file.download_failed";
/// The largest artifact [`download_ensure`] may transfer: 256 MiB.
pub const MAX_BYTES: u64 = 256 * 1024 * 1024;
/// The longest transfer budget [`download_ensure`] admits: 10 minutes.
const MAX_BUDGET_MS: u64 = 600_000;
const MAX_URL: usize = 4096;
const MAX_REDIRECTS: usize = 3;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    url: String,
    #[serde(default)]
    redirect_hosts: Vec<String>,
    sha256: String,
    max_bytes: u64,
    budget_ms: u64,
    owner: Owner,
    expected: Expected,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Expected {
    Absent(Absent),
    Revision(Revision),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Absent {
    Absent,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    sha256: String,
}

/// A published file and the verified metadata at its name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Download {
    /// `1` when the artifact was written, `0` when the destination already held it.
    pub changes: u32,
    /// The verified SHA-256 in lower-case hex.
    pub sha256: String,
    /// The owner's numeric user id.
    pub uid: u32,
    /// The owner's numeric group id.
    pub gid: u32,
    /// The permission bits.
    pub mode: u32,
}

fn failed(detail: impl Into<String>) -> Failure {
    Failure::new(FAILED, detail)
}

fn conflict() -> Failure {
    Failure::new(
        "owned_revision_conflict",
        "artifact destination already holds a different entry",
    )
}

/// Downloads one HTTPS file within a byte and time budget, publishing it atomically if its
/// destination matches the expected revision.
///
/// Transfers run in-process through `reqwest` (HTTPS only, no automatic redirects, system proxy
/// respected). Redirects are refused by default; when `redirect_hosts` is provided, at most three
/// HTTPS hops to those exact hostnames are followed. The body is capped at `max_bytes` (at most
/// [`MAX_BYTES`], 256 MiB) and verified against `sha256` before renaming into place.
///
/// # Errors
///
/// `host.input_invalid` for malformed URLs, non-HTTPS schemes, invalid digests, oversized limits,
/// or unsafe owners/modes; `file.download_digest_mismatch` when the downloaded bytes do not hash
/// to `sha256`; `owned_revision_conflict` when the destination already holds a different entry;
/// `file.download_failed` for a disallowed redirect, HTTP error, oversize body, timeout, or I/O
/// error.
pub fn download_ensure(
    system: &impl System,
    value: &serde_json::Value,
) -> Result<Download, Failure> {
    ensure(system, value, |url, left, max, file| {
        system.fetch_https(url, left, max, file).map_err(failed)
    })
}

fn ensure(
    system: &impl System,
    value: &serde_json::Value,
    fetch: impl Fn(&str, Duration, u64, &mut File) -> Result<Option<String>, Failure>,
) -> Result<Download, Failure> {
    let input: Input = parse(value)?;
    if !absolute(&input.path)
        || url_host(&input.url).is_none()
        || !DIGEST.is_match(&input.sha256)
        || matches!(&input.expected, Expected::Revision(revision) if !DIGEST.is_match(&revision.sha256))
        || !input.owner.valid()
        || input.redirect_hosts.len() > 5
        || !input.redirect_hosts.iter().all(|host| hostname(host))
        || !(1..=MAX_BYTES).contains(&input.max_bytes)
        || !(1..=MAX_BUDGET_MS).contains(&input.budget_ms)
    {
        return Err(invalid("download"));
    }
    let deadline = system.now() + Duration::from_millis(input.budget_ms);
    let ids = input.owner.ids(system, FAILED)?;
    let executor_uid = rustix::process::geteuid().as_raw();
    if ids.uid != executor_uid || ids.mode & 0o7022 != 0 {
        return Err(invalid("download owner or mode"));
    }
    let destination = system.path(&input.path);
    let leaf = destination
        .file_name()
        .ok_or_else(|| invalid("download path"))?;
    let folder = rustix::fs::open(
        destination
            .parent()
            .ok_or_else(|| invalid("download path"))?,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| failed("destination directory cannot be opened"))?;
    let metadata =
        rustix::fs::fstat(&folder).map_err(|_| failed("destination directory stat failed"))?;
    if metadata.st_uid != executor_uid || metadata.st_mode & 0o022 != 0 {
        return Err(failed(
            "destination directory must be owned by the executor and protected from other writers",
        ));
    }
    let pinned = PathBuf::from(format!("/proc/self/fd/{}", folder.as_raw_fd())).join(leaf);
    let result = |changes| Download {
        changes,
        sha256: input.sha256.clone(),
        uid: ids.uid,
        gid: ids.gid,
        mode: ids.mode,
    };

    if ready(&pinned, &input, ids)? {
        return Ok(result(0));
    }
    let (temporary, mut file) = fs::scratch(&pinned, "download", |name| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(name)
    })
    .map_err(|_| failed("cannot create download staging file"))?;
    let publish = (|| {
        let mut url = input.url.clone();
        let mut remaining = input.max_bytes;
        for hop in 0..=MAX_REDIRECTS {
            file.set_len(0)
                .map_err(|_| failed("cannot reset staging file"))?;
            file.rewind()
                .map_err(|_| failed("cannot rewind staging file"))?;
            let left = deadline.saturating_duration_since(system.now());
            let next = fetch(&url, left, remaining, &mut file)?;
            let bytes = file
                .metadata()
                .map_err(|_| failed("cannot stat staging file"))?
                .len();
            remaining = remaining
                .checked_sub(bytes)
                .ok_or_else(|| failed("download exceeded max_bytes"))?;
            let Some(next) = next else { break };
            if hop == MAX_REDIRECTS
                || remaining == 0
                || !url_host(&next).is_some_and(|host| {
                    input
                        .redirect_hosts
                        .iter()
                        .any(|allowed| host.eq_ignore_ascii_case(allowed))
                })
            {
                return Err(failed("artifact redirect is refused by download policy"));
            }
            url = next;
        }
        if file_digest(&mut file, input.max_bytes)? != input.sha256 {
            return Err(Failure::new(
                "file.download_digest_mismatch",
                "download did not match the pinned digest",
            ));
        }
        fchown(&file, Some(ids.uid), Some(ids.gid))
            .map_err(|_| failed("cannot set owner on staging file"))?;
        file.set_permissions(Permissions::from_mode(ids.mode))
            .map_err(|_| failed("cannot set mode on staging file"))?;
        file.sync_all()
            .map_err(|_| failed("cannot sync staging file"))?;
        let scratch = temporary
            .file_name()
            .ok_or_else(|| failed("staging file has no name"))?;
        let current = ready(&pinned, &input, ids)?;
        if system.now() >= deadline {
            return Err(failed("download exceeded its time budget"));
        }
        let changes = if current {
            0
        } else {
            match &input.expected {
                Expected::Absent(_) => match rustix::fs::renameat_with(
                    &folder,
                    scratch,
                    &folder,
                    leaf,
                    RenameFlags::NOREPLACE,
                ) {
                    Ok(()) => 1,
                    Err(rustix::io::Errno::EXIST) if ready(&pinned, &input, ids)? => 0,
                    Err(rustix::io::Errno::EXIST) => return Err(conflict()),
                    Err(_) => return Err(failed("atomic publish failed")),
                },
                Expected::Revision(_) => {
                    rustix::fs::renameat(&folder, scratch, &folder, leaf)
                        .map_err(|_| failed("atomic replace failed"))?;
                    1
                }
            }
        };
        File::from(
            folder
                .try_clone()
                .map_err(|_| failed("cannot clone directory fd"))?,
        )
        .sync_all()
        .map_err(|_| failed("cannot sync destination directory"))?;
        if !ready(&pinned, &input, ids)? {
            return Err(failed("published artifact failed read-back"));
        }
        Ok(result(changes))
    })();
    match std::fs::remove_file(temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(failed("cannot clean up staging file")),
    }
    publish
}

fn ready(path: &Path, input: &Input, ids: Ids) -> Result<bool, Failure> {
    let mut file = match File::options()
        .read(true)
        .custom_flags(fs::NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return match &input.expected {
                Expected::Absent(_) => Ok(false),
                Expected::Revision(_) => Err(conflict()),
            };
        }
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => return Err(conflict()),
        Err(_) => return Err(failed("cannot inspect destination")),
    };
    let meta = file
        .metadata()
        .map_err(|_| failed("cannot stat destination"))?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.len() > input.max_bytes
        || (meta.uid(), meta.gid(), meta.mode() & 0o7777) != (ids.uid, ids.gid, ids.mode)
    {
        return Err(conflict());
    }
    let digest = file_digest(&mut file, input.max_bytes)?;
    if digest == input.sha256 {
        return Ok(true);
    }
    match &input.expected {
        Expected::Revision(revision) if digest == revision.sha256 => Ok(false),
        _ => Err(conflict()),
    }
}

fn file_digest(file: &mut File, max: u64) -> Result<String, Failure> {
    file.rewind()
        .map_err(|_| failed("cannot rewind file for hashing"))?;
    let mut hasher = Sha256::new();
    if io::copy(&mut file.take(max + 1), &mut hasher)
        .map_err(|_| failed("cannot hash downloaded file"))?
        > max
    {
        return Err(failed("file exceeded max_bytes"));
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn hostname(host: &str) -> bool {
    host.contains('.')
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        && host
            .rsplit('.')
            .next()
            .is_some_and(|label| label.bytes().all(|byte| byte.is_ascii_alphabetic()))
}

fn url_host(url: &str) -> Option<&str> {
    if url.len() > MAX_URL
        || !url.bytes().all(|byte| byte.is_ascii_graphic())
        || url.contains(['"', '\\', '#'])
    {
        return None;
    }
    let (host, _) = url.strip_prefix("https://")?.split_once('/')?;
    hostname(host).then_some(host)
}

/// Ensures the `ring` crypto provider is installed for `rustls`.
#[expect(
    deprecated,
    reason = "workspace uses ring rather than aws-lc-rs as its rustls crypto provider"
)]
fn ensure_tls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Fetches `url` in-process over HTTPS within `left` and at most `max` bytes, writing the body
/// into `dest`. Redirects are never followed automatically: a 3xx answer with a valid HTTPS
/// `Location` returns `Ok(Some(location))` for the caller's policy check, HTTP 200 returns
/// `Ok(None)`, and any other status, non-HTTPS URL, or oversize body returns `Err`.
pub(crate) fn fetch_https(
    url: &str,
    left: Duration,
    max: u64,
    dest: &mut File,
) -> Result<Option<String>, String> {
    if left.is_zero() {
        return Err("download budget exhausted".to_owned());
    }
    if !url.starts_with("https://") {
        return Err("download URL must use https".to_owned());
    }
    ensure_tls_provider();
    let client = Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .timeout(left)
        .build()
        .map_err(|error| format!("http client: {error}"))?;
    fetch_with_client(&client, url, max, dest)
}

fn fetch_with_client(
    client: &Client,
    url: &str,
    max: u64,
    dest: &mut File,
) -> Result<Option<String>, String> {
    if !url.starts_with("https://") {
        return Err("download URL must use https".to_owned());
    }
    let response = client
        .get(url)
        .send()
        .map_err(|error| format!("request failed: {error}"))?;
    let status = response.status();
    if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| "redirect response has no valid Location header".to_owned())?;
        if url_host(location).is_none() {
            return Err("redirect target is not a valid https URL".to_owned());
        }
        return Ok(Some(location.to_owned()));
    }
    if status.as_u16() != 200 {
        return Err(format!("unexpected HTTP status {}", status.as_u16()));
    }
    if response.content_length().is_some_and(|len| len > max) {
        return Err(format!("response exceeds {max} byte limit"));
    }
    let written = io::copy(&mut response.take(max.saturating_add(1)), dest)
        .map_err(|error| format!("reading response body: {error}"))?;
    if written > max {
        return Err(format!("response body exceeded {max} byte limit"));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::net::{SocketAddr, TcpListener};
    use std::process::Command;
    use std::sync::Arc;

    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ServerConfig, ServerConnection, StreamOwned};

    use crate::NodeSystem;

    // Test-only ECDSA P-256 CA (CA:TRUE) and leaf cert (CA:FALSE, SAN: localhost.test, assets.test) valid 100 years.
    const TEST_CA_DER: &[u8] = &[
        0x30, 0x82, 0x01, 0x76, 0x30, 0x82, 0x01, 0x1c, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14,
        0x79, 0x2b, 0x5d, 0x72, 0xc5, 0x34, 0xf9, 0xb7, 0xe8, 0x5d, 0xaf, 0x59, 0xd0, 0x6a, 0x81,
        0x4d, 0x1b, 0x25, 0xb6, 0x1f, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04,
        0x03, 0x02, 0x30, 0x18, 0x31, 0x16, 0x30, 0x14, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x0d,
        0x4f, 0x72, 0x62, 0x69, 0x74, 0x20, 0x54, 0x65, 0x73, 0x74, 0x20, 0x43, 0x41, 0x30, 0x20,
        0x17, 0x0d, 0x32, 0x36, 0x31, 0x32, 0x30, 0x37, 0x31, 0x37, 0x32, 0x33, 0x30, 0x30, 0x5a,
        0x18, 0x0f, 0x32, 0x31, 0x32, 0x36, 0x31, 0x31, 0x31, 0x33, 0x31, 0x37, 0x32, 0x33, 0x30,
        0x30, 0x5a, 0x30, 0x18, 0x31, 0x16, 0x30, 0x14, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x0d,
        0x4f, 0x72, 0x62, 0x69, 0x74, 0x20, 0x54, 0x65, 0x73, 0x74, 0x20, 0x43, 0x41, 0x30, 0x59,
        0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86,
        0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0x0d, 0x78, 0xaa, 0xa7, 0x85,
        0x82, 0x57, 0xd6, 0x57, 0xd3, 0x80, 0x20, 0x6c, 0x3b, 0x8c, 0x7c, 0x9f, 0xdc, 0xac, 0x1d,
        0x6e, 0x7b, 0x69, 0x3c, 0x6e, 0xec, 0x9e, 0x4f, 0x27, 0x8f, 0x4c, 0xda, 0xeb, 0x74, 0x2d,
        0x54, 0x69, 0xdd, 0xd7, 0xc4, 0x17, 0x7e, 0x07, 0xc6, 0xb3, 0xbd, 0x87, 0x99, 0x1c, 0x56,
        0x52, 0x7e, 0xd1, 0xc6, 0x0a, 0xa7, 0xe7, 0xf8, 0xbb, 0x71, 0x0e, 0xff, 0x79, 0xcb, 0xa3,
        0x42, 0x30, 0x40, 0x30, 0x0f, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01, 0xff, 0x04, 0x05,
        0x30, 0x03, 0x01, 0x01, 0xff, 0x30, 0x0e, 0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff,
        0x04, 0x04, 0x03, 0x02, 0x01, 0x06, 0x30, 0x1d, 0x06, 0x03, 0x55, 0x1d, 0x0e, 0x04, 0x16,
        0x04, 0x14, 0xe3, 0x92, 0xa8, 0x71, 0x2a, 0x11, 0xb3, 0xf7, 0xe1, 0x3c, 0xbe, 0xc2, 0x11,
        0xeb, 0xaf, 0xfe, 0x42, 0x9a, 0xfa, 0xd1, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce,
        0x3d, 0x04, 0x03, 0x02, 0x03, 0x48, 0x00, 0x30, 0x45, 0x02, 0x21, 0x00, 0xf1, 0xad, 0x21,
        0x26, 0x05, 0x21, 0x93, 0xb1, 0xf2, 0x7c, 0xc5, 0xc9, 0xa2, 0xeb, 0xaa, 0xbd, 0x75, 0x25,
        0x06, 0xd1, 0x0e, 0xe7, 0xb4, 0x4e, 0x44, 0x24, 0xf3, 0x2e, 0xcd, 0x56, 0x32, 0xa6, 0x02,
        0x20, 0x3c, 0xa6, 0x37, 0xd7, 0x8b, 0xbe, 0x87, 0x96, 0xc8, 0xb2, 0x5d, 0x4a, 0x98, 0x23,
        0x5d, 0xb0, 0x93, 0x20, 0x81, 0xd7, 0x61, 0x7b, 0x35, 0xda, 0x2a, 0x71, 0x4f, 0xb4, 0xa0,
        0xb5, 0xfb, 0x43,
    ];
    const TEST_CERT_DER: &[u8] = &[
        0x30, 0x82, 0x01, 0xd4, 0x30, 0x82, 0x01, 0x7a, 0xa0, 0x03, 0x02, 0x01, 0x02, 0x02, 0x14,
        0x70, 0x58, 0x37, 0x50, 0xc0, 0x50, 0xac, 0x74, 0x28, 0x24, 0x0c, 0x01, 0xa7, 0x0f, 0x04,
        0x47, 0x0f, 0x90, 0x76, 0x31, 0x30, 0x0a, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04,
        0x03, 0x02, 0x30, 0x18, 0x31, 0x16, 0x30, 0x14, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x0d,
        0x4f, 0x72, 0x62, 0x69, 0x74, 0x20, 0x54, 0x65, 0x73, 0x74, 0x20, 0x43, 0x41, 0x30, 0x20,
        0x17, 0x0d, 0x32, 0x36, 0x31, 0x32, 0x30, 0x37, 0x31, 0x37, 0x32, 0x33, 0x30, 0x30, 0x5a,
        0x18, 0x0f, 0x32, 0x31, 0x32, 0x36, 0x31, 0x31, 0x31, 0x33, 0x31, 0x37, 0x32, 0x33, 0x30,
        0x30, 0x5a, 0x30, 0x19, 0x31, 0x17, 0x30, 0x15, 0x06, 0x03, 0x55, 0x04, 0x03, 0x0c, 0x0e,
        0x6c, 0x6f, 0x63, 0x61, 0x6c, 0x68, 0x6f, 0x73, 0x74, 0x2e, 0x74, 0x65, 0x73, 0x74, 0x30,
        0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a,
        0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00, 0x04, 0xf6, 0xb8, 0x9e, 0x90,
        0xa4, 0xcb, 0xdd, 0x65, 0xde, 0x6c, 0x74, 0xe5, 0x08, 0x5f, 0x3d, 0x98, 0x32, 0x13, 0x4d,
        0x43, 0x1e, 0x51, 0xf8, 0x81, 0x6e, 0x00, 0x5b, 0xca, 0x55, 0x27, 0x84, 0x2b, 0x82, 0x94,
        0xee, 0x69, 0x43, 0x72, 0xe0, 0x86, 0xf1, 0x8c, 0x3f, 0x4b, 0x3f, 0x07, 0x07, 0x44, 0xb8,
        0xda, 0x0c, 0x0e, 0x1e, 0xef, 0x03, 0xb8, 0x3e, 0xbe, 0x0b, 0x80, 0x45, 0x09, 0x54, 0xdd,
        0xa3, 0x81, 0x9e, 0x30, 0x81, 0x9b, 0x30, 0x0c, 0x06, 0x03, 0x55, 0x1d, 0x13, 0x01, 0x01,
        0xff, 0x04, 0x02, 0x30, 0x00, 0x30, 0x0e, 0x06, 0x03, 0x55, 0x1d, 0x0f, 0x01, 0x01, 0xff,
        0x04, 0x04, 0x03, 0x02, 0x07, 0x80, 0x30, 0x13, 0x06, 0x03, 0x55, 0x1d, 0x25, 0x04, 0x0c,
        0x30, 0x0a, 0x06, 0x08, 0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x01, 0x30, 0x26, 0x06,
        0x03, 0x55, 0x1d, 0x11, 0x04, 0x1f, 0x30, 0x1d, 0x82, 0x0e, 0x6c, 0x6f, 0x63, 0x61, 0x6c,
        0x68, 0x6f, 0x73, 0x74, 0x2e, 0x74, 0x65, 0x73, 0x74, 0x82, 0x0b, 0x61, 0x73, 0x73, 0x65,
        0x74, 0x73, 0x2e, 0x74, 0x65, 0x73, 0x74, 0x30, 0x1d, 0x06, 0x03, 0x55, 0x1d, 0x0e, 0x04,
        0x16, 0x04, 0x14, 0xfe, 0xe5, 0x22, 0x86, 0x02, 0xd2, 0x04, 0x30, 0xa7, 0x93, 0x55, 0xe1,
        0x4c, 0xb7, 0xfc, 0x3f, 0x33, 0xee, 0x87, 0x85, 0x30, 0x1f, 0x06, 0x03, 0x55, 0x1d, 0x23,
        0x04, 0x18, 0x30, 0x16, 0x80, 0x14, 0xe3, 0x92, 0xa8, 0x71, 0x2a, 0x11, 0xb3, 0xf7, 0xe1,
        0x3c, 0xbe, 0xc2, 0x11, 0xeb, 0xaf, 0xfe, 0x42, 0x9a, 0xfa, 0xd1, 0x30, 0x0a, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02, 0x03, 0x48, 0x00, 0x30, 0x45, 0x02, 0x20,
        0x0d, 0xc7, 0xf1, 0x39, 0x85, 0x5a, 0xfa, 0xcf, 0xc8, 0x3c, 0x6f, 0xa1, 0xe5, 0xa9, 0xf9,
        0x4a, 0xa3, 0x36, 0xe0, 0xe2, 0xb2, 0x34, 0xec, 0x84, 0x22, 0xb3, 0xe6, 0xd8, 0xc8, 0xb1,
        0x99, 0xc9, 0x02, 0x21, 0x00, 0x89, 0xb7, 0x5f, 0x28, 0xf3, 0x0c, 0x8e, 0xf6, 0xbf, 0x84,
        0x20, 0x3d, 0xd2, 0x46, 0x88, 0x10, 0x7e, 0x8d, 0xa8, 0x90, 0x5d, 0x16, 0x2b, 0xa7, 0x26,
        0x9b, 0xd2, 0x94, 0xff, 0x79, 0xc5, 0x65,
    ];
    const TEST_KEY_DER: &[u8] = &[
        0x30, 0x81, 0x87, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d,
        0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x6d, 0x30,
        0x6b, 0x02, 0x01, 0x01, 0x04, 0x20, 0x4b, 0x68, 0xf7, 0x86, 0xbc, 0x02, 0xbf, 0x1c, 0x4a,
        0x2c, 0x75, 0x04, 0x57, 0xfb, 0xec, 0x4a, 0x10, 0xfb, 0x48, 0xde, 0xa8, 0xcd, 0xd7, 0x47,
        0xd2, 0xc1, 0x69, 0x61, 0x89, 0x35, 0x38, 0x84, 0xa1, 0x44, 0x03, 0x42, 0x00, 0x04, 0xf6,
        0xb8, 0x9e, 0x90, 0xa4, 0xcb, 0xdd, 0x65, 0xde, 0x6c, 0x74, 0xe5, 0x08, 0x5f, 0x3d, 0x98,
        0x32, 0x13, 0x4d, 0x43, 0x1e, 0x51, 0xf8, 0x81, 0x6e, 0x00, 0x5b, 0xca, 0x55, 0x27, 0x84,
        0x2b, 0x82, 0x94, 0xee, 0x69, 0x43, 0x72, 0xe0, 0x86, 0xf1, 0x8c, 0x3f, 0x4b, 0x3f, 0x07,
        0x07, 0x44, 0xb8, 0xda, 0x0c, 0x0e, 0x1e, 0xef, 0x03, 0xb8, 0x3e, 0xbe, 0x0b, 0x80, 0x45,
        0x09, 0x54, 0xdd,
    ];

    fn current_owner() -> (String, String) {
        let user = Command::new("/usr/bin/id").arg("-un").output().expect("id");
        let group = Command::new("/usr/bin/id").arg("-gn").output().expect("id");
        (
            String::from_utf8(user.stdout)
                .expect("utf8")
                .trim()
                .to_owned(),
            String::from_utf8(group.stdout)
                .expect("utf8")
                .trim()
                .to_owned(),
        )
    }

    /// Starts a one-shot HTTPS server on loopback answering `responses` in order.
    fn https_server(responses: Vec<Vec<u8>>) -> SocketAddr {
        ensure_tls_provider();
        let config = Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(TEST_CERT_DER.to_vec())],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(TEST_KEY_DER.to_vec())),
                )
                .expect("valid test TLS config"),
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        std::thread::spawn(move || {
            for reply in responses {
                let Ok((tcp, _)) = listener.accept() else {
                    return;
                };
                let conn = ServerConnection::new(Arc::clone(&config)).expect("server conn");
                let mut tls = StreamOwned::new(conn, tcp);
                let mut req = Vec::new();
                let mut buf = [0_u8; 2048];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = tls.write_all(&reply);
                let _ = tls.flush();
                tls.conn.send_close_notify();
                let _ = tls.flush();
                let _ = tls.sock.shutdown(std::net::Shutdown::Write);
            }
        });
        addr
    }

    fn loopback_client(addr: SocketAddr) -> Client {
        ensure_tls_provider();
        let ca = reqwest::Certificate::from_der(TEST_CA_DER).expect("valid test CA");
        Client::builder()
            .https_only(true)
            .redirect(Policy::none())
            .no_proxy()
            .tls_certs_only([ca])
            .resolve("localhost.test", addr)
            .resolve("assets.test", addr)
            .timeout(Duration::from_secs(5))
            .build()
            .expect("test reqwest client")
    }

    fn base_input(target: &Path, url: &str, body: &[u8], max_bytes: u64) -> serde_json::Value {
        let (user, group) = current_owner();
        serde_json::json!({
            "path": target,
            "url": url,
            "sha256": format!("{:x}", Sha256::digest(body)),
            "max_bytes": max_bytes,
            "budget_ms": 5000,
            "expected": "absent",
            "owner": {
                "user": user,
                "group": group,
                "mode": "0644"
            }
        })
    }

    #[test]
    fn refuses_non_https_urls_and_oversized_limits() {
        let scratch = tempfile::tempdir().expect("scratch");
        std::fs::set_permissions(scratch.path(), Permissions::from_mode(0o700)).expect("chmod");
        let system = NodeSystem::new();
        let target = scratch.path().join("asset");
        for bad_url in [
            "http://localhost.test/file",
            "ftp://localhost.test/file",
            "file:///etc/passwd",
            "https://user:pass@localhost.test/file",
            "https://127.0.0.1/file",
        ] {
            let input = base_input(&target, bad_url, b"hello", 64);
            let err = ensure(&system, &input, |_, _, _, _| {
                panic!("non-HTTPS URL {bad_url} must be refused before transfer")
            })
            .expect_err("non-HTTPS must fail");
            assert_eq!(err.code, "host.input_invalid", "{bad_url}");
        }

        // Limits above the 256 MiB cap are refused before transfer.
        let mut over = base_input(&target, "https://localhost.test/file", b"hello", MAX_BYTES);
        over["max_bytes"] = serde_json::json!(MAX_BYTES + 1);
        let err = ensure(&system, &over, |_, _, _, _| {
            panic!("limit above 256 MiB must fail before transfer")
        })
        .expect_err("over cap must fail");
        assert_eq!(err.code, "host.input_invalid");
    }

    #[test]
    fn real_https_refuses_redirects_oversize_and_wrong_digest_and_publishes_valid() {
        let scratch = tempfile::tempdir().expect("scratch");
        std::fs::set_permissions(scratch.path(), Permissions::from_mode(0o700)).expect("chmod");
        let system = NodeSystem::new();
        let target = scratch.path().join("asset");

        // 1. Redirect refused by default (even same-host or HTTPS target) when redirect_hosts is empty.
        let addr = https_server(vec![
            b"HTTP/1.1 302 Found\r\nLocation: https://assets.test/real\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            b"HTTP/1.1 302 Found\r\nLocation: https://localhost.test/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
        ]);
        let client = loopback_client(addr);
        for _ in 0..2 {
            let input = base_input(&target, "https://localhost.test/file", b"hello", 64);
            let err = ensure(&system, &input, |url, _, max, file| {
                fetch_with_client(&client, url, max, file).map_err(failed)
            })
            .expect_err("redirect must be refused");
            assert_eq!(err.code, "file.download_failed", "{err}");
            assert!(err.detail.contains("redirect"), "{err}");
            assert_eq!(scratch.path().read_dir().expect("read_dir").count(), 0);
        }

        // 2. Oversize body refused both with Content-Length and without Content-Length.
        let addr = https_server(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789"
                .to_vec(),
            b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n0123456789".to_vec(),
        ]);
        let client = loopback_client(addr);
        for _ in 0..2 {
            let input = base_input(&target, "https://localhost.test/big", b"0123456789", 8);
            let err = ensure(&system, &input, |url, _, max, file| {
                fetch_with_client(&client, url, max, file).map_err(failed)
            })
            .expect_err("oversize body must be refused");
            assert_eq!(err.code, "file.download_failed", "{err}");
            assert!(err.detail.contains("byte limit"), "{err}");
            assert_eq!(scratch.path().read_dir().expect("read_dir").count(), 0);
        }

        // 3. Wrong digest refused and leaves destination absent.
        let addr = https_server(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\ntampered".to_vec(),
        ]);
        let client = loopback_client(addr);
        let input = base_input(&target, "https://localhost.test/file", b"expected", 64);
        let err = ensure(&system, &input, |url, _, max, file| {
            fetch_with_client(&client, url, max, file).map_err(failed)
        })
        .expect_err("wrong digest must be refused");
        assert_eq!(err.code, "file.download_digest_mismatch", "{err}");
        assert_eq!(scratch.path().read_dir().expect("read_dir").count(), 0);

        // 4. Valid HTTPS response (including allowlisted HTTPS redirect) succeeds and replays unchanged.
        let addr = https_server(vec![
            b"HTTP/1.1 302 Found\r\nLocation: https://assets.test/release\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nrelease".to_vec(),
        ]);
        let client = loopback_client(addr);
        let mut input = base_input(&target, "https://localhost.test/file", b"release", 64);
        input["redirect_hosts"] = serde_json::json!(["assets.test"]);
        let done = ensure(&system, &input, |url, _, max, file| {
            fetch_with_client(&client, url, max, file).map_err(failed)
        })
        .expect("allowlisted redirect succeeds");
        assert_eq!(done.changes, 1);
        assert_eq!(std::fs::read(&target).expect("read target"), b"release");
        // Repeat does not hit the network.
        let repeat = ensure(&system, &input, |_, _, _, _| panic!("already present"))
            .expect("repeat succeeds");
        assert_eq!(repeat.changes, 0);
    }

    #[test]
    fn download_checks_redirects_and_digest_before_publishing_and_replays_locally() {
        let scratch = tempfile::tempdir().expect("scratch");
        std::fs::set_permissions(scratch.path(), Permissions::from_mode(0o700)).expect("chmod");
        let system = NodeSystem::new();
        let target = scratch.path().join("asset");
        let ids = scratch.path().metadata().expect("meta");
        let (user, group) = current_owner();
        let mut input = serde_json::json!({
            "path": target,
            "url": "https://release.example.org/file",
            "redirect_hosts": ["assets.example.org"],
            "sha256": format!("{:x}", Sha256::digest(b"release")),
            "max_bytes": 64,
            "budget_ms": 1000,
            "expected": "absent",
            "owner": {
                "user": user,
                "group": group,
                "mode": "0755"
            }
        });
        let result = ensure(&system, &input, |url, _, _, _| {
            assert_eq!(url, "https://release.example.org/file");
            Ok(Some("https://unlisted.example.org/file".to_owned()))
        });
        assert!(result.is_err());
        assert_eq!(scratch.path().read_dir().expect("read_dir").count(), 0);

        let result = ensure(&system, &input, |_, _, _, output| {
            output.write_all(b"wrong").expect("write");
            Ok(None)
        });
        assert_eq!(
            result.expect_err("digest mismatch").code,
            "file.download_digest_mismatch"
        );
        assert_eq!(scratch.path().read_dir().expect("read_dir").count(), 0);

        let result = ensure(&system, &input, |url, _, _, output| {
            if url == "https://release.example.org/file" {
                output.write_all(b"redirect body").expect("write");
                return Ok(Some(
                    "https://assets.example.org/file?signature=example".to_owned(),
                ));
            }
            assert_eq!(url, "https://assets.example.org/file?signature=example");
            output.write_all(b"release").expect("write");
            Ok(None)
        })
        .expect("download succeeds");
        assert_eq!(
            (result.changes, result.uid, result.gid, result.mode),
            (1, ids.uid(), ids.gid(), 0o755)
        );
        assert_eq!(std::fs::read(&target).expect("read"), b"release");
        assert_eq!(scratch.path().read_dir().expect("read_dir").count(), 1);
        assert_eq!(
            ensure(&system, &input, |_, _, _, _| panic!("already installed"))
                .expect("repeat")
                .changes,
            0
        );

        let previous = input["sha256"].clone();
        input["sha256"] = serde_json::json!(format!("{:x}", Sha256::digest(b"next release")));
        input["expected"] = serde_json::json!({"sha256": previous});
        assert_eq!(
            ensure(&system, &input, |_, _, _, output| {
                output.write_all(b"next release").expect("write");
                Ok(None)
            })
            .expect("replace")
            .changes,
            1
        );
        assert_eq!(std::fs::read(&target).expect("read"), b"next release");
        assert_eq!(
            ensure(&system, &input, |_, _, _, _| panic!("already installed"))
                .expect("repeat")
                .changes,
            0
        );
        input["sha256"] = serde_json::json!(format!("{:x}", Sha256::digest(b"another release")));
        assert_eq!(
            ensure(&system, &input, |_, _, _, _| panic!("wrong old digest"))
                .expect_err("conflict")
                .code,
            "owned_revision_conflict"
        );

        input["expected"] =
            serde_json::json!({"sha256": format!("{:x}", Sha256::digest(b"next release"))});
        let result = ensure(&system, &input, |_, _, _, output| {
            output.write_all(b"another release").expect("write");
            std::fs::write(&target, b"concurrent revision").expect("concurrent write");
            Ok(None)
        });
        assert_eq!(
            result.expect_err("concurrent conflict").code,
            "owned_revision_conflict"
        );
        assert_eq!(
            std::fs::read(&target).expect("read"),
            b"concurrent revision"
        );
        assert_eq!(scratch.path().read_dir().expect("read_dir").count(), 1);

        input["owner"]["mode"] = serde_json::json!("0600");
        let result = ensure(&system, &input, |_, _, _, _| {
            panic!("conflict before transfer")
        });
        assert_eq!(
            result.expect_err("mode conflict").code,
            "owned_revision_conflict"
        );
    }
}
