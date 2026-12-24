//! The definitions read and write `contracts/conn-session.json`'s answers byte for byte as JSON values.
#![allow(clippy::expect_used, reason = "test fixtures")]

use orbit_hub_shared_operations::{
    ErrorCode, HeldSession, OperationStatus, Reply, conn_environment_session as session,
    operation_show as show,
};
use serde_json::Value;

const FIXTURE: &str = include_str!("../../conn-session.json");

fn fixture(key: &str) -> (u16, Value) {
    let all: Value = serde_json::from_str(FIXTURE).expect("conn-session.json is JSON");
    let entry = &all[key];
    let status = entry["status"].as_u64().expect("status") as u16;
    (status, entry["answer"].clone())
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("JSON")
}

#[test]
fn session_answers_keep_their_shape() {
    for key in ["held", "pending"] {
        let (status, answer) = fixture(key);
        let Ok(Reply::Answer(decoded)) = session::Answer::decode(status, &bytes(&answer)) else {
            panic!("{key} decodes as an answer");
        };
        assert_eq!(decoded.status(), status, "{key}");
        assert_eq!(
            decoded.to_body(),
            answer,
            "{key}: nulls kept, no field added"
        );
    }
    let (_, held) = fixture("held");
    let Ok(Reply::Answer(session::Answer::Held(s))) = session::Answer::decode(200, &bytes(&held))
    else {
        panic!("held");
    };
    assert_eq!(
        session::Answer::Held(s.clone()).headers(),
        [session::NO_STORE]
    );
    let debug = format!("{s:?}");
    assert!(
        !debug.contains("fixture-token") && debug.contains("[REDACTED]"),
        "{debug}"
    );
    let (_, pending) = fixture("pending");
    let Ok(Reply::Answer(p)) = session::Answer::decode(202, &bytes(&pending)) else {
        panic!("pending");
    };
    assert!(p.headers().is_empty(), "only the held session is no-store");
}

#[test]
fn session_refusals_keep_their_status_and_code() {
    let cases: [(&str, ErrorCode); 4] = [
        ("session_pending", session::SESSION_PENDING),
        ("environment_unavailable", session::ENVIRONMENT_UNAVAILABLE),
        ("admin_session_expired", session::ADMIN_SESSION_EXPIRED),
        ("session_failed", session::SESSION_FAILED),
    ];
    for (key, expected) in cases {
        let (status, answer) = fixture(key);
        match session::Answer::decode(status, &bytes(&answer)) {
            Ok(Reply::Refusal(code, body)) => {
                assert_eq!(*code, expected, "{key}");
                assert_eq!(serde_json::to_value(&body).expect("JSON"), answer, "{key}");
            }
            other => panic!("{key}: {other:?}"),
        }
    }
}

#[test]
fn undocumented_answers_are_refused() {
    let (_, failed) = fixture("session_failed");
    let err = session::Answer::decode(500, &bytes(&failed)).expect_err("500");
    assert_eq!(err.to_string(), "undocumented status 500");
    // The unregister route's 502 code is not this route's.
    let (_, revoke) = fixture("unregister_revoke_failed");
    let err = session::Answer::decode(502, &bytes(&revoke)).expect_err("revoke_failed");
    assert_eq!(
        err.to_string(),
        "undocumented code conn.revoke_failed for status 502"
    );
    // A required nullable field must be present.
    let (_, mut held) = fixture("held");
    held["data"]
        .as_object_mut()
        .expect("object")
        .remove("expires_at");
    let err = session::Answer::decode(200, &bytes(&held)).expect_err("missing expires_at");
    assert!(
        err.to_string().contains("missing field `expires_at`"),
        "{err}"
    );
}

#[test]
fn operation_show_answers_keep_their_shape() {
    for (key, status) in [
        ("succeeded", OperationStatus::Succeeded),
        ("failed", OperationStatus::Failed),
    ] {
        let (code, answer) = fixture(key);
        let Ok(Reply::Answer(op)) = show::decode(code, &bytes(&answer)) else {
            panic!("{key} decodes");
        };
        assert_eq!(op.status, status, "{key}");
        assert_eq!(
            op.progress.as_deref(),
            Some(&[][..]),
            "{key}: progress kept"
        );
        assert_eq!(
            serde_json::json!({ "data": op }),
            answer,
            "{key}: nulls kept, no field added"
        );
    }
    let (_, failed) = fixture("failed");
    let Ok(Reply::Answer(op)) = show::decode(200, &bytes(&failed)) else {
        panic!("failed");
    };
    assert_eq!(op.error_code.as_deref(), Some("conn.environment_asleep"));
    let refusal = br#"{"error":{"code":"node_access.required","message":"Node access is required.","details":{"consumer_node":{"name":"phone"},"serving_node":{"name":"dev"}}}}"#;
    let Ok(Reply::Refusal(code, body)) = show::decode(403, refusal) else {
        panic!("403");
    };
    assert_eq!(*code, orbit_hub_shared_operations::NODE_ACCESS_REQUIRED);
    assert!(body.error.details.is_some(), "details kept");
}

#[test]
fn a_held_session_without_expiry_writes_null() {
    let s = HeldSession {
        environment_id: "env".into(),
        url: "http://10.0.0.1:3800".into(),
        token_type: orbit_hub_shared_operations::TokenType::Bearer,
        access_token: "t".into(),
        expires_at: None,
    };
    let v = serde_json::to_value(&s).expect("JSON");
    assert_eq!(v["expires_at"], Value::Null);
    assert_eq!(v["token_type"], "Bearer");
}

/// `operation:show` answers of `node.action` Operations whose input or result is not an object, as
/// the Gateway writes them (`operation_show_answers_the_shared_node_action_fixtures` in
/// `orbit-gateway-core`): the shared definition reads them and writes them back unchanged.
#[test]
fn operation_show_reads_every_stored_shape() {
    let all: Value = serde_json::from_str(include_str!("operation-show-node-action.json"))
        .expect("operation-show-node-action.json is JSON");
    for key in ["teardown", "scalar_input"] {
        let answer = &all[key]["answer"];
        let Ok(Reply::Answer(op)) = show::decode(200, &bytes(answer)) else {
            panic!("{key} decodes");
        };
        assert_eq!(
            serde_json::json!({ "data": op }),
            *answer,
            "{key}: nulls kept, no field added"
        );
    }
    let teardown = &all["teardown"]["answer"];
    let Ok(Reply::Answer(op)) = show::decode(200, &bytes(teardown)) else {
        panic!("teardown");
    };
    assert!(op.result.is_array(), "an array result");
    assert_eq!(
        op.progress.as_deref().map(|p| p[0].state.as_str()),
        Some("paused"),
        "a state the contract does not list is kept"
    );
    // The fields stay required: absent, they are not read as null.
    for field in ["input", "result"] {
        let mut missing = teardown.clone();
        missing["data"].as_object_mut().expect("data").remove(field);
        let err = show::decode(200, &bytes(&missing)).expect_err(field);
        assert!(
            err.to_string()
                .contains(&format!("missing field `{field}`")),
            "{err}"
        );
    }
    // An unknown Operation status still fails.
    let mut paused = teardown.clone();
    paused["data"]["status"] = serde_json::json!("paused");
    assert!(show::decode(200, &bytes(&paused)).is_err(), "closed status");
}
