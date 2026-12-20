//! Encoding of the frozen preamble and round trips of control messages.

use conn_web_proto::{
    ClientToHost, CodecError, ControllerEpoch, DocumentId, ExecuteJs, HOST_PROTOCOL_VERSION, Hello,
    HostToClient, InputEnvelope, InputEvent, InputSeq, JsOutcome, LoadingState, MAX_MESSAGE_BYTES,
    Modifiers, NetworkPolicy, NetworkRule, OpaqueBlob, PageId, PagePolicy, PageSnapshot,
    PointerPhase, Preamble, RequestId, RequestKind, Role, ScriptWorld, ShutdownReason, Verdict,
    decode, encode, negotiate,
};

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
            policy: PagePolicy {
                network: Some(NetworkPolicy {
                    rules: vec![NetworkRule {
                        origin: "https://panel.test".into(),
                        kinds: vec![RequestKind::Navigation, RequestKind::Fetch],
                        verdict: Verdict::Allow,
                    }],
                    default: Verdict::Block,
                    content_security_policy: Some("connect-src https://panel.test".into()),
                }),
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
    ];
    for message in messages {
        let decoded: ClientToHost = decode(&encode(&message).expect("codec")).expect("codec");
        assert_eq!(decoded, message, "client message round trip");
    }

    let snapshot = PageSnapshot {
        page: PageId(3),
        revision: 2,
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
    };
    let replies = vec![
        HostToClient::Snapshot(snapshot),
        HostToClient::JsResult {
            request: RequestId(2),
            outcome: JsOutcome::OriginMismatch {
                actual: "https://evil.test".into(),
            },
        },
    ];
    for reply in replies {
        let decoded: HostToClient = decode(&encode(&reply).expect("codec")).expect("codec");
        assert_eq!(decoded, reply, "host message round trip");
    }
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
