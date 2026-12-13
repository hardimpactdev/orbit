//! The exchange the legacy Gateway (orbit-php at 47c0ccc0) publishes and grants, replayed against
//! this crate. Every value comes from that revision's own tests (`tests/fixtures`).
#![allow(clippy::unwrap_used, reason = "test fixtures")]

use orbit_target_notices::{
    AuthorityRevokedNotice, EnvironmentId, OPEN_PAYLOAD, PULL_PAYLOAD, REQUEST_TIMEOUT,
    TARGET_NOTICES_FILTER, confirm_open, consumer_name, decode_notice, open_subject, pull_subject,
    request_inbox, target_revoked, target_user,
};
use serde_json::Value;

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/orbit-php-47c0ccc0.json")).unwrap()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn env(case: &Value) -> (EnvironmentId, u64) {
    (
        text(&case["environment_id"]).parse().unwrap(),
        case["generation"].as_u64().unwrap(),
    )
}

/// The Gateway's scope check (`EngineBus.php`): `orbit.conn.target.<64 hex>.<positive>.revoked`.
fn gateway_accepts_scope(scope: &str) -> bool {
    let Some(rest) = scope.strip_prefix("orbit.conn.target.") else {
        return false;
    };
    let Some(rest) = rest.strip_suffix(".revoked") else {
        return false;
    };
    let Some((digest, generation)) = rest.split_once('.') else {
        return false;
    };
    digest.len() == 64
        && digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        && generation.bytes().all(|b| b.is_ascii_digit())
        && !generation.is_empty()
        && !generation.starts_with('0')
}

#[test]
fn published_notices_decode_and_encode_byte_for_byte() {
    for case in fixture()["published"].as_array().unwrap() {
        let (environment, generation) = env(case);
        let subject = target_revoked(&environment, generation);
        assert_eq!(subject, text(&case["subject"]));
        assert!(subject.starts_with(TARGET_NOTICES_FILTER.trim_end_matches('>')));
        assert!(gateway_accepts_scope(&subject));
        let payload = text(&case["payload"]);
        let notice = decode_notice(payload.as_bytes(), &environment, generation).unwrap();
        assert_eq!(serde_json::to_string(&notice).unwrap(), payload);
        // The same notice is refused one generation later: notices are fenced.
        assert!(decode_notice(payload.as_bytes(), &environment, generation + 1).is_err());
    }
}

#[test]
fn subjects_match_the_source_vectors() {
    for case in fixture()["subjects"].as_array().unwrap() {
        let (environment, generation) = env(case);
        assert_eq!(
            target_revoked(&environment, generation),
            text(&case["subject"])
        );
    }
}

#[test]
fn the_client_stays_inside_its_grant() {
    let fixture = fixture();
    let grant = &fixture["grant"];
    let (environment, generation) = env(grant);
    assert_eq!(target_user(&environment, generation), text(&grant["user"]));
    let name = consumer_name(
        text(&grant["server_id"]),
        grant["client_id"].as_u64().unwrap(),
    );
    assert_eq!(name, text(&grant["name"]));

    let publish: Vec<&str> = grant["publish_allow"]
        .as_array()
        .unwrap()
        .iter()
        .map(text)
        .collect();
    let scope = target_revoked(&environment, generation);
    assert!(publish.contains(&open_subject(&name, &scope).as_str()));
    assert!(publish.contains(&pull_subject(&name).as_str()));

    let subscribe = text(&grant["subscribe_allow"][0]);
    let inbox = request_inbox(&name, "_INBOX.n0nce");
    assert!(inbox.starts_with(subscribe.trim_end_matches('>')));

    confirm_open(text(&grant["open_reply"]).as_bytes(), &name).unwrap();
    assert!(confirm_open(text(&grant["open_reply"]).as_bytes(), "conn-t-NSERVER-38").is_err());
}

#[test]
fn request_payloads_and_timeout_are_unchanged() {
    let fixture = fixture();
    let client = &fixture["client"];
    assert_eq!(OPEN_PAYLOAD, text(&client["open_payload"]));
    assert_eq!(PULL_PAYLOAD, text(&client["pull_payload"]));
    assert_eq!(
        REQUEST_TIMEOUT.as_secs(),
        client["request_timeout_secs"].as_u64().unwrap()
    );
}

#[test]
fn a_notice_round_trips_as_the_source_test_wrote_it() {
    let wire = serde_json::json!({"environment_id": "lab", "generation": 2, "revision": 7, "edge_ids": [11, 12]});
    let notice: AuthorityRevokedNotice = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(serde_json::to_value(notice).unwrap(), wire);
}
