use chrono::{TimeDelta, Utc};
use orbit_proto::pki::NodePki;
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::GeneralName;

use super::*;

const RSA_ROOT: &str = include_str!("pki_fixtures/throwaway-root.crt");
const RSA_KEY_PKCS1: &str = include_str!("pki_fixtures/throwaway-root.key");
const RSA_KEY_PKCS8: &str = include_str!("pki_fixtures/throwaway-root.pkcs8.key");
const OTHER_KEY: &str = include_str!("pki_fixtures/other.key");
const NOT_A_CA: &str = include_str!("pki_fixtures/not-a-ca.crt");

fn der(pem: &str) -> Vec<u8> {
    der_of(pem).unwrap()
}

fn with_cert<T>(pem: &str, f: impl FnOnce(&X509Certificate<'_>) -> T) -> T {
    let der = der(pem);
    f(&parse(&der).unwrap())
}

/// A server certificate for `name`, signed by `intermediate`, as the node's Caddy issues one.
fn leaf(intermediate: &Issued, name: &str) -> Vec<u8> {
    let signer = Issuer::from_ca_cert_pem(
        &intermediate.certificate,
        key_pair(&intermediate.key).unwrap(),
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

#[test]
fn a_generated_root_is_a_self_signed_p256_ca_for_ten_years() {
    let now = Utc::now();
    let root = new_root(now).unwrap();
    with_cert(&root.certificate, |cert| {
        let bc = cert.basic_constraints().unwrap().unwrap().value;
        assert!(bc.ca);
        assert!(cert.key_usage().unwrap().unwrap().value.key_cert_sign());
        assert_eq!(
            cert.subject().to_string(),
            "O=Orbit, CN=Orbit Fleet Root CA"
        );
        assert_eq!(cert.subject(), cert.issuer());
        cert.verify_signature(None).unwrap();
        let days = (not_after(cert).unwrap() - now).num_days();
        assert!((ROOT_DAYS - 1..=ROOT_DAYS).contains(&days), "{days}");
    });
    assert!(root.key.starts_with("-----BEGIN PRIVATE KEY-----"));
    // A generated root passes the import check too.
    check_import(&root.certificate, &root.key, now).unwrap();
}

#[test]
fn an_rsa_4096_root_imports_with_its_pkcs1_or_pkcs8_key() {
    let now = Utc::now();
    for key in [RSA_KEY_PKCS1, RSA_KEY_PKCS8] {
        let root = check_import(RSA_ROOT, key, now).unwrap();
        assert_eq!(der(&root.certificate), der(RSA_ROOT));
        assert!(root.key.starts_with("-----BEGIN PRIVATE KEY-----"));
        // The imported root signs a node intermediate that chains to it.
        let inter = issue(&root, "n1", "orbit", now).unwrap();
        let leaf = leaf(&inter, "shop.orbit");
        verifies(RSA_ROOT, &inter, &leaf, "shop.orbit").unwrap();
    }
}

#[test]
fn an_import_refuses_a_foreign_key_a_non_ca_and_an_unusable_key() {
    let now = Utc::now();
    assert_eq!(
        check_import(RSA_ROOT, OTHER_KEY, now).unwrap_err(),
        Error::KeyMismatch
    );
    assert!(matches!(
        check_import(NOT_A_CA, OTHER_KEY, now).unwrap_err(),
        Error::NotCa(_)
    ));
    let ec = "-----BEGIN EC PRIVATE KEY-----\nAAAA\n-----END EC PRIVATE KEY-----\n";
    assert!(
        matches!(check_import(RSA_ROOT, ec, now).unwrap_err(), Error::Key(why) if why.contains("pkcs8"))
    );
    let two = format!("{RSA_ROOT}{NOT_A_CA}");
    assert!(matches!(
        check_import(&two, RSA_KEY_PKCS1, now).unwrap_err(),
        Error::Certificate(_)
    ));
    assert_eq!(
        check_import(RSA_ROOT, RSA_KEY_PKCS1, now + TimeDelta::days(365 * 30)).unwrap_err(),
        Error::Expired
    );
    // No refusal names key material.
    let shown = check_import(RSA_ROOT, OTHER_KEY, now)
        .unwrap_err()
        .to_string();
    assert!(!shown.contains("PRIVATE"), "{shown}");
}

#[test]
fn a_node_intermediate_has_path_length_zero_and_only_the_private_domain() {
    let now = Utc::now();
    let root = new_root(now).unwrap();
    let inter = issue(&root, "beast", "orbit", now).unwrap();
    with_cert(&inter.certificate, |cert| {
        let bc = cert.basic_constraints().unwrap().unwrap().value;
        assert!(bc.ca);
        assert_eq!(bc.path_len_constraint, Some(0));
        assert!(cert.key_usage().unwrap().unwrap().value.key_cert_sign());
        let permitted = cert
            .name_constraints()
            .unwrap()
            .unwrap()
            .value
            .permitted_subtrees
            .clone()
            .unwrap();
        assert!(matches!(permitted[0].base, GeneralName::DNSName("orbit")));
        // Signed by the root.
        with_cert(&root.certificate, |r| {
            cert.verify_signature(Some(r.public_key())).unwrap();
        });
        let days = (not_after(cert).unwrap() - now).num_days();
        assert!(
            (INTERMEDIATE_DAYS - 1..=INTERMEDIATE_DAYS).contains(&days),
            "{days}"
        );
    });
    assert_eq!(inter.root_sha256, sha256_der(&der(&root.certificate)));
    verifies(
        &root.certificate,
        &inter,
        &leaf(&inter, "shop.orbit"),
        "shop.orbit",
    )
    .unwrap();
    verifies(
        &root.certificate,
        &inter,
        &leaf(&inter, "reverb.orbit"),
        "reverb.orbit",
    )
    .unwrap();
    // A name outside the private domain does not verify, though the intermediate signed it.
    assert!(
        verifies(
            &root.certificate,
            &inter,
            &leaf(&inter, "bank.example"),
            "bank.example"
        )
        .is_err()
    );
    // Path length 0: a certificate the intermediate makes a CA cannot sign further.
    let sub = issue(
        &Authority {
            certificate: inter.certificate.clone(),
            key: inter.key.clone(),
        },
        "sub",
        "orbit",
        now,
    )
    .unwrap();
    assert!(verifies(&root.certificate, &sub, &leaf(&sub, "x.orbit"), "x.orbit").is_err());
}

#[test]
fn an_intermediate_never_outlives_its_root() {
    let now = Utc::now();
    let root = new_root(now - TimeDelta::days(ROOT_DAYS - 10)).unwrap();
    let inter = issue(&root, "n", "orbit", now).unwrap();
    with_cert(&root.certificate, |r| {
        assert_eq!(inter.not_after, not_after(r).unwrap());
    });
}

#[laravel::test(app = crate::app::testing)]
async fn a_stored_intermediate_serves_until_renewal_or_a_new_root_or_domain() {
    let now = Utc::now();
    let stored = db::pki::Intermediate {
        node: "n".into(),
        certificate: String::new(),
        key: db::encrypt(String::new()).await.unwrap(),
        root_sha256: "r".into(),
        domain: "orbit".into(),
        not_after: now + TimeDelta::days(RENEW_DAYS + 1),
    };
    assert!(current(&stored, "r", "orbit", now));
    assert!(!current(&stored, "r2", "orbit", now));
    assert!(!current(&stored, "r", "omega", now));
    assert!(!current(&stored, "r", "orbit", now + TimeDelta::days(2)));
}

#[laravel::test(app = crate::app::testing)]
async fn the_gateway_makes_one_root_and_imports_only_with_replace() {
    assert!(summary().await.unwrap().is_none());
    let first = root().await.unwrap();
    assert_eq!(root().await.unwrap().certificate, first.certificate);
    let shown = summary().await.unwrap().unwrap();
    assert_eq!(shown.source, "generated");
    assert_eq!(shown.sha256, sha256_der(&der(&first.certificate)));
    // The key is encrypted at rest.
    let raw: String = db::sql("SELECT private_key FROM fleet_ca")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert!(!raw.contains("PRIVATE KEY"));

    assert_eq!(
        import(RSA_ROOT, RSA_KEY_PKCS1, false).await.unwrap_err(),
        Error::Exists
    );
    let imported = import(RSA_ROOT, RSA_KEY_PKCS1, true).await.unwrap();
    assert_eq!(imported.source, "imported");
    assert_eq!(imported.sha256, sha256_der(&der(RSA_ROOT)));
    assert_eq!(imported.subject, "O=Throwaway, CN=Throwaway RSA Root CA");
    // A refused import keeps the stored root.
    assert_eq!(
        import(RSA_ROOT, OTHER_KEY, true).await.unwrap_err(),
        Error::KeyMismatch
    );
    assert_eq!(summary().await.unwrap().unwrap().source, "imported");
    let generated = generate(true).await.unwrap();
    assert_eq!(generated.source, "generated");
    assert_ne!(generated.sha256, imported.sha256);
}

#[laravel::test(app = crate::app::testing)]
async fn a_node_keeps_its_intermediate_until_the_root_changes() {
    db::insert_node("n1", "10.0.0.5", &["app-dev".into()], Utc::now())
        .await
        .unwrap();
    let first = for_node("n1", "orbit").await.unwrap();
    let again = for_node("n1", "orbit").await.unwrap();
    assert_eq!(first, again);
    assert_eq!(first.root, root().await.unwrap().certificate);
    let raw: String = db::sql("SELECT private_key FROM node_pki")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap();
    assert!(!raw.contains("PRIVATE KEY"));

    import(RSA_ROOT, RSA_KEY_PKCS1, true).await.unwrap();
    let moved = for_node("n1", "orbit").await.unwrap();
    assert_ne!(moved.digest(), first.digest());
    assert_eq!(der(&moved.root), der(RSA_ROOT));
    // Another domain makes another intermediate too.
    assert_ne!(
        for_node("n1", "omega").await.unwrap().intermediate,
        moved.intermediate
    );
    // A node without a Caddy gets none.
    assert!(
        for_roles("n1", ["database"].into_iter(), "orbit")
            .await
            .unwrap()
            .is_none()
    );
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

/// The Gateway renews a due intermediate on its own: at its start for a deadline that passed, and for an offline node
/// once it is back. The new intermediate goes sealed in one `pki.renew` order, verifies to the root, and is stored only
/// once the node took it.
#[test]
fn the_gateway_renews_due_intermediates_without_a_converge() {
    use laravel::crypt::{Cipher, Encrypter};
    use orbit_proto::action;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;

    let dir = std::env::temp_dir().join(format!("orbit-pki-renew-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
    let app = crate::app::testing_on(&dir.join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = (*app.resolve::<crate::AppState>().await).clone();
        let now = Utc::now();
        // n1 is online and due, n2 is offline and due, n3 has a year left.
        for (node, left) in [("n1", 30), ("n2", 10), ("n3", 365)] {
            db::insert_node(node, "10.0.0.5", &["app-dev".into()], now)
                .await
                .unwrap();
            db::set_role(node, "app-dev", "active", now).await.unwrap();
            db::record_seal_key(node, &agent.seal_key(node))
                .await
                .unwrap();
            for_node(node, "orbit").await.unwrap();
            let mut stored = db::pki::intermediate(node).await.unwrap().unwrap();
            stored.not_after = now + TimeDelta::days(left);
            db::pki::put_intermediate(&stored).await.unwrap();
        }
        for node in ["n1", "n3"] {
            crate::presence::test_seen(node, "0.1.0", now)
                .await
                .unwrap();
        }
        let renewals = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.kind == action::PKI_RENEW)
                .collect::<Vec<_>>()
        };
        let renewed = async |node: &str| {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if let Some(run) = renewals().into_iter().find(|r| r.node == node) {
                        let stored = db::pki::intermediate(node).await.unwrap().unwrap();
                        if stored.not_after > now + TimeDelta::days(300) {
                            return (run, stored);
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("no renewal of {node}"))
        };

        // The Gateway starts: n1's deadline passed, so it renews at once.
        let timer = laravel::task::spawn(renewal::run(state.clone()));
        let (run, stored) = renewed("n1").await;
        let pki: NodePki = serde_json::from_value(run.params["pki"].clone()).unwrap();
        assert_eq!(pki.root, root().await.unwrap().certificate);
        assert_eq!(stored.certificate, pki.intermediate);
        let days = (stored.not_after - Utc::now()).num_days();
        assert!(
            (INTERMEDIATE_DAYS - 1..=INTERMEDIATE_DAYS).contains(&days),
            "{days}"
        );
        let issued = Issued {
            certificate: pki.intermediate.clone(),
            key: pki.key.clone(),
            not_after: stored.not_after,
            root_sha256: String::new(),
        };
        verifies(
            &pki.root,
            &issued,
            &leaf(&issued, "shop.orbit"),
            "shop.orbit",
        )
        .unwrap();
        // Sealed: the wire never shows the key.
        for wire in agent.wire_orders() {
            let text = serde_json::to_string(&wire.order).unwrap();
            assert!(!text.contains("PRIVATE KEY") && !text.contains("BEGIN CERTIFICATE"));
        }
        // Nothing but the PKI went to the node: no converge.
        assert!(agent.runs().iter().all(|r| r.kind == action::PKI_RENEW));

        // n2 is offline: nothing goes to it until its presence returns. n3 is not due.
        assert!(
            renewals().iter().all(|r| r.node == "n1"),
            "{:?}",
            renewals()
        );
        crate::presence::test_seen("n2", "0.1.0", Utc::now())
            .await
            .unwrap();
        let (run, _) = renewed("n2").await;
        let pki: NodePki = serde_json::from_value(run.params["pki"].clone()).unwrap();
        let issued = Issued {
            certificate: pki.intermediate.clone(),
            key: pki.key.clone(),
            not_after: now,
            root_sha256: String::new(),
        };
        verifies(&pki.root, &issued, &leaf(&issued, "app.orbit"), "app.orbit").unwrap();
        assert_eq!(renewals().len(), 2, "{:?}", renewals());
        assert!(
            db::pki::intermediate("n3")
                .await
                .unwrap()
                .unwrap()
                .not_after
                < now + TimeDelta::days(366)
        );
        timer.abort();
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A node that does not take the renewal stays due: the Gateway stores nothing.
#[test]
fn a_renewal_the_node_refuses_keeps_the_node_due() {
    use laravel::crypt::{Cipher, Encrypter};
    use std::sync::Arc;

    let dir = std::env::temp_dir().join(format!("orbit-pki-refuse-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|_, _| Err("caddy load failed".into()));
    let app = crate::app::testing_on(&dir.join("gateway.db"), &key, Arc::clone(&agent));
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let state = (*app.resolve::<crate::AppState>().await).clone();
        let now = Utc::now();
        db::insert_node("n1", "10.0.0.5", &["ingress".into()], now)
            .await
            .unwrap();
        db::set_role("n1", "ingress", "active", now).await.unwrap();
        db::record_seal_key("n1", &agent.seal_key("n1"))
            .await
            .unwrap();
        crate::presence::test_seen("n1", "0.1.0", now)
            .await
            .unwrap();
        for_node("n1", "orbit").await.unwrap();
        let mut stored = db::pki::intermediate("n1").await.unwrap().unwrap();
        stored.not_after = now + TimeDelta::days(5);
        db::pki::put_intermediate(&stored).await.unwrap();

        assert_eq!(
            renewal::renew(&state, "n1").await,
            renewal::Outcome::Failed("caddy load failed".into())
        );
        let after = db::pki::intermediate("n1").await.unwrap().unwrap();
        assert_eq!(after.certificate, stored.certificate);
        assert!(after.not_after < now + TimeDelta::days(6));
        // A replaced root moves the node only by a converge.
        generate(true).await.unwrap();
        assert_eq!(renewal::renew(&state, "n1").await, renewal::Outcome::Moved);
    }));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A real Caddy (`ORBIT_TEST_CADDY`, the pinned 2.11.7 binary) with its admin API on a socket in a scratch folder and
/// its home there too. The test loads the PKI app with the Fleet Root CA and a node intermediate over the socket, as
/// the agent configures a node's Caddy, and checks the private site's certificate chains to the root.
mod caddy {
    use std::io::{Read as _, Write as _};
    use std::os::unix::net::UnixStream;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::*;

    struct Caddy {
        child: Child,
        dir: PathBuf,
    }

    impl Caddy {
        fn socket(&self) -> PathBuf {
            self.dir.join("admin.sock")
        }

        /// One admin API request over the socket; answers the status and body.
        fn admin(&self, method: &str, path: &str, body: &Value) -> (u16, String) {
            let body = body.to_string();
            let mut stream = UnixStream::connect(self.socket()).unwrap();
            write!(
                stream,
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut out = String::new();
            stream.read_to_string(&mut out).unwrap();
            let status = out
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            (status, out)
        }
    }

    impl Drop for Caddy {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !ready() {
            assert!(Instant::now() < deadline, "{what} within 30s");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn start(bin: &str) -> Caddy {
        let dir = tempfile::Builder::new()
            .prefix("orbit-pki-")
            .tempdir_in("/tmp")
            .unwrap()
            .keep();
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let boot = dir.join("boot.json");
        let socket = dir.join("admin.sock");
        std::fs::write(
            &boot,
            json!({"admin": {"listen": format!("unix/{}", socket.display())}}).to_string(),
        )
        .unwrap();
        let child = Command::new(bin)
            .args(["run", "--config"])
            .arg(&boot)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("XDG_DATA_HOME", &home)
            .env("XDG_CONFIG_HOME", &home)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let caddy = Caddy { child, dir };
        wait_for("Caddy's admin socket", || socket.exists());
        caddy
    }

    fn write(dir: &Path, name: &str, content: &str, mode: u32) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path.display().to_string()
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn caddy_signs_a_private_site_with_the_node_intermediate_under_the_fleet_root() {
        let Ok(bin) = std::env::var("ORBIT_TEST_CADDY") else {
            eprintln!("skipped: no Caddy (set ORBIT_TEST_CADDY to the pinned caddy binary)");
            return;
        };
        let now = Utc::now();
        let root = check_import(RSA_ROOT, RSA_KEY_PKCS1, now).unwrap();
        let inter = issue(&root, "n1", "orbit", now).unwrap();
        let caddy = start(&bin);
        let pki = caddy.dir.join("orbit-ca");
        std::fs::create_dir(&pki).unwrap();
        let root_file = write(&pki, "root.crt", &root.certificate, 0o644);
        let inter_file = write(&pki, "intermediate.crt", &inter.certificate, 0o644);
        let key_file = write(&pki, "intermediate.key", &inter.key, 0o600);
        let storage = caddy.dir.join("storage");
        let (http, https) = (free_port(), free_port());
        let config = json!({
            "admin": {"listen": format!("unix/{}", caddy.socket().display())},
            "storage": {"module": "file_system", "root": storage},
            "apps": {
                "pki": {"certificate_authorities": {"orbit": {
                    "name": "Orbit", "install_trust": false,
                    "root": {"certificate": root_file},
                    "intermediate": {"certificate": inter_file, "private_key": key_file},
                }}},
                "tls": {"automation": {"policies": [{
                    "subjects": ["shop.orbit"],
                    "issuers": [{"module": "internal", "ca": "orbit"}],
                }]}},
                "http": {"http_port": http, "https_port": https, "servers": {"orbit": {
                    "listen": [format!("127.0.0.1:{https}")],
                    "routes": [{
                        "match": [{"host": ["shop.orbit"]}],
                        "handle": [{"handler": "static_response", "body": "shop"}],
                    }],
                }}},
            },
        });
        let (status, body) = caddy.admin("POST", "/load", &config);
        assert_eq!(status, 200, "{body}");

        // Caddy issues the site's certificate from the intermediate and stores it with its chain.
        let issued = storage.join("certificates/orbit/shop.orbit/shop.orbit.crt");
        wait_for("the site's certificate", || issued.exists());
        let chain = std::fs::read_to_string(&issued).unwrap();
        let blocks = ::pem::parse_many(&chain).unwrap();
        assert_eq!(blocks.len(), 2, "the leaf and the intermediate");
        assert_eq!(blocks[1].contents(), der(&inter.certificate));
        verifies(
            &root.certificate,
            &inter,
            blocks[0].contents(),
            "shop.orbit",
        )
        .unwrap();
        // Caddy made no authority of its own.
        assert!(!storage.join("pki/authorities/local").exists());

        // The served chain verifies to the root alone, as a client that trusts only the root checks it.
        let served = Command::new("curl")
            .args([
                "-sS",
                "--max-time",
                "10",
                "--cacert",
                &root_file,
                "--resolve",
            ])
            .arg(format!("shop.orbit:{https}:127.0.0.1"))
            .arg(format!("https://shop.orbit:{https}/"))
            .output()
            .unwrap();
        assert!(
            served.status.success(),
            "{}",
            String::from_utf8_lossy(&served.stderr)
        );
        assert_eq!(served.stdout, b"shop");
        let (status, _) = caddy.admin("POST", "/stop", &json!({}));
        assert_eq!(status, 200);
    }
}

#[laravel::test(app = crate::app::testing)]
async fn renewal_drops_a_former_clusters_names_and_keeps_fleet_routes_valid(
    _app: laravel::Application,
) {
    let now = Utc::now();
    db::insert_node("member", "member", &[], now).await.unwrap();
    let cluster = db::clusters::insert(
        &db::clusters::Fields {
            name: "Lab".into(),
            tld: Some("test".into()),
            old_orbit_upstream: None,
        },
        now,
    )
    .await
    .unwrap();
    db::clusters::add_member(cluster, "member", now)
        .await
        .unwrap();
    let pki = for_node("member", "orbit").await.unwrap();
    let mut stored = db::pki::intermediate("member").await.unwrap().unwrap();
    assert_eq!(stored.domain, "orbit,test");
    stored.not_after = now + TimeDelta::days(1);
    db::pki::put_intermediate(&stored).await.unwrap();
    db::clusters::remove_member(cluster, "member", now)
        .await
        .unwrap();
    let Renewal::Due(renewed, record) = renewal("member", "orbit", now).await.unwrap() else {
        panic!("membership change should renew the due intermediate");
    };
    assert_eq!(renewed.root, pki.root);
    assert_eq!(record.domain, "orbit");
}
