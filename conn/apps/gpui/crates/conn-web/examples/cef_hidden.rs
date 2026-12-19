//! Proves that an open web panel hidden from view keeps running in real Chromium.
//!
//! Usage:
//!   cargo run -p conn-web --example cef_hidden
//!
//! Serves a page from a local HTTP listener. The page ticks a 50 ms timer, counts the messages
//! of a server-sent event stream the listener writes every 100 ms, and answers the host's
//! script calls (the bridge's way in) with a console line (the bridge's way out). One view, in
//! a web panel's own profile, then goes through:
//!
//! 1. shown, as a baseline;
//! 2. hidden as an ordinary background tab ([`HiddenMode::Suspend`]), measured only: Chromium
//!    throttles a hidden page's timers, which is what an open panel must not get;
//! 3. hidden as an open web panel ([`HiddenMode::KeepRunning`]): the timer and the stream keep
//!    their rate, every script call is answered, the page is the same document (no reload),
//!    no frame is kept, audio is muted and the page has no focus;
//! 4. shown again: painting resumes in the same document and audio is unmuted.
//!
//! Prints each measurement and exits 0; any failed check, a runtime failure or 90 s in all
//! exits 1.

#[cfg(target_os = "macos")]
mod mac {
    use conn_web::{
        BrowserProfile, BrowserView, HiddenMode, ProfileStatus, Rect, StartOptions, WebRuntime,
        WebRuntimeState,
    };
    use serde_json::Value;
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

    /// The web panel whose own profile the view runs in, as the app gives each panel id.
    const PANEL_ID: &str = "cef-hidden-panel";
    const PREFIX: &str = "cef_hidden:";
    /// The page's timer, in ticks per second (a 50 ms interval).
    const TICKS_PER_SECOND: f64 = 20.0;
    /// The listener's event stream, in messages per second (every 100 ms).
    const EVENTS_PER_SECOND: f64 = 10.0;
    /// How often the host calls into the page.
    const CALL_EVERY: Duration = Duration::from_millis(200);
    /// How long each phase is measured.
    const MEASURE: Duration = Duration::from_secs(4);
    /// Time for Chromium to apply a hide before measuring starts.
    const SETTLE: Duration = Duration::from_millis(500);
    /// A running page keeps at least this share of its nominal rates.
    const MIN_SHARE: f64 = 0.6;

    const PAGE: &str = r#"<!doctype html>
<title>cef_hidden</title>
<style>body{font:48px system-ui;margin:0;padding:24px}</style>
<div id="n">0</div>
<script>
  const id = (crypto.randomUUID ? crypto.randomUUID() : String(Math.random()));
  let ticks = 0, events = 0, calls = 0, frames = 0;
  setInterval(() => { ticks += 1; document.getElementById("n").textContent = ticks; }, 50);
  const stream = new EventSource("/events");
  stream.onmessage = () => { events += 1; };
  (function frame() { frames += 1; requestAnimationFrame(frame); })();
  window.__probe = (seq) => {
    calls += 1;
    console.log("cef_hidden:" + JSON.stringify({
      seq, id, ticks, events, calls, frames,
      visibility: document.visibilityState,
      focus: document.hasFocus(),
    }));
  };
</script>"#;

    /// One answer of the page to a host call.
    #[derive(Clone, Debug)]
    struct Report {
        seq: u64,
        id: String,
        ticks: f64,
        events: f64,
        frames: f64,
        visibility: String,
        focus: bool,
        at: Instant,
    }

    impl Report {
        fn parse(line: &str, at: Instant) -> Option<Self> {
            let value: Value = serde_json::from_str(line).ok()?;
            Some(Self {
                seq: value["seq"].as_u64()?,
                id: value["id"].as_str()?.to_owned(),
                ticks: value["ticks"].as_f64()?,
                events: value["events"].as_f64()?,
                frames: value["frames"].as_f64()?,
                visibility: value["visibility"].as_str()?.to_owned(),
                focus: value["focus"].as_bool()?,
                at,
            })
        }
    }

    /// What one phase measured, from its first answer to its last.
    #[derive(Debug)]
    struct Measured {
        ticks_per_second: f64,
        events_per_second: f64,
        frames_per_second: f64,
        calls_sent: u64,
        calls_answered: u64,
        last: Report,
    }

    impl Measured {
        fn line(&self) -> String {
            format!(
                "timer {:.1}/s (nominal {TICKS_PER_SECOND}), stream {:.1}/s (nominal {EVENTS_PER_SECOND}), \
                 animation frames {:.1}/s, calls answered {}/{}, visibility {}, focus {}",
                self.ticks_per_second,
                self.events_per_second,
                self.frames_per_second,
                self.calls_answered,
                self.calls_sent,
                self.last.visibility,
                self.last.focus,
            )
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Phase {
        Loading,
        Shown,
        Suspended,
        Recovering,
        KeptRunning,
        ShownAgain,
    }

    struct Window {
        began: Instant,
        first_seq: u64,
        sent: u64,
    }

    struct State {
        profile_dir: PathBuf,
        page_url: String,
        view: Option<BrowserView>,
        phase: Phase,
        phase_began: Instant,
        started_at: Instant,
        next_call: Instant,
        seq: u64,
        reports: Vec<Report>,
        window: Option<Window>,
        page_id: Option<String>,
        load_count: u32,
        frame_generation: u64,
        suspended: Option<Measured>,
        done: Option<i32>,
    }

    static LINES: Mutex<Vec<(String, Instant)>> = Mutex::new(Vec::new());

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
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
        if path.starts_with("/events") {
            if write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\nretry: 100\n\n"
            )
            .is_err()
            {
                return;
            }
            let mut n = 0_u64;
            loop {
                std::thread::sleep(Duration::from_millis(100));
                n += 1;
                if write!(stream, "data: {n}\n\n").is_err() || stream.flush().is_err() {
                    return;
                }
            }
        }
        let (status, body) = if path.starts_with("/page") {
            ("200 OK", PAGE)
        } else {
            ("404 Not Found", "missing")
        };
        let _ = write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }

    fn finish(state: &mut State, code: i32) {
        if let Some(view) = state.view.take() {
            view.close();
        }
        state.done = Some(code);
    }

    fn fail(state: &mut State, why: &str) {
        eprintln!("cef_hidden: FAIL {why}");
        finish(state, 1);
    }

    fn enter(state: &mut State, phase: Phase) {
        state.phase = phase;
        state.phase_began = Instant::now();
        state.window = None;
    }

    /// Opens the view once Chromium and the panel's profile are ready.
    fn open(state: &mut State) {
        let bounds = Rect {
            x: 0.0,
            y: 0.0,
            width: 480.0,
            height: 320.0,
        };
        let profile = BrowserProfile::panel(PANEL_ID);
        match WebRuntime::global().open_profile(&profile) {
            Ok(ProfileStatus::Ready) => {}
            Ok(ProfileStatus::Opening) => return,
            Err(err) => return fail(state, &format!("the panel profile did not open: {err}")),
        }
        match BrowserView::create(bounds, 2.0, &state.page_url, &profile) {
            Ok(view) => {
                view.on_console_message(|message| {
                    let Some(line) = message.strip_prefix(PREFIX) else {
                        return false;
                    };
                    if let Ok(mut lines) = LINES.lock() {
                        lines.push((line.to_owned(), Instant::now()));
                    }
                    true
                });
                state.view = Some(view);
            }
            Err(err) => fail(state, &format!("could not create a view: {err}")),
        }
    }

    /// Calls into the page on schedule and collects its answers.
    fn exchange(state: &mut State) {
        let lines = LINES
            .lock()
            .map(|mut lines| std::mem::take(&mut *lines))
            .unwrap_or_default();
        state.reports.extend(
            lines
                .iter()
                .filter_map(|(line, at)| Report::parse(line, *at)),
        );
        if Instant::now() >= state.next_call
            && let Some(view) = &state.view
        {
            state.seq += 1;
            view.execute_javascript(&format!("window.__probe && window.__probe({})", state.seq));
            state.next_call = Instant::now() + CALL_EVERY;
            if let Some(window) = &mut state.window {
                window.sent += 1;
            }
        }
    }

    /// Starts measuring once the phase has settled; returns what it measured when done.
    fn measure(state: &mut State) -> Option<Result<Measured, String>> {
        if state.phase_began.elapsed() < SETTLE {
            return None;
        }
        let Some(window) = &state.window else {
            state.window = Some(Window {
                began: Instant::now(),
                first_seq: state.seq + 1,
                sent: 0,
            });
            return None;
        };
        if window.began.elapsed() < MEASURE {
            return None;
        }
        // The last call needs a moment to come back.
        if window.began.elapsed() < MEASURE + CALL_EVERY * 2 {
            return None;
        }
        let answered: Vec<&Report> = state
            .reports
            .iter()
            .filter(|report| report.seq >= window.first_seq)
            .collect();
        let (Some(first), Some(last)) = (answered.first(), answered.last()) else {
            return Some(Err("the page answered no call".to_owned()));
        };
        let seconds = last.at.duration_since(first.at).as_secs_f64();
        if seconds <= 0.5 {
            return Some(Err(format!("the page answered over {seconds:.2} s only")));
        }
        let mut seqs: Vec<u64> = answered.iter().map(|report| report.seq).collect();
        seqs.dedup();
        Some(Ok(Measured {
            ticks_per_second: (last.ticks - first.ticks) / seconds,
            events_per_second: (last.events - first.events) / seconds,
            frames_per_second: (last.frames - first.frames) / seconds,
            calls_sent: window.sent,
            calls_answered: seqs.len() as u64,
            last: (*last).clone(),
        }))
    }

    fn same_page(state: &State, view: &BrowserView) -> Result<(), String> {
        if view.load_count() != state.load_count {
            return Err(format!(
                "the page loaded again ({} loads, {} before)",
                view.load_count(),
                state.load_count
            ));
        }
        let latest = state.reports.last().map(|report| report.id.as_str());
        if latest != state.page_id.as_deref() {
            return Err(format!(
                "the document changed: {latest:?}, was {:?}",
                state.page_id
            ));
        }
        Ok(())
    }

    fn check_kept_running(state: &State, view: &BrowserView, m: &Measured) -> Result<(), String> {
        same_page(state, view)?;
        if m.ticks_per_second < TICKS_PER_SECOND * MIN_SHARE {
            return Err(format!(
                "the hidden panel's timer slowed to {:.1}/s",
                m.ticks_per_second
            ));
        }
        if m.events_per_second < EVENTS_PER_SECOND * MIN_SHARE {
            return Err(format!(
                "the hidden panel's event stream slowed to {:.1}/s",
                m.events_per_second
            ));
        }
        if m.calls_answered + 1 < m.calls_sent {
            return Err(format!(
                "the hidden panel answered {} of {} script calls",
                m.calls_answered, m.calls_sent
            ));
        }
        if view.frame_generation() != state.frame_generation {
            return Err(format!(
                "the hidden panel painted ({} frames kept, {} when hidden)",
                view.frame_generation(),
                state.frame_generation
            ));
        }
        if !view.is_audio_muted() {
            return Err("the hidden panel's audio is not muted".to_owned());
        }
        if m.last.focus {
            return Err("the hidden panel kept keyboard focus".to_owned());
        }
        Ok(())
    }

    fn tick(state: &mut State) {
        if state.started_at.elapsed() > Duration::from_secs(90) {
            return fail(state, "timed out");
        }
        match WebRuntime::global().state() {
            WebRuntimeState::Failed(why) => return fail(state, &format!("Chromium failed: {why}")),
            WebRuntimeState::Running => {}
            _ => return,
        }
        if state.view.is_none() {
            return open(state);
        }
        exchange(state);
        let Some(view) = state.view.as_ref() else {
            return;
        };
        match state.phase {
            Phase::Loading => {
                if view.load_count() > 0
                    && !view.is_loading()
                    && view.frame_generation() > 0
                    && let Some(report) = state.reports.last()
                {
                    state.page_id = Some(report.id.clone());
                    state.load_count = view.load_count();
                    view.set_focus(true);
                    eprintln!("cef_hidden: page loaded and painted; measuring it shown");
                    enter(state, Phase::Shown);
                }
            }
            Phase::Shown => {
                let Some(result) = measure(state) else { return };
                match result {
                    Ok(m) => {
                        eprintln!("cef_hidden: shown:                  {}", m.line());
                        if m.ticks_per_second < TICKS_PER_SECOND * MIN_SHARE {
                            return fail(state, "the shown page's timer is already slow");
                        }
                        if let Some(view) = &state.view {
                            view.set_hidden(true);
                        }
                        enter(state, Phase::Suspended);
                    }
                    Err(why) => fail(state, &why),
                }
            }
            Phase::Suspended => {
                let Some(result) = measure(state) else { return };
                match result {
                    Ok(m) => {
                        eprintln!("cef_hidden: hidden as a tab (Suspend): {}", m.line());
                        state.suspended = Some(m);
                        if let Some(view) = &state.view {
                            view.set_hidden(false);
                        }
                        enter(state, Phase::Recovering);
                    }
                    Err(why) => fail(state, &why),
                }
            }
            Phase::Recovering => {
                if state.phase_began.elapsed() < Duration::from_secs(1) {
                    return;
                }
                if let Err(why) = same_page(state, view) {
                    return fail(state, &why);
                }
                view.set_focus(true);
                view.set_hidden_mode(HiddenMode::KeepRunning);
                view.set_hidden(true);
                state.frame_generation = view.frame_generation();
                enter(state, Phase::KeptRunning);
            }
            Phase::KeptRunning => {
                let Some(result) = measure(state) else { return };
                let m = match result {
                    Ok(m) => m,
                    Err(why) => return fail(state, &why),
                };
                eprintln!("cef_hidden: hidden as a panel (KeepRunning): {}", m.line());
                let Some(view) = state.view.as_ref() else {
                    return;
                };
                if let Err(why) = check_kept_running(state, view, &m) {
                    return fail(state, &why);
                }
                if let Some(suspended) = &state.suspended {
                    eprintln!(
                        "cef_hidden: KeepRunning ran the timer {:.1}x and the stream {:.1}x as often as Suspend",
                        m.ticks_per_second / suspended.ticks_per_second.max(0.01),
                        m.events_per_second / suspended.events_per_second.max(0.01),
                    );
                }
                eprintln!(
                    "cef_hidden: ok  hidden panel kept its document, timer, stream and script calls; \
                     no frame kept, audio muted, no focus"
                );
                view.set_hidden(false);
                enter(state, Phase::ShownAgain);
            }
            Phase::ShownAgain => {
                if view.frame_generation() <= state.frame_generation {
                    if state.phase_began.elapsed() > Duration::from_secs(5) {
                        return fail(state, "the panel did not paint again when shown");
                    }
                    return;
                }
                if let Err(why) = same_page(state, view) {
                    return fail(state, &why);
                }
                if view.is_audio_muted() {
                    return fail(state, "the shown panel is still muted");
                }
                eprintln!(
                    "cef_hidden: ok  shown again: painting resumed in the same document, unmuted"
                );
                eprintln!("cef_hidden: all checks passed");
                finish(state, 0);
            }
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
                "cef_hidden: cannot start CEF without the slot-0 early malloc zone ({early_zone_status:?})"
            );
            return 1;
        }
        if let Some(code) = conn_web::maybe_run_subprocess() {
            return code;
        }

        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(err) => {
                eprintln!("cef_hidden: could not start the listener: {err}");
                return 1;
            }
        };
        let Some(port) = listener.local_addr().ok().map(|addr| addr.port()) else {
            eprintln!("cef_hidden: the listener has no port");
            return 1;
        };
        std::thread::spawn(move || serve(listener));

        let runtime = WebRuntime::global();
        if let Err(err) = runtime.ensure_installed(|pct| {
            eprintln!("cef_hidden: downloading CEF ({pct}%)");
        }) {
            eprintln!("cef_hidden: ensure_installed failed: {err}");
            return 1;
        }
        // SAFETY: Called on the main thread to initialize NSApplication for the run loop.
        unsafe { conn_smoke_init_app() };
        // Canonical, so the profile's cache folders sit beneath Chromium's root as it requires.
        let temp =
            std::fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
        let profile_dir = temp.join(format!("conn-web-hidden-profile-{}", std::process::id()));
        let options = StartOptions {
            remote_debugging_port: None,
            profile_dir: Some(profile_dir.clone()),
        };
        if let Err(err) = runtime.start_with_options(options) {
            eprintln!("cef_hidden: start failed: {err}");
            let _ = std::fs::remove_dir_all(&profile_dir);
            return 1;
        }
        let now = Instant::now();
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(State {
                profile_dir,
                page_url: format!("http://127.0.0.1:{port}/page"),
                view: None,
                phase: Phase::Loading,
                phase_began: now,
                started_at: now,
                next_call: now,
                seq: 0,
                reports: Vec::new(),
                window: None,
                page_id: None,
                load_count: 0,
                frame_generation: 0,
                suspended: None,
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
        eprintln!("cef_hidden is only supported on macOS");
        std::process::exit(1);
    }
}
