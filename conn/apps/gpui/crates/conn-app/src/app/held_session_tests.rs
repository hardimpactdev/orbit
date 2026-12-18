//! The two Desktop entry points that read an Orbit held session, driven end to end through the
//! shared `OrbitFleetClient::held_session` by a scripted Gateway:
//!
//! - `connect_orbit_target` (Settings › Connections, the environment chip), in `connection.rs`;
//! - `pair_linked` (the linked-environment planner), in `linked.rs`. Orbit sync is off in tests,
//!   so the planner's pairing is started through `pair_planned_for_test`, which only pairs what
//!   the planner plans.
//!
//! Answers come from `contracts/conn-session.json` or are synthetic. Each held session points at
//! the discard port on loopback, so no test reaches a real Conn Server, and the bearer is a
//! synthetic canary. Every case checks that each request passes the Gateway allowlist, and that
//! a denied, cancelled or pending read never wakes an Instance and never pairs another way: the
//! only requests are reads of the session and of its hold Operation.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use conn_desktop::orbit::gateway::{BoxFuture, GatewayMethod, checked_url_with_base};
use conn_desktop::orbit::tasks::PowerState;
use conn_desktop::orbit::{
    GatewayError, GatewayRequest, GatewayResponse, GatewayTransport, OrbitFleet, OrbitServerTarget,
    OrbitTargetKind, OrbitTargetStatus,
};
use gpui_kit::{Entity, TestAppContext};
use serde_json::{Value, json};

use super::ConnApp;
use crate::orbit_sync::held_session_gateway;
use crate::ui_tests::mount_app;

/// A synthetic bearer. It must reach the session store and nowhere visible.
const CANARY: &str = "canary-held-SECRET-5d21";
/// Where every scripted session points: loopback's discard port, which refuses at once.
const SILENT_URL: &str = "http://127.0.0.1:9";
/// The contract's hold Operation (`pending`, `succeeded`).
const OP: &str = "00000000-0000-4000-8000-000000000001";
/// The longest a case waits for the app to settle: one pending wait and one Operation poll.
const SETTLE: Duration = Duration::from_secs(20);

fn contract() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../../../contracts/conn-session.json"
    );
    let text = std::fs::read_to_string(path).expect("contracts/conn-session.json");
    serde_json::from_str(&text).expect("the contract is JSON")
}

/// One contract answer: its status and body.
fn case(name: &str) -> (u16, Value) {
    let contract = contract();
    let case = &contract[name];
    let status = case["status"]
        .as_u64()
        .and_then(|s| u16::try_from(s).ok())
        .unwrap_or_else(|| panic!("contract case {name} has a status"));
    (status, case["answer"].clone())
}

/// The contract's held session, for `environment` at [`SILENT_URL`] with the [`CANARY`] bearer.
fn held(environment: &str) -> (u16, Value) {
    let (status, mut body) = case("held");
    body["data"]["environment_id"] = json!(environment);
    body["data"]["url"] = json!(SILENT_URL);
    body["data"]["access_token"] = json!(CANARY);
    (status, body)
}

/// The `pending` answer's hold Operation ([`OP`], same input), ended with `status`. A `failed`
/// end takes the contract's `failed` error; a `cancelled` one is synthetic.
fn ended_operation(status: &str) -> (u16, Value) {
    let (_, pending) = case("pending");
    let (code, failed) = case("failed");
    let mut body = pending;
    body["data"]["status"] = json!(status);
    body["data"]["finished_at"] = failed["data"]["finished_at"].clone();
    body["data"]["poll_after_seconds"] = Value::Null;
    body["data"]["progress"] = json!([]);
    if status == "failed" {
        body["data"]["error"] = failed["data"]["error"].clone();
        body["data"]["error_code"] = failed["data"]["error_code"].clone();
    }
    (code, body)
}

/// A synthetic refusal of the session read.
fn denied() -> (u16, Value) {
    (
        403,
        json!({"error": {"code": "auth.forbidden", "message": "This node may not read that session."}}),
    )
}

/// One request the app sent, and whether the Gateway allowlist accepts it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Seen {
    method: GatewayMethod,
    path: String,
    root: bool,
    allowed: bool,
}

impl Seen {
    fn session(environment: &str) -> Self {
        Self {
            method: GatewayMethod::Get,
            path: format!("/environments/{environment}/session"),
            root: false,
            allowed: true,
        }
    }

    fn operation(id: &str) -> Self {
        Self {
            method: GatewayMethod::Get,
            path: format!("/operations/{id}"),
            root: true,
            allowed: true,
        }
    }
}

/// A Gateway that answers one environment's session reads in order and its hold Operation reads
/// with one answer. Anything else is recorded and refused.
struct ScriptedGateway {
    environment: String,
    session: Mutex<VecDeque<(u16, Value)>>,
    operation: Option<(u16, Value)>,
    /// When set, the first session read waits until the test releases it.
    gate: Option<Arc<tokio::sync::Notify>>,
    seen: Mutex<Vec<Seen>>,
    /// How many requests have been answered (after any gate).
    answered: Arc<AtomicUsize>,
}

impl ScriptedGateway {
    fn new(environment: &str, session: Vec<(u16, Value)>) -> Self {
        Self {
            environment: environment.to_owned(),
            session: Mutex::new(session.into()),
            operation: None,
            gate: None,
            seen: Mutex::default(),
            answered: Arc::default(),
        }
    }

    fn with_operation(mut self, answer: (u16, Value)) -> Self {
        self.operation = Some(answer);
        self
    }

    fn gated(mut self, gate: Arc<tokio::sync::Notify>) -> Self {
        self.gate = Some(gate);
        self
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn answered(&self) -> usize {
        self.answered.load(Ordering::SeqCst)
    }
}

impl GatewayTransport for ScriptedGateway {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        let base = url::Url::parse("https://gateway.invalid").expect("a base URL");
        let allowed = checked_url_with_base(&base, &request).is_ok();
        let first_read = {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            seen.push(Seen {
                method: request.method,
                path: request.path.clone(),
                root: request.root,
                allowed,
            });
            seen.len() == 1
        };
        let session_path = format!("/environments/{}/session", self.environment);
        let answer = if request.method != GatewayMethod::Get {
            None
        } else if !request.root && request.path == session_path {
            self.session
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop_front()
        } else if request.root && request.path.starts_with("/operations/") {
            self.operation.clone()
        } else {
            None
        };
        let (status, body) = answer.unwrap_or_else(|| {
            (
                404,
                json!({"error": {"code": "test.unscripted", "message": "Not scripted."}}),
            )
        });
        let gate = self.gate.clone().filter(|_| first_read);
        let answered = Arc::clone(&self.answered);
        Box::pin(async move {
            if let Some(gate) = gate {
                gate.notified().await;
            }
            answered.fetch_add(1, Ordering::SeqCst);
            Ok(GatewayResponse {
                status,
                body: body.to_string(),
            })
        })
    }
}

/// Routes `environment`'s held-session reads to `gateway` for the life of the guard.
struct Installed(String);

impl Installed {
    fn new(environment: &str, gateway: &Arc<ScriptedGateway>) -> Self {
        held_session_gateway::install(
            environment,
            Arc::clone(gateway) as Arc<dyn GatewayTransport>,
        );
        Self(environment.to_owned())
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        held_session_gateway::clear(&self.0);
    }
}

fn node(environment: &str) -> OrbitServerTarget {
    OrbitServerTarget {
        server_id: environment.to_owned(),
        label: environment.to_owned(),
        url: SILENT_URL.to_owned(),
        server_version: None,
        registered_by: None,
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Node {
            node_name: environment.to_owned(),
            roles: Vec::new(),
            is_primary_agent: false,
        },
    }
}

/// The contract's Instance 1, in `power`.
fn instance(environment: &str, power: PowerState) -> OrbitServerTarget {
    OrbitServerTarget {
        kind: OrbitTargetKind::Instance {
            instance_id: 1,
            instance_name: environment.to_owned(),
            project_id: None,
            project_name: None,
            project_slug: None,
            node_name: Some("dev".to_owned()),
            instance_url: None,
            power_state: Some(power),
        },
        ..node(environment)
    }
}

fn mount_with(cx: &mut TestAppContext, targets: Vec<OrbitServerTarget>) -> Entity<ConnApp> {
    cx.executor().allow_parking();
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_fleet_for_test(OrbitFleet::from_targets(targets, None));
        });
    });
    app
}

/// Runs the app until `done` holds; the read itself runs on the live Tokio runtime.
fn settle(cx: &mut TestAppContext, app: &Entity<ConnApp>, done: impl Fn(&ConnApp) -> bool) {
    let deadline = Instant::now() + SETTLE;
    loop {
        cx.run_until_parked();
        if cx.read(|cx| done(app.read(cx))) {
            return;
        }
        assert!(Instant::now() < deadline, "the app did not settle in time");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn read<T>(cx: &mut TestAppContext, app: &Entity<ConnApp>, f: impl Fn(&ConnApp) -> T) -> T {
    cx.read(|cx| f(app.read(cx)))
}

/// `connect_orbit_target` from the Settings list, run until it connects or fails.
fn connect_target(cx: &mut TestAppContext, app: &Entity<ConnApp>, environment: &str) {
    let id = environment.to_owned();
    cx.update(|cx| app.update(cx, |app, cx| app.connect_orbit_target(id, cx)));
    // "Connecting to …" until the read ends: a session clears it, a failure replaces it.
    settle(cx, app, |app| {
        !app.orbit
            .notice
            .as_deref()
            .is_some_and(|notice| notice.starts_with("Connecting to"))
    });
}

/// The app failed `environment`'s read: no bearer kept, no connection, no wake, no secret shown.
fn assert_refused(cx: &mut TestAppContext, app: &Entity<ConnApp>, environment: &str) {
    let (bearer, active, waking, notice) = read(cx, app, |app| {
        (
            app.orbit
                .sessions
                .bearer_for(environment)
                .map(str::to_owned),
            app.orbit.active_server_id.clone(),
            app.orbit.waking_instance_id,
            app.orbit.notice.clone().unwrap_or_default(),
        )
    });
    assert_eq!(bearer, None, "no bearer is kept");
    assert_eq!(active, None, "no connection starts");
    assert_eq!(waking, None, "no Instance is woken");
    assert!(notice.starts_with("Pairing failed for"), "{notice}");
    assert!(!notice.contains(CANARY));
}

#[gpui_kit::test]
fn a_target_connects_with_the_held_session_it_reads(cx: &mut TestAppContext) {
    let env = "env-1b-target-held";
    let app = mount_with(cx, vec![instance(env, PowerState::Running)]);
    let gateway = Arc::new(ScriptedGateway::new(env, vec![held(env)]));
    let _installed = Installed::new(env, &gateway);

    connect_target(cx, &app, env);

    assert_eq!(gateway.seen(), vec![Seen::session(env)]);
    let (bearer, url, active, instance) = read(cx, &app, |app| {
        (
            app.orbit.sessions.bearer_for(env).map(str::to_owned),
            app.orbit.sessions.sessions.get(env).map(|s| s.url.clone()),
            app.orbit.active_server_id.clone(),
            app.orbit.sessions.instance_server_ids.contains(env),
        )
    });
    assert_eq!(bearer.as_deref(), Some(CANARY));
    assert_eq!(url.as_deref(), Some("http://127.0.0.1:9/"));
    assert_eq!(
        active.as_deref(),
        Some(env),
        "it connects to that environment"
    );
    assert!(instance, "an Instance's session is kept as an Instance's");
}

#[gpui_kit::test]
fn a_target_follows_the_hold_operation_then_reads_again(cx: &mut TestAppContext) {
    let env = "env-1b-target-hold";
    let app = mount_with(cx, vec![node(env)]);
    let gateway = Arc::new(
        ScriptedGateway::new(env, vec![case("pending"), held(env)])
            .with_operation(case("succeeded")),
    );
    let _installed = Installed::new(env, &gateway);

    connect_target(cx, &app, env);

    assert_eq!(
        gateway.seen(),
        vec![Seen::session(env), Seen::operation(OP), Seen::session(env)]
    );
    assert_eq!(
        read(cx, &app, |app| app.orbit.active_server_id.clone()).as_deref(),
        Some(env)
    );
}

#[gpui_kit::test]
fn a_denied_target_fails_without_waking_its_stopped_instance(cx: &mut TestAppContext) {
    let env = "env-1b-target-denied";
    let app = mount_with(cx, vec![instance(env, PowerState::Stopped)]);
    let gateway = Arc::new(ScriptedGateway::new(env, vec![denied()]));
    let _installed = Installed::new(env, &gateway);

    connect_target(cx, &app, env);

    assert_eq!(gateway.seen(), vec![Seen::session(env)]);
    assert_refused(cx, &app, env);
}

#[gpui_kit::test]
fn a_pending_target_reads_again_and_never_falls_back(cx: &mut TestAppContext) {
    let env = "env-1b-target-pending";
    let app = mount_with(cx, vec![instance(env, PowerState::Stopped)]);
    let gateway = Arc::new(ScriptedGateway::new(
        env,
        vec![case("session_pending"), case("environment_unavailable")],
    ));
    let _installed = Installed::new(env, &gateway);

    connect_target(cx, &app, env);

    assert_eq!(gateway.seen(), vec![Seen::session(env), Seen::session(env)]);
    assert_refused(cx, &app, env);
}

#[gpui_kit::test]
fn a_failed_or_cancelled_hold_ends_the_target_read(cx: &mut TestAppContext) {
    let cases = [
        ("env-1b-target-hold-failed", "failed"),
        ("env-1b-target-hold-cancelled", "cancelled"),
    ];
    let app = mount_with(
        cx,
        cases
            .iter()
            .map(|(env, _)| instance(env, PowerState::Stopped))
            .collect(),
    );
    for (env, status) in cases {
        let gateway = Arc::new(
            ScriptedGateway::new(env, vec![case("pending"), held(env)])
                .with_operation(ended_operation(status)),
        );
        let _installed = Installed::new(env, &gateway);

        connect_target(cx, &app, env);

        assert_eq!(
            gateway.seen(),
            vec![Seen::session(env), Seen::operation(OP)],
            "{status}: only the hold Operation is read after it starts, and the session is \
             not read again"
        );
        assert_refused(cx, &app, env);
        let notice = read(cx, &app, |app| app.orbit.notice.clone().unwrap_or_default());
        let end = if status == "failed" {
            format!("hold Operation {OP} failed: conn.environment_asleep")
        } else {
            format!("hold Operation {OP} was cancelled")
        };
        assert!(notice.contains(&end), "{status}: {notice}");
    }
}

#[gpui_kit::test]
fn a_target_refuses_a_session_for_another_destination(cx: &mut TestAppContext) {
    let wrong = |env: &str, field: &str, value: Value| {
        let (status, mut body) = held(env);
        body["data"][field] = value;
        (status, body)
    };
    let cases = [
        (
            "env-1b-target-other-env",
            "environment_id",
            json!("env-somewhere-else"),
        ),
        (
            "env-1b-target-userinfo",
            "url",
            json!("http://user:pw@127.0.0.1:9"),
        ),
        ("env-1b-target-scheme", "url", json!("ftp://127.0.0.1:9")),
        ("env-1b-target-token-type", "token_type", json!("Basic")),
        ("env-1b-target-empty-token", "access_token", json!("  ")),
    ];
    let app = mount_with(cx, cases.iter().map(|(env, ..)| node(env)).collect());
    for (env, field, value) in cases {
        let gateway = Arc::new(ScriptedGateway::new(env, vec![wrong(env, field, value)]));
        let _installed = Installed::new(env, &gateway);

        connect_target(cx, &app, env);

        assert_eq!(gateway.seen(), vec![Seen::session(env)], "{field}");
        assert_refused(cx, &app, env);
    }
}

/// Plans the linked environments, which pairs `environment` through `pair_linked`, and runs
/// until that read ends.
fn pair(cx: &mut TestAppContext, app: &Entity<ConnApp>, environment: &str) {
    let started =
        cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(environment, cx)));
    assert!(started, "the planner pairs {environment}");
    assert!(read(cx, app, |app| app.pairing_for_test(environment)));
    settle(cx, app, |app| !app.pairing_for_test(environment));
}

/// `pair_linked` failed `environment`: it backs off, keeps no bearer and holds no connection.
fn assert_backed_off(cx: &mut TestAppContext, app: &Entity<ConnApp>, environment: &str) {
    let (failures, bearer, held, waking) = read(cx, app, |app| {
        (
            app.pair_failures_for_test(environment),
            app.orbit
                .sessions
                .bearer_for(environment)
                .map(str::to_owned),
            app.linked_generation_for_test(environment),
            app.orbit.waking_instance_id,
        )
    });
    assert_eq!(failures, Some(1), "one failure, waiting out its backoff");
    assert_eq!(bearer, None);
    assert_eq!(held, None, "no linked connection");
    assert_eq!(waking, None, "no Instance is woken");
    assert!(read(cx, app, |app| app.planned_pairings_for_test()).is_empty());
}

#[gpui_kit::test]
fn a_linked_environment_pairs_with_the_held_session_it_reads(cx: &mut TestAppContext) {
    let env = "env-1b-linked-held";
    let app = mount_with(cx, vec![node(env)]);
    let gateway = Arc::new(ScriptedGateway::new(
        env,
        vec![case("session_pending"), held(env)],
    ));
    let _installed = Installed::new(env, &gateway);

    pair(cx, &app, env);

    assert_eq!(gateway.seen(), vec![Seen::session(env), Seen::session(env)]);
    let (bearer, held, failures) = read(cx, &app, |app| {
        (
            app.orbit.sessions.bearer_for(env).map(str::to_owned),
            app.linked_generation_for_test(env),
            app.pair_failures_for_test(env).is_some(),
        )
    });
    assert_eq!(bearer.as_deref(), Some(CANARY));
    assert!(held.is_some(), "the linked connection starts");
    assert!(!failures);
}

#[gpui_kit::test]
fn a_denied_linked_environment_backs_off_without_another_route(cx: &mut TestAppContext) {
    let env = "env-1b-linked-denied";
    let app = mount_with(cx, vec![node(env)]);
    let gateway = Arc::new(ScriptedGateway::new(env, vec![denied()]));
    let _installed = Installed::new(env, &gateway);

    pair(cx, &app, env);

    assert_eq!(gateway.seen(), vec![Seen::session(env)]);
    assert_backed_off(cx, &app, env);
}

#[gpui_kit::test]
fn a_cancelled_hold_backs_the_linked_environment_off(cx: &mut TestAppContext) {
    let env = "env-1b-linked-cancelled";
    let app = mount_with(cx, vec![node(env)]);
    let gateway = Arc::new(
        ScriptedGateway::new(env, vec![case("pending"), held(env)])
            .with_operation(ended_operation("cancelled")),
    );
    let _installed = Installed::new(env, &gateway);

    pair(cx, &app, env);

    assert_eq!(
        gateway.seen(),
        vec![Seen::session(env), Seen::operation(OP)]
    );
    assert_backed_off(cx, &app, env);
}

#[gpui_kit::test]
fn a_session_read_for_a_replaced_primary_is_dropped(cx: &mut TestAppContext) {
    let env = "env-1b-linked-replaced";
    let app = mount_with(cx, vec![node(env)]);
    let gate = Arc::new(tokio::sync::Notify::new());
    let gateway = Arc::new(ScriptedGateway::new(env, vec![held(env)]).gated(Arc::clone(&gate)));
    let _installed = Installed::new(env, &gateway);

    let started = cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(env, cx)));
    assert!(started, "the planner pairs {env}");
    let deadline = Instant::now() + SETTLE;
    while gateway.seen().is_empty() {
        assert!(Instant::now() < deadline, "the read did not start");
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    // Another primary connection replaces the one the read was for.
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.connection_gen = app.connection_gen.wrapping_add(1);
        });
    });
    gate.notify_one();
    settle(cx, &app, |app| !app.pairing_for_test(env));

    let (bearer, held) = read(cx, &app, |app| {
        (
            app.orbit.sessions.bearer_for(env).map(str::to_owned),
            app.linked_generation_for_test(env),
        )
    });
    assert_eq!(bearer, None, "the late session is not kept");
    assert_eq!(held, None, "and does not connect");
    assert_eq!(gateway.seen(), vec![Seen::session(env)]);
}

/// The read `connect_orbit_target` holds now, to watch it stop once a later choice replaces it.
fn target_read(cx: &mut TestAppContext, app: &Entity<ConnApp>) -> tokio::task::AbortHandle {
    read(cx, app, |app| app.orbit.target_read.clone()).expect("a target read is out")
}

/// Runs the app until `read`'s task has ended. Called while its Gateway answer is still gated,
/// so the task can only have ended by being stopped, never by an answer.
fn until_stopped(cx: &mut TestAppContext, read: &tokio::task::AbortHandle) {
    let deadline = Instant::now() + SETTLE;
    while !read.is_finished() {
        assert!(Instant::now() < deadline, "the replaced read did not stop");
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.run_until_parked();
}

/// Starts `connect_orbit_target` for `environment` and runs until its gated read is in flight.
fn start_target(
    cx: &mut TestAppContext,
    app: &Entity<ConnApp>,
    environment: &str,
    gateway: &ScriptedGateway,
) {
    let id = environment.to_owned();
    cx.update(|cx| app.update(cx, |app, cx| app.connect_orbit_target(id, cx)));
    let deadline = Instant::now() + SETTLE;
    while gateway.seen().is_empty() {
        assert!(Instant::now() < deadline, "the read did not start");
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The user picks target A, then target B while A's read is still out (a hold can take up to
/// 60 s). Picking B stops A's read before the Gateway answers it: A keeps no bearer, connects
/// nothing, reads nothing more and leaves B's "Connecting" notice; B's own answer connects B.
/// Then the user picks C and, while C's read is out, B again, which connects at once with B's
/// cached bearer and stops C's read the same way: C changes nothing.
#[gpui_kit::test]
fn a_late_target_read_does_not_replace_a_later_choice(cx: &mut TestAppContext) {
    let (first, second) = ("env-1b-target-first", "env-1b-target-second");
    let app = mount_with(cx, vec![node(first), node(second)]);
    let first_gate = Arc::new(tokio::sync::Notify::new());
    let second_gate = Arc::new(tokio::sync::Notify::new());
    let first_gateway =
        Arc::new(ScriptedGateway::new(first, vec![held(first)]).gated(Arc::clone(&first_gate)));
    let second_gateway = Arc::new(
        ScriptedGateway::new(second, vec![held(second), held(second)])
            .gated(Arc::clone(&second_gate)),
    );
    let _first = Installed::new(first, &first_gateway);
    let _second = Installed::new(second, &second_gateway);

    start_target(cx, &app, first, &first_gateway);
    let first_read = target_read(cx, &app);
    start_target(cx, &app, second, &second_gateway);
    // Picking B stopped A's read while its answer was still gated; opening the gate now
    // delivers nothing.
    until_stopped(cx, &first_read);
    first_gate.notify_one();
    cx.run_until_parked();
    assert_eq!(
        first_gateway.answered(),
        0,
        "A's stopped read takes no answer"
    );

    let (bearer, active, connecting, notice) = read(cx, &app, |app| {
        (
            app.orbit.sessions.bearer_for(first).map(str::to_owned),
            app.orbit.active_server_id.clone(),
            app.orbit.connecting_server_id.clone(),
            app.orbit.notice.clone().unwrap_or_default(),
        )
    });
    assert_eq!(bearer, None, "the late session is not kept");
    assert_eq!(active, None, "and does not connect");
    assert_eq!(connecting.as_deref(), Some(second), "B is still the choice");
    assert!(notice.starts_with("Connecting to"), "{notice}");

    second_gate.notify_one();
    settle(cx, &app, |app| {
        app.orbit.active_server_id.as_deref() == Some(second)
    });
    assert_eq!(
        read(cx, &app, |app| app
            .orbit
            .sessions
            .bearer_for(first)
            .map(str::to_owned)),
        None
    );
    assert_eq!(first_gateway.seen(), vec![Seen::session(first)]);
    assert_eq!(first_gateway.answered(), 0);
    assert_eq!(second_gateway.seen(), vec![Seen::session(second)]);

    let third = "env-1b-target-third";
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_fleet_for_test(OrbitFleet::from_targets(
                vec![node(first), node(second), node(third)],
                None,
            ));
        });
    });
    let third_gate = Arc::new(tokio::sync::Notify::new());
    let third_gateway =
        Arc::new(ScriptedGateway::new(third, vec![held(third)]).gated(Arc::clone(&third_gate)));
    let _third = Installed::new(third, &third_gateway);
    start_target(cx, &app, third, &third_gateway);
    let third_read = target_read(cx, &app);
    let id = second.to_owned();
    cx.update(|cx| app.update(cx, |app, cx| app.connect_orbit_target(id, cx)));
    // Choosing B again stopped C's read while its answer was still gated.
    until_stopped(cx, &third_read);
    third_gate.notify_one();
    cx.run_until_parked();
    assert_eq!(
        third_gateway.answered(),
        0,
        "C's stopped read takes no answer"
    );
    assert_eq!(
        third_gateway.seen(),
        vec![Seen::session(third)],
        "C reads nothing more"
    );

    until_answered(cx, &second_gateway, 2);
    settle(cx, &app, |app| app.orbit.target_read.is_none());
    let (bearer, active) = read(cx, &app, |app| {
        (
            app.orbit.sessions.bearer_for(third).map(str::to_owned),
            app.orbit.active_server_id.clone(),
        )
    });
    assert_eq!(bearer, None, "the late session is not kept");
    assert_eq!(active.as_deref(), Some(second), "B, confirmed again, stays");
    assert_eq!(
        second_gateway.seen(),
        vec![Seen::session(second), Seen::session(second)],
        "B's saved bearer is no grant: the Hub confirms B again"
    );
    assert_eq!(
        first_gateway.seen(),
        vec![Seen::session(first)],
        "A reads nothing more"
    );
    assert_eq!(first_gateway.answered(), 0);
}

/// Runs the app for `wait` of wall time, long enough for a live read to poll again
/// (the held-session pending interval is 2 s).
fn run_for(cx: &mut TestAppContext, wait: Duration) {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How long a stopped read is watched for another poll: past one pending interval.
const PAST_A_POLL: Duration = Duration::from_secs(3);

/// Runs until `gateway` has answered `count` requests, without waiting for the app to take them.
fn until_answered(cx: &mut TestAppContext, gateway: &ScriptedGateway, count: usize) {
    let deadline = Instant::now() + SETTLE;
    while gateway.answered() < count {
        assert!(
            Instant::now() < deadline,
            "the Gateway was not read in time"
        );
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A fleet update removes a linked environment while its held session is still being read (the
/// Gateway said the session is pending, so the read polls again in 2 s). The read stops: no
/// further poll, no bearer kept, no connection, no backoff. Before the fix the read kept polling
/// and its late session connected the removed environment.
#[gpui_kit::test]
fn a_linked_read_stops_when_the_fleet_drops_its_environment(cx: &mut TestAppContext) {
    let env = "env-1b-linked-removed";
    let app = mount_with(cx, vec![node(env)]);
    let gateway = Arc::new(ScriptedGateway::new(
        env,
        vec![case("session_pending"), held(env)],
    ));
    let _installed = Installed::new(env, &gateway);

    let started = cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(env, cx)));
    assert!(started, "the planner pairs {env}");
    until_answered(cx, &gateway, 1);
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_fleet_for_test(OrbitFleet::from_targets(Vec::new(), None));
            app.drop_unplanned_for_test();
        });
    });
    assert!(!read(cx, &app, |app| app.pairing_for_test(env)));
    run_for(cx, PAST_A_POLL);

    assert_eq!(gateway.seen(), vec![Seen::session(env)], "no late poll");
    let (bearer, held, failures, waking) = read(cx, &app, |app| {
        (
            app.orbit.sessions.bearer_for(env).map(str::to_owned),
            app.linked_generation_for_test(env),
            app.pair_failures_for_test(env),
            app.orbit.waking_instance_id,
        )
    });
    assert_eq!(bearer, None, "no bearer is kept");
    assert_eq!(held, None, "no linked connection");
    assert_eq!(failures, None, "a stopped read is not a failure");
    assert_eq!(waking, None, "no Instance is woken");
}

/// A fleet update that still lists the environment leaves its read alone: it polls again and
/// connects, as an untouched read does.
#[gpui_kit::test]
fn a_linked_read_still_wanted_after_a_fleet_update_connects(cx: &mut TestAppContext) {
    let (env, other) = ("env-1b-linked-kept", "env-1b-linked-other");
    let app = mount_with(cx, vec![node(env), node(other)]);
    let gateway = Arc::new(ScriptedGateway::new(
        env,
        vec![case("session_pending"), held(env)],
    ));
    let _installed = Installed::new(env, &gateway);

    let started = cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(env, cx)));
    assert!(started, "the planner pairs {env}");
    until_answered(cx, &gateway, 1);
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_fleet_for_test(OrbitFleet::from_targets(vec![node(env)], None));
            app.drop_unplanned_for_test();
        });
    });
    assert!(read(cx, &app, |app| app.pairing_for_test(env)));
    settle(cx, &app, |app| !app.pairing_for_test(env));

    assert_eq!(gateway.seen(), vec![Seen::session(env), Seen::session(env)]);
    let (bearer, held) = read(cx, &app, |app| {
        (
            app.orbit.sessions.bearer_for(env).map(str::to_owned),
            app.linked_generation_for_test(env),
        )
    });
    assert_eq!(bearer.as_deref(), Some(CANARY));
    assert!(held.is_some(), "the linked connection starts");
}

/// The environment is removed while its first read waits on the Gateway, then listed again and
/// paired again at once: the stopped read is no attempt to wait out. Removal stopped the first
/// read before its refusal was answered, so nothing backs the environment off or ends the newer
/// read; the newer read connects, once.
#[gpui_kit::test]
fn a_readded_environment_ignores_its_removed_reads_late_answer(cx: &mut TestAppContext) {
    let env = "env-1b-linked-readded";
    let app = mount_with(cx, vec![node(env)]);
    let gate = Arc::new(tokio::sync::Notify::new());
    let gateway = Arc::new(
        ScriptedGateway::new(env, vec![denied(), case("session_pending"), held(env)])
            .gated(Arc::clone(&gate)),
    );
    let _installed = Installed::new(env, &gateway);

    let started = cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(env, cx)));
    assert!(started, "the planner pairs {env}");
    let deadline = Instant::now() + SETTLE;
    while gateway.seen().is_empty() {
        assert!(Instant::now() < deadline, "the read did not start");
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_fleet_for_test(OrbitFleet::from_targets(Vec::new(), None));
            app.drop_unplanned_for_test();
            app.set_fleet_for_test(OrbitFleet::from_targets(vec![node(env)], None));
        });
    });
    let started = cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(env, cx)));
    assert!(started, "the planner pairs {env} again");
    until_answered(cx, &gateway, 1);
    // Removing the environment stopped the first read before its refusal was answered, so
    // opening its gate now, while the new read waits out its pending answer, delivers nothing.
    gate.notify_one();
    run_for(cx, Duration::from_millis(300));
    let (pairing, failures) = read(cx, &app, |app| {
        (app.pairing_for_test(env), app.pair_failures_for_test(env))
    });
    assert!(pairing, "the newer read is still held");
    assert_eq!(failures, None, "nothing backs the environment off");

    settle(cx, &app, |app| !app.pairing_for_test(env));
    assert_eq!(
        gateway.seen(),
        vec![Seen::session(env), Seen::session(env), Seen::session(env)]
    );
    assert_eq!(
        gateway.answered(),
        2,
        "the removed read never took its answer"
    );
    let (bearer, held, failures) = read(cx, &app, |app| {
        (
            app.orbit.sessions.bearer_for(env).map(str::to_owned),
            app.linked_generation_for_test(env),
            app.pair_failures_for_test(env),
        )
    });
    assert_eq!(bearer.as_deref(), Some(CANARY));
    assert!(held.is_some(), "one linked connection starts");
    assert_eq!(failures, None);
}

/// A target read and a linked read are out, both told the session is pending, when the user
/// picks a target with a saved bearer in Settings. The Hub confirms it, and that connection
/// replaces the primary: both reads stop polling, keep no bearer and connect nothing; the chosen
/// target stays.
#[gpui_kit::test]
fn a_new_primary_stops_the_reads_it_replaces(cx: &mut TestAppContext) {
    let (target, linked, chosen) = (
        "env-1b-replace-target",
        "env-1b-replace-linked",
        "env-1b-replace-chosen",
    );
    let app = mount_with(cx, vec![node(target), node(linked), node(chosen)]);
    let target_gateway = Arc::new(ScriptedGateway::new(
        target,
        vec![case("session_pending"), held(target)],
    ));
    let linked_gateway = Arc::new(ScriptedGateway::new(
        linked,
        vec![case("session_pending"), held(linked)],
    ));
    let chosen_gateway = Arc::new(ScriptedGateway::new(chosen, vec![held(chosen)]));
    let _target = Installed::new(target, &target_gateway);
    let _linked = Installed::new(linked, &linked_gateway);
    let _chosen = Installed::new(chosen, &chosen_gateway);

    let started = cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(linked, cx)));
    assert!(started, "the planner pairs {linked}");
    start_target(cx, &app, target, &target_gateway);
    until_answered(cx, &target_gateway, 1);
    until_answered(cx, &linked_gateway, 1);
    let id = chosen.to_owned();
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.orbit
                .sessions
                .record_bearer(chosen, SILENT_URL, chosen, "synthetic-saved-bearer");
            app.connect_orbit_target(id, cx);
        });
    });
    run_for(cx, PAST_A_POLL);

    assert_eq!(
        target_gateway.seen(),
        vec![Seen::session(target)],
        "no late poll"
    );
    assert_eq!(
        linked_gateway.seen(),
        vec![Seen::session(linked)],
        "no late poll"
    );
    let (target_bearer, linked_bearer, held, pairing, active) = read(cx, &app, |app| {
        (
            app.orbit.sessions.bearer_for(target).map(str::to_owned),
            app.orbit.sessions.bearer_for(linked).map(str::to_owned),
            app.linked_generation_for_test(linked),
            app.pairing_for_test(linked),
            app.orbit.active_server_id.clone(),
        )
    });
    assert_eq!(target_bearer, None);
    assert_eq!(linked_bearer, None);
    assert_eq!(held, None);
    assert!(!pairing);
    assert_eq!(active.as_deref(), Some(chosen), "the chosen target stays");
    assert_eq!(
        chosen_gateway.seen(),
        vec![Seen::session(chosen)],
        "its saved bearer is no grant: the Hub confirms it"
    );
}

/// The user picks target A, whose session is pending, then target B. A's read stops polling at
/// once; B's read connects B.
#[gpui_kit::test]
fn a_replaced_target_read_stops_polling(cx: &mut TestAppContext) {
    let (first, second) = ("env-1b-target-stop-first", "env-1b-target-stop-second");
    let app = mount_with(cx, vec![node(first), node(second)]);
    let first_gateway = Arc::new(ScriptedGateway::new(
        first,
        vec![case("session_pending"), held(first)],
    ));
    let second_gate = Arc::new(tokio::sync::Notify::new());
    let second_gateway = Arc::new(
        ScriptedGateway::new(second, vec![held(second), held(second)])
            .gated(Arc::clone(&second_gate)),
    );
    let _first = Installed::new(first, &first_gateway);
    let _second = Installed::new(second, &second_gateway);

    start_target(cx, &app, first, &first_gateway);
    until_answered(cx, &first_gateway, 1);
    start_target(cx, &app, second, &second_gateway);
    run_for(cx, PAST_A_POLL);
    assert_eq!(
        first_gateway.seen(),
        vec![Seen::session(first)],
        "no late poll"
    );

    second_gate.notify_one();
    settle(cx, &app, |app| {
        app.orbit.active_server_id.as_deref() == Some(second)
    });
    assert_eq!(
        read(cx, &app, |app| app
            .orbit
            .sessions
            .bearer_for(first)
            .map(str::to_owned)),
        None
    );
    assert_eq!(second_gateway.seen(), vec![Seen::session(second)]);
}

/// Access to a linked environment is lost while its read waits on the Gateway, then given back
/// and the environment paired again. Removal stopped the lost read before its session, with its
/// own synthetic bearer, was answered: that session is never received or kept and never replaces
/// the new connection, so re-adding cannot reuse a stale bearer.
#[gpui_kit::test]
fn a_readded_environment_never_keeps_its_removed_reads_bearer(cx: &mut TestAppContext) {
    let env = "env-1b-linked-stale";
    let stale = "synthetic-stale-bearer";
    let app = mount_with(cx, vec![node(env)]);
    let (status, mut late) = held(env);
    late["data"]["access_token"] = json!(stale);
    let gate = Arc::new(tokio::sync::Notify::new());
    let gateway = Arc::new(
        ScriptedGateway::new(env, vec![(status, late), held(env)]).gated(Arc::clone(&gate)),
    );
    let _installed = Installed::new(env, &gateway);

    let started = cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(env, cx)));
    assert!(started, "the planner pairs {env}");
    let deadline = Instant::now() + SETTLE;
    while gateway.seen().is_empty() {
        assert!(Instant::now() < deadline, "the read did not start");
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_fleet_for_test(OrbitFleet::from_targets(Vec::new(), None));
            app.drop_unplanned_for_test();
            app.set_fleet_for_test(OrbitFleet::from_targets(vec![node(env)], None));
        });
    });
    let started = cx.update(|cx| app.update(cx, |app, cx| app.pair_planned_for_test(env, cx)));
    assert!(started, "the planner pairs {env} again");
    settle(cx, &app, |app| !app.pairing_for_test(env));
    let connected = read(cx, &app, |app| app.linked_generation_for_test(env));
    assert!(connected.is_some(), "the new read connects");

    // The lost read was stopped, so opening its gate delivers nothing.
    gate.notify_one();
    run_for(cx, Duration::from_millis(300));
    let (bearer, held) = read(cx, &app, |app| {
        (
            app.orbit.sessions.bearer_for(env).map(str::to_owned),
            app.linked_generation_for_test(env),
        )
    });
    assert_eq!(
        bearer.as_deref(),
        Some(CANARY),
        "the stale bearer is never kept"
    );
    assert_eq!(held, connected, "the connection is not replaced");
    assert_eq!(
        gateway.answered(),
        1,
        "the removed read never took its answer"
    );
}

/// The bearer a saved session kept from an earlier connection. It must never open one.
const SAVED_BEARER: &str = "saved-bearer-from-an-old-link";

/// Saves `environment`'s old session, as a device that connected to it before does.
fn save_old_session(cx: &mut TestAppContext, app: &Entity<ConnApp>, environment: &str) {
    let id = environment.to_owned();
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.orbit
                .sessions
                .record_bearer(id.clone(), SILENT_URL, id, SAVED_BEARER);
        });
    });
}

#[gpui_kit::test]
fn a_saved_target_connects_only_after_the_hub_confirms(cx: &mut TestAppContext) {
    let refused = "env-2b9-saved-refused";
    let confirmed = "env-2b9-saved-confirmed";
    let app = mount_with(cx, vec![node(refused), node(confirmed)]);
    save_old_session(cx, &app, refused);
    save_old_session(cx, &app, confirmed);

    // The Hub refuses: the saved bearer opens nothing.
    let gateway = Arc::new(ScriptedGateway::new(refused, vec![denied()]));
    let installed = Installed::new(refused, &gateway);
    connect_target(cx, &app, refused);
    drop(installed);
    assert_eq!(
        gateway.seen(),
        vec![Seen::session(refused)],
        "the Hub is asked"
    );
    let (active, notice) = read(cx, &app, |app| {
        (
            app.orbit.active_server_id.clone(),
            app.orbit.notice.clone().unwrap_or_default(),
        )
    });
    assert_eq!(active, None, "no connection starts with the saved bearer");
    assert!(notice.starts_with("Pairing failed for"), "{notice}");

    // The Hub confirms: the connection uses its session, not the saved one.
    let gateway = Arc::new(ScriptedGateway::new(confirmed, vec![held(confirmed)]));
    let _installed = Installed::new(confirmed, &gateway);
    connect_target(cx, &app, confirmed);
    assert_eq!(gateway.seen(), vec![Seen::session(confirmed)]);
    let (active, bearer) = read(cx, &app, |app| {
        (
            app.orbit.active_server_id.clone(),
            app.orbit.sessions.bearer_for(confirmed).map(str::to_owned),
        )
    });
    assert_eq!(active.as_deref(), Some(confirmed));
    assert_eq!(
        bearer.as_deref(),
        Some(CANARY),
        "the Hub's bearer replaces the old one"
    );
}

#[gpui_kit::test]
fn a_saved_target_the_fleet_no_longer_lists_stays_closed(cx: &mut TestAppContext) {
    let env = "env-2b9-saved-unlisted";
    let app = mount_with(cx, Vec::new());
    save_old_session(cx, &app, env);
    let gateway = Arc::new(ScriptedGateway::new(env, vec![held(env)]));
    let _installed = Installed::new(env, &gateway);

    connect_target(cx, &app, env);

    assert!(
        gateway.seen().is_empty(),
        "nothing to confirm for an unlisted target"
    );
    let (active, connected, notice) = read(cx, &app, |app| {
        (
            app.orbit.active_server_id.clone(),
            app.connection.is_some(),
            app.orbit.notice.clone().unwrap_or_default(),
        )
    });
    assert_eq!(active, None);
    assert!(!connected, "the saved bearer opened no connection");
    assert!(notice.contains("was not found"), "{notice}");
}

#[gpui_kit::test]
fn a_saved_linked_environment_reconnects_only_after_the_hub_confirms(cx: &mut TestAppContext) {
    let refused = "env-2b9-linked-refused";
    let confirmed = "env-2b9-linked-confirmed";
    let app = mount_with(cx, vec![node(refused), node(confirmed)]);
    save_old_session(cx, &app, refused);
    save_old_session(cx, &app, confirmed);
    let refusing = Arc::new(ScriptedGateway::new(refused, vec![denied()]));
    let confirming = Arc::new(ScriptedGateway::new(confirmed, vec![held(confirmed)]));
    let _refusing = Installed::new(refused, &refusing);
    let _confirming = Installed::new(confirmed, &confirming);

    let mut planned = cx.update(|cx| app.update(cx, |app, cx| app.reconnect_planned_for_test(cx)));
    planned.sort();
    assert_eq!(
        planned,
        [confirmed, refused],
        "both saved environments reconnect"
    );
    settle(cx, &app, |app| {
        !app.pairing_for_test(refused) && !app.pairing_for_test(confirmed)
    });

    assert_eq!(refusing.seen(), vec![Seen::session(refused)]);
    assert_eq!(confirming.seen(), vec![Seen::session(confirmed)]);
    let (refused_held, refused_failures, confirmed_held, confirmed_bearer) =
        read(cx, &app, |app| {
            (
                app.linked_generation_for_test(refused),
                app.pair_failures_for_test(refused),
                app.linked_generation_for_test(confirmed),
                app.orbit.sessions.bearer_for(confirmed).map(str::to_owned),
            )
        });
    assert_eq!(refused_held, None, "a refused environment opens nothing");
    assert_eq!(refused_failures, Some(1), "and waits out its backoff");
    assert!(confirmed_held.is_some(), "a confirmed one connects");
    assert_eq!(confirmed_bearer.as_deref(), Some(CANARY));

    // Inside its backoff, a refused environment is not read again.
    let planned = cx.update(|cx| app.update(cx, |app, cx| app.reconnect_planned_for_test(cx)));
    assert_eq!(planned, [refused], "the planner still wants it");
    run_for(cx, Duration::from_millis(100));
    assert_eq!(refusing.seen().len(), 1, "no read inside the backoff");
}

/// Set only in the child process [`legacy_direct_state_opens_no_connection_at_launch`] starts,
/// so the old direct-server env vars never touch this test process.
const LAUNCH_CHILD: &str = "CONN_GPUI_TEST_LAUNCH_CHILD";
/// The removed direct-server URL variable, spelled in two halves so a search of the tree for it
/// finds nothing that still reads it.
const LEGACY_SERVER_VAR: &str = concat!("CONN_GPUI_", "SERVER");
/// A bearer the removed direct-connect path saved in `server.json`.
const LEGACY_BEARER: &str = "legacy-direct-bearer-2b5";

#[test]
fn legacy_direct_state_opens_no_connection_at_launch() {
    if std::env::var_os(LAUNCH_CHILD).is_some() {
        return;
    }
    let dir = tempfile::tempdir().expect("a config folder");
    // What the removed Settings › Connect to conn-server form saved, newer than anything else.
    let legacy = json!({
        "url": SILENT_URL,
        "label": "legacy",
        "bearer": LEGACY_BEARER,
        "updated_at_unix": i64::from(i32::MAX),
    });
    std::fs::write(dir.path().join("server.json"), legacy.to_string()).expect("server.json");
    // An Orbit target this device connected to before; the Hub has not confirmed it.
    let mut sessions = conn_desktop::orbit::OrbitSessionStore::default();
    sessions.record_bearer("env-2b5-cached", SILENT_URL, "cached", SAVED_BEARER);
    sessions
        .save_to(&dir.path().join("orbit-sessions.json"))
        .expect("orbit-sessions.json");
    let token_file = dir.path().join("bearer");
    std::fs::write(&token_file, "legacy-env-token-file").expect("token file");

    let output = std::process::Command::new(std::env::current_exe().expect("the test binary"))
        .args([
            "held_session_tests::legacy_direct_state_child",
            "--test-threads=1",
        ])
        .env(LAUNCH_CHILD, "1")
        .env("CONN_GPUI_CONFIG_DIR", dir.path())
        .env(LEGACY_SERVER_VAR, SILENT_URL)
        .env("CONN_GPUI_TOKEN", "legacy-env-token")
        .env("CONN_GPUI_TOKEN_FILE", &token_file)
        .env(
            "CONN_GPUI_PAIRING_URL",
            format!("{SILENT_URL}/pair#token=legacy-pairing-code"),
        )
        .env_remove("CONN_GPUI_DEMO")
        .output()
        .expect("the child test runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(
        stdout.contains("1 passed"),
        "the child ran its launch check: {stdout}"
    );
    // Ignored, not deleted.
    let kept = std::fs::read_to_string(dir.path().join("server.json")).expect("server.json kept");
    assert!(kept.contains(LEGACY_BEARER));
}

/// The launch half of [`legacy_direct_state_opens_no_connection_at_launch`]: it opens the window
/// the way `main` does, with no injected server, under that test's legacy state and env vars.
#[gpui_kit::test]
fn legacy_direct_state_child(cx: &mut TestAppContext) {
    if std::env::var_os(LAUNCH_CHILD).is_none() {
        return;
    }
    cx.executor().allow_parking();
    let (_window, app) = mount_app(cx);
    run_for(cx, Duration::from_millis(500));
    let (connected, server_url, status, connecting, linked) = read(cx, &app, |app| {
        (
            app.connection.is_some(),
            app.server_url.clone(),
            app.status.clone(),
            app.orbit.connecting_server_id.clone(),
            app.linked.statuses.len(),
        )
    });
    assert!(!connected, "no Station connection at launch");
    assert_eq!(server_url, None, "no direct server chosen");
    assert!(status.is_none(), "{status:?}");
    assert_eq!(
        connecting, None,
        "the cached Orbit target waits for the Hub"
    );
    assert_eq!(linked, 0, "no linked environment connects");
}
