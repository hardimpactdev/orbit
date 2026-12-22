//! [`HostProxy`] against a scripted host on a real socket in this process.

#![expect(clippy::panic, reason = "test helpers panic as assertions")]

use super::*;
use crate::ipc::{FrameRingWriter, IpcServer};
use conn_web_proto::{FrameGeometry, LoadingState};

const ARCHIVE: &str = "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";
const PAGE: PageId = PageId(7);

fn hello() -> Hello {
    Hello::new(ARCHIVE, "dev")
}

struct Fixture {
    _root: tempfile::TempDir,
    _server: IpcServer,
    host: Connection,
    proxy: HostProxy,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().expect("tempdir");
    let dir = root.path().join("ns");
    let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("bind");
    let (host, proxy) = std::thread::scope(|scope| {
        let accept = scope.spawn(|| {
            let mut host = server.accept().expect("accept");
            host.handshake(&hello()).expect("host handshake");
            host
        });
        let proxy =
            HostProxy::connect(&dir, &PeerRequirement::SameUser, &hello()).expect("connect");
        (accept.join().expect("accept thread"), proxy)
    });
    host.set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    Fixture {
        _root: root,
        _server: server,
        host,
        proxy,
    }
}

fn snapshot(revision: u64, title: &str, generation: u64) -> PageSnapshot {
    PageSnapshot {
        page: PAGE,
        revision,
        nav_seq: 1,
        document: Some(DocumentId(1)),
        url: "https://panel.test/".into(),
        origin: Some("https://panel.test".into()),
        title: title.into(),
        loading: LoadingState::Idle,
        can_go_back: false,
        can_go_forward: false,
        controller_epoch: Some(ControllerEpoch(1)),
        frame: Some(FrameGeometry {
            generation,
            width: 64,
            height: 32,
            scale_milli: 2000,
        }),
        devtools_open: false,
        devtools: None,
        devtools_parent: None,
        credential_locked: false,
    }
}

fn request() -> PageRequest {
    PageRequest {
        url: "https://panel.test/".into(),
        profile: ProfileSelector::Shared,
        policy: PagePolicy::default(),
        width: 64,
        height: 32,
        scale_milli: 2000,
    }
}

fn recv(host: &mut Connection) -> ClientToHost {
    host.recv_message::<ClientToHost>().expect("host recv").0
}

/// Creates the page through the proxy while `host` answers as controller with epoch 1.
fn create(fx: &mut Fixture) -> PageHandle {
    std::thread::scope(|scope| {
        let proxy = &fx.proxy;
        let pending = scope.spawn(move || proxy.create_page(request()));
        let ClientToHost::CreatePage { request, .. } = recv(&mut fx.host) else {
            panic!("expected CreatePage");
        };
        fx.host
            .send_message(
                &HostToClient::Attached {
                    request,
                    role: Role::Controller,
                    epoch: Some(ControllerEpoch(1)),
                    snapshot: snapshot(1, "one", 1),
                    document_blob: None,
                },
                None,
            )
            .expect("attached");
        pending.join().expect("create thread").expect("create")
    })
}

fn announce(host: &mut Connection, writer: &FrameRingWriter) {
    let geometry = writer.geometry();
    host.send_message(
        &HostToClient::FrameRing(FrameRingAnnouncement {
            page: PAGE,
            geometry: FrameGeometry {
                generation: geometry.generation,
                width: geometry.width,
                height: geometry.height,
                scale_milli: 2000,
            },
        }),
        Some(writer.fd()),
    )
    .expect("announce");
}

fn wait_for(proxy: &HostProxy, matches: impl Fn(&HostToClient) -> bool) -> HostToClient {
    loop {
        let event = proxy
            .next_event(Duration::from_secs(10))
            .expect("event before timeout");
        if matches(&event) {
            return event;
        }
    }
}

fn fill(writer: &mut FrameRingWriter, byte: u8) {
    writer.write_with(|_, slot| slot.fill(byte));
}

#[test]
fn snapshots_are_cached_and_frames_land_in_a_reused_buffer() {
    let mut fx = fixture();
    let mut page = create(&mut fx);
    assert_eq!(page.id(), PAGE, "handle names the page");
    assert_eq!(
        page.epoch(),
        Some(ControllerEpoch(1)),
        "controller epoch cached"
    );
    assert_eq!(
        page.snapshot().map(|s| s.revision),
        Some(1),
        "attach snapshot cached"
    );

    let mut writer = FrameRingWriter::create(64, 32, 1).expect("ring");
    announce(&mut fx.host, &writer);
    fill(&mut writer, 0x11);
    fx.host
        .send_message(&HostToClient::Snapshot(snapshot(2, "two", 1)), None)
        .expect("snapshot");
    // An older snapshot arriving late never replaces a newer one.
    fx.host
        .send_message(&HostToClient::Snapshot(snapshot(1, "stale", 1)), None)
        .expect("snapshot");
    fx.host
        .send_message(
            &HostToClient::NewTabRequested {
                page: PAGE,
                url: "marker".into(),
            },
            None,
        )
        .expect("marker");
    wait_for(&fx.proxy, |e| {
        matches!(e, HostToClient::NewTabRequested { .. })
    });
    assert_eq!(
        page.snapshot().map(|s| s.title.clone()),
        Some("two".to_owned()),
        "newest pushed snapshot is served without a request"
    );

    let frame = page.read_frame().expect("first frame");
    assert_eq!(frame.frame_no, 1, "first frame");
    assert!(frame.bgra.iter().all(|&b| b == 0x11), "frame bytes");
    assert_eq!(frame.scale_milli, 2000, "scale from the announcement");
    let buffer = page.frame_buffer_ptr();
    assert!(page.read_frame().is_none(), "no new frame yet");
    fill(&mut writer, 0x22);
    let frame = page.read_frame().expect("second frame");
    assert!(frame.bgra.iter().all(|&b| b == 0x22), "second frame bytes");
    assert_eq!(page.frame_buffer_ptr(), buffer, "the copy buffer is reused");

    // A resize brings a new ring; the handle follows it.
    let mut resized = writer.resize(64, 64).expect("resize");
    announce(&mut fx.host, &resized);
    fill(&mut resized, 0x33);
    wait_for(&fx.proxy, |e| matches!(e, HostToClient::FrameRing(_)));
    let frame = page.read_frame().expect("frame from the new ring");
    assert_eq!(frame.geometry.generation, 2, "new generation");
    assert_eq!(frame.geometry.height, 64, "new size");
    assert!(frame.bgra.iter().all(|&b| b == 0x33), "new ring bytes");
}

#[test]
fn dropping_a_handle_detaches_and_never_closes_the_page() {
    let mut fx = fixture();
    let page = create(&mut fx);
    drop(page);
    assert_eq!(
        recv(&mut fx.host),
        ClientToHost::Detach { page: PAGE },
        "drop sends Detach"
    );
    fx.host
        .set_read_timeout(Some(Duration::from_millis(300)))
        .expect("timeout");
    match fx.host.recv() {
        Err(IpcError::Io(err)) if err.kind() == std::io::ErrorKind::WouldBlock => {}
        other => panic!("nothing follows Detach, got {other:?}"),
    }
}

#[test]
fn a_rejected_request_fails_with_its_reason() {
    let mut fx = fixture();
    let result = std::thread::scope(|scope| {
        let proxy = &fx.proxy;
        let pending = scope.spawn(move || proxy.attach(PageId(99), Role::Observer));
        let ClientToHost::Attach { request, .. } = recv(&mut fx.host) else {
            panic!("expected Attach");
        };
        fx.host
            .send_message(
                &HostToClient::Rejected {
                    request: Some(request),
                    page: Some(PageId(99)),
                    reason: RejectReason::UnknownPage,
                },
                None,
            )
            .expect("reject");
        pending.join().expect("attach thread")
    });
    assert!(
        matches!(result, Err(ProxyError::Rejected(RejectReason::UnknownPage))),
        "rejection surfaces: {result:?}"
    );
}

#[test]
fn control_revoked_turns_the_handle_into_an_observer() {
    let mut fx = fixture();
    let page = create(&mut fx);
    fx.host
        .send_message(
            &HostToClient::ControlRevoked {
                page: PAGE,
                epoch: ControllerEpoch(2),
            },
            None,
        )
        .expect("revoke");
    wait_for(&fx.proxy, |e| {
        matches!(e, HostToClient::ControlRevoked { .. })
    });
    assert_eq!(page.role(), Some(Role::Observer), "now an observer");
    assert_eq!(page.epoch(), None, "no epoch");
    assert!(
        matches!(
            page.navigate("https://x.test/"),
            Err(ProxyError::NotController)
        ),
        "observer cannot navigate"
    );
}

#[test]
fn host_shutdown_wakes_pending_requests() {
    let mut fx = fixture();
    let result = std::thread::scope(|scope| {
        let proxy = &fx.proxy;
        let pending = scope.spawn(move || proxy.attach(PAGE, Role::Observer));
        let _ = recv(&mut fx.host);
        fx.host
            .send_message(
                &Preamble::Shutdown {
                    reason: ShutdownReason::HostExiting,
                },
                None,
            )
            .expect("shutdown");
        pending.join().expect("attach thread")
    });
    assert!(
        matches!(
            result,
            Err(ProxyError::HostShutdown(ShutdownReason::HostExiting))
        ),
        "pending request ends with the shutdown: {result:?}"
    );
    assert!(
        matches!(
            fx.proxy.closed(),
            Some(ProxyError::HostShutdown(ShutdownReason::HostExiting))
        ),
        "proxy reports the shutdown"
    );
}

#[test]
fn only_the_last_handle_for_a_page_detaches() {
    let mut fx = fixture();
    let observer = create(&mut fx);
    // Taking control from the same connection yields a second handle on the same attachment.
    let controller = std::thread::scope(|scope| {
        let proxy = &fx.proxy;
        let pending = scope.spawn(move || proxy.attach(PAGE, Role::Controller));
        let ClientToHost::Attach { request, .. } = recv(&mut fx.host) else {
            panic!("expected Attach");
        };
        fx.host
            .send_message(
                &HostToClient::Attached {
                    request,
                    role: Role::Controller,
                    epoch: Some(ControllerEpoch(2)),
                    snapshot: snapshot(2, "two", 1),
                    document_blob: None,
                },
                None,
            )
            .expect("attached");
        pending.join().expect("attach thread").expect("attach")
    });
    drop(observer);
    assert_eq!(
        controller.epoch(),
        Some(ControllerEpoch(2)),
        "the remaining handle keeps the attachment"
    );
    fx.host
        .set_read_timeout(Some(Duration::from_millis(300)))
        .expect("timeout");
    assert!(fx.host.recv().is_err(), "no Detach while a handle remains");
    drop(controller);
    fx.host
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    assert_eq!(
        recv(&mut fx.host),
        ClientToHost::Detach { page: PAGE },
        "the last handle detaches"
    );
}

#[test]
fn a_devtools_companion_is_attached_before_its_ring_and_driven_with_the_parent_epoch() {
    const COMPANION: PageId = PageId(8);
    let mut fx = fixture();
    let page = create(&mut fx);
    page.open_devtools(Some((10.0, 20.0))).expect("open");
    assert_eq!(
        recv(&mut fx.host),
        ClientToHost::OpenDevTools {
            page: PAGE,
            epoch: ControllerEpoch(1),
            inspect_at: Some((10.0, 20.0)),
        }
    );
    // A ring for a page the client does not know is dropped; the companion's is announced first.
    let companion = PageSnapshot {
        page: COMPANION,
        url: "devtools://devtools/bundled/devtools_app.html".into(),
        devtools_parent: Some(PAGE),
        ..snapshot(1, "DevTools", 1)
    };
    fx.host
        .send_message(
            &HostToClient::DevToolsAttached {
                parent: PAGE,
                epoch: ControllerEpoch(1),
                snapshot: companion,
            },
            None,
        )
        .expect("attached");
    let mut writer = FrameRingWriter::create(64, 32, 1).expect("ring");
    let geometry = writer.geometry();
    fx.host
        .send_message(
            &HostToClient::FrameRing(FrameRingAnnouncement {
                page: COMPANION,
                geometry: FrameGeometry {
                    generation: geometry.generation,
                    width: geometry.width,
                    height: geometry.height,
                    scale_milli: 2000,
                },
            }),
            Some(writer.fd()),
        )
        .expect("ring");
    fill(&mut writer, 0x44);
    wait_for(
        &fx.proxy,
        |e| matches!(e, HostToClient::FrameRing(r) if r.page == COMPANION),
    );

    let mut devtools = page.devtools().expect("companion handle");
    assert_eq!(devtools.id(), COMPANION);
    assert_eq!(devtools.devtools_parent(), Some(PAGE));
    assert_eq!(
        devtools.epoch(),
        Some(ControllerEpoch(1)),
        "the parent's epoch"
    );
    let frame = devtools
        .read_frame()
        .expect("the companion's ring was kept");
    assert!(frame.bgra.iter().all(|&b| b == 0x44));
    devtools.resize(64, 64, 2000).expect("resize companion");
    assert!(matches!(
        recv(&mut fx.host),
        ClientToHost::Resize {
            page: COMPANION,
            epoch: ControllerEpoch(1),
            ..
        }
    ));
    assert!(
        fx.proxy.devtools_handle(PAGE).is_err(),
        "an ordinary page is no companion"
    );

    page.reply_menu(MenuId(3), Some(conn_web_proto::INSPECT_COMMAND_ID))
        .expect("menu reply");
    assert_eq!(
        recv(&mut fx.host),
        ClientToHost::ContextMenuReply(ContextMenuReply {
            id: MenuId(3),
            epoch: ControllerEpoch(1),
            command: Some(conn_web_proto::INSPECT_COMMAND_ID),
        })
    );
    page.close_devtools().expect("close devtools");
    assert_eq!(
        recv(&mut fx.host),
        ClientToHost::CloseDevTools {
            page: PAGE,
            epoch: ControllerEpoch(1),
        }
    );
    fx.host
        .send_message(
            &HostToClient::PageClosed {
                page: COMPANION,
                reason: CloseReason::Closed,
            },
            None,
        )
        .expect("closed");
    wait_for(&fx.proxy, |e| matches!(e, HostToClient::PageClosed { .. }));
    assert_eq!(devtools.closed(), Some(CloseReason::Closed));
    assert!(
        page.devtools().is_none(),
        "a closed companion has no new handles"
    );
}

/// Attaches through the proxy while `host` answers with `role`, `epoch` and `blob`.
fn attach_with(
    fx: &mut Fixture,
    role: Role,
    epoch: Option<ControllerEpoch>,
    blob: Option<DocumentBlob>,
) -> PageHandle {
    std::thread::scope(|scope| {
        let proxy = &fx.proxy;
        let pending = scope.spawn(move || proxy.attach(PAGE, role));
        let ClientToHost::Attach { request, .. } = recv(&mut fx.host) else {
            panic!("expected Attach");
        };
        fx.host
            .send_message(
                &HostToClient::Attached {
                    request,
                    role,
                    epoch,
                    snapshot: snapshot(2, "two", 1),
                    document_blob: blob,
                },
                None,
            )
            .expect("attached");
        pending.join().expect("attach thread").expect("attach")
    })
}

fn blob(document: u64) -> DocumentBlob {
    DocumentBlob {
        document: DocumentId(document),
        blob: OpaqueBlob(b"bridge-credentials".to_vec()),
    }
}

/// Waits until the receive thread applied everything the host sent before `marker`.
fn sync(fx: &mut Fixture, marker: &str) {
    fx.host
        .send_message(
            &HostToClient::NewTabRequested {
                page: PAGE,
                url: marker.into(),
            },
            None,
        )
        .expect("marker");
    wait_for(
        &fx.proxy,
        |event| matches!(event, HostToClient::NewTabRequested { url, .. } if url == marker),
    );
}

#[test]
fn a_controller_recovers_its_document_blob_until_the_document_or_control_changes() {
    let mut fx = fixture();
    let page = attach_with(
        &mut fx,
        Role::Controller,
        Some(ControllerEpoch(2)),
        Some(blob(1)),
    );
    assert_eq!(
        page.document_blob(),
        Some((DocumentId(1), OpaqueBlob(b"bridge-credentials".to_vec()))),
        "the attach recovers the committed document's blob"
    );
    // A write is not acknowledged, so it does not change the recovered value.
    page.set_document_blob(DocumentId(1), "https://panel.test", OpaqueBlob(vec![9]))
        .expect("send blob");
    assert!(matches!(
        recv(&mut fx.host),
        ClientToHost::SetDocumentBlob { blob, .. } if blob.0 == [9]
    ));
    assert_eq!(page.document_blob().map(|(d, _)| d), Some(DocumentId(1)));

    // A new document clears it.
    fx.host
        .send_message(
            &HostToClient::DocumentCommitted(conn_web_proto::DocumentCommitted {
                page: PAGE,
                document: DocumentId(2),
                url: "https://panel.test/next".into(),
                origin: "https://panel.test".into(),
            }),
            None,
        )
        .expect("commit");
    sync(&mut fx, "after-commit");
    assert_eq!(page.document_blob(), None, "a commit clears the blob");

    // Revocation clears it.
    let again = attach_with(
        &mut fx,
        Role::Controller,
        Some(ControllerEpoch(3)),
        Some(blob(1)),
    );
    assert!(again.document_blob().is_some());
    fx.host
        .send_message(
            &HostToClient::ControlRevoked {
                page: PAGE,
                epoch: ControllerEpoch(4),
            },
            None,
        )
        .expect("revoke");
    sync(&mut fx, "after-revoke");
    assert_eq!(page.document_blob(), None, "revocation clears the blob");

    // A blob for another document than the snapshot's is never cached, and an observer
    // attach never holds one (a downgrade clears it).
    let _controller = attach_with(
        &mut fx,
        Role::Controller,
        Some(ControllerEpoch(5)),
        Some(blob(9)),
    );
    assert_eq!(page.document_blob(), None, "a stale blob is ignored");
    let _ = attach_with(
        &mut fx,
        Role::Controller,
        Some(ControllerEpoch(6)),
        Some(blob(1)),
    );
    assert!(page.document_blob().is_some());
    let _observer = attach_with(&mut fx, Role::Observer, None, Some(blob(1)));
    assert_eq!(page.document_blob(), None, "a downgrade clears the blob");

    // Close clears it.
    let _ = attach_with(
        &mut fx,
        Role::Controller,
        Some(ControllerEpoch(7)),
        Some(blob(1)),
    );
    assert!(page.document_blob().is_some());
    fx.host
        .send_message(
            &HostToClient::PageClosed {
                page: PAGE,
                reason: CloseReason::Closed,
            },
            None,
        )
        .expect("close");
    sync(&mut fx, "after-close");
    assert_eq!(page.document_blob(), None, "a close clears the blob");
}

#[test]
fn a_disconnect_clears_the_document_blob() {
    let mut fx = fixture();
    let page = attach_with(
        &mut fx,
        Role::Controller,
        Some(ControllerEpoch(2)),
        Some(blob(1)),
    );
    assert!(page.document_blob().is_some());
    fx.host.shutdown();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while fx.proxy.closed().is_none() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(fx.proxy.closed().is_some(), "the proxy sees the disconnect");
    assert_eq!(page.document_blob(), None, "a disconnect clears the blob");
}

#[test]
fn the_cursor_is_cached_and_reported() {
    let mut fx = fixture();
    let page = create(&mut fx);
    assert_eq!(page.cursor(), Cursor::Default);
    fx.host
        .send_message(
            &HostToClient::CursorChanged {
                page: PAGE,
                cursor: Cursor::Pointer,
            },
            None,
        )
        .expect("cursor");
    wait_for(&fx.proxy, |event| {
        matches!(
            event,
            HostToClient::CursorChanged {
                cursor: Cursor::Pointer,
                ..
            }
        )
    });
    assert_eq!(page.cursor(), Cursor::Pointer);
}

#[test]
fn typed_page_commands_carry_the_controller_epoch() {
    let mut fx = fixture();
    let page = create(&mut fx);
    let epoch = ControllerEpoch(1);
    page.go_back().expect("back");
    page.go_forward().expect("forward");
    page.reload().expect("reload");
    page.set_visible(false, HiddenMode::KeepRunning)
        .expect("visible");
    page.set_frame_rate(30).expect("fps");
    page.set_policy(PagePolicy::default()).expect("policy");
    page.set_navigation_origin(Some("https://panel.test"))
        .expect("origin");
    page.register_script_template(ScriptTokenTemplate {
        id: "t".into(),
        source: "x(\"T\")".into(),
        placeholder: "\"T\"".into(),
        world: ScriptWorld::Main,
        origins: conn_web_proto::ScriptOrigins::AnyHttps,
        all_frames: false,
    })
    .expect("register");
    page.unregister_script_template("t").expect("unregister");
    page.cdp_subscribe(["Network"]).expect("subscribe");
    let expected = [
        ClientToHost::History {
            page: PAGE,
            epoch,
            delta: -1,
        },
        ClientToHost::History {
            page: PAGE,
            epoch,
            delta: 1,
        },
        ClientToHost::History {
            page: PAGE,
            epoch,
            delta: 0,
        },
        ClientToHost::SetVisible {
            page: PAGE,
            epoch,
            visible: false,
            hidden_mode: HiddenMode::KeepRunning,
        },
        ClientToHost::SetFrameRate {
            page: PAGE,
            epoch,
            frames_per_second: 30,
        },
        ClientToHost::SetPolicy {
            page: PAGE,
            epoch,
            policy: PagePolicy::default(),
        },
        ClientToHost::SetNavigationOrigin {
            page: PAGE,
            epoch,
            origin: Some("https://panel.test".into()),
        },
    ];
    for want in expected {
        assert_eq!(recv(&mut fx.host), want);
    }
    assert!(matches!(
        recv(&mut fx.host),
        ClientToHost::RegisterScriptTemplate {
            epoch: ControllerEpoch(1),
            ..
        }
    ));
    assert!(matches!(
        recv(&mut fx.host),
        ClientToHost::UnregisterScriptTemplate {
            epoch: ControllerEpoch(1),
            ..
        }
    ));
    assert_eq!(
        recv(&mut fx.host),
        ClientToHost::CdpSubscribe {
            page: PAGE,
            epoch,
            domains: vec!["Network".into()],
        }
    );
}

#[test]
fn a_fill_waits_for_its_own_pages_result_and_the_lock_is_read_from_the_snapshot() {
    let mut fx = fixture();
    let page = create(&mut fx);
    assert!(!page.credential_locked());
    let fill = |fx: &mut Fixture, reply_page: PageId, outcome| {
        std::thread::scope(|scope| {
            let host = &mut fx.host;
            let responder = scope.spawn(move || {
                let ClientToHost::FillCredential(request) = recv(host) else {
                    panic!("expected FillCredential");
                };
                assert_eq!(request.page, PAGE);
                assert_eq!(request.epoch, ControllerEpoch(1));
                assert_eq!(request.value.expose(), "pa55-\u{e9}");
                assert!(!format!("{request:?}").contains("pa55"));
                let mut locked = snapshot(2, "one", 1);
                locked.credential_locked = true;
                host.send_message(&HostToClient::Snapshot(locked), None)
                    .expect("snapshot");
                host.send_message(
                    &HostToClient::FillCredentialResult {
                        req_id: request.req_id,
                        page: reply_page,
                        outcome,
                    },
                    None,
                )
                .expect("result");
            });
            let result = page.fill_credential(
                DocumentId(1),
                "https://panel.test",
                CredentialField::Password,
                CredentialTarget::Auto {
                    prefer_focused: true,
                },
                CredentialSecret::new("pa55-\u{e9}"),
                true,
            );
            responder.join().expect("host thread");
            result
        })
    };
    let filled = fill(
        &mut fx,
        PAGE,
        FillCredentialOutcome::Filled { locked: true },
    );
    assert!(
        matches!(filled, Ok(FillCredentialOutcome::Filled { locked: true })),
        "{filled:?}"
    );
    assert!(page.credential_locked(), "the snapshot before the result");
    let foreign = fill(&mut fx, PageId(99), FillCredentialOutcome::Busy);
    assert!(
        matches!(foreign, Err(ProxyError::UnexpectedReply)),
        "a result for another page is refused: {foreign:?}"
    );
}

#[test]
fn a_locked_page_refusal_surfaces_as_rejected() {
    let mut fx = fixture();
    let page = create(&mut fx);
    let result = std::thread::scope(|scope| {
        let host = &mut fx.host;
        let responder = scope.spawn(move || {
            let ClientToHost::ExecuteJs(request) = recv(host) else {
                panic!("expected ExecuteJs");
            };
            host.send_message(
                &HostToClient::Rejected {
                    request: Some(request.request),
                    page: Some(PAGE),
                    reason: RejectReason::CredentialLocked,
                },
                None,
            )
            .expect("reject");
        });
        let result = page.execute_js(
            DocumentId(1),
            "https://panel.test",
            ScriptWorld::Main,
            "1",
            100,
        );
        responder.join().expect("host thread");
        result
    });
    assert!(
        matches!(
            result,
            Err(ProxyError::Rejected(RejectReason::CredentialLocked))
        ),
        "{result:?}"
    );
}

fn geometry(width: u32, height: u32, stride: u32) -> RingGeometry {
    RingGeometry {
        width,
        height,
        stride,
        generation: 1,
    }
}

fn frame_of(geometry: RingGeometry, bgra: &[u8]) -> Frame<'_> {
    Frame {
        frame_no: 1,
        geometry,
        scale_milli: 1000,
        bgra,
    }
}

#[test]
fn frames_become_tight_snapshots() {
    // Tight rows: a straight copy, extra bytes after the frame ignored.
    let tight: Vec<u8> = (0..2 * 2 * 4 + 3).map(|b| b as u8).collect();
    let snapshot = frame_of(geometry(2, 2, 8), &tight)
        .to_snapshot_with_generation(9)
        .expect("tight");
    assert_eq!(
        (snapshot.generation, snapshot.width, snapshot.height),
        (9, 2, 2)
    );
    assert_eq!(snapshot.bgra, tight[..16]);

    // Padded rows: repacked row by row, padding dropped; the last row needs no padding.
    let mut padded = Vec::new();
    for y in 0..3u8 {
        padded.extend_from_slice(&[y; 8]);
        if y < 2 {
            padded.extend_from_slice(&[0xEE; 4]);
        }
    }
    let snapshot = frame_of(geometry(2, 3, 12), &padded)
        .to_snapshot_with_generation(1)
        .expect("padded");
    assert_eq!(snapshot.bgra.len(), 2 * 3 * 4);
    assert!(!snapshot.bgra.contains(&0xEE), "no padding");
    assert_eq!(&snapshot.bgra[16..], &[2; 8]);
}

#[test]
fn invalid_frames_make_no_snapshot() {
    let bytes = vec![0u8; 64];
    for (geometry, why) in [
        (geometry(0, 2, 8), "zero width"),
        (geometry(2, 0, 8), "zero height"),
        (geometry(2, 2, 7), "stride shorter than a row"),
        (geometry(4, 5, 16), "short slice"),
        (geometry(2, 6, 12), "short padded slice"),
        (geometry(u32::MAX, u32::MAX, u32::MAX), "overflow"),
    ] {
        assert!(
            frame_of(geometry, &bytes)
                .to_snapshot_with_generation(1)
                .is_none(),
            "{why}"
        );
    }
}

#[test]
fn snapshot_generations_rise_across_ring_swaps() {
    let mut fx = fixture();
    let mut page = create(&mut fx);
    let mut writer = FrameRingWriter::create(64, 32, 1).expect("ring");
    announce(&mut fx.host, &writer);
    fill(&mut writer, 0x11);
    fx.host
        .send_message(
            &HostToClient::NewTabRequested {
                page: PAGE,
                url: "marker".into(),
            },
            None,
        )
        .expect("marker");
    wait_for(&fx.proxy, |e| {
        matches!(e, HostToClient::NewTabRequested { .. })
    });
    let first = page.take_frame_snapshot().expect("first");
    assert_eq!(first.generation, 1);
    assert_eq!(first.bgra.len(), 64 * 32 * 4);
    assert!(page.take_frame_snapshot().is_none(), "nothing new");
    fill(&mut writer, 0x22);
    fill(&mut writer, 0x23);
    let second = page.take_frame_snapshot().expect("second");
    assert_eq!(second.generation, 2);
    assert!(second.bgra.iter().all(|&b| b == 0x23), "the newest frame");

    // The new ring's frame numbers start again; the snapshot generation does not.
    let mut resized = writer.resize(48, 40).expect("resize");
    announce(&mut fx.host, &resized);
    fill(&mut resized, 0x33);
    wait_for(&fx.proxy, |e| matches!(e, HostToClient::FrameRing(_)));
    let third = page.take_frame_snapshot().expect("third");
    assert_eq!(third.generation, 3, "monotonic across the swap");
    assert_eq!((third.width, third.height), (48, 40));
    assert!(third.bgra.iter().all(|&b| b == 0x33));
}

#[test]
fn edit_commands_carry_the_epoch() {
    let mut fx = fixture();
    let page = create(&mut fx);
    page.execute_edit_command(EditCommand::SelectAll)
        .expect("send");
    assert_eq!(
        recv(&mut fx.host),
        ClientToHost::EditCommand {
            page: PAGE,
            epoch: ControllerEpoch(1),
            command: EditCommand::SelectAll,
            seq: InputSeq(1),
            replay_id: None,
        }
    );
}

#[test]
fn input_and_edit_commands_share_one_sequence_across_clients() {
    let mut fx = fixture();
    let page = create(&mut fx);
    let other = page.client();
    assert_eq!(
        page.input(InputEvent::Focus { focused: true })
            .expect("input"),
        InputSeq(1)
    );
    assert_eq!(
        other
            .execute_edit_command(EditCommand::Paste)
            .expect("edit"),
        InputSeq(2)
    );
    let replay = ReplayId {
        handover_nonce: 9,
        seq: 1,
    };
    assert_eq!(
        other
            .replay_input(InputEvent::Focus { focused: false }, replay)
            .expect("replay"),
        InputSeq(3)
    );
    assert_eq!(
        page.replay_edit_command(EditCommand::Undo, replay)
            .expect("replay edit"),
        InputSeq(4)
    );
    let seqs: Vec<(u64, Option<ReplayId>)> = (0..4)
        .map(|_| match recv(&mut fx.host) {
            ClientToHost::Input(envelope) => (envelope.seq.0, envelope.replay_id),
            ClientToHost::EditCommand { seq, replay_id, .. } => (seq.0, replay_id),
            other => panic!("unexpected {other:?}"),
        })
        .collect();
    assert_eq!(
        seqs,
        vec![(1, None), (2, None), (3, Some(replay)), (4, Some(replay))]
    );
}

/// Answers `count` sequenced inputs in arrival order: odd ones acknowledged, even ones refused.
fn resolve_inputs(host: &mut Connection, count: usize) -> Vec<InputSeq> {
    let mut seen = Vec::new();
    for _ in 0..count {
        let seq = match recv(host) {
            ClientToHost::Input(envelope) => envelope.seq,
            ClientToHost::EditCommand { seq, .. } => seq,
            other => panic!("unexpected {other:?}"),
        };
        seen.push(seq);
        let reply = if seq.0 % 2 == 1 {
            HostToClient::InputAck { page: PAGE, seq }
        } else {
            HostToClient::InputRejected {
                page: PAGE,
                epoch: ControllerEpoch(1),
                seq,
                reason: RejectReason::BackendFailed,
                detail: "frameless".into(),
            }
        };
        host.send_message(&reply, None).expect("resolve");
    }
    seen
}

#[test]
fn freeze_waits_for_every_sent_input_then_seals_at_the_last_ack() {
    let mut fx = fixture();
    let page = create(&mut fx);
    let client = page.client();
    for _ in 0..3 {
        page.input(InputEvent::Focus { focused: true })
            .expect("input");
    }
    page.execute_edit_command(EditCommand::Paste).expect("edit");
    std::thread::scope(|scope| {
        let freezing = scope.spawn(|| client.freeze_and_seal_input(Duration::from_secs(10)));
        // The host acknowledges 1 and 3 and refuses 2 and 4 while the freeze waits.
        std::thread::sleep(Duration::from_millis(50));
        assert!(!freezing.is_finished(), "the freeze waits for the inputs");
        let seen = resolve_inputs(&mut fx.host, 4);
        assert_eq!(seen, (1..=4).map(InputSeq).collect::<Vec<_>>());
        let ClientToHost::SealInput {
            request,
            page: sealed,
            epoch,
            through,
        } = recv(&mut fx.host)
        else {
            panic!("expected SealInput");
        };
        assert_eq!((sealed, epoch), (PAGE, ControllerEpoch(1)));
        assert_eq!(
            through,
            InputSeq(3),
            "the last acknowledged input, not the last sent"
        );
        fx.host
            .send_message(
                &HostToClient::InputSealed {
                    request,
                    page: PAGE,
                    epoch,
                    through,
                },
                None,
            )
            .expect("sealed");
        assert_eq!(
            freezing.join().expect("freeze").expect("sealed"),
            InputSeq(3)
        );
    });
    // Frozen: nothing more leaves for the page.
    assert!(matches!(
        page.input(InputEvent::Focus { focused: false }),
        Err(ProxyError::InputFrozen)
    ));
    assert!(matches!(
        page.execute_edit_command(EditCommand::Copy),
        Err(ProxyError::InputFrozen)
    ));
    assert!(matches!(
        page.cdp("Runtime.evaluate", serde_json::json!({})),
        Err(ProxyError::InputFrozen)
    ));
    assert!(page.is_frozen());

    // Reclaiming takes a new epoch and reopens the gate; the sequence goes on.
    std::thread::scope(|scope| {
        let reclaiming = scope.spawn(|| client.reclaim_controller_and_unfreeze());
        let ClientToHost::Attach {
            request,
            page: attached,
            role: Role::Controller,
        } = recv(&mut fx.host)
        else {
            panic!("expected a controller Attach");
        };
        assert_eq!(attached, PAGE);
        fx.host
            .send_message(
                &HostToClient::Attached {
                    request,
                    role: Role::Controller,
                    epoch: Some(ControllerEpoch(2)),
                    snapshot: snapshot(2, "one", 1),
                    document_blob: None,
                },
                None,
            )
            .expect("attached");
        assert_eq!(
            reclaiming.join().expect("reclaim").expect("reclaimed"),
            ControllerEpoch(2)
        );
    });
    assert!(!page.is_frozen());
    assert_eq!(page.epoch(), Some(ControllerEpoch(2)));
    assert_eq!(
        page.input(InputEvent::Focus { focused: true })
            .expect("input"),
        InputSeq(5)
    );
    let ClientToHost::Input(envelope) = recv(&mut fx.host) else {
        panic!("expected Input");
    };
    assert_eq!(
        (envelope.epoch, envelope.seq),
        (ControllerEpoch(2), InputSeq(5))
    );
    assert_eq!(page.input_progress(), (InputSeq(0), InputSeq(4)));
}

#[test]
fn a_freeze_with_nothing_sent_seals_at_zero_and_times_out_while_inputs_stay_unresolved() {
    let mut fx = fixture();
    let page = create(&mut fx);
    let client = page.client();
    std::thread::scope(|scope| {
        let freezing = scope.spawn(|| client.freeze_and_seal_input(Duration::from_secs(10)));
        let ClientToHost::SealInput {
            request, through, ..
        } = recv(&mut fx.host)
        else {
            panic!("expected SealInput");
        };
        assert_eq!(through, InputSeq(0));
        fx.host
            .send_message(
                &HostToClient::Rejected {
                    request: Some(request),
                    page: Some(PAGE),
                    reason: RejectReason::BackendFailed,
                },
                None,
            )
            .expect("rejected");
        assert!(matches!(
            freezing.join().expect("freeze"),
            Err(ProxyError::Rejected(RejectReason::BackendFailed))
        ));
    });
    // The gate stays frozen after a failed seal.
    assert!(page.is_frozen());
    page.unfreeze();
    page.input(InputEvent::Focus { focused: true })
        .expect("input");
    let _ = recv(&mut fx.host);
    // Never resolved: the freeze times out without sealing.
    assert!(matches!(
        page.freeze_and_seal_input(Duration::from_millis(100)),
        Err(ProxyError::Timeout)
    ));
}

#[test]
fn the_gate_serializes_sequencing_sending_and_sealing() {
    let mut fx = fixture();
    let page = create(&mut fx);
    let senders: Vec<PageClient> = (0..4).map(|_| page.client()).collect();
    std::thread::scope(|scope| {
        for client in &senders {
            scope.spawn(move || {
                for _ in 0..25 {
                    match client.input(InputEvent::Focus { focused: true }) {
                        Ok(_) | Err(ProxyError::InputFrozen) => {}
                        Err(err) => panic!("send: {err}"),
                    }
                }
            });
        }
        let sealer = page.client();
        let sealing = scope.spawn(move || sealer.freeze_and_seal_input(Duration::from_secs(10)));
        // The host sees the sequence in order, every input before the seal, and none after it.
        let mut last = 0;
        loop {
            match recv(&mut fx.host) {
                ClientToHost::Input(envelope) => {
                    assert_eq!(envelope.seq.0, last + 1, "sent in sequence order");
                    last = envelope.seq.0;
                    fx.host
                        .send_message(
                            &HostToClient::InputAck {
                                page: PAGE,
                                seq: envelope.seq,
                            },
                            None,
                        )
                        .expect("ack");
                }
                ClientToHost::SealInput {
                    request,
                    epoch,
                    through,
                    ..
                } => {
                    assert_eq!(
                        through.0, last,
                        "the seal covers every input sent before it"
                    );
                    fx.host
                        .send_message(
                            &HostToClient::InputSealed {
                                request,
                                page: PAGE,
                                epoch,
                                through,
                            },
                            None,
                        )
                        .expect("sealed");
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        assert_eq!(sealing.join().expect("seal").expect("sealed").0, last);
    });
}

#[test]
fn read_only_and_replay_finalization_wait_for_their_answers() {
    let mut fx = fixture();
    let page = create(&mut fx);
    std::thread::scope(|scope| {
        let proxy = &fx.proxy;
        let pending = scope.spawn(move || proxy.set_read_only(true));
        let ClientToHost::SetConnectionReadOnly {
            request,
            read_only: true,
        } = recv(&mut fx.host)
        else {
            panic!("expected SetConnectionReadOnly");
        };
        fx.host
            .send_message(
                &HostToClient::ConnectionReadOnlySet {
                    request,
                    read_only: true,
                },
                None,
            )
            .expect("set");
        pending.join().expect("thread").expect("read-only");
    });
    std::thread::scope(|scope| {
        let client = page.client();
        let pending = scope.spawn(move || client.finalize_handover_replay(42));
        let ClientToHost::FinalizeHandoverReplay {
            request,
            page: finalized,
            handover_nonce: 42,
            ..
        } = recv(&mut fx.host)
        else {
            panic!("expected FinalizeHandoverReplay");
        };
        fx.host
            .send_message(
                &HostToClient::HandoverReplayFinalized {
                    request,
                    page: finalized,
                    handover_nonce: 42,
                },
                None,
            )
            .expect("finalized");
        pending.join().expect("thread").expect("finalized");
    });
}

#[test]
fn disconnect_closes_without_the_sender_lock_while_a_clone_is_blocked_writing() {
    let fx = fixture();
    // The host never reads: a clone flooding it blocks inside a send, holding the sender lock.
    let flooder = fx.proxy.clone();
    let flood = std::thread::spawn(move || {
        let url = "x".repeat(512 * 1024);
        loop {
            if let Err(err) = flooder.send(&ClientToHost::Navigate {
                page: PAGE,
                epoch: ControllerEpoch(1),
                url: url.clone(),
            }) {
                return err;
            }
        }
    });
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        !flood.is_finished(),
        "the flooding clone is blocked writing"
    );
    let started = std::time::Instant::now();
    fx.proxy.disconnect();
    assert!(
        started.elapsed() < Duration::from_millis(200),
        "disconnect never waits for the sender ({:?})",
        started.elapsed()
    );
    let err = flood.join().expect("flood");
    assert!(
        matches!(
            err,
            ProxyError::Ipc(IpcError::Disconnected) | ProxyError::Disconnected
        ),
        "{err:?}"
    );
    // The receive thread ends too: the proxy reports the close.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while fx.proxy.closed().is_none() {
        assert!(
            std::time::Instant::now() < deadline,
            "the close is reported"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(fx.proxy.peer().pid > 0, "the peer stays known");
    fx.proxy.disconnect();
}
