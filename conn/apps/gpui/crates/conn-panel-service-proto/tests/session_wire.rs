//! The v3 session types on the wire: the MCP context, the Nodes route and the commands that
//! carry them.

use conn_panel_service_proto::{
    BridgeSessionId, McpContextConfig, McpEditorScope, OrbitRoute, PANEL_SERVICE_PROTOCOL_VERSION,
    RequestId, SessionConfig, ShellToService,
};
use serde_json::json;

#[test]
fn the_protocol_is_version_3() {
    assert_eq!(
        PANEL_SERVICE_PROTOCOL_VERSION, 3,
        "MCP and Nodes arrived in v3"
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
