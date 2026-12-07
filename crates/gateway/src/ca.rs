//! The Orbit root CA: the Gateway keeps the running Orbit's root certificate and its private key (encrypted with
//! `APP_KEY`), and signs the certificate requests nodes make for the domains they serve. A node never receives a
//! private key; the CA key never leaves this process.
//!
//! Ported from Orbit's `OrbitRootCa::pairIsValid` (an RSA 4096 key that matches a current CA:TRUE certificate),
//! `GatewayLeafCertificateSigner::sign` (an RSA 2048 request for exactly the admitted domain, signed with `openssl`)
//! and `OrbitLeafCertificate` (397 days; serverAuth; SAN exactly `DNS:<domain>`). Orbit reads the key from
//! `<orbit home>/ca/root.key`; here it lives in the `certificate_authority` table and reaches `openssl` only on its
//! standard input, never in an argument, a file or a log line.
//!
//! `orbit-gateway ca:import <certificate.pem> < <key.pem>` loads the pair once, with the key on standard input.

use std::{io::Read as _, path::PathBuf, process::Stdio, time::Duration};

use chrono::{DateTime, Utc};
use tokio::io::AsyncWriteExt;

use crate::db::{self, Encrypted};

/// How long a leaf the Orbit root signs stays valid (Orbit's `OrbitLeafCertificate::ValidityDays`).
pub const LEAF_VALIDITY_DAYS: i64 = 397;

/// The error codes of the signer, as Orbit's.
pub mod code {
    pub const UNAVAILABLE: &str = "certificate.signer_unavailable";
    pub const REQUEST_INVALID: &str = "certificate.request_invalid";
    pub const SIGN_FAILED: &str = "certificate.sign_failed";
}

const OPENSSL_TIMEOUT: Duration = Duration::from_secs(10);
const PEM_LIMIT: usize = 64 * 1024;

/// The output of one `openssl` run. Its stderr is kept out of errors: it may name input it could not read.
struct Run {
    ok: bool,
    stdout: String,
}

/// Runs `openssl` with `stdin` as its standard input.
async fn openssl(args: &[&str], stdin: &[u8]) -> Result<Run, String> {
    let mut child = tokio::process::Command::new("openssl")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("run openssl: {e}"))?;
    let mut input = child.stdin.take().ok_or("openssl has no stdin")?;
    let stdin = stdin.to_vec();
    let writer = tokio::spawn(async move {
        // A run that stops reading early closes the pipe; its exit status tells what happened.
        let _ = input.write_all(&stdin).await;
    });
    let out = tokio::time::timeout(OPENSSL_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| "openssl did not finish in 10 s".to_string())?
        .map_err(|e| format!("run openssl: {e}"))?;
    let _ = writer.await;
    Ok(Run {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
    })
}

/// Whether `pem` is exactly one PEM block of `label`, as Orbit's request check reads it.
fn one_block(pem: &str, labels: &[&str]) -> bool {
    let pem = pem.trim();
    labels.iter().any(|label| {
        let begin = format!("-----BEGIN {label}-----");
        let end = format!("-----END {label}-----");
        pem.len() <= PEM_LIMIT
            && pem.starts_with(&begin)
            && pem.ends_with(&end)
            && pem.matches("-----BEGIN ").count() == 1
            && pem[begin.len()..pem.len() - end.len()]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=\r\n".contains(&b))
    })
}

/// The SHA-256 fingerprint of a certificate (of its DER bytes), lowercase hex without colons.
async fn fingerprint(certificate: &str) -> Result<String, String> {
    let out = openssl(
        &["x509", "-noout", "-fingerprint", "-sha256"],
        certificate.as_bytes(),
    )
    .await?;
    out.stdout
        .trim()
        .split_once('=')
        .map(|(_, hex)| hex.replace(':', "").to_ascii_lowercase())
        .filter(|hex| out.ok && hex.len() == 64)
        .ok_or_else(|| "the root certificate is not a certificate".to_string())
}

/// The lines of `openssl x509 -noout -text`, trimmed.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().map(str::trim)
}

/// Orbit's root rule on the text of `openssl x509 -noout -text`: an RSA 4096 key and `CA:TRUE`.
fn root_text_ok(text: &str) -> bool {
    lines(text).any(|l| l == "Public Key Algorithm: rsaEncryption")
        && lines(text).any(|l| l == "Public-Key: (4096 bit)")
        && lines(text).zip(lines(text).skip(1)).any(|(label, value)| {
            label.starts_with("X509v3 Basic Constraints:") && value.contains("CA:TRUE")
        })
}

/// Checks a root pair as Orbit's `OrbitRootCa::pairIsValid`: an RSA 4096 private key that matches a CA:TRUE
/// certificate valid now. Answers the certificate's SHA-256 fingerprint.
pub async fn check_pair(certificate: &str, key: &str) -> Result<String, String> {
    if !one_block(certificate, &["CERTIFICATE"]) {
        return Err("the root certificate must be one PEM CERTIFICATE block".into());
    }
    if !one_block(key, &["PRIVATE KEY", "RSA PRIVATE KEY"]) {
        return Err("the root key must be one unencrypted PEM private key".into());
    }
    let text = openssl(&["x509", "-noout", "-text"], certificate.as_bytes()).await?;
    if !text.ok || !root_text_ok(&text.stdout) {
        return Err("the root certificate must be an RSA 4096 CA:TRUE certificate".into());
    }
    let current = openssl(
        &["x509", "-noout", "-checkend", "0"],
        certificate.as_bytes(),
    )
    .await?;
    let started = openssl(
        &["x509", "-noout", "-startdate", "-dateopt", "iso_8601"],
        certificate.as_bytes(),
    )
    .await?;
    let not_before = started
        .stdout
        .trim()
        .strip_prefix("notBefore=")
        .and_then(parse_openssl_time);
    if !current.ok || not_before.is_none_or(|t| t > Utc::now()) {
        return Err("the root certificate is not valid now".into());
    }
    let ours = openssl(&["x509", "-noout", "-pubkey"], certificate.as_bytes()).await?;
    let theirs = openssl(&["pkey", "-pubout"], key.as_bytes()).await?;
    if !ours.ok || !theirs.ok || ours.stdout.trim() != theirs.stdout.trim() {
        return Err("the root key does not match the root certificate".into());
    }
    fingerprint(certificate).await
}

/// `2026-12-07 10:00:00Z`, as `-dateopt iso_8601` prints it.
fn parse_openssl_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_str(&s.trim().replace('Z', "+00:00"), "%F %T%:z")
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// The stored root: its certificate, which is public, and its key.
pub struct Authority {
    pub certificate: String,
    key: Encrypted<String>,
}

/// The stored root, if one was imported.
pub async fn load() -> db::Result<Option<Authority>> {
    Ok(db::clusters::authority()
        .await?
        .map(|(certificate, key)| Authority { certificate, key }))
}

/// The root certificate PEM, which nodes trust; None before an import.
pub async fn root_certificate() -> db::Result<Option<String>> {
    Ok(db::clusters::authority().await?.map(|(c, _)| c))
}

/// Stores a checked pair. Refuses to replace a different root unless `replace`: every node and machine trusts it.
pub async fn store(certificate: &str, key: &str, replace: bool) -> Result<String, String> {
    let sha256 = check_pair(certificate, key).await?;
    let current = db::clusters::authority_sha256()
        .await
        .map_err(|e| e.to_string())?;
    if current.as_deref().is_some_and(|c| c != sha256) && !replace {
        return Err(
            "another root CA is stored; every node trusts it. Pass --replace to change it".into(),
        );
    }
    let key = db::encrypt(key.to_owned())
        .await
        .map_err(|e| e.to_string())?;
    db::clusters::set_authority(certificate.trim(), &key, &sha256, Utc::now())
        .await
        .map_err(|e| e.to_string())?;
    Ok(sha256)
}

/// A leaf the root signed, with its expiry.
#[derive(Debug, Clone)]
pub struct Leaf {
    pub certificate: String,
    pub not_after: DateTime<Utc>,
}

/// The parts of a certificate request Orbit's signer checks, from `openssl req -noout -text -verify`: an RSA 2048 key,
/// and either Orbit's form (`CN=Orbit` with exactly the one name `DNS:<domain>`) or the older form (`CN=<domain>` with
/// no other name).
fn request_ok(text: &str, domain: &str) -> bool {
    let subject = lines(text)
        .find_map(|l| l.strip_prefix("Subject:"))
        .map(|s| s.trim().replace(" = ", "="));
    let rsa = lines(text).any(|l| l == "Public Key Algorithm: rsaEncryption")
        && lines(text).any(|l| l == "Public-Key: (2048 bit)");
    let names: Vec<&str> = lines(text)
        .zip(lines(text).skip(1))
        .filter(|(label, _)| label.starts_with("X509v3 Subject Alternative Name:"))
        .map(|(_, value)| value)
        .collect();
    let only_domain = |names: &[&str]| names == [format!("DNS:{domain}").as_str()];
    let form_ok = match subject.as_deref() {
        Some("CN=Orbit") => only_domain(&names),
        Some(s) if s == format!("CN={domain}") => names.is_empty() || only_domain(&names),
        _ => false,
    };
    rsa && form_ok
}

/// Signs a node's certificate request for `domain` with the Orbit root: the request must be an RSA 2048 request for
/// that domain alone; the leaf names exactly `DNS:<domain>` from the Gateway's own record, not from the request.
pub async fn sign(authority: &Authority, domain: &str, request: &str) -> Result<Leaf, String> {
    let invalid = |why: &str| {
        format!(
            "{}: the request for {domain} must be an RSA 2048 request for that domain only ({why})",
            code::REQUEST_INVALID
        )
    };
    if !one_block(request, &["CERTIFICATE REQUEST", "NEW CERTIFICATE REQUEST"]) {
        return Err(invalid("not one PEM request"));
    }
    let text = openssl(&["req", "-noout", "-text", "-verify"], request.as_bytes()).await?;
    if !text.ok || !request_ok(&text.stdout, domain) {
        return Err(invalid("subject, key or names differ"));
    }
    let key = authority.key.clone().into_inner();
    let folder = tempfile::tempdir().map_err(|e| format!("{}: {e}", code::SIGN_FAILED))?;
    let path = |name: &str| folder.path().join(name);
    let policy = format!(
        "[leaf]\nbasicConstraints = critical,CA:FALSE\nkeyUsage = critical,digitalSignature,keyEncipherment\n\
         extendedKeyUsage = serverAuth\nsubjectAltName = DNS:{domain}\n"
    );
    for (name, body) in [
        ("root.pem", authority.certificate.as_str()),
        ("request.pem", request),
        ("policy.cnf", policy.as_str()),
    ] {
        std::fs::write(path(name), body).map_err(|e| format!("{}: {e}", code::SIGN_FAILED))?;
    }
    let serial = format!("0x{}", uuid::Uuid::new_v4().simple());
    let days = LEAF_VALIDITY_DAYS.to_string();
    let file = |name: &str| path(name).to_string_lossy().into_owned();
    let (request_file, root_file, policy_file) =
        (file("request.pem"), file("root.pem"), file("policy.cnf"));
    let signed = openssl(
        &[
            "x509",
            "-req",
            "-in",
            &request_file,
            "-CA",
            &root_file,
            "-CAkey",
            "/dev/stdin",
            "-days",
            &days,
            "-sha256",
            "-set_serial",
            &serial,
            "-extfile",
            &policy_file,
            "-extensions",
            "leaf",
        ],
        key.as_bytes(),
    )
    .await?;
    if !signed.ok || !one_block(&signed.stdout, &["CERTIFICATE"]) {
        return Err(format!(
            "{}: the request for {domain} could not be signed",
            code::SIGN_FAILED
        ));
    }
    let end = openssl(
        &["x509", "-noout", "-enddate", "-dateopt", "iso_8601"],
        signed.stdout.as_bytes(),
    )
    .await?;
    let not_after = end
        .stdout
        .trim()
        .strip_prefix("notAfter=")
        .and_then(parse_openssl_time)
        .ok_or_else(|| format!("{}: the leaf has no expiry", code::SIGN_FAILED))?;
    Ok(Leaf {
        certificate: signed.stdout.trim().to_owned() + "\n",
        not_after,
    })
}

/// `orbit-gateway ca:import <certificate.pem> [--replace]`: loads the Orbit root CA, the certificate from the file and the
/// private key from standard input, so the key is never in an argument or a log. The key is stored encrypted with
/// `APP_KEY`. Answers the certificate's SHA-256 fingerprint.
pub async fn import(args: &[String]) -> Result<String, String> {
    let usage = "usage: orbit-gateway ca:import <certificate.pem> [--replace] < <key.pem>";
    let (mut path, mut replace) = (None, false);
    for a in args {
        match a.as_str() {
            "--replace" => replace = true,
            a if a.starts_with('-') || path.is_some() => return Err(usage.into()),
            a => path = Some(PathBuf::from(a)),
        }
    }
    let path = path.ok_or(usage)?;
    let pem =
        std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let mut key = String::new();
    std::io::stdin()
        .take(PEM_LIMIT as u64)
        .read_to_string(&mut key)
        .map_err(|e| format!("read the key from standard input: {e}"))?;
    store(&pem, &key, replace).await
}

#[cfg(test)]
pub(crate) mod testing {
    //! A throwaway root and node requests, made with `openssl` as the node and the Orbit root are.

    /// A fresh RSA 4096 root: (certificate, key).
    pub fn root() -> (String, String) {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("root.key");
        let cert = dir.path().join("root.pem");
        let ok = std::process::Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:4096",
                "-nodes",
                "-days",
                "30",
                "-subj",
                "/CN=Orbit Test Root",
            ])
            .arg("-keyout")
            .arg(&key)
            .arg("-out")
            .arg(&cert)
            .args(["-addext", "basicConstraints=critical,CA:TRUE"])
            .output()
            .unwrap();
        assert!(
            ok.status.success(),
            "{}",
            String::from_utf8_lossy(&ok.stderr)
        );
        (
            std::fs::read_to_string(cert).unwrap(),
            std::fs::read_to_string(key).unwrap(),
        )
    }

    /// A request as the agent's `tls.certificate_request` makes it: RSA `bits`, `/CN=<cn>`, SAN `DNS:<san>`.
    pub fn request(cn: &str, san: &str, bits: u32) -> String {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key.pem");
        let out = std::process::Command::new("openssl")
            .args([
                "req",
                "-new",
                "-newkey",
                &format!("rsa:{bits}"),
                "-nodes",
                "-subj",
                &format!("/CN={cn}"),
            ])
            .args(["-addext", &format!("subjectAltName=DNS:{san}")])
            .arg("-keyout")
            .arg(&key)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::Application;

    #[test]
    fn requests_and_roots_are_single_pem_blocks() {
        let block =
            "-----BEGIN CERTIFICATE REQUEST-----\nQUJD\n-----END CERTIFICATE REQUEST-----\n";
        assert!(one_block(block, &["CERTIFICATE REQUEST"]));
        assert!(!one_block(
            &format!("{block}{block}"),
            &["CERTIFICATE REQUEST"]
        ));
        assert!(!one_block(
            "-----BEGIN CERTIFICATE REQUEST-----\nQU$D\n-----END CERTIFICATE REQUEST-----",
            &["CERTIFICATE REQUEST"]
        ));
        assert!(!one_block(block, &["CERTIFICATE"]));
    }

    #[tokio::test]
    async fn import_takes_one_certificate_path_and_never_a_key_argument() {
        for args in [
            &[][..],
            &["a.pem".to_owned(), "b.pem".to_owned()],
            &["--key=x".to_owned()],
        ] {
            assert!(
                import(args).await.unwrap_err().starts_with("usage:"),
                "{args:?}"
            );
        }
    }

    #[test]
    fn openssl_times_parse() {
        assert_eq!(
            parse_openssl_time("2027-01-08 10:00:00Z")
                .unwrap()
                .to_rfc3339(),
            "2027-01-08T10:00:00+00:00"
        );
        assert!(parse_openssl_time("Jan  8 10:00:00 2027 GMT").is_none());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn the_root_is_stored_encrypted_and_signs_only_the_admitted_domain(_app: Application) {
        let (certificate, key) = testing::root();
        assert!(load().await.unwrap().is_none());
        // A key that does not match is refused, and so is a CA certificate given as the key.
        let (_, other_key) = testing::root();
        assert!(store(&certificate, &other_key, false).await.is_err());
        assert!(store(&certificate, &certificate, false).await.is_err());
        let sha256 = store(&certificate, &key, false).await.unwrap();
        assert_eq!(sha256.len(), 64);
        // The key is never plain text in the database.
        let raw: String = db::sql("SELECT private_key FROM certificate_authority")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert!(!raw.contains("PRIVATE KEY"), "{raw}");
        // Another root replaces it only when asked.
        let (other, other_key) = testing::root();
        assert!(
            store(&other, &other_key, false)
                .await
                .unwrap_err()
                .contains("--replace")
        );
        assert_eq!(
            root_certificate().await.unwrap().unwrap(),
            certificate.trim()
        );

        let authority = load().await.unwrap().unwrap();
        let leaf = sign(
            &authority,
            "shop.test",
            &testing::request("shop.test", "shop.test", 2048),
        )
        .await
        .unwrap();
        let days = (leaf.not_after - Utc::now()).num_days();
        assert!(
            (LEAF_VALIDITY_DAYS - 1..=LEAF_VALIDITY_DAYS).contains(&days),
            "{days}"
        );
        let text = std::process::Command::new("openssl")
            .args([
                "x509",
                "-noout",
                "-ext",
                "subjectAltName,basicConstraints,extendedKeyUsage",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write;
                c.stdin
                    .take()
                    .unwrap()
                    .write_all(leaf.certificate.as_bytes())?;
                c.wait_with_output()
            })
            .unwrap();
        let text = String::from_utf8(text.stdout).unwrap();
        assert!(
            text.contains("DNS:shop.test")
                && text.contains("CA:FALSE")
                && text.contains("TLS Web Server Authentication"),
            "{text}"
        );
        // Orbit's newer request form names the domain only as its subject name.
        sign(
            &authority,
            "shop.test",
            &testing::request("Orbit", "shop.test", 2048),
        )
        .await
        .unwrap();
        // The wildcard of the old Orbit's names is one domain too.
        sign(
            &authority,
            "*.old.test",
            &testing::request("*.old.test", "*.old.test", 2048),
        )
        .await
        .unwrap();
        // A request for another name, with another name beside it, or with a small key is refused.
        for (cn, san, bits) in [
            ("evil.test", "evil.test", 2048),
            ("shop.test", "evil.test", 2048),
            ("shop.test", "shop.test", 1024),
        ] {
            let err = sign(&authority, "shop.test", &testing::request(cn, san, bits))
                .await
                .unwrap_err();
            assert!(err.starts_with(code::REQUEST_INVALID), "{err}");
        }
    }
}
