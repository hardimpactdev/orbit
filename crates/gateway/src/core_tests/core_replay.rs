use std::net::{IpAddr, UdpSocket};
use std::time::Duration;

use async_nats::{Client, ConnectOptions, jetstream};
use axum::http::StatusCode;
use chrono::Utc;
use futures::{FutureExt as _, StreamExt as _};
use laravel::{
    Application,
    container::Inject,
    http::{Next, Request, Response, middleware},
    testing::MakesHttpRequests,
};
use serde_json::{Value, json};

use super::core_realtime as tests;
use crate::realtime::replay;
use crate::{
    AppState,
    access::WireGuardNetwork,
    api::tests::{SERVING_NODE, TestState, state},
    db::{self, instances},
    nats_auth,
};

const WAIT: Duration = Duration::from_secs(8);
const AUTH: &str = "/api/v1/realtime/auth";

fn app() -> Application {
    // Find a local address the HTTP WireGuard middleware will accept, without sending a packet.
    let socket = UdpSocket::bind("0.0.0.0:0").unwrap();
    socket.connect("192.0.2.1:9").unwrap();
    let peer = socket.local_addr().unwrap().ip();
    tests::live_builder(peer)
        .with_config(move |config, _| {
            config.set(WireGuardNetwork::testing_peer(peer));
        })
        .with_middleware(|middleware, _| {
            middleware.append(wrap_transaction);
        })
        .create()
}

async fn assert_no_pending_mutations(state: &AppState) {
    crate::realtime::drain(state, |subject, _| {
        assert!(
            !(subject.contains(".task.")
                || subject.contains(".instance.")
                || subject.contains(".conn.profile.")),
            "mutation sent before its commit: {subject}"
        );
        std::future::ready(true)
    })
    .await;
}

#[middleware]
async fn wrap_transaction(state: Inject<AppState>, request: Request, next: Next) -> Response {
    let Some(action) = request.header("x-test-transaction").map(str::to_owned) else {
        return next.run(request).await;
    };
    let mut response = None;
    let rollback = action == "rollback";
    let result = db::transaction(async |_| {
        response = Some(next.run(request).await);
        assert_no_pending_mutations(&state).await;
        if rollback {
            return Err(laravel::Error::msg("rolled back by the test"));
        }
        Ok(())
    })
    .await;
    assert_eq!(result.is_err(), rollback);
    response.unwrap()
}

async fn bind(app: &Application, peer: IpAddr, profile: i64) {
    app.put("/api/v1/conn/me/profile")
        .with_ip(peer)
        .json(json!({"profile_id": profile}))
        .await
        .assert_ok();
}

async fn grant(app: &Application, peer: IpAddr, profile: i64, after: Option<u64>) -> Value {
    let response = app
        .post(AUTH)
        .with_ip(peer)
        .json(json!({"profile": profile, "replay": {"after": after}}))
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    assert_eq!(response.headers()["cache-control"], "no-store");
    response.json()["data"].clone()
}

async fn connect(live: &nats_auth::tests::Live, grant: &Value) -> Client {
    ConnectOptions::with_token(grant["token"].as_str().unwrap().to_owned())
        .custom_inbox_prefix(grant["replay"]["inbox_prefix"].as_str().unwrap())
        .connect(&live.websocket_url)
        .await
        .unwrap()
}

async fn next_mutation(client: &Client, grant: &Value) -> (u64, Value) {
    let subject = grant["replay"]["subject"].as_str().unwrap().to_owned();
    let inbox = client.new_inbox();
    let mut replies = client.subscribe(inbox.clone()).await.unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            client
                .publish_with_reply(subject.clone(), inbox.clone(), r#"{"batch":1}"#.into())
                .await
                .unwrap();
            let message = replies.next().await.unwrap();
            assert!(message.status.is_none(), "{message:?}");
            let message = jetstream::Message {
                message,
                context: jetstream::new(client.clone()),
            };
            let event: Value = serde_json::from_slice(&message.payload).unwrap();
            if event["type"] != "activity.created" {
                return (message.info().unwrap().stream_sequence, event);
            }
        }
    })
    .await
    .expect("client receives an ordered mutation")
}

async fn patch(s: &TestState, peer: IpAddr, profile: i64, version: u64, tx: &str) -> Value {
    let response = s
        .app
        .patch(format!("/api/v1/conn/profiles/{profile}/settings"))
        .with_ip(peer)
        .header("x-test-transaction", tx)
        .json(json!({"sections":{"devices.desktop":{
            "version":version, "value":{"schema":1,"values":{"label":"private profile settings"}}
        }}}))
        .await;
    assert_eq!(response.status(), StatusCode::OK, "{}", response.text());
    response.json()["data"].clone()
}

#[laravel::test(app = app)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_realtime_jetstream_replays_commits_and_only_the_granted_profile(
    app: Application,
) {
    let live = app.resolve::<nats_auth::tests::Live>().await;
    let s = state(&app).await;
    let peer: IpAddr = live
        .websocket_url
        .parse::<async_nats::ServerAddr>()
        .unwrap()
        .host()
        .parse()
        .unwrap();
    db::access::insert_operator_node("conn-client", &peer.to_string(), "macos", Utc::now())
        .await
        .unwrap();
    db::access::add_grant("conn-client", SERVING_NODE, Utc::now())
        .await
        .unwrap();
    db::insert_node("dev", "10.0.0.5", &[], Utc::now())
        .await
        .unwrap();
    let post = async |path: &str, body: Value, status| {
        let response = app.post(path).with_ip(peer).json(body).await;
        assert_eq!(response.status(), status, "{}", response.text());
        response.json()["data"].clone()
    };
    let project = post(
        "/api/v1/projects",
        json!({"slug":"shop", "type":"laravel-app", "repository_url":"https://github.com/acme/shop.git", "root":"public"}),
        StatusCode::CREATED,
    )
    .await["id"].as_i64().unwrap();
    for slug in ["ai-router", "tasks", "conn"] {
        app.post(format!("/api/v1/extensions/{slug}/enable"))
            .with_ip(peer)
            .await
            .assert_ok();
    }
    let create_profile = async |name| {
        post(
            "/api/v1/conn/profiles",
            json!({"name": name}),
            StatusCode::CREATED,
        )
        .await["id"]
            .as_i64()
            .unwrap()
    };
    let first = create_profile("first").await;
    let second = create_profile("second").await;
    bind(&app, peer, first).await;
    crate::realtime::drain(&s, |_, _| std::future::ready(true)).await;

    let requests = nats_auth::subscribe(&s.nats).await.unwrap();
    let pulls = replay::start(&s).await.unwrap();
    let callout = laravel::task::spawn(nats_auth::serve((*s).clone(), requests));
    let relay = laravel::task::spawn(replay::serve((*s).clone(), pulls));

    let initial = grant(&app, peer, first, None).await;
    assert_eq!(initial["replay"]["stream"], "ORBIT_EVENTS");
    assert_eq!(initial["replay"]["after"], 0);
    let documented: Value =
        serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
    let documented = &documented["paths"]["/api/v1/realtime/auth"]["post"]["responses"]["200"]["content"]
        ["application/json"]["schema"]["properties"]["data"]["properties"]["replay"];
    let mut served: Vec<&String> = initial["replay"].as_object().unwrap().keys().collect();
    let mut declared: Vec<&String> = documented["properties"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    served.sort_unstable();
    declared.sort_unstable();
    assert_eq!(served, declared, "the replay grant is the documented one");
    let initial_client = connect(&live, &initial).await;

    let response = app
        .post(AUTH)
        .with_ip(peer)
        .json(json!({"replay": {"after": 0}}))
        .await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let response = app
        .post(AUTH)
        .with_ip(peer)
        .json(json!({"profile":second, "replay":{}}))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let response = app
        .post(AUTH)
        .with_ip(peer)
        .json(json!({"profile":first, "replay":{"after":10000}}))
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        response.json()["error"]["code"],
        "realtime.cursor_unavailable"
    );

    let new_instance = |name: &str| instances::NewInstance {
        project_id: project,
        node: "dev".into(),
        worker_node: None,
        name: name.into(),
        branch: Some("https://git:fixture-branch-secret@example.org".into()),
        root: None,
        domain: None,
        source_instance_id: None,
        environment: json!({"API_KEY": "fixture-instance-secret"})
            .as_object()
            .unwrap()
            .clone(),
    };
    let result: laravel::Result<()> = db::transaction(async |_| {
        instances::insert(&new_instance("rolled-back"), Utc::now()).await?;
        assert_no_pending_mutations(&s).await;
        Err(laravel::Error::msg("rolled back by the test"))
    })
    .await;
    assert!(result.is_err());
    let create_task = async |tx| {
        let response = app
            .post("/api/v1/tasks")
            .with_ip(peer)
            .header("x-test-transaction", tx)
            .json(json!({
                "project_id": project, "title": "Task", "brief": "private task brief",
                "objectives": [{
                    "id": "replay", "position": 1, "title": "Verify task replay",
                    "verify_note": "Confirm the replay omits fixture-private-objective."
                }]
            }))
            .await;
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "{}",
            response.text()
        );
        response.json()["data"]["id"].as_i64().unwrap()
    };
    create_task("rollback").await;
    assert_eq!(patch(&s, peer, first, 0, "rollback").await["version"], 2);
    assert_no_pending_mutations(&s).await;

    let instance = instances::insert(&new_instance("committed"), Utc::now())
        .await
        .unwrap();
    let publisher = laravel::task::spawn(crate::realtime::run((*s).clone()));
    let (checkpoint, created) = next_mutation(&initial_client, &initial).await;
    assert_eq!(created["type"], "instance.created");
    assert_eq!(created["id"], instance.id);
    assert_eq!(created["data"]["name"], "committed");
    assert!(!created.to_string().contains("fixture-branch-secret"));
    assert!(!created.to_string().contains("fixture-instance-secret"));
    assert!(
        created["data"]["branch"]
            .as_str()
            .unwrap()
            .contains("[REDACTED]")
    );
    drop(initial_client);

    let task = create_task("commit").await;
    app.patch(format!("/api/v1/tasks/{task}"))
        .with_ip(peer)
        .json(json!({"title": "Changed while disconnected"}))
        .await
        .assert_ok();
    // A Hub annotation change while disconnected replays as the opaque fleet invalidation; its JetStream sequence is
    // the transport's replay position, not the annotation read cursor.
    crate::realtime::annotation_invalidated().await.unwrap();
    bind(&app, peer, second).await;
    let second_grant = grant(&app, peer, second, Some(checkpoint)).await;
    let second_client = connect(&live, &second_grant).await;
    assert_eq!(patch(&s, peer, second, 0, "commit").await["version"], 2);
    bind(&app, peer, first).await;
    assert_eq!(patch(&s, peer, first, 0, "commit").await["version"], 2);
    let first_grant = grant(&app, peer, first, Some(checkpoint)).await;
    let first_client = connect(&live, &first_grant).await;

    // A grant can pull only to its own inbox, even if it supplies a valid reply address.
    let foreign_inbox = first_client.new_inbox();
    let mut foreign_replies = first_client.subscribe(foreign_inbox.clone()).await.unwrap();
    first_client.flush().await.unwrap();
    second_client
        .publish_with_reply(
            second_grant["replay"]["subject"]
                .as_str()
                .unwrap()
                .to_owned(),
            foreign_inbox,
            r#"{"batch":64}"#.into(),
        )
        .await
        .unwrap();

    let mut fleet_seq = checkpoint;
    for (kind, id, data) in [
        ("task.created", None, json!({"task_id": task})),
        ("task.updated", None, json!({"task_id": task})),
        (
            "annotation.invalidated",
            Some(json!("annotations")),
            json!({}),
        ),
    ] {
        let (seq, event) = next_mutation(&first_client, &first_grant).await;
        assert!(seq > fleet_seq);
        assert_eq!(event["type"], kind);
        if let Some(id) = id {
            assert_eq!(event["id"], id);
        }
        assert_eq!(event["data"], data);
        assert!(!event.to_string().contains("fixture-private-objective"));
        assert_eq!(next_mutation(&second_client, &second_grant).await.0, seq);
        fleet_seq = seq;
    }
    assert!(foreign_replies.next().now_or_never().is_none());

    let (second_seq, second_event) = next_mutation(&second_client, &second_grant).await;
    let (first_seq, first_event) = next_mutation(&first_client, &first_grant).await;
    assert!(fleet_seq < second_seq && second_seq < first_seq);
    for (profile, event) in [(first, first_event), (second, second_event)] {
        assert_eq!(event["type"], "conn.profile.updated");
        assert_eq!(event["id"], profile);
        assert_eq!(event["data"], json!({"profile_id":profile,"version":2}));
    }

    for task in [publisher, relay] {
        task.abort();
    }
    callout.abort();
}
