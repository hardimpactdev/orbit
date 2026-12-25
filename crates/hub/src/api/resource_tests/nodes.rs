//! `node:show` across a Gateway restart.
use crate::{
    api::tests::{call, state},
    bootstrap::testing::FakeBootstrap,
    bus::fake::Agent,
    db, presence,
};
use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use laravel::crypt::{Cipher, Encrypter};
use serde_json::{Value, json};
use std::sync::Arc;

async fn shown(app: &laravel::Application) -> Value {
    let s = state(app).await;
    let (status, node) = call(&s, Method::GET, "/api/v1/nodes/web", None).await;
    assert_eq!(status, StatusCode::OK, "{node}");
    node["data"].clone()
}

#[test]
fn an_offline_nodes_since_survives_a_gateway_restart_and_clears_when_it_returns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    // Each Gateway starts with no presence in memory, so only the database carries `since` over.
    let gateway = || {
        crate::app::testing_on_changed(
            &path,
            &key,
            Agent::new(|kind, _| panic!("unexpected order {kind}")),
            Arc::new(FakeBootstrap::default()),
            |s| s.presence = presence::Presence::default(),
        )
    };
    let since = Utc::now() - TimeDelta::minutes(5);
    let offline = json!({"state": "offline", "since": since});

    let first = gateway();
    laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&first).await;
        db::insert_node("web", "h", &["app-prod".into()], Utc::now())
            .await
            .unwrap();
        presence::test_heartbeat("web", Utc::now()).await.unwrap();
        assert_eq!(shown(&first).await["online"], true);
        presence::test_go_offline(&s, "web", since).await;
        let node = shown(&first).await;
        assert_eq!(node["online"], false);
        assert_eq!(node["agent"], offline);
    }));
    drop(first);

    let second = gateway();
    laravel::testing::__run(second.scope(async || {
        let node = shown(&second).await;
        assert_eq!(node["online"], false);
        assert_eq!(node["agent"], offline);

        let s = state(&second).await;
        presence::test_come_online(&s, "web", Utc::now())
            .await
            .unwrap();
        let node = shown(&second).await;
        assert_eq!(node["online"], true);
        assert_eq!(node["agent"]["state"], "online");
        assert_eq!(node["agent"]["since"], Value::Null);
    }));
}
