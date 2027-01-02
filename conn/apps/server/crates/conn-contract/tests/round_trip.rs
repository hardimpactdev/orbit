//! Decodes contract payloads into the generated types, encodes them again and compares the JSON.
//!
//! - `fixtures/sampled.jsonl`: values sampled from every root schema with Effect's `Arbitrary` and
//!   encoded with the real JSON codec; hand-owned since upstream `05e3674636`.
//! - `CONN_CONTRACT_REAL_PAYLOADS=<file>`: real payloads in the same `[{key, value}]` form. They
//!   hold user data, so they are never committed.

mod registry;

use serde_json::Value;

#[derive(serde::Deserialize)]
struct Fixture {
    key: String,
    value: Value,
}

/// JSON equality where `1` equals `1.0`: JavaScript has one number type, serde has three.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x.as_f64() == y.as_f64(),
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, v)| y.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

fn check(fixtures: Vec<Fixture>) -> (usize, Vec<String>) {
    let mut failures = Vec::new();
    let mut passed = 0;
    for Fixture { key, value } in fixtures {
        match registry::round_trip(&key, value.clone()) {
            None => failures.push(format!("{key}: no generated type")),
            Some(Err(e)) => failures.push(format!("{key}: decode failed: {e}\n  input: {value}")),
            Some(Ok(out)) if !same(&out, &value) => {
                failures.push(format!("{key}: JSON changed\n  in:  {value}\n  out: {out}"))
            }
            Some(Ok(_)) => passed += 1,
        }
    }
    (passed, failures)
}

fn report(name: &str, (passed, failures): (usize, Vec<String>)) {
    eprintln!("{name}: {passed} round-tripped, {} failed", failures.len());
    if !failures.is_empty() {
        let shown: Vec<_> = failures
            .iter()
            .take(20)
            .map(|f| f.chars().take(2000).collect::<String>())
            .collect();
        panic!(
            "{} of {} failed:\n{}",
            failures.len(),
            passed + failures.len(),
            shown.join("\n")
        );
    }
}

fn sampled() -> Vec<Fixture> {
    include_str!("fixtures/sampled.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid fixture"))
        .collect()
}

#[test]
fn sampled_payloads_round_trip() {
    let fixtures = sampled();
    assert!(fixtures.len() > 2000, "fixtures shrank: {}", fixtures.len());
    report("sampled", check(fixtures));
}

#[test]
fn every_stream_item_kind_and_command_has_a_fixture() {
    let fixtures = sampled();
    let tags = |key: &str, field: &str| -> std::collections::BTreeSet<String> {
        fixtures
            .iter()
            .filter(|f| f.key == key)
            .filter_map(|f| f.value.get(field)?.as_str().map(str::to_owned))
            .collect()
    };
    assert_eq!(tags("OrchestrationV2ShellStreamItem", "kind").len(), 7);
    // `event` covers both the typed event and the forward-compatible unknown event.
    assert_eq!(tags("OrchestrationV2ThreadStreamItem", "kind").len(), 3);
    assert!(tags("OrchestrationV2Command", "type").len() >= 56);
    // 26 members; several members carry many `type` literals, so this counts members, not types.
    assert!(tags("OrchestrationV2DomainEvent", "type").len() >= 26);
}

/// Conn Server reaches devices only for agents, over `/mcp`: the contract has no device method,
/// host or setting left, and its samples show none.
#[test]
fn old_state_has_no_device_method_sample_or_setting() {
    let removed = |tag: &str| tag.starts_with("device.") || tag == "subscribeDeviceState";
    let left: Vec<_> = conn_contract::methods()
        .iter()
        .map(|method| method.tag.as_str())
        .filter(|tag| removed(tag))
        .collect();
    assert_eq!(left, Vec::<&str>::new());
    for tag in [
        "device.easAccount",
        "device.simlockIdentity",
        "device.testHost",
    ] {
        assert!(conn_contract::method(tag).is_none(), "{tag}");
    }

    const RETIRED: [&str; 9] = [
        "deviceHosts",
        "deviceOnboardingCompleted",
        "easDeviceHosts",
        "easHosts",
        "enableAgentDeviceAccess",
        "enableDeviceSupport",
        "simlockDeviceHosts",
        "simlockDeviceHostsEnabled",
        "simlockHosts",
    ];
    fn names_retired(value: &Value) -> bool {
        match value {
            Value::Object(fields) => fields
                .iter()
                .any(|(key, value)| RETIRED.contains(&key.as_str()) || names_retired(value)),
            Value::Array(items) => items.iter().any(names_retired),
            _ => false,
        }
    }
    let mut settings = 0;
    for Fixture { key, value } in sampled() {
        assert!(!key.starts_with("rpc::device"), "{key}");
        assert!(!key.starts_with("rpc::subscribe_device_state"), "{key}");
        assert!(!names_retired(&value), "{key}");
        settings += usize::from(key == "rpc::server::get_settings::Success");
    }
    assert!(settings > 0, "the samples of the settings stay");

    // What an older server or client still sends decodes, without the retired fields.
    let old = serde_json::json!({
        "enableDeviceSupport": true, "enableAgentDeviceAccess": true, "deviceHosts": [],
        "easDeviceHosts": [], "simlockDeviceHosts": [], "enableAgentBrowserAccess": true,
    });
    let kept = serde_json::json!({ "enableAgentBrowserAccess": true });
    let decoded = conn_contract::from_json::<conn_contract::ServerSettings>(old.clone()).unwrap();
    assert_eq!(conn_contract::to_json(&decoded), kept);
    let patch = conn_contract::from_json::<conn_contract::ClientServerSettingsPatch>(old).unwrap();
    assert_eq!(conn_contract::to_json(&patch), kept);
}

#[test]
fn real_payloads_round_trip() {
    let Ok(path) = std::env::var("CONN_CONTRACT_REAL_PAYLOADS") else {
        eprintln!("CONN_CONTRACT_REAL_PAYLOADS not set; skipped");
        return;
    };
    let text = std::fs::read_to_string(&path).expect("readable payload file");
    let fixtures: Vec<Fixture> = serde_json::from_str(&text).expect("valid payload file");
    report("real", check(fixtures));
}

#[test]
fn unknown_tag_is_an_error_not_a_guess() {
    let bad = serde_json::json!({"type": "thread.nope", "commandId": "c1", "threadId": "t1"});
    assert!(conn_contract::from_json::<conn_contract::Command>(bad).is_err());
    let missing_field = serde_json::json!({"type": "thread.stop", "threadId": "t1"});
    assert!(conn_contract::from_json::<conn_contract::Command>(missing_field).is_err());
}

#[test]
fn existing_folder_launch_strategy_decodes_and_unknown_tag_fails() {
    use conn_contract::OrchestrationV2ThreadLaunchInputWorkspaceStrategy as Strategy;
    let value = serde_json::json!({"type": "existing_folder", "folderPath": "/srv/work/a"});
    let decoded: Strategy =
        conn_contract::from_json(value.clone()).expect("existing_folder decodes");
    match &decoded {
        Strategy::ExistingFolder(folder) => assert_eq!(folder.folder_path, "/srv/work/a"),
        other => panic!("wrong variant: {other:?}"),
    }
    assert_eq!(serde_json::to_value(&decoded).unwrap(), value);

    // The path is required, and an unknown tag is still refused.
    let missing = serde_json::json!({"type": "existing_folder"});
    assert!(conn_contract::from_json::<Strategy>(missing).is_err());
    let unknown = serde_json::json!({"type": "existing_folder_nope", "folderPath": "/srv/work/a"});
    assert!(conn_contract::from_json::<Strategy>(unknown).is_err());
    let unknown = serde_json::json!({"type": "scratch_folder", "folderPath": "/srv/work/a"});
    assert!(conn_contract::from_json::<Strategy>(unknown).is_err());

    // Only a launch takes it: the strategy that commands, runs and scheduled tasks share
    // refuses it, so a folder is never ignored on those paths.
    assert!(
        conn_contract::from_json::<conn_contract::OrchestrationV2ThreadLaunchWorkspaceStrategy>(
            value.clone()
        )
        .is_err()
    );
    let delegated = serde_json::json!({
        "type": "delegated_task.request", "createdBy": "agent", "creationSource": "mcp",
        "commandId": "d1", "parentThreadId": "t1",
        "parentRunId": "r1", "parentNodeId": "n1", "task": "x",
        "modelSelection": {"instanceId": "i", "model": "m"},
        "runtimeMode": "auto", "interactionMode": "default",
        "workspaceStrategy": value,
    });
    let mut shared = delegated.clone();
    shared["workspaceStrategy"] = serde_json::json!({"type": "root"});
    conn_contract::from_json::<conn_contract::Command>(shared).expect("a root delegation decodes");
    assert!(conn_contract::from_json::<conn_contract::Command>(delegated).is_err());

    // The launch input carries it through unchanged.
    let input = serde_json::json!({
        "commandId": "c1",
        "projectId": "p1",
        "title": "t",
        "modelSelection": {"instanceId": "i", "model": "m"},
        "runtimeMode": "auto",
        "interactionMode": "default",
        "workspaceStrategy": value,
    });
    let decoded: conn_contract::OrchestrationV2ThreadLaunchInput =
        conn_contract::from_json(input.clone()).expect("launch input decodes");
    assert_eq!(serde_json::to_value(&decoded).unwrap(), input);
}

#[test]
fn optional_nullable_project_cleanup_preserves_missing_null_and_value() {
    use conn_contract::ServerSettingsProjectSettingsOverridesValue as Overrides;
    for value in [
        serde_json::json!({}),
        serde_json::json!({"worktreeCleanup": null}),
        serde_json::json!({"worktreeCleanup": {"mode": "off"}}),
    ] {
        let decoded: Overrides = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), value);
    }
}

#[test]
fn server_config_decodes_with_and_without_available_editors() {
    let mut config = sampled()
        .into_iter()
        .find(|f| f.key == "rpc::server::get_config::Success")
        .expect("a sampled ServerConfig")
        .value;
    let object = config.as_object_mut().expect("ServerConfig is an object");
    // What installed servers send: an empty list.
    object.insert("availableEditors".to_owned(), serde_json::json!([]));
    let with: conn_contract::ServerConfig =
        conn_contract::from_json(config.clone()).expect("decodes with availableEditors");
    assert!(with.available_editors.is_empty());
    assert_eq!(
        conn_contract::to_json(&with)["availableEditors"],
        serde_json::json!([])
    );
    // What a later server may send: no field at all.
    config
        .as_object_mut()
        .expect("ServerConfig is an object")
        .remove("availableEditors");
    let without: conn_contract::ServerConfig =
        conn_contract::from_json(config).expect("decodes without availableEditors");
    assert!(without.available_editors.is_empty());
}

#[test]
fn history_windows_preserve_legacy_queries_and_optional_newer_flag() {
    use conn_contract::{
        EnvironmentOrchestrationThreadHistoryQuery as Query,
        OrchestrationV2ThreadHistoryPage as Page,
    };
    use serde_json::json;

    for value in [
        json!({"cursor":"before"}),
        json!({"aroundItemId":"item","view":"messages"}),
        json!({"afterItemId":"item"}),
    ] {
        let query: Query = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(query).unwrap(), value);
    }
    let mut value =
        json!({"snapshotSequence":1,"items":[],"nextCursor":null,"hasMoreHistory":false});
    for flag in [None, Some(true), Some(false)] {
        if let Some(flag) = flag {
            value["hasNewer"] = json!(flag);
        }
        let page: Page = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(page.has_newer, flag);
        assert_eq!(serde_json::to_value(page).unwrap(), value);
    }
}

#[test]
fn pull_request_comparisons_carry_base_and_head_and_stay_optional() {
    use serde_json::json;
    let (base, head) = ("a".repeat(40), "b".repeat(40));
    let reference = json!({"projectId":"p1","repository":"a/b","number":7});
    let with_pair = |mut value: serde_json::Value| {
        value["baseSha"] = json!(base);
        value["headSha"] = json!(head);
        value
    };
    let diff = with_pair(reference.clone());
    let decoded: conn_contract::PullRequestDiffInput =
        conn_contract::from_json(diff.clone()).expect("diff input");
    assert_eq!(decoded.base_sha.as_deref(), Some(base.as_str()));
    assert_eq!(serde_json::to_value(&decoded).unwrap(), diff);
    let legacy: conn_contract::PullRequestDiffInput =
        conn_contract::from_json(reference.clone()).expect("legacy diff input");
    assert_eq!((legacy.base_sha, legacy.head_sha), (None, None));

    let mut contents = reference.clone();
    contents["changeType"] = json!("change");
    contents["oldPath"] = json!("a.rs");
    contents["newPath"] = json!("a.rs");
    let contents = with_pair(contents);
    let decoded: conn_contract::PullRequestDiffFileContentsInput =
        conn_contract::from_json(contents.clone()).expect("contents input");
    assert_eq!(serde_json::to_value(&decoded).unwrap(), contents);

    let mut review = reference;
    review["verdict"] = json!("comment");
    review["body"] = json!("ok");
    review["comments"] = json!([]);
    let review = with_pair(review);
    let decoded: conn_contract::PullRequestSubmitReviewInput =
        conn_contract::from_json(review.clone()).expect("review input");
    assert_eq!(decoded.head_sha.as_deref(), Some(head.as_str()));
    assert_eq!(serde_json::to_value(&decoded).unwrap(), review);

    let page = with_pair(json!({"patch":"","truncated":false,"nextCursor":null}));
    let decoded: conn_contract::PullRequestDiffResult =
        conn_contract::from_json(page.clone()).expect("diff result");
    assert_eq!(decoded.head_sha.as_deref(), Some(head.as_str()));
    assert_eq!(serde_json::to_value(&decoded).unwrap(), page);
}

/// A Devices request names the thread's host or one node, and nothing in between. What a desktop answers is a status or a
/// refusal; a field it should not send, such as a grant, is dropped.
#[test]
fn devices_panel_target_and_status_are_exact() {
    use conn_contract::{
        AgentPanelDevicesStatus as Status, AgentPanelRequest, AgentPanelResponse, AgentPanelTarget,
        from_json, to_json,
    };
    let request = |target: Value| {
        from_json::<AgentPanelRequest>(serde_json::json!({
            "requestId": "r", "threadId": "t", "panel": "devices", "target": target, "focusWindow": true,
        }))
    };
    let host = request(serde_json::json!({"kind": "thread_host"})).unwrap();
    assert!(matches!(host.target, Some(AgentPanelTarget::ThreadHost(_))));
    match request(serde_json::json!({"kind": "node", "name": "mini"}))
        .unwrap()
        .target
    {
        Some(AgentPanelTarget::Node(node)) => assert_eq!(node.name, "mini"),
        other => panic!("wrong target: {other:?}"),
    }
    for bad in [
        serde_json::json!({"kind": "node"}),
        serde_json::json!({"kind": "desktop"}),
        serde_json::json!({"name": "mini"}),
        serde_json::json!("mini"),
    ] {
        assert!(request(bad.clone()).is_err(), "{bad}");
    }

    let answer = |status: &str| {
        from_json::<AgentPanelResponse>(serde_json::json!({
            "requestId": "r", "ok": true, "devicesStatus": status, "token": "synthetic-secret",
        }))
    };
    for (name, status) in [
        ("opening", Status::Opening),
        ("connecting", Status::Connecting),
        ("live", Status::Live),
    ] {
        let decoded = answer(name).unwrap();
        assert_eq!(decoded.devices_status, Some(status));
        assert!(!to_json(&decoded).to_string().contains("synthetic-secret"));
    }
    assert!(answer("failed").is_err(), "a failure is not ok");
}

/// The voice call signaling: both methods, every event and refusal the samples hold, and SDP
/// that no `Debug` shows.
#[test]
fn voice_owner_round_trip() {
    use conn_contract::{
        OrchestrationVoiceCallErrorReason as Reason, OrchestrationVoiceCallEvent as Event,
        from_json, rpc::orchestration as rpc, to_json,
    };
    use serde_json::json;
    for (tag, stream) in [
        ("orchestration.startVoiceCall", true),
        ("orchestration.stopVoiceCall", false),
    ] {
        let method = conn_contract::method(tag).expect("in the contract");
        assert_eq!((method.stream, method.origin.as_str()), (stream, "fork"));
    }
    let voice: Vec<Fixture> = sampled()
        .into_iter()
        .filter(|f| f.key.contains("_voice_call::"))
        .collect();
    let values = |key: &str, field: &str| -> std::collections::BTreeSet<String> {
        voice
            .iter()
            .filter(|f| f.key == format!("rpc::orchestration::{key}"))
            .filter_map(|f| f.value.get(field)?.as_str().map(str::to_owned))
            .collect()
    };
    assert_eq!(values("start_voice_call::Item", "kind").len(), 2);
    assert_eq!(values("start_voice_call::Item", "reason").len(), 4);
    assert_eq!(values("start_voice_call::Error", "reason").len(), 6);
    report("voice", check(voice));

    let sdp = "v=0\r\na=ice-pwd:synthetic\r\n";
    let start = json!({"callId": "c", "threadId": "t", "sdp": sdp});
    let answer = json!({"kind": "answer", "callId": "c", "sdp": sdp});
    let decoded: rpc::start_voice_call::Payload = from_json(start.clone()).expect("offer");
    let event: rpc::start_voice_call::Item = from_json(answer.clone()).expect("answer");
    assert!(matches!(&event, Event::Answer(a) if a.sdp == sdp));
    for shown in [
        format!("{decoded:?}"),
        format!("{event:?}"),
        format!("{event:#?}"),
    ] {
        assert!(!shown.contains("synthetic"), "{shown}");
        assert!(shown.contains("<redacted>"), "{shown}");
    }
    assert_eq!((to_json(&decoded), to_json(&event)), (start, answer));

    for missing in [
        json!({"callId": "c", "threadId": "t"}),
        json!({"threadId": "t", "sdp": sdp}),
    ] {
        assert!(from_json::<rpc::start_voice_call::Payload>(missing).is_err());
    }
    assert!(from_json::<rpc::start_voice_call::Item>(json!({"kind": "ringing"})).is_err());
    assert_eq!(to_json(&Reason::NotOwner), json!("not-owner"));
}
