use std::{
    net::{IpAddr, UdpSocket},
    path::Path,
    time::Duration,
};

use async_nats::{ConnectErrorKind, ConnectOptions, Event, ServerError};
use axum::http::{StatusCode, header};
use chrono::Utc;
use futures::StreamExt as _;
use laravel::{Application, testing::MakesHttpRequests};
use serde_json::{Value, json};

use crate::nats_config::testing::render;
use crate::{
    access::WireGuardNetwork,
    api::tests::{SERVING_NODE, state},
    db, nats_auth, pki,
};

fn live_app() -> Application {
    // Choose a usable local address without sending packets. HTTP rejects loopback as a WireGuard peer.
    let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").unwrap();
    let peer = socket.local_addr().unwrap().ip();
    crate::app::testing_builder(move |state| {
        state.realtime_url = Some(format!("wss://{peer}").into());
    })
    .with_config(move |config, _| {
        config.set(WireGuardNetwork::testing_peer(peer));
    })
    .create()
}

async fn scoped_client(
    url: &str,
    ca: &Path,
    token: &str,
) -> (
    async_nats::Client,
    tokio::sync::mpsc::UnboundedReceiver<String>,
) {
    let (send, errors) = tokio::sync::mpsc::unbounded_channel();
    let client = ConnectOptions::with_token(token.into())
        .add_root_certificates(ca.into())
        .event_callback(move |event| {
            if let Event::ServerError(ServerError::Other(error)) = event {
                let _ = send.send(error);
            }
            std::future::ready(())
        })
        .connect(url)
        .await
        .unwrap();
    (client, errors)
}

#[laravel::test(app = live_app)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_realtime_hud_and_conn_use_http_grants_over_fleet_root_wss(app: Application) {
    let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
        .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
    let s = state(&app).await;
    let url = reqwest::Url::parse(s.realtime_url.as_deref().unwrap()).unwrap();
    let peer = url.host_str().unwrap().parse::<IpAddr>().unwrap();
    let node = "live-realtime-peer";
    db::access::insert_operator_node(node, &peer.to_string(), "macos", Utc::now())
        .await
        .unwrap();
    db::access::add_grant(node, SERVING_NODE, Utc::now())
        .await
        .unwrap();

    app.post("/api/v1/extensions/conn/enable")
        .with_ip(peer)
        .await
        .assert_ok();
    let create_profile = async |name| {
        let response = app
            .post("/api/v1/conn/profiles")
            .with_ip(peer)
            .json(json!({"name": name}))
            .await;
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "{}",
            response.text()
        );
        response.json()["data"]["id"].as_i64().unwrap()
    };
    let first = create_profile("first").await;
    let second = create_profile("second").await;
    let bind = async |profile| {
        app.put("/api/v1/conn/me/profile")
            .with_ip(peer)
            .json(json!({"profile_id": profile}))
            .await
            .assert_ok();
    };
    bind(first).await;

    let root = pki::root().await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ca = dir.path().join("root.pem");
    let pem = dir.path().join("listener.pem");
    let response = app.get("/api/v1/ca/root").with_ip(peer).await;
    assert_eq!(response.status(), StatusCode::OK);
    std::fs::write(&ca, response.text()).unwrap();
    let config = render(
        &s.nats_keys,
        &root,
        &url,
        &format!("{peer}:-1"),
        pem.to_str().unwrap(),
    )
    .unwrap();
    let conf = dir.path().join("nats.conf");
    std::fs::write(
        &conf,
        format!(
            "listen: \"127.0.0.1:-1\"\nports_file_dir: {}\n{config}",
            Value::from(dir.path().to_string_lossy())
        ),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(binary)
        .arg("-c")
        .arg(conf)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let ports = crate::bus::nats_test_ports(dir.path()).await;
    let ws_url = ports["websocket"][0].as_str().unwrap();
    assert!(ws_url.starts_with("wss://"), "{ws_url}");
    let mut live = (*s).clone();
    live.nats = ConnectOptions::with_nkey(s.nats_keys.connect_seed())
        .connect(ports["nats"][0].as_str().unwrap())
        .await
        .unwrap();
    let requests = nats_auth::subscribe(&live.nats).await.unwrap();
    let callout = laravel::task::spawn(nats_auth::serve(live.clone(), requests));

    let mint = async |profile: Option<i64>| {
        let mut request = app.post("/api/v1/realtime/auth").with_ip(peer);
        if let Some(profile) = profile {
            request = request.json(json!({"profile": profile}));
        }
        let before = Utc::now().timestamp();
        let response = request.await;
        let after = Utc::now().timestamp();
        assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let body = response.json();
        let expiry = body["data"]["expires_at"].as_i64().unwrap();
        assert!((before + 900..=after + 900).contains(&expiry));
        body["data"]["token"].as_str().unwrap().to_owned()
    };
    let hud = mint(None).await;
    let conn = mint(Some(first)).await;
    assert!(
        ConnectOptions::with_token(hud.clone())
            .connect(ws_url)
            .await
            .is_err(),
        "accepted an untrusted CA"
    );

    let profile = orbit_proto::subject::profile_events(&s.subject_prefix, first, ">");
    let other_profile = orbit_proto::subject::profile_events(&s.subject_prefix, second, ">");
    let (hud_client, hud_errors) = scoped_client(ws_url, &ca, &hud).await;
    let (conn_client, conn_errors) = scoped_client(ws_url, &ca, &conn).await;
    let fleet = orbit_proto::subject::events_all(&s.subject_prefix);
    let mut hud_events = hud_client.subscribe(fleet.clone()).await.unwrap();
    let mut conn_events = conn_client.subscribe(fleet).await.unwrap();
    let mut conn_profile = conn_client.subscribe(profile.clone()).await.unwrap();

    // The denial confirms that the server processed this client's earlier subscriptions
    // before the Hub publishes from its separate connection.
    for (client, mut errors, forbidden_subject) in [
        (&hud_client, hud_errors, profile),
        (&conn_client, conn_errors, other_profile),
    ] {
        let _denied = client.subscribe(forbidden_subject.clone()).await.unwrap();
        client.flush().await.unwrap();
        let error = tokio::time::timeout(Duration::from_secs(5), errors.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            error.contains("Subscription") && error.contains(&forbidden_subject),
            "{error}"
        );
    }
    let fleet_event = orbit_proto::subject::events(&s.subject_prefix, "node.updated");
    let profile_event =
        orbit_proto::subject::profile_events(&s.subject_prefix, first, "conn.profile.updated");
    for subject in [&fleet_event, &profile_event] {
        live.nats
            .publish(subject.clone(), "event".into())
            .await
            .unwrap();
    }
    live.nats.flush().await.unwrap();
    for (sub, expected) in [
        (&mut hud_events, &fleet_event),
        (&mut conn_events, &fleet_event),
        (&mut conn_profile, &profile_event),
    ] {
        let message = tokio::time::timeout(Duration::from_secs(5), sub.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(message.subject.as_str(), expected);
    }

    let now = Utc::now().timestamp();
    let (expired, _) = s.nats_keys.mint_realtime_grant(
        crate::db::node_ids::require(node).await.unwrap(),
        peer,
        &s.subject_prefix,
        now - 900,
        Some(first),
        None,
    );
    let mut tampered = conn.clone();
    let signature = tampered.find('.').unwrap() + 1;
    let replacement = if tampered.as_bytes()[signature] == b'A' {
        "B"
    } else {
        "A"
    };
    tampered.replace_range(signature..=signature, replacement);
    let denied = async |options: ConnectOptions| {
        let error = options
            .add_root_certificates(ca.clone())
            .connect(ws_url)
            .await
            .unwrap_err();
        assert_eq!(
            error.kind(),
            ConnectErrorKind::AuthorizationViolation,
            "{error}"
        );
    };
    denied(ConnectOptions::new()).await;
    denied(ConnectOptions::with_token(tampered)).await;
    denied(ConnectOptions::with_token(expired)).await;
    bind(second).await;
    denied(ConnectOptions::with_token(conn)).await;

    callout.abort();
    server.kill().await.unwrap();
}
