//! `instance:wake` and `conn:me` read and write their fixtures byte for byte as JSON values:
//! `tests/instance-wake.json` (synthetic) and `contracts/conn-me.json` (shared with the Gateway's
//! and Conn's tests).
#![allow(clippy::expect_used, reason = "test fixtures")]

use orbit_gateway_operations::{
    Access, Auth, BoundProfile, ConnMe, EXTENSION_DISABLED, ErrorCode, IDEMPOTENCY_CONFLICT,
    Location, Method, OPERATIONS, OperationStatus, Reply, VALIDATION_FAILED, conn_me,
    instance_wake as wake,
};
use serde_json::{Value, json};

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("JSON")
}

fn wake_fixture(key: &str) -> (u16, Value) {
    let all: Value =
        serde_json::from_str(include_str!("instance-wake.json")).expect("instance-wake.json");
    let entry = &all[key];
    let status = entry["status"].as_u64().expect("status") as u16;
    (status, entry["answer"].clone())
}

fn me_fixture(key: &str) -> Value {
    let all: Value =
        serde_json::from_str(include_str!("../../conn-me.json")).expect("conn-me.json");
    all[key].clone()
}

#[test]
fn both_are_published_operations() {
    let ids: Vec<&str> = OPERATIONS.iter().map(|op| op.operation_id).collect();
    assert_eq!(
        ids,
        [
            "conn-environment-session",
            "operation-show",
            "instance-wake",
            "conn-me",
            "instance-resolve",
            "project-destination-resolve",
            "remote-control-token"
        ]
    );
    assert_eq!(
        (wake::OPERATION.method, wake::OPERATION.route()),
        (Method::Post, "/instances/{instance}/wake")
    );
    assert_eq!(wake::OPERATION.name, "instance:wake");
    assert_eq!(
        wake::OPERATION.auth,
        Auth {
            access: Access::ServingNodeGrant,
            http_only: false
        },
        "an MCP tool"
    );
    let params: Vec<(&str, Location)> = wake::OPERATION
        .parameters
        .iter()
        .map(|p| (p.name(), p.location()))
        .collect();
    assert_eq!(
        params,
        [
            ("instance", Location::Path),
            ("Idempotency-Key", Location::Header)
        ]
    );
    assert_eq!(
        (conn_me::OPERATION.method, conn_me::OPERATION.route()),
        (Method::Get, "/conn/me")
    );
    assert_eq!(conn_me::OPERATION.name, "conn:me");
    assert_eq!(
        conn_me::OPERATION.auth,
        Auth {
            access: Access::AnyNodeGrant,
            http_only: false
        },
        "an MCP tool"
    );
    assert!(conn_me::OPERATION.parameters.is_empty());
}

#[test]
fn wake_answers_the_running_operation() {
    let (status, answer) = wake_fixture("accepted");
    let Ok(Reply::Answer(op)) = wake::decode(status, &bytes(&answer)) else {
        panic!("accepted decodes");
    };
    assert_eq!(op.kind, "instance.wake");
    assert_eq!(op.status, OperationStatus::Running);
    assert_eq!(op.progress, None, "a 202 carries no progress");
    assert_eq!(wake::to_body(&op), answer, "nulls kept, no field added");
    // 200 is not this route's answer: a wake always starts an Operation.
    assert_eq!(
        wake::decode(200, &bytes(&answer))
            .expect_err("200")
            .to_string(),
        "undocumented status 200"
    );
}

#[test]
fn wake_refusals_keep_their_status_and_code() {
    let cases: [(&str, ErrorCode); 5] = [
        ("lifecycle_busy", wake::LIFECYCLE_BUSY),
        ("lifecycle_conflict", wake::LIFECYCLE_CONFLICT),
        ("release_unavailable", wake::RELEASE_UNAVAILABLE),
        ("idempotency_conflict", IDEMPOTENCY_CONFLICT),
        ("invalid_key", VALIDATION_FAILED),
    ];
    for (key, expected) in cases {
        let (status, answer) = wake_fixture(key);
        match wake::decode(status, &bytes(&answer)) {
            Ok(Reply::Refusal(code, body)) => {
                assert_eq!(*code, expected, "{key}");
                assert_eq!(serde_json::to_value(&body).expect("JSON"), answer, "{key}");
            }
            other => panic!("{key}: {other:?}"),
        }
    }
    let not_found = json!({ "error": { "code": "not_found", "message": "No Instance matches this identifier." } });
    assert!(matches!(
        wake::decode(404, &bytes(&not_found)),
        Ok(Reply::Refusal(&orbit_gateway_operations::NOT_FOUND, _))
    ));
    // The extension switch is not this core route's refusal.
    let disabled = json!({ "error": { "code": "extension.disabled", "message": "off" } });
    assert_eq!(
        wake::decode(409, &bytes(&disabled))
            .expect_err("unlisted code")
            .to_string(),
        "undocumented code extension.disabled for status 409"
    );
}

#[test]
fn conn_me_reads_the_shared_fixture() {
    let unbound = me_fixture("unbound");
    let Ok(Reply::Answer(me)) = conn_me::decode(200, &bytes(&unbound)) else {
        panic!("unbound decodes");
    };
    assert_eq!(
        me,
        ConnMe {
            name: "phone".into(),
            profile: None
        }
    );
    assert_eq!(conn_me::to_body(&me), unbound, "profile written as null");

    let bound = me_fixture("bound");
    let Ok(Reply::Answer(me)) = conn_me::decode(200, &bytes(&bound)) else {
        panic!("bound decodes");
    };
    assert_eq!(
        me.profile,
        Some(BoundProfile {
            id: 1,
            name: "home".into(),
            settings_version: 1,
            updated_at: "2026-12-01T09:30:00+00:00".into(),
        })
    );
    assert_eq!(conn_me::to_body(&me), bound, "no field added");
}

#[test]
fn conn_me_refuses_broken_answers() {
    // `profile` is required, `null` included.
    let mut missing = me_fixture("unbound");
    missing["data"]
        .as_object_mut()
        .expect("data")
        .remove("profile");
    let err = conn_me::decode(200, &bytes(&missing)).expect_err("missing profile");
    assert!(err.to_string().contains("missing field `profile`"), "{err}");
    // Retyped profile fields fail.
    let mut retyped = me_fixture("bound");
    retyped["data"]["profile"]["settings_version"] = json!("1");
    assert!(
        conn_me::decode(200, &bytes(&retyped)).is_err(),
        "string version"
    );
    let mut retyped = me_fixture("bound");
    retyped["data"]["profile"]["updated_at"] = json!(1);
    assert!(
        conn_me::decode(200, &bytes(&retyped)).is_err(),
        "integer time"
    );
    // The extension switch and admission are this route's refusals.
    let disabled = json!({ "error": { "code": "extension.disabled", "message": "The conn extension is disabled." } });
    let Ok(Reply::Refusal(code, _)) = conn_me::decode(409, &bytes(&disabled)) else {
        panic!("409");
    };
    assert_eq!(*code, EXTENSION_DISABLED);
    let unknown = json!({ "error": { "code": "peer.identity_unknown", "message": "m" } });
    assert!(matches!(
        conn_me::decode(403, &bytes(&unknown)),
        Ok(Reply::Refusal(
            &orbit_gateway_operations::PEER_IDENTITY_UNKNOWN,
            _
        ))
    ));
    assert_eq!(
        conn_me::decode(404, &bytes(&unknown))
            .expect_err("404")
            .to_string(),
        "undocumented status 404"
    );
}
