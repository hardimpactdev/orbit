//! Headless tests for the app's side of an update handover (`handover_flow.rs`): what a quiet
//! guest leaves alone until it takes over, what an outgoing app stops writing once it handed
//! over, and how an "Update ready" click waits for an agent's panel request.

use std::path::PathBuf;
use std::time::Duration;

use conn_theme::Tokens;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Point, TestAppContext, WindowBounds,
    WindowOptions, px, size,
};

use super::{ConnMacApp, HandoverUiState};
use crate::handover::{self, AgentCallGuard, Go, TestHandover};
use crate::session_state::SessionState;
use crate::theme::apply_kit_theme;

fn mount(
    cx: &mut TestAppContext,
    session_path: Option<PathBuf>,
) -> (AnyWindowHandle, Entity<ConnMacApp>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        let theme = crate::live::default_theme();
        let tokens = Tokens::derive(&theme);
        apply_kit_theme(&tokens, cx);
        crate::app::register_keybindings(cx);
        let bounds = Bounds::new(Point::default(), size(px(1280.0), px(800.0)));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..Default::default()
        };
        let Ok(opened) = gpui_kit::open_window(options, cx, move |window, cx| {
            cx.new(|cx| {
                ConnMacApp::new_with_session_state_for_test(
                    theme.id,
                    tokens,
                    SessionState::default(),
                    session_path,
                    None,
                    window,
                    cx,
                )
            })
        }) else {
            panic!("failed to open headless test window");
        };
        opened
    })
}

/// A connection that never answers.
fn silent_config() -> conn_client::ServerConfig {
    conn_client::ServerConfig {
        http_base_url: url::Url::parse("http://127.0.0.1:9").expect("a url"),
        credential: conn_client::Credential::Bearer("test-token".to_owned()),
    }
}

fn take_over(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnMacApp>,
    go: Option<Go>,
) {
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.take_over(go.as_ref(), window, cx));
    })
    .expect("window");
}

/// The old process exited.
fn outgoing_gone(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) {
    cx.update(|cx| app.update(cx, |app, cx| app.start_exclusive(cx)));
}

fn change_layout(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.layout.sidebar_open = !app.layout.sidebar_open;
            app.schedule_session_state_save(cx);
        });
    });
}

#[gpui_kit::test]
fn a_guest_writes_no_session_state_until_it_takes_over(cx: &mut TestAppContext) {
    let _state = TestHandover::incoming();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session_state.json");
    let (window, app) = mount(cx, Some(path.clone()));

    change_layout(cx, &app);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(!path.exists(), "a debounced save waits for the takeover");

    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.flush_session_state_now(Some(window), cx));
    })
    .expect("window");
    let quit = cx.update(|cx| app.update(cx, |app, cx| app.quit_saves(cx)));
    futures::executor::block_on(quit);
    assert!(!path.exists(), "a guest's flush and quit write nothing");

    take_over(cx, window, &app, Some(Go::default()));
    assert!(!handover::waiting());
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.flush_session_state_now(Some(window), cx));
    })
    .expect("window");
    assert!(
        path.exists(),
        "after the takeover the new copy owns the file"
    );
}

#[gpui_kit::test]
fn an_outgoing_app_writes_nothing_once_it_handed_over(cx: &mut TestAppContext) {
    let _state = TestHandover::outgoing();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("session_state.json");
    let (window, app) = mount(cx, Some(path.clone()));

    handover::set_handed_over(true);
    change_layout(cx, &app);
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.flush_session_state_now(Some(window), cx));
    })
    .expect("window");
    let quit = cx.update(|cx| app.update(cx, |app, cx| app.quit_saves(cx)));
    futures::executor::block_on(quit);
    assert!(
        !path.exists(),
        "the session file the new copy reads is never overwritten"
    );

    // An aborted handover writes again.
    handover::set_handed_over(false);
    let quit = cx.update(|cx| app.update(cx, |app, cx| app.session_state_on_quit(cx)));
    futures::executor::block_on(quit);
    assert!(path.exists());
}

#[gpui_kit::test]
fn a_guest_opens_the_outbox_only_once_the_old_process_exited(cx: &mut TestAppContext) {
    let _state = TestHandover::incoming();
    let (window, app) = mount(cx, None);
    cx.update(|cx| app.update(cx, |app, cx| app.open_outbox_for_test(cx)));
    assert!(
        cx.read(|cx| app.read(cx).sends.store_for_test().is_none()),
        "the outgoing app may still be sending from it"
    );
    take_over(cx, window, &app, Some(Go::default()));
    cx.update(|cx| app.update(cx, |app, cx| app.open_outbox_for_test(cx)));
    assert!(
        cx.read(|cx| app.read(cx).sends.store_for_test().is_none()),
        "a committed copy still waits while the old process lives"
    );
    outgoing_gone(cx, &app);
    assert!(
        cx.read(|cx| app.read(cx).sends.store_for_test().is_some()),
        "then it opens and recovers it"
    );
}

#[gpui_kit::test]
fn a_guest_serves_agent_panels_only_once_the_old_process_exited(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let _state = TestHandover::incoming();
    let (window, app) = mount(cx, None);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_primary_for_test(silent_config().http_base_url, "primary", cx);
            app.connect_linked_for_test("env-x", silent_config(), cx);
        });
    });
    assert_eq!(
        handover::panel_subscriptions(),
        0,
        "a guest serves no agent"
    );
    let connections = cx.read(|cx| {
        let app = app.read(cx);
        app.connection.iter().count() + app.linked_connections().len()
    });
    assert_eq!(
        connections, 2,
        "the primary and the linked environment connect"
    );

    take_over(cx, window, &app, Some(Go::default()));
    cx.update(|cx| app.update(cx, |app, _| app.sync_files_subscription()));
    assert_eq!(
        handover::panel_subscriptions(),
        0,
        "the old app still serves"
    );
    outgoing_gone(cx, &app);
    assert_eq!(
        handover::panel_subscriptions(),
        2,
        "then the primary and every linked connection subscribe"
    );
}

#[gpui_kit::test]
fn a_normal_launch_serves_agent_panels_on_connect(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let _state = TestHandover::outgoing();
    let (_window, app) = mount(cx, None);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_primary_for_test(silent_config().http_base_url, "primary", cx);
            app.connect_linked_for_test("env-x", silent_config(), cx);
        });
    });
    assert_eq!(handover::panel_subscriptions(), 2);
}

/// What the primary and the linked server were told about the windows of this Mac, if anything.
fn hosts_groups(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> Vec<Option<bool>> {
    cx.read(|cx| {
        let app = app.read(cx);
        let linked = app.linked_connections();
        let connections = app.connection.iter().chain(&linked);
        connections
            .map(|connection| {
                let subscription = connection.panel_subscription();
                subscription.map(|frame| frame.hosts_panel_groups)
            })
            .collect()
    })
}

#[gpui_kit::test]
fn the_mac_announces_group_windows_only_once_it_owns_the_app(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let connect = |cx: &mut TestAppContext, app: &Entity<ConnMacApp>| {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.connect_primary_for_test(silent_config().http_base_url, "primary", cx);
                app.connect_linked_for_test("env-x", silent_config(), cx);
            });
        });
    };
    // A pre-warmed copy connects, and says nothing to any server while the old one runs.
    let state = TestHandover::prewarmed();
    let (window, app) = mount(cx, None);
    connect(cx, &app);
    cx.update(|cx| app.update(cx, |app, _| app.sync_files_subscription()));
    assert_eq!(hosts_groups(cx, &app), [None, None]);
    take_over(cx, window, &app, Some(Go::default()));
    assert_eq!(hosts_groups(cx, &app), [None, None], "the old app serves");
    outgoing_gone(cx, &app);
    assert_eq!(hosts_groups(cx, &app), [Some(true), Some(true)]);
    drop(state);

    let _state = TestHandover::outgoing();
    let (_window, app) = mount(cx, None);
    connect(cx, &app);
    assert_eq!(hosts_groups(cx, &app), [Some(true), Some(true)]);
}

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnMacApp>) {
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.click_update(window, cx));
    })
    .expect("window");
}

fn ui_state(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> (HandoverUiState, usize) {
    cx.read(|cx| {
        let app = app.read(cx);
        (app.handover.state, app.handover.starts)
    })
}

#[gpui_kit::test]
fn an_update_click_waits_for_the_agent_call_in_flight(cx: &mut TestAppContext) {
    let _state = TestHandover::outgoing();
    let (window, app) = mount(cx, None);
    // No bundle to relaunch here: the fallback restart does nothing in a test.
    assert!(cx.read(|cx| app.read(cx).running_bundle.is_none()));

    let call = AgentCallGuard::new();
    click(cx, window, &app);
    assert_eq!(ui_state(cx, &app), (HandoverUiState::WaitingForAgent, 0));
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(
        ui_state(cx, &app),
        (HandoverUiState::WaitingForAgent, 0),
        "it waits while the call runs"
    );

    drop(call);
    cx.executor().advance_clock(Duration::from_millis(60));
    cx.run_until_parked();
    assert_eq!(ui_state(cx, &app).1, 1, "it starts once the call ended");
    assert_ne!(ui_state(cx, &app).0, HandoverUiState::WaitingForAgent);
}

#[gpui_kit::test]
fn a_second_update_click_stops_waiting_for_the_agent(cx: &mut TestAppContext) {
    let _state = TestHandover::outgoing();
    let (window, app) = mount(cx, None);
    let _call = AgentCallGuard::new();
    click(cx, window, &app);
    assert_eq!(ui_state(cx, &app), (HandoverUiState::WaitingForAgent, 0));
    click(cx, window, &app);
    assert_eq!(ui_state(cx, &app).1, 1, "the second click starts at once");
    cx.executor().advance_clock(Duration::from_millis(200));
    cx.run_until_parked();
    assert_eq!(
        ui_state(cx, &app).1,
        1,
        "the cancelled wait starts nothing more"
    );
}

#[gpui_kit::test]
fn an_update_click_without_agent_calls_starts_at_once(cx: &mut TestAppContext) {
    let _state = TestHandover::outgoing();
    let (window, app) = mount(cx, None);
    click(cx, window, &app);
    assert_eq!(ui_state(cx, &app).1, 1);
}

#[gpui_kit::test]
fn a_guest_is_ready_once_its_view_settled(cx: &mut TestAppContext) {
    let _state = TestHandover::incoming();
    let (_window, app) = mount(cx, None);
    let ready = |cx: &mut TestAppContext, elapsed| cx.read(|cx| app.read(cx).guest_ready(elapsed));
    assert!(
        ready(cx, handover::LOAD_TIMEOUT),
        "the load timeout always ends the wait"
    );
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.shell.synchronized = true;
            app.pending_restore_thread_id = None;
            app.layout.selected_thread_id = None;
        });
    });
    assert!(
        ready(cx, Duration::ZERO),
        "a synced shell without a thread is ready"
    );
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.pending_restore_thread_id = Some("t".to_owned())
        });
    });
    assert!(
        !ready(cx, Duration::ZERO),
        "the restored thread is not resolved yet"
    );
}

#[gpui_kit::test]
fn a_takeover_writes_state_but_waits_for_the_old_process_for_the_rest(cx: &mut TestAppContext) {
    let _state = TestHandover::incoming();
    let (window, app) = mount(cx, None);
    take_over(cx, window, &app, Some(Go::default()));
    assert!(!handover::waiting());
    assert!(handover::saves_allowed());
    assert!(
        handover::outgoing_alive(),
        "Chromium and agents wait for the old process"
    );
    outgoing_gone(cx, &app);
    assert!(!handover::outgoing_alive());
    // A second GO changes nothing.
    take_over(cx, window, &app, Some(Go::default()));
}

#[gpui_kit::test]
fn go_for_a_thread_not_listed_yet_waits_for_it(cx: &mut TestAppContext) {
    let _state = TestHandover::incoming();
    let (window, app) = mount(cx, None);
    let go = Go {
        selected_thread_id: Some("thread-later".to_owned()),
        sidebar_scroll_y: Some(-40.0),
        ..Go::default()
    };
    take_over(cx, window, &app, Some(go));
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.pending_open_thread.as_deref(), Some("thread-later"));
        assert_eq!(
            app.pending_restore_thread_id, None,
            "GO replaces the startup restore"
        );
    });
}

/// GO names its thread's environment: a thread of the same id that another environment owns
/// here is not GO's, and waits; an older outgoing app that names none is taken at the id.
#[gpui_kit::test]
fn go_selects_its_thread_only_in_its_environment(cx: &mut TestAppContext) {
    const THREAD: &str = "thread-selected";
    let go = |environment: Option<&str>| Go {
        selected_thread_id: Some(THREAD.to_owned()),
        selected_environment: environment.map(str::to_owned),
        ..Go::default()
    };
    let listed = |cx: &mut TestAppContext| {
        let _state = TestHandover::incoming();
        let (window, app) = mount(cx, None);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(crate::ui_tests::kitchen_sink_shell(), cx);
                app.layout.selected_thread_id = None;
            });
        });
        (_state, window, app)
    };

    let (_state, window, app) = listed(cx);
    take_over(cx, window, &app, Some(go(Some("env-elsewhere"))));
    cx.read(|cx| {
        let app = app.read(cx);
        assert_ne!(app.layout.selected_thread_id.as_deref(), Some(THREAD));
        assert_eq!(
            app.pending_open_thread.as_deref(),
            Some(THREAD),
            "it waits for its environment"
        );
        assert!(
            !app.can_open_pending_thread(THREAD),
            "the listed copy is another environment's"
        );
    });
    drop(_state);

    let (_state, window, app) = listed(cx);
    take_over(cx, window, &app, Some(go(None)));
    cx.read(|cx| {
        let app = app.read(cx);
        assert_eq!(app.layout.selected_thread_id.as_deref(), Some(THREAD));
        assert_eq!(app.pending_open_thread, None);
    });
}

#[gpui_kit::test]
fn a_send_waits_while_the_old_process_holds_the_outbox(cx: &mut TestAppContext) {
    let _state = TestHandover::incoming();
    let (window, app) = mount(cx, None);
    take_over(cx, window, &app, Some(Go::default()));
    let sent = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.enqueue_send("t", "hello", &[], crate::chat::SendDispatch::Auto, cx)
                .map(|_| ())
        })
    });
    assert_eq!(
        sent,
        Err(super::send_pending::FINISHING_UPDATE.to_owned()),
        "the send fails through the path that keeps the draft"
    );
    assert!(cx.read(|cx| app.read(cx).sends.store_for_test().is_none()));
}

#[gpui_kit::test]
fn a_flush_back_to_the_written_layout_beats_a_write_in_flight(cx: &mut TestAppContext) {
    let _state = TestHandover::outgoing();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("thread-panels.json");
    let (_window, app) = mount(cx, None);
    let set_open = |cx: &mut TestAppContext, open: bool| {
        cx.update(|cx| app.update(cx, |app, _| app.layout.right_panel_open = open));
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_panels_path_for_test(path.clone(), cx);
            app.select_thread("thread-a", cx);
        });
    });
    // A is on disk; B goes out in the background; back to A, flushed for a handover.
    set_open(cx, false);
    cx.update(|cx| app.update(cx, |app, cx| app.flush_thread_panels_sync(cx)));
    let a = std::fs::read_to_string(&path).expect("A written");
    set_open(cx, true);
    cx.update(|cx| app.update(cx, |app, cx| app.save_thread_panels_for_test(cx)));
    assert!(cx.read(|cx| app.read(cx).thread_panel_write_in_flight_for_test()));
    set_open(cx, false);
    cx.update(|cx| app.update(cx, |app, cx| app.flush_thread_panels_sync(cx)));
    cx.run_until_parked();
    assert_eq!(
        std::fs::read_to_string(&path).expect("layout"),
        a,
        "B, superseded, never lands over the flushed A"
    );
}

/// A CEF host stand-in that counts attaches and finalizations.
#[derive(Default)]
struct FakeLog {
    attaches: std::sync::atomic::AtomicUsize,
    finalized: std::sync::atomic::AtomicUsize,
}

struct FakeHost(std::sync::Arc<FakeLog>);
struct FakePage(std::sync::Arc<FakeLog>);

const FAKE_HOST: conn_web::ipc::ProcessIncarnation = conn_web::ipc::ProcessIncarnation {
    pid: 4,
    start_time_us: 44,
};

impl conn_panel_browser::handover_observer::ObservedPage for FakePage {
    fn latest_frame(&self) -> Option<conn_web::FrameSnapshot> {
        None
    }
    fn promote(&self) -> Result<(), String> {
        Ok(())
    }
    fn replay(
        &self,
        _input: &conn_panel_browser::handover_queue::QueuedInput,
        _replay: conn_panel_browser::handover_observer::ReplayId,
    ) -> Result<(), String> {
        Ok(())
    }
    fn finalize(&self, _nonce: u64) -> Result<(), String> {
        self.0
            .finalized
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(())
    }
    fn into_host_view(self: Box<Self>) -> Option<conn_web::host_runtime::HostView> {
        None
    }
}

impl conn_panel_browser::handover_observer::ObserverHost for FakeHost {
    fn connect_read_only(&self) -> Result<Option<conn_web::ipc::ProcessIncarnation>, String> {
        Ok(Some(FAKE_HOST))
    }
    fn observe(
        &self,
        _expected: conn_web::ipc::ProcessIncarnation,
        _page: conn_panel_browser::handover_observer::PageId,
    ) -> Result<
        Box<dyn conn_panel_browser::handover_observer::ObservedPage>,
        conn_panel_browser::handover_observer::ObserveError,
    > {
        self.0
            .attaches
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Ok(Box::new(FakePage(std::sync::Arc::clone(&self.0))))
    }
    fn end_read_only_for_commit(&self) -> Result<(), String> {
        Ok(())
    }
}

#[gpui_kit::test]
fn a_handover_guest_holds_the_outgoing_lock_before_finalizing_and_releasing(
    cx: &mut TestAppContext,
) {
    use conn_panel_browser::handover_observer::{ObserverSession, PageId};
    use std::sync::atomic::Ordering;
    let _state = TestHandover::incoming();
    let (_window, app) = mount(cx, None);
    let log = std::sync::Arc::new(FakeLog::default());
    let mut session = ObserverSession::open(
        std::sync::Arc::new(FakeHost(std::sync::Arc::clone(&log))),
        FAKE_HOST,
        &[PageId(5)],
    )
    .expect("observed");
    session.promote(&[PageId(5)]);
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = handover::channel_dir(temp.path(), 3, "ab");
    handover::create_channel(&dir).expect("channel");
    let lock = handover::hold_lock(&dir, handover::OUTGOING_LOCK).expect("lock");
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_handover_observer_for_test(session, Some(lock))
        });
    });
    outgoing_gone(cx, &app);
    cx.run_until_parked();
    let steps = cx.read(|cx| app.read(cx).handover.exclusive_steps.clone());
    assert_eq!(
        steps,
        vec![
            "outgoing_lock",
            "finalize",
            "release_hold",
            "delete_channel"
        ],
        "the old process's lock is held before anything exclusive, and the channel goes last"
    );
    assert_eq!(log.finalized.load(Ordering::Acquire), 1);
    assert_eq!(
        log.attaches.load(Ordering::Acquire),
        1,
        "the promoted page is reused, never attached twice"
    );
    assert!(!handover::outgoing_alive());
}

#[gpui_kit::test]
fn a_cancelled_handover_guest_quits_detached_and_keeps_the_channel(cx: &mut TestAppContext) {
    use crate::handover::cutover::{self, OutcomeKind, Published};
    let _state = TestHandover::incoming();
    let (window, app) = mount(cx, None);
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = handover::channel_dir(temp.path(), 3, "cd");
    handover::create_channel(&dir).expect("channel");
    // The outgoing app still runs and holds its lock.
    let _outgoing = handover::hold_lock(&dir, handover::OUTGOING_LOCK).expect("lock");
    assert_eq!(
        cutover::publish_outcome(&dir, OutcomeKind::Cancel).expect("cancel"),
        Published::Won
    );
    let left = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| app.guest_left_alone(&dir, window, cx))
        })
        .expect("window");
    assert!(left);
    assert_eq!(
        cx.read(|cx| app.read(cx).host_quit_mode),
        crate::runtime_warmup::HostQuitMode::Detach,
        "a cancelled guest only observed the host: it detaches"
    );
    assert!(
        dir.exists(),
        "the outgoing app deletes the channel once the guest is gone"
    );
    assert!(handover::waiting(), "it never took over");
    // Its quit only detaches: it never closes a preview record (the outgoing app's tabs live on)
    // and never shuts the host or the panel service down.
    let mode = cx.read(|cx| app.read(cx).host_quit_mode);
    assert_eq!(
        cx.update(|cx| app.update(cx, |app, _| app.leave_preview_tabs_on_quit(mode))),
        crate::app::PreviewQuit::Detached
    );
}

#[gpui_kit::test]
fn a_handover_quit_keeps_shutdown_unless_the_guest_won(cx: &mut TestAppContext) {
    use crate::handover::cutover::{self, OutcomeKind};
    let _state = TestHandover::outgoing();
    let (_window, app) = mount(cx, None);
    let quit = |cx: &mut TestAppContext, channel: Option<PathBuf>| {
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.host_quit_mode = crate::runtime_warmup::HostQuitMode::Shutdown;
                app.handover.channel = channel;
                app.cancel_handover_on_quit();
                app.host_quit_mode
            })
        })
    };
    // Cmd+Q with no handover: Shutdown.
    assert_eq!(
        quit(cx, None),
        crate::runtime_warmup::HostQuitMode::Shutdown
    );

    // Cmd+Q while the new copy still starts: the cancel wins, and the host shuts down.
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = handover::channel_dir(temp.path(), 3, "ef");
    handover::create_channel(&dir).expect("channel");
    assert_eq!(
        quit(cx, Some(dir.clone())),
        crate::runtime_warmup::HostQuitMode::Shutdown
    );
    assert!(!dir.exists(), "no guest holds it: the channel goes");

    // The new copy already won `cutover_complete` and runs: never shut its host down.
    let dir = handover::channel_dir(temp.path(), 3, "ab");
    handover::create_channel(&dir).expect("channel");
    handover::write_message(&dir, handover::STARTED, &cutover::own_identity()).expect("started");
    cutover::publish_outcome(&dir, OutcomeKind::CutoverComplete).expect("won");
    assert_eq!(
        quit(cx, Some(dir)),
        crate::runtime_warmup::HostQuitMode::Detach
    );
}

/// The final admission gate at GO: new agent calls are refused, and the drain waits for an
/// admitted call until it replied; past its deadline it gives up, and calling the handover off
/// admits calls again.
#[gpui_kit::test]
fn the_final_agent_gate_drains_admitted_calls_and_gives_up_past_its_deadline(
    cx: &mut TestAppContext,
) {
    use std::cell::Cell;
    use std::rc::Rc;
    let _state = TestHandover::outgoing();
    let (_window, app) = mount(cx, None);
    conn_panel_browser::agent_calls::reset_for_test();
    let drain = |cx: &mut TestAppContext| {
        let done: Rc<Cell<Option<bool>>> = Rc::default();
        let result = done.clone();
        let executor = cx.executor();
        cx.foreground_executor()
            .spawn(async move {
                result.set(Some(
                    super::handover_flow::drain_agent_calls(&executor).await,
                ));
            })
            .detach();
        done
    };

    // A call that ran but still sends its reply is waited for.
    let replying = handover::try_admit_agent_call().expect("admitted");
    let drained = drain(cx);
    cx.run_until_parked();
    assert!(conn_panel_browser::agent_calls::draining());
    assert!(
        handover::try_admit_agent_call().is_none(),
        "new calls are refused"
    );
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert_eq!(drained.get(), None, "still waiting for the reply");
    drop(replying);
    cx.executor().advance_clock(Duration::from_millis(60));
    cx.run_until_parked();
    assert_eq!(drained.get(), Some(true));

    // A call still busy past the deadline calls the handover off.
    conn_panel_browser::agent_calls::reopen();
    let busy = handover::try_admit_agent_call().expect("admitted");
    let drained = drain(cx);
    cx.executor()
        .advance_clock(handover::AGENT_DRAIN_TIMEOUT + Duration::from_millis(100));
    cx.run_until_parked();
    assert_eq!(drained.get(), Some(false));
    cx.update(|cx| app.update(cx, |app, cx| app.fail_handover(cx)));
    assert!(
        !conn_panel_browser::agent_calls::draining(),
        "calling it off admits calls again"
    );
    assert_eq!(ui_state(cx, &app).0, HandoverUiState::Failed);
    drop(busy);
}

// ---- Pre-warm -------------------------------------------------------------------------------

mod prewarm {
    use std::path::Path;
    use std::time::Instant;

    use super::*;
    use crate::drafts::{DraftBook, DraftContent, DraftThreadState};
    use crate::handover::cutover::{self, OutcomeKind};
    use crate::handover::prewarm::{Planner, RetireReason};
    use crate::update_check::{AvailableUpdate, RunningBundle};

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const C: &str = "cccccccccccccccccccccccccccccccccccccccc";

    /// The window may hand over and launches succeed (or not), for this test's thread.
    struct Spot;

    impl Spot {
        fn on(launches: bool) -> Self {
            super::super::handover_flow::PREWARM_SPOT_FOR_TEST.set(true);
            super::super::handover_flow::PREWARM_LAUNCH_SUCCEEDS.set(launches);
            Self
        }
    }

    impl Drop for Spot {
        fn drop(&mut self) {
            super::super::handover_flow::PREWARM_SPOT_FOR_TEST.set(false);
            super::super::handover_flow::PREWARM_LAUNCH_SUCCEEDS.set(true);
        }
    }

    fn update(commit: &str) -> AvailableUpdate {
        AvailableUpdate {
            install_path: PathBuf::from("/nonexistent/Conn.app"),
            new_commit: commit.to_owned(),
            new_short_version: None,
            new_bundle_version: None,
        }
    }

    fn set_update(cx: &mut TestAppContext, app: &Entity<ConnMacApp>, commit: Option<&str>) {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_available_update_for_test(commit.map(update), cx)
            })
        });
    }

    fn reconcile(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        app: &Entity<ConnMacApp>,
        eligible: bool,
        now: Instant,
    ) {
        cx.update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.reconcile_prewarm_at(eligible, now, window, cx)
            });
        })
        .expect("window");
    }

    /// The warm guest's commit and channel.
    fn warm(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> Option<(String, PathBuf)> {
        cx.read(|cx| {
            app.read(cx)
                .handover
                .prewarm
                .as_ref()
                .map(|warm| (warm.commit.clone(), warm.dir.clone()))
        })
    }

    fn retired(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> Vec<RetireReason> {
        cx.read(|cx| app.read(cx).handover.retired.clone())
    }

    fn launches(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> usize {
        cx.read(|cx| app.read(cx).handover.prewarm_launches)
    }

    /// A commit-stamped bundle running `commit`, and its `Info.plist`.
    fn bundle(root: &Path, commit: &str) -> (RunningBundle, PathBuf) {
        let app_dir = root.join("Conn.app");
        let macos = app_dir.join("Contents").join("MacOS");
        std::fs::create_dir_all(&macos).expect("bundle");
        let exe = macos.join("conn-app");
        std::fs::write(&exe, b"stub").expect("exe");
        let plist = app_dir.join("Contents").join("Info.plist");
        install(&plist, commit);
        (
            RunningBundle::detect_from_exe_path(&exe).expect("running bundle"),
            plist,
        )
    }

    fn install(plist: &Path, commit: &str) {
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>dev.hardimpact.conn</string>
  <key>OrbitSourceCommit</key><string>{commit}</string>
</dict></plist>"#
        );
        std::fs::write(plist, xml).expect("plist");
    }

    #[gpui_kit::test]
    fn only_an_exclusive_app_prewarms_and_a_guest_never_launches_another(cx: &mut TestAppContext) {
        let _spot = Spot::on(true);
        let state = TestHandover::prewarmed();
        let (window, app) = mount(cx, None);
        set_update(cx, &app, Some(B));
        reconcile(cx, window, &app, true, Instant::now());
        click(cx, window, &app);
        assert_eq!(
            launches(cx, &app),
            0,
            "a pre-warmed guest pre-warms nothing"
        );
        assert_eq!(warm(cx, &app), None);
        assert_eq!(
            ui_state(cx, &app).1,
            0,
            "a guest's update click launches no nested guest"
        );
        drop(state);

        let _state = TestHandover::outgoing();
        let (window, app) = mount(cx, None);
        set_update(cx, &app, Some(B));
        reconcile(cx, window, &app, false, Instant::now());
        assert_eq!(launches(cx, &app), 0, "an ineligible window waits");
        reconcile(cx, window, &app, true, Instant::now());
        reconcile(cx, window, &app, true, Instant::now());
        assert_eq!(launches(cx, &app), 1, "at most one warm guest");
        let (commit, dir) = warm(cx, &app).expect("warm");
        assert_eq!(commit, B);
        assert!(
            handover::read_message::<cutover::Offer>(&dir, cutover::OFFER).is_some(),
            "the guest finds which host and pages it may observe"
        );
        cx.update(|cx| app.update(cx, |app, _| app.retire_prewarm_on_quit()));
        assert!(!dir.exists());
    }

    /// A panel in a window of its own, with its group's id.
    fn open_panel_window(
        cx: &mut TestAppContext,
        app: &Entity<ConnMacApp>,
    ) -> conn_state::WindowGroupId {
        let groups = cx.update(|cx| {
            app.update(cx, |app, cx| {
                let kind = conn_state::RightPanelTab::Browser;
                app.open_in_window(kind, &crate::panels::header::WindowTarget::New, cx);
                app.panel_groups_for_test()
            })
        });
        cx.run_until_parked();
        cx.read(|cx| groups.read(cx).get().groups()[0].id().clone())
    }

    /// An open panel window cannot be handed over: a click only asks, and nothing is lost before
    /// the user agrees. A warm guest goes, and no reload starts by itself.
    #[gpui_kit::test]
    fn an_open_panel_window_asks_before_the_update_restarts(cx: &mut TestAppContext) {
        use crate::app::panel_windows::PANEL_WINDOWS_FILE_NAME;
        use crate::app::session::RELAUNCH_SUCCEEDS;
        use crate::runtime_warmup::HostQuitMode;

        let _spot = Spot::on(true);
        let _state = TestHandover::outgoing();
        let root = tempfile::tempdir().expect("tempdir");
        let (running, plist) = bundle(root.path(), A);
        let state = root.path().join("state");
        let (window, app) = mount(cx, Some(state.join("session_state.json")));
        let file = state.join(PANEL_WINDOWS_FILE_NAME);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_running_bundle_for_test(Some(running));
                app.set_drafts_path_for_test(state.join("drafts.json"));
                app.reload_prefs.auto_reload_when_idle = true;
                cx.notify();
            });
        });
        install(&plist, B);
        set_update(cx, &app, Some(B));
        reconcile(cx, window, &app, true, Instant::now());
        assert!(warm(cx, &app).is_some());

        // The group opens: the guest retires, and there is nothing to reload to by itself.
        let group = open_panel_window(cx, &app);
        assert_eq!(retired(cx, &app), [RetireReason::Ineligible]);
        assert_eq!(warm(cx, &app), None);
        let (panel_window, view) = cx
            .read(|cx| app.read(cx).panel_window_for_test(&group))
            .expect("its window");
        let shown = |cx: &mut TestAppContext| {
            cx.update_window(panel_window, |_, window, cx| window.draw(cx).clear(cx))
                .expect("its window");
            cx.run_until_parked();
            cx.read(|cx| {
                let groups = app.read(cx).panel_groups_for_test();
                groups.read(cx).get().groups()[0].active().id().clone()
            })
        };
        let panel = shown(cx);
        let page = cx
            .read(|cx| view.read(cx).browser_for_test(&panel))
            .expect("its page");
        cx.update(|cx| page.update(cx, |page, _| page.type_text_for_test()));
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let window = crate::panels::header::WindowTarget::Group(group.clone());
                app.open_in_window(conn_state::RightPanelTab::Database, &window, cx);
            });
        });
        cx.run_until_parked();
        let panel = shown(cx);
        let database = cx
            .read(|cx| view.read(cx).database_for_test(&panel))
            .expect("its page");
        cx.update(|cx| database.update(cx, |database, _| database.hold_query_for_test()));
        cx.update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| {
                app.poll_auto_reload(window, cx);
                app.start_auto_handover(window, cx);
                let signals = app.auto_reload_signals(None, window, cx);
                assert_eq!(signals.can_hand_over, Some(false));
            });
        })
        .expect("window");
        let stays = |cx: &mut TestAppContext, case: &str| {
            assert_eq!(ui_state(cx, &app).1, 0, "{case}: no handover");
            assert!(
                cx.update(|cx| cx.windows().contains(&panel_window)),
                "{case}"
            );
            cx.read(|cx| {
                assert!(page.read(cx).has_unsaved_text(), "{case}: the typed text");
                let busy = database.read(cx).has_active_or_unsaved_query(cx);
                assert!(busy, "{case}: the running query");
                assert_eq!(app.read(cx).host_quit_mode(), HostQuitMode::Shutdown);
                assert!(!app.read(cx).session_saves.quitting, "{case}: it goes on");
            });
        };
        stays(cx, "idle");

        // A click only asks, and a second one asks no second time.
        click(cx, window, &app);
        click(cx, window, &app);
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        stays(cx, "asked");
        cx.simulate_prompt_answer("Not now");
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt(), "asked once");
        stays(cx, "not now");

        // The groups cannot be saved: it does not restart, says so and goes on.
        let _ = std::fs::remove_file(&file);
        std::fs::create_dir_all(file.join("in the way")).expect("a folder there");
        click(cx, window, &app);
        cx.simulate_prompt_answer("Restart now");
        cx.run_until_parked();
        assert!(cx.has_pending_prompt(), "it says why");
        stays(cx, "a failed save");
        cx.simulate_prompt_answer("OK");
        cx.run_until_parked();
        std::fs::remove_dir_all(&file).expect("out of the way");

        RELAUNCH_SUCCEEDS.with(|ok| ok.set(true));
        click(cx, window, &app);
        cx.simulate_prompt_answer("Restart now");
        cx.run_until_parked();
        let saved = std::fs::read_to_string(&file).expect("the groups are saved first");
        let saved = conn_state::WindowGroups::from_json(&saved).expect("readable");
        assert_eq!(saved.groups().len(), 1);
        assert_eq!(*saved.groups()[0].id(), group);
        cx.read(|cx| {
            assert_eq!(
                app.read(cx).host_quit_mode(),
                HostQuitMode::Detach,
                "the restart for an update"
            );
        });
    }

    /// Clicks the update and answers its question with "Restart now".
    fn restart_now(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnMacApp>) {
        click(cx, window, app);
        cx.simulate_prompt_answer("Restart now");
        cx.run_until_parked();
    }

    /// SQL whose write failed is only in this process: a restart writes it first, and does not
    /// happen while that fails. A query that runs does not stop a restart the user confirmed.
    #[gpui_kit::test]
    fn a_restart_saves_the_sql_a_failed_write_left_behind(cx: &mut TestAppContext) {
        use crate::app::session::RELAUNCH_SUCCEEDS;
        use crate::runtime_warmup::HostQuitMode;
        use conn_panel_database::DatabasePanel;

        let _state = TestHandover::outgoing();
        let root = tempfile::tempdir().expect("tempdir");
        let (running, _) = bundle(root.path(), A);
        let state = root.path().join("state");
        std::fs::create_dir_all(&state).expect("a folder");
        let file = state.join("database.json");
        let store = file.clone();
        cx.update(|cx| DatabasePanel::keep_store_at_for_test(store, cx));
        let (window, app) = mount(cx, Some(state.join("session_state.json")));
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.set_running_bundle_for_test(Some(running));
                app.set_drafts_path_for_test(state.join("drafts.json"));
            });
        });
        set_update(cx, &app, Some(B));
        let group = open_panel_window(cx, &app);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let target = crate::panels::header::WindowTarget::Group(group.clone());
                app.open_in_window(conn_state::RightPanelTab::Database, &target, cx);
            });
        });
        cx.run_until_parked();
        let (panel_window, view) = cx
            .read(|cx| app.read(cx).panel_window_for_test(&group))
            .expect("its window");
        cx.update_window(panel_window, |_, window, cx| window.draw(cx).clear(cx))
            .expect("its window");
        cx.run_until_parked();
        let database = cx
            .read(|cx| {
                let groups = app.read(cx).panel_groups_for_test();
                let panel = groups.read(cx).get().groups()[0].active().id().clone();
                view.read(cx).database_for_test(&panel)
            })
            .expect("its page");
        let edit = |cx: &mut TestAppContext, sql: &str| {
            cx.update(|cx| database.update(cx, |page, cx| page.edit_sql_for_test(sql, cx)));
        };
        cx.update(|cx| {
            database.update(cx, |page, cx| page.add_connection_for_test("shop", cx));
        });
        edit(cx, "select 'earlier'");

        // The write fails, and goes on failing: Conn says so and goes on with the editor.
        let blocked = state.join("database.json.tmp");
        std::fs::create_dir(&blocked).expect("a folder in the way");
        edit(cx, "select 'latest'");
        RELAUNCH_SUCCEEDS.with(|ok| ok.set(true));
        restart_now(cx, window, &app);
        assert!(cx.has_pending_prompt(), "it says why it goes on");
        cx.simulate_prompt_answer("OK");
        cx.run_until_parked();
        cx.read(|cx| {
            assert_eq!(app.read(cx).host_quit_mode(), HostQuitMode::Shutdown);
            assert!(!app.read(cx).session_saves.quitting);
            let sql = database.read(cx).sql_for_test(cx);
            assert_eq!(sql.as_deref(), Some("select 'latest'"));
        });
        let on_disk = || std::fs::read_to_string(&file).expect("the file");
        assert!(on_disk().contains("select 'earlier'"));

        // It can be written again, and nobody edited since: the restart writes it. A query runs.
        std::fs::remove_dir(&blocked).expect("out of the way");
        cx.update(|cx| database.update(cx, |page, _| page.hold_query_for_test()));
        restart_now(cx, window, &app);
        assert!(!cx.has_pending_prompt());
        assert!(on_disk().contains("select 'latest'"), "{}", on_disk());
        cx.read(|cx| {
            assert_eq!(app.read(cx).host_quit_mode(), HostQuitMode::Detach);
        });
    }

    /// A stand-in for the new version: a process that runs until this app calls the handover off
    /// or says GO, which it notes in `told`.
    fn guest(dir: &Path, told: &Path) -> (handover::Started, std::thread::JoinHandle<()>) {
        let wait = "until [ -e \"$0/outcome.json\" ]; do
            if [ -e \"$0/go.json\" ]; then : > \"$1\"; exit; fi; sleep 0.02; done";
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", wait])
            .args([dir, told])
            .spawn()
            .expect("a process");
        let pid = child.id();
        let start_time = handover::process_start_time(pid).expect("its start");
        let reaped = std::thread::spawn(move || {
            let _ = child.wait();
        });
        (handover::Started { pid, start_time }, reaped)
    }

    /// A click hands over once the new version says READY, which takes a while. A panel window
    /// opened meanwhile cannot come along, so the handover is called off and everything stays.
    #[gpui_kit::test]
    fn a_window_opened_before_ready_calls_a_manual_handover_off(cx: &mut TestAppContext) {
        for opens in [true, false] {
            let _state = TestHandover::outgoing();
            let temp = tempfile::tempdir().expect("tempdir");
            let (window, app) = mount(cx, None);
            set_update(cx, &app, Some(B));
            let dir = temp.path().join("channel");
            handover::create_channel(&dir).expect("a channel");
            let told = temp.path().join("told-go");
            let (started, reaped) = guest(&dir, &told);
            cx.update(|cx| {
                app.update(cx, |app, _| {
                    app.handover.channel = Some(dir.clone());
                    app.handover.state = HandoverUiState::Preparing;
                });
            });
            // The app stays interactive while the new version starts.
            let group = opens.then(|| open_panel_window(cx, &app));
            let ready = {
                let (app, dir) = (app.downgrade(), dir.clone());
                cx.update_window(window, |_, window, cx| {
                    window.spawn(cx, async move |cx| {
                        super::super::handover_flow::hand_over_ready(
                            app,
                            cx,
                            dir,
                            Some(started),
                            true,
                            1,
                            Instant::now(),
                            false,
                            None,
                        )
                        .await;
                    })
                })
                .expect("window")
            };
            let done = std::rc::Rc::new(std::cell::Cell::new(false));
            let finished = std::rc::Rc::clone(&done);
            cx.foreground_executor()
                .spawn(async move {
                    ready.await;
                    finished.set(true);
                })
                .detach();
            let since = Instant::now();
            while !done.get() {
                cx.executor().advance_clock(Duration::from_millis(100));
                cx.run_until_parked();
                assert!(since.elapsed() < Duration::from_secs(20), "it never ended");
            }
            reaped.join().expect("the guest ended");
            assert_eq!(
                told.exists(),
                !opens,
                "GO goes only without a panel window: {opens}"
            );
            let Some(group) = group else { continue };
            assert!(!handover::handed_over(), "this app keeps its state");
            let (panel_window, _) = cx
                .read(|cx| app.read(cx).panel_window_for_test(&group))
                .expect("its window stays");
            assert!(cx.update(|cx| cx.windows().contains(&panel_window)));
            // The next click asks, as with any open panel window.
            click(cx, window, &app);
            assert!(cx.has_pending_prompt());
            cx.simulate_prompt_answer("Not now");
            cx.run_until_parked();
        }
    }

    /// Once the last panel window closed, an update hands over live as before.
    #[gpui_kit::test]
    fn after_the_last_panel_window_an_update_hands_over_again(cx: &mut TestAppContext) {
        let _spot = Spot::on(true);
        let _state = TestHandover::outgoing();
        let (window, app) = mount(cx, None);
        let group = open_panel_window(cx, &app);
        set_update(cx, &app, Some(B));
        cx.update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| app.reconcile_prewarm(window, cx));
        })
        .expect("window");
        assert_eq!(launches(cx, &app), 0, "nothing is warmed beside it");

        let (panel_window, view) = cx
            .read(|cx| app.read(cx).panel_window_for_test(&group))
            .expect("its window");
        cx.update_window(panel_window, |_, window, cx| {
            view.update(cx, |view, cx| view.close_active(window, cx));
        })
        .expect("its window");
        cx.run_until_parked();
        assert_eq!(launches(cx, &app), 1, "a guest is warmed again");
        click(cx, window, &app);
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt(), "nothing to ask");
        assert_eq!(ui_state(cx, &app).1, 1, "the click hands over");
        cx.update(|cx| app.update(cx, |app, _| app.retire_prewarm_on_quit()));
    }

    /// The new copy of an update finds a groups file: it opens no window, and writes nothing over
    /// the file, before the old copy is gone.
    #[gpui_kit::test]
    fn a_guest_opens_no_panel_window_before_it_owns_the_state(cx: &mut TestAppContext) {
        use crate::app::panel_windows::PANEL_WINDOWS_FILE_NAME;

        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join(PANEL_WINDOWS_FILE_NAME);
        let mut groups = conn_state::WindowGroups::new(conn_state::MacSeed::random());
        groups
            .open_group(conn_state::RightPanelTab::Device, None)
            .expect("a group");
        std::fs::write(&file, groups.to_json()).expect("written");
        let _state = TestHandover::prewarmed();
        let (window, app) = mount(cx, Some(dir.path().join("session_state.json")));
        cx.run_until_parked();
        let open = |cx: &mut TestAppContext| {
            let windows = cx.read(|cx| app.read(cx).open_panel_windows_for_test());
            assert_eq!(cx.update(|cx| cx.windows().len()), 1 + windows);
            windows
        };
        assert_eq!(open(cx), 0, "a guest shows none");
        take_over(cx, window, &app, None);
        cx.run_until_parked();
        cx.update(|cx| {
            app.update(cx, |app, cx| assert!(app.flush_panel_windows_now(cx)));
        });
        assert_eq!(open(cx), 0, "the old copy still runs");
        assert_eq!(
            std::fs::read_to_string(&file).expect("it"),
            groups.to_json(),
            "nothing is written over what was not read"
        );
        outgoing_gone(cx, &app);
        cx.run_until_parked();
        assert_eq!(open(cx), 1, "now they are its own");
    }

    #[gpui_kit::test]
    fn auto_reload_defers_prewarm_until_the_host_is_observable_or_absent(cx: &mut TestAppContext) {
        use super::super::auto_reload::{HOST_ABSENT_FOR_TEST, host_absent};
        use super::super::handover_flow::{HOST_FOR_TEST, WarmUse};

        let _spot = Spot::on(true);
        let _state = TestHandover::outgoing();
        let (window, app) = mount(cx, None);
        let now = Instant::now();
        set_update(cx, &app, Some(B));
        for (phase, active, idle) in [
            ("warmup requested", true, true),
            ("starting", true, false),
            ("failed", false, false),
            ("running without incarnation", false, false),
        ] {
            HOST_ABSENT_FOR_TEST.set(Some(host_absent(active, idle, 0)));
            reconcile(cx, window, &app, true, now);
            assert_eq!(launches(cx, &app), 0, "{phase}");
            assert!(warm(cx, &app).is_none(), "{phase}");
            assert!(
                cx.update(|cx| app.update(cx, |app, cx| matches!(
                    app.take_usable_prewarm(cx),
                    WarmUse::Cold
                ))),
                "manual update during {phase}"
            );
        }

        let host = cutover::HostIncarnation {
            pid: 7,
            start_time_us: 42,
        };
        HOST_FOR_TEST.set(Some(host));
        reconcile(cx, window, &app, true, now);
        assert_eq!(launches(cx, &app), 1, "no retry backoff");
        let (_, dir) = warm(cx, &app).expect("observable host");
        let offer = handover::read_message::<cutover::Offer>(&dir, cutover::OFFER).expect("offer");
        assert_eq!(offer.cef_host_incarnation, Some(host));
        assert!(offer.pages.is_empty());
        assert!(cx.read(|cx| {
            app.read(cx)
                .handover
                .prewarm
                .as_ref()
                .expect("warm")
                .offered_cef_host
        }));

        // A superseding commit retires the old guest even when the new launch must wait.
        HOST_FOR_TEST.set(None);
        set_update(cx, &app, Some(C));
        reconcile(cx, window, &app, true, now);
        assert!(warm(cx, &app).is_none());
        assert_eq!(launches(cx, &app), 1);
        HOST_ABSENT_FOR_TEST.set(None);
        reconcile(cx, window, &app, true, now);
        assert_eq!(launches(cx, &app), 2);
        let (_, dir) = warm(cx, &app).expect("absent host");
        let offer = handover::read_message::<cutover::Offer>(&dir, cutover::OFFER).expect("offer");
        assert_eq!(offer.cef_host_incarnation, None);
        assert!(!cx.read(|cx| {
            app.read(cx)
                .handover
                .prewarm
                .as_ref()
                .expect("warm")
                .offered_cef_host
        }));
        cx.update(|cx| app.update(cx, |app, _| app.retire_prewarm_on_quit()));
    }

    #[gpui_kit::test]
    fn a_warm_guest_retires_on_a_newer_commit_rollback_expiry_ineligibility_and_quit(
        cx: &mut TestAppContext,
    ) {
        let _spot = Spot::on(true);
        let _state = TestHandover::outgoing();
        let (window, app) = mount(cx, None);
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.handover.planner = Planner::new(Duration::from_secs(60))
            })
        });
        let now = Instant::now();
        set_update(cx, &app, Some(B));
        reconcile(cx, window, &app, true, now);
        let (_, first) = warm(cx, &app).expect("warm B");

        // (a) A newer commit: B retires and C warms.
        set_update(cx, &app, Some(C));
        reconcile(cx, window, &app, true, now);
        assert_eq!(retired(cx, &app), vec![RetireReason::NewerCommit]);
        assert_eq!(warm(cx, &app).map(|(commit, _)| commit).as_deref(), Some(C));
        assert!(!first.exists(), "no guest held it: its channel goes");

        // (b) `check_for_update` is `None`: the bundle rolled back.
        set_update(cx, &app, None);
        reconcile(cx, window, &app, true, now);
        assert_eq!(retired(cx, &app)[1], RetireReason::RolledBack);
        assert_eq!(warm(cx, &app), None);

        // (c) The injected TTL.
        set_update(cx, &app, Some(C));
        reconcile(cx, window, &app, true, now);
        // `warmed_at` is the real start: a minute past it, whatever the test took so far.
        let expired = now + Duration::from_secs(61);
        reconcile(cx, window, &app, true, expired);
        assert_eq!(retired(cx, &app)[2], RetireReason::Expired);

        // (d) Full screen, in the Dock or hidden.
        reconcile(cx, window, &app, true, expired);
        assert!(warm(cx, &app).is_some(), "warmed again");
        reconcile(cx, window, &app, false, expired);
        assert_eq!(retired(cx, &app)[3], RetireReason::Ineligible);

        // (e) Cmd+Q: the guest is told to quit (detached: hosts and tabs live on) and this app
        // shuts down as before.
        reconcile(cx, window, &app, true, expired);
        let (_, dir) = warm(cx, &app).expect("warm");
        let guest = handover::hold_lock(&dir, handover::INCOMING_LOCK).expect("guest lock");
        cx.update(|cx| app.update(cx, |app, _| app.retire_prewarm_on_quit()));
        assert_eq!(retired(cx, &app)[4], RetireReason::Shutdown);
        assert_eq!(
            cutover::read_outcome(&dir).map(|outcome| outcome.kind),
            Some(OutcomeKind::Cancel)
        );
        assert!(
            dir.exists(),
            "the running guest leaves its channel to itself"
        );
        assert_eq!(
            cx.read(|cx| app.read(cx).host_quit_mode),
            crate::runtime_warmup::HostQuitMode::Shutdown
        );
        assert_eq!(
            cx.read(|cx| app.read(cx).available_update.clone()),
            Some(update(C)),
            "retiring never hides the update button"
        );
        drop(guest);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui_kit::test]
    fn a_failed_prewarm_backs_off_without_touching_the_app(cx: &mut TestAppContext) {
        let _spot = Spot::on(false);
        let _state = TestHandover::outgoing();
        let (window, app) = mount(cx, None);
        set_update(cx, &app, Some(B));
        reconcile(cx, window, &app, true, Instant::now());
        cx.run_until_parked();
        assert_eq!(retired(cx, &app), vec![RetireReason::Failed]);
        assert_eq!(warm(cx, &app), None);
        reconcile(cx, window, &app, true, Instant::now());
        assert_eq!(launches(cx, &app), 1, "the next one backs off");
        reconcile(cx, window, &app, true, Instant::now() + Planner::backoff(1));
        assert_eq!(launches(cx, &app), 2, "and starts again after it");
        assert_eq!(ui_state(cx, &app).0, HandoverUiState::Idle);
        assert!(cx.read(|cx| app.read(cx).available_update.is_some()));
        cx.update(|cx| app.update(cx, |app, _| app.retire_prewarm_on_quit()));
    }

    /// A warm guest in a channel of its own, holding its lock as a live guest does, with this
    /// process's identity (which verifies).
    fn live_warm(
        cx: &mut TestAppContext,
        app: &Entity<ConnMacApp>,
        temp: &Path,
        nonce: &str,
        commit: &str,
        ready: bool,
    ) -> (PathBuf, std::fs::File) {
        let dir = handover::channel_dir(temp, 5, nonce);
        handover::create_channel(&dir).expect("channel");
        let lock = handover::hold_lock(&dir, handover::INCOMING_LOCK).expect("guest lock");
        let own = cutover::own_identity();
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.set_prewarm_for_test(dir.clone(), commit, Some(own), ready)
            })
        });
        (dir, lock)
    }

    fn consumed(cx: &mut TestAppContext, app: &Entity<ConnMacApp>) -> usize {
        cx.read(|cx| app.read(cx).handover.prewarm_consumed)
    }

    #[gpui_kit::test]
    fn a_click_revalidates_the_disk_and_the_guest_before_consuming_it(cx: &mut TestAppContext) {
        let _state = TestHandover::outgoing();
        crate::app::session::RELAUNCH_SUCCEEDS.set(false);
        let temp = tempfile::tempdir().expect("tempdir");
        let (running, plist) = bundle(temp.path(), A);
        let (window, app) = mount(cx, None);
        cx.update(|cx| app.update(cx, |app, _| app.set_running_bundle_for_test(Some(running))));
        // The 30 s poll saw B.
        install(&plist, B);
        set_update(cx, &app, Some(B));

        // Within the poll's cache window C was installed: the warm B is stale.
        let (dir, _guest) = live_warm(cx, &app, temp.path(), "c1", B, true);
        install(&plist, C);
        click(cx, window, &app);
        assert_eq!(consumed(cx, &app), 0);
        assert_eq!(retired(cx, &app), vec![RetireReason::NewerCommit]);
        assert_eq!(
            cutover::read_outcome(&dir).map(|outcome| outcome.kind),
            Some(OutcomeKind::Cancel),
            "the stale guest is told to quit"
        );
        assert_eq!(ui_state(cx, &app).1, 1, "a cold handover instead");

        // The bundle rolled back to the running commit: nothing to hand over to.
        let (_, _guest) = live_warm(cx, &app, temp.path(), "c2", B, true);
        install(&plist, A);
        click(cx, window, &app);
        assert_eq!(consumed(cx, &app), 0);
        assert_eq!(retired(cx, &app)[1], RetireReason::RolledBack);
        assert_eq!(cx.read(|cx| app.read(cx).available_update.clone()), None);

        // Not READY yet.
        install(&plist, B);
        set_update(cx, &app, Some(B));
        let (_, _guest) = live_warm(cx, &app, temp.path(), "c3", B, false);
        click(cx, window, &app);
        assert_eq!(retired(cx, &app)[2], RetireReason::Stale);

        // A guest that exited (its lock is free).
        let (_, guest) = live_warm(cx, &app, temp.path(), "c4", B, true);
        drop(guest);
        click(cx, window, &app);
        assert_eq!(retired(cx, &app)[3], RetireReason::Stale);
        assert_eq!(consumed(cx, &app), 0);

        // Still the installed update, READY and the process it was: the click uses it.
        let (dir, _guest) = live_warm(cx, &app, temp.path(), "c5", B, true);
        click(cx, window, &app);
        assert_eq!(consumed(cx, &app), 1);
        cx.read(|cx| {
            let app = app.read(cx);
            assert_eq!(app.handover.state, HandoverUiState::Preparing);
            assert_eq!(app.handover.channel.as_deref(), Some(dir.as_path()));
            assert_eq!(app.handover.handover_nonce, 7, "the offer's nonce");
            assert!(app.handover.prewarm.is_none());
        });
        // The GO itself runs off this test.
        cx.update(|cx| app.update(cx, |app, _| app.handover.task = None));
        crate::app::session::RELAUNCH_SUCCEEDS.set(true);
    }

    #[test]
    fn the_cutover_logs_click_to_done_apart_from_go_to_done() {
        let timings = super::super::handover_flow::done_timings(
            true,
            Duration::from_millis(91),
            Some(Duration::from_millis(84)),
        );
        assert_eq!(
            timings,
            "prewarm_used=true click_to_done_ms=91 go_to_done_ms=84"
        );
        assert_eq!(
            super::super::handover_flow::done_timings(false, Duration::from_millis(2400), None),
            "prewarm_used=false click_to_done_ms=2400 go_to_done_ms=none"
        );
    }

    #[gpui_kit::test]
    fn a_prewarmed_guest_defers_deep_links_and_is_promoted_by_go(cx: &mut TestAppContext) {
        let _state = TestHandover::prewarmed();
        let before = crate::runtime_warmup::requests();
        let (window, app) = mount(cx, None);
        let link = "conn://open?thread=thread-1".to_owned();
        let handled =
            cx.update(|cx| app.update(cx, |app, cx| app.open_deep_link(link.clone(), cx)));
        assert!(!handled, "a pre-warmed guest never activates for a link");
        assert!(!handover::promoted());

        take_over(
            cx,
            window,
            &app,
            Some(Go {
                active: false,
                ..Go::default()
            }),
        );
        assert!(handover::promoted(), "GO makes it a regular app");
        let handled =
            cx.update(|cx| app.update(cx, |app, cx| app.open_deep_link(link.clone(), cx)));
        assert!(!handled, "the old process still runs: still deferred");
        assert_eq!(
            cx.read(|cx| app.read(cx).deferred_deep_links_for_test().len()),
            2
        );
        assert_eq!(
            crate::runtime_warmup::requests(),
            before,
            "Observer only until exclusive"
        );
        outgoing_gone(cx, &app);
        assert_eq!(
            crate::runtime_warmup::requests(),
            before + 1,
            "one exclusive warmup"
        );
        assert!(
            cx.read(|cx| app.read(cx).deferred_deep_links_for_test().is_empty()),
            "handled once it owns the app"
        );
        let handled = cx.update(|cx| app.update(cx, |app, cx| app.open_deep_link(link, cx)));
        assert!(handled);
    }

    fn draft(id: &str, project: &str) -> DraftThreadState {
        DraftThreadState {
            draft_id: id.to_owned(),
            environment_id: "env".to_owned(),
            project_id: project.to_owned(),
            machine: None,
            home: None,
            created_at_ms: 1,
            model_instance_id: None,
            model_slug: None,
            model_options: None,
            runtime_mode: "full-access".to_owned(),
            interaction_mode: "default".to_owned(),
            use_worktree: false,
            branch: None,
            worktree_path: None,
            start_from_origin: false,
            machine_pick: 0,
            scratch_requested: false,
            awaits_fleet: false,
            unproven_project: false,
            launching: false,
            launching_timeline: None,
        }
    }

    fn content(text: &str) -> DraftContent {
        DraftContent {
            text: text.to_owned(),
            attachments: Vec::new(),
        }
    }

    /// What the composer holds: started threads' drafts and new-thread drafts, by id.
    fn composer_drafts(
        cx: &mut TestAppContext,
        app: &Entity<ConnMacApp>,
    ) -> (Vec<String>, Vec<String>) {
        cx.read(|cx| {
            let chat = app.read(cx).chat.read(cx);
            let (mut threads, mut drafts) = (Vec::new(), Vec::new());
            chat.visit_thread_drafts(cx, |id, _, _| threads.push(id.to_owned()));
            chat.visit_drafts(cx, |id, _, _| drafts.push(id.to_owned()));
            threads.sort();
            drafts.sort();
            (threads, drafts)
        })
    }

    #[gpui_kit::test]
    fn go_applies_the_session_and_replaces_the_drafts_authoritatively(cx: &mut TestAppContext) {
        let _state = TestHandover::prewarmed();
        let temp = tempfile::tempdir().expect("tempdir");
        let drafts_path = temp.path().join("drafts.json");
        // What the outgoing app wrote at GO: the new draft it shows and one started thread's
        // draft; `draft-sent` was sent and `thread-stale`'s draft discarded since the pre-warm.
        let mut book = DraftBook::default();
        book.park(draft("draft-new", "project-new"));
        book.map("env:project-new", "draft-new");
        let contents =
            std::collections::HashMap::from([("draft-new".to_owned(), content("ship it"))]);
        let saved = book
            .capture(
                None,
                &contents,
                vec![("thread-keep".to_owned(), content("kept"))],
            )
            .to_json()
            .expect("json");
        std::fs::write(&drafts_path, saved).expect("drafts");

        let (window, app) = mount(cx, Some(temp.path().join("session_state.json")));
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_drafts_path_for_test(drafts_path.clone());
                // What the pre-warmed copy loaded minutes ago.
                app.layout.sidebar_open = true;
                app.layout.selected_project_id = Some("project-stale".to_owned());
                app.drafts.park(draft("draft-sent", "project-old"));
                app.chat.update(cx, |chat, cx| {
                    chat.restore_draft("draft-sent", content("sent already"), cx);
                    chat.restore_thread_draft("thread-stale", content("discarded"), cx);
                });
            });
        });
        let go = Go {
            session: Some(SessionState {
                sidebar_open: Some(false),
                selected_project_id: Some("project-new".to_owned()),
                ..SessionState::default()
            }),
            open_draft_id: Some("draft-new".to_owned()),
            ..Go::default()
        };
        take_over(cx, window, &app, Some(go));
        cx.read(|cx| {
            let app = app.read(cx);
            assert!(!app.layout.sidebar_open, "GO's sidebar");
            assert_eq!(app.layout.selected_thread_id, None);
            assert_eq!(
                app.draft.as_ref().map(|draft| draft.draft_id.as_str()),
                Some("draft-new"),
                "it switched to the outgoing app's new-thread draft"
            );
            assert_eq!(
                app.layout.selected_project_id.as_deref(),
                Some("project-new")
            );
            assert!(
                app.drafts.get("draft-sent").is_none(),
                "a sent draft is gone"
            );
        });
        let (threads, drafts) = composer_drafts(cx, &app);
        assert_eq!(
            threads,
            vec!["thread-keep".to_owned()],
            "no stale draft merged back"
        );
        assert!(!drafts.contains(&"draft-sent".to_owned()));
        assert!(drafts.contains(&"draft-new".to_owned()));
    }

    /// A pre-warmed guest whose outgoing app died before GO, with `installed` on disk where
    /// it runs `B` from, and a saved session the old process wrote. Returns the app, its
    /// channel and the saved session.
    fn crashed_outgoing(
        cx: &mut TestAppContext,
        temp: &Path,
        installed: &str,
    ) -> (Entity<ConnMacApp>, PathBuf, PathBuf, SessionState) {
        let session_path = temp.join("session_state.json");
        let on_disk = SessionState {
            sidebar_open: Some(false),
            selected_project_id: Some("project-disk".to_owned()),
            ..SessionState::default()
        };
        std::fs::write(
            &session_path,
            serde_json::to_string(&on_disk).expect("json"),
        )
        .expect("session");
        let (running, plist) = bundle(temp, B);
        install(&plist, installed);
        let (window, app) = mount(cx, Some(session_path.clone()));
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.set_running_bundle_for_test(Some(running));
                app.layout.sidebar_open = true;
                app.layout.selected_project_id = Some("project-stale".to_owned());
            })
        });
        // Nothing holds the old process's lock.
        let dir = handover::channel_dir(temp, 6, "d1");
        handover::create_channel(&dir).expect("channel");
        let left = cx
            .update_window(window, |_, window, cx| {
                app.update(cx, |app, cx| app.guest_left_alone(&dir, window, cx))
            })
            .expect("window");
        assert!(left);
        cx.run_until_parked();
        (app, dir, session_path, on_disk)
    }

    /// The installed bundle rolled back (or was superseded) since the pre-warm: the guest
    /// refuses to take over and quits, detached, having written nothing.
    #[gpui_kit::test]
    fn a_prewarmed_guest_refuses_a_crash_takeover_once_its_build_is_gone(cx: &mut TestAppContext) {
        let _state = TestHandover::prewarmed();
        let temp = tempfile::tempdir().expect("tempdir");
        let (app, dir, session_path, on_disk) = crashed_outgoing(cx, temp.path(), A);
        assert!(handover::waiting(), "it never took over");
        assert!(!handover::promoted());
        assert!(!cutover::outcome_exists(&dir));
        assert_eq!(
            cx.read(|cx| app.read(cx).host_quit_mode),
            crate::runtime_warmup::HostQuitMode::Detach
        );
        assert_eq!(SessionState::load_from(&session_path), on_disk);
    }

    /// Its own build is still installed: it reloads what the old process wrote last, before
    /// writing anything, and takes over.
    #[gpui_kit::test]
    fn a_prewarmed_guest_reloads_the_disk_state_before_a_crash_takeover(cx: &mut TestAppContext) {
        let _state = TestHandover::prewarmed();
        let temp = tempfile::tempdir().expect("tempdir");
        let (app, dir, _, _) = crashed_outgoing(cx, temp.path(), B);
        assert!(!handover::waiting(), "it took over");
        assert!(handover::promoted());
        assert_eq!(
            cutover::read_outcome(&dir).map(|outcome| outcome.kind),
            Some(OutcomeKind::CutoverComplete)
        );
        cx.read(|cx| {
            let app = app.read(cx);
            assert!(!app.layout.sidebar_open, "the disk's sidebar");
            assert_eq!(
                app.layout.selected_project_id.as_deref(),
                Some("project-disk")
            );
        });
    }
}
