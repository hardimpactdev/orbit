//! The v3 session types on the wire (the MCP context, the Nodes route and the commands that
//! carry them) and the v4 reattachment fields.

use conn_panel_service_proto::{
    BridgeSessionId, CefHostIncarnation, McpContextConfig, McpEditorScope, OrbitRoute,
    PANEL_SERVICE_PROTOCOL_VERSION, RequestId, SessionConfig, ShellToService, WebMcpInvocationKey,
};
use serde_json::json;

#[test]
fn the_protocol_is_version_6() {
    assert_eq!(
        PANEL_SERVICE_PROTOCOL_VERSION, 6,
        "MCP and Nodes arrived in v3, reattachment metadata in v4, startOrchestratorThread in v5, \
         pullRequestDraft in v6"
    );
}

#[test]
fn a_configuration_without_the_v4_fields_records_no_page() {
    let config: SessionConfig =
        serde_json::from_value(json!({"panel_id": "p", "is_remote": false})).expect("decode");
    assert_eq!(config.owner_panel_key, None);
    assert_eq!(config.host_compat_fingerprint, None);
    assert_eq!(config.cef_page_id, None);
    assert_eq!(config.cef_document_id, None);
    assert_eq!(config.cef_nav_seq, None);
    assert_eq!(config.cef_host_incarnation, None);
    assert_eq!(config.webmcp_console_prefix, None);
    assert_eq!(config.webmcp_invocation_key, None);
}

#[test]
fn the_v4_fields_round_trip_and_never_log_the_invocation_key() {
    let mut config: SessionConfig =
        serde_json::from_value(json!({"panel_id": "p", "is_remote": false})).expect("decode");
    config.owner_panel_key = Some("tab:7".into());
    config.host_compat_fingerprint = Some("f".repeat(64));
    config.cef_page_id = Some(3);
    config.cef_document_id = Some(9);
    config.cef_nav_seq = Some(4);
    config.cef_host_incarnation = Some(CefHostIncarnation {
        pid: 501,
        start_time_us: 1_700_000_000_000_000,
    });
    config.webmcp_console_prefix = Some("__conn_webmcp_ab__".into());
    config.webmcp_invocation_key = Some(WebMcpInvocationKey("secret-key-1234".into()));
    let encoded = serde_json::to_value(&config).expect("encode");
    assert_eq!(encoded["cef_host_incarnation"]["pid"], 501);
    assert_eq!(encoded["webmcp_invocation_key"], "secret-key-1234");
    let decoded: SessionConfig = serde_json::from_value(encoded).expect("decode");
    assert_eq!(decoded, config, "round trip");
    let debug = format!("{config:?}");
    assert!(!debug.contains("secret-key-1234"), "{debug}");
}

#[test]
fn navigation_changes_only_count_against_recorded_values() {
    let base: SessionConfig =
        serde_json::from_value(json!({"panel_id": "p", "is_remote": false})).expect("decode");
    let mut recorded = base.clone();
    recorded.cef_page_id = Some(1);
    recorded.cef_document_id = Some(2);
    recorded.cef_nav_seq = Some(3);
    recorded.cef_host_incarnation = Some(CefHostIncarnation {
        pid: 10,
        start_time_us: 20,
    });
    assert!(
        !base.navigation_changed(&recorded),
        "recording for the first time is no navigation"
    );
    assert!(!recorded.navigation_changed(&recorded.clone()), "unchanged");
    let mut other = recorded.clone();
    other.webmcp_console_prefix = Some("x".into());
    assert!(!recorded.navigation_changed(&other), "other fields");
    for change in 0..4 {
        let mut next = recorded.clone();
        match change {
            0 => next.cef_page_id = Some(9),
            1 => next.cef_document_id = Some(9),
            2 => next.cef_nav_seq = Some(4),
            _ => {
                next.cef_host_incarnation = Some(CefHostIncarnation {
                    pid: 10,
                    start_time_us: 21,
                });
            }
        }
        assert!(recorded.navigation_changed(&next), "change {change}");
    }
    let mut cleared = recorded.clone();
    cleared.cef_document_id = None;
    assert!(
        recorded.navigation_changed(&cleared),
        "a forgotten document"
    );
}

#[test]
fn routes_are_positive_ids_only() {
    assert_eq!(
        OrbitRoute::new(31, 502),
        Some(OrbitRoute {
            project_id: 31,
            instance_id: 502
        }),
        "both positive"
    );
    assert_eq!(OrbitRoute::new(0, 502), None, "no project 0");
    assert_eq!(OrbitRoute::new(31, 0), None, "no instance 0");
    let decoded: OrbitRoute =
        serde_json::from_value(json!({"project_id": 0, "instance_id": 1})).expect("decode");
    assert!(
        !decoded.is_valid(),
        "the wire carries it; the service refuses it"
    );
    assert!(
        serde_json::from_value::<OrbitRoute>(json!({"project_id": -1, "instance_id": 1})).is_err(),
        "never negative"
    );
}

#[test]
fn editor_scopes_and_contexts_encode_stably() {
    for (scope, encoded) in [
        (McpEditorScope::Unresolved, json!({"kind": "unresolved"})),
        (McpEditorScope::General, json!({"kind": "general"})),
        (
            McpEditorScope::Project("local:p".into()),
            json!({"kind": "project", "key": "local:p"}),
        ),
        (
            McpEditorScope::Scratch("local:s".into()),
            json!({"kind": "scratch", "key": "local:s"}),
        ),
    ] {
        assert_eq!(
            serde_json::to_value(&scope).expect("encode"),
            encoded,
            "{scope:?}"
        );
        let decoded: McpEditorScope = serde_json::from_value(encoded).expect("decode");
        assert_eq!(decoded, scope, "round trip");
    }
    // Only the owner is required; the rest defaults to an unbound, unlinked context.
    let context: McpContextConfig =
        serde_json::from_value(json!({"owner_key": "local:A"})).expect("decode");
    assert_eq!(
        context,
        McpContextConfig {
            owner_key: "local:A".into(),
            ..McpContextConfig::default()
        },
        "defaults"
    );
    assert!(
        !context.folder_bound && !context.linked,
        "no folder, not linked"
    );
}

#[test]
fn a_configuration_without_the_v3_fields_grants_no_mcp_editor_or_nodes() {
    let config: SessionConfig =
        serde_json::from_value(json!({"panel_id": "p", "is_remote": false})).expect("decode");
    assert_eq!(config.mcp_store_path, None, "the desktop's store");
    assert_eq!(config.mcp_context, None, "no editor bound");
    assert!(!config.mcp_editor_visible, "hidden");
    assert_eq!(config.nodes_route, None, "no Nodes relay");
}

#[test]
fn the_v3_commands_round_trip() {
    let commands = [
        ShellToService::SetMcpContext {
            request_id: RequestId(1),
            session_id: BridgeSessionId(2),
            context: Some(McpContextConfig {
                owner_key: "local:A".into(),
                workspace_root: Some("/work".into()),
                folder_bound: true,
                scope: McpEditorScope::Project("local:p".into()),
                ..McpContextConfig::default()
            }),
        },
        ShellToService::SetMcpEditorVisible {
            request_id: RequestId(3),
            session_id: BridgeSessionId(2),
            visible: true,
        },
        ShellToService::NotifyNodesUserInput {
            session_id: BridgeSessionId(2),
            input_monotonic_ms: 123_456,
        },
        ShellToService::RevokeNodes {
            session_id: BridgeSessionId(2),
            reason: "Panel closed".into(),
        },
    ];
    for command in commands {
        let encoded = serde_json::to_value(&command).expect("encode");
        let decoded: ShellToService = serde_json::from_value(encoded.clone()).expect("decode");
        assert_eq!(decoded, command, "{encoded}");
    }
    let input: ShellToService = serde_json::from_value(json!({
        "type": "notify_nodes_user_input", "session_id": 9, "input_monotonic_ms": 5
    }))
    .expect("decode");
    assert_eq!(
        input,
        ShellToService::NotifyNodesUserInput {
            session_id: BridgeSessionId(9),
            input_monotonic_ms: 5
        },
        "snake_case tags"
    );
}
