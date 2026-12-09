use super::{parse_url, render};
use crate::{nats_auth, pki};
use chrono::Utc;
#[test]
fn realtime_discovery_accepts_only_wss_urls_without_credentials() {
    for url in [
        "wss://nats.orbit:4223",
        "wss://10.44.0.7:4223",
        "wss://[fd00::7]:4223",
    ] {
        assert!(parse_url(url).unwrap().is_some(), "{url}");
    }
    for url in [
        "ws://nats.orbit:4223",
        "nats://nats.orbit",
        "wss://",
        "wss://nats.orbit:0",
        "wss://user:secret@nats.orbit",
    ] {
        assert!(parse_url(url).is_err(), "{url}");
    }
    assert!(parse_url("").unwrap().is_none());
}

#[test]
fn nats_config_writes_a_dns_leaf_and_replaces_the_private_pem() {
    let keys = nats_auth::tests::keys();
    let root = pki::new_root(Utc::now()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pem = dir.path().join("listener.pem");
    let url = parse_url("wss://nats.orbit:4223").unwrap().unwrap();
    let render_config =
        || render(&keys, &root, &url, "10.44.0.7:4223", pem.to_str().unwrap()).unwrap();
    let config = render_config();
    assert!(config.contains("listen: \"10.44.0.7:4223\""));
    assert!(config.contains("tls { cert_file:"));
    assert!(!config.contains("BEGIN"));
    let original = std::fs::read(&pem).unwrap();
    assert_eq!(render_config(), config);
    let renewed = std::fs::read(&pem).unwrap();
    assert!(original != renewed);
    let blocks = ::pem::parse_many(renewed).unwrap();
    assert_eq!(
        blocks.iter().map(::pem::Pem::tag).collect::<Vec<_>>(),
        ["CERTIFICATE", "PRIVATE KEY"]
    );
    let der = rustls_pki_types::CertificateDer::from(blocks[0].contents());
    let cert = webpki::EndEntityCert::try_from(&der).unwrap();
    cert.verify_is_valid_for_subject_name(
        &rustls_pki_types::ServerName::try_from("nats.orbit").unwrap(),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(pem.metadata().unwrap().permissions().mode() & 0o777, 0o640);
}
