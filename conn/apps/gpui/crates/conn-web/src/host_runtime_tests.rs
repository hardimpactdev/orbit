//! [`HostRuntime`] and [`HostView`] against a scripted host on a real socket in this process.

#![expect(clippy::panic, reason = "test helpers panic as assertions")]

use super::testing::{Fixture, INCARNATION, create, fixture, hello, push, recv, snapshot};
use super::*;
use crate::ipc::{Connection, IpcServer, PeerRequirement};
use crate::proxy::HostProxy;
use conn_web_proto::{ClientToHost, ControllerEpoch, DialogId, DocumentCommitted, PickerId, Role};
use std::sync::mpsc;

/// Routes pushed messages the way the session pump does, until `done`.
fn pump_until(fx: &Fixture, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out");
        match fx.live.proxy.next_event(Duration::from_millis(20)) {
            Ok(event) => fx.live.router.route(event),
            Err(ProxyError::Timeout) => {}
            Err(err) => panic!("pump: {err}"),
        }
    }
}

fn picker(page: PageId, id: u64, mode: PickerMode) -> HostToClient {
    HostToClient::Picker(PickerRequest {
        id: PickerId(id),
        page,
        mode,
        accept_types: vec![".png".into()],
        default_name: (mode == PickerMode::Save).then(|| "report.pdf".into()),
    })
}

#[test]
fn socket_paths_fit_sun_path() {
    let long = PathBuf::from(format!("/var/folders/{}", "x".repeat(120)));
    let profile = std::env::temp_dir().join("conn-profile-that-does-not-exist/profile-dev");
    for channel in [AppChannel::Release, AppChannel::Dev] {
        let dir =
            conn_mac_socket_dir(channel, &std::env::temp_dir(), &profile, u32::MAX).expect("dir");
        assert!(socket_path_fits(&dir), "{}", dir.display());
        assert!(
            dir.join(crate::ipc::SOCKET_FILE).as_os_str().len() <= MAX_SOCKET_PATH_BYTES,
            "{}",
            dir.display()
        );
        let fallback = conn_mac_socket_dir(channel, &long, &profile, u32::MAX).expect("fallback");
        assert!(fallback.starts_with("/tmp"), "{}", fallback.display());
        assert!(socket_path_fits(&fallback));
    }
    let release =
        conn_mac_socket_dir(AppChannel::Release, Path::new("/t"), &profile, 42).expect("r");
    let dev = conn_mac_socket_dir(AppChannel::Dev, Path::new("/t"), &profile, 42).expect("d");
    assert_ne!(
        release, dev,
        "the development channel has its own namespace"
    );
    assert_eq!(
        release,
        AppChannel::Release.socket_dir_in(Path::new("/t")),
        "release: the channel's stable directory"
    );
    assert_eq!(
        conn_mac_socket_dir(AppChannel::Release, &long, &profile, 42).expect("r"),
        PathBuf::from("/tmp/cch-42")
    );
    // The longest `$TMPDIR` whose socket still fits keeps the named directory; one byte more
    // falls back to `/tmp`.
    let name = "dev.hardimpact.conn.cef-host";
    let room = MAX_SOCKET_PATH_BYTES - format!("//{name}/{}", crate::ipc::SOCKET_FILE).len();
    let release_in = |len: usize| {
        let tmp = PathBuf::from(format!("/{}", "x".repeat(len)));
        conn_mac_socket_dir(AppChannel::Release, &tmp, &profile, 42).expect("release")
    };
    assert!(release_in(room).ends_with(name));
    assert_eq!(release_in(room + 1), PathBuf::from("/tmp/cch-42"));
    assert!(dev.to_string_lossy().contains("dev"));
}

#[test]
fn dev_socket_dirs_are_stable_per_profile_with_a_16_hex_tag_computed_before_creation() {
    let root = tempfile::tempdir().expect("tempdir");
    // Through a symlink and with `.`/`..`: the tag follows the real path, created or not.
    let real = root.path().join("real");
    std::fs::create_dir(&real).expect("mkdir");
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&real, &link).expect("symlink");
    let unborn = real.join("cef/profile-dev");
    let spelled = link.join("cef/./x/../profile-dev");
    let tmp = Path::new("/t");
    let before = conn_mac_socket_dir(AppChannel::Dev, tmp, &unborn, 7).expect("before");
    assert!(!unborn.exists(), "computing it created nothing");
    let name = before
        .file_name()
        .expect("name")
        .to_string_lossy()
        .into_owned();
    let tag = name
        .strip_prefix("dev.hardimpact.conn.cef-host.dev-")
        .expect("the dev prefix");
    assert_eq!(tag.len(), 16, "{name}");
    assert!(
        tag.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    assert_eq!(
        conn_mac_socket_dir(AppChannel::Dev, tmp, &spelled, 7).expect("spelled"),
        before,
        "every spelling of one profile shares the host"
    );
    std::fs::create_dir_all(&unborn).expect("create the profile");
    assert_eq!(
        conn_mac_socket_dir(AppChannel::Dev, tmp, &unborn, 7).expect("after"),
        before,
        "creating the profile does not move the socket"
    );
    let other = conn_mac_socket_dir(AppChannel::Dev, tmp, &real.join("other"), 7).expect("o");
    assert_ne!(other, before, "another profile, another host");
    let long = PathBuf::from(format!("/var/folders/{}", "x".repeat(120)));
    let fallback = conn_mac_socket_dir(AppChannel::Dev, &long, &unborn, 7).expect("fallback");
    assert_eq!(fallback, PathBuf::from(format!("/tmp/cch-dev-7-{tag}")));
    assert!(matches!(
        conn_mac_socket_dir(AppChannel::Dev, tmp, Path::new("relative"), 7),
        Err(WebError::InvalidArgument(_))
    ));
}

#[test]
fn profiles_map_to_host_selectors() {
    assert_eq!(
        profile_selector(&BrowserProfile::Shared),
        ProfileSelector::Shared
    );
    assert_eq!(
        profile_selector(&BrowserProfile::Ephemeral(3)),
        ProfileSelector::Ephemeral
    );
    assert_eq!(
        profile_selector(&BrowserProfile::panel("orbit")),
        ProfileSelector::Persistent {
            name: "orbit".into()
        }
    );
    let hashed = persistent_profile_name("a panel/with spaces");
    assert!(hashed.starts_with("p-") && hashed.len() <= 64, "{hashed}");
    assert_eq!(hashed, persistent_profile_name("a panel/with spaces"));
    assert_ne!(hashed, persistent_profile_name("another"));
    assert!(persistent_profile_name("..").starts_with("p-"));
    assert!(persistent_profile_name(&"x".repeat(65)).starts_with("p-"));
}

#[test]
fn key_contract_only_char_carries_text_including_enter() {
    let down = key_input(&KeyEvent {
        kind: KeyEventKind::RawKeyDown,
        windows_key_code: 65,
        character: u16::from(b'a'),
        ..KeyEvent::default()
    });
    assert_eq!(
        down,
        InputEvent::Key {
            phase: KeyPhase::Down,
            key_code: 65,
            text: None,
            modifiers: conn_web_proto::Modifiers::default(),
        }
    );
    let printable = key_input(&KeyEvent {
        kind: KeyEventKind::Char,
        character: u16::from(b'a'),
        ..KeyEvent::default()
    });
    assert!(
        matches!(printable, InputEvent::Key { phase: KeyPhase::Char, text: Some(text), .. } if text == "a")
    );
    let enter = key_input(&KeyEvent {
        kind: KeyEventKind::Char,
        windows_key_code: 13,
        character: 13,
        ..KeyEvent::default()
    });
    assert!(
        matches!(enter, InputEvent::Key { phase: KeyPhase::Char, text: Some(text), .. } if text == "\r")
    );
    let up = key_input(&KeyEvent {
        kind: KeyEventKind::KeyUp,
        character: u16::from(b'a'),
        ..KeyEvent::default()
    });
    assert!(matches!(
        up,
        InputEvent::Key {
            phase: KeyPhase::Up,
            text: None,
            ..
        }
    ));
}

#[test]
fn key_contract_host_sequences_whole_text_and_separate_ime_commits() {
    let mut fx = fixture(1);
    let view = create(&mut fx, PageId(7));
    assert!(!view.send_cdp_fire_and_forget("Input.dispatchKeyEvent", Value::Null));
    let down = KeyEvent {
        kind: KeyEventKind::RawKeyDown,
        windows_key_code: 65,
        character: u16::from(b'a'),
        ..KeyEvent::default()
    };
    for event in key_down_inputs(&down, Some("😀")) {
        view.input(event);
    }
    view.insert_text("日🌙");
    view.send_key_event(KeyEvent {
        kind: KeyEventKind::KeyUp,
        ..down
    });
    let mut events = Vec::new();
    for seq in 1..=4 {
        let ClientToHost::Input(envelope) = recv(&mut fx.host) else {
            panic!("expected sequenced input");
        };
        assert_eq!(envelope.seq.0, seq);
        events.push(envelope.event);
    }
    assert!(
        matches!(events.as_slice(), [
        InputEvent::Key { phase: KeyPhase::Down, text: None, .. },
        InputEvent::Key { phase: KeyPhase::Char, text: Some(text), .. },
        InputEvent::ImeCommit { text: ime },
        InputEvent::Key { phase: KeyPhase::Up, text: None, .. },
    ] if text == "😀" && ime == "日🌙"),
        "{events:?}"
    );
}

#[test]
fn events_wait_for_the_view_and_its_callbacks() {
    let mut fx = fixture(1);
    let page = PageId(4);
    // Pushed before the view exists: kept for it.
    push(
        &mut fx.host,
        &HostToClient::Load(LoadEvent::Start {
            page,
            url: "https://site.test/early".into(),
        }),
    );
    // Make sure the proxy queued it before the page registers.
    let early = fx
        .live
        .proxy
        .next_event(Duration::from_secs(5))
        .expect("early");
    fx.live.router.route(early);
    let view = create(&mut fx, page);
    let (tx, rx) = mpsc::channel();
    let start_tx = tx.clone();
    view.on_load_start(move |url| {
        let _ = start_tx.send(format!("start {url}"));
    });
    view.on_load_end(move |url, status| {
        let _ = tx.send(format!("end {url} {status}"));
    });
    push(
        &mut fx.host,
        &HostToClient::Load(LoadEvent::End {
            page,
            url: "https://site.test/early".into(),
            status: 200,
        }),
    );
    pump_until(&fx, || {
        view.sink
            .paused
            .lock()
            .map_or(0, |p| p.as_ref().map_or(0, VecDeque::len))
            == 2
    });
    assert!(rx.try_recv().is_err(), "nothing before resume");
    view.resume_events();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(1)).expect("start"),
        "start https://site.test/early"
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(1)).expect("end"),
        "end https://site.test/early 200"
    );
    assert_eq!(view.load_count(), 1);
}

#[test]
fn a_save_picker_never_reaches_the_agents_interception() {
    let mut fx = fixture(1);
    let page = PageId(5);
    let view = create(&mut fx, page);
    let (tx, rx) = mpsc::channel();
    view.on_picker(move |picker| {
        let _ = tx.send(picker);
    });
    view.resume_events();
    let control = view.control().expect("control");
    control.set_intercept_file_dialogs(true);

    push(&mut fx.host, &picker(page, 1, PickerMode::Save));
    let save = {
        let mut got = None;
        pump_until(&fx, || {
            if let Ok(picker) = rx.try_recv() {
                got = Some(picker);
            }
            got.is_some()
        });
        got.expect("save picker")
    };
    assert_eq!(save.mode, PickerMode::Save, "downloads go to the owner");
    assert_eq!(control.pending_file_chooser(), None);

    for (id, mode) in [
        (2, PickerMode::Open),
        (3, PickerMode::OpenMultiple),
        (4, PickerMode::OpenFolder),
    ] {
        push(&mut fx.host, &picker(page, id, mode));
        pump_until(&fx, || control.pending_file_chooser().is_some());
        assert_eq!(
            control.pending_file_chooser().map(|p| p.multiple),
            Some(mode == PickerMode::OpenMultiple)
        );
        assert!(rx.try_recv().is_err(), "uploads are held for the agent");
        assert!(control.resolve_file_chooser(&["/tmp/a.png".into()]));
        let ClientToHost::PickerReply(reply) = recv(&mut fx.host) else {
            panic!("expected a picker reply");
        };
        assert_eq!(reply.id, PickerId(id));
        assert_eq!(reply.paths, vec!["/tmp/a.png".to_owned()]);
    }
}

#[test]
fn unanswered_dialogs_and_pickers_are_cancelled() {
    let mut fx = fixture(1);
    let page = PageId(6);
    let view = create(&mut fx, page);
    view.resume_events();
    push(
        &mut fx.host,
        &HostToClient::Dialog(DialogRequest {
            id: DialogId(9),
            page,
            document: DocumentId(1),
            origin: "https://site.test".into(),
            kind: DialogKind::Confirm {
                message: "sure?".into(),
            },
        }),
    );
    push(&mut fx.host, &picker(page, 10, PickerMode::Save));
    let mut replies = Vec::new();
    std::thread::scope(|scope| {
        let host = &mut fx.host;
        let reader = scope.spawn(move || {
            let mut got = Vec::new();
            while got.len() < 2 {
                got.push(recv(host));
            }
            got
        });
        let live = &fx.live;
        let deadline = Instant::now() + Duration::from_secs(5);
        while !reader.is_finished() && Instant::now() < deadline {
            if let Ok(event) = live.proxy.next_event(Duration::from_millis(20)) {
                live.router.route(event);
            }
        }
        replies = reader.join().expect("reader");
    });
    assert!(replies.iter().any(|m| matches!(
        m,
        ClientToHost::DialogReply(r) if r.id == DialogId(9) && !r.accept
    )));
    assert!(replies.iter().any(|m| matches!(
        m,
        ClientToHost::PickerReply(r) if r.id == PickerId(10) && r.paths.is_empty()
    )));
}

#[test]
fn intercepted_dialogs_go_to_the_agent_and_back_to_the_user() {
    let mut fx = fixture(1);
    let page = PageId(8);
    let view = create(&mut fx, page);
    let (tx, rx) = mpsc::channel();
    view.on_dialog(move |dialog| {
        let _ = tx.send(dialog.id);
    });
    view.resume_events();
    let control = view.control().expect("control");
    control.set_intercept_dialogs(true);
    push(
        &mut fx.host,
        &HostToClient::Dialog(DialogRequest {
            id: DialogId(1),
            page,
            document: DocumentId(1),
            origin: "https://site.test".into(),
            kind: DialogKind::Prompt {
                message: "name".into(),
                default_text: "x".into(),
            },
        }),
    );
    pump_until(&fx, || control.pending_js_dialog().is_some());
    let info = control.pending_js_dialog().expect("held");
    assert_eq!(info.dialog_type, "prompt");
    assert_eq!(info.default_value, "x");
    // Interception ends: the held dialog goes to the user.
    control.set_intercept_dialogs(false);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(1))
            .expect("to the user"),
        DialogId(1)
    );
    assert_eq!(control.pending_js_dialog(), None);
}

#[test]
fn the_lock_and_document_come_from_the_snapshot() {
    let mut fx = fixture(3);
    let page = PageId(2);
    let view = create(&mut fx, page);
    view.resume_events();
    let control = view.control().expect("control");
    assert_eq!(control.credential_locked(), Some(false));
    assert_eq!(control.host_generation(), 3);
    assert_eq!(
        view.document(),
        Some((DocumentId(1), "https://site.test".to_owned()))
    );
    push(
        &mut fx.host,
        &HostToClient::Snapshot(snapshot(page, 2, "https://site.test/x", "t", true)),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while control.credential_locked() != Some(true) {
        assert!(Instant::now() < deadline, "lock never arrived");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(view.credential_locked());
    // A closed page has no lock state: callers fail closed.
    push(
        &mut fx.host,
        &HostToClient::PageClosed {
            page,
            reason: CloseReason::Crashed,
        },
    );
    pump_until(&fx, || view.closed().is_some());
    assert_eq!(control.credential_locked(), None);
    assert!(view.cdp().is_none());
}

#[test]
fn a_new_document_commit_is_reported_with_its_id() {
    let mut fx = fixture(1);
    let page = PageId(3);
    let view = create(&mut fx, page);
    let (tx, rx) = mpsc::channel();
    view.on_document_commit(move |document, url| {
        let _ = tx.send((document, url.to_owned()));
    });
    view.resume_events();
    for (doc, url) in [(2, "https://a.test/"), (3, "http://b.test/")] {
        push(
            &mut fx.host,
            &HostToClient::DocumentCommitted(DocumentCommitted {
                page,
                document: DocumentId(doc),
                url: url.into(),
                origin: url.trim_end_matches('/').into(),
            }),
        );
    }
    pump_until(&fx, || lock(&view.sink.document).id == Some(DocumentId(3)));
    let next = || rx.recv().expect("a commit");
    assert_eq!(next(), (DocumentId(2), "https://a.test/".to_owned()));
    assert_eq!(next(), (DocumentId(3), "http://b.test/".to_owned()));
    // The snapshot that shows the commit comes after it.
    assert_eq!(
        view.document(),
        Some((DocumentId(3), "http://b.test".to_owned()))
    );
}

#[test]
fn an_address_shown_before_the_callback_is_registered_is_not_missed() {
    let mut fx = fixture(1);
    let page = PageId(4);
    let view = create(&mut fx, page);
    view.resume_events();
    // A same-document route the page took before anyone listened (a reattach, say).
    push(
        &mut fx.host,
        &HostToClient::Snapshot(snapshot(page, 2, "https://site.test/#/tasks", "t", false)),
    );
    pump_until(&fx, || {
        view.snapshot()
            .is_some_and(|snapshot| snapshot.revision == 2)
    });
    fx.live.router.tick();
    assert_eq!(view.url(), "https://site.test/#/tasks");

    let (tx, rx) = mpsc::channel();
    view.on_address_change(move |url| {
        let _ = tx.send(url.to_owned());
    });
    fx.live.router.tick();
    assert_eq!(
        rx.try_recv().as_deref(),
        Ok("https://site.test/#/tasks"),
        "the live route reaches the late callback"
    );
    fx.live.router.tick();
    assert!(rx.try_recv().is_err(), "once");

    // Later changes keep arriving.
    push(
        &mut fx.host,
        &HostToClient::Snapshot(snapshot(
            page,
            3,
            "https://site.test/#/instances",
            "t",
            false,
        )),
    );
    pump_until(&fx, || {
        view.snapshot()
            .is_some_and(|snapshot| snapshot.revision == 3)
    });
    fx.live.router.tick();
    assert_eq!(
        rx.try_recv().as_deref(),
        Ok("https://site.test/#/instances")
    );
}

#[test]
fn dropping_a_view_closes_its_page_and_detach_keeps_it() {
    let mut fx = fixture(1);
    let view = create(&mut fx, PageId(11));
    drop(view);
    assert!(matches!(
        recv(&mut fx.host),
        ClientToHost::ClosePage {
            page: PageId(11),
            ..
        }
    ));
    let view = create(&mut fx, PageId(12));
    view.detach();
    assert!(matches!(
        recv(&mut fx.host),
        ClientToHost::Detach { page: PageId(12) }
    ));
}

#[test]
fn a_stopped_session_fails_its_pages() {
    let mut fx = fixture(1);
    let view = create(&mut fx, PageId(13));
    let (tx, rx) = mpsc::channel();
    view.on_closed(move |reason| {
        let _ = tx.send(reason);
    });
    view.resume_events();
    fx.live.stop(CloseReason::Crashed, QuitMode::Detach);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(1)),
        Ok(CloseReason::Crashed)
    );
    assert_eq!(view.closed(), Some(CloseReason::Crashed));
}

#[test]
fn a_shutdown_during_a_start_cancels_it() {
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    let (entered_tx, entered) = mpsc::channel();
    let start = std::thread::spawn(move || {
        runtime.start(Box::new(move |_progress, start| {
            let _ = entered_tx.send(());
            while !start.cancel.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(LaunchError::cancelled_for_test())
        }))
    });
    entered.recv().expect("start entered");
    assert!(runtime.is_starting());
    assert!(!runtime.is_idle());
    assert_eq!(runtime.incarnation(), None);
    runtime.shutdown();
    assert!(!runtime.is_starting(), "shutdown waited for the start");
    assert!(start.join().expect("start").is_err());
    assert!(runtime.is_quitting());
    assert!(matches!(
        runtime.start(Box::new(|_, _| Err(LaunchError::cancelled_for_test()))),
        Err(WebError::NotRunning)
    ));
}

#[test]
fn a_host_that_fails_before_ready_leaves_its_reason_in_the_state() {
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    let want = "exited before READY (exit status: 2): Info.plist was modified";
    let err = runtime
        .start(Box::new(|_, _| {
            Err(crate::host_client::tests::failed_launch(
                "echo 'conn-cef-host: Info.plist was modified' >&2; exit 2",
            ))
        }))
        .expect_err("failed");
    assert!(err.to_string().ends_with(want), "{err}");
    match runtime.state() {
        WebRuntimeState::Failed(why) => assert!(why.ends_with(want), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn conn_mac_launch_disables_idle_exit_and_keeps_a_stable_socket() {
    if std::env::var_os(crate::host_client::HOST_BIN_ENV).is_some() {
        // The override names another host; the sibling below would not be the one found.
        return;
    }
    let root = tempfile::tempdir().expect("tempdir");
    let conn_mac = root.path().join("conn");
    let host = root.path().join(crate::OFFICIAL_HOST_BIN_NAME);
    for exe in [&conn_mac, &host] {
        std::fs::write(exe, b"#!/bin/sh\n").expect("write");
        std::fs::set_permissions(exe, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
    }
    let (_command, options) = conn_mac_launch(&conn_mac).expect("launch");
    assert_eq!(options.idle_exit_ms, Some(0));
    assert_eq!(options.disconnect_grace_ms, None, "the host's grace");
    assert_eq!(options.timer_args(), ["--idle-exit-ms", "0"]);
    let (_again, again) = conn_mac_launch(&conn_mac).expect("again");
    assert_eq!(
        options.socket_dir, again.socket_dir,
        "every launch of one profile finds the same socket"
    );
    assert!(
        !options
            .socket_dir
            .to_string_lossy()
            .contains(&std::process::id().to_string())
            || options.socket_dir.to_string_lossy().contains("cef-host"),
        "no per-process socket: {}",
        options.socket_dir.display()
    );
}

/// A scripted host in this process: it accepts one client, answers its `HELLO`, then runs
/// `script` on the connection. The client side is an attached [`HostSession`].
fn scripted_session(
    root: &Path,
    script: impl FnOnce(&mut Connection) + Send + 'static,
) -> (std::thread::JoinHandle<()>, HostSession) {
    let dir = root.join("ns");
    let server = IpcServer::bind(&dir, PeerRequirement::SameUser).expect("bind");
    let host = std::thread::spawn(move || {
        let mut conn = server.accept().expect("accept");
        conn.handshake(&hello()).expect("host handshake");
        script(&mut conn);
        drop(server);
    });
    let proxy = HostProxy::connect(&dir, &PeerRequirement::SameUser, &hello()).expect("connect");
    let mut options = HostOptions::new(dir, root.join("profile"));
    options.shutdown_grace = Duration::from_millis(300);
    let session = HostSession::attached(proxy, &options);
    assert!(session.is_attached());
    (host, session)
}

/// Every message the client sends until it ends the connection.
fn record_until_eof(conn: &mut Connection) -> Vec<ClientToHost> {
    let mut seen = Vec::new();
    while let Ok((message, _)) = conn.recv_message::<ClientToHost>() {
        let shutdown = matches!(message, ClientToHost::ShutdownHost { .. });
        seen.push(message);
        if shutdown {
            break;
        }
    }
    seen
}

/// Starts `runtime` with a launch that waits until it is cancelled, then still hands back
/// `session` (a start that finished just as the runtime quit), and quits with `mode`.
fn race_quit(runtime: &'static HostRuntime, session: HostSession, mode: QuitMode) {
    let (entered_tx, entered) = mpsc::channel();
    let start = std::thread::spawn(move || {
        runtime.start(Box::new(move |_progress, start| {
            let _ = entered_tx.send(());
            while !start.cancel.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(session)
        }))
    });
    entered.recv().expect("start entered");
    match mode {
        QuitMode::Shutdown => runtime.shutdown(),
        QuitMode::Detach => runtime.detach(),
    }
    assert!(matches!(
        start.join().expect("start"),
        Err(WebError::NotRunning)
    ));
    assert_eq!(runtime.quit_mode(), Some(mode));
}

#[test]
fn a_shutdown_racing_a_finished_start_shuts_the_host_down() {
    let root = tempfile::tempdir().expect("tempdir");
    let (seen_tx, seen) = mpsc::channel();
    let (host, session) = scripted_session(root.path(), move |conn| {
        let _ = seen_tx.send(record_until_eof(conn));
    });
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    race_quit(runtime, session, QuitMode::Shutdown);
    let seen = seen.recv_timeout(Duration::from_secs(10)).expect("seen");
    assert!(
        matches!(seen.last(), Some(ClientToHost::ShutdownHost { .. })),
        "an explicit quit asks the host to exit: {seen:?}"
    );
    host.join().expect("host");
}

#[test]
fn a_detach_racing_a_finished_start_keeps_the_host() {
    let root = tempfile::tempdir().expect("tempdir");
    let (seen_tx, seen) = mpsc::channel();
    let (host, session) = scripted_session(root.path(), move |conn| {
        let _ = seen_tx.send(record_until_eof(conn));
    });
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    race_quit(runtime, session, QuitMode::Detach);
    let seen = seen.recv_timeout(Duration::from_secs(10)).expect("seen");
    assert!(
        seen.is_empty(),
        "a detach sends nothing, the connection just ends: {seen:?}"
    );
    host.join().expect("host");
    // A later shutdown is a no-op: the process already let go of its host.
    runtime.shutdown();
    assert_eq!(runtime.quit_mode(), Some(QuitMode::Detach));
}

#[test]
fn detaching_a_running_session_sends_nothing_and_keeps_the_socket_dir() {
    let root = tempfile::tempdir().expect("tempdir");
    let (seen_tx, seen) = mpsc::channel();
    let (host, session) = scripted_session(root.path(), move |conn| {
        let _ = seen_tx.send(record_until_eof(conn));
    });
    let dir = session.socket_dir().to_path_buf();
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    runtime
        .start(Box::new(move |_, _| Ok(session)))
        .expect("start");
    assert!(runtime.is_running());
    runtime.detach();
    assert!(!runtime.is_running());
    let seen = seen.recv_timeout(Duration::from_secs(10)).expect("seen");
    assert!(seen.is_empty(), "{seen:?}");
    host.join().expect("host");
    assert!(dir.is_dir(), "the socket directory stays");
}

#[test]
fn a_clean_idle_exit_with_no_view_returns_to_idle_and_restarts_at_once() {
    let root = tempfile::tempdir().expect("tempdir");
    let (host, session) = scripted_session(root.path(), |conn| {
        // The host's idle exit: `SHUTDOWN` (`host_exiting`), then it is gone.
        conn.send_shutdown(conn_web_proto::ShutdownReason::HostExiting)
            .expect("goodbye");
        conn.shutdown();
    });
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    let first = runtime
        .start(Box::new(move |_, _| Ok(session)))
        .expect("start");
    host.join().expect("host");
    let deadline = Instant::now() + Duration::from_secs(10);
    while runtime.is_running() {
        assert!(Instant::now() < deadline, "the idle exit was never seen");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        runtime.state(),
        WebRuntimeState::NotInstalled,
        "idle, not failed"
    );
    // The next use starts again at once.
    let again = tempfile::tempdir().expect("tempdir");
    let (host, session) = scripted_session(again.path(), |conn| {
        let _ = record_until_eof(conn);
    });
    let second = runtime
        .start(Box::new(move |_, _| Ok(session)))
        .expect("restart");
    assert_eq!(second, first + 1);
    runtime.shutdown();
    host.join().expect("host");
}

/// A hook that reports each [`SessionEnded`] together with the runtime's state, read from
/// inside the hook: were the hook called under the runtime's lock, that read would deadlock.
fn reporting_hook(
    runtime: &'static HostRuntime,
) -> mpsc::Receiver<(SessionEnded, WebRuntimeState)> {
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    runtime.set_session_ended_hook(Some(Arc::new(move |ended: &SessionEnded| {
        let state = runtime.state();
        let _ = lock(&tx).send((ended.clone(), state));
    })));
    rx
}

#[test]
fn a_clean_idle_exit_tells_the_session_ended_hook_outside_the_lock() {
    let root = tempfile::tempdir().expect("tempdir");
    let (host, session) = scripted_session(root.path(), |conn| {
        conn.send_shutdown(conn_web_proto::ShutdownReason::HostExiting)
            .expect("goodbye");
        conn.shutdown();
    });
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    let ended = reporting_hook(runtime);
    let (wake, idle) = mpsc::channel();
    runtime.claim_exclusive(move || wake.send(runtime.is_idle()).expect("idle wakeup"));
    let generation = runtime
        .start(Box::new(move |_, _| Ok(session)))
        .expect("start");
    host.join().expect("host");
    let (report, state) = ended
        .recv_timeout(Duration::from_secs(10))
        .expect("the hook ran without deadlocking");
    assert_eq!(
        report,
        SessionEnded {
            generation,
            clean: true,
            why: ProxyError::HostShutdown(conn_web_proto::ShutdownReason::HostExiting).to_string(),
            view_count: 0,
            phase: "idle",
        }
    );
    assert_eq!(state, WebRuntimeState::NotInstalled, "already idle");
    assert!(idle.try_recv().expect("exclusive owner was notified"));
    assert!(idle.try_recv().is_err(), "only one wakeup per exit");
    assert!(ended.try_recv().is_err(), "once per session");
}

#[test]
fn a_lost_host_with_a_view_tells_the_hook_it_failed() {
    let mut fx = fixture(7);
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    let ended = reporting_hook(runtime);
    runtime.claim_exclusive(|| panic!("a failed session must not request a re-warm"));
    {
        let mut state = lock(&runtime.state);
        state.phase = Phase::Running(Arc::clone(&fx.live));
    }
    let _view = create(&mut fx, PageId(1));
    runtime.host_lost(7, "host connection closed");
    let (report, state) = ended
        .recv_timeout(Duration::from_secs(10))
        .expect("the hook ran");
    assert_eq!(
        report,
        SessionEnded {
            generation: 7,
            clean: false,
            why: "host connection closed".into(),
            view_count: 1,
            phase: "failed",
        }
    );
    assert!(matches!(state, WebRuntimeState::Failed(_)), "{state:?}");
    // Another generation's report changes nothing and tells nobody.
    runtime.host_lost(6, "stale");
    assert!(ended.recv_timeout(Duration::from_millis(100)).is_err());
}

#[test]
fn conn_mac_launch_passes_the_configured_log_file_to_the_host_command() {
    if std::env::var_os(crate::host_client::HOST_BIN_ENV).is_some() {
        return;
    }
    let root = tempfile::tempdir().expect("tempdir");
    let conn_mac = root.path().join("conn");
    let host = root.path().join(crate::OFFICIAL_HOST_BIN_NAME);
    for exe in [&conn_mac, &host] {
        std::fs::write(exe, b"#!/bin/sh\n").expect("write");
        std::fs::set_permissions(exe, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
    }
    let log = root.path().join("logs").join("cef-host.log");
    let runtime = HostRuntime::global();
    let previous = runtime.host_log_file();
    runtime.set_host_log_file(Some(log.clone()));
    let configured = conn_mac_launch(&conn_mac);
    runtime.set_host_log_file(previous);
    let (command, options) = configured.expect("launch");
    assert_eq!(command.log_file(), Some(log.as_path()));
    let args = crate::host_client::launch_args(&command, &options);
    let at = args
        .iter()
        .position(|arg| arg == "--log-file")
        .expect("--log-file");
    assert_eq!(args[at + 1], log.as_os_str());
}

#[test]
fn a_host_that_drops_the_connection_is_a_failure() {
    let root = tempfile::tempdir().expect("tempdir");
    let (host, session) = scripted_session(root.path(), |conn| conn.shutdown());
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    runtime
        .start(Box::new(move |_, _| Ok(session)))
        .expect("start");
    host.join().expect("host");
    let deadline = Instant::now() + Duration::from_secs(10);
    while runtime.is_running() {
        assert!(Instant::now() < deadline, "the loss was never seen");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(matches!(runtime.state(), WebRuntimeState::Failed(_)));
    assert!(!runtime.is_idle());
    assert_eq!(runtime.incarnation(), None);
}

#[test]
fn an_unknown_incarnation_is_neither_absent_nor_observable() {
    let runtime = HostRuntime::new();
    let mut fx = fixture(1);
    Arc::get_mut(&mut fx.live).expect("only owner").incarnation = None;
    lock(&runtime.state).phase = Phase::Running(Arc::clone(&fx.live));
    assert!(runtime.is_running());
    assert!(!runtime.is_idle());
    assert_eq!(runtime.incarnation(), None);
    runtime.detach();
}

#[test]
fn attaching_by_incarnation_never_hijacks_a_reused_page_id() {
    let mut fx = fixture(1);
    let bounds = crate::Rect {
        x: 0.0,
        y: 0.0,
        width: 40.0,
        height: 20.0,
    };
    // Another host process (a reused pid, a later start) holds a PageId(1) too: refused before
    // anything reaches the host.
    let replaced = ProcessIncarnation {
        pid: INCARNATION.pid,
        start_time_us: INCARNATION.start_time_us + 1,
    };
    assert!(matches!(
        HostView::attach(&fx.live, replaced, PageId(1), bounds, 2.0),
        Err(ReattachError::IncarnationChanged)
    ));
    assert!(matches!(
        fx.live.close_page_for_incarnation(replaced, PageId(1)),
        Err(ReattachError::IncarnationChanged)
    ));

    // The recorded host: the attach goes out, and an unknown page is reported as such.
    let view = std::thread::scope(|scope| {
        let live = &fx.live;
        let pending =
            scope.spawn(move || HostView::attach(live, INCARNATION, PageId(1), bounds, 2.0));
        let ClientToHost::Attach {
            request,
            page,
            role,
        } = recv(&mut fx.host)
        else {
            panic!("expected Attach");
        };
        assert_eq!((page, role), (PageId(1), Role::Controller));
        push(
            &mut fx.host,
            &HostToClient::Attached {
                request,
                role: Role::Controller,
                epoch: Some(ControllerEpoch(2)),
                snapshot: snapshot(PageId(1), 7, "https://site.test/", "kept", false),
                document_blob: None,
            },
        );
        pending.join().expect("attach thread").expect("attach")
    });
    assert_eq!(view.page_id(), PageId(1));
    assert_eq!(view.navigation(), Some((Some(DocumentId(1)), 1)));
    assert!(matches!(
        recv(&mut fx.host),
        ClientToHost::Resize {
            page: PageId(1),
            ..
        }
    ));
    std::thread::scope(|scope| {
        let live = &fx.live;
        let pending =
            scope.spawn(move || HostView::attach(live, INCARNATION, PageId(9), bounds, 2.0));
        let ClientToHost::Attach { request, .. } = recv(&mut fx.host) else {
            panic!("expected Attach");
        };
        push(
            &mut fx.host,
            &HostToClient::Rejected {
                request: Some(request),
                page: Some(PageId(9)),
                reason: conn_web_proto::RejectReason::UnknownPage,
            },
        );
        assert!(matches!(
            pending.join().expect("attach thread"),
            Err(ReattachError::UnknownPage)
        ));
    });
    view.detach();
}

#[test]
fn read_only_connect_never_spawns_replaces_or_shuts_down() {
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    assert!(runtime.is_idle(), "a fresh runtime is idle");
    // No compatible host: nothing happens and the runtime stays idle.
    assert_eq!(
        runtime
            .try_connect_existing_read_only(Box::new(|| Ok(ExistingHost::Absent)))
            .expect("no host"),
        ExistingHost::Absent
    );
    // A host that did not answer is not an absent one, and leaves the runtime as it was too.
    let busy = || Ok(ExistingHost::Busy("no HELLO".to_owned()));
    assert_eq!(
        runtime
            .try_connect_existing_read_only(Box::new(busy))
            .expect("a busy host"),
        ExistingHost::Busy("no HELLO".to_owned())
    );
    assert!(!runtime.is_running());
    assert!(
        runtime.is_idle(),
        "a probe that found no host leaves the runtime idle"
    );
    assert_eq!(runtime.state(), WebRuntimeState::NotInstalled);

    // The real connector against an empty socket directory: one probe, nothing launched, and
    // the directory is never created.
    let root = tempfile::tempdir().expect("tempdir");
    let missing = root.path().join("never-created");
    let command = HostCommand::development(root.path().join("no-such-conn-cef-host"));
    let options = HostOptions::new(missing.clone(), root.path().join("profile"));
    assert!(matches!(
        HostSession::connect_existing(&command, &options).expect("probe"),
        ExistingHost::Absent
    ));
    assert!(!missing.exists(), "the socket directory is left alone");

    // A running host: the connection turns read-only first, and quitting only lets go.
    let (seen_tx, seen) = mpsc::channel();
    let (host, session) = scripted_session(root.path(), move |conn| {
        let (message, _) = conn.recv_message::<ClientToHost>().expect("read-only");
        let ClientToHost::SetConnectionReadOnly {
            request,
            read_only: true,
        } = message
        else {
            panic!("expected SetConnectionReadOnly first, got {message:?}");
        };
        conn.send_message(
            &HostToClient::ConnectionReadOnlySet {
                request,
                read_only: true,
            },
            None,
        )
        .expect("set");
        let _ = seen_tx.send(record_until_eof(conn));
    });
    let generation = runtime
        .try_connect_existing_read_only(Box::new(move || Ok(ExistingHost::Attached(session))))
        .expect("connect");
    let ExistingHost::Attached(generation) = generation else {
        panic!("a session: {generation:?}");
    };
    assert_eq!(runtime.generation(), Some(generation));
    assert!(runtime.is_read_only());
    assert!(!runtime.is_idle(), "a running session is never idle");
    assert!(matches!(
        runtime.try_connect_existing_read_only(Box::new(|| Ok(ExistingHost::Absent))),
        Err(WebError::InvalidArgument(_))
    ));
    // Even an explicit quit never asks a read-only session's host to exit.
    runtime.shutdown();
    let seen = seen.recv_timeout(Duration::from_secs(10)).expect("seen");
    assert!(
        seen.is_empty(),
        "nothing but the read-only switch: {seen:?}"
    );
    host.join().expect("host");
}

#[test]
fn exclusive_takeover_rejects_an_observer_that_finishes_after_the_writable_start() {
    let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
    let root = tempfile::tempdir().expect("tempdir");
    let (pending, ready) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let (observer_host, observer) = scripted_session(root.path(), move |conn| {
        let ClientToHost::SetConnectionReadOnly {
            request,
            read_only: true,
        } = recv(conn)
        else {
            panic!("expected Observer handshake");
        };
        pending.send(()).expect("pending");
        resume.recv().expect("resume");
        push(
            conn,
            &HostToClient::ConnectionReadOnlySet {
                request,
                read_only: true,
            },
        );
        assert!(record_until_eof(conn).is_empty());
    });
    let connecting = std::thread::spawn(move || {
        runtime
            .try_connect_existing_read_only(Box::new(move || Ok(ExistingHost::Attached(observer))))
    });
    ready
        .recv_timeout(Duration::from_secs(10))
        .expect("Observer pending");
    runtime.claim_exclusive(|| {});
    assert!(runtime.is_idle());
    let writable = tempfile::tempdir().expect("tempdir");
    let (host, session) = scripted_session(writable.path(), |conn| {
        let _ = record_until_eof(conn);
    });
    let generation = runtime
        .start(Box::new(move |_, _| Ok(session)))
        .expect("start");
    release.send(()).expect("release");
    assert!(matches!(
        connecting.join().expect("connect"),
        Err(WebError::NotRunning)
    ));
    observer_host.join().expect("observer host");
    assert_eq!(runtime.generation(), Some(generation));
    assert!(!runtime.is_read_only());
    runtime.detach();
    host.join().expect("host");
}

#[test]
fn exclusive_takeover_discards_only_unpromoted_observers() {
    for promoted in [false, true] {
        let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
        let fx = fixture(1);
        fx.live.read_only.store(!promoted, Ordering::Release);
        lock(&runtime.state).phase = Phase::Running(Arc::clone(&fx.live));
        assert_eq!(runtime.state() == WebRuntimeState::Running, promoted);
        runtime.claim_exclusive(|| {});
        assert_eq!(runtime.is_idle(), !promoted);
        assert!(!runtime.is_read_only());
        if promoted {
            assert_eq!(
                runtime
                    .start(Box::new(|_, _| panic!("already promoted")))
                    .expect("reuse"),
                1
            );
        } else {
            assert!(
                runtime
                    .try_connect_existing_read_only(Box::new(|| panic!("already exclusive")))
                    .is_err()
            );
        }
        runtime.detach();
    }
}

#[test]
fn an_observer_view_is_promoted_without_a_synthetic_focus_change() {
    let mut fx = fixture(1);
    let view = std::thread::scope(|scope| {
        let live = &fx.live;
        let pending = scope.spawn(move || HostView::observe(live, INCARNATION, PageId(3)));
        let ClientToHost::Attach {
            request,
            page,
            role,
        } = recv(&mut fx.host)
        else {
            panic!("expected Attach");
        };
        assert_eq!((page, role), (PageId(3), Role::Observer));
        let mut observed = snapshot(PageId(3), 4, "https://site.test/", "watched", false);
        observed.frame = Some(conn_web_proto::FrameGeometry {
            generation: 1,
            width: 80,
            height: 40,
            scale_milli: 2000,
        });
        push(
            &mut fx.host,
            &HostToClient::Attached {
                request,
                role: Role::Observer,
                epoch: None,
                snapshot: observed,
                document_blob: None,
            },
        );
        pending.join().expect("observe thread").expect("observe")
    });
    assert_eq!(view.size(), (40, 20), "the page's own size, in points");
    assert_eq!(view.client().role(), Some(Role::Observer));
    // An observer sends nothing for input (no epoch), and never resizes the page.
    view.send_key_event(KeyEvent {
        kind: KeyEventKind::Char,
        windows_key_code: 65,
        native_key_code: 0,
        character: u16::from(b'a'),
        unmodified_character: u16::from(b'a'),
        modifiers: Modifiers::default(),
        is_system_key: false,
    });

    let epoch = std::thread::scope(|scope| {
        let view = &view;
        let pending = scope.spawn(move || view.promote_to_controller());
        let ClientToHost::Attach {
            request,
            page,
            role,
        } = recv(&mut fx.host)
        else {
            panic!("expected Attach");
        };
        assert_eq!((page, role), (PageId(3), Role::Controller));
        push(
            &mut fx.host,
            &HostToClient::Attached {
                request,
                role: Role::Controller,
                epoch: Some(ControllerEpoch(5)),
                snapshot: snapshot(PageId(3), 5, "https://site.test/", "watched", false),
                document_blob: None,
            },
        );
        pending.join().expect("promote thread").expect("promoted")
    });
    assert_eq!(epoch, ControllerEpoch(5));
    // The page stays focused across the handover: no synthetic focus goes out.
    view.note_page_focus(true);
    view.set_focus(true);
    view.set_focus(false);
    let ClientToHost::Input(envelope) = recv(&mut fx.host) else {
        panic!("expected Input");
    };
    assert_eq!(envelope.epoch, ControllerEpoch(5));
    assert_eq!(
        envelope.event,
        InputEvent::Focus { focused: false },
        "the first message after the promotion is the real blur"
    );
    view.detach();
}

/// Collects every event's text, from any thread.
struct Diagnostics(Arc<Mutex<String>>);

impl tracing::Subscriber for Diagnostics {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Text<'a>(&'a mut String);
        impl tracing::field::Visit for Text<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                use std::fmt::Write as _;
                let _ = writeln!(self.0, "{field}={value:?}");
            }
        }
        event.record(&mut Text(&mut lock(&self.0)));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

fn commit(page: PageId, document: u64, origin: &str) -> HostToClient {
    HostToClient::DocumentCommitted(DocumentCommitted {
        page,
        document: DocumentId(document),
        url: format!("{origin}/"),
        origin: origin.into(),
    })
}

#[test]
fn a_script_for_an_origin_waits_for_its_document_and_failures_hide_its_text() {
    const ORIGIN: &str = "http://127.0.0.1:4000";
    const SECRET: &str = "synthetic-signature";
    let diagnostics = Arc::new(Mutex::new(String::new()));
    tracing::subscriber::set_global_default(Diagnostics(diagnostics.clone())).expect("subscriber");
    let mut fx = fixture(1);
    let page = PageId(3);
    // The page starts on another document, as a new one does on its initial empty one.
    let view = create(&mut fx, page);
    view.resume_events();
    let (tx, rx) = mpsc::channel();
    let run = |code: &str| {
        let tx = tx.clone();
        // Says how the callback went: called, or dropped without a call.
        struct Dropped(mpsc::Sender<&'static str>, bool);
        impl Drop for Dropped {
            fn drop(&mut self) {
                if !self.1 {
                    let _ = self.0.send("dropped");
                }
            }
        }
        let mut done = Dropped(tx, false);
        view.execute_in_origin(ORIGIN, code, move || {
            done.1 = true;
            let _ = done.0.send("completed");
        });
    };
    let answer = |fx: &mut Fixture, document: u64, source: &str, outcome: JsOutcome| {
        let ClientToHost::ExecuteJs(js) = recv(&mut fx.host) else {
            panic!("expected ExecuteJs");
        };
        assert_eq!(
            (js.document, js.expected_origin.as_str(), js.source.as_str()),
            (DocumentId(document), ORIGIN, source)
        );
        push(
            &mut fx.host,
            &HostToClient::JsResult {
                request: js.request,
                outcome,
            },
        );
    };
    let wait = Duration::from_secs(5);

    // The load can be reported before the commit: the script is kept, not lost, and another
    // origin's document does not get it.
    let load = view.load_count();
    push(
        &mut fx.host,
        &HostToClient::Load(LoadEvent::End {
            page,
            url: format!("{ORIGIN}/"),
            status: 200,
        }),
    );
    pump_until(&fx, || view.load_count() > load);
    run("early()");
    push(&mut fx.host, &commit(page, 2, "https://other.test"));
    push(&mut fx.host, &commit(page, 3, ORIGIN));
    pump_until(&fx, || lock(&view.sink.document).id == Some(DocumentId(3)));
    let value = || JsOutcome::Value {
        json: "null".into(),
    };
    answer(&mut fx, 3, "early()", value());
    assert_eq!(rx.recv_timeout(wait), Ok("completed"));

    // Its document is there already.
    run("late()");
    answer(&mut fx, 3, "late()", value());
    assert_eq!(rx.recv_timeout(wait), Ok("completed"));

    // A script that throws is not completed, and no text of it reaches the log.
    let code = format!("load('{ORIGIN}/page?sig={SECRET}')");
    run(&code);
    answer(
        &mut fx,
        3,
        &code,
        JsOutcome::Exception {
            message: format!("Uncaught Error: {SECRET}"),
        },
    );
    assert_eq!(rx.recv_timeout(wait), Ok("dropped"));
    let logged = lock(&diagnostics).clone();
    assert!(logged.contains("it threw"), "the failure is logged");
    assert!(
        !logged.contains(SECRET),
        "neither the URL nor the exception"
    );

    // A page that closes answers a script it still holds.
    push(&mut fx.host, &commit(page, 4, "https://other.test"));
    pump_until(&fx, || lock(&view.sink.document).id == Some(DocumentId(4)));
    run("never()");
    push(
        &mut fx.host,
        &HostToClient::PageClosed {
            page,
            reason: CloseReason::Crashed,
        },
    );
    pump_until(&fx, || view.closed().is_some());
    assert_eq!(rx.recv_timeout(wait), Ok("dropped"));
    run("closed()");
    assert_eq!(rx.recv_timeout(wait), Ok("dropped"));
}
