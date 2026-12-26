use super::{parse_url, render, render_at};
use crate::{nats_auth, pki};
use chrono::{TimeDelta, Utc};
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
fn nats_config_reuses_valid_pem_and_reissues_when_expiring_or_mismatched() {
    let keys = nats_auth::tests::keys();
    let now = Utc::now();
    let root = pki::new_root(now).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pem = dir.path().join("listener.pem");
    let url = parse_url("wss://nats.orbit:4223").unwrap().unwrap();
    let config = render_at(
        &keys,
        &root,
        &url,
        "10.44.0.7:4223",
        pem.to_str().unwrap(),
        now,
    )
    .unwrap();
    assert!(config.contains("listen: \"10.44.0.7:4223\""));
    assert!(config.contains("tls { cert_file:"));
    assert!(!config.contains("BEGIN"));
    let original = std::fs::read(&pem).unwrap();

    // Still valid: the PEM is reused untouched and not re-issued.
    assert_eq!(
        render_at(
            &keys,
            &root,
            &url,
            "10.44.0.7:4223",
            pem.to_str().unwrap(),
            now + TimeDelta::days(30),
        )
        .unwrap(),
        config
    );
    assert_eq!(
        std::fs::read(&pem).unwrap(),
        original,
        "valid PEM must not be re-issued"
    );

    // Within RENEW_DAYS of expiry: the PEM is re-issued.
    render_at(
        &keys,
        &root,
        &url,
        "10.44.0.7:4223",
        pem.to_str().unwrap(),
        now + TimeDelta::days(365 - pki::RENEW_DAYS + 1),
    )
    .unwrap();
    let renewed = std::fs::read(&pem).unwrap();
    assert_ne!(renewed, original, "expiring PEM must be re-issued");

    // A different Fleet Root CA forces re-issue.
    let other_root = pki::new_root(now).unwrap();
    render_at(
        &keys,
        &other_root,
        &url,
        "10.44.0.7:4223",
        pem.to_str().unwrap(),
        now,
    )
    .unwrap();
    let rotated = std::fs::read(&pem).unwrap();
    assert_ne!(rotated, renewed, "PEM under an old root must be re-issued");

    // A different host forces re-issue (and IPv4/IPv6 SANs are verified too).
    let ip_url = parse_url("wss://10.44.0.7:4223").unwrap().unwrap();
    render_at(
        &keys,
        &other_root,
        &ip_url,
        "10.44.0.7:4223",
        pem.to_str().unwrap(),
        now,
    )
    .unwrap();
    let ip_pem = std::fs::read(&pem).unwrap();
    assert_ne!(ip_pem, rotated, "PEM for another host must be re-issued");
    render_at(
        &keys,
        &other_root,
        &ip_url,
        "10.44.0.7:4223",
        pem.to_str().unwrap(),
        now + TimeDelta::days(1),
    )
    .unwrap();
    assert_eq!(
        std::fs::read(&pem).unwrap(),
        ip_pem,
        "valid IP SAN PEM must be reused"
    );

    // Final DNS check and mode.
    render_at(
        &keys,
        &root,
        &url,
        "10.44.0.7:4223",
        pem.to_str().unwrap(),
        now,
    )
    .unwrap();
    let dns_pem = std::fs::read(&pem).unwrap();
    let blocks = ::pem::parse_many(dns_pem).unwrap();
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

/// The whole `orbit-gateway nats-config` output, byte for byte.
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
ORBIT { jetstream: { max_file: 40G, max_mem: 512M }, users: [ { nkey: UA245W7G3G7NWBTJMYH4X2ZGMHHPY7LNSV5DKN5VMQKJNUF4U43R47VA, allowed_connection_types: [ STANDARD ] } ]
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
fn nats_config_output_is_byte_identical_to_the_golden_bytes() {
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
    assert!(!debug.contains(&state.nats_keys.connect_seed()), "{debug}");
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

/// `nats-server` accepts every config Orbit renders: the authorization a broker includes beside its own
/// `jetstream { store_dir }`, and the whole config of the `nats` role, each with and without WebSocket.
#[test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
fn live_nats_server_accepts_every_rendered_config() {
    let binary = std::env::var("ORBIT_TEST_NATS_SERVER").unwrap();
    let keys = nats_auth::tests::keys();
    let root = pki::new_root(Utc::now()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let pem = dir.path().join("ws.pem");
    let pem = pem.to_str().unwrap();
    let store = dir.path().join("js");
    let store = store.to_str().unwrap();
    let url = parse_url("wss://nats.orbit:4223").unwrap().unwrap();
    let check = |name: &str, text: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, text).unwrap();
        let output = std::process::Command::new(&binary)
            .arg("-t")
            .arg("-c")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };

    let with_websocket = render(&keys, &root, &url, "127.0.0.1:4223", pem).unwrap();
    for auth in [keys.server_config(), with_websocket] {
        std::fs::write(dir.path().join("nats-auth.conf"), auth).unwrap();
        check(
            "including.conf",
            &format!("jetstream {{ store_dir: \"{store}\" }}\ninclude nats-auth.conf\n"),
        );
    }

    let mut config = orbit_proto::nats::BrokerConfig {
        listen: "127.0.0.1:4222".parse().unwrap(),
        store_dir: store.to_owned(),
        authorization: keys.authorization(),
        websocket: None,
        server: orbit_proto::nats::ServerBinary::pinned(),
    };
    check("whole.conf", &config.render(pem));
    config.websocket = Some(orbit_proto::nats::Websocket {
        listen: "127.0.0.1:4223".parse().unwrap(),
        certificate: String::new(),
        key: orbit_proto::nats::Secret::new(""),
    });
    check("whole-websocket.conf", &config.render(pem));
}

/// The running broker enforces the account's caps, and they leave room for the two object buckets of every node.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_account_is_capped_and_still_fits_every_nodes_buckets() {
    use orbit_proto::object::{in_bucket, out_bucket};

    let live = nats_auth::tests::Live::boot().await;
    let js = async_nats::jetstream::new(live.gateway.clone());
    for node in ["a", "b", "c"] {
        for bucket in [in_bucket("alt", node), out_bucket("alt", node)] {
            crate::objects::bucket(&live.gateway, bucket).await.unwrap();
        }
    }
    let account = js.query_account().await.unwrap();
    assert_eq!(account.limits.max_storage, Some(40_000_000_000));
    assert_eq!(account.limits.max_memory, Some(512_000_000));
    assert_eq!(account.streams, 6);

    // Asking again finds the bucket and what it holds.
    let store = crate::objects::bucket(&live.gateway, in_bucket("alt", "a"))
        .await
        .unwrap();
    store.put("kept", &mut &b"bytes"[..]).await.unwrap();
    let again = crate::objects::bucket(&live.gateway, in_bucket("alt", "a"))
        .await
        .unwrap();
    assert_eq!(again.info("kept").await.unwrap().size, 5);
    assert_eq!(js.query_account().await.unwrap().streams, 6);
}
