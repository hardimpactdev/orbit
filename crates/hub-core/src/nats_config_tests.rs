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

/// `orbit-gateway nats-config` output, byte for byte.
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
{ stream: "$SYS.ACCOUNT.*.CONNECT", accounts: [ORBIT] }
{ stream: "$SYS.ACCOUNT.*.DISCONNECT", accounts: [ORBIT] }
] }
ORBIT { jetstream: { max_mem: 512M, max_file: -1 }, users: [ { nkey: UA245W7G3G7NWBTJMYH4X2ZGMHHPY7LNSV5DKN5VMQKJNUF4U43R47VA, allowed_connection_types: [ STANDARD ] } ]
imports: [
{ service: { account: SYS, subject: "$SYS.REQ.SERVER.*.CONNZ" } }
{ service: { account: SYS, subject: "$SYS.REQ.SERVER.*.KICK" } }
{ service: { account: SYS, subject: "$SYS.REQ.ACCOUNT.ORBIT.CONNZ" } }
{ stream: { account: SYS, subject: "$SYS.ACCOUNT.*.CONNECT" } }
{ stream: { account: SYS, subject: "$SYS.ACCOUNT.*.DISCONNECT" } }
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

/// A running broker takes the account's memory cap from its `nats-auth.conf` include alone, on SIGHUP, and `nats-server`
/// accepts every form the renderer writes.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_the_memory_cap_validates_and_reloads_over_an_uncapped_account() {
    use async_nats::jetstream::{self, stream};

    const CAPPED: &str = "jetstream: { max_mem: 512M, max_file: -1 }";
    // `nats-server` reads `M` as a million bytes.
    const MAX_MEM: i64 = 512_000_000;
    let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
        .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
    let keys = nats_auth::tests::keys();
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).to_str().unwrap().to_owned();
    let root = pki::new_root(Utc::now()).unwrap();
    let url = parse_url("wss://nats.orbit:4223").unwrap().unwrap();
    let pem = path("ws.pem");
    let websocket = render(&keys, &root, &url, "127.0.0.1:4223", &pem).unwrap();

    let (main, auth, log) = (path("nats.conf"), path("nats-auth.conf"), path("nats.log"));
    let main_config = format!(
        "listen: \"127.0.0.1:-1\"\nports_file_dir: {:?}\nlog_file: {log:?}\n\
         jetstream {{ store_dir: {:?} }}\ninclude nats-auth.conf\n",
        dir.path(),
        path("js"),
    );
    std::fs::write(&main, &main_config).unwrap();
    let accepts = |config: &str| {
        let output = std::process::Command::new(&binary)
            .args(["-t", "-c", config])
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{config}: {stderr}");
    };
    for include in [&websocket, &keys.server_config()] {
        std::fs::write(&auth, include).unwrap();
        accepts(&main);
    }
    for with_websocket in [false, true] {
        let broker = orbit_proto::nats::BrokerConfig {
            listen: "127.0.0.1:4222".parse().unwrap(),
            store_dir: path("js"),
            authorization: keys.authorization(),
            websocket: with_websocket.then(|| orbit_proto::nats::Websocket {
                listen: "127.0.0.1:4223".parse().unwrap(),
                certificate: String::new(),
                key: orbit_proto::nats::Secret::new(""),
            }),
            server: orbit_proto::nats::ServerBinary::pinned(),
        };
        let whole = path("whole.conf");
        std::fs::write(&whole, broker.render(&pem)).unwrap();
        accepts(&whole);
    }

    // The broker starts on the account as Orbit rendered it before the cap.
    let capped = keys.server_config();
    let uncapped = capped.replace(CAPPED, "jetstream: enabled");
    assert_ne!(uncapped, capped);
    std::fs::write(&auth, uncapped).unwrap();
    let server = tokio::process::Command::new(&binary)
        .args(["-c", &main])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let ports = crate::bus::nats_test_ports(dir.path()).await;
    let client = async_nats::ConnectOptions::with_nkey(keys.connect_seed())
        .connect(ports["nats"][0].as_str().unwrap())
        .await
        .unwrap();
    let js = jetstream::new(client);
    let config = |name: &str, storage, max_bytes| stream::Config {
        name: name.into(),
        subjects: vec![name.into()],
        storage,
        max_bytes,
        ..Default::default()
    };
    js.create_stream(config("kept", stream::StorageType::File, -1))
        .await
        .unwrap();
    let publish = async || {
        let ack = js.publish("kept", "file".into()).await.unwrap();
        ack.await.unwrap().sequence
    };
    assert_eq!(publish().await, 1);
    assert_eq!(js.query_account().await.unwrap().limits.max_memory, None);

    std::fs::write(&auth, capped).unwrap();
    let pid = server.id().unwrap().to_string();
    let hangup = std::process::Command::new("kill")
        .args(["-HUP", &pid])
        .status()
        .unwrap();
    assert!(hangup.success());
    let reloaded = async {
        while !std::fs::read_to_string(&log)
            .unwrap()
            .contains("Reloaded server configuration")
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), reloaded)
        .await
        .expect("nats-server reloads its configuration");

    let limits = js.query_account().await.unwrap().limits;
    assert_eq!(
        (limits.max_memory, limits.max_storage),
        (Some(MAX_MEM), None)
    );
    assert_eq!(publish().await, 2, "the file stream keeps its data");
    js.create_stream(config("new", stream::StorageType::File, MAX_MEM + 1))
        .await
        .expect("the memory cap does not bound files");
    for (name, storage, max_bytes) in [
        ("memory", stream::StorageType::Memory, MAX_MEM + 1),
        // No account cap, so the server's own disk limit refuses it.
        ("disk", stream::StorageType::File, i64::MAX / 2),
    ] {
        let refused = js.create_stream(config(name, storage, max_bytes)).await;
        assert!(refused.is_err(), "{name}");
    }
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(!log.contains("[ERR]"), "{log}");
    assert_eq!(std::fs::read_to_string(&main).unwrap(), main_config);
}

/// The real `nats-server` accepts every config the renderer makes: each Hub user phase, with and without WebSockets.
#[test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
fn live_nats_server_accepts_every_rendered_config() {
    use crate::db::nats_user::Phase;
    use orbit_proto::nats::{BrokerConfig, Secret, ServerBinary, Websocket};

    let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
        .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
    let dir = tempfile::tempdir().unwrap();
    let pem = dir.path().join("ws.pem");
    let pem = pem.to_str().unwrap();
    let url = parse_url("wss://nats.orbit:4223").unwrap().unwrap();
    let root = pki::new_root(Utc::now()).unwrap();
    // Writes the PEM the WebSocket listener names.
    render(
        &nats_auth::tests::keys(),
        &root,
        &url,
        "10.44.0.7:4223",
        pem,
    )
    .unwrap();
    for phase in [Phase::Legacy, Phase::Admitted, Phase::Active] {
        for websocket in [false, true] {
            let config = BrokerConfig {
                listen: "10.44.0.9:4222".parse().unwrap(),
                store_dir: dir.path().join("js").to_str().unwrap().to_owned(),
                authorization: nats_auth::tests::keys().in_phase(phase).authorization(),
                websocket: websocket.then(|| Websocket {
                    listen: "10.44.0.9:4223".parse().unwrap(),
                    certificate: String::new(),
                    key: Secret::new(""),
                }),
                server: ServerBinary::pinned(),
            };
            let conf = dir.path().join("nats.conf");
            std::fs::write(&conf, config.render(pem)).unwrap();
            let checked = std::process::Command::new(&binary)
                .args(["-t", "-c"])
                .arg(&conf)
                .output()
                .unwrap();
            assert!(
                checked.status.success(),
                "{phase:?}, websocket {websocket}: {}",
                String::from_utf8_lossy(&checked.stderr)
            );
        }
    }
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
