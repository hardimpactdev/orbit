//! `conn:environment:session` and the held session's revoke, against a Hub whose agent is the fake one
//! ([`crate::bus::fake::Agent`]): it carries out each order once and answers it.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::access::{RevokeFailure, RevokeFailureCode, RevokeTargetKind};
use crate::api::tests::HubRequests;
use axum::http::{Method, StatusCode, header};
use chrono::Utc;
use laravel::crypt::{Cipher, Encrypter};
use orbit_proto::action;
use serde_json::{Value, json};

use crate::api::tests::{
    SERVING_IP, SERVING_NODE, TestState, assert_operations_hold_none_of, call, finished, state,
};
use crate::bus::fake::{Agent, Answer, Run};
use crate::db::{self, conn as cdb, instances as idb};
use crate::operations::conn as ops;

const SABRE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 10));
const SHARK: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 11));
const SESSION: &str = "/api/v1/conn/environments/env-1/session";
const PHONE: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 12));
const DESKTOP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 13));

/// The node's answers: a session issue seals `tok-<subject>` to the order's key; a revoke revokes every subject.
fn answer(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    match kind {
        action::CONN_SESSION_ISSUE => {
            let token = format!("tok-{}", params["subject"].as_str().unwrap());
            let sealed = orbit_proto::seal::seal(
                params["seal_to"].as_str().unwrap(),
                json!({"token": token}).to_string().as_bytes(),
            )
            .unwrap();
            Ok(json!({"session_id": "34b47148-e42d-4eb9-ba80-136a207be51f", "sealed": sealed}))
        }
        action::CONN_SESSION_REVOKE => Ok(json!({"revoked": params["subjects"], "absent": []})),
        action::INSTANCE_TRANSFER_EXPORT => {
            Ok(json!({"transfer": "t", "sha256": "a".repeat(64), "bytes": 1024}))
        }
        action::INSTANCE_TRANSFER_IMPORT => {
            Ok(json!({"container": "instance-1", "address": "10.253.1.20"}))
        }
        _ => Ok(json!({})),
    }
}

/// The node issues no session.
fn refusing(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    match kind {
        action::CONN_SESSION_ISSUE => Err(orbit_proto::ActionError::coded(
            "conn.environment_asleep",
            "instance 1 is frozen",
        )),
        _ => answer(kind, params),
    }
}

fn one_conn_server_is_unavailable(
    kind: &str,
    params: &Value,
) -> Result<Value, orbit_proto::ActionError> {
    if kind == action::CONN_SESSION_REVOKE && params["subjects"][0] == "orbit-held-unavailable" {
        return Err(orbit_proto::ActionError::coded(
            "conn.environment_asleep",
            "the instance is frozen",
        ));
    }
    answer(kind, params)
}

fn first_revoke_fails(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    static FAILED: AtomicBool = AtomicBool::new(false);
    if kind == action::CONN_SESSION_REVOKE && !FAILED.swap(true, Ordering::Relaxed) {
        return Err(orbit_proto::ActionError::coded(
            "conn.revocation_failed",
            "server temporarily unavailable",
        ));
    }
    answer(kind, params)
}

/// What a failed revoke's node could quote from the server it asked.
const UPSTREAM_BODY: &str = "synthetic-upstream-body";

/// A revoke fails with the code its first subject names (`orbit-held-<code>`), if it names one.
fn revoke_fails_by_subject(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    if kind == action::CONN_SESSION_REVOKE
        && let Some(code) = params["subjects"][0]
            .as_str()
            .and_then(|subject| subject.strip_prefix("orbit-held-"))
        && code.contains('.')
    {
        return Err(orbit_proto::ActionError::coded(
            code.to_owned(),
            format_args!("Bearer tok-synthetic {UPSTREAM_BODY}"),
        ));
    }
    answer(kind, params)
}

/// One expected entry of a 502 `node_access.revoke_failed` response's `details.failures`.
fn failure(
    kind: RevokeTargetKind,
    serving: &str,
    instance_id: Option<i64>,
    code: RevokeFailureCode,
) -> Value {
    serde_json::to_value(RevokeFailure::new(kind, serving, instance_id, code)).unwrap()
}

/// Asserts a 502 `node_access.revoke_failed` names exactly `expected` targets, in any order, and none of `secrets`
/// (tokens, admin sessions, upstream bodies) or a URL.
fn assert_revoke_failures(body: &Value, mut expected: Vec<Value>, secrets: &[&str]) {
    assert_eq!(body["error"]["code"], "node_access.revoke_failed", "{body}");
    let mut failures = body["error"]["details"]["failures"]
        .as_array()
        .unwrap_or_else(|| panic!("no failures: {body}"))
        .clone();
    let key = |v: &Value| v.to_string();
    failures.sort_by_key(key);
    expected.sort_by_key(key);
    assert_eq!(failures, expected, "{body}");
    let text = body.to_string();
    for secret in secrets
        .iter()
        .chain(&["http://", "https://", "Bearer", "tok-"])
    {
        assert!(!text.contains(secret), "{secret:?} leaked: {body}");
    }
}

/// Runs `test` on a Hub with a file database and the fake agent answering with `answer`.
fn with_agent(answer: Answer, test: impl AsyncFnOnce(TestState, Arc<Agent>)) {
    let dir = tempfile::tempdir().unwrap();
    let agent = Agent::new(answer);
    let app = crate::app::testing_on(
        &dir.path().join("hub.db"),
        &Encrypter::generate_key(Cipher::Aes256Cbc),
        Arc::clone(&agent),
    );
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        test(s, agent).await;
    }));
}

/// Nodes `sabre` (app-dev, online, with the agent's seal key) and `shark`, and an active Instance on sabre whose Conn
/// Server reported environment `env-1`. Answers the Instance's id.
async fn fleet(agent: &Agent) -> i64 {
    let now = Utc::now();
    for (node, host, wireguard) in [
        ("sabre", "192.168.6.10", "10.44.0.10"),
        ("shark", "192.168.6.11", "10.44.0.11"),
    ] {
        db::insert_node(node, host, &[], now).await.unwrap();
        db::access::set_address(node, Some(wireguard))
            .await
            .unwrap();
        db::set_role(node, "app-dev", "active", now).await.unwrap();
        db::record_seal_key(node, &agent.seal_key(node))
            .await
            .unwrap();
        crate::presence::test_seen(node, "0.1.0", now)
            .await
            .unwrap();
    }
    let id =
        orbit_hub_test_support::instance_on("sabre", "shop", "laravel-app", idb::status::ACTIVE)
            .await;
    cdb::reserve(id, "sabre", "10.44.0.10", (3800, 3999), now)
        .await
        .unwrap()
        .unwrap();
    cdb::set_environment_id(id, "env-1", now).await.unwrap();
    id
}

async fn get(s: &TestState, from: IpAddr) -> (StatusCode, Value, Option<String>) {
    let res = s.app.request(Method::GET, SESSION).with_ip(from).await;
    let cache = res
        .headers()
        .get(header::CACHE_CONTROL)
        .map(|v| v.to_str().unwrap().to_owned());
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
        cache,
    )
}

fn of(runs: &[Run], kind: &str) -> Vec<Value> {
    runs.iter()
        .filter(|r| r.kind == kind)
        .map(|r| r.params.clone())
        .collect()
}

async fn operator(name: &str, ip: IpAddr) {
    let now = Utc::now();
    assert!(
        db::access::insert_operator_node(name, &ip.to_string(), "macos", now)
            .await
            .unwrap()
    );
    assert!(db::access::add_grant(name, "sabre", now).await.unwrap());
}

async fn issue_token(s: &TestState, ip: IpAddr) -> String {
    let (status, body, _) = get(s, ip).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let done = finished(s, body["data"]["id"].as_str().unwrap()).await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let (status, body, _) = get(s, ip).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["access_token"].as_str().unwrap().to_owned()
}

async fn remove_phone(s: &TestState) -> Value {
    let (status, body) = call(
        s,
        Method::DELETE,
        "/api/v1/nodes/phone",
        Some(json!({"offline": true, "force": true})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    finished(s, body["data"]["id"].as_str().unwrap()).await
}

#[test]
fn removing_a_node_revokes_and_clears_its_conn_sessions() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        operator("phone", PHONE).await;
        let token = issue_token(&s, PHONE).await;
        let held = cdb::open(id, "phone").await.unwrap().unwrap();

        agent.hold_kind(action::CONN_SESSION_REVOKE);
        let removal = laravel::task::spawn({
            let s = s.clone();
            async move { remove_phone(&s).await }
        });
        agent.wait_for_held_receipt().await;
        assert!(db::get_node("phone").await.unwrap().is_some());
        let pending = cdb::get_held(held.id).await.unwrap().unwrap();
        assert_eq!(pending.status, cdb::status::REVOKING);
        assert!(pending.token.is_none());
        agent.hold(false);
        s.bus.release_held();

        let done = removal.await.unwrap();
        assert_eq!(done["status"], "succeeded", "{done}");

        assert!(db::get_node("phone").await.unwrap().is_none());
        assert!(cdb::get_held(held.id).await.unwrap().is_none());
        assert_eq!(
            of(&agent.runs(), action::CONN_SESSION_REVOKE),
            [json!({"instance_id": id, "subjects": [token.strip_prefix("tok-").unwrap()]})]
        );
    });
}

#[test]
fn retrying_node_removal_finishes_revoking_sessions_after_the_grant_is_gone() {
    with_agent(first_revoke_fails, async |s, agent| {
        let id = fleet(&agent).await;
        operator("phone", PHONE).await;
        issue_token(&s, PHONE).await;

        let (status, failed) = call(
            &s,
            Method::DELETE,
            "/api/v1/nodes/phone",
            Some(json!({"offline": true, "force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{failed}");
        assert_revoke_failures(
            &failed,
            vec![failure(
                RevokeTargetKind::ConnInstance,
                "sabre",
                Some(id),
                RevokeFailureCode::Rejected,
            )],
            &["server temporarily unavailable"],
        );
        // The removal never started, so it released its claim; the grants it removed stay removed.
        assert!(!db::node_removal::claimed("phone").await.unwrap());
        assert!(db::get_node("phone").await.unwrap().is_some());
        assert!(!db::access::has_grant("phone", "sabre").await.unwrap());
        let pending = cdb::revoking(id, "phone").await.unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].token.is_none());

        let done = remove_phone(&s).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert_eq!(of(&agent.runs(), action::CONN_SESSION_REVOKE).len(), 2);
        assert!(db::get_node("phone").await.unwrap().is_none());
    });
}

/// Another active Instance on sabre.
async fn another_instance(project: &str) -> i64 {
    orbit_hub_test_support::instance_on("sabre", project, "laravel-app", idb::status::ACTIVE).await
}

async fn sleeps(id: i64) {
    idb::set_power(id, idb::power::ASLEEP, Utc::now())
        .await
        .unwrap();
}

/// A session `consumer` holds on the Instance.
async fn holds(instance: i64, consumer: &str, subject: &str) -> i64 {
    let now = Utc::now();
    let held = cdb::insert_issuing(instance, consumer, subject, now)
        .await
        .unwrap();
    cdb::set_held(held, "session", "fixture-token", now)
        .await
        .unwrap();
    held
}

/// A session of a removed node, still to revoke on the Instance.
async fn deferred(instance: i64, subject: &str) {
    let now = Utc::now();
    let held = holds(instance, "shark", subject).await;
    cdb::mark_held_revoking(held, now).await.unwrap();
    cdb::defer_instance_revocations(instance, &[held], now)
        .await
        .unwrap();
}

/// The Instance's subjects still to revoke, each with whether it is deferred.
async fn pending(instance: i64) -> Vec<(String, bool)> {
    cdb::transfer_revocations(instance)
        .await
        .unwrap()
        .into_iter()
        .map(|r| (r.subject, r.deferred))
        .collect()
}

async fn notice_awake(s: &TestState, id: i64) -> bool {
    let payload = serde_json::to_vec(&orbit_proto::PowerNotice {
        instance_id: id.unsigned_abs(),
        power: orbit_proto::PowerState::Awake,
        observed_at: Utc::now(),
    })
    .unwrap();
    crate::power_notices::answer(s, "sabre", &payload).await.ok
}

async fn power(id: i64) -> String {
    idb::get(id).await.unwrap().unwrap().power
}

/// An asleep Instance never holds up a removal, whether the Hub recorded its sleep or its node says so. Its sessions
/// outlive the node, and go once the next wake revoked them, or with the Instance.
#[test]
fn removing_a_node_defers_its_sessions_on_asleep_instances() {
    with_agent(revoke_fails_by_subject, async |s, agent| {
        const FROZEN: &str = "orbit-held-conn.environment_asleep";
        let recorded = fleet(&agent).await;
        let frozen = another_instance("frozen").await;
        let awake = another_instance("awake").await;
        operator("phone", PHONE).await;
        sleeps(recorded).await;
        for (instance, subject) in [
            (recorded, "orbit-held-recorded"),
            (frozen, FROZEN),
            (awake, "orbit-held-awake"),
        ] {
            holds(instance, "phone", subject).await;
        }

        let done = remove_phone(&s).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(db::get_node("phone").await.unwrap().is_none());
        // The Instance recorded asleep got no order.
        let mut asked: Vec<_> = of(&agent.runs(), action::CONN_SESSION_REVOKE)
            .iter()
            .map(|run| run["instance_id"].as_i64().unwrap())
            .collect();
        asked.sort_unstable();
        assert_eq!(asked, [frozen, awake]);
        assert_eq!(
            pending(recorded).await,
            [("orbit-held-recorded".to_owned(), true)]
        );
        assert_eq!(pending(frozen).await, [(FROZEN.to_owned(), true)]);
        assert!(pending(awake).await.is_empty());
        assert_operations_hold_none_of(&["fixture-token", UPSTREAM_BODY]).await;

        // A wake waits for the revoke, and forgets the subject only once the node confirmed it.
        agent.hold_kind(action::CONN_SESSION_REVOKE);
        let mut notice = laravel::task::spawn({
            let s = s.clone();
            async move { notice_awake(&s, recorded).await }
        });
        tokio::select! {
            () = agent.wait_for_held_receipt() => {}
            ok = &mut notice => panic!("the notice settled before the revocation: {ok:?}"),
        }
        assert_eq!(power(recorded).await, idb::power::ASLEEP);
        assert_eq!(pending(recorded).await.len(), 1);
        agent.hold(false);
        s.bus.release_held();
        assert!(notice.await.unwrap());
        assert_eq!(
            of(&agent.runs(), action::CONN_SESSION_REVOKE).last(),
            Some(&json!({"instance_id": recorded, "subjects": ["orbit-held-recorded"]}))
        );
        assert_eq!(power(recorded).await, idb::power::AWAKE);
        assert!(pending(recorded).await.is_empty());

        // A revoke that fails keeps the subject and the recorded sleep.
        sleeps(frozen).await;
        assert!(!notice_awake(&s, frozen).await);
        assert_eq!(power(frozen).await, idb::power::ASLEEP);
        assert_eq!(pending(frozen).await, [(FROZEN.to_owned(), true)]);

        idb::delete(frozen).await.unwrap();
        assert!(pending(frozen).await.is_empty());
    });
}

/// A removal fails for every Instance that is not asleep, and defers nothing there.
#[test]
fn removing_a_node_fails_when_an_instance_that_is_not_asleep_keeps_its_session() {
    with_agent(revoke_fails_by_subject, async |s, agent| {
        let refuses = fleet(&agent).await;
        let offline = another_instance("offline").await;
        let silent = another_instance("silent").await;
        operator("phone", PHONE).await;
        let targets = [
            (
                refuses,
                "orbit-held-conn.revocation_failed",
                RevokeFailureCode::Rejected,
            ),
            (
                offline,
                "orbit-held-node.offline",
                RevokeFailureCode::Unreachable,
            ),
            (
                silent,
                "orbit-held-operation.timed_out",
                RevokeFailureCode::Timeout,
            ),
        ];
        for (instance, subject, _) in targets {
            holds(instance, "phone", subject).await;
        }
        let (status, body) = call(
            &s,
            Method::DELETE,
            "/api/v1/nodes/phone",
            Some(json!({"offline": true, "force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_revoke_failures(
            &body,
            targets
                .map(|(id, _, code)| {
                    failure(RevokeTargetKind::ConnInstance, "sabre", Some(id), code)
                })
                .to_vec(),
            &["fixture-token", UPSTREAM_BODY],
        );
        assert!(db::get_node("phone").await.unwrap().is_some());
        for (instance, subject, _) in targets {
            assert_eq!(pending(instance).await, [(subject.to_owned(), false)]);
        }
    });
}

/// Only a removal defers: a grant that ends and an address that changes keep the node, and its rows with it.
#[test]
fn a_grant_or_identity_change_still_fails_on_an_asleep_instance() {
    with_agent(revoke_fails_by_subject, async |s, agent| {
        const FROZEN: &str = "orbit-held-conn.environment_asleep";
        let id = fleet(&agent).await;
        operator("phone", PHONE).await;
        sleeps(id).await;
        holds(id, "phone", FROZEN).await;
        for (method, uri, body) in [
            (Method::DELETE, "/api/v1/nodes/sabre/access/phone", None),
            (
                Method::PATCH,
                "/api/v1/nodes/phone",
                Some(json!({"wireguard_ip": "10.44.0.14"})),
            ),
        ] {
            let (status, body) = call(&s, method, uri, body).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{uri}: {body}");
            assert_revoke_failures(
                &body,
                vec![failure(
                    RevokeTargetKind::ConnInstance,
                    "sabre",
                    Some(id),
                    RevokeFailureCode::Unreachable,
                )],
                &["fixture-token", UPSTREAM_BODY],
            );
            assert_eq!(pending(id).await, [(FROZEN.to_owned(), false)]);
        }
    });
}

/// Runs `test` as the only test of a child process that keeps its whole log, and answers that log. None in the parent,
/// where the child's outcome is the test's: `tracing` caches process-wide whether anyone wants a log line, so tests
/// that share a process can hide it.
pub(super) fn captured_log(name: &str, test: impl FnOnce()) -> Option<String> {
    const CHILD: &str = "ORBIT_TEST_CAPTURED_LOG_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--test-threads=1", "--nocapture"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{name} failed in its own process");
        return None;
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(file.reopen().unwrap()))
        .finish();
    tracing::subscriber::set_global_default(subscriber).unwrap();
    test();
    Some(std::fs::read_to_string(file.path()).unwrap())
}

/// A node's refusal can quote the server it asked. The Hub's log and Operations name the code, node and Instance of a
/// failed revoke, and nothing the node wrote, wherever the revoke came from.
#[test]
fn a_failed_revoke_keeps_the_nodes_text_out_of_logs_and_operations() {
    const REFUSED: &str = "orbit-held-conn.revocation_failed";
    let log = captured_log(
        "api::conn_tests::a_failed_revoke_keeps_the_nodes_text_out_of_logs_and_operations",
        || {
            with_agent(revoke_fails_by_subject, async |s, agent| {
                let secrets = ["tok-synthetic", UPSTREAM_BODY];
                let refuses = fleet(&agent).await;
                let asleep = another_instance("asleep").await;
                let moves = another_instance("moves").await;
                operator("phone", PHONE).await;
                holds(refuses, "phone", REFUSED).await;
                for (uri, body) in [
                    ("/api/v1/nodes/sabre/access/phone", None),
                    (
                        "/api/v1/nodes/phone",
                        Some(json!({"offline": true, "force": true})),
                    ),
                ] {
                    let (status, body) = call(&s, Method::DELETE, uri, body).await;
                    assert_eq!(status, StatusCode::BAD_GATEWAY, "{uri}: {body}");
                    assert_revoke_failures(
                        &body,
                        vec![failure(
                            RevokeTargetKind::ConnInstance,
                            "sabre",
                            Some(refuses),
                            RevokeFailureCode::Rejected,
                        )],
                        &secrets,
                    );
                }
                let (_, listed) = call(
                    &s,
                    Method::GET,
                    "/api/v1/operations?kind=conn.pairing_revoke",
                    None,
                )
                .await;
                let refusal = format!(
                    "conn.revocation_failed: sabre did not revoke the Conn sessions on Instance {refuses}"
                );
                assert_eq!(listed["data"][0]["error"], refusal, "{listed}");
                assert_eq!(pending(refuses).await, [(REFUSED.to_owned(), false)]);

                // A hold first revokes what its caller left there.
                db::access::add_grant("phone", "sabre", Utc::now())
                    .await
                    .unwrap();
                let (status, body, _) = get(&s, PHONE).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{body}");
                let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
                assert_eq!(done["error_code"], "conn.revocation_failed", "{done}");

                // A wake the node reports, one a caller asks for, and a restart.
                deferred(asleep, "orbit-held-conn.revocation_failed.wake").await;
                sleeps(asleep).await;
                assert!(!notice_awake(&s, asleep).await);
                let wake = format!("/api/v1/instances/{asleep}/wake");
                let (status, body) = call(&s, Method::POST, &wake, None).await;
                assert_eq!(status, StatusCode::ACCEPTED, "{body}");
                let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
                assert_eq!(done["status"], "failed", "{done}");
                assert_eq!(power(asleep).await, idb::power::ASLEEP);
                assert_eq!(pending(asleep).await.len(), 1);
                ops::retry_revocations_after_restart(&s).await.unwrap();
                assert!(!pending(refuses).await.is_empty());

                cdb::reserve(moves, "sabre", "10.44.0.10", (3800, 3999), Utc::now())
                    .await
                    .unwrap()
                    .unwrap();
                deferred(moves, "orbit-held-conn.revocation_failed.move").await;
                let done = start_transfer(&s, moves, "shark").await;
                assert_eq!(done["status"], "failed", "{done}");
                assert_eq!(pending(moves).await.len(), 1);

                assert_operations_hold_none_of(&secrets).await;
            });
        },
    );
    let Some(log) = log else { return };
    for line in [
        "record power notice",
        "retry Conn revocations after restart",
        "operation finished",
    ] {
        assert!(
            log.lines()
                .any(|l| l.contains(line) && l.contains("conn.revocation_failed")),
            "{line}: {log}"
        );
    }
    for secret in ["tok-synthetic", UPSTREAM_BODY] {
        assert!(!log.contains(secret), "the log holds {secret}");
    }
}

/// A host Conn Server's answer that is no session list is never quoted either.
#[test]
fn a_host_servers_unusable_answer_stays_out_of_the_log() {
    let log = captured_log(
        "api::conn_tests::a_host_servers_unusable_answer_stays_out_of_the_log",
        || {
            with_hosts(answer, async |s, agent, hosts| {
                let (nick, _mini) = nick_serves_polar_and_holds_on_mini(&s, &agent, &hosts).await;
                nick.lock().unwrap().garble_list = true;
                let (status, body) =
                    call(&s, Method::DELETE, "/api/v1/nodes/nick/access/polar", None).await;
                assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
                assert_revoke_failures(
                    &body,
                    vec![failure(
                        RevokeTargetKind::ConnHost,
                        "nick",
                        None,
                        RevokeFailureCode::Rejected,
                    )],
                    &[UPSTREAM_BODY],
                );
            });
        },
    );
    let Some(log) = log else { return };
    assert!(log.contains("host Conn revocation failed"), "{log}");
    assert!(!log.contains(UPSTREAM_BODY), "the log holds the body");
}

#[test]
fn a_restart_revokes_what_is_pending_on_awake_instances_only() {
    with_agent(answer, async |s, agent| {
        let held = fleet(&agent).await;
        let left = another_instance("left").await;
        let asleep = another_instance("asleep").await;
        let row = holds(held, "shark", "orbit-held-revoking").await;
        cdb::mark_held_revoking(row, Utc::now()).await.unwrap();
        deferred(left, "orbit-held-left").await;
        deferred(asleep, "orbit-held-asleep").await;
        sleeps(asleep).await;

        ops::retry_revocations_after_restart(&s).await.unwrap();

        let mut revoked = of(&agent.runs(), action::CONN_SESSION_REVOKE);
        revoked.sort_by_key(|run| run["instance_id"].as_i64());
        assert_eq!(
            revoked,
            [
                json!({"instance_id": held, "subjects": ["orbit-held-revoking"]}),
                json!({"instance_id": left, "subjects": ["orbit-held-left"]}),
            ]
        );
        assert!(pending(held).await.is_empty());
        assert!(pending(left).await.is_empty());
        assert_eq!(
            pending(asleep).await,
            [("orbit-held-asleep".to_owned(), true)]
        );
    });
}

#[test]
fn a_transfer_revokes_the_sessions_a_removed_node_left() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        let row = holds(id, "shark", "orbit-held-revoking").await;
        cdb::mark_held_revoking(row, Utc::now()).await.unwrap();
        deferred(id, "orbit-held-left").await;

        let done = start_transfer(&s, id, "shark").await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let runs = agent.runs();
        let revokes: Vec<_> = runs
            .iter()
            .filter(|r| r.kind == action::CONN_SESSION_REVOKE)
            .map(|r| (r.node.as_str(), r.params["subjects"].clone()))
            .collect();
        assert_eq!(
            revokes,
            [("shark", json!(["orbit-held-revoking", "orbit-held-left"]))]
        );
        assert!(pending(id).await.is_empty());
    });
}

#[test]
fn enrolling_a_node_with_a_removed_name_does_not_inherit_its_conn_token() {
    with_agent(answer, async |s, agent| {
        fleet(&agent).await;
        operator("phone", PHONE).await;
        let old_token = issue_token(&s, PHONE).await;
        let done = remove_phone(&s).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        operator("phone", DESKTOP).await;
        let new_token = issue_token(&s, DESKTOP).await;
        assert_ne!(new_token, old_token);
    });
}

/// A session is of the node, whatever it is called: it stays through a rename, and ends with the grant it came from.
#[test]
fn a_held_conn_session_outlives_the_rename_of_its_node() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        operator("phone", PHONE).await;
        let token = issue_token(&s, PHONE).await;

        let (status, body) = call(
            &s,
            Method::PATCH,
            "/api/v1/nodes/phone",
            Some(json!({"name": "new-phone"})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(of(&agent.runs(), action::CONN_SESSION_REVOKE).is_empty());
        let held = cdb::open(id, "new-phone").await.unwrap().unwrap();
        assert_eq!(held.status, cdb::status::HELD);
        let (status, body, _) = get(&s, PHONE).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["access_token"], token);
        assert_eq!(of(&agent.runs(), action::CONN_SESSION_ISSUE).len(), 1);

        // Another device with the former name has none of it.
        operator("phone", DESKTOP).await;
        assert!(cdb::open(id, "phone").await.unwrap().is_none());
        assert_ne!(issue_token(&s, DESKTOP).await, token);

        let (status, body) = call(
            &s,
            Method::DELETE,
            "/api/v1/nodes/sabre/access/new-phone",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            of(&agent.runs(), action::CONN_SESSION_REVOKE),
            [json!({"instance_id": id, "subjects": [token.strip_prefix("tok-").unwrap()]})]
        );
    });
}

/// A name held for the Hub's own node is refused, and withdraws nothing of the device that asked for it.
#[test]
fn a_refused_reserved_name_keeps_the_held_conn_session() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        operator("phone", PHONE).await;
        let token = issue_token(&s, PHONE).await;
        db::hub_rename::begin("sabre", "gateway").await.unwrap();

        for name in ["gateway", "Gateway"] {
            let (status, body) = call(
                &s,
                Method::PATCH,
                "/api/v1/nodes/phone",
                Some(json!({"name": name})),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["error"]["code"], "node.name_reserved");
        }
        assert!(of(&agent.runs(), action::CONN_SESSION_REVOKE).is_empty());
        let held = cdb::open(id, "phone").await.unwrap().unwrap();
        assert_eq!(held.status, cdb::status::HELD);
        // The same session answers again: nothing was issued anew.
        let (status, body, _) = get(&s, PHONE).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["access_token"], token);
        assert_eq!(of(&agent.runs(), action::CONN_SESSION_ISSUE).len(), 1);
    });
}

#[test]
fn transferring_a_conn_server_revokes_only_consumers_without_destination_access() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        operator("phone", PHONE).await;
        operator("desktop", DESKTOP).await;
        db::access::add_grant("desktop", "shark", Utc::now())
            .await
            .unwrap();
        let revoked = issue_token(&s, PHONE).await;
        let kept = issue_token(&s, DESKTOP).await;

        let (status, body) = call(
            &s,
            Method::POST,
            &format!("/api/v1/instances/{id}/transfer"),
            Some(json!({"node": "shark"})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let runs = agent.runs();
        let [(revoke_index, revoke)] = runs
            .iter()
            .enumerate()
            .filter(|(_, r)| r.kind == action::CONN_SESSION_REVOKE)
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected exactly one Conn revoke");
        };
        assert_eq!(revoke.node, "shark");
        assert_eq!(
            revoke.params,
            json!({"instance_id": id, "subjects": [revoked.strip_prefix("tok-").unwrap()]})
        );
        let publish_index = runs
            .iter()
            .position(|r| r.kind == action::INSTANCE_TRANSFER_PUBLISH_CONN)
            .expect("transfer publishes the Conn Server");
        assert!(revoke_index < publish_index);
        assert!(cdb::open(id, "phone").await.unwrap().is_none());
        assert_eq!(get(&s, PHONE).await.0, StatusCode::FORBIDDEN);
        let (status, body, _) = get(&s, DESKTOP).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["access_token"], kept);
    });
}

fn publish_conn_always_fails(
    kind: &str,
    params: &Value,
) -> Result<Value, orbit_proto::ActionError> {
    if kind == action::INSTANCE_TRANSFER_PUBLISH_CONN {
        return Err(orbit_proto::ActionError::coded(
            "conn.publish_failed",
            "the proxy did not move",
        ));
    }
    answer(kind, params)
}

fn publish_conn_fails_twice(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    static FAILURES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if kind == action::INSTANCE_TRANSFER_PUBLISH_CONN
        && FAILURES.fetch_add(1, Ordering::Relaxed) < 2
    {
        return Err(orbit_proto::ActionError::coded(
            "conn.publish_failed",
            "the proxy did not move",
        ));
    }
    answer(kind, params)
}

fn import_fails(kind: &str, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    if kind == action::INSTANCE_TRANSFER_IMPORT {
        return Err(orbit_proto::ActionError::coded(
            "instance.transfer_archive_mismatch",
            "not the one sent",
        ));
    }
    answer(kind, params)
}

async fn start_transfer(s: &TestState, id: i64, node: &str) -> Value {
    let (status, body) = call(
        s,
        Method::POST,
        &format!("/api/v1/instances/{id}/transfer"),
        Some(json!({"node": node})),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    finished(s, body["data"]["id"].as_str().unwrap()).await
}

/// Once the records moved, the destination may serve visits and take writes: a Conn step that keeps failing after
/// cutover fails the transfer as incomplete, never destroys the destination and never wakes the stale source again.
#[test]
fn a_conn_failure_after_cutover_never_destroys_the_destination() {
    with_agent(publish_conn_always_fails, async |s, agent| {
        let id = fleet(&agent).await;
        let done = start_transfer(&s, id, "shark").await;
        assert_eq!(done["status"], "failed", "{done}");
        let error = done["error"].as_str().unwrap_or_default();
        assert!(error.starts_with("instance.transfer_incomplete"), "{error}");

        let runs = agent.runs();
        let ran = |node: &str, kind: &str| runs.iter().any(|r| r.node == node && r.kind == kind);
        assert!(!ran("shark", action::INSTANCE_DESTROY), "{runs:?}");
        assert!(!ran("sabre", action::INSTANCE_TRANSFER_RESTORE), "{runs:?}");
        assert!(!ran("sabre", action::INSTANCE_DESTROY), "{runs:?}");
        // Each attempt sends a fresh order: a journaled failure never answers the next attempt.
        let publishes: Vec<&str> = runs
            .iter()
            .filter(|r| r.kind == action::INSTANCE_TRANSFER_PUBLISH_CONN)
            .map(|r| r.order.as_str())
            .collect();
        assert_eq!(publishes.len(), 5, "{publishes:?}");
        let mut distinct = publishes.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), publishes.len(), "{publishes:?}");

        let i = idb::get(id).await.unwrap().unwrap();
        assert_eq!(i.node, "shark");
        assert_eq!(i.address.as_deref(), Some("10.253.1.20"));
        let server = cdb::get(id).await.unwrap().unwrap();
        assert_eq!(server.node, "shark");
        // The source's port stays held while its old container exists.
        assert_eq!(
            cdb::held_ports(id).await.unwrap(),
            [("sabre".to_owned(), 3800)]
        );
    });
}

/// A Conn publication that fails after cutover is tried again forward, and the transfer finishes on the destination.
#[test]
fn conn_publication_after_cutover_is_retried_forward() {
    with_agent(publish_conn_fails_twice, async |s, agent| {
        let id = fleet(&agent).await;
        let done = start_transfer(&s, id, "shark").await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let runs = agent.runs();
        assert_eq!(of(&runs, action::INSTANCE_TRANSFER_PUBLISH_CONN).len(), 3);
        assert!(
            !runs
                .iter()
                .any(|r| r.node == "shark" && r.kind == action::INSTANCE_DESTROY)
        );
        assert!(
            runs.iter()
                .any(|r| r.node == "sabre" && r.kind == action::INSTANCE_DESTROY)
        );
        assert_eq!(cdb::get(id).await.unwrap().unwrap().node, "shark");
        // Settled: no port stays held.
        assert!(cdb::held_ports(id).await.unwrap().is_empty());
    });
}

/// Admission holds the destination's Conn port, so no server created there meanwhile takes it; a rollback before
/// cutover lets it go and leaves the server on the source.
#[test]
fn a_transfer_holds_the_destination_conn_port_until_it_settles() {
    with_agent(import_fails, async |s, agent| {
        let id = fleet(&agent).await;
        let now = Utc::now();
        let other = orbit_hub_test_support::instance_on(
            "shark",
            "blog",
            "laravel-app",
            idb::status::ACTIVE,
        )
        .await;

        // A held port is skipped by the next server and refused to another Instance's transfer.
        assert!(cdb::hold_port(id, "shark", 3800, now).await.unwrap());
        assert!(cdb::hold_port(id, "shark", 3800, now).await.unwrap());
        assert!(!cdb::hold_port(other, "shark", 3800, now).await.unwrap());
        assert_eq!(
            cdb::free_port("shark", (3800, 3999)).await.unwrap(),
            Some(3801)
        );
        let server = cdb::reserve(other, "shark", "192.168.6.11", (3800, 3999), now)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(server.port, 3801);
        // A port another server uses cannot be held.
        assert!(!cdb::hold_port(id, "shark", 3801, now).await.unwrap());
        cdb::release_port(id, "shark", 3800).await.unwrap();
        assert!(cdb::held_ports(id).await.unwrap().is_empty());

        let done = start_transfer(&s, id, "shark").await;
        assert_eq!(done["status"], "failed", "{done}");
        let runs = agent.runs();
        let import = runs
            .iter()
            .find(|r| r.kind == action::INSTANCE_TRANSFER_IMPORT)
            .unwrap();
        // The import publishes on the port admission held: the next free one after the other server's.
        assert_eq!(import.params["conn"]["port"], 3802);
        assert!(
            runs.iter()
                .any(|r| r.node == "sabre" && r.kind == action::INSTANCE_TRANSFER_RESTORE)
        );
        let server = cdb::get(id).await.unwrap().unwrap();
        assert_eq!((server.node.as_str(), server.port), ("sabre", 3800));
        assert!(cdb::held_ports(id).await.unwrap().is_empty());
    });
}

#[test]
fn upgrading_held_sessions_preserves_only_existing_node_identities() {
    with_agent(answer, async |_, agent| {
        let id = fleet(&agent).await;
        operator("phone", PHONE).await;
        operator("desktop", DESKTOP).await;
        let now = Utc::now();

        // Recreate the held-session table an already-migrated installation had before the consumer foreign key.
        orbit_hub_core::testing::before_node_ids().await;
        db::sql("DROP TABLE conn_held_sessions")
            .unwrap()
            .statement()
            .await
            .unwrap();
        db::sql(
            "CREATE TABLE conn_held_sessions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
                consumer TEXT NOT NULL,
                subject TEXT NOT NULL UNIQUE,
                status TEXT NOT NULL,
                session_id TEXT,
                token TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )",
        )
        .unwrap()
        .statement()
        .await
        .unwrap();
        let held = async |consumer: &'static str, subject: &'static str, at| {
            db::sql(
                "INSERT INTO conn_held_sessions (instance_id, consumer, subject, status, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'issuing', ?4, ?4) RETURNING id",
            )
            .unwrap()
            .bind(id)
            .bind(consumer)
            .bind(subject)
            .bind(db::ts(at))
            .insert_returning_id()
            .await
            .unwrap()
            .unwrap()
        };
        let valid = held("phone", "orbit-held-valid", now).await;
        cdb::set_held(valid, "session", "fixture-token", now)
            .await
            .unwrap();
        let orphan = held("lost", "orbit-held-orphan", now).await;
        let stale = held(
            "desktop",
            "orbit-held-stale",
            now - chrono::Duration::days(1),
        )
        .await;

        crate::app::migrate().await.unwrap();
        crate::app::migrate().await.unwrap();

        let kept = cdb::open(id, "phone").await.unwrap().unwrap();
        assert_eq!(kept.id, valid);
        assert_eq!(kept.token.as_deref(), Some("fixture-token"));
        assert!(cdb::get_held(orphan).await.unwrap().is_none());
        assert!(cdb::get_held(stale).await.unwrap().is_none());
        assert!(
            cdb::insert_issuing(id, "lost", "orbit-held-refused", now)
                .await
                .is_err()
        );
    });
}

#[test]
fn a_held_session_is_issued_once_and_read_again_by_its_caller() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        let (status, body, _) = get(&s, SABRE).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(body["data"]["kind"], ops::HOLD);
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        let (status, body, cache) = get(&s, SABRE).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        let token = body["data"]["access_token"].as_str().unwrap().to_owned();
        assert!(token.starts_with("tok-orbit-held-"), "{token}");
        assert_eq!(
            body["data"],
            json!({"environment_id": "env-1", "url": "http://10.44.0.10:3800", "token_type": "Bearer",
                "access_token": token, "expires_at": null})
        );
        // Read again: the same session, and the node issues no second one.
        let (_, again, _) = get(&s, SABRE).await;
        assert_eq!(again["data"]["access_token"], token);
        let issued = of(&agent.runs(), action::CONN_SESSION_ISSUE);
        assert_eq!(issued.len(), 1);
        assert_eq!(issued[0]["instance_id"], id);
        assert_eq!(issued[0]["label"], "sabre via Orbit");
        // The token is stored encrypted and never in an Operation.
        assert_operations_hold_none_of(&[&token]).await;
        let stored: String = db::sql("SELECT token FROM conn_held_sessions")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert!(!stored.contains(&token));
    });
}

#[test]
fn only_a_known_node_with_access_reads_a_held_session() {
    with_agent(answer, async |s, agent| {
        fleet(&agent).await;
        let (status, body, _) = get(&s, IpAddr::V4(Ipv4Addr::new(10, 44, 0, 99))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "peer.identity_unknown");
        let (status, body, _) = get(&s, SHARK).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], "node_access.required");
        let res = s
            .app
            .request(Method::GET, "/api/v1/conn/environments/env-9/session")
            .with_ip(SERVING_IP)
            .await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        assert!(agent.runs().is_empty(), "a refused caller started nothing");

        db::access::add_grant("shark", SERVING_NODE, Utc::now())
            .await
            .unwrap();
        let (status, body, _) = get(&s, SHARK).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        db::access::add_grant("shark", "sabre", Utc::now())
            .await
            .unwrap();
        for (ip, consumer) in [(SABRE, "sabre"), (SHARK, "shark")] {
            let (status, body, _) = get(&s, ip).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{consumer}: {body}");
            let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
            assert_eq!(done["status"], "succeeded", "{done}");
            assert_eq!(done["result"]["consumer"], consumer);
        }
    });
}

#[test]
fn removing_access_revokes_the_held_session_at_once() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        db::access::add_grant("shark", "sabre", Utc::now())
            .await
            .unwrap();
        let (_, body, _) = get(&s, SHARK).await;
        finished(&s, body["data"]["id"].as_str().unwrap()).await;
        let (_, held, _) = get(&s, SHARK).await;
        let token = held["data"]["access_token"].as_str().unwrap().to_owned();
        let subject = token.strip_prefix("tok-").unwrap().to_owned();

        let uri = "/api/v1/nodes/sabre/access/shark";
        agent.hold_kind(action::CONN_SESSION_REVOKE);
        let removal = laravel::task::spawn({
            let s = s.clone();
            async move { call(&s, Method::DELETE, uri, None).await }
        });
        agent.wait_for_held_receipt().await;
        assert!(!db::access::has_grant("shark", "sabre").await.unwrap());
        let revoking = cdb::revoking(id, "shark").await.unwrap();
        assert_eq!(revoking.len(), 1);
        assert!(revoking[0].token.is_none());
        assert!(
            !removal.is_finished(),
            "the removal waits for the Conn Server"
        );
        agent.hold(false);
        s.bus.release_held();
        let (status, removed) = removal.await.unwrap();
        assert_eq!(status, StatusCode::OK, "{removed}");
        assert_eq!(removed["data"]["already_absent"], false);
        let (status, refused, _) = get(&s, SHARK).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
        assert_eq!(refused["error"]["code"], "node_access.required");
        let revoked = of(&agent.runs(), action::CONN_SESSION_REVOKE);
        assert_eq!(revoked, [json!({"instance_id": id, "subjects": [subject]})]);
        let (_, ops_list) = call(
            &s,
            Method::GET,
            "/api/v1/operations?kind=conn.pairing_revoke",
            None,
        )
        .await;
        assert_eq!(ops_list["data"][0]["status"], "succeeded", "{ops_list}");
        let left: i64 = db::sql("SELECT COUNT(*) FROM conn_held_sessions")
            .unwrap()
            .scalar()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(left, 0);
        // Nothing left to revoke: a second removal starts nothing.
        let (status, removed) = call(&s, Method::DELETE, uri, None).await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        assert_eq!(removed["data"]["already_absent"], true);
        assert_eq!(of(&agent.runs(), action::CONN_SESSION_REVOKE).len(), 1);
        // A new read issues a new session, not the revoked one.
        db::access::add_grant("shark", "sabre", Utc::now())
            .await
            .unwrap();
        let (status, _, _) = get(&s, SHARK).await;
        assert_eq!(status, StatusCode::ACCEPTED);
    });
}

#[test]
fn removing_a_self_grant_preserves_the_instances_own_session() {
    with_agent(answer, async |s, agent| {
        fleet(&agent).await;
        db::access::add_grant("sabre", "sabre", Utc::now())
            .await
            .unwrap();
        let (status, body, _) = get(&s, SABRE).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        let (_, held, _) = get(&s, SABRE).await;

        let (status, removed) =
            call(&s, Method::DELETE, "/api/v1/nodes/sabre/access/sabre", None).await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        assert_eq!(removed["data"]["already_absent"], false);
        assert!(of(&agent.runs(), action::CONN_SESSION_REVOKE).is_empty());
        let (status, after, _) = get(&s, SABRE).await;
        assert_eq!(status, StatusCode::OK, "{after}");
        assert_eq!(after["data"]["access_token"], held["data"]["access_token"]);
    });
}

#[test]
fn removal_revokes_reachable_sessions_when_another_instance_is_asleep() {
    with_agent(one_conn_server_is_unavailable, async |s, agent| {
        let unavailable = fleet(&agent).await;
        let active = orbit_hub_test_support::instance_on(
            "sabre",
            "other",
            "laravel-app",
            idb::status::ACTIVE,
        )
        .await;
        let now = Utc::now();
        db::access::add_grant("shark", "sabre", now).await.unwrap();
        for (instance, subject) in [
            (unavailable, "orbit-held-unavailable"),
            (active, "orbit-held-active"),
        ] {
            let held = cdb::insert_issuing(instance, "shark", subject, now)
                .await
                .unwrap();
            cdb::set_held(
                held,
                "34b47148-e42d-4eb9-ba80-136a207be51f",
                "fixture-token",
                now,
            )
            .await
            .unwrap();
        }

        let (status, body) =
            call(&s, Method::DELETE, "/api/v1/nodes/sabre/access/shark", None).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        // Only the asleep Instance is named: the revoked one is not.
        assert_revoke_failures(
            &body,
            vec![failure(
                RevokeTargetKind::ConnInstance,
                "sabre",
                Some(unavailable),
                RevokeFailureCode::Unreachable,
            )],
            &["fixture-token", "frozen"],
        );
        assert_eq!(
            body["error"]["details"]["consumer_node"],
            json!({"name": "shark"})
        );
        assert_eq!(
            body["error"]["details"]["serving_node"],
            json!({"name": "sabre"})
        );
        assert!(!db::access::has_grant("shark", "sabre").await.unwrap());
        assert_eq!(of(&agent.runs(), action::CONN_SESSION_REVOKE).len(), 2);
        assert!(cdb::revoking(active, "shark").await.unwrap().is_empty());
        let pending = cdb::revoking(unavailable, "shark").await.unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].token.is_none());
    });
}

#[test]
fn startup_revokes_the_session_of_an_interrupted_hold_without_a_new_request() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let key = Encrypter::generate_key(Cipher::Aes256Cbc);
    let agent = Agent::new(answer);
    agent.hold_kind(action::CONN_SESSION_ISSUE);
    let first = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    let (id, operation, subject) = laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&first).await;
        let id = fleet(&agent).await;
        let (status, body, _) = get(&s, SABRE).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        agent.wait_for_held_receipt().await;
        let held = cdb::open(id, "sabre").await.unwrap().unwrap();
        assert_eq!(held.status, cdb::status::ISSUING);
        (
            id,
            body["data"]["id"].as_str().unwrap().to_owned(),
            held.subject,
        )
    }));
    agent.hold(false);

    let second = crate::app::testing_on(&path, &key, Arc::clone(&agent));
    laravel::testing::__run(second.scope(async || {
        let s = state(&second).await;
        crate::operations::resume(&s).await.unwrap();
        let done = finished(&s, &operation).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["error"], crate::operations::interrupt::ERROR);
        assert!(cdb::open(id, "sabre").await.unwrap().is_none());

        ops::retry_revocations_after_restart(&s).await.unwrap();
        assert!(cdb::revoking(id, "sabre").await.unwrap().is_empty());
        assert_eq!(
            of(&agent.runs(), action::CONN_SESSION_REVOKE),
            [json!({"instance_id": id, "subjects": [subject]})]
        );

        let (status, body, _) = get(&s, SABRE).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(cdb::revoking(id, "sabre").await.unwrap().is_empty());
        let runs = agent.runs();
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[1].kind, action::CONN_SESSION_REVOKE);
        assert_eq!(
            runs[1].params,
            json!({"instance_id": id, "subjects": [subject]})
        );
        assert_eq!(runs[2].kind, action::CONN_SESSION_ISSUE);
        assert_ne!(runs[2].params["subject"], subject);
    }));
}

#[test]
fn a_visit_revokes_pending_conn_sessions_before_recording_the_instance_awake() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        idb::set_power(id, idb::power::ASLEEP, Utc::now())
            .await
            .unwrap();
        let pending = cdb::insert_issuing(id, "sabre", "orbit-held-before-wake", Utc::now())
            .await
            .unwrap();
        cdb::mark_held_revoking(pending, Utc::now()).await.unwrap();
        agent.hold_kind(action::CONN_SESSION_REVOKE);
        let mut notice = laravel::task::spawn({
            let s = s.clone();
            async move {
                let payload = serde_json::to_vec(&orbit_proto::PowerNotice {
                    instance_id: id.unsigned_abs(),
                    power: orbit_proto::PowerState::Awake,
                    observed_at: Utc::now(),
                })
                .unwrap();
                crate::power_notices::answer(&s, "sabre", &payload).await
            }
        });
        tokio::select! {
            () = agent.wait_for_held_receipt() => {}
            answer = &mut notice => panic!("wake notice settled before revocation: {answer:?}"),
        }
        assert_eq!(
            of(&agent.runs(), action::CONN_SESSION_REVOKE),
            [json!({"instance_id": id, "subjects": ["orbit-held-before-wake"]})]
        );
        assert_eq!(
            idb::get(id).await.unwrap().unwrap().power,
            idb::power::ASLEEP
        );
        agent.hold(false);
        s.bus.release_held();

        assert!(notice.await.unwrap().ok);
        assert_eq!(
            idb::get(id).await.unwrap().unwrap().power,
            idb::power::AWAKE
        );
        assert!(cdb::get_held(pending).await.unwrap().is_none());
    });
}

#[test]
fn retry_releases_a_hold_if_restart_stopped_after_failing_its_operation() {
    with_agent(answer, async |s, agent| {
        let id = fleet(&agent).await;
        let orphan = cdb::insert_issuing(id, "sabre", "orbit-held-interrupted", Utc::now())
            .await
            .unwrap();
        let (status, body, _) = get(&s, SABRE).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(cdb::get_held(orphan).await.unwrap().is_none());
        assert_eq!(
            of(&agent.runs(), action::CONN_SESSION_REVOKE),
            [json!({"instance_id": id, "subjects": ["orbit-held-interrupted"]}),]
        );
    });
}

#[test]
fn a_failed_issue_leaves_nothing_held() {
    with_agent(refusing, async |s, agent| {
        let id = fleet(&agent).await;
        let (_, body, _) = get(&s, SABRE).await;
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "failed");
        assert!(
            done["error"]
                .as_str()
                .unwrap()
                .starts_with("conn.environment_asleep"),
            "{done}"
        );
        // Whatever the node may have issued under the subject goes.
        let issued = of(&agent.runs(), action::CONN_SESSION_ISSUE);
        let revoked = of(&agent.runs(), action::CONN_SESSION_REVOKE);
        assert_eq!(
            revoked,
            [json!({"instance_id": id, "subjects": [issued[0]["subject"]]})]
        );
        assert!(cdb::open(id, "sabre").await.unwrap().is_none());
        let (status, body, _) = get(&s, SABRE).await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "a new read starts a new hold: {body}"
        );
    });
}

#[derive(Default)]
struct FakeHostConnState {
    environment_id: String,
    admin_tokens: std::collections::HashMap<String, String>, // token -> session_id
    /// Sessions the Hub neither registered with nor holds.
    other_sessions: Vec<HostSession>,
    held_sessions: Vec<HostSession>,
    revoked_session_ids: Vec<String>,
    logged_out_tokens: Vec<String>,
    /// The server answers every revoke with HTTP 500 and keeps the session.
    fail_revoke: bool,
    /// The server answers its session list with a JSON string in place of the list.
    garble_list: bool,
    /// Every request to a route the fake does not serve, such as `/api/auth/pairing-token` or `/oauth/token`: the
    /// Hub never mints a held session over HTTP.
    unserved: Vec<String>,
    /// Set: the node's Orbit Agent refuses to issue with this code.
    refuse_issue: Option<&'static str>,
    /// The subject of each session the node's Orbit Agent issued, in order.
    issued: Vec<String>,
    next_id: usize,
}

/// One session a fake host Conn Server holds.
#[derive(Debug, Clone)]
struct HostSession {
    id: String,
    label: String,
    subject: String,
    token: String,
}

impl HostSession {
    /// A session the server's CLI issued without a subject, as an Orbit Agent registers the Hub.
    fn cli(id: &str, label: &str) -> Self {
        Self {
            id: id.to_owned(),
            label: label.to_owned(),
            subject: CLI_SUBJECT.to_owned(),
            token: String::new(),
        }
    }

    /// Its row in `GET /api/auth/clients`, as Conn Server answers it.
    fn row(&self, current: bool) -> Value {
        json!({
            "sessionId": self.id,
            "subject": self.subject,
            "scopes": ["access:read", "access:write"],
            "method": "bearer-access-token",
            "client": { "label": self.label, "deviceType": "bot" },
            "issuedAt": "2026-12-25T00:00:00.000Z",
            "expiresAt": "2027-01-24T00:00:00.000Z",
            "lastConnectedAt": null,
            "connected": false,
            "current": current,
        })
    }
}

/// Conn Server's subject of a CLI session. Its `access_routes_list_extend_and_revoke_clients` pins it.
const CLI_SUBJECT: &str = "cli-issued-session";

type HostConn = Arc<std::sync::Mutex<FakeHostConnState>>;
/// The fake host Conn Servers of one test, by environment id: what each node's Orbit Agent finds installed.
type Hosts = Arc<std::sync::Mutex<std::collections::HashMap<String, HostConn>>>;

/// The serving node's Orbit Agent (`conn.host_session_issue`): finds the host Conn Server serving the requested
/// environment, drops any session under the subject, and issues one, its token sealed to the order's key.
fn host_issue(hosts: &Hosts, params: &Value) -> Result<Value, orbit_proto::ActionError> {
    let mut keys: Vec<&str> = params
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["environment_id", "label", "seal_to", "subject"],
        "{params}"
    );
    let environment = params["environment_id"].as_str().unwrap();
    let subject = params["subject"].as_str().unwrap();
    let hex = subject.strip_prefix("orbit-held-").unwrap_or_default();
    assert!(
        hex.len() == 32
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "{subject}"
    );
    let Some(host) = hosts.lock().unwrap().get(environment).cloned() else {
        return Err(orbit_proto::ActionError::coded(
            "conn.environment_mismatch",
            format_args!("the host Conn Server on this node serves env-other, not {environment}"),
        ));
    };
    let mut host = host.lock().unwrap();
    if let Some(code) = host.refuse_issue {
        return Err(orbit_proto::ActionError::coded(code, "the CLI failed"));
    }
    host.held_sessions.retain(|held| held.subject != subject);
    host.next_id += 1;
    let session = HostSession {
        id: format!("held-sid-{}", host.next_id),
        label: params["label"].as_str().unwrap().to_owned(),
        subject: subject.to_owned(),
        token: format!("host-bearer-{}", host.next_id),
    };
    let sealed = orbit_proto::seal::seal(
        params["seal_to"].as_str().unwrap(),
        json!({"token": session.token}).to_string().as_bytes(),
    )
    .unwrap();
    let answer = json!({"session_id": session.id, "sealed": sealed});
    host.issued.push(subject.to_owned());
    host.held_sessions.push(session);
    Ok(answer)
}

/// [`with_agent`], with the test's fake host Conn Servers ([`start_fake_host_conn`]) installed on its nodes.
fn with_hosts(answer: Answer, test: impl AsyncFnOnce(TestState, Arc<Agent>, Hosts)) {
    let dir = tempfile::tempdir().unwrap();
    let hosts = Hosts::default();
    let agent = Agent::new({
        let hosts = Arc::clone(&hosts);
        move |kind, params| match kind {
            action::CONN_HOST_SESSION_ISSUE => host_issue(&hosts, params),
            _ => answer(kind, params),
        }
    });
    let app = crate::app::testing_on(
        &dir.path().join("hub.db"),
        &Encrypter::generate_key(Cipher::Aes256Cbc),
        Arc::clone(&agent),
    );
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        let s = state(&app).await;
        test(s, agent, hosts).await;
    }));
}

/// No request minted a held session over HTTP, and no other unserved route was called.
fn assert_no_http_mint(host: &HostConn) {
    assert_eq!(host.lock().unwrap().unserved, Vec::<String>::new());
}

async fn start_fake_host_conn(
    hosts: &Hosts,
    environment_id: &str,
    admin_token: &str,
    prior_hub_id: Option<&str>,
) -> (String, HostConn) {
    use axum::{
        Json, Router,
        extract::State,
        http::HeaderMap,
        routing::{get, post},
    };
    let mut initial = FakeHostConnState {
        environment_id: environment_id.to_owned(),
        ..Default::default()
    };
    initial
        .admin_tokens
        .insert(admin_token.to_owned(), "admin-current".to_owned());
    if let Some(prior) = prior_hub_id {
        initial
            .other_sessions
            .push(HostSession::cli(prior, "Orbit Hub"));
    }
    let state = Arc::new(std::sync::Mutex::new(initial));
    hosts
        .lock()
        .unwrap()
        .insert(environment_id.to_owned(), Arc::clone(&state));
    let app = Router::new()
        .route(
            "/.well-known/conn/environment",
            get(|State(st): State<HostConn>| async move {
                let id = st.lock().unwrap().environment_id.clone();
                Json(json!({ "environmentId": id, "label": "fake-host" }))
            }),
        )
        .route(
            "/api/auth/session",
            get(
                |State(st): State<HostConn>, headers: HeaderMap| async move {
                    let token = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("Bearer "));
                    let ok = token.is_some_and(|t| st.lock().unwrap().admin_tokens.contains_key(t));
                    if ok {
                        Json(json!({ "authenticated": true, "expiresAt": "2027-01-01T00:00:00Z" }))
                    } else {
                        Json(json!({ "authenticated": false }))
                    }
                },
            ),
        )
        .route(
            "/api/auth/clients",
            get(
                |State(st): State<HostConn>, headers: HeaderMap| async move {
                    let token = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("Bearer "))
                        .unwrap_or_default();
                    let guard = st.lock().unwrap();
                    if !guard.admin_tokens.contains_key(token) {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
                    }
                    if guard.garble_list {
                        return (StatusCode::OK, Json(json!(UPSTREAM_BODY)));
                    }
                    let rows = guard
                        .admin_tokens
                        .iter()
                        .map(|(t, id)| HostSession::cli(id, "Orbit Hub").row(t == token))
                        .chain(guard.other_sessions.iter().map(|other| other.row(false)))
                        .chain(guard.held_sessions.iter().map(|held| held.row(false)))
                        .collect();
                    (StatusCode::OK, Json(Value::Array(rows)))
                },
            ),
        )
        .route(
            "/api/auth/clients/revoke",
            post(
                |State(st): State<HostConn>,
                 headers: HeaderMap,
                 Json(body): Json<Value>| async move {
                    let token = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("Bearer "))
                        .unwrap_or_default();
                    let mut guard = st.lock().unwrap();
                    if !guard.admin_tokens.contains_key(token) {
                        return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "unauthorized" })));
                    }
                    if guard.fail_revoke {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "error": "unavailable" })),
                        );
                    }
                    let sid = body["sessionId"].as_str().unwrap_or_default().to_owned();
                    guard.revoked_session_ids.push(sid.clone());
                    guard.admin_tokens.retain(|_, id| *id != sid);
                    guard.other_sessions.retain(|other| other.id != sid);
                    guard.held_sessions.retain(|held| held.id != sid);
                    (StatusCode::OK, Json(json!({ "revoked": true })))
                },
            ),
        )
        .route(
            "/api/auth/logout",
            post(
                |State(st): State<HostConn>, headers: HeaderMap| async move {
                    if let Some(token) = headers
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| v.strip_prefix("Bearer "))
                    {
                        let mut guard = st.lock().unwrap();
                        guard.admin_tokens.remove(token);
                        guard.logged_out_tokens.push(token.to_owned());
                    }
                    (StatusCode::OK, Json(json!({ "revoked": true })))
                },
            ),
        )
        .fallback(
            |State(st): State<HostConn>, method: Method, uri: axum::http::Uri| async move {
                st.lock().unwrap().unserved.push(format!("{method} {uri}"));
                (StatusCode::NOT_FOUND, Json(json!({ "error": "not served" })))
            },
        )
        .with_state(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://127.0.0.1:{}", addr.port()), state)
}

async fn send_as(
    s: &TestState,
    ip: IpAddr,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = s.app.request(method, uri).with_ip(ip);
    if let Some(body) = body {
        req = req.json(&body);
    }
    let res = req.await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

#[test]
fn host_node_conn_register_list_held_session_and_access_revoke() {
    with_hosts(answer, async |s, agent, hosts| {
        let now = Utc::now();
        let (url, fake) =
            start_fake_host_conn(&hosts, "host-env-nick", "admin-tok-1", Some("old-gw-sid")).await;
        // Host node `nick` has `host = 127.0.0.1` so the local test listener matches its registered host address.
        db::insert_node("nick", "127.0.0.1", &[], now)
            .await
            .unwrap();
        db::access::set_address("nick", Some("10.44.0.6"))
            .await
            .unwrap();
        db::record_seal_key("nick", &agent.seal_key("nick"))
            .await
            .unwrap();
        crate::presence::test_seen("nick", "0.1.0", now)
            .await
            .unwrap();
        db::insert_node("polar", "10.44.0.8", &[], now)
            .await
            .unwrap();
        db::access::set_address("polar", Some("10.44.0.8"))
            .await
            .unwrap();
        db::access::add_grant("polar", SERVING_NODE, now)
            .await
            .unwrap();

        let nick_ip: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 6));
        let polar_ip: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 8));

        // Wrong host URL is rejected (no SSRF).
        let (status, _) = send_as(
            &s,
            nick_ip,
            Method::POST,
            "/api/v1/conn/environments",
            Some(json!({
                "environment_id": "host-env-nick",
                "label": "nick",
                "url": "http://10.44.0.99:3773",
                "admin_session": "admin-tok-1"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Only Hub authority makes a server the primary agent.
        let (status, body) = send_as(
            &s,
            nick_ip,
            Method::POST,
            "/api/v1/conn/environments",
            Some(json!({
                "environment_id": "host-env-nick",
                "label": "nick",
                "url": url,
                "admin_session": "admin-tok-1",
                "is_primary_agent": true
            })),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"]["code"], "node_access.required");
        assert!(cdb::node_env("nick").await.unwrap().is_none());
        db::access::add_grant("nick", SERVING_NODE, now)
            .await
            .unwrap();

        // Register `nick`'s host Conn Server as `nick`.
        let (status, body) = send_as(
            &s,
            nick_ip,
            Method::POST,
            "/api/v1/conn/environments",
            Some(json!({
                "environment_id": "host-env-nick",
                "label": "nick",
                "url": url,
                "admin_session": "admin-tok-1",
                "is_primary_agent": true
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["environment_id"], "host-env-nick");
        assert_eq!(body["data"]["is_primary_agent"], true);
        assert!(
            fake.lock()
                .unwrap()
                .revoked_session_ids
                .contains(&"old-gw-sid".to_owned()),
            "earlier Orbit Hub admin session must be revoked on register"
        );

        // Before `polar` has a direct grant to `nick`, `GET /nodes` hides `nick.conn` and `/session` returns 403.
        let (status, nodes) = send_as(&s, polar_ip, Method::GET, "/api/v1/nodes", None).await;
        assert_eq!(status, StatusCode::OK);
        let nick_row = nodes["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["name"] == "nick")
            .unwrap();
        assert!(
            nick_row["conn"].is_null(),
            "ungranted caller must not see conn: {nick_row}"
        );

        let (status, denied) = send_as(
            &s,
            polar_ip,
            Method::GET,
            "/api/v1/conn/environments/host-env-nick/session",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");
        assert_eq!(denied["error"]["code"], "node_access.required");

        // Grant `polar -> nick`. Now `GET /nodes` includes `nick.conn` and `/session` mints & caches a bearer.
        let (status, _) = call(&s, Method::PUT, "/api/v1/nodes/nick/access/polar", None).await;
        assert_eq!(status, StatusCode::OK);

        let (status, nodes) = send_as(&s, polar_ip, Method::GET, "/api/v1/nodes", None).await;
        assert_eq!(status, StatusCode::OK);
        let nick_row = nodes["data"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| n["name"] == "nick")
            .unwrap();
        assert_eq!(nick_row["conn"]["environment_id"], "host-env-nick");
        assert_eq!(nick_row["conn"]["url"], url);
        assert_eq!(nick_row["conn"]["is_primary_agent"], true);

        let (status, first) = send_as(
            &s,
            polar_ip,
            Method::GET,
            "/api/v1/conn/environments/host-env-nick/session",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let token = first["data"]["access_token"].as_str().unwrap().to_owned();
        assert!(token.starts_with("host-bearer-"), "{first}");
        assert_eq!(fake.lock().unwrap().held_sessions.len(), 1);
        // nick's Orbit Agent issued it, under the row's subject, sealed to the Hub; nothing minted over HTTP.
        let issued: Vec<Run> = agent
            .runs()
            .into_iter()
            .filter(|r| r.kind == action::CONN_HOST_SESSION_ISSUE)
            .collect();
        assert_eq!(issued.len(), 1);
        assert_eq!(issued[0].node, "nick");
        assert_eq!(issued[0].params["environment_id"], "host-env-nick");
        let row = cdb::open_node_held("nick", "polar").await.unwrap().unwrap();
        assert_eq!(row.status, cdb::status::HELD);
        assert_eq!(issued[0].params["subject"].as_str(), row.subject.as_deref());
        assert_eq!(issued[0].params["label"].as_str(), Some(row.label.as_str()));
        assert_eq!(row.session_id.as_deref(), Some("held-sid-1"));

        // Second call returns the cached held bearer without minting a second session.
        let (status, second) = send_as(
            &s,
            polar_ip,
            Method::GET,
            "/api/v1/conn/environments/host-env-nick/session",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(second["data"]["access_token"], token);
        assert_eq!(fake.lock().unwrap().held_sessions.len(), 1);

        // Removing `polar -> nick` access revokes the held session on the host Conn Server immediately.
        let (status, body) =
            call(&s, Method::DELETE, "/api/v1/nodes/nick/access/polar", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            fake.lock().unwrap().held_sessions.is_empty(),
            "host Conn Server session must be revoked when access is removed"
        );
        assert_no_http_mint(&fake);

        let (status, after) = send_as(
            &s,
            polar_ip,
            Method::GET,
            "/api/v1/conn/environments/host-env-nick/session",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{after}");

        // Unregister removes the record and logs out the Hub admin session.
        let (status, removed) = send_as(
            &s,
            nick_ip,
            Method::DELETE,
            "/api/v1/conn/environments/host-env-nick",
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        assert_eq!(removed["data"]["removed"], true);
        assert!(
            fake.lock()
                .unwrap()
                .logged_out_tokens
                .contains(&"admin-tok-1".to_owned()),
            "unregister must log out the Hub admin session"
        );
    });
}

#[test]
fn unregister_keeps_unrevoked_host_sessions_until_a_retry_revokes_them() {
    with_hosts(answer, async |s, agent, hosts| {
        let now = Utc::now();
        let (url, fake) = start_fake_host_conn(&hosts, "host-env-nick", "admin-tok-1", None).await;
        host_node(&agent, "nick", NICK).await;
        db::insert_node("polar", "10.44.0.8", &[], now)
            .await
            .unwrap();
        db::access::set_address("polar", Some("10.44.0.8"))
            .await
            .unwrap();
        db::access::add_grant("polar", "nick", now).await.unwrap();
        let nick_ip: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 6));
        let polar_ip: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 8));
        let (status, body) = send_as(
            &s,
            nick_ip,
            Method::POST,
            "/api/v1/conn/environments",
            Some(json!({
                "environment_id": "host-env-nick",
                "label": "nick",
                "url": url,
                "admin_session": "admin-tok-1"
            })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let session = "/api/v1/conn/environments/host-env-nick/session";
        let (status, body) = send_as(&s, polar_ip, Method::GET, session, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(fake.lock().unwrap().held_sessions.len(), 1);

        // The host Conn Server does not confirm the revocation.
        fake.lock().unwrap().fail_revoke = true;
        let environment = "/api/v1/conn/environments/host-env-nick";
        let (status, body) = send_as(&s, nick_ip, Method::DELETE, environment, None).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["error"]["code"], "conn.revoke_failed");
        assert!(
            cdb::node_env("nick").await.unwrap().is_some(),
            "the record that can revoke the session stays"
        );
        let pending = cdb::all_node_sessions_for_serving("nick").await.unwrap();
        assert_eq!(pending.len(), 1, "the unrevoked session stays tracked");
        assert_eq!(pending[0].status, cdb::status::REVOKING);
        assert!(pending[0].token.is_none());
        {
            let host = fake.lock().unwrap();
            assert_eq!(host.held_sessions.len(), 1);
            assert!(
                host.logged_out_tokens.is_empty(),
                "the admin session that revokes it stays logged in"
            );
        }

        // The repeat revokes the session, then removes the record and logs out.
        fake.lock().unwrap().fail_revoke = false;
        let (status, body) = send_as(&s, nick_ip, Method::DELETE, environment, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["removed"], true);
        assert!(cdb::node_env("nick").await.unwrap().is_none());
        assert!(
            cdb::all_node_sessions_for_serving("nick")
                .await
                .unwrap()
                .is_empty()
        );
        let host = fake.lock().unwrap();
        assert!(host.held_sessions.is_empty());
        assert_eq!(host.logged_out_tokens, ["admin-tok-1"]);
    });
}

const NICK: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 6));
const POLAR: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 8));
const MINI: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 9));

/// A host node whose registered host is the local listener's, so a fake Conn Server on it passes the URL check.
/// It is online with the agent's seal key, so its Orbit Agent takes orders.
async fn host_node(agent: &Agent, name: &str, ip: IpAddr) {
    let now = Utc::now();
    db::insert_node(name, "127.0.0.1", &[], now).await.unwrap();
    db::access::set_address(name, Some(&ip.to_string()))
        .await
        .unwrap();
    db::record_seal_key(name, &agent.seal_key(name))
        .await
        .unwrap();
    crate::presence::test_seen(name, "0.1.0", now)
        .await
        .unwrap();
}

async fn register_as(
    s: &TestState,
    ip: IpAddr,
    environment: &str,
    url: &str,
    admin: &str,
) -> (StatusCode, Value) {
    send_as(
        s,
        ip,
        Method::POST,
        "/api/v1/conn/environments",
        Some(json!({"environment_id": environment, "label": environment, "url": url, "admin_session": admin})),
    )
    .await
}

async fn hold_on(s: &TestState, ip: IpAddr, environment: &str) -> String {
    let (status, body) = send_as(
        s,
        ip,
        Method::GET,
        &format!("/api/v1/conn/environments/{environment}/session"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["data"]["access_token"].as_str().unwrap().to_owned()
}

/// Sets `ORBIT_HUB_LABEL` for this test process. The built-in label counts beside it, so no other test notices.
fn ensure_custom_registration_label() -> &'static str {
    const LABEL: &str = "Fleet Hub";
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        // SAFETY: set once, to one value, before the test that depends on it registers a server.
        unsafe { std::env::set_var("ORBIT_HUB_LABEL", LABEL) };
    });
    LABEL
}

/// An Orbit Agent renews the registration of the same environment with a new admin session: the superseded one stops
/// working, whatever label it was issued under, and every other session stays.
#[test]
fn a_renewed_registration_revokes_the_superseded_admin_sessions_only() {
    let custom = ensure_custom_registration_label();
    with_hosts(answer, async |s, agent, hosts| {
        let (url, fake) = start_fake_host_conn(&hosts, "env-nick", "admin-1", None).await;
        host_node(&agent, "nick", NICK).await;
        let (status, body) = register_as(&s, NICK, "env-nick", &url, "admin-1").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(fake.lock().unwrap().revoked_session_ids.is_empty());

        {
            let mut fake = fake.lock().unwrap();
            fake.admin_tokens
                .insert("admin-2".to_owned(), "admin-renewed".to_owned());
            let paired = HostSession {
                subject: "one-time-token".to_owned(),
                ..HostSession::cli("paired", "Orbit Hub")
            };
            fake.other_sessions = vec![
                HostSession::cli("prior-hub", "Orbit Hub"),
                HostSession::cli("prior-custom", custom),
                HostSession::cli("phone", "Phone"),
                HostSession::cli("other", "Orbit Other"),
                paired,
            ];
        }
        let (status, body) = register_as(&s, NICK, "env-nick", &url, "admin-2").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut fake = fake.lock().unwrap();
        fake.revoked_session_ids.sort();
        assert_eq!(
            fake.revoked_session_ids,
            ["admin-current", "prior-custom", "prior-hub"]
        );
        assert_eq!(
            fake.admin_tokens.keys().collect::<Vec<_>>(),
            ["admin-2"],
            "only the renewed bearer still works"
        );
        let kept: Vec<_> = fake.other_sessions.iter().map(|other| &*other.id).collect();
        assert_eq!(kept, ["phone", "other", "paired"]);
    });
}

#[test]
fn a_new_environment_id_revokes_the_replaced_servers_sessions_and_logs_it_out() {
    with_hosts(answer, async |s, agent, hosts| {
        let (old_url, old) = start_fake_host_conn(&hosts, "env-old", "admin-old", None).await;
        let (new_url, new) = start_fake_host_conn(&hosts, "env-new", "admin-new", None).await;
        host_node(&agent, "nick", NICK).await;
        host_node(&agent, "polar", POLAR).await;
        db::access::add_grant("polar", "nick", Utc::now())
            .await
            .unwrap();
        let (status, body) = register_as(&s, NICK, "env-old", &old_url, "admin-old").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        hold_on(&s, POLAR, "env-old").await;
        assert_eq!(old.lock().unwrap().held_sessions.len(), 1);

        // The old server does not confirm the revocation: the replacement waits, and nothing is forgotten.
        old.lock().unwrap().fail_revoke = true;
        let (status, body) = register_as(&s, NICK, "env-new", &new_url, "admin-new").await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["error"]["code"], "conn.revoke_failed");
        assert_eq!(
            cdb::node_env("nick").await.unwrap().unwrap().environment_id,
            "env-old"
        );
        assert_eq!(
            cdb::all_node_sessions_for_serving("nick")
                .await
                .unwrap()
                .len(),
            1
        );

        old.lock().unwrap().fail_revoke = false;
        let (status, body) = register_as(&s, NICK, "env-new", &new_url, "admin-new").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            cdb::node_env("nick").await.unwrap().unwrap().environment_id,
            "env-new"
        );
        assert!(
            cdb::all_node_sessions_for_serving("nick")
                .await
                .unwrap()
                .is_empty()
        );
        {
            let old = old.lock().unwrap();
            assert!(
                old.held_sessions.is_empty(),
                "the held bearer is revoked on the old server"
            );
            assert_eq!(old.logged_out_tokens, ["admin-old"]);
        }
        assert!(new.lock().unwrap().logged_out_tokens.is_empty());
        // The new server issues a new session.
        hold_on(&s, POLAR, "env-new").await;
        assert_eq!(new.lock().unwrap().held_sessions.len(), 1);
    });
}

#[test]
fn a_forced_unregister_needs_hub_authority_and_drops_a_dead_server() {
    with_hosts(answer, async |s, agent, hosts| {
        let (url, fake) = start_fake_host_conn(&hosts, "env-nick", "admin-nick", None).await;
        host_node(&agent, "nick", NICK).await;
        host_node(&agent, "polar", POLAR).await;
        db::access::add_grant("polar", "nick", Utc::now())
            .await
            .unwrap();
        let (status, body) = register_as(&s, NICK, "env-nick", &url, "admin-nick").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        hold_on(&s, POLAR, "env-nick").await;
        // The server is gone.
        fake.lock().unwrap().fail_revoke = true;
        let environment = "/api/v1/conn/environments/env-nick";

        let (status, body) = send_as(&s, NICK, Method::DELETE, environment, None).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let (status, body) = send_as(
            &s,
            NICK,
            Method::DELETE,
            environment,
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"]["code"], "node_access.required");
        let (status, body) = send_as(
            &s,
            NICK,
            Method::DELETE,
            environment,
            Some(json!({"force": "yes"})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(cdb::node_env("nick").await.unwrap().is_some());

        let (status, body) = call(
            &s,
            Method::DELETE,
            environment,
            Some(json!({"force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["removed"], true);
        assert!(cdb::node_env("nick").await.unwrap().is_none());
        assert!(
            cdb::all_node_sessions_for_serving("nick")
                .await
                .unwrap()
                .is_empty()
        );
        let (status, _) = send_as(
            &s,
            POLAR,
            Method::GET,
            "/api/v1/conn/environments/env-nick/session",
            None,
        )
        .await;
        // An unknown environment needs Hub authority, so polar learns nothing about it.
        assert_eq!(status, StatusCode::FORBIDDEN);
    });
}

#[test]
fn an_older_unregister_never_deletes_a_newer_registration() {
    with_hosts(answer, async |_s, agent, _hosts| {
        host_node(&agent, "nick", NICK).await;
        let now = Utc::now();
        cdb::upsert_node_env(
            "nick",
            "env-1",
            "nick",
            "http://127.0.0.1:1",
            "a",
            None,
            None,
            now,
        )
        .await
        .unwrap();
        cdb::upsert_node_env(
            "nick",
            "env-2",
            "nick",
            "http://127.0.0.1:1",
            "a",
            None,
            None,
            now,
        )
        .await
        .unwrap();
        assert!(!cdb::delete_node_env("nick", "env-1").await.unwrap());
        assert_eq!(
            cdb::node_env("nick").await.unwrap().unwrap().environment_id,
            "env-2"
        );
        assert!(cdb::delete_node_env("nick", "env-2").await.unwrap());
    });
}

const NICK_SESSION: &str = "/api/v1/conn/environments/env-nick/session";

/// nick (online) serves `env-nick`, installed as a fake host Conn Server, and polar has a direct grant to nick.
async fn polar_reads_nick(s: &TestState, agent: &Agent, hosts: &Hosts) -> HostConn {
    let (url, nick) = start_fake_host_conn(hosts, "env-nick", "admin-nick", None).await;
    host_node(agent, "nick", NICK).await;
    host_node(agent, "polar", POLAR).await;
    db::access::add_grant("polar", "nick", Utc::now())
        .await
        .unwrap();
    let (status, body) = register_as(s, NICK, "env-nick", &url, "admin-nick").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    nick
}

fn host_issues(agent: &Agent) -> Vec<Value> {
    of(&agent.runs(), action::CONN_HOST_SESSION_ISSUE)
}

#[test]
fn a_host_server_serving_another_environment_issues_nothing() {
    with_hosts(answer, async |s, agent, hosts| {
        let nick = polar_reads_nick(&s, &agent, &hosts).await;
        // The Conn Server installed on nick no longer serves the registered environment.
        hosts.lock().unwrap().remove("env-nick");
        let (status, body) = send_as(&s, POLAR, Method::GET, NICK_SESSION, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "conn.environment_unavailable");
        assert_eq!(host_issues(&agent).len(), 1);
        assert!(
            cdb::all_node_sessions_for_serving("nick")
                .await
                .unwrap()
                .is_empty(),
            "the refused row is revoked and forgotten"
        );
        assert!(nick.lock().unwrap().held_sessions.is_empty());

        // The same refusal from the CLI itself is `conn.session_failed`.
        hosts
            .lock()
            .unwrap()
            .insert("env-nick".into(), Arc::clone(&nick));
        nick.lock().unwrap().refuse_issue = Some("conn.session_failed");
        let (status, body) = send_as(&s, POLAR, Method::GET, NICK_SESSION, None).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["error"]["code"], "conn.session_failed");
        assert_no_http_mint(&nick);
    });
}

#[test]
fn an_offline_agent_refuses_without_recording_or_minting() {
    with_hosts(answer, async |s, agent, hosts| {
        let nick = polar_reads_nick(&s, &agent, &hosts).await;
        let token = hold_on(&s, POLAR, "env-nick").await;
        s.presence.forget("nick");
        // A held session is still read from the Hub.
        assert_eq!(hold_on(&s, POLAR, "env-nick").await, token);

        host_node(&agent, "mini", MINI).await;
        db::access::add_grant("mini", "nick", Utc::now())
            .await
            .unwrap();
        let (status, body) = send_as(&s, MINI, Method::GET, NICK_SESSION, None).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "conn.environment_unavailable");
        assert_eq!(host_issues(&agent).len(), 1, "no order went to nick");
        assert!(cdb::open_node_held("nick", "mini").await.unwrap().is_none());
        assert_eq!(nick.lock().unwrap().held_sessions.len(), 1);
        assert_no_http_mint(&nick);
    });
}

#[test]
fn concurrent_reads_issue_one_session() {
    with_hosts(answer, async |s, agent, hosts| {
        let nick = polar_reads_nick(&s, &agent, &hosts).await;
        let (first, second) = futures::join!(
            send_as(&s, POLAR, Method::GET, NICK_SESSION, None),
            send_as(&s, POLAR, Method::GET, NICK_SESSION, None),
        );
        assert_eq!(first.0, StatusCode::OK, "{}", first.1);
        assert_eq!(second.0, StatusCode::OK, "{}", second.1);
        assert_eq!(
            first.1["data"]["access_token"],
            second.1["data"]["access_token"]
        );
        assert_eq!(host_issues(&agent).len(), 1);
        assert_eq!(nick.lock().unwrap().held_sessions.len(), 1);
        assert_no_http_mint(&nick);
    });
}

/// An issue whose receipt is lost stays `issuing` under its subject; the next read issues again under that subject,
/// which drops the session the lost order issued, so none is left behind.
#[test]
fn a_lost_reply_is_recovered_under_the_same_subject() {
    with_hosts(answer, async |s, agent, hosts| {
        let nick = polar_reads_nick(&s, &agent, &hosts).await;
        agent.hold_kind(action::CONN_HOST_SESSION_ISSUE);
        let ((status, body), ()) =
            futures::join!(send_as(&s, POLAR, Method::GET, NICK_SESSION, None), async {
                agent.wait_for_held_receipt().await;
                let order = agent.runs().last().unwrap().order.clone();
                assert!(s.bus.lose_order_reply(&order));
            },);
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "conn.environment_unavailable");
        let row = cdb::open_node_held("nick", "polar").await.unwrap().unwrap();
        assert_eq!(row.status, cdb::status::ISSUING);
        let subject = row.subject.clone().unwrap();
        {
            let host = nick.lock().unwrap();
            assert_eq!(host.issued, std::slice::from_ref(&subject));
            assert_eq!(host.held_sessions.len(), 1, "the lost order issued one");
        }

        agent.hold(false);
        let token = hold_on(&s, POLAR, "env-nick").await;
        let issues = host_issues(&agent);
        assert_eq!(issues.len(), 2);
        assert_eq!(issues[1]["subject"], subject.as_str());
        assert_ne!(
            issues[0]["seal_to"], issues[1]["seal_to"],
            "each attempt seals to its own key"
        );
        let held = cdb::open_node_held("nick", "polar").await.unwrap().unwrap();
        assert_eq!((held.id, held.status.as_str()), (row.id, cdb::status::HELD));
        let host = nick.lock().unwrap();
        assert_eq!(
            host.held_sessions.len(),
            1,
            "the lost order's session is gone"
        );
        assert_eq!(host.held_sessions[0].token, token);
        assert_eq!(host.held_sessions[0].subject, subject);
        drop(host);
        assert_no_http_mint(&nick);
    });
}

/// Access removed while nick's Orbit Agent issues: the session never reaches polar and is revoked on nick's server.
#[test]
fn access_withdrawn_during_issue_revokes_the_new_session() {
    with_hosts(answer, async |s, agent, hosts| {
        let nick = polar_reads_nick(&s, &agent, &hosts).await;
        agent.hold_kind(action::CONN_HOST_SESSION_ISSUE);
        let ((status, body), (removed, _)) =
            futures::join!(send_as(&s, POLAR, Method::GET, NICK_SESSION, None), async {
                agent.wait_for_held_receipt().await;
                let order = agent.runs().last().unwrap().order.clone();
                let (removal, ()) = futures::join!(
                    call(&s, Method::DELETE, "/api/v1/nodes/nick/access/polar", None),
                    async {
                        // The removal marks the row before it waits for the issue to settle.
                        while cdb::open_node_held("nick", "polar")
                            .await
                            .unwrap()
                            .is_some()
                        {
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                        assert!(s.bus.release_order(&order));
                    },
                );
                removal
            },);
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"]["code"], "node_access.required");
        assert_eq!(removed, StatusCode::OK);
        assert!(
            nick.lock().unwrap().held_sessions.is_empty(),
            "the issued session is revoked on nick"
        );
        assert!(
            cdb::all_node_sessions_for_serving("nick")
                .await
                .unwrap()
                .is_empty()
        );
        assert_no_http_mint(&nick);
    });
}

/// nick serves a Conn Server polar holds a session on, and holds a session on mini's.
async fn nick_serves_polar_and_holds_on_mini(
    s: &TestState,
    agent: &Agent,
    hosts: &Hosts,
) -> (HostConn, HostConn) {
    let (nick_url, nick) = start_fake_host_conn(hosts, "env-nick", "admin-nick", None).await;
    let (mini_url, mini) = start_fake_host_conn(hosts, "env-mini", "admin-mini", None).await;
    host_node(agent, "nick", NICK).await;
    host_node(agent, "polar", POLAR).await;
    host_node(agent, "mini", MINI).await;
    let now = Utc::now();
    db::access::add_grant("polar", "nick", now).await.unwrap();
    db::access::add_grant("nick", "mini", now).await.unwrap();
    let (status, body) = register_as(s, NICK, "env-nick", &nick_url, "admin-nick").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = register_as(s, MINI, "env-mini", &mini_url, "admin-mini").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    hold_on(s, POLAR, "env-nick").await;
    hold_on(s, NICK, "env-mini").await;
    (nick, mini)
}

#[test]
fn an_offline_removal_skips_the_dead_nodes_own_server_and_revokes_its_sessions_elsewhere() {
    with_hosts(answer, async |s, agent, hosts| {
        let (nick, mini) = nick_serves_polar_and_holds_on_mini(&s, &agent, &hosts).await;
        // nick is dead: its own Conn Server answers nothing.
        nick.lock().unwrap().fail_revoke = true;
        let (status, body) = call(
            &s,
            Method::DELETE,
            "/api/v1/nodes/nick",
            Some(json!({"offline": true, "force": true})),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(db::get_node("nick").await.unwrap().is_none());
        assert!(
            mini.lock().unwrap().held_sessions.is_empty(),
            "nick's session on mini is revoked"
        );
        assert!(cdb::node_env("nick").await.unwrap().is_none());
        assert!(
            cdb::all_node_sessions_for_serving("nick")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            cdb::all_node_sessions_for_serving("mini")
                .await
                .unwrap()
                .is_empty()
        );
    });
}

#[test]
fn a_removal_whose_revocation_fails_releases_its_claim() {
    with_hosts(answer, async |s, agent, hosts| {
        let (_nick, mini) = nick_serves_polar_and_holds_on_mini(&s, &agent, &hosts).await;
        mini.lock().unwrap().fail_revoke = true;
        let removal = json!({"offline": true, "force": true});
        let (status, body) = call(
            &s,
            Method::DELETE,
            "/api/v1/nodes/nick",
            Some(removal.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_revoke_failures(
            &body,
            vec![failure(
                RevokeTargetKind::ConnHost,
                "mini",
                None,
                RevokeFailureCode::Rejected,
            )],
            &["admin-mini", "unavailable", "127.0.0.1"],
        );
        assert!(db::get_node("nick").await.unwrap().is_some());
        assert!(!db::node_removal::claimed("nick").await.unwrap());

        mini.lock().unwrap().fail_revoke = false;
        let (status, body) = call(&s, Method::DELETE, "/api/v1/nodes/nick", Some(removal)).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let done = finished(&s, body["data"]["id"].as_str().unwrap()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
        assert!(mini.lock().unwrap().held_sessions.is_empty());
    });
}

/// One removal whose host and Instance targets both fail names each, and only those: the revoked sibling Instance is
/// not named, stays revoked and is never revoked again; the failed ones stay `revoking` without a token, and a repeat
/// names only what is still left.
#[test]
fn a_removal_names_each_failed_host_and_instance_target_and_retries_only_those() {
    with_hosts(revoke_fails_by_subject, async |s, agent, hosts| {
        let (_nick, mini) = nick_serves_polar_and_holds_on_mini(&s, &agent, &hosts).await;
        let unavailable = fleet(&agent).await;
        let active = orbit_hub_test_support::instance_on(
            "sabre",
            "other",
            "laravel-app",
            idb::status::ACTIVE,
        )
        .await;
        let now = Utc::now();
        db::access::add_grant("nick", "sabre", now).await.unwrap();
        for (instance, subject) in [
            (unavailable, "orbit-held-conn.revocation_failed"),
            (active, "orbit-held-active"),
        ] {
            let held = cdb::insert_issuing(instance, "nick", subject, now)
                .await
                .unwrap();
            cdb::set_held(
                held,
                "34b47148-e42d-4eb9-ba80-136a207be51f",
                "fixture-token",
                now,
            )
            .await
            .unwrap();
        }
        mini.lock().unwrap().fail_revoke = true;
        let removal = json!({"offline": true, "force": true});

        let (status, body) = call(
            &s,
            Method::DELETE,
            "/api/v1/nodes/nick",
            Some(removal.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        let instance_failure = failure(
            RevokeTargetKind::ConnInstance,
            "sabre",
            Some(unavailable),
            RevokeFailureCode::Rejected,
        );
        assert_revoke_failures(
            &body,
            vec![
                failure(
                    RevokeTargetKind::ConnHost,
                    "mini",
                    None,
                    RevokeFailureCode::Rejected,
                ),
                instance_failure.clone(),
            ],
            &[
                "fixture-token",
                "admin-mini",
                "admin-nick",
                UPSTREAM_BODY,
                "127.0.0.1",
            ],
        );
        assert!(!db::node_removal::claimed("nick").await.unwrap());
        assert!(cdb::revoking(active, "nick").await.unwrap().is_empty());
        let pending = cdb::revoking(unavailable, "nick").await.unwrap();
        assert_eq!(pending.len(), 1);
        assert!(pending[0].token.is_none());
        assert_eq!(mini.lock().unwrap().held_sessions.len(), 1);

        // The host answers again; the Instance still refuses. Only it is named, and the revoked sibling is
        // not revoked a second time.
        mini.lock().unwrap().fail_revoke = false;
        let (status, body) = call(&s, Method::DELETE, "/api/v1/nodes/nick", Some(removal)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_revoke_failures(
            &body,
            vec![instance_failure],
            &["fixture-token", "admin-mini"],
        );
        assert!(mini.lock().unwrap().held_sessions.is_empty());
        let revoked_active = of(&agent.runs(), action::CONN_SESSION_REVOKE)
            .iter()
            .filter(|run| run["subjects"][0] == "orbit-held-active")
            .count();
        assert_eq!(revoked_active, 1);
    });
}
