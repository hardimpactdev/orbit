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

/// `orbit-gateway nats-config` output as it was before the renderer moved to `orbit_proto::nats`, byte for byte.
pub(crate) const GOLDEN_AUTHORIZATION: &str = r##"# Orbit NATS authorization, from `orbit-gateway nats-config`. Public keys only; the seed
# stays in the Gateway's environment (ORBIT_NATS_SEED).
ping_interval: 20s
ping_max: 2
system_account: SYS
accounts {
SYS { exports: [
{ service: "$SYS.REQ.SERVER.*.CONNZ", accounts: [ORBIT] }
{ service: "$SYS.REQ.SERVER.*.KICK", accounts: [ORBIT] }
{ service: "$SYS.REQ.ACCOUNT.ORBIT.CONNZ", accounts: [ORBIT] }
{ stream: "$SYS.ACCOUNT.ORBIT.CONNECT", accounts: [ORBIT] }
{ stream: "$SYS.ACCOUNT.ORBIT.DISCONNECT", accounts: [ORBIT] }
] }
ORBIT { jetstream: enabled, users: [ { nkey: UA245W7G3G7NWBTJMYH4X2ZGMHHPY7LNSV5DKN5VMQKJNUF4U43R47VA, allowed_connection_types: [ STANDARD ] } ]
imports: [
{ service: { account: SYS, subject: "$SYS.REQ.SERVER.*.CONNZ" } }
{ service: { account: SYS, subject: "$SYS.REQ.SERVER.*.KICK" } }
{ service: { account: SYS, subject: "$SYS.REQ.ACCOUNT.ORBIT.CONNZ" } }
{ stream: { account: SYS, subject: "$SYS.ACCOUNT.ORBIT.CONNECT" } }
{ stream: { account: SYS, subject: "$SYS.ACCOUNT.ORBIT.DISCONNECT" } }
]
}
}
# The Gateway admits node nkeys and short-lived realtime WebSocket grants.
authorization { auth_callout { issuer: AD4P6GADBEQFJ65QHZ7P273DUMULP7HOZC22T5KTHCJB7WGHNDGLGTMB, account: ORBIT, auth_users: [ UA245W7G3G7NWBTJMYH4X2ZGMHHPY7LNSV5DKN5VMQKJNUF4U43R47VA ] } }
"##;

/// The WSS form of the same output, with `@PEM@` for the PEM path.
const GOLDEN_WEBSOCKET: &str = r##"
# NATS WebSockets under the Orbit Fleet Root CA.
websocket {
  listen: "10.44.0.7:4223"
  tls { cert_file: "@PEM@", key_file: "@PEM@" }
}
"##;

#[test]
fn nats_config_output_is_byte_identical_to_the_pre_extraction_bytes() {
    let keys = nats_auth::tests::keys();
    assert_eq!(
        keys.server_config().as_bytes(),
        GOLDEN_AUTHORIZATION.as_bytes()
    );
    let root = pki::new_root(Utc::now()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pem = dir.path().join("ws.pem");
    let pem = pem.to_str().unwrap();
    let url = parse_url("wss://nats.orbit:4223").unwrap().unwrap();
    let config = render(&keys, &root, &url, "10.44.0.7:4223", pem).unwrap();
    let expected = format!("{GOLDEN_AUTHORIZATION}{GOLDEN_WEBSOCKET}").replace("@PEM@", pem);
    assert_eq!(config.as_bytes(), expected.as_bytes());
}

fn with_realtime() -> laravel::Application {
    crate::testing::testing_with(|state| state.realtime_url = Some("wss://nats.orbit:4223".into()))
}

/// The Hub prepares the `nats` node's broker config: public keys from the seed, listeners on the node's WireGuard
/// address, the pinned `nats-server`, and a Fleet Root CA leaf whose key shows in no `Debug` output.
#[laravel::test(app = with_realtime)]
async fn hub_prepares_the_broker_config_for_the_nats_node(app: laravel::Application) {
    let state = crate::testing::state(&app).await;
    crate::db::insert_node_with_settings(
        "broker",
        "192.0.2.9",
        &["nats".to_owned()],
        &orbit_proto::RoleSettings::default(),
        Some("10.44.0.9"),
        Utc::now(),
    )
    .await
    .unwrap();
    let node = crate::db::get_node("broker").await.unwrap().unwrap();
    let config = super::broker_config(&state, &node).await.unwrap().unwrap();
    assert_eq!(config.listen.to_string(), "10.44.0.9:4222");
    assert_eq!(config.store_dir, "/var/lib/nats");
    assert_eq!(config.authorization, state.nats_keys.authorization());
    assert_eq!(config.server, orbit_proto::nats::ServerBinary::pinned());
    let ws = config.websocket.as_ref().unwrap();
    assert_eq!(ws.listen.to_string(), "10.44.0.9:4223");
    assert!(ws.key.expose().contains("PRIVATE KEY"));
    let debug = format!("{config:?}");
    assert!(
        !debug.contains("PRIVATE KEY") && !debug.contains(ws.key.expose()),
        "{debug}"
    );
    assert!(!debug.contains(&state.nats_keys.gateway_seed()), "{debug}");
    let der = ::pem::parse(&ws.certificate).unwrap();
    let der = rustls_pki_types::CertificateDer::from(der.contents());
    webpki::EndEntityCert::try_from(&der)
        .unwrap()
        .verify_is_valid_for_subject_name(
            &rustls_pki_types::ServerName::try_from("nats.orbit").unwrap(),
        )
        .unwrap();
    // The rendered nats.conf names the PEM path, never the key.
    assert!(!config.render("/etc/nats/ws.pem").contains("BEGIN"));

    // A node with no WireGuard address yet gets no broker config. One node holds `nats` at most
    // (`node_roles_single_nats`), so the first one gives it up.
    crate::db::delete_role("broker", "nats").await.unwrap();
    crate::db::insert_node("early", "192.0.2.10", &["nats".to_owned()], Utc::now())
        .await
        .unwrap();
    let early = crate::db::get_node("early").await.unwrap().unwrap();
    assert!(
        super::broker_config(&state, &early)
            .await
            .unwrap()
            .is_none()
    );
}
