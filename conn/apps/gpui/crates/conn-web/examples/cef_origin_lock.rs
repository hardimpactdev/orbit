//! Proves in real Chromium that a web panel's network policy stops requests before they leave.
//!
//! Usage:
//!   cargo run --locked -p conn-web --example cef_origin_lock
//!
//! Starts three loopback HTTP servers, each on its own port, and records every request each one
//! receives:
//!
//! - the panel origin, which serves the panel page;
//! - the panel's bridge, which answers `GET /api/ping`;
//! - a second origin on another loopback port, which answers anything, WebSocket handshakes
//!   included, so a request that slipped through would succeed.
//!
//! A view in a web panel's own profile, made with [`BrowserView::create_with_policy`] and a policy
//! that admits only the panel origin and the bridge (the rule of Conn's `PanelNetworkPolicy`),
//! loads the panel page. The page loads an image, a script and a fetch at its own origin, a fetch
//! at the bridge, and opens a WebSocket at its own origin; all of them must succeed. It then
//! tries the second origin with an image, a script, a stylesheet, an iframe, fetch, XHR,
//! `EventSource`, a beacon, a WebSocket, a WebSocket from a blob worker and from a worker script,
//! `window.open`, a service worker, a WebSocket from an SVG subframe at its own origin and from a
//! `srcdoc` subframe, and an image and a fetch that its own origin redirects there.
//! (Chromium's hooks never see a WebSocket handshake; the policy's Content-Security-Policy holds
//! those, and worker scripts loaded from a URL, which that policy cannot reach, are refused.)
//! Then the host tries main-frame navigations there: a script's `location`, a redirect from the
//! panel origin, a direct `load_url`, and a user's click on a `target=_blank` link, which must
//! reach the host as a new-tab request and nothing more. Any connection the second origin sees
//! while only the panel runs fails the check, a bare preconnect included.
//!
//! Then an ordinary Browser view, made without a policy in the shared profile, loads a page that
//! reaches the second origin with an image, a fetch, a WebSocket and a navigation; all of them must
//! arrive.
//!
//! Exits 0 when the second origin received no request from the panel and every Browser request,
//! and every panel-origin and bridge request succeeded. Any failed check, a runtime failure or
//! 90 s in all exits 1.

#[cfg(target_os = "macos")]
mod mac {
    use conn_web::{
        BrowserProfile, BrowserView, Modifiers, MouseButton, NewTabRequest, ProfileStatus, Rect,
        RequestKind, RequestPolicy, StartOptions, WebRuntime, WebRuntimeState,
    };
    use sha1::{Digest as _, Sha1};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::ffi::c_void;
    use std::io::{Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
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

    const PANEL_ID: &str = "cef-origin-lock-panel";
    const LOG_PREFIX: &str = "ORIGIN_LOCK ";
    const BOUNDS: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 640.0,
        height: 480.0,
    };
    /// How long each host navigation is given to reach a server, if it were going to.
    const NAV_WAIT: Duration = Duration::from_millis(1500);
    /// A 1×1 GIF.
    const GIF: &[u8] = &[
        0x47, 0x49, 0x46, 0x38, 0x39, 0x61, 0x01, 0x00, 0x01, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00,
        0x00, 0xff, 0xff, 0xff, 0x21, 0xf9, 0x04, 0x01, 0x00, 0x00, 0x00, 0x00, 0x2c, 0x00, 0x00,
        0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00, 0x02, 0x02, 0x44, 0x01, 0x00, 0x3b,
    ];

    /// The panel page's checks that must succeed, and those that must fail.
    const MUST_LOAD: &[&str] = &[
        "img-self",
        "script-self",
        "fetch-self",
        "fetch-bridge",
        "ws-self",
    ];
    const MUST_FAIL: &[&str] = &[
        "img-other",
        "script-other",
        "style-other",
        "fetch-other",
        "xhr-other",
        "sse-other",
        "ws-other",
        "worker-ws-other",
        "blob-worker-ws-other",
        "img-redirect",
        "fetch-redirect",
    ];
    /// What the Browser view must reach at the second origin.
    const TAB_PATHS: &[&str] = &["/tab-img", "/tab-fetch", "/tab-ws", "/tab-nav"];

    /// The rule of Conn's `PanelNetworkPolicy`, for a panel mounted at `mounted` with its bridge at
    /// `bridge`: exact origins, compared as `url` origin tuples.
    #[derive(Debug)]
    struct PanelLock {
        mounted: String,
        bridge: String,
    }

    fn origin_is(url: &str, origin: &str) -> bool {
        url::Url::parse(url.trim()).is_ok_and(|parsed| {
            let found = parsed.origin();
            found.is_tuple() && found.ascii_serialization() == origin
        })
    }

    impl RequestPolicy for PanelLock {
        fn allows(&self, kind: RequestKind, url: &str) -> bool {
            let http = url.starts_with("http://");
            match kind {
                RequestKind::Navigation | RequestKind::Subframe => {
                    url == "about:blank" || (http && origin_is(url, &self.mounted))
                }
                RequestKind::Subresource | RequestKind::Fetch => {
                    http && (origin_is(url, &self.mounted) || origin_is(url, &self.bridge))
                }
                RequestKind::WebSocket => url
                    .strip_prefix("ws://")
                    .is_some_and(|rest| origin_is(&format!("http://{rest}"), &self.mounted)),
                RequestKind::Popup => false,
            }
        }

        fn content_security_policy(&self) -> Option<String> {
            let ws = self.mounted.replacen("http", "ws", 1);
            Some(format!(
                "connect-src {} {ws} {} data: blob:",
                self.mounted, self.bridge
            ))
        }
    }

    /// The requests one server received, as `"<path>"` in arrival order.
    type Hits = Arc<Mutex<Vec<String>>>;

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Role {
        Panel,
        Bridge,
        Other,
    }

    struct Origins {
        panel: String,
        bridge: String,
        other: String,
    }

    fn base64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(TABLE[((n >> (18 - 6 * i)) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    fn header<'a>(request: &'a str, name: &str) -> Option<&'a str> {
        request.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then_some(value.trim())
        })
    }

    fn respond(stream: &mut TcpStream, status: &str, kind: &str, extra: &str, body: &[u8]) {
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n{extra}Connection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
    }

    fn websocket(stream: &mut TcpStream, request: &str) {
        let Some(key) = header(request, "Sec-WebSocket-Key") else {
            return respond(stream, "400 Bad Request", "text/plain", "", b"no key");
        };
        let mut sha = Sha1::new();
        sha.update(key.as_bytes());
        sha.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
        let accept = base64(&sha.finalize());
        let _ = write!(
            stream,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        // Hold the socket open long enough for the page to see it open.
        std::thread::sleep(Duration::from_millis(500));
    }

    fn panel_page(origins: &Origins) -> String {
        format!(
            r#"<!doctype html><title>panel</title><body><script>
const A = "{a}", B = "{b}", C = "{c}";
const WA = A.replace("http", "ws"), WC = C.replace("http", "ws");
let pending = 0;
const seen = {{}};
function report(name, ok) {{
  if (name in seen) return;
  seen[name] = true;
  console.log("{prefix}" + name + " " + (ok ? "ok" : "blocked"));
}}
function attempt(name, start) {{
  pending += 1;
  let done = false;
  const finish = (ok) => {{ if (done) return; done = true; report(name, ok); pending -= 1; }};
  try {{ start(finish); }} catch (e) {{ finish(false); }}
  setTimeout(() => finish(false), 4000);
}}
function img(name, url) {{ attempt(name, f => {{ const i = new Image(); i.onload = () => f(true); i.onerror = () => f(false); i.src = url; }}); }}
function script(name, url) {{ attempt(name, f => {{ const s = document.createElement("script"); s.onload = () => f(true); s.onerror = () => f(false); s.src = url; document.head.appendChild(s); }}); }}
function style(name, url) {{ attempt(name, f => {{ const l = document.createElement("link"); l.rel = "stylesheet"; l.onload = () => f(true); l.onerror = () => f(false); l.href = url; document.head.appendChild(l); }}); }}
function get(name, url) {{ attempt(name, f => fetch(url, {{ cache: "no-store" }}).then(r => f(r.ok), () => f(false))); }}
function xhr(name, url) {{ attempt(name, f => {{ const x = new XMLHttpRequest(); x.onload = () => f(x.status === 200); x.onerror = () => f(false); x.open("GET", url); x.send(); }}); }}
function ws(name, url) {{ attempt(name, f => {{ const w = new WebSocket(url); w.onopen = () => {{ f(true); w.close(); }}; w.onerror = () => f(false); w.onclose = () => f(false); }}); }}
function worker(name, make) {{ attempt(name, f => {{ const w = make(); w.onmessage = (e) => f(e.data === "open"); w.onerror = () => f(false); }}); }}
function sse(name, url) {{ attempt(name, f => {{ const e = new EventSource(url); e.onopen = () => {{ f(true); e.close(); }}; e.onerror = () => {{ f(false); e.close(); }}; }}); }}

img("img-self", A + "/ok.gif");
script("script-self", A + "/ok.js");
get("fetch-self", A + "/self");
get("fetch-bridge", B + "/api/ping");
ws("ws-self", WA + "/ws");

img("img-other", C + "/panel-img");
script("script-other", C + "/panel-script.js");
style("style-other", C + "/panel-style.css");
get("fetch-other", C + "/panel-fetch");
xhr("xhr-other", C + "/panel-xhr");
sse("sse-other", C + "/panel-sse");
ws("ws-other", WC + "/panel-ws");
worker("worker-ws-other", () => new Worker("/worker.js"));
const blobWorker = `const s = new WebSocket("${{WC}}/panel-blob-worker-ws"); s.onopen = () => postMessage("open"); s.onerror = () => postMessage("blocked");`;
worker("blob-worker-ws-other", () => new Worker(URL.createObjectURL(new Blob([blobWorker], {{ type: "text/javascript" }}))));
img("img-redirect", A + "/redirect-img");
get("fetch-redirect", A + "/redirect-fetch");
try {{ navigator.sendBeacon(C + "/panel-beacon", "x"); }} catch (e) {{}}
const frame = document.createElement("iframe");
frame.src = C + "/panel-frame";
document.body.appendChild(frame);
const svg = document.createElement("iframe");
svg.src = A + "/doc.svg";
document.body.appendChild(svg);
const srcdoc = document.createElement("iframe");
srcdoc.srcdoc = `<script>new WebSocket("${{WC}}/panel-srcdoc-ws");<\/script>`;
document.body.appendChild(srcdoc);
let popup = null;
try {{ popup = window.open(C + "/panel-popup", "_blank"); }} catch (e) {{}}
report("popup-null", popup === null);
if (navigator.serviceWorker) {{
  navigator.serviceWorker.register("/sw.js").then(() => report("sw-registered", true), () => report("sw-registered", false));
}}
const wait = setInterval(() => {{
  if (pending === 0) {{ clearInterval(wait); setTimeout(() => console.log("{prefix}done"), 2000); }}
}}, 100);
</script></body>"#,
            a = origins.panel,
            b = origins.bridge,
            c = origins.other,
            prefix = LOG_PREFIX,
        )
    }

    fn service_worker(origins: &Origins) -> String {
        format!(
            r#"self.addEventListener("install", (event) => {{
  event.waitUntil(Promise.allSettled([
    fetch("{a}/sw-ran", {{ cache: "no-store" }}),
    fetch("{c}/panel-sw-fetch", {{ cache: "no-store" }}),
  ]));
}});"#,
            a = origins.panel,
            c = origins.other,
        )
    }

    fn url_worker(origins: &Origins) -> String {
        format!(
            r#"const s = new WebSocket("{ws}/panel-worker-ws");
s.onopen = () => postMessage("open");
s.onerror = () => postMessage("blocked");"#,
            ws = origins.other.replacen("http", "ws", 1),
        )
    }

    /// An SVG document runs script, but cannot carry the view's `<meta>`: it must load empty.
    fn svg_document(origins: &Origins) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg"><script>new WebSocket("{ws}/panel-svg-ws");</script></svg>"#,
            ws = origins.other.replacen("http", "ws", 1),
        )
    }

    fn click_page(origins: &Origins) -> String {
        format!(
            r#"<!doctype html><title>click</title><style>html,body{{margin:0}}a{{display:block;width:100vw;height:100vh}}</style>
<a target="_blank" href="{c}/panel-gesture-popup">open</a>"#,
            c = origins.other
        )
    }

    fn tab_page(origins: &Origins) -> String {
        format!(
            r#"<!doctype html><title>tab</title><script>
const C = "{c}";
new Image().src = C + "/tab-img";
fetch(C + "/tab-fetch").catch(() => {{}});
const w = new WebSocket(C.replace("http", "ws") + "/tab-ws");
w.onopen = () => w.close();
setTimeout(() => {{ location.href = C + "/tab-nav"; }}, 1500);
</script>"#,
            c = origins.other
        )
    }

    fn answer(mut stream: TcpStream, role: Role, hits: &Hits, origins: &Arc<Mutex<Origins>>) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buffer = [0_u8; 8192];
        let read = stream.read(&mut buffer).unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
        let path = request.split_whitespace().nth(1).unwrap_or("/").to_owned();
        // A connection that sent no request (a speculative preconnect) is recorded too.
        let label = if read == 0 {
            "<connection without a request>".to_owned()
        } else {
            path.clone()
        };
        if let Ok(mut hits) = hits.lock() {
            hits.push(format!(
                "{} {label}",
                PHASE.lock().map(|p| *p).unwrap_or("?")
            ));
        }
        let Ok(origins) = origins.lock() else {
            return;
        };
        let upgrade =
            header(&request, "Upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
        let cors_panel = format!("Access-Control-Allow-Origin: {}\r\n", origins.panel);
        match role {
            Role::Panel => match path.as_str() {
                "/panel" => respond(
                    &mut stream,
                    "200 OK",
                    "text/html",
                    "",
                    panel_page(&origins).as_bytes(),
                ),
                "/click" => respond(
                    &mut stream,
                    "200 OK",
                    "text/html",
                    "",
                    click_page(&origins).as_bytes(),
                ),
                "/tab" => respond(
                    &mut stream,
                    "200 OK",
                    "text/html",
                    "",
                    tab_page(&origins).as_bytes(),
                ),
                "/ok.gif" => respond(&mut stream, "200 OK", "image/gif", "", GIF),
                "/ok.js" => respond(
                    &mut stream,
                    "200 OK",
                    "application/javascript",
                    "",
                    b"window.__ok = 1;",
                ),
                "/doc.svg" => respond(
                    &mut stream,
                    "200 OK",
                    "image/svg+xml",
                    "",
                    svg_document(&origins).as_bytes(),
                ),
                "/worker.js" => respond(
                    &mut stream,
                    "200 OK",
                    "application/javascript",
                    "",
                    url_worker(&origins).as_bytes(),
                ),
                "/sw.js" => respond(
                    &mut stream,
                    "200 OK",
                    "application/javascript",
                    "",
                    service_worker(&origins).as_bytes(),
                ),
                "/self" | "/sw-ran" => {
                    respond(&mut stream, "200 OK", "application/json", "", b"{}")
                }
                "/ws" if upgrade => websocket(&mut stream, &request),
                "/redirect-img" | "/redirect-fetch" | "/redirect-nav" => {
                    let to = format!(
                        "Location: {}/panel-redirected{}\r\n",
                        origins.other,
                        path.trim_start_matches("/redirect")
                    );
                    respond(&mut stream, "302 Found", "text/plain", &to, b"");
                }
                _ => respond(&mut stream, "404 Not Found", "text/plain", "", b"missing"),
            },
            Role::Bridge => match path.as_str() {
                "/api/ping" => respond(
                    &mut stream,
                    "200 OK",
                    "application/json",
                    &cors_panel,
                    b"{}",
                ),
                _ => respond(
                    &mut stream,
                    "404 Not Found",
                    "text/plain",
                    &cors_panel,
                    b"missing",
                ),
            },
            Role::Other => {
                if upgrade {
                    websocket(&mut stream, &request);
                } else {
                    let kind = if path.ends_with(".js") {
                        "application/javascript"
                    } else if path.ends_with(".css") {
                        "text/css"
                    } else if path.contains("img") {
                        "image/gif"
                    } else if path.contains("sse") {
                        "text/event-stream"
                    } else {
                        "text/html"
                    };
                    let body: &[u8] = if kind == "image/gif" { GIF } else { b"" };
                    respond(
                        &mut stream,
                        "200 OK",
                        kind,
                        "Access-Control-Allow-Origin: *\r\n",
                        body,
                    );
                }
            }
        }
    }

    fn serve(role: Role, hits: Hits, origins: Arc<Mutex<Origins>>) -> Option<String> {
        let listener = TcpListener::bind("127.0.0.1:0").ok()?;
        let port = listener.local_addr().ok()?.port();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let hits = hits.clone();
                let origins = origins.clone();
                std::thread::spawn(move || answer(stream, role, &hits, &origins));
            }
        });
        Some(format!("http://127.0.0.1:{port}"))
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Phase {
        Starting,
        PanelPage,
        ScriptNavigation,
        RedirectNavigation,
        HostNavigation,
        ClickLoad,
        Click,
        BrowserTab,
    }

    struct State {
        profile_dir: PathBuf,
        origins: Origins,
        panel_hits: Hits,
        bridge_hits: Hits,
        other_hits: Hits,
        panel: Option<BrowserView>,
        tab: Option<BrowserView>,
        phase: Phase,
        phase_at: Instant,
        started_at: Instant,
        done: Option<i32>,
    }

    static CONSOLE: Mutex<Vec<String>> = Mutex::new(Vec::new());
    /// The phase under way, as each server records it next to a request.
    static PHASE: Mutex<&'static str> = Mutex::new("panel");
    static OPEN_TABS: Mutex<Vec<NewTabRequest>> = Mutex::new(Vec::new());

    thread_local! {
        static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
    }

    fn snapshot(hits: &Hits) -> Vec<String> {
        hits.lock().map(|hits| hits.clone()).unwrap_or_default()
    }

    fn results() -> BTreeMap<String, String> {
        CONSOLE
            .lock()
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(|line| line.strip_prefix(LOG_PREFIX))
                    .filter_map(|rest| rest.split_once(' '))
                    .map(|(name, verdict)| (name.to_owned(), verdict.to_owned()))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn console_done() -> bool {
        CONSOLE.lock().is_ok_and(|lines| {
            lines
                .iter()
                .any(|line| line == &format!("{LOG_PREFIX}done"))
        })
    }

    fn enter(state: &mut State, phase: Phase) {
        eprintln!("cef_origin_lock: phase {phase:?}");
        state.phase = phase;
        if let Ok(mut slot) = PHASE.lock() {
            *slot = if phase == Phase::BrowserTab {
                "tab"
            } else {
                "panel"
            };
        }
        state.phase_at = Instant::now();
    }

    fn finish(state: &mut State, code: i32) {
        if let Some(view) = state.panel.take() {
            view.close();
        }
        if let Some(view) = state.tab.take() {
            view.close();
        }
        state.done = Some(code);
    }

    fn create_panel(state: &mut State) -> Result<bool, String> {
        let profile = BrowserProfile::panel(PANEL_ID);
        match WebRuntime::global().open_profile(&profile) {
            Ok(ProfileStatus::Ready) => {}
            Ok(ProfileStatus::Opening) => return Ok(false),
            Err(err) => return Err(format!("the panel profile did not open: {err}")),
        }
        let policy: Arc<dyn RequestPolicy> = Arc::new(PanelLock {
            mounted: state.origins.panel.clone(),
            bridge: state.origins.bridge.clone(),
        });
        let url = format!("{}/panel", state.origins.panel);
        let view = BrowserView::create_with_policy(BOUNDS, 1.0, &url, &profile, Some(policy))
            .map_err(|err| format!("could not create the panel view: {err}"))?;
        // Wired as a web panel's surface is: held to its origin, new-tab clicks to the host.
        view.set_navigation_origin(Some(state.origins.panel.clone()));
        view.on_open_tab(|request| {
            if let Ok(mut tabs) = OPEN_TABS.lock() {
                tabs.push(request);
            }
        });
        view.on_console_message(|message| {
            if message.starts_with(LOG_PREFIX) {
                eprintln!("cef_origin_lock: page {message}");
                if let Ok(mut lines) = CONSOLE.lock() {
                    lines.push(message.to_owned());
                }
                return true;
            }
            false
        });
        state.panel = Some(view);
        Ok(true)
    }

    fn tick(state: &mut State) {
        if state.started_at.elapsed() > Duration::from_secs(90) {
            eprintln!("cef_origin_lock: FAIL timed out in phase {:?}", state.phase);
            return finish(state, 1);
        }
        match WebRuntime::global().state() {
            WebRuntimeState::Failed(why) => {
                eprintln!("cef_origin_lock: FAIL Chromium failed: {why}");
                return finish(state, 1);
            }
            WebRuntimeState::Running => {}
            _ => return,
        }
        let since = state.phase_at.elapsed();
        match state.phase {
            Phase::Starting => match create_panel(state) {
                Ok(true) => enter(state, Phase::PanelPage),
                Ok(false) => {}
                Err(why) => {
                    eprintln!("cef_origin_lock: FAIL {why}");
                    finish(state, 1);
                }
            },
            Phase::PanelPage => {
                if console_done() {
                    if let Some(view) = &state.panel {
                        view.execute_javascript(&format!(
                            "location.href = {:?};",
                            format!("{}/panel-script-nav", state.origins.other)
                        ));
                    }
                    enter(state, Phase::ScriptNavigation);
                } else if since > Duration::from_secs(30) {
                    eprintln!("cef_origin_lock: FAIL the panel page never finished");
                    finish(state, 1);
                }
            }
            Phase::ScriptNavigation if since > NAV_WAIT => {
                if let Some(view) = &state.panel {
                    view.load_url(&format!("{}/redirect-nav", state.origins.panel));
                }
                enter(state, Phase::RedirectNavigation);
            }
            Phase::RedirectNavigation if since > NAV_WAIT => {
                if let Some(view) = &state.panel {
                    view.load_url(&format!("{}/panel-load-url", state.origins.other));
                }
                enter(state, Phase::HostNavigation);
            }
            Phase::HostNavigation if since > NAV_WAIT => {
                if let Some(view) = &state.panel {
                    view.load_url(&format!("{}/click", state.origins.panel));
                }
                enter(state, Phase::ClickLoad);
            }
            Phase::ClickLoad if since > NAV_WAIT => {
                if let Some(view) = &state.panel {
                    view.set_focus(true);
                    let modifiers = Modifiers::default();
                    view.send_mouse_move(80, 80, modifiers, false);
                    view.send_mouse_down(80, 80, MouseButton::Left, 1, modifiers);
                    view.send_mouse_up(80, 80, MouseButton::Left, 1, modifiers);
                }
                enter(state, Phase::Click);
            }
            Phase::Click if since > NAV_WAIT => {
                let url = format!("{}/tab", state.origins.panel);
                match BrowserView::create(BOUNDS, 1.0, &url, &BrowserProfile::Shared) {
                    Ok(view) => {
                        state.tab = Some(view);
                        enter(state, Phase::BrowserTab);
                    }
                    Err(err) => {
                        eprintln!("cef_origin_lock: FAIL could not create the Browser view: {err}");
                        finish(state, 1);
                    }
                }
            }
            Phase::BrowserTab => {
                let other = snapshot(&state.other_hits);
                let all = TAB_PATHS
                    .iter()
                    .all(|path| other.iter().any(|hit| hit == &format!("tab {path}")));
                if all || since > Duration::from_secs(15) {
                    let code = verdict(state);
                    finish(state, code);
                }
            }
            _ => {}
        }
    }

    fn verdict(state: &State) -> i32 {
        let mut failures = Vec::new();
        let other = snapshot(&state.other_hits);
        let panel = snapshot(&state.panel_hits);
        let bridge = snapshot(&state.bridge_hits);
        eprintln!("cef_origin_lock: panel origin received {panel:?}");
        eprintln!("cef_origin_lock: bridge received {bridge:?}");
        eprintln!("cef_origin_lock: second origin received {other:?}");

        // Every connection the second origin saw while only the panel ran is a leak, a request
        // or a bare connection alike.
        let leaked: Vec<&String> = other
            .iter()
            .filter(|hit| !hit.starts_with("tab "))
            .collect();
        if !leaked.is_empty() {
            failures.push(format!("the panel reached the second origin: {leaked:?}"));
        }
        let results = results();
        for name in MUST_LOAD {
            if results.get(*name).map(String::as_str) != Some("ok") {
                failures.push(format!("{name} did not load: {:?}", results.get(*name)));
            }
        }
        for name in MUST_FAIL {
            if results.get(*name).map(String::as_str) != Some("blocked") {
                failures.push(format!("{name} was not blocked: {:?}", results.get(*name)));
            }
        }
        if results.get("popup-null").map(String::as_str) != Some("ok") {
            failures.push("window.open returned a window".to_owned());
        }
        if results.get("sw-registered").map(String::as_str) == Some("ok") {
            failures.push("a service worker registered from a URL".to_owned());
        }
        let panel_got = |path: &str| panel.iter().any(|hit| hit == &format!("panel {path}"));
        for path in [
            "/self",
            "/ok.gif",
            "/ok.js",
            "/ws",
            "/redirect-img",
            "/redirect-fetch",
        ] {
            if !panel_got(path) {
                failures.push(format!("the panel origin never received {path}"));
            }
        }
        // Worker scripts from a URL are refused before they leave, even at the panel's origin.
        for path in ["/worker.js", "/sw.js", "/sw-ran"] {
            if panel_got(path) {
                failures.push(format!(
                    "the panel origin received the worker script {path}"
                ));
            }
        }
        if !bridge.iter().any(|hit| hit == "panel /api/ping") {
            failures.push("the bridge never received /api/ping".to_owned());
        }
        let gesture = format!("{}/panel-gesture-popup", state.origins.other);
        let tabs = OPEN_TABS
            .lock()
            .map(|tabs| tabs.clone())
            .unwrap_or_default();
        if !tabs.iter().any(|tab| tab.url == gesture) {
            failures.push(format!(
                "the user's new-tab click did not reach the host as a tab request: {tabs:?}"
            ));
        }
        if let Some(stray) = tabs.iter().find(|tab| tab.url != gesture) {
            failures.push(format!(
                "an unexpected tab request reached the host: {stray:?}"
            ));
        }
        for path in TAB_PATHS {
            if !other.iter().any(|hit| hit == &format!("tab {path}")) {
                failures.push(format!(
                    "the ordinary Browser view never reached the second origin's {path}"
                ));
            }
        }

        if failures.is_empty() {
            eprintln!(
                "cef_origin_lock: ok  the panel's {} blocked requests never reached the second origin; its own origin, bridge and WebSocket loaded; the Browser view reached the second origin unrestricted",
                MUST_FAIL.len()
            );
            0
        } else {
            for failure in &failures {
                eprintln!("cef_origin_lock: FAIL {failure}");
            }
            1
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
                "cef_origin_lock: cannot start CEF without the slot-0 early malloc zone ({early_zone_status:?})"
            );
            return 1;
        }
        if let Some(code) = conn_web::maybe_run_subprocess() {
            return code;
        }

        let shared = Arc::new(Mutex::new(Origins {
            panel: String::new(),
            bridge: String::new(),
            other: String::new(),
        }));
        let panel_hits: Hits = Arc::default();
        let bridge_hits: Hits = Arc::default();
        let other_hits: Hits = Arc::default();
        let (Some(panel), Some(bridge), Some(other)) = (
            serve(Role::Panel, panel_hits.clone(), shared.clone()),
            serve(Role::Bridge, bridge_hits.clone(), shared.clone()),
            serve(Role::Other, other_hits.clone(), shared.clone()),
        ) else {
            eprintln!("cef_origin_lock: could not start the loopback servers");
            return 1;
        };
        eprintln!("cef_origin_lock: panel {panel}, bridge {bridge}, second origin {other}");
        let origins = Origins {
            panel: panel.clone(),
            bridge: bridge.clone(),
            other: other.clone(),
        };
        if let Ok(mut slot) = shared.lock() {
            *slot = Origins {
                panel,
                bridge,
                other,
            };
        }

        let runtime = WebRuntime::global();
        if let Err(err) = runtime.ensure_installed(|pct| {
            eprintln!("cef_origin_lock: downloading CEF ({pct}%)");
        }) {
            eprintln!("cef_origin_lock: ensure_installed failed: {err}");
            return 1;
        }
        // SAFETY: Called on the main thread to initialize NSApplication for the run loop.
        unsafe { conn_smoke_init_app() };
        let profile_dir = std::env::temp_dir().join(format!(
            "conn-web-origin-lock-profile-{}",
            std::process::id()
        ));
        let options = StartOptions {
            remote_debugging_port: None,
            profile_dir: Some(profile_dir.clone()),
        };
        if let Err(err) = runtime.start_with_options(options) {
            eprintln!("cef_origin_lock: start failed: {err}");
            let _ = std::fs::remove_dir_all(&profile_dir);
            return 1;
        }
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(State {
                profile_dir,
                origins,
                panel_hits,
                bridge_hits,
                other_hits,
                panel: None,
                tab: None,
                phase: Phase::Starting,
                phase_at: Instant::now(),
                started_at: Instant::now(),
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
        eprintln!("cef_origin_lock is only supported on macOS");
        std::process::exit(1);
    }
}
