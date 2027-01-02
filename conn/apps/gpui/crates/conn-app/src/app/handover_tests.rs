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

pub(super) fn mount(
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
    fn promote(&self) -> Result<(), conn_panel_browser::handover_observer::ObserveError> {
        Ok(())
    }
    fn replay(
        &self,
        _input: &conn_panel_browser::handover_queue::QueuedInput,
        _replay: conn_panel_browser::handover_observer::ReplayId,
    ) -> Result<(), String> {
        Ok(())
    }
    fn is_open(&self) -> bool {
        true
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
    fn connect_read_only(
        &self,
    ) -> Result<
        conn_web::ipc::ProcessIncarnation,
        conn_panel_browser::handover_observer::ObserverFallback,
    > {
        Ok(FAKE_HOST)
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

// ---- Panel windows --------------------------------------------------------------------------

/// Two copies of the app in one test, one after the other: the outgoing one with panel windows,
/// and the new one that takes them over through the files of a real channel.
mod windows {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use conn_panel_browser::handover_observer::{
        ObserveError, ObservedPage, ObserverFallback, ObserverHost, ObserverSession, PageId,
        ReplayId,
    };
    use conn_panel_browser::handover_queue::{self, QueuedInput};
    use conn_state::{RightPanelTab, WindowGroupId, WindowGroups, WindowPanelId};
    use gpui_kit::test::TestEventExt as _;

    use super::super::handover_flow::{GoSent, HOST_FOR_TEST};
    use super::super::panel_windows::PANEL_WINDOWS_FILE_NAME;
    use super::*;
    use crate::handover::cutover::{
        self, HandoverPageBinding, HostIncarnation, Offer, OutcomeKind, PageOwner,
    };
    use crate::handover::{
        Foreground, Frame, ObserverReport, Placed, TEST_FOREGROUND, TEST_WINDOWS,
    };
    use crate::panels::header::WindowTarget;
    use crate::panels::window::PanelWindow;

    const HOST: conn_web::ipc::ProcessIncarnation = conn_web::ipc::ProcessIncarnation {
        pid: 4,
        start_time_us: 44,
    };

    /// The main window's number and frame.
    const MAIN: (i64, Frame) = (
        70,
        Frame {
            x: 0.0,
            y: 30.0,
            width: 1280.0,
            height: 800.0,
        },
    );

    fn frame(x: f64) -> Frame {
        Frame::new(x, 40.0, 900.0, 600.0).expect("a frame")
    }

    /// The browser host both copies use.
    #[derive(Default)]
    struct Browser {
        /// Every input a page took, in order.
        applied: Mutex<Vec<(u64, u64)>>,
        promoted: Mutex<Vec<u64>>,
        /// The pages with a rendered frame.
        painted: Mutex<Vec<u64>>,
        refuses: Option<u64>,
    }

    struct BrowserHost(Arc<Browser>);
    struct BrowserPage(u64, Arc<Browser>);

    impl ObserverHost for BrowserHost {
        fn connect_read_only(&self) -> Result<conn_web::ipc::ProcessIncarnation, ObserverFallback> {
            Ok(HOST)
        }
        fn observe(
            &self,
            _expected: conn_web::ipc::ProcessIncarnation,
            page: PageId,
        ) -> Result<Box<dyn ObservedPage>, ObserveError> {
            Ok(Box::new(BrowserPage(page.0, Arc::clone(&self.0))))
        }
        fn end_read_only_for_commit(&self) -> Result<(), String> {
            Ok(())
        }
    }

    impl ObservedPage for BrowserPage {
        fn latest_frame(&self) -> Option<conn_web::FrameSnapshot> {
            let painted = self.1.painted.lock().expect("painted");
            painted.contains(&self.0).then(|| conn_web::FrameSnapshot {
                generation: 2,
                width: 2,
                height: 2,
                bgra: vec![255; 16],
            })
        }
        fn promote(&self) -> Result<(), ObserveError> {
            if self.1.refuses == Some(self.0) {
                return Err(ObserveError::Failed("Timeout".into()));
            }
            self.1.promoted.lock().expect("promoted").push(self.0);
            Ok(())
        }
        fn replay(&self, _input: &QueuedInput, replay: ReplayId) -> Result<(), String> {
            let mut applied = self.1.applied.lock().expect("applied");
            applied.push((self.0, replay.seq));
            Ok(())
        }
        fn is_open(&self) -> bool {
            true
        }
        fn finalize(&self, _nonce: u64) -> Result<(), String> {
            Ok(())
        }
        fn into_host_view(self: Box<Self>) -> Option<conn_web::host_runtime::HostView> {
            None
        }
    }

    /// One copy of the app.
    struct Copy<'a> {
        cx: &'a mut TestAppContext,
        main: AnyWindowHandle,
        app: Entity<ConnMacApp>,
        _state: TestHandover,
    }

    type Window = (AnyWindowHandle, Entity<PanelWindow>);

    impl<'a> Copy<'a> {
        /// The outgoing app, saving in `dir`, with its main window on screen.
        fn outgoing(cx: &'a mut TestAppContext, dir: &Path) -> Self {
            let state = TestHandover::outgoing();
            let (main, app) = mount(cx, Some(dir.join("session_state.json")));
            let copy = Self {
                cx,
                main,
                app,
                _state: state,
            };
            copy.place(main, Some(MAIN));
            copy
        }

        /// The new copy, which took the offer in `channel`.
        fn incoming(cx: &'a mut TestAppContext, dir: &Path, channel: &Path) -> Self {
            let state = TestHandover::incoming();
            let (main, app) = mount(cx, Some(dir.join("session_state.json")));
            let mut copy = Self {
                cx,
                main,
                app,
                _state: state,
            };
            let offer: Offer = handover::read_message(channel, cutover::OFFER).expect("offer");
            copy.update(|app, _, cx| app.take_offer(offer, channel, cx));
            copy.draw();
            copy
        }

        fn update<R>(
            &mut self,
            change: impl FnOnce(
                &mut ConnMacApp,
                &mut gpui_kit::Window,
                &mut gpui_kit::Context<'_, ConnMacApp>,
            ) -> R,
        ) -> R {
            let app = self.app.clone();
            let changed = self
                .cx
                .update_window(self.main, |_, window, cx| {
                    app.update(cx, |app, cx| change(app, window, cx))
                })
                .expect("the main window");
            self.cx.run_until_parked();
            changed
        }

        fn read<R>(&mut self, read: impl FnOnce(&ConnMacApp, &gpui_kit::App) -> R) -> R {
            let app = self.app.clone();
            self.cx.read(|cx| read(app.read(cx), cx))
        }

        /// Draws every panel window, which makes the page of the panel it shows.
        fn draw(&mut self) {
            for (_, (window, _)) in self.windows() {
                self.cx
                    .update_window(window, |_, window, cx| window.draw(cx).clear(cx))
                    .expect("a panel window");
            }
            self.cx.run_until_parked();
        }

        /// The groups with a window, the last used first.
        fn windows(&mut self) -> Vec<(WindowGroupId, Window)> {
            self.read(|app, cx| {
                let groups = app.panel_groups_for_test();
                let groups = groups.read(cx).get().groups();
                groups
                    .iter()
                    .filter_map(|group| {
                        Some((group.id().clone(), app.panel_window_for_test(group.id())?))
                    })
                    .collect()
            })
        }

        fn window(&mut self, group: &WindowGroupId) -> Window {
            self.read(|app, _| app.panel_window_for_test(group))
                .expect("its window")
        }

        /// How many windows the app has, the main one included.
        fn window_count(&mut self) -> usize {
            self.cx.update(|cx| cx.windows().len())
        }

        fn place(&self, window: AnyWindowHandle, spot: Option<(i64, Frame)>) {
            TEST_WINDOWS.with_borrow_mut(|windows| {
                windows.spots.insert(window.window_id(), spot);
            });
        }

        /// Opens a Browser in a window of its own at `spot`, whose page is `page`.
        fn open(&mut self, page: u64, spot: (i64, Frame)) -> (WindowGroupId, WindowPanelId) {
            self.update(|app, _, cx| {
                app.open_in_window(RightPanelTab::Browser, &WindowTarget::New, cx);
            });
            let (group, (window, _)) = self.windows().remove(0);
            self.place(window, Some(spot));
            let panel = self.show_page(&group, page);
            (group, panel)
        }

        /// Adds a Browser tab to `group`, whose page is `page`.
        fn add(&mut self, group: &WindowGroupId, page: u64) -> WindowPanelId {
            let target = WindowTarget::Group(group.clone());
            self.update(|app, _, cx| app.open_in_window(RightPanelTab::Browser, &target, cx));
            self.show_page(group, page)
        }

        /// The panel `group` shows now has `page` in the browser host.
        fn show_page(&mut self, group: &WindowGroupId, page: u64) -> WindowPanelId {
            self.draw();
            let (_, view) = self.window(group);
            let panel = self
                .groups()
                .group(group)
                .expect("a group")
                .active()
                .id()
                .clone();
            let browser = self
                .cx
                .read(|cx| view.read(cx).browser_for_test(&panel))
                .expect("its page");
            self.cx.update(|cx| {
                browser.update(cx, |browser, _| {
                    browser.set_page_for_test(Some(PageId(page)))
                });
            });
            panel
        }

        fn groups(&mut self) -> WindowGroups {
            self.read(|app, cx| app.panel_groups_for_test().read(cx).get().clone())
        }

        /// The page of every panel, window by window.
        fn pages(&mut self) -> Vec<(WindowPanelId, u64)> {
            let windows = self.windows();
            self.cx.read(|cx| {
                let pages = windows
                    .iter()
                    .map(|(_, (_, view))| view.read(cx).page_ids_for_test(cx));
                pages.flatten().collect()
            })
        }

        /// How many addresses the Browsers of all windows loaded.
        fn loads(&mut self) -> usize {
            let panels: Vec<_> = self.pages();
            let windows = self.windows();
            self.cx.read(|cx| {
                let mut loads = 0;
                for (panel, _) in &panels {
                    for (_, (_, view)) in &windows {
                        let browser = view.read(cx).browser_for_test(panel);
                        loads += browser.map_or(0, |browser| browser.read(cx).loads_for_test());
                    }
                }
                loads
            })
        }

        /// Writes the offer, as a click or a pre-warm does before the launch.
        fn offer(&mut self, channel: &Path) {
            let (offer, _) = self.update(|app, _, cx| app.current_offer(7, cx));
            handover::write_message(channel, cutover::OFFER, &offer).expect("offer");
        }

        /// READY came: prepares and sends GO.
        fn go(&mut self, channel: &Path) -> Go {
            self.update(|app, window, cx| {
                app.handover.handover_nonce = 7;
                let pages = app.prepare_go(channel, window, cx).expect("prepared");
                let sent = app.send_go(std::process::id(), channel, &pages, window, cx);
                assert!(matches!(sent, GoSent::Sent(_)), "GO goes");
            });
            handover::read_message(channel, handover::GO).expect("GO")
        }

        /// Observes `browser`, as once this copy connected to it.
        fn observe(&mut self, browser: &Arc<Browser>) {
            let host = Arc::new(BrowserHost(Arc::clone(browser)));
            let session = ObserverSession::open(host, HOST, &[]).expect("observed");
            self.update(|app, _, _| app.set_handover_observer_for_test(session, None));
        }

        fn reveal(&mut self, go: &Go, channel: &Path) {
            self.update(|app, window, cx| app.reveal_go(go, channel, window, cx));
        }

        /// Commits, with an outgoing app that is quiesced and exits.
        fn commit(&mut self, channel: &Path) {
            let quiesced = handover::Pid { pid: 1 };
            handover::write_message(channel, cutover::OUTGOING_QUIESCED, &quiesced)
                .expect("quiesced");
            self.update(|app, _, cx| app.commit_go(channel, cx));
            self.wait(Duration::from_millis(200));
        }

        fn wait(&mut self, time: Duration) {
            self.cx.executor().advance_clock(time);
            self.cx.run_until_parked();
        }

        /// What `window` was told, in order.
        fn told(&self, window: AnyWindowHandle) -> Vec<Placed> {
            TEST_WINDOWS.with_borrow(|windows| {
                let told = windows.placed.iter();
                told.filter(|(id, _)| *id == window.window_id())
                    .map(|(_, placed)| *placed)
                    .collect()
            })
        }
    }

    /// A folder for the state and a channel in it.
    struct World {
        temp: tempfile::TempDir,
        channel: PathBuf,
    }

    impl World {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("tempdir");
            let channel = handover::channel_dir(temp.path(), 5, "a1");
            handover::create_channel(&channel).expect("a channel");
            HOST_FOR_TEST.set(Some(HostIncarnation::from_web(HOST)));
            Self { temp, channel }
        }

        fn dir(&self) -> &Path {
            self.temp.path()
        }

        fn file(&self) -> PathBuf {
            self.dir().join(PANEL_WINDOWS_FILE_NAME)
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            handover_queue::give_up();
            HOST_FOR_TEST.set(None);
            TEST_FOREGROUND.set(None);
        }
    }

    /// The app is the active one, or another app is in front.
    fn in_front(active: bool) {
        TEST_WINDOWS.with_borrow_mut(|windows| windows.active = active);
        TEST_FOREGROUND.set(Some(Foreground {
            frontmost_pid: Some(if active { std::process::id() } else { 999 }),
            on_active_space: Some(true),
        }));
    }

    fn placed(go: &Go) -> HashMap<WindowGroupId, (i64, Frame)> {
        let windows = &go.group_windows.as_ref().expect("the windows").windows;
        windows
            .iter()
            .map(|window| (window.group.clone(), (window.below, window.frame)))
            .collect()
    }

    /// Two windows on two displays, one with two tabs: the new copy has the same groups, panels,
    /// order, active tabs and frames, every panel has the page it had, and no page loads again.
    #[gpui_kit::test]
    fn panel_windows_hand_over_with_their_pages(
        old_cx: &mut TestAppContext,
        new_cx: &mut TestAppContext,
    ) {
        let world = World::new();
        let mut old = Copy::outgoing(old_cx, world.dir());
        let (first, _) = old.open(11, (81, frame(100.0)));
        let (second, hidden) = old.open(21, (82, frame(-1500.0)));
        let shown = old.add(&second, 22);
        let (groups, pages) = (old.groups(), old.pages());
        assert_eq!(pages.len(), 3);
        old.offer(&world.channel);
        let go = old.go(&world.channel);
        assert_eq!(go.frame, Some(MAIN.1));
        let of = |panel: &WindowPanelId| {
            let owner = PageOwner::WindowPanel {
                panel: panel.clone(),
                owner_key: panel.as_str().to_owned(),
            };
            let binding = go.pages.iter().find(|binding| binding.owner == owner);
            binding.map(|binding| (binding.page, binding.visible))
        };
        assert_eq!(of(&hidden), Some((21, false)), "named by its panel");
        assert_eq!(of(&shown), Some((22, true)));
        drop(old);

        let browser = Arc::new(Browser::default());
        let mut new = Copy::incoming(new_cx, world.dir(), &world.channel);
        assert_eq!(new.window_count(), 3, "one window for each group");
        assert_eq!(new.pages(), [], "a guest makes no page");
        let (second_window, _) = new.window(&second);
        assert_eq!(
            new.told(second_window),
            [Placed::Concealed(frame(-1500.0), 82)],
            "concealed, under its counterpart, on its display"
        );
        new.observe(&browser);
        new.reveal(&go, &world.channel);
        new.commit(&world.channel);
        assert_eq!(
            *browser.promoted.lock().expect("promoted"),
            go.page_ids(),
            "one commit for every window"
        );
        new.draw();
        new.wait(Duration::from_millis(100));

        assert_eq!(new.window_count(), 3, "no window opened twice");
        let now = new.groups();
        assert_eq!(now.seed(), groups.seed());
        let shape = |groups: &WindowGroups| {
            let shape = groups.groups().iter().map(|group| {
                let panels: Vec<_> = group.panels().iter().map(|p| p.id().clone()).collect();
                (group.id().clone(), panels, group.active().id().clone())
            });
            shape.collect::<Vec<_>>()
        };
        assert_eq!(shape(&now), shape(&groups), "ids, order and active tabs");
        for (group, below, at) in [(&first, 81, frame(100.0)), (&second, 82, frame(-1500.0))] {
            let (window, _) = new.window(group);
            assert_eq!(
                new.told(window)[1..],
                [Placed::Under(below), Placed::TookOver(Some(at), false)],
                "it takes its counterpart's place in the order of windows"
            );
        }
        assert_eq!(
            new.pages(),
            pages,
            "each panel has its page, the hidden one too"
        );
        assert_eq!(new.loads(), 0, "no page navigates");
        assert!(new.read(|app, _| app.panel_windows.released.is_empty()));
        // The groups are this copy's to save now.
        new.wait(Duration::from_secs(1));
        let saved = std::fs::read_to_string(world.file()).expect("the groups");
        let saved = WindowGroups::from_json(&saved).expect("readable");
        assert_eq!(shape(&saved), shape(&groups));
    }

    /// Between READY and GO a window opens, one closes and one moves with another tab in front: the
    /// new copy has what is there at GO. A page whose panel it does not know shows nowhere.
    #[gpui_kit::test]
    fn a_window_changed_after_ready_hands_over_as_it_is(
        old_cx: &mut TestAppContext,
        new_cx: &mut TestAppContext,
    ) {
        let world = World::new();
        let mut old = Copy::outgoing(old_cx, world.dir());
        let (closes, _) = old.open(11, (81, frame(100.0)));
        let (moves, first_tab) = old.open(21, (82, frame(200.0)));
        old.add(&moves, 22);
        old.offer(&world.channel);
        // Kept: READY was said on these.
        let offer = std::fs::read(world.channel.join(cutover::OFFER)).expect("the offer");

        let (window, view) = old.window(&closes);
        old.cx
            .update_window(window, |_, window, cx| {
                view.update(cx, |view, cx| view.close_active(window, cx));
            })
            .expect("its window");
        let (window, _) = old.window(&moves);
        old.place(window, Some((82, frame(-900.0))));
        let groups = old.read(|app, _| app.panel_groups_for_test());
        old.cx.update(|cx| {
            groups.update(cx, |groups, cx| {
                groups.change(cx, |groups| assert!(groups.select(&first_tab)));
            });
        });
        let (opened, _) = old.open(31, (83, frame(300.0)));
        let (groups, pages) = (old.groups(), old.pages());
        let mut go = old.go(&world.channel);
        assert_eq!(
            placed(&go),
            HashMap::from([
                (moves.clone(), (82, frame(-900.0))),
                (opened.clone(), (83, frame(300.0))),
            ])
        );
        drop(old);
        std::fs::write(world.channel.join(cutover::OFFER), offer).expect("the offer");

        go.pages.push(HandoverPageBinding {
            owner: PageOwner::WindowPanel {
                panel: WindowPanelId::random(),
                owner_key: "panel-of-nobody".to_owned(),
            },
            page: 99,
            focused: true,
            visible: true,
            typed: false,
        });
        handover::write_message(&world.channel, handover::GO, &go).expect("GO");
        let mut new = Copy::incoming(new_cx, world.dir(), &world.channel);
        assert!(
            new.read(|app, _| app.panel_window_for_test(&closes))
                .is_some()
        );
        new.observe(&Arc::default());
        new.reveal(&go, &world.channel);
        assert_eq!(new.window_count(), 3, "one closed and one opened");
        assert!(
            new.read(|app, _| app.panel_window_for_test(&closes))
                .is_none()
        );
        let (window, _) = new.window(&moves);
        assert_eq!(
            new.told(window).last(),
            Some(&Placed::TookOver(Some(frame(-900.0)), false))
        );
        let (window, _) = new.window(&opened);
        assert_eq!(
            new.told(window),
            [
                Placed::Concealed(frame(300.0), 83),
                Placed::Under(83),
                Placed::TookOver(Some(frame(300.0)), false)
            ],
            "it opens under its counterpart too"
        );
        new.commit(&world.channel);
        new.draw();
        new.wait(Duration::from_millis(100));
        let active = |groups: &WindowGroups| {
            let groups = groups.groups().iter();
            let active = groups.map(|group| (group.id().clone(), group.active().id().clone()));
            active.collect::<Vec<_>>()
        };
        assert_eq!(active(&new.groups()), active(&groups));
        assert_eq!(
            new.pages(),
            pages,
            "the page of another tab, and of no other window"
        );
        assert_eq!(new.loads(), 0);
        assert_eq!(new.read(|app, _| app.panel_windows.released.clone()), [99]);
        let elsewhere = new.read(|app, cx| app.right_panel.read(cx).handover_pages(cx).len());
        assert_eq!(elsewhere, 0, "the right panel shows none of them");
    }

    /// An outgoing app from before this sends no groups: none were open, whatever a file says. This
    /// Mac keeps its seed.
    #[gpui_kit::test]
    fn go_without_groups_from_an_older_copy_opens_no_window(cx: &mut TestAppContext) {
        let world = World::new();
        let mut saved = WindowGroups::new(conn_state::MacSeed::random());
        saved
            .open_group(RightPanelTab::Device, None)
            .expect("a group");
        std::fs::write(world.file(), saved.to_json()).expect("the file");
        let offer = r#"{"outgoing":{"pid":5,"start_time":6},"handover_nonce":7,"pages":[]}"#;
        std::fs::write(world.channel.join(cutover::OFFER), offer).expect("the offer");
        let go: Go = serde_json::from_str(r#"{"active":false}"#).expect("GO");
        handover::write_message(&world.channel, handover::GO, &go).expect("GO");
        let mut new = Copy::incoming(cx, world.dir(), &world.channel);
        new.reveal(&go, &world.channel);
        new.commit(&world.channel);
        assert!(!handover::outgoing_alive(), "it took over");
        assert_eq!(new.window_count(), 1);
        let groups = new.groups();
        assert!(groups.groups().is_empty());
        assert_eq!(groups.seed(), saved.seed());
    }

    /// READY waits for a rendered frame of the visible page of every window and the right panel,
    /// not for the first one. A page that no window shows is not waited for.
    #[gpui_kit::test]
    fn ready_waits_for_the_visible_page_of_every_window(
        old_cx: &mut TestAppContext,
        new_cx: &mut TestAppContext,
    ) {
        let world = World::new();
        let mut old = Copy::outgoing(old_cx, world.dir());
        let (first, first_panel) = old.open(11, (81, frame(100.0)));
        let (second, _) = old.open(21, (82, frame(200.0)));
        old.add(&second, 22);
        old.offer(&world.channel);
        drop(old);
        let mut offer: Offer =
            handover::read_message(&world.channel, cutover::OFFER).expect("the offer");
        offer.pages.insert(
            0,
            HandoverPageBinding {
                owner: PageOwner::BrowserTab { tab: 1 },
                page: 5,
                focused: false,
                visible: true,
                typed: false,
            },
        );
        handover::write_message(&world.channel, cutover::OFFER, &offer).expect("the offer");

        let mut new = Copy::incoming(new_cx, world.dir(), &world.channel);
        let browser = Arc::new(Browser::default());
        let visible = cutover::visible_pages(&offer.pages);
        assert_eq!(
            visible
                .iter()
                .map(|(_, page)| *page)
                .collect::<Vec<_>>()
                .len(),
            3
        );
        new.update(|app, _, _| {
            app.handover.observed = visible;
            app.handover.observer_pending = true;
        });
        let settled = |new: &mut Copy<'_>| new.read(|app, cx| app.observer_settled(cx));
        assert_eq!(settled(&mut new), None, "it still connects");
        let host = Arc::new(BrowserHost(Arc::clone(&browser)));
        let pages = [5, 11, 22].map(PageId);
        let session = ObserverSession::open(host, HOST, &pages).expect("observed");
        new.update(|app, _, cx| {
            app.set_handover_observer_for_test(session, None);
            app.paint_observed_for_test(cx);
        });
        for page in [5, 22, 11] {
            assert_eq!(settled(&mut new), None, "waits for page {page}");
            browser.painted.lock().expect("painted").push(page);
            new.wait(Duration::from_millis(70));
        }
        assert_eq!(settled(&mut new), Some(ObserverReport::Painted));
        let (_, view) = new.window(&first);
        new.cx.read(|cx| {
            let view = view.read(cx);
            assert!(view.paints(&first_panel, 11));
            assert!(
                !view.paints(&first_panel, 22),
                "never another window's page"
            );
        });
        // A frame that does not come within the limit is not waited for longer.
        new.update(|app, _, cx| {
            let place = cutover::PagePlace::Window(WindowPanelId::random());
            app.handover.observed.push((place, 44));
            assert_eq!(app.observer_settled(cx), None);
            app.stop_waiting_for_frames(cx);
            assert_eq!(app.handover.observed.len(), 3, "the others go on painting");
        });
    }

    /// The panel window that had the keyboard has it afterwards, and its page every key typed
    /// during the change, once and in order. The main window does not become the front one.
    #[gpui_kit::test]
    fn the_group_window_with_the_keyboard_keeps_it(
        old_cx: &mut TestAppContext,
        new_cx: &mut TestAppContext,
    ) {
        for active in [true, false] {
            let world = World::new();
            let mut old = Copy::outgoing(old_cx, world.dir());
            let (other, _) = old.open(11, (81, frame(100.0)));
            let (typing, panel) = old.open(21, (82, frame(200.0)));
            let (window, view) = old.window(&typing);
            old.cx
                .update_window(window, |_, window, cx| {
                    window.activate_window();
                    let page = view.read(cx).browser_for_test(&panel).expect("its page");
                    page.update(cx, |page, cx| page.focus_page(window, cx));
                })
                .expect("its window");
            old.cx.run_until_parked();
            old.offer(&world.channel);
            in_front(active);
            let go = old.go(&world.channel);
            assert_eq!(go.active, active, "never another app's foreground");
            assert_eq!(go.key_group(), Some(&typing));
            // Typed into the old window after its pages were sealed.
            let key = gpui_kit::Keystroke::parse("a").expect("a key");
            assert!(handover_queue::capture_keystroke(PageId(21), &key, false));
            drop(old);

            let mut new = Copy::incoming(new_cx, world.dir(), &world.channel);
            let browser = Arc::new(Browser::default());
            new.observe(&browser);
            in_front(active);
            new.reveal(&go, &world.channel);
            let (window, view) = new.window(&typing);
            let (other, _) = new.window(&other);
            let took_over = |new: &Copy<'_>, window| match new.told(window).last() {
                Some(Placed::TookOver(_, activate)) => *activate,
                told => panic!("{told:?}"),
            };
            assert_eq!(took_over(&new, window), active, "the one with the keyboard");
            assert!(!took_over(&new, other) && !took_over(&new, new.main));
            // Typed into the new window before it owns the page.
            let press = |new: &mut Copy<'_>| {
                new.cx
                    .update_window(window, |_, window, cx| {
                        window.draw(cx).clear(cx);
                        assert!(view.read(cx).stand_in_focused_for_test(window));
                        window.key_up("b", cx);
                    })
                    .expect("its window");
            };
            press(&mut new);
            assert_eq!(
                *browser.applied.lock().expect("applied"),
                [],
                "not yet its own"
            );
            // The outgoing app is slow to exit: what is typed until then is kept, too.
            let exiting = handover::hold_lock(&world.channel, handover::OUTGOING_LOCK)
                .expect("the outgoing app's lock");
            new.commit(&world.channel);
            assert!(handover::outgoing_alive() && !handover::waiting());
            assert_eq!(
                *browser.applied.lock().expect("applied"),
                [(21, 1), (21, 2)],
                "both keys once, to the page of the window that had them"
            );
            press(&mut new);
            new.wait(Duration::from_millis(50));
            assert!(handover::outgoing_alive());
            assert_eq!(
                *browser.applied.lock().expect("applied"),
                [(21, 1), (21, 2), (21, 3)],
                "as it comes, though the outgoing app is still there"
            );
            handover::release_lock(exiting);
            new.wait(Duration::from_millis(100));
            assert!(!handover::outgoing_alive());
            assert_eq!(browser.applied.lock().expect("applied").len(), 3, "once");
            let focused = new
                .cx
                .update_window(window, |_, window, cx| {
                    let page = view.read(cx).browser_for_test(&panel).expect("its page");
                    page.read(cx).page_has_keyboard(window)
                })
                .expect("its window");
            assert!(focused, "the page has the window's keyboard");
        }
    }

    /// The user went to another app after GO: no window of the new copy activates.
    #[gpui_kit::test]
    fn no_window_activates_over_another_app(
        old_cx: &mut TestAppContext,
        new_cx: &mut TestAppContext,
    ) {
        let world = World::new();
        let mut old = Copy::outgoing(old_cx, world.dir());
        let (group, _) = old.open(11, (81, frame(100.0)));
        let (window, _) = old.window(&group);
        old.cx
            .update_window(window, |_, window, _| window.activate_window())
            .expect("its window");
        old.cx.run_until_parked();
        old.offer(&world.channel);
        in_front(true);
        let go = old.go(&world.channel);
        assert!(go.active);
        drop(old);

        let mut new = Copy::incoming(new_cx, world.dir(), &world.channel);
        new.observe(&Arc::default());
        in_front(false);
        new.reveal(&go, &world.channel);
        new.commit(&world.channel);
        assert!(!handover::outgoing_alive(), "it took over all the same");
        TEST_WINDOWS.with_borrow(|windows| {
            for (window, placed) in &windows.placed {
                assert!(
                    !matches!(placed, Placed::Activated | Placed::TookOver(_, true)),
                    "{window:?} {placed:?}"
                );
            }
        });
        let key = new.update(|app, _, cx| app.key_group(cx));
        assert_eq!(key, None);
    }

    /// One page of a window cannot be promoted: the new copy writes nothing, hides its windows and
    /// quits without the host. The old one has every window and page, takes clicks and saves.
    #[gpui_kit::test]
    fn a_cancelled_handover_keeps_every_window(
        old_cx: &mut TestAppContext,
        new_cx: &mut TestAppContext,
    ) {
        let world = World::new();
        let mut old = Copy::outgoing(old_cx, world.dir());
        let (first, _) = old.open(11, (81, frame(100.0)));
        let (second, _) = old.open(21, (82, frame(200.0)));
        old.offer(&world.channel);
        let pages = old.pages();
        let go = old.go(&world.channel);
        assert_eq!(
            TEST_WINDOWS.with_borrow(|windows| windows.clicks),
            Some(false)
        );
        assert!(
            !handover::saves_allowed(),
            "the old copy writes nothing after GO"
        );
        let saved = std::fs::read_to_string(world.file()).expect("the groups");
        let Copy {
            cx,
            main,
            app,
            _state,
        } = old;
        drop(_state);

        let browser = Arc::new(Browser {
            refuses: Some(21),
            ..Browser::default()
        });
        let mut new = Copy::incoming(new_cx, world.dir(), &world.channel);
        new.observe(&browser);
        new.reveal(&go, &world.channel);
        new.commit(&world.channel);
        assert_eq!(
            cutover::read_outcome(&world.channel).map(|outcome| outcome.kind),
            Some(OutcomeKind::Cancel)
        );
        assert!(handover::read_file(&world.channel, handover::DONE).is_none());
        assert!(handover::waiting() && !handover::saves_allowed());
        assert!(
            TEST_WINDOWS.with_borrow(|windows| windows.hidden),
            "its windows are gone"
        );
        assert_eq!(
            new.read(|app, _| app.host_quit_mode),
            crate::runtime_warmup::HostQuitMode::Detach
        );
        assert_eq!(new.pages(), [], "it took no page");
        new.update(|app, _, cx| assert!(app.flush_panel_windows_now(cx)));
        new.wait(Duration::from_secs(1));
        assert_eq!(
            std::fs::read_to_string(world.file()).expect("the groups"),
            saved,
            "the new copy never writes the groups file"
        );
        drop(new);

        // Back in the old copy, as GO left it.
        let mut old = Copy {
            cx,
            main,
            app,
            _state: TestHandover::outgoing(),
        };
        handover::set_handed_over(true);
        let mine = cutover::ClientPages::default();
        assert!(cutover::give_back(&world.channel, &mine, 7, handover::POLL));
        old.update(|app, _, cx| app.fail_handover(cx));
        assert_eq!(
            TEST_WINDOWS.with_borrow(|windows| windows.clicks),
            Some(true)
        );
        assert!(!TEST_WINDOWS.with_borrow(|windows| windows.hidden));
        assert_eq!(old.window_count(), 3);
        assert_eq!(old.pages(), pages, "no page was closed");
        assert!(!handover_queue::capturing(), "keys go to the pages again");
        // It saves again.
        let (window, view) = old.window(&first);
        old.cx
            .update_window(window, |_, window, cx| {
                view.update(cx, |view, cx| view.close_active(window, cx));
            })
            .expect("its window");
        old.wait(Duration::from_secs(1));
        let saved = std::fs::read_to_string(world.file()).expect("the groups");
        let saved = WindowGroups::from_json(&saved).expect("readable");
        let ids: Vec<_> = saved
            .groups()
            .iter()
            .map(|group| group.id().clone())
            .collect();
        assert_eq!(ids, [second]);
    }

    /// What an agent of a thread that is not on screen gets for `action`.
    fn agent_asks(
        copy: &mut Copy<'_>,
        action: &serde_json::Value,
    ) -> conn_contract::source::PanelResponseFrame {
        let frame = serde_json::json!({
            "requestId": "r", "threadId": "thread-agent", "panel": "addon", "focusWindow": false,
            "groupAction": action,
        });
        let frame = conn_contract::from_json(frame).expect("a request");
        let reply = copy.update(|app, _, cx| app.dispatch_group_action_for_test(frame, None, cx));
        let answer = copy.cx.foreground_executor().block_test(reply);
        answer.expect("an answer")
    }

    /// The ids an agent got before an update name the same tab, panels and windows after it. In
    /// between a request is refused whole. What it closed before GO stays closed, with its pages of
    /// every profile, and text typed before the update still keeps a panel open.
    #[gpui_kit::test]
    fn a_request_by_id_works_across_a_handover(
        old_cx: &mut TestAppContext,
        new_cx: &mut TestAppContext,
    ) {
        use conn_contract::source::PanelGroupAnswer as Answer;
        use conn_panel_browser::agent_calls::DRAINING_MESSAGE;
        use serde_json::json;

        let world = World::new();
        let ready = |copy: &mut Copy<'_>| {
            let tabs = world.dir().join("thread-panels.json");
            copy.update(|app, _, cx| {
                app.set_thread_panels_path_for_test(tabs, cx);
                app.learn_primary_environment_for_test("env-a", cx);
            });
        };
        let listed = |copy: &mut Copy<'_>| {
            let answer = agent_asks(copy, &json!({"kind": "list"})).group_answer;
            let Some(Answer::Listed { tabs, groups }) = answer else {
                panic!("no list: {answer:?}");
            };
            let ids = |panels: Vec<conn_contract::source::OpenPanel>| -> Vec<(String, bool)> {
                panels.into_iter().map(|p| (p.id, p.active)).collect()
            };
            let groups: Vec<_> = groups.into_iter().map(|g| (g.id, ids(g.panels))).collect();
            (ids(tabs), groups)
        };
        let close = |id: &str| json!({"kind": "close", "id": id});
        let closed = |window_closed| Some(Answer::Closed { window_closed });

        let mut old = Copy::outgoing(old_cx, world.dir());
        ready(&mut old);
        let (typed, text) = old.open(11, (81, frame(100.0)));
        let (pair, behind) = old.open(21, (82, frame(200.0)));
        let front = old.add(&pair, 22);
        // Its first page is another profile's by GO.
        let profile = |old: &mut Copy<'_>, id: i64| {
            let fetch = crate::orbit_sync::tests::panel_fetch(id, id + 1, json!([]));
            old.update(|app, _, cx| app.apply_orbit_profile_fetch_for_test(fetch, cx));
        };
        profile(&mut old, 1);
        let (gone, _) = old.open(31, (83, frame(300.0)));
        profile(&mut old, 2);
        // A thread's tabs are its profile's.
        let request = json!({"requestId": "p", "threadId": "thread-agent", "panel": "files",
                             "focusWindow": false});
        let request = conn_contract::from_json(request).expect("a request");
        let opened =
            old.update(|app, _, cx| app.dispatch_agent_panel_request_for_test(request, None, cx));
        let opened = old.cx.foreground_executor().block_test(opened);
        assert!(opened.expect("an answer").panel.ok);
        for (group, page) in [(&typed, 12), (&pair, 23), (&gone, 32)] {
            old.show_page(group, page);
        }
        let (_, view) = old.window(&typed);
        let page = old.cx.read(|cx| view.read(cx).browser_for_test(&text));
        let page = page.expect("its page");
        old.cx
            .update(|cx| page.update(cx, |page, _| page.type_text_for_test()));
        old.offer(&world.channel);
        // After the offer, right before GO.
        let answer = agent_asks(&mut old, &close(gone.as_str()));
        assert_eq!(answer.group_answer, closed(true));
        let before = listed(&mut old);
        assert_eq!((before.0.len(), before.1.len()), (1, 2));
        let go = old.go(&world.channel);
        let mut carried = go.page_ids();
        carried.sort_unstable();
        assert_eq!(carried, [11, 12, 21, 22, 23], "no page of what closed");

        // The old copy has let go: it does none of it, and says nothing of what it never had.
        let show = json!({"kind": "show", "id": behind.as_str()});
        for action in [&show, &close(pair.as_str()), &json!({"kind": "list"})] {
            let answer = agent_asks(&mut old, action);
            assert_eq!(
                answer.response.panel.error.as_deref(),
                Some(DRAINING_MESSAGE)
            );
            assert_eq!(answer.group_answer, None, "{action}");
        }
        let unknown = agent_asks(&mut old, &close(gone.as_str()));
        assert_eq!(unknown.group_answer, Some(Answer::UnknownId));
        drop(old);

        let mut new = Copy::incoming(new_cx, world.dir(), &world.channel);
        ready(&mut new);
        new.observe(&Arc::default());
        new.reveal(&go, &world.channel);
        new.commit(&world.channel);
        new.draw();
        new.wait(Duration::from_millis(100));
        assert_eq!(listed(&mut new), before, "every id, and what shows");
        let unknown = agent_asks(&mut new, &close(gone.as_str()));
        assert_eq!(unknown.group_answer, Some(Answer::UnknownId), "not back");
        assert_eq!(new.window_count(), 3);

        let refused = agent_asks(&mut new, &close(typed.as_str())).response.panel;
        let error = refused.error.expect("it holds text");
        assert!(
            error.contains(text.as_str()) && error.contains("typed"),
            "{error}"
        );
        assert_eq!(
            agent_asks(&mut new, &show).group_answer,
            Some(Answer::Shown)
        );
        assert_eq!(
            new.groups().group(&pair).expect("it").active().id(),
            &behind
        );
        let answer = agent_asks(&mut new, &close(front.as_str()));
        assert_eq!(answer.group_answer, closed(false));
        let answer = agent_asks(&mut new, &close(&before.0[0].0));
        assert_eq!(answer.group_answer, closed(false), "the thread's tab");
        assert_eq!(listed(&mut new).0, []);
    }

    /// Panel `id` or its group holds text: an agent closes neither, hears which panel it is, and every
    /// page stays.
    fn keeps_its_text(copy: &mut Copy<'_>, group: &WindowGroupId, id: &WindowPanelId, case: &str) {
        let pages = copy.pages();
        for target in [id.as_str(), group.as_str()] {
            let close = serde_json::json!({"kind": "close", "id": target});
            let answer = agent_asks(copy, &close);
            let error = answer.response.panel.error;
            let error = error.unwrap_or_else(|| panic!("{case}: {target} closed"));
            assert!(
                error.contains(id.as_str()) && error.contains("typed"),
                "{case}: {error}"
            );
            assert_eq!(copy.pages(), pages, "{case}");
        }
    }

    /// The first edit of a page is made while it changes over, in the window of the new copy, and
    /// nothing after it. Whichever copy ends up with the page knows that it holds text. Keys that
    /// change no text say nothing, and a page that got none can be closed.
    #[gpui_kit::test]
    fn a_first_edit_during_a_handover_keeps_its_page_open(
        old_cx: &mut TestAppContext,
        new_cx: &mut TestAppContext,
    ) {
        let closes = |copy: &mut Copy<'_>, group: &WindowGroupId, case: &str| {
            let close = serde_json::json!({"kind": "close", "id": group.as_str()});
            let answer = agent_asks(copy, &close);
            let window_closed = true;
            let closed = conn_contract::source::PanelGroupAnswer::Closed { window_closed };
            assert_eq!(answer.group_answer, Some(closed), "{case}");
        };
        for (key, edits) in [
            ("cmd-v", true),
            ("b", true),
            ("backspace", true),
            ("cmd-c", false),
            ("left", false),
        ] {
            let world = World::new();
            let mut old = Copy::outgoing(old_cx, world.dir());
            let (clean, _) = old.open(11, (81, frame(100.0)));
            let (edited, panel) = old.open(21, (82, frame(200.0)));
            let (window, view) = old.window(&edited);
            old.cx
                .update_window(window, |_, window, cx| {
                    window.activate_window();
                    let page = view.read(cx).browser_for_test(&panel).expect("its page");
                    page.update(cx, |page, cx| page.focus_page(window, cx));
                })
                .expect("its window");
            old.cx.run_until_parked();
            old.offer(&world.channel);
            let go = old.go(&world.channel);
            drop(old);

            let mut new = Copy::incoming(new_cx, world.dir(), &world.channel);
            new.observe(&Arc::default());
            new.reveal(&go, &world.channel);
            let (window, view) = new.window(&edited);
            let exiting = handover::hold_lock(&world.channel, handover::OUTGOING_LOCK)
                .expect("the outgoing app's lock");
            new.commit(&world.channel);
            assert!(handover::outgoing_alive(), "it is slow to exit");
            new.cx
                .update_window(window, |_, window, cx| {
                    window.draw(cx).clear(cx);
                    assert!(view.read(cx).stand_in_focused_for_test(window));
                    let mut keystroke = gpui_kit::Keystroke::parse(key).expect("a key");
                    // As macOS sends a letter.
                    keystroke.key_char = (key.len() == 1).then(|| key.to_owned());
                    let event = gpui_kit::KeyDownEvent {
                        keystroke,
                        is_held: false,
                        prefer_character_input: false,
                    };
                    let event = gpui_kit::InputEvent::to_platform_input(event);
                    window.dispatch_event(event, cx);
                })
                .expect("its window");
            new.wait(Duration::from_millis(50));
            handover::release_lock(exiting);
            new.wait(Duration::from_millis(100));
            assert!(!handover::outgoing_alive());
            new.draw();
            new.wait(Duration::from_millis(100));
            let case = format!("{key} in the new copy");
            closes(&mut new, &clean, &case);
            if edits {
                keeps_its_text(&mut new, &edited, &panel, &case);
            } else {
                closes(&mut new, &edited, &case);
            }
        }

        // The same paste, and the handover is called off: the old copy delivers it.
        struct Back;
        impl cutover::OutgoingPages for Back {
            fn take_back(&self) -> bool {
                true
            }
            fn deliver(&self, _: &[handover_queue::QueuedRecord]) -> bool {
                true
            }
            fn finalize(&self, _: u64) {}
        }
        let world = World::new();
        let mut old = Copy::outgoing(old_cx, world.dir());
        let (clean, _) = old.open(11, (81, frame(100.0)));
        let (edited, panel) = old.open(21, (82, frame(200.0)));
        old.offer(&world.channel);
        old.go(&world.channel);
        let paste = QueuedInput::Edit {
            command: handover_queue::proto_edit_command(conn_web::EditCommand::Paste),
        };
        handover_queue::append(&world.channel, 7, PageId(21), &paste).expect("queued");
        // Agents may call again before the pages are back.
        old.update(|app, _, cx| app.go_on(cx));
        keeps_its_text(&mut old, &edited, &panel, "on its way back");
        assert!(cutover::give_back(&world.channel, &Back, 7, handover::POLL));
        old.update(|app, _, cx| app.fail_handover(cx));
        keeps_its_text(&mut old, &edited, &panel, "back in the old copy");
        closes(&mut old, &clean, "back in the old copy");
    }

    /// After GO the old copy announces no windows any more, on no server, and does again once the
    /// handover is called off.
    #[gpui_kit::test]
    fn an_app_that_handed_over_announces_no_windows(cx: &mut TestAppContext) {
        let world = World::new();
        cx.executor().allow_parking();
        let mut old = Copy::outgoing(cx, world.dir());
        old.update(|app, _, cx| {
            app.connect_primary_for_test(super::silent_config().http_base_url, "primary", cx);
            app.connect_linked_for_test("env-x", super::silent_config(), cx);
        });
        let app = old.app.clone();
        assert_eq!(super::hosts_groups(old.cx, &app), [Some(true); 2]);
        old.offer(&world.channel);
        old.go(&world.channel);
        assert_eq!(super::hosts_groups(old.cx, &app), [Some(false); 2]);
        // A server that connects meanwhile.
        old.update(|app, _, cx| {
            app.connect_linked_for_test("env-y", super::silent_config(), cx);
        });
        assert_eq!(super::hosts_groups(old.cx, &app), [Some(false); 3]);
        old.update(|app, _, cx| app.fail_handover(cx));
        assert_eq!(super::hosts_groups(old.cx, &app), [Some(true); 3]);
    }

    /// The outgoing app dies before GO: the new copy has the windows its file names, one that
    /// opened after the offer too, each panel with the page of the refreshed offer.
    #[gpui_kit::test]
    fn a_dead_outgoing_app_leaves_its_windows_to_the_new_copy(
        old_cx: &mut TestAppContext,
        new_cx: &mut TestAppContext,
    ) {
        let world = World::new();
        let mut old = Copy::outgoing(old_cx, world.dir());
        let (gone, _) = old.open(11, (81, frame(100.0)));
        let (kept, _) = old.open(21, (82, frame(200.0)));
        old.offer(&world.channel);
        let first_offer = std::fs::read(world.channel.join(cutover::OFFER)).expect("the offer");
        let (window, view) = old.window(&gone);
        old.cx
            .update_window(window, |_, window, cx| {
                view.update(cx, |view, cx| view.close_active(window, cx));
            })
            .expect("its window");
        let (opened, _) = old.open(31, (83, frame(300.0)));
        let pages = old.pages();
        // It saves and refreshes the offer, and dies before it sends GO.
        old.update(|app, window, cx| {
            app.handover.handover_nonce = 7;
            assert!(app.prepare_go(&world.channel, window, cx).is_ok());
        });
        handover_queue::give_up();
        let refreshed = std::fs::read(world.channel.join(cutover::OFFER)).expect("the offer");
        drop(old);

        std::fs::write(world.channel.join(cutover::OFFER), first_offer).expect("the offer");
        let mut new = Copy::incoming(new_cx, world.dir(), &world.channel);
        assert!(
            new.read(|app, _| app.panel_window_for_test(&gone))
                .is_some()
        );
        std::fs::write(world.channel.join(cutover::OFFER), refreshed).expect("the offer");
        let browser = Arc::new(Browser::default());
        new.observe(&browser);
        let left = new.update(|app, window, cx| app.guest_left_alone(&world.channel, window, cx));
        assert!(left);
        new.wait(Duration::from_millis(100));
        new.draw();
        assert!(!handover::outgoing_alive() && handover::saves_allowed());
        let ids: Vec<_> = new.windows().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, [opened, kept], "the groups of the file");
        assert_eq!(new.window_count(), 3);
        assert_eq!(new.pages(), pages);
        assert_eq!(new.loads(), 0);
        let mut promoted = browser.promoted.lock().expect("promoted").clone();
        promoted.sort_unstable();
        assert_eq!(promoted, [21, 31]);
    }
}

// ---- Pre-warm -------------------------------------------------------------------------------

pub(super) mod prewarm {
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

    pub(in crate::app) fn set_update(
        cx: &mut TestAppContext,
        app: &Entity<ConnMacApp>,
        commit: Option<&str>,
    ) {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_available_update_for_test(commit.map(update), cx)
            })
        });
    }

    pub(in crate::app) fn reconcile(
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
    pub(in crate::app) fn warm(
        cx: &mut TestAppContext,
        app: &Entity<ConnMacApp>,
    ) -> Option<(String, PathBuf)> {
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
    pub(in crate::app) fn bundle(root: &Path, commit: &str) -> (RunningBundle, PathBuf) {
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

    pub(in crate::app) fn install(plist: &Path, commit: &str) {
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

    /// Puts `window` at a place of its own on screen, or (`None`) in the Dock or full screen.
    fn place(window: AnyWindowHandle, spot: Option<(i64, handover::Frame)>) {
        handover::TEST_WINDOWS.with_borrow_mut(|windows| {
            windows.spots.insert(window.window_id(), spot);
        });
    }

    fn frame(x: f64) -> handover::Frame {
        handover::Frame::new(x, 40.0, 900.0, 600.0).expect("a frame")
    }

    /// A panel window in the Dock or full screen cannot be handed over: a click only asks, and
    /// nothing is lost before the user agrees. A warm guest goes, and no reload starts by itself.
    #[gpui_kit::test]
    fn a_panel_window_in_the_dock_asks_before_the_update_restarts(cx: &mut TestAppContext) {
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

        // A group opens, and the guest stays. Its window goes to the Dock: the guest retires at
        // the next look, and there is nothing to reload to by itself.
        let group = open_panel_window(cx, &app);
        let (panel_window, view) = cx
            .read(|cx| app.read(cx).panel_window_for_test(&group))
            .expect("its window");
        let look = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                app.update(cx, |app, cx| app.reconcile_prewarm(window, cx));
            })
            .expect("window");
        };
        place(window, Some((1, frame(0.0))));
        place(panel_window, Some((2, frame(50.0))));
        look(cx);
        assert_eq!(retired(cx, &app), [], "an open window is no hindrance");
        place(panel_window, None);
        look(cx);
        assert_eq!(retired(cx, &app), [RetireReason::Ineligible]);
        assert_eq!(warm(cx, &app), None);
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

        // The Conn that starts next opens the window from the file.
        let (_, next) = mount(cx, Some(state.join("session_state.json")));
        cx.run_until_parked();
        cx.read(|cx| {
            let next = next.read(cx);
            assert!(next.panel_window_for_test(&group).is_some());
            assert_eq!(next.open_panel_windows_for_test(), 1);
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
    /// opened meanwhile comes along. When it went to the Dock it cannot, so the handover is called
    /// off and everything stays.
    #[gpui_kit::test]
    fn a_window_in_the_dock_before_ready_calls_a_manual_handover_off(cx: &mut TestAppContext) {
        for (opens, docked) in [(true, true), (true, false), (false, false)] {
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
            place(window, Some((1, frame(0.0))));
            let opened = group.as_ref().map(|group| {
                cx.read(|cx| app.read(cx).panel_window_for_test(group))
                    .expect("its window")
                    .0
            });
            if let Some(opened) = opened {
                place(opened, (!docked).then(|| (2, frame(50.0))));
            }
            let ready = {
                let (app, dir) = (app.downgrade(), dir.clone());
                cx.update_window(window, |_, window, cx| {
                    window.spawn(cx, async move |cx| {
                        super::super::handover_flow::hand_over_ready(
                            app,
                            cx,
                            dir,
                            Some(started),
                            Some(handover::Ready::default()),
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
                !docked,
                "GO goes unless a window is in the Dock: {opens}"
            );
            let Some(group) = group else { continue };
            // The guest took nothing over, so this app goes on either way.
            assert!(!handover::handed_over(), "this app keeps its state");
            let (panel_window, _) = cx
                .read(|cx| app.read(cx).panel_window_for_test(&group))
                .expect("its window stays");
            assert!(cx.update(|cx| cx.windows().contains(&panel_window)));
            if !docked {
                continue;
            }
            // The next click asks, while the window is still there.
            click(cx, window, &app);
            assert!(cx.has_pending_prompt());
            cx.simulate_prompt_answer("Not now");
            cx.run_until_parked();
        }
    }

    /// An update is warmed and handed over live beside an open panel window, and again once that
    /// comes back from the Dock.
    #[gpui_kit::test]
    fn an_update_hands_over_live_beside_an_open_panel_window(cx: &mut TestAppContext) {
        let _spot = Spot::on(true);
        let _state = TestHandover::outgoing();
        let (window, app) = mount(cx, None);
        let group = open_panel_window(cx, &app);
        set_update(cx, &app, Some(B));
        let (panel_window, _) = cx
            .read(|cx| app.read(cx).panel_window_for_test(&group))
            .expect("its window");
        let look = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                app.update(cx, |app, cx| app.reconcile_prewarm(window, cx));
            })
            .expect("window");
        };
        place(window, Some((1, frame(0.0))));
        place(panel_window, None);
        look(cx);
        assert_eq!(
            launches(cx, &app),
            0,
            "nothing is warmed for one in the Dock"
        );

        place(panel_window, Some((2, frame(50.0))));
        look(cx);
        assert_eq!(launches(cx, &app), 1, "a guest is warmed beside it");
        let (_, dir) = warm(cx, &app).expect("warm");
        let offer: cutover::Offer = handover::read_message(&dir, cutover::OFFER).expect("offer");
        let windows = offer.group_windows.expect("the windows").windows;
        assert_eq!(windows.len(), 1);
        assert_eq!((&windows[0].group, windows[0].below), (&group, 2));
        click(cx, window, &app);
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt(), "nothing to ask");
        assert_eq!(ui_state(cx, &app).1, 1, "the click hands over");
        cx.update(|cx| app.update(cx, |app, _| app.retire_prewarm_on_quit()));
    }

    /// With everything idle the reload hands over by itself with a panel window open. A page that is
    /// only in that window counts as a browser host in use.
    #[gpui_kit::test]
    fn an_idle_reload_hands_over_with_a_panel_window_open(cx: &mut TestAppContext) {
        use crate::handover::{
            Foreground, NativeBusy, ObserverReport, TEST_FOREGROUND, TEST_NATIVE_BUSY,
        };
        use conn_panel_browser::handover_observer::PageId;

        let _state = TestHandover::outgoing();
        let temp = tempfile::tempdir().expect("tempdir");
        let (running, plist) = bundle(temp.path(), A);
        let (window, app) = mount(cx, None);
        cx.update(|cx| {
            app.update(cx, |app, _| {
                app.set_running_bundle_for_test(Some(running));
                app.reload_prefs.auto_reload_when_idle = true;
            });
        });
        install(&plist, B);
        set_update(cx, &app, Some(B));
        let group = open_panel_window(cx, &app);
        let (panel_window, view) = cx
            .read(|cx| app.read(cx).panel_window_for_test(&group))
            .expect("its window");
        cx.update_window(panel_window, |_, window, cx| window.draw(cx).clear(cx))
            .expect("its window");
        cx.run_until_parked();
        assert!(cx.read(|cx| app.read(cx).cef_host_absent(cx)));
        cx.update(|cx| {
            let groups = app.read(cx).panel_groups_for_test();
            let panel = groups.read(cx).get().groups()[0].active().id().clone();
            let page = view.read(cx).browser_for_test(&panel).expect("its page");
            page.update(cx, |page, _| page.set_page_for_test(Some(PageId(21))));
        });
        assert!(
            !cx.read(|cx| app.read(cx).cef_host_absent(cx)),
            "a page only in a panel window uses the host"
        );

        TEST_FOREGROUND.set(Some(Foreground {
            frontmost_pid: Some(999),
            on_active_space: Some(true),
        }));
        TEST_NATIVE_BUSY.set(Some(NativeBusy {
            pointer_down: Some(false),
            ime_composing: Some(false),
            modal_open: Some(false),
            file_picker_open: Some(false),
        }));
        conn_ui::activity::pass_for_test(Duration::from_secs(60));
        let (_dir, _guest) = live_warm(cx, &app, temp.path(), "e1", B, true);
        cx.update(|cx| {
            app.update(cx, |app, _| {
                let warm = app.handover.prewarm.as_mut().expect("warm");
                warm.observer = Some(ObserverReport::Painted);
            });
        });
        let poll = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| {
                app.update(cx, |app, cx| {
                    app.poll_auto_reload(window, cx);
                    // GO itself runs off this test.
                    app.handover.task = None;
                });
            })
            .expect("window");
            consumed(cx, &app)
        };
        place(window, Some((1, frame(0.0))));
        place(panel_window, None);
        assert_eq!(poll(cx), 0, "its window is in the Dock");
        place(panel_window, Some((2, frame(50.0))));
        assert_eq!(poll(cx), 1, "the warm copy takes over");
        assert!(!cx.has_pending_prompt(), "without a question");
        TEST_FOREGROUND.set(None);
        TEST_NATIVE_BUSY.set(None);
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
        handover::release_lock(guest);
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
