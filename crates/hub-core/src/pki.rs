//! The Fleet Root CA and each node's intermediate CA.
//!
//! The Hub holds one Fleet Root CA, its key encrypted with `APP_KEY` in SQLite. It makes one when it first needs
//! one ([`root`]), or an operator gives it one: `orbit-hub fleet-ca generate` or `orbit-hub fleet-ca import`
//! ([`generate`], [`import`]). An imported root is any CA certificate with its private key, such as an RSA-4096 root
//! that devices already trust.
//!
//! Each node that serves sites gets its own intermediate CA ([`for_node`]): ECDSA P-256, path length 0, valid for
//! [`INTERMEDIATE_DAYS`] days and only for names under the fleet's private domain. The Hub sends it with the root in
//! the sealed params of `role.add` and `node.converge`; the node's Caddy issues its private sites' certificates with
//! it. A converge reissues it when fewer than [`RENEW_DAYS`] days are left, when the root changed, or when the domain
//! changed. Without a converge, the Hub renews it on its own when fewer than [`RENEW_DAYS`] days are left
//! ([`renewal`]).

use chrono::{DateTime, TimeDelta, Utc};
use orbit_proto::pki::NodePki;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
    GeneralSubtree, IsCa, Issuer, KeyPair, KeyUsagePurpose, NameConstraints,
    PKCS_ECDSA_P256_SHA256, PublicKeyData as _,
};
use x509_parser::certificate::X509Certificate;
use zeroize::Zeroizing;

use crate::db::{self, Encrypted};

pub mod renewal;

/// A generated root's validity.
pub const ROOT_DAYS: i64 = 3650;
/// A node intermediate's validity.
pub const INTERMEDIATE_DAYS: i64 = 365;
/// A converge reissues, and the Hub renews, an intermediate with fewer days left than this.
pub const RENEW_DAYS: i64 = 90;
/// Certificates start this long before they are made, so a node's clock a little behind still accepts them.
const BACKDATE: TimeDelta = TimeDelta::hours(1);

/// Why a root or an intermediate cannot be made or taken. Never carries key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The Fleet Root CA exists; replacing it needs `--replace`.
    Exists,
    /// The certificate is not one PEM `CERTIFICATE`.
    Certificate(String),
    /// The certificate is no CA: no `CA:TRUE`, or no `keyCertSign`.
    NotCa(String),
    /// The certificate is not valid now.
    Expired,
    /// The key is not a PKCS #8 or PKCS #1 PEM key `rcgen` can sign with.
    Key(String),
    /// The key does not belong to the certificate.
    KeyMismatch,
    /// Signing or storing failed.
    Failed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exists => f.write_str(
                "fleet_ca.exists: the Fleet Root CA exists; pass --replace to replace it",
            ),
            Self::Certificate(why) => write!(f, "fleet_ca.certificate_invalid: {why}"),
            Self::NotCa(why) => write!(f, "fleet_ca.not_ca: {why}"),
            Self::Expired => f.write_str("fleet_ca.expired: the certificate is not valid now"),
            Self::Key(why) => write!(f, "fleet_ca.key_invalid: {why}"),
            Self::KeyMismatch => {
                f.write_str("fleet_ca.key_mismatch: the key does not belong to the certificate")
            }
            Self::Failed(why) => write!(f, "fleet_ca.failed: {why}"),
        }
    }
}

impl std::error::Error for Error {}

fn failed(e: impl std::fmt::Display) -> Error {
    Error::Failed(e.to_string())
}

/// A CA certificate and its key, checked to belong together.
pub struct Authority {
    /// The certificate (PEM).
    pub certificate: String,
    /// The key (PKCS #8 PEM).
    pub key: Zeroizing<String>,
}

impl std::fmt::Debug for Authority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Authority").finish_non_exhaustive()
    }
}

/// What `fleet-ca show` prints: public facts only.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Summary {
    pub source: String,
    pub subject: String,
    /// SHA-256 of the certificate's DER, as `openssl x509 -fingerprint -sha256` prints it (without colons).
    pub sha256: String,
    pub not_after: DateTime<Utc>,
    pub certificate: String,
}

fn to_time(t: DateTime<Utc>) -> Result<time::OffsetDateTime, Error> {
    time::OffsetDateTime::from_unix_timestamp(t.timestamp()).map_err(failed)
}

/// The one certificate in `pem`.
fn der_of(pem: &str) -> Result<Vec<u8>, Error> {
    let blocks = ::pem::parse_many(pem).map_err(|e| Error::Certificate(e.to_string()))?;
    match blocks.as_slice() {
        [one] if one.tag() == "CERTIFICATE" => Ok(one.contents().to_vec()),
        [_] => Err(Error::Certificate("the PEM block is no CERTIFICATE".into())),
        _ => Err(Error::Certificate(format!(
            "expected one CERTIFICATE, found {} PEM blocks",
            blocks.len()
        ))),
    }
}

fn parse(der: &[u8]) -> Result<X509Certificate<'_>, Error> {
    x509_parser::parse_x509_certificate(der)
        .map(|(_, cert)| cert)
        .map_err(|e| Error::Certificate(e.to_string()))
}

fn not_after(cert: &X509Certificate<'_>) -> Result<DateTime<Utc>, Error> {
    DateTime::from_timestamp(cert.validity().not_after.timestamp(), 0)
        .ok_or_else(|| Error::Certificate("its end date is out of range".into()))
}

/// When the only certificate in `pem` ends.
///
/// # Errors
/// It is no certificate.
pub fn ends_at(pem: &str) -> Result<DateTime<Utc>, Error> {
    ends_at_der(&der_of(pem)?)
}

/// When the certificate `der` ends.
///
/// # Errors
/// It is no certificate.
pub fn ends_at_der(der: &[u8]) -> Result<DateTime<Utc>, Error> {
    not_after(&parse(der)?)
}

fn sha256_der(der: &[u8]) -> String {
    orbit_proto::pki::sha256_hex(der)
}

/// The key in `pem`: PKCS #8 (`PRIVATE KEY`) as it is, PKCS #1 (`RSA PRIVATE KEY`) wrapped in PKCS #8, as OpenSSL
/// writes RSA keys either way.
fn key_pair(pem: &str) -> Result<KeyPair, Error> {
    let block = ::pem::parse(pem).map_err(|e| Error::Key(e.to_string()))?;
    let pkcs8 = match block.tag() {
        "PRIVATE KEY" => Zeroizing::new(block.contents().to_vec()),
        "RSA PRIVATE KEY" => Zeroizing::new(rsa_pkcs8(block.contents())),
        "EC PRIVATE KEY" => {
            return Err(Error::Key(
                "an EC PRIVATE KEY (SEC1); convert it with `openssl pkcs8 -topk8 -nocrypt`".into(),
            ));
        }
        other => return Err(Error::Key(format!("a {other} block is no private key"))),
    };
    KeyPair::try_from(pkcs8.as_slice()).map_err(|e| Error::Key(e.to_string()))
}

/// A PKCS #1 RSA key in a PKCS #8 `PrivateKeyInfo`: version 0, `rsaEncryption` with NULL parameters, the key.
fn rsa_pkcs8(pkcs1: &[u8]) -> Vec<u8> {
    const VERSION: [u8; 3] = [0x02, 0x01, 0x00];
    const RSA_ENCRYPTION: [u8; 15] = [
        0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05, 0x00,
    ];
    let key = tlv(0x04, pkcs1);
    let mut body = Vec::with_capacity(VERSION.len() + RSA_ENCRYPTION.len() + key.len());
    body.extend_from_slice(&VERSION);
    body.extend_from_slice(&RSA_ENCRYPTION);
    body.extend_from_slice(&key);
    tlv(0x30, &body)
}

/// One DER tag-length-value.
fn tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let len = value.len();
    let mut out = vec![tag];
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes: Vec<u8> = len
            .to_be_bytes()
            .into_iter()
            .skip_while(|b| *b == 0)
            .collect();
        out.push(0x80 | bytes.len() as u8);
        out.extend_from_slice(&bytes);
    }
    out.extend_from_slice(value);
    out
}

/// Checks `certificate` and `key` as a root to import: one CA certificate (`CA:TRUE`, and `keyCertSign` when it names
/// key usages), valid now, whose public key is the key's. Answers the root with the key as PKCS #8.
pub fn check_import(certificate: &str, key: &str, now: DateTime<Utc>) -> Result<Authority, Error> {
    let der = der_of(certificate)?;
    let cert = parse(&der)?;
    let ca = cert
        .basic_constraints()
        .map_err(|e| Error::Certificate(e.to_string()))?
        .is_some_and(|bc| bc.value.ca);
    if !ca {
        return Err(Error::NotCa(
            "its basic constraints do not say CA:TRUE".into(),
        ));
    }
    let signs = cert
        .key_usage()
        .map_err(|e| Error::Certificate(e.to_string()))?
        .is_none_or(|ku| ku.value.key_cert_sign());
    if !signs {
        return Err(Error::NotCa("its key usage has no keyCertSign".into()));
    }
    let start = DateTime::from_timestamp(cert.validity().not_before.timestamp(), 0);
    if start.is_none_or(|s| s > now) || not_after(&cert)? <= now {
        return Err(Error::Expired);
    }
    let pair = key_pair(key)?;
    if pair.subject_public_key_info() != cert.tbs_certificate.subject_pki.raw {
        return Err(Error::KeyMismatch);
    }
    Ok(Authority {
        certificate: ::pem::encode(&::pem::Pem::new("CERTIFICATE", der.clone())),
        key: Zeroizing::new(pair.serialize_pem()),
    })
}

/// A new ECDSA P-256 Fleet Root CA, valid for [`ROOT_DAYS`] days.
pub fn new_root(now: DateTime<Utc>) -> Result<Authority, Error> {
    let pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(failed)?;
    let mut params = CertificateParams::default();
    params.distinguished_name = name("Orbit Fleet Root CA");
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(1));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params.not_before = to_time(now - BACKDATE)?;
    params.not_after = to_time(now + TimeDelta::days(ROOT_DAYS))?;
    let cert = params.self_signed(&pair).map_err(failed)?;
    Ok(Authority {
        certificate: cert.pem(),
        key: Zeroizing::new(pair.serialize_pem()),
    })
}

fn name(common: &str) -> DistinguishedName {
    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, "Orbit");
    dn.push(DnType::CommonName, common);
    dn
}

/// Signs a leaf certificate for `names`, DNS names and IP addresses, over `public_key`. It never outlives the root.
fn sign_leaf(
    root: &Authority,
    common: &str,
    names: Vec<String>,
    usages: Vec<ExtendedKeyUsagePurpose>,
    public_key: &impl rcgen::PublicKeyData,
    lifetime: TimeDelta,
    now: DateTime<Utc>,
) -> Result<String, Error> {
    let der = der_of(&root.certificate)?;
    let root_cert = parse(&der)?;
    let root_end = not_after(&root_cert)?;
    let root_start = root_cert.validity().not_before.timestamp();
    if now.timestamp() < root_start || now >= root_end {
        return Err(Error::Expired);
    }
    let signer = Issuer::from_ca_cert_pem(&root.certificate, key_pair(&root.key)?)
        .map_err(|e| Error::Certificate(e.to_string()))?;
    let mut params = CertificateParams::new(names).map_err(failed)?;
    params.distinguished_name = name(common);
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = usages;
    params.use_authority_key_identifier_extension = true;
    params.not_before = to_time(now - BACKDATE)?;
    params.not_after = to_time((now + lifetime).min(root_end))?;
    let cert = params.signed_by(public_key, &signer).map_err(failed)?;
    Ok(cert.pem())
}

/// A P-256 TLS server leaf for a DNS name or IP address, valid for up to one year under the Fleet Root CA.
pub fn issue_server(
    root: &Authority,
    host: &str,
    now: DateTime<Utc>,
) -> Result<(String, Zeroizing<String>), Error> {
    let pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(failed)?;
    let (names, usages) = (
        vec![host.to_owned()],
        vec![ExtendedKeyUsagePurpose::ServerAuth],
    );
    let certificate = sign_leaf(root, host, names, usages, &pair, TimeDelta::days(365), now)?;
    Ok((certificate, Zeroizing::new(pair.serialize_pem())))
}

/// A leaf certificate for a bulk lane principal under the Fleet Root CA, over the public key it holds (a PEM
/// `PUBLIC KEY`). It serves and dials: both ends of a transfer present one.
pub fn issue_bulk(
    root: &Authority,
    principal: &orbit_bulk::identity::Principal,
    public_key: &str,
    lifetime: TimeDelta,
    now: DateTime<Utc>,
) -> Result<String, Error> {
    let names = vec![principal.dns_name()];
    issue_principal(
        root,
        &format!("bulk {principal}"),
        names,
        public_key,
        lifetime,
        now,
    )
}

/// A leaf certificate for a principal of the message bus under the Fleet Root CA, over the public key it holds (a PEM
/// `PUBLIC KEY`). `others` are the names it holds besides its own: for a bus server every address clients dial it at.
///
/// # Errors
/// The principal proves itself without a certificate, or the certificate could not be made.
pub fn issue_bus(
    root: &Authority,
    principal: &orbit_bus_proto::Principal,
    others: &[&str],
    public_key: &str,
    lifetime: TimeDelta,
    now: DateTime<Utc>,
) -> Result<String, Error> {
    let own = principal
        .certificate_name()
        .ok_or_else(|| failed(format_args!("{principal} has no certificate")))?;
    let names = std::iter::once(own)
        .chain(others.iter().map(|&other| other.to_owned()))
        .collect();
    issue_principal(
        root,
        &format!("bus {principal}"),
        names,
        public_key,
        lifetime,
        now,
    )
}

/// A leaf that proves a principal to both ends of a connection, over the public key it holds (a PEM `PUBLIC KEY`).
fn issue_principal(
    root: &Authority,
    common: &str,
    names: Vec<String>,
    public_key: &str,
    lifetime: TimeDelta,
    now: DateTime<Utc>,
) -> Result<String, Error> {
    let public_key =
        rcgen::SubjectPublicKeyInfo::from_pem(public_key).map_err(|e| Error::Key(e.to_string()))?;
    let usages = vec![
        ExtendedKeyUsagePurpose::ServerAuth,
        ExtendedKeyUsagePurpose::ClientAuth,
    ];
    // A common name holds at most 64 characters, and nothing reads it.
    let common: String = common.chars().take(64).collect();
    sign_leaf(root, &common, names, usages, &public_key, lifetime, now)
}

/// Whether `pem` holds one TLS server leaf certificate and its matching private key, signed by
/// `root_certificate`, matching `host` (DNS name or IP address), and valid at `now` with at least
/// [`RENEW_DAYS`] days left (or until `root_certificate` expires when that is sooner).
pub fn server_pem_valid(root_certificate: &str, pem: &str, host: &str, now: DateTime<Utc>) -> bool {
    let Ok(root_der) = der_of(root_certificate) else {
        return false;
    };
    let Ok(root_cert) = parse(&root_der) else {
        return false;
    };
    let Ok(root_end) = not_after(&root_cert) else {
        return false;
    };
    if root_end <= now {
        return false;
    }
    let Ok(blocks) = ::pem::parse_many(pem) else {
        return false;
    };
    let (mut cert_der, mut key_pem) = (None, None);
    for block in blocks {
        match block.tag() {
            "CERTIFICATE" if cert_der.is_none() => cert_der = Some(block.into_contents()),
            "PRIVATE KEY" | "RSA PRIVATE KEY" if key_pem.is_none() => {
                key_pem = Some(Zeroizing::new(::pem::encode(&block)));
            }
            _ => return false,
        }
    }
    let (Some(cert_der), Some(key_pem)) = (cert_der, key_pem) else {
        return false;
    };
    let Ok(leaf) = parse(&cert_der) else {
        return false;
    };
    if leaf.verify_signature(Some(root_cert.public_key())).is_err() {
        return false;
    }
    let Ok(pair) = key_pair(&key_pem) else {
        return false;
    };
    if pair.subject_public_key_info() != leaf.tbs_certificate.subject_pki.raw {
        return false;
    }
    let Some(start) = DateTime::from_timestamp(leaf.validity().not_before.timestamp(), 0) else {
        return false;
    };
    let Ok(end) = not_after(&leaf) else {
        return false;
    };
    let threshold = (now + TimeDelta::days(RENEW_DAYS)).min(root_end);
    if start > now || end <= now || end < threshold {
        return false;
    }
    let Ok(Some(san)) = leaf.subject_alternative_name() else {
        return false;
    };
    let host = host.trim_matches(['[', ']']);
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(v4)) => san.value.general_names.iter().any(|name| {
            matches!(name, x509_parser::extensions::GeneralName::IPAddress(bytes) if *bytes == v4.octets())
        }),
        Ok(std::net::IpAddr::V6(v6)) => san.value.general_names.iter().any(|name| {
            matches!(name, x509_parser::extensions::GeneralName::IPAddress(bytes) if *bytes == v6.octets())
        }),
        Err(_) => san.value.general_names.iter().any(|name| {
            matches!(name, x509_parser::extensions::GeneralName::DNSName(dns) if dns.eq_ignore_ascii_case(host))
        }),
    }
}

/// A node's intermediate: ECDSA P-256, `CA:TRUE` with path length 0, `keyCertSign`, valid for [`INTERMEDIATE_DAYS`]
/// days (never past the root's end), and only for names under `domain` (a DNS name constraint).
pub fn issue(
    root: &Authority,
    node: &str,
    domain: &str,
    now: DateTime<Utc>,
) -> Result<Issued, Error> {
    let root_der = der_of(&root.certificate)?;
    let root_end = not_after(&parse(&root_der)?)?;
    let signer = Issuer::from_ca_cert_pem(&root.certificate, key_pair(&root.key)?)
        .map_err(|e| Error::Certificate(e.to_string()))?;
    let pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(failed)?;
    let mut params = CertificateParams::default();
    params.distinguished_name = name(&format!("Orbit Node CA {node}"));
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    params.name_constraints = Some(NameConstraints {
        permitted_subtrees: domain
            .split(',')
            .map(|name| GeneralSubtree::DnsName(name.to_owned()))
            .collect(),
        excluded_subtrees: Vec::new(),
    });
    params.use_authority_key_identifier_extension = true;
    let end = (now + TimeDelta::days(INTERMEDIATE_DAYS)).min(root_end);
    params.not_before = to_time(now - BACKDATE)?;
    params.not_after = to_time(end)?;
    let cert = params.signed_by(&pair, &signer).map_err(failed)?;
    Ok(Issued {
        certificate: cert.pem(),
        key: Zeroizing::new(pair.serialize_pem()),
        not_after: end,
        root_sha256: sha256_der(&root_der),
    })
}

/// A node intermediate as [`issue`] made it.
pub struct Issued {
    pub certificate: String,
    pub key: Zeroizing<String>,
    pub not_after: DateTime<Utc>,
    pub root_sha256: String,
}

/// Whether the stored intermediate still serves: the same root and domain, and more than [`RENEW_DAYS`] days left.
pub fn current(
    stored: &db::pki::Intermediate,
    root_sha256: &str,
    domain: &str,
    now: DateTime<Utc>,
) -> bool {
    stored.root_sha256 == root_sha256
        && stored.domain == domain
        && stored.not_after - now > TimeDelta::days(RENEW_DAYS)
}

/// The stored root, or `None`.
async fn stored_root() -> Result<Option<(Authority, String)>, Error> {
    Ok(db::pki::root().await.map_err(failed)?.map(|r| {
        (
            Authority {
                certificate: r.certificate,
                key: Zeroizing::new(r.key.into_inner()),
            },
            r.source,
        )
    }))
}

/// The Fleet Root CA when there is one. Unlike [`root`] it never makes one, so the operator's choice stays open.
pub async fn stored() -> Result<Option<Authority>, Error> {
    Ok(stored_root().await?.map(|(root, _)| root))
}

/// The Fleet Root CA; the first call on a Hub without one makes it.
pub async fn root() -> Result<Authority, Error> {
    if let Some((root, _)) = stored_root().await? {
        return Ok(root);
    }
    let made = new_root(Utc::now())?;
    // Two first calls at once: the first insert wins, and both answer what is stored.
    db::pki::put_root(
        &made.certificate,
        store(&made.key).await?,
        "generated",
        false,
    )
    .await
    .map_err(failed)?;
    stored_root()
        .await?
        .map(|(root, _)| root)
        .ok_or_else(|| failed("the Fleet Root CA is gone"))
}

async fn store(key: &str) -> Result<Encrypted<String>, Error> {
    db::encrypt(key.to_owned()).await.map_err(failed)
}

async fn put(authority: &Authority, source: &str, replace: bool) -> Result<Summary, Error> {
    if !replace && stored_root().await?.is_some() {
        return Err(Error::Exists);
    }
    db::pki::put_root(
        &authority.certificate,
        store(&authority.key).await?,
        source,
        replace,
    )
    .await
    .map_err(failed)?;
    summary()
        .await?
        .ok_or_else(|| failed("the Fleet Root CA is gone"))
}

/// `fleet-ca generate`: a new root. Replaces the stored one only with `replace`; every node then gets a new
/// intermediate and its images take the new root at its next converge.
pub async fn generate(replace: bool) -> Result<Summary, Error> {
    put(&new_root(Utc::now())?, "generated", replace).await
}

/// `fleet-ca import`: the root `certificate` with its `key`, checked by [`check_import`].
pub async fn import(certificate: &str, key: &str, replace: bool) -> Result<Summary, Error> {
    put(
        &check_import(certificate, key, Utc::now())?,
        "imported",
        replace,
    )
    .await
}

/// `fleet-ca show`: the stored root's public facts.
pub async fn summary() -> Result<Option<Summary>, Error> {
    let Some((root, source)) = stored_root().await? else {
        return Ok(None);
    };
    let der = der_of(&root.certificate)?;
    let cert = parse(&der)?;
    Ok(Some(Summary {
        source,
        subject: cert.subject().to_string(),
        sha256: sha256_der(&der),
        not_after: not_after(&cert)?,
        certificate: root.certificate.clone(),
    }))
}

/// The PKI `node` gets in `role.add` and `node.converge`: the root and the node's intermediate for names under `domain`.
/// Issues the intermediate when the node has none or [`current`] says it no longer serves.
/// The fleet suffix plus the names this node can serve as a Cluster member or Router.
/// On its own a node serves its private Routes, which can have a name outside the suffix too.
async fn node_domains(node: &str, domain: &str) -> Result<String, Error> {
    let mut names = std::collections::BTreeSet::from([domain.to_owned()]);
    let cluster = db::clusters::for_member(node).await.map_err(failed)?;
    let routes = match &cluster {
        Some(cluster) => db::clusters::private_routes(cluster.id).await,
        None => db::clusters::node_private_routes(node).await,
    };
    names.extend(cluster.and_then(|cluster| cluster.tld));
    for (name, _) in routes.map_err(failed)? {
        let name = name.strip_prefix("*.").unwrap_or(&name);
        if !names.iter().any(|suffix| {
            name == suffix
                || name
                    .strip_suffix(suffix)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        }) {
            names.insert(name.to_owned());
        }
    }
    Ok(names.into_iter().collect::<Vec<_>>().join(","))
}

pub async fn for_node(node: &str, domain: &str) -> Result<NodePki, Error> {
    let domain = node_domains(node, domain).await?;
    let domain = domain.as_str();
    let root = root().await?;
    let root_sha256 = sha256_der(&der_of(&root.certificate)?);
    let now = Utc::now();
    let stored = db::pki::intermediate(node).await.map_err(failed)?;
    match stored {
        Some(i) if current(&i, &root_sha256, domain, now) => Ok(NodePki {
            root: root.certificate,
            intermediate: i.certificate,
            key: Zeroizing::new(i.key.into_inner()),
        }),
        _ => {
            let (pki, record) = fresh(&root, node, domain, now).await?;
            db::pki::put_intermediate(&record).await.map_err(failed)?;
            Ok(pki)
        }
    }
}

/// A new intermediate for `node` under `root`: what the node gets, and the record to store once it should serve.
async fn fresh(
    root: &Authority,
    node: &str,
    domain: &str,
    now: DateTime<Utc>,
) -> Result<(NodePki, db::pki::Intermediate), Error> {
    let issued = issue(root, node, domain, now)?;
    let record = db::pki::Intermediate {
        node: node.to_owned(),
        certificate: issued.certificate.clone(),
        key: store(&issued.key).await?,
        root_sha256: issued.root_sha256,
        domain: domain.to_owned(),
        not_after: issued.not_after,
    };
    let pki = NodePki {
        root: root.certificate.clone(),
        intermediate: issued.certificate,
        key: issued.key,
    };
    Ok((pki, record))
}

/// When the Hub renews an intermediate that ends at `not_after`.
pub fn renew_at(not_after: DateTime<Utc>) -> DateTime<Utc> {
    not_after - TimeDelta::days(RENEW_DAYS)
}

/// What a renewal of a node's stored intermediate finds at `now`.
pub enum Renewal {
    /// The node holds no intermediate, or it has more than [`RENEW_DAYS`] days left.
    NotDue,
    /// A new intermediate under the same root and domain. Store the record only once the node took it, so a node that
    /// never got it stays due.
    Due(NodePki, Box<db::pki::Intermediate>),
    /// The root or the domain changed since the intermediate was issued. The node's Instance images and names follow
    /// the root and the domain, so only a converge moves it.
    Moved,
}

/// The renewal of `node`'s intermediate at `now` ([`Renewal`]).
pub async fn renewal(node: &str, domain: &str, now: DateTime<Utc>) -> Result<Renewal, Error> {
    let Some(stored) = db::pki::intermediate(node).await.map_err(failed)? else {
        return Ok(Renewal::NotDue);
    };
    let root = root().await?;
    if stored.root_sha256 != sha256_der(&der_of(&root.certificate)?)
        || !stored.domain.split(',').any(|name| name == domain)
    {
        return Ok(Renewal::Moved);
    }
    if renew_at(stored.not_after) > now {
        return Ok(Renewal::NotDue);
    }
    let names = node_domains(node, domain).await?;
    let (pki, record) = fresh(&root, node, &names, now).await?;
    Ok(Renewal::Due(pki, Box::new(record)))
}

/// Has the CA of `node` cover the private Route name `name`, so that a client which trusts the Fleet Root CA accepts what the node
/// presents for it. A CA from before the Route does not permit the name. Does nothing when it does already, or when the node waits
/// for a converge with another root.
///
/// # Errors
///
/// When the node does not take the new CA. Its record then stays as it was.
pub async fn cover(
    state: &crate::AppState,
    node: &str,
    name: &str,
) -> Result<(), crate::operations::JobError> {
    let reissued = async {
        let Some(stored) = db::pki::intermediate(node).await.map_err(failed)? else {
            return Ok(None);
        };
        let root = root().await?;
        let covered = stored.domain.split(',').any(|permitted| {
            name.strip_suffix(permitted)
                .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('.'))
        });
        if covered || stored.root_sha256 != sha256_der(&der_of(&root.certificate)?) {
            return Ok(None);
        }
        let names = node_domains(node, &state.domain_suffix).await?;
        fresh(&root, node, &names, Utc::now()).await.map(Some)
    };
    let failed = |error: Error| crate::operations::JobError::coded("pki.reissue_failed", error);
    let Some((pki, record)) = reissued.await.map_err(failed)? else {
        return Ok(());
    };
    let params = serde_json::json!({ "pki": pki });
    crate::operations::send_action(state, node, orbit_proto::action::PKI_RENEW, params).await?;
    let stored = db::pki::put_intermediate(&record).await;
    stored.map_err(|error| failed(Error::Failed(error.to_string())))
}

/// The roles that run the node's Caddy: a node holding one gets the PKI.
pub const SERVING_ROLES: [&str; 5] = ["app-dev", "app-prod", "ingress", "websocket", "mail-dev"];

/// [`for_node`] when `roles` holds a [`SERVING_ROLES`] role, else `None`: a node without a Caddy holds no CA key.
pub async fn for_roles<'a>(
    node: &str,
    mut roles: impl Iterator<Item = &'a str>,
    domain: &str,
) -> Result<Option<NodePki>, String> {
    if !roles.any(|r| SERVING_ROLES.contains(&r)) {
        return Ok(None);
    }
    for_node(node, domain)
        .await
        .map(Some)
        .map_err(|e| e.to_string())
}

/// Tests: the digest `node` reports once it holds its PKI for the test domain `orbit`.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn reported(node: &str) -> Option<String> {
    Some(
        for_node(node, "orbit")
            .await
            .expect("issue the fixture node intermediate")
            .digest(),
    )
}

#[cfg(test)]
#[path = "pki_tests.rs"]
mod tests;
