//! One bounded `conn-cef-host --backend cef --test-hooks` session in disposable socket and
//! profile directories, a local HTTP server on two sites (`127.0.0.1` and `localhost`, so a
//! navigation between them swaps renderer processes), and five scenarios run in order through
//! one [`HostProxy`].

#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "the scenarios panic as assertions"
)]

use conn_web::ipc::PeerRequirement;
use conn_web::proxy::{HostProxy, PageHandle, PageRequest, ProxyError};
use conn_web_proto::{
    ClientToHost, DocumentId, ExecuteJs, Hello, HostToClient, JsOutcome, OpaqueBlob, PageId,
    PagePolicy, ProfileSelector, RejectReason, RequestId, Role, ScriptTokenTemplate, ScriptWorld,
};
use serde_json::{Value, json};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

const REQUIRE_ENV: &str = "CONN_REQUIRE_CEF_HOST_LIVE";
const ARCHIVE: &str = "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";
const CHANNEL: &str = "dev";
/// How long the host may take to start Chromium.
const START_TIMEOUT: Duration = Duration::from_secs(90);
/// How long one page event may take.
const EVENT_TIMEOUT: Duration = Duration::from_secs(20);
/// `ExecuteJs` timeout.
const JS_TIMEOUT_MS: u32 = 10_000;
const WIDTH: u32 = 640;
const HEIGHT: u32 = 400;
const TOKEN_PLACEHOLDER: &str = "__CONN_TOKEN__";

type Scenario = fn(&mut Session);

const SCENARIOS: &[(&str, Scenario)] = &[
    (
        "real_js_runs_and_bgra_frames_change",
        real_js_runs_and_bgra_frames_change,
    ),
    (
        "heap_and_dom_survive_reattach_and_secrets_wipe_on_navigation",
        heap_and_dom_survive_reattach_and_secrets_wipe_on_navigation,
    ),
    (
        "document_start_runs_before_the_first_inline_script",
        document_start_runs_before_the_first_inline_script,
    ),
    (
        "isolated_and_main_worlds_cannot_see_each_other",
        isolated_and_main_worlds_cannot_see_each_other,
    ),
    (
        "a_paused_script_never_reaches_a_replacement_document",
        a_paused_script_never_reaches_a_replacement_document,
    ),
    (
        "a_crashed_or_hung_renderer_fails_closed",
        a_crashed_or_hung_renderer_fails_closed,
    ),
];

pub(crate) fn main() {
    let required = std::env::var(REQUIRE_ENV).is_ok_and(|v| v == "1");
    let installed = conn_web::WebRuntime::global().is_installed();
    if !installed {
        if required {
            println!("live_cef: {REQUIRE_ENV}=1 but the pinned CEF runtime is not installed");
            std::process::exit(1);
        }
        println!("live_cef: skipped (the pinned CEF runtime is not installed)");
        println!(
            "\ntest result: ok. 0 passed; 0 failed; {} skipped",
            SCENARIOS.len()
        );
        return;
    }
    let filter = std::env::args()
        .skip(1)
        .find(|arg| !arg.starts_with('-'))
        .unwrap_or_default();
    let selected: Vec<&(&str, Scenario)> = SCENARIOS
        .iter()
        .filter(|(name, _)| name.contains(filter.as_str()))
        .collect();
    if required && selected.len() != SCENARIOS.len() {
        println!("live_cef: {REQUIRE_ENV}=1 runs every scenario; a filter would skip some");
        std::process::exit(1);
    }

    let started = Instant::now();
    let mut session = match std::panic::catch_unwind(Session::start) {
        Ok(session) => session,
        Err(_) => {
            println!("live_cef: the host session did not start");
            std::process::exit(1);
        }
    };
    println!("live_cef: host up in {:.2?}", started.elapsed());

    let mut failed = Vec::new();
    for (name, scenario) in &selected {
        let started = Instant::now();
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| scenario(&mut session)));
        let verdict = if outcome.is_ok() { "ok" } else { "FAILED" };
        println!("test {name} ... {verdict} ({:.2?})", started.elapsed());
        if outcome.is_err() {
            failed.push(*name);
        }
    }
    let shutdown = session.shutdown();
    println!(
        "\ntest result: {}. {} passed; {} failed",
        if failed.is_empty() && shutdown {
            "ok"
        } else {
            "FAILED"
        },
        selected.len() - failed.len(),
        failed.len()
    );
    if !shutdown {
        println!("live_cef: the host did not shut down cleanly");
    }
    if !failed.is_empty() || !shutdown {
        println!("failures: {failed:?}");
        std::process::exit(1);
    }
}

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

struct Session {
    daemon: Child,
    dir: PathBuf,
    proxy: HostProxy,
    /// `http://127.0.0.1:<port>`.
    site_a: String,
    /// `http://localhost:<port>`: another site, so another renderer process.
    site_b: String,
    next_request: u64,
    _root: tempfile::TempDir,
}

impl Session {
    fn start() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("ns");
        let profile = root.path().join("profile");
        let port = serve_http();
        let mut daemon = Command::new(env!("CARGO_BIN_EXE_conn-cef-host"))
            .args([
                "--backend",
                "cef",
                "--test-hooks",
                "--cef-archive-sha256",
                ARCHIVE,
                "--channel",
                CHANNEL,
                "--frame-interval-ms",
                "16",
                "--socket-dir",
            ])
            .arg(&dir)
            .arg("--profile-dir")
            .arg(&profile)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn conn-cef-host");
        let stdout = daemon.stdout.take().expect("daemon stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            let _ = tx.send(line);
        });
        let line = match rx.recv_timeout(START_TIMEOUT) {
            Ok(line) => line,
            Err(_) => {
                let _ = daemon.kill();
                panic!("conn-cef-host did not print READY in {START_TIMEOUT:?}");
            }
        };
        if !line.starts_with("READY ") {
            let _ = daemon.kill();
            panic!("conn-cef-host did not start: {line:?}");
        }
        let proxy = connect(&dir);
        Self {
            daemon,
            dir,
            proxy,
            site_a: format!("http://127.0.0.1:{port}"),
            site_b: format!("http://localhost:{port}"),
            next_request: 1 << 40,
            _root: root,
        }
    }

    fn request_id(&mut self) -> RequestId {
        self.next_request += 1;
        RequestId(self.next_request)
    }

    /// Creates a page on `url` and waits for its document.
    fn create(&self, url: &str) -> (PageHandle, DocumentId) {
        let page = self
            .proxy
            .create_page(PageRequest {
                url: url.to_owned(),
                profile: ProfileSelector::Shared,
                policy: PagePolicy::default(),
                width: WIDTH,
                height: HEIGHT,
                scale_milli: 1000,
            })
            .expect("create page");
        let document = self.committed(page.id(), url);
        (page, document)
    }

    /// Navigates and waits for the new document.
    fn navigate(&self, page: &PageHandle, url: &str) -> DocumentId {
        page.navigate(url).expect("navigate");
        self.committed(page.id(), url)
    }

    /// Waits for `page`'s document at `url` to commit.
    fn committed(&self, page: PageId, url: &str) -> DocumentId {
        wait_event(&self.proxy, |event| match event {
            HostToClient::DocumentCommitted(commit) if commit.page == page && commit.url == url => {
                Some(commit.document)
            }
            _ => None,
        })
    }

    fn shutdown(mut self) -> bool {
        let _ = self.proxy.shutdown_host();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.daemon.try_wait() {
                return status.success() && !self.dir.join(conn_web::ipc::SOCKET_FILE).exists();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        false
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.daemon.try_wait().ok().flatten().is_none() {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }
}

fn connect(dir: &Path) -> HostProxy {
    HostProxy::connect(
        dir,
        &PeerRequirement::SameUser,
        &Hello::new(ARCHIVE, CHANNEL),
    )
    .expect("connect to the host")
}

/// The next event `pick` accepts, skipping the rest; panics after [`EVENT_TIMEOUT`].
fn wait_event<T>(proxy: &HostProxy, mut pick: impl FnMut(&HostToClient) -> Option<T>) -> T {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match proxy.next_event(left) {
            Ok(event) => {
                if let Some(found) = pick(&event) {
                    return found;
                }
            }
            Err(ProxyError::Timeout) => panic!("no matching host event in {EVENT_TIMEOUT:?}"),
            Err(err) => panic!("host connection failed: {err}"),
        }
    }
}

fn js(
    page: &PageHandle,
    document: DocumentId,
    origin: &str,
    world: &ScriptWorld,
    source: &str,
) -> JsOutcome {
    page.execute_js(document, origin, world.clone(), source, JS_TIMEOUT_MS)
        .expect("execute_js")
}

/// Runs `source` and parses its completion value.
fn value(
    page: &PageHandle,
    document: DocumentId,
    origin: &str,
    world: &ScriptWorld,
    source: &str,
) -> Value {
    match js(page, document, origin, world, source) {
        JsOutcome::Value { json } => serde_json::from_str(&json).expect("JSON value"),
        other => panic!("{source:?} gave {other:?}"),
    }
}

fn main_world() -> ScriptWorld {
    ScriptWorld::Main
}

fn isolated(name: &str) -> ScriptWorld {
    ScriptWorld::Isolated {
        name: name.to_owned(),
    }
}

fn hook(page: &PageHandle, method: &str) -> Value {
    match page.cdp(method, json!({})).expect("hook") {
        conn_web_proto::CdpOutcome::Ok { result } => result,
        other => panic!("{method}: {other:?}"),
    }
}

/// The BGRA pixel at the frame's centre, waiting until `want` accepts one.
fn wait_pixel(page: &mut PageHandle, want: impl Fn([u8; 4]) -> bool) -> (u64, [u8; 4]) {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    let mut last = None;
    while Instant::now() < deadline {
        if let Some(frame) = page.read_frame() {
            let g = frame.geometry;
            let at = (g.height as usize / 2) * g.stride as usize + (g.width as usize / 2) * 4;
            let px: [u8; 4] = frame.bgra[at..at + 4].try_into().expect("pixel");
            if want(px) {
                return (frame.frame_no, px);
            }
            last = Some(px);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("no frame with the wanted centre pixel; last {last:?}");
}

// ---------------------------------------------------------------------------------------------
// The local web server
// ---------------------------------------------------------------------------------------------

/// Serves the test pages on an ephemeral port of both loopback names; returns the port.
fn serve_http() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || respond(stream));
        }
    });
    port
}

fn respond(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && head.len() < 16 * 1024 {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return,
        }
    }
    let head = String::from_utf8_lossy(&head);
    let path = head
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .split('?')
        .next()
        .unwrap_or("/")
        .to_owned();
    let (status, body) = match path.as_str() {
        "/plain" => (
            "200 OK",
            "<!doctype html><html><head><title>plain</title></head>\
             <body style=\"margin:0;background:rgb(255,255,255)\">\
             <script>window.__pageScriptsRan = true;</script><p>plain</p></body></html>",
        ),
        "/order" => (
            "200 OK",
            "<!doctype html><html><head><title>order</title><script>\
             window.__firstSaw = window.__connSetup ? window.__connSetup.token : null;\
             window.__order = (window.__order || []).concat([\"inline\"]);\
             </script></head><body>order</body></html>",
        ),
        _ => ("404 Not Found", "<!doctype html><title>missing</title>"),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

// ---------------------------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------------------------

/// (1) Real JavaScript runs in the page, and its paint reaches the shared-memory ring as
/// changing BGRA frames.
fn real_js_runs_and_bgra_frames_change(session: &mut Session) {
    let url = format!("{}/plain?frames", session.site_a);
    let (mut page, document) = session.create(&url);
    let origin = session.site_a.clone();
    assert_eq!(
        value(&page, document, &origin, &main_world(), "6 * 7"),
        json!(42),
        "real JavaScript computes in the page"
    );
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &main_world(),
            "[window.__pageScriptsRan, location.href]"
        ),
        json!([true, url]),
        "the page's own scripts ran at its URL"
    );
    let red = |px: [u8; 4]| px[2] > 200 && px[1] < 50 && px[0] < 50;
    let blue = |px: [u8; 4]| px[0] > 200 && px[1] < 50 && px[2] < 50;
    value(
        &page,
        document,
        &origin,
        &main_world(),
        "document.body.style.background = 'rgb(255,0,0)'; 1",
    );
    let (red_no, _) = wait_pixel(&mut page, red);
    value(
        &page,
        document,
        &origin,
        &main_world(),
        "document.body.style.background = 'rgb(0,0,255)'; 1",
    );
    let (blue_no, _) = wait_pixel(&mut page, blue);
    assert!(blue_no > red_no, "frames advance: {red_no} then {blue_no}");
    page.close().expect("close");
}

/// (2) The page's JS heap and DOM outlive its client (detach, disconnect, a new connection
/// attaches); its blob and tokens are wiped when the next document commits.
fn heap_and_dom_survive_reattach_and_secrets_wipe_on_navigation(session: &mut Session) {
    let origin = session.site_a.clone();
    let url = format!("{origin}/plain?survive");
    let (page, document) = session.create(&url);
    let id = page.id();
    value(
        &page,
        document,
        &origin,
        &main_world(),
        "window.__kept = { n: 41 }; document.body.dataset.kept = 'yes'; 1",
    );
    page.set_document_blob(
        document,
        &origin,
        OpaqueBlob(b"bridge-credentials".to_vec()),
    )
    .expect("blob");
    assert_eq!(
        hook(&page, "ConnHost.state")["blob"],
        json!(18),
        "the host holds the blob's length only"
    );

    // Detach, drop the whole connection, and come back on a new one.
    drop(page);
    let old = std::mem::replace(&mut session.proxy, connect(&session.dir));
    drop(old);
    let page = session
        .proxy
        .attach(id, Role::Controller)
        .expect("reattach");
    assert_eq!(
        page.snapshot().and_then(|s| s.document),
        Some(document),
        "the reattached page keeps its document"
    );
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &main_world(),
            "[window.__kept.n + 1, document.body.dataset.kept]"
        ),
        json!([42, "yes"]),
        "heap and DOM survive detach and reconnect"
    );

    // A template gives each new document a fresh token.
    let template = ScriptTokenTemplate {
        id: "bridge".into(),
        source: format!("window.__connToken = {TOKEN_PLACEHOLDER};"),
        placeholder: TOKEN_PLACEHOLDER.into(),
        world: ScriptWorld::Main,
        origins: vec![origin.clone()],
        all_frames: false,
    };
    page.send_with_epoch(|page, epoch| ClientToHost::RegisterScriptTemplate {
        page,
        epoch,
        template,
    })
    .expect("register template");
    let second = session.navigate(&page, &format!("{origin}/plain?second"));
    let first_token = token_for(session, id, second);
    assert_eq!(
        hook(&page, "ConnHost.state")["blob"],
        Value::Null,
        "the old document's blob is wiped"
    );
    assert_eq!(
        js(&page, document, &origin, &main_world(), "window.__kept"),
        JsOutcome::DocumentChanged {
            current: Some(second)
        },
        "the old document refuses scripts"
    );
    page.set_document_blob(document, &origin, OpaqueBlob(b"late".to_vec()))
        .expect("send blob");
    wait_event(&session.proxy, |event| match event {
        HostToClient::Rejected {
            page: Some(p),
            reason: RejectReason::DocumentMismatch,
            ..
        } if *p == id => Some(()),
        _ => None,
    });
    assert_eq!(
        value(
            &page,
            second,
            &origin,
            &main_world(),
            "[typeof window.__kept, window.__connToken]"
        ),
        json!(["undefined", first_token]),
        "the heap is new and holds the new token"
    );

    let third = session.navigate(&page, &format!("{origin}/plain?third"));
    let second_token = token_for(session, id, third);
    assert_ne!(
        first_token, second_token,
        "every document gets its own token"
    );
    assert_eq!(
        value(&page, third, &origin, &main_world(), "window.__connToken"),
        json!(second_token),
        "the newest token is in the page"
    );
    page.close().expect("close");
}

fn token_for(session: &Session, page: PageId, document: DocumentId) -> String {
    wait_event(&session.proxy, |event| match event {
        HostToClient::DocumentToken {
            page: p,
            document: d,
            token,
            ..
        } if *p == page && *d == document => {
            Some(String::from_utf8(token.0.clone()).expect("token text"))
        }
        _ => None,
    })
}

/// (3) The document-start script, carrying the host-minted token, runs before the page's first
/// inline `<script>`.
fn document_start_runs_before_the_first_inline_script(session: &mut Session) {
    let origin = session.site_a.clone();
    let (page, _) = session.create(&format!("{origin}/plain?order-setup"));
    let template = ScriptTokenTemplate {
        id: "setup".into(),
        source: format!(
            "window.__order = ['setup']; window.__connSetup = Object.freeze({{ token: {TOKEN_PLACEHOLDER} }});"
        ),
        placeholder: TOKEN_PLACEHOLDER.into(),
        world: ScriptWorld::Main,
        origins: vec![origin.clone()],
        all_frames: false,
    };
    page.send_with_epoch(|page, epoch| ClientToHost::RegisterScriptTemplate {
        page,
        epoch,
        template,
    })
    .expect("register template");
    for round in 0..3 {
        let document = session.navigate(&page, &format!("{origin}/order?round={round}"));
        let token = token_for(session, page.id(), document);
        assert_eq!(
            value(
                &page,
                document,
                &origin,
                &main_world(),
                "[window.__firstSaw, window.__order]"
            ),
            json!([token, ["setup", "inline"]]),
            "round {round}"
        );
    }
    page.close().expect("close");
}

/// (4) An isolated world and the main world share the DOM but no globals, in either direction,
/// and the isolated world is never the main world.
fn isolated_and_main_worlds_cannot_see_each_other(session: &mut Session) {
    let origin = session.site_a.clone();
    let (page, document) = session.create(&format!("{origin}/plain?worlds"));
    let iso = isolated("conn-live");
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &main_world(),
            "window.mainOnly = 1; window.shared = 'main'; \
             Object.defineProperty(window, '__connWorldSeal', { value: 'forged' }); \
             document.title = 'worlds'; typeof isoOnly"
        ),
        json!("undefined"),
        "the main world sees no isolated global"
    );
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &iso,
            "globalThis.isoOnly = 1; globalThis.shared = 'iso'; \
             [typeof mainOnly, typeof window.__pageScriptsRan, document.title]"
        ),
        json!(["undefined", "undefined", "worlds"]),
        "the isolated world sees the DOM but no main global"
    );
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &main_world(),
            "[typeof isoOnly, window.shared, window.__pageScriptsRan]"
        ),
        json!(["undefined", "main", true]),
        "the main world keeps its own globals"
    );
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &iso,
            "[typeof isoOnly, globalThis.shared]"
        ),
        json!(["number", "iso"]),
        "the named world keeps its globals within the document"
    );
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &isolated("conn-other"),
            "typeof isoOnly"
        ),
        json!("undefined"),
        "another name is another world"
    );
    match js(&page, document, &origin, &iso, "throw new Error('boom')") {
        JsOutcome::Exception { message } => assert!(message.contains("boom"), "{message}"),
        other => panic!("an isolated exception surfaces: {other:?}"),
    }
    page.close().expect("close");
}

/// (5) A script the host accepted, but has not dispatched, while a same-origin replacement
/// document (then a cross-origin one, in another renderer process) commits, reaches no document.
fn a_paused_script_never_reaches_a_replacement_document(session: &mut Session) {
    let origin_a = session.site_a.clone();
    let origin_b = session.site_b.clone();
    let (page, mut document) = session.create(&format!("{origin_a}/plain?race-0"));
    let mut current_origin = origin_a.clone();
    // (label, world, next URL, its origin, whether it is another site)
    let cases = [
        (
            "same-origin",
            main_world(),
            format!("{origin_a}/plain?race-1"),
            &origin_a,
            false,
        ),
        (
            "cross-origin",
            main_world(),
            format!("{origin_b}/plain?race-2"),
            &origin_b,
            true,
        ),
        (
            "same-origin isolated",
            isolated("race"),
            format!("{origin_b}/plain?race-3"),
            &origin_b,
            false,
        ),
        (
            "cross-origin isolated",
            isolated("race"),
            format!("{origin_a}/plain?race-4"),
            &origin_a,
            true,
        ),
    ];
    for (label, world, next_url, next_origin, cross_site) in cases {
        let renderer_before = hook(&page, "ConnHost.state")["renderer_pid"].clone();
        hook(&page, "ConnHost.pauseScriptDispatch");
        let request = session.request_id();
        let epoch = page.epoch().expect("controller");
        session
            .proxy
            .send(&ClientToHost::ExecuteJs(ExecuteJs {
                request,
                page: page.id(),
                epoch,
                document,
                expected_origin: current_origin.clone(),
                world: world.clone(),
                source: "globalThis.__raced = true; document.title = 'raced'; 1".into(),
                timeout_ms: JS_TIMEOUT_MS,
            }))
            .expect("send ExecuteJs");
        // Accepted by the host and held before the renderer.
        let deadline = Instant::now() + EVENT_TIMEOUT;
        while hook(&page, "ConnHost.state")["held"] != json!(1) {
            assert!(
                Instant::now() < deadline,
                "{label}: the script was not held"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let replacement = session.navigate(&page, &next_url);
        assert_ne!(replacement, document, "navigation committed a new document");
        let renderer_after = hook(&page, "ConnHost.state")["renderer_pid"].clone();
        if cross_site {
            assert_ne!(
                renderer_before, renderer_after,
                "{label}: the replacement lives in another renderer process"
            );
        }
        hook(&page, "ConnHost.resumeScriptDispatch");
        let outcome = wait_event(&session.proxy, |event| match event {
            HostToClient::JsResult {
                request: r,
                outcome,
            } if *r == request => Some(outcome.clone()),
            _ => None,
        });
        assert_eq!(
            outcome,
            JsOutcome::DocumentChanged {
                current: Some(replacement)
            },
            "{label}"
        );
        assert_eq!(
            value(
                &page,
                replacement,
                next_origin,
                &main_world(),
                "[typeof globalThis.__raced, document.title]"
            ),
            json!(["undefined", "plain"]),
            "{label}: nothing ran in the replacement's main world"
        );
        assert_eq!(
            value(
                &page,
                replacement,
                next_origin,
                &world_or_probe(&world),
                "typeof globalThis.__raced"
            ),
            json!("undefined"),
            "{label}: nothing ran in the replacement's isolated world"
        );
        document = replacement;
        current_origin = next_origin.clone();
    }
    page.close().expect("close");
}

/// The world to probe after a race: the raced isolated world itself, or one for a main-world race.
fn world_or_probe(world: &ScriptWorld) -> ScriptWorld {
    match world {
        ScriptWorld::Main => isolated("race"),
        other => other.clone(),
    }
}

/// A request pending when its renderer crashes is answered `DocumentChanged` with no document,
/// and the page closes as crashed; a script that never finishes is answered `Timeout`.
fn a_crashed_or_hung_renderer_fails_closed(session: &mut Session) {
    let origin = session.site_b.clone();
    let (page, document) = session.create(&format!("{origin}/plain?crash"));
    let id = page.id();
    hook(&page, "ConnHost.pauseScriptDispatch");
    let script = session.request_id();
    let epoch = page.epoch().expect("controller");
    session
        .proxy
        .send(&ClientToHost::ExecuteJs(ExecuteJs {
            request: script,
            page: id,
            epoch,
            document,
            expected_origin: origin,
            world: main_world(),
            source: "1".into(),
            timeout_ms: JS_TIMEOUT_MS,
        }))
        .expect("send ExecuteJs");
    let crash = session.request_id();
    session
        .proxy
        .send(&ClientToHost::Cdp(conn_web_proto::CdpRequest {
            request: crash,
            page: id,
            epoch,
            method: "Page.crash".into(),
            params: json!({}),
        }))
        .expect("send Page.crash");
    let (mut script_outcome, mut closed) = (None, None);
    while script_outcome.is_none() || closed.is_none() {
        wait_event(&session.proxy, |event| {
            match event {
                HostToClient::JsResult { request, outcome } if *request == script => {
                    script_outcome = Some(outcome.clone());
                }
                HostToClient::PageClosed { page: p, reason } if *p == id => closed = Some(*reason),
                _ => return None,
            }
            Some(())
        });
    }
    assert_eq!(
        script_outcome,
        Some(JsOutcome::DocumentChanged { current: None }),
        "a pending script fails closed on a crash"
    );
    assert_eq!(
        closed,
        Some(conn_web_proto::CloseReason::Crashed),
        "the page closes as crashed"
    );
    drop(page);

    let origin = session.site_a.clone();
    let (page, document) = session.create(&format!("{origin}/plain?hang"));
    let started = Instant::now();
    assert_eq!(
        page.execute_js(document, &origin, main_world(), "for (;;) {}", 500)
            .expect("execute_js"),
        JsOutcome::Timeout,
        "a hung script times out"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "answered near its timeout"
    );
    page.evict().expect("evict");
}
