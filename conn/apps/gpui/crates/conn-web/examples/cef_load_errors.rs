//! Proves that Chromium's real load callbacks reach a page's load state.
//!
//! Usage:
//!   cargo run -p conn-web --example cef_load_errors
//!
//! Starts a local HTTP listener (`/ok` answers 200, `/missing` answers 404) and finds a port
//! nothing listens on. Then, in one offscreen view wired the way a web panel's surface is (each
//! `on_load_start`, `on_load_error` and `on_load_end` stamped with a [`LoadStamp`] and applied to
//! a [`PageLoadState`]), it checks in turn:
//!
//! 1. a refused connection, which Chromium reports before the page commits, is a failure;
//! 2. a following load of `/ok`, as a Retry makes it, clears it;
//! 3. an HTTP 404 from the listener is a failure;
//! 4. a following load of `/ok` clears it again.
//!
//! Prints each step and exits 0; any failed assertion, a runtime failure or 60 s without an
//! answer exits 1.

#[cfg(target_os = "macos")]
mod mac {
    use conn_web::{
        BrowserProfile, BrowserView, LoadOutcome, LoadReport, LoadSignal, PageFailure,
        PageLoadState, ProfileStatus, Rect, StartOptions, WebRuntime, WebRuntimeState,
    };
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    unsafe extern "C" {
        fn conn_smoke_init_app();
        fn conn_smoke_schedule_timer(
            interval_seconds: f64,
            callback: extern "C" fn(*mut c_void),
            ctx: *mut c_void,
        );
        fn conn_smoke_run_app();
    }

    /// What each step loads and what it must end in.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Expect {
        Refused,
        NotFound,
        Loaded,
    }

    struct Step {
        url: String,
        expect: Expect,
    }

    struct State {
        profile_dir: PathBuf,
        view: Option<BrowserView>,
        load: PageLoadState,
        steps: Vec<Step>,
        /// The step under way, once `about:blank` painted.
        current: Option<usize>,
        started_at: Instant,
        step_started_at: Instant,
        done: Option<i32>,
    }

    /// The web panel whose own profile the view runs in, as the app gives each panel id.
    const PANEL_ID: &str = "cef-load-errors-panel";

    /// Reports from Chromium's threads, drained on the main thread as the surface does.
    static REPORTS: Mutex<Vec<LoadReport>> = Mutex::new(Vec::new());

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    fn push(report: LoadReport) {
        if let Ok(mut reports) = REPORTS.lock() {
            reports.push(report);
        }
    }

    fn serve(listener: TcpListener) {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || answer(stream));
        }
    }

    fn answer(mut stream: TcpStream) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buffer = [0_u8; 4096];
        let read = stream.read(&mut buffer).unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]);
        let path = request.split_whitespace().nth(1).unwrap_or("/");
        let (status, body) = if path.starts_with("/ok") {
            ("200 OK", "<!doctype html><title>ok</title><p>ok</p>")
        } else {
            (
                "404 Not Found",
                "<!doctype html><title>missing</title><p>missing</p>",
            )
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    /// A loopback port nothing listens on: bound, then released.
    fn refused_port() -> Option<u16> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        drop(listener);
        Some(port)
    }

    fn check(expect: Expect, step_url: &str, outcome: &LoadOutcome) -> Result<(), String> {
        match (expect, outcome) {
            (Expect::Refused, LoadOutcome::Failed(PageFailure::Network(error)))
                if error.code == -102 =>
            {
                Ok(())
            }
            (Expect::NotFound, LoadOutcome::Failed(PageFailure::Http { status: 404, .. })) => {
                Ok(())
            }
            (Expect::Loaded, LoadOutcome::Loaded { url }) if url == step_url => Ok(()),
            _ => Err(format!("expected {expect:?}, got {outcome:?}")),
        }
    }

    fn finish(state: &mut State, code: i32) {
        if let Some(view) = state.view.take() {
            view.close();
        }
        state.done = Some(code);
    }

    fn tick(state: &mut State) {
        if state.started_at.elapsed() > Duration::from_secs(60)
            || (state.current.is_some()
                && state.step_started_at.elapsed() > Duration::from_secs(20))
        {
            eprintln!("cef_load_errors: FAIL timed out waiting for an answer");
            return finish(state, 1);
        }
        match WebRuntime::global().state() {
            WebRuntimeState::Failed(why) => {
                eprintln!("cef_load_errors: FAIL Chromium failed: {why}");
                return finish(state, 1);
            }
            WebRuntimeState::Running => {}
            _ => return,
        }
        let Some(view) = state.view.as_ref() else {
            let bounds = Rect {
                x: 0.0,
                y: 0.0,
                width: 640.0,
                height: 480.0,
            };
            // As a web panel's surface does: wait until Chromium has loaded the panel's own
            // profile, then make the view in it and nowhere else.
            let profile = BrowserProfile::panel(PANEL_ID);
            match WebRuntime::global().open_profile(&profile) {
                Ok(ProfileStatus::Ready) => {}
                Ok(ProfileStatus::Opening) => return,
                Err(err) => {
                    eprintln!("cef_load_errors: FAIL the panel profile did not open: {err}");
                    return finish(state, 1);
                }
            }
            match BrowserView::create(bounds, 2.0, "about:blank", &profile) {
                Ok(view) => {
                    // Wired as `IsolatedSurface` wires a web panel: main-frame callbacks only.
                    let stamp = state.load.stamp();
                    let start_stamp = stamp.clone();
                    view.on_load_start(move |_| push(start_stamp.report(LoadSignal::Started)));
                    let error_stamp = stamp.clone();
                    view.on_load_error(move |error, main_frame| {
                        push(error_stamp.report(LoadSignal::Failed {
                            error: error.clone(),
                            main_frame,
                        }));
                    });
                    view.on_load_end(move |url, status| {
                        push(stamp.report(LoadSignal::Finished {
                            url: url.to_owned(),
                            status,
                        }));
                    });
                    state.view = Some(view);
                }
                Err(err) => {
                    eprintln!("cef_load_errors: FAIL could not create a view: {err}");
                    finish(state, 1);
                }
            }
            return;
        };

        let reports = REPORTS
            .lock()
            .map(|mut reports| std::mem::take(&mut *reports))
            .unwrap_or_default();
        let Some(index) = state.current else {
            if view.load_count() > 0 && !view.is_loading() && view.frame_generation() > 0 {
                start_step(state, 0);
            }
            return;
        };
        for report in reports {
            let Some(outcome) = state.load.apply(report) else {
                continue;
            };
            let step = &state.steps[index];
            // `about:blank` of the view's creation may still report: only this step's page counts.
            if matches!(&outcome, LoadOutcome::Loaded { url } if url == "about:blank") {
                continue;
            }
            match check(step.expect, &step.url, &outcome) {
                Ok(()) => {
                    eprintln!(
                        "cef_load_errors: ok  {:?} {} -> {}",
                        step.expect,
                        step.url,
                        describe(state.load.failure())
                    );
                    if index + 1 == state.steps.len() {
                        eprintln!("cef_load_errors: all {} steps passed", state.steps.len());
                        return finish(state, 0);
                    }
                    return start_step(state, index + 1);
                }
                Err(why) => {
                    eprintln!("cef_load_errors: FAIL {} {why}", step.url);
                    return finish(state, 1);
                }
            }
        }
    }

    fn describe(failure: Option<&PageFailure>) -> String {
        failure.map_or_else(
            || "loaded, no failure".to_owned(),
            |failure| format!("{} ({})", failure.message(), failure.detail()),
        )
    }

    fn start_step(state: &mut State, index: usize) {
        // A host's Retry: a new attempt, then the load.
        state.load.begin_attempt();
        state.current = Some(index);
        state.step_started_at = Instant::now();
        if let Some(view) = state.view.as_ref() {
            view.load_url(&state.steps[index].url);
        }
    }

    extern "C" fn on_tick(_ctx: *mut c_void) {
        let exit = STATE.with(|cell| {
            let mut guard = cell.borrow_mut();
            let state = guard.as_mut()?;
            if state.done.is_none() {
                tick(state);
            }
            let code = state.done?;
            let _ = std::fs::remove_dir_all(&state.profile_dir);
            Some(code)
        });
        if let Some(code) = exit {
            let _ = std::io::stdout().flush();
            let _ = std::io::stderr().flush();
            // SAFETY: Output is flushed and the temporary profile removed; `_exit` avoids
            // Chromium's C++ atexit and run-loop traps when a short-lived check ends.
            unsafe { libc::_exit(code) };
        }
    }

    pub(super) fn run() -> i32 {
        let early_zone_status = conn_web::register_early_malloc_zone();
        if !early_zone_status.is_verified_at_slot_zero() {
            eprintln!(
                "cef_load_errors: cannot start CEF without the slot-0 early malloc zone ({early_zone_status:?})"
            );
            return 1;
        }
        if let Some(code) = conn_web::maybe_run_subprocess() {
            return code;
        }

        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(err) => {
                eprintln!("cef_load_errors: could not start the listener: {err}");
                return 1;
            }
        };
        let Some(port) = listener.local_addr().ok().map(|addr| addr.port()) else {
            eprintln!("cef_load_errors: the listener has no port");
            return 1;
        };
        std::thread::spawn(move || serve(listener));
        let Some(refused) = refused_port() else {
            eprintln!("cef_load_errors: could not find a free port");
            return 1;
        };
        let ok = format!("http://127.0.0.1:{port}/ok");
        let steps = vec![
            Step {
                url: format!("http://127.0.0.1:{refused}/panel"),
                expect: Expect::Refused,
            },
            Step {
                url: ok.clone(),
                expect: Expect::Loaded,
            },
            Step {
                url: format!("http://127.0.0.1:{port}/missing"),
                expect: Expect::NotFound,
            },
            Step {
                url: ok,
                expect: Expect::Loaded,
            },
        ];

        let runtime = WebRuntime::global();
        if let Err(err) = runtime.ensure_installed(|pct| {
            eprintln!("cef_load_errors: downloading CEF ({pct}%)");
        }) {
            eprintln!("cef_load_errors: ensure_installed failed: {err}");
            return 1;
        }
        // SAFETY: Called on the main thread to initialize NSApplication for the run loop.
        unsafe { conn_smoke_init_app() };
        let profile_dir = std::env::temp_dir().join(format!(
            "conn-web-load-errors-profile-{}",
            std::process::id()
        ));
        let options = StartOptions {
            remote_debugging_port: None,
            profile_dir: Some(profile_dir.clone()),
        };
        if let Err(err) = runtime.start_with_options(options) {
            eprintln!("cef_load_errors: start failed: {err}");
            let _ = std::fs::remove_dir_all(&profile_dir);
            return 1;
        }
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(State {
                profile_dir,
                view: None,
                load: PageLoadState::default(),
                steps,
                current: None,
                started_at: Instant::now(),
                step_started_at: Instant::now(),
                done: None,
            });
        });
        // SAFETY: Registers a repeating main-thread CFRunLoopTimer with a valid function pointer.
        unsafe { conn_smoke_schedule_timer(0.05, on_tick, std::ptr::null_mut()) };
        // SAFETY: Runs NSApplication on the main thread until `on_tick` exits.
        unsafe { conn_smoke_run_app() };
        1
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    std::process::exit(mac::run());
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("cef_load_errors is only supported on macOS");
        std::process::exit(1);
    }
}
