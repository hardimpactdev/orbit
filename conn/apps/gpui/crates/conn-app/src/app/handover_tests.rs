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

use super::{ConnApp, HandoverUiState};
use crate::handover::{self, AgentCallGuard, Go, TestHandover};
use crate::session_state::SessionState;
use crate::theme::apply_kit_theme;

fn mount(
    cx: &mut TestAppContext,
    session_path: Option<PathBuf>,
) -> (AnyWindowHandle, Entity<ConnApp>) {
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
                ConnApp::new_with_session_state_for_test(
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
    app: &Entity<ConnApp>,
    go: Option<Go>,
) {
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.take_over(go.as_ref(), window, cx));
    })
    .expect("window");
}

/// The old process exited.
fn outgoing_gone(cx: &mut TestAppContext, app: &Entity<ConnApp>) {
    cx.update(|cx| app.update(cx, |app, cx| app.start_exclusive(cx)));
}

fn change_layout(cx: &mut TestAppContext, app: &Entity<ConnApp>) {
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

fn click(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnApp>) {
    cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| app.click_update(window, cx));
    })
    .expect("window");
}

fn ui_state(cx: &mut TestAppContext, app: &Entity<ConnApp>) -> (HandoverUiState, usize) {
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
