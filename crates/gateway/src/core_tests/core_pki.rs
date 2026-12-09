use crate::{
    db,
    pki::{Issued, generate, root},
};
use chrono::Utc;
use orbit_proto::pki::NodePki;
use rcgen::{CertificateParams, Issuer, KeyPair, PKCS_ECDSA_P256_SHA256};
fn der(pem: &str) -> Vec<u8> {
    ::pem::parse(pem).unwrap().into_contents()
}
/// A server certificate for `name`, signed by `intermediate`, as the node's Caddy issues one.
fn leaf(intermediate: &Issued, name: &str) -> Vec<u8> {
    let signer = Issuer::from_ca_cert_pem(
        &intermediate.certificate,
        KeyPair::from_pem(&intermediate.key).unwrap(),
    )
    .unwrap();
    let pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::new(vec![name.to_owned()]).unwrap();
    params.use_authority_key_identifier_extension = true;
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    params.signed_by(&pair, &signer).unwrap().der().to_vec()
}

/// Whether `leaf` for `name` chains through `intermediate` to `root`, as a TLS client checks it.
fn verifies(root: &str, intermediate: &Issued, leaf: &[u8], name: &str) -> Result<(), String> {
    use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
    let root_der = CertificateDer::from(der(root));
    let anchor = webpki::anchor_from_trusted_cert(&root_der).map_err(|e| e.to_string())?;
    let inter = CertificateDer::from(der(&intermediate.certificate));
    let leaf = CertificateDer::from(leaf.to_vec());
    let cert = webpki::EndEntityCert::try_from(&leaf).map_err(|e| e.to_string())?;
    let now =
        UnixTime::since_unix_epoch(std::time::Duration::from_secs(Utc::now().timestamp() as u64));
    cert.verify_for_usage(
        webpki::ALL_VERIFICATION_ALGS,
        &[anchor],
        &[inter],
        now,
        webpki::KeyUsage::server_auth(),
        None,
        None,
    )
    .map_err(|e| e.to_string())?;
    cert.verify_is_valid_for_subject_name(&ServerName::try_from(name).unwrap())
        .map_err(|e| e.to_string())
}

/// `role.add` and `node.converge` carry the node's PKI sealed: the agent opens it, the wire never shows the key, the
/// node's reported digest settles a converge, and a new root converges the node again.
#[test]
fn role_add_and_converge_deliver_the_pki_sealed() {
    use crate::api::tests::{call, finished, state};
    use axum::http::{Method, StatusCode};
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use serde_json::json;
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("orbit-pki-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|kind, params| {
        let pki = serde_json::from_value::<NodePki>(params["pki"].clone())
            .ok()
            .map(|p| p.digest());
        Ok(match kind {
            action::ROLE_ADD => json!({"role": params["role"], "installed": true}),
            action::NODE_CONVERGE => json!({
                "roles": {"app-dev": {"status": "converged"}},
                "state": {
                    "node": "n1", "observed_at": Utc::now(),
                    "roles": {"app-dev": {"planned": "p", "applied": "p", "drift": []}},
                    "tools": {}, "settings": "s", "reserved": {},
                    "role_settings": orbit_proto::RoleSettings::default().digest(),
                    "firewall": {
                        "mode": "enforce", "detected_mode": "enforce", "in_sync": true,
                        "transport_ports": params["transport_ports"],
                    },
                    "pki": pki,
                }
            }),
            _ => json!({}),
        })
    });
    let app = crate::app::testing_on(&dir.join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = state(&app).await;
        let now = Utc::now();
        db::insert_node("n1", "10.0.0.5", &[], now).await.unwrap();
        db::record_seal_key("n1", &agent.seal_key("n1"))
            .await
            .unwrap();
        crate::presence::test_seen("n1", "0.1.0", now)
            .await
            .unwrap();

        let (status, body) = call(
            &state,
            Method::POST,
            "/api/v1/nodes/n1/roles",
            Some(json!({"role": "app-dev"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&state, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let added = agent
            .runs()
            .into_iter()
            .find(|r| r.kind == action::ROLE_ADD)
            .unwrap();
        let pki: NodePki = serde_json::from_value(added.params["pki"].clone()).unwrap();
        let issued = Issued {
            certificate: pki.intermediate.clone(),
            key: pki.key.clone(),
            not_after: now,
            root_sha256: String::new(),
        };
        verifies(
            &pki.root,
            &issued,
            &leaf(&issued, "shop.orbit"),
            "shop.orbit",
        )
        .unwrap();
        for wire in agent.wire_orders() {
            let text = serde_json::to_string(&wire.order).unwrap();
            assert!(!text.contains("PRIVATE KEY") && !text.contains("BEGIN CERTIFICATE"));
        }
        // The operation's record never holds the key either.
        assert!(!done.to_string().contains("PRIVATE KEY"), "{done}");

        let converge = async || {
            let (status, body) =
                call(&state, Method::POST, "/api/v1/nodes/n1/converge", None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{body}");
            finished(&state, body["data"]["id"].as_str().unwrap()).await
        };
        // No state yet: the node converges and reports the PKI's digest.
        let done = converge().await;
        assert_eq!(
            done["result"]["nodes"]["n1"]["status"], "converged",
            "{done}"
        );
        let sent = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::NODE_CONVERGE)
            .unwrap();
        assert_eq!(sent.params["pki"]["intermediate"], json!(pki.intermediate));
        let done = converge().await;
        assert_eq!(
            done["result"]["nodes"]["n1"]["status"], "unchanged",
            "{done}"
        );

        // A new root reaches the node at its next converge.
        generate(true).await.unwrap();
        let done = converge().await;
        assert_eq!(
            done["result"]["nodes"]["n1"]["status"], "converged",
            "{done}"
        );
        let sent = agent
            .runs()
            .into_iter()
            .rfind(|r| r.kind == action::NODE_CONVERGE)
            .unwrap();
        let moved: NodePki = serde_json::from_value(sent.params["pki"].clone()).unwrap();
        assert_ne!(moved.root, pki.root);
        assert_eq!(moved.root, root().await.unwrap().certificate);
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}
