use crate::api::tests::{TestState, call, finished, state};
use crate::db::{self, websockets as wdb};
use axum::http::Method;
use axum::http::StatusCode;
use chrono::Utc;
use laravel::Application;
use orbit_proto::action;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

fn serving() -> Application {
    with_reverb::<true, false>()
}

fn serving_with_asleep_dev() -> Application {
    with_reverb::<true, true>()
}

fn with_reverb<const HEALTHY: bool, const ASLEEP: bool>() -> Application {
    crate::app::testing_with(|s| {
        let agent = crate::bus::fake::Agent::new(|kind, _| {
            Ok(match kind {
                orbit_proto::rpc::kind::WEBSOCKET_HEALTH => json!(HEALTHY),
                _ => {
                    json!({"environment":{"status": if ASLEEP { "asleep" } else { "changed" }}})
                }
            })
        });
        s.bus = Arc::new(crate::bus::Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
    })
}

async fn runtime(seal_key: Option<&str>) {
    db::insert_node("ws", "10.0.0.7", &["websocket".into()], Utc::now())
        .await
        .unwrap();
    db::set_role("ws", "websocket", "active", Utc::now())
        .await
        .unwrap();
    if let Some(key) = seal_key {
        db::record_seal_key("ws", key).await.unwrap();
    }
    crate::presence::test_heartbeat("ws", Utc::now())
        .await
        .unwrap();
}

async fn run(s: &TestState, method: Method, uri: &str, body: Option<Value>) -> Value {
    let (status, res) = call(s, method, uri, body).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    finished(s, res["data"]["id"].as_str().unwrap()).await
}

#[laravel::test(app = serving)]
async fn in_flight_attachment_serializes_destroy_and_rotate(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    runtime(Some(&agent.seal_key("ws"))).await;
    let v = wdb::version().await.unwrap();
    wdb::record_node(&wdb::NodeRecord {
        node: "ws".into(),
        epoch: v.epoch,
        revision: v.revision,
        address: "10.0.0.7".into(),
        bridge_address: Some("10.253.0.1".into()),
        applied_at: Utc::now(),
    })
    .await
    .unwrap();
    run(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        Some(json!({"name":"chat"})),
    )
    .await;
    let id =
        crate::api::tests::instance_on("ws", "shop", "laravel-app", db::instances::status::ACTIVE)
            .await;
    agent.hold_kind(action::INSTANCE_CONNECTION_ENVIRONMENT);
    let (status, attached) = call(
        &s,
        Method::PUT,
        &format!("/api/v1/instances/{id}/websocket-apps/chat"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{attached}");
    assert_eq!(attached["data"]["kind"], "instance.websocket_add");
    agent.wait_for_held_receipt().await;
    assert!(wdb::target(id).await.unwrap().is_none());
    let key = crate::locks::Key::new(crate::locks::ResourceKind::WebsocketApp, "chat");
    assert!(
        s.locks.held(&key),
        "attachment must hold the app until the node answers"
    );

    let destroy = call(&s, Method::DELETE, "/api/v1/websocket-apps/chat", None);
    let rotate = call(&s, Method::POST, "/api/v1/websocket-apps/chat/rotate", None);
    tokio::pin!(destroy, rotate);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut destroy)
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut rotate)
            .await
            .is_err()
    );
    s.bus.release_held();

    let ((status, refused), (accepted, rotation)) = tokio::join!(destroy, rotate);
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"]["code"], "websocket.app_in_use");
    assert_eq!(accepted, StatusCode::ACCEPTED, "{rotation}");
    let done = finished(&s, rotation["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let app = wdb::target(id).await.unwrap().unwrap();
    assert_eq!(app.credential_generation, 2);
    let instance = db::instances::get(id).await.unwrap().unwrap();
    assert_eq!(instance.environment["REVERB_APP_KEY"], app.key);
    assert_eq!(
        done["result"]["instance_rollout"],
        json!([{"instance_id": id, "changed": true}])
    );
    let runs = agent.runs();
    let rollout = runs
        .iter()
        .find(|r| r.kind == action::INSTANCE_SYNC_ENVIRONMENT)
        .unwrap();
    assert_eq!(rollout.params["instance_id"], id);
    let set = rollout.params["set"].as_array().unwrap();
    assert_eq!(set.len(), crate::operations::attach::REVERB_KEYS.len());
    assert!(
        set.iter()
            .any(|pair| pair["key"] == "REVERB_APP_SECRET" && pair["value"] == app.secret.as_str())
    );
}

#[laravel::test(app = serving_with_asleep_dev)]
async fn rotation_updates_stored_keys_and_skips_an_asleep_development_instance(app: Application) {
    let s = state(&app).await;
    runtime(Some(&s.bus.agent().unwrap().seal_key("ws"))).await;
    let done = run(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        Some(json!({"name":"chat"})),
    )
    .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let chat = wdb::get("chat").await.unwrap().unwrap();
    let asleep =
        crate::api::tests::instance_on("ws", "shop", "laravel-app", db::instances::status::ACTIVE)
            .await;
    db::instances::set_power(asleep, db::instances::power::ASLEEP, Utc::now())
        .await
        .unwrap();
    wdb::set_target(asleep, chat.id, Utc::now()).await.unwrap();

    let done = run(&s, Method::POST, "/api/v1/websocket-apps/chat/rotate", None).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        done["result"]["instance_rollout"],
        json!([
            {"instance_id": asleep, "status": "skipped", "changed": false, "reason": "asleep"},
        ])
    );
    let rotated = wdb::get("chat").await.unwrap().unwrap();
    assert_ne!(rotated.key, chat.key);
    assert!(rotated.secret.as_str() != chat.secret.as_str());
    assert_eq!(rotated.credential_generation, 2);
    let stored = db::instances::get(asleep).await.unwrap().unwrap();
    assert_eq!(stored.environment["REVERB_APP_KEY"], rotated.key);
    assert!(stored.environment["REVERB_APP_SECRET"] == rotated.secret.as_str());
    let agent = s.bus.agent().unwrap();
    let runs = agent.runs();
    let staged = runs
        .iter()
        .find(|r| r.kind == action::INSTANCE_SYNC_ENVIRONMENT)
        .unwrap();
    assert_eq!(staged.params["instance_id"], asleep);
    assert_eq!(staged.params["websocket_generation"], 2);
    let new_secret = staged.params["set"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pair| pair["key"] == "REVERB_APP_SECRET")
        .unwrap();
    assert!(new_secret["value"] == rotated.secret.as_str());
    let wake = run(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{asleep}/wake"),
        None,
    )
    .await;
    assert_eq!(wake["status"], "succeeded", "{wake}");
    assert_eq!(wake["result"]["power"], db::instances::power::AWAKE);
    let runs = agent.runs();
    let wake = runs
        .iter()
        .find(|r| r.kind == action::INSTANCE_WAKE)
        .unwrap();
    assert_eq!(wake.params["websocket_env"]["generation"], 2);
    assert!(wake.params["websocket_env"]["values"]["REVERB_APP_SECRET"] == rotated.secret.as_str());
    crate::api::tests::assert_operations_hold_none_of(&[
        rotated.secret.as_str(),
        chat.secret.as_str(),
    ])
    .await;

    let (status, _) = call(&s, Method::DELETE, "/api/v1/websocket-apps/chat", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    wdb::delete_target(asleep, chat.id).await.unwrap();
    let done = run(&s, Method::DELETE, "/api/v1/websocket-apps/chat", None).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(wdb::get("chat").await.unwrap().is_none());
}

/// A rotation holds every attached Instance and is refused while another Operation holds one, so its rollout never
/// runs beside a deploy or an attachment change of that Instance.
#[laravel::test(app = serving)]
async fn rotation_requires_idle_attached_instances_and_holds_them(app: Application) {
    let s = state(&app).await;
    runtime(Some(&s.bus.agent().unwrap().seal_key("ws"))).await;
    run(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        Some(json!({"name":"chat"})),
    )
    .await;
    let chat = wdb::get("chat").await.unwrap().unwrap();
    let id =
        crate::api::tests::instance_on("ws", "shop", "laravel-app", db::instances::status::ACTIVE)
            .await;
    wdb::set_target(id, chat.id, Utc::now()).await.unwrap();
    let key = crate::operations::instances::instance_key(id);
    let other = uuid::Uuid::new_v4();
    s.locks
        .hold(other, "instance.deploy", std::slice::from_ref(&key));

    let (status, refused) =
        call(&s, Method::POST, "/api/v1/websocket-apps/chat/rotate", None).await;
    assert_eq!(status, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["error"]["code"], "operation.target_busy");
    assert_eq!(
        wdb::get("chat")
            .await
            .unwrap()
            .unwrap()
            .credential_generation,
        1,
        "a refused rotation changes nothing"
    );

    s.locks.release(other);
    s.bus
        .agent()
        .unwrap()
        .hold_kind(action::INSTANCE_SYNC_ENVIRONMENT);
    let (status, rotation) =
        call(&s, Method::POST, "/api/v1/websocket-apps/chat/rotate", None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{rotation}");
    s.bus.agent().unwrap().wait_for_held_receipt().await;
    assert!(
        s.locks
            .held_by(&key, &[crate::operations::kinds::WEBSOCKET_APP_ROTATE]),
        "the rollout holds the attached Instance"
    );
    s.bus.release_held();
    let done = finished(&s, rotation["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(!s.locks.held_by_other(&key, None));
}

/// A detach holds the app, as an attach and a rotation do: it waits for a credential change of the app to end.
#[laravel::test(app = serving)]
async fn detach_waits_for_the_app_lock(app: Application) {
    let s = state(&app).await;
    runtime(Some(&s.bus.agent().unwrap().seal_key("ws"))).await;
    run(
        &s,
        Method::POST,
        "/api/v1/websocket-apps",
        Some(json!({"name":"chat"})),
    )
    .await;
    let chat = wdb::get("chat").await.unwrap().unwrap();
    let id =
        crate::api::tests::instance_on("ws", "shop", "laravel-app", db::instances::status::ACTIVE)
            .await;
    wdb::set_target(id, chat.id, Utc::now()).await.unwrap();
    let held = crate::operations::attach::lock_websocket_app(&s, "chat").await;

    let uri = format!("/api/v1/instances/{id}/websocket-apps/chat");
    let detach = call(&s, Method::DELETE, &uri, None);
    tokio::pin!(detach);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut detach)
            .await
            .is_err(),
        "the detach waits while the app is held"
    );
    drop(held);
    let (status, res) = detach.await;
    assert_eq!(status, StatusCode::ACCEPTED, "{res}");
    assert_eq!(res["data"]["kind"], "instance.websocket_remove");
    let done = finished(&s, res["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
}

/// The previous release reserved `gateway` alone, so a fleet may have Orbit's row and an attached Project app called
/// `hub`. After the upgrade the Project app works as before, and the reserved one stays refused under its own name.
#[laravel::test(app = serving)]
async fn a_project_app_called_hub_survives_the_reserved_name(app: Application) {
    let s = state(&app).await;
    runtime(Some(&s.bus.agent().unwrap().seal_key("ws"))).await;
    for name in ["gateway", "hub"] {
        wdb::create(name, name, name, "secret", Utc::now())
            .await
            .unwrap()
            .unwrap();
    }
    let project = wdb::get("hub").await.unwrap().unwrap();
    let id =
        crate::api::tests::instance_on("ws", "shop", "laravel-app", db::instances::status::ACTIVE)
            .await;
    wdb::set_target(id, project.id, Utc::now()).await.unwrap();

    let (mut names, mut page) = (Vec::new(), String::new());
    loop {
        let uri = format!("/api/v1/websocket-apps?limit=1{page}");
        let (status, body) = call(&s, Method::GET, &uri, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        names.push(body["data"][0]["name"].as_str().unwrap().to_owned());
        let Some(cursor) = body["meta"]["next_cursor"].as_str() else {
            break;
        };
        page = format!("&cursor={cursor}");
    }
    assert_eq!(names, ["gateway", "hub"]);

    let done = run(&s, Method::POST, "/api/v1/websocket-apps/hub/rotate", None).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert_eq!(
        wdb::target(id)
            .await
            .unwrap()
            .unwrap()
            .credential_generation,
        2
    );
    let (status, body) = call(&s, Method::DELETE, "/api/v1/websocket-apps/hub", None).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "websocket.app_in_use");
    for (method, uri) in [
        (
            Method::POST,
            "/api/v1/websocket-apps/gateway/rotate".to_owned(),
        ),
        (Method::DELETE, "/api/v1/websocket-apps/gateway".to_owned()),
        (
            Method::PUT,
            format!("/api/v1/instances/{id}/websocket-apps/gateway"),
        ),
    ] {
        let (status, body) = call(&s, method, &uri, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{uri}: {body}");
        assert_eq!(body["error"]["code"], "websocket.app_reserved", "{uri}");
    }

    let detach = format!("/api/v1/instances/{id}/websocket-apps/hub");
    let done = run(&s, Method::DELETE, &detach, None).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let done = run(&s, Method::DELETE, "/api/v1/websocket-apps/hub", None).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    // The name is free now, so it is Orbit's.
    let hub = wdb::get("hub").await.unwrap().unwrap();
    assert!(hub.reserved && hub.app_id == "gateway");
}

/// An attachment waits for a Process change of its Instance without holding the app. When the Project app called `hub`
/// goes in that time, the name means Orbit's own app, whose secret no Instance may get.
#[laravel::test(app = serving)]
async fn an_attachment_never_gets_the_reserved_app_the_name_came_to_mean(app: Application) {
    let s = state(&app).await;
    let agent = s.bus.agent().unwrap();
    runtime(Some(&agent.seal_key("ws"))).await;
    for name in ["gateway", "hub"] {
        wdb::create(name, name, name, &format!("{name}-secret"), Utc::now())
            .await
            .unwrap()
            .unwrap();
    }
    let v = wdb::version().await.unwrap();
    wdb::record_node(&wdb::NodeRecord {
        node: "ws".into(),
        epoch: v.epoch,
        revision: v.revision,
        address: "10.0.0.7".into(),
        bridge_address: Some("10.253.0.1".into()),
        applied_at: Utc::now(),
    })
    .await
    .unwrap();
    let id =
        crate::api::tests::instance_on("ws", "shop", "laravel-app", db::instances::status::ACTIVE)
            .await;
    let before = db::instances::get(id).await.unwrap().unwrap().environment;
    let process = uuid::Uuid::new_v4();
    s.locks.hold(
        process,
        crate::operations::kind::PROCESS_RESTART,
        &[crate::operations::instances::instance_key(id)],
    );

    let uri = format!("/api/v1/instances/{id}/websocket-apps/hub");
    let attach = call(&s, Method::PUT, &uri, None);
    tokio::pin!(attach);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut attach)
            .await
            .is_err(),
        "the attachment waits for the Process change"
    );
    let done = run(&s, Method::DELETE, "/api/v1/websocket-apps/hub", None).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    s.locks.release(process);

    let (status, body) = attach.await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "websocket.app_reserved");
    assert!(wdb::target(id).await.unwrap().is_none());
    let after = db::instances::get(id).await.unwrap().unwrap().environment;
    assert_eq!(after, before);
    assert!(
        agent
            .runs()
            .iter()
            .all(|r| r.kind != action::INSTANCE_CONNECTION_ENVIRONMENT),
        "the node gets no environment"
    );
}
