//! An update handover between two whole copies of the app, each on a thread of its own: the
//! outgoing one with real page handles, the new one from its launch on, the files of a real channel
//! between them, and one browser host ([`SharedHost`]) both are connected to. Keys go through the
//! windows, as the user's do.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use conn_panel_browser::handover_observer::{
    ObserveError, ObservedPage, ObserverFallback, ObserverHost, PageId,
};
use conn_panel_browser::handover_queue::LockedQueue;
use conn_panel_browser::isolated_surface::TestViewOpener;
use conn_panel_database::DatabasePanel;
use conn_state::{RightPanelTab, WindowGroupId, WindowPanelId};
use conn_web::host_runtime::shared_host::{HostCopy, SharedHost};
use conn_web::ipc::ProcessIncarnation;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use serde_json::json;

use super::handover_flow::{HOST_FOR_TEST, OBSERVER_HOST_FOR_TEST, PREWARM_SPOT_FOR_TEST};
use super::handover_tests::{mount, prewarm};
use super::{ConnMacApp, HandoverUiState};
use crate::handover::cutover::{self, HostIncarnation};
use crate::handover::{self, Frame, Incoming, TestHandover};
use crate::panels::header::WindowTarget;
use crate::panels::window::PanelWindow;
use crate::runtime_warmup::HostQuitMode;

const RUNNING: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const UPDATE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
/// The outgoing app connects to the browser host first, then the new copy.
const OLD: usize = 0;
const NEW: usize = 1;
/// How long a step may take. Nothing waits for it: a step ends when it is done.
const LIMIT: Duration = Duration::from_secs(30);
const STEP: Duration = Duration::from_secs(5);
/// How long a browser host that stalls answers nothing.
const STALL: Duration = Duration::from_secs(11);

/// What both copies share: the state folder, the browser host, and what a test does to them.
#[derive(Clone)]
struct Stage {
    dir: PathBuf,
    host: SharedHost,
    /// How often the browser host cannot be asked before it answers the new copy.
    busy: usize,
    /// The new copy brings another browser version than the host's.
    other_browser: bool,
    /// The new copy may exit once it has quit.
    may_exit: Arc<AtomicBool>,
    exited: Arc<AtomicBool>,
}

impl Stage {
    fn new(temp: &tempfile::TempDir) -> Self {
        Self {
            dir: temp.path().to_owned(),
            host: SharedHost::default(),
            busy: 0,
            other_browser: false,
            may_exit: Arc::new(AtomicBool::new(true)),
            exited: Arc::default(),
        }
    }

    fn session(&self) -> PathBuf {
        self.dir.join("session_state.json")
    }

    fn database(&self) -> PathBuf {
        self.dir.join("database.json")
    }
}

/// One copy of the app.
struct Copy {
    cx: TestAppContext,
    main: AnyWindowHandle,
    app: Entity<ConnMacApp>,
    profile_version: i64,
    /// When time last passed for it.
    clock: Instant,
    _state: TestHandover,
}

impl Copy {
    /// Opens the main window. Pages this copy makes itself are at `url`.
    fn open(
        mut cx: TestAppContext,
        stage: &Stage,
        host: &HostCopy,
        url: &'static str,
        state: TestHandover,
    ) -> Self {
        cx.executor().allow_parking();
        handover::TEST_THREADS.set(true);
        handover::TEST_GUEST_EXITED.set(Some(Arc::clone(&stage.exited)));
        HOST_FOR_TEST.set(Some(HostIncarnation::from_web(SharedHost::INCARNATION)));
        let opener = host.clone();
        cx.update(|cx| {
            cx.set_global(TestViewOpener(Rc::new(move |_, _| Ok(opener.open(url)))));
            DatabasePanel::keep_store_at_for_test(stage.database(), cx);
        });
        let (main, app) = mount(&mut cx, Some(stage.session()));
        let mut copy = Self {
            cx,
            main,
            app,
            profile_version: 1,
            clock: Instant::now(),
            _state: state,
        };
        let drafts = stage.dir.join("drafts.json");
        copy.update(|app, _, _| {
            app.set_drafts_path_for_test(drafts);
            app.shell.synchronized = true;
        });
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
        self.cx.read(|cx| read(self.app.read(cx), cx))
    }

    /// Lets time pass for this copy, once. Its clock runs as fast as the other copy's.
    fn turn(&mut self) {
        std::thread::sleep(Duration::from_millis(1));
        let now = Instant::now();
        let passed = now - std::mem::replace(&mut self.clock, now);
        self.cx.executor().advance_clock(passed);
        self.cx.run_until_parked();
        for window in self.windows() {
            let _ = self
                .cx
                .update_window(window.handle, |_, window, cx| window.draw(cx).clear(cx));
        }
        self.cx.run_until_parked();
    }

    /// Lets time pass until `done`.
    fn until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let since = Instant::now();
        while !done(self) {
            assert!(since.elapsed() < LIMIT, "{what} never happened");
            self.turn();
        }
    }

    fn windows(&mut self) -> Vec<Window> {
        self.read(|app, cx| {
            let groups = app.panel_groups_for_test();
            let groups = groups.read(cx).get().groups();
            groups
                .iter()
                .filter_map(|group| {
                    let (handle, view) = app.panel_window_for_test(group.id())?;
                    Some(Window {
                        group: group.id().clone(),
                        panels: group.panels().iter().map(|p| p.id().clone()).collect(),
                        handle,
                        view,
                    })
                })
                .collect()
        })
    }

    fn window(&mut self, group: &WindowGroupId) -> Window {
        let mut windows = self.windows().into_iter();
        windows
            .find(|window| window.group == *group)
            .expect("its window")
    }

    /// The page of every panel of the bound profile, by its panel.
    fn pages(&mut self) -> Vec<(WindowPanelId, u64)> {
        let windows = self.windows();
        self.cx.read(|cx| {
            let pages = windows
                .iter()
                .map(|window| window.view.read(cx).page_ids_for_test(cx));
            pages.flatten().collect()
        })
    }

    /// Orbit profile `profile` is bound.
    fn bind(&mut self, profile: i64) {
        self.profile_version += 1;
        let version = self.profile_version;
        let fetch = crate::orbit_sync::tests::panel_fetch(profile, version, json!([]));
        self.update(|app, _, cx| app.apply_orbit_profile_fetch_for_test(fetch, cx));
        self.turn();
    }

    /// The SQL in the Database panel `panel` of `group`.
    fn sql(&mut self, group: &WindowGroupId, panel: &WindowPanelId) -> Option<String> {
        let view = self.window(group).view;
        self.cx.read(|cx| {
            let database = view.read(cx).database_for_test(panel)?;
            database.read(cx).sql_for_test(cx)
        })
    }
}

struct Window {
    group: WindowGroupId,
    panels: Vec<WindowPanelId>,
    handle: AnyWindowHandle,
    view: Entity<PanelWindow>,
}

/// The outgoing app, with the update installed.
struct Old {
    copy: Copy,
    typed: String,
    channel: Option<PathBuf>,
}

impl std::ops::Deref for Old {
    type Target = Copy;
    fn deref(&self) -> &Copy {
        &self.copy
    }
}

impl std::ops::DerefMut for Old {
    fn deref_mut(&mut self) -> &mut Copy {
        &mut self.copy
    }
}

impl Old {
    fn start(cx: &TestAppContext, stage: &Stage) -> Self {
        let state = TestHandover::outgoing();
        let host = stage.host.connect();
        let mut copy = Copy::open(cx.clone(), stage, &host, "https://old.test/", state);
        PREWARM_SPOT_FOR_TEST.set(true);
        let (running, plist) = prewarm::bundle(&stage.dir, RUNNING);
        prewarm::install(&plist, UPDATE);
        copy.update(|app, _, _| app.set_running_bundle_for_test(Some(running)));
        place(copy.main, 70, 0.0);
        prewarm::set_update(&mut copy.cx, &copy.app, Some(UPDATE));
        Self {
            copy,
            typed: String::new(),
            channel: None,
        }
    }

    /// Opens a panel of `kind` in a window of its own.
    fn open(&mut self, kind: RightPanelTab) -> WindowGroupId {
        self.update(|app, _, cx| app.open_in_window(kind, &WindowTarget::New, cx));
        let window = self.windows().remove(0);
        let count = i32::try_from(self.windows().len()).expect("a few");
        place(
            window.handle,
            80 + i64::from(count),
            40.0 * f64::from(count),
        );
        self.turn();
        window.group
    }

    /// The page of the first panel of `group`, a Browser.
    fn page_of(&mut self, group: &WindowGroupId) -> PageId {
        self.page_of_panel(group, 0)
    }

    /// Gives the page of `group` the keyboard.
    fn focus(&mut self, group: &WindowGroupId) {
        let window = self.window(group);
        let panel = window.panels[0].clone();
        self.cx
            .update_window(window.handle, |_, handle, cx| {
                handle.activate_window();
                let page = window.view.read(cx).browser_for_test(&panel);
                let page = page.expect("a browser");
                page.update(cx, |page, cx| page.focus_page(handle, cx));
            })
            .expect("its window");
        self.turn();
    }

    /// Presses the key of the next letter in the window of `group`.
    fn press(&mut self, group: &WindowGroupId) {
        let letter = (b'a' + u8::try_from(self.typed.len() % 26).expect("a letter")) as char;
        self.typed.push(letter);
        let window = self.window(group).handle;
        self.cx
            .update_window(window, |_, window, cx| type_letter(window, letter, cx))
            .expect("its window");
    }

    /// `page` took every key that was pressed, once and in order. A key reaches the host on a thread
    /// of the host's own, so this waits until as many are there as were pressed, then compares all.
    fn all_keys_reached(&mut self, host: &SharedHost, page: PageId) {
        let typed = self.typed.clone();
        self.until("the last key", |_| host.typed(page).len() >= typed.len());
        assert_eq!(host.typed(page), typed, "every key once, in order");
    }

    /// Warms the installed update, as the update check does. Returns its channel.
    fn prewarm(&mut self) -> PathBuf {
        let (main, app) = (self.main, self.app.clone());
        prewarm::reconcile(&mut self.copy.cx, main, &app, true, Instant::now());
        let (commit, dir) = prewarm::warm(&mut self.copy.cx, &app).expect("a warm copy");
        assert_eq!(commit, UPDATE);
        self.channel = Some(dir.clone());
        dir
    }

    /// Waits until the warm copy said READY, which the update button needs for a live handover.
    fn ready(&mut self) {
        self.until("READY", |old| {
            old.read(|app, _| app.handover.prewarm.as_ref().is_some_and(|warm| warm.ready))
        });
    }

    fn click(&mut self) {
        self.update(|app, window, cx| app.click_update(window, cx));
    }

    fn ended(&mut self) -> Option<bool> {
        self.read(|app, _| {
            if app.handover.last_timings.is_some() {
                return Some(true);
            }
            (app.handover.state == HandoverUiState::Failed).then_some(false)
        })
    }

    /// Lets the handover run to its end, `meanwhile` in between. Whether the new copy took over;
    /// then this process exits, with the queue in use a moment longer: the windows of the new copy
    /// draw before it has the last keys.
    fn finish(&mut self, mut meanwhile: impl FnMut(&mut Self)) -> bool {
        let since = Instant::now();
        let took_over = loop {
            if let Some(ended) = self.ended() {
                break ended;
            }
            assert!(since.elapsed() < LIMIT, "the handover never ended");
            meanwhile(self);
            self.turn();
        };
        if took_over {
            let channel = self.channel.as_deref().expect("a channel");
            let queue = LockedQueue::lock(channel, STEP).expect("the queue");
            self.update(|app, _, _| app.handover.outgoing_lock = None);
            std::thread::sleep(Duration::from_millis(100));
            drop(queue);
        }
        took_over
    }
}

fn type_letter(window: &mut gpui_kit::Window, letter: char, cx: &mut gpui_kit::App) {
    use gpui_kit::InputEvent as _;
    let event = gpui_kit::KeyDownEvent {
        keystroke: gpui_kit::Keystroke {
            key: letter.to_string(),
            key_char: Some(letter.to_string()),
            modifiers: gpui_kit::Modifiers::default(),
        },
        is_held: false,
        prefer_character_input: false,
    };
    window.draw(cx).clear(cx);
    window.dispatch_event(event.to_platform_input(), cx);
}

fn place(window: AnyWindowHandle, number: i64, x: f64) {
    let frame = Frame::new(x, 40.0, 900.0, 600.0).expect("a frame");
    handover::TEST_WINDOWS.with_borrow_mut(|windows| {
        windows
            .spots
            .insert(window.window_id(), Some((number, frame)));
    });
}

/// The browser host as the new copy asks for it.
struct Asked {
    host: HostCopy,
    busy: std::sync::Mutex<usize>,
    other_browser: bool,
}

impl ObserverHost for Asked {
    fn connect_read_only(&self) -> Result<ProcessIncarnation, ObserverFallback> {
        if self.other_browser {
            return Err(ObserverFallback::OtherBuild);
        }
        let mut busy = self.busy.lock().expect("busy");
        if *busy > 0 {
            *busy -= 1;
            let why = "the CEF host did not attach: no HELLO".to_owned();
            return Err(ObserverFallback::Failed(why));
        }
        Ok(SharedHost::INCARNATION)
    }

    fn observe(
        &self,
        _expected: ProcessIncarnation,
        page: PageId,
    ) -> Result<Box<dyn ObservedPage>, ObserveError> {
        Ok(Box::new(self.host.observe(page)?))
    }

    fn end_read_only_for_commit(&self) -> Result<(), String> {
        Ok(())
    }
}

/// Launches the update as a warm copy on `channel`. `launched` runs before it takes the offer, and
/// `took_over` once it alone owns the app. `None` when it quit instead.
fn launch<R: Send + 'static>(
    stage: &Stage,
    channel: &Path,
    launched: impl FnOnce(&mut Copy) + Send + 'static,
    took_over: impl FnOnce(&mut Copy) -> R + Send + 'static,
) -> std::thread::JoinHandle<Option<R>> {
    let (stage, channel) = (stage.clone(), channel.to_owned());
    std::thread::spawn(move || {
        let held = handover::hold_lock(&channel, handover::INCOMING_LOCK).expect("its lock");
        handover::write_message(&channel, handover::STARTED, &cutover::own_identity())
            .expect("STARTED");
        let state = TestHandover::prewarmed();
        let incoming: &'static Incoming = Box::leak(Box::new(Incoming {
            from: std::process::id(),
            below: 70,
            frame: Frame::new(0.0, 40.0, 900.0, 600.0).expect("a frame"),
            dir: channel.clone(),
            prewarm: true,
        }));
        handover::TEST_INCOMING_AT.set(Some(incoming));
        let host = stage.host.connect();
        OBSERVER_HOST_FOR_TEST.set(Some(Arc::new(Asked {
            host: host.clone(),
            busy: std::sync::Mutex::new(stage.busy),
            other_browser: stage.other_browser,
        })));
        let cx = TestAppContext::single();
        let mut copy = Copy::open(cx, &stage, &host, "https://new.test/", state);
        launched(&mut copy);
        copy.update(|app, window, cx| {
            app.begin_quiet_guest(Duration::ZERO, Box::new(|| None), window, cx);
        });
        let quit =
            |copy: &mut Copy| copy.read(|app, _| app.host_quit_mode() == HostQuitMode::Detach);
        copy.until("the new copy's end", |copy| {
            quit(copy) || !handover::outgoing_alive()
        });
        if quit(&mut copy) {
            copy.until("its exit", |_| stage.may_exit.load(Ordering::Acquire));
            drop(held);
            stage.exited.store(true, Ordering::Release);
            copy.cx.quit();
            return None;
        }
        let since = Instant::now();
        while since.elapsed() < Duration::from_millis(300) {
            copy.turn();
        }
        let result = took_over(&mut copy);
        copy.cx.quit();
        Some(result)
    })
}

/// A click carries a page's typed text over, and what is typed until the new copy has it.
#[gpui_kit::test]
fn two_copies_hand_a_window_and_its_text_over(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().expect("tempdir");
    let stage = Stage::new(&temp);
    let mut old = Old::start(cx, &stage);
    let group = old.open(RightPanelTab::Browser);
    let page = old.page_of(&group);
    old.focus(&group);
    old.press(&group);
    old.press(&group);
    let pages = old.pages();
    let channel = old.prewarm();
    let new = launch(&stage, &channel, |_| {}, |new| new.pages());
    old.ready();
    old.press(&group);
    old.click();
    assert!(
        old.finish(|old| old.press(&group)),
        "the new copy took over"
    );
    assert_eq!(new.join().expect("the new copy"), Some(pages));
    old.all_keys_reached(&stage.host, page);
    assert_eq!(stage.host.controller(page), Some(NEW));
    assert_eq!(stage.host.navigations(page), [] as [String; 0]);
    assert_eq!(stage.host.pages(), 1, "no page was made again");
}

/// The new copy cannot ask the browser host, or loses its connection once it is READY: the pages
/// are not gone, so nothing changes over. Once the host answers, though late, the update goes
/// through.
#[gpui_kit::test]
fn a_browser_host_that_cannot_be_asked_costs_no_page(cx: &mut TestAppContext) {
    for (busy, evicted) in [(usize::MAX, false), (3, false), (0, true)] {
        let temp = tempfile::tempdir().expect("tempdir");
        let stage = Stage {
            busy,
            ..Stage::new(&temp)
        };
        let mut old = Old::start(cx, &stage);
        let group = old.open(RightPanelTab::Browser);
        let page = old.page_of(&group);
        old.focus(&group);
        let channel = old.prewarm();
        let new = launch(&stage, &channel, |_| {}, |new| new.pages().len());
        old.ready();
        if evicted {
            stage.host.evict(NEW);
        }
        old.click();
        let mut done = false;
        let took_over = old.finish(|old| {
            done |= channel.join(handover::DONE).exists();
            if old.typed.len() < 40 {
                old.press(&group);
            }
        });
        let answers = busy != usize::MAX && !evicted;
        assert_eq!(took_over, answers);
        assert_eq!(new.join().expect("the new copy"), answers.then_some(1));
        let owner = if answers { NEW } else { OLD };
        assert_eq!(stage.host.controller(page), Some(owner));
        if !answers {
            assert!(!done, "DONE was never said");
            old.press(&group);
            old.turn();
        }
        old.all_keys_reached(&stage.host, page);
        assert_eq!(stage.host.pages(), 1);
    }
}

/// The update brings another browser version, which can never take the pages over: nothing changes
/// over, the page keeps its text, and the user is asked before Conn restarts.
#[gpui_kit::test]
fn an_update_with_another_browser_asks_before_it_restarts(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().expect("tempdir");
    let stage = Stage {
        other_browser: true,
        ..Stage::new(&temp)
    };
    let mut old = Old::start(cx, &stage);
    let group = old.open(RightPanelTab::Browser);
    let page = old.page_of(&group);
    old.focus(&group);
    old.press(&group);
    let channel = old.prewarm();
    let new = launch(&stage, &channel, |_| {}, |_| ());
    old.ready();
    old.click();
    let since = Instant::now();
    while !old.cx.has_pending_prompt() {
        assert!(since.elapsed() < LIMIT, "it never asked");
        old.press(&group);
        old.turn();
    }
    assert!(old.read(|app, _| app.handover.last_timings.is_none()));
    old.cx.simulate_prompt_answer("Not now");
    assert_eq!(new.join().expect("the new copy"), None);
    old.press(&group);
    old.turn();
    assert_eq!(stage.host.controller(page), Some(OLD));
    old.all_keys_reached(&stage.host, page);
    assert_eq!(stage.host.pages(), 1);
}

/// SQL that cannot be written lives only in the running copy: it goes on with it and says so. Once
/// it can be written, the update takes it along.
#[gpui_kit::test]
fn an_update_never_leaves_unsaved_sql_behind(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().expect("tempdir");
    let stage = Stage::new(&temp);
    let mut old = Old::start(cx, &stage);
    let group = old.open(RightPanelTab::Database);
    let window = old.window(&group);
    let panel = window.panels[0].clone();
    let database = old
        .cx
        .read(|cx| window.view.read(cx).database_for_test(&panel))
        .expect("its page");
    let edit = |old: &mut Old, sql: &str| {
        old.cx
            .update(|cx| database.update(cx, |page, cx| page.edit_sql_for_test(sql, cx)));
        old.turn();
    };
    old.cx.update(|cx| {
        database.update(cx, |page, cx| page.add_connection_for_test("shop", cx));
    });
    edit(&mut old, "select 'earlier'");
    let channel = old.prewarm();
    let new = launch(&stage, &channel, |_| {}, |_| ());
    old.ready();

    let blocked = stage.dir.join("database.json.tmp");
    std::fs::create_dir(&blocked).expect("a folder in the way");
    edit(&mut old, "select 'latest'");
    old.click();
    let told = |old: &mut Old| {
        old.turn();
        old.cx.has_pending_prompt()
    };
    assert!(
        !old.finish(|_| {}),
        "it does not go on without what it holds"
    );
    assert!(told(&mut old), "and says why");
    old.cx.simulate_prompt_answer("OK");
    assert_eq!(new.join().expect("the new copy"), None);
    assert_eq!(
        old.sql(&group, &panel).as_deref(),
        Some("select 'latest'"),
        "the text stays"
    );
    assert!(!handover::handed_over());

    std::fs::remove_dir(&blocked).expect("out of the way");
    edit(&mut old, "select 'latest', 2");
    stage.exited.store(false, Ordering::Release);
    let channel = old.prewarm();
    let (id, named) = (group, panel);
    let new = launch(&stage, &channel, |_| {}, move |new| new.sql(&id, &named));
    old.ready();
    old.update(|app, _, _| app.handover.state = HandoverUiState::Idle);
    old.click();
    assert!(old.finish(|_| {}));
    let sql = new.join().expect("the new copy").flatten();
    assert_eq!(sql.as_deref(), Some("select 'latest', 2"));
}

/// Another profile is bound after the update was warmed: the new copy's windows, also the one it
/// opened long before, show that profile's pages and SQL, and nothing of the other's.
#[gpui_kit::test]
fn windows_show_the_profile_bound_since_the_update_was_warmed(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().expect("tempdir");
    let stage = Stage::new(&temp);
    let mut old = Old::start(cx, &stage);
    old.bind(1);
    let group = old.open(RightPanelTab::Browser);
    let target = WindowTarget::Group(group.clone());
    old.update(|app, _, cx| app.open_in_window(RightPanelTab::Database, &target, cx));
    old.turn();
    let panels = old.window(&group).panels;
    let write = |old: &mut Old, sql: &str| {
        let view = old.window(&group).view;
        old.cx.update(|cx| {
            let database = view.read(cx).database_for_test(&panels[1]);
            database.expect("Database").update(cx, |page, cx| {
                if page.sql_for_test(cx).is_none() {
                    page.add_connection_for_test("shop", cx);
                }
                page.edit_sql_for_test(sql, cx);
            });
        });
        old.turn();
    };
    write(&mut old, "select 'of the first'");
    let first = old.page_of_panel(&group, 0);
    let channel = old.prewarm();
    let (id, named) = (group.clone(), panels.clone());
    let new = launch(
        &stage,
        &channel,
        |new| new.bind(1),
        move |new| (new.pages(), new.sql(&id, &named[1]), new.windows().len()),
    );
    old.ready();

    old.bind(2);
    let second = old.page_of_panel(&group, 0);
    assert_ne!(first, second);
    write(&mut old, "select 'of the second'");
    let opened = old.open(RightPanelTab::Browser);
    let third = old.page_of(&opened);
    old.click();
    assert!(old.finish(|_| {}));
    let (mut pages, sql, windows) = new.join().expect("the new copy").expect("it took over");
    pages.sort_by_key(|(_, page)| *page);
    let pages: Vec<u64> = pages.into_iter().map(|(_, page)| page).collect();
    assert_eq!(
        pages,
        [second.0, third.0],
        "the bound profile's, and no other's"
    );
    assert_eq!(windows, 2);
    assert_eq!(sql.as_deref(), Some("select 'of the second'"));
    for page in [second, third] {
        assert_eq!(stage.host.controller(page), Some(NEW));
        assert_eq!(stage.host.navigations(page), [] as [String; 0]);
    }
}

/// The pages of a profile that is put away change over with the others, and are there when it is
/// bound again.
#[gpui_kit::test]
fn the_pages_of_another_profile_change_over_too(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().expect("tempdir");
    let stage = Stage::new(&temp);
    let mut old = Old::start(cx, &stage);
    old.bind(1);
    let group = old.open(RightPanelTab::Browser);
    let first = old.page_of(&group);
    old.focus(&group);
    old.press(&group);
    old.bind(2);
    let second = old.page_of(&group);
    assert_ne!(first, second);
    old.bind(1);
    old.bind(2);
    let channel = old.prewarm();
    let new = launch(
        &stage,
        &channel,
        |new| new.bind(2),
        |new| {
            let bound = new.pages();
            new.bind(1);
            let other = new.pages();
            new.bind(2);
            [bound, other, new.pages()].map(|pages| pages[0].1)
        },
    );
    old.ready();
    old.click();
    assert!(old.finish(|_| {}));
    let pages = new.join().expect("the new copy").expect("it took over");
    assert_eq!(pages, [second.0, first.0, second.0]);
    for page in [first, second] {
        assert_eq!(stage.host.controller(page), Some(NEW));
        assert_eq!(stage.host.navigations(page), [] as [String; 0]);
    }
    old.all_keys_reached(&stage.host, first);
    assert_eq!(stage.host.pages(), 2);
}

/// A web panel without a bridge has no session that could remember its text. It is typed into before
/// the update, and neither it nor its group closes for an agent after it, by the ids from before.
#[gpui_kit::test]
fn the_text_of_a_panel_without_a_bridge_changes_over(cx: &mut TestAppContext) {
    let register = |copy: &mut Copy| {
        let rows = json!([{"id": "plain", "name": "Plain", "driver": "orbit",
                           "url": "https://plain.test/"}]);
        let fetch = crate::orbit_sync::tests::panel_fetch(1, 2, rows);
        copy.update(|app, _, cx| app.apply_orbit_profile_fetch_for_test(fetch, cx));
        copy.turn();
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let stage = Stage::new(&temp);
    let mut old = Old::start(cx, &stage);
    register(&mut old);
    let group = old.open(RightPanelTab::Addon("plain".to_owned()));
    old.until("its page", |old| old.pages().len() == 1);
    let window = old.window(&group);
    let plain = window.panels[0].clone();
    let page = PageId(old.pages()[0].1);
    let focused = window.view.clone();
    old.cx
        .update_window(window.handle, |_, handle, cx| {
            handle.activate_window();
            let page = focused.read(cx).web_page_for_test(&plain);
            page.expect("its page")
                .update(cx, |page, cx| page.focus_page(handle, cx));
        })
        .expect("its window");
    old.turn();
    old.press(&group);
    // A Browser beside it shows, with nothing in it.
    let target = WindowTarget::Group(group.clone());
    old.update(|app, _, cx| app.open_in_window(RightPanelTab::Browser, &target, cx));
    old.turn();
    old.page_of_panel(&group, 1);
    let pages = old.pages();
    assert_eq!(pages.len(), 2);

    let channel = old.prewarm();
    let (ids, asked) = (pages, group);
    let new = launch(&stage, &channel, register, move |new| {
        new.until("its pages", |new| new.pages().len() == 2);
        assert_eq!(new.pages(), ids);
        [plain.as_str(), asked.as_str()].map(|id| {
            let frame = json!({
                "requestId": "r", "threadId": "t", "panel": "addon", "focusWindow": false,
                "groupAction": {"kind": "close", "id": id},
            });
            let frame = conn_contract::from_json(frame).expect("a request");
            let reply =
                new.update(|app, _, cx| app.dispatch_group_action_for_test(frame, None, cx));
            let answer = new.cx.foreground_executor().block_test(reply);
            let answer = answer.expect("an answer").response.panel;
            let names = |error: String| error.contains(plain.as_str()) && error.contains("typed");
            (answer.error.is_some_and(names), new.pages() == ids)
        })
    });
    old.ready();
    old.click();
    assert!(old.finish(|_| {}), "the new copy took over");
    let kept = new.join().expect("the new copy").expect("it took over");
    assert_eq!(kept, [(true, true); 2], "refused by name, every page there");
    old.all_keys_reached(&stage.host, page);
    assert_eq!(stage.host.controller(page), Some(NEW));
}

/// An agent's call never ends, so the update gives up before it seals a page: what was typed
/// meanwhile reaches the old page, once and in order.
#[gpui_kit::test]
fn keys_typed_before_the_update_gives_up_come_back(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().expect("tempdir");
    let stage = Stage::new(&temp);
    let mut old = Old::start(cx, &stage);
    let group = old.open(RightPanelTab::Browser);
    let page = old.page_of(&group);
    old.focus(&group);
    let channel = old.prewarm();
    let new = launch(&stage, &channel, |_| {}, |_| ());
    old.ready();
    let busy = handover::try_admit_agent_call().expect("a call");
    old.click();
    assert!(old.read(|app, _| app.handover.state == HandoverUiState::WaitingForAgent));
    // Clicked again: it starts without waiting for the call.
    old.click();
    let mut files = false;
    let took_over = old.finish(|old| {
        files |= channel.join(handover::GO).exists() || channel.join(handover::DONE).exists();
        old.press(&group);
    });
    assert!(!took_over && !files, "neither GO nor DONE");
    assert!(old.typed.len() > 10, "a while: {}", old.typed);
    old.press(&group);
    old.turn();
    old.all_keys_reached(&stage.host, page);
    assert_eq!(stage.host.controller(page), Some(OLD));
    assert_eq!(new.join().expect("the new copy"), None);
    drop(busy);
}

/// A page cannot be promoted, and the user goes on typing while the new copy leaves and the pages
/// come back: every key arrives once and in order, from before, during and after. The host may take
/// longer to answer than anything waits for it: meanwhile the windows work, and then so do the pages.
#[gpui_kit::test]
fn keys_typed_while_the_pages_come_back_keep_their_order(cx: &mut TestAppContext) {
    let temp = tempfile::tempdir().expect("tempdir");
    let stage = Stage::new(&temp);
    stage.may_exit.store(false, Ordering::Release);
    let mut old = Old::start(cx, &stage);
    let typing = old.open(RightPanelTab::Browser);
    let other = old.open(RightPanelTab::Browser);
    let page = old.page_of(&typing);
    let refused = old.page_of(&other);
    old.focus(&typing);
    old.press(&typing);
    stage.host.refuse(NEW, refused);
    let channel = old.prewarm();
    let new = launch(&stage, &channel, |_| {}, |_| ());
    old.ready();
    old.click();
    let (mut leaving, mut held, mut worked) = (0, None, false);
    let took_over = old.finish(|old| {
        old.press(&typing);
        if cutover::outcome_exists(&channel) && leaving == 0 {
            // From here the new copy only has to exit, and then the pages come back.
            stage.host.hold_control(true);
            leaving = old.typed.len();
        }
        if leaving > 0 && old.typed.len() == leaving + 8 {
            stage.may_exit.store(true, Ordering::Release);
        }
        if stage.exited.load(Ordering::Acquire) {
            let since = *held.get_or_insert_with(Instant::now);
            if since.elapsed() > STALL {
                stage.host.hold_control(false);
            } else if since.elapsed() > STALL / 2 && !worked {
                // Giving a frozen page the focus waits for nothing, and it has it afterwards.
                old.focus(&other);
                worked = since.elapsed() < STALL && !handover::handed_over();
            }
        }
    });
    assert!(!took_over);
    assert!(leaving > 0 && held.is_some(), "typed through all of it");
    assert!(worked, "the windows did not wait for the host");
    old.press(&typing);
    old.turn();
    old.all_keys_reached(&stage.host, page);
    assert_eq!(stage.host.controller(page), Some(OLD));
    assert_eq!(stage.host.controller(refused), Some(OLD));
    assert_eq!(stage.host.focused(refused), Some(true));
    assert_eq!(new.join().expect("the new copy"), None);
}

impl Old {
    /// The page of panel `place` of `group`, once it is there.
    fn page_of_panel(&mut self, group: &WindowGroupId, place: usize) -> PageId {
        let window = self.window(group);
        let panel = window.panels[place].clone();
        let groups = self.read(|app, _| app.panel_groups_for_test());
        let show = |old: &mut Self, panel: &WindowPanelId| {
            old.cx.update(|cx| {
                groups.update(cx, |groups, cx| {
                    groups.change(cx, |groups| groups.select(panel));
                });
            });
            old.turn();
        };
        show(self, &panel);
        if !self.pages().iter().any(|(id, _)| *id == panel) {
            // A new tab has no page before it has an address.
            let view = window.view;
            self.cx.update(|cx| {
                let page = view.read(cx).browser_for_test(&panel).expect("a browser");
                page.update(cx, |page, cx| page.navigate("https://old.test/", cx));
            });
        }
        self.until("its page", |old| {
            old.pages().iter().any(|(id, _)| *id == panel)
        });
        let pages = self.pages();
        let page = pages.iter().find(|(id, _)| *id == panel).expect("a page").1;
        show(self, &window.panels[window.panels.len() - 1]);
        PageId(page)
    }
}

/// Keys count as activity in every window, also those a page or an editor takes: a reload by
/// itself waits its whole time after the last one.
#[gpui_kit::test]
fn typing_in_a_panel_window_keeps_a_ready_update_waiting(cx: &mut TestAppContext) {
    use super::auto_reload::AUTO_RELOAD_IDLE;
    use crate::handover::{
        Foreground, NativeBusy, ObserverReport, TEST_FOREGROUND, TEST_NATIVE_BUSY,
    };
    let temp = tempfile::tempdir().expect("tempdir");
    let stage = Stage::new(&temp);
    let mut old = Old::start(cx, &stage);
    let group = old.open(RightPanelTab::Browser);
    let page = old.page_of(&group);
    let sql = old.open(RightPanelTab::Database);
    TEST_FOREGROUND.set(Some(Foreground {
        frontmost_pid: Some(std::process::id()),
        on_active_space: Some(true),
    }));
    TEST_NATIVE_BUSY.set(Some(NativeBusy {
        pointer_down: Some(false),
        ime_composing: Some(false),
        modal_open: Some(false),
        file_picker_open: Some(false),
    }));
    let channel = old.prewarm();
    let _held = handover::hold_lock(&channel, handover::INCOMING_LOCK).expect("its lock");
    old.update(|app, _, _| {
        app.reload_prefs.auto_reload_when_idle = true;
        let warm = app.handover.prewarm.as_mut().expect("warm");
        warm.task = None;
        warm.started = Some(cutover::own_identity());
        warm.ready = true;
        warm.observer = Some(ObserverReport::Painted);
    });
    // Whether the reload would start now: the real clock of the real input, and no more.
    let reloads = |old: &mut Old| {
        old.update(|app, window, cx| {
            app.poll_auto_reload(window, cx);
            app.last_auto_reload_blocker.is_none()
                || app.last_auto_reload_blocker
                    != Some(super::auto_reload::AutoReloadBlocker::NotIdleLongEnough)
        })
    };
    let moment = Duration::from_millis(500);
    for window in [&group, &sql] {
        conn_ui::activity::pass_for_test(AUTO_RELOAD_IDLE - moment);
        old.focus_any(window);
        conn_ui::activity::pass_for_test(moment * 2);
        old.press(window);
        assert!(!reloads(&mut old), "a key was pressed just now");
        conn_ui::activity::pass_for_test(AUTO_RELOAD_IDLE - moment);
        assert!(!reloads(&mut old), "and the whole time has not passed");
    }
    old.until("the page's key", |_| !stage.host.typed(page).is_empty());
    conn_ui::activity::pass_for_test(moment * 2);
    assert!(reloads(&mut old), "ten seconds after the last key");
    TEST_FOREGROUND.set(None);
    TEST_NATIVE_BUSY.set(None);
}

impl Old {
    /// Gives what the window of `group` shows the keyboard: its page, or the SQL editor.
    fn focus_any(&mut self, group: &WindowGroupId) {
        let window = self.window(group);
        let panel = window.panels[0].clone();
        self.cx
            .update_window(window.handle, |_, handle, cx| {
                let view = window.view.read(cx);
                let (page, sql) = (
                    view.browser_for_test(&panel),
                    view.database_for_test(&panel),
                );
                if let Some(page) = page {
                    page.update(cx, |page, cx| page.focus_page(handle, cx));
                } else if let Some(page) = sql {
                    page.update(cx, |page, cx| page.focus_sql_for_test(handle, cx));
                }
            })
            .expect("its window");
        self.turn();
    }
}
