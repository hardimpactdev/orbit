//! The pin holds, every operation of the release 2214 list is generated or marked unsupported,
//! and generated operations build requests and decode the Gateway's answers.

use conn_gateway_api::ops::{
    ConnEnvironmentSession, ConnEnvironmentSessionSuccess, ConnEnvironmentUnregister, ConnMe,
    ConnMeProfile, ConnProfileCreate, ConnProfileList, ConnProfileSettingsPatch,
    ConnProfileSettingsShow, OPERATION_IDS, OperationShow, RealtimeAuth, RealtimeShow,
    UNSUPPORTED_OPERATION_IDS,
};
use conn_gateway_api::{AuthKind, DecodeError, GatewayOperation, Method, OPENAPI_SHA256, types};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// The 46 operations `operations.txt` listed at release 2214 (nckrtl/conn#227). None may leave
/// without a decision: each is generated or marked unsupported with its reason.
const RELEASE_2214: [&str; 46] = [
    "conn-environment-cleanup",
    "conn-environment-list",
    "conn-environment-register",
    "conn-environment-renew",
    "conn-environment-session",
    "conn-environment-unregister",
    "conn-instance-create",
    "conn-instance-destroy",
    "conn-instance-name-check",
    "conn-instance-work",
    "conn-managed-ack",
    "conn-managed-authority",
    "conn-managed-broadcasting-auth",
    "conn-managed-introspect",
    "conn-managed-realtime",
    "conn-managed-token-create",
    "conn-me",
    "conn-me-profile",
    "conn-pairing-create",
    "conn-pairing-list",
    "conn-pairing-revoke",
    "conn-pairing-show",
    "conn-profile-create",
    "conn-profile-list",
    "conn-profile-settings-patch",
    "conn-profile-settings-show",
    "conn-profile-settings-update",
    "conn-project-branches",
    "conn-project-list",
    "conn-realtime-show",
    "conn-reservation-create",
    "conn-reservation-finalize",
    "conn-reservation-release",
    "conn-reservation-show",
    "conn-task-list",
    "conn-task-show",
    "conn-thread-list",
    "conn-thread-record",
    "instance-complete",
    "instance-wake",
    "operation-cancel",
    "operation-show",
    "project-list",
    "realtime-auth",
    "realtime-show",
    "task-insights",
];

fn read(name: &str) -> String {
    std::fs::read_to_string(format!("{ROOT}/{name}")).expect("crate file")
}

/// `key = "value"` from `openapi.source`.
fn source(key: &str) -> String {
    read("openapi.source")
        .lines()
        .find_map(|line| {
            let (name, value) = line.split('#').next()?.split_once('=')?;
            (name.trim() == key).then(|| value.trim().trim_matches('"').to_owned())
        })
        .expect("openapi.source names the key")
}

/// A fixture from the monorepo's `contracts/`, which Orbit's tests assert against its handlers too.
fn contract(name: &str) -> Value {
    let text = std::fs::read_to_string(format!("{ROOT}/../../../../../contracts/{name}"))
        .unwrap_or_else(|error| panic!("contracts/{name}: {error}"));
    serde_json::from_str(&text).expect("the contract is JSON")
}

fn conn_me_contract() -> Value {
    contract("conn-me.json")
}

fn bytes(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("encodes")
}

/// Decodes `answer` with `O` and encodes it again: equal to the answer when no field is lost or retyped.
/// Written without naming fields, so it compiles whatever types the generator produced.
fn round_trip<O>(status: u16, answer: &Value) -> Result<Value, DecodeError>
where
    O: GatewayOperation,
    O::Success: Serialize,
{
    let decoded = O::decode_success(status, &bytes(answer))?;
    Ok(serde_json::to_value(decoded).expect("re-encodes"))
}

#[test]
fn digest_matches_orbits_document() {
    let document = format!("{ROOT}/{}", source("document"));
    assert!(
        document.ends_with("/../../../../../docs/openapi.json"),
        "the pin is Orbit's docs/openapi.json, not a copy: {document}"
    );
    let bytes = std::fs::read(&document).expect("docs/openapi.json");
    let digest: String = Sha256::digest(&bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        source("sha256"),
        digest,
        "docs/openapi.json changed: review it, pin it and regenerate"
    );
    assert_eq!(digest, OPENAPI_SHA256, "src/ was generated from the pin");
}

#[test]
fn every_release_2214_operation_is_generated_or_unsupported() {
    let mut decided: Vec<&str> = OPERATION_IDS.to_vec();
    decided.extend(UNSUPPORTED_OPERATION_IDS.iter().map(|(id, _)| *id));
    decided.sort_unstable();
    assert_eq!(
        decided, RELEASE_2214,
        "no operation is dropped or added silently"
    );
    assert_eq!(
        (OPERATION_IDS.len(), UNSUPPORTED_OPERATION_IDS.len()),
        (16, 30),
        "generated and unsupported"
    );
    for (id, reason) in UNSUPPORTED_OPERATION_IDS {
        assert!(!reason.is_empty(), "{id} says why");
    }
    let gaps: Vec<&str> = UNSUPPORTED_OPERATION_IDS
        .iter()
        .filter(|(_, reason)| reason.starts_with("GAP:"))
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(
        gaps,
        [
            "conn-managed-ack",
            "conn-managed-authority",
            "conn-managed-introspect",
            "conn-managed-realtime",
            "conn-pairing-create",
        ],
        "Conn code still calls these; CONTRACT.md lists them"
    );
}

#[test]
fn builds_requests() {
    let op = OperationShow {
        id: "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81".to_owned(),
    };
    assert_eq!(OperationShow::METHOD, Method::Get, "method");
    assert_eq!(
        OperationShow::PATH_TEMPLATE,
        "/api/v1/operations/{id}",
        "template"
    );
    assert_eq!(
        op.path_and_query(),
        "/api/v1/operations/9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81",
        "path"
    );
    assert!(op.body().is_none(), "a GET sends no body");
    assert_eq!(ConnMe.path(), "/api/v1/conn/me", "no parameters");

    let session = ConnEnvironmentSession {
        environment: "env 1/x".to_owned(),
    };
    assert_eq!(
        session.path(),
        "/api/v1/conn/environments/env%201%2Fx/session",
        "encoded"
    );

    let bind = ConnMeProfile {
        body: types::ConnMeProfileRequest {
            profile_id: 1,
            node: None,
        },
    };
    assert_eq!(ConnMeProfile::METHOD, Method::Put, "bind method");
    assert_eq!(
        serde_json::to_value(bind.body()).expect("body encodes"),
        json!({"profile_id": 1}),
        "the body OrbitProfileClient::bind_profile sends"
    );
}

#[test]
fn every_route_authenticates_the_wireguard_peer() {
    // Orbit's document declares no bearer scheme for these routes. Permissions are the Gateway's.
    for auth in [
        ConnMe::AUTH,
        ConnMeProfile::AUTH,
        ConnEnvironmentSession::AUTH,
        OperationShow::AUTH,
        RealtimeAuth::AUTH,
        RealtimeShow::AUTH,
    ] {
        assert_eq!(auth, AuthKind::WireGuardPeer, "peer");
    }
}

#[test]
fn conn_me_get_decodes_the_unbound_contract() {
    let unbound = &conn_me_contract()["unbound"];
    match round_trip::<ConnMe>(200, unbound) {
        Ok(decoded) => assert_eq!(&decoded, unbound, "ConnMe keeps every unbound field"),
        Err(error) => {
            panic!("CONTRACT conn-me unbound: ConnMe refused contracts/conn-me.json: {error}")
        }
    }
}

/// `GET /api/v1/conn/me` for a bound node, decoded with `ConnMe`, the type generated for that route.
/// `contracts/check-gateway-api.sh` step 4b expects exactly this test to fail, with this message, when the
/// document retypes the GET profile's fields.
#[test]
fn conn_me_get_decodes_the_bound_contract() {
    let bound = &conn_me_contract()["bound"];
    match round_trip::<ConnMe>(200, bound) {
        Ok(decoded) => assert_eq!(&decoded, bound, "ConnMe keeps every bound field"),
        Err(error) => {
            panic!("CONTRACT conn-me bound: ConnMe refused contracts/conn-me.json: {error}")
        }
    }
}

/// `PUT /api/v1/conn/me/profile` answers the same bound node; unbound shares the type.
#[test]
fn conn_me_profile_put_decodes_the_bound_and_unbound_contract() {
    let contract = conn_me_contract();
    for case in ["bound", "unbound"] {
        match round_trip::<ConnMeProfile>(200, &contract[case]) {
            Ok(decoded) => assert_eq!(
                decoded, contract[case],
                "ConnMeProfile keeps every {case} field"
            ),
            Err(error) => panic!(
                "CONTRACT conn-me-profile {case}: ConnMeProfile refused contracts/conn-me.json: {error}"
            ),
        }
    }
}

/// Both generated types refuse answers that break the contract. The broken values are wrong for any scalar
/// type, so this test does not depend on how the document types a field.
#[test]
fn conn_me_types_refuse_broken_contract_answers() {
    for pointer in [
        "/bound/data/name",
        "/bound/data/profile/id",
        "/bound/data/profile/name",
        "/bound/data/profile/settings_version",
        "/bound/data/profile/updated_at",
    ] {
        let mut contract = conn_me_contract();
        *contract.pointer_mut(pointer).expect("fixture field") = json!({});
        let body = bytes(&contract["bound"]);
        assert!(
            matches!(
                ConnMe::decode_success(200, &body),
                Err(DecodeError::Json { status: 200, .. })
            ),
            "ConnMe: {pointer} breaks the contract"
        );
        assert!(
            matches!(
                ConnMeProfile::decode_success(200, &body),
                Err(DecodeError::Json { status: 200, .. })
            ),
            "ConnMeProfile: {pointer} breaks the contract"
        );
    }
    let mut missing = conn_me_contract();
    missing["unbound"]["data"]
        .as_object_mut()
        .expect("data")
        .remove("profile");
    let body = bytes(&missing["unbound"]);
    assert!(
        ConnMe::decode_success(200, &body).is_err()
            && ConnMeProfile::decode_success(200, &body).is_err(),
        "profile is required, null when unbound"
    );
}

/// `contracts/conn-profiles.json`: the requests Conn sends encode as the fixture's, and Orbit's answers decode.
#[test]
fn profile_operations_decode_the_shared_contract() {
    let contract = contract("conn-profiles.json");
    let status = |case: &str| {
        u16::try_from(contract[case]["status"].as_u64().expect("status")).expect("u16")
    };

    let create: types::ConnProfileCreateRequest =
        serde_json::from_value(contract["create"]["request"].clone()).expect("create request");
    assert_eq!(
        serde_json::to_value(&create).expect("encodes"),
        contract["create"]["request"],
        "create request"
    );
    let created =
        ConnProfileCreate::decode_success(status("create"), &bytes(&contract["create"]["answer"]))
            .expect("CONTRACT conn-profile-create");
    assert_eq!(
        serde_json::to_value(created).expect("re-encodes"),
        contract["create"]["answer"],
        "create keeps every field"
    );
    let listed =
        ConnProfileList::decode_success(status("list"), &bytes(&contract["list"]["answer"]))
            .expect("CONTRACT conn-profile-list");
    assert_eq!(
        serde_json::to_value(listed).expect("re-encodes"),
        contract["list"]["answer"],
        "list keeps every field"
    );

    let shown = ConnProfileSettingsShow::decode_success(
        status("settings_show"),
        &bytes(&contract["settings_show"]["answer"]),
    )
    .expect("CONTRACT conn-profile-settings-show")
    .data;
    let expected = &contract["settings_show"]["answer"]["data"];
    assert_eq!(
        (shown.profile_id, shown.version, shown.settings.as_ref()),
        (Some(1), Some(1), Some(&expected["settings"])),
        "settings show"
    );

    let patch: types::ConnProfileSettingsPatchRequest =
        serde_json::from_value(contract["settings_patch"]["request"].clone())
            .expect("patch request");
    assert_eq!(
        serde_json::to_value(&patch).expect("encodes"),
        contract["settings_patch"]["request"],
        "patch request"
    );
    let patched = ConnProfileSettingsPatch::decode_success(
        status("settings_patch"),
        &bytes(&contract["settings_patch"]["answer"]),
    )
    .expect("CONTRACT conn-profile-settings-patch")
    .data;
    assert_eq!(
        serde_json::to_value(patched).expect("re-encodes"),
        contract["settings_patch"]["answer"]["data"],
        "patch keeps every field"
    );

    let conflict = ConnProfileSettingsPatch::decode_error(
        status("settings_conflict"),
        &bytes(&contract["settings_conflict"]["answer"]),
    )
    .expect("CONTRACT conn-profile-settings-patch 409");
    assert_eq!(
        conflict.error.code, "conn.settings_version_conflict",
        "conflict"
    );
    assert_eq!(
        Value::Object(conflict.error.details),
        contract["settings_conflict"]["answer"]["error"]["details"],
        "conflict details"
    );
}

/// `contracts/realtime-auth.json`: the replay request Conn sends, and the grants and refusals Orbit answers.
#[test]
fn realtime_auth_asks_for_replay_and_decodes_the_grant() {
    let contract = contract("realtime-auth.json");
    let status = |case: &str| {
        u16::try_from(contract[case]["status"].as_u64().expect("status")).expect("u16")
    };
    let ask = RealtimeAuth {
        body: Some(types::RealtimeAuthRequest {
            profile: Some(1),
            replay: Some(types::RealtimeAuthRequestReplay { after: Some(41) }),
        }),
    };
    assert_eq!(RealtimeAuth::PATH_TEMPLATE, "/api/v1/realtime/auth", "path");
    assert_eq!(
        serde_json::to_value(ask.body()).expect("body encodes"),
        contract["replay_request"],
        "request"
    );
    assert!(
        serde_json::from_value::<types::RealtimeAuthRequestReplay>(json!({"before": 1})).is_err(),
        "the replay request takes `after` only"
    );

    for case in ["replay_grant", "grant"] {
        let answer = &contract[case]["answer"];
        let decoded = RealtimeAuth::decode_success(status(case), &bytes(answer))
            .unwrap_or_else(|error| panic!("CONTRACT realtime-auth {case}: {error}"));
        assert_eq!(
            serde_json::to_value(&decoded).expect("re-encodes"),
            *answer,
            "{case} keeps every field"
        );
    }

    for case in ["cursor_unavailable", "replay_unavailable"] {
        let answer = &contract[case]["answer"];
        let error = RealtimeAuth::decode_error(status(case), &bytes(answer))
            .unwrap_or_else(|error| panic!("CONTRACT realtime-auth {case}: {error}"));
        assert_eq!(
            error.error.code,
            answer["error"]["code"].as_str().expect("code"),
            "{case}"
        );
    }
    let stale = bytes(&contract["cursor_unavailable"]["answer"]);
    assert!(
        matches!(
            RealtimeAuth::decode_error(500, &stale),
            Err(DecodeError::UnexpectedStatus(500))
        ),
        "an undocumented error status is refused"
    );
    assert!(
        matches!(
            RealtimeAuth::decode_success(204, b""),
            Err(DecodeError::UnexpectedStatus(204))
        ),
        "an undocumented status is refused"
    );
}

/// `contracts/conn-session.json`: the held session and the `conn.session_hold` Operation decode and re-encode
/// without losing a field, `error_code` included.
#[test]
fn conn_environment_session_decodes_the_held_and_operation_contract() {
    let contract = contract("conn-session.json");
    let status = |case: &str| {
        u16::try_from(contract[case]["status"].as_u64().expect("status")).expect("u16")
    };
    let answer = |case: &str| bytes(&contract[case]["answer"]);

    match ConnEnvironmentSession::decode_success(status("held"), &answer("held")) {
        Ok(ConnEnvironmentSessionSuccess::Status200(held)) => assert_eq!(
            serde_json::to_value(held).expect("re-encodes"),
            contract["held"]["answer"],
            "held keeps every field"
        ),
        other => panic!("CONTRACT conn-environment-session held: {other:?}"),
    }
    match ConnEnvironmentSession::decode_success(status("pending"), &answer("pending")) {
        Ok(ConnEnvironmentSessionSuccess::Status202(pending)) => assert_eq!(
            serde_json::to_value(pending).expect("re-encodes"),
            contract["pending"]["answer"],
            "pending keeps every field"
        ),
        other => panic!("CONTRACT conn-environment-session pending: {other:?}"),
    }
    for case in ["succeeded", "failed"] {
        let shown = OperationShow::decode_success(status(case), &answer(case))
            .unwrap_or_else(|error| panic!("CONTRACT operation-show {case}: {error}"));
        assert!(shown.data.progress.is_empty(), "{case}: no phases reported");
        // The generated type leaves an empty optional `progress` out when it encodes.
        let mut expected = contract[case]["answer"].clone();
        expected["data"]
            .as_object_mut()
            .expect("data")
            .remove("progress");
        assert_eq!(
            serde_json::to_value(&shown).expect("re-encodes"),
            expected,
            "{case} keeps every field"
        );
    }
    let failed = OperationShow::decode_success(status("failed"), &answer("failed"))
        .expect("CONTRACT operation-show failed");
    assert_eq!(
        failed.data.error_code.as_deref(),
        Some("conn.environment_asleep"),
        "a failed Operation carries its code"
    );
}

/// Every documented failure of `conn-environment-session` and `conn-environment-unregister` decodes as
/// `ErrorResponse` with the fixture's code; an undocumented status is refused. `contracts/check-gateway-api.sh`
/// step 5d expects exactly this test to fail, on `session_failed`, when the document drops the session's 502.
#[test]
fn conn_environment_session_decodes_every_documented_failure() {
    let contract = contract("conn-session.json");
    let decoded = |case: &str, error: Result<types::ErrorResponse, DecodeError>| {
        let error = error
            .unwrap_or_else(|error| panic!("CONTRACT conn-environment-session {case}: {error}"));
        assert_eq!(
            error.error.code,
            contract[case]["answer"]["error"]["code"]
                .as_str()
                .expect("code"),
            "{case}"
        );
    };
    let status = |case: &str| {
        u16::try_from(contract[case]["status"].as_u64().expect("status")).expect("u16")
    };
    for case in [
        "session_pending",
        "environment_unavailable",
        "admin_session_expired",
        "session_failed",
    ] {
        decoded(
            case,
            ConnEnvironmentSession::decode_error(status(case), &bytes(&contract[case]["answer"])),
        );
    }
    for case in ["unregister_session_pending", "unregister_revoke_failed"] {
        decoded(
            case,
            ConnEnvironmentUnregister::decode_error(
                status(case),
                &bytes(&contract[case]["answer"]),
            ),
        );
    }
    let failed = bytes(&contract["session_failed"]["answer"]);
    for status in [500, 503] {
        assert!(
            matches!(
                ConnEnvironmentSession::decode_error(status, &failed),
                Err(DecodeError::UnexpectedStatus(s)) if s == status
            ),
            "{status} is not documented"
        );
    }
    assert!(
        matches!(
            ConnEnvironmentSession::decode_success(409, &failed),
            Err(DecodeError::UnexpectedStatus(409))
        ),
        "an error status is not a success"
    );
}

#[test]
fn realtime_show_decodes_the_discovery_answer() {
    let answer = br#"{"data":{"url":null,"subject":"orbit.events.>",
        "subjects":{"fleet":"orbit.events.>","profile":"orbit.profiles.1.>"},
        "auth_endpoint":"/api/v1/realtime/auth","events":["instance.updated"]}}"#;
    let decoded = RealtimeShow::decode_success(200, answer).expect("discovery decodes");
    assert!(decoded.data.url.is_none(), "no WSS URL configured");
    assert_eq!(decoded.data.subject, "orbit.events.>", "fleet subject");
}
