//! The registry's control and security rules, driven in-process with the stub backend.

use super::*;
use crate::stub::{STUB_BACK_COMMAND, STUB_RELOAD_COMMAND, StubAnswer, StubBackend};
use conn_web_proto::MAX_FAVICON_PNG_BYTES;
use conn_web_proto::{
    ConsoleRule, DialogReply, EditCommand, HiddenMode, InputEvent, LoadEvent, NetworkRule,
    PanelNetworkPolicy, PickerReply, RuleNetworkPolicy, ScriptOrigins, ScriptWorld,
    ToolbarResponse, Verdict,
};
use serde_json::{Value, json};

const A: ConnId = 1;
const B: ConnId = 2;
const C: ConnId = 3;

fn registry() -> Registry<StubBackend> {
    let mut n = 0u32;
    Registry::with_token_source(
        StubBackend::new(),
        Box::new(move || {
            n += 1;
            Some(format!("tok{n}"))
        }),
    )
}

fn drain(r: &mut Registry<StubBackend>) -> Vec<(ConnId, HostToClient)> {
    r.pump_backend();
    r.take_outbound()
        .into_iter()
        .map(|o| (o.to, o.message))
        .collect()
}

fn rejections(out: &[(ConnId, HostToClient)], to: ConnId) -> Vec<RejectReason> {
    out.iter()
        .filter(|(c, _)| *c == to)
        .filter_map(|(_, m)| match m {
            HostToClient::Rejected { reason, .. } | HostToClient::InputRejected { reason, .. } => {
                Some(*reason)
            }
            _ => None,
        })
        .collect()
}

fn create(r: &mut Registry<StubBackend>, conn: ConnId, url: &str) -> PageId {
    r.handle(
        conn,
        ClientToHost::CreatePage {
            request: RequestId(1),
            url: url.into(),
            profile: ProfileSelector::Shared,
            policy: PagePolicy::default(),
            width: 32,
            height: 16,
            scale_milli: 2000,
        },
    );
    let out = drain(r);
    out.iter()
        .find_map(|(_, m)| match m {
            HostToClient::Attached { snapshot, .. } => Some(snapshot.page),
            _ => None,
        })
        .expect("attached")
}

fn attach(
    r: &mut Registry<StubBackend>,
    conn: ConnId,
    page: PageId,
    role: Role,
) -> Vec<(ConnId, HostToClient)> {
    r.handle(
        conn,
        ClientToHost::Attach {
            request: RequestId(2),
            page,
            role,
        },
    );
    drain(r)
}

fn navigate(page: PageId, epoch: u64, url: &str) -> ClientToHost {
    ClientToHost::Navigate {
        page,
        epoch: ControllerEpoch(epoch),
        url: url.into(),
    }
}

fn document(r: &Registry<StubBackend>, page: PageId) -> DocumentId {
    r.snapshot(page).and_then(|s| s.document).expect("document")
}

fn stub_state(
    r: &mut Registry<StubBackend>,
    conn: ConnId,
    page: PageId,
    epoch: u64,
) -> serde_json::Value {
    r.handle(
        conn,
        ClientToHost::Cdp(CdpRequest {
            request: RequestId(50),
            page,
            epoch: ControllerEpoch(epoch),
            method: "Stub.state".into(),
            params: json!({}),
        }),
    );
    drain(r)
        .into_iter()
        .find_map(|(_, m)| match m {
            HostToClient::CdpResult {
                outcome: conn_web_proto::CdpOutcome::Ok { result },
                ..
            } => Some(result),
            _ => None,
        })
        .expect("stub state")
}

#[test]
fn every_mutation_needs_the_controlling_connection_and_the_current_epoch() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    attach(&mut r, B, page, Role::Observer);

    r.handle(B, navigate(page, 1, "https://x.test/"));
    r.handle(B, navigate(page, 7, "https://x.test/"));
    r.handle(C, navigate(page, 1, "https://x.test/"));
    r.handle(C, navigate(page, 7, "https://x.test/"));
    r.handle(A, navigate(page, 0, "https://x.test/"));
    r.handle(A, navigate(PageId(99), 1, "https://x.test/"));
    let out = drain(&mut r);
    assert_eq!(
        rejections(&out, B),
        vec![RejectReason::NotController, RejectReason::NotController],
        "an attached observer is refused as one, whatever epoch it names"
    );
    assert_eq!(
        rejections(&out, C),
        vec![RejectReason::WrongConnection, RejectReason::NotController],
        "an unattached connection naming the current epoch is the wrong connection"
    );
    assert_eq!(
        rejections(&out, A),
        vec![RejectReason::StaleEpoch, RejectReason::UnknownPage],
        "controller refused for a stale epoch and an unknown page"
    );

    r.handle(A, navigate(page, 1, "https://b.test/"));
    let out = drain(&mut r);
    assert!(rejections(&out, A).is_empty(), "controller accepted");
    assert_eq!(
        r.snapshot(page).map(|s| s.url),
        Some("https://b.test/".to_owned()),
        "navigation applied"
    );
}

#[test]
fn takeover_revokes_resets_emulation_and_survives_detach() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.handle(
        A,
        ClientToHost::Cdp(CdpRequest {
            request: RequestId(3),
            page,
            epoch: ControllerEpoch(1),
            method: "Emulation.setDeviceMetricsOverride".into(),
            params: json!({"width": 390}),
        }),
    );
    drain(&mut r);
    assert_eq!(
        stub_state(&mut r, A, page, 1)["emulation"],
        json!(["DeviceMetricsOverride"]),
        "override set"
    );

    let out = attach(&mut r, B, page, Role::Controller);
    assert!(
        out.contains(&(
            A,
            HostToClient::ControlRevoked {
                page,
                epoch: ControllerEpoch(2)
            }
        )),
        "previous controller told"
    );
    assert_eq!(
        stub_state(&mut r, B, page, 2)["emulation"],
        json!([]),
        "emulation cleared for the new epoch"
    );
    r.handle(A, navigate(page, 1, "https://x.test/"));
    assert_eq!(
        rejections(&drain(&mut r), A),
        vec![RejectReason::NotController],
        "revoked controller refused"
    );

    r.handle(B, ClientToHost::Detach { page });
    drain(&mut r);
    assert_eq!(
        r.page_ids(),
        vec![page],
        "page survives its controller detaching"
    );
    assert_eq!(
        r.snapshot(page).and_then(|s| s.controller_epoch),
        None,
        "no controller"
    );
    r.handle(B, navigate(page, 2, "https://x.test/"));
    r.handle(A, navigate(page, 2, "https://x.test/"));
    let out = drain(&mut r);
    assert_eq!(
        rejections(&out, B),
        vec![RejectReason::NoController],
        "detached"
    );
    assert_eq!(
        rejections(&out, A),
        vec![RejectReason::NoController],
        "observer"
    );
    let out = attach(&mut r, A, page, Role::Controller);
    assert!(
        out.iter().any(|(c, m)| *c == A
            && matches!(
                m,
                HostToClient::Attached {
                    epoch: Some(ControllerEpoch(3)),
                    ..
                }
            )),
        "reattach grants a fresh epoch"
    );
}

#[test]
fn disconnecting_detaches_without_closing() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.disconnected(A);
    drain(&mut r);
    assert_eq!(r.page_ids(), vec![page], "page survives");
    r.handle(A, navigate(page, 1, "https://x.test/"));
    assert_eq!(
        rejections(&drain(&mut r), A),
        vec![RejectReason::NoController],
        "a disconnected controller's epoch is dead"
    );
}

#[test]
fn input_is_ordered_per_epoch() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    let input = |seq, epoch| {
        ClientToHost::Input(InputEnvelope {
            page,
            epoch: ControllerEpoch(epoch),
            seq: InputSeq(seq),
            event: InputEvent::Focus { focused: true },
            replay_id: None,
        })
    };
    r.handle(A, input(1, 1));
    r.handle(A, input(2, 1));
    r.handle(A, input(2, 1));
    r.handle(A, input(1, 1));
    let out = drain(&mut r);
    assert_eq!(
        rejections(&out, A),
        vec![RejectReason::OutOfOrderInput, RejectReason::OutOfOrderInput],
        "replays refused"
    );
    assert_eq!(
        stub_state(&mut r, A, page, 1)["inputs"],
        json!(2),
        "two applied"
    );
    attach(&mut r, A, page, Role::Controller);
    r.handle(A, input(1, 2));
    assert!(
        rejections(&drain(&mut r), A).is_empty(),
        "a new epoch restarts ordering"
    );
}

#[test]
fn blobs_and_tokens_are_wiped_when_the_next_document_commits() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.handle(
        A,
        ClientToHost::RegisterScriptTemplate {
            page,
            epoch: ControllerEpoch(1),
            template: ScriptTokenTemplate {
                id: "bridge".into(),
                source: "start(\"__T__\")".into(),
                placeholder: "\"__T__\"".into(),
                world: ScriptWorld::Main,
                origins: ScriptOrigins::Exact {
                    origins: vec!["https://a.test".into()],
                },
                all_frames: false,
            },
        },
    );
    r.handle(A, navigate(page, 1, "https://a.test/next"));
    let out = drain(&mut r);
    let doc = document(&r, page);
    let token = out
        .iter()
        .find_map(|(c, m)| match m {
            HostToClient::DocumentToken {
                token, document, ..
            } if *c == A && *document == doc => Some(token.clone()),
            _ => None,
        })
        .expect("token sent to the controller");
    assert_eq!(token.0, b"tok1".to_vec(), "fresh token");
    assert_eq!(r.token_count(page), 1, "token held");
    let state = stub_state(&mut r, A, page, 1);
    assert_eq!(
        state["scripts"][0]["len"],
        json!("start(\"tok1\")".len()),
        "placeholder replaced by the token literal"
    );

    r.handle(
        A,
        ClientToHost::SetDocumentBlob {
            page,
            epoch: ControllerEpoch(1),
            document: doc,
            expected_origin: "https://a.test".into(),
            blob: OpaqueBlob(b"secret".to_vec()),
        },
    );
    r.handle(
        A,
        ClientToHost::SetDocumentBlob {
            page,
            epoch: ControllerEpoch(1),
            document: doc,
            expected_origin: "https://evil.test".into(),
            blob: OpaqueBlob(b"x".to_vec()),
        },
    );
    assert_eq!(
        rejections(&drain(&mut r), A),
        vec![RejectReason::DocumentMismatch],
        "blob for another origin refused"
    );
    assert!(r.has_blob(page, doc), "blob held");
    assert!(!format!("{r:?}").contains("secret"), "never in Debug");

    r.handle(A, navigate(page, 1, "https://b.test/"));
    drain(&mut r);
    assert!(!r.has_blob(page, doc), "blob wiped on commit");
    assert_eq!(
        r.token_count(page),
        0,
        "tokens wiped; b.test matches no template"
    );
    assert_eq!(
        stub_state(&mut r, A, page, 1)["blob"],
        json!(null),
        "backend wiped"
    );
}

#[test]
fn execute_js_checks_document_and_origin_at_dispatch() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    let doc = document(&r, page);
    let run = |r: &mut Registry<StubBackend>, document, origin: &str| {
        r.handle(
            A,
            ClientToHost::ExecuteJs(ExecuteJs {
                request: RequestId(9),
                page,
                epoch: ControllerEpoch(1),
                document,
                expected_origin: origin.into(),
                world: ScriptWorld::Main,
                source: "1".into(),
                timeout_ms: 100,
            }),
        );
        drain(r)
            .into_iter()
            .find_map(|(_, m)| match m {
                HostToClient::JsResult { outcome, .. } => Some(outcome),
                _ => None,
            })
            .expect("js result")
    };
    assert!(
        matches!(run(&mut r, doc, "https://a.test"), JsOutcome::Value { .. }),
        "matching document runs"
    );
    assert_eq!(
        run(&mut r, doc, "https://b.test"),
        JsOutcome::OriginMismatch {
            actual: "https://a.test".into()
        },
        "origin mismatch refused"
    );
    r.handle(A, navigate(page, 1, "https://a.test/2"));
    drain(&mut r);
    assert_eq!(
        run(&mut r, doc, "https://a.test"),
        JsOutcome::DocumentChanged {
            current: Some(document(&r, page))
        },
        "old document refused"
    );
}

#[test]
fn dialogs_and_pickers_reach_the_controller_and_stale_replies_are_refused() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    attach(&mut r, B, page, Role::Observer);
    let cdp = |r: &mut Registry<StubBackend>, method: &str| {
        r.handle(
            A,
            ClientToHost::Cdp(CdpRequest {
                request: RequestId(4),
                page,
                epoch: ControllerEpoch(1),
                method: method.into(),
                params: json!({"kind": "confirm", "message": "ok?"}),
            }),
        );
        drain(r)
    };
    let out = cdp(&mut r, "Stub.openDialog");
    let dialog = out
        .iter()
        .find_map(|(c, m)| match m {
            HostToClient::Dialog(d) => {
                assert_eq!(*c, A, "dialog goes to the controller only");
                Some(d.id)
            }
            _ => None,
        })
        .expect("dialog routed");
    let reply = |epoch| {
        ClientToHost::DialogReply(DialogReply {
            id: dialog,
            epoch: ControllerEpoch(epoch),
            accept: true,
            text: None,
        })
    };
    r.handle(B, reply(1));
    r.handle(A, reply(1));
    r.handle(A, reply(1));
    let out = drain(&mut r);
    assert_eq!(
        rejections(&out, B),
        vec![RejectReason::NotController],
        "observer"
    );
    assert_eq!(
        rejections(&out, A),
        vec![RejectReason::StaleReply],
        "second answer"
    );

    let out = cdp(&mut r, "Stub.openPicker");
    let picker = out
        .iter()
        .find_map(|(_, m)| match m {
            HostToClient::Picker(p) => Some(p.id),
            _ => None,
        })
        .expect("picker routed");
    r.handle(A, navigate(page, 1, "https://a.test/2"));
    drain(&mut r);
    r.handle(
        A,
        ClientToHost::PickerReply(PickerReply {
            id: picker,
            epoch: ControllerEpoch(1),
            paths: vec!["/tmp/x".into()],
        }),
    );
    assert_eq!(
        rejections(&drain(&mut r), A),
        vec![RejectReason::StaleReply],
        "picker of a replaced document"
    );
    assert_eq!(
        stub_state(&mut r, A, page, 1)["answered_pickers"],
        json!([[picker.0, 0]]),
        "the commit cancelled it once; the late reply never reached the backend"
    );
}

/// The answers the backend got for `page`, in order: `(dialog or picker id, accepted or path
/// count)`, dialogs as `("d", id, accept as 0/1)` and pickers as `("p", id, paths)`.
fn answers(r: &Registry<StubBackend>, page: PageId) -> Vec<(&'static str, u64, usize)> {
    r.backend()
        .answers()
        .iter()
        .filter_map(|answer| match answer {
            crate::stub::StubAnswer::Dialog {
                page: p,
                dialog,
                accept,
            } if *p == page => Some(("d", dialog.0, usize::from(*accept))),
            crate::stub::StubAnswer::Picker {
                page: p,
                picker,
                paths,
            } if *p == page => Some(("p", picker.0, *paths)),
            _ => None,
        })
        .collect()
}

/// Opens a confirm dialog and a save picker (a download) on `page` and returns their ids and the
/// messages they produced.
fn open_both(
    r: &mut Registry<StubBackend>,
    page: PageId,
) -> (DialogId, PickerId, Vec<(ConnId, HostToClient)>) {
    let dialog = r.backend_mut_for_tests().open_dialog(
        page,
        DialogKind::Confirm {
            message: "leave?".into(),
        },
    );
    let picker = r
        .backend_mut_for_tests()
        .open_picker(page, PickerMode::Save);
    (dialog, picker, drain(r))
}

fn dialog_reply(id: DialogId, epoch: u64) -> ClientToHost {
    ClientToHost::DialogReply(DialogReply {
        id,
        epoch: ControllerEpoch(epoch),
        accept: true,
        text: None,
    })
}

fn picker_reply(id: PickerId, epoch: u64) -> ClientToHost {
    ClientToHost::PickerReply(PickerReply {
        id,
        epoch: ControllerEpoch(epoch),
        paths: vec!["/tmp/chosen".into()],
    })
}

#[test]
fn a_takeover_moves_pending_dialogs_and_pickers_to_the_new_controller() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    let (dialog, picker, out) = open_both(&mut r, page);
    let save = out
        .iter()
        .find_map(|(c, m)| match m {
            HostToClient::Picker(p) if *c == A => Some(p.clone()),
            _ => None,
        })
        .expect("save picker routed");
    assert_eq!(save.mode, PickerMode::Save, "a download is a save picker");
    assert_eq!(save.default_name.as_deref(), Some("download.bin"));

    let out = attach(&mut r, B, page, Role::Controller);
    assert!(
        out.contains(&(B, HostToClient::Picker(save))),
        "the picker moves to the new controller"
    );
    assert!(
        out.iter()
            .any(|(c, m)| *c == B && matches!(m, HostToClient::Dialog(d) if d.id == dialog)),
        "the dialog moves to the new controller"
    );
    assert!(
        answers(&r, page).is_empty(),
        "nothing cancelled by a takeover"
    );

    r.handle(A, dialog_reply(dialog, 1));
    r.handle(B, dialog_reply(dialog, 2));
    r.handle(B, picker_reply(picker, 2));
    r.handle(B, picker_reply(picker, 2));
    let out = drain(&mut r);
    assert_eq!(rejections(&out, A), vec![RejectReason::NotController]);
    assert_eq!(rejections(&out, B), vec![RejectReason::StaleReply]);
    assert_eq!(
        answers(&r, page),
        vec![("d", dialog.0, 1), ("p", picker.0, 1)],
        "each answered exactly once, by the new epoch"
    );
}

#[test]
fn losing_control_without_a_successor_cancels_pending_dialogs_and_pickers() {
    // Detach, disconnect, and stepping down to observer all leave no one to answer.
    for how in ["detach", "disconnect", "observe"] {
        let mut r = registry();
        let page = create(&mut r, A, "https://a.test/");
        attach(&mut r, B, page, Role::Observer);
        let (dialog, picker, _) = open_both(&mut r, page);
        match how {
            "detach" => r.handle(A, ClientToHost::Detach { page }),
            "disconnect" => r.disconnected(A),
            _ => {
                attach(&mut r, A, page, Role::Observer);
            }
        }
        drain(&mut r);
        assert_eq!(
            answers(&r, page),
            vec![("d", dialog.0, 0), ("p", picker.0, 0)],
            "{how}: cancelled exactly once"
        );
        // The next controller inherits nothing and cannot answer the cancelled requests.
        let out = attach(&mut r, B, page, Role::Controller);
        assert!(
            !out.iter()
                .any(|(_, m)| matches!(m, HostToClient::Dialog(_) | HostToClient::Picker(_))),
            "{how}: nothing re-delivered"
        );
        r.handle(B, dialog_reply(dialog, 2));
        r.handle(B, picker_reply(picker, 2));
        assert_eq!(
            rejections(&drain(&mut r), B),
            vec![RejectReason::StaleReply, RejectReason::StaleReply],
            "{how}: late replies are stale"
        );
        assert_eq!(answers(&r, page).len(), 2, "{how}: never answered twice");
    }
}

#[test]
fn a_document_commit_cancels_its_dialogs_and_pickers() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    let (dialog, picker, _) = open_both(&mut r, page);
    r.handle(A, navigate(page, 1, "https://a.test/next"));
    drain(&mut r);
    assert_eq!(
        answers(&r, page),
        vec![("d", dialog.0, 0), ("p", picker.0, 0)],
        "the replaced document's requests are cancelled once"
    );
    r.handle(A, dialog_reply(dialog, 1));
    r.handle(A, picker_reply(picker, 1));
    assert_eq!(
        rejections(&drain(&mut r), A),
        vec![RejectReason::StaleReply, RejectReason::StaleReply]
    );
    assert_eq!(answers(&r, page).len(), 2, "never answered twice");
}

#[test]
fn closing_evicting_crashing_or_shutting_down_cancels_dialogs_and_pickers() {
    for how in ["close", "evict", "crash", "shutdown"] {
        let mut r = registry();
        let page = create(&mut r, A, "https://a.test/");
        let (dialog, picker, _) = open_both(&mut r, page);
        let epoch = ControllerEpoch(1);
        match how {
            "close" => r.handle(A, ClientToHost::ClosePage { page, epoch }),
            "evict" => r.handle(A, ClientToHost::EvictPage { page, epoch }),
            "crash" => {
                r.handle(
                    A,
                    ClientToHost::Cdp(CdpRequest {
                        request: RequestId(9),
                        page,
                        epoch,
                        method: "Stub.crash".into(),
                        params: json!({}),
                    }),
                );
            }
            _ => r.handle(
                A,
                ClientToHost::ShutdownHost {
                    request: RequestId(9),
                },
            ),
        }
        drain(&mut r);
        assert!(r.page_ids().is_empty(), "{how}: the page is gone");
        assert_eq!(
            answers(&r, page),
            vec![("d", dialog.0, 0), ("p", picker.0, 0)],
            "{how}: cancelled exactly once before the page went"
        );
        r.handle(A, dialog_reply(dialog, 1));
        assert_eq!(
            rejections(&drain(&mut r), A),
            vec![RejectReason::StaleReply],
            "{how}: a late reply is stale"
        );
    }
}

#[test]
fn a_request_with_no_controller_is_cancelled_at_once() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    attach(&mut r, B, page, Role::Observer);
    r.handle(A, ClientToHost::Detach { page });
    drain(&mut r);
    let (dialog, picker, out) = open_both(&mut r, page);
    assert!(
        !out.iter()
            .any(|(_, m)| matches!(m, HostToClient::Dialog(_) | HostToClient::Picker(_))),
        "no one is told: observers never see dialogs or pickers"
    );
    assert_eq!(
        answers(&r, page),
        vec![("d", dialog.0, 0), ("p", picker.0, 0)],
        "cancelled at once, never queued"
    );
    let out = attach(&mut r, B, page, Role::Controller);
    assert!(
        !out.iter()
            .any(|(_, m)| matches!(m, HostToClient::Dialog(_) | HostToClient::Picker(_))),
        "a later controller inherits nothing"
    );
    r.handle(B, dialog_reply(dialog, 2));
    assert_eq!(
        rejections(&drain(&mut r), B),
        vec![RejectReason::StaleReply]
    );
    assert_eq!(answers(&r, page).len(), 2, "never answered twice");
}

#[test]
fn a_dialog_the_engine_dismissed_is_forgotten_unanswered() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    let (dialog, picker, _) = open_both(&mut r, page);
    r.backend_mut_for_tests().dismiss_dialog(page, dialog);
    drain(&mut r);
    r.handle(A, dialog_reply(dialog, 1));
    assert_eq!(
        rejections(&drain(&mut r), A),
        vec![RejectReason::StaleReply],
        "a late reply to a dismissed dialog is stale"
    );
    // Neither a later commit nor a lost controller answers it again.
    r.handle(A, navigate(page, 1, "https://a.test/next"));
    r.disconnected(A);
    drain(&mut r);
    assert_eq!(
        answers(&r, page),
        vec![("p", picker.0, 0)],
        "the dismissed dialog is never answered; the picker is cancelled once"
    );
}

#[test]
fn console_rules_match_by_substring() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.handle(
        A,
        ClientToHost::SetPolicy {
            page,
            epoch: ControllerEpoch(1),
            policy: PagePolicy {
                console: vec![ConsoleRule {
                    levels: vec![],
                    origin: Some("https://a.test".into()),
                    message_contains: Some("bridge:".into()),
                    action: ConsoleAction::Forward,
                }],
                ..PagePolicy::default()
            },
        },
    );
    for message in ["x bridge:1", "noise"] {
        r.handle(
            A,
            ClientToHost::Cdp(CdpRequest {
                request: RequestId(5),
                page,
                epoch: ControllerEpoch(1),
                method: "Stub.console".into(),
                params: json!({"message": message}),
            }),
        );
    }
    let consoles: Vec<Option<String>> = drain(&mut r)
        .into_iter()
        .filter_map(|(_, m)| match m {
            HostToClient::Console { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert_eq!(
        consoles,
        vec![Some("x bridge:1".to_owned())],
        "only the match"
    );
}

#[test]
fn close_evict_and_shutdown_end_pages() {
    let mut r = registry();
    let a = create(&mut r, A, "https://a.test/");
    let b = create(&mut r, A, "https://b.test/");
    let c = create(&mut r, A, "https://c.test/");
    r.handle(
        A,
        ClientToHost::ClosePage {
            page: a,
            epoch: ControllerEpoch(1),
        },
    );
    r.handle(
        A,
        ClientToHost::EvictPage {
            page: b,
            epoch: ControllerEpoch(1),
        },
    );
    let out = drain(&mut r);
    assert!(
        out.contains(&(
            A,
            HostToClient::PageClosed {
                page: a,
                reason: CloseReason::Closed
            }
        )),
        "closed"
    );
    assert!(
        out.contains(&(
            A,
            HostToClient::PageClosed {
                page: b,
                reason: CloseReason::Evicted
            }
        )),
        "evicted"
    );
    r.handle(
        B,
        ClientToHost::ShutdownHost {
            request: RequestId(1),
        },
    );
    let out = drain(&mut r);
    assert!(
        out.contains(&(
            A,
            HostToClient::PageClosed {
                page: c,
                reason: CloseReason::HostShutdown
            }
        )),
        "shutdown"
    );
    assert!(
        r.is_shutting_down() && r.page_ids().is_empty(),
        "host empty"
    );
}

#[test]
fn invalid_profiles_and_sizes_are_refused() {
    let mut r = registry();
    for (profile, width) in [
        (
            ProfileSelector::Persistent {
                name: "../x".into(),
            },
            32,
        ),
        (
            ProfileSelector::Persistent {
                name: String::new(),
            },
            32,
        ),
        (ProfileSelector::Shared, 0),
    ] {
        r.handle(
            A,
            ClientToHost::CreatePage {
                request: RequestId(1),
                url: "https://a.test/".into(),
                profile,
                policy: PagePolicy::default(),
                width,
                height: 16,
                scale_milli: 2000,
            },
        );
    }
    assert_eq!(
        rejections(&drain(&mut r), A),
        vec![RejectReason::InvalidArgument; 3],
        "all refused"
    );
    let page = create(&mut r, A, "https://a.test/");
    let _ = page;
    r.handle(
        A,
        ClientToHost::CreatePage {
            request: RequestId(1),
            url: "https://a.test/".into(),
            profile: ProfileSelector::Persistent {
                name: "panel.orbit-1".into(),
            },
            policy: PagePolicy::default(),
            width: 32,
            height: 16,
            scale_milli: 2000,
        },
    );
    drain(&mut r);
    assert_eq!(
        r.profile(PageId(2)),
        Some(&ProfileSelector::Persistent {
            name: "panel.orbit-1".into()
        }),
        "named profile kept"
    );
}

/// The stub, except that scripts and CDP commands answer later and tests can add events.
#[derive(Default)]
struct Deferring {
    stub: StubBackend,
    js: Vec<Ticket>,
    cdp: Vec<Ticket>,
    extra: Vec<BackendEvent>,
}

impl PageBackend for Deferring {
    fn create_page(
        &mut self,
        page: PageId,
        spec: PageSpec<'_>,
    ) -> Result<(), crate::backend::BackendError> {
        self.stub.create_page(page, spec)
    }
    fn close_page(&mut self, page: PageId, reason: CloseReason) {
        self.stub.close_page(page, reason);
    }
    fn navigate(&mut self, page: PageId, url: &str) -> Result<(), crate::backend::BackendError> {
        self.stub.navigate(page, url)
    }
    fn edit_command(
        &mut self,
        page: PageId,
        command: EditCommand,
    ) -> Result<(), crate::backend::BackendError> {
        self.stub.edit_command(page, command)
    }
    fn history(&mut self, page: PageId, delta: i32) -> Result<(), crate::backend::BackendError> {
        self.stub.history(page, delta)
    }
    fn set_policy(
        &mut self,
        page: PageId,
        policy: &PagePolicy,
    ) -> Result<(), crate::backend::BackendError> {
        self.stub.set_policy(page, policy)
    }
    fn input(
        &mut self,
        page: PageId,
        event: &InputEvent,
    ) -> Result<(), crate::backend::BackendError> {
        self.stub.input(page, event)
    }
    fn resize(
        &mut self,
        page: PageId,
        w: u32,
        h: u32,
        s: u32,
    ) -> Result<(), crate::backend::BackendError> {
        self.stub.resize(page, w, h, s)
    }
    fn set_visible(
        &mut self,
        page: PageId,
        visible: bool,
        mode: HiddenMode,
    ) -> Result<(), crate::backend::BackendError> {
        self.stub.set_visible(page, visible, mode)
    }
    fn set_frame_rate(
        &mut self,
        page: PageId,
        frames_per_second: u32,
    ) -> Result<(), crate::backend::BackendError> {
        self.stub.set_frame_rate(page, frames_per_second)
    }
    fn set_navigation_origin(
        &mut self,
        page: PageId,
        origin: Option<&str>,
    ) -> Result<(), crate::backend::BackendError> {
        self.stub.set_navigation_origin(page, origin)
    }
    fn open_devtools(
        &mut self,
        parent: PageId,
        devtools: PageId,
        width: u32,
        height: u32,
        scale_milli: u32,
    ) -> Result<(), crate::backend::BackendError> {
        self.stub
            .open_devtools(parent, devtools, width, height, scale_milli)
    }
    fn inspect(&mut self, parent: PageId, x: f32, y: f32) {
        self.stub.inspect(parent, x, y);
    }
    fn devtools_emulation(&self, page: PageId) -> bool {
        self.stub.devtools_emulation(page)
    }
    fn answer_context_menu(&mut self, page: PageId, menu: MenuId, command: Option<i32>) {
        self.stub.answer_context_menu(page, menu, command);
    }
    fn execute_js(
        &mut self,
        ticket: Ticket,
        _page: PageId,
        _document: DocumentId,
        _origin: &str,
        _world: &ScriptWorld,
        _source: &str,
        _timeout_ms: u32,
    ) -> Option<JsOutcome> {
        self.js.push(ticket);
        None
    }
    fn cdp(
        &mut self,
        ticket: Ticket,
        _page: PageId,
        _m: &str,
        _p: &serde_json::Value,
    ) -> Option<CdpOutcome> {
        self.cdp.push(ticket);
        None
    }
    fn reset_emulation(&mut self, page: PageId) {
        self.stub.reset_emulation(page);
    }
    fn set_document_blob(&mut self, page: PageId, document: DocumentId, blob: Option<&OpaqueBlob>) {
        self.stub.set_document_blob(page, document, blob);
    }
    fn arm_document(
        &mut self,
        page: PageId,
        document: DocumentId,
        scripts: &[ArmedScript],
    ) -> Result<(), crate::backend::BackendError> {
        self.stub.arm_document(page, document, scripts)
    }
    fn bind_document(&mut self, page: PageId, commit: u64, document: DocumentId) {
        self.stub.bind_document(page, commit, document);
    }
    fn answer_dialog(&mut self, page: PageId, dialog: DialogId, accept: bool, text: Option<&str>) {
        self.stub.answer_dialog(page, dialog, accept, text);
    }
    fn answer_picker(&mut self, page: PageId, picker: PickerId, paths: &[String]) {
        self.stub.answer_picker(page, picker, paths);
    }
    fn has_new_frame(&mut self, page: PageId) -> bool {
        self.stub.has_new_frame(page)
    }
    fn paint(&mut self, page: PageId, frame_no: u64, w: u32, h: u32, bgra: &mut [u8]) {
        self.stub.paint(page, frame_no, w, h, bgra);
    }
    fn poll_events(&mut self) -> Vec<BackendEvent> {
        let mut events = self.stub.poll_events();
        events.append(&mut self.extra);
        events
    }
    fn begin_credential_lock(&mut self, page: PageId, document: DocumentId, ticket: Ticket) {
        self.stub.begin_credential_lock(page, document, ticket);
    }
    fn end_credential_lock(&mut self, page: PageId) {
        self.stub.end_credential_lock(page);
    }
    fn fill_credential(
        &mut self,
        ticket: Ticket,
        spec: FillSpec<'_>,
        timeout: Duration,
    ) -> Option<FillReport> {
        self.stub.fill_credential(ticket, spec, timeout)
    }
    fn seal_barrier(
        &mut self,
        ticket: Ticket,
        page: PageId,
        timeout: Duration,
    ) -> Option<Result<(), crate::backend::BackendError>> {
        self.stub.seal_barrier(ticket, page, timeout)
    }
}

fn deferring() -> Registry<Deferring> {
    let mut n = 0u32;
    Registry::with_token_source(
        Deferring::default(),
        Box::new(move || {
            n += 1;
            Some(format!("tok{n}"))
        }),
    )
}

fn pump(r: &mut Registry<Deferring>) -> Vec<(ConnId, HostToClient)> {
    r.pump_backend();
    r.take_outbound()
        .into_iter()
        .map(|o| (o.to, o.message))
        .collect()
}

fn js_results(out: &[(ConnId, HostToClient)]) -> Vec<(RequestId, JsOutcome)> {
    out.iter()
        .filter_map(|(_, m)| match m {
            HostToClient::JsResult { request, outcome } => Some((*request, outcome.clone())),
            _ => None,
        })
        .collect()
}

fn deferred_page(r: &mut Registry<Deferring>) -> (PageId, DocumentId) {
    r.handle(
        A,
        ClientToHost::CreatePage {
            request: RequestId(1),
            url: "https://a.test/".into(),
            profile: ProfileSelector::Shared,
            policy: PagePolicy::default(),
            width: 32,
            height: 16,
            scale_milli: 1000,
        },
    );
    pump(r);
    let page = r.page_ids()[0];
    let document = r.snapshot(page).and_then(|s| s.document).expect("document");
    (page, document)
}

fn run_js(r: &mut Registry<Deferring>, page: PageId, document: DocumentId, request: u64) {
    r.handle(
        A,
        ClientToHost::ExecuteJs(ExecuteJs {
            request: RequestId(request),
            page,
            epoch: ControllerEpoch(1),
            document,
            expected_origin: "https://a.test".into(),
            world: ScriptWorld::Main,
            source: "1".into(),
            timeout_ms: 100,
        }),
    );
}

#[test]
fn deferred_scripts_answer_by_ticket_and_fail_closed_when_their_page_closes() {
    let mut r = deferring();
    let (page, doc) = deferred_page(&mut r);

    run_js(&mut r, page, doc, 10);
    assert!(
        js_results(&pump(&mut r)).is_empty(),
        "no answer before the backend's"
    );
    let ticket = r.backend().js[0];
    r.backend_mut_for_tests()
        .extra
        .push(BackendEvent::JsCompleted {
            ticket,
            outcome: JsOutcome::Value { json: "1".into() },
        });
    assert_eq!(
        js_results(&pump(&mut r)),
        vec![(RequestId(10), JsOutcome::Value { json: "1".into() })]
    );
    r.backend_mut_for_tests()
        .extra
        .push(BackendEvent::JsCompleted {
            ticket,
            outcome: JsOutcome::Value { json: "2".into() },
        });
    assert!(
        js_results(&pump(&mut r)).is_empty(),
        "a ticket answers once"
    );

    // The backend knows only that the document changed; the registry names the current one.
    run_js(&mut r, page, doc, 11);
    pump(&mut r);
    let ticket = r.backend().js[1];
    r.handle(A, navigate(page, 1, "https://a.test/2"));
    pump(&mut r);
    let current = r.snapshot(page).and_then(|s| s.document);
    r.backend_mut_for_tests()
        .extra
        .push(BackendEvent::JsCompleted {
            ticket,
            outcome: JsOutcome::DocumentChanged { current: None },
        });
    assert_eq!(
        js_results(&pump(&mut r)),
        vec![(RequestId(11), JsOutcome::DocumentChanged { current })]
    );

    // Pending requests of a page that closes are answered at once, and closed.
    let current = current.expect("document");
    run_js(&mut r, page, current, 12);
    r.handle(
        A,
        ClientToHost::Cdp(CdpRequest {
            request: RequestId(13),
            page,
            epoch: ControllerEpoch(1),
            method: "Runtime.evaluate".into(),
            params: json!({}),
        }),
    );
    r.handle(
        A,
        ClientToHost::ClosePage {
            page,
            epoch: ControllerEpoch(1),
        },
    );
    let out = pump(&mut r);
    assert_eq!(
        js_results(&out),
        vec![(RequestId(12), JsOutcome::DocumentChanged { current: None })]
    );
    assert!(out.iter().any(|(_, m)| matches!(
        m,
        HostToClient::CdpResult {
            request: RequestId(13),
            outcome: CdpOutcome::Error { .. },
            ..
        }
    )));
    let late = r.backend().js[2];
    r.backend_mut_for_tests()
        .extra
        .push(BackendEvent::JsCompleted {
            ticket: late,
            outcome: JsOutcome::Value {
                json: "late".into(),
            },
        });
    assert!(
        js_results(&pump(&mut r)).is_empty(),
        "a late answer is dropped"
    );
}

#[test]
fn only_the_commit_that_claimed_the_arm_gets_its_id_and_tokens() {
    let mut r = deferring();
    let (page, _) = deferred_page(&mut r);
    for (id, origin) in [("a", "https://a.test"), ("b", "https://b.test")] {
        r.handle(
            A,
            ClientToHost::RegisterScriptTemplate {
                page,
                epoch: ControllerEpoch(1),
                template: ScriptTokenTemplate {
                    id: id.into(),
                    source: "start(__T__)".into(),
                    placeholder: "__T__".into(),
                    world: ScriptWorld::Main,
                    origins: ScriptOrigins::Exact {
                        origins: vec![origin.into()],
                    },
                    all_frames: false,
                },
            },
        );
    }
    pump(&mut r);
    let tokens = |out: &[(ConnId, HostToClient)]| -> Vec<(DocumentId, String)> {
        out.iter()
            .filter_map(|(_, m)| match m {
                HostToClient::DocumentToken {
                    document, template, ..
                } => Some((*document, template.clone())),
                _ => None,
            })
            .collect()
    };

    // A commit that claimed the arm: its id, and tokens only for the scripts that ran.
    r.handle(A, navigate(page, 1, "https://a.test/claimed"));
    let out = pump(&mut r);
    let claimed = r.snapshot(page).and_then(|s| s.document).expect("document");
    assert_eq!(tokens(&out), vec![(claimed, "a".into())]);

    // A commit that found no arm, or a stale one: a fresh id and no token.
    for armed in [None, Some(DocumentId(1))] {
        r.backend_mut_for_tests()
            .extra
            .push(BackendEvent::DocumentCommitted {
                page,
                commit: 99,
                armed,
                injected: vec!["a".into()],
                url: "https://a.test/unarmed".into(),
                origin: "https://a.test".into(),
                can_go_back: true,
                can_go_forward: false,
            });
        let out = pump(&mut r);
        let fresh = r.snapshot(page).and_then(|s| s.document).expect("document");
        assert!(fresh > claimed, "{armed:?}");
        assert!(
            tokens(&out).is_empty(),
            "{armed:?}: no token for an unarmed document"
        );
        assert_eq!(r.token_count(page), 0);
    }
}

// ---------------------------------------------------------------------------------------------
// DevTools companions and right-click menus
// ---------------------------------------------------------------------------------------------

fn open_devtools(page: PageId, epoch: u64, at: Option<(f32, f32)>) -> ClientToHost {
    ClientToHost::OpenDevTools {
        page,
        epoch: ControllerEpoch(epoch),
        inspect_at: at,
    }
}

/// The companion `DevToolsAttached` announced to `to`, and whether its ring followed it.
fn attached_companion(
    out: &[(ConnId, HostToClient)],
    to: ConnId,
) -> (PageId, ControllerEpoch, bool) {
    let at = out
        .iter()
        .position(|(c, m)| *c == to && matches!(m, HostToClient::DevToolsAttached { .. }))
        .expect("DevToolsAttached");
    let HostToClient::DevToolsAttached {
        snapshot, epoch, ..
    } = &out[at].1
    else {
        unreachable!()
    };
    let ring_after = out[at..].iter().any(|(c, m)| {
        *c == to && matches!(m, HostToClient::FrameRing(r) if r.page == snapshot.page)
    });
    let ring_before = out[..at]
        .iter()
        .any(|(_, m)| matches!(m, HostToClient::FrameRing(r) if r.page == snapshot.page));
    (snapshot.page, *epoch, ring_after && !ring_before)
}

fn menus(out: &[(ConnId, HostToClient)], to: ConnId) -> Vec<ContextMenuRequest> {
    out.iter()
        .filter(|(c, _)| *c == to)
        .filter_map(|(_, m)| match m {
            HostToClient::ContextMenu(menu) => Some(menu.clone()),
            _ => None,
        })
        .collect()
}

fn closed_menus(out: &[(ConnId, HostToClient)], to: ConnId) -> Vec<MenuId> {
    out.iter()
        .filter(|(c, _)| *c == to)
        .filter_map(|(_, m)| match m {
            HostToClient::ContextMenuClosed { id, .. } => Some(*id),
            _ => None,
        })
        .collect()
}

fn menu_answers(r: &Registry<StubBackend>) -> Vec<(MenuId, Option<i32>)> {
    r.backend()
        .answers()
        .iter()
        .filter_map(|a| match a {
            StubAnswer::Menu { menu, command, .. } => Some((*menu, *command)),
            _ => None,
        })
        .collect()
}

fn reply_menu(id: MenuId, epoch: u64, command: Option<i32>) -> ClientToHost {
    ClientToHost::ContextMenuReply(ContextMenuReply {
        id,
        epoch: ControllerEpoch(epoch),
        command,
    })
}

#[test]
fn devtools_is_a_companion_announced_before_its_ring_and_reused() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    drain(&mut r);
    r.handle(A, open_devtools(page, 1, None));
    let out = drain(&mut r);
    let (companion, epoch, ordered) = attached_companion(&out, A);
    assert!(ordered, "the ring follows the announcement");
    assert_eq!(epoch, ControllerEpoch(1), "the parent's epoch");
    let parent = r.snapshot(page).expect("parent");
    assert!(parent.devtools_open);
    assert_eq!(parent.devtools, Some(companion));
    let snapshot = r.snapshot(companion).expect("companion");
    assert_eq!(snapshot.devtools_parent, Some(page));
    assert_eq!(snapshot.controller_epoch, Some(ControllerEpoch(1)));
    assert_eq!(snapshot.url, conn_web::host_page::DEVTOOLS_FRONTEND_URL);

    // The companion takes input and resizes under the parent's epoch.
    r.handle(
        A,
        ClientToHost::Resize {
            page: companion,
            epoch: ControllerEpoch(1),
            width: 40,
            height: 20,
            scale_milli: 2000,
        },
    );
    assert!(rejections(&drain(&mut r), A).is_empty());
    // It cannot be navigated, or given DevTools of its own.
    r.handle(A, navigate(companion, 1, "https://evil.test/"));
    r.handle(A, open_devtools(companion, 1, None));
    assert_eq!(
        rejections(&drain(&mut r), A),
        [RejectReason::InvalidArgument, RejectReason::InvalidArgument]
    );

    // A repeat open reuses it, announces it again, and inspects.
    r.handle(A, open_devtools(page, 1, Some((5.0, 6.0))));
    let out = drain(&mut r);
    let (again, _, ordered) = attached_companion(&out, A);
    assert_eq!(again, companion, "the same companion");
    assert!(ordered);
    assert_eq!(r.page_ids(), [page, companion], "no second companion");
    assert_eq!(
        stub_state(&mut r, A, page, 1)["inspected"],
        json!([[5.0, 6.0]])
    );

    // Detaching the companion's handle keeps it; CloseDevTools closes it.
    r.handle(A, ClientToHost::Detach { page: companion });
    assert!(r.snapshot(companion).is_some());
    r.handle(
        A,
        ClientToHost::CloseDevTools {
            page,
            epoch: ControllerEpoch(1),
        },
    );
    let out = drain(&mut r);
    assert!(out.iter().any(|(c, m)| *c == A
        && matches!(m, HostToClient::PageClosed { page: p, .. } if *p == companion)));
    assert!(r.snapshot(companion).is_none());
    let parent = r.snapshot(page).expect("parent");
    assert!(!parent.devtools_open);
    assert_eq!(parent.devtools, None);
    r.handle(A, open_devtools(page, 1, None));
    let (reopened, _, _) = attached_companion(&drain(&mut r), A);
    assert_ne!(reopened, companion, "a reopened companion is a new page");
}

#[test]
fn a_companion_has_no_authority_of_its_own() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.handle(A, open_devtools(page, 1, None));
    let (companion, _, _) = attached_companion(&drain(&mut r), A);
    // B cannot take the companion's control, and cannot drive it with the parent's epoch.
    let out = attach(&mut r, B, companion, Role::Controller);
    assert_eq!(rejections(&out, B), [RejectReason::InvalidArgument]);
    r.handle(
        B,
        ClientToHost::Resize {
            page: companion,
            epoch: ControllerEpoch(1),
            width: 40,
            height: 20,
            scale_milli: 2000,
        },
    );
    assert_eq!(
        rejections(&drain(&mut r), B),
        [RejectReason::WrongConnection]
    );
    // Watching is allowed.
    let out = attach(&mut r, B, companion, Role::Observer);
    assert!(rejections(&out, B).is_empty());

    // Taking over the parent closes the companion; its ring is retired.
    let out = attach(&mut r, B, page, Role::Controller);
    assert!(out.iter().any(|(c, m)| *c == A
        && matches!(m, HostToClient::PageClosed { page: p, .. } if *p == companion)));
    assert!(r.snapshot(companion).is_none());
    r.handle(
        A,
        ClientToHost::Resize {
            page: companion,
            epoch: ControllerEpoch(1),
            width: 40,
            height: 20,
            scale_milli: 2000,
        },
    );
    assert_eq!(rejections(&drain(&mut r), A), [RejectReason::UnknownPage]);
}

#[test]
fn companions_close_with_their_parent_and_its_controller() {
    for end in ["close", "detach", "disconnect"] {
        let mut r = registry();
        let page = create(&mut r, A, "https://a.test/");
        r.handle(A, open_devtools(page, 1, None));
        let (companion, _, _) = attached_companion(&drain(&mut r), A);
        match end {
            "close" => r.handle(
                A,
                ClientToHost::ClosePage {
                    page,
                    epoch: ControllerEpoch(1),
                },
            ),
            "detach" => r.handle(A, ClientToHost::Detach { page }),
            _ => r.disconnected(A),
        }
        drain(&mut r);
        assert!(
            r.snapshot(companion).is_none(),
            "{end} closes the companion"
        );
    }
}

#[test]
fn frontend_emulation_is_reset_at_takeover() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.handle(A, open_devtools(page, 1, None));
    drain(&mut r);
    // The frontend set an override; the registry's own record of the controller's is empty.
    stub_state(&mut r, A, page, 1);
    r.handle(
        A,
        ClientToHost::Cdp(CdpRequest {
            request: RequestId(5),
            page,
            epoch: ControllerEpoch(1),
            method: "Stub.frontendEmulation".into(),
            params: json!({}),
        }),
    );
    drain(&mut r);
    assert!(r.backend().devtools_emulation(page));
    attach(&mut r, B, page, Role::Controller);
    assert!(
        !r.backend().devtools_emulation(page),
        "takeover resets the frontend's emulation too"
    );
}

#[test]
fn menus_route_to_the_controller_and_are_answered_exactly_once() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    drain(&mut r);
    let menu = r.backend_mut_for_tests().open_menu(page, 10.0, 20.0);
    let out = drain(&mut r);
    let offered = menus(&out, A);
    assert_eq!(offered.len(), 1);
    assert_eq!(offered[0].id, menu);
    assert_eq!(offered[0].epoch, ControllerEpoch(1));
    assert_eq!((offered[0].x, offered[0].y), (10.0, 20.0));
    assert_eq!(r.pending_menus(), 1);

    // An observer, a disabled command and an unknown one are refused.
    attach(&mut r, B, page, Role::Observer);
    r.handle(B, reply_menu(menu, 1, Some(STUB_RELOAD_COMMAND)));
    assert_eq!(rejections(&drain(&mut r), B), [RejectReason::NotController]);
    assert_eq!(r.pending_menus(), 1, "a refused sender consumes nothing");
    r.handle(A, reply_menu(menu, 1, Some(STUB_RELOAD_COMMAND)));
    r.handle(A, reply_menu(menu, 1, Some(STUB_RELOAD_COMMAND)));
    assert_eq!(rejections(&drain(&mut r), A), [RejectReason::StaleReply]);
    assert_eq!(menu_answers(&r), [(menu, Some(STUB_RELOAD_COMMAND))]);

    let disabled = r.backend_mut_for_tests().open_menu(page, 1.0, 1.0);
    drain(&mut r);
    r.handle(A, reply_menu(disabled, 1, Some(STUB_BACK_COMMAND)));
    assert_eq!(
        rejections(&drain(&mut r), A),
        [RejectReason::InvalidArgument]
    );
    assert_eq!(menu_answers(&r)[1], (disabled, None), "cancelled, once");

    let cancelled = r.backend_mut_for_tests().open_menu(page, 1.0, 1.0);
    drain(&mut r);
    r.handle(A, reply_menu(cancelled, 1, None));
    drain(&mut r);
    assert_eq!(menu_answers(&r)[2], (cancelled, None));
    assert_eq!(r.pending_menus(), 0);
}

#[test]
fn inspect_from_a_menu_opens_devtools_without_running_the_command() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    drain(&mut r);
    let menu = r.backend_mut_for_tests().open_menu(page, 30.0, 40.0);
    drain(&mut r);
    r.handle(A, reply_menu(menu, 1, Some(INSPECT_COMMAND_ID)));
    let out = drain(&mut r);
    let (companion, _, ordered) = attached_companion(&out, A);
    assert!(ordered);
    assert_eq!(
        menu_answers(&r),
        [(menu, None)],
        "the menu is consumed, never run engine-side"
    );
    assert_eq!(
        stub_state(&mut r, A, page, 1)["inspected"],
        json!([[30.0, 40.0]])
    );
    // Again: the same companion, a second inspect.
    let menu = r.backend_mut_for_tests().open_menu(page, 1.0, 2.0);
    drain(&mut r);
    r.handle(A, reply_menu(menu, 1, Some(INSPECT_COMMAND_ID)));
    let (again, _, _) = attached_companion(&drain(&mut r), A);
    assert_eq!(again, companion);
    assert_eq!(
        stub_state(&mut r, A, page, 1)["inspected"],
        json!([[30.0, 40.0], [1.0, 2.0]])
    );
}

#[test]
fn menus_are_cancelled_when_their_controller_or_document_goes() {
    // Takeover.
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    drain(&mut r);
    let menu = r.backend_mut_for_tests().open_menu(page, 1.0, 1.0);
    drain(&mut r);
    let out = attach(&mut r, B, page, Role::Controller);
    assert_eq!(closed_menus(&out, A), [menu], "the old controller is told");
    assert!(menus(&out, B).is_empty(), "menus are not inherited");
    assert_eq!(menu_answers(&r), [(menu, None)]);
    r.handle(B, reply_menu(menu, 2, Some(STUB_RELOAD_COMMAND)));
    r.handle(A, reply_menu(menu, 1, Some(STUB_RELOAD_COMMAND)));
    let out = drain(&mut r);
    assert_eq!(rejections(&out, B), [RejectReason::StaleReply]);
    assert_eq!(rejections(&out, A), [RejectReason::StaleReply]);

    // Navigation, then close; and a menu with no controller is cancelled at once.
    let menu = r.backend_mut_for_tests().open_menu(page, 1.0, 1.0);
    drain(&mut r);
    r.handle(B, navigate(page, 2, "https://b.test/"));
    assert_eq!(closed_menus(&drain(&mut r), B), [menu]);
    let menu = r.backend_mut_for_tests().open_menu(page, 1.0, 1.0);
    drain(&mut r);
    r.handle(
        B,
        ClientToHost::ClosePage {
            page,
            epoch: ControllerEpoch(2),
        },
    );
    assert_eq!(closed_menus(&drain(&mut r), B), [menu]);
    assert_eq!(r.pending_menus(), 0);

    let page = create(&mut r, A, "https://c.test/");
    r.handle(A, ClientToHost::Detach { page });
    drain(&mut r);
    let orphan = r.backend_mut_for_tests().open_menu(page, 1.0, 1.0);
    let out = drain(&mut r);
    assert!(menus(&out, A).is_empty());
    assert_eq!(menu_answers(&r).last(), Some(&(orphan, None)));

    // Disconnect, and an engine-side dismissal.
    let page = create(&mut r, A, "https://d.test/");
    drain(&mut r);
    let menu = r.backend_mut_for_tests().open_menu(page, 1.0, 1.0);
    drain(&mut r);
    r.disconnected(A);
    drain(&mut r);
    assert_eq!(menu_answers(&r).last(), Some(&(menu, None)));
    let page = create(&mut r, B, "https://e.test/");
    drain(&mut r);
    let menu = r.backend_mut_for_tests().open_menu(page, 1.0, 1.0);
    drain(&mut r);
    r.handle(
        B,
        ClientToHost::Cdp(CdpRequest {
            request: RequestId(9),
            page,
            epoch: ControllerEpoch(1),
            method: "Stub.dismissMenu".into(),
            params: json!({ "menu": menu.0 }),
        }),
    );
    assert_eq!(closed_menus(&drain(&mut r), B), [menu]);
    let answered = menu_answers(&r).len();
    r.handle(B, reply_menu(menu, 1, None));
    assert_eq!(rejections(&drain(&mut r), B), [RejectReason::StaleReply]);
    assert_eq!(
        menu_answers(&r).len(),
        answered,
        "a dismissed menu is never answered"
    );
}

// --- v4: panel isolation, visibility, frame rate, navigation origin, page signals, blobs ---

fn panel(mounted: &str, bridge: Option<&str>) -> PagePolicy {
    PagePolicy {
        network: Some(NetworkPolicy::Panel(PanelNetworkPolicy {
            mounted_origin: Some(mounted.into()),
            bridge_origin: bridge.map(str::to_owned),
        })),
        ..PagePolicy::default()
    }
}

fn rules(origin: &str) -> PagePolicy {
    PagePolicy {
        network: Some(NetworkPolicy::Rules(RuleNetworkPolicy {
            rules: vec![NetworkRule {
                origin: origin.into(),
                kinds: Vec::new(),
                verdict: Verdict::Allow,
            }],
            default: Verdict::Block,
            content_security_policy: None,
        })),
        ..PagePolicy::default()
    }
}

fn persistent(name: &str) -> ProfileSelector {
    ProfileSelector::Persistent { name: name.into() }
}

/// Creates a page and returns it, or the rejection.
fn try_create(
    r: &mut Registry<StubBackend>,
    conn: ConnId,
    profile: ProfileSelector,
    policy: PagePolicy,
) -> Result<PageId, RejectReason> {
    r.handle(
        conn,
        ClientToHost::CreatePage {
            request: RequestId(1),
            url: "http://127.0.0.1:5173/".into(),
            profile,
            policy,
            width: 32,
            height: 16,
            scale_milli: 2000,
        },
    );
    let out = drain(r);
    out.iter()
        .find_map(|(_, m)| match m {
            HostToClient::Attached { snapshot, .. } => Some(Ok(snapshot.page)),
            HostToClient::Rejected { reason, .. } => Some(Err(*reason)),
            _ => None,
        })
        .expect("an answer")
}

fn set_policy(page: PageId, epoch: u64, policy: PagePolicy) -> ClientToHost {
    ClientToHost::SetPolicy {
        page,
        epoch: ControllerEpoch(epoch),
        policy,
    }
}

#[test]
fn panel_policies_are_validated_normalized_and_need_a_persistent_profile() {
    let mut r = registry();
    let shared = try_create(
        &mut r,
        A,
        ProfileSelector::Shared,
        panel("http://127.0.0.1:5173", None),
    );
    assert_eq!(shared, Err(RejectReason::InvalidArgument), "shared profile");
    for (mounted, bridge) in [
        ("http://panel.test", None),
        ("https://user@panel.test", None),
        ("https:///", None),
        ("ftp://127.0.0.1", None),
        ("https://panel.test", Some("https://127.0.0.1:1")),
        ("https://panel.test", Some("http://panel.test:1")),
        ("https://panel.test", Some("http://u:p@127.0.0.1:1")),
    ] {
        assert_eq!(
            try_create(&mut r, A, persistent("p"), panel(mounted, bridge)),
            Err(RejectReason::InvalidArgument),
            "{mounted} {bridge:?}"
        );
    }
    let page = try_create(
        &mut r,
        A,
        persistent("p"),
        panel("http://LOCALHOST:5173/app?x", Some("http://[::1]:40000/")),
    )
    .expect("valid panel");
    let state = stub_state(&mut r, A, page, 1);
    assert_eq!(
        state["network"],
        json!({
            "mode": "panel",
            "mounted_origin": "http://localhost:5173",
            "bridge_origin": "http://[::1]:40000",
        }),
        "the engine sees normalized origins"
    );
}

#[test]
fn a_panel_profile_is_never_shared_with_another_policy_in_either_order() {
    let a = panel("http://127.0.0.1:5173", Some("http://127.0.0.1:40000"));
    let a_spelled = panel(
        "http://127.0.0.1:5173/other",
        Some("http://127.0.0.1:40000/x"),
    );
    let b = panel("http://127.0.0.1:5174", Some("http://127.0.0.1:40000"));

    // Panel first: other panels, rule pages and unrestricted pages are refused.
    let mut r = registry();
    let first = try_create(&mut r, A, persistent("p"), a.clone()).expect("first panel");
    assert!(
        try_create(&mut r, A, persistent("p"), a_spelled).is_ok(),
        "same panel"
    );
    for other in [b.clone(), rules("https://x.test"), PagePolicy::default()] {
        assert_eq!(
            try_create(&mut r, A, persistent("p"), other.clone()),
            Err(RejectReason::InvalidArgument),
            "{other:?}"
        );
    }
    // The panel's engine-side policy is untouched by the refusals.
    let state = stub_state(&mut r, A, first, 1);
    assert_eq!(state["network"]["mounted_origin"], "http://127.0.0.1:5173");
    assert_eq!(r.backend().answers().len(), 0);
    // Other profiles are unaffected.
    assert!(try_create(&mut r, A, persistent("q"), b).is_ok());
    assert!(try_create(&mut r, A, ProfileSelector::Shared, PagePolicy::default()).is_ok());

    // Rule or unrestricted first: no panel joins.
    for first_policy in [rules("https://x.test"), PagePolicy::default()] {
        let mut r = registry();
        let first = try_create(&mut r, A, persistent("p"), first_policy.clone()).expect("first");
        assert_eq!(
            try_create(&mut r, A, persistent("p"), a.clone()),
            Err(RejectReason::InvalidArgument),
            "a panel cannot join a profile in use by {first_policy:?}"
        );
        // Rule and unrestricted pages still share as before.
        assert!(try_create(&mut r, A, persistent("p"), rules("https://y.test")).is_ok());
        assert!(try_create(&mut r, A, persistent("p"), PagePolicy::default()).is_ok());
        let state = stub_state(&mut r, A, first, 1);
        assert_eq!(
            state["network"],
            serde_json::to_value(&first_policy.network).expect("json")
        );
    }

    // Once every panel page of a profile is gone, the profile is free again.
    let mut r = registry();
    let only = try_create(&mut r, A, persistent("p"), a).expect("panel");
    r.handle(
        A,
        ClientToHost::ClosePage {
            page: only,
            epoch: ControllerEpoch(1),
        },
    );
    drain(&mut r);
    assert!(try_create(&mut r, A, persistent("p"), PagePolicy::default()).is_ok());
}

#[test]
fn set_policy_keeps_the_mode_and_the_panel_origins() {
    let mut r = registry();
    let panel_page = try_create(
        &mut r,
        A,
        persistent("p"),
        panel("http://127.0.0.1:5173", Some("http://127.0.0.1:40000")),
    )
    .expect("panel");
    let rule_page = try_create(&mut r, A, persistent("r"), rules("https://a.test")).expect("rules");
    let open_page = try_create(&mut r, A, ProfileSelector::Shared, PagePolicy::default())
        .expect("unrestricted");

    for (page, next) in [
        // Losing or switching a panel, or changing its origins.
        (panel_page, PagePolicy::default()),
        (panel_page, rules("http://127.0.0.1:5173")),
        (
            panel_page,
            panel("http://127.0.0.1:5174", Some("http://127.0.0.1:40000")),
        ),
        (
            panel_page,
            panel("http://127.0.0.1:5173", Some("http://127.0.0.1:40001")),
        ),
        (panel_page, panel("http://127.0.0.1:5173", None)),
        // Rule pages cannot lose their policy or become panels.
        (rule_page, PagePolicy::default()),
        (rule_page, panel("http://127.0.0.1:5173", None)),
        // Unrestricted pages cannot gain one.
        (open_page, rules("https://a.test")),
        (open_page, panel("http://127.0.0.1:5173", None)),
    ] {
        r.handle(A, set_policy(page, 1, next.clone()));
        let out = drain(&mut r);
        assert_eq!(
            rejections(&out, A),
            vec![RejectReason::InvalidArgument],
            "{page:?} -> {next:?}"
        );
    }
    let state = stub_state(&mut r, A, panel_page, 1);
    assert_eq!(state["network"]["bridge_origin"], "http://127.0.0.1:40000");

    // Rule replacement and an equal panel (spelled differently) are fine.
    r.handle(A, set_policy(rule_page, 1, rules("https://b.test")));
    r.handle(
        A,
        set_policy(
            panel_page,
            1,
            PagePolicy {
                popups: conn_web_proto::PopupPolicy::RequestTab,
                ..panel("http://127.0.0.1:5173/", Some("http://127.0.0.1:40000/"))
            },
        ),
    );
    r.handle(A, set_policy(open_page, 1, PagePolicy::default()));
    let out = drain(&mut r);
    assert!(rejections(&out, A).is_empty(), "{out:?}");
    let state = stub_state(&mut r, A, rule_page, 1);
    assert_eq!(
        state["network"]["rules"][0]["origin"], "https://b.test",
        "rules replaced"
    );
}

#[test]
fn new_mutations_need_the_controlling_connection_and_the_current_epoch() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    attach(&mut r, B, page, Role::Observer);
    let commands = |epoch: u64| {
        let epoch = ControllerEpoch(epoch);
        vec![
            ClientToHost::SetVisible {
                page,
                epoch,
                visible: false,
                hidden_mode: HiddenMode::KeepRunning,
            },
            ClientToHost::SetFrameRate {
                page,
                epoch,
                frames_per_second: 30,
            },
            ClientToHost::SetNavigationOrigin {
                page,
                epoch,
                origin: Some("https://a.test".into()),
            },
            ClientToHost::SetPolicy {
                page,
                epoch,
                policy: PagePolicy::default(),
            },
            ClientToHost::SetDocumentBlob {
                page,
                epoch,
                document: DocumentId(1),
                expected_origin: "https://a.test".into(),
                blob: OpaqueBlob(vec![1]),
            },
        ]
    };
    let n = commands(1).len();
    for command in commands(1) {
        r.handle(B, command);
    }
    for command in commands(1) {
        r.handle(C, command);
    }
    for command in commands(0) {
        r.handle(A, command);
    }
    let out = drain(&mut r);
    assert_eq!(rejections(&out, B), vec![RejectReason::NotController; n]);
    assert_eq!(rejections(&out, C), vec![RejectReason::WrongConnection; n]);
    assert_eq!(rejections(&out, A), vec![RejectReason::StaleEpoch; n]);
    let state = stub_state(&mut r, A, page, 1);
    assert_eq!(
        (
            &state["visible"],
            &state["frame_rate"],
            &state["navigation_origin"],
            &state["blob"]
        ),
        (&json!(true), &json!(60), &Value::Null, &Value::Null),
        "nothing refused reached the engine"
    );
}

#[test]
fn visibility_frame_rate_and_navigation_origin_reach_the_engine() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    let epoch = ControllerEpoch(1);
    r.handle(
        A,
        ClientToHost::SetVisible {
            page,
            epoch,
            visible: false,
            hidden_mode: HiddenMode::KeepRunning,
        },
    );
    r.handle(
        A,
        ClientToHost::SetFrameRate {
            page,
            epoch,
            frames_per_second: 30,
        },
    );
    r.handle(
        A,
        ClientToHost::SetNavigationOrigin {
            page,
            epoch,
            origin: Some("HTTPS://A.test:443/path".into()),
        },
    );
    assert!(rejections(&drain(&mut r), A).is_empty());
    let state = stub_state(&mut r, A, page, 1);
    assert_eq!(state["visible"], false);
    assert_eq!(state["hidden_mode"], "keep_running");
    assert_eq!(state["frame_rate"], 30);
    assert_eq!(state["navigation_origin"], "https://a.test");

    // A hidden page switches mode in place; `None` lifts the hold.
    r.handle(
        A,
        ClientToHost::SetVisible {
            page,
            epoch,
            visible: false,
            hidden_mode: HiddenMode::Suspend,
        },
    );
    r.handle(
        A,
        ClientToHost::SetNavigationOrigin {
            page,
            epoch,
            origin: None,
        },
    );
    drain(&mut r);
    let state = stub_state(&mut r, A, page, 1);
    assert_eq!(state["hidden_mode"], "suspend");
    assert_eq!(state["navigation_origin"], Value::Null);

    for fps in [0, MAX_FRAME_RATE + 1] {
        r.handle(
            A,
            ClientToHost::SetFrameRate {
                page,
                epoch,
                frames_per_second: fps,
            },
        );
    }
    for origin in ["not a url", "https://user@a.test", "data:text/plain,x"] {
        r.handle(
            A,
            ClientToHost::SetNavigationOrigin {
                page,
                epoch,
                origin: Some(origin.into()),
            },
        );
    }
    let out = drain(&mut r);
    assert_eq!(
        rejections(&out, A),
        vec![RejectReason::InvalidArgument; 5],
        "out-of-range rates and invalid origins"
    );
    assert_eq!(stub_state(&mut r, A, page, 1)["frame_rate"], 30);
}

#[test]
fn document_blobs_are_bounded_and_returned_only_to_a_controller() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    let doc = document(&r, page);
    let set = |len: usize, byte: u8| ClientToHost::SetDocumentBlob {
        page,
        epoch: ControllerEpoch(1),
        document: doc,
        expected_origin: "https://a.test".into(),
        blob: OpaqueBlob(vec![byte; len]),
    };
    r.handle(A, set(MAX_DOCUMENT_BLOB_BYTES, 1));
    r.handle(A, set(MAX_DOCUMENT_BLOB_BYTES + 1, 2));
    let out = drain(&mut r);
    assert_eq!(rejections(&out, A), vec![RejectReason::InvalidArgument]);
    assert!(r.has_blob(page, doc));
    assert_eq!(
        stub_state(&mut r, A, page, 1)["blob"]["len"],
        MAX_DOCUMENT_BLOB_BYTES,
        "the oversize blob kept the previous one"
    );

    // An observer never sees it, in its Attached or any snapshot.
    let out = attach(&mut r, B, page, Role::Observer);
    for (to, message) in &out {
        match message {
            HostToClient::Attached { document_blob, .. } => {
                assert_eq!((*to, document_blob), (B, &None), "observer attach");
            }
            other => assert!(
                !format!("{other:?}").contains("OpaqueBlob"),
                "no blob in {other:?}"
            ),
        }
    }
    // A controller that takes over gets it back.
    let out = attach(&mut r, B, page, Role::Controller);
    let recovered = out.iter().find_map(|(to, m)| match m {
        HostToClient::Attached { document_blob, .. } if *to == B => Some(document_blob.clone()),
        _ => None,
    });
    assert_eq!(
        recovered,
        Some(Some(DocumentBlob {
            document: doc,
            blob: OpaqueBlob(vec![1; MAX_DOCUMENT_BLOB_BYTES]),
        }))
    );
    // A commit wipes it: the next controller attach recovers nothing.
    r.handle(B, navigate(page, 2, "https://a.test/next"));
    drain(&mut r);
    let out = attach(&mut r, A, page, Role::Controller);
    assert!(out.iter().all(|(_, m)| !matches!(
        m,
        HostToClient::Attached {
            document_blob: Some(_),
            ..
        }
    )));
}

#[test]
fn cursors_are_seeded_on_attach_and_sent_on_change() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.backend_mut_for_tests().emit(BackendEvent::CursorChanged {
        page,
        cursor: Cursor::Pointer,
    });
    r.backend_mut_for_tests().emit(BackendEvent::CursorChanged {
        page,
        cursor: Cursor::Pointer,
    });
    let out = drain(&mut r);
    let cursors: Vec<_> = out
        .iter()
        .filter(|(_, m)| matches!(m, HostToClient::CursorChanged { .. }))
        .collect();
    assert_eq!(cursors.len(), 1, "a repeat is not a change: {cursors:?}");
    let out = attach(&mut r, B, page, Role::Observer);
    assert!(out.iter().any(|(to, m)| *to == B
        && matches!(
            m,
            HostToClient::CursorChanged {
                cursor: Cursor::Pointer,
                ..
            }
        )));
}

#[test]
fn toolbar_responses_go_to_the_controller_and_load_events_to_everyone() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    attach(&mut r, B, page, Role::Observer);
    r.backend_mut_for_tests()
        .emit(BackendEvent::ToolbarResponse(ToolbarResponse {
            page,
            document: true,
            method: "GET".into(),
            url: "https://a.test/".into(),
            full: None,
            summary: None,
        }));
    r.backend_mut_for_tests()
        .emit(BackendEvent::Load(LoadEvent::Error {
            page,
            url: "https://a.test/frame".into(),
            code: -3,
            text: "net::ERR_ABORTED".into(),
            main_frame: false,
        }));
    let out = drain(&mut r);
    let toolbar: Vec<ConnId> = out
        .iter()
        .filter(|(_, m)| matches!(m, HostToClient::ToolbarResponse(_)))
        .map(|(to, _)| *to)
        .collect();
    assert_eq!(toolbar, vec![A], "controller only");
    let loads: Vec<ConnId> = out
        .iter()
        .filter(|(_, m)| matches!(m, HostToClient::Load(LoadEvent::Error { .. })))
        .map(|(to, _)| *to)
        .collect();
    assert_eq!(loads, vec![A, B]);
    // A navigation reports its start and end.
    r.handle(A, navigate(page, 1, "https://a.test/next"));
    let out = drain(&mut r);
    assert!(out.iter().any(|(_, m)| matches!(
        m,
        HostToClient::Load(LoadEvent::Start { url, .. }) if url == "https://a.test/next"
    )));
    assert!(
        out.iter()
            .any(|(_, m)| matches!(m, HostToClient::Load(LoadEvent::End { status: 200, .. })))
    );
}

#[test]
fn a_companion_cannot_set_a_navigation_origin() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.handle(A, open_devtools(page, 1, None));
    let out = drain(&mut r);
    let companion = out
        .iter()
        .find_map(|(_, m)| match m {
            HostToClient::DevToolsAttached { snapshot, .. } => Some(snapshot.page),
            _ => None,
        })
        .expect("companion");
    r.handle(
        A,
        ClientToHost::SetNavigationOrigin {
            page: companion,
            epoch: ControllerEpoch(1),
            origin: None,
        },
    );
    assert_eq!(
        rejections(&drain(&mut r), A),
        vec![RejectReason::InvalidArgument]
    );
}

// ---------------------------------------------------------------------------------------------
// Credential lock and atomic FillCredential
// ---------------------------------------------------------------------------------------------

const LOGIN: &str = "https://login.test/";
const LOGIN_ORIGIN: &str = "https://login.test";

/// Pumps until the backend has nothing more to say (seal, then the renderer's answer).
fn settle(r: &mut Registry<StubBackend>) -> Vec<(ConnId, HostToClient)> {
    let mut out = Vec::new();
    for _ in 0..4 {
        out.extend(drain(r));
    }
    out
}

fn fill_request(
    page: PageId,
    epoch: u64,
    document: DocumentId,
    field: CredentialField,
    lock: bool,
) -> ClientToHost {
    ClientToHost::FillCredential(FillCredential {
        req_id: RequestId(700),
        page,
        epoch: ControllerEpoch(epoch),
        document,
        expected_origin: LOGIN_ORIGIN.into(),
        field,
        target: CredentialTarget::Auto {
            prefer_focused: true,
        },
        value: CredentialSecret::new("correct horse \u{1F40E}"),
        lock_document: lock,
    })
}

fn fill_results(out: &[(ConnId, HostToClient)], to: ConnId) -> Vec<FillCredentialOutcome> {
    out.iter()
        .filter(|(c, _)| *c == to)
        .filter_map(|(_, m)| match m {
            HostToClient::FillCredentialResult { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect()
}

/// Index of the first message to `to` matching `pick`.
fn position(
    out: &[(ConnId, HostToClient)],
    to: ConnId,
    pick: impl Fn(&HostToClient) -> bool,
) -> usize {
    out.iter()
        .position(|(c, m)| *c == to && pick(m))
        .expect("message present")
}

fn locked_snapshot(m: &HostToClient, locked: bool) -> bool {
    matches!(m, HostToClient::Snapshot(s) if s.credential_locked == locked)
}

fn cdp(page: PageId, epoch: u64, method: &str, params: Value) -> ClientToHost {
    ClientToHost::Cdp(CdpRequest {
        request: RequestId(800),
        page,
        epoch: ControllerEpoch(epoch),
        method: method.into(),
        params,
    })
}

fn login_page(r: &mut Registry<StubBackend>) -> (PageId, DocumentId) {
    let page = create(r, A, LOGIN);
    drain(r);
    let doc = document(r, page);
    (page, doc)
}

fn lock_page(r: &mut Registry<StubBackend>, page: PageId, doc: DocumentId) {
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    let out = settle(r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::Filled { locked: true }]
    );
}

#[test]
fn a_locking_fill_publishes_the_lock_before_its_result_and_writes_once() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    attach(&mut r, B, page, Role::Observer);
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    let first = r.take_outbound();
    assert!(
        first
            .iter()
            .any(|o| o.to == A && locked_snapshot(&o.message, true)),
        "provisional lock published at once, before the seal"
    );
    assert!(
        first
            .iter()
            .any(|o| o.to == B && locked_snapshot(&o.message, true)),
        "observers see it too"
    );
    assert!(r.credential_locked(page));
    assert!(
        r.backend().pending_fills().is_empty(),
        "nothing goes to the renderer before the seal"
    );
    let out = settle(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::Filled { locked: true }]
    );
    assert!(fill_results(&out, B).is_empty(), "only the sender hears it");
    assert_eq!(r.backend().locks_begun(page), 1);
    let state = r.backend_mut_for_tests().fills_for_tests(page);
    assert_eq!(
        state,
        json!([{"document": doc.0, "field": "password", "target": "auto", "lock": true,
                "value_len": "correct horse \u{1F40E}".len()}])
    );
    let debug = format!("{r:?} {:?}", r.backend());
    assert!(!debug.contains("horse"), "{debug}");
}

#[test]
fn a_locked_document_refuses_every_exposure_and_keeps_input_working() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    attach(&mut r, B, page, Role::Observer);
    r.handle(
        A,
        ClientToHost::CdpSubscribe {
            page,
            epoch: ControllerEpoch(1),
            domains: vec!["Page".into(), "Network".into(), "Runtime".into()],
        },
    );
    drain(&mut r);
    lock_page(&mut r, page, doc);

    r.handle(
        A,
        ClientToHost::ExecuteJs(ExecuteJs {
            request: RequestId(9),
            page,
            epoch: ControllerEpoch(1),
            document: doc,
            expected_origin: LOGIN_ORIGIN.into(),
            world: ScriptWorld::Main,
            source: "document.querySelector('input').value".into(),
            timeout_ms: 1000,
        }),
    );
    r.handle(
        A,
        ClientToHost::ExecuteJs(ExecuteJs {
            request: RequestId(10),
            page,
            epoch: ControllerEpoch(1),
            document: doc,
            expected_origin: LOGIN_ORIGIN.into(),
            world: ScriptWorld::Isolated {
                name: "probe".into(),
            },
            source: "1".into(),
            timeout_ms: 1000,
        }),
    );
    for method in [
        "Runtime.evaluate",
        "Page.captureScreenshot",
        "Network.enable",
        "Debugger.enable",
        "DOM.getDocument",
        "Stub.state",
        "ConnHost.state",
    ] {
        r.handle(A, cdp(page, 1, method, json!({})));
    }
    r.handle(
        A,
        ClientToHost::OpenDevTools {
            page,
            epoch: ControllerEpoch(1),
            inspect_at: None,
        },
    );
    r.handle(
        A,
        ClientToHost::OpenDevTools {
            page,
            epoch: ControllerEpoch(1),
            inspect_at: Some((1.0, 2.0)),
        },
    );
    let out = drain(&mut r);
    assert_eq!(
        rejections(&out, A),
        vec![RejectReason::CredentialLocked; 11],
        "scripts in both worlds, CDP, hooks, DevTools and Inspect"
    );
    assert!(!r.snapshot(page).is_some_and(|s| s.devtools_open));

    for method in ["Page.enable", "Page.stopLoading", "Page.getLayoutMetrics"] {
        r.handle(A, cdp(page, 1, method, json!({})));
    }
    let out = drain(&mut r);
    assert!(rejections(&out, A).is_empty(), "{out:?}");
    assert_eq!(
        out.iter()
            .filter(|(_, m)| matches!(m, HostToClient::CdpResult { .. }))
            .count(),
        3
    );

    // Raw channels: console, dialog text, CDP events, menus.
    let stub = r.backend_mut_for_tests();
    stub.emit(BackendEvent::Console {
        page,
        level: ConsoleLevel::Error,
        message: "pw=correct horse".into(),
    });
    stub.emit(BackendEvent::CdpEvent {
        page,
        method: "Network.requestWillBeSent".into(),
        params: json!({"request": {"postData": "pw=correct horse"}}),
    });
    stub.emit(BackendEvent::CdpEvent {
        page,
        method: "Runtime.consoleAPICalled".into(),
        params: json!({}),
    });
    stub.emit(BackendEvent::CdpEvent {
        page,
        method: "Page.frameNavigated".into(),
        params: json!({}),
    });
    stub.emit(BackendEvent::CdpEvent {
        page,
        method: "Page.loadEventFired".into(),
        params: json!({}),
    });
    stub.open_dialog(
        page,
        DialogKind::Prompt {
            message: "pw=correct horse".into(),
            default_text: "correct horse".into(),
        },
    );
    stub.open_menu(page, 3.0, 4.0);
    let out = drain(&mut r);
    let shown = format!("{out:?}");
    assert!(!shown.contains("horse"), "{shown}");
    assert!(
        !out.iter()
            .any(|(_, m)| matches!(m, HostToClient::Console { .. }))
    );
    let events: Vec<&str> = out
        .iter()
        .filter_map(|(_, m)| match m {
            HostToClient::CdpEvent { method, .. } => Some(method.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(events, ["Page.loadEventFired"]);
    assert!(out.iter().any(|(c, m)| *c == A
        && matches!(m, HostToClient::Dialog(d) if d.kind == DialogKind::Prompt {
            message: String::new(),
            default_text: String::new(),
        })));
    assert!(
        !out.iter()
            .any(|(_, m)| matches!(m, HostToClient::ContextMenu(_))),
        "no menu: no Inspect, copy or cut"
    );
    assert!(
        r.backend()
            .answers()
            .iter()
            .any(|a| matches!(a, StubAnswer::Menu { command: None, .. })),
        "the menu was cancelled engine-side"
    );

    r.handle(
        A,
        ClientToHost::Input(conn_web_proto::InputEnvelope {
            page,
            epoch: ControllerEpoch(1),
            seq: conn_web_proto::InputSeq(1),
            event: InputEvent::Focus { focused: true },
            replay_id: None,
        }),
    );
    let out = drain(&mut r);
    assert!(
        out.iter()
            .any(|(_, m)| matches!(m, HostToClient::InputAck { .. }))
    );

    // A follow-up fill of the same document needs no new seal.
    r.handle(A, fill_request(page, 1, doc, CredentialField::Otp, true));
    let out = settle(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::Filled { locked: true }]
    );
    assert_eq!(r.backend().locks_begun(page), 1);
}

#[test]
fn a_locked_page_navigates_only_to_exact_web_urls() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    lock_page(&mut r, page, doc);
    for url in [
        "javascript:alert(document.cookie)",
        "JAVASCRIPT:1",
        " javascript:1",
        "java\tscript:1",
        "data:text/html,<script>1</script>",
        "blob:https://login.test/x",
        "file:///etc/passwd",
        "devtools://devtools/bundled/devtools_app.html",
        "about:blank",
        "https://user:pw@login.test/",
        "https://LOGIN.test/",
        "https://login.test",
        "https:\\\\login.test/",
        "https://login.test/a b",
        "not a url",
        "",
    ] {
        r.handle(A, navigate(page, 1, url));
        assert_eq!(
            rejections(&drain(&mut r), A),
            vec![RejectReason::CredentialLocked],
            "Navigate {url:?}"
        );
    }
    for params in [
        json!({"url": "javascript:1"}),
        json!({"url": "data:text/html,x"}),
        json!({"url": "https://next.test/", "frameId": "F"}),
        json!({"url": 7}),
        json!({}),
        json!("https://next.test/"),
    ] {
        r.handle(A, cdp(page, 1, "Page.navigate", params.clone()));
        assert_eq!(
            rejections(&drain(&mut r), A),
            vec![RejectReason::CredentialLocked],
            "Page.navigate {params}"
        );
    }
    assert!(r.credential_locked(page), "nothing navigated");
    r.handle(
        A,
        cdp(
            page,
            1,
            "Page.navigate",
            json!({"url": "https://next.test/home", "transitionType": "typed"}),
        ),
    );
    let out = drain(&mut r);
    assert!(rejections(&out, A).is_empty(), "{out:?}");
    assert_eq!(
        locked_navigation_url("https://next.test/home").as_deref(),
        Some("https://next.test/home")
    );
}

#[test]
fn a_new_top_level_document_ends_the_lock_and_nothing_else_does() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    lock_page(&mut r, page, doc);
    // SPA route changes, titles, load failures and Chromium's error page keep it.
    let stub = r.backend_mut_for_tests();
    stub.emit(BackendEvent::TitleChanged {
        page,
        title: "/#/two".into(),
    });
    stub.emit(BackendEvent::Load(LoadEvent::Error {
        page,
        url: "https://login.test/submit".into(),
        code: -105,
        text: "ERR_NAME_NOT_RESOLVED".into(),
        main_frame: true,
    }));
    drain(&mut r);
    assert!(r.credential_locked(page));
    r.backend_mut_for_tests()
        .navigate(page, "chrome-error://chromewebdata/")
        .expect("error page");
    drain(&mut r);
    assert_ne!(document(&r, page), doc, "the error page is a new document");
    assert!(r.credential_locked(page), "an error page keeps the lock");

    r.handle(A, navigate(page, 1, "https://login.test/welcome"));
    let out = drain(&mut r);
    let commit = position(&out, A, |m| matches!(m, HostToClient::DocumentCommitted(_)));
    let unlocked = position(&out, A, |m| locked_snapshot(m, false));
    assert!(commit < unlocked);
    assert!(!r.credential_locked(page));
    assert_eq!(
        stub_state(&mut r, A, page, 1)["gated"],
        json!(false),
        "the backend's event gate opened"
    );
}

#[test]
fn only_a_failure_before_exposure_releases_a_provisional_lock() {
    for (answer, released) in [
        (FillReport::FieldNotFound, true),
        (FillReport::IncompatibleField, true),
        (FillReport::OriginMismatch, true),
        (FillReport::DocumentChanged, true),
        (FillReport::InsertFailed, false),
        (FillReport::Filled, false),
    ] {
        let mut r = registry();
        let (page, doc) = login_page(&mut r);
        r.backend_mut_for_tests().fill_answer = Some(answer);
        r.handle(
            A,
            fill_request(page, 1, doc, CredentialField::Password, true),
        );
        let out = settle(&mut r);
        let result = position(&out, A, |m| {
            matches!(m, HostToClient::FillCredentialResult { .. })
        });
        assert_eq!(r.credential_locked(page), !released, "{answer:?}");
        if released {
            let unlocked = position(&out, A, |m| locked_snapshot(m, false));
            assert!(unlocked < result, "{answer:?}: snapshot before the result");
            assert_eq!(stub_state(&mut r, A, page, 1)["gated"], json!(false));
        }
        let expected = fill_outcome(answer, !released);
        assert_eq!(fill_results(&out, A), vec![expected], "{answer:?}");
    }
}

#[test]
fn a_timed_out_or_unsealed_fill_stays_locked() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    r.set_fill_timeout(Duration::from_millis(1));
    r.backend_mut_for_tests().hold_fills = true;
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    drain(&mut r);
    std::thread::sleep(Duration::from_millis(5));
    let out = settle(&mut r);
    assert_eq!(fill_results(&out, A), vec![FillCredentialOutcome::TimedOut]);
    assert!(r.credential_locked(page), "a dropped answer keeps the lock");

    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    r.backend_mut_for_tests().fail_locks = true;
    r.handle(A, fill_request(page, 1, doc, CredentialField::Otp, true));
    let out = settle(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::InsertFailed]
    );
    assert!(
        r.credential_locked(page),
        "a failed seal locks without writing"
    );
    assert!(
        r.backend_mut_for_tests()
            .fills_for_tests(page)
            .as_array()
            .is_some_and(Vec::is_empty),
        "nothing reached the renderer"
    );
}

#[test]
fn concurrent_fills_are_busy_and_never_queued() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    r.backend_mut_for_tests().hold_locks = true;
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Username, false),
    );
    let out = drain(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::Busy, FillCredentialOutcome::Busy]
    );
    r.backend_mut_for_tests().hold_locks = false;
    let out = settle(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::Filled { locked: true }]
    );
    assert_eq!(
        r.backend_mut_for_tests()
            .fills_for_tests(page)
            .as_array()
            .map(Vec::len),
        Some(1),
        "the busy fills never ran"
    );
}

#[test]
fn a_takeover_makes_the_lock_sticky_and_late_answers_touch_nothing() {
    // Before the seal finished: the fill is never sent.
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    r.backend_mut_for_tests().hold_locks = true;
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    drain(&mut r);
    attach(&mut r, B, page, Role::Controller);
    r.backend_mut_for_tests().hold_locks = false;
    let out = settle(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::Rejected {
            reason: RejectReason::StaleEpoch
        }]
    );
    assert!(r.credential_locked(page));
    assert!(
        r.backend_mut_for_tests()
            .fills_for_tests(page)
            .as_array()
            .is_some_and(Vec::is_empty)
    );
    r.handle(B, cdp(page, 2, "Runtime.evaluate", json!({})));
    assert_eq!(
        rejections(&drain(&mut r), B),
        vec![RejectReason::CredentialLocked],
        "the new controller inherits the lock"
    );

    // After it was sent: a pre-exposure answer arriving late cannot release it.
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    r.backend_mut_for_tests().hold_fills = true;
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    settle(&mut r);
    let tickets = r.backend().pending_fills();
    assert_eq!(tickets.len(), 1);
    r.handle(A, ClientToHost::Detach { page });
    drain(&mut r);
    r.backend_mut_for_tests().emit(BackendEvent::FillCompleted {
        ticket: tickets[0],
        report: FillReport::FieldNotFound,
    });
    let out = drain(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::FieldNotFound]
    );
    assert!(r.credential_locked(page), "a disconnect made it sticky");

    // An answer for a replaced document never reaches the new one.
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    r.backend_mut_for_tests().hold_fills = true;
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    settle(&mut r);
    let ticket = r.backend().pending_fills()[0];
    r.handle(A, navigate(page, 1, "https://login.test/next"));
    drain(&mut r);
    assert!(!r.credential_locked(page), "the new document is not locked");
    r.backend_mut_for_tests().emit(BackendEvent::FillCompleted {
        ticket,
        report: FillReport::Filled,
    });
    let out = drain(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::Filled { locked: false }]
    );
    assert!(
        !r.credential_locked(page),
        "a late answer locks nothing new"
    );
    r.backend_mut_for_tests().emit(BackendEvent::FillCompleted {
        ticket,
        report: FillReport::Filled,
    });
    assert!(fill_results(&drain(&mut r), A).is_empty(), "answered once");
}

#[test]
fn a_username_or_unlocking_fill_never_locks() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Username, true),
    );
    let out = settle(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::Filled { locked: false }]
    );
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, false),
    );
    let out = settle(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::Filled { locked: false }]
    );
    assert!(!r.credential_locked(page));
    assert_eq!(r.backend().locks_begun(page), 0);
    let fills = r.backend_mut_for_tests().fills_for_tests(page);
    assert_eq!(fills[0]["lock"], json!(false));
    assert_eq!(fills[1]["lock"], json!(false));
}

#[test]
fn fills_are_checked_before_anything_happens() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    attach(&mut r, B, page, Role::Observer);
    let with = |edit: &dyn Fn(&mut FillCredential)| {
        let ClientToHost::FillCredential(mut fill) =
            fill_request(page, 1, doc, CredentialField::Password, true)
        else {
            unreachable!()
        };
        edit(&mut fill);
        ClientToHost::FillCredential(fill)
    };
    let invalid = FillCredentialOutcome::Rejected {
        reason: RejectReason::InvalidArgument,
    };
    let cases: Vec<(ClientToHost, FillCredentialOutcome)> = vec![
        (
            with(&|f| f.value = CredentialSecret::new("x".repeat(4097))),
            invalid,
        ),
        (with(&|f| f.value = CredentialSecret::new("a\0b")), invalid),
        (with(&|f| f.value = CredentialSecret::new("")), invalid),
        (
            with(&|f| f.target = CredentialTarget::Selector("i".repeat(1025))),
            invalid,
        ),
        (
            with(&|f| f.target = CredentialTarget::Selector(String::new())),
            invalid,
        ),
        (
            with(&|f| f.document = DocumentId(9999)),
            FillCredentialOutcome::DocumentChanged,
        ),
        (
            with(&|f| f.expected_origin = "https://evil.test".into()),
            FillCredentialOutcome::OriginMismatch,
        ),
        (
            with(&|f| f.expected_origin = "https://login.test/".into()),
            FillCredentialOutcome::OriginMismatch,
        ),
        (
            with(&|f| f.expected_origin = "null".into()),
            FillCredentialOutcome::OriginMismatch,
        ),
    ];
    for (request, want) in cases {
        r.handle(A, request);
        assert_eq!(fill_results(&drain(&mut r), A), vec![want]);
    }
    r.handle(
        B,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    r.handle(
        A,
        fill_request(page, 0, doc, CredentialField::Password, true),
    );
    let out = drain(&mut r);
    assert_eq!(rejections(&out, B), vec![RejectReason::NotController]);
    assert_eq!(rejections(&out, A), vec![RejectReason::StaleEpoch]);
    assert!(!r.credential_locked(page), "nothing locked");
    assert_eq!(r.backend().locks_begun(page), 0);

    // A file: document is never filled.
    let file = create(&mut r, A, "file:///tmp/login.html");
    drain(&mut r);
    let file_doc = document(&r, file);
    let ClientToHost::FillCredential(mut fill) =
        fill_request(file, 1, file_doc, CredentialField::Password, true)
    else {
        unreachable!()
    };
    fill.expected_origin = "null".into();
    r.handle(A, ClientToHost::FillCredential(fill));
    assert_eq!(
        fill_results(&drain(&mut r), A),
        vec![FillCredentialOutcome::OriginMismatch]
    );
}

#[test]
fn automation_cdp_never_reaches_another_target() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    drain(&mut r);
    for (method, params) in [
        (
            "Target.attachToTarget",
            json!({"targetId": "OTHER", "flatten": true}),
        ),
        ("Target.getTargets", json!({})),
        ("Target.setAutoAttach", json!({"autoAttach": true})),
        ("Target.sendMessageToTarget", json!({"message": "{}"})),
        ("Browser.getVersion", json!({})),
        ("Storage.getCookies", json!({"browserContextId": "X"})),
        (
            "Runtime.evaluate",
            json!({"expression": "1", "sessionId": "S"}),
        ),
    ] {
        r.handle(A, cdp(page, 1, method, params));
    }
    assert_eq!(
        rejections(&drain(&mut r), A),
        vec![RejectReason::InvalidArgument; 7]
    );
}

#[test]
fn closing_a_page_answers_its_fill() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    r.backend_mut_for_tests().hold_fills = true;
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    settle(&mut r);
    r.handle(
        A,
        ClientToHost::ClosePage {
            page,
            epoch: ControllerEpoch(1),
        },
    );
    assert_eq!(
        fill_results(&drain(&mut r), A),
        vec![FillCredentialOutcome::DocumentChanged]
    );
}

#[test]
fn a_lock_refuses_every_script_and_cdp_request_still_pending() {
    let mut r = deferring();
    let (page, doc) = deferred_page(&mut r);
    run_js(&mut r, page, doc, 31);
    r.handle(
        A,
        cdp(page, 1, "Runtime.evaluate", json!({"expression": "1"})),
    );
    pump(&mut r);
    let (js, cdp_ticket) = (r.backend().js[0], r.backend().cdp[0]);
    let ClientToHost::FillCredential(mut fill) =
        fill_request(page, 1, doc, CredentialField::Password, true)
    else {
        unreachable!()
    };
    fill.expected_origin = "https://a.test".into();
    r.handle(A, ClientToHost::FillCredential(fill));
    let out = pump(&mut r);
    let refused: Vec<(Option<RequestId>, RejectReason)> = out
        .iter()
        .filter_map(|(_, m)| match m {
            HostToClient::Rejected {
                request, reason, ..
            } => Some((*request, *reason)),
            _ => None,
        })
        .collect();
    assert_eq!(
        refused,
        vec![
            (Some(RequestId(31)), RejectReason::CredentialLocked),
            (Some(RequestId(800)), RejectReason::CredentialLocked),
        ]
    );
    let locked = position(&out, A, |m| locked_snapshot(m, true));
    let first_refusal = position(&out, A, |m| matches!(m, HostToClient::Rejected { .. }));
    assert!(locked < first_refusal, "the lock is published first");
    // Their late answers reach no one.
    r.backend_mut_for_tests()
        .extra
        .push(BackendEvent::JsCompleted {
            ticket: js,
            outcome: JsOutcome::Value {
                json: "\"leak\"".into(),
            },
        });
    r.backend_mut_for_tests()
        .extra
        .push(BackendEvent::CdpCompleted {
            ticket: cdp_ticket,
            outcome: conn_web_proto::CdpOutcome::Ok {
                result: json!({"leak": true}),
            },
        });
    let out = pump(&mut r);
    assert!(!format!("{out:?}").contains("leak"), "{out:?}");
}

// --- v6: edit commands, favicons, unmounted panels ---

/// An edit command with the next sequence number of this process: always above the last one.
fn edit(page: PageId, epoch: u64, command: EditCommand) -> ClientToHost {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    ClientToHost::EditCommand {
        page,
        epoch: ControllerEpoch(epoch),
        command,
        seq: InputSeq(SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)),
        replay_id: None,
    }
}

fn edit_commands(r: &mut Registry<StubBackend>, page: PageId) -> Value {
    serde_json::to_value(r.backend().edit_commands(page)).expect("json")
}

#[test]
fn edit_commands_need_control_and_a_lock_refuses_copy_and_cut() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    attach(&mut r, B, page, Role::Observer);
    for command in [EditCommand::SelectAll, EditCommand::Copy, EditCommand::Undo] {
        r.handle(A, edit(page, 1, command));
    }
    r.handle(B, edit(page, 1, EditCommand::Paste));
    r.handle(A, edit(page, 9, EditCommand::Paste));
    let out = drain(&mut r);
    assert_eq!(rejections(&out, A), [RejectReason::StaleEpoch]);
    assert_eq!(rejections(&out, B), [RejectReason::NotController]);
    assert_eq!(
        edit_commands(&mut r, page),
        json!(["select_all", "copy", "undo"])
    );

    lock_page(&mut r, page, doc);
    for command in [
        EditCommand::Copy,
        EditCommand::Cut,
        EditCommand::SelectAll,
        EditCommand::Paste,
        EditCommand::Undo,
        EditCommand::Redo,
    ] {
        r.handle(A, edit(page, 1, command));
    }
    let out = drain(&mut r);
    assert_eq!(
        rejections(&out, A),
        [
            RejectReason::CredentialLocked,
            RejectReason::CredentialLocked
        ]
    );
    assert_eq!(
        edit_commands(&mut r, page),
        json!([
            "select_all",
            "copy",
            "undo",
            "select_all",
            "paste",
            "undo",
            "redo"
        ]),
        "copy and cut never reach a locked page"
    );

    // A new document lifts the lock.
    r.handle(A, navigate(page, 1, "https://next.test/"));
    drain(&mut r);
    r.handle(A, edit(page, 1, EditCommand::Copy));
    assert!(rejections(&drain(&mut r), A).is_empty());
}

fn favicons(out: &[(ConnId, HostToClient)], to: ConnId) -> Vec<(String, usize)> {
    out.iter()
        .filter(|(c, _)| *c == to)
        .filter_map(|(_, m)| match m {
            HostToClient::Favicon { url, png, .. } => Some((url.clone(), png.as_bytes().len())),
            _ => None,
        })
        .collect()
}

fn emit_favicon(r: &mut Registry<StubBackend>, page: PageId, document: DocumentId, len: usize) {
    r.handle(
        A,
        cdp(
            page,
            1,
            "Stub.favicon",
            json!({"document": document.0, "len": len}),
        ),
    );
}

#[test]
fn favicons_reach_clients_only_for_the_committed_unlocked_document() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    attach(&mut r, B, page, Role::Observer);
    emit_favicon(&mut r, page, doc, 4);
    emit_favicon(&mut r, page, doc, MAX_FAVICON_PNG_BYTES);
    emit_favicon(&mut r, page, doc, 0);
    emit_favicon(&mut r, page, doc, MAX_FAVICON_PNG_BYTES + 1);
    let out = drain(&mut r);
    let want = vec![
        (LOGIN.to_owned(), 4),
        (LOGIN.to_owned(), MAX_FAVICON_PNG_BYTES),
    ];
    assert_eq!(
        favicons(&out, A),
        want,
        "0 B and 64 KiB + 1 never leave the backend"
    );
    assert_eq!(favicons(&out, B), want, "observers see icons too");

    // Another document's icon, stale or not yet committed, is dropped.
    emit_favicon(&mut r, page, DocumentId(doc.0 + 1000), 4);
    assert!(favicons(&drain(&mut r), A).is_empty());

    // A locked document's icon is suppressed, and so is a late one after the next commit.
    lock_page(&mut r, page, doc);
    emit_favicon(&mut r, page, doc, 4);
    assert!(favicons(&drain(&mut r), A).is_empty(), "locked");
    r.handle(A, navigate(page, 1, "https://next.test/"));
    drain(&mut r);
    let next = document(&r, page);
    assert!(!r.credential_locked(page));
    emit_favicon(&mut r, page, doc, 4);
    assert!(
        favicons(&drain(&mut r), A).is_empty(),
        "the locked document's late icon never reaches the unlocked one"
    );
    emit_favicon(&mut r, page, next, 5);
    assert_eq!(
        favicons(&drain(&mut r), A),
        vec![("https://next.test/".to_owned(), 5)]
    );
}

/// The engine reports an icon of `document`, whatever the page's lock.
fn report_favicon(r: &mut Registry<StubBackend>, page: PageId, document: DocumentId, len: usize) {
    r.backend_mut_for_tests()
        .report_favicon(page, document, len);
}

#[test]
fn favicons_are_suppressed_from_a_provisional_lock_on() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    r.backend_mut_for_tests().hold_locks = true;
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    drain(&mut r);
    assert!(r.credential_locked(page), "provisional while sealing");
    report_favicon(&mut r, page, doc, 4);
    assert!(favicons(&drain(&mut r), A).is_empty(), "provisional");

    r.backend_mut_for_tests().hold_locks = false;
    let out = settle(&mut r);
    assert_eq!(
        fill_results(&out, A),
        vec![FillCredentialOutcome::Filled { locked: true }]
    );
    report_favicon(&mut r, page, doc, 4);
    assert!(favicons(&drain(&mut r), A).is_empty(), "locked");

    // The next document ends the lock: the locked one's late icon and a superseded document's
    // stay dropped; the new document's own icon reaches its clients.
    r.handle(A, navigate(page, 1, "https://next.test/"));
    drain(&mut r);
    let next = document(&r, page);
    assert!(!r.credential_locked(page));
    report_favicon(&mut r, page, doc, 4);
    report_favicon(&mut r, page, DocumentId(next.0 + 1000), 4);
    assert!(favicons(&drain(&mut r), A).is_empty());
    report_favicon(&mut r, page, next, 5);
    assert_eq!(
        favicons(&drain(&mut r), A),
        vec![("https://next.test/".to_owned(), 5)]
    );
}

#[test]
fn an_early_unlock_lets_the_same_documents_icons_through_again() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    r.backend_mut_for_tests().fill_answer = Some(FillReport::FieldNotFound);
    r.handle(
        A,
        fill_request(page, 1, doc, CredentialField::Password, true),
    );
    report_favicon(&mut r, page, doc, 4);
    let out = drain(&mut r);
    assert!(favicons(&out, A).is_empty(), "provisional");
    settle(&mut r);
    assert!(!r.credential_locked(page), "released before exposure");
    report_favicon(&mut r, page, doc, 6);
    assert_eq!(favicons(&drain(&mut r), A), vec![(LOGIN.to_owned(), 6)]);
}

fn unmounted(bridge: Option<&str>) -> PagePolicy {
    PagePolicy {
        network: Some(NetworkPolicy::Panel(PanelNetworkPolicy {
            mounted_origin: None,
            bridge_origin: bridge.map(str::to_owned),
        })),
        ..PagePolicy::default()
    }
}

#[test]
fn an_unmounted_panel_mounts_once_one_way() {
    const BRIDGE: Option<&str> = Some("http://127.0.0.1:40000");
    let mut r = registry();
    let page = try_create(&mut r, A, persistent("p"), unmounted(BRIDGE)).expect("unmounted");
    assert_eq!(
        stub_state(&mut r, A, page, 1)["network"],
        json!({"mode": "panel", "mounted_origin": null, "bridge_origin": "http://127.0.0.1:40000"})
    );
    // A bridge change is refused while unmounted, and on mount.
    for next in [
        unmounted(None),
        unmounted(Some("http://127.0.0.1:40001")),
        panel("https://a.test", None),
        panel("https://a.test", Some("http://127.0.0.1:40001")),
        panel("http://panel.test", BRIDGE),
        PagePolicy::default(),
        rules("https://a.test"),
    ] {
        r.handle(A, set_policy(page, 1, next.clone()));
        assert_eq!(
            rejections(&drain(&mut r), A),
            [RejectReason::InvalidArgument],
            "{next:?}"
        );
    }
    // A no-op is fine; None -> Some(valid) with the same bridge mounts it.
    r.handle(
        A,
        set_policy(page, 1, unmounted(Some("http://127.0.0.1:40000/"))),
    );
    r.handle(
        A,
        set_policy(page, 1, panel("https://A.test:443/x", BRIDGE)),
    );
    assert!(rejections(&drain(&mut r), A).is_empty());
    assert_eq!(
        stub_state(&mut r, A, page, 1)["network"]["mounted_origin"],
        "https://a.test"
    );
    // Some -> None and Some(A) -> Some(B) are refused; the mount stays.
    for next in [unmounted(BRIDGE), panel("https://b.test", BRIDGE)] {
        r.handle(A, set_policy(page, 1, next.clone()));
        assert_eq!(
            rejections(&drain(&mut r), A),
            [RejectReason::InvalidArgument],
            "{next:?}"
        );
    }
    r.handle(A, set_policy(page, 1, panel("https://a.test", BRIDGE)));
    assert!(
        rejections(&drain(&mut r), A).is_empty(),
        "the same mount again"
    );
    assert_eq!(
        stub_state(&mut r, A, page, 1)["network"]["mounted_origin"],
        "https://a.test"
    );
}

#[test]
fn pages_of_one_persistent_profile_share_one_mount_with_a_bridge_each() {
    const MOUNT: &str = "https://a.test";
    const BRIDGE_A: Option<&str> = Some("http://127.0.0.1:40000");
    const BRIDGE_B: Option<&str> = Some("http://127.0.0.1:40001");
    let mut r = registry();
    // Two pages start unmounted, each with its own bridge, and mount one by one at one origin.
    let a = try_create(&mut r, A, persistent("p"), unmounted(BRIDGE_A)).expect("a");
    let b = try_create(&mut r, A, persistent("p"), unmounted(BRIDGE_B)).expect("b");
    r.handle(A, set_policy(a, 1, panel(MOUNT, BRIDGE_A)));
    assert!(rejections(&drain(&mut r), A).is_empty(), "a mounts first");
    // While `a` is mounted, `b` may mount only there.
    r.handle(A, set_policy(b, 1, panel("https://b.test", BRIDGE_B)));
    assert_eq!(
        rejections(&drain(&mut r), A),
        [RejectReason::InvalidArgument],
        "another mount would split the profile"
    );
    r.handle(A, set_policy(b, 1, panel("https://A.test:443/", BRIDGE_B)));
    assert!(
        rejections(&drain(&mut r), A).is_empty(),
        "b mounts beside a"
    );
    for (page, bridge) in [(a, BRIDGE_A), (b, BRIDGE_B)] {
        let state = stub_state(&mut r, A, page, 1);
        assert_eq!(state["network"]["mounted_origin"], MOUNT);
        assert_eq!(state["network"]["bridge_origin"], json!(bridge));
    }
    // Neither page may take the other's bridge, drop its own, or move.
    for (page, next) in [
        (a, panel(MOUNT, BRIDGE_B)),
        (a, panel(MOUNT, None)),
        (b, panel(MOUNT, BRIDGE_A)),
        (b, panel("https://b.test", BRIDGE_B)),
        (b, unmounted(BRIDGE_B)),
    ] {
        r.handle(A, set_policy(page, 1, next.clone()));
        assert_eq!(
            rejections(&drain(&mut r), A),
            [RejectReason::InvalidArgument],
            "{next:?}"
        );
    }
    // More pages: the same mount with any (or no) bridge, or not mounted yet.
    for other in [
        panel(MOUNT, Some("http://127.0.0.1:40002")),
        panel(MOUNT, BRIDGE_A),
        panel(MOUNT, None),
        unmounted(None),
        unmounted(Some("http://localhost:40003")),
    ] {
        assert!(
            try_create(&mut r, A, persistent("p"), other.clone()).is_ok(),
            "{other:?}"
        );
    }
    // Never another mount, a page served by its bridge, or a page without a panel policy.
    for other in [
        panel("https://b.test", BRIDGE_A),
        panel("http://127.0.0.1:40000", BRIDGE_A),
        rules(MOUNT),
        PagePolicy::default(),
    ] {
        assert_eq!(
            try_create(&mut r, A, persistent("p"), other.clone()),
            Err(RejectReason::InvalidArgument),
            "{other:?}"
        );
    }
}

#[test]
fn a_panel_served_by_its_bridge_shares_its_profile_only_with_its_exact_policy() {
    const SERVED: &str = "http://127.0.0.1:40000";
    let served = panel(SERVED, Some(SERVED));
    let mut r = registry();
    let first = try_create(&mut r, A, persistent("p"), served.clone()).expect("served");
    assert!(
        try_create(
            &mut r,
            A,
            persistent("p"),
            panel(
                "http://127.0.0.1:40000/index.html",
                Some("http://127.0.0.1:40000/x")
            )
        )
        .is_ok(),
        "exactly its policy, spelled otherwise"
    );
    for other in [
        panel(SERVED, Some("http://127.0.0.1:40001")),
        panel(SERVED, None),
        panel("http://127.0.0.1:40001", Some("http://127.0.0.1:40001")),
        panel("http://127.0.0.1:40001", Some(SERVED)),
        unmounted(Some(SERVED)),
        unmounted(None),
        rules(SERVED),
        PagePolicy::default(),
    ] {
        assert_eq!(
            try_create(&mut r, A, persistent("p"), other.clone()),
            Err(RejectReason::InvalidArgument),
            "{other:?}"
        );
    }
    assert_eq!(
        stub_state(&mut r, A, first, 1)["network"]["bridge_origin"],
        SERVED
    );

    // The other order: a page with a bridge of its own keeps a served page out.
    let mut r = registry();
    try_create(
        &mut r,
        A,
        persistent("q"),
        panel(SERVED, Some("http://127.0.0.1:40001")),
    )
    .expect("mounted with another bridge");
    assert_eq!(
        try_create(&mut r, A, persistent("q"), served.clone()),
        Err(RejectReason::InvalidArgument)
    );

    // Two unmounted pages with different bridges: neither may mount at its own bridge.
    let mut r = registry();
    let a = try_create(&mut r, A, persistent("r"), unmounted(Some(SERVED))).expect("a");
    try_create(
        &mut r,
        A,
        persistent("r"),
        unmounted(Some("http://127.0.0.1:40001")),
    )
    .expect("b");
    r.handle(A, set_policy(a, 1, served));
    assert_eq!(
        rejections(&drain(&mut r), A),
        [RejectReason::InvalidArgument],
        "its bridge would serve the other page's profile"
    );
    // Served panels run side by side in ephemeral profiles of their own.
    for bridge in [SERVED, "http://127.0.0.1:40001", SERVED] {
        assert!(
            try_create(
                &mut r,
                A,
                ProfileSelector::Ephemeral,
                panel(bridge, Some(bridge))
            )
            .is_ok(),
            "{bridge}"
        );
    }
}

#[test]
fn ephemeral_profiles_are_each_pages_own() {
    let mut r = registry();
    let served = panel("http://127.0.0.1:40000", Some("http://127.0.0.1:40000"));
    let first = try_create(&mut r, A, ProfileSelector::Ephemeral, served.clone()).expect("first");
    let second = try_create(&mut r, A, ProfileSelector::Ephemeral, served).expect("second");
    let other = try_create(
        &mut r,
        A,
        ProfileSelector::Ephemeral,
        panel("https://a.test", Some("http://127.0.0.1:40001")),
    )
    .expect("another panel");
    let unmounted = try_create(&mut r, A, ProfileSelector::Ephemeral, unmounted(None))
        .expect("an unmounted panel");
    let plain = try_create(&mut r, A, ProfileSelector::Ephemeral, PagePolicy::default())
        .expect("a page without a policy");
    let ruled = try_create(
        &mut r,
        A,
        ProfileSelector::Ephemeral,
        rules("https://x.test"),
    )
    .expect("rules");
    let mut profiles = std::collections::BTreeSet::new();
    for page in [first, second, other, unmounted, plain, ruled] {
        let profile = stub_state(&mut r, A, page, 1)["profile"].clone();
        assert_eq!(profile, json!(format!("ephemeral:{}", page.0)));
        assert!(profiles.insert(profile.to_string()), "one profile per page");
    }
    // An ephemeral panel mounts once like any other and keeps its bridge.
    r.handle(A, set_policy(unmounted, 1, panel("https://a.test", None)));
    r.handle(
        A,
        set_policy(
            other,
            1,
            panel("https://a.test", Some("http://127.0.0.1:40002")),
        ),
    );
    assert_eq!(
        rejections(&drain(&mut r), A),
        [RejectReason::InvalidArgument]
    );
    // Closing one ends its page alone.
    r.handle(
        A,
        ClientToHost::ClosePage {
            page: first,
            epoch: ControllerEpoch(1),
        },
    );
    drain(&mut r);
    r.handle(A, navigate(first, 1, "about:blank"));
    assert_eq!(
        rejections(&drain(&mut r), A),
        [RejectReason::UnknownPage],
        "the closed page is gone"
    );
    assert_eq!(
        stub_state(&mut r, A, second, 1)["profile"],
        json!(format!("ephemeral:{}", second.0))
    );
    // The shared profile of Browser tabs still never holds a panel.
    assert_eq!(
        try_create(
            &mut r,
            A,
            ProfileSelector::Shared,
            panel("http://127.0.0.1:40000", Some("http://127.0.0.1:40000"))
        ),
        Err(RejectReason::InvalidArgument)
    );
}

fn any_https(id: &str, all_frames: bool) -> ScriptTokenTemplate {
    ScriptTokenTemplate {
        id: id.into(),
        source: "window.__token = \"__T__\"".into(),
        placeholder: "\"__T__\"".into(),
        world: ScriptWorld::Main,
        origins: ScriptOrigins::AnyHttps,
        all_frames,
    }
}

fn tokens_to(out: &[(ConnId, HostToClient)], conn: ConnId) -> Vec<(DocumentId, String)> {
    out.iter()
        .filter(|(c, _)| *c == conn)
        .filter_map(|(_, m)| match m {
            HostToClient::DocumentToken {
                document, template, ..
            } => Some((*document, template.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn an_any_https_template_runs_only_in_https_main_documents() {
    let mut r = registry();
    let page = create(&mut r, A, "about:blank");
    attach(&mut r, B, page, Role::Observer);
    drain(&mut r);
    r.handle(
        A,
        ClientToHost::RegisterScriptTemplate {
            page,
            epoch: ControllerEpoch(1),
            template: any_https("passkeys", false),
        },
    );
    assert!(rejections(&drain(&mut r), A).is_empty());
    for (url, runs) in [
        ("https://example.com/", true),
        ("http://127.0.0.1:8080/", false),
        ("https://example.com:8443/next?x#y", true),
        (
            "blob:https://example.com/0b6b7d1e-5b1c-4f43-9d2a-6c1f1c1c1c1c",
            false,
        ),
        ("https://user:pass@example.com/", false),
        ("https://127.0.0.1/", true),
        ("data:text/html,<p>x</p>", false),
        ("about:blank", false),
        ("http://example.com/", false),
    ] {
        r.handle(A, navigate(page, 1, url));
        let out = drain(&mut r);
        let doc = document(&r, page);
        let sent = tokens_to(&out, A);
        let scripts = stub_state(&mut r, A, page, 1)["scripts"]
            .as_array()
            .map_or(0, Vec::len);
        if runs {
            assert_eq!(sent, [(doc, "passkeys".to_owned())], "{url}");
            assert_eq!(scripts, 1, "{url}: injected before page scripts");
            assert_eq!(r.token_count(page), 1, "{url}");
        } else {
            assert!(sent.is_empty(), "{url}: no token");
            assert_eq!(scripts, 0, "{url}: nothing injected");
            assert_eq!(r.token_count(page), 0, "{url}: the last token is gone");
        }
        assert!(tokens_to(&out, B).is_empty(), "{url}: never to an observer");
    }
    // A new controller gets the current document's token; the observer never does.
    r.handle(A, navigate(page, 1, "https://example.com/again"));
    drain(&mut r);
    let out = attach(&mut r, B, page, Role::Controller);
    assert_eq!(tokens_to(&out, B).len(), 1, "the new controller");
    assert!(tokens_to(&out, A).is_empty());
}

#[test]
fn template_origins_must_run_somewhere_and_any_https_only_in_main_frames() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    drain(&mut r);
    let empty = ScriptTokenTemplate {
        origins: ScriptOrigins::Exact { origins: vec![] },
        ..any_https("empty", false)
    };
    for template in [empty, any_https("frames", true)] {
        r.handle(
            A,
            ClientToHost::RegisterScriptTemplate {
                page,
                epoch: ControllerEpoch(1),
                template: template.clone(),
            },
        );
        assert_eq!(
            rejections(&drain(&mut r), A),
            [RejectReason::InvalidArgument],
            "{template:?}"
        );
    }
    let exact = ScriptTokenTemplate {
        origins: ScriptOrigins::Exact {
            origins: vec!["https://a.test".into()],
        },
        all_frames: true,
        ..any_https("exact", false)
    };
    for template in [exact, any_https("any", false)] {
        r.handle(
            A,
            ClientToHost::RegisterScriptTemplate {
                page,
                epoch: ControllerEpoch(1),
                template,
            },
        );
    }
    assert!(rejections(&drain(&mut r), A).is_empty());
    // An exact list still matches a blob document of its origin; any-https does not.
    r.handle(A, navigate(page, 1, "blob:https://a.test/0b6b7d1e"));
    let out = drain(&mut r);
    let sent: Vec<String> = tokens_to(&out, A).into_iter().map(|(_, t)| t).collect();
    assert_eq!(sent, ["exact"]);
}

/// A page's policy brings scripts of its own, such as a web panel's bridge credentials. They run in
/// every document of their origins from the first on, reloads included, and carry no token.
#[test]
fn a_policys_document_start_scripts_run_in_every_document_of_their_origin() {
    const PANEL: &str = "https://panel.test";
    let script = |id: &str, source: &str| conn_web_proto::UserScript {
        id: id.into(),
        source: source.into(),
        run_at: conn_web_proto::ScriptRunAt::DocumentStart,
        world: ScriptWorld::Main,
        origins: vec![PANEL.into()],
        all_frames: false,
    };
    let with = |scripts| PagePolicy {
        scripts,
        ..PagePolicy::default()
    };
    let mut r = registry();
    r.handle(
        A,
        ClientToHost::CreatePage {
            request: RequestId(1),
            url: format!("{PANEL}/"),
            profile: ProfileSelector::Shared,
            policy: with(vec![script("bridge", "first")]),
            width: 32,
            height: 16,
            scale_milli: 2000,
        },
    );
    drain(&mut r);
    let page = r.page_ids()[0];
    let lengths = |r: &mut Registry<StubBackend>| -> Vec<u64> {
        let out = drain(r);
        assert!(rejections(&out, A).is_empty(), "nothing is refused");
        let only_templates = tokens_to(&out, A).iter().all(|(_, id)| id == "token");
        assert!(only_templates, "a policy script has no token");
        let state = stub_state(r, A, page, 1);
        let scripts = state["scripts"].as_array().expect("scripts");
        scripts.iter().filter_map(|s| s["len"].as_u64()).collect()
    };
    let reload = |r: &mut Registry<StubBackend>| {
        let epoch = ControllerEpoch(1);
        let delta = 0;
        r.handle(A, ClientToHost::History { page, epoch, delta });
    };
    r.handle(A, navigate(page, 1, &format!("{PANEL}/app#/tasks")));
    assert_eq!(lengths(&mut r), [5], "a document of the origin");
    for _ in 0..2 {
        reload(&mut r);
        assert_eq!(lengths(&mut r), [5], "each reload");
    }
    r.handle(A, navigate(page, 1, "https://elsewhere.test/"));
    assert!(lengths(&mut r).is_empty(), "no other origin");

    // A new policy counts from the next document on. What cannot run at a document's start does
    // not, and a template takes the place of a script with its id.
    let mut late = script("late", "late");
    late.run_at = conn_web_proto::ScriptRunAt::DocumentEnd;
    r.handle(
        A,
        ClientToHost::SetPolicy {
            page,
            epoch: ControllerEpoch(1),
            policy: with(vec![script("bridge", "another"), late, script("token", "")]),
        },
    );
    let template = ScriptTokenTemplate {
        source: "\"__T__\"".into(),
        ..any_https("token", false)
    };
    r.handle(
        A,
        ClientToHost::RegisterScriptTemplate {
            page,
            epoch: ControllerEpoch(1),
            template,
        },
    );
    r.handle(A, navigate(page, 1, &format!("{PANEL}/")));
    let ran = lengths(&mut r);
    assert_eq!(ran.len(), 2, "the new script and the template: {ran:?}");
    assert_eq!(ran[0], 7, "the new policy's");
    r.handle(
        A,
        ClientToHost::SetPolicy {
            page,
            epoch: ControllerEpoch(1),
            policy: with(Vec::new()),
        },
    );
    reload(&mut r);
    assert_eq!(
        lengths(&mut r).len(),
        1,
        "a policy without scripts ends them"
    );
}

#[test]
fn a_page_unattached_for_the_grace_is_evicted() {
    let grace = Duration::from_millis(400);
    let start = Instant::now();
    let mut r = registry();
    let orphan = create(&mut r, A, "https://a.test/orphan");
    let watched = create(&mut r, A, "https://a.test/watched");
    attach(&mut r, B, watched, Role::Observer);
    // Attached pages run no clock.
    assert!(r.evict_orphans(start, grace).is_empty());
    assert_eq!(r.next_orphan_deadline(grace), None, "no clock runs");
    r.handle(A, ClientToHost::Detach { page: orphan });
    r.handle(A, ClientToHost::Detach { page: watched });
    drain(&mut r);
    assert!(r.evict_orphans(start, grace).is_empty(), "the clock starts");
    assert_eq!(r.next_orphan_deadline(grace), Some(start + grace));
    let half = start + grace / 2;
    assert!(r.evict_orphans(half, grace).is_empty(), "not yet");
    assert_eq!(r.evict_orphans(start + grace, grace), vec![orphan]);
    assert_eq!(r.page_ids(), vec![watched], "the observed page lives on");
    assert_eq!(r.page_count(), 1);
    assert_eq!(r.next_orphan_deadline(grace), None);

    // An attach stops the clock; a later detach starts it afresh.
    let page = create(&mut r, A, "https://a.test/again");
    r.handle(A, ClientToHost::Detach { page });
    drain(&mut r);
    assert!(r.evict_orphans(start, grace).is_empty());
    // A third connection, so the watched page keeps its observer.
    let c: ConnId = 3;
    attach(&mut r, c, page, Role::Controller);
    assert!(r.evict_orphans(half, grace).is_empty(), "attached");
    r.disconnected(c);
    drain(&mut r);
    let later = start + grace;
    assert!(
        r.evict_orphans(later, grace).is_empty(),
        "a disconnect starts a new clock"
    );
    assert_eq!(r.next_orphan_deadline(grace), Some(later + grace));
    // While no client is connected the clocks stop, and start again with the next client.
    r.reset_orphan_clocks();
    assert_eq!(r.next_orphan_deadline(grace), None);
    let back = later + grace * 3;
    assert!(
        r.evict_orphans(back, grace).is_empty(),
        "a full grace again"
    );
    assert_eq!(r.evict_orphans(back + grace, grace), vec![page]);
}

#[test]
fn shut_down_closes_every_page_and_refuses_new_ones() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.shut_down();
    let out = drain(&mut r);
    assert!(
        out.iter().any(|(to, m)| *to == A
            && matches!(
                m,
                HostToClient::PageClosed {
                    page: p,
                    reason: CloseReason::HostShutdown
                } if *p == page
            )),
        "{out:?}"
    );
    assert!(r.is_shutting_down());
    assert_eq!(r.page_count(), 0);
}

#[test]
fn nav_seq_counts_commits_and_main_frame_failures_even_while_detached() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    let nav_seq = |r: &Registry<StubBackend>| r.snapshot(page).expect("snapshot").nav_seq;
    let start = nav_seq(&r);
    r.handle(A, navigate(page, 1, "https://a.test/next"));
    drain(&mut r);
    assert_eq!(nav_seq(&r), start + 1, "a committed navigation");
    // Nobody is attached now: the page still counts.
    r.disconnected(A);
    drain(&mut r);
    r.backend_mut_for_tests()
        .emit(BackendEvent::Load(LoadEvent::Error {
            page,
            url: "https://a.test/frame".into(),
            code: -105,
            text: "net::ERR_NAME_NOT_RESOLVED".into(),
            main_frame: false,
        }));
    drain(&mut r);
    assert_eq!(
        nav_seq(&r),
        start + 1,
        "a subframe failure is no navigation"
    );
    r.backend_mut_for_tests()
        .emit(BackendEvent::Load(LoadEvent::Error {
            page,
            url: "https://a.test/gone".into(),
            code: -105,
            text: "net::ERR_NAME_NOT_RESOLVED".into(),
            main_frame: true,
        }));
    drain(&mut r);
    assert_eq!(nav_seq(&r), start + 2, "a detached main-frame LoadFailed");
    r.backend_mut_for_tests()
        .emit(BackendEvent::LoadingChanged {
            page,
            loading: LoadingState::Failed { error_code: -105 },
        });
    drain(&mut r);
    assert_eq!(nav_seq(&r), start + 3, "a failed load state");
    r.backend_mut_for_tests().emit(BackendEvent::TitleChanged {
        page,
        title: "same document".into(),
    });
    drain(&mut r);
    assert_eq!(nav_seq(&r), start + 3, "a title is no navigation");
    // A reattaching client sees the count in its snapshot.
    let out = attach(&mut r, B, page, Role::Controller);
    let seen = out
        .iter()
        .find_map(|(_, m)| match m {
            HostToClient::Attached { snapshot, .. } => Some(snapshot.nav_seq),
            _ => None,
        })
        .expect("attached");
    assert_eq!(seen, start + 3);
}

// --- v9: read-only connections, observer audit, sequenced edits, replay dedup, input seal ---

fn input_msg(page: PageId, epoch: u64, seq: u64, replay: Option<ReplayId>) -> ClientToHost {
    ClientToHost::Input(InputEnvelope {
        page,
        epoch: ControllerEpoch(epoch),
        seq: InputSeq(seq),
        event: InputEvent::Focus { focused: true },
        replay_id: replay,
    })
}

fn edit_seq(page: PageId, epoch: u64, seq: u64, command: EditCommand) -> ClientToHost {
    ClientToHost::EditCommand {
        page,
        epoch: ControllerEpoch(epoch),
        command,
        seq: InputSeq(seq),
        replay_id: None,
    }
}

fn seal(page: PageId, epoch: u64, through: u64) -> ClientToHost {
    ClientToHost::SealInput {
        request: RequestId(900),
        page,
        epoch: ControllerEpoch(epoch),
        through: InputSeq(through),
    }
}

fn read_only(on: bool) -> ClientToHost {
    ClientToHost::SetConnectionReadOnly {
        request: RequestId(901),
        read_only: on,
    }
}

fn acks(out: &[(ConnId, HostToClient)], to: ConnId) -> Vec<u64> {
    out.iter()
        .filter(|(c, _)| *c == to)
        .filter_map(|(_, m)| match m {
            HostToClient::InputAck { seq, .. } => Some(seq.0),
            _ => None,
        })
        .collect()
}

fn input_rejections(out: &[(ConnId, HostToClient)], to: ConnId) -> Vec<(u64, RejectReason)> {
    out.iter()
        .filter(|(c, _)| *c == to)
        .filter_map(|(_, m)| match m {
            HostToClient::InputRejected { seq, reason, .. } => Some((seq.0, *reason)),
            _ => None,
        })
        .collect()
}

fn sealed(out: &[(ConnId, HostToClient)], to: ConnId) -> Vec<(ControllerEpoch, u64)> {
    out.iter()
        .filter(|(c, _)| *c == to)
        .filter_map(|(_, m)| match m {
            HostToClient::InputSealed { epoch, through, .. } => Some((*epoch, through.0)),
            _ => None,
        })
        .collect()
}

fn stub_inputs(r: &mut Registry<StubBackend>, conn: ConnId, page: PageId, epoch: u64) -> Value {
    stub_state(r, conn, page, epoch)["inputs"].clone()
}

#[test]
fn a_read_only_connection_only_watches() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.handle(C, read_only(true));
    let out = drain(&mut r);
    assert!(out.iter().any(|(c, m)| *c == C
        && matches!(
            m,
            HostToClient::ConnectionReadOnlySet {
                read_only: true,
                ..
            }
        )));
    assert!(r.is_read_only(C));

    r.handle(
        C,
        ClientToHost::CreatePage {
            request: RequestId(5),
            url: "https://b.test/".into(),
            profile: ProfileSelector::Shared,
            policy: PagePolicy::default(),
            width: 32,
            height: 16,
            scale_milli: 2000,
        },
    );
    r.handle(
        C,
        ClientToHost::ShutdownHost {
            request: RequestId(6),
        },
    );
    r.handle(
        C,
        ClientToHost::Attach {
            request: RequestId(7),
            page,
            role: Role::Controller,
        },
    );
    let out = drain(&mut r);
    let refused: Vec<(Option<RequestId>, RejectReason)> = out
        .iter()
        .filter_map(|(c, m)| match m {
            HostToClient::Rejected {
                request, reason, ..
            } if *c == C => Some((*request, *reason)),
            _ => None,
        })
        .collect();
    assert_eq!(
        refused,
        [
            (Some(RequestId(5)), RejectReason::NotController),
            (Some(RequestId(6)), RejectReason::NotController),
            (Some(RequestId(7)), RejectReason::NotController),
        ]
    );
    assert_eq!(r.page_ids(), [page], "no page was created");
    assert!(!r.is_shutting_down(), "the host keeps running");
    assert_eq!(
        r.snapshot(page).and_then(|s| s.controller_epoch),
        Some(ControllerEpoch(1)),
        "control never moved"
    );

    // It may watch: snapshot, ring (read-only descriptor), cursor, never the blob.
    r.handle(
        C,
        ClientToHost::Attach {
            request: RequestId(8),
            page,
            role: Role::Observer,
        },
    );
    let outbound = r.take_outbound();
    assert!(outbound.iter().any(|o| o.to == C
        && matches!(
            o.message,
            HostToClient::Attached {
                role: Role::Observer,
                epoch: None,
                document_blob: None,
                ..
            }
        )));
    let ring = outbound
        .iter()
        .find(|o| o.to == C && matches!(o.message, HostToClient::FrameRing(_)))
        .and_then(|o| o.fd.as_ref())
        .expect("a ring descriptor");
    use std::os::fd::AsFd as _;
    assert!(conn_web::ipc::descriptor_is_read_only(ring.as_fd()).expect("flags"));
    assert!(
        conn_web::ipc::probe_writable_mapping(ring.as_fd()).is_err(),
        "an observer cannot map its ring writable"
    );
    assert!(
        outbound
            .iter()
            .any(|o| o.to == C && matches!(o.message, HostToClient::CursorChanged { .. }))
    );

    // Even naming the current epoch, every mutation is refused as not the controller's.
    r.handle(C, navigate(page, 1, "https://x.test/"));
    r.handle(C, input_msg(page, 1, 1, None));
    r.handle(C, seal(page, 1, 0));
    let out = drain(&mut r);
    assert_eq!(
        rejections(&out, C),
        [
            RejectReason::NotController,
            RejectReason::NotController,
            RejectReason::NotController
        ]
    );
    assert_eq!(stub_inputs(&mut r, A, page, 1), json!(0));

    // Detach is allowed; lifting the mode makes it a normal connection again.
    r.handle(C, ClientToHost::Detach { page });
    r.handle(C, read_only(false));
    drain(&mut r);
    let out = attach(&mut r, C, page, Role::Controller);
    assert!(out.iter().any(|(c, m)| *c == A
        && matches!(m, HostToClient::ControlRevoked { epoch, .. } if *epoch == ControllerEpoch(2))));
    // A connection's mode ends with it.
    r.handle(B, read_only(true));
    r.disconnected(B);
    assert!(!r.is_read_only(B));
}

#[test]
fn an_attached_observer_is_refused_every_mutation() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    attach(&mut r, B, page, Role::Observer);
    let dialog = r.backend_mut_for_tests().open_dialog(
        page,
        DialogKind::Alert {
            message: "hi".into(),
        },
    );
    let picker = r
        .backend_mut_for_tests()
        .open_picker(page, PickerMode::Open);
    let download = r
        .backend_mut_for_tests()
        .open_picker(page, PickerMode::Save);
    let menu = r.backend_mut_for_tests().open_menu(page, 4.0, 4.0);
    drain(&mut r);
    let epoch = ControllerEpoch(1);
    let mutations = vec![
        input_msg(page, 1, 1, None),
        seal(page, 1, 0),
        edit_seq(page, 1, 1, EditCommand::Paste),
        cdp(page, 1, "Runtime.evaluate", json!({"expression": "1"})),
        ClientToHost::FinalizeHandoverReplay {
            request: RequestId(10),
            page,
            epoch,
            handover_nonce: 1,
        },
        navigate(page, 1, "https://x.test/"),
        ClientToHost::History {
            page,
            epoch,
            delta: 0,
        },
        ClientToHost::Resize {
            page,
            epoch,
            width: 40,
            height: 40,
            scale_milli: 2000,
        },
        ClientToHost::SetVisible {
            page,
            epoch,
            visible: false,
            hidden_mode: HiddenMode::Suspend,
        },
        ClientToHost::SetFrameRate {
            page,
            epoch,
            frames_per_second: 30,
        },
        ClientToHost::SetPolicy {
            page,
            epoch,
            policy: PagePolicy::default(),
        },
        ClientToHost::ExecuteJs(ExecuteJs {
            request: RequestId(11),
            page,
            epoch,
            document: doc,
            expected_origin: LOGIN_ORIGIN.into(),
            world: ScriptWorld::Main,
            source: "1".into(),
            timeout_ms: 100,
        }),
        fill_request(page, 1, doc, CredentialField::Password, true),
        ClientToHost::DialogReply(DialogReply {
            id: dialog,
            epoch,
            accept: true,
            text: None,
        }),
        ClientToHost::PickerReply(PickerReply {
            id: picker,
            epoch,
            paths: vec!["/tmp/x".into()],
        }),
        ClientToHost::PickerReply(PickerReply {
            id: download,
            epoch,
            paths: vec!["/tmp/x".into()],
        }),
        reply_menu(menu, 1, Some(STUB_RELOAD_COMMAND)),
        ClientToHost::OpenDevTools {
            page,
            epoch,
            inspect_at: None,
        },
        ClientToHost::ClosePage { page, epoch },
        ClientToHost::EvictPage { page, epoch },
    ];
    let n = mutations.len();
    for message in mutations {
        r.handle(B, message);
    }
    let out = drain(&mut r);
    assert_eq!(
        rejections(&out, B),
        vec![RejectReason::NotController; n],
        "{out:?}"
    );
    assert!(
        !out.iter().any(|(c, m)| *c == B
            && matches!(
                m,
                HostToClient::FillCredentialResult { .. }
                    | HostToClient::JsResult { .. }
                    | HostToClient::InputAck { .. }
                    | HostToClient::InputSealed { .. }
                    | HostToClient::CdpResult { .. }
            )),
        "nothing ran"
    );
    assert_eq!(r.page_ids(), [page], "the page lives on");
    assert!(!r.credential_locked(page));
    assert_eq!(
        r.pending_menus(),
        1,
        "the menu still waits for its controller"
    );
    assert!(
        r.backend().answers().is_empty(),
        "no dialog or picker answered"
    );
    let state = stub_state(&mut r, A, page, 1);
    assert_eq!(state["inputs"], json!(0));
    assert_eq!(state["edit_commands"], json!([]));
    assert_eq!(state["size"], json!([32, 16, 2000]));
}

#[test]
fn a_failed_edit_command_is_refused_with_its_sequence_and_applies_nothing() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.handle(A, input_msg(page, 1, 1, None));
    r.backend_mut_for_tests().set_frameless(page, true);
    let replay = ReplayId {
        handover_nonce: 3,
        seq: 1,
    };
    r.handle(
        A,
        ClientToHost::EditCommand {
            page,
            epoch: ControllerEpoch(1),
            command: EditCommand::Paste,
            seq: InputSeq(2),
            replay_id: Some(replay),
        },
    );
    let out = drain(&mut r);
    assert_eq!(acks(&out, A), [1]);
    assert_eq!(
        input_rejections(&out, A),
        [(2, RejectReason::BackendFailed)]
    );
    assert!(
        !out.iter()
            .any(|(_, m)| matches!(m, HostToClient::Rejected { .. })),
        "never a requestless Rejected for sequenced input"
    );
    assert_eq!(r.last_input(page), Some(InputSeq(1)), "not advanced");
    assert!(r.replay_ids(page, 3).is_empty(), "not recorded");

    // The same sequence number applies once the view has its frame back.
    r.backend_mut_for_tests().set_frameless(page, false);
    r.handle(A, edit_seq(page, 1, 2, EditCommand::Paste));
    let out = drain(&mut r);
    assert_eq!(acks(&out, A), [2]);
    assert_eq!(r.backend().edit_commands(page), [EditCommand::Paste]);
    assert_eq!(r.last_input(page), Some(InputSeq(2)));

    // Input and edit commands share one sequence.
    r.handle(A, edit_seq(page, 1, 2, EditCommand::Undo));
    r.handle(A, input_msg(page, 1, 2, None));
    let out = drain(&mut r);
    assert_eq!(
        input_rejections(&out, A),
        [
            (2, RejectReason::OutOfOrderInput),
            (2, RejectReason::OutOfOrderInput)
        ]
    );
}

#[test]
fn replay_ids_survive_a_crash_mid_replay_until_finalized() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    let id = |seq| {
        Some(ReplayId {
            handover_nonce: 77,
            seq,
        })
    };
    // The first new controller replays three inputs, then crashes before finalizing.
    attach(&mut r, B, page, Role::Controller);
    for seq in 1..=3 {
        r.handle(B, input_msg(page, 2, seq, id(seq)));
    }
    // Live input never clears the ledger.
    r.handle(B, input_msg(page, 2, 4, None));
    let out = drain(&mut r);
    assert_eq!(acks(&out, B), [1, 2, 3, 4]);
    assert_eq!(stub_inputs(&mut r, B, page, 2), json!(4));
    r.disconnected(B);
    assert_eq!(r.replay_ids(page, 77), [1, 2, 3]);

    // Its successor replays the whole handover: the applied ids are acknowledged no-ops.
    attach(&mut r, C, page, Role::Controller);
    for seq in 1..=5 {
        r.handle(C, input_msg(page, 3, seq, id(seq)));
    }
    let out = drain(&mut r);
    assert_eq!(acks(&out, C), [1, 2, 3, 4, 5], "every replay acknowledged");
    assert_eq!(
        stub_inputs(&mut r, C, page, 3),
        json!(6),
        "only replay ids 4 and 5 reached the engine"
    );
    assert_eq!(r.last_input(page), Some(InputSeq(5)), "no-ops advance too");
    assert_eq!(r.replay_ids(page, 77), [1, 2, 3, 4, 5]);

    // A ceiling refuses a new id instead of forgetting an old one.
    r.set_replay_ceiling(5);
    r.handle(C, input_msg(page, 3, 6, id(6)));
    r.handle(C, input_msg(page, 3, 6, id(1)));
    let out = drain(&mut r);
    assert_eq!(
        input_rejections(&out, C),
        [(6, RejectReason::InvalidArgument)]
    );
    assert_eq!(acks(&out, C), [6], "a recorded id still replays as a no-op");
    assert_eq!(r.replay_ids(page, 77), [1, 2, 3, 4, 5], "nothing evicted");

    // Finalizing forgets the handover; only the controller may.
    r.handle(
        B,
        ClientToHost::FinalizeHandoverReplay {
            request: RequestId(20),
            page,
            epoch: ControllerEpoch(3),
            handover_nonce: 77,
        },
    );
    r.handle(
        C,
        ClientToHost::FinalizeHandoverReplay {
            request: RequestId(21),
            page,
            epoch: ControllerEpoch(3),
            handover_nonce: 77,
        },
    );
    let out = drain(&mut r);
    assert!(out.iter().any(|(c, m)| *c == C
        && matches!(
            m,
            HostToClient::HandoverReplayFinalized {
                request: RequestId(21),
                handover_nonce: 77,
                ..
            }
        )));
    assert!(r.replay_ids(page, 77).is_empty());
    r.handle(C, input_msg(page, 3, 7, id(1)));
    drain(&mut r);
    assert_eq!(stub_inputs(&mut r, C, page, 3), json!(7), "applies again");

    // Closing the page forgets everything with it.
    r.handle(
        C,
        ClientToHost::ClosePage {
            page,
            epoch: ControllerEpoch(3),
        },
    );
    drain(&mut r);
    assert!(r.replay_ids(page, 77).is_empty());
}

#[test]
fn seal_input_checks_through_and_seals_the_epoch_at_once() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    // Nothing applied: an empty barrier answers at once.
    r.handle(A, seal(page, 1, 1));
    let out = drain(&mut r);
    assert_eq!(rejections(&out, A), [RejectReason::OutOfOrderInput]);
    r.handle(A, seal(page, 1, 0));
    let out = r.take_outbound();
    assert!(
        out.iter()
            .any(|o| matches!(o.message, HostToClient::InputSealed { .. })),
        "answered without waiting for the backend"
    );
    assert!(r.backend().barriers(page).is_empty(), "no barrier needed");

    // Sealed: input, edit commands and CDP of this epoch are refused.
    r.handle(A, input_msg(page, 1, 1, None));
    r.handle(A, edit_seq(page, 1, 2, EditCommand::Paste));
    r.handle(A, cdp(page, 1, "Stub.state", json!({})));
    let out = drain(&mut r);
    assert_eq!(
        input_rejections(&out, A),
        [
            (1, RejectReason::InputSealed),
            (2, RejectReason::InputSealed)
        ]
    );
    assert!(out.iter().any(|(_, m)| matches!(
        m,
        HostToClient::Rejected {
            request: Some(RequestId(800)),
            reason: RejectReason::InputSealed,
            ..
        }
    )));
    // Other commands still work, and the next epoch starts unsealed.
    r.handle(A, navigate(page, 1, "https://b.test/"));
    assert!(rejections(&drain(&mut r), A).is_empty());
    attach(&mut r, A, page, Role::Controller);
    r.handle(A, input_msg(page, 2, 1, None));
    assert_eq!(acks(&drain(&mut r), A), [1]);
}

#[test]
fn seal_input_waits_for_the_backend_barrier_over_every_input_and_edit() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    r.handle(A, input_msg(page, 1, 1, None));
    r.handle(A, edit_seq(page, 1, 2, EditCommand::Paste));
    r.handle(A, input_msg(page, 1, 3, None));
    drain(&mut r);
    r.handle(A, seal(page, 1, 2));
    let first = r.take_outbound();
    assert!(
        !first
            .iter()
            .any(|o| matches!(o.message, HostToClient::InputSealed { .. })),
        "not before the barrier"
    );
    let out = drain(&mut r);
    assert_eq!(sealed(&out, A), [(ControllerEpoch(1), 2)]);
    assert_eq!(
        r.backend().barriers(page),
        [3],
        "every input and edit fenced"
    );

    // A barrier that never settles fails within the timeout; the epoch stays sealed.
    attach(&mut r, A, page, Role::Controller);
    r.set_seal_timeout(Duration::from_millis(20));
    r.backend_mut_for_tests().hold_barriers = true;
    r.handle(A, input_msg(page, 2, 1, None));
    r.handle(A, seal(page, 2, 1));
    let early = drain(&mut r);
    assert!(sealed(&early, A).is_empty());
    std::thread::sleep(Duration::from_millis(40));
    let out = drain(&mut r);
    assert!(out.iter().any(|(_, m)| matches!(
        m,
        HostToClient::Rejected {
            request: Some(RequestId(900)),
            reason: RejectReason::BackendFailed,
            ..
        }
    )));
    r.handle(A, input_msg(page, 2, 2, None));
    assert_eq!(
        input_rejections(&drain(&mut r), A),
        [(2, RejectReason::InputSealed)],
        "still sealed after a failed barrier"
    );

    // A takeover mid-barrier answers the old epoch's seal as stale.
    attach(&mut r, A, page, Role::Controller);
    r.handle(A, input_msg(page, 3, 1, None));
    r.handle(A, seal(page, 3, 1));
    drain(&mut r);
    let out = attach(&mut r, B, page, Role::Controller);
    assert!(out.iter().any(|(c, m)| *c == A
        && matches!(
            m,
            HostToClient::Rejected {
                request: Some(RequestId(900)),
                reason: RejectReason::StaleEpoch,
                ..
            }
        )));
}

#[test]
fn seal_input_drains_direct_cdp_even_through_zero() {
    let mut r = deferring();
    let (page, _) = deferred_page(&mut r);
    // A direct `Input.*` CDP command is in flight; nothing sequenced was applied.
    r.handle(
        A,
        ClientToHost::Cdp(CdpRequest {
            request: RequestId(30),
            page,
            epoch: ControllerEpoch(1),
            method: "Input.dispatchKeyEvent".into(),
            params: json!({"type": "keyDown"}),
        }),
    );
    r.handle(
        A,
        ClientToHost::SealInput {
            request: RequestId(31),
            page,
            epoch: ControllerEpoch(1),
            through: InputSeq(0),
        },
    );
    let out = pump(&mut r);
    assert!(
        !out.iter()
            .any(|(_, m)| matches!(m, HostToClient::InputSealed { .. })),
        "waits for the CDP command at through 0: {out:?}"
    );
    let out = pump(&mut r);
    assert!(
        !out.iter()
            .any(|(_, m)| matches!(m, HostToClient::InputSealed { .. })),
        "the backend's barrier alone is not enough"
    );
    let ticket = r.backend_mut_for_tests().cdp.pop().expect("deferred CDP");
    r.backend_mut_for_tests()
        .extra
        .push(BackendEvent::CdpCompleted {
            ticket,
            outcome: CdpOutcome::Ok { result: json!({}) },
        });
    let out = pump(&mut r);
    let order: Vec<&str> = out
        .iter()
        .filter_map(|(_, m)| match m {
            HostToClient::CdpResult { .. } => Some("cdp"),
            HostToClient::InputSealed { .. } => Some("sealed"),
            _ => None,
        })
        .collect();
    assert_eq!(order, ["cdp", "sealed"], "the reply first, then the seal");
}

fn address_changed(
    r: &mut Registry<StubBackend>,
    page: PageId,
    document: DocumentId,
    url: &str,
    history: (bool, bool),
) -> Vec<(ConnId, HostToClient)> {
    r.backend_mut_for_tests()
        .emit(BackendEvent::AddressChanged {
            page,
            document,
            url: url.into(),
            can_go_back: history.0,
            can_go_forward: history.1,
        });
    drain(r)
}

fn published(out: &[(ConnId, HostToClient)], to: ConnId) -> Vec<PageSnapshot> {
    out.iter()
        .filter(|(c, _)| *c == to)
        .filter_map(|(_, m)| match m {
            HostToClient::Snapshot(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_same_document_route_moves_the_address_and_nothing_of_the_document() {
    let mut r = registry();
    let page = create(&mut r, A, "https://a.test/");
    attach(&mut r, B, page, Role::Observer);
    r.handle(
        A,
        ClientToHost::RegisterScriptTemplate {
            page,
            epoch: ControllerEpoch(1),
            template: ScriptTokenTemplate {
                id: "bridge".into(),
                source: "start(\"__T__\")".into(),
                placeholder: "\"__T__\"".into(),
                world: ScriptWorld::Main,
                origins: ScriptOrigins::Exact {
                    origins: vec!["https://a.test".into()],
                },
                all_frames: false,
            },
        },
    );
    // Initial load: the commit first, then the route the page takes once its scripts run.
    r.handle(A, navigate(page, 1, "https://a.test/mission"));
    drain(&mut r);
    let doc = document(&r, page);
    r.handle(
        A,
        ClientToHost::SetDocumentBlob {
            page,
            epoch: ControllerEpoch(1),
            document: doc,
            expected_origin: "https://a.test".into(),
            blob: OpaqueBlob(b"secret".to_vec()),
        },
    );
    drain(&mut r);
    let before = r.snapshot(page).expect("snapshot");
    assert_eq!(r.token_count(page), 1, "a token");
    assert!(r.has_blob(page, doc), "a blob");

    let out = address_changed(
        &mut r,
        page,
        doc,
        "https://a.test/mission#/tasks",
        (true, false),
    );
    let after = r.snapshot(page).expect("snapshot");
    assert_eq!(after.url, "https://a.test/mission#/tasks", "the route");
    assert!(after.can_go_back && !after.can_go_forward, "history");
    assert_eq!(after.revision, before.revision + 1, "published once");
    assert_eq!(after.document, before.document, "the same document");
    assert_eq!(after.nav_seq, before.nav_seq, "no navigation");
    assert_eq!(after.origin, before.origin, "the same origin");
    assert_eq!(r.token_count(page), 1, "tokens kept");
    assert!(r.has_blob(page, doc), "blob kept");
    for to in [A, B] {
        assert_eq!(
            published(&out, to)
                .iter()
                .map(|s| s.url.as_str())
                .collect::<Vec<_>>(),
            ["https://a.test/mission#/tasks"],
            "{to} hears it"
        );
    }
    assert!(
        !out.iter()
            .any(|(_, m)| matches!(m, HostToClient::DocumentCommitted(_))),
        "no commit"
    );

    // Nothing changed: nothing published.
    let out = address_changed(
        &mut r,
        page,
        doc,
        "https://a.test/mission#/tasks",
        (true, false),
    );
    assert!(published(&out, A).is_empty(), "unchanged");
    // History alone changed.
    address_changed(
        &mut r,
        page,
        doc,
        "https://a.test/mission#/tasks",
        (true, true),
    );
    let history = r.snapshot(page).expect("snapshot");
    assert!(history.can_go_forward, "forward");
    assert_eq!(history.revision, after.revision + 1, "published");
}

#[test]
fn stale_cross_origin_and_locked_address_changes_are_dropped() {
    let mut r = registry();
    let (page, doc) = login_page(&mut r);
    let before = r.snapshot(page).expect("snapshot");
    let unchanged = |r: &Registry<StubBackend>, why: &str| {
        let now = r.snapshot(page).expect("snapshot");
        assert_eq!(now.url, before.url, "{why}");
        assert_eq!(now.revision, before.revision, "{why}");
    };

    // Another (stale or not yet committed) document.
    let out = address_changed(
        &mut r,
        page,
        DocumentId(doc.0 + 1000),
        "https://login.test/#/x",
        (true, false),
    );
    assert!(published(&out, A).is_empty());
    unchanged(&r, "another document");

    // A cross-document load shows its URL before it commits: another origin is never taken.
    for url in [
        "https://evil.test/#/tasks",
        "http://login.test/#/tasks",
        "https://login.test:8443/",
        "about:blank",
        "data:text/html,x",
        "not a url",
    ] {
        let out = address_changed(&mut r, page, doc, url, (true, false));
        assert!(published(&out, A).is_empty(), "{url}");
        unchanged(&r, url);
    }

    // Locked: no address moves, ever.
    lock_page(&mut r, page, doc);
    let locked = r.snapshot(page).expect("snapshot");
    let out = address_changed(&mut r, page, doc, "https://login.test/#/x", (true, false));
    assert!(published(&out, A).is_empty(), "locked");
    let now = r.snapshot(page).expect("snapshot");
    assert_eq!(now.url, locked.url, "locked");
    assert_eq!(now.revision, locked.revision, "locked");

    // The next document lifts the lock; the locked one's late change still never lands.
    r.handle(A, navigate(page, 1, "https://next.test/"));
    drain(&mut r);
    let next = document(&r, page);
    let out = address_changed(&mut r, page, doc, "https://next.test/#/late", (true, false));
    assert!(published(&out, A).is_empty(), "the locked document's");
    address_changed(&mut r, page, next, "https://next.test/#/own", (true, false));
    assert_eq!(
        r.snapshot(page).expect("snapshot").url,
        "https://next.test/#/own"
    );
}
