//! Incus server configuration (`core.https_address`) and client certificate trust store primitives
//! over the local Unix socket.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::time::Instant;

use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::CertificateDer;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::api::{Answer, API_FAILED};
use crate::{plain, resources, Failure, Local};

/// Server TLS identity and HTTPS listener address reported by `GET /1.0`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    /// Configured `core.https_address`, or `None` when unset or empty.
    pub https_address: Option<String>,
    /// Server TLS certificate in PEM format (`environment.certificate`).
    pub certificate_pem: String,
    /// Lowercase SHA-256 hex fingerprint of the server certificate
    /// (`environment.certificate_fingerprint`).
    pub certificate_fingerprint: String,
}

#[derive(Deserialize)]
struct TrustedCertificate {
    fingerprint: String,
    #[serde(default)]
    name: String,
    #[serde(rename = "type", default)]
    cert_type: String,
    #[serde(default)]
    restricted: bool,
    #[serde(default)]
    projects: Option<Vec<String>>,
}

/// Computes the lowercase 64-character SHA-256 hex fingerprint of a single PEM-encoded X.509
/// certificate, matching Incus's certificate fingerprint format.
///
/// # Errors
///
/// Returns `incus.input_invalid` when `cert_pem` does not contain exactly one valid PEM-encoded
/// X.509 certificate.
pub fn certificate_fingerprint_pem(cert_pem: &str) -> Result<String, Failure> {
    let mut certs = CertificateDer::pem_slice_iter(cert_pem.as_bytes());
    let first = certs
        .next()
        .ok_or_else(|| {
            Failure::new(
                "incus.input_invalid",
                "certificate PEM contains no certificate block",
            )
        })?
        .map_err(|error| {
            Failure::new(
                "incus.input_invalid",
                format!("certificate PEM is invalid: {error}"),
            )
        })?;
    if certs.next().is_some() {
        return Err(Failure::new(
            "incus.input_invalid",
            "certificate PEM must contain exactly one certificate",
        ));
    }
    let digest = Sha256::digest(first.as_ref());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

impl Local {
    /// Reads the local Incus daemon's `core.https_address` configuration and server TLS identity
    /// via `GET /1.0`.
    ///
    /// # Errors
    ///
    /// Returns `incus.api_failed` if `GET /1.0` fails or omits the server certificate metadata, or
    /// `incus.operation_timeout` past `deadline`.
    pub fn server_info(&self, deadline: Instant) -> Result<ServerInfo, Failure> {
        let (metadata, _) = self
            .server
            .until(deadline)
            .get("/1.0")?
            .ok_or_else(|| Failure::new(API_FAILED, "GET /1.0: not found"))?;
        let https_address = metadata["config"]["core.https_address"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let certificate_pem = metadata["environment"]["certificate"]
            .as_str()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| Failure::new(API_FAILED, "GET /1.0: missing environment.certificate"))?;
        let certificate_fingerprint = metadata["environment"]["certificate_fingerprint"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase)
            .ok_or_else(|| {
                Failure::new(
                    API_FAILED,
                    "GET /1.0: missing environment.certificate_fingerprint",
                )
            })?;
        Ok(ServerInfo {
            https_address,
            certificate_pem,
            certificate_fingerprint,
        })
    }

    /// Sets `core.https_address` on the local Incus daemon via `PATCH /1.0`.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` when `address` is empty or contains whitespace/control
    /// characters, `incus.api_failed` if Incus refuses the update, or `incus.operation_timeout`
    /// past `deadline`.
    pub fn server_set_https_address(
        &self,
        address: &str,
        deadline: Instant,
    ) -> Result<(), Failure> {
        if !plain(address)
            || address
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(Failure::new(
                "incus.input_invalid",
                "core.https_address must be a non-empty address without whitespace",
            ));
        }
        let server = self.server.until(deadline);
        let (_, etag) = server
            .get("/1.0")?
            .ok_or_else(|| Failure::new(API_FAILED, "GET /1.0: not found"))?;
        let body = json!({"config": {"core.https_address": address}});
        server.change("PATCH", "/1.0", Some(&body), etag.as_deref())
    }

    /// Ensures a restricted `client` certificate is present in Incus's trust store for `projects`,
    /// returning its lowercase SHA-256 hex fingerprint.
    ///
    /// - If the certificate is already trusted with `type == "client"`, matching `name`,
    ///   `restricted == true`, and the exact `projects` set, performs zero writes.
    /// - If present as `type == "client"` with differing `name`, `restricted`, or `projects`,
    ///   updates it in place via `PUT /1.0/certificates/{fingerprint}` with `If-Match`.
    /// - If present with another `type` (which Incus forbids changing on `PUT`), deletes and
    ///   re-adds it via `POST /1.0/certificates`.
    /// - If absent, adds it via `POST /1.0/certificates`.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` for an invalid `name`, `cert_pem`, or project name;
    /// `incus.api_failed` if Incus refuses a trust store call; or `incus.operation_timeout` past
    /// `deadline`.
    pub fn trust_certificate_ensure(
        &self,
        name: &str,
        cert_pem: &str,
        projects: &[&str],
        deadline: Instant,
    ) -> Result<String, Failure> {
        if !plain(name) || name.len() > 255 || name.chars().any(char::is_control) {
            return Err(Failure::new(
                "incus.input_invalid",
                "certificate trust name must be a non-empty plain string",
            ));
        }
        resources(projects)?;
        let fingerprint = certificate_fingerprint_pem(cert_pem)?;
        let desired_set: BTreeSet<&str> = projects.iter().copied().collect();
        let desired_list: Vec<&str> = desired_set.iter().copied().collect();

        let entries: Vec<TrustedCertificate> =
            self.query("/1.0/certificates?recursion=1", deadline)?;
        if let Some(existing) = entries
            .iter()
            .find(|entry| entry.fingerprint.eq_ignore_ascii_case(&fingerprint))
        {
            let existing_set: BTreeSet<&str> = existing
                .projects
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(String::as_str)
                .collect();
            if existing.cert_type == "client"
                && existing.restricted
                && existing.name == name
                && existing_set == desired_set
            {
                return Ok(fingerprint);
            }
            if existing.cert_type == "client" {
                let path = format!("/1.0/certificates/{fingerprint}");
                let server = self.server.until(deadline);
                let (_, etag) = server.get(&path)?.ok_or_else(|| {
                    Failure::new(
                        API_FAILED,
                        format!("GET {path}: certificate disappeared before update"),
                    )
                })?;
                let body = json!({
                    "name": name,
                    "type": "client",
                    "certificate": cert_pem,
                    "restricted": true,
                    "projects": desired_list,
                });
                server.change("PUT", &path, Some(&body), etag.as_deref())?;
                return Ok(fingerprint);
            }
            self.trust_certificate_delete(&fingerprint, deadline)?;
        }

        let body: Value = json!({
            "type": "client",
            "name": name,
            "certificate": cert_pem,
            "restricted": true,
            "projects": desired_list,
        });
        self.server
            .until(deadline)
            .change("POST", "/1.0/certificates", Some(&body), None)?;
        Ok(fingerprint)
    }

    /// Removes a certificate from Incus's trust store by SHA-256 fingerprint. Absence (404) is
    /// treated as success.
    ///
    /// # Errors
    ///
    /// Returns `incus.input_invalid` when `fingerprint` is not 64 hex characters,
    /// `incus.api_failed` if Incus refuses the delete, or `incus.operation_timeout` past
    /// `deadline`.
    pub fn trust_certificate_delete(
        &self,
        fingerprint: &str,
        deadline: Instant,
    ) -> Result<(), Failure> {
        if fingerprint.len() != 64 || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(Failure::new(
                "incus.input_invalid",
                "certificate fingerprint must be 64 hex characters",
            ));
        }
        let fp = fingerprint.to_ascii_lowercase();
        let path = format!("/1.0/certificates/{fp}");
        let server = self.server.until(deadline);
        match server.request("DELETE", &path, None)? {
            Answer::Sync(_) | Answer::Error(404, _) => Ok(()),
            Answer::Async(operation) => server.wait(&operation),
            Answer::Error(code, error) => Err(Failure::new(
                API_FAILED,
                format!("DELETE {path}: {code} {error}"),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, PKCS_ECDSA_P256_SHA256};

    use super::*;
    use crate::fake::Fake;

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    fn test_cert_pem(cn: &str) -> (String, String) {
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::new(vec![cn.to_owned()]).unwrap();
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let cert = params.self_signed(&key).unwrap();
        let pem = cert.pem();
        let fp = certificate_fingerprint_pem(&pem).unwrap();
        (pem, fp)
    }

    #[test]
    fn server_info_and_set_https_address_round_trip() {
        let fake = Fake::new();
        let (server_pem, server_fp) = test_cert_pem("incus-web");
        fake.insert(
            "/1.0",
            json!({
                "config": {},
                "environment": {
                    "certificate": server_pem,
                    "certificate_fingerprint": server_fp.to_uppercase(),
                }
            }),
        );
        let local = Local::at(&fake.socket());

        let initial = local.server_info(deadline()).unwrap();
        assert_eq!(initial.https_address, None);
        assert_eq!(initial.certificate_pem, server_pem);
        assert_eq!(initial.certificate_fingerprint, server_fp);

        local
            .server_set_https_address("10.44.0.12:8444", deadline())
            .unwrap();
        let updated = local.server_info(deadline()).unwrap();
        assert_eq!(updated.https_address.as_deref(), Some("10.44.0.12:8444"));

        let err = local
            .server_set_https_address("10.44.0.12:8444 ", deadline())
            .unwrap_err();
        assert_eq!(err.code, "incus.input_invalid");
    }

    #[test]
    fn trust_certificate_ensure_is_idempotent_and_converges_projects_and_type() {
        let fake = Fake::new();
        let (client_pem, expected_fp) = test_cert_pem("orbit-peer-worker-1");
        let local = Local::at(&fake.socket());

        // Absent -> POST /1.0/certificates
        let fp = local
            .trust_certificate_ensure(
                "orbit-peer-worker-1",
                &client_pem,
                &["orbit-releases"],
                deadline(),
            )
            .unwrap();
        assert_eq!(fp, expected_fp);
        let stored = fake
            .doc(&format!("/1.0/certificates/{expected_fp}"))
            .expect("cert stored");
        assert_eq!(stored["name"], "orbit-peer-worker-1");
        assert_eq!(stored["type"], "client");
        assert_eq!(stored["restricted"], true);
        assert_eq!(stored["projects"], json!(["orbit-releases"]));

        // Repeat -> idempotent (0 writes)
        let before = fake.calls().len();
        let fp2 = local
            .trust_certificate_ensure(
                "orbit-peer-worker-1",
                &client_pem,
                &["orbit-releases"],
                deadline(),
            )
            .unwrap();
        assert_eq!(fp2, expected_fp);
        let calls = fake.calls();
        let repeat_calls = &calls[before..];
        assert_eq!(repeat_calls.len(), 1);
        assert_eq!(repeat_calls[0].method, "GET");

        // Changed projects -> PUT /1.0/certificates/{fp} with If-Match
        let before = fake.calls().len();
        local
            .trust_certificate_ensure(
                "orbit-peer-worker-1",
                &client_pem,
                &["orbit-releases", "orbit-staging"],
                deadline(),
            )
            .unwrap();
        let calls = fake.calls();
        let update_calls = &calls[before..];
        assert!(
            update_calls
                .iter()
                .any(|call| call.method == "PUT" && call.if_match.is_some()),
            "{update_calls:?}"
        );
        let stored = fake
            .doc(&format!("/1.0/certificates/{expected_fp}"))
            .unwrap();
        assert_eq!(
            stored["projects"],
            json!(["orbit-releases", "orbit-staging"])
        );

        // Existing cert with non-client type -> DELETE then POST
        fake.insert(
            &format!("/1.0/certificates/{expected_fp}"),
            json!({
                "fingerprint": expected_fp,
                "name": "orbit-peer-worker-1",
                "type": "metrics",
                "restricted": false,
                "projects": [],
                "certificate": client_pem,
            }),
        );
        let before = fake.calls().len();
        local
            .trust_certificate_ensure(
                "orbit-peer-worker-1",
                &client_pem,
                &["orbit-releases"],
                deadline(),
            )
            .unwrap();
        let calls = fake.calls();
        let replace_calls: Vec<&str> = calls[before..].iter().map(|c| c.method.as_str()).collect();
        assert_eq!(replace_calls, ["GET", "DELETE", "POST"]);
        let stored = fake
            .doc(&format!("/1.0/certificates/{expected_fp}"))
            .unwrap();
        assert_eq!(stored["type"], "client");
        assert_eq!(stored["restricted"], true);
        assert_eq!(stored["projects"], json!(["orbit-releases"]));

        // Delete present -> Ok, delete missing -> Ok (404 ignored)
        local
            .trust_certificate_delete(&expected_fp, deadline())
            .unwrap();
        assert!(fake
            .doc(&format!("/1.0/certificates/{expected_fp}"))
            .is_none());
        local
            .trust_certificate_delete(&expected_fp, deadline())
            .unwrap();
    }

    #[test]
    fn trust_helpers_reject_invalid_inputs_before_connecting() {
        let fake = Fake::new();
        let local = Local::at(&fake.socket());
        let (pem, _) = test_cert_pem("ok");

        assert_eq!(
            local
                .trust_certificate_ensure(" ", &pem, &["orbit-releases"], deadline())
                .unwrap_err()
                .code,
            "incus.input_invalid"
        );
        assert_eq!(
            local
                .trust_certificate_ensure("ok", "not-pem", &["orbit-releases"], deadline())
                .unwrap_err()
                .code,
            "incus.input_invalid"
        );
        assert_eq!(
            local
                .trust_certificate_ensure(
                    "ok",
                    &format!("{pem}{pem}"),
                    &["orbit-releases"],
                    deadline()
                )
                .unwrap_err()
                .code,
            "incus.input_invalid"
        );
        assert_eq!(
            local
                .trust_certificate_ensure("ok", &pem, &["bad/project"], deadline())
                .unwrap_err()
                .code,
            "incus.input_invalid"
        );
        assert_eq!(
            local
                .trust_certificate_delete("not-a-fingerprint", deadline())
                .unwrap_err()
                .code,
            "incus.input_invalid"
        );
        assert_eq!(fake.calls(), Vec::<crate::fake::Call>::new());
    }
}
