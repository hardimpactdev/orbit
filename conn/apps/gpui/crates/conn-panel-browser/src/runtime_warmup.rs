//! Keeps Commander CEF Host warm while Commander owns the browser profile. A handover guest
//! can only observe until takeover. The exclusive owner reuses a promoted session or starts
//! one on a background thread through [`commander_launcher`]. The host installs CEF if needed.
//!
//! New hosts keep running with no pages. An inherited host may still exit on its old idle
//! timer, so a clean exit with no views requests a bounded restart. A failed launch or lost
//! host waits for a surface to retry. Tests and `CONN_GPUI_NO_CEF` never start Chromium.
//!
//! How the process leaves its host when it quits is [`HostQuitMode`]: an explicit quit (Quit,
//! `Cmd+Q`, the last window, a refused or cancelled handover) shuts it down ([`shutdown`]); an
//! update restart or a completed handover detaches ([`detach`]) so the next Commander reattaches
//! to it. Either cancels a start under way.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use conn_web::host_runtime::{HostRuntime, QuitMode, commander_launcher};
use conn_web::{WebError, WebRuntimeState};
use gpui_kit::{App, AsyncApp};

/// Limit automatic recovery if a replacement host also exits immediately.
const REWARM_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Warmup {
    held: AtomicBool,
    begun: AtomicBool,
    settled: tokio::sync::Notify,
}

impl Warmup {
    fn try_begin(&self, runtime: &HostRuntime) -> bool {
        !self.held.load(Ordering::Acquire)
            && !runtime.is_quitting()
            && runtime.state() != WebRuntimeState::Running
            && !self.begun.swap(true, Ordering::AcqRel)
    }

    fn finish(&self) {
        self.begun.store(false, Ordering::Release);
        self.settled.notify_waiters();
    }
}

static WARMUP: Warmup = Warmup {
    held: AtomicBool::new(false),
    begun: AtomicBool::new(false),
    settled: tokio::sync::Notify::const_new(),
};

thread_local! {
    /// Called on the main thread each time a start settles: CEF runs, or the start failed.
    static SETTLED: std::cell::RefCell<Vec<Box<dyn Fn(&mut App)>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}
static FAILURE: Mutex<Option<String>> = Mutex::new(None);
#[cfg(any(test, feature = "test-support"))]
thread_local! {
    /// How many times something on this thread asked for Chromium ([`begin`]), counted even
    /// though CEF is off in tests, so a test can see which actions would start it.
    static REQUESTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether this process must never start CEF.
#[must_use]
pub fn disabled() -> bool {
    conn_ui::in_test() || std::env::var_os("CONN_GPUI_NO_CEF").is_some()
}

/// Why the last start failed before CEF could report a state of its own (helpers, framework).
#[must_use]
pub fn failure() -> Option<String> {
    FAILURE.lock().ok().and_then(|f| f.clone())
}

/// Whether this process can host agent browser tabs: false once it quit its browser host, or
/// when its bundle's host does not verify (the launch fails closed). Agents then get no desktop
/// tab from this app, so another app or the server can serve them.
#[must_use]
pub fn hosts_agent_tabs() -> bool {
    !HostRuntime::global().is_quitting() && !INTEGRITY_FAILED.load(Ordering::Acquire)
}

/// Set when the bundle's CEF host failed its integrity checks: no later start can succeed.
static INTEGRITY_FAILED: AtomicBool = AtomicBool::new(false);

/// Calls `observer` on the main thread each time a start settles.
pub fn on_settled(observer: impl Fn(&mut App) + 'static) {
    SETTLED.with(|settled| settled.borrow_mut().push(Box::new(observer)));
}

fn notify_settled(cx: &mut AsyncApp) {
    cx.update(|cx| {
        let observers = SETTLED.with(|settled| std::mem::take(&mut *settled.borrow_mut()));
        for observer in &observers {
            observer(cx);
        }
        SETTLED.with(|settled| {
            let mut settled = settled.borrow_mut();
            let added = std::mem::replace(&mut *settled, observers);
            settled.extend(added);
        });
    });
}

/// Whether a warm-up is under way (download, helpers, framework, or the start itself).
#[must_use]
pub fn active() -> bool {
    WARMUP.begun.load(Ordering::Acquire)
}

/// How many times something on this thread asked for Chromium so far.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn requests() -> usize {
    REQUESTS.with(std::cell::Cell::get)
}

/// Called once after the first window opens or the handover guest becomes exclusive.
/// The regular start already verifies the bundled host, including on an attach.
pub fn start_exclusive(cx: &mut App, exclusive: fn() -> bool) {
    if !exclusive() {
        return;
    }
    crate::panel_service::prepare_after_launch();
    if !disabled() {
        let runtime = HostRuntime::global();
        runtime.claim_exclusive(idle_wakeup(cx, runtime, exclusive));
    }
    begin(cx);
}

/// Bridge the pump to GPUI. Only one wakeup needs to be queued at a time.
fn idle_wakeup(
    cx: &mut App,
    runtime: &'static HostRuntime,
    exclusive: fn() -> bool,
) -> impl Fn() + Send + Sync + 'static + use<> {
    let (wake, mut idle) = tokio::sync::mpsc::channel(1);
    cx.spawn(async move |cx| {
        let mut last = None;
        while idle.recv().await.is_some() {
            // A host can say goodbye just before the UI receives its launch result.
            // Both the check and finish run on the UI thread.
            if active() && runtime.is_idle() {
                WARMUP.settled.notified().await;
            }
            if exclusive() && should_rewarm(runtime, &mut last, Instant::now()) {
                cx.update(begin);
            }
        }
    })
    .detach();
    move || {
        let _ = wake.try_send(());
    }
}

fn should_rewarm(runtime: &HostRuntime, last: &mut Option<Instant>, now: Instant) -> bool {
    if runtime.is_quitting()
        || !runtime.is_idle()
        || last.is_some_and(|at| now.duration_since(at) < REWARM_COOLDOWN)
    {
        return false;
    }
    *last = Some(now);
    true
}

/// How this process leaves its browser host when it quits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostQuitMode {
    /// An explicit quit: the host is asked to exit and is reaped ([`shutdown`]).
    #[default]
    Shutdown,
    /// An update restart or a completed handover: the host keeps running for the next Commander,
    /// which reattaches to it ([`detach`]).
    Detach,
}

impl HostQuitMode {
    /// Leaves the host and the web-panel service this way: [`shutdown`] or [`detach`] for the
    /// CEF host, and [`crate::panel_service::shutdown_if_started`] or
    /// [`crate::panel_service::detach_if_started`] for the service (nothing when this process
    /// never reached one).
    pub fn apply(self) {
        self.apply_to(crate::panel_service::runtime());
    }

    /// [`HostQuitMode::apply`], with the panel service runtime given.
    pub fn apply_to(self, panel_service: &crate::panel_service::PanelServiceRuntime) {
        match self {
            Self::Shutdown => {
                shutdown();
                panel_service.shutdown_if_started();
            }
            Self::Detach => {
                detach();
                panel_service.detach_if_started();
            }
        }
    }
}

/// Shuts the browser host down for good at quit: a start under way is cancelled and its child
/// reaped, a running host is asked to exit and reaped. Idempotent.
pub fn shutdown() {
    HostRuntime::global().shutdown();
}

/// Lets go of the browser host at quit and leaves it running for the next Commander: a start
/// under way is cancelled, a running session's connection closes with nothing sent, and the
/// host keeps its pages for its disconnect grace. Idempotent.
pub fn detach() {
    HostRuntime::global().detach();
}

/// How the runtime was quit, once it was.
#[must_use]
pub fn quit_mode() -> Option<HostQuitMode> {
    HostRuntime::global().quit_mode().map(|mode| match mode {
        QuitMode::Shutdown => HostQuitMode::Shutdown,
        QuitMode::Detach => HostQuitMode::Detach,
    })
}

/// Holds all starts during handover, including requests from the first render.
pub fn hold() {
    WARMUP.held.store(true, Ordering::Release);
    crate::panel_service::hold();
}

/// Ends the guest hold. [`start_exclusive`] covers all requests made while held.
pub fn release_hold() {
    crate::panel_service::release_hold();
    WARMUP.held.store(false, Ordering::Release);
}

/// Starts Chromium asynchronously or coalesces with a running host or pending start.
/// A later request from a surface can retry a failed launch.
pub fn begin(cx: &mut App) {
    #[cfg(any(test, feature = "test-support"))]
    REQUESTS.with(|requests| requests.set(requests.get() + 1));
    let runtime = HostRuntime::global();
    if disabled() || !WARMUP.try_begin(runtime) {
        return;
    }
    if let Ok(mut failure) = FAILURE.lock() {
        *failure = None;
    }
    let (tx, rx) = futures::channel::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("conn-web-warmup".into())
        .spawn(move || {
            let started = Instant::now();
            let result = match std::env::current_exe() {
                Ok(exe) => runtime.start(commander_launcher(exe)),
                Err(err) => Err(WebError::Io(err)),
            };
            log::debug!("CEF host start settled after {:?}", started.elapsed());
            let _ = tx.send(result);
        });
    if let Err(err) = spawned {
        fail(&format!(
            "could not start the Chromium warm-up thread: {err}"
        ));
        return;
    }
    cx.spawn(async move |cx| {
        match rx.await {
            Ok(Ok(_generation)) => WARMUP.finish(),
            Ok(Err(err)) => {
                if matches!(err, WebError::Integrity(_)) {
                    INTEGRITY_FAILED.store(true, Ordering::Release);
                }
                fail(&err.to_string());
            }
            Err(_) => fail("the Chromium warm-up thread ended without a result"),
        }
        notify_settled(cx);
    })
    .detach();
}

/// The runtime's state as surfaces show it.
#[must_use]
pub fn state() -> WebRuntimeState {
    HostRuntime::global().state()
}

/// Records a failure the panel shows, and allows a later tab open to try again.
fn fail(why: &str) {
    log::error!("Chromium warm-up failed: {why}");
    if let Ok(mut failure) = FAILURE.lock() {
        *failure = Some(why.to_owned());
    }
    WARMUP.finish();
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    #[gpui_kit::test]
    fn tests_never_start_chromium(cx: &mut TestAppContext) {
        assert!(disabled());
        // Not even a direct call starts a warm-up, so nothing downloads or starts CEF in tests.
        cx.update(begin);
        let before = requests();
        cx.update(|cx| start_exclusive(cx, || false));
        assert_eq!(requests(), before, "a guest cannot start Chromium");
        cx.update(|cx| start_exclusive(cx, || true));
        assert_eq!(requests(), before + 1);
        assert!(!active());
        assert_eq!(failure(), None);
        assert!(!HostRuntime::global().is_starting());
    }

    #[test]
    fn exclusive_start_coalesces_surface_requests_and_holds_them_before_takeover() {
        let warmup = Warmup::default();
        let runtime = HostRuntime::new();
        warmup.held.store(true, Ordering::Release);
        assert!(!warmup.try_begin(&runtime));
        warmup.held.store(false, Ordering::Release);
        assert!(warmup.try_begin(&runtime));
        assert!(!warmup.try_begin(&runtime));
    }

    #[gpui_kit::test]
    fn a_clean_exit_wakes_gpui_once_and_a_failed_restart_stays_failed(cx: &mut TestAppContext) {
        let runtime: &'static HostRuntime = Box::leak(Box::new(HostRuntime::new()));
        let wake = cx.update(|cx| idle_wakeup(cx, runtime, || true));
        let before = requests();
        wake();
        cx.run_until_parked();
        assert_eq!(requests(), before + 1);
        wake();
        cx.run_until_parked();
        assert_eq!(requests(), before + 1, "rapid exits are suppressed");
        assert!(
            runtime
                .start(Box::new(|_, _| {
                    Err(conn_web::host_client::LaunchError::cancelled_for_test())
                }))
                .is_err()
        );
        assert!(
            !should_rewarm(runtime, &mut None, Instant::now()),
            "failure does not retry even without a cooldown"
        );
        cx.run_until_parked();
        assert_eq!(requests(), before + 1);
        assert!(!active(), "tests never launch a host");
    }

    #[test]
    fn idle_recovery_is_immediate_but_bounded_and_stops_at_quit() {
        let runtime = HostRuntime::new();
        let mut last = None;
        let now = Instant::now();
        assert!(should_rewarm(&runtime, &mut last, now));
        assert!(!should_rewarm(
            &runtime,
            &mut last,
            now + Duration::from_secs(1)
        ));
        assert!(should_rewarm(&runtime, &mut last, now + REWARM_COOLDOWN));
        runtime.shutdown();
        assert!(!should_rewarm(
            &runtime,
            &mut last,
            now + REWARM_COOLDOWN * 2
        ));
    }
}
