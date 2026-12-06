//! Installs one immutable, digest-pinned HTTPS artifact at an absent or digest-pinned destination.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::{fchown, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use rustix::fs::{Mode, OFlags, RenameFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{absolute, fs, invalid, parse, Failure, Ids, Owner, System, DIGEST};

const FAILED: &str = "file.download_failed";
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_URL: usize = 4096;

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
#[derive(Debug, Serialize)]
pub struct Download {
    changes: u32,
    sha256: String,
    uid: u32,
    gid: u32,
    mode: u32,
}

fn failed() -> Failure {
    Failure::new(FAILED, "artifact transfer or read-back failed")
}

fn conflict() -> Failure {
    Failure::new(
        "owned_revision_conflict",
        "artifact destination already holds a different entry",
    )
}

/// Downloads one HTTPS file within a byte and time budget, publishing it atomically if its destination matches the expected revision.
///
/// # Errors
///
/// Invalid input, a disallowed redirect, a failed or oversized download, digest mismatch, or a destination conflict.
pub fn download_ensure(
    system: &impl System,
    value: &serde_json::Value,
) -> Result<Download, Failure> {
    ensure(system, value, fetch)
}

#[expect(clippy::too_many_lines, reason = "Keep the digest guard and publication sequence in one place")]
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
        || !(1..=90_000).contains(&input.budget_ms)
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
    .map_err(|_| failed())?;
    let metadata = rustix::fs::fstat(&folder).map_err(|_| failed())?;
    if metadata.st_uid != executor_uid || metadata.st_mode & 0o022 != 0 {
        return Err(Failure::new(
            FAILED,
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
    .map_err(|_| failed())?;
    let publish = (|| {
        let mut url = input.url.clone();
        let initial_host = url_host(&input.url).ok_or_else(failed)?;
        let mut remaining = input.max_bytes;
        for hop in 0..=3 {
            file.set_len(0).map_err(|_| failed())?;
            file.rewind().map_err(|_| failed())?;
            let left = deadline.saturating_duration_since(system.now());
            let next = fetch(&url, left, remaining, &mut file)?;
            let bytes = file.metadata().map_err(|_| failed())?.len();
            remaining = remaining.checked_sub(bytes).ok_or_else(failed)?;
            let Some(next) = next else { break };
            if hop == 3
                || remaining == 0
                || !url_host(&next).is_some_and(|host| {
                    host.eq_ignore_ascii_case(initial_host)
                        || input
                            .redirect_hosts
                            .iter()
                            .any(|allowed| host.eq_ignore_ascii_case(allowed))
                })
            {
                return Err(Failure::new(
                    FAILED,
                    "artifact redirect is outside the signed policy",
                ));
            }
            url = next;
        }
        if file_digest(&mut file, input.max_bytes)? != input.sha256 {
            return Err(Failure::new(
                "file.download_digest_mismatch",
                "download did not match the signed digest",
            ));
        }
        fchown(&file, Some(ids.uid), Some(ids.gid)).map_err(|_| failed())?;
        file.set_permissions(Permissions::from_mode(ids.mode))
            .map_err(|_| failed())?;
        file.sync_all().map_err(|_| failed())?;
        let scratch = temporary.file_name().ok_or_else(failed)?;
        let current = ready(&pinned, &input, ids)?;
        if system.now() >= deadline {
            return Err(failed());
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
                    Err(_) => return Err(failed()),
                },
                Expected::Revision(_) => {
                    rustix::fs::renameat(&folder, scratch, &folder, leaf).map_err(|_| failed())?;
                    1
                }
            }
        };
        File::from(folder.try_clone().map_err(|_| failed())?)
            .sync_all()
            .map_err(|_| failed())?;
        if !ready(&pinned, &input, ids)? {
            return Err(failed());
        }
        Ok(result(changes))
    })();
    match std::fs::remove_file(temporary) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(failed()),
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
        Err(_) => return Err(failed()),
    };
    let meta = file.metadata().map_err(|_| failed())?;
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
    file.rewind().map_err(|_| failed())?;
    let mut hasher = Sha256::new();
    if io::copy(&mut file.take(max + 1), &mut hasher).map_err(|_| failed())? > max {
        return Err(failed());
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

/// The proxy settings curl keeps from the executor's environment; everything else stays cleared. A Node whose service unit sets
/// a proxy (the nested fleet's `50-inner-fleet-proxy.conf`) reaches artifacts only through it.
const PROXY_VARIABLES: [&str; 6] = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "NO_PROXY", "no_proxy"];

/// The longest proxy setting passed on; a longer one is dropped rather than truncated.
const MAX_PROXY_SETTING: usize = 4096;

/// The proxy variables `lookup` holds, non-empty and within [`MAX_PROXY_SETTING`], in [`PROXY_VARIABLES`] order.
fn proxy_env(lookup: impl Fn(&str) -> Option<String>) -> Vec<(&'static str, String)> {
    PROXY_VARIABLES
        .iter()
        .filter_map(|name| {
            lookup(name)
                .filter(|value| !value.is_empty() && value.len() <= MAX_PROXY_SETTING)
                .map(|value| (*name, value))
        })
        .collect()
}

/// No redirect is followed by curl. The next URL, if any, is checked by the caller before a new invocation.
fn fetch(url: &str, left: Duration, max: u64, dest: &mut File) -> Result<Option<String>, Failure> {
    let millis = left.as_millis();
    if millis == 0 {
        return Err(failed());
    }
    let seconds = format!("{}.{:03}", millis / 1000, millis % 1000);
    let mut child = Command::new("/usr/bin/timeout")
        .env_clear()
        .envs(proxy_env(|name| std::env::var(name).ok()))
        .args([
            "--signal=KILL",
            &seconds,
            "/usr/bin/curl",
            "-q",
            "--silent",
            "--globoff",
            "--proto",
            "=https",
            "--max-time",
            &seconds,
            "--max-filesize",
            &max.to_string(),
            "--write-out",
            "%{stderr}%{http_code}\n%{redirect_url}",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| failed())?;
    let stderr = child.stderr.take().expect("piped curl stderr");
    let report = std::thread::spawn(move || {
        let mut report = Vec::new();
        stderr.take(u64::try_from(MAX_URL).map_err(io::Error::other)? + 5).read_to_end(&mut report)?;
        Ok::<_, io::Error>(report)
    });
    let transferred = (|| {
        let mut request = child.stdin.take().ok_or_else(failed)?;
        writeln!(request, "url = \"{url}\"").map_err(|_| failed())?;
        drop(request);
        let stdout = child.stdout.take().ok_or_else(failed)?;
        let length = io::copy(&mut stdout.take(max + 1), dest).map_err(|_| failed())?;
        (length <= max).then_some(()).ok_or_else(failed)
    })();
    let response = child.wait().map_err(|_| failed());
    let report = report.join().map_err(|_| failed())?.map_err(|_| failed())?;
    transferred?;
    if !response?.success() || report.len() > MAX_URL + 4 {
        return Err(failed());
    }
    let report = std::str::from_utf8(&report).map_err(|_| failed())?;
    match report.split_once('\n') {
        Some(("200", "")) => Ok(None),
        Some(("301" | "302" | "303" | "307" | "308", redirect)) if url_host(redirect).is_some() => {
            Ok(Some(redirect.to_owned()))
        }
        _ => Err(failed()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curl_keeps_only_the_proxy_settings_of_the_service() {
        let service = |name: &str| match name {
            "HTTPS_PROXY" | "https_proxy" => Some("http://10.232.2.1:3128".to_owned()),
            "NO_PROXY" => Some("localhost,.orbit,10.45.0.0/24".to_owned()),
            "http_proxy" => Some(String::new()),
            "HTTP_PROXY" => Some("x".repeat(MAX_PROXY_SETTING + 1)),
            "PATH" | "HOME" | "ORBIT_SECRET" => Some("kept out".to_owned()),
            _ => None,
        };
        assert_eq!(
            proxy_env(service),
            vec![
                ("HTTPS_PROXY", "http://10.232.2.1:3128".to_owned()),
                ("https_proxy", "http://10.232.2.1:3128".to_owned()),
                ("NO_PROXY", "localhost,.orbit,10.45.0.0/24".to_owned()),
            ]
        );
        assert_eq!(proxy_env(|_| None), Vec::new());
    }
    use crate::NodeSystem;

    #[test]
    fn download_checks_redirects_and_digest_before_publishing_and_replays_locally() {
        let scratch = tempfile::tempdir().unwrap();
        std::fs::set_permissions(scratch.path(), Permissions::from_mode(0o700)).unwrap();
        let system = NodeSystem::new(scratch.path());
        let target = scratch.path().join("asset");
        let ids = scratch.path().metadata().unwrap();
        let user = Command::new("/usr/bin/id").arg("-un").output().unwrap();
        let group = Command::new("/usr/bin/id").arg("-gn").output().unwrap();
        let mut input = serde_json::json!({
            "path": target,
            "url": "https://release.example.org/file",
            "redirect_hosts": ["assets.example.org"],
            "sha256": format!("{:x}", Sha256::digest(b"release")),
            "max_bytes": 64,
            "budget_ms": 1000,
            "expected": "absent",
            "owner": {
                "user": String::from_utf8(user.stdout).unwrap().trim(),
                "group": String::from_utf8(group.stdout).unwrap().trim(),
                "mode": "0755"
            }
        });
        let result = ensure(&system, &input, |url, _, _, _| {
            assert_eq!(url, "https://release.example.org/file");
            Ok(Some("https://unlisted.example.org/file".to_owned()))
        });
        assert!(result.is_err());
        assert_eq!(scratch.path().read_dir().unwrap().count(), 0);

        let result = ensure(&system, &input, |_, _, _, output| {
            output.write_all(b"wrong").unwrap();
            Ok(None)
        });
        assert_eq!(result.err().unwrap().code, "file.download_digest_mismatch");
        assert_eq!(scratch.path().read_dir().unwrap().count(), 0);

        let result = ensure(&system, &input, |url, _, _, output| {
            if url == "https://release.example.org/file" {
                output.write_all(b"redirect body").unwrap();
                return Ok(Some(
                    "https://assets.example.org/file?signature=example".to_owned(),
                ));
            }
            assert_eq!(url, "https://assets.example.org/file?signature=example");
            output.write_all(b"release").unwrap();
            Ok(None)
        })
        .unwrap();
        assert_eq!(
            (result.changes, result.uid, result.gid, result.mode),
            (1, ids.uid(), ids.gid(), 0o755)
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"release");
        assert_eq!(scratch.path().read_dir().unwrap().count(), 1);
        assert_eq!(
            ensure(&system, &input, |_, _, _, _| panic!("already installed"))
                .unwrap()
                .changes,
            0
        );

        let previous = input["sha256"].clone();
        input["sha256"] = serde_json::json!(format!("{:x}", Sha256::digest(b"next release")));
        input["expected"] = serde_json::json!({"sha256": previous});
        assert_eq!(
            ensure(&system, &input, |_, _, _, output| {
                output.write_all(b"next release").unwrap();
                Ok(None)
            })
            .unwrap()
            .changes,
            1
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"next release");
        assert_eq!(
            ensure(&system, &input, |_, _, _, _| panic!("already installed"))
                .unwrap()
                .changes,
            0
        );
        input["sha256"] = serde_json::json!(format!("{:x}", Sha256::digest(b"another release")));
        assert_eq!(
            ensure(&system, &input, |_, _, _, _| panic!("wrong old digest"))
                .err()
                .unwrap()
                .code,
            "owned_revision_conflict"
        );

        input["expected"] =
            serde_json::json!({"sha256": format!("{:x}", Sha256::digest(b"next release"))});
        let result = ensure(&system, &input, |_, _, _, output| {
            output.write_all(b"another release").unwrap();
            std::fs::write(&target, b"concurrent revision").unwrap();
            Ok(None)
        });
        assert_eq!(result.err().unwrap().code, "owned_revision_conflict");
        assert_eq!(std::fs::read(&target).unwrap(), b"concurrent revision");
        assert_eq!(scratch.path().read_dir().unwrap().count(), 1);

        input["owner"]["mode"] = serde_json::json!("0600");
        let result = ensure(&system, &input, |_, _, _, _| {
            panic!("conflict before transfer")
        });
        assert_eq!(result.err().unwrap().code, "owned_revision_conflict");
    }
}
