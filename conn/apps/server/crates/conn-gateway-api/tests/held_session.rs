//! The shared held-session machine, driven by a scripted transport on a fake monotonic clock.
//! Answers come from `contracts/conn-session.json` or are synthetic; nothing touches a network.
//!
//! The machine decodes with the Rust definitions in `contracts/hub-shared-operations`, not with the
//! document, so a document without the session's 502 does not change what it does here:
//! `tests/contract.rs` catches that. `session_failed_502_ends_the_read_as_upstream_failed` is the
//! one test here that a broken 502 decoding fails.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use conn_gateway_api::held_session::{
    AccessToken, ErrorCode, HeldSession, HeldSessionFlow, HoldError, HoldTarget, Malformed,
    Mismatch, OperationId, PENDING_INTERVAL, Stage, Step,
};
use conn_gateway_api::{AuthKind, Method};
use orbit_hub_shared_operations::{conn_environment_session as session, operation_show as show};
use serde_json::{Value, json};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const ENV: &str = "env-default";
const OP: &str = "00000000-0000-4000-8000-000000000001";
const OP2: &str = "00000000-0000-4000-8000-000000000009";
const SESSION_PATH: &str = "/api/v1/conn/environments/env-default/session";
/// A synthetic secret. It must never reach `Debug`, `Display` or an error.
const CANARY: &str = "canary-SECRET-7f3a91";

fn contract() -> Value {
    let text =
        std::fs::read_to_string(format!("{ROOT}/../../../../../contracts/conn-session.json"))
            .expect("contracts/conn-session.json");
    serde_json::from_str(&text).expect("the contract is JSON")
}

/// One scripted answer: the status and body, or a transport timeout, after `latency`.
#[derive(Clone)]
enum Reply {
    Answer {
        status: u16,
        body: Vec<u8>,
        latency: Duration,
    },
    TimedOut,
}

fn answer(status: u16, body: &Value) -> Reply {
    Reply::Answer {
        status,
        body: serde_json::to_vec(body).expect("encodes"),
        latency: Duration::from_millis(100),
    }
}

fn raw(status: u16, body: &[u8]) -> Reply {
    Reply::Answer {
        status,
        body: body.to_vec(),
        latency: Duration::from_millis(100),
    }
}

fn case(contract: &Value, name: &str) -> Reply {
    let status = u16::try_from(contract[name]["status"].as_u64().expect("status")).expect("u16");
    answer(status, &contract[name]["answer"])
}

/// What the scripted transport saw.
#[derive(Debug, Default)]
struct Trace {
    /// `(path, timeout)` of each request, in order.
    sent: Vec<(String, Duration)>,
    waits: Vec<Duration>,
    /// Time from start to the end of the read.
    elapsed: Duration,
}

/// Drives the machine to its end. Each reply is matched against the request it answers; a
/// request with no reply left fails the test.
fn drive(
    target: HoldTarget,
    limit: Option<Duration>,
    replies: impl IntoIterator<Item = (&'static str, Reply)>,
) -> (Result<HeldSession, HoldError>, Trace) {
    let start = Instant::now();
    let mut now = start;
    let mut replies: VecDeque<_> = replies.into_iter().collect();
    let mut trace = Trace::default();
    let mut flow = HeldSessionFlow::new(target, now, limit);
    let mut step = flow.start(now);
    loop {
        step = match step {
            Step::Send(request) => {
                assert_eq!(request.auth, AuthKind::WireGuardPeer, "peer auth");
                assert_eq!(request.method, Method::Get, "reads only");
                assert!(
                    request.timeout <= flow.remaining(now) && !request.timeout.is_zero(),
                    "the request is bounded by the time left"
                );
                trace
                    .sent
                    .push((request.path_and_query.clone(), request.timeout));
                let (expected, reply) = replies
                    .pop_front()
                    .unwrap_or_else(|| panic!("no reply scripted for {}", request.path_and_query));
                assert_eq!(request.path_and_query, expected, "request order");
                match reply {
                    Reply::Answer {
                        status,
                        body,
                        latency,
                    } => {
                        if latency >= request.timeout {
                            now += request.timeout;
                            flow.on_timed_out(now)
                        } else {
                            now += latency;
                            flow.on_response(now, status, &body)
                        }
                    }
                    Reply::TimedOut => {
                        now += request.timeout;
                        flow.on_timed_out(now)
                    }
                }
            }
            Step::Wait(wait) => {
                assert!(
                    wait < flow.remaining(now),
                    "a wait leaves time for a request"
                );
                trace.waits.push(wait);
                now += wait;
                flow.on_waited(now)
            }
            Step::Done(result) => {
                trace.elapsed = now - start;
                assert!(replies.is_empty(), "every scripted reply was used");
                return (result, trace);
            }
        };
    }
}

fn target() -> HoldTarget {
    HoldTarget::new(ENV).expect("a usable environment id")
}

fn op_path(id: &str) -> &'static str {
    Box::leak(format!("/api/v1/operations/{id}").into_boxed_str())
}

fn held_answer(token: &str) -> Value {
    json!({"data": {
        "environment_id": ENV, "url": "http://10.44.0.5:3800", "token_type": "Bearer",
        "access_token": token, "expires_at": null
    }})
}

fn operation(id: &str, status: &str, result: Value, error_code: Value) -> Value {
    json!({"data": {
        "id": id, "node": "dev", "kind": "conn.session_hold",
        "input": {"held_id": 1, "instance_id": 1, "consumer": "phone"},
        "status": status, "result": result, "error": null, "error_code": error_code,
        "created_at": "2026-01-01T00:00:00+00:00", "finished_at": null,
        "poll_after_seconds": if status == "running" { json!(2) } else { Value::Null }
    }})
}

fn error_answer(code: &str, message: &str) -> Value {
    json!({"error": {"code": code, "message": message}})
}

#[test]
fn request_shapes_come_from_the_rust_definitions() {
    let (_, trace) = drive(target(), None, [(SESSION_PATH, case(&contract(), "held"))]);
    assert_eq!(
        session::OPERATION.path,
        "/api/v1/conn/environments/{environment}/session",
        "session route"
    );
    assert_eq!(
        show::OPERATION.path,
        "/api/v1/operations/{id}",
        "operation route"
    );
    assert_eq!(trace.sent.len(), 1, "one read");
    let now = Instant::now();
    let mut flow = HeldSessionFlow::new(target(), now, None);
    let Step::Send(request) = flow.start(now) else {
        panic!("starts with a read");
    };
    assert_eq!(
        request.operation_id, "conn-environment-session",
        "session operationId"
    );
    let pending = serde_json::to_vec(&contract()["pending"]["answer"]).expect("encodes");
    let Step::Wait(wait) = flow.on_response(now, 202, &pending) else {
        panic!("waits poll_after_seconds before following the Operation");
    };
    let Step::Send(request) = flow.on_waited(now + wait) else {
        panic!("follows the Operation");
    };
    assert_eq!(request.operation_id, "operation-show", "show operationId");
    assert_eq!(
        (request.method, request.auth),
        (Method::Get, AuthKind::WireGuardPeer),
        "a peer read"
    );
    assert_eq!(request.path_and_query, op_path(OP), "show path");
    let odd = HoldTarget::new("a/b").expect("usable");
    let (_, trace) = drive(
        odd,
        None,
        [(
            "/api/v1/conn/environments/a%2Fb/session",
            answer(404, &error_answer("not_found", "no")),
        )],
    );
    assert_eq!(trace.sent.len(), 1, "the id is percent-encoded");
    assert!(HoldTarget::new("").is_none(), "empty id refused");
    assert!(HoldTarget::new("a b").is_none(), "whitespace refused");
    assert!(HoldTarget::new("a\nb").is_none(), "control refused");
}

#[test]
fn held_200_returns_the_validated_session() {
    let (result, trace) = drive(target(), None, [(SESSION_PATH, case(&contract(), "held"))]);
    let session = result.expect("held");
    assert_eq!(session.environment_id, ENV, "environment");
    assert_eq!(session.url, "http://10.44.0.5:3800", "url");
    assert_eq!(session.access_token.expose(), "fixture-token", "bearer");
    assert_eq!(session.expires_at, None, "until revoked");
    assert_eq!(
        trace.sent[0].1,
        Duration::from_secs(60),
        "first request gets the whole budget"
    );
}

#[test]
fn pending_202_follows_the_operation_then_reads_again() {
    let contract = contract();
    let (result, trace) = drive(
        target().with_instance_id(1),
        None,
        [
            (SESSION_PATH, case(&contract, "pending")),
            (
                op_path(OP),
                answer(200, &operation(OP, "running", Value::Null, Value::Null)),
            ),
            (op_path(OP), case(&contract, "succeeded")),
            (SESSION_PATH, case(&contract, "held")),
        ],
    );
    assert_eq!(
        result.expect("held").access_token.expose(),
        "fixture-token",
        "the session read after success"
    );
    assert_eq!(
        trace.waits,
        vec![Duration::from_secs(2), Duration::from_secs(2)],
        "poll_after_seconds followed"
    );
    let timeouts: Vec<_> = trace.sent.iter().map(|(_, t)| *t).collect();
    assert!(
        timeouts.windows(2).all(|pair| pair[1] < pair[0]),
        "each request gets only the time left: {timeouts:?}"
    );
}

#[test]
fn session_pending_409_retries_within_one_deadline() {
    let contract = contract();
    let mut replies = vec![];
    for _ in 0..5 {
        replies.push((SESSION_PATH, case(&contract, "session_pending")));
    }
    replies.push((SESSION_PATH, case(&contract, "held")));
    let (result, trace) = drive(target(), None, replies);
    assert!(result.is_ok(), "held after retries");
    assert_eq!(trace.waits, vec![PENDING_INTERVAL; 5], "2 s between reads");
}

#[test]
fn session_pending_forever_times_out_at_the_overall_deadline() {
    let contract = contract();
    // 100 ms request + 2 s wait per round: round 29 ends at 60.0 s minus one wait.
    let replies: Vec<_> = (0..29)
        .map(|_| (SESSION_PATH, case(&contract, "session_pending")))
        .collect();
    let (result, trace) = drive(target(), None, replies);
    assert_eq!(
        result.expect_err("times out"),
        HoldError::TimedOut { operation_id: None },
        "timeout"
    );
    assert!(
        trace.elapsed <= Duration::from_secs(60),
        "never past 60 s: {:?}",
        trace.elapsed
    );
    assert_eq!(
        trace.waits.len(),
        28,
        "no wait that would end past the deadline"
    );
}

#[test]
fn caller_limit_shortens_the_deadline_and_bounds_every_request() {
    let contract = contract();
    let (result, trace) = drive(
        target(),
        Some(Duration::from_secs(5)),
        [
            (SESSION_PATH, case(&contract, "session_pending")),
            (SESSION_PATH, case(&contract, "session_pending")),
            (SESSION_PATH, case(&contract, "session_pending")),
        ],
    );
    assert_eq!(
        result.expect_err("times out"),
        HoldError::TimedOut { operation_id: None },
        "5 s"
    );
    assert_eq!(trace.waits.len(), 2, "the third wait would pass the limit");
    assert_eq!(
        trace.sent[0].1,
        Duration::from_secs(5),
        "first request bounded by the caller limit"
    );
    assert!(
        trace.elapsed < Duration::from_secs(5),
        "ends before the limit: {:?}",
        trace.elapsed
    );
    let flow = HeldSessionFlow::new(target(), Instant::now(), Some(Duration::from_secs(600)));
    assert!(
        flow.remaining(Instant::now()) <= Duration::from_secs(60),
        "a longer limit is capped at 60 s"
    );
}

#[test]
fn a_slow_request_times_out_against_the_deadline_with_the_operation_id() {
    let contract = contract();
    let slow = Reply::Answer {
        status: 200,
        body: serde_json::to_vec(&contract["succeeded"]["answer"]).expect("encodes"),
        latency: Duration::from_secs(120),
    };
    let (result, trace) = drive(
        target(),
        None,
        [
            (SESSION_PATH, case(&contract, "pending")),
            (op_path(OP), slow),
        ],
    );
    assert_eq!(
        result.expect_err("times out"),
        HoldError::TimedOut {
            operation_id: Some(OperationId::parse(OP).expect("uuid"))
        },
        "names the followed Operation"
    );
    assert!(trace.elapsed <= Duration::from_secs(60), "deadline holds");
    let (result, _) = drive(target(), None, [(SESSION_PATH, Reply::TimedOut)]);
    assert_eq!(
        result.expect_err("timeout"),
        HoldError::TimedOut { operation_id: None },
        "session timeout"
    );
}

#[test]
fn repeated_operations_are_paced_and_bounded_only_by_the_deadline() {
    // Three different hold Operations in a row each succeed, then the session is held: no fixed
    // cap of two Operations.
    let ids = [OP, OP2, "00000000-0000-4000-8000-00000000000a"];
    let mut replies = vec![];
    for id in ids {
        replies.push((
            SESSION_PATH,
            answer(202, &operation(id, "running", Value::Null, Value::Null)),
        ));
        replies.push((
            op_path(id),
            answer(
                200,
                &operation(
                    id,
                    "succeeded",
                    json!({"instance_id": 1, "consumer": "phone"}),
                    Value::Null,
                ),
            ),
        ));
    }
    replies.push((SESSION_PATH, answer(200, &held_answer("t3"))));
    let (result, trace) = drive(target(), None, replies);
    assert!(result.is_ok(), "held after three Operations");
    // poll 2 s each, plus a 2 s pause before re-reading after the second and third success.
    assert_eq!(trace.waits.len(), 5, "paced: {:?}", trace.waits);
}

#[test]
fn a_202_repeating_the_succeeded_operation_is_malformed() {
    let contract = contract();
    let (result, _) = drive(
        target(),
        None,
        [
            (SESSION_PATH, case(&contract, "pending")),
            (op_path(OP), case(&contract, "succeeded")),
            (SESSION_PATH, case(&contract, "pending")),
        ],
    );
    assert_eq!(
        result.expect_err("repeat"),
        HoldError::Malformed {
            stage: Stage::Operation,
            status: 202,
            reason: Malformed::OperationRepeated
        },
        "same Operation again"
    );
}

#[test]
fn failed_and_cancelled_operations_end_the_read() {
    let contract = contract();
    let failed_id = "00000000-0000-4000-8000-000000000003";
    let mut pending = contract["pending"]["answer"].clone();
    pending["data"]["id"] = json!(failed_id);
    pending["data"]["input"]["consumer"] = json!("tablet");
    pending["data"]["input"]["held_id"] = json!(2);
    let (result, _) = drive(
        target(),
        None,
        [
            (SESSION_PATH, answer(202, &pending)),
            (op_path(failed_id), case(&contract, "failed")),
        ],
    );
    assert_eq!(
        result.expect_err("failed"),
        HoldError::OperationFailed {
            operation_id: OperationId::parse(failed_id).expect("uuid"),
            code: ErrorCode::parse("conn.environment_asleep"),
        },
        "error_code, not the error text"
    );
    // operation.failed with an `error` text that quotes a secret: only the code survives.
    let mut leaky = operation(OP, "failed", Value::Null, json!("operation.failed"));
    leaky["data"]["error"] = json!(format!("agent said {CANARY}"));
    let (result, _) = drive(
        target(),
        None,
        [
            (SESSION_PATH, case(&contract, "pending")),
            (op_path(OP), answer(200, &leaky)),
        ],
    );
    let error = result.expect_err("failed");
    assert_eq!(
        error,
        HoldError::OperationFailed {
            operation_id: OperationId::parse(OP).expect("uuid"),
            code: ErrorCode::parse("operation.failed"),
        },
        "generic failure code"
    );
    assert!(
        !format!("{error} {error:?}").contains(CANARY),
        "error text never read"
    );
    let (result, _) = drive(
        target(),
        None,
        [(
            SESSION_PATH,
            answer(
                202,
                &operation(OP, "failed", Value::Null, json!("Bad Code!")),
            ),
        )],
    );
    assert!(
        matches!(result, Err(HoldError::OperationFailed { code: None, .. })),
        "an ill-formed code becomes None"
    );
    let (result, _) = drive(
        target(),
        None,
        [(
            SESSION_PATH,
            answer(202, &operation(OP, "cancelled", Value::Null, Value::Null)),
        )],
    );
    assert_eq!(
        result.expect_err("cancelled"),
        HoldError::OperationCancelled {
            operation_id: OperationId::parse(OP).expect("uuid")
        },
        "cancelled"
    );
}

#[test]
fn refusals_are_terminal_and_kept_apart() {
    let contract = contract();
    let one = |reply| {
        drive(target(), None, [(SESSION_PATH, reply)])
            .0
            .expect_err("refused")
    };
    let code = |c: &str| ErrorCode::parse(c).expect("code");
    assert_eq!(
        one(answer(
            403,
            &error_answer("node_access.required", "Node access is required.")
        )),
        HoldError::Denied {
            stage: Stage::Session,
            code: code("node_access.required")
        },
        "denied"
    );
    assert_eq!(
        one(answer(404, &error_answer("not_found", "gone"))),
        HoldError::NotFound {
            stage: Stage::Session,
            code: code("not_found")
        },
        "not found"
    );
    assert_eq!(
        one(case(&contract, "environment_unavailable")),
        HoldError::Conflict {
            code: code("conn.environment_unavailable")
        },
        "other conflict not retried"
    );
    assert_eq!(
        one(case(&contract, "admin_session_expired")),
        HoldError::Conflict {
            code: code("conn.admin_session_expired")
        },
        "admin session conflict not retried"
    );
    assert_eq!(
        one(answer(500, &error_answer("server.error", "boom"))),
        HoldError::UnexpectedStatus {
            stage: Stage::Session,
            status: 500
        },
        "undocumented status"
    );
    let (result, _) = drive(
        target(),
        None,
        [
            (SESSION_PATH, case(&contract, "pending")),
            (
                op_path(OP),
                answer(403, &error_answer("node_access.required", "no")),
            ),
        ],
    );
    assert_eq!(
        result.expect_err("denied"),
        HoldError::Denied {
            stage: Stage::Operation,
            code: code("node_access.required")
        },
        "operation denied"
    );
}

/// The session's `502 conn.session_failed`, decoded with the Rust definition, ends the read as
/// [`HoldError::UpstreamFailed`] after one request. `contracts/check-gateway-api.sh` can break the
/// 502 decoding and expect this test to fail with `CONTRACT conn-environment-session 502`.
#[test]
fn session_failed_502_ends_the_read_as_upstream_failed() {
    let contract = contract();
    let (result, trace) = drive(
        target(),
        None,
        [(SESSION_PATH, case(&contract, "session_failed"))],
    );
    match result {
        Err(HoldError::UpstreamFailed { code }) => {
            assert_eq!(code.as_str(), "conn.session_failed", "the listed code");
        }
        other => panic!(
            "CONTRACT conn-environment-session 502: conn.session_failed must end the read as UpstreamFailed, got {}",
            other.map_or_else(
                |error| format!("{error:?}"),
                |_| "a held session".to_owned()
            )
        ),
    }
    assert_eq!(trace.sent.len(), 1, "not retried");
    assert!(trace.waits.is_empty(), "no wait");
}

/// A documented status with a code its definition does not list ends the read by its status,
/// with the checked code, after one request: never retried, never a session. The Gateway's
/// middleware answers `403 peer.identity_unknown` on any route, and 1B kept unknown codes apart
/// the same way.
#[test]
fn unlisted_codes_end_the_read_by_their_status() {
    let contract = contract();
    let code = |c: &str| ErrorCode::parse(c).expect("code");
    let session_cases = [
        (
            403,
            "peer.identity_unknown",
            HoldError::Denied {
                stage: Stage::Session,
                code: code("peer.identity_unknown"),
            },
        ),
        (
            404,
            "resource.not_found",
            HoldError::NotFound {
                stage: Stage::Session,
                code: code("resource.not_found"),
            },
        ),
        (
            409,
            "weird.leaked-code",
            HoldError::Conflict {
                code: code("weird.leaked-code"),
            },
        ),
        // The pending code at another status is not the definition's pending refusal.
        (
            403,
            "conn.session_pending",
            HoldError::Denied {
                stage: Stage::Session,
                code: code("conn.session_pending"),
            },
        ),
    ];
    for (status, unlisted, expected) in session_cases {
        let (result, trace) = drive(
            target(),
            None,
            [(SESSION_PATH, answer(status, &error_answer(unlisted, "x")))],
        );
        assert_eq!(result.expect_err("ended"), expected, "{status} {unlisted}");
        assert_eq!(trace.sent.len(), 1, "{status} {unlisted}: not retried");
        assert!(trace.waits.is_empty(), "{status} {unlisted}: no wait");
    }
    let show_cases = [
        (
            403,
            "peer.identity_unknown",
            HoldError::Denied {
                stage: Stage::Operation,
                code: code("peer.identity_unknown"),
            },
        ),
        (
            404,
            "resource.not_found",
            HoldError::NotFound {
                stage: Stage::Operation,
                code: code("resource.not_found"),
            },
        ),
        (
            404,
            "conn.session_pending",
            HoldError::NotFound {
                stage: Stage::Operation,
                code: code("conn.session_pending"),
            },
        ),
    ];
    for (status, unlisted, expected) in show_cases {
        let (result, trace) = drive(
            target(),
            None,
            [
                (SESSION_PATH, case(&contract, "pending")),
                (op_path(OP), answer(status, &error_answer(unlisted, "x"))),
            ],
        );
        assert_eq!(
            result.expect_err("ended"),
            expected,
            "show {status} {unlisted}"
        );
        assert_eq!(trace.sent.len(), 2, "show {status} {unlisted}: not retried");
    }
    // An undocumented status ends the read whatever its code says.
    for status in [400, 401, 409, 429, 502, 503] {
        let (result, trace) = drive(
            target(),
            None,
            [
                (SESSION_PATH, case(&contract, "pending")),
                (
                    op_path(OP),
                    answer(status, &error_answer("conn.session_pending", "x")),
                ),
            ],
        );
        assert_eq!(
            result.expect_err("ended"),
            HoldError::UnexpectedStatus {
                stage: Stage::Operation,
                status
            },
            "show {status}"
        );
        assert_eq!(trace.sent.len(), 2, "show {status}: not retried");
    }
    for status in [201, 204, 400, 401, 410, 429, 500, 503] {
        let (result, trace) = drive(
            target(),
            None,
            [(
                SESSION_PATH,
                answer(status, &error_answer("conn.session_pending", "x")),
            )],
        );
        assert_eq!(
            result.expect_err("ended"),
            HoldError::UnexpectedStatus {
                stage: Stage::Session,
                status
            },
            "session {status}"
        );
        assert_eq!(trace.sent.len(), 1, "session {status}: not retried");
    }
}

/// An Operation status the definition does not know, or a phase state a hold does not report,
/// ends the read as malformed, without a retry, a wait or a session. `operation:show` publishes any
/// phase state a node reports; the hold read stays closed to the ones it knows.
#[test]
fn unknown_operation_states_end_the_read() {
    let contract = contract();
    let mut paused = contract["pending"]["answer"].clone();
    paused["data"]["status"] = json!("paused");
    let (result, trace) = drive(target(), None, [(SESSION_PATH, answer(202, &paused))]);
    assert!(
        matches!(
            result,
            Err(HoldError::Malformed {
                stage: Stage::Session,
                status: 202,
                reason: Malformed::Json { .. }
            })
        ),
        "unknown status: {result:?}"
    );
    assert!(trace.waits.is_empty(), "no wait");
    let mut odd_phase = contract["succeeded"]["answer"].clone();
    odd_phase["data"]["progress"] = json!([{"phase": "hold", "state": "paused", "seconds": null}]);
    let (result, trace) = drive(
        target(),
        None,
        [
            (SESSION_PATH, case(&contract, "pending")),
            (op_path(OP), answer(200, &odd_phase)),
        ],
    );
    assert!(
        matches!(
            result,
            Err(HoldError::Malformed {
                stage: Stage::Operation,
                status: 200,
                reason: Malformed::OperationField
            })
        ),
        "unknown phase state: {result:?}"
    );
    assert_eq!(trace.sent.len(), 2, "the session is not read again");
}

/// `operation:show` publishes any JSON `input` and `result` (a `node.action` teardown report is an
/// array), and the shared definition decodes them. A hold whose input or result is not an object
/// still ends the read as malformed, at the `202` and at every poll, without a retry or a session.
#[test]
fn a_hold_with_a_non_object_input_or_result_ends_the_read() {
    let contract = contract();
    // The array the Gateway answers for a `node.action` teardown (`orbit-gateway-core`
    // `operation_show_answers_the_shared_node_action_fixtures`).
    let node_actions: Value = serde_json::from_str(
        &std::fs::read_to_string(format!(
            "{ROOT}/../../../../../contracts/hub-shared-operations/tests/operation-show-node-action.json"
        ))
        .expect("operation-show-node-action.json"),
    )
    .expect("JSON");
    let teardown = node_actions["teardown"]["answer"]["data"]["result"].clone();
    assert!(teardown.is_array(), "the fixture's teardown report");
    let mut array_result = contract["succeeded"]["answer"].clone();
    array_result["data"]["result"] = teardown.clone();
    assert!(
        matches!(
            show::decode(200, &serde_json::to_vec(&array_result).expect("encodes")),
            Ok(orbit_hub_shared_operations::Reply::Answer(ref op)) if op.result == teardown
        ),
        "the definition reads an array result"
    );
    let at = |stage, status| {
        Err::<(), _>(HoldError::Malformed {
            stage,
            status,
            reason: Malformed::OperationField,
        })
    };
    let end = |replies: Vec<(&'static str, Reply)>| {
        let (result, trace) = drive(target(), None, replies);
        (result.map(|_| ()), trace)
    };

    let (result, trace) = end(vec![
        (SESSION_PATH, case(&contract, "pending")),
        (op_path(OP), answer(200, &array_result)),
    ]);
    assert_eq!(result, at(Stage::Operation, 200), "array result on show");
    assert_eq!(trace.sent.len(), 2, "the session is not read again");

    for input in [json!("Bearer [REDACTED]"), json!([1]), Value::Null] {
        let mut pending = contract["pending"]["answer"].clone();
        pending["data"]["input"] = input.clone();
        let (result, trace) = end(vec![(SESSION_PATH, answer(202, &pending))]);
        assert_eq!(result, at(Stage::Operation, 202), "{input} input on 202");
        assert_eq!(trace.sent.len(), 1, "{input}: not followed");

        let mut shown = contract["succeeded"]["answer"].clone();
        shown["data"]["input"] = input.clone();
        let (result, _) = end(vec![
            (SESSION_PATH, case(&contract, "pending")),
            (op_path(OP), answer(200, &shown)),
        ]);
        assert_eq!(result, at(Stage::Operation, 200), "{input} input on show");
    }

    let mut array_202 = contract["pending"]["answer"].clone();
    array_202["data"]["result"] = teardown;
    let (result, _) = end(vec![(SESSION_PATH, answer(202, &array_202))]);
    assert_eq!(result, at(Stage::Operation, 202), "array result on 202");

    // A required field stays required: absent, it is not read as null.
    for field in ["input", "result"] {
        let mut missing = contract["succeeded"]["answer"].clone();
        missing["data"].as_object_mut().expect("data").remove(field);
        let (result, _) = end(vec![
            (SESSION_PATH, case(&contract, "pending")),
            (op_path(OP), answer(200, &missing)),
        ]);
        assert!(
            matches!(
                result,
                Err(HoldError::Malformed {
                    stage: Stage::Operation,
                    status: 200,
                    reason: Malformed::Json { .. }
                })
            ),
            "missing {field}: {result:?}"
        );
    }
}

#[test]
fn identity_checks_hold_for_operation_and_environment() {
    let contract = contract();
    let mismatch = |field| Err::<(), _>(HoldError::Mismatch { field });
    let end = |replies: Vec<(&'static str, Reply)>, limit_target: HoldTarget| {
        drive(limit_target, None, replies).0.map(|_| ())
    };
    // operation-show answered another UUID.
    assert_eq!(
        end(
            vec![
                (SESSION_PATH, case(&contract, "pending")),
                (
                    op_path(OP),
                    answer(200, &operation(OP2, "running", Value::Null, Value::Null))
                ),
            ],
            target()
        ),
        mismatch(Mismatch::OperationId),
        "operation id"
    );
    // The 202 is not a hold.
    let mut wake = contract["pending"]["answer"].clone();
    wake["data"]["kind"] = json!("instance.wake");
    assert_eq!(
        end(vec![(SESSION_PATH, answer(202, &wake))], target()),
        mismatch(Mismatch::OperationKind),
        "kind on 202"
    );
    let mut wake_show = contract["succeeded"]["answer"].clone();
    wake_show["data"]["kind"] = json!("instance.wake");
    assert_eq!(
        end(
            vec![
                (SESSION_PATH, case(&contract, "pending")),
                (op_path(OP), answer(200, &wake_show))
            ],
            target()
        ),
        mismatch(Mismatch::OperationKind),
        "kind on show"
    );
    // The caller expects Instance 7; the hold names Instance 1.
    assert_eq!(
        end(
            vec![(SESSION_PATH, case(&contract, "pending"))],
            target().with_instance_id(7)
        ),
        mismatch(Mismatch::InstanceId),
        "instance vs target"
    );
    // The result names another Instance or consumer than the input.
    let mut other = contract["succeeded"]["answer"].clone();
    other["data"]["result"]["instance_id"] = json!(2);
    assert_eq!(
        end(
            vec![
                (SESSION_PATH, case(&contract, "pending")),
                (op_path(OP), answer(200, &other))
            ],
            target()
        ),
        mismatch(Mismatch::InstanceId),
        "result instance"
    );
    let mut other = contract["succeeded"]["answer"].clone();
    other["data"]["result"]["consumer"] = json!("tablet");
    assert_eq!(
        end(
            vec![
                (SESSION_PATH, case(&contract, "pending")),
                (op_path(OP), answer(200, &other))
            ],
            target()
        ),
        mismatch(Mismatch::Consumer),
        "result consumer"
    );
    // The final held session is for another environment.
    let mut elsewhere = held_answer("t");
    elsewhere["data"]["environment_id"] = json!("env-other");
    assert_eq!(
        end(
            vec![
                (SESSION_PATH, case(&contract, "pending")),
                (op_path(OP), case(&contract, "succeeded")),
                (SESSION_PATH, answer(200, &elsewhere)),
            ],
            target()
        ),
        mismatch(Mismatch::EnvironmentId),
        "final environment"
    );
    // A non-UUID id (an old integer id is not this schema) fails decoding or the UUID check.
    let mut integer = contract["pending"]["answer"].clone();
    integer["data"]["id"] = json!(1);
    assert!(
        matches!(
            end(vec![(SESSION_PATH, answer(202, &integer))], target()),
            Err(HoldError::Malformed {
                reason: Malformed::Json { .. },
                ..
            })
        ),
        "integer id"
    );
    let mut short = contract["pending"]["answer"].clone();
    short["data"]["id"] = json!("abc");
    assert_eq!(
        end(vec![(SESSION_PATH, answer(202, &short))], target()),
        Err(HoldError::Malformed {
            stage: Stage::Operation,
            status: 202,
            reason: Malformed::OperationId
        }),
        "non-UUID id"
    );
}

#[test]
fn malformed_answers_are_refused_without_their_content() {
    let one = |reply| {
        drive(target(), None, [(SESSION_PATH, reply)])
            .0
            .expect_err("malformed")
    };
    // Not JSON.
    assert!(
        matches!(
            one(raw(200, b"<html>")),
            HoldError::Malformed {
                stage: Stage::Session,
                status: 200,
                reason: Malformed::Json { .. }
            }
        ),
        "not JSON"
    );
    // Old mock: omitted token_type is not the schema.
    let mut no_type = held_answer("t");
    no_type["data"]
        .as_object_mut()
        .expect("data")
        .remove("token_type");
    assert!(
        matches!(one(answer(200, &no_type)), HoldError::Malformed { .. }),
        "token_type required"
    );
    // Empty bearer, empty url, odd expiry.
    assert!(
        matches!(
            one(answer(200, &held_answer(""))),
            HoldError::Malformed {
                reason: Malformed::AccessToken,
                ..
            }
        ),
        "empty bearer"
    );
    let mut no_url = held_answer("t");
    no_url["data"]["url"] = json!(" ");
    assert!(
        matches!(
            one(answer(200, &no_url)),
            HoldError::Malformed {
                reason: Malformed::Url,
                ..
            }
        ),
        "empty url"
    );
    let mut odd = held_answer("t");
    odd["data"]["expires_at"] = json!("tomorrow");
    assert!(
        matches!(
            one(answer(200, &odd)),
            HoldError::Malformed {
                reason: Malformed::ExpiresAt,
                ..
            }
        ),
        "odd expiry"
    );
    // An error body that is not ErrorResponse, and one with an ill-formed code.
    assert!(
        matches!(
            one(raw(409, b"{}")),
            HoldError::Malformed {
                status: 409,
                reason: Malformed::Json { .. },
                ..
            }
        ),
        "error body shape"
    );
    assert!(
        matches!(
            one(answer(409, &error_answer("Not A Code", "x"))),
            HoldError::Malformed {
                reason: Malformed::ErrorCode,
                ..
            }
        ),
        "error code shape"
    );
}

#[test]
fn secrets_never_reach_debug_display_or_errors() {
    // A held session's bearer is redacted in Debug.
    let (result, _) = drive(
        target(),
        None,
        [(SESSION_PATH, answer(200, &held_answer(CANARY)))],
    );
    let session = result.expect("held");
    assert!(
        !format!("{session:?}").contains(CANARY),
        "HeldSession Debug redacts the bearer"
    );
    assert_eq!(
        session.access_token.expose(),
        CANARY,
        "the bearer is still usable"
    );
    assert_eq!(
        format!("{:?}", session.access_token),
        "AccessToken([redacted])",
        "token Debug"
    );
    // Malformed answers that carry the canary where serde would quote it.
    let mut bad_type = held_answer(CANARY);
    bad_type["data"]["token_type"] = json!(CANARY);
    let mut bad_token = held_answer("x");
    bad_token["data"]["access_token"] = json!([CANARY]);
    let mut bad_env = held_answer(CANARY);
    bad_env["data"]["environment_id"] = json!(42);
    let mut spaced = held_answer(&format!("{CANARY} x"));
    spaced["data"]["environment_id"] = json!(ENV);
    let mut mismatched = held_answer(CANARY);
    mismatched["data"]["environment_id"] = json!("env-other");
    let leaky_error = error_answer("node_access.required", CANARY);
    let leaky_code = error_answer(CANARY, "x");
    let replies = [
        answer(200, &bad_type),
        answer(200, &bad_token),
        answer(200, &bad_env),
        answer(200, &spaced),
        answer(200, &mismatched),
        answer(403, &leaky_error),
        answer(409, &leaky_code),
        raw(
            200,
            format!("{{\"data\":{{\"access_token\":\"{CANARY}\"").as_bytes(),
        ),
        raw(409, format!("\"{CANARY}\"").as_bytes()),
    ];
    for reply in replies {
        let (result, _) = drive(target(), None, [(SESSION_PATH, reply)]);
        let error = result.expect_err("refused");
        let shown = format!(
            "{error} | {error:?} | {:?}",
            std::error::Error::source(&error)
        );
        assert!(!shown.contains(CANARY), "the canary leaked: {shown}");
    }
    // A failed Operation whose redaction missed a secret in its input.
    let mut leaky_input = operation(OP, "failed", Value::Null, Value::Null);
    leaky_input["data"]["input"]["consumer"] = json!(CANARY);
    let (result, _) = drive(target(), None, [(SESSION_PATH, answer(202, &leaky_input))]);
    let error = result.expect_err("failed");
    assert!(
        !format!("{error} {error:?}").contains(CANARY),
        "Operation input never reaches an error"
    );
    // AccessToken is not Display or Serialize: only `expose` reads it. (Checked at compile time by
    // the absence of those impls; this keeps the type in the test's view.)
    let _: fn(&AccessToken) -> &str = AccessToken::expose;
}

#[test]
fn the_machine_refuses_calls_out_of_order() {
    let now = Instant::now();
    let mut flow = HeldSessionFlow::new(target(), now, None);
    assert!(
        matches!(flow.on_waited(now), Step::Done(Err(HoldError::OutOfOrder))),
        "wait before start"
    );
    let mut flow = HeldSessionFlow::new(target(), now, None);
    assert!(
        matches!(flow.start(now), Step::Send(_)),
        "starts with a read"
    );
    assert!(
        matches!(flow.start(now), Step::Done(Err(HoldError::OutOfOrder))),
        "no second start"
    );
    let mut flow = HeldSessionFlow::new(target(), now, Some(Duration::ZERO));
    assert!(
        matches!(
            flow.start(now),
            Step::Done(Err(HoldError::TimedOut { operation_id: None }))
        ),
        "a zero limit sends nothing"
    );
}
