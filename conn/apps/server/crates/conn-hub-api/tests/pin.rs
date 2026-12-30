//! Every operation of the release 2214 list is generated, defined in Rust
//! (`contract`) or marked unsupported, generated operations build requests and decode the
//! Hub's answers, and the Rust definitions Conn adopted decode the shared session fixture.

use conn_hub_api::contract;
use conn_hub_api::ops::{
    CONTRACT_OPERATION_IDS, ConnEnvironmentUnregister, ConnMeProfile, ConnProfileCreate,
    ConnProfileList, ConnProfileSettingsPatch, ConnProfileSettingsShow, DevicesNodeToken,
    OPERATION_IDS, OperationCancel, ProjectList, RealtimeAuth, RealtimeShow,
    RemoteControlNodeToken, RemoteControlToken, TaskInsights, UNSUPPORTED_OPERATION_IDS,
};
use conn_hub_api::{AuthKind, DecodeError, HubOperation, Method, types};
use orbit_hub_shared_operations::{
    ErrorCode, OperationStatus, Reply, conn_environment_session as session, conn_me,
    instance_wake as wake, operation_show as show,
};
use serde::Serialize;
use serde_json::{Value, json};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// The 46 operations `operations.txt` listed at release 2214 (nckrtl/conn#227), with the method
/// and path each had then: a frozen regression fixture, apart from today's coverage. None may
/// leave without a decision: each is generated, read with its Rust definition (`contract`), or
/// marked unsupported with its reason.
const RELEASE_2214: &str = include_str!("release-2214.txt");

/// `(id, method, path)` for each fixture line; `#` starts a comment.
fn release_2214() -> Vec<(&'static str, &'static str, &'static str)> {
    RELEASE_2214
        .lines()
        .map(|line| line.split('#').next().unwrap_or_default())
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            assert_eq!(
                words.len(),
                3,
                "release-2214.txt: <id> <method> <path>: {line:?}"
            );
            (words[0], words[1], words[2])
        })
        .collect()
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
    O: HubOperation,
    O::Success: Serialize,
{
    let decoded = O::decode_success(status, &bytes(answer))?;
    Ok(serde_json::to_value(decoded).expect("re-encodes"))
}

#[test]
fn task_insights_decodes_with_and_without_deploy_and_maintenance_fields() {
    let mut summary = json!({
        "tasks": 4, "completed": 4, "merged": 3, "tokens": null, "tokens_per_merged_pr": null,
        "lead_time_ms": null, "delivery_time_ms": null, "deploy_wait_ms": null,
        "pr_merge_wait_ms": null, "pr_first_pass": null, "wasted_share": null, "review_rounds": null
    });
    let mut project = json!({
        "project_id": 7, "throughput": {"completed": 4, "failed": 0, "merged": 3},
        "cycle_time_seconds": {"samples": 0, "p50": null, "p90": null, "p95": null},
        "review_rounds": 0, "failure_causes": {}
    });
    let report = |numbers: &Value, project: &Value| {
        let mut day = numbers.clone();
        day["date"] = json!("2026-12-20");
        json!({"data": {
            "period": "7d", "from": "2026-12-14T00:00:00Z", "to": "2026-12-21T00:00:00Z",
            "current": numbers, "previous": numbers, "daily": [day], "hourly": [],
            "weekly": [], "projects": [project], "breakdowns": {"model": []}
        }})
    };
    let older = report(&summary, &project);
    assert_eq!(
        round_trip::<TaskInsights>(200, &older).expect("decode older report"),
        older
    );
    summary["failed_deploys"] = json!(2);
    summary["settled_deploys"] = json!(3);
    summary["failed_deploy_share"] = json!(2.0 / 3.0);
    summary["maintenance_tasks"] = json!(1);
    summary["maintenance_share"] = json!(0.25);
    summary["pr_review_wait_ms"] = json!(180_000);
    summary["pr_ready_to_enqueue_ms"] = json!(3_000);
    summary["pr_queue_wait_ms"] = json!(540_000);
    summary["unblocked_queue_wait_ms"] = json!(40_000);
    summary["blocked_by_wait_ms"] = json!(0);
    project["unblocked_queue_wait_seconds"] =
        json!({"samples": 1, "p50": 40.0, "p90": 40.0, "p95": 40.0});
    project["blocked_by_wait_seconds"] = json!({"samples": 1, "p50": 0.0, "p90": 0.0, "p95": 0.0});
    let mut measured = report(&summary, &project);
    measured["data"]["interventions"] = json!([{
        "project_id": 7, "manual_tasks": 2, "untouched_tasks": 1, "untouched_share": 0.5,
        "by_kind": {"step_override": 1}
    }]);
    assert_eq!(
        round_trip::<TaskInsights>(200, &measured).expect("decode measured report"),
        measured
    );
}

#[test]
fn task_insights_round_trips_short_periods_with_minute_timestamps() {
    let summary = json!({
        "tasks": 0, "completed": 0, "merged": 0, "tokens": null, "tokens_per_merged_pr": null,
        "lead_time_ms": null, "delivery_time_ms": null, "deploy_wait_ms": null,
        "pr_merge_wait_ms": null, "pr_first_pass": null, "wasted_share": null, "review_rounds": null
    });
    for (period, from, second) in [
        ("1h", "2026-12-12T09:30:00Z", "2026-12-12T09:35:00Z"),
        ("3h", "2026-12-12T07:30:00Z", "2026-12-12T07:45:00Z"),
        ("6h", "2026-12-12T04:30:00Z", "2026-12-12T04:45:00Z"),
        ("12h", "2026-12-11T22:30:00Z", "2026-12-11T23:00:00Z"),
    ] {
        let bucket = |start: &str| {
            let mut bucket = summary.clone();
            bucket["hour"] = json!(start);
            bucket
        };
        let answer = json!({"data": {
            "period": period, "from": from, "to": "2026-12-12T10:30:00Z",
            "current": summary, "previous": summary, "daily": [],
            "hourly": [bucket(from), bucket(second)],
            "weekly": [], "projects": [], "breakdowns": {"model": []}
        }});
        assert_eq!(
            round_trip::<TaskInsights>(200, &answer).expect("decode a short period"),
            answer
        );
        let request = TaskInsights {
            period: Some(period.to_owned()),
            project_id: Some(7),
        };
        assert_eq!(
            request.query(),
            [
                ("period", period.to_owned()),
                ("project_id", "7".to_owned())
            ]
        );
    }
    assert!("2h".parse::<types::TaskInsightsPeriod>().is_err());
}

#[test]
fn egress_allow_project_list_preserves_order_and_external_domains() {
    let answer = json!({
        "data": [{
            "id": 1, "name": "Shop", "slug": "shop", "code": "SHP", "type": "generic",
            "repository_url": null, "source_access": "github_app", "default_branch": null,
            "root": null, "node": null, "instructions": null, "mail": "mailpit",
            "icon": null, "icon_revision": 0, "app_bundle_ids": [],
            "egress_allow_domains": ["api.github.com", "*.githubusercontent.com"],
            "external_domains": ["shop.example.com"],
            "created_at": "2026-12-21T00:00:00Z", "updated_at": "2026-12-21T00:00:00Z"
        }],
        "meta": {"next_cursor": null}
    });
    let decoded = round_trip::<ProjectList>(200, &answer).expect("decode a page of Projects");
    assert_eq!(
        decoded, answer,
        "project-list must retain both domain lists"
    );
}

#[test]
fn every_release_2214_operation_is_generated_or_unsupported() {
    let mut decided: Vec<&str> = OPERATION_IDS.to_vec();
    decided.extend(CONTRACT_OPERATION_IDS);
    decided.extend(UNSUPPORTED_OPERATION_IDS.iter().map(|(id, _)| *id));
    decided.sort_unstable();
    let release = release_2214();
    let ids: Vec<&str> = release.iter().map(|(id, _, _)| *id).collect();
    assert_eq!(ids.len(), 46, "release 2214 listed 46 operations");
    assert!(
        ids.windows(2).all(|pair| pair[0] < pair[1]),
        "release-2214.txt is sorted, each id once"
    );
    for (id, method, path) in &release {
        assert!(
            ["GET", "POST", "PUT", "PATCH", "DELETE"].contains(method)
                && path.starts_with("/api/v1/"),
            "{id}: {method} {path}"
        );
    }
    // Current consumers added after the frozen release.
    let mut expected = ids;
    expected.push("devices-node-token");
    expected.push("remote-control-node-token");
    expected.push("remote-control-token");
    expected.sort_unstable();
    assert_eq!(
        decided, expected,
        "no operation is dropped, added or listed twice silently"
    );
    assert_eq!(
        (
            OPERATION_IDS.len(),
            CONTRACT_OPERATION_IDS.len(),
            UNSUPPORTED_OPERATION_IDS.len()
        ),
        (15, 4, 30),
        "generated, Rust contract and unsupported"
    );
    assert_eq!(
        CONTRACT_OPERATION_IDS,
        [
            session::OPERATION.operation_id,
            conn_me::OPERATION.operation_id,
            wake::OPERATION.operation_id,
            show::OPERATION.operation_id,
        ],
        "the held-session read's two operations, the wake and the node read are the Rust definitions"
    );
    for id in CONTRACT_OPERATION_IDS {
        assert!(
            orbit_hub_shared_operations::OPERATIONS
                .iter()
                .any(|op| op.operation_id == *id),
            "{id} is defined in orbit-hub-shared-operations"
        );
    }
    for (id, reason) in UNSUPPORTED_OPERATION_IDS {
        assert!(!reason.is_empty(), "{id} says why");
    }
    let gaps: Vec<&str> = UNSUPPORTED_OPERATION_IDS
        .iter()
        .filter(|(_, reason)| reason.starts_with("GAP:"))
        .map(|(id, _)| *id)
        .collect();
    assert!(
        gaps.is_empty(),
        "no Conn code calls an unserved operation: {gaps:?}"
    );
    let retired: Vec<&str> = UNSUPPORTED_OPERATION_IDS
        .iter()
        .filter(|(_, reason)| reason.starts_with("RETIRED:"))
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(
        retired,
        [
            "conn-managed-ack",
            "conn-managed-authority",
            "conn-managed-introspect",
            "conn-managed-realtime",
            "conn-pairing-create",
            "conn-pairing-show",
            "conn-thread-record",
        ],
        "Conn code no longer calls these (2B-7 removed environment link-orbit, 2D-3 managed mode, \
         2D-7 thread title uploads)"
    );
}

#[test]
fn builds_requests() {
    let op = OperationCancel {
        operation: "9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81".to_owned(),
    };
    assert_eq!(OperationCancel::METHOD, Method::Post, "method");
    assert_eq!(
        OperationCancel::PATH_TEMPLATE,
        "/api/v1/operations/{operation}/cancel",
        "template"
    );
    assert_eq!(
        op.path_and_query(),
        "/api/v1/operations/9d6b1e5c-4a3f-4a1b-9f0e-6d2c3f5a7b81/cancel",
        "path"
    );
    assert_eq!(
        (
            contract::method(&conn_me::OPERATION),
            contract::path(&conn_me::OPERATION, &[]).as_deref()
        ),
        (Method::Get, Some("/api/v1/conn/me")),
        "no parameters"
    );
    assert_eq!(
        (
            contract::method(&wake::OPERATION),
            contract::path(&wake::OPERATION, &["42"]).as_deref()
        ),
        (Method::Post, Some("/api/v1/instances/42/wake")),
        "the Instance fills the path; the optional Idempotency-Key is a header"
    );

    let unregister = ConnEnvironmentUnregister {
        environment: "env 1/x".to_owned(),
        body: None,
    };
    assert_eq!(
        unregister.path(),
        "/api/v1/conn/environments/env%201%2Fx",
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
    // Orbit's document declares no bearer scheme for these routes. Permissions are the Hub's.
    for auth in [
        contract::auth(&conn_me::OPERATION),
        contract::auth(&wake::OPERATION),
        ConnMeProfile::AUTH,
        OperationCancel::AUTH,
        RealtimeAuth::AUTH,
        RealtimeShow::AUTH,
        DevicesNodeToken::AUTH,
        RemoteControlNodeToken::AUTH,
        RemoteControlToken::AUTH,
    ] {
        assert_eq!(auth, AuthKind::WireGuardPeer, "peer");
    }
}

/// Decodes `GET /api/v1/conn/me`'s answer with its Rust definition (`conn_me`) and encodes it again.
fn conn_me_round_trip(answer: &Value) -> Result<Value, String> {
    match conn_me::decode(200, &bytes(answer)) {
        Ok(Reply::Answer(me)) => Ok(conn_me::to_body(&me)),
        Ok(Reply::Refusal(code, _)) => Err(format!("a refusal {}", code.code)),
        Err(error) => Err(error.to_string()),
    }
}

/// `GET /api/v1/conn/me` for an unbound node, decoded with its Rust definition.
#[test]
fn conn_me_get_decodes_the_unbound_contract() {
    let unbound = &conn_me_contract()["unbound"];
    match conn_me_round_trip(unbound) {
        Ok(decoded) => assert_eq!(&decoded, unbound, "conn_me keeps every unbound field"),
        Err(error) => {
            panic!("CONTRACT conn-me unbound: conn_me refused contracts/conn-me.json: {error}")
        }
    }
}

/// `GET /api/v1/conn/me` for a bound node, decoded with its Rust definition. The document's GET
/// schema is exported from the same wire type, so `tests/contract.rs`
/// (`published_conn_me_schema_matches_the_rust_wire_type`) catches a retyped document.
#[test]
fn conn_me_get_decodes_the_bound_contract() {
    let bound = &conn_me_contract()["bound"];
    match conn_me_round_trip(bound) {
        Ok(decoded) => assert_eq!(&decoded, bound, "conn_me keeps every bound field"),
        Err(error) => {
            panic!("CONTRACT conn-me bound: conn_me refused contracts/conn-me.json: {error}")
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

/// The Rust definition and the generated PUT type refuse answers that break the contract. The broken values are wrong for any scalar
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
                conn_me::decode(200, &body),
                Err(orbit_hub_shared_operations::DecodeError::Body(200, _))
            ),
            "conn_me: {pointer} breaks the contract"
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
        conn_me::decode(200, &body).is_err() && ConnMeProfile::decode_success(200, &body).is_err(),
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

/// `contracts/conn-session.json`: the held session and the `conn.session_hold` Operation decode with
/// the Rust definitions and re-encode without losing a field, `error_code` and `progress` included.
#[test]
fn conn_environment_session_decodes_the_held_and_operation_contract() {
    let contract = contract("conn-session.json");
    let status = |case: &str| {
        u16::try_from(contract[case]["status"].as_u64().expect("status")).expect("u16")
    };
    let answer = |case: &str| bytes(&contract[case]["answer"]);

    for case in ["held", "pending"] {
        match session::Answer::decode(status(case), &answer(case)) {
            Ok(Reply::Answer(decoded)) => {
                assert_eq!(decoded.status(), status(case), "{case} status");
                assert_eq!(
                    decoded.to_body(),
                    contract[case]["answer"],
                    "{case} keeps every field"
                );
            }
            other => panic!("CONTRACT conn-environment-session {case}: {other:?}"),
        }
    }
    for case in ["succeeded", "failed"] {
        let shown = match show::decode(status(case), &answer(case)) {
            Ok(Reply::Answer(shown)) => shown,
            other => panic!("CONTRACT operation-show {case}: {other:?}"),
        };
        assert_eq!(
            shown.progress.as_deref(),
            Some(&[][..]),
            "{case}: no phases reported"
        );
        assert_eq!(
            json!({ "data": shown }),
            contract[case]["answer"],
            "{case} keeps every field"
        );
    }
    let Ok(Reply::Answer(failed)) = show::decode(status("failed"), &answer("failed")) else {
        panic!("CONTRACT operation-show failed");
    };
    assert_eq!(failed.status, OperationStatus::Failed, "failed");
    assert_eq!(
        failed.error_code.as_deref(),
        Some("conn.environment_asleep"),
        "a failed Operation carries its code"
    );
}

/// Every documented failure of `conn-environment-session` decodes with its Rust definition as the
/// listed code, and `conn-environment-unregister`'s with the generated `ErrorResponse`; an
/// undocumented status is refused. This checks the Rust decoder, not the document:
/// `tests/contract.rs` compares the document with the definition. A definition without the
/// session's 502 fails here with `CONTRACT conn-environment-session session_failed: undocumented
/// status 502`.
#[test]
fn conn_environment_session_decodes_every_documented_failure() {
    let contract = contract("conn-session.json");
    let status = |case: &str| {
        u16::try_from(contract[case]["status"].as_u64().expect("status")).expect("u16")
    };
    let cases: [(&str, ErrorCode); 4] = [
        ("session_pending", session::SESSION_PENDING),
        ("environment_unavailable", session::ENVIRONMENT_UNAVAILABLE),
        ("admin_session_expired", session::ADMIN_SESSION_EXPIRED),
        ("session_failed", session::SESSION_FAILED),
    ];
    for (case, expected) in cases {
        let answer = &contract[case]["answer"];
        match session::Answer::decode(status(case), &bytes(answer)) {
            Ok(Reply::Refusal(code, body)) => {
                assert_eq!(*code, expected, "{case}");
                assert_eq!(
                    (code.status, code.code),
                    (
                        status(case),
                        answer["error"]["code"].as_str().expect("code")
                    ),
                    "{case}: the fixture's status and code"
                );
                assert_eq!(body.error.code, code.code, "{case}");
            }
            Ok(Reply::Answer(answer)) => {
                panic!(
                    "CONTRACT conn-environment-session {case}: a success {}",
                    answer.status()
                )
            }
            Err(error) => panic!("CONTRACT conn-environment-session {case}: {error}"),
        }
    }
    for case in ["unregister_session_pending", "unregister_revoke_failed"] {
        let error = ConnEnvironmentUnregister::decode_error(
            status(case),
            &bytes(&contract[case]["answer"]),
        )
        .unwrap_or_else(|error| panic!("CONTRACT conn-environment-unregister {case}: {error}"));
        assert_eq!(
            error.error.code,
            contract[case]["answer"]["error"]["code"]
                .as_str()
                .expect("code"),
            "{case}"
        );
    }
    let failed = bytes(&contract["session_failed"]["answer"]);
    for status in [500, 503] {
        assert!(
            matches!(
                session::Answer::decode(status, &failed),
                Err(orbit_hub_shared_operations::DecodeError::UndocumentedStatus(s)) if s == status
            ),
            "{status} is not documented"
        );
    }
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

/// `contracts/hub-shared-operations/tests/instance-wake.json` (synthetic): the running `instance.wake`
/// Operation decodes with its Rust definition without losing a field, every documented `409` and
/// `422` keeps its code, and an undocumented status, code or `200` is refused, never read as a wake.
#[test]
fn instance_wake_decodes_the_running_operation_and_its_refusals() {
    let text = std::fs::read_to_string(format!(
        "{ROOT}/../../../../../contracts/hub-shared-operations/tests/instance-wake.json"
    ))
    .expect("instance-wake.json");
    let fixture: Value = serde_json::from_str(&text).expect("the fixture is JSON");
    let status =
        |case: &str| u16::try_from(fixture[case]["status"].as_u64().expect("status")).expect("u16");
    let answer = |case: &str| bytes(&fixture[case]["answer"]);

    match wake::decode(status("accepted"), &answer("accepted")) {
        Ok(Reply::Answer(op)) => {
            assert_eq!(op.status, OperationStatus::Running, "running");
            assert_eq!(
                wake::to_body(&op),
                fixture["accepted"]["answer"],
                "the Operation keeps every field"
            );
        }
        other => panic!("CONTRACT instance-wake accepted: {other:?}"),
    }
    let cases: [(&str, ErrorCode); 5] = [
        ("lifecycle_busy", wake::LIFECYCLE_BUSY),
        ("lifecycle_conflict", wake::LIFECYCLE_CONFLICT),
        ("release_unavailable", wake::RELEASE_UNAVAILABLE),
        (
            "idempotency_conflict",
            orbit_hub_shared_operations::IDEMPOTENCY_CONFLICT,
        ),
        (
            "invalid_key",
            orbit_hub_shared_operations::VALIDATION_FAILED,
        ),
    ];
    for (case, expected) in cases {
        match wake::decode(status(case), &answer(case)) {
            Ok(Reply::Refusal(code, body)) => {
                assert_eq!(*code, expected, "{case}");
                assert_eq!(body.error.code, code.code, "{case}");
            }
            other => panic!("CONTRACT instance-wake {case}: {other:?}"),
        }
    }
    let mut unlisted = fixture["lifecycle_busy"]["answer"].clone();
    unlisted["error"]["code"] = json!("instance.some_future_code");
    assert!(
        matches!(
            wake::decode(409, &bytes(&unlisted)),
            Err(orbit_hub_shared_operations::DecodeError::UndocumentedCode(
                409,
                _
            ))
        ),
        "an unlisted code is not one of the definition's"
    );
    for status in [200, 500, 503] {
        assert!(
            matches!(
                wake::decode(status, &answer("accepted")),
                Err(orbit_hub_shared_operations::DecodeError::UndocumentedStatus(s)) if s == status
            ),
            "{status} is not documented"
        );
    }
}
