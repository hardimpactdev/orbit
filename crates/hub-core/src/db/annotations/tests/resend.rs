use super::*;
use crate::{AppState, bus::fake::Agent, db, presence, testing};
use std::time::Duration;
use tokio::sync::mpsc;

const CONNECT_ADVISORY: &str = "$SYS.ACCOUNT.ORBIT.CONNECT";
const DISCONNECT_ADVISORY: &str = "$SYS.ACCOUNT.ORBIT.DISCONNECT";

struct Calls(mpsc::UnboundedReceiver<i64>);

impl Calls {
    async fn expect(&mut self, id: i64) {
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), self.0.recv())
                .await
                .expect("missing resend"),
            Some(id)
        );
    }
}

fn agent() -> (std::sync::Arc<Agent>, Calls) {
    let (tx, rx) = mpsc::unbounded_channel();
    let agent = Agent::new(move |kind, params| {
        assert_eq!(kind, "annotation.deliver");
        tx.send(params["annotation_id"].as_i64().unwrap()).unwrap();
        Err(orbit_proto::ActionError::coded(
            "rpc.unsupported",
            "pending",
        ))
    });
    (agent, Calls(rx))
}

fn hub() -> (laravel::Application, Calls) {
    let (agent, calls) = agent();
    let app = testing::builder(move |state| {
        state.bus = crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix)
            .with_agent(agent.clone())
            .into();
    })
    .create();
    (app, calls)
}

async fn setup(state: &AppState) -> i64 {
    let now = Utc::now();
    db::insert_node("n1", "192.0.2.1", &[], now).await.unwrap();
    db::set_nats_key("n1", "UKEY1").await.unwrap();
    db::record_seal_key("n1", &state.bus.agent().unwrap().seal_key("n1"))
        .await
        .unwrap();
    db::conn::upsert_node_env(
        "n1",
        "env-1",
        "host",
        "https://host.test",
        "session",
        None,
        None,
        now,
    )
    .await
    .unwrap();
    project("shop", "SHP").await
}

// Seed a prior attempt without scheduling a first send.
async fn ready(project: i64, capture: &str, env: &str) -> i64 {
    let mut request = new(project, capture, "Private");
    request.owner.environment_id = env.into();
    request.notification = OwnerNotification::Requested;
    request.screenshot_expected = true;
    let a = created(intake(&request, None, &NoTasks, Utc::now()).await.unwrap());
    sql("UPDATE annotation_deliveries SET state='ready' WHERE annotation_id=?1")
        .unwrap()
        .bind(a.id)
        .update()
        .await
        .unwrap();
    a.id
}

async fn advisory(state: &AppState, subject: &str, id: u64) {
    let name = orbit_proto::identity::client(&testing::wire("n1").await);
    let payload = json!({"server":{"id":"S1"},"client":{"id":id,"user":"UKEY1","name":name}});
    presence::apply_advisory(
        state,
        subject,
        &serde_json::to_vec(&payload).unwrap(),
        presence::DISCONNECT_GRACE,
    )
    .await;
}

#[tokio::test]
async fn delivery_resend_on_reconnect_inside_grace() {
    let (app, mut calls) = hub();
    app.scope(async || {
        let state = app.resolve::<AppState>().await;
        let project = setup(&state).await;
        let id = ready(project, "a", "env-1").await;
        advisory(&state, CONNECT_ADVISORY, 1).await;
        calls.expect(id).await;
        advisory(&state, DISCONNECT_ADVISORY, 1).await;
        assert!(state.presence.is_online("n1"));
        advisory(&state, CONNECT_ADVISORY, 2).await;
        calls.expect(id).await;
    })
    .await;
}

#[tokio::test]
async fn delivery_resend_on_offline_to_online() {
    let (app, mut calls) = hub();
    app.scope(async || {
        let state = app.resolve::<AppState>().await;
        let project = setup(&state).await;
        let id = ready(project, "a", "env-1").await;
        advisory(&state, CONNECT_ADVISORY, 1).await;
        calls.expect(id).await;
        presence::test_go_offline(&state, "n1", Utc::now()).await;
        assert!(!state.presence.is_online("n1"));
        advisory(&state, CONNECT_ADVISORY, 2).await;
        calls.expect(id).await;
    })
    .await;
}

#[tokio::test]
async fn delivery_resend_after_host_registration_commits() {
    let (app, mut calls) = hub();
    app.scope(async || {
        let state = app.resolve::<AppState>().await;
        let project = setup(&state).await;
        let id = ready(project, "pending", "env-1").await;
        db::transaction(async |_| {
            node_registered("n1".into()).await;
            assert!(calls.0.is_empty());
            Ok(())
        })
        .await
        .unwrap();
        calls.expect(id).await;
    })
    .await;
}

#[tokio::test]
async fn delivery_resend_on_instance_awake() {
    let (app, mut calls) = hub();
    app.scope(async || {
        let state = app.resolve::<AppState>().await;
        let project = setup(&state).await;
        let id = testing::instance_on("n1", "demo", "generic", "active").await;
        db::conn::reserve(id, "n1", "host.test", (8000, 8010), Utc::now())
            .await
            .unwrap()
            .unwrap();
        db::conn::set_environment_id(id, "guest", Utc::now())
            .await
            .unwrap();
        db::instances::set_power(id, "asleep", Utc::now())
            .await
            .unwrap();
        let instance = db::instances::get(id).await.unwrap().unwrap();
        let host = ready(project, "host", "env-1").await;
        let guest = ready(project, "guest", "guest").await;
        db::transaction(async |_| {
            crate::operations::power::record_awake(&state, &instance)
                .await
                .unwrap();
            assert!(calls.0.is_empty());
            Ok(())
        })
        .await
        .unwrap();
        calls.expect(guest).await;
        advisory(&state, CONNECT_ADVISORY, 1).await;
        calls.expect(host).await;
        calls.expect(guest).await;
    })
    .await;
}

async fn snapshot(state: &AppState) {
    let live = std::collections::HashMap::from([(
        "n1".into(),
        presence::Connections::from([(presence::ConnId::new("S1", 1), chrono::Utc::now())]),
    )]);
    presence::apply_connz(state, live, false, presence::DISCONNECT_GRACE).await;
}

#[tokio::test]
async fn delivery_resend_after_hub_restart_on_first_connection() {
    use laravel::crypt::{Cipher, Encrypter};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let (agent, mut calls) = agent();
    let app = testing::file_builder(&path, &key, agent.clone()).create();
    let id = app
        .scope(async || {
            crate::app::migrate().await.unwrap();
            let state = app.resolve::<AppState>().await;
            ready(setup(&state).await, "prior", "env-1").await
        })
        .await;
    drop(app);
    let app = testing::file_builder(&path, &key, agent).create();
    app.scope(async || {
        let state = app.resolve::<AppState>().await;
        snapshot(&state).await;
        calls.expect(id).await;
    })
    .await;
}

#[tokio::test]
async fn delivery_resend_skips_failed_and_replaced() {
    let (app, mut calls) = hub();
    app.scope(async || {
        let state = app.resolve::<AppState>().await;
        let project = setup(&state).await;
        let failed = ready(project, "failed", "env-1").await;
        sql("UPDATE annotation_deliveries SET state='failed' WHERE annotation_id=?1")
            .unwrap()
            .bind(failed)
            .update()
            .await
            .unwrap();
        let old = ready(project, "old", "env-1").await;
        let a = get(old, &owner("t1"), &NoTasks).await.unwrap().unwrap();
        moved(&a).await;
        let current = ready(project, "current", "env-1").await;
        advisory(&state, CONNECT_ADVISORY, 1).await;
        calls.expect(current).await;
    })
    .await;
}

#[tokio::test]
async fn delivery_resend_once_per_trigger() {
    let (app, mut calls) = hub();
    app.scope(async || {
        let state = app.resolve::<AppState>().await;
        let project = setup(&state).await;
        let newer = ready(project, "new", "env-1").await;
        let older = ready(project, "old", "env-1").await;
        sql("UPDATE annotation_deliveries SET created_at='2000-01-01' WHERE annotation_id=?1")
            .unwrap()
            .bind(older)
            .update()
            .await
            .unwrap();
        snapshot(&state).await;
        calls.expect(older).await;
        calls.expect(newer).await;
        snapshot(&state).await;
        advisory(&state, CONNECT_ADVISORY, 1).await;
        // A second main connection counts even while the first is still present.
        advisory(&state, CONNECT_ADVISORY, 2).await;
        calls.expect(older).await;
        calls.expect(newer).await;
        assert!(calls.0.is_empty());
    })
    .await;
}

#[tokio::test]
async fn delivery_resend_no_timer() {
    let (app, mut calls) = hub();
    app.scope(async || {
        let state = app.resolve::<AppState>().await;
        let project = setup(&state).await;
        let id = ready(project, "a", "env-1").await;
        advisory(&state, CONNECT_ADVISORY, 1).await;
        calls.expect(id).await;
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(86400)).await;
        tokio::task::yield_now().await;
        assert!(calls.0.is_empty());
    })
    .await;
}
