//! Encoding of the frozen preamble and round trips of control messages.

use conn_web_proto::ScriptOrigins;
use conn_web_proto::{
    CdpOutcome, CdpRequest, ClientToHost, CloseReason, CodecError, ContextMenuEntry,
    ContextMenuReply, ContextMenuRequest, ControllerEpoch, DocumentId, ExecuteJs,
    HOST_PROTOCOL_VERSION, Hello, HostToClient, INSPECT_COMMAND_ID, InputEnvelope, InputEvent,
    InputSeq, JsOutcome, LoadingState, MAX_MESSAGE_BYTES, MenuId, Modifiers, NetworkPolicy,
    NetworkRule, OpaqueBlob, PageId, PagePolicy, PageSnapshot, PointerPhase, Preamble,
    ProfileSelector, RejectReason, RequestId, RequestKind, Role, RuleNetworkPolicy,
    ScriptTokenTemplate, ScriptWorld, ShutdownReason, Verdict, decode, encode, negotiate,
};
use conn_web_proto::{
    CredentialField, CredentialSecret, CredentialTarget, FillCredential, FillCredentialOutcome,
    MAX_CREDENTIAL_SELECTOR_BYTES, MAX_CREDENTIAL_VALUE_BYTES,
};
use conn_web_proto::{
    Cursor, DocumentBlob, HiddenMode, LoadEvent, MAX_DOCUMENT_BLOB_BYTES, MAX_FRAME_RATE,
    PanelNetworkPolicy, ToolbarResponse,
};
use conn_web_proto::{EditCommand, FaviconPng, MAX_FAVICON_PNG_BYTES, ReplayId};

#[test]
fn preamble_encoding_is_frozen() {
    let hello = Preamble::Hello(Hello {
        protocol_version: 7,
        cef_archive_sha256: "ab".into(),
        channel: "dev".into(),
    });
    assert_eq!(
        String::from_utf8_lossy(&encode(&hello).expect("codec")),
        r#"{"type":"HELLO","protocol_version":7,"cef_archive_sha256":"ab","channel":"dev"}"#,
        "HELLO encoding is frozen"
    );
    let shutdown = Preamble::Shutdown {
        reason: ShutdownReason::ProtocolMismatch,
    };
    assert_eq!(
        String::from_utf8_lossy(&encode(&shutdown).expect("codec")),
        r#"{"type":"SHUTDOWN","reason":"protocol_mismatch"}"#,
        "SHUTDOWN encoding is frozen"
    );
}

#[test]
fn a_future_shutdown_reason_still_decodes() {
    let decoded: Preamble =
        decode(br#"{"type":"SHUTDOWN","reason":"from_the_future"}"#).expect("codec");
    assert_eq!(
        decoded,
        Preamble::Shutdown {
            reason: ShutdownReason::Other
        },
        "unknown reasons decode as Other"
    );
}

#[test]
fn a_future_hello_still_decodes_and_is_refused() {
    let remote: Preamble = decode(
        br#"{"type":"HELLO","protocol_version":99,"cef_archive_sha256":"x","channel":"dev","extra":1}"#,
    ).expect("codec");
    let Preamble::Hello(remote) = remote else {
        panic!("expected HELLO");
    };
    let local = Hello::new("x", "dev");
    assert_eq!(
        local.protocol_version, HOST_PROTOCOL_VERSION,
        "new uses the current version"
    );
    assert_eq!(
        negotiate(&local, &remote),
        Err(ShutdownReason::ProtocolMismatch),
        "versions must match exactly"
    );
}

#[test]
fn negotiation_requires_an_exact_match() {
    let local = Hello::new("aaa", "release");
    assert_eq!(
        negotiate(&local, &local.clone()),
        Ok(()),
        "identical HELLOs match"
    );
    assert_eq!(
        negotiate(&local, &Hello::new("bbb", "release")),
        Err(ShutdownReason::ArchiveMismatch),
        "archive digests must match"
    );
    assert_eq!(
        negotiate(&local, &Hello::new("aaa", "dev")),
        Err(ShutdownReason::ChannelMismatch),
        "channels must match"
    );
}

#[test]
fn control_messages_round_trip() {
    let messages = vec![
        ClientToHost::CreatePage {
            request: RequestId(1),
            url: "https://panel.test/".into(),
            profile: ProfileSelector::Persistent {
                name: "panel.orbit".into(),
            },
            policy: PagePolicy {
                network: Some(NetworkPolicy::Rules(RuleNetworkPolicy {
                    rules: vec![NetworkRule {
                        origin: "https://panel.test".into(),
                        kinds: vec![RequestKind::Navigation, RequestKind::Fetch],
                        verdict: Verdict::Allow,
                    }],
                    default: Verdict::Block,
                    content_security_policy: Some("connect-src https://panel.test".into()),
                })),
                ..PagePolicy::default()
            },
            width: 2560,
            height: 1600,
            scale_milli: 2000,
        },
        ClientToHost::ExecuteJs(ExecuteJs {
            request: RequestId(2),
            page: PageId(3),
            epoch: ControllerEpoch(4),
            document: DocumentId(5),
            expected_origin: "https://panel.test".into(),
            world: ScriptWorld::Isolated {
                name: "conn".into(),
            },
            source: "1 + 1".into(),
            timeout_ms: 1000,
        }),
        ClientToHost::Input(InputEnvelope {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            seq: InputSeq(9),
            event: InputEvent::Pointer {
                phase: PointerPhase::Move,
                x: 1.5,
                y: 2.5,
                modifiers: Modifiers::default(),
            },
            replay_id: None,
        }),
        ClientToHost::SetDocumentBlob {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            document: DocumentId(5),
            expected_origin: "https://panel.test".into(),
            blob: OpaqueBlob(vec![1, 2, 3]),
        },
        ClientToHost::Attach {
            request: RequestId(6),
            page: PageId(3),
            role: Role::Observer,
        },
        ClientToHost::EvictPage {
            page: PageId(3),
            epoch: ControllerEpoch(4),
        },
        ClientToHost::ShutdownHost {
            request: RequestId(7),
        },
        ClientToHost::Cdp(CdpRequest {
            request: RequestId(8),
            page: PageId(3),
            epoch: ControllerEpoch(4),
            method: "Emulation.setDeviceMetricsOverride".into(),
            params: serde_json::json!({"width": 390, "height": 844, "deviceScaleFactor": 3}),
        }),
        ClientToHost::CdpSubscribe {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            domains: vec!["Network".into()],
        },
        ClientToHost::RegisterScriptTemplate {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            template: ScriptTokenTemplate {
                id: "bridge".into(),
                source: "window.__bridge(\"__TOKEN__\")".into(),
                placeholder: "\"__TOKEN__\"".into(),
                world: ScriptWorld::Main,
                origins: ScriptOrigins::Exact {
                    origins: vec!["https://panel.test".into()],
                },
                all_frames: false,
            },
        },
        ClientToHost::RegisterScriptTemplate {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            template: ScriptTokenTemplate {
                id: "passkeys".into(),
                source: "window.__passkeys(\"__TOKEN__\")".into(),
                placeholder: "\"__TOKEN__\"".into(),
                world: ScriptWorld::Main,
                origins: ScriptOrigins::AnyHttps,
                all_frames: false,
            },
        },
        ClientToHost::UnregisterScriptTemplate {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            id: "bridge".into(),
        },
    ];
    for message in messages {
        let decoded: ClientToHost = decode(&encode(&message).expect("codec")).expect("codec");
        assert_eq!(decoded, message, "client message round trip");
    }

    let snapshot = PageSnapshot {
        page: PageId(3),
        revision: 2,
        nav_seq: 1,
        document: Some(DocumentId(5)),
        url: "https://panel.test/".into(),
        origin: Some("https://panel.test".into()),
        title: "Panel".into(),
        loading: LoadingState::Loading { progress: 0.5 },
        can_go_back: false,
        can_go_forward: false,
        controller_epoch: Some(ControllerEpoch(4)),
        frame: None,
        devtools_open: false,
        devtools: None,
        devtools_parent: None,
        credential_locked: true,
    };
    let companion = PageSnapshot {
        page: PageId(4),
        url: "devtools://devtools/bundled/devtools_app.html".into(),
        devtools_parent: Some(PageId(3)),
        ..snapshot.clone()
    };
    let replies = vec![
        HostToClient::Snapshot(snapshot),
        HostToClient::DevToolsAttached {
            parent: PageId(3),
            epoch: ControllerEpoch(4),
            snapshot: companion,
        },
        HostToClient::ContextMenu(ContextMenuRequest {
            id: MenuId(9),
            page: PageId(3),
            document: DocumentId(5),
            epoch: ControllerEpoch(4),
            x: 12.5,
            y: 300.0,
            entries: vec![
                ContextMenuEntry::Item {
                    command_id: 100,
                    label: "Back".into(),
                    enabled: false,
                    checked: None,
                    depth: 0,
                },
                ContextMenuEntry::Heading {
                    label: "Spelling".into(),
                    depth: 0,
                },
                ContextMenuEntry::Separator,
                ContextMenuEntry::Item {
                    command_id: INSPECT_COMMAND_ID,
                    label: "Inspect".into(),
                    enabled: true,
                    checked: Some(false),
                    depth: 1,
                },
            ],
        }),
        HostToClient::ContextMenuClosed {
            page: PageId(3),
            id: MenuId(9),
        },
        HostToClient::JsResult {
            request: RequestId(2),
            outcome: JsOutcome::OriginMismatch {
                actual: "https://evil.test".into(),
            },
        },
        HostToClient::PageClosed {
            page: PageId(3),
            reason: CloseReason::Evicted,
        },
        HostToClient::Rejected {
            request: Some(RequestId(8)),
            page: Some(PageId(3)),
            reason: RejectReason::WrongConnection,
        },
        HostToClient::CdpResult {
            request: RequestId(8),
            page: PageId(3),
            outcome: CdpOutcome::Error {
                code: -32601,
                message: "not found".into(),
            },
        },
        HostToClient::CdpEvent {
            page: PageId(3),
            method: "Network.requestWillBeSent".into(),
            params: serde_json::json!({"requestId": "1"}),
        },
        HostToClient::DocumentToken {
            page: PageId(3),
            document: DocumentId(5),
            template: "bridge".into(),
            token: OpaqueBlob(b"abc".to_vec()),
        },
    ];
    for reply in replies {
        let decoded: HostToClient = decode(&encode(&reply).expect("codec")).expect("codec");
        assert_eq!(decoded, reply, "host message round trip");
    }
}

#[test]
fn v2_encodings_are_stable() {
    let shared = ClientToHost::ShutdownHost {
        request: RequestId(1),
    };
    assert_eq!(
        String::from_utf8_lossy(&encode(&shared).expect("codec")),
        r#"{"type":"shutdown_host","request":1}"#,
        "shutdown_host encoding"
    );
    let profile = ProfileSelector::Shared;
    assert_eq!(
        String::from_utf8_lossy(&encode(&profile).expect("codec")),
        r#"{"kind":"shared"}"#,
        "shared profile encoding"
    );
}

#[test]
fn v3_menu_and_devtools_messages_round_trip_and_encode_stably() {
    let replies = [
        ClientToHost::ContextMenuReply(ContextMenuReply {
            id: MenuId(9),
            epoch: ControllerEpoch(4),
            command: Some(INSPECT_COMMAND_ID),
        }),
        ClientToHost::ContextMenuReply(ContextMenuReply {
            id: MenuId(9),
            epoch: ControllerEpoch(4),
            command: None,
        }),
    ];
    for message in replies {
        let decoded: ClientToHost = decode(&encode(&message).expect("codec")).expect("codec");
        assert_eq!(decoded, message, "menu reply round trip");
    }
    assert_eq!(
        String::from_utf8_lossy(
            &encode(&ClientToHost::ContextMenuReply(ContextMenuReply {
                id: MenuId(9),
                epoch: ControllerEpoch(4),
                command: None,
            }))
            .expect("codec")
        ),
        r#"{"type":"context_menu_reply","id":9,"epoch":4,"command":null}"#,
        "a cancelled menu reply"
    );
    assert_eq!(
        String::from_utf8_lossy(&encode(&ContextMenuEntry::Separator).expect("codec")),
        r#"{"kind":"separator"}"#,
        "separator encoding"
    );
    assert_eq!(
        INSPECT_COMMAND_ID, 26_500,
        "Inspect keeps Conn's first command id"
    );
}

#[test]
fn a_document_token_never_appears_in_debug_output() {
    let message = HostToClient::DocumentToken {
        page: PageId(1),
        document: DocumentId(2),
        template: "bridge".into(),
        token: OpaqueBlob(b"secret-token".to_vec()),
    };
    let debug = format!("{message:?}");
    assert!(!debug.contains("secret"), "token leaked: {debug}");
}

#[test]
fn opaque_blobs_never_appear_in_debug_output() {
    let debug = format!("{:?}", OpaqueBlob(b"secret-token".to_vec()));
    assert!(!debug.contains("secret"), "blob bytes leaked: {debug}");
    assert!(debug.contains("12 bytes"), "length shown: {debug}");
}

#[test]
fn oversized_messages_are_refused() {
    let huge = vec![b' '; MAX_MESSAGE_BYTES + 1];
    assert!(
        matches!(decode::<Preamble>(&huge), Err(CodecError::TooLarge(_))),
        "decode refuses oversized input"
    );
}

#[test]
fn v4_messages_round_trip_and_encode_stably() {
    let panel = PagePolicy {
        network: Some(NetworkPolicy::Panel(PanelNetworkPolicy {
            mounted_origin: Some("http://127.0.0.1:5173".into()),
            bridge_origin: Some("http://127.0.0.1:40000".into()),
        })),
        ..PagePolicy::default()
    };
    let messages = vec![
        ClientToHost::SetPolicy {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            policy: panel.clone(),
        },
        ClientToHost::SetVisible {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            visible: false,
            hidden_mode: HiddenMode::KeepRunning,
        },
        ClientToHost::SetFrameRate {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            frames_per_second: MAX_FRAME_RATE,
        },
        ClientToHost::SetNavigationOrigin {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            origin: Some("https://panel.test".into()),
        },
        ClientToHost::SetNavigationOrigin {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            origin: None,
        },
    ];
    for message in messages {
        let decoded: ClientToHost = decode(&encode(&message).expect("codec")).expect("codec");
        assert_eq!(decoded, message, "client message round trip");
    }
    let replies = vec![
        HostToClient::CursorChanged {
            page: PageId(3),
            cursor: Cursor::ResizeNwse,
        },
        HostToClient::ToolbarResponse(ToolbarResponse {
            page: PageId(3),
            document: true,
            method: "GET".into(),
            url: "https://app.test/".into(),
            full: None,
            summary: None,
        }),
        HostToClient::Load(LoadEvent::Error {
            page: PageId(3),
            url: "https://app.test/frame".into(),
            code: -3,
            text: "net::ERR_ABORTED".into(),
            main_frame: false,
        }),
        HostToClient::Load(LoadEvent::End {
            page: PageId(3),
            url: "https://app.test/".into(),
            status: 200,
        }),
    ];
    for reply in replies {
        let decoded: HostToClient = decode(&encode(&reply).expect("codec")).expect("codec");
        assert_eq!(decoded, reply, "host message round trip");
    }

    assert_eq!(
        String::from_utf8_lossy(&encode(&panel.network).expect("codec")),
        r#"{"mode":"panel","mounted_origin":"http://127.0.0.1:5173","bridge_origin":"http://127.0.0.1:40000"}"#,
        "panel policies are tagged by mode"
    );
    // A v3-style `SetVisible` without a hidden mode suspends.
    let legacy: ClientToHost =
        decode(br#"{"type":"set_visible","page":3,"epoch":4,"visible":false}"#).expect("codec");
    assert_eq!(
        legacy,
        ClientToHost::SetVisible {
            page: PageId(3),
            epoch: ControllerEpoch(4),
            visible: false,
            hidden_mode: HiddenMode::Suspend,
        }
    );
    assert_eq!(MAX_DOCUMENT_BLOB_BYTES, 64 * 1024);
}

#[test]
fn a_reattach_blob_never_appears_in_debug_output() {
    let attached = HostToClient::Attached {
        request: RequestId(1),
        role: Role::Controller,
        epoch: Some(ControllerEpoch(2)),
        snapshot: PageSnapshot {
            page: PageId(3),
            revision: 1,
            nav_seq: 1,
            document: Some(DocumentId(5)),
            url: String::new(),
            origin: None,
            title: String::new(),
            loading: LoadingState::Idle,
            can_go_back: false,
            can_go_forward: false,
            controller_epoch: Some(ControllerEpoch(2)),
            frame: None,
            devtools_open: false,
            devtools: None,
            devtools_parent: None,
            credential_locked: false,
        },
        document_blob: Some(DocumentBlob {
            document: DocumentId(5),
            blob: OpaqueBlob(b"bridge-secret".to_vec()),
        }),
    };
    let debug = format!("{attached:?}");
    assert!(
        !debug.contains("bridge-secret") && !debug.contains("98, 114"),
        "{debug}"
    );
}

#[test]
fn fill_credential_round_trips_and_never_shows_the_secret() {
    let fill = ClientToHost::FillCredential(FillCredential {
        req_id: RequestId(7),
        page: PageId(3),
        epoch: ControllerEpoch(2),
        document: DocumentId(5),
        expected_origin: "https://login.test".into(),
        field: CredentialField::Password,
        target: CredentialTarget::Selector("#pw".into()),
        value: CredentialSecret::new("hunter2-\u{1F511}"),
        lock_document: true,
    });
    let encoded = encode(&fill).expect("codec");
    assert_eq!(decode::<ClientToHost>(&encoded).expect("codec"), fill);
    let text = String::from_utf8(encoded).expect("utf8");
    assert!(
        text.contains(r#""type":"fill_credential""#)
            && text.contains(r##""target":{"selector":"#pw"}"##),
        "{text}"
    );
    let debug = format!("{fill:?}");
    assert!(
        !debug.contains("hunter2") && debug.contains("[REDACTED]"),
        "{debug}"
    );
    let auto = CredentialTarget::Auto {
        prefer_focused: true,
    };
    assert_eq!(
        decode::<CredentialTarget>(&encode(&auto).expect("codec")).expect("codec"),
        auto
    );

    for outcome in [
        FillCredentialOutcome::Filled { locked: true },
        FillCredentialOutcome::Busy,
        FillCredentialOutcome::DocumentChanged,
        FillCredentialOutcome::OriginMismatch,
        FillCredentialOutcome::FieldNotFound,
        FillCredentialOutcome::IncompatibleField,
        FillCredentialOutcome::InsertFailed,
        FillCredentialOutcome::TimedOut,
        FillCredentialOutcome::Rejected {
            reason: RejectReason::CredentialLocked,
        },
    ] {
        let reply = HostToClient::FillCredentialResult {
            req_id: RequestId(7),
            page: PageId(3),
            outcome,
        };
        assert_eq!(
            decode::<HostToClient>(&encode(&reply).expect("codec")).expect("codec"),
            reply
        );
    }
}

#[test]
fn credential_values_are_bounded_and_free_of_nul() {
    assert!(CredentialSecret::new("x").is_acceptable());
    assert!(CredentialSecret::new("é".repeat(MAX_CREDENTIAL_VALUE_BYTES / 2)).is_acceptable());
    assert!(!CredentialSecret::new("x".repeat(MAX_CREDENTIAL_VALUE_BYTES + 1)).is_acceptable());
    assert!(!CredentialSecret::new("").is_acceptable());
    assert!(!CredentialSecret::new("a\0b").is_acceptable());
    assert_eq!(MAX_CREDENTIAL_SELECTOR_BYTES, 1024);
}

#[test]
fn snapshots_from_before_the_lock_decode_unlocked() {
    let json = br#"{"page":1,"revision":1,"document":null,"url":"","origin":null,"title":"","loading":{"state":"idle"},"can_go_back":false,"can_go_forward":false,"controller_epoch":null,"frame":null,"devtools_open":false,"devtools":null,"devtools_parent":null}"#;
    let snapshot: PageSnapshot = decode(json).expect("codec");
    assert!(!snapshot.credential_locked);
    assert_eq!(snapshot.nav_seq, 0);
    assert_eq!(HOST_PROTOCOL_VERSION, 9);
}

#[test]
fn v6_edit_commands_round_trip_and_encode_stably() {
    for (command, name) in [
        (EditCommand::Copy, "copy"),
        (EditCommand::Cut, "cut"),
        (EditCommand::Paste, "paste"),
        (EditCommand::SelectAll, "select_all"),
        (EditCommand::Undo, "undo"),
        (EditCommand::Redo, "redo"),
    ] {
        let message = ClientToHost::EditCommand {
            page: PageId(4),
            epoch: ControllerEpoch(2),
            command,
            seq: InputSeq(5),
            replay_id: None,
        };
        let bytes = encode(&message).expect("encode");
        assert_eq!(
            String::from_utf8(bytes.clone()).expect("utf8"),
            format!(
                r#"{{"type":"edit_command","page":4,"epoch":2,"command":"{name}","seq":5,"replay_id":null}}"#
            )
        );
        assert_eq!(decode::<ClientToHost>(&bytes).expect("decode"), message);
        assert_eq!(
            command.exposes_selection(),
            matches!(command, EditCommand::Copy | EditCommand::Cut)
        );
    }
    assert!(
        decode::<ClientToHost>(
            br#"{"type":"edit_command","page":4,"epoch":2,"command":"print","seq":1}"#
        )
        .is_err(),
        "an unknown command is refused"
    );
}

#[test]
fn v6_favicons_are_bounded_on_both_ends() {
    assert_eq!(MAX_FAVICON_PNG_BYTES, 64 * 1024);
    assert!(FaviconPng::new(Vec::new()).is_none(), "0 bytes");
    assert!(
        FaviconPng::new(vec![7; MAX_FAVICON_PNG_BYTES + 1]).is_none(),
        "64 KiB + 1"
    );
    let full = FaviconPng::new(vec![7; MAX_FAVICON_PNG_BYTES]).expect("64 KiB");
    let message = HostToClient::Favicon {
        page: PageId(9),
        url: "https://a.test/".into(),
        png: full.clone(),
    };
    let bytes = encode(&message).expect("encode");
    assert!(bytes.len() <= MAX_MESSAGE_BYTES);
    assert_eq!(decode::<HostToClient>(&bytes).expect("decode"), message);
    assert_eq!(format!("{full:?}"), "FaviconPng(<65536 bytes>)");

    let small = HostToClient::Favicon {
        page: PageId(9),
        url: "https://a.test/".into(),
        png: FaviconPng::new(vec![1, 2, 3]).expect("3 bytes"),
    };
    assert_eq!(
        String::from_utf8(encode(&small).expect("encode")).expect("utf8"),
        r#"{"type":"favicon","page":9,"url":"https://a.test/","png":[1,2,3]}"#
    );

    let wire = |len: usize| {
        let bytes = vec!["1"; len].join(",");
        format!(r#"{{"type":"favicon","page":9,"url":"https://a.test/","png":[{bytes}]}}"#)
    };
    assert!(
        decode::<HostToClient>(wire(0).as_bytes()).is_err(),
        "decode refuses 0 bytes"
    );
    assert!(
        decode::<HostToClient>(wire(MAX_FAVICON_PNG_BYTES).as_bytes()).is_ok(),
        "decode takes 64 KiB"
    );
    assert!(
        decode::<HostToClient>(wire(MAX_FAVICON_PNG_BYTES + 1).as_bytes()).is_err(),
        "decode refuses 64 KiB + 1"
    );
}

#[test]
fn v6_an_unmounted_panel_encodes_a_null_origin() {
    let policy = NetworkPolicy::Panel(PanelNetworkPolicy {
        mounted_origin: None,
        bridge_origin: Some("http://127.0.0.1:40000".into()),
    });
    let bytes = encode(&policy).expect("encode");
    assert_eq!(
        String::from_utf8(bytes.clone()).expect("utf8"),
        r#"{"mode":"panel","mounted_origin":null,"bridge_origin":"http://127.0.0.1:40000"}"#
    );
    assert_eq!(decode::<NetworkPolicy>(&bytes).expect("decode"), policy);
}

#[test]
fn v7_template_origins_and_ephemeral_profiles_encode_stably() {
    let exact = ScriptOrigins::Exact {
        origins: vec!["https://panel.test".into()],
    };
    assert_eq!(
        String::from_utf8(encode(&exact).expect("encode")).expect("utf8"),
        r#"{"kind":"exact","origins":["https://panel.test"]}"#
    );
    let any = encode(&ScriptOrigins::AnyHttps).expect("encode");
    assert_eq!(
        String::from_utf8(any.clone()).expect("utf8"),
        r#"{"kind":"any_https"}"#
    );
    assert_eq!(
        decode::<ScriptOrigins>(&any).expect("decode"),
        ScriptOrigins::AnyHttps
    );
    // A v6 template's bare origin list is not a v7 template.
    assert!(
        decode::<ScriptTokenTemplate>(
            br#"{"id":"a","source":"x","placeholder":"x","world":{"kind":"main"},"origins":["https://a.test"],"all_frames":false}"#
        )
        .is_err()
    );

    let ephemeral = encode(&ProfileSelector::Ephemeral).expect("encode");
    assert_eq!(
        String::from_utf8(ephemeral.clone()).expect("utf8"),
        r#"{"kind":"ephemeral"}"#
    );
    assert_eq!(
        decode::<ProfileSelector>(&ephemeral).expect("decode"),
        ProfileSelector::Ephemeral
    );
    let create = ClientToHost::CreatePage {
        request: RequestId(1),
        url: "about:blank".into(),
        profile: ProfileSelector::Ephemeral,
        policy: PagePolicy::default(),
        width: 10,
        height: 10,
        scale_milli: 1000,
    };
    let decoded: ClientToHost = decode(&encode(&create).expect("encode")).expect("decode");
    assert_eq!(decoded, create);
}

#[test]
fn v9_handover_messages_round_trip_and_encode_stably() {
    let replay = ReplayId {
        handover_nonce: 77,
        seq: 3,
    };
    let cases: Vec<(ClientToHost, &str)> = vec![
        (
            ClientToHost::SealInput {
                request: RequestId(1),
                page: PageId(2),
                epoch: ControllerEpoch(3),
                through: InputSeq(4),
            },
            r#"{"type":"seal_input","request":1,"page":2,"epoch":3,"through":4}"#,
        ),
        (
            ClientToHost::SetConnectionReadOnly {
                request: RequestId(5),
                read_only: true,
            },
            r#"{"type":"set_connection_read_only","request":5,"read_only":true}"#,
        ),
        (
            ClientToHost::FinalizeHandoverReplay {
                request: RequestId(6),
                page: PageId(2),
                epoch: ControllerEpoch(3),
                handover_nonce: 77,
            },
            r#"{"type":"finalize_handover_replay","request":6,"page":2,"epoch":3,"handover_nonce":77}"#,
        ),
        (
            ClientToHost::EditCommand {
                page: PageId(2),
                epoch: ControllerEpoch(3),
                command: EditCommand::Paste,
                seq: InputSeq(8),
                replay_id: Some(replay),
            },
            r#"{"type":"edit_command","page":2,"epoch":3,"command":"paste","seq":8,"replay_id":{"handover_nonce":77,"seq":3}}"#,
        ),
        (
            ClientToHost::Input(InputEnvelope {
                page: PageId(2),
                epoch: ControllerEpoch(3),
                seq: InputSeq(9),
                event: InputEvent::Focus { focused: true },
                replay_id: Some(replay),
            }),
            r#"{"type":"input","page":2,"epoch":3,"seq":9,"event":{"kind":"focus","focused":true},"replay_id":{"handover_nonce":77,"seq":3}}"#,
        ),
    ];
    for (message, json) in cases {
        let bytes = encode(&message).expect("encode");
        assert_eq!(String::from_utf8(bytes.clone()).expect("utf8"), json);
        assert_eq!(decode::<ClientToHost>(&bytes).expect("decode"), message);
    }
    let input: ClientToHost = decode(
        br#"{"type":"input","page":2,"epoch":3,"seq":9,"event":{"kind":"focus","focused":true}}"#,
    )
    .expect("an input without a replay id decodes");
    assert!(matches!(
        input,
        ClientToHost::Input(InputEnvelope {
            replay_id: None,
            ..
        })
    ));

    let replies: Vec<(HostToClient, &str)> = vec![
        (
            HostToClient::InputSealed {
                request: RequestId(1),
                page: PageId(2),
                epoch: ControllerEpoch(3),
                through: InputSeq(4),
            },
            r#"{"type":"input_sealed","request":1,"page":2,"epoch":3,"through":4}"#,
        ),
        (
            HostToClient::InputRejected {
                page: PageId(2),
                epoch: ControllerEpoch(3),
                seq: InputSeq(4),
                reason: RejectReason::InputSealed,
                detail: "sealed".into(),
            },
            r#"{"type":"input_rejected","page":2,"epoch":3,"seq":4,"reason":"input_sealed","detail":"sealed"}"#,
        ),
        (
            HostToClient::ConnectionReadOnlySet {
                request: RequestId(5),
                read_only: false,
            },
            r#"{"type":"connection_read_only_set","request":5,"read_only":false}"#,
        ),
        (
            HostToClient::HandoverReplayFinalized {
                request: RequestId(6),
                page: PageId(2),
                handover_nonce: 77,
            },
            r#"{"type":"handover_replay_finalized","request":6,"page":2,"handover_nonce":77}"#,
        ),
    ];
    for (message, json) in replies {
        let bytes = encode(&message).expect("encode");
        assert_eq!(String::from_utf8(bytes.clone()).expect("utf8"), json);
        assert_eq!(decode::<HostToClient>(&bytes).expect("decode"), message);
    }
}
