//! The native held-session adapter, driven through `OrbitFleetClient` by a scripted transport on
//! Tokio's paused clock. Answers come from `contracts/conn-session.json` or are synthetic and in
//! the same shape; nothing touches a network.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::*;
use crate::client::OrbitErrorReason;
use crate::fleet::{BearerCheckOutcome, EnvironmentConnectPlan, OrbitFleetClient};
use crate::gateway::{BoxFuture, GatewayResponse, checked_url};

const ENV: &str = "env-default";
const OP: &str = "00000000-0000-4000-8000-000000000001";
const OP2: &str = "00000000-0000-4000-8000-000000000009";
const SESSION: &str = "/environments/env-default/session";
/// A synthetic secret. It must never reach `Debug`, `Display` or an error.
const CANARY: &str = "canary-SECRET-7f3a91";

fn contract() -> Value {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../contracts/conn-session.json"
    );
    let text = std::fs::read_to_string(path).expect("contracts/conn-session.json");
    serde_json::from_str(&text).expect("the contract is JSON")
}

fn case(contract: &Value, name: &str) -> Reply {
    let status = u16::try_from(contract[name]["status"].as_u64().expect("status")).expect("u16");
    answer(status, &contract[name]["answer"])
}

fn answer(status: u16, body: &Value) -> Reply {
    Reply::Answer {
        status,
        body: body.to_string(),
        latency: Duration::from_millis(100),
    }
}

fn op_path(id: &str) -> String {
    format!("/operations/{id}")
}

fn held_answer(token: &str, url: &str, expires_at: Value) -> Value {
    json!({"data": {
        "environment_id": ENV, "url": url, "token_type": "Bearer",
        "access_token": token, "expires_at": expires_at
    }})
}

fn held(token: &str) -> Reply {
    answer(
        200,
        &held_answer(token, "http://10.44.0.5:3800", Value::Null),
    )
}

/// An Operation in the Gateway's shape (`crates/gateway/src/api/conn.rs`, `instance_session`).
fn operation(id: &str, status: &str, result: Value, error_code: Value) -> Value {
    json!({"data": {
        "id": id, "node": "dev", "kind": "conn.session_hold",
        "input": {"held_id": 1, "instance_id": 1, "consumer": "phone",
                  "consumer_identity": "phone"},
        "status": status, "result": result, "error": null, "error_code": error_code,
        "created_at": "2026-01-01T00:00:00+00:00", "finished_at": null,
        "poll_after_seconds": if status == "running" { json!(2) } else { Value::Null }
    }})
}

fn error_answer(code: &str, message: &str) -> Value {
    json!({"error": {"code": code, "message": message}})
}

enum Reply {
    Answer {
        status: u16,
        body: String,
        latency: Duration,
    },
    /// Never answers; counts its drop.
    Hang,
    Fail(GatewayError),
}

#[derive(Debug, Clone)]
struct Seen {
    path: String,
    root: bool,
    timeout: Option<Duration>,
    at: Duration,
}

/// Answers each request with the next scripted reply, which must be for that path.
struct Script {
    replies: Mutex<VecDeque<(String, Reply)>>,
    seen: Mutex<Vec<Seen>>,
    start: Instant,
    dropped: Arc<AtomicUsize>,
}

impl Script {
    fn new(replies: impl IntoIterator<Item = (String, Reply)>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into_iter().collect()),
            seen: Mutex::default(),
            start: Instant::now(),
            dropped: Arc::default(),
        })
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("seen").clone()
    }

    fn left(&self) -> usize {
        self.replies.lock().expect("replies").len()
    }
}

struct DropCount(Arc<AtomicUsize>);

impl Drop for DropCount {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

impl GatewayTransport for Script {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        assert!(checked_url(&request).is_ok(), "allowlisted: {request:?}");
        assert_eq!(
            request.method,
            crate::gateway::GatewayMethod::Get,
            "reads only"
        );
        assert!(request.body.is_none() && request.idempotency_key.is_none());
        self.seen.lock().expect("seen").push(Seen {
            path: request.path.clone(),
            root: request.root,
            timeout: request.timeout,
            at: self.start.elapsed(),
        });
        let (path, reply) = self
            .replies
            .lock()
            .expect("replies")
            .pop_front()
            .unwrap_or_else(|| panic!("no reply scripted for {}", request.path));
        assert_eq!(request.path, path, "request order");
        let guard = DropCount(Arc::clone(&self.dropped));
        Box::pin(async move {
            let _guard = guard;
            match reply {
                Reply::Answer {
                    status,
                    body,
                    latency,
                } => {
                    tokio::time::sleep(latency).await;
                    Ok(GatewayResponse { status, body })
                }
                Reply::Hang => std::future::pending().await,
                Reply::Fail(error) => Err(error),
            }
        })
    }
}

fn client(script: &Arc<Script>) -> OrbitFleetClient {
    OrbitFleetClient::new(Arc::clone(script) as Arc<dyn GatewayTransport>)
}

async fn read(
    script: &Arc<Script>,
    request: HeldSessionRequest,
) -> Result<OrbitHeldSession, HeldSessionError> {
    client(script).read_held_session(&request).await
}

fn req() -> HeldSessionRequest {
    HeldSessionRequest::new(ENV)
}

fn hold_error(result: Result<OrbitHeldSession, HeldSessionError>) -> (HoldError, Option<u16>) {
    match result {
        Err(HeldSessionError::Hold { error, status }) => (error, status),
        other => panic!("expected a hold error, got {other:?}"),
    }
}

fn op_id(id: &str) -> OperationId {
    OperationId::parse(id).expect("uuid")
}

/// Every error form the caller can see, for leak checks.
fn shown(error: &HeldSessionError) -> String {
    let profile = ProfileError::from(error.clone());
    format!("{error} | {error:?} | {profile} | {profile:?}")
}

#[tokio::test(start_paused = true)]
async fn pending_accepted_completed_then_ready() {
    let contract = contract();
    let script = Script::new([
        (SESSION.to_owned(), case(&contract, "pending")),
        (
            op_path(OP),
            answer(200, &operation(OP, "running", Value::Null, Value::Null)),
        ),
        (op_path(OP), case(&contract, "succeeded")),
        (SESSION.to_owned(), case(&contract, "held")),
    ]);
    let session = client(&script)
        .held_session(ENV)
        .await
        .expect("held after the Operation");
    assert_eq!(session.environment_id, ENV);
    assert_eq!(session.url.as_str(), "http://10.44.0.5:3800/");
    assert_eq!(session.access_token, "fixture-token");
    assert_eq!(session.expires_at, None);
    assert!(
        !format!("{session:?}").contains("fixture-token"),
        "Debug redacts"
    );

    let seen = script.seen();
    let routes: Vec<_> = seen.iter().map(|s| (s.path.as_str(), s.root)).collect();
    assert_eq!(
        routes,
        [
            (SESSION, false),
            (op_path(OP).as_str(), true),
            (op_path(OP).as_str(), true),
            (SESSION, false),
        ],
        "session, Operation by UUID twice, session again"
    );
    // Each request carries the time left of one read, never a fresh 60 s.
    assert_eq!(seen[0].timeout, Some(Duration::from_secs(60)));
    for pair in seen.windows(2) {
        assert!(pair[1].timeout < pair[0].timeout, "{seen:?}");
        assert_eq!(
            pair[1].timeout.expect("timeout") + pair[1].at,
            Duration::from_secs(60),
            "one deadline: {seen:?}"
        );
    }
    // Three 100 ms answers, two 2 s polls (`poll_after_seconds`), then the immediate re-read.
    assert_eq!(seen[3].at, Duration::from_millis(4300));
}

#[tokio::test(start_paused = true)]
async fn repeated_session_pending_retries_every_2_s() {
    let contract = contract();
    let mut replies: Vec<_> = (0..3)
        .map(|_| (SESSION.to_owned(), case(&contract, "session_pending")))
        .collect();
    replies.push((SESSION.to_owned(), case(&contract, "held")));
    let script = Script::new(replies);
    read(&script, req()).await.expect("held after retries");
    let at: Vec<_> = script.seen().iter().map(|s| s.at).collect();
    assert_eq!(
        at,
        [0, 2100, 4200, 6300].map(Duration::from_millis),
        "2 s after each 409 conn.session_pending"
    );
}

#[tokio::test(start_paused = true)]
async fn pending_forever_ends_at_one_60_s_deadline() {
    let contract = contract();
    let replies: Vec<_> = (0..29)
        .map(|_| (SESSION.to_owned(), case(&contract, "session_pending")))
        .collect();
    let script = Script::new(replies);
    let start = Instant::now();
    let result = read(&script, req()).await;
    assert!(
        start.elapsed() <= Duration::from_secs(60),
        "{:?}",
        start.elapsed()
    );
    let error = result.expect_err("times out");
    assert_eq!(
        error,
        HeldSessionError::Hold {
            error: HoldError::TimedOut { operation_id: None },
            status: Some(409),
        }
    );
    assert_eq!(script.left(), 0, "no read after the last useful one");
    let profile = ProfileError::from(error);
    assert!(
        matches!(&profile, ProfileError::Gateway { code, status: 504, .. } if code == "conn.session_timeout"),
        "{profile:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_202_never_resets_the_deadline() {
    // A Gateway that starts a new hold Operation after each success: paced, and cut at 60 s.
    let mut replies = vec![];
    for n in 0..20u32 {
        let id = format!("00000000-0000-4000-8000-{n:012x}");
        replies.push((
            SESSION.to_owned(),
            answer(202, &operation(&id, "running", Value::Null, Value::Null)),
        ));
        replies.push((
            op_path(&id),
            answer(
                200,
                &operation(&id, "succeeded", json!({"instance_id": 1}), Value::Null),
            ),
        ));
    }
    let script = Script::new(replies);
    let start = Instant::now();
    let (error, status) = hold_error(read(&script, req()).await);
    assert!(
        start.elapsed() <= Duration::from_secs(60),
        "{:?}",
        start.elapsed()
    );
    assert!(matches!(error, HoldError::TimedOut { .. }), "{error:?}");
    assert_eq!(status, Some(200), "the last answer's status is kept");
    assert!(script.left() > 0, "the read stopped at the deadline");
    let last = script.seen().last().cloned().expect("sent");
    assert!(
        last.at < Duration::from_secs(60),
        "nothing sent at or after 60 s"
    );
}

#[tokio::test(start_paused = true)]
async fn a_hanging_request_is_cut_at_the_callers_shorter_limit() {
    let script = Script::new([(SESSION.to_owned(), Reply::Hang)]);
    let start = Instant::now();
    let result = read(&script, req().with_limit(Duration::from_secs(5))).await;
    assert_eq!(
        start.elapsed(),
        Duration::from_secs(5),
        "ends exactly at the limit"
    );
    assert_eq!(
        hold_error(result),
        (HoldError::TimedOut { operation_id: None }, None)
    );
    assert_eq!(script.seen()[0].timeout, Some(Duration::from_secs(5)));
    assert_eq!(
        script.dropped.load(Ordering::SeqCst),
        1,
        "the request was dropped"
    );

    // A hanging Operation read ends with that Operation's id, within 60 s overall.
    let contract = contract();
    let script = Script::new([
        (SESSION.to_owned(), case(&contract, "pending")),
        (op_path(OP), Reply::Hang),
    ]);
    let start = Instant::now();
    let result = read(&script, req()).await;
    assert_eq!(start.elapsed(), Duration::from_secs(60));
    assert_eq!(
        hold_error(result),
        (
            HoldError::TimedOut {
                operation_id: Some(op_id(OP))
            },
            Some(202)
        )
    );
    // The transport's own timeout counts the same.
    let script = Script::new([(SESSION.to_owned(), Reply::Fail(GatewayError::Timeout))]);
    assert_eq!(
        hold_error(read(&script, req()).await),
        (HoldError::TimedOut { operation_id: None }, None)
    );
    // Under 1 s left: the transport gets its 1 s floor, and the adapter still cuts at the limit.
    let script = Script::new([(SESSION.to_owned(), Reply::Hang)]);
    let start = Instant::now();
    let _ = read(&script, req().with_limit(Duration::from_millis(400))).await;
    assert_eq!(start.elapsed(), Duration::from_millis(400));
    assert_eq!(script.seen()[0].timeout, Some(Duration::from_secs(1)));
}

#[tokio::test(start_paused = true)]
async fn failed_and_cancelled_operations_are_distinct_ends() {
    let contract = contract();
    let failed = "00000000-0000-4000-8000-000000000003";
    let mut pending = contract["pending"]["answer"].clone();
    pending["data"]["id"] = json!(failed);
    pending["data"]["input"]["consumer"] = json!("tablet");
    let mut failed_show = contract["failed"]["answer"].clone();
    failed_show["data"]["error"] = json!(format!("agent said {CANARY}"));
    let script = Script::new([
        (SESSION.to_owned(), answer(202, &pending)),
        (op_path(failed), answer(200, &failed_show)),
    ]);
    let error = read(&script, req()).await.expect_err("failed");
    assert_eq!(
        error,
        HeldSessionError::Hold {
            error: HoldError::OperationFailed {
                operation_id: op_id(failed),
                code: ErrorCode::parse("conn.environment_asleep"),
            },
            status: Some(200),
        }
    );
    assert_eq!(error.code(), "conn.session_hold_failed");
    assert!(!shown(&error).contains(CANARY), "{}", shown(&error));
    assert!(
        shown(&error).contains("conn.environment_asleep"),
        "the code is kept"
    );
    assert_eq!(
        script.seen().len(),
        2,
        "no wake and no retry after a failure"
    );

    let script = Script::new([(
        SESSION.to_owned(),
        answer(202, &operation(OP, "cancelled", Value::Null, Value::Null)),
    )]);
    let error = read(&script, req()).await.expect_err("cancelled");
    assert_eq!(error.code(), "conn.session_hold_cancelled");
    assert!(matches!(
        ProfileError::from(error),
        ProfileError::Gateway { status: 202, .. }
    ));
}

#[tokio::test(start_paused = true)]
async fn cancellation_ends_the_read_and_drops_the_request() {
    let contract = contract();
    // Cancelled during the 2 s wait after a 409: no further read.
    let script = Script::new([
        (SESSION.to_owned(), case(&contract, "session_pending")),
        (SESSION.to_owned(), case(&contract, "held")),
    ]);
    let result = client(&script)
        .read_held_session_until(&req(), tokio::time::sleep(Duration::from_secs(1)))
        .await;
    assert_eq!(result.expect_err("cancelled"), HeldSessionError::Cancelled);
    assert_eq!(script.seen().len(), 1, "nothing sent after the cancel");
    assert_eq!(
        ProfileError::from(HeldSessionError::Cancelled).reason(),
        OrbitErrorReason::Gateway
    );

    // Cancelled while a request is out: the request's future is dropped.
    let script = Script::new([(SESSION.to_owned(), Reply::Hang)]);
    let result = client(&script)
        .read_held_session_until(&req(), tokio::time::sleep(Duration::from_secs(3)))
        .await;
    assert_eq!(result.expect_err("cancelled"), HeldSessionError::Cancelled);
    assert_eq!(script.dropped.load(Ordering::SeqCst), 1);

    // Dropping the read itself stops it too.
    let script = Script::new([(SESSION.to_owned(), Reply::Hang)]);
    let fleet = client(&script);
    let request = req();
    let read = fleet.read_held_session(&request);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), read)
            .await
            .is_err(),
        "still waiting"
    );
    assert_eq!(
        script.dropped.load(Ordering::SeqCst),
        1,
        "dropped with the read"
    );
}

#[tokio::test(start_paused = true)]
async fn wrong_destination_or_operation_is_a_mismatch() {
    let contract = contract();
    let mismatch = |field| HoldError::Mismatch { field };
    // The caller knows Instance 7; the hold names Instance 1.
    let script = Script::new([(SESSION.to_owned(), case(&contract, "pending"))]);
    let (error, status) = hold_error(read(&script, req().with_instance_id(Some(7))).await);
    assert_eq!((error, status), (mismatch(Mismatch::InstanceId), Some(202)));
    // The right Instance passes.
    let script = Script::new([
        (SESSION.to_owned(), case(&contract, "pending")),
        (op_path(OP), case(&contract, "succeeded")),
        (SESSION.to_owned(), case(&contract, "held")),
    ]);
    read(&script, req().with_instance_id(Some(1)))
        .await
        .expect("Instance 1");
    // operation-show answers another Operation.
    let script = Script::new([
        (SESSION.to_owned(), case(&contract, "pending")),
        (
            op_path(OP),
            answer(200, &operation(OP2, "running", Value::Null, Value::Null)),
        ),
    ]);
    assert_eq!(
        hold_error(read(&script, req()).await).0,
        mismatch(Mismatch::OperationId)
    );
    // A 202 that is not a hold.
    let mut wake = contract["pending"]["answer"].clone();
    wake["data"]["kind"] = json!("instance.wake");
    let script = Script::new([(SESSION.to_owned(), answer(202, &wake))]);
    assert_eq!(
        hold_error(read(&script, req()).await).0,
        mismatch(Mismatch::OperationKind)
    );
    // The result names another consumer.
    let mut other = contract["succeeded"]["answer"].clone();
    other["data"]["result"]["consumer"] = json!("tablet");
    let script = Script::new([
        (SESSION.to_owned(), case(&contract, "pending")),
        (op_path(OP), answer(200, &other)),
    ]);
    assert_eq!(
        hold_error(read(&script, req()).await).0,
        mismatch(Mismatch::Consumer)
    );
    // The final session is for another environment.
    let mut elsewhere = held_answer("t", "http://10.44.0.5:3800", Value::Null);
    elsewhere["data"]["environment_id"] = json!("env-other");
    let script = Script::new([(SESSION.to_owned(), answer(200, &elsewhere))]);
    let error = read(&script, req()).await.expect_err("elsewhere");
    assert_eq!(error.code(), "conn.session_mismatch");
    assert_eq!(error.status(), Some(200));
}

#[tokio::test(start_paused = true)]
async fn refusals_keep_their_status_and_code_and_are_not_retried() {
    let contract = contract();
    let one = |reply| async move {
        let script = Script::new([(SESSION.to_owned(), reply)]);
        let error = read(&script, req()).await.expect_err("refused");
        assert_eq!(script.seen().len(), 1, "not retried");
        ProfileError::from(error)
    };
    let gateway = |error: ProfileError| match error {
        ProfileError::Gateway { code, status, .. } => (code, status),
        other => panic!("expected a Gateway error: {other:?}"),
    };
    // Revoked access: 403.
    let denied = one(answer(
        403,
        &error_answer("node_access.required", "Node access is required."),
    ))
    .await;
    assert_eq!(denied.reason(), OrbitErrorReason::AccessRequired);
    assert_eq!(gateway(denied), ("node_access.required".to_owned(), 403));
    // Another 409 is not retried.
    for name in ["environment_unavailable", "admin_session_expired"] {
        let code = contract[name]["answer"]["error"]["code"]
            .as_str()
            .expect("code")
            .to_owned();
        assert_eq!(gateway(one(case(&contract, name)).await), (code, 409));
    }
    assert_eq!(
        gateway(one(case(&contract, "session_failed")).await),
        ("conn.session_failed".to_owned(), 502)
    );
    let missing = one(answer(404, &error_answer("not_found", "gone"))).await;
    assert_eq!(missing.reason(), OrbitErrorReason::NotFound);
    assert_eq!(
        gateway(one(answer(500, &error_answer("server.error", "boom"))).await),
        ("conn.session_unexpected_status".to_owned(), 500)
    );
    // A 403 on the Operation read.
    let script = Script::new([
        (SESSION.to_owned(), case(&contract, "pending")),
        (
            op_path(OP),
            answer(403, &error_answer("node_access.required", CANARY)),
        ),
    ]);
    let error = read(&script, req()).await.expect_err("revoked");
    assert_eq!(error.status(), Some(403));
    assert!(!shown(&error).contains(CANARY));
}

/// Access withdrawn while the read waits out a `409 conn.session_pending`: the next read gets
/// `403 node_access.required` and the read ends there. No later request goes out however long
/// fake time runs, unlike a transient answer, which the read retries.
#[tokio::test(start_paused = true)]
async fn withdrawal_during_pending_backoff_ends_the_read_for_good() {
    let contract = contract();
    let script = Script::new([
        (SESSION.to_owned(), case(&contract, "session_pending")),
        (
            SESSION.to_owned(),
            answer(403, &error_answer("node_access.required", CANARY)),
        ),
        // A grant the read must never reach.
        (SESSION.to_owned(), held("t")),
    ]);
    let error = read(&script, req()).await.expect_err("withdrawn");
    assert_eq!(error.code(), "node_access.required");
    assert_eq!(error.status(), Some(403));
    assert_eq!(
        ProfileError::from(error.clone()).reason(),
        OrbitErrorReason::AccessRequired
    );
    assert!(!shown(&error).contains(CANARY));
    tokio::time::sleep(Duration::from_secs(600)).await;
    let at: Vec<_> = script.seen().iter().map(|s| s.at).collect();
    assert_eq!(
        at,
        [0, 2100].map(Duration::from_millis),
        "one retry after the pending answer, none after the refusal"
    );
    assert_eq!(script.left(), 1, "the later grant was never read");
}

#[tokio::test(start_paused = true)]
async fn native_destination_and_expiry_checks_hold() {
    let one = |url: &str, expires: Value| {
        let script = Script::new([(
            SESSION.to_owned(),
            answer(200, &held_answer(CANARY, url, expires)),
        )]);
        async move { read(&script, req()).await }
    };
    for url in [
        "ftp://10.44.0.5:3800",
        "http://user:pw@10.44.0.5:3800",
        "http://10.44.0.5:3800/?x=1",
        "http://10.44.0.5:3800/#f",
        "not a url",
    ] {
        let error = one(url, Value::Null).await.expect_err(url);
        assert_eq!(
            error,
            HeldSessionError::Destination { status: 200 },
            "{url}"
        );
        assert!(!shown(&error).contains(CANARY));
        assert!(
            !shown(&error).contains("10.44.0.5"),
            "the descriptor stays out"
        );
    }
    assert_eq!(
        one("http://10.44.0.5:3800", json!("2001-01-01T00:00:00+00:00"))
            .await
            .expect_err("expired"),
        HeldSessionError::Expired { status: 200 }
    );
    assert_eq!(
        one("http://10.44.0.5:3800", json!("2999-13-01T00:00:00Z"))
            .await
            .expect_err("bad month"),
        HeldSessionError::InvalidExpiry { status: 200 }
    );
    let session = one(
        "https://inst.example:3800",
        json!("2999-01-01T00:00:00.5+02:00"),
    )
    .await
    .expect("still valid");
    assert_eq!(
        session.expires_at.as_deref(),
        Some("2999-01-01T00:00:00.5+02:00")
    );
}

#[tokio::test(start_paused = true)]
async fn the_allowlist_and_environment_rules_hold_before_any_request() {
    for id in ["", "a b", "a/b", "../x", "env\n"] {
        let script = Script::new([]);
        let error = read(&script, HeldSessionRequest::new(id))
            .await
            .expect_err(id);
        assert_eq!(
            error,
            HeldSessionError::Transport(GatewayError::PathNotAllowed),
            "{id:?}"
        );
        assert!(script.seen().is_empty(), "nothing sent for {id:?}");
        assert!(matches!(
            ProfileError::from(error),
            ProfileError::Unreachable(_)
        ));
    }
    let script = Script::new([(
        SESSION.to_owned(),
        Reply::Fail(GatewayError::Network("connection refused".to_owned())),
    )]);
    let error = read(&script, req()).await.expect_err("network");
    assert_eq!(
        ProfileError::from(error).reason(),
        OrbitErrorReason::Unreachable
    );
}

#[tokio::test(start_paused = true)]
async fn secrets_and_bodies_never_reach_errors() {
    let mut bad_type = held_answer(CANARY, "http://10.44.0.5:3800", Value::Null);
    bad_type["data"]["token_type"] = json!(CANARY);
    let mut spaced = held_answer(&format!("{CANARY} x"), "http://10.44.0.5:3800", Value::Null);
    spaced["data"]["environment_id"] = json!(ENV);
    let mut leaky_input = operation(OP, "failed", Value::Null, Value::Null);
    leaky_input["data"]["input"]["consumer"] = json!(CANARY);
    let replies = [
        answer(200, &bad_type),
        answer(200, &spaced),
        answer(403, &error_answer("node_access.required", CANARY)),
        answer(409, &error_answer(CANARY, "x")),
        answer(409, &error_answer("conn.environment_unavailable", CANARY)),
        answer(202, &leaky_input),
        Reply::Answer {
            status: 200,
            body: format!("{{\"data\":{{\"access_token\":\"{CANARY}\""),
            latency: Duration::ZERO,
        },
        Reply::Answer {
            status: 502,
            body: format!("<html>{CANARY}</html>"),
            latency: Duration::ZERO,
        },
    ];
    for reply in replies {
        let script = Script::new([(SESSION.to_owned(), reply)]);
        let error = read(&script, req()).await.expect_err("refused");
        assert!(error.status().is_some(), "the status is kept: {error:?}");
        assert!(!shown(&error).contains(CANARY), "leaked: {}", shown(&error));
    }
    let script = Script::new([(SESSION.to_owned(), held(CANARY))]);
    let session = read(&script, req()).await.expect("held");
    assert!(!format!("{session:?}").contains(CANARY));
    assert_eq!(session.access_token, CANARY, "still usable");
}

#[tokio::test(start_paused = true)]
async fn resolve_fills_the_instance_from_the_fleet_and_never_pairs() {
    let contract = contract();
    let rows = |data: Value| answer(200, &json!({ "data": data }));
    let script = Script::new([
        ("/nodes".to_owned(), rows(json!([]))),
        (
            "/instances".to_owned(),
            rows(json!([{
                "id": 7, "name": "default", "status": "active", "power": "awake",
                "conn": {"environment_id": ENV, "url": "http://10.44.0.5:3800"}
            }])),
        ),
        ("/projects".to_owned(), rows(json!([]))),
        // The hold names Instance 1, the fleet says 7: a mismatch, not a pairing.
        (SESSION.to_owned(), case(&contract, "pending")),
    ]);
    let error = client(&script)
        .resolve_environment_connect(ENV, Some("stale"), |_, _| async {
            BearerCheckOutcome::Rejected
        })
        .await
        .expect_err("mismatch");
    assert!(
        matches!(&error, ProfileError::Gateway { code, status: 202, .. } if code == "conn.session_mismatch"),
        "{error:?}"
    );
    // Without a saved bearer the held session is read directly, and reused as a bearer.
    let script = Script::new([(SESSION.to_owned(), held("fresh"))]);
    let plan = client(&script)
        .resolve_environment_connect(ENV, None, |_, _| async { BearerCheckOutcome::Valid })
        .await
        .expect("plan");
    assert!(matches!(
        plan,
        EnvironmentConnectPlan::ReuseBearer { bearer, .. } if bearer == "fresh"
    ));
}

#[test]
fn parses_rfc3339_times() {
    assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_rfc3339("1970-01-01T01:00:00+01:00"), Some(0));
    assert_eq!(parse_rfc3339("2000-03-01T00:00:00.123Z"), Some(951_868_800));
    assert_eq!(
        parse_rfc3339("2024-02-29T12:00:00-00:30"),
        Some(1_709_209_800)
    );
    for bad in [
        "2023-02-29T00:00:00Z",
        "2026-01-01 00:00:00Z",
        "2026-01-01T00:00:00",
        "2026-01-01T24:00:00Z",
        "2026-01-01T00:00:00.Z",
        "2026-01-01T00:00:00+0100",
        "",
    ] {
        assert_eq!(parse_rfc3339(bad), None, "{bad}");
    }
}
