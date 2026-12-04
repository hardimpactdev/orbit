//! Bounded platform, symlink and DNS observations.

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;

use rustix::fs::{openat2, Mode, OFlags, ResolveFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::conditional::{object, regular, same_revision, Entry};
use crate::{bounded, invalid, Failure, System, DIGEST};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlatformInput {
    os_release: String,
}

#[derive(Debug, Serialize)]
pub struct Platform {
    id: String,
    version_id: String,
    architecture: String,
}

/// Reads OS release fields as data and gets the kernel architecture.
///
/// # Errors
///
/// Invalid path, missing or malformed release fields, or failed I/O.
pub fn platform_read(system: &impl System, input: &serde_json::Value) -> Result<Platform, Failure> {
    let PlatformInput { os_release } = object(input)?;
    if !bounded(&os_release) {
        return Err(invalid("OS release path"));
    }
    let failed = || Failure::new("platform.read_failed", "platform evidence unavailable");
    let entry = Entry::open(system, &os_release).map_err(|_| failed())?;
    let text = String::from_utf8(
        read(&entry, 16 * 1024, |stream| {
            let mut bytes = Vec::new();
            stream.read_to_end(&mut bytes)?;
            Ok(bytes)
        })
        .map_err(|_| failed())?,
    )
    .map_err(|_| failed())?;
    let field = |key| {
        let mut values = text.lines().filter_map(|line| line.strip_prefix(key));
        let raw = values.next().ok_or_else(failed)?;
        let value = raw
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(raw);
        if values.next().is_some() || !token(value) {
            return Err(failed());
        }
        Ok(value.to_owned())
    };
    let uname = rustix::system::uname();
    let architecture = uname
        .machine()
        .to_str()
        .ok()
        .filter(|value| token(value))
        .ok_or_else(failed)?
        .to_owned();
    Ok(Platform {
        id: field("ID=")?,
        version_id: field("VERSION_ID=")?,
        architecture,
    })
}

fn token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkInput {
    path: String,
    target_path: String,
    sha256: String,
}

#[derive(Debug, Serialize)]
pub struct LinkEvidence {
    target: String,
    sha256: String,
}

/// Reads one symlink and verifies the digest of its one-hop, explicitly admitted regular target.
///
/// # Errors
///
/// Invalid path or digest, changed link, unsuitable target or digest mismatch.
pub fn symlink_digest_read(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<LinkEvidence, Failure> {
    let LinkInput {
        path,
        target_path,
        sha256: expected,
    } = object(input)?;
    if !bounded(&path) || !bounded(&target_path) || !DIGEST.is_match(&expected) {
        return Err(invalid("link, target or digest"));
    }
    let failed = || Failure::new("symlink.digest_failed", "link target did not verify");
    let link = Entry::open(system, &path).map_err(|_| failed())?;
    let target = fs::read_link(&link.path).map_err(|_| failed())?;
    let target_text = target.to_str().ok_or_else(failed)?;
    if target_text.contains(['\n', '\r']) {
        return Err(failed());
    }
    let file = Entry::open(system, &target_path).map_err(|_| failed())?;
    let root = File::open(system.root()).map_err(|_| failed())?;
    let (binary, before) = regular(&file.path)
        .map_err(|_| failed())?
        .ok_or_else(failed)?;
    let resolves = || {
        openat2(
            &root,
            path.trim_start_matches('/'),
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::IN_ROOT | ResolveFlags::NO_MAGICLINKS,
        )
        .ok()
        .and_then(|fd| File::from(fd).metadata().ok())
        .is_some_and(|resolved| same_revision(&before, &resolved))
    };
    if !resolves() {
        return Err(failed());
    }
    let sha256 = read_open(binary, &before, &file.path, 128 * 1024 * 1024, |stream| {
        let mut hash = Sha256::new();
        io::copy(stream, &mut hash)?;
        Ok(format!("{:x}", hash.finalize()))
    })
    .map_err(|_| failed())?;
    if sha256 != expected
        || !resolves()
        || fs::read_link(&link.path).map_err(|_| failed())? != target
    {
        return Err(failed());
    }
    Ok(LinkEvidence {
        target: target_text.to_owned(),
        sha256,
    })
}

fn read<T>(
    entry: &Entry,
    limit: u64,
    read: impl FnOnce(&mut dyn io::Read) -> io::Result<T>,
) -> io::Result<T> {
    let (file, before) = regular(&entry.path)?.ok_or(io::ErrorKind::NotFound)?;
    read_open(file, &before, &entry.path, limit, read)
}

fn read_open<T>(
    file: File,
    before: &fs::Metadata,
    path: &Path,
    limit: u64,
    read: impl FnOnce(&mut dyn io::Read) -> io::Result<T>,
) -> io::Result<T> {
    if before.len() > limit {
        return Err(io::Error::other("file too large"));
    }
    let mut stream = file.take(limit + 1);
    let result = read(&mut stream)?;
    if stream.limit() == 0
        || !fs::symlink_metadata(path).is_ok_and(|after| same_revision(before, &after))
    {
        return Err(io::Error::other("file changed while reading"));
    }
    Ok(result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DnsInput {
    server: IpAddr,
    name: String,
    address: IpAddr,
}

#[derive(Debug, Serialize)]
pub struct DnsMatch {
    rcode: DnsRcode,
    authoritative: bool,
    matches: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "UPPERCASE")]
enum DnsRcode {
    NoError,
    NxDomain,
}

/// Checks an exact single-address A or AAAA answer from an explicit private resolver.
///
/// # Errors
///
/// Invalid server or name, timeout, or failed resolver execution.
pub fn private_dns_query(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<DnsMatch, Failure> {
    let DnsInput {
        server,
        name,
        address,
    } = object(input)?;
    let private = match server {
        IpAddr::V4(ip) => {
            ip.is_private()
                || ip.is_loopback()
                || ip.octets()[0] == 100 && ip.octets()[1] & 0xc0 == 64
        }
        IpAddr::V6(ip) => ip.is_unique_local() || ip.is_loopback(),
    };
    let base = name.strip_suffix('.').unwrap_or(&name);
    if !private
        || base.len() > 253
        || !base.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    {
        return Err(invalid("private DNS server or name"));
    }
    let name = format!("{base}.");
    let rr = if address.is_ipv4() { "A" } else { "AAAA" };
    let argv = [
        "/usr/bin/dig".to_owned(),
        "-r".to_owned(),
        format!("@{server}"),
        name.clone(),
        rr.to_owned(),
        "+nosearch".to_owned(),
        "+time=1".to_owned(),
        "+tries=1".to_owned(),
        "+noall".to_owned(),
        "+answer".to_owned(),
        "+comments".to_owned(),
        "+nottlid".to_owned(),
    ];
    let failed = || Failure::new("dns.query_failed", "private DNS query failed");
    let answer = system
        .run_clean(Duration::from_secs(3), &argv)
        .map_err(|_| failed())?;
    let status = answer
        .lines()
        .find_map(|line| line.strip_prefix(";; ->>HEADER<<- "))
        .and_then(|line| line.split_once(", status: "))
        .and_then(|(_, rest)| rest.split_once(','))
        .map(|(status, _)| status);
    let rcode = match status {
        Some("NOERROR") => DnsRcode::NoError,
        Some("NXDOMAIN") => DnsRcode::NxDomain,
        _ => return Err(failed()),
    };
    let flags = answer
        .lines()
        .find_map(|line| line.strip_prefix(";; flags: "))
        .and_then(|line| line.split_once(';'))
        .map(|(flags, _)| flags)
        .ok_or_else(failed)?;
    if !flags.split_ascii_whitespace().any(|flag| flag == "qr")
        || flags.split_ascii_whitespace().any(|flag| flag == "tc")
    {
        return Err(failed());
    }
    let authoritative = flags.split_ascii_whitespace().any(|flag| flag == "aa");
    let mut lines = answer
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with(';'));
    if matches!(rcode, DnsRcode::NxDomain) && lines.next().is_some() {
        return Err(failed());
    }
    let matches = lines.next().is_some_and(|line| {
        let mut fields = line.split_ascii_whitespace();
        fields
            .next()
            .is_some_and(|field| field.eq_ignore_ascii_case(&name))
            && fields.next() == Some("IN")
            && fields.next() == Some(rr)
            && fields.next().and_then(|value| value.parse::<IpAddr>().ok()) == Some(address)
            && fields.next().is_none()
    }) && lines.next().is_none();
    Ok(DnsMatch {
        rcode,
        authoritative,
        matches,
    })
}
