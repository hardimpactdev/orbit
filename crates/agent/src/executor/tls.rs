//! Gateway-signed certificates for the node's Caddy, and the TLS probe a Cluster Router runs.
//!
//! The Gateway holds the Orbit CA and never sends a private key. As in Orbit (`tls.ensure_csr`, the branch agent's
//! `crates/route/src/csr.rs`, in-process through rcgen):
//!
//! 1. `tls.certificate_request` makes each domain's RSA 2048 key once, in `<etc>/caddy/certificates/<domain>/key.pem`,
//!    and answers a certificate request for it. A repeat keeps the key, so a certificate the Gateway already signed
//!    still matches it.
//! 2. The Gateway signs the requests with the Orbit CA.
//! 3. The publish action that uses a certificate (`route.caddy_converge`, `cluster.router_publish`) carries it. The
//!    agent installs it as `cert.pem` beside its key only when the certificate holds that key and names the domain
//!    (the old agent's `caddy.install-certificate`), then validates and reloads Caddy.
//!
//! Each folder is root's, Caddy's group reads it (0750), and the key is 0640: Caddy must read it to serve it. A key
//! never leaves the node and never shows in an answer, an error or a command line.
//!
//! [`probe`] is the old agent's `route.verify-certificate` (`tls_check.rs`): one TLS handshake that must present a
//! certificate the Orbit root accepts for the domain.

use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::net::IpAddr;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, fchown};
use std::path::Path;

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_RSA_SHA256, SanType};
use rustls_pki_types::PrivateKeyDer;
use rustls_pki_types::pem::PemObject as _;
use serde_json::{Value, json};

use super::{Context, process, roles::Settings, route};

/// The most domains one request, publish or probe takes.
pub const MAX_NAMES: usize = 256;
/// The largest certificate chain the agent installs, as the old agent's `caddy::PEM_LIMIT`.
pub const PEM_LIMIT: usize = 64 * 1024;
const KEY: &str = "key.pem";
const CERT: &str = "cert.pem";

/// Who owns the certificate files: root and Caddy's group on a node.
#[derive(Debug, Clone, Copy)]
pub struct Owner {
    pub uid: u32,
    pub gid: u32,
}

impl Owner {
    pub fn caddy(gid: u32) -> Self {
        Self { uid: 0, gid }
    }
}

/// A signed certificate for one domain, as a publish carries it.
#[derive(Debug, Clone, PartialEq)]
pub struct Certificate {
    pub domain: String,
    /// The PEM chain: the leaf first.
    pub pem: String,
}

/// `<etc>/caddy/certificates`: one folder per domain.
pub fn certificates(s: &Settings) -> String {
    format!("{}/caddy/certificates", s.etc())
}

/// The Orbit root CA certificate the Router trusts its upstreams with.
pub fn root_ca(s: &Settings) -> String {
    format!("{}/orbit-root-ca.pem", certificates(s))
}

/// A domain's folder name: a wildcard's `*` becomes `_wildcard_`, as in the site file names.
fn folder_name(domain: &str) -> String {
    domain.replace('*', "_wildcard_")
}

/// The `tls` directive of a site that serves the domain's Gateway-signed pair.
pub fn directive(folder: &str, domain: &str) -> String {
    let dir = format!("{folder}/{}", folder_name(domain));
    format!("tls {dir}/{CERT} {dir}/{KEY}")
}

/// A lowercase DNS name of two or more labels, optionally a one-label wildcard (`*.old.test`), as Orbit's `DOMAIN`.
pub fn valid_domain(domain: &str) -> bool {
    let name = domain.strip_prefix("*.").unwrap_or(domain);
    let labels: Vec<&str> = name.split('.').collect();
    domain.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// A list of at least `min` IP addresses or CIDR ranges, as Caddy's `remote_ip` reads them.
pub fn sources(v: &Value, min: usize) -> Result<Vec<String>, String> {
    let list = v.as_array().ok_or("must be a list of addresses")?;
    if list.len() < min || list.len() > MAX_NAMES {
        return Err(format!("must hold {min} to {MAX_NAMES} addresses"));
    }
    list.iter()
        .map(|a| {
            let a = a.as_str().ok_or("an address must be a string")?;
            let (ip, bits) = a.split_once('/').unwrap_or((a, ""));
            let ip: IpAddr = ip.parse().map_err(|_| format!("{a:?} is no address"))?;
            let max = if ip.is_ipv4() { 32 } else { 128 };
            if !bits.is_empty() && bits.parse::<u8>().map_or(true, |b| b > max) {
                return Err(format!("{a:?} has an invalid prefix length"));
            }
            Ok(a.to_string())
        })
        .collect()
}

/// `"certificates": [{"domain", "certificate"}]`; absent means none.
pub fn parse_certificates(v: &Value) -> Result<Vec<Certificate>, String> {
    if v.is_null() {
        return Ok(Vec::new());
    }
    let list = v
        .as_array()
        .filter(|l| l.len() <= MAX_NAMES)
        .ok_or("route.input_invalid: params.certificates must be a list of at most 256")?;
    let mut seen = std::collections::BTreeSet::new();
    list.iter()
        .map(|c| {
            let domain = c["domain"]
                .as_str()
                .filter(|d| valid_domain(d))
                .ok_or("route.input_invalid: certificate.domain must be a domain name")?;
            let pem = c["certificate"]
                .as_str()
                .filter(|p| pem_certificate(p))
                .ok_or_else(|| {
                    format!("route.input_invalid: the certificate of {domain} is no PEM chain")
                })?;
            if !seen.insert(domain) {
                return Err(format!(
                    "route.input_invalid: the certificate of {domain} is sent twice"
                ));
            }
            Ok(Certificate {
                domain: domain.into(),
                pem: pem.into(),
            })
        })
        .collect()
}

/// A PEM certificate chain within the size limit, with no private key in it.
fn pem_certificate(pem: &str) -> bool {
    pem.len() <= PEM_LIMIT
        && pem.trim_start().starts_with("-----BEGIN CERTIFICATE-----")
        && !pem.contains("PRIVATE KEY")
        && !pem.contains('\0')
}

/// `tls.certificate_request`: params `{"domains": [...]}`. Makes each domain's key once and answers
/// `{"requests": [{"domain", "csr"}]}`.
pub fn request(ctx: &Context, params: &Value) -> Result<Value, String> {
    let domains = domains(&params["domains"])?;
    let s = &ctx.roles;
    let _guard = route::LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let owner = Owner::caddy(route::group_id(&super::roles::caddy::server(s).group)?);
    let requests = requests(&certificates(s), &domains, owner)?;
    Ok(json!({"requests": requests}))
}

fn domains(v: &Value) -> Result<Vec<String>, String> {
    let list = v
        .as_array()
        .filter(|l| !l.is_empty() && l.len() <= MAX_NAMES)
        .ok_or("route.input_invalid: params.domains must list 1 to 256 domains")?;
    let mut out: Vec<String> = Vec::new();
    for d in list {
        let d = d
            .as_str()
            .filter(|d| valid_domain(d))
            .ok_or("route.input_invalid: a domain is not a domain name")?;
        if out.iter().any(|o| o == d) {
            return Err(format!("route.input_invalid: {d} is sent twice"));
        }
        out.push(d.into());
    }
    Ok(out)
}

/// The key and request of each domain under `folder`.
pub fn requests(folder: &str, domains: &[String], owner: Owner) -> Result<Vec<Value>, String> {
    ensure_dir(folder, owner)
        .map_err(|e| format!("app-dev.certificate_request_failed: {folder}: {e}"))?;
    domains
        .iter()
        .map(|domain| {
            let csr = ensure_csr(folder, domain, owner)
                .map_err(|e| format!("app-dev.certificate_request_failed: {domain}: {e}"))?;
            Ok(json!({"domain": domain, "csr": csr}))
        })
        .collect()
}

/// The branch agent's `ensure_csr` (`route/src/csr.rs`): the folder and its RSA 2048 key once, then a request for that
/// key with the one subject name `DNS:<domain>`. Everything runs in-process (rcgen on aws-lc-rs); no `openssl` process
/// sees the key. A repeat finds the key, puts its owner and mode right without touching its bytes, and answers a
/// request for the same key. A file in the key's place that holds no RSA key (empty, broken, encrypted, only a
/// certificate, another key type) fails the request and stays as it is: replacing it could destroy a real key.
fn ensure_csr(folder: &str, domain: &str, owner: Owner) -> Result<String, String> {
    let dir = format!("{folder}/{}", folder_name(domain));
    ensure_dir(&dir, owner)?;
    let key = format!("{dir}/{KEY}");
    let pair = match fs::symlink_metadata(&key) {
        Ok(meta) if meta.file_type().is_file() => {
            let held = read_nofollow(&key).map_err(|e| e.to_string())?;
            let pair =
                parse_key(&held).map_err(|e| format!("{key} holds no usable key, kept: {e}"))?;
            own(&key, owner, 0o640).map_err(|e| e.to_string())?;
            pair
        }
        Ok(_) => return Err(format!("{key} is not a plain file")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => new_key(&key, owner)?,
        Err(e) => return Err(e.to_string()),
    };
    signing_request(&pair, domain)
}

/// The key in a PEM file (the first private key block, after any certificate) or a DER key, when it is RSA.
fn parse_key(held: &[u8]) -> Result<KeyPair, String> {
    let der = if held.windows(11).any(|w| w == b"-----BEGIN ") {
        PrivateKeyDer::from_pem_slice(held).map_err(|e| format!("no private key block: {e}"))?
    } else {
        PrivateKeyDer::try_from(held.to_vec()).map_err(|e| format!("not a DER key: {e}"))?
    };
    let pair = KeyPair::try_from(&der).map_err(|e| e.to_string())?;
    if pair.algorithm() != &PKCS_RSA_SHA256 {
        return Err("not an RSA key".into());
    }
    Ok(pair)
}

/// A PKCS #10 request for `pair`, signed with SHA-256: `/CN=<domain>` and the one subject name `DNS:<domain>`.
fn signing_request(pair: &KeyPair, domain: &str) -> Result<String, String> {
    let mut params = CertificateParams::default();
    let mut subject = DistinguishedName::new();
    subject.push(DnType::CommonName, domain);
    params.distinguished_name = subject;
    params.subject_alt_names = vec![SanType::DnsName(
        domain.try_into().map_err(|e| format!("domain: {e}"))?,
    )];
    params
        .serialize_request(pair)
        .and_then(|r| r.pem())
        .map_err(|e| format!("request: {e}"))
}

fn ensure_dir(dir: &str, owner: Owner) -> Result<(), String> {
    match fs::create_dir(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
                return Err(format!("{dir} is not a folder"));
            }
        }
        Err(e) => return Err(format!("create {dir}: {e}")),
    }
    std::os::unix::fs::lchown(dir, Some(owner.uid), Some(owner.gid)).map_err(|e| e.to_string())?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o750)).map_err(|e| e.to_string())
}

/// `O_NOFOLLOW`: a link in a key's place is never followed.
fn read_nofollow(path: &str) -> std::io::Result<Vec<u8>> {
    let mut held = Vec::new();
    File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?
        .read_to_end(&mut held)?;
    Ok(held)
}

fn own(path: &str, owner: Owner, mode: u32) -> std::io::Result<()> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if (meta.uid(), meta.gid()) != (owner.uid, owner.gid) {
        fchown(&file, Some(owner.uid), Some(owner.gid))?;
    }
    if meta.mode() & 0o7777 != mode {
        file.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    Ok(())
}

/// A new RSA 2048 key in PKCS #8 PEM, written through a file this run creates beside the key (never through a link),
/// then moved in place. The key in place must be that same file.
fn new_key(key: &str, owner: Owner) -> Result<KeyPair, String> {
    let pair =
        KeyPair::generate_for(&PKCS_RSA_SHA256).map_err(|e| format!("key generation: {e}"))?;
    let pem = zeroize::Zeroizing::new(pair.serialize_pem());
    write_new(key, pem.as_bytes(), owner).map_err(|e| format!("write {key}: {e}"))?;
    Ok(pair)
}

/// Writes `bytes` to a new file beside `path` (0640, `owner`), then renames it over `path`.
fn write_new(path: &str, bytes: &[u8], owner: Owner) -> std::io::Result<()> {
    let partial = format!("{path}.partial-{}", uuid::Uuid::new_v4().simple());
    let written = (|| {
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .custom_flags(libc::O_NOFOLLOW)
            .mode(0o600)
            .open(&partial)?;
        fchown(&file, Some(owner.uid), Some(owner.gid))?;
        file.set_permissions(fs::Permissions::from_mode(0o640))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        let created = file.metadata()?;
        fs::rename(&partial, path)?;
        let placed = fs::symlink_metadata(path)?;
        if (placed.dev(), placed.ino()) == (created.dev(), created.ino()) {
            Ok(())
        } else {
            Err(std::io::Error::other(
                "the file in place is not the one this run made",
            ))
        }
    })();
    if written.is_err() {
        let _ = fs::remove_file(&partial);
    }
    written
}

/// Installs each certificate beside its domain's key under `folder` and answers the domains whose certificate changed.
/// A certificate that does not hold the key, does not name the domain or has expired is refused with
/// `caddy.certificate_invalid`, and nothing of it is written. The caller holds the Caddy publication lock.
pub fn install_in(
    folder: &str,
    certificates: &[Certificate],
    owner: Owner,
) -> Result<Vec<String>, String> {
    // Check every certificate before the first is written.
    let mut staged = Vec::new();
    let result = (|| {
        for c in certificates {
            let dir = format!("{folder}/{}", folder_name(&c.domain));
            let key = format!("{dir}/{KEY}");
            if !Path::new(&key).is_file() {
                return Err(format!(
                    "caddy.certificate_invalid: {} has no key on this node; request its certificate first",
                    c.domain
                ));
            }
            let candidate = format!("{dir}/.{CERT}.new-{}", uuid::Uuid::new_v4().simple());
            write_new(&candidate, c.pem.as_bytes(), owner)
                .map_err(|e| format!("caddy.certificate_failed: {}: {e}", c.domain))?;
            staged.push(candidate.clone());
            check(&candidate, &key, &c.domain)
                .map_err(|e| format!("caddy.certificate_invalid: {}: {e}", c.domain))?;
        }
        Ok(())
    })();
    if let Err(e) = result {
        for path in &staged {
            let _ = fs::remove_file(path);
        }
        return Err(e);
    }
    let mut changed = Vec::new();
    for (c, candidate) in certificates.iter().zip(&staged) {
        let live = format!("{folder}/{}/{CERT}", folder_name(&c.domain));
        if fs::read(&live).is_ok_and(|old| old == c.pem.as_bytes()) {
            let _ = fs::remove_file(candidate);
            continue;
        }
        fs::rename(candidate, &live).map_err(|e| format!("caddy.certificate_failed: {e}"))?;
        changed.push(c.domain.clone());
    }
    Ok(changed)
}

/// [`install_in`] in the node's certificate folder.
pub fn install(
    s: &Settings,
    certificates: &[Certificate],
    gid: u32,
) -> Result<Vec<String>, String> {
    if certificates.is_empty() {
        return Ok(Vec::new());
    }
    install_in(&self::certificates(s), certificates, Owner::caddy(gid))
}

/// The certificate holds the key's public key, names the domain and has not expired.
fn check(cert: &str, key: &str, domain: &str) -> Result<(), String> {
    let public = |argv: &[&str]| process::run(argv, b"", &[]);
    let held = public(&["openssl", "x509", "-noout", "-pubkey", "-in", cert])
        .map_err(|_| "it is no certificate".to_string())?;
    let ours = public(&["openssl", "pkey", "-pubout", "-in", key])?;
    if held.trim() != ours.trim() {
        return Err("it does not hold this node's key".into());
    }
    let names = public(&[
        "openssl",
        "x509",
        "-noout",
        "-ext",
        "subjectAltName",
        "-in",
        cert,
    ])
    .unwrap_or_default();
    let named = names
        .split([',', '\n'])
        .any(|n| n.trim() == format!("DNS:{domain}"));
    if !named {
        return Err(format!("it does not name {domain}"));
    }
    public(&["openssl", "x509", "-noout", "-checkend", "0", "-in", cert])
        .map_err(|_| "it has expired".to_string())?;
    Ok(())
}

/// Writes the Orbit root CA certificate the Router checks its upstreams with. Answers whether it changed.
pub fn write_root_ca(path: &str, pem: &str, owner: Owner) -> Result<bool, String> {
    if !pem_certificate(pem) {
        return Err("route.input_invalid: params.root_ca must be a PEM certificate".into());
    }
    if fs::read(path).is_ok_and(|old| old == pem.as_bytes()) {
        return Ok(false);
    }
    let candidate = format!("{path}.new-{}", uuid::Uuid::new_v4().simple());
    write_new(&candidate, pem.as_bytes(), owner).map_err(|e| format!("write {path}: {e}"))?;
    if process::run(&["openssl", "x509", "-noout", "-in", &candidate], b"", &[]).is_err() {
        let _ = fs::remove_file(&candidate);
        return Err("route.input_invalid: params.root_ca is no certificate".into());
    }
    fs::rename(&candidate, path).map_err(|e| format!("write {path}: {e}"))?;
    Ok(true)
}

/// Removes a domain's folder: its key and certificate.
pub fn remove(folder: &str, domain: &str) -> Result<bool, String> {
    let dir = format!("{folder}/{}", folder_name(domain));
    match fs::remove_dir_all(&dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("remove {dir}: {e}")),
    }
}

/// The old agent's `route.verify-certificate`: one TLS handshake with `address` (`host:port`) for `domain`, which must
/// present a certificate that `root` accepts for the domain. Answers openssl's last error lines on a refusal.
pub fn probe(root: &str, address: &str, domain: &str) -> Result<(), String> {
    let argv = probe_argv(root, address, domain);
    let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
    process::run(&argv, b"", &[]).map(|_| ())
}

fn probe_argv(root: &str, address: &str, domain: &str) -> Vec<String> {
    [
        "timeout",
        "10",
        "openssl",
        "s_client",
        "-brief",
        "-connect",
        address,
        "-servername",
        domain,
        "-verify_hostname",
        domain,
        "-verify_return_error",
        "-CAfile",
        root,
    ]
    .iter()
    .map(|a| a.to_string())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn me() -> Owner {
        // SAFETY: getuid and getgid cannot fail.
        unsafe {
            Owner {
                uid: libc::getuid(),
                gid: libc::getgid(),
            }
        }
    }

    pub(crate) fn scratch() -> String {
        let dir = std::env::temp_dir().join(format!("orbit-tls-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().into_owned()
    }

    /// A throwaway CA under `dir`: its certificate and key.
    pub(crate) fn test_ca(dir: &str) -> (String, String) {
        let (cert, key) = (format!("{dir}/ca.pem"), format!("{dir}/ca.key"));
        process::run(
            &[
                "openssl",
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "2",
                "-subj",
                "/CN=Orbit test CA",
                "-keyout",
                &key,
                "-out",
                &cert,
            ],
            b"",
            &[],
        )
        .unwrap();
        (cert, key)
    }

    /// Signs `csr` with the test CA as the Gateway does: the request's one subject name, for `days`.
    pub(crate) fn sign(
        dir: &str,
        ca: &(String, String),
        csr: &str,
        domain: &str,
        days: &str,
    ) -> String {
        let request = format!("{dir}/{}.csr", uuid::Uuid::new_v4().simple());
        let ext = format!("{request}.ext");
        fs::write(&request, csr).unwrap();
        fs::write(&ext, format!("subjectAltName=DNS:{domain}\n")).unwrap();
        process::run(
            &[
                "openssl", "x509", "-req", "-in", &request, "-CA", &ca.0, "-CAkey", &ca.1, "-days",
                days, "-extfile", &ext,
            ],
            b"",
            &[],
        )
        .unwrap()
    }

    #[test]
    fn domains_and_sources_follow_orbit_shapes() {
        for good in ["shop.test", "*.old.test", "a-1.b.test"] {
            assert!(valid_domain(good), "{good}");
        }
        for bad in [
            "test",
            "Shop.test",
            "*.test",
            "a..test",
            "-a.test",
            "a.test {",
            "a.*.test",
            "",
        ] {
            assert!(!valid_domain(bad), "{bad}");
        }
        assert_eq!(
            sources(&json!(["10.0.0.5", "10.6.0.0/24", "fd00::1/64"]), 1).unwrap(),
            ["10.0.0.5", "10.6.0.0/24", "fd00::1/64"]
        );
        for bad in [
            json!([]),
            json!(["10.0.0.5/33"]),
            json!(["host"]),
            json!("10.0.0.5"),
            json!(["10.0.0.5 10.0.0.6"]),
        ] {
            assert!(sources(&bad, 1).is_err(), "{bad}");
        }
        assert_eq!(sources(&json!([]), 0).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn certificates_are_checked_before_anything_is_written() {
        assert_eq!(parse_certificates(&Value::Null).unwrap(), vec![]);
        let pem = "-----BEGIN CERTIFICATE-----\nMII\n-----END CERTIFICATE-----\n";
        for bad in [
            json!([{"domain": "shop.test", "certificate": "-----BEGIN PRIVATE KEY-----"}]),
            json!([{"domain": "shop.test", "certificate": format!("{pem}-----BEGIN PRIVATE KEY-----")}]),
            json!([{"domain": "shop", "certificate": pem}]),
            json!([{"domain": "a.test", "certificate": pem}, {"domain": "a.test", "certificate": pem}]),
        ] {
            let e = parse_certificates(&bad).unwrap_err();
            assert!(e.starts_with("route.input_invalid: "), "{e}");
        }
        assert!(domains(&json!([])).is_err());
        assert!(domains(&json!(["a.test", "a.test"])).is_err());
    }

    #[test]
    fn a_key_is_made_once_and_its_request_names_the_domain() {
        let dir = scratch();
        let folder = format!("{dir}/certificates");
        let owner = me();
        let first = requests(&folder, &["shop.test".into(), "*.old.test".into()], owner).unwrap();
        let key = format!("{folder}/shop.test/key.pem");
        let held = fs::read(&key).unwrap();
        let meta = fs::metadata(&key).unwrap();
        assert_eq!(meta.mode() & 0o7777, 0o640);
        assert_eq!(
            fs::metadata(format!("{folder}/shop.test")).unwrap().mode() & 0o7777,
            0o750
        );
        assert!(Path::new(&format!("{folder}/_wildcard_.old.test/key.pem")).is_file());
        let csr = first[0]["csr"].as_str().unwrap();
        assert!(csr.starts_with("-----BEGIN CERTIFICATE REQUEST-----"));
        let text =
            process::run(&["openssl", "req", "-noout", "-text"], csr.as_bytes(), &[]).unwrap();
        assert!(text.contains("DNS:shop.test"), "{text}");
        assert!(!first.iter().any(|r| r.to_string().contains("PRIVATE KEY")));

        // A repeat keeps the key, so a certificate signed for the first request still matches.
        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        requests(&folder, &["shop.test".into()], owner).unwrap();
        assert_eq!(fs::read(&key).unwrap(), held);
        assert_eq!(fs::metadata(&key).unwrap().mode() & 0o7777, 0o640);

        // A file that holds no RSA key this request can use fails and stays as it is.
        for held in [
            &b""[..],
            b"-----BEGIN PRIVATE KEY-----\nbroken\n",
            EC,
            ENCRYPTED,
        ] {
            fs::write(&key, held).unwrap();
            let e = requests(&folder, &["shop.test".into()], owner).unwrap_err();
            assert!(
                e.starts_with("app-dev.certificate_request_failed: shop.test: "),
                "{e}"
            );
            assert_eq!(fs::read(&key).unwrap(), held);
        }
        let _ = fs::remove_dir_all(dir);
    }

    const GENPKEY: &[u8] = include_bytes!("../../tests/fixtures/genpkey.pem");
    const PKCS1: &[u8] = include_bytes!("../../tests/fixtures/pkcs1.pem");
    const PKCS8_DER: &[u8] = include_bytes!("../../tests/fixtures/pkcs8.der");
    const EC: &[u8] = include_bytes!("../../tests/fixtures/ec.pem");
    const ENCRYPTED: &[u8] = include_bytes!("../../tests/fixtures/encrypted.pem");

    #[test]
    fn a_request_keeps_every_rsa_key_openssl_made() {
        let dir = scratch();
        let folder = format!("{dir}/certificates");
        let owner = me();
        for held in [GENPKEY, PKCS1, PKCS8_DER] {
            let key_dir = format!("{folder}/shop.test");
            fs::create_dir_all(&key_dir).unwrap();
            let key = format!("{key_dir}/key.pem");
            fs::write(&key, held).unwrap();
            let reqs = requests(&folder, &["shop.test".into()], owner).unwrap();
            assert_eq!(fs::read(&key).unwrap(), held, "the key stays");
            // The request is for the key in place: openssl reads its public key from both.
            let csr = reqs[0]["csr"].as_str().unwrap();
            let theirs = process::run(
                &["openssl", "req", "-noout", "-pubkey"],
                csr.as_bytes(),
                &[],
            )
            .unwrap();
            let form = if held == PKCS8_DER { "DER" } else { "PEM" };
            let ours = process::run(
                &["openssl", "pkey", "-pubout", "-inform", form, "-in", &key],
                b"",
                &[],
            )
            .unwrap();
            assert_eq!(theirs.trim(), ours.trim());
            let text = process::run(
                &["openssl", "req", "-noout", "-text", "-verify"],
                csr.as_bytes(),
                &[],
            )
            .unwrap();
            assert!(
                text.contains("CN=shop.test") || text.contains("CN = shop.test"),
                "{text}"
            );
            assert!(text.contains("DNS:shop.test"), "{text}");
        }
        // A link in the key's place is never followed.
        let key = format!("{folder}/shop.test/key.pem");
        fs::remove_file(&key).unwrap();
        std::os::unix::fs::symlink(format!("{dir}/elsewhere"), &key).unwrap();
        assert!(requests(&folder, &["shop.test".into()], owner).is_err());
        assert!(!Path::new(&format!("{dir}/elsewhere")).exists());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_certificate_for_this_key_and_domain_is_installed() {
        let dir = scratch();
        let folder = format!("{dir}/certificates");
        let owner = me();
        let ca = test_ca(&dir);
        let reqs = requests(&folder, &["shop.test".into(), "*.old.test".into()], owner).unwrap();
        let csr = |i: usize| reqs[i]["csr"].as_str().unwrap().to_string();
        let shop = sign(&dir, &ca, &csr(0), "shop.test", "1");
        let wildcard = sign(&dir, &ca, &csr(1), "*.old.test", "1");
        let cert = |domain: &str, pem: &str| Certificate {
            domain: domain.into(),
            pem: pem.into(),
        };

        // The wildcard's certificate does not hold the shop key; nothing is written.
        let e = install_in(
            &folder,
            &[cert("*.old.test", &wildcard), cert("shop.test", &wildcard)],
            owner,
        )
        .unwrap_err();
        assert!(
            e.starts_with("caddy.certificate_invalid: shop.test: it does not hold"),
            "{e}"
        );
        assert!(!Path::new(&format!("{folder}/_wildcard_.old.test/cert.pem")).exists());
        assert_eq!(
            fs::read_dir(format!("{folder}/shop.test")).unwrap().count(),
            1,
            "no candidate left"
        );

        // A certificate for the right key that names another domain is refused too.
        let other = sign(&dir, &ca, &csr(0), "other.test", "1");
        let e = install_in(&folder, &[cert("shop.test", &other)], owner).unwrap_err();
        assert!(e.contains("does not name shop.test"), "{e}");

        let changed = install_in(
            &folder,
            &[cert("shop.test", &shop), cert("*.old.test", &wildcard)],
            owner,
        )
        .unwrap();
        assert_eq!(changed, ["shop.test", "*.old.test"]);
        assert_eq!(
            fs::read_to_string(format!("{folder}/shop.test/cert.pem")).unwrap(),
            shop
        );
        assert!(
            install_in(&folder, &[cert("shop.test", &shop)], owner)
                .unwrap()
                .is_empty()
        );

        // No key on the node: the Gateway must request first.
        let e = install_in(&folder, &[cert("new.test", &shop)], owner).unwrap_err();
        assert!(e.contains("has no key on this node"), "{e}");

        assert!(remove(&folder, "*.old.test").unwrap());
        assert!(!remove(&folder, "*.old.test").unwrap());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_root_ca_must_be_a_certificate() {
        let dir = scratch();
        let ca = test_ca(&dir);
        let path = format!("{dir}/orbit-root-ca.pem");
        let pem = fs::read_to_string(&ca.0).unwrap();
        assert!(write_root_ca(&path, &pem, me()).unwrap());
        assert!(!write_root_ca(&path, &pem, me()).unwrap());
        let fake = "-----BEGIN CERTIFICATE-----\nnope\n-----END CERTIFICATE-----\n";
        assert!(write_root_ca(&path, fake, me()).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), pem);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn the_probe_checks_the_name_against_the_orbit_root() {
        assert_eq!(
            probe_argv(
                "/etc/orbit/caddy/certificates/orbit-root-ca.pem",
                "10.0.0.2:443",
                "shop.test"
            )
            .join(" "),
            "timeout 10 openssl s_client -brief -connect 10.0.0.2:443 -servername shop.test \
             -verify_hostname shop.test -verify_return_error -CAfile /etc/orbit/caddy/certificates/orbit-root-ca.pem"
        );
    }

    #[test]
    fn the_directive_names_the_domain_folder() {
        assert_eq!(
            directive("/etc/orbit/caddy/certificates", "*.old.test"),
            "tls /etc/orbit/caddy/certificates/_wildcard_.old.test/cert.pem \
             /etc/orbit/caddy/certificates/_wildcard_.old.test/key.pem"
        );
    }
}
