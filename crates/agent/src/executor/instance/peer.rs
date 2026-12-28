//! Incus peer-to-peer mTLS identity and trust-store actions for split production deployments.
//!
//! - `incus.peer_client_identity`: idempotently generates or loads this node's ECDSA P-256 client
//!   certificate and key under `<state>/incus-peer/{client.crt,client.key}` (`0700` dir, `0600`
//!   key, `0644` cert) and returns only the public certificate PEM and SHA-256 fingerprint.
//! - `incus.peer_trust_ensure`: binds the local Incus HTTPS listener on a non-Caddy address,
//!   lets the peer in to that address for a fixed time ([`INCUS_PEER_GRANT`]), trusts the peer's client certificate restricted to the node's production release project, and
//!   returns the server's HTTPS address, PEM certificate, and SHA-256 fingerprint.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use chrono::Utc;
use orbit_host::FileMode;
use orbit_incus::{Local, certificate_fingerprint_pem};
use orbit_proto::ActionError;
use orbit_proto::production::INCUS_PEER_GRANT;
use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256,
};
use rustls::pki_types::PrivateKeyDer;
use rustls::pki_types::pem::PemObject as _;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::Context;
use super::super::firewall::grants::{self, End, Tuple};
use super::super::roles::{Settings, instances, runtime::Flavor};

/// Serializes peer keypair creation and local Incus trust-store mutations within the agent process.
static PEER_LOCK: Mutex<()> = Mutex::new(());

/// Validity window for generated peer client certificates (10 years).
const CLIENT_CERT_VALIDITY: Duration = Duration::from_secs(3650 * 86_400);
/// Backdate `NotBefore` by one hour to tolerate clock skew between peer nodes.
const CLOCK_SKEW_BACKDATE: Duration = Duration::from_secs(3600);
/// Incus local socket timeout for peer trust setup calls.
const INCUS_TRUST_TIMEOUT: Duration = Duration::from_secs(30);

fn identity_dir(settings: &Settings) -> PathBuf {
    Path::new(&settings.state).join("incus-peer")
}

fn cert_path(settings: &Settings) -> PathBuf {
    identity_dir(settings).join("client.crt")
}

fn key_path(settings: &Settings) -> PathBuf {
    identity_dir(settings).join("client.key")
}

fn incus_error(failure: orbit_incus::Failure) -> ActionError {
    ActionError::coded(failure.code, failure.detail)
}

fn validate_key_pem(key_pem: &str) -> Result<(), String> {
    PrivateKeyDer::from_pem_slice(key_pem.as_bytes())
        .map(drop)
        .map_err(|_| "stored Incus peer client key is invalid PEM".to_owned())
}

/// Loads this node's persisted `(client_cert_pem, client_key_pem)` for peer Incus mTLS calls
/// (such as `volume_push_refresh`). Never logs or exposes the key in errors.
pub(crate) fn load_client_identity(settings: &Settings) -> Result<(String, String), String> {
    let cert_file = cert_path(settings);
    let key_file = key_path(settings);
    let cert_pem = fs::read_to_string(&cert_file)
        .map_err(|err| format!("read {}: {err}", cert_file.display()))?;
    let key_pem = fs::read_to_string(&key_file)
        .map_err(|err| format!("read {}: {err}", key_file.display()))?;
    certificate_fingerprint_pem(&cert_pem).map_err(|err| err.to_string())?;
    validate_key_pem(&key_pem)?;
    Ok((cert_pem, key_pem))
}

fn ensure_client_identity(
    settings: &Settings,
    node: &str,
) -> Result<(String, String), ActionError> {
    let dir = identity_dir(settings);
    let cert_file = cert_path(settings);
    let key_file = key_path(settings);

    if cert_file.exists() && key_file.exists() {
        let cert_pem = fs::read_to_string(&cert_file)
            .map_err(|err| format!("read {}: {err}", cert_file.display()))?;
        let key_pem = Zeroizing::new(
            fs::read_to_string(&key_file)
                .map_err(|err| format!("read {}: {err}", key_file.display()))?,
        );
        let fingerprint = certificate_fingerprint_pem(&cert_pem).map_err(incus_error)?;
        validate_key_pem(&key_pem).map_err(ActionError::from)?;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("chmod {}: {err}", dir.display()))?;
        fs::set_permissions(&key_file, fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("chmod {}: {err}", key_file.display()))?;
        fs::set_permissions(&cert_file, fs::Permissions::from_mode(0o644))
            .map_err(|err| format!("chmod {}: {err}", cert_file.display()))?;
        return Ok((cert_pem, fingerprint));
    }

    fs::create_dir_all(&dir).map_err(|err| format!("create {}: {err}", dir.display()))?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .map_err(|err| format!("chmod {}: {err}", dir.display()))?;

    let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .map_err(|err| format!("generate Incus peer ECDSA P-256 keypair: {err}"))?;
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, format!("orbit-peer-{node}"));
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::KeyEncipherment,
    ];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let now = SystemTime::now();
    if let Some(start) = now.checked_sub(CLOCK_SKEW_BACKDATE) {
        params.not_before = start.into();
    }
    if let Some(end) = now.checked_add(CLIENT_CERT_VALIDITY) {
        params.not_after = end.into();
    }

    let cert = params
        .self_signed(&key_pair)
        .map_err(|err| format!("self-sign Incus peer client certificate: {err}"))?;
    let cert_pem = cert.pem();
    let key_pem = Zeroizing::new(key_pair.serialize_pem());
    let fingerprint = certificate_fingerprint_pem(&cert_pem).map_err(incus_error)?;

    // Publish the private key before the public certificate so an interrupted run never leaves a
    // certificate without its matching key.
    orbit_host::file_publish(
        &key_file,
        key_pem.as_bytes(),
        FileMode {
            owner: None,
            mode: 0o600,
        },
    )
    .map_err(|err| format!("write {}: {err}", key_file.display()))?;
    orbit_host::file_publish(
        &cert_file,
        cert_pem.as_bytes(),
        FileMode {
            owner: None,
            mode: 0o644,
        },
    )
    .map_err(|err| format!("write {}: {err}", cert_file.display()))?;

    Ok((cert_pem, fingerprint))
}

/// `incus.peer_client_identity`: returns this node's peer client certificate PEM and SHA-256
/// fingerprint, generating the ECDSA P-256 keypair on first run. Never returns the private key.
pub fn peer_client_identity(ctx: &Context, _params: &Value) -> Result<Value, ActionError> {
    let _guard = PEER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (certificate_pem, fingerprint) = ensure_client_identity(&ctx.roles, &ctx.node)?;
    Ok(json!({
        "certificate_pem": certificate_pem,
        "fingerprint": fingerprint,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PeerTrustEnsureParams {
    bind_address: String,
    peer_source_ip: String,
    client_name: String,
    client_cert_pem: String,
}

/// `incus.peer_trust_ensure`: binds Incus HTTPS on a dedicated non-Caddy port, lets the peer in to it for
/// [`INCUS_PEER_GRANT`] from now, and trusts the peer client certificate restricted to
/// this node's production release project.
pub fn peer_trust_ensure(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let _guard = PEER_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let local = Local::default();
    peer_trust_ensure_with(
        &ctx.roles,
        &local,
        |owner, tuple, end| grants::grant(&ctx.roles, owner, &[tuple], end),
        params,
    )
}

fn peer_trust_ensure_with(
    settings: &Settings,
    local: &Local,
    grant: impl FnOnce(&str, Tuple, End) -> Result<(), String>,
    params: &Value,
) -> Result<Value, ActionError> {
    let p: PeerTrustEnsureParams = serde_json::from_value(params.clone()).map_err(|err| {
        ActionError::coded("incus.input_invalid", format!("invalid params: {err}"))
    })?;

    let bind_addr: SocketAddr = p.bind_address.trim().parse().map_err(|_| {
        ActionError::coded(
            "incus.input_invalid",
            "bind_address must be a valid <ip>:<port> socket address",
        )
    })?;
    let destination = match bind_addr.ip() {
        IpAddr::V4(ip) if !(ip.is_unspecified() || ip.is_multicast()) => ip,
        _ => {
            return Err(ActionError::coded(
                "incus.input_invalid",
                "bind_address IP must be a unicast IPv4 address",
            ));
        }
    };
    let port = NonZeroU16::new(bind_addr.port()).ok_or_else(|| {
        ActionError::coded("incus.input_invalid", "bind_address port must be non-zero")
    })?;
    let effective = settings.effective();
    if port.get() == 8443 {
        return Err(ActionError::coded(
            "incus.input_invalid",
            "bind_address port must not be 8443 (reserved for Caddy)",
        ));
    }
    if port.get() == effective.https_port || port.get() == effective.http_port {
        return Err(ActionError::coded(
            "incus.input_invalid",
            format!(
                "bind_address port {} collides with Caddy listener port",
                port.get()
            ),
        ));
    }
    let bind_address = bind_addr.to_string();

    let peer_ip: Ipv4Addr = p.peer_source_ip.trim().parse().map_err(|_| {
        ActionError::coded(
            "incus.input_invalid",
            "peer_source_ip must be a valid IPv4 address",
        )
    })?;

    if p.client_name.is_empty()
        || p.client_name.len() > 255
        || p.client_name.trim() != p.client_name
        || p.client_name.chars().any(char::is_control)
    {
        return Err(ActionError::coded(
            "incus.input_invalid",
            "client_name must be a non-empty plain string",
        ));
    }
    certificate_fingerprint_pem(&p.client_cert_pem).map_err(incus_error)?;

    let tuple = Tuple {
        source: peer_ip,
        destination,
        port,
    };
    let owner = format!("incus-peer:{}", p.client_name);
    grant(&owner, tuple, End::Until(Utc::now() + INCUS_PEER_GRANT))
        .map_err(|err| ActionError::coded("firewall.apply_failed", err))?;

    let deadline = Instant::now() + INCUS_TRUST_TIMEOUT;
    let release_project = instances::project(settings, Flavor::Production);
    let info = local.server_info(deadline).map_err(incus_error)?;
    if info.https_address.as_deref() != Some(bind_address.as_str()) {
        local
            .server_set_https_address(&bind_address, deadline)
            .map_err(incus_error)?;
    }
    local
        .trust_certificate_ensure(
            &p.client_name,
            &p.client_cert_pem,
            &[release_project.as_str()],
            deadline,
        )
        .map_err(incus_error)?;
    let updated = local.server_info(deadline).map_err(incus_error)?;

    Ok(json!({
        "https_address": updated.https_address,
        "server_cert_pem": updated.certificate_pem,
        "server_cert_fingerprint": updated.certificate_fingerprint,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::firewall::tests::TestKernel;
    use crate::executor::tests::ctx;
    use orbit_incus::fake::Fake;
    use orbit_proto::firewall::PolicyMode;

    #[test]
    fn peer_client_identity_is_idempotent_protects_key_and_never_returns_private_key() {
        let ctx = ctx();
        let first = peer_client_identity(&ctx, &json!({})).unwrap();
        let second = peer_client_identity(&ctx, &json!({})).unwrap();

        assert_eq!(first, second, "repeated calls must keep the same keypair");
        let cert_pem = first["certificate_pem"].as_str().unwrap();
        let fp = first["fingerprint"].as_str().unwrap();
        assert_eq!(fp.len(), 64);
        assert!(cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(!first.to_string().contains("PRIVATE KEY"));
        assert!(first.get("private_key").is_none());
        assert!(first.get("key_pem").is_none());

        let dir_mode = fs::metadata(identity_dir(&ctx.roles))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let key_mode = fs::metadata(key_path(&ctx.roles))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let cert_mode = fs::metadata(cert_path(&ctx.roles))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(key_mode, 0o600);
        assert_eq!(cert_mode, 0o644);

        let (loaded_cert, loaded_key) = load_client_identity(&ctx.roles).unwrap();
        assert_eq!(loaded_cert, cert_pem);
        assert!(loaded_key.contains("BEGIN PRIVATE KEY"));

        let _ = fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn peer_trust_ensure_configures_incus_and_lan_firewall_and_rejects_port_8443() {
        let ctx = ctx();
        let worker_id = peer_client_identity(&ctx, &json!({})).unwrap();
        let client_cert_pem = worker_id["certificate_pem"].as_str().unwrap().to_owned();
        let client_fp = worker_id["fingerprint"].as_str().unwrap().to_owned();

        // Generate a server cert for the fake Incus daemon.
        let server_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let server_cert = CertificateParams::new(vec!["web-1".into()])
            .unwrap()
            .self_signed(&server_key)
            .unwrap();
        let server_pem = server_cert.pem();
        let server_fp = certificate_fingerprint_pem(&server_pem).unwrap();

        let fake = Fake::new();
        fake.insert(
            "/1.0",
            json!({
                "config": {},
                "environment": {
                    "certificate": server_pem,
                    "certificate_fingerprint": server_fp,
                }
            }),
        );
        let local = Local::at(&fake.socket());
        let kernel = TestKernel::default();
        kernel
            .restore(&ctx.roles, || Ok(PolicyMode::Enforce))
            .unwrap();

        // Port 8443 must be refused before any firewall or Incus calls.
        let err = peer_trust_ensure_with(
            &ctx.roles,
            &local,
            |owner, tuple, end| kernel.grant(&ctx.roles, owner, &[tuple], end),
            &json!({
                "bind_address": "192.168.6.10:8443",
                "peer_source_ip": "192.168.6.11",
                "client_name": "orbit-peer-worker-1",
                "client_cert_pem": client_cert_pem,
            }),
        )
        .unwrap_err();
        assert_eq!(err.code(), "incus.input_invalid");
        assert!(fake.calls().is_empty());

        // Valid request configures core.https_address, trusts restricted client cert, and lets the peer in.
        let out = peer_trust_ensure_with(
            &ctx.roles,
            &local,
            |owner, tuple, end| kernel.grant(&ctx.roles, owner, &[tuple], end),
            &json!({
                "bind_address": "192.168.6.10:8444",
                "peer_source_ip": "192.168.6.11",
                "client_name": "orbit-peer-worker-1",
                "client_cert_pem": client_cert_pem,
            }),
        )
        .unwrap();
        assert_eq!(out["https_address"], "192.168.6.10:8444");
        assert_eq!(out["server_cert_pem"], server_pem);
        assert_eq!(out["server_cert_fingerprint"], server_fp);

        let stored_cert = fake
            .doc(&format!("/1.0/certificates/{client_fp}"))
            .expect("client cert trusted");
        assert_eq!(stored_cert["name"], "orbit-peer-worker-1");
        assert_eq!(stored_cert["type"], "client");
        assert_eq!(stored_cert["restricted"], true);
        assert_eq!(stored_cert["projects"], json!(["orbit-releases"]));

        let grants = kernel.grants();
        let [(tuple, Some(left))] = grants[..] else {
            panic!("{grants:?}");
        };
        let expected = Tuple {
            source: [192, 168, 6, 11].into(),
            destination: [192, 168, 6, 10].into(),
            port: NonZeroU16::new(8444).unwrap(),
        };
        assert_eq!(tuple, expected);
        assert!(left <= INCUS_PEER_GRANT && left > INCUS_PEER_GRANT - Duration::from_secs(60));

        // Second call is idempotent on Incus (no PATCH /1.0, no POST/PUT /1.0/certificates).
        let before = fake.calls().len();
        let out2 = peer_trust_ensure_with(
            &ctx.roles,
            &local,
            |owner, tuple, end| kernel.grant(&ctx.roles, owner, &[tuple], end),
            &json!({
                "bind_address": "192.168.6.10:8444",
                "peer_source_ip": "192.168.6.11",
                "client_name": "orbit-peer-worker-1",
                "client_cert_pem": client_cert_pem,
            }),
        )
        .unwrap();
        assert_eq!(out2, out);
        let calls = fake.calls();
        let repeat_methods: Vec<&str> = calls[before..].iter().map(|c| c.method.as_str()).collect();
        assert_eq!(
            repeat_methods,
            ["GET", "GET", "GET"],
            "repeat must perform read-only GETs"
        );

        let _ = fs::remove_dir_all(&ctx.roles.state);
    }

    #[test]
    fn peer_trust_ensure_rejects_coexistence_caddy_ports_from_effective_settings() {
        let ctx = ctx();
        let worker_id = peer_client_identity(&ctx, &json!({})).unwrap();
        let client_cert_pem = worker_id["certificate_pem"].as_str().unwrap().to_owned();

        // Persist coexistence Caddy ports (HTTP 8080, HTTPS 8444) into role-settings.json.
        ctx.roles
            .save_role_settings(&orbit_proto::RoleSettings {
                caddy_http_port: Some(8080),
                caddy_https_port: Some(8444),
                ..Default::default()
            })
            .unwrap();

        let server_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let server_cert = CertificateParams::new(vec!["web-coexist".into()])
            .unwrap()
            .self_signed(&server_key)
            .unwrap();
        let server_pem = server_cert.pem();
        let server_fp = certificate_fingerprint_pem(&server_pem).unwrap();

        let fake = Fake::new();
        fake.insert(
            "/1.0",
            json!({
                "config": {},
                "environment": {
                    "certificate": server_pem,
                    "certificate_fingerprint": server_fp,
                }
            }),
        );
        let local = Local::at(&fake.socket());
        let kernel = TestKernel::default();
        kernel
            .restore(&ctx.roles, || Ok(PolicyMode::Enforce))
            .unwrap();

        // Port 8444 collides with coexistence Caddy HTTPS port and must be refused before Incus/firewall writes.
        for colliding in ["192.168.6.10:8444", "192.168.6.10:8080"] {
            let err = peer_trust_ensure_with(
                &ctx.roles,
                &local,
                |owner, tuple, end| kernel.grant(&ctx.roles, owner, &[tuple], end),
                &json!({
                    "bind_address": colliding,
                    "peer_source_ip": "192.168.6.11",
                    "client_name": "orbit-peer-worker-1",
                    "client_cert_pem": client_cert_pem,
                }),
            )
            .unwrap_err();
            assert_eq!(err.code(), "incus.input_invalid", "{colliding}");
        }
        assert!(fake.calls().is_empty());

        // Bumping to 8445 succeeds cleanly.
        let out = peer_trust_ensure_with(
            &ctx.roles,
            &local,
            |owner, tuple, end| kernel.grant(&ctx.roles, owner, &[tuple], end),
            &json!({
                "bind_address": "192.168.6.10:8445",
                "peer_source_ip": "192.168.6.11",
                "client_name": "orbit-peer-worker-1",
                "client_cert_pem": client_cert_pem,
            }),
        )
        .unwrap();
        assert_eq!(out["https_address"], "192.168.6.10:8445");

        let _ = fs::remove_dir_all(&ctx.roles.state);
    }
}
