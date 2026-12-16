//! Proves that web panels get Chromium profiles of their own while Browser views share one.
//!
//! Usage:
//!   cargo run --locked -p conn-web --example cef_profile_isolation
//!
//! The parent process serves a probe page from one loopback origin and runs this example twice
//! on one temporary profile root, each run in its own process group:
//!
//! 1. `write`: opens two hosts of panel `probe-a`, one host of panel `probe-b` and two Browser
//!    views, all at the probe origin, through [`BrowserView::create`] and [`BrowserProfile`], the
//!    code the app's panels and Browser tabs use. `probe-a`'s first host, `probe-b` and the first
//!    Browser view each write a persistent cookie, a session cookie, a localStorage value, an
//!    IndexedDB record and a cached response. Every view then reads every writer's values: each is
//!    present exactly in the views that share the writer's profile. It also checks that the two
//!    panel ids' page processes differ from each other and from the Browser views', and that a
//!    panel whose profile folder cannot be made gets an error and no view.
//! 2. After that process and every Chromium helper it started have exited, `verify` opens the
//!    same views on the same profile root and reads again: every value persisted, still only in
//!    its own profile.
//!
//! Exits non-zero on any failed assertion.

#[cfg(target_os = "macos")]
mod mac_isolation {
    use conn_web::{
        BrowserProfile, BrowserView, CdpHandle, ProfileStatus, Rect, StartOptions, WebError,
        WebRuntime, WebRuntimeState,
    };
    use serde_json::{Value, json};
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::mpsc;
    use std::sync::{Arc, Mutex};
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

    const PANEL_A: &str = "probe-a";
    const PANEL_B: &str = "probe-b";
    const PANEL_BLOCKED: &str = "probe-blocked";
    const RUN_TIMEOUT: Duration = Duration::from_secs(150);
    const CDP_TIMEOUT: Duration = Duration::from_secs(20);

    /// Which profile a view shares: views in one group must see each other's values.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Group {
        PanelA,
        PanelB,
        Browser,
    }

    struct ViewSpec {
        label: &'static str,
        group: Group,
        /// The value tag this view writes, if it is its group's writer.
        writes: Option<&'static str>,
    }

    const VIEWS: [ViewSpec; 5] = [
        ViewSpec {
            label: "panel probe-a host 1",
            group: Group::PanelA,
            writes: Some("a"),
        },
        ViewSpec {
            label: "panel probe-a host 2",
            group: Group::PanelA,
            writes: None,
        },
        ViewSpec {
            label: "panel probe-b",
            group: Group::PanelB,
            writes: Some("b"),
        },
        ViewSpec {
            label: "browser view 1",
            group: Group::Browser,
            writes: Some("s"),
        },
        ViewSpec {
            label: "browser view 2",
            group: Group::Browser,
            writes: None,
        },
    ];

    /// Each writer's tag and the group that holds its values.
    const TAGS: [(&str, Group); 3] = [
        ("a", Group::PanelA),
        ("b", Group::PanelB),
        ("s", Group::Browser),
    ];

    fn profile_for(group: Group) -> BrowserProfile {
        match group {
            Group::PanelA => BrowserProfile::panel(PANEL_A),
            Group::PanelB => BrowserProfile::panel(PANEL_B),
            Group::Browser => BrowserProfile::Shared,
        }
    }

    // ---------------------------------------------------------------- parent: server and runs

    pub(super) fn run_parent() -> i32 {
        let runtime = WebRuntime::global();
        if let Err(err) = runtime.ensure_installed(|pct| {
            eprintln!("cef_profile_isolation: downloading CEF ({pct}%)");
        }) {
            eprintln!("cef_profile_isolation: ensure_installed failed: {err}");
            return 1;
        }
        let listener = match TcpListener::bind("127.0.0.1:0") {
            Ok(listener) => listener,
            Err(err) => {
                eprintln!("cef_profile_isolation: cannot serve the probe page: {err}");
                return 1;
            }
        };
        let port = match listener.local_addr() {
            Ok(addr) => addr.port(),
            Err(err) => {
                eprintln!("cef_profile_isolation: no local address: {err}");
                return 1;
            }
        };
        std::thread::spawn(move || serve(&listener));

        let root =
            std::env::temp_dir().join(format!("conn-web-profile-isolation-{}", std::process::id()));
        if let Err(err) = std::fs::create_dir_all(&root) {
            eprintln!(
                "cef_profile_isolation: cannot make {}: {err}",
                root.display()
            );
            return 1;
        }
        // CEF compares cache folders to the root by path, so give it the real one.
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        let code = run_phases(&root, port);
        if std::env::var_os("CEF_PROFILE_ISOLATION_KEEP").is_some() {
            eprintln!("cef_profile_isolation: kept {}", root.display());
        } else {
            let _ = std::fs::remove_dir_all(&root);
        }
        if code == 0 {
            println!("cef_profile_isolation: PASS");
        } else {
            eprintln!("cef_profile_isolation: FAIL");
        }
        code
    }

    fn run_phases(root: &Path, port: u16) -> i32 {
        for phase in ["write", "verify"] {
            eprintln!("cef_profile_isolation: --- {phase} run ---");
            if let Err(why) = run_child(phase, root, port) {
                eprintln!("cef_profile_isolation: {phase} run failed: {why}");
                return 1;
            }
            if phase == "write" {
                for (what, dir) in [
                    ("the Browser profile", root.join("Default")),
                    (
                        "panel probe-a's profile",
                        conn_web::panel_profile_dir(root, PANEL_A),
                    ),
                    (
                        "panel probe-b's profile",
                        conn_web::panel_profile_dir(root, PANEL_B),
                    ),
                ] {
                    let filled = std::fs::read_dir(&dir).is_ok_and(|mut d| d.next().is_some());
                    if !filled {
                        eprintln!(
                            "cef_profile_isolation: {what} is not on disk at {}",
                            dir.display()
                        );
                        return 1;
                    }
                    eprintln!("cef_profile_isolation: ok: {what} is at {}", dir.display());
                }
            }
        }
        0
    }

    /// Runs one phase in a process group of its own and waits until every process in it,
    /// Chromium's helpers included, has exited.
    fn run_child(phase: &str, root: &Path, port: u16) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|err| err.to_string())?;
        let mut child = Command::new(exe)
            .arg("--phase")
            .arg(phase)
            .arg("--port")
            .arg(port.to_string())
            .arg("--profile")
            .arg(root)
            .process_group(0)
            .spawn()
            .map_err(|err| format!("cannot start: {err}"))?;
        let pgid = i32::try_from(child.id()).map_err(|err| err.to_string())?;
        let status = child.wait().map_err(|err| err.to_string())?;
        let began = Instant::now();
        // SAFETY: `kill` with signal 0 only checks whether any process in the group still exists.
        while unsafe { libc::kill(-pgid, 0) } == 0 {
            if began.elapsed() > Duration::from_secs(30) {
                // SAFETY: Ends what is left of the group this example started.
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
                return Err("Chromium helpers did not exit".into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        eprintln!(
            "cef_profile_isolation: {phase} run and all its Chromium processes exited ({status})"
        );
        if status.success() {
            Ok(())
        } else {
            Err(format!("exited with {status}"))
        }
    }

    fn serve(listener: &TcpListener) {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let _ = answer(stream);
            });
        }
    }

    fn answer(mut stream: TcpStream) -> std::io::Result<()> {
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut request = Vec::new();
        let mut buf = [0_u8; 4096];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") && request.len() < 64 * 1024 {
            let n = stream.read(&mut buf)?;
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
        }
        let text = String::from_utf8_lossy(&request);
        let path = text
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        let (status, cache, kind, body) = if path == "/page" {
            (
                "200 OK",
                "no-store",
                "text/html; charset=utf-8",
                "<!doctype html><title>profile probe</title><p>probe</p>".to_owned(),
            )
        } else if let Some(tag) = path.strip_prefix("/cache/") {
            (
                "200 OK",
                "public, max-age=86400",
                "text/plain",
                format!("cached-{tag}"),
            )
        } else {
            ("404 Not Found", "no-store", "text/plain", String::new())
        };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nCache-Control: {cache}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes())?;
        stream.write_all(body.as_bytes())?;
        stream.flush()
    }

    // ---------------------------------------------------------------- child: one Chromium run

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Phase {
        Write,
        Verify,
    }

    enum Step {
        WaitRuntime,
        OpenProfiles,
        WaitLoaded,
        Checking,
        Closing(Instant),
        ShuttingDown,
    }

    struct ChildState {
        phase: Phase,
        url: String,
        root: PathBuf,
        views: Vec<BrowserView>,
        step: Step,
        started_at: Instant,
        result: Arc<Mutex<Option<Result<(), String>>>>,
        exit_code: i32,
    }

    thread_local! {
        static CHILD: RefCell<Option<ChildState>> = const { RefCell::new(None) };
    }

    pub(super) fn run_child_phase(phase: &str, port: &str, root: &str) -> i32 {
        let phase = match phase {
            "write" => Phase::Write,
            "verify" => Phase::Verify,
            other => {
                eprintln!("cef_profile_isolation: unknown phase {other}");
                return 2;
            }
        };
        let root = PathBuf::from(root);
        // SAFETY: Called on the main thread to initialize NSApplication for the run loop.
        unsafe { conn_smoke_init_app() };
        let options = StartOptions {
            remote_debugging_port: None,
            profile_dir: Some(root.clone()),
        };
        if let Err(err) = WebRuntime::global().start_with_options(options) {
            eprintln!("cef_profile_isolation: start failed: {err}");
            return 1;
        }
        CHILD.with(|cell| {
            *cell.borrow_mut() = Some(ChildState {
                phase,
                url: format!("http://127.0.0.1:{port}/page"),
                root,
                views: Vec::new(),
                step: Step::WaitRuntime,
                started_at: Instant::now(),
                result: Arc::new(Mutex::new(None)),
                exit_code: 1,
            });
        });
        // SAFETY: Registers a repeating main-thread CFRunLoopTimer with a valid function pointer.
        unsafe { conn_smoke_schedule_timer(0.05, on_tick, std::ptr::null_mut()) };
        // SAFETY: Runs NSApplication on the main thread until `on_tick` exits the process.
        unsafe { conn_smoke_run_app() };
        1
    }

    fn exit_now(code: i32) -> ! {
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        // SAFETY: Output is flushed and Chromium has shut down (or failed); `_exit` skips C++
        // static destructors that CEF does not expect to run.
        unsafe { libc::_exit(code) }
    }

    extern "C" fn on_tick(_ctx: *mut c_void) {
        let exit = CHILD.with(|cell| {
            let mut guard = cell.borrow_mut();
            let state = guard.as_mut()?;
            tick(state)
        });
        if let Some(code) = exit {
            exit_now(code);
        }
    }

    /// Advances the run; `Some(code)` ends the process.
    fn tick(state: &mut ChildState) -> Option<i32> {
        let runtime = WebRuntime::global();
        if state.started_at.elapsed() > RUN_TIMEOUT {
            eprintln!("cef_profile_isolation: timed out");
            return Some(1);
        }
        match &state.step {
            Step::WaitRuntime => match runtime.state() {
                WebRuntimeState::Running => {
                    if state.phase == Phase::Write
                        && let Err(why) = check_blocked_profile(state)
                    {
                        eprintln!("cef_profile_isolation: FAILED: {why}");
                        return Some(1);
                    }
                    state.step = Step::OpenProfiles;
                }
                WebRuntimeState::Failed(why) => {
                    eprintln!("cef_profile_isolation: CEF failed: {why}");
                    return Some(1);
                }
                _ => {}
            },
            Step::OpenProfiles => {
                // What a panel's surface does: views wait until Chromium has loaded the profile.
                let mut ready = true;
                for group in [Group::PanelA, Group::PanelB, Group::Browser] {
                    match runtime.open_profile(&profile_for(group)) {
                        Ok(ProfileStatus::Ready) => {}
                        Ok(ProfileStatus::Opening) => ready = false,
                        Err(err) => {
                            eprintln!("cef_profile_isolation: FAILED: {group:?}: {err}");
                            return Some(1);
                        }
                    }
                }
                if ready {
                    if let Err(why) = open_views(state) {
                        eprintln!("cef_profile_isolation: FAILED: {why}");
                        return Some(1);
                    }
                    state.step = Step::WaitLoaded;
                }
            }
            Step::WaitLoaded => {
                if let Some(view) = state.views.iter().find(|v| v.load_error().is_some()) {
                    eprintln!(
                        "cef_profile_isolation: load error {:?}",
                        view.load_error().map(|e| e.text)
                    );
                    return Some(1);
                }
                let loaded = state.views.iter().all(|view| {
                    view.load_count() > 0 && !view.is_loading() && view.url().ends_with("/page")
                });
                if loaded {
                    let handles: Option<Vec<CdpHandle>> =
                        state.views.iter().map(BrowserView::cdp).collect();
                    let Some(handles) = handles else {
                        eprintln!("cef_profile_isolation: a view has no CDP channel");
                        return Some(1);
                    };
                    let phase = state.phase;
                    let result = state.result.clone();
                    std::thread::spawn(move || {
                        let outcome = check(phase, &handles);
                        if let Ok(mut slot) = result.lock() {
                            *slot = Some(outcome);
                        }
                    });
                    state.step = Step::Checking;
                }
            }
            Step::Checking => {
                let outcome = state.result.lock().ok().and_then(|mut slot| slot.take());
                if let Some(outcome) = outcome {
                    state.exit_code = match outcome {
                        Ok(()) => 0,
                        Err(why) => {
                            eprintln!("cef_profile_isolation: FAILED: {why}");
                            1
                        }
                    };
                    for view in state.views.drain(..) {
                        view.close();
                    }
                    state.step = Step::Closing(Instant::now());
                }
            }
            Step::Closing(since) => {
                // Let Chromium finish closing the views before it shuts down.
                if since.elapsed() > Duration::from_secs(2) {
                    if !runtime.shutdown() {
                        eprintln!("cef_profile_isolation: Chromium was not running at shutdown");
                        return Some(1);
                    }
                    state.step = Step::ShuttingDown;
                }
            }
            Step::ShuttingDown => {
                if runtime.is_shut_down() {
                    eprintln!("cef_profile_isolation: Chromium shut down");
                    return Some(state.exit_code);
                }
            }
        }
        None
    }

    const BOUNDS: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 400.0,
        height: 300.0,
    };

    /// A panel whose profile folder cannot be made gets an error and no view at all.
    fn check_blocked_profile(state: &ChildState) -> Result<(), String> {
        let blocked = conn_web::panel_profile_dir(&state.root, PANEL_BLOCKED);
        std::fs::write(&blocked, b"not a folder").map_err(|err| err.to_string())?;
        let profile = BrowserProfile::panel(PANEL_BLOCKED);
        match WebRuntime::global().open_profile(&profile) {
            Err(WebError::Profile(why)) => {
                eprintln!("cef_profile_isolation: ok: blocked panel profile refused: {why}");
            }
            other => return Err(format!("blocked profile opened: {other:?}")),
        }
        match BrowserView::create(BOUNDS, 1.0, &state.url, &profile) {
            Err(WebError::Profile(_)) => {
                eprintln!("cef_profile_isolation: ok: blocked panel got no view");
                Ok(())
            }
            Err(other) => Err(format!("blocked profile gave the wrong error: {other}")),
            Ok(view) => {
                view.close();
                Err("a panel whose profile cannot be made still got a view".into())
            }
        }
    }

    fn open_views(state: &mut ChildState) -> Result<(), String> {
        for spec in &VIEWS {
            let view = BrowserView::create(BOUNDS, 1.0, &state.url, &profile_for(spec.group))
                .map_err(|err| format!("{}: {err}", spec.label))?;
            state.views.push(view);
        }
        Ok(())
    }

    // ---------------------------------------------------------------- checks (worker thread)

    fn cdp(handle: &CdpHandle, method: &str, params: Value) -> Result<Value, String> {
        let (tx, rx) = mpsc::channel();
        handle.send(
            method,
            params,
            Box::new(move |result| {
                let _ = tx.send(result);
            }),
        );
        rx.recv_timeout(CDP_TIMEOUT)
            .map_err(|_| format!("{method} timed out"))?
    }

    fn evaluate(handle: &CdpHandle, expression: &str) -> Result<Value, String> {
        let reply = cdp(
            handle,
            "Runtime.evaluate",
            json!({ "expression": expression, "awaitPromise": true, "returnByValue": true }),
        )?;
        if let Some(details) = reply.get("exceptionDetails") {
            return Err(format!("page script threw: {details}"));
        }
        Ok(reply
            .get("result")
            .and_then(|r| r.get("value"))
            .cloned()
            .unwrap_or(Value::Null))
    }

    const IDB_OPEN: &str = r#"const r = indexedDB.open("probe", 1);
        r.onupgradeneeded = () => r.result.createObjectStore("kv");"#;

    fn write_script(tag: &str) -> String {
        format!(
            r#"(async () => {{
                document.cookie = "persist_{tag}=v_{tag}; max-age=86400; path=/";
                document.cookie = "session_{tag}=v_{tag}; path=/";
                localStorage.setItem("ls_{tag}", "v_{tag}");
                await new Promise((ok, fail) => {{
                    {IDB_OPEN}
                    r.onerror = () => fail(String(r.error));
                    r.onsuccess = () => {{
                        const db = r.result;
                        const tx = db.transaction("kv", "readwrite");
                        tx.objectStore("kv").put("v_{tag}", "idb_{tag}");
                        tx.oncomplete = () => {{ db.close(); ok(); }};
                        tx.onerror = () => fail(String(tx.error));
                    }};
                }});
                const res = await fetch("/cache/{tag}");
                return res.ok && (await res.text()) === "cached-{tag}";
            }})()"#
        )
    }

    fn read_script(tag: &str) -> String {
        format!(
            r#"(async () => {{
                const cookies = document.cookie.split("; ");
                const idb = await new Promise((ok) => {{
                    {IDB_OPEN}
                    r.onerror = () => ok(false);
                    r.onsuccess = () => {{
                        const db = r.result;
                        const get = db.transaction("kv").objectStore("kv").get("idb_{tag}");
                        get.onsuccess = () => {{ db.close(); ok(get.result === "v_{tag}"); }};
                        get.onerror = () => {{ db.close(); ok(false); }};
                    }};
                }});
                let cache = false;
                try {{
                    const res = await fetch("/cache/{tag}", {{ cache: "only-if-cached", mode: "same-origin" }});
                    cache = res.ok && (await res.text()) === "cached-{tag}";
                }} catch (_) {{}}
                return {{
                    cookie: cookies.includes("persist_{tag}=v_{tag}"),
                    session_cookie: cookies.includes("session_{tag}=v_{tag}"),
                    local_storage: localStorage.getItem("ls_{tag}") === "v_{tag}",
                    indexed_db: idb,
                    cache,
                }};
            }})()"#
        )
    }

    fn check(phase: Phase, handles: &[CdpHandle]) -> Result<(), String> {
        let mut failures = Vec::new();
        if phase == Phase::Write {
            for (spec, handle) in VIEWS.iter().zip(handles) {
                if let Some(tag) = spec.writes {
                    let wrote = evaluate(handle, &write_script(tag))?;
                    if wrote != Value::Bool(true) {
                        return Err(format!("{} could not write its values", spec.label));
                    }
                    eprintln!("cef_profile_isolation: {} wrote values {tag:?}", spec.label);
                }
            }
        }
        for (spec, handle) in VIEWS.iter().zip(handles) {
            for (tag, owner) in TAGS {
                let seen = evaluate(handle, &read_script(tag))?;
                let expected = spec.group == owner;
                for key in [
                    "cookie",
                    "session_cookie",
                    "local_storage",
                    "indexed_db",
                    "cache",
                ] {
                    let present = seen.get(key).and_then(Value::as_bool).unwrap_or(false);
                    if present != expected {
                        failures.push(format!(
                            "{}: {key} of {tag:?} is {} but must be {}",
                            spec.label,
                            if present { "present" } else { "absent" },
                            if expected { "present" } else { "absent" },
                        ));
                    }
                }
            }
            eprintln!(
                "cef_profile_isolation: {} read every writer's values",
                spec.label
            );
        }
        if phase == Phase::Write {
            check_processes(handles, &mut failures)?;
        }
        if failures.is_empty() {
            eprintln!("cef_profile_isolation: ok: storage isolation holds");
            Ok(())
        } else {
            Err(failures.join("\n  "))
        }
    }

    fn check_processes(handles: &[CdpHandle], failures: &mut Vec<String>) -> Result<(), String> {
        let mut pids = Vec::new();
        for (spec, handle) in VIEWS.iter().zip(handles) {
            let pid = page_process_id(handle).map_err(|why| format!("{}: {why}", spec.label))?;
            eprintln!(
                "cef_profile_isolation: {} runs in process {pid}",
                spec.label
            );
            pids.push((spec, pid));
        }
        let before = failures.len();
        for (a, a_pid) in &pids {
            for (b, b_pid) in &pids {
                if a.group != b.group && a_pid == b_pid {
                    failures.push(format!(
                        "{} and {} share page process {a_pid}",
                        a.label, b.label
                    ));
                }
            }
        }
        if failures.len() == before {
            eprintln!("cef_profile_isolation: ok: each panel id renders in processes of its own");
        }
        Ok(())
    }

    /// The process the view's main frame renders in, from the `TracingStartedInBrowser` event
    /// DevTools' own timeline reads it from.
    fn page_process_id(handle: &CdpHandle) -> Result<i64, String> {
        let (tx, rx) = mpsc::channel::<Option<Vec<Value>>>();
        let tx = Mutex::new(tx);
        let listener = handle.add_event_listener(Arc::new(move |method: &str, params: &Value| {
            let sent = match method {
                "Tracing.dataCollected" => params
                    .get("value")
                    .and_then(Value::as_array)
                    .map(|events| Some(events.clone())),
                "Tracing.tracingComplete" => Some(None),
                _ => None,
            };
            if let (Some(sent), Ok(tx)) = (sent, tx.lock()) {
                let _ = tx.send(sent);
            }
        }));
        let outcome = (|| {
            cdp(
                handle,
                "Tracing.start",
                json!({
                    "categories": "devtools.timeline,disabled-by-default-devtools.timeline",
                    "transferMode": "ReportEvents",
                }),
            )?;
            std::thread::sleep(Duration::from_millis(200));
            cdp(handle, "Tracing.end", json!({}))?;
            let mut events = Vec::new();
            loop {
                match rx.recv_timeout(CDP_TIMEOUT) {
                    Ok(Some(batch)) => events.extend(batch),
                    Ok(None) => break,
                    Err(_) => return Err("the trace never completed".to_owned()),
                }
            }
            events
                .iter()
                .filter(|e| {
                    e.get("name").and_then(Value::as_str) == Some("TracingStartedInBrowser")
                })
                .filter_map(|e| e.pointer("/args/data/frames").and_then(Value::as_array))
                .flatten()
                .find(|frame| frame.get("parent").is_none())
                .and_then(|frame| frame.get("processId").and_then(Value::as_i64))
                .ok_or_else(|| "the trace named no page process".to_owned())
        })();
        handle.remove_event_listener(listener);
        outcome
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    {
        // Register the delegating malloc zone while single-threaded, then hand Chromium helper
        // launches of this binary to CEF before anything else runs.
        let early_zone_status = conn_web::register_early_malloc_zone();
        if !early_zone_status.is_verified_at_slot_zero() {
            eprintln!(
                "cef_profile_isolation: cannot start CEF without verified slot-0 early malloc zone (status={early_zone_status:?})"
            );
            std::process::exit(1);
        }
        if let Some(code) = conn_web::maybe_run_subprocess() {
            std::process::exit(code);
        }
        let args: Vec<String> = std::env::args().collect();
        let value = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .and_then(|i| args.get(i + 1))
                .cloned()
        };
        let code = match (value("--phase"), value("--port"), value("--profile")) {
            (Some(phase), Some(port), Some(root)) => {
                mac_isolation::run_child_phase(&phase, &port, &root)
            }
            _ => mac_isolation::run_parent(),
        };
        std::process::exit(code);
    }
    #[cfg(not(target_os = "macos"))]
    {
        eprintln!("cef_profile_isolation is only supported on macOS");
        std::process::exit(1);
    }
}
