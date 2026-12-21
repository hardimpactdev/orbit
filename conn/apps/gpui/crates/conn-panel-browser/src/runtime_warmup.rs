//! Starts the persistent CEF host the first time something needs it: a Browser tab, an agent's
//! page or an embedded document. Commander links no Chromium; it launches `conn-cef-host`
//! (`Commander CEF Host.app` inside an official bundle) and drives its pages over an
//! authenticated socket ([`HostRuntime`]). Until the first use no host process runs.
//!
//! The launch runs on a background thread (`HostSession::connect_or_start`, through [`commander_launcher`]): Commander first
//! attaches to a host that already serves its profile (one an earlier Commander left running),
//! replaces one of another build, and only then launches one, which downloads and verifies CEF
//! itself on first run (`--install-if-missing`) and reports its progress. A host that dies fails
//! its pages, and the next use starts a clean one; a host that left on its idle exit is simply
//! started again on the next use. Tests and `CONN_GPUI_NO_CEF=1` never start it.
//!
//! How the process leaves its host when it quits is [`HostQuitMode`]: an explicit quit (Quit,
//! `Cmd+Q`, the last window, a refused or cancelled handover) shuts it down ([`shutdown`]); an
//! update restart or a completed handover detaches ([`detach`]) so the next Commander reattaches
//! to it. Either cancels a start under way.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use conn_web::host_runtime::{HostRuntime, QuitMode, commander_launch, commander_launcher};
use conn_web::{WebError, WebRuntimeState};
use gpui_kit::{App, AsyncApp};

static BEGUN: AtomicBool = AtomicBool::new(false);
/// Set while another Conn still holds the browser profile (an update handover): a start waits
/// for [`release_hold`] instead of failing on the profile lock.
static HELD: AtomicBool = AtomicBool::new(false);
/// A start was asked for while [`HELD`].
static WANTED: AtomicBool = AtomicBool::new(false);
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
    BEGUN.load(Ordering::Acquire)
}

/// How many times something on this thread asked for Chromium so far.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn requests() -> usize {
    REQUESTS.with(std::cell::Cell::get)
}

/// After launch, checks on a background thread which host this Commander would launch, so a
/// bundle whose host does not verify is known before the first use. Starts no process.
pub fn prepare_after_launch() {
    // A web-panel service an earlier Commander left running is looked for (never started).
    crate::panel_service::prepare_after_launch();
    if disabled() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("conn-web-prepare".into())
        .spawn(|| match launch_config() {
            Err(WebError::Integrity(why)) => {
                INTEGRITY_FAILED.store(true, Ordering::Release);
                log::error!("the bundled CEF host does not verify: {why}");
            }
            Err(err) => log::debug!("the CEF host is not available yet: {err}"),
            Ok(_) => {}
        });
    if let Err(err) = spawned {
        log::debug!("could not start the CEF host check thread: {err}");
    }
}

fn launch_config() -> Result<
    (
        conn_web::host_client::HostCommand,
        conn_web::host_client::HostOptions,
    ),
    WebError,
> {
    let exe = std::env::current_exe()?;
    commander_launch(&exe)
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

/// Starts Chromium for its first user: a Browser tab, an agent's page or an embedded document.
/// Does nothing while a start is under way or CEF is up, and tries again after a failure.
pub fn begin(cx: &mut App) {
    #[cfg(any(test, feature = "test-support"))]
    REQUESTS.with(|requests| requests.set(requests.get() + 1));
    if disabled() {
        return;
    }
    if HELD.load(Ordering::Acquire) {
        WANTED.store(true, Ordering::Release);
        return;
    }
    begin_inner(cx);
}

/// Holds every start until [`release_hold`], while another process still holds the browser
/// profile. Surfaces that asked meanwhile keep waiting, and start once it is released.
pub fn hold() {
    HELD.store(true, Ordering::Release);
    crate::panel_service::hold();
}

/// Ends [`hold`], and makes the start asked for meanwhile.
pub fn release_hold(cx: &mut App) {
    crate::panel_service::release_hold();
    if HELD.swap(false, Ordering::AcqRel) && WANTED.swap(false, Ordering::AcqRel) && !disabled() {
        begin_inner(cx);
    }
}

fn begin_inner(cx: &mut App) {
    let runtime = HostRuntime::global();
    if runtime.is_running() || runtime.is_quitting() {
        return;
    }
    if BEGUN.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Ok(mut failure) = FAILURE.lock() {
        *failure = None;
    }
    let (tx, rx) = futures::channel::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("conn-web-warmup".into())
        .spawn(move || {
            let started = std::time::Instant::now();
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
            Ok(Ok(_generation)) => BEGUN.store(false, Ordering::Release),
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
    BEGUN.store(false, Ordering::Release);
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
        prepare_after_launch();
        assert!(!active());
        assert_eq!(failure(), None);
        assert!(!HostRuntime::global().is_starting());
    }

    #[test]
    fn the_launch_preparation_never_asks_for_chromium() {
        let before = requests();
        prepare_after_launch();
        assert_eq!(
            requests(),
            before,
            "launch prepares files only; Chromium waits for its first use"
        );
    }
}
