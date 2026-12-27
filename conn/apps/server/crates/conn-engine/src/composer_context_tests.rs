use serde_json::Value;

use super::project_for_provider;

/// Upstream's own function on the same inputs (recorded once from upstream's code), after the
/// contract's record decoding.
#[test]
fn projection_matches_t3s() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("composer-context-cases.json")).expect("Upstream cases");
    assert!(cases.len() > 20);
    for case in cases {
        let records = case["records"].as_array().cloned().unwrap_or_default();
        let text = case["text"].as_str().expect("text");
        assert_eq!(
            project_for_provider(text, &records).0,
            case["expected"].as_str().expect("expected"),
            "{}",
            case["name"]
        );
    }
}

#[test]
fn a_thread_chip_names_the_thread_to_read() {
    let record = serde_json::json!({
        "version": 1, "kind": "thread", "contextId": "thread_abc", "label": "Old",
        "environmentId": "env-1", "threadId": "abc", "title": "Fix login",
    });
    let (projected, injected) =
        project_for_provider("See [Old](conn-context://v1/thread/thread_abc)", &[record]);
    let (own, envelope) = projected.split_at(projected.len() - injected.after);
    assert_eq!(own, "See [Thread: Old; ref=thread_abc]");
    assert!(envelope.starts_with("\n\n<conn_context"), "{envelope}");
    assert!(projected.starts_with("See [Thread: Old; ref=thread_abc]\n\n<conn_context"));
    assert!(projected.contains(r#"conn_thread_read({"threadId":"abc","environmentId":"env-1"})"#));
}

/// A quoted reply and a chip's title can mention `/goal`. Neither is what the user typed.
#[test]
fn quoted_replies_and_chip_labels_are_marked_as_not_typed() {
    const QUOTE: &str = "[Assistant quote](conn-citation://v1/env/t/m?text=try+/goal+now&start=0&end=13&prefix=&suffix=)";
    const CHIP: &str = "[Fix /goal now](conn-context://v1/thread/thread_abc)";
    let record = serde_json::json!({
        "version": 1, "kind": "thread", "contextId": "thread_abc", "label": "Fix /goal now",
        "environmentId": "env-1", "threadId": "abc", "title": "Fix /goal now",
    });
    for (text, own, labels) in [
        (
            format!("/goal explain {QUOTE}"),
            "/goal explain [assistant-quote-1]",
            vec![],
        ),
        (
            format!("/goal a {QUOTE} b {CHIP} c"),
            "/goal a [assistant-quote-1] b [Thread: Fix /goal now; ref=thread_abc] c",
            vec!["[Thread: Fix /goal now; ref=thread_abc]"],
        ),
    ] {
        let (projected, injected) = project_for_provider(&text, std::slice::from_ref(&record));
        let (typed, after) = projected.split_at(projected.len() - injected.after);
        assert_eq!(typed, own);
        assert!(after.contains("try /goal now"), "{after}");
        let found: Vec<&str> = injected.labels.iter().map(|l| &typed[l.clone()]).collect();
        assert_eq!(found, labels);
    }
}

#[test]
fn an_environment_chip_targets_the_environment_without_a_session_tool() {
    let record = serde_json::json!({
        "version": 1, "kind": "environment", "contextId": "env_ref", "label": "Remote",
        "environmentId": "env-1",
    });
    let (projected, _) = project_for_provider(
        "Use [Remote](conn-context://v1/environment/env_ref)",
        &[record],
    );
    assert!(
        projected.contains("target.environmentId for delegate_task"),
        "{projected}"
    );
    // Conn opens Orbit sessions itself: the chip names no session or Orbit listing tool.
    for stale in [
        "conn_environment_link",
        "conn-environment-session",
        "conn-environment-list",
    ] {
        assert!(!projected.contains(stale), "{stale}: {projected}");
    }
}
