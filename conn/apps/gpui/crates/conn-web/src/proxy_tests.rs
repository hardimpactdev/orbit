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
