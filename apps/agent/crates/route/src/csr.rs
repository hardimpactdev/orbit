//! `tls.ensure_csr`: the leaf key of one certificate version, and a request for it.
//!
//! Everything runs in-process: the folder through `std::fs`, the key and the request through rcgen on aws-lc-rs. No
//! `install` or `openssl` process is started.

use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{fchown, DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::sync::LazyLock;

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType, PKCS_RSA_SHA256};
use regex::Regex;
use rustls_pki_types::pem::PemObject as _;
use rustls_pki_types::PrivateKeyDer;
use serde::Deserialize;

use crate::{Failure, System};

static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z_][a-z0-9_-]{0,31}$").expect("a valid pattern"));
static MODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^0?[0-7]{3}$").expect("a valid pattern"));
/// A certificate subject in `openssl -subj` form: `/CN=…` with plain characters only.
static SUBJECT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(/[A-Za-z]{1,16}=[A-Za-z0-9 ._-]{1,64}){1,8}$").expect("a valid pattern"));
static DOMAIN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\*\.)?[a-z0-9]([a-z0-9-]*[a-z0-9])?(\.[a-z0-9]([a-z0-9-]*[a-z0-9])?)+$").expect("a valid pattern"));

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    /// The version folder, made once with its owner and mode.
    directory: String,
    /// The key's path, kept across requests.
    key: String,
    user: String,
    group: String,
    directory_mode: String,
    key_mode: String,
    /// The request's subject, such as `/CN=Orbit`.
    subject: String,
    domain: String,
}

/// Makes the version folder and its RSA 2048 key once, each with the owner and mode the Gateway names, then answers a
/// request for that key, with the Gateway's subject and the one subject name the Gateway signs (`DNS:<domain>`, nothing
/// else). A repeat finds the key, puts its owner and mode right without touching its bytes, and answers a request for the
/// same key, so a re-sent order never replaces a key that a signed certificate may already match. A file in the key's place
/// that holds no RSA key this primitive can read (empty, broken, encrypted, only a certificate, another key type) fails the
/// order and stays as it is: replacing it could destroy a real key. The key never leaves the Node.
///
/// # Errors
///
/// `route.input_invalid` for an input outside the admitted shape, and `app-dev.certificate_request_failed` when the folder,
/// key or request cannot be made.
pub fn ensure_csr(system: &impl System, input: &serde_json::Value) -> Result<String, Failure> {
    let input: Input = serde_json::from_value(input.clone()).map_err(|error| Failure::new("route.input_invalid", error.to_string()))?;
    let absolute = |path: &str| path.strip_prefix('/').is_some_and(|rest| !rest.is_empty() && rest.split('/').all(|part| !part.is_empty() && part != "." && part != "..")) && !path.contains(['\n', '\0']);
    let shape = NAME.is_match(&input.user)
        && NAME.is_match(&input.group)
        && MODE.is_match(&input.directory_mode)
        && MODE.is_match(&input.key_mode)
        && SUBJECT.is_match(&input.subject);
    if !absolute(&input.directory) || !absolute(&input.key) || !shape || !DOMAIN.is_match(&input.domain) {
        return Err(Failure::new("route.input_invalid", "directory, key, owner, mode, subject or domain"));
    }
    let subject = subject(&input.subject).ok_or_else(|| Failure::new("route.input_invalid", "subject"))?;
    let failed = |detail: String| Failure::new("app-dev.certificate_request_failed", detail);
    let uid = system.account(&input.user).map_err(failed)?.uid;
    let gid = system.group(&input.group).map_err(failed)?;
    let directory_mode = u32::from_str_radix(&input.directory_mode, 8).map_err(|_| failed("directory mode".to_owned()))?;
    let mode = u32::from_str_radix(&input.key_mode, 8).map_err(|_| failed("key mode".to_owned()))?;
    folder(&system.path(&input.directory), uid, gid, directory_mode).map_err(|error| failed(format!("{}: {error}", input.directory)))?;
    let key = system.path(&input.key);
    let pair = match fs::symlink_metadata(&key) {
        Ok(meta) if meta.file_type().is_file() => {
            let held = read_key(&key).map_err(|error| failed(error.to_string()))?;
            let pair = parse_key(&held).map_err(|detail| failed(format!("{} holds no usable key, kept: {detail}", input.key)))?;
            own(&key, uid, gid, mode).map_err(|error| failed(error.to_string()))?;
            pair
        }
        Ok(_) => return Err(failed(format!("{} is not a plain file", input.key))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => new_key(&key, uid, gid, mode).map_err(failed)?,
        Err(error) => return Err(failed(error.to_string())),
    };
    request(&pair, subject, &input.domain).map_err(failed)
}

/// The subject's attributes by an explicit map; any other attribute, or a country that is not two capitals, refuses the
/// input.
fn subject(value: &str) -> Option<DistinguishedName> {
    let mut name = DistinguishedName::new();
    for part in value.split('/').skip(1) {
        let (attribute, text) = part.split_once('=')?;
        let kind = match attribute {
            "CN" => DnType::CommonName,
            "O" => DnType::OrganizationName,
            "OU" => DnType::OrganizationalUnitName,
            "C" if text.len() == 2 && text.bytes().all(|byte| byte.is_ascii_uppercase()) => DnType::CountryName,
            "ST" => DnType::StateOrProvinceName,
            "L" => DnType::LocalityName,
            _ => return None,
        };
        name.push(kind, text);
    }
    Some(name)
}

/// The key in a PEM file (the first private key block, after any certificate) or a DER key, when it is RSA.
fn parse_key(held: &[u8]) -> Result<KeyPair, String> {
    let der = if held.windows(11).any(|window| window == b"-----BEGIN ") {
        PrivateKeyDer::from_pem_slice(held).map_err(|error| format!("no private key block: {error}"))?
    } else {
        PrivateKeyDer::try_from(held.to_vec()).map_err(|error| format!("not a DER key: {error}"))?
    };
    let pair = KeyPair::try_from(&der).map_err(|error| error.to_string())?;
    if pair.algorithm() != &PKCS_RSA_SHA256 {
        return Err("not an RSA key".to_owned());
    }
    Ok(pair)
}

/// The version folder: its parents as `install -d` makes them, itself with the owner and mode given, never through a link.
fn folder(path: &Path, uid: u32, gid: u32, mode: u32) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(path)?;
    set_owner_mode(&file, uid, gid, mode)
}

/// The key file's bytes, read through a descriptor that does not follow a link.
fn read_key(key: &Path) -> std::io::Result<Vec<u8>> {
    let mut held = Vec::new();
    File::options().read(true).custom_flags(libc::O_NOFOLLOW).open(key)?.read_to_end(&mut held)?;
    Ok(held)
}

/// Puts the key's owner and mode right through a descriptor that does not follow a link, leaving its bytes alone.
fn own(key: &Path, uid: u32, gid: u32, mode: u32) -> std::io::Result<()> {
    let file = File::options().read(true).custom_flags(libc::O_NOFOLLOW).open(key)?;
    set_owner_mode(&file, uid, gid, mode)
}

fn set_owner_mode(file: &File, uid: u32, gid: u32, mode: u32) -> std::io::Result<()> {
    let meta = file.metadata()?;
    if (meta.uid(), meta.gid()) != (uid, gid) {
        fchown(file, Some(uid), Some(gid))?;
    }
    if meta.mode() & 0o7777 != mode {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// A new RSA 2048 key in PKCS #8 PEM, written through a file this run creates beside the key (never an existing one, never
/// through a link), then moved in place. The key in place must be that same file, or the order fails.
fn new_key(key: &Path, uid: u32, gid: u32, mode: u32) -> Result<KeyPair, String> {
    let pair = KeyPair::generate_for(&PKCS_RSA_SHA256).map_err(|error| format!("key generation: {error}"))?;
    let pem = pair.serialize_pem();
    let name = key.file_name().map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let partial = key.with_file_name(format!(".{name}.partial-{}-{}", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |at| at.as_nanos())));
    let mut opened = false;
    let written = (|| {
        let mut file = File::options().write(true).create_new(true).custom_flags(libc::O_NOFOLLOW).mode(0o600).open(&partial)?;
        opened = true;
        fchown(&file, Some(uid), Some(gid))?;
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        file.write_all(pem.as_bytes())?;
        file.sync_all()?;
        let created = file.metadata()?;
        fs::rename(&partial, key)?;
        let placed = fs::symlink_metadata(key)?;
        if (placed.dev(), placed.ino()) == (created.dev(), created.ino()) {
            Ok(())
        } else {
            Err(std::io::Error::other("the key in place is not the file this run made"))
        }
    })();
    if written.is_err() && opened {
        let _ = fs::remove_file(&partial);
    }
    written.map(|()| pair).map_err(|error| error.to_string())
}

/// A PKCS #10 request for `pair`, signed with SHA-256: the subject and the one subject name `DNS:<domain>`.
fn request(pair: &KeyPair, subject: DistinguishedName, domain: &str) -> Result<String, String> {
    let mut params = CertificateParams::default();
    params.distinguished_name = subject;
    params.subject_alt_names = vec![SanType::DnsName(domain.try_into().map_err(|error| format!("domain: {error}"))?)];
    let request = params.serialize_request(pair).map_err(|error| format!("request: {error}"))?;
    request.pem().map_err(|error| format!("request: {error}"))
}
