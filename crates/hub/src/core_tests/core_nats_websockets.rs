use crate::{AppState, db, nats_auth::tests::Live};
use futures::StreamExt;
use nkeys::KeyPair;
#[laravel::test(app = crate::app::testing)]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_websocket_registry_has_role_scoped_push_and_private_snapshot_replies(
    app: laravel::Application,
) {
    use orbit_proto::{seal::SealKey, websocket_apps as wire};
    use std::time::Duration;

    let (ws, worker) = (KeyPair::new_user(), KeyPair::new_user());
    let live = Live::with_websocket_roles(&[("ws", &ws, true), ("worker", &worker, false)]).await;
    let mut state = (*app.resolve::<AppState>().await).clone();
    state.nats = live.hub.clone();
    state.subject_prefix = "alt".into();
    db::insert_node("ws", "10.0.0.7", &["websocket".into()], chrono::Utc::now())
        .await
        .unwrap();
    db::set_role("ws", "websocket", "active", chrono::Utc::now())
        .await
        .unwrap();
    let seal = SealKey::generate();
    db::record_seal_key("ws", &seal.public()).await.unwrap();
    // The test's agent knows itself by its node's name, as one from before the identities does.
    db::node_wire::test_legacy("ws", None).await;
    db::websockets::create(
        "gateway",
        "reserved",
        "hub-key",
        "hub-secret",
        chrono::Utc::now(),
    )
    .await
    .unwrap()
    .unwrap();
    let v = db::websockets::create("chat", "test-app", "key", "secret", chrono::Utc::now())
        .await
        .unwrap()
        .unwrap();
    let requests = crate::websocket_apps::start(&state).await.unwrap();
    laravel::task::spawn(crate::websocket_apps::serve(state.clone(), requests));

    let (ws, worker) = (
        live.node("ws", &ws).await,
        live.node("worker", &worker).await,
    );
    let mut updates = ws.subscribe(wire::subject("alt", ">")).await.unwrap();
    let mut refused = worker.subscribe(wire::subject("alt", ">")).await.unwrap();
    let mut other_inbox = worker.subscribe("_INBOX.worker.registry").await.unwrap();
    let mut other_bucket = ws.subscribe("$KV.alt_other.>").await.unwrap();
    Live::node_synced(&ws, "ws").await;
    Live::node_synced(&worker, "worker").await;

    let app = db::websockets::get("chat").await.unwrap().unwrap();
    crate::websocket_apps::upsert(&state, &app.registry_entry(), &v)
        .await
        .unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(2), updates.next())
        .await
        .unwrap()
        .unwrap();
    let sealed: wire::SealedApps = serde_json::from_slice(&msg.payload).unwrap();
    let body = seal.open_sealed(&sealed["ws"]).unwrap();
    assert_eq!(
        serde_json::from_slice::<wire::App>(&body).unwrap().app_id,
        "test-app"
    );
    assert!(SealKey::generate().open_sealed(&sealed["ws"]).is_err());
    assert_eq!(sealed.len(), 1);
    live.hub
        .publish("$KV.alt_other.private", "other".into())
        .await
        .unwrap();
    let topic = wire::snapshot_subject("alt", "ws");
    let body = serde_json::to_vec(&wire::PageRequest::default()).unwrap();
    let response = ws
        .request(topic.clone(), body.clone().into())
        .await
        .unwrap();
    let opened = seal
        .open_sealed(std::str::from_utf8(&response.payload).unwrap())
        .unwrap();
    let page: wire::Page = serde_json::from_slice(&opened).unwrap();
    assert_eq!(page.revision, v.revision);
    assert_eq!(page.apps.len(), 1);
    assert_eq!(page.apps[0].app_id, "test-app");
    ws.publish_with_reply(topic, "_INBOX.worker.registry", body.into())
        .await
        .unwrap();
    ws.publish(
        format!("$JS.API.STREAM.INFO.KV_{}", wire::bucket("alt")),
        "{}".into(),
    )
    .await
    .unwrap();
    ws.flush().await.unwrap();
    tokio::time::timeout(Duration::from_millis(250), async {
        tokio::select! {
            Some(_) = refused.next() => panic!("a non-websocket node received registry updates"),
            Some(_) = other_bucket.next() => panic!("a websocket node received another bucket"),
            Some(_) = other_inbox.next() => panic!("the snapshot reached another node's inbox"),
        }
    })
    .await
    .expect_err("the denied subjects stay quiet");
    let violations = live.violations();
    for denied in [
        "$JS.API.STREAM.INFO.KV_alt_websocket_apps",
        "$KV.alt_websocket_apps.>",
        "$KV.alt_other.>",
    ] {
        assert!(
            violations.iter().any(|entry| entry.contains(denied)),
            "{denied}"
        );
    }
    let deleted = db::websockets::delete("chat").await.unwrap().unwrap();
    crate::websocket_apps::delete(&state, "test-app", &deleted)
        .await
        .unwrap();
    let msg = tokio::time::timeout(Duration::from_secs(2), updates.next())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        msg.headers.unwrap().get("KV-Operation").unwrap().as_str(),
        "PURGE"
    );
}
