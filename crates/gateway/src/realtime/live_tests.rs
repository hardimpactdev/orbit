//! Live events end to end through a real `nats-server`: JetStream, the TLS WebSocket listener under a test root CA,
//! and the Gateway's auth callout. Each test runs when `ORBIT_TEST_NATS_SERVER` names a `nats-server` binary (with
//! `openssl` on the path for the test CA); it starts its own server on random ports.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_nats::jetstream::{self, consumer::pull};
use futures::StreamExt as _;
use laravel::Application;
use orbit_extension::live::{LiveEvent, LiveGrants, Resume};
use orbit_proto::live::Part;
use serde_json::{Value, json};

use super::{Hook, drain, queue, stored};
use crate::AppState;
use crate::api::tests::state;

const PREFIX: &str = "omega";
const STREAM: &str = "OMEGA_EVENTS";

/// A running `nats-server` and the Gateway connected to it.
struct Server {
    _process: tokio::process::Child,
    _dir: tempfile::TempDir,
    ws: String,
    ca: PathBuf,
    live: AppState,
}

fn port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn openssl(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("openssl")
        .current_dir(dir)
        .args(args)
        .stderr(std::process::Stdio::null())
        .status()
        .expect("openssl runs");
    assert!(status.success(), "openssl {args:?}");
}

/// A test root CA and a certificate for 127.0.0.1 under it.
fn certificates(dir: &Path) {
    let ec = [
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
    ];
    let mut ca = vec!["req", "-x509"];
    ca.extend(ec);
    ca.extend([
        "-keyout",
        "ca.key",
        "-out",
        "ca.pem",
        "-days",
        "1",
        "-subj",
        "/CN=Orbit test root",
    ]);
    openssl(dir, &ca);
    let mut csr = vec!["req"];
    csr.extend(ec);
    csr.extend([
        "-keyout",
        "server.key",
        "-out",
        "server.csr",
        "-subj",
        "/CN=127.0.0.1",
    ]);
    openssl(dir, &csr);
    std::fs::write(dir.join("san.ext"), "subjectAltName=IP:127.0.0.1\n").unwrap();
    openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            "server.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "server.pem",
            "-days",
            "1",
            "-extfile",
            "san.ext",
        ],
    );
}

/// Starts `nats-server` with JetStream, the TLS WebSocket listener and the Gateway's authorization, connects the
/// Gateway, runs its auth callout and makes the events stream. None when `ORBIT_TEST_NATS_SERVER` is unset.
async fn start(app: &Application) -> Option<Server> {
    let Ok(binary) = std::env::var("ORBIT_TEST_NATS_SERVER") else {
        eprintln!("ORBIT_TEST_NATS_SERVER is not set; skipping the nats-server run");
        return None;
    };
    let s = state(app).await;
    let dir = tempfile::tempdir().unwrap();
    certificates(dir.path());
    let (port, ws_port) = (port(), port());
    let websocket = crate::nats_auth::WebSocket {
        listen: format!("127.0.0.1:{ws_port}"),
        cert: dir.path().join("server.pem").display().to_string(),
        key: dir.path().join("server.key").display().to_string(),
    };
    let conf = dir.path().join("nats.conf");
    std::fs::write(
        &conf,
        format!(
            "listen: 127.0.0.1:{port}\njetstream {{ store_dir: {:?} }}\n{}{}",
            dir.path().join("js").display().to_string(),
            s.nats_keys.server_config(),
            websocket.config()
        ),
    )
    .unwrap();
    let process = tokio::process::Command::new(binary)
        .arg("-c")
        .arg(&conf)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let url = format!("nats://127.0.0.1:{port}");
    let mut gateway = None;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(c) = async_nats::ConnectOptions::with_nkey(s.nats_keys.gateway_seed())
            .connect(&url)
            .await
        {
            gateway = Some(c);
            break;
        }
    }
    let mut live = (*s).clone();
    live.nats = gateway.expect("the Gateway connects to nats-server");
    live.token = "api-token".into();
    live.subject_prefix = PREFIX.into();
    live.realtime_url = Some(format!("wss://127.0.0.1:{ws_port}").into());
    tokio::spawn(crate::nats_auth::run(live.clone()));
    jetstream::new(live.nats.clone())
        .get_or_create_stream(super::events_stream(PREFIX))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    // Nothing queued before this test goes to its clients.
    drain(&live, |_, _| std::future::ready(true)).await.unwrap();
    Some(Server {
        ca: dir.path().join("ca.pem"),
        _process: process,
        _dir: dir,
        ws: format!("wss://127.0.0.1:{ws_port}"),
        live,
    })
}

impl Server {
    fn hook(&self) -> Hook {
        Hook {
            state: self.live.clone(),
        }
    }

    /// Grants client `client` of `profile` and connects it over the TLS WebSocket listener, trusting only the test CA.
    async fn client(&self, profile: i64, client: &str, resume: Resume) -> async_nats::Client {
        let grant = self.hook().grant(profile, client, resume).await.unwrap();
        async_nats::ConnectOptions::with_token(grant.token)
            .custom_inbox_prefix(format!("_INBOX.p{profile}-{client}"))
            .add_root_certificates(self.ca.clone())
            .request_timeout(Some(Duration::from_secs(1)))
            .connect(&self.ws)
            .await
            .expect("a granted client connects over wss")
    }

    /// Queues the events through the publish hook and sends them to the stream.
    async fn send(&self, events: &[LiveEvent]) {
        for event in events {
            queue(event).await.unwrap();
        }
        let js = jetstream::new(self.live.nats.clone());
        drain(&self.live, |subject, payload| stored(&js, subject, payload))
            .await
            .unwrap();
    }
}

/// What a client's consumer delivers now: (stream sequence, envelope), each acknowledged.
async fn pull(
    client: &async_nats::Client,
    profile: i64,
    name: &str,
    part: Part,
) -> Vec<(u64, Value)> {
    let consumer = jetstream::new(client.clone())
        .get_consumer_from_stream::<pull::Config, _, _>(
            orbit_proto::stream::client_consumer(profile, name, part),
            STREAM,
        )
        .await
        .expect("the client reads its own consumer");
    let mut messages = consumer
        .fetch()
        .max_messages(20)
        .expires(Duration::from_millis(500))
        .messages()
        .await
        .expect("the client pulls from its own consumer");
    let mut out = Vec::new();
    while let Some(msg) = messages.next().await {
        let msg = msg.unwrap();
        let sequence = msg.info().unwrap().stream_sequence;
        out.push((sequence, serde_json::from_slice(&msg.payload).unwrap()));
        msg.ack().await.unwrap();
    }
    out
}

fn types(events: &[(u64, Value)]) -> Vec<String> {
    events
        .iter()
        .map(|(_, e)| format!("{}#{}", e["type"].as_str().unwrap(), e["data"]["n"]))
        .collect()
}

fn profile_event(profile: i64, n: i64) -> LiveEvent {
    LiveEvent::profile(
        profile,
        "conn.profile.updated",
        profile,
        json!({"profile_id": profile, "n": n}),
    )
}

fn fleet_event(n: i64) -> LiveEvent {
    LiveEvent::fleet("task.updated", n, json!({"n": n}))
}

#[laravel::test(app = crate::app::testing)]
async fn a_profile_credential_reads_the_record_events_and_only_its_own_profile_events(
    app: Application,
) {
    let Some(server) = start(&app).await else {
        return;
    };
    let one = server.client(1, "a", Resume::default()).await;
    server
        .send(&[fleet_event(1), profile_event(1, 2), profile_event(2, 3)])
        .await;
    assert_eq!(
        types(&pull(&one, 1, "a", Part::Fleet).await),
        ["task.updated#1"]
    );
    let own = pull(&one, 1, "a", Part::Profile).await;
    assert_eq!(types(&own), ["conn.profile.updated#2"]);
    assert_eq!(own[0].1["id"], 1);
    assert!(own[0].1["at"].is_string());
}

#[laravel::test(app = crate::app::testing)]
async fn a_profile_credential_is_refused_another_profiles_subjects_and_consumers(app: Application) {
    let Some(server) = start(&app).await else {
        return;
    };
    let two = server.client(2, "b", Resume::default()).await;
    let one = server.client(1, "a", Resume::default()).await;
    let js = jetstream::new(one.clone());

    // Profile 2's consumer: neither read nor pulled.
    assert!(
        js.get_consumer_from_stream::<pull::Config, _, _>("p2-b-profile", STREAM)
            .await
            .is_err(),
        "profile 1 read profile 2's consumer"
    );
    assert!(
        one.request(
            format!("$JS.API.CONSUMER.MSG.NEXT.{STREAM}.p2-b-profile"),
            "{\"batch\":1}".into()
        )
        .await
        .is_err(),
        "profile 1 pulled from profile 2's consumer"
    );
    // No consumer of its own making: not on profile 2's subjects, not on every profile, not a push consumer.
    for filter in ["omega.profiles.2.>", "omega.profiles.>", "omega.events.>"] {
        let made = js
            .create_consumer_on_stream(
                pull::Config {
                    name: Some("p1-a-own".into()),
                    filter_subject: filter.into(),
                    ..Default::default()
                },
                STREAM,
            )
            .await;
        assert!(made.is_err(), "profile 1 made a consumer on {filter}");
    }
    // No plain subscription to profile 2's subjects or inbox.
    let mut peek = one.subscribe("omega.profiles.2.>").await.unwrap();
    let mut inbox = one.subscribe("_INBOX.p2-b.>").await.unwrap();
    one.flush().await.unwrap();
    server.send(&[profile_event(2, 9)]).await;
    for sub in [&mut peek, &mut inbox] {
        assert!(
            tokio::time::timeout(Duration::from_millis(500), sub.next())
                .await
                .map_or(true, |m| m.is_none()),
            "profile 1 received a profile 2 message"
        );
    }
    // Profile 2 has it.
    assert_eq!(
        types(&pull(&two, 2, "b", Part::Profile).await),
        ["conn.profile.updated#9"]
    );
    // And nothing reached profile 1's own consumer.
    let one = server.client(1, "a", Resume::default()).await;
    assert!(pull(&one, 1, "a", Part::Profile).await.is_empty());
}

#[laravel::test(app = crate::app::testing)]
async fn a_client_that_reconnects_reads_what_it_missed(app: Application) {
    let Some(server) = start(&app).await else {
        return;
    };
    let client = server.client(1, "r", Resume::default()).await;
    server.send(&[fleet_event(1)]).await;
    let first = pull(&client, 1, "r", Part::Fleet).await;
    assert_eq!(types(&first), ["task.updated#1"]);
    let last = first[0].0;
    drop(client);

    // Missed while away; the consumer still lives, so a new credential reads on where it left off.
    server.send(&[fleet_event(2), fleet_event(3)]).await;
    let back = server.client(1, "r", Resume::default()).await;
    assert_eq!(
        types(&pull(&back, 1, "r", Part::Fleet).await),
        ["task.updated#2", "task.updated#3"]
    );
    drop(back);

    // Missed while away long enough that the consumer is gone: the Gateway makes it again after `after`.
    server.send(&[fleet_event(4)]).await;
    let js = jetstream::new(server.live.nats.clone());
    js.get_stream(STREAM)
        .await
        .unwrap()
        .delete_consumer("p1-r-fleet")
        .await
        .unwrap();
    let back = server
        .client(
            1,
            "r",
            Resume {
                fleet: Some(last),
                profile: None,
            },
        )
        .await;
    assert_eq!(
        types(&pull(&back, 1, "r", Part::Fleet).await),
        ["task.updated#2", "task.updated#3", "task.updated#4"]
    );
}
