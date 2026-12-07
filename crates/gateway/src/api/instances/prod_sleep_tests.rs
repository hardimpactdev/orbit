//! Production idle sleep, wake (10 s hold / 503 Retry-After 30 / 30 s failed-wake cooldown),
//! `never_sleep`, idle sweep, due-Schedule wake, and rollback on a sleeping production Instance (ADR 0265).

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use axum::http::{Method, StatusCode};
use chrono::{TimeDelta, Utc};
use laravel::{Application, testing::MakesHttpRequests};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::{
    AppState,
    api::tests::{TestState, call, state},
    bus::{Bus, fake::Agent},
    db::{
        self,
        instances::{self as idb, WakeActivity, power as ipower, status as istatus},
        schedules::{self as sdb, Schedule, desired as sdesired, status as sstatus},
    },
    operations::{
        hibernation::{
            HibernationConfig, HibernationState, SkipReason, schedule_wake_once, sweep_once,
        },
        power::WakeTracker,
    },
};

async fn prod_node(name: &str, host: &str, agent: Option<&Agent>) {
    db::insert_node(name, host, &["app-prod".into()], Utc::now())
        .await
        .unwrap();
    db::set_role(name, "app-prod", "active", Utc::now())
        .await
        .unwrap();
    if let Some(a) = agent {
        db::record_seal_key(name, &a.seal_key(name)).await.unwrap();
    }
    db::record_heartbeat(name, "0.1.0", Utc::now())
        .await
        .unwrap();
}

async fn prod_instance(node: &str, slug: &str, live: Option<&str>, old: Option<&str>) -> i64 {
    let p = idb::tests::project(slug).await;
    let i = idb::insert(
        &idb::NewInstance {
            project_id: p,
            node: node.into(),
            name: "prod".into(),
            branch: Some("main".into()),
            root: None,
            domain: Some(format!("{slug}.orbit")),
            source_instance_id: None,
            environment: serde_json::Map::new(),
        },
        Utc::now(),
    )
    .await
    .unwrap();
    let commit = live.unwrap_or("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    idb::set_production(i.id, i.id, "main", commit, Utc::now())
        .await
        .unwrap();
    idb::set_status(i.id, istatus::ACTIVE, Utc::now())
        .await
        .unwrap();
    if let Some(live_sha) = live {
        let container = format!("instance-{}-{}", i.id, &live_sha[..12]);
        idb::set_release(
            i.id,
            &idb::Release {
                container: Some(&container),
                address: Some("10.0.10.2"),
                live: Some(live_sha),
                old,
                artifact: Some("sha256:abc"),
            },
            Utc::now(),
        )
        .await
        .unwrap();
    }
    db::routes::insert(
        &db::routes::NewRoute {
            domain: format!("{slug}.orbit"),
            publication: "private".into(),
            node: node.into(),
            instance_id: Some(i.id),
            web_root: None,
            upstream: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    i.id
}

async fn state_with_agent(app: &Application, agent: Arc<Agent>, wakes: WakeTracker) -> TestState {
    let mut s = state(app).await;
    let base = (*s.state).clone();
    let mut custom = AppState {
        bus: Arc::new(Bus::new(base.nats.clone(), &base.subject_prefix).with_agent(agent)),
        wakes,
        hibernation: HibernationState::new(HibernationConfig {
            enabled: true,
            idle_seconds: 3600,
            sweep_seconds: 600,
            schedule_tick_seconds: 15,
        }),
        ..base
    };
    custom.agents = crate::heartbeats::Agents::listening_since(
        Utc::now() - TimeDelta::seconds(orbit_proto::ONLINE_WINDOW_SECS),
    );
    s.state = Arc::new(custom);
    s
}

fn sleep_wake_answer(kind: &str, _params: &Value) -> Result<Value, String> {
    match kind {
        action::INSTANCE_SLEEP => Ok(json!({"sleep": "frozen", "plan": "ready"})),
        action::INSTANCE_WAKE => Ok(json!({"wake": "resumed", "restore": "complete"})),
        other => Err(format!("unexpected action {other}")),
    }
}

#[laravel::test(app = crate::app::testing)]
async fn production_sleep_and_wake_require_live_and_send_production_flavor(app: Application) {
    let agent = Agent::new(sleep_wake_answer);
    prod_node("prod1", "10.9.0.10", Some(&agent)).await;
    let no_live = prod_instance("prod1", "nolive", None, None).await;
    let s = state(&app).await;
    let (status, res) = call(
        &s,
        Method::POST,
        &format!("/api/v1/instances/{no_live}/sleep"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{res}");
    assert_eq!(res["error"]["code"], "instance.no_live_release");

    let ts = state_with_agent(&app, Arc::clone(&agent), WakeTracker::default()).await;
    let live_id = prod_instance(
        "prod1",
        "shop",
        Some("1111111111111111111111111111111111111111"),
        None,
    )
    .await;

    let out = crate::operations::power::sleep((*ts.state).clone(), live_id)
        .await
        .unwrap();
    assert_eq!(out["power"], ipower::ASLEEP);
    assert_eq!(
        idb::get(live_id).await.unwrap().unwrap().power,
        ipower::ASLEEP
    );

    let out = crate::operations::power::wake((*ts.state).clone(), live_id)
        .await
        .unwrap();
    assert_eq!(out["power"], ipower::AWAKE);
    assert_eq!(
        idb::get(live_id).await.unwrap().unwrap().power,
        ipower::AWAKE
    );

    let runs = agent.runs();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].kind, action::INSTANCE_SLEEP);
    assert_eq!(runs[0].params["flavor"], "production");
    assert_eq!(runs[1].kind, action::INSTANCE_WAKE);
    assert_eq!(runs[1].params["flavor"], "production");
}

fn slow_wake_answer(kind: &str, _params: &Value) -> Result<Value, String> {
    if kind == action::INSTANCE_WAKE {
        return Ok(json!({"wake": "resumed", "restore": "complete"}));
    }
    Err(format!("unexpected {kind}"))
}

fn slow_wake_app() -> Application {
    crate::app::testing_with(|s| {
        let agent = Agent::new(slow_wake_answer);
        agent.hold(true);
        s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        s.wakes = WakeTracker::new(Duration::from_millis(120), Duration::from_millis(400));
    })
}

#[laravel::test(app = slow_wake_app)]
async fn production_activation_holds_up_to_limit_then_503_retry_after_30_while_wake_completes(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.state.bus.agent().unwrap().clone();
    prod_node("prod1", "10.9.0.11", Some(&agent)).await;
    let id = prod_instance(
        "prod1",
        "slow",
        Some("2222222222222222222222222222222222222222"),
        None,
    )
    .await;
    idb::set_power_state(id, ipower::ASLEEP, Utc::now(), WakeActivity::Preserve)
        .await
        .unwrap();

    let uri = format!("/api/v1/runtime-activations/app-instance/{id}");
    // Two concurrent visits join one wake and both time out at 120 ms with 503 + Retry-After: 30.
    let (r1, r2) = tokio::join!(
        s.app.request(Method::GET, &uri).with_ip([10, 9, 0, 11]),
        s.app.request(Method::GET, &uri).with_ip([10, 9, 0, 11]),
    );
    for res in [&r1, &r2] {
        assert_eq!(res.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(res.headers()["retry-after"], "30");
        assert!(res.text().contains("Retry in 30 seconds"), "{}", res.text());
    }
    // Only ONE instance.wake order was sent despite two concurrent requests!
    let runs = agent.runs();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].kind, action::INSTANCE_WAKE);

    // Release the held receipt so the background wake finishes cleanly.
    agent.hold(false);
    s.state.bus.release("prod1", &runs[0].order);
    for _ in 0..50 {
        if idb::get(id).await.unwrap().unwrap().power == ipower::AWAKE {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(idb::get(id).await.unwrap().unwrap().power, ipower::AWAKE);

    // Subsequent visit gets 204 No Content immediately.
    let r3 = s
        .app
        .request(Method::GET, &uri)
        .with_ip([10, 9, 0, 11])
        .await;
    assert_eq!(r3.status(), StatusCode::NO_CONTENT);
}

static FAIL_WAKE_CALLS: AtomicUsize = AtomicUsize::new(0);

fn flaky_wake_answer(kind: &str, _params: &Value) -> Result<Value, String> {
    if kind == action::INSTANCE_WAKE {
        let n = FAIL_WAKE_CALLS.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            return Err("instance.web_unready: port 8080 did not answer".into());
        }
        return Ok(json!({"wake": "resumed", "restore": "complete"}));
    }
    Err(format!("unexpected {kind}"))
}

fn flaky_wake_app() -> Application {
    FAIL_WAKE_CALLS.store(0, Ordering::SeqCst);
    crate::app::testing_with(|s| {
        let agent = Agent::new(flaky_wake_answer);
        s.bus = Arc::new(Bus::new(s.nats.clone(), &s.subject_prefix).with_agent(agent));
        s.wakes = WakeTracker::new(Duration::from_secs(2), Duration::from_millis(250));
    })
}

#[laravel::test(app = flaky_wake_app)]
async fn failed_production_wake_answers_503_retry_after_30_and_retries_only_after_cooldown(
    app: Application,
) {
    let s = state(&app).await;
    let agent = s.state.bus.agent().unwrap().clone();
    prod_node("prod1", "10.9.0.12", Some(&agent)).await;
    let id = prod_instance(
        "prod1",
        "flaky",
        Some("3333333333333333333333333333333333333333"),
        None,
    )
    .await;
    idb::set_power_state(id, ipower::ASLEEP, Utc::now(), WakeActivity::Preserve)
        .await
        .unwrap();
    let uri = format!("/api/v1/runtime-activations/app-instance/{id}");

    // 1st attempt fails -> 503 with Retry-After: 30.
    let r1 = s
        .app
        .request(Method::GET, &uri)
        .with_ip([10, 9, 0, 12])
        .await;
    assert_eq!(r1.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r1.headers()["retry-after"], "30");
    assert_eq!(FAIL_WAKE_CALLS.load(Ordering::SeqCst), 1);

    // 2nd attempt inside cooldown -> immediate 503 Retry-After: 30 without calling agent again.
    let r2 = s
        .app
        .request(Method::GET, &uri)
        .with_ip([10, 9, 0, 12])
        .await;
    assert_eq!(r2.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r2.headers()["retry-after"], "30");
    assert_eq!(FAIL_WAKE_CALLS.load(Ordering::SeqCst), 1);

    // Wait out cooldown -> 3rd attempt retries and succeeds with 204.
    tokio::time::sleep(Duration::from_millis(280)).await;
    let r3 = s
        .app
        .request(Method::GET, &uri)
        .with_ip([10, 9, 0, 12])
        .await;
    assert_eq!(r3.status(), StatusCode::NO_CONTENT);
    assert_eq!(FAIL_WAKE_CALLS.load(Ordering::SeqCst), 2);
}

static SWEEP_MARKERS: Mutex<Vec<i64>> = Mutex::new(Vec::new());
static SWEEP_ACTIVE_SCHEDULES: Mutex<Vec<i64>> = Mutex::new(Vec::new());

fn sweep_answer(kind: &str, _params: &Value) -> Result<Value, String> {
    match kind {
        action::INSTANCE_ACTIVITY => Ok(json!({
            "times": {},
            "asleep_markers": *SWEEP_MARKERS.lock().unwrap(),
            "active_schedules": *SWEEP_ACTIVE_SCHEDULES.lock().unwrap(),
        })),
        action::INSTANCE_SLEEP => Ok(json!({"sleep": "frozen", "plan": "ready"})),
        action::INSTANCE_WAKE => Ok(json!({"wake": "resumed", "restore": "complete"})),
        other => Err(format!("unexpected {other}")),
    }
}

#[laravel::test(app = crate::app::testing)]
async fn never_sleep_and_idle_sweep_and_reconciliation_and_schedule_wake(app: Application) {
    SWEEP_MARKERS.lock().unwrap().clear();
    SWEEP_ACTIVE_SCHEDULES.lock().unwrap().clear();
    let s = state(&app).await;
    let agent = Agent::new(sweep_answer);
    prod_node("prod1", "10.9.0.13", Some(&agent)).await;
    let id = prod_instance(
        "prod1",
        "sweep",
        Some("4444444444444444444444444444444444444444"),
        None,
    )
    .await;

    // PATCH never_sleep=true and check GET shows it.
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/instances/{id}"),
        Some(json!({"never_sleep": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["never_sleep"], true);

    // Move created_at & last_woken_at 3 hours into the past so the Instance is idle.
    let old_time = Utc::now() - TimeDelta::hours(3);
    db::sql("UPDATE instances SET created_at = ?2, last_woken_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .bind(old_time.to_rfc3339())
        .update()
        .await
        .unwrap();

    let ts = state_with_agent(&app, Arc::clone(&agent), WakeTracker::default()).await;

    // Sweep 1: never_sleep=true skips sleeping.
    let r = sweep_once(&ts.state, Utc::now()).await;
    assert!(r.slept.is_empty());
    assert!(r.skipped.contains(&(id, SkipReason::NeverSleep)));

    // Turn never_sleep off -> Sweep 2 sleeps the idle production live!
    let (status, res) = call(
        &s,
        Method::PATCH,
        &format!("/api/v1/instances/{id}"),
        Some(json!({"never_sleep": false})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{res}");
    assert_eq!(res["data"]["never_sleep"], false);

    let r = sweep_once(&ts.state, Utc::now()).await;
    assert_eq!(r.slept, vec![id]);
    for _ in 0..50 {
        if idb::get(id).await.unwrap().unwrap().power == ipower::ASLEEP {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(idb::get(id).await.unwrap().unwrap().power, ipower::ASLEEP);

    // Add a due enabled `minutely` Schedule and backdate `slept_at` by 2 minutes.
    let slept_at = Utc::now() - TimeDelta::minutes(2);
    db::sql("UPDATE instances SET slept_at = ?2 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .bind(slept_at.to_rfc3339())
        .update()
        .await
        .unwrap();
    let sched = Schedule {
        id: uuid::Uuid::new_v4().to_string(),
        instance_id: id,
        project_schedule_id: None,
        name: "heartbeat".into(),
        calendar: "minutely".into(),
        command: "echo ok".into(),
        timeout_seconds: 60,
        desired_timer_state: sdesired::ENABLED.into(),
        status: sstatus::ACTIVE.into(),
        failed_step: None,
        error_code: None,
        created_at: old_time,
        updated_at: old_time,
        last_run: Default::default(),
    };
    sdb::save(&sched).await.unwrap();

    // Due Schedule wakes live WITHOUT resetting `last_woken_at`.
    let woken = schedule_wake_once(&ts.state, Utc::now()).await;
    assert_eq!(woken, vec![id]);
    let after = idb::get(id).await.unwrap().unwrap();
    assert_eq!(after.power, ipower::AWAKE);
    assert_eq!(after.last_woken_at.unwrap().timestamp(), old_time.timestamp());

    // While the Schedule service is running, sweep skips with Busy!
    SWEEP_ACTIVE_SCHEDULES.lock().unwrap().push(id);
    let r = sweep_once(&ts.state, Utc::now()).await;
    assert!(r.skipped.contains(&(id, SkipReason::Busy)));
    SWEEP_ACTIVE_SCHEDULES.lock().unwrap().clear();

    // Reboot reconciliation: mark DB asleep with no marker on disk -> sweep reconciles to awake.
    idb::set_power_state(id, ipower::ASLEEP, Utc::now(), WakeActivity::Preserve)
        .await
        .unwrap();
    SWEEP_MARKERS.lock().unwrap().clear();
    let r = sweep_once(&ts.state, Utc::now()).await;
    assert_eq!(r.reconciled_awake, vec![id]);
}

const RB_LIVE: &str = "5555555555555555555555555555555555555555";
const RB_OLD: &str = "6666666666666666666666666666666666666666";

fn rollback_answer(kind: &str, _params: &Value) -> Result<Value, String> {
    match kind {
        action::INSTANCE_ROLLBACK => Ok(json!({
            "action": "rollback",
            "commit": RB_OLD,
            "artifact": "sha256:old",
            "address": "10.0.10.3",
            "previous": RB_LIVE,
            "drain": "drained",
            "best_effort_failed": [],
            "started": [],
            "phases": {},
        })),
        action::INSTANCE_RELEASE_READ => Ok(json!({
            "live": RB_OLD,
            "old": RB_LIVE,
            "address": "10.0.10.3",
            "artifact": "sha256:old",
            "power": "awake",
        })),
        other => Err(format!("unexpected {other}")),
    }
}

#[laravel::test(app = crate::app::testing)]
async fn rollback_on_sleeping_production_instance_leaves_live_awake_with_schedules(
    app: Application,
) {
    let agent = Agent::new(rollback_answer);
    prod_node("prod1", "10.9.0.14", Some(&agent)).await;
    let id = prod_instance("prod1", "rb", Some(RB_LIVE), Some(RB_OLD)).await;
    let old_time = Utc::now() - TimeDelta::hours(2);
    idb::set_power_state(id, ipower::AWAKE, old_time, WakeActivity::Count)
        .await
        .unwrap();
    idb::set_power_state(
        id,
        ipower::ASLEEP,
        old_time + TimeDelta::minutes(10),
        WakeActivity::Preserve,
    )
    .await
    .unwrap();
    let sched = Schedule {
        id: uuid::Uuid::new_v4().to_string(),
        instance_id: id,
        project_schedule_id: None,
        name: "nightly".into(),
        calendar: "daily".into(),
        command: "php artisan schedule:run".into(),
        timeout_seconds: 60,
        desired_timer_state: sdesired::ENABLED.into(),
        status: sstatus::ACTIVE.into(),
        failed_step: None,
        error_code: None,
        created_at: old_time,
        updated_at: old_time,
        last_run: Default::default(),
    };
    sdb::save(&sched).await.unwrap();

    let ts = state_with_agent(&app, Arc::clone(&agent), WakeTracker::default()).await;
    let op = crate::operations::start(
        &ts.state,
        "prod1",
        crate::operations::production::ROLLBACK,
        json!({"instance_id": id}),
        move |st| crate::operations::production::rollback(st, id),
    )
    .await
    .unwrap();
    for _ in 0..100 {
        let got = db::get_operation(op.id).await.unwrap().unwrap();
        if got.status != db::Status::Running {
            assert_eq!(got.status, db::Status::Succeeded, "{got:?}");
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let rb_run = agent
        .runs()
        .into_iter()
        .find(|r| r.kind == action::INSTANCE_ROLLBACK)
        .expect("rollback run recorded");
    assert_eq!(rb_run.params["schedules"].as_array().unwrap().len(), 1);
    let after = idb::get(id).await.unwrap().unwrap();
    assert_eq!(after.release_live.as_deref(), Some(RB_OLD));
    assert_eq!(after.power, ipower::AWAKE);
    assert!(after.slept_at.is_none());
    assert!(after.last_woken_at.unwrap() > old_time);
}
