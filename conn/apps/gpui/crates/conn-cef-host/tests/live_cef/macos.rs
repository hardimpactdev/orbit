//! One bounded `conn-cef-host --backend cef --test-hooks` session in disposable socket and
//! profile directories, a local HTTP server on two sites (`127.0.0.1` and `localhost`, so a
//! navigation between them swaps renderer processes), and the scenarios run in order through
//! one [`HostProxy`]. The host watches AppKit for its whole life; the last scenario proves it never
//! created or showed a native window, through every dialog, picker, download, right-click menu
//! and offscreen DevTools companion before it. The DevTools scenarios also prove the host never
//! listens on a TCP debugging port.
//!
//! The server logs every request it receives (`Host` and target), so the panel isolation
//! scenario can prove a refused request never left Chromium.

#![expect(
    clippy::expect_used,
    clippy::panic,
    reason = "the scenarios panic as assertions"
)]

use conn_cef_host::chromium::{SLOW_TEARDOWN, TEARDOWN_LIMIT};
use conn_web::ipc::PeerRequirement;
use conn_web::proxy::{HostProxy, PageHandle, PageRequest, ProxyError};
use conn_web_proto::{
    ClientToHost, ConsoleAction, ConsoleRule, ContextMenuEntry, ContextMenuReply,
    ContextMenuRequest, Cursor, DialogKind, DialogRequest, DocumentId, EditCommand, ExecuteJs,
    Hello, HiddenMode, HostToClient, INSPECT_COMMAND_ID, InputEvent, JsOutcome, KeyPhase,
    LoadEvent, MAX_DOCUMENT_BLOB_BYTES, Modifiers, MouseButton, NetworkPolicy, OpaqueBlob, PageId,
    PagePolicy, PanelNetworkPolicy, PickerMode, PickerRequest, PointerPhase, PopupPolicy,
    ProfileSelector, RejectReason, RequestId, Role, ScriptOrigins, ScriptTokenTemplate,
    ScriptWorld,
};
use conn_web_proto::{
    CredentialField, CredentialSecret, CredentialTarget, FillCredential, FillCredentialOutcome,
};
use serde_json::{Value, json};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

const REQUIRE_ENV: &str = "CONN_REQUIRE_CEF_HOST_LIVE";
const ARCHIVE: &str = "6d7936cdd55ef30cf351a6358b2d922becefe87b25a8a8870a2b9ff5af2d39f6";
const CHANNEL: &str = "dev";
/// How long the host may take to start Chromium.
const START_TIMEOUT: Duration = Duration::from_secs(90);
/// How long a host may take to shut Chromium down before its launcher kills it. A busy runner needs more than the app's
/// `DEFAULT_SHUTDOWN_GRACE`, whose kill `conn-web`'s `host_session` test covers.
const EXIT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a host that leaves on its own may take to exit. Chromium's teardown takes as long as the machine is busy; a
/// hung one ends itself, abnormally, at the host's own limit, so this only has to outlast that.
const LEAVE_TIMEOUT: Duration = TEARDOWN_LIMIT.saturating_add(Duration::from_secs(10));
/// How long one page event may take.
const EVENT_TIMEOUT: Duration = Duration::from_secs(20);
/// `ExecuteJs` timeout.
const JS_TIMEOUT_MS: u32 = 10_000;
const WIDTH: u32 = 640;
const HEIGHT: u32 = 400;
const TOKEN_PLACEHOLDER: &str = "__CONN_TOKEN__";
/// What `/download` serves.
const DOWNLOAD_BODY: &str = "conn-live-download-body";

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
    (
        "js_dialogs_route_to_the_controller_and_lost_ones_are_cancelled",
        js_dialogs_route_to_the_controller_and_lost_ones_are_cancelled,
    ),
    (
        "file_pickers_route_to_the_controller",
        file_pickers_route_to_the_controller,
    ),
    (
        "downloads_save_where_the_controller_says_or_nowhere",
        downloads_save_where_the_controller_says_or_nowhere,
    ),
    (
        "devtools_opens_offscreen_and_bridges_real_frontend_cdp",
        devtools_opens_offscreen_and_bridges_real_frontend_cdp,
    ),
    (
        "right_click_inspect_reveals_the_node_under_a_scrolled_point",
        right_click_inspect_reveals_the_node_under_a_scrolled_point,
    ),
    (
        "automation_and_the_frontend_share_the_session_without_cross_talk",
        automation_and_the_frontend_share_the_session_without_cross_talk,
    ),
    (
        "devtools_and_menus_follow_the_controller_lifecycle",
        devtools_and_menus_follow_the_controller_lifecycle,
    ),
    (
        "closing_devtools_never_leaves_the_page_paused_or_inspecting",
        closing_devtools_never_leaves_the_page_paused_or_inspecting,
    ),
    (
        "devtools_opens_no_debugging_port",
        devtools_opens_no_debugging_port,
    ),
    (
        "panel_isolation_holds_every_request_kind",
        panel_isolation_holds_every_request_kind,
    ),
    (
        "toolbar_responses_carry_headers_and_absent_ones_clear",
        toolbar_responses_carry_headers_and_absent_ones_clear,
    ),
    (
        "hidden_modes_switch_in_place_and_restore_the_frame_rate",
        hidden_modes_switch_in_place_and_restore_the_frame_rate,
    ),
    (
        "a_navigation_origin_holds_the_main_frame",
        a_navigation_origin_holds_the_main_frame,
    ),
    (
        "cursors_are_reported_and_seeded_on_reconnect",
        cursors_are_reported_and_seeded_on_reconnect,
    ),
    (
        "load_events_report_starts_ends_and_failures",
        load_events_report_starts_ends_and_failures,
    ),
    (
        "history_goes_back_forward_and_reloads",
        history_goes_back_forward_and_reloads,
    ),
    (
        "a_route_keeps_the_document_and_a_reload_starts_one_with_its_scripts",
        a_route_keeps_the_document_and_a_reload_starts_one_with_its_scripts,
    ),
    (
        "a_bridged_page_from_history_reports_once_it_committed",
        a_bridged_page_from_history_reports_once_it_committed,
    ),
    (
        "a_document_blob_is_recovered_on_reattach_and_cleared_by_a_commit",
        a_document_blob_is_recovered_on_reattach_and_cleared_by_a_commit,
    ),
    (
        "a_credential_lock_seals_the_document_and_refuses_exposure",
        a_credential_lock_seals_the_document_and_refuses_exposure,
    ),
    (
        "credential_fills_release_only_before_exposure_and_never_overlap",
        credential_fills_release_only_before_exposure_and_never_overlap,
    ),
    (
        "credential_fills_find_their_field_and_the_lock_follows_the_document",
        credential_fills_find_their_field_and_the_lock_follows_the_document,
    ),
    (
        "edit_commands_run_and_a_lock_refuses_copy_and_cut",
        edit_commands_run_and_a_lock_refuses_copy_and_cut,
    ),
    (
        "favicons_reach_the_controller_only_for_unlocked_documents",
        favicons_reach_the_controller_only_for_unlocked_documents,
    ),
    (
        "a_same_url_reload_after_a_lock_gets_only_its_own_icon",
        a_same_url_reload_after_a_lock_gets_only_its_own_icon,
    ),
    (
        "an_unmounted_panel_holds_about_blank_and_mounts_once",
        an_unmounted_panel_holds_about_blank_and_mounts_once,
    ),
    (
        "a_host_session_child_streams_snapshots_and_is_reaped",
        a_host_session_child_streams_snapshots_and_is_reaped,
    ),
    (
        "concurrent_panel_pages_share_a_mount_and_keep_their_own_bridges",
        concurrent_panel_pages_share_a_mount_and_keep_their_own_bridges,
    ),
    (
        "ephemeral_profiles_are_each_pages_own_and_leave_nothing_on_disk",
        ephemeral_profiles_are_each_pages_own_and_leave_nothing_on_disk,
    ),
    (
        "an_any_https_template_never_reaches_http_or_blob_documents",
        an_any_https_template_never_reaches_http_or_blob_documents,
    ),
    (
        "a_staged_host_spawns_renderers_after_conn_mac_is_deleted",
        a_staged_host_spawns_renderers_after_conn_mac_is_deleted,
    ),
    (
        "an_unlocked_page_survives_detach_connect_or_start_and_attach",
        an_unlocked_page_survives_detach_connect_or_start_and_attach,
    ),
    (
        "a_locked_document_stays_locked_across_detach_and_reattach",
        a_locked_document_stays_locked_across_detach_and_reattach,
    ),
    (
        "a_stale_dev_bundle_is_replaced_by_a_restaged_host",
        a_stale_dev_bundle_is_replaced_by_a_restaged_host,
    ),
    (
        "a_read_only_observer_watches_through_a_read_only_ring",
        a_read_only_observer_watches_through_a_read_only_ring,
    ),
    (
        "key_contract_blink_inserts_once_and_honors_prevent_default",
        key_contract_blink_inserts_once_and_honors_prevent_default,
    ),
    (
        "an_input_seal_fences_cdp_keys_ime_edits_and_a_focused_oopif",
        an_input_seal_fences_cdp_keys_ime_edits_and_a_focused_oopif,
    ),
    // Last: it covers every scenario before it.
    (
        "a_shut_down_host_frees_its_profile_before_its_lock_and_keeps_cookies",
        a_shut_down_host_frees_its_profile_before_its_lock_and_keeps_cookies,
    ),
    (
        "the_disconnect_grace_keeps_pages_for_a_returning_client_then_exits",
        the_disconnect_grace_keeps_pages_for_a_returning_client_then_exits,
    ),
    (
        "the_idle_exit_waits_while_disconnected_and_fires_at_zero_views",
        the_idle_exit_waits_while_disconnected_and_fires_at_zero_views,
    ),
    (
        "no_native_window_was_created_or_shown",
        no_native_window_was_created_or_shown,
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

// READY detaches piped stderr. Only the host's sanitized lifecycle log is safe to print
// here, since Chromium's own output can include page data.
fn host_log_tail(dir: &Path) -> String {
    let Ok(log) = std::fs::read_to_string(dir.join("host.log")) else {
        return "host lifecycle log unavailable".into();
    };
    let mut tail: Vec<_> = log.lines().rev().take(12).collect();
    tail.reverse();
    format!("host lifecycle log:\n{}", tail.join("\n"))
}

struct Session {
    daemon: Child,
    dir: PathBuf,
    proxy: HostProxy,
    /// `http://127.0.0.1:<port>`.
    site_a: String,
    /// `http://localhost:<port>`: another site, so another renderer process.
    site_b: String,
    /// `http://127.0.0.1:<other port>`: a panel's bridge.
    bridge: String,
    next_request: u64,
    root_dir: tempfile::TempDir,
}

impl Session {
    fn start() -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = root.path().join("ns");
        let profile = root.path().join("profile");
        let port = serve_http();
        let bridge_port = serve_http();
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
            .arg("--log-file")
            .arg(dir.join("host.log"))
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
            bridge: format!("http://127.0.0.1:{bridge_port}"),
            next_request: 1 << 40,
            root_dir: root,
        }
    }

    /// The session's disposable root: sockets, profile and test files.
    fn root(&self) -> PathBuf {
        self.root_dir.path().to_path_buf()
    }

    fn request_id(&mut self) -> RequestId {
        self.next_request += 1;
        RequestId(self.next_request)
    }

    /// Creates a page on `url` and waits for its document.
    fn create(&self, url: &str) -> (PageHandle, DocumentId) {
        self.create_with(url, ProfileSelector::Shared, PagePolicy::default())
    }

    /// Creates a page on `url` in `profile` under `policy` and waits for its document.
    fn create_with(
        &self,
        url: &str,
        profile: ProfileSelector,
        policy: PagePolicy,
    ) -> (PageHandle, DocumentId) {
        self.create_in(url, profile, policy, "the new page's document commit")
    }

    /// [`Self::create_with`], naming `stage` if the commit never arrives.
    fn create_in(
        &self,
        url: &str,
        profile: ProfileSelector,
        policy: PagePolicy,
        stage: &str,
    ) -> (PageHandle, DocumentId) {
        let page = self
            .proxy
            .create_page(PageRequest {
                url: url.to_owned(),
                profile,
                policy,
                width: WIDTH,
                height: HEIGHT,
                scale_milli: 1000,
            })
            .expect("create page");
        let document = self.committed_in(page.id(), url, stage);
        (page, document)
    }

    /// Navigates and waits for the new document.
    fn navigate(&self, page: &PageHandle, url: &str) -> DocumentId {
        page.navigate(url).expect("navigate");
        self.committed(page.id(), url)
    }

    /// Waits for `page`'s document at `url` to commit.
    fn committed(&self, page: PageId, url: &str) -> DocumentId {
        self.committed_in(page, url, "the document commit")
    }

    /// [`Self::committed`], naming `stage` on timeout.
    fn committed_in(&self, page: PageId, url: &str, stage: &str) -> DocumentId {
        wait_event_in(&self.proxy, stage, |event| match event {
            HostToClient::DocumentCommitted(commit) if commit.page == page && commit.url == url => {
                Some(commit.document)
            }
            _ => None,
        })
    }

    /// Waits for `page`'s next dialog.
    fn dialog(&self, page: PageId) -> DialogRequest {
        wait_event(&self.proxy, |event| match event {
            HostToClient::Dialog(dialog) if dialog.page == page => Some(dialog.clone()),
            _ => None,
        })
    }

    /// Waits for `page`'s next picker.
    fn picker(&self, page: PageId) -> PickerRequest {
        self.picker_in(page, "the file picker")
    }

    /// [`Self::picker`], naming `stage` on timeout.
    fn picker_in(&self, page: PageId, stage: &str) -> PickerRequest {
        wait_event_in(&self.proxy, stage, |event| match event {
            HostToClient::Picker(picker) if picker.page == page => Some(picker.clone()),
            _ => None,
        })
    }

    /// Waits for a `StaleReply` refusal.
    fn stale_reply(&self) {
        self.stale_reply_in("the stale-reply refusal");
    }

    /// [`Self::stale_reply`], naming `stage` on timeout.
    fn stale_reply_in(&self, stage: &str) {
        wait_event_in(&self.proxy, stage, |event| match event {
            HostToClient::Rejected {
                reason: RejectReason::StaleReply,
                ..
            } => Some(()),
            _ => None,
        });
    }

    /// Waits for `parent`'s DevTools companion to be announced; returns it.
    fn devtools_attached(&self, parent: PageId) -> PageId {
        wait_event(&self.proxy, |event| match event {
            HostToClient::DevToolsAttached {
                parent: p,
                snapshot,
                ..
            } if *p == parent => Some(snapshot.page),
            _ => None,
        })
    }

    /// Waits for `page`'s next right-click menu.
    fn menu(&self, page: PageId) -> ContextMenuRequest {
        wait_event(&self.proxy, |event| match event {
            HostToClient::ContextMenu(menu) if menu.page == page => Some(menu.clone()),
            _ => None,
        })
    }

    fn shutdown(mut self) -> bool {
        let _ = self.proxy.shutdown_host();
        let deadline = Instant::now() + LEAVE_TIMEOUT;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.daemon.try_wait() {
                if !status.success() {
                    eprintln!(
                        "live_cef: host exited with {status}\n{}",
                        host_log_tail(&self.dir)
                    );
                }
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
fn wait_event<T>(proxy: &HostProxy, pick: impl FnMut(&HostToClient) -> Option<T>) -> T {
    wait_event_in(proxy, "a matching host event", pick)
}

/// [`wait_event`], naming `stage` in the timeout panic so a failure points at its step.
fn wait_event_in<T>(
    proxy: &HostProxy,
    stage: &str,
    mut pick: impl FnMut(&HostToClient) -> Option<T>,
) -> T {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match proxy.next_event(left) {
            Ok(event) => {
                if let Some(found) = pick(&event) {
                    return found;
                }
            }
            Err(ProxyError::Timeout) => {
                panic!("waiting for {stage}: no matching host event in {EVENT_TIMEOUT:?}")
            }
            Err(err) => panic!("waiting for {stage}: host connection failed: {err}"),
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

/// Clicks the view at (`x`, `y`): a trusted user gesture.
fn click(page: &mut PageHandle, x: f32, y: f32) {
    let modifiers = Modifiers::default();
    page.input(InputEvent::Focus { focused: true })
        .expect("focus");
    page.input(InputEvent::Pointer {
        phase: PointerPhase::Move,
        x,
        y,
        modifiers,
    })
    .expect("move");
    for down in [true, false] {
        page.input(InputEvent::Button {
            button: MouseButton::Left,
            down,
            clicks: 1,
            x,
            y,
            modifiers,
        })
        .expect("click");
    }
}

/// Polls `source` until its value is `want`.
fn wait_value(page: &PageHandle, document: DocumentId, origin: &str, source: &str, want: &Value) {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    loop {
        let got = value(page, document, origin, &main_world(), source);
        if &got == want {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{source:?} stayed {got}, never {want}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A file under `dir` (at most `depth` levels down) whose name contains `name`.
fn find_named(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if entry.file_name().to_string_lossy().contains(name) {
            return Some(path);
        }
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir
            && depth > 0
            && let Some(found) = find_named(&path, name, depth - 1)
        {
            return Some(found);
        }
    }
    None
}

/// What the host's native window observer saw since the host started.
fn native_windows(page: &PageHandle) -> Value {
    hook(page, "ConnHost.nativeWindows")
}

fn assert_no_native_windows(page: &PageHandle, label: &str) {
    let seen = native_windows(page);
    assert_eq!(
        seen["total"],
        json!(0),
        "{label}: the host created or showed native windows: {seen}"
    );
}

// ---------------------------------------------------------------------------------------------
// The local web server
// ---------------------------------------------------------------------------------------------

/// Every request the server received: `<Host header> <target>`.
static SERVED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether the server received a request whose `Host` starts with `host` and whose target
/// contains `needle`.
fn served(host: &str, needle: &str) -> bool {
    SERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .any(|line| {
            line.split_once(' ')
                .is_some_and(|(h, target)| h.starts_with(host) && target.contains(needle))
        })
}

/// Any request whose target contains `needle`, on any host.
fn served_anywhere(needle: &str) -> bool {
    served("", needle)
}

/// Waits until the server received `needle` from `host`.
fn wait_served(host: &str, needle: &str) {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while !served(host, needle) {
        assert!(Instant::now() < deadline, "{host} never requested {needle}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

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
    let query = head
        .split_whitespace()
        .nth(1)
        .and_then(|target| target.split_once('?'))
        .map_or("", |(_, query)| query)
        .to_owned();
    let host = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("host")
                .then(|| value.trim().to_owned())
        })
        .unwrap_or_default();
    let target = head.split_whitespace().nth(1).unwrap_or("/").to_owned();
    SERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(format!("{host} {target}"));
    if path == "/redirect" {
        // `to=<url>`, unencoded: the rest of the query.
        let to = query.strip_prefix("to=").unwrap_or("/plain");
        let _ = write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nCache-Control: no-store\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        return;
    }
    if path == "/toolbar-cached" {
        // As Laravel answers: the browser keeps the page, and a history step takes it from there.
        let body = "<!doctype html><title>toolbar</title><body>toolbar</body>";
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
             x-toolbar-summary: summary-{query}\r\nCache-Control: no-cache, private\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        return;
    }
    if path == "/toolbar" {
        let body = "<!doctype html><title>toolbar</title><body>toolbar</body>";
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
             x-toolbar: {{\"full\":\"{query}\"}}\r\nx-toolbar-summary: summary-{query}\r\n\
             Access-Control-Allow-Origin: *\r\n\
             Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        return;
    }
    if path == "/slow" {
        std::thread::sleep(Duration::from_secs(5));
    }
    if path.starts_with("/cred/") {
        respond_credential(stream, &path, &head, &host);
        return;
    }
    if path == "/favicon" {
        let body = format!(
            "<!doctype html><html><head><title>favicon</title>\
             <link rel=\"icon\" href=\"{ICON_DATA_URL}\"></head>\
             <body style=\"margin:0\"><p id=\"text\">favicon text to select</p>\
             <input id=\"field\" value=\"\"></body></html>"
        );
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
             Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        return;
    }
    if path == "/seal" {
        // A cross-site iframe (another renderer process) holding an input; it reports its
        // input's state to the page every 20 ms.
        let port = host.rsplit(':').next().unwrap_or("80");
        let body = format!(
            "<!doctype html><html><head><title>seal</title></head>\
             <body style=\"margin:0\"><input id=\"main\" style=\"display:block;height:40px\">\
             <iframe id=\"inner\" src=\"http://localhost:{port}/seal-frame\" \
             style=\"position:fixed;left:0;top:100px;width:400px;height:120px;border:0\">\
             </iframe><script>window.__inner = null;\
             addEventListener('message', (e) => {{ window.__inner = e.data; }});</script>\
             </body></html>"
        );
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\
             Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        return;
    }
    if path == "/download" {
        // An attachment named by the query (`name=<file>`).
        let name = query
            .split('&')
            .find_map(|pair| pair.strip_prefix("name="))
            .unwrap_or("download.bin");
        let body = DOWNLOAD_BODY;
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
             Content-Disposition: attachment; filename=\"{name}\"\r\n\
             Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        return;
    }
    let (status, body) = match path.as_str() {
        "/persist" => (
            "200 OK",
            "<!doctype html><html><head><title>persist</title></head>\
             <body style=\"margin:0;height:6000px;background:rgb(255,255,255)\">\
             <input id=\"field\" value=\"\" \
             style=\"position:fixed;left:0;top:0;width:300px;height:30px\">\
             <script>window.__ws = [];</script></body></html>",
        ),
        "/seal-frame" => (
            "200 OK",
            "<!doctype html><html><head><title>seal-frame</title></head>\
             <body style=\"margin:0\"><input id=\"f\" \
             style=\"position:fixed;left:0;top:0;width:400px;height:120px\">\
             <script>setInterval(() => parent.postMessage({\
               value: f.value, start: f.selectionStart, end: f.selectionEnd,\
               focused: document.hasFocus() && document.activeElement === f,\
             }, '*'), 20);</script></body></html>",
        ),
        "/cursor" => (
            "200 OK",
            "<!doctype html><html><head><title>cursor</title></head>\
             <body style=\"margin:0;height:100vh;cursor:pointer\">cursor</body></html>",
        ),
        "/plain" | "/slow" => (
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
        "/dialogs" => (
            "200 OK",
            "<!doctype html><html><head><title>dialogs</title><script>\
             window.__log = [];\
             window.addEventListener('beforeunload', (e) => {\
               if (window.__guard) { e.preventDefault(); e.returnValue = 'stay'; }\
             });\
             </script></head><body style=\"margin:0;height:100vh\">dialogs</body></html>",
        ),
        "/inspect" => (
            "200 OK",
            "<!doctype html><html><head><title>inspect-fixture</title></head>\
             <body style=\"margin:0\">\
             <div id=\"spacer\" style=\"height:1500px;background:rgb(255,255,255)\">top</div>\
             <div id=\"deep-target\" style=\"height:300px;background:rgb(0,128,0)\">deep</div>\
             <div id=\"after\" style=\"height:1500px\">after</div></body></html>",
        ),
        "/picker" => (
            "200 OK",
            "<!doctype html><html><head><title>picker</title></head>\
             <body style=\"margin:0;background:rgb(255,0,255)\">\
             <input id=\"f\" type=\"file\" accept=\".txt,image/png\" \
             style=\"position:fixed;left:0;top:0;width:100vw;height:100vh;opacity:0.01\">\
             <script>window.__events = [];\
             f.addEventListener('change', () => __events.push('change:' + \
               [...f.files].map((x) => x.name + '/' + x.size).join(',')));\
             f.addEventListener('cancel', () => __events.push('cancel'));</script>\
             </body></html>",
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

/// The synthetic login fixture. `/cred/login` builds its form from its query:
///
/// - always a `#user` (`autocomplete=username`) and, unless `shadow`, a `#pw`
///   (`current-password`) in `<form id=f method=post action=/cred/submit>` with a submit button;
/// - `shadow`: `#pw` lives in an open shadow root instead; `two`: a second, focused `#pw2`
///   (`new-password`); `otp`: an `#otp` text input (`one-time-code`);
/// - `mutate=type` / `mutate=detach`: `#pw`'s focus handler turns it into a text input / removes
///   it (kept as `window.__gone`);
/// - `alert`: a credential change alerts the value; `debug`: a timer ticks every 30 ms;
///   `spa`: a credential change pushes a history entry; `hang=<ms>`: the page hangs after `ms`.
///
/// Every input records its `input` and `change` events in `window.__events`, logs the value to
/// the console, and keeps what it saw in `sessionStorage.cred` (the value, the fill mark, the
/// lock flag), so a later same-origin document can read it.
/// `/cred/sandboxed` is the login page under `Content-Security-Policy: sandbox`: an opaque
/// security origin at an `http` URL. `/cred/submit` takes the form's POST.
const CREDENTIAL_PAGE: &str = r#"<!doctype html><html><head><title>login</title></head>
<body style="margin:0"><form id="f" method="post" action="/cred/submit"></form><script>
const q = new URLSearchParams(location.search);
const form = document.getElementById('f');
window.__events = [];
const add = (id, type, hint, parent) => {
  const input = document.createElement('input');
  input.id = id; input.name = id; input.type = type; input.autocomplete = hint;
  input.style.cssText = 'display:block;width:240px;height:24px;margin:4px';
  const record = (e) => {
    window.__events.push(e.type + ':' + id + ':' + (e.inputType || ''));
    console.log('console-saw:' + input.value);
    if (id === 'user') { return; }
    const d = Object.getOwnPropertyDescriptor(window, '__connCredentialLocked');
    sessionStorage.setItem('cred', JSON.stringify({
      id, value: input.value, mark: input[Symbol.for('conn.credentialFilled')] === true,
      locked: !!d && d.value === true && d.writable === false && d.configurable === false,
      events: window.__events.slice(),
    }));
    if (e.type === 'change' && q.has('alert')) { setTimeout(() => alert('alert-saw:' + input.value), 50); }
    if (e.type === 'change' && q.has('spa')) { setTimeout(() => history.pushState({}, '', '/cred/login?spa=done'), 50); }
  };
  input.addEventListener('input', record);
  input.addEventListener('change', record);
  (parent || form).appendChild(input);
  return input;
};
add('user', 'text', 'username');
let pw = null;
if (q.has('shadow')) {
  const holder = document.createElement('div');
  form.appendChild(holder);
  pw = add('pw', 'password', 'current-password', holder.attachShadow({ mode: 'open' }));
} else {
  pw = add('pw', 'password', 'current-password');
}
if (q.has('two')) { add('pw2', 'password', 'new-password').focus(); }
if (q.has('otp')) { add('otp', 'text', 'one-time-code'); }
if (q.get('mutate') === 'type') { pw.addEventListener('focus', () => { pw.type = 'text'; }); }
if (q.get('mutate') === 'detach') { pw.addEventListener('focus', () => { window.__gone = pw; pw.remove(); }); }
if (q.has('debug')) { setInterval(() => { window.__tick = (window.__tick || 0) + 1; }, 30); }
if (q.has('hang')) { setTimeout(() => { for (;;) {} }, Number(q.get('hang'))); }
if (q.has('icon')) { setTimeout(() => {
  const link = document.createElement('link'); link.rel = 'icon'; link.href = ICON_DATA_URL;
  document.head.appendChild(link);
}, Number(q.get('icon'))); }
const submit = document.createElement('button');
submit.type = 'submit'; submit.textContent = 'Sign in';
form.appendChild(submit);
</script></body></html>"#;

/// A 1×1 PNG as a `data:` URL: a favicon the browser decodes without a request.
const ICON_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

fn credential_page() -> String {
    CREDENTIAL_PAGE.replace("ICON_DATA_URL", &format!("{ICON_DATA_URL:?}"))
}

fn respond_credential(mut stream: TcpStream, path: &str, head: &str, host: &str) {
    let mut extra = String::new();
    let body = match path {
        "/cred/login" => credential_page(),
        "/cred/sandboxed" => {
            extra.push_str("Content-Security-Policy: sandbox allow-scripts allow-forms\r\n");
            credential_page()
        }
        "/cred/submit" => {
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0)
                .min(64 * 1024);
            let mut posted = vec![0u8; length];
            let _ = stream.read_exact(&mut posted);
            SERVED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(format!(
                    "{host} /cred/submit#posted-{}",
                    String::from_utf8_lossy(&posted).contains("pw=")
                ));
            "<!doctype html><title>welcome</title><body>welcome</body>".to_owned()
        }
        _ => "<!doctype html><title>check</title><body>check</body>".to_owned(),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n{extra}\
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
        origins: ScriptOrigins::Exact {
            origins: vec![origin.clone()],
        },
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
        origins: ScriptOrigins::Exact {
            origins: vec![origin.clone()],
        },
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

/// (7) `alert`, `confirm`, `prompt` and `beforeunload` (keeping `is_reload`) reach the controller
/// as `DialogRequest`s and its `DialogReply` resolves them in the page; each is answered once. A
/// dialog whose controller disconnects is cancelled at once, and one CEF dismisses on navigation
/// is forgotten: neither leaves the page hanging.
fn js_dialogs_route_to_the_controller_and_lost_ones_are_cancelled(session: &mut Session) {
    let origin = session.site_a.clone();
    let (mut page, document) = session.create(&format!("{origin}/dialogs?round=1"));
    let id = page.id();
    let run = |page: &PageHandle, source: &str| {
        value(page, document, &origin, &main_world(), source);
    };

    run(
        &page,
        "setTimeout(() => { alert('hello'); __log.push('alerted'); }, 0); 1",
    );
    let alert = session.dialog(id);
    assert_eq!(
        alert.kind,
        DialogKind::Alert {
            message: "hello".into()
        },
        "alert"
    );
    assert_eq!(
        (alert.document, alert.origin.as_str()),
        (document, origin.as_str()),
        "the dialog names its document and origin"
    );
    page.reply_dialog(alert.id, true, None).expect("reply");

    for accept in [false, true] {
        run(
            &page,
            "setTimeout(() => { __log.push(confirm('sure?')); }, 0); 1",
        );
        let confirm = session.dialog(id);
        assert_eq!(
            confirm.kind,
            DialogKind::Confirm {
                message: "sure?".into()
            },
            "confirm"
        );
        page.reply_dialog(confirm.id, accept, None).expect("reply");
    }

    run(
        &page,
        "setTimeout(() => { __log.push(prompt('name?', 'anon')); }, 0); 1",
    );
    let prompt = session.dialog(id);
    assert_eq!(
        prompt.kind,
        DialogKind::Prompt {
            message: "name?".into(),
            default_text: "anon".into()
        },
        "prompt keeps its default text"
    );
    page.reply_dialog(prompt.id, true, Some("conn".into()))
        .expect("reply");
    wait_value(
        &page,
        document,
        &origin,
        "__log",
        &json!(["alerted", false, true, "conn"]),
    );
    page.reply_dialog(prompt.id, false, None).expect("reply");
    session.stale_reply();

    // `beforeunload` needs a user gesture first. A cancelled reload keeps the document.
    click(&mut page, 20.0, 20.0);
    run(&page, "window.__guard = true; 1");
    page.send_with_epoch(|page, epoch| ClientToHost::History {
        page,
        epoch,
        delta: 0,
    })
    .expect("reload");
    let reload = session.dialog(id);
    assert_eq!(
        reload.kind,
        DialogKind::BeforeUnload { is_reload: true },
        "a reload keeps is_reload"
    );
    page.reply_dialog(reload.id, false, None).expect("stay");
    wait_value(
        &page,
        document,
        &origin,
        "[window.__guard, __log.length]",
        &json!([true, 4]),
    );
    let next = format!("{origin}/dialogs?round=2");
    page.navigate(&next).expect("navigate");
    let leave = session.dialog(id);
    assert_eq!(
        leave.kind,
        DialogKind::BeforeUnload { is_reload: false },
        "leaving is not a reload"
    );
    page.reply_dialog(leave.id, true, None).expect("leave");
    let document = session.committed(id, &next);

    // A controller that disconnects with a dialog open: cancelled at once, not left to hang.
    value(
        &page,
        document,
        &origin,
        &main_world(),
        "setTimeout(() => { window.__answer = confirm('still there?'); }, 0); 1",
    );
    let lost = session.dialog(id);
    drop(page);
    let old = std::mem::replace(&mut session.proxy, connect(&session.dir));
    drop(old);
    let page = session
        .proxy
        .attach(id, Role::Controller)
        .expect("reattach");
    assert_eq!(
        value(&page, document, &origin, &main_world(), "window.__answer"),
        json!(false),
        "the lost controller's dialog was cancelled, and the page runs on"
    );
    page.reply_dialog(lost.id, true, None).expect("late reply");
    session.stale_reply();

    // A dialog still open when the page navigates elsewhere is dismissed with its document.
    value(
        &page,
        document,
        &origin,
        &main_world(),
        "setTimeout(() => { alert('going'); }, 0); 1",
    );
    let going = session.dialog(id);
    let elsewhere = format!("{}/plain?dismissed", session.site_b);
    let replacement = session.navigate(&page, &elsewhere);
    page.reply_dialog(going.id, true, None).expect("late reply");
    session.stale_reply();
    assert_eq!(
        value(
            &page,
            replacement,
            &session.site_b,
            &main_world(),
            "document.title"
        ),
        json!("plain"),
        "the replacement document runs"
    );
    assert_no_native_windows(&page, "dialogs");
    page.close().expect("close");
}

/// Waits until `/picker` can take a click at (100, 100): the document has loaded, the file
/// input's box covers the point, and the fixture's own background has been painted into the
/// offscreen frame (a blank first frame does not count). Reads no host events, so nothing the
/// click later raises can be skipped.
fn picker_ready(page: &mut PageHandle, document: DocumentId, origin: &str) {
    wait_value(
        page,
        document,
        origin,
        "document.readyState === 'complete' && (() => {\
           const r = document.getElementById('f').getBoundingClientRect();\
           return r.left <= 100 && r.right > 100 && r.top <= 100 && r.bottom > 100;\
         })()",
        &json!(true),
    );
    // BGRA: the fixture's magenta body, seen through the near-transparent input.
    wait_pixel(page, |px| px[0] > 200 && px[1] < 50 && px[2] > 200);
}

/// (8) `<input type="file">` reaches the controller as a `PickerRequest`; its `PickerReply`
/// selects a file, and an empty one cancels.
fn file_pickers_route_to_the_controller(session: &mut Session) {
    let origin = session.site_a.clone();
    let (mut page, document) = session.create_in(
        &format!("{origin}/picker"),
        ProfileSelector::Shared,
        PagePolicy::default(),
        "the /picker document commit",
    );
    let id = page.id();
    let chosen = session.dir.join("chosen.txt");
    std::fs::write(&chosen, b"twelve bytes").expect("write chosen file");

    picker_ready(&mut page, document, &origin);
    click(&mut page, 100.0, 100.0);
    let picker = session.picker_in(id, "the first picker after the first click");
    assert_eq!(picker.mode, PickerMode::Open, "a single-file picker");
    assert!(
        picker.accept_types.iter().any(|t| t == ".txt"),
        "accept types reach the controller: {:?}",
        picker.accept_types
    );
    page.reply_picker(picker.id, vec![chosen.to_string_lossy().into_owned()])
        .expect("reply");
    wait_value(
        &page,
        document,
        &origin,
        "__events",
        &json!(["change:chosen.txt/12"]),
    );
    page.reply_picker(picker.id, Vec::new())
        .expect("late reply");
    session.stale_reply_in("the stale-reply refusal of the late picker reply");

    picker_ready(&mut page, document, &origin);
    click(&mut page, 100.0, 100.0);
    let again = session.picker_in(id, "the second picker after the second click");
    assert_ne!(again.id, picker.id, "every picker has its own id");
    page.reply_picker(again.id, Vec::new()).expect("cancel");
    wait_value(
        &page,
        document,
        &origin,
        "[__events, f.files.length]",
        &json!([["change:chosen.txt/12", "cancel"], 1]),
    );
    assert_no_native_windows(&page, "pickers");
    page.close().expect("close");
}

/// (9) A download asks the controller where to save (`PickerMode::Save` with the suggested
/// name) and saves exactly there with no Save panel; cancelled, it writes nothing anywhere.
fn downloads_save_where_the_controller_says_or_nowhere(session: &mut Session) {
    let origin = session.site_a.clone();
    let (page, document) = session.create(&format!("{origin}/plain?downloads"));
    let id = page.id();
    let tag = std::process::id();
    let saved_name = format!("conn-live-saved-{tag}.txt");
    let target = session.dir.join("downloads");
    std::fs::create_dir_all(&target).expect("downloads dir");
    let destination = target.join("chosen-destination.txt");

    page.navigate(&format!("{origin}/download?name={saved_name}"))
        .expect("download");
    let save = session.picker(id);
    assert_eq!(save.mode, PickerMode::Save, "a download is a save picker");
    assert_eq!(
        save.default_name.as_deref(),
        Some(saved_name.as_str()),
        "the suggested name reaches the controller"
    );
    page.reply_picker(save.id, vec![destination.to_string_lossy().into_owned()])
        .expect("save");
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while std::fs::read_to_string(&destination).ok().as_deref() != Some(DOWNLOAD_BODY) {
        assert!(
            Instant::now() < deadline,
            "the download never reached the chosen path"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let cancelled_name = format!("conn-live-cancelled-{tag}.txt");
    page.navigate(&format!("{origin}/download?name={cancelled_name}"))
        .expect("download");
    let cancel = session.picker(id);
    assert_eq!(
        cancel.default_name.as_deref(),
        Some(cancelled_name.as_str()),
        "the suggested name reaches the controller"
    );
    page.reply_picker(cancel.id, Vec::new()).expect("cancel");
    page.reply_picker(cancel.id, Vec::new())
        .expect("late reply");
    session.stale_reply();
    // Give a wrongly continued download time to land, then look where it could: the chosen
    // folder, the session's directories (the profile too), and the temporary directory CEF
    // falls back to for an empty path. (`~/Downloads` is TCC-protected: reading it would block
    // on a consent prompt, and the host never names it.)
    std::thread::sleep(Duration::from_secs(2));
    for place in [session.root(), std::env::temp_dir()] {
        if let Some(found) = find_named(&place, &cancelled_name, 3) {
            panic!("a cancelled download wrote {}", found.display());
        }
    }
    assert_eq!(
        std::fs::read_dir(&target).map(Iterator::count).ok(),
        Some(1),
        "only the saved download is in the chosen folder"
    );
    assert_eq!(
        value(&page, document, &origin, &main_world(), "location.search"),
        json!("?downloads"),
        "the page stays on its document and runs on"
    );
    assert_no_native_windows(&page, "downloads");
    page.close().expect("close");
}

// ---------------------------------------------------------------------------------------------
// Offscreen DevTools and right-click menus
// ---------------------------------------------------------------------------------------------

/// Runs `expression` on `page`'s own DevTools target (for a companion: in the frontend itself)
/// and returns its value.
fn evaluate(page: &PageHandle, expression: &str) -> Value {
    match page
        .cdp(
            "Runtime.evaluate",
            json!({
                "expression": expression,
                "returnByValue": true,
                "awaitPromise": true,
                "includeCommandLineAPI": true,
            }),
        )
        .expect("Runtime.evaluate")
    {
        conn_web_proto::CdpOutcome::Ok { result } => {
            assert!(
                result.get("exceptionDetails").is_none(),
                "{expression:?} threw: {result}"
            );
            result["result"]["value"].clone()
        }
        other => panic!("{expression:?}: {other:?}"),
    }
}

/// Polls `read` until `want` accepts its value.
fn wait_until(what: &str, mut read: impl FnMut() -> Value, want: impl Fn(&Value) -> bool) -> Value {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    loop {
        let got = read();
        if want(&got) {
            return got;
        }
        assert!(Instant::now() < deadline, "{what}: stayed {got}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn devtools_state(page: &PageHandle) -> Value {
    hook(page, "ConnHost.devtools")
}

/// Waits until the page's DevTools frontend has its DOM and Overlay agents on the page.
fn wait_frontend_ready(page: &PageHandle) -> Value {
    wait_until(
        "the DevTools frontend becomes ready",
        || devtools_state(page),
        |state| state["bridge"]["ready"] == json!(true),
    )
}

/// The frontend's own protocol client: `body` runs with `SDK` and the inspected page's `target`.
fn frontend_sdk(body: &str) -> String {
    format!(
        "(async () => {{ \
           const SDK = await import('devtools://devtools/bundled/core/sdk/sdk.js'); \
           const target = SDK.TargetManager.TargetManager.instance().primaryPageTarget(); \
           {body} \
         }})()"
    )
}

/// Right-clicks the view at (`x`, `y`) with real right-button input.
fn right_click(page: &mut PageHandle, x: f32, y: f32) {
    let modifiers = Modifiers::default();
    page.input(InputEvent::Focus { focused: true })
        .expect("focus");
    page.input(InputEvent::Pointer {
        phase: PointerPhase::Move,
        x,
        y,
        modifiers,
    })
    .expect("move");
    for down in [true, false] {
        page.input(InputEvent::Button {
            button: MouseButton::Right,
            down,
            clicks: 1,
            x,
            y,
            modifiers,
        })
        .expect("right click");
    }
}

fn has_inspect(menu: &ContextMenuRequest) -> bool {
    menu.entries.iter().any(|entry| {
        matches!(
            entry,
            ContextMenuEntry::Item {
                command_id: INSPECT_COMMAND_ID,
                enabled: true,
                ..
            }
        )
    })
}

/// The id of the node `$0` (the node selected in the Elements panel) names in the page.
fn selected_in_elements(page: &PageHandle) -> Value {
    evaluate(
        page,
        "typeof $0 === 'undefined' || !$0 ? null : ($0.id || $0.nodeName)",
    )
}

/// (10) DevTools opens as an offscreen companion page with its own frame ring, announced before
/// its ring, and the real bundled frontend talks CDP to the inspected page through the bridge.
fn devtools_opens_offscreen_and_bridges_real_frontend_cdp(session: &mut Session) {
    let url = format!("{}/inspect?direct", session.site_a);
    let (page, _) = session.create(&url);
    let id = page.id();
    page.open_devtools(None).expect("open DevTools");
    let companion = session.devtools_attached(id);
    let mut devtools = page.devtools().expect("a usable companion handle");
    assert_eq!(
        devtools.id(),
        companion,
        "the handle is the announced companion"
    );
    assert_eq!(
        devtools.devtools_parent(),
        Some(id),
        "the companion knows its parent"
    );
    assert_eq!(
        devtools.epoch(),
        page.epoch(),
        "the parent's epoch drives it"
    );
    let snapshot = devtools.snapshot().expect("companion snapshot");
    assert_eq!(
        snapshot.url,
        conn_web::host_page::DEVTOOLS_FRONTEND_URL,
        "the companion runs the bundled frontend"
    );

    // The frontend's own CDP request reaches the inspected page, not the frontend's document.
    let state = wait_frontend_ready(&page);
    assert!(
        state["bridge"]["requests"].as_u64().unwrap_or(0) > 5,
        "the frontend sent its own protocol traffic: {state}"
    );
    let title = evaluate(
        &devtools,
        &frontend_sdk(
            "const r = await target.runtimeAgent().invoke_evaluate({ \
               expression: 'document.title + \"|\" + location.pathname', returnByValue: true }); \
             return r.result.value;",
        ),
    );
    assert_eq!(
        title,
        json!("inspect-fixture|/inspect"),
        "a frontend-originated request is answered by its target"
    );
    assert_eq!(
        evaluate(&devtools, "document.title"),
        json!("DevTools"),
        "the companion's own target is the frontend"
    );
    let state = devtools_state(&page);
    let records = state["bridge"]["records"].as_array().expect("records");
    assert!(
        records
            .iter()
            .any(|r| r["method"] == "Runtime.evaluate" && r["outcome"] == "ok"),
        "the bridge carried the frontend's Runtime.evaluate and its reply: {state}"
    );

    // The companion paints into its own ring: its pixels follow the frontend's document.
    let red = |px: [u8; 4]| px[2] > 200 && px[1] < 50 && px[0] < 50;
    let blue = |px: [u8; 4]| px[0] > 200 && px[1] < 50 && px[2] < 50;
    evaluate(
        &devtools,
        "const d = document.createElement('div'); d.id = '__probe'; \
         d.style.cssText = 'position:fixed;inset:0;z-index:2147483647;background:rgb(255,0,0)'; \
         document.body.appendChild(d); 1",
    );
    let (first, _) = wait_pixel(&mut devtools, red);
    evaluate(
        &devtools,
        "document.getElementById('__probe').style.background = 'rgb(0,0,255)'; 1",
    );
    let (second, _) = wait_pixel(&mut devtools, blue);
    assert!(second > first, "the companion's ring advanced");
    evaluate(&devtools, "document.getElementById('__probe').remove(); 1");
    assert_no_native_windows(&page, "direct DevTools");
    drop(devtools);
    page.close().expect("close");
}

/// (11) A real right-click on a scrolled page reaches the controller as a menu; choosing Inspect
/// reveals exactly the node under the point in the Elements panel.
fn right_click_inspect_reveals_the_node_under_a_scrolled_point(session: &mut Session) {
    let origin = session.site_a.clone();
    let (mut page, document) = session.create(&format!("{origin}/inspect?menu"));
    let id = page.id();
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &main_world(),
            "window.scrollTo(0, 1300); window.scrollY"
        ),
        json!(1300),
        "the fixture scrolled"
    );
    // View y 300 is document y 1600: inside #deep-target (1500..1800), and #spacer unscrolled.
    right_click(&mut page, 100.0, 300.0);
    let menu = session.menu(id);
    assert_eq!(menu.document, document, "the menu names its document");
    assert_eq!(
        menu.epoch,
        page.epoch().expect("controller"),
        "the menu names its controller epoch"
    );
    assert_eq!(
        (menu.x, menu.y),
        (100.0, 300.0),
        "the menu names the right-click point"
    );
    assert!(
        has_inspect(&menu),
        "the menu offers Inspect: {:?}",
        menu.entries
    );
    page.reply_menu(menu.id, Some(INSPECT_COMMAND_ID))
        .expect("choose Inspect");
    let companion = session.devtools_attached(id);
    let devtools = page
        .devtools()
        .expect("a companion handle for a menu-initiated open");
    assert_eq!(
        devtools.id(),
        companion,
        "the handle is the announced companion"
    );

    wait_until(
        "Elements selects the node under the point",
        || selected_in_elements(&page),
        |selected| selected == "deep-target",
    );
    let state = devtools_state(&page);
    let inspect = &state["inspect"];
    assert_eq!(inspect["view_point"], json!([100.0, 300.0]), "{state}");
    assert_eq!(inspect["document_point"], json!([100.0, 1600.0]), "{state}");
    assert_eq!(inspect["delivered"], json!(true), "{state}");
    let node = inspect["backend_node_id"].clone();
    // The frontend's own selection is that very node.
    let shown = evaluate(
        &devtools,
        &frontend_sdk(
            "const UI = await import('devtools://devtools/bundled/ui/legacy/legacy.js'); \
             const node = UI.Context.Context.instance().flavor(SDK.DOMModel.DOMNode); \
             return node ? [node.backendNodeId(), node.getAttribute('id')] : null;",
        ),
    );
    assert_eq!(
        shown,
        json!([node, "deep-target"]),
        "Elements shows the node"
    );
    assert_eq!(
        value(&page, document, &origin, &main_world(), "window.scrollY"),
        json!(1300),
        "inspecting does not scroll the page"
    );
    assert_no_native_windows(&page, "right-click Inspect");
    drop(devtools);
    page.close().expect("close");
}

/// (12) Automation CDP and the DevTools frontend run at once on the page's one session, with
/// overlapping request ids, and every reply reaches only its own requester.
fn automation_and_the_frontend_share_the_session_without_cross_talk(session: &mut Session) {
    let (page, _) = session.create(&format!("{}/inspect?concurrent", session.site_a));
    let id = page.id();
    page.open_devtools(None).expect("open DevTools");
    session.devtools_attached(id);
    let devtools = page.devtools().expect("companion");
    wait_frontend_ready(&page);
    assert_eq!(
        evaluate(
            &devtools,
            &frontend_sdk(
                "window.__work = (async () => { const out = []; \
                   for (let i = 0; i < 40; i++) { \
                     const batch = await Promise.all([0, 1, 2, 3, 4].map((j) => \
                       target.runtimeAgent().invoke_evaluate({ \
                         expression: `'frontend-${i}-${j}|' + document.title`, \
                         returnByValue: true }))); \
                     out.push(...batch.map((r) => r.result.value)); } \
                   return out; })(); \
                 return 'started';"
            )
        ),
        json!("started"),
        "the frontend workload started"
    );
    for i in 0..120 {
        let expression = format!("'automation-{i}|' + document.title");
        assert_eq!(
            evaluate(&page, &expression),
            json!(format!("automation-{i}|inspect-fixture")),
            "automation reply {i} is its own"
        );
    }
    let frontend = evaluate(&devtools, "window.__work");
    let frontend = frontend.as_array().expect("frontend results");
    assert_eq!(frontend.len(), 200, "every frontend request was answered");
    for (n, got) in frontend.iter().enumerate() {
        assert_eq!(
            got,
            &json!(format!("frontend-{}-{}|inspect-fixture", n / 5, n % 5)),
            "frontend reply {n} is its own"
        );
    }
    let state = devtools_state(&page);
    let records = state["bridge"]["records"].as_array().expect("records");
    let frontend_ids: std::collections::BTreeSet<i64> =
        records.iter().filter_map(|r| r["id"].as_i64()).collect();
    let upstream: Vec<(i64, i64)> = records
        .iter()
        .filter_map(|r| Some((r["id"].as_i64()?, r["upstream"].as_i64()?)))
        .collect();
    assert!(
        upstream.iter().any(|(own, up)| own != up),
        "frontend ids travel under remapped ids: {upstream:?}"
    );
    assert!(
        upstream
            .iter()
            .any(|(own, up)| own != up && frontend_ids.contains(up)),
        "an upstream id equals another frontend request's own id (they overlap)"
    );
    assert_eq!(
        state["bridge"]["undelivered"],
        json!(0),
        "every reply and event reached the frontend: {state}"
    );
    assert_no_native_windows(&page, "concurrent CDP");
    drop(devtools);
    page.close().expect("close");
}

/// (13) DevTools is reused on repeat opens and closes with `CloseDevTools`, its parent and its
/// controller; menus and replies never outlive the controller they were offered to.
fn devtools_and_menus_follow_the_controller_lifecycle(session: &mut Session) {
    let origin = session.site_a.clone();
    let (mut page, _) = session.create(&format!("{origin}/inspect?lifecycle"));
    let id = page.id();

    // Repeat open reuses the companion.
    page.open_devtools(None).expect("open");
    let first = session.devtools_attached(id);
    page.open_devtools(Some((10.0, 10.0))).expect("open again");
    assert_eq!(session.devtools_attached(id), first, "reused");
    wait_until(
        "the parent's snapshot names its companion",
        || json!(page.snapshot().and_then(|s| s.devtools).map(|p| p.0)),
        |c| c == &json!(first.0),
    );

    // Close: the companion goes, its bridge is torn down with nothing left pending.
    page.close_devtools().expect("close DevTools");
    wait_event(&session.proxy, |event| match event {
        HostToClient::PageClosed { page: p, .. } if *p == first => Some(()),
        _ => None,
    });
    let state = devtools_state(&page);
    assert_eq!(state["open"], json!(false), "{state}");
    assert_eq!(state["retired"]["companion"], json!(first.0), "{state}");
    assert_eq!(state["retired"]["pending"], json!(0), "{state}");
    assert_eq!(state["retired"]["open"], json!(false), "{state}");
    page.open_devtools(None).expect("reopen");
    let second = session.devtools_attached(id);
    assert_ne!(second, first, "a reopened companion is a new page");

    // A companion's control cannot be taken on its own.
    let observer = connect(&session.dir);
    match observer.attach(second, Role::Controller) {
        Err(ProxyError::Rejected(RejectReason::InvalidArgument)) => {}
        other => panic!("taking a companion's control: {other:?}"),
    }

    // A menu open at takeover is cancelled, and no reply to it is ever honoured.
    right_click(&mut page, 50.0, 50.0);
    let menu = session.menu(id);
    let old_epoch = page.epoch().expect("controller");
    let old = std::mem::replace(&mut session.proxy, connect(&session.dir));
    let page2 = session
        .proxy
        .attach(id, Role::Controller)
        .expect("take over");
    // The old controller is told both: its menu closed, and its DevTools closed.
    let mut told = std::collections::BTreeSet::new();
    while told.len() < 2 {
        told.insert(wait_event(&old, |event| match event {
            HostToClient::ContextMenuClosed { id: m, .. } if *m == menu.id => Some("menu"),
            HostToClient::PageClosed { page: p, .. } if *p == second => Some("devtools"),
            _ => None,
        }));
    }
    old.send(&ClientToHost::ContextMenuReply(ContextMenuReply {
        id: menu.id,
        epoch: old_epoch,
        command: Some(INSPECT_COMMAND_ID),
    }))
    .expect("stale reply");
    wait_event(&old, |event| match event {
        HostToClient::Rejected {
            reason: RejectReason::StaleReply | RejectReason::NotController,
            ..
        } => Some(()),
        _ => None,
    });
    page2
        .reply_menu(menu.id, Some(INSPECT_COMMAND_ID))
        .expect("late reply");
    session.stale_reply();
    assert_eq!(
        page2.snapshot().and_then(|s| s.devtools),
        None,
        "a stale Inspect opened nothing"
    );
    let state = devtools_state(&page2);
    assert_eq!(
        state["open"],
        json!(false),
        "takeover closed DevTools: {state}"
    );

    // The parent's close closes its companion.
    page2.open_devtools(None).expect("open");
    let third = session.devtools_attached(id);
    page2.close().expect("close parent");
    let mut closed = std::collections::BTreeSet::new();
    while closed.len() < 2 {
        closed.insert(wait_event(&session.proxy, |event| match event {
            HostToClient::PageClosed { page: p, .. } if *p == third || *p == id => Some(*p),
            _ => None,
        }));
    }
    drop(page);
    drop(old);
    drop(observer);
}

/// Arms what a user leaves behind in DevTools, through the real frontend: a click event-listener
/// breakpoint, the element picker's inspect mode, and a pause the page then hits. Returns once
/// the page is paused, after proving a script cannot run.
fn freeze_through_the_frontend(
    session: &Session,
    page: &mut PageHandle,
    document: DocumentId,
    origin: &str,
) -> PageHandle {
    let id = page.id();
    assert_eq!(
        value(
            page,
            document,
            origin,
            &main_world(),
            "window.__clicks = 0; window.__ran = 0; \
             document.addEventListener('click', () => { window.__clicks += 1; }); 1"
        ),
        json!(1),
        "the page counts its clicks"
    );
    page.send_with_epoch(|page, epoch| ClientToHost::CdpSubscribe {
        page,
        epoch,
        domains: vec!["Debugger".into()],
    })
    .expect("subscribe");
    page.open_devtools(None).expect("open DevTools");
    session.devtools_attached(id);
    let devtools = page.devtools().expect("companion");
    wait_frontend_ready(page);
    assert_eq!(
        evaluate(
            &devtools,
            &frontend_sdk(
                "await target.domdebuggerAgent().invoke_setEventListenerBreakpoint({ \
                   eventName: 'click' }); \
                 await target.overlayAgent().invoke_setInspectMode({ mode: 'searchForNode', \
                   highlightConfig: { showInfo: true } }); \
                 await target.debuggerAgent().invoke_pause(); \
                 target.runtimeAgent().invoke_evaluate({ \
                   expression: 'setTimeout(() => { window.__ran += 1; }, 0); 0' }); \
                 return 'armed';"
            )
        ),
        json!("armed"),
        "the frontend armed a breakpoint, inspect mode and a pause"
    );
    wait_event(&session.proxy, |event| match event {
        HostToClient::CdpEvent {
            page: p, method, ..
        } if *p == id && method == "Debugger.paused" => Some(()),
        _ => None,
    });
    // The freeze is real: the page's own work stops. Its pending timer does not run, and a
    // real click is not counted (paused, stopped at the breakpoint, or taken by inspect mode).
    click(page, 100.0, 100.0);
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(
        value(
            page,
            document,
            origin,
            &main_world(),
            "[window.__ran, window.__clicks]"
        ),
        json!([0, 0]),
        "the frozen page ran no timer and took no click"
    );
    devtools
}

/// Waits until the page runs scripts, its paused timer ran, and a real click reaches it.
fn assert_page_runs_and_takes_clicks(
    page: &mut PageHandle,
    document: DocumentId,
    origin: &str,
    label: &str,
) {
    wait_value(page, document, origin, "window.__ran", &json!(1));
    assert_eq!(
        value(page, document, origin, &main_world(), "6 * 7"),
        json!(42),
        "{label}: scripts run again"
    );
    click(page, 100.0, 100.0);
    wait_value(page, document, origin, "window.__clicks", &json!(1));
    assert_eq!(
        value(page, document, origin, &main_world(), "window.__clicks"),
        json!(1),
        "{label}: the click reached the page, once, with no inspect mode or breakpoint in the way"
    );
}

/// (14) Closing DevTools, or losing the page's control, never leaves the page paused, stopping at
/// the frontend's breakpoints, or swallowing clicks in the frontend's inspect mode.
fn closing_devtools_never_leaves_the_page_paused_or_inspecting(session: &mut Session) {
    let origin = session.site_a.clone();

    // CloseDevTools.
    let (mut page, document) = session.create(&format!("{origin}/inspect?unfreeze-close"));
    let devtools = freeze_through_the_frontend(session, &mut page, document, &origin);
    page.close_devtools().expect("close DevTools");
    let state = wait_until(
        "the companion closes",
        || devtools_state(&page),
        |state| state["open"] == json!(false),
    );
    let teardown = state["retired"]["teardown"].clone();
    for method in [
        "Overlay.setInspectMode",
        "DOMDebugger.removeEventListenerBreakpoint",
        "Debugger.resume",
        "Debugger.disable",
    ] {
        assert!(
            teardown
                .as_array()
                .is_some_and(|sent| sent.contains(&json!(method))),
            "closing sent {method}: {state}"
        );
    }
    assert_page_runs_and_takes_clicks(&mut page, document, &origin, "after CloseDevTools");
    drop(devtools);
    page.close().expect("close");

    // Takeover: the next controller gets a running, clickable page.
    let (mut page, document) = session.create(&format!("{origin}/inspect?unfreeze-takeover"));
    let id = page.id();
    let devtools = freeze_through_the_frontend(session, &mut page, document, &origin);
    let old = std::mem::replace(&mut session.proxy, connect(&session.dir));
    let mut next = session
        .proxy
        .attach(id, Role::Controller)
        .expect("take over");
    assert_page_runs_and_takes_clicks(&mut next, document, &origin, "after takeover");
    assert_eq!(
        devtools_state(&next)["open"],
        json!(false),
        "takeover closed DevTools"
    );
    assert_no_native_windows(&next, "closing DevTools");
    drop(devtools);
    drop(page);
    drop(old);
    next.close().expect("close");
}

/// (15) With DevTools open, neither the host nor any of its helper processes listens on a TCP
/// port, none was started with a debugging port, and no `DevToolsActivePort` file exists.
fn devtools_opens_no_debugging_port(session: &mut Session) {
    let (page, _) = session.create(&format!("{}/inspect?port", session.site_a));
    page.open_devtools(None).expect("open DevTools");
    session.devtools_attached(page.id());
    wait_frontend_ready(&page);
    let mut pids = vec![session.daemon.id()];
    let mut next = 0;
    while next < pids.len() {
        let children = Command::new("pgrep")
            .args(["-P", &pids[next].to_string()])
            .output()
            .expect("pgrep");
        pids.extend(
            String::from_utf8_lossy(&children.stdout)
                .split_whitespace()
                .filter_map(|pid| pid.parse::<u32>().ok()),
        );
        next += 1;
    }
    assert!(pids.len() > 2, "the host and its helpers: {pids:?}");
    let list = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let listening = Command::new("lsof")
        .args(["-nP", "-a", "-iTCP", "-sTCP:LISTEN", "-p", &list])
        .output()
        .expect("lsof");
    assert!(
        String::from_utf8_lossy(&listening.stdout).trim().is_empty(),
        "a host process listens on TCP: {}",
        String::from_utf8_lossy(&listening.stdout)
    );
    let args = Command::new("ps")
        .args(["-o", "args=", "-p", &list])
        .output()
        .expect("ps");
    let args = String::from_utf8_lossy(&args.stdout);
    assert!(
        !args.contains("remote-debugging"),
        "a host process was started with a debugging port: {args}"
    );
    assert!(
        find_named(&session.root(), "DevToolsActivePort", 4).is_none(),
        "no DevToolsActivePort file"
    );
    assert_no_native_windows(&page, "no debugging port");
    page.close().expect("close");
}

/// (16) The host process created no native window and put none on screen, transient panels and
/// sheets included, across every scenario before this one.
fn no_native_window_was_created_or_shown(session: &mut Session) {
    let (page, _) = session.create(&format!("{}/plain?windows", session.site_a));
    let seen = native_windows(&page);
    println!("live_cef: native windows observed: {seen}");
    assert_eq!(
        seen,
        json!({"created": 0, "ordered": 0, "modal": 0, "sheets": 0, "notified": 0, "total": 0}),
        "no native window, ever"
    );
    page.close().expect("close");
}

// ---------------------------------------------------------------------------------------------
// v4: panel isolation, toolbar responses, visibility, navigation origin, cursor, load events,
// history and document blobs
// ---------------------------------------------------------------------------------------------

/// Runs `expression` (a promise or a value) and waits for it to settle: `{"ok": value}` or
/// `{"err": message}`.
fn settle(page: &PageHandle, document: DocumentId, origin: &str, expression: &str) -> Value {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let key = format!(
        "__settled{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let start = format!(
        "window.{key} = null; Promise.resolve().then(() => ({expression})).then(\
         (v) => {{ window.{key} = {{ ok: v === undefined ? null : v }}; }},\
         (e) => {{ window.{key} = {{ err: String(e) }}; }}); 1"
    );
    value(page, document, origin, &main_world(), &start);
    wait_until(
        expression,
        || {
            value(
                page,
                document,
                origin,
                &main_world(),
                &format!("window.{key}"),
            )
        },
        |got| !got.is_null(),
    )
}

/// `host:port` of an `http://host:port` origin.
fn authority(origin: &str) -> &str {
    origin.strip_prefix("http://").unwrap_or(origin)
}

/// Lets anything still in flight land before a check that something never happened.
fn settle_time() {
    std::thread::sleep(Duration::from_millis(800));
}

/// (17) A panel page reaches its mounted origin and its bridge and nothing else: the host's CSP,
/// WebSockets on the mount only, blob workers only, no userinfo, third-party or redirected
/// request, and no unsolicited popup, while a user's new-tab click still becomes a tab request.
fn panel_isolation_holds_every_request_kind(session: &mut Session) {
    let origin = session.site_a.clone();
    let third = session.site_b.clone();
    let bridge = session.bridge.clone();
    let mount = authority(&origin).to_owned();
    let url = format!("{origin}/plain?panel");
    let policy = PagePolicy {
        network: Some(NetworkPolicy::Panel(PanelNetworkPolicy {
            mounted_origin: Some(format!("{origin}/")),
            bridge_origin: Some(bridge.clone()),
        })),
        popups: PopupPolicy::RequestTab,
        ..PagePolicy::default()
    };
    let profile = ProfileSelector::Persistent {
        name: "live-panel".into(),
    };
    let (mut page, document) = session.create_with(&url, profile.clone(), policy);
    let run = |expression: &str| settle(&page, document, &origin, expression);

    // The host's CSP, with the view's worker rule.
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &main_world(),
            "document.querySelector('meta[http-equiv=\"Content-Security-Policy\"]').content"
        ),
        json!(format!(
            "connect-src {origin} ws://{mount} {bridge} data: blob:; worker-src blob:"
        )),
        "the host's panel CSP and the view's worker rule",
    );

    // Fetch: the mount and the bridge, never a third party or a redirect to one.
    assert_eq!(
        run(&format!(
            "fetch('{origin}/plain?panel-fetch').then((r) => r.status)"
        )),
        json!({ "ok": 200 }),
        "a fetch on the mounted origin"
    );
    assert!(
        run(&format!(
            "fetch('{bridge}/plain?panel-bridge', {{ mode: 'no-cors' }}).then(() => 'sent')"
        ))
        .get("ok")
        .is_some(),
        "a no-cors fetch to the bridge is sent"
    );
    wait_served(authority(&bridge), "panel-bridge");
    assert!(
        run(&format!(
            "fetch('{third}/plain?panel-3p', {{ mode: 'no-cors' }}).then(() => 'sent')"
        ))
        .get("err")
        .is_some(),
        "a third-party fetch fails"
    );
    assert!(
        run(&format!(
            "fetch('{origin}/redirect?to={third}/plain?panel-redirect').then((r) => r.status)"
        ))
        .get("err")
        .is_some(),
        "a redirect to a third party fails"
    );
    wait_served(&mount, "/redirect?to=");

    // Workers: from blobs only, and a blob worker inherits the page's CSP.
    assert!(
        run(&format!(
            "new Promise((ok, fail) => {{ try {{ const w = new Worker('{origin}/worker.js?panel-worker');\
             w.onmessage = () => ok('ran'); w.onerror = () => fail('error'); }} \
             catch (e) {{ fail(e); }} }})"
        ))
        .get("err")
        .is_some(),
        "a worker from a URL never runs"
    );
    let worker = format!(
        "fetch('{third}/plain?panel-worker-3p', {{ mode: 'no-cors' }})\
         .then(() => postMessage('sent'), () => postMessage('blocked'))"
    );
    assert_eq!(
        run(&format!(
            "new Promise((ok, fail) => {{ const w = new Worker(URL.createObjectURL(\
             new Blob([{worker:?}], {{ type: 'text/javascript' }}))); \
             w.onmessage = (e) => ok(e.data); w.onerror = (e) => fail(String(e.message)); }})"
        )),
        json!({ "ok": "blocked" }),
        "a blob worker runs, held to the page's policy"
    );

    // WebSockets: the mount's own `ws` origin only.
    for (target, label) in [
        (format!("ws://{mount}/ws?panel-ws-ok"), "allowed"),
        (
            format!("ws://{}/ws?panel-ws-3p", authority(&third)),
            "third",
        ),
        (
            format!("ws://{}/ws?panel-ws-bridge", authority(&bridge)),
            "bridge",
        ),
    ] {
        value(
            &page,
            document,
            &origin,
            &main_world(),
            &format!("try {{ new WebSocket('{target}'); }} catch (e) {{}} '{label}'"),
        );
    }
    wait_served(&mount, "/ws?panel-ws-ok");

    // Navigations: no third party, no userinfo, no redirect off the mount.
    for target in [
        format!("{third}/plain?panel-3p-nav"),
        format!("http://user:pw@{mount}/plain?panel-userinfo"),
        format!("{origin}/redirect?to={third}/plain?panel-nav-redirect"),
    ] {
        value(
            &page,
            document,
            &origin,
            &main_world(),
            &format!("location.href = '{target}'; 1"),
        );
        settle_time();
        assert_eq!(
            value(&page, document, &origin, &main_world(), "location.href"),
            json!(url),
            "{target} never commits"
        );
    }
    let iframe = format!(
        "new Promise((ok) => {{ const f = document.createElement('iframe');\
         f.src = 'http://user:pw@{mount}/plain?panel-userinfo-frame'; f.onload = () => ok('loaded');\
         document.body.appendChild(f); setTimeout(() => ok('timeout'), 1500); }})"
    );
    run(&iframe);

    // Popups: never unsolicited; a user's new-tab click becomes a tab request.
    assert_eq!(
        run(&format!(
            "window.open('{origin}/plain?panel-popup') === null"
        )),
        json!({ "ok": true }),
        "an unsolicited popup opens nothing"
    );
    value(
        &page,
        document,
        &origin,
        &main_world(),
        &format!(
            "const a = document.createElement('a'); a.href = '{third}/plain?panel-tab';\
             a.target = '_blank'; a.textContent = 'tab';\
             a.style = 'position:fixed;left:0;top:0;width:100vw;height:100vh;display:block';\
             document.body.appendChild(a); 1"
        ),
    );
    click(&mut page, 100.0, 100.0);
    let id = page.id();
    let tab = wait_event(&session.proxy, |event| match event {
        HostToClient::NewTabRequested { page, url } if *page == id => Some(url.clone()),
        _ => None,
    });
    assert_eq!(
        tab,
        format!("{third}/plain?panel-tab"),
        "a user's new-tab click becomes a tab request"
    );
    settle_time();
    for refused in [
        "panel-3p",
        "panel-redirect",
        "panel-worker",
        "panel-worker-3p",
        "panel-ws-3p",
        "panel-ws-bridge",
        "panel-3p-nav",
        "panel-userinfo",
        "panel-nav-redirect",
        "panel-popup",
        "panel-tab",
    ] {
        // Third-party and bridge WebSocket requests never reach their hosts; requests that would
        // have gone to the mount (a popup, a URL worker, userinfo) never reach any host.
        let on_mount = refused.ends_with("-popup")
            || refused == "panel-worker"
            || refused.contains("userinfo");
        let leaked = served(authority(&third), refused)
            || served(authority(&bridge), &format!("/ws?{refused}"))
            || (on_mount && served_anywhere(refused));
        assert!(!leaked, "{refused} left Chromium");
    }

    // A page under another policy never joins the panel's profile.
    let refused = session.proxy.create_page(PageRequest {
        url: format!("{origin}/plain?panel-mixed"),
        profile,
        policy: PagePolicy::default(),
        width: WIDTH,
        height: HEIGHT,
        scale_milli: 1000,
    });
    assert!(
        matches!(
            refused,
            Err(ProxyError::Rejected(RejectReason::InvalidArgument))
        ),
        "{refused:?}"
    );
    page.close().expect("close");
}

/// (18) Toolbar responses reach the controller with all five fields; a document without the
/// headers is reported too, so it clears what an earlier one showed.
fn toolbar_responses_carry_headers_and_absent_ones_clear(session: &mut Session) {
    let origin = session.site_a.clone();
    let (page, _) = session.create(&format!("{origin}/plain?toolbar0"));
    let id = page.id();
    let toolbar = |want_url: &str| {
        let want_url = want_url.to_owned();
        wait_event(&session.proxy, move |event| match event {
            HostToClient::ToolbarResponse(response)
                if response.page == id && response.url == want_url =>
            {
                Some(response.clone())
            }
            _ => None,
        })
    };
    let doc_url = format!("{origin}/toolbar?doc");
    page.navigate(&doc_url).expect("navigate");
    let response = toolbar(&doc_url);
    assert!(response.document, "a main-frame document response");
    assert_eq!(response.method, "GET", "the document's method");
    assert_eq!(
        response.full.as_deref(),
        Some("{\"full\":\"doc\"}"),
        "the document's x-toolbar header"
    );
    assert_eq!(
        response.summary.as_deref(),
        Some("summary-doc"),
        "the document's x-toolbar-summary header"
    );
    let document = session.committed(id, &doc_url);

    let xhr_url = format!("{origin}/toolbar?xhr");
    value(
        &page,
        document,
        &origin,
        &main_world(),
        &format!("fetch('{xhr_url}', {{ method: 'POST' }}); 1"),
    );
    let response = toolbar(&xhr_url);
    assert!(!response.document, "a fetch response");
    assert_eq!(response.method, "POST", "the fetch's method");
    assert_eq!(
        response.summary.as_deref(),
        Some("summary-xhr"),
        "the fetch's x-toolbar-summary header"
    );

    let plain = format!("{origin}/plain?toolbar1");
    page.navigate(&plain).expect("navigate");
    let response = toolbar(&plain);
    assert!(
        response.document,
        "a document without the headers is reported"
    );
    assert_eq!(
        (response.full, response.summary),
        (None, None),
        "a document without the headers clears the toolbar"
    );
    page.close().expect("close");
}

/// (19) Hiding suspends or keeps the page running as asked, switches mode while hidden, and a
/// page shown after `KeepRunning` paints at its own frame rate again.
fn hidden_modes_switch_in_place_and_restore_the_frame_rate(session: &mut Session) {
    let origin = session.site_a.clone();
    let (mut page, document) = session.create(&format!("{origin}/plain?hidden"));
    let visibility = "document.visibilityState";
    let state = |page: &PageHandle| {
        let state = hook(page, "ConnHost.state");
        json!([
            state["hidden"],
            state["keeps_running_hidden"],
            state["audio_muted"],
            state["frame_rate"]
        ])
    };
    value(
        &page,
        document,
        &origin,
        &main_world(),
        "window.__ticks = 0; setInterval(() => window.__ticks++, 50); 1",
    );
    assert_eq!(
        state(&page),
        json!([false, false, false, 60]),
        "shown at the default 60 fps"
    );

    page.set_visible(false, HiddenMode::Suspend).expect("hide");
    wait_value(&page, document, &origin, visibility, &json!("hidden"));
    assert_eq!(
        state(&page),
        json!([true, false, true, 60]),
        "Suspend: hidden, muted, rate unchanged"
    );

    // Switched while hidden: the page runs again, still out of sight, at the lowest rate.
    page.set_visible(false, HiddenMode::KeepRunning)
        .expect("switch");
    wait_value(&page, document, &origin, visibility, &json!("visible"));
    assert_eq!(
        state(&page),
        json!([true, true, true, 1]),
        "KeepRunning while hidden: muted at 1 fps"
    );
    value(
        &page,
        document,
        &origin,
        &main_world(),
        "window.__ticks = 0; 1",
    );
    // A 50 ms timer ticks about 20 times a second. Under a loaded machine the count in any
    // fixed second can drop well below that, so wait for 10 ticks within a bounded window: one
    // a suspended page (0) or a page throttled to one tick a second (at most 4) never reaches.
    let counting = Instant::now();
    let ticks = loop {
        let ticks = value(&page, document, &origin, &main_world(), "window.__ticks")
            .as_u64()
            .expect("ticks");
        if ticks >= 10 || counting.elapsed() >= Duration::from_secs(4) {
            break ticks;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        ticks >= 10,
        "timers run while hidden with KeepRunning: {ticks} in {:?}",
        counting.elapsed()
    );

    // A rate set while hidden waits for the page to show.
    page.set_frame_rate(30).expect("fps");
    assert_eq!(
        state(&page),
        json!([true, true, true, 1]),
        "a rate set while hidden waits for the page to show"
    );
    page.set_visible(true, HiddenMode::KeepRunning)
        .expect("show");
    wait_until(
        "shown",
        || state(&page),
        |s| *s == json!([false, true, false, 30]),
    );
    value(
        &page,
        document,
        &origin,
        &main_world(),
        "document.body.style.background = 'rgb(0,255,0)'; 1",
    );
    wait_pixel(&mut page, |px| px[1] > 200 && px[0] < 50 && px[2] < 50);
    for fps in [0, 121] {
        page.set_frame_rate(fps).expect("send");
        wait_event(&session.proxy, |event| match event {
            HostToClient::Rejected {
                reason: RejectReason::InvalidArgument,
                ..
            } => Some(()),
            _ => None,
        });
    }
    assert_eq!(
        state(&page)[3],
        json!(30),
        "refused rates leave the rate alone"
    );
    page.close().expect("close");
}

/// (20) A navigation origin holds the main frame: a script's navigation off it never commits, a
/// user's click off it becomes a tab request, and lifting it frees the page.
fn a_navigation_origin_holds_the_main_frame(session: &mut Session) {
    let origin = session.site_a.clone();
    let third = session.site_b.clone();
    let url = format!("{origin}/plain?navorigin");
    let policy = PagePolicy {
        popups: PopupPolicy::RequestTab,
        ..PagePolicy::default()
    };
    let (mut page, document) = session.create_with(&url, ProfileSelector::Shared, policy);
    let id = page.id();
    page.set_navigation_origin(Some(&format!("{origin}/ignored/path")))
        .expect("hold");
    // A round trip, so the hold is in place before the script runs.
    hook(&page, "ConnHost.state");
    value(
        &page,
        document,
        &origin,
        &main_world(),
        &format!("location.href = '{third}/plain?navorigin-off'; 1"),
    );
    settle_time();
    assert_eq!(
        value(&page, document, &origin, &main_world(), "location.href"),
        json!(url),
        "an off-origin script navigation never commits"
    );
    assert!(
        !served(authority(&third), "navorigin-off"),
        "an off-origin script navigation requests nothing"
    );

    value(
        &page,
        document,
        &origin,
        &main_world(),
        &format!(
            "const a = document.createElement('a'); a.href = '{third}/plain?navorigin-click';\
             a.textContent = 'off';\
             a.style = 'position:fixed;left:0;top:0;width:100vw;height:100vh;display:block';\
             document.body.appendChild(a); 1"
        ),
    );
    click(&mut page, 100.0, 100.0);
    let tab = wait_event(&session.proxy, |event| match event {
        HostToClient::NewTabRequested { page, url } if *page == id => Some(url.clone()),
        _ => None,
    });
    assert_eq!(
        tab,
        format!("{third}/plain?navorigin-click"),
        "an off-origin click becomes a tab request"
    );

    let on = format!("{origin}/plain?navorigin-on");
    value(
        &page,
        document,
        &origin,
        &main_world(),
        &format!("location.href = '{on}'; 1"),
    );
    session.committed(id, &on);

    page.set_navigation_origin(None).expect("lift");
    let free = format!("{third}/plain?navorigin-free");
    page.navigate(&free).expect("navigate");
    session.committed(id, &free);
    page.close().expect("close");
}

/// Moves the pointer over `page` until `proxy` reports `want`: a move that lands before the
/// page has laid out asks for no cursor.
fn hover_until(proxy: &HostProxy, page: &mut PageHandle, want: Cursor) {
    let id = page.id();
    let deadline = Instant::now() + EVENT_TIMEOUT;
    for step in 0u16.. {
        assert!(
            Instant::now() < deadline,
            "the cursor never became {want:?}"
        );
        let offset = f32::from(step % 20);
        page.input(InputEvent::Pointer {
            phase: PointerPhase::Move,
            x: 100.0 + offset,
            y: 100.0 + offset,
            modifiers: Modifiers::default(),
        })
        .expect("move");
        let until = Instant::now() + Duration::from_millis(150);
        while let Some(left) = until.checked_duration_since(Instant::now()) {
            match proxy.next_event(left) {
                Ok(HostToClient::CursorChanged { page, cursor })
                    if page == id && cursor == want =>
                {
                    return;
                }
                Ok(_) | Err(ProxyError::Timeout) => {}
                Err(err) => panic!("host connection failed: {err}"),
            }
        }
    }
}

/// (21) Cursor changes reach the client, and a client that reconnects gets the current cursor
/// at once.
fn cursors_are_reported_and_seeded_on_reconnect(session: &mut Session) {
    let origin = session.site_a.clone();
    let (mut page, document) = session.create(&format!("{origin}/cursor"));
    let id = page.id();
    hover_until(&session.proxy, &mut page, Cursor::Pointer);
    assert_eq!(
        page.cursor(),
        Cursor::Pointer,
        "the handle caches the reported cursor"
    );

    let other = connect(&session.dir);
    let mut controller = other.attach(id, Role::Controller).expect("attach");
    wait_event(&other, |event| match event {
        HostToClient::CursorChanged { page, cursor } if *page == id => Some(*cursor),
        _ => None,
    });
    assert_eq!(controller.cursor(), Cursor::Pointer, "seeded on attach");

    value(
        &controller,
        document,
        &origin,
        &main_world(),
        "document.body.style.cursor = 'text'; 1",
    );
    hover_until(&other, &mut controller, Cursor::Text);
    assert_eq!(
        controller.cursor(),
        Cursor::Text,
        "the reconnected controller caches the new cursor"
    );
    // The previous controller watches on and sees it too.
    wait_event(&session.proxy, |event| match event {
        HostToClient::CursorChanged {
            page,
            cursor: Cursor::Text,
        } if *page == id => Some(()),
        _ => None,
    });
    drop(page);
    controller.close().expect("close");
}

/// (22) Main-frame load start and end arrive with URL and status; failures arrive for any frame,
/// a replaced navigation (`ERR_ABORTED`) included.
fn load_events_report_starts_ends_and_failures(session: &mut Session) {
    let origin = session.site_a.clone();
    let (page, _) = session.create(&format!("{origin}/plain?load0"));
    let id = page.id();
    let next = format!("{origin}/plain?load1");
    page.navigate(&next).expect("navigate");
    let (mut started, mut ended, mut document) = (false, None, None);
    wait_event(&session.proxy, |event| {
        match event {
            HostToClient::Load(LoadEvent::Start { page, url }) if *page == id && *url == next => {
                started = true;
            }
            HostToClient::Load(LoadEvent::End { page, url, status })
                if *page == id && *url == next =>
            {
                ended = Some(*status);
            }
            HostToClient::DocumentCommitted(commit) if commit.page == id && commit.url == next => {
                document = Some(commit.document);
            }
            _ => {}
        }
        (started && ended.is_some() && document.is_some()).then_some(())
    });
    assert_eq!(ended, Some(200), "the main-frame load ends with HTTP 200");
    let document = document.expect("document");
    value(
        &page,
        document,
        &origin,
        &main_world(),
        "const f = document.createElement('iframe'); f.src = 'http://127.0.0.1:1/refused';\
         document.body.appendChild(f); 1",
    );
    let (code, main_frame) = wait_event(&session.proxy, |event| match event {
        HostToClient::Load(LoadEvent::Error {
            page,
            url,
            code,
            main_frame,
            ..
        }) if *page == id && url.contains("127.0.0.1:1/") => Some((*code, *main_frame)),
        _ => None,
    });
    assert!(!main_frame && code < 0, "a subframe failure: {code}");

    page.navigate(&format!("{origin}/slow?load-aborted"))
        .expect("navigate");
    std::thread::sleep(Duration::from_millis(300));
    let replacement = format!("{origin}/plain?load2");
    page.navigate(&replacement).expect("navigate");
    let (mut aborted, mut committed) = (false, false);
    wait_event(&session.proxy, |event| {
        match event {
            HostToClient::Load(LoadEvent::Error {
                page,
                code: -3,
                main_frame: true,
                ..
            }) if *page == id => aborted = true,
            HostToClient::DocumentCommitted(commit)
                if commit.page == id && commit.url == replacement =>
            {
                committed = true;
            }
            _ => {}
        }
        (aborted && committed).then_some(())
    });
    page.close().expect("close");
}

/// (23) History goes back, forward and reloads, with the snapshot's history flags.
fn history_goes_back_forward_and_reloads(session: &mut Session) {
    let origin = session.site_a.clone();
    let first = format!("{origin}/plain?history1");
    let second = format!("{origin}/plain?history2");
    let (page, _) = session.create(&first);
    let id = page.id();
    session.navigate(&page, &second);
    let flags = |page: &PageHandle| {
        page.snapshot()
            .map(|s| json!([s.can_go_back, s.can_go_forward]))
            .unwrap_or(Value::Null)
    };
    wait_until(
        "history after a navigation",
        || flags(&page),
        |f| *f == json!([true, false]),
    );
    page.go_back().expect("back");
    session.committed(id, &first);
    wait_until(
        "history after back",
        || flags(&page),
        |f| *f == json!([false, true]),
    );
    page.go_forward().expect("forward");
    let before = session.committed(id, &second);
    page.reload().expect("reload");
    let after = session.committed(id, &second);
    assert_ne!(before, after, "a reload commits a new document");
    page.close().expect("close");
}

/// (23a) Going to another `#` route of the shown page starts no document, so it is no way to load
/// that page again. A reload is: the document is new, at the same route, and its document-start
/// script (a web panel's bridge credentials) ran in it before the page's own.
fn a_route_keeps_the_document_and_a_reload_starts_one_with_its_scripts(session: &mut Session) {
    let origin = session.site_a.clone();
    let at = |route: &str| format!("{origin}/plain?route#/{route}");
    let policy = PagePolicy {
        scripts: vec![conn_web_proto::UserScript {
            id: "bridge".into(),
            source: "window.__bridge = { afterPage: window.__pageScriptsRan === true };".into(),
            run_at: conn_web_proto::ScriptRunAt::DocumentStart,
            world: main_world(),
            origins: vec![origin.clone()],
            all_frames: false,
        }],
        ..PagePolicy::default()
    };
    let (page, first) = session.create_with(&at("tasks"), ProfileSelector::Shared, policy);
    let id = page.id();
    let state = |document| {
        let source = "[window.__bridge, window.__old === true, location.hash]";
        value(&page, document, &origin, &main_world(), source)
    };
    let given = json!({ "afterPage": false });
    assert_eq!(state(first), json!([given, false, "#/tasks"]), "at first");
    js(&page, first, &origin, &main_world(), "window.__old = true");

    // However the address is written: Chromium compares what it parsed.
    let written_otherwise = format!("{origin}/elsewhere/../plain?route#/other");
    for (asked, shown) in [(written_otherwise, at("other")), (at("nodes"), at("nodes"))] {
        page.navigate(&asked).expect("navigate");
        wait_until(
            "the route",
            || page.snapshot().map_or(Value::Null, |s| json!(s.url)),
            |url| *url == json!(shown),
        );
        let document = page.snapshot().and_then(|snapshot| snapshot.document);
        assert_eq!(document, Some(first), "{asked}: the same document");
    }
    assert_eq!(state(first), json!([given, true, "#/nodes"]), "moved");

    page.reload().expect("reload");
    let second = session.committed(id, &at("nodes"));
    assert_ne!(first, second, "a new document");
    assert_eq!(state(second), json!([given, false, "#/nodes"]), "reloaded");
    page.close().expect("close");
}

/// (23b) A step back or forward to a bridged page loads a new document from the browser's cache.
/// Its toolbar headers are reported first, as for any load. Its commit comes from the renderer and
/// its load from the browser process, so the load can end before the commit: the Browser panel's
/// bridge then reaches no page in the document before it, and reports from the committed one.
fn a_bridged_page_from_history_reports_once_it_committed(session: &mut Session) {
    const BRIDGE: &str = include_str!("../../../conn-panel-browser/src/browser_overlay_bridge.js");
    const PREFIX: &str = "__CONN_OVERLAY_RPC__:";
    let origin = session.site_a.clone();
    let bridged = format!("{origin}/toolbar-cached?history");
    let plain = format!("{origin}/plain?toolbar-history");
    let policy = PagePolicy {
        console: vec![ConsoleRule {
            levels: Vec::new(),
            origin: None,
            message_contains: Some(PREFIX.to_owned()),
            action: ConsoleAction::Forward,
        }],
        ..PagePolicy::default()
    };
    let (page, first) = session.create_with(&plain, ProfileSelector::Shared, policy);
    let id = page.id();
    let mut before = first;
    let mut late_commits = Vec::new();
    let mut arrive = |url: &str| {
        let mut seen = Vec::new();
        let mut document = None;
        let mut ended = None;
        wait_event(&session.proxy, |event| {
            match event {
                HostToClient::ToolbarResponse(r) if r.page == id && r.url == url => {
                    assert_eq!(r.summary.is_some(), url == bridged, "its own headers");
                    seen.push("response");
                }
                HostToClient::DocumentCommitted(c) if c.page == id && c.url == url => {
                    document = Some(c.document);
                    seen.push("commit");
                }
                HostToClient::Load(LoadEvent::Start { page, url: at })
                    if *page == id && at == url && seen.first() == Some(&"response") =>
                {
                    seen.push("start");
                }
                HostToClient::Load(LoadEvent::End { page, url: at, .. })
                    if *page == id && at == url && seen.contains(&"start") =>
                {
                    ended = Some(Instant::now());
                    seen.push("end");
                }
                _ => {}
            }
            (seen.len() == 4).then_some(())
        });
        assert_eq!(seen.first(), Some(&"response"), "the headers come first");
        if seen.last() == Some(&"commit") {
            late_commits.extend(ended.map(|at| at.elapsed()));
        }
        let document = document.expect("a commit");
        let bridge = |document: DocumentId| {
            let source = format!("window.__CONN_DOCUMENT__ = {};\n{BRIDGE}", document.0);
            js(&page, document, &origin, &main_world(), &source)
        };
        assert!(
            matches!(bridge(before), JsOutcome::DocumentChanged { .. }),
            "the document before it is gone"
        );
        assert!(
            matches!(bridge(document), JsOutcome::Value { .. }),
            "the bridge runs in the committed document"
        );
        let report = wait_event(&session.proxy, |event| match event {
            HostToClient::Console {
                page,
                message: Some(message),
                ..
            } if *page == id => message
                .strip_prefix(PREFIX)
                .and_then(|json| serde_json::from_str::<Value>(json).ok()),
            _ => None,
        });
        assert_eq!(report["kind"], json!("ready"), "a new page reports");
        assert_eq!(report["url"], json!(url), "of its own address");
        assert_eq!(report["document"], json!(document.0), "naming itself");
        before = document;
    };
    page.navigate(&bridged).expect("navigate");
    arrive(&bridged);
    page.navigate(&plain).expect("navigate");
    arrive(&plain);
    let served = || {
        SERVED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|line| line.contains("/toolbar-cached?history"))
            .count()
    };
    let loaded = served();
    for _ in 0..10 {
        page.go_back().expect("back");
        arrive(&bridged);
        page.go_forward().expect("forward");
        arrive(&plain);
    }
    assert_eq!(served(), loaded, "history takes the page from the cache");
    println!(
        "  {} of 22 documents committed after their load ended, up to {:.1?} later",
        late_commits.len(),
        late_commits.iter().max().copied().unwrap_or_default()
    );
    page.close().expect("close");
}

/// (24) A document's blob is bounded, comes back to a controller that reattaches (never to an
/// observer), and is gone once the next document commits.
fn a_document_blob_is_recovered_on_reattach_and_cleared_by_a_commit(session: &mut Session) {
    let origin = session.site_a.clone();
    let (page, document) = session.create(&format!("{origin}/plain?blob1"));
    let id = page.id();
    page.set_document_blob(document, &origin, OpaqueBlob(b"live-secret".to_vec()))
        .expect("blob");
    page.set_document_blob(
        document,
        &origin,
        OpaqueBlob(vec![7; MAX_DOCUMENT_BLOB_BYTES + 1]),
    )
    .expect("oversize");
    wait_event(&session.proxy, |event| match event {
        HostToClient::Rejected {
            page: Some(page),
            reason: RejectReason::InvalidArgument,
            ..
        } if *page == id => Some(()),
        _ => None,
    });
    assert_eq!(
        hook(&page, "ConnHost.state")["blob"],
        json!(11),
        "the 11-byte blob stays after the oversize one is refused"
    );

    let watcher = connect(&session.dir);
    let observer = watcher.attach(id, Role::Observer).expect("observe");
    assert_eq!(observer.document_blob(), None, "an observer never gets it");

    let other = connect(&session.dir);
    let controller = other.attach(id, Role::Controller).expect("attach");
    assert_eq!(
        controller.document_blob(),
        Some((document, OpaqueBlob(b"live-secret".to_vec()))),
        "a reattaching controller recovers it"
    );
    assert!(
        observer
            .snapshot()
            .is_some_and(|s| !format!("{s:?}").contains("live")),
        "never in a snapshot"
    );

    let next = format!("{origin}/plain?blob2");
    controller.navigate(&next).expect("navigate");
    wait_event(&other, |event| match event {
        HostToClient::DocumentCommitted(commit) if commit.page == id && commit.url == next => {
            Some(())
        }
        _ => None,
    });
    assert_eq!(controller.document_blob(), None, "a commit clears it");
    assert_eq!(
        hook(&controller, "ConnHost.state")["blob"],
        Value::Null,
        "the engine holds no blob after the commit"
    );
    let again = session
        .proxy
        .attach(id, Role::Controller)
        .expect("reattach");
    assert_eq!(
        again.document_blob(),
        None,
        "the next controller recovers nothing"
    );
    drop((page, observer, controller));
    again.close().expect("close");
}

// ---------------------------------------------------------------------------------------------
// Credential lock and atomic FillCredential
// ---------------------------------------------------------------------------------------------

/// The credential every fill writes: non-ASCII, astral and long enough to find anywhere.
const SECRET: &str = "s3cr\u{e9}t-\u{1F511}-ZQXJ-pw";
/// Text that appears only where the secret leaked.
const SECRET_NEEDLE: &str = "ZQXJ";

fn fill(
    page: &PageHandle,
    document: DocumentId,
    origin: &str,
    field: CredentialField,
    target: CredentialTarget,
    lock: bool,
) -> FillCredentialOutcome {
    page.fill_credential(
        document,
        origin,
        field,
        target,
        CredentialSecret::new(SECRET),
        lock,
    )
    .expect("fill_credential")
}

fn auto(prefer_focused: bool) -> CredentialTarget {
    CredentialTarget::Auto { prefer_focused }
}

fn css(selector: &str) -> CredentialTarget {
    CredentialTarget::Selector(selector.to_owned())
}

fn locked(page: &PageHandle) -> bool {
    page.credential_locked()
}

/// Waits until the cached snapshot shows the lock lifted: the host sends `DocumentCommitted`
/// before the snapshot that follows it.
fn wait_unlocked(page: &PageHandle, label: &str) {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while locked(page) {
        assert!(Instant::now() < deadline, "{label}: still locked");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Every event that arrives within `window`, as their `Debug` text too.
fn collect(proxy: &HostProxy, window: Duration) -> Vec<HostToClient> {
    let deadline = Instant::now() + window;
    let mut events = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return events;
        }
        match proxy.next_event(left) {
            Ok(event) => events.push(event),
            Err(ProxyError::Timeout) => return events,
            Err(err) => panic!("host connection failed: {err}"),
        }
    }
}

/// Like [`wait_event`], but keeps every event it skips in `log`.
#[track_caller]
fn wait_logged<T>(
    proxy: &HostProxy,
    log: &mut Vec<HostToClient>,
    mut pick: impl FnMut(&HostToClient) -> Option<T>,
) -> T {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match proxy.next_event(left) {
            Ok(event) => {
                let found = pick(&event);
                log.push(event);
                if let Some(found) = found {
                    return found;
                }
            }
            Err(ProxyError::Timeout) => panic!("no matching host event in {EVENT_TIMEOUT:?}"),
            Err(err) => panic!("host connection failed: {err}"),
        }
    }
}

fn assert_no_secret(events: &[HostToClient], label: &str) {
    let shown = format!("{events:?}");
    assert!(
        !shown.contains(SECRET_NEEDLE) && !shown.contains("s3cr"),
        "{label}: the credential leaked: {shown}"
    );
}

fn refused_locked<T: std::fmt::Debug>(result: Result<T, ProxyError>, label: &str) {
    assert!(
        matches!(
            result,
            Err(ProxyError::Rejected(RejectReason::CredentialLocked))
        ),
        "{label}: {result:?}"
    );
}

/// Waits for a `Rejected` of `page` for `reason`, keeping what it skips.
#[track_caller]
fn wait_rejected(
    proxy: &HostProxy,
    log: &mut Vec<HostToClient>,
    page: PageId,
    reason: RejectReason,
) {
    wait_logged(proxy, log, |event| match event {
        HostToClient::Rejected {
            page: Some(p),
            reason: r,
            ..
        }
        | HostToClient::InputRejected {
            page: p, reason: r, ..
        } if *p == page && *r == reason => Some(()),
        _ => None,
    });
}

/// (25) A locking fill seals its document before the credential leaves the host and then
/// refuses every way out: scripts in both worlds, CDP (screenshots and hooks included), DevTools,
/// Inspect, executable or non-normalized URLs through `Navigate` and `Page.navigate`, and
/// cross-page CDP from another page. A DevTools companion open before the lock is closed with
/// its sessions; the page's console, its dialog text and its pre-enabled `Network`, `Runtime` and
/// `Log` capture reveal nothing, even across the form's POST and the next document. Trusted input
/// keeps working (it submits the form), and the new top-level document is unlocked.
fn a_credential_lock_seals_the_document_and_refuses_exposure(session: &mut Session) {
    let origin = session.site_a.clone();
    let (other, other_doc) = session.create(&format!("{}/plain?neighbour", session.site_b));
    let url = format!("{origin}/cred/login?alert=1");
    let (page, document) = session.create(&url);
    let id = page.id();
    page.cdp_subscribe(["Network", "Runtime", "Page", "Log", "Debugger"])
        .expect("subscribe");
    for method in [
        "Network.enable",
        "Runtime.enable",
        "Log.enable",
        "Debugger.enable",
    ] {
        let enabled = page.cdp(method, json!({})).expect(method);
        assert!(
            matches!(enabled, conn_web_proto::CdpOutcome::Ok { .. }),
            "{method}: {enabled:?}"
        );
    }
    page.open_devtools(None).expect("open DevTools");
    let companion = session.devtools_attached(id);
    std::thread::sleep(Duration::from_millis(500));

    let mut log = Vec::new();
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Password,
            auto(false),
            true
        ),
        FillCredentialOutcome::Filled { locked: true },
        "the password fills and locks the document"
    );
    assert!(locked(&page), "the snapshot says locked");
    wait_logged(&session.proxy, &mut log, |event| match event {
        HostToClient::PageClosed { page: p, .. } if *p == companion => Some(()),
        _ => None,
    });
    assert!(
        page.snapshot()
            .is_some_and(|s| !s.devtools_open && s.devtools.is_none()),
        "the DevTools companion closed with the lock"
    );

    // (6) The page's alert of the value reaches the controller without its text. The page raises
    // it 50 ms after the fill and it blocks the renderer until answered, so answer it before
    // anything below needs the renderer (`Page.getLayoutMetrics`). It may already have been logged
    // by the wait above.
    let page_dialog = |event: &HostToClient| match event {
        HostToClient::Dialog(dialog) if dialog.page == id => Some(dialog.clone()),
        _ => None,
    };
    let dialog = match log.iter().find_map(page_dialog) {
        Some(dialog) => dialog,
        None => wait_logged(&session.proxy, &mut log, page_dialog),
    };
    assert_eq!(
        dialog.kind,
        DialogKind::Alert {
            message: String::new()
        },
        "the alert reaches the controller without its text"
    );
    page.reply_dialog(dialog.id, true, None).expect("dismiss");
    log.extend(collect(&session.proxy, Duration::from_millis(400)));
    assert!(locked(&page), "the dialog leaves the lock in place");

    // Scripts, CDP, hooks, screenshots, DevTools and Inspect.
    refused_locked(
        page.execute_js(document, &origin, main_world(), "pw.value", JS_TIMEOUT_MS),
        "main world",
    );
    refused_locked(
        page.execute_js(document, &origin, isolated("probe"), "1", JS_TIMEOUT_MS),
        "isolated world",
    );
    for method in [
        "Runtime.evaluate",
        "Page.captureScreenshot",
        "DOM.getDocument",
        "Network.enable",
        "Debugger.enable",
        "ConnHost.state",
        "ConnHost.resumeScriptDispatch",
    ] {
        refused_locked(page.cdp(method, json!({"expression": "1"})), method);
    }
    let metrics = page.cdp("Page.getLayoutMetrics", json!({}));
    assert!(
        matches!(metrics, Ok(conn_web_proto::CdpOutcome::Ok { .. })),
        "the layout metrics still answer while locked: {metrics:?}"
    );
    page.open_devtools(None).expect("send");
    wait_rejected(&session.proxy, &mut log, id, RejectReason::CredentialLocked);
    page.open_devtools(Some((20.0, 20.0))).expect("send");
    wait_rejected(&session.proxy, &mut log, id, RejectReason::CredentialLocked);

    // (1) Executable and malformed URLs, both ways.
    for bad in [
        "javascript:alert(document.getElementById('pw').value)",
        "data:text/html,<script>opener</script>",
        "blob:http://127.0.0.1/x",
        "file:///etc/hosts",
        "devtools://devtools/bundled/devtools_app.html",
        "java\tscript:1",
        "HTTP://127.0.0.1/",
    ] {
        page.navigate(bad).expect("send");
        wait_rejected(&session.proxy, &mut log, id, RejectReason::CredentialLocked);
        refused_locked(
            page.cdp("Page.navigate", json!({ "url": bad })),
            "Page.navigate",
        );
    }
    refused_locked(
        page.cdp(
            "Page.navigate",
            json!({ "url": format!("{origin}/plain"), "frameId": "x" }),
        ),
        "subframe Page.navigate",
    );

    // (2) Another page's CDP stays on its own target.
    for (method, params) in [
        ("Target.getTargets", json!({})),
        (
            "Target.attachToTarget",
            json!({ "targetId": "any", "flatten": true }),
        ),
        ("Target.setAutoAttach", json!({ "autoAttach": true })),
        ("Browser.getVersion", json!({})),
    ] {
        let result = other.cdp(method, params);
        assert!(
            matches!(
                result,
                Err(ProxyError::Rejected(RejectReason::InvalidArgument))
            ),
            "{method}: {result:?}"
        );
    }
    assert_eq!(
        value(&other, other_doc, &session.site_b, &main_world(), "1 + 1"),
        json!(2),
        "the other page is not locked"
    );

    // Trusted input still works: Enter submits the form.
    page.input(InputEvent::Focus { focused: true })
        .expect("focus");
    for (phase, text) in [
        (conn_web_proto::KeyPhase::Down, None),
        (conn_web_proto::KeyPhase::Char, Some("\r".to_owned())),
        (conn_web_proto::KeyPhase::Up, None),
    ] {
        page.input(InputEvent::Key {
            phase,
            key_code: 13,
            text,
            modifiers: Modifiers::default(),
        })
        .expect("key");
    }
    let submitted = format!("{origin}/cred/submit");
    let next = wait_logged(&session.proxy, &mut log, |event| match event {
        HostToClient::DocumentCommitted(commit) if commit.page == id && commit.url == submitted => {
            Some(commit.document)
        }
        _ => None,
    });
    wait_served("127.0.0.1", "/cred/submit#posted-true");
    log.extend(collect(&session.proxy, Duration::from_millis(300)));
    wait_unlocked(&page, "a new top-level document is unlocked");

    // The capture that was on before the lock is off for good: re-enabling it after the
    // navigation recovers nothing of the POST.
    for method in ["Network.enable", "Runtime.enable"] {
        assert!(
            matches!(
                page.cdp(method, json!({})),
                Ok(conn_web_proto::CdpOutcome::Ok { .. }),
            ),
            "capture can be enabled again on the next document"
        );
    }
    log.extend(collect(&session.proxy, Duration::from_millis(500)));
    let console = log
        .iter()
        .filter(|e| matches!(e, HostToClient::Console { page: p, .. } if *p == id))
        .count();
    assert_eq!(console, 0, "no console line of the locked document");
    let post = log.iter().any(|e| {
        matches!(e, HostToClient::CdpEvent { page: p, params, .. }
            if *p == id && params.to_string().contains("/cred/submit"))
    });
    assert!(!post, "no network event of the credential's POST");
    assert_no_secret(&log, "events");

    // The page itself saw the fill exactly as a user's typing.
    let saw = value(
        &page,
        next,
        &origin,
        &main_world(),
        "JSON.parse(sessionStorage.getItem('cred'))",
    );
    assert_eq!(saw["value"], json!(SECRET), "Unicode survives the fill");
    assert_eq!(saw["mark"], json!(true), "the input carries the fill mark");
    assert_eq!(saw["locked"], json!(true), "the page's lock flag is fixed");
    assert_eq!(
        saw["events"],
        json!(["input:pw:insertText", "change:pw:"]),
        "the page saw the same events as typing"
    );
    let seal = hook(&page, "ConnHost.credentialLock");
    assert_eq!(seal["last_seal"]["sealed"], json!(true), "{seal}");
    assert!(
        seal["last_seal"]["steps"]
            .as_array()
            .is_some_and(|steps| steps.len() >= 13),
        "{seal}"
    );
    page.evict().expect("evict");
    other.evict().expect("evict");
}

/// (26) Fills never overlap (`Busy`); one that fails before the credential is written (no
/// field, a focus handler that changes or removes the input, an opaque security origin behind a
/// web URL) releases the provisional lock and leaves nothing behind; refused values never reach
/// the page; and a lock survives a takeover, its new controller inheriting the refusals.
fn credential_fills_release_only_before_exposure_and_never_overlap(session: &mut Session) {
    let origin = session.site_a.clone();
    let (page, document) = session.create(&format!("{origin}/cred/login?busy"));
    let id = page.id();
    let epoch = page.epoch().expect("controller");
    let (first, second) = (session.request_id(), session.request_id());
    for req_id in [first, second] {
        session
            .proxy
            .send(&ClientToHost::FillCredential(FillCredential {
                req_id,
                page: id,
                epoch,
                document,
                expected_origin: origin.clone(),
                field: CredentialField::Password,
                target: css("#pw"),
                value: CredentialSecret::new(SECRET),
                lock_document: true,
            }))
            .expect("send fill");
    }
    let mut outcomes = std::collections::BTreeMap::new();
    let mut log = Vec::new();
    while outcomes.len() < 2 {
        wait_logged(&session.proxy, &mut log, |event| match event {
            HostToClient::FillCredentialResult {
                req_id,
                page: p,
                outcome,
            } if *p == id => {
                outcomes.insert(req_id.0, *outcome);
                Some(())
            }
            _ => None,
        });
    }
    assert_eq!(
        outcomes.values().copied().collect::<Vec<_>>(),
        vec![
            FillCredentialOutcome::Filled { locked: true },
            FillCredentialOutcome::Busy
        ],
        "one fill ran, the overlapping one was busy"
    );
    assert!(locked(&page), "the first fill locked the document");

    // A takeover keeps the lock; the new controller is refused too.
    let proxy2 = connect(&session.dir);
    let taken = proxy2.attach(id, Role::Controller).expect("take control");
    assert!(taken.credential_locked(), "the lock outlives its epoch");
    refused_locked(
        taken.execute_js(document, &origin, main_world(), "1", JS_TIMEOUT_MS),
        "new controller",
    );
    taken.evict().expect("evict");
    drop(page);
    drop(proxy2);

    // Released before exposure: nothing written, nothing locked.
    for (query, target, want, probe) in [
        (
            "missing",
            css("#nowhere"),
            FillCredentialOutcome::FieldNotFound,
            "document.getElementById('pw').value",
        ),
        (
            "user-as-password",
            css("#user"),
            FillCredentialOutcome::IncompatibleField,
            "document.getElementById('user').value",
        ),
        (
            "mutate=type",
            css("#pw"),
            FillCredentialOutcome::IncompatibleField,
            "document.getElementById('pw').type + ':' + document.getElementById('pw').value",
        ),
        (
            "mutate=detach",
            css("#pw"),
            FillCredentialOutcome::FieldNotFound,
            "window.__gone.isConnected + ':' + window.__gone.value",
        ),
    ] {
        let (page, document) = session.create(&format!("{origin}/cred/login?{query}"));
        assert_eq!(
            fill(
                &page,
                document,
                &origin,
                CredentialField::Password,
                target,
                true
            ),
            want,
            "{query}"
        );
        assert!(!locked(&page), "{query}: released");
        let seen = value(&page, document, &origin, &main_world(), probe);
        assert!(!seen.to_string().contains(SECRET_NEEDLE), "{query}: {seen}");
        assert_eq!(
            value(
                &page,
                document,
                &origin,
                &main_world(),
                "[typeof window.__connCredentialLocked, window.__events.length]"
            ),
            json!(["undefined", 0]),
            "{query}: no lock flag and no event"
        );
        if query == "mutate=type" {
            assert_eq!(seen, json!("text:"), "the handler's change was caught");
        }
        page.evict().expect("evict");
    }

    // (5) An opaque security origin behind a web URL.
    let (page, document) = session.create(&format!("{origin}/cred/sandboxed"));
    assert_eq!(
        value(&page, document, &origin, &main_world(), "window.origin"),
        json!("null"),
        "the sandboxed document's security origin is opaque"
    );
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Password,
            css("#pw"),
            true
        ),
        FillCredentialOutcome::OriginMismatch,
        "an opaque security origin refuses the fill"
    );
    assert!(
        !locked(&page),
        "a refused origin releases the provisional lock"
    );
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &main_world(),
            "document.getElementById('pw').value"
        ),
        json!(""),
        "nothing was written into the sandboxed document"
    );
    page.evict().expect("evict");

    // (8) Refused values and selectors never reach the page.
    let (page, document) = session.create(&format!("{origin}/cred/login?refused"));
    let invalid = FillCredentialOutcome::Rejected {
        reason: RejectReason::InvalidArgument,
    };
    for (value_text, target) in [
        ("a\0b".to_owned(), css("#pw")),
        (
            "x".repeat(conn_web_proto::MAX_CREDENTIAL_VALUE_BYTES + 1),
            css("#pw"),
        ),
        (String::new(), css("#pw")),
        ("ok".to_owned(), css(&"i".repeat(1025))),
    ] {
        let outcome = page
            .fill_credential(
                document,
                &origin,
                CredentialField::Password,
                target,
                CredentialSecret::new(value_text),
                true,
            )
            .expect("fill");
        assert_eq!(
            outcome, invalid,
            "a refused value or selector never reaches the page"
        );
    }
    assert!(!locked(&page), "a refused fill locks nothing");
    assert_eq!(
        value(
            &page,
            document,
            &origin,
            &main_world(),
            "window.__events.length"
        ),
        json!(0),
        "no input or change event fired"
    );
    page.evict().expect("evict");
}

/// (27) Targeting and the lock's life: a user name never locks; `Auto` finds the one password
/// input in an open shadow root, refuses two equal candidates unless one is focused, and picks
/// the one-time-code input by its hint. A fill resumes a paused debugger before writing; the
/// lock survives an SPA route change and a failed load and ends with the next document. A
/// renderer that stops answering times the fill out and keeps the lock.
fn credential_fills_find_their_field_and_the_lock_follows_the_document(session: &mut Session) {
    let origin = session.site_a.clone();
    let read = |page: &PageHandle, document, source: &str| {
        value(page, document, &origin, &main_world(), source)
    };

    // A user name: no lock, no mark, the same events as typing.
    let (page, document) = session.create(&format!("{origin}/cred/login?username"));
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Username,
            auto(false),
            true
        ),
        FillCredentialOutcome::Filled { locked: false },
        "a user name fills without locking"
    );
    assert!(!locked(&page), "a user name never locks");
    assert_eq!(
        read(
            &page,
            document,
            "const u = document.getElementById('user'); \
             [u.value, u[Symbol.for('conn.credentialFilled')] === true, \
              typeof window.__connCredentialLocked, window.__events, \
              document.activeElement === u]"
        ),
        json!([
            SECRET,
            false,
            "undefined",
            ["input:user:insertText", "change:user:"],
            true
        ]),
        "the user name holds the value, unmarked, with typing events and focus"
    );
    page.evict().expect("evict");

    // Two equal password inputs: only the focused one, and only when asked.
    let (page, document) = session.create(&format!("{origin}/cred/login?two"));
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Password,
            auto(false),
            false
        ),
        FillCredentialOutcome::FieldNotFound,
        "two equal candidates are refused without focus"
    );
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Password,
            auto(true),
            false
        ),
        FillCredentialOutcome::Filled { locked: false },
        "the focused candidate is filled when asked"
    );
    assert_eq!(
        read(
            &page,
            document,
            "[document.getElementById('pw').value, document.getElementById('pw2').value]"
        ),
        json!(["", SECRET]),
        "only the focused input holds the value"
    );
    page.evict().expect("evict");

    // A one-time code by its hint.
    let (page, document) = session.create(&format!("{origin}/cred/login?otp"));
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Otp,
            auto(false),
            false
        ),
        FillCredentialOutcome::Filled { locked: false },
        "the one-time-code input is found by its hint"
    );
    assert_eq!(
        read(&page, document, "document.getElementById('otp').value"),
        json!(SECRET),
        "the one-time code holds the value"
    );
    page.evict().expect("evict");

    // (7) A paused debugger, an open shadow root, SPA and failed loads.
    let (page, document) = session.create(&format!("{origin}/cred/login?shadow&debug&spa"));
    let id = page.id();
    page.cdp_subscribe(["Debugger"]).expect("subscribe");
    page.cdp("Debugger.enable", json!({})).expect("enable");
    page.cdp("Debugger.pause", json!({})).expect("pause");
    wait_event(&session.proxy, |event| match event {
        HostToClient::CdpEvent {
            page: p, method, ..
        } if *p == id && method == "Debugger.paused" => Some(()),
        _ => None,
    });
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Password,
            auto(false),
            true
        ),
        FillCredentialOutcome::Filled { locked: true },
        "the shadow-root password fills through a paused debugger"
    );
    std::thread::sleep(Duration::from_millis(400));
    assert!(locked(&page), "an SPA route change keeps the lock");
    let failing = "http://127.0.0.1:9/";
    page.navigate(failing).expect("navigate");
    wait_event(&session.proxy, |event| match event {
        HostToClient::Load(LoadEvent::Error {
            page: p,
            main_frame: true,
            ..
        }) if *p == id => Some(()),
        _ => None,
    });
    std::thread::sleep(Duration::from_millis(400));
    assert!(locked(&page), "a failed load keeps the lock");
    let next = session.navigate(&page, &format!("{origin}/cred/check"));
    wait_unlocked(&page, "the next document ends it");
    let saw = read(&page, next, "JSON.parse(sessionStorage.getItem('cred'))");
    assert_eq!(
        saw["id"],
        json!("pw"),
        "the page's record is of the password input"
    );
    assert_eq!(saw["value"], json!(SECRET), "written in the shadow root");
    assert_eq!(
        saw["locked"],
        json!(true),
        "the page saw its lock flag fixed"
    );
    let seal = hook(&page, "ConnHost.credentialLock");
    let resumed = seal["last_seal"]["steps"].as_array().is_some_and(|steps| {
        steps
            .iter()
            .any(|s| s["method"] == "Debugger.resume" && s["ok"] == json!(true))
    });
    assert!(resumed, "the paused debugger was resumed: {seal}");
    page.evict().expect("evict");

    // A running debugger: its resume fails harmlessly and the seal still holds.
    let (page, document) = session.create(&format!("{origin}/cred/login?running"));
    page.cdp("Debugger.enable", json!({})).expect("enable");
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Password,
            css("#pw"),
            true
        ),
        FillCredentialOutcome::Filled { locked: true },
        "a running debugger does not stop the fill"
    );
    session.navigate(&page, &format!("{origin}/cred/check?running"));
    wait_unlocked(&page, "running debugger");
    let seal = hook(&page, "ConnHost.credentialLock");
    assert_eq!(seal["last_seal"]["sealed"], json!(true), "{seal}");
    let resume_failed = seal["last_seal"]["steps"].as_array().is_some_and(|steps| {
        steps
            .iter()
            .any(|s| s["method"] == "Debugger.resume" && s["ok"] == json!(false))
    });
    assert!(resume_failed, "a running debugger refuses resume: {seal}");
    page.evict().expect("evict");

    // (8) A renderer that stops answering: the fill times out and the lock stays.
    let origin_b = session.site_b.clone();
    let (page, document) = session.create(&format!("{origin_b}/cred/login?hang=1500"));
    assert_eq!(
        fill(
            &page,
            document,
            &origin_b,
            CredentialField::Password,
            css("#pw"),
            true
        ),
        FillCredentialOutcome::Filled { locked: true },
        "the fill before the hang locks the document"
    );
    std::thread::sleep(Duration::from_millis(2000));
    let started = Instant::now();
    assert_eq!(
        fill(
            &page,
            document,
            &origin_b,
            CredentialField::Password,
            css("#pw"),
            true
        ),
        FillCredentialOutcome::TimedOut,
        "a renderer that stops answering times the fill out"
    );
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the timeout answers near its bound"
    );
    assert!(locked(&page), "a dropped answer keeps the lock");
    page.evict().expect("evict");
}

// ---------------------------------------------------------------------------------------------
// v6: edit commands, favicons, unmounted panels and the CEF-free host launcher
// ---------------------------------------------------------------------------------------------

/// Whether a `Rejected` for `page` and `reason` arrives within `window`.
fn rejected_within(
    proxy: &HostProxy,
    page: PageId,
    reason: RejectReason,
    window: Duration,
) -> bool {
    collect(proxy, window).iter().any(|event| {
        matches!(
            event,
            HostToClient::Rejected { page: Some(p), reason: r, .. }
                | HostToClient::InputRejected { page: p, reason: r, .. }
                if *p == page && *r == reason
        )
    })
}

/// (28) Edit commands run in the focused frame; a credential-locked document refuses Copy and
/// Cut (`CredentialLocked`) and still takes Select All and Paste.
fn edit_commands_run_and_a_lock_refuses_copy_and_cut(session: &mut Session) {
    let origin = session.site_a.clone();
    let (page, document) = session.create(&format!("{origin}/favicon?edit"));
    let id = page.id();
    value(
        &page,
        document,
        &origin,
        &main_world(),
        "getSelection().removeAllRanges(); 1",
    );
    page.execute_edit_command(EditCommand::SelectAll)
        .expect("select all");
    wait_value(
        &page,
        document,
        &origin,
        "getSelection().toString().includes('favicon text to select')",
        &json!(true),
    );
    for command in [EditCommand::Copy, EditCommand::Undo, EditCommand::Redo] {
        page.execute_edit_command(command)
            .expect("unlocked command");
    }
    assert!(
        !rejected_within(
            &session.proxy,
            id,
            RejectReason::CredentialLocked,
            Duration::from_millis(500)
        ),
        "an unlocked page takes every command"
    );
    page.close().expect("close");

    let (page, document) = session.create(&format!("{origin}/cred/login?edit"));
    let id = page.id();
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Password,
            css("#pw"),
            true
        ),
        FillCredentialOutcome::Filled { locked: true },
        "the fill locks the document"
    );
    let mut log = Vec::new();
    for command in [EditCommand::Copy, EditCommand::Cut] {
        page.execute_edit_command(command).expect("send");
        wait_rejected(&session.proxy, &mut log, id, RejectReason::CredentialLocked);
    }
    for command in [EditCommand::SelectAll, EditCommand::Paste] {
        page.execute_edit_command(command).expect("send");
    }
    assert!(
        !rejected_within(
            &session.proxy,
            id,
            RejectReason::CredentialLocked,
            Duration::from_millis(800)
        ),
        "Select All and Paste still reach a locked page"
    );
    assert!(locked(&page), "still locked");
    assert_no_secret(&log, "edit commands");
    page.evict().expect("evict");
}

/// The favicons of `page` that arrive within `window`, as `(url, bytes)`.
fn favicons(proxy: &HostProxy, page: PageId, window: Duration) -> Vec<(String, usize)> {
    collect(proxy, window)
        .into_iter()
        .filter_map(|event| match event {
            HostToClient::Favicon { page: p, url, png } if p == page => {
                Some((url, png.as_bytes().len()))
            }
            _ => None,
        })
        .collect()
}

/// (29) A document's `data:` favicon reaches its clients as bounded PNG bytes; a
/// credential-locked document's icon never does, and neither does a locked document's late icon
/// after the page moved on to an unlocked one.
fn favicons_reach_the_controller_only_for_unlocked_documents(session: &mut Session) {
    let origin = session.site_a.clone();
    let url = format!("{origin}/favicon?icon");
    let (page, _) = session.create(&url);
    let id = page.id();
    let (icon_url, len) = wait_event(&session.proxy, |event| match event {
        HostToClient::Favicon { page: p, url, png } if *p == id => {
            Some((url.clone(), png.as_bytes().len()))
        }
        _ => None,
    });
    assert_eq!(
        icon_url, url,
        "the icon names the document that declared it"
    );
    assert!(
        (1..=conn_web_proto::MAX_FAVICON_PNG_BYTES).contains(&len),
        "bounded PNG bytes: {len}"
    );
    page.close().expect("close");

    // The icon appears 1.5 s after load; the document is locked well before.
    let (page, document) = session.create(&format!("{origin}/cred/login?icon=1500"));
    let id = page.id();
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Password,
            css("#pw"),
            true
        ),
        FillCredentialOutcome::Filled { locked: true },
        "the fill locks the document"
    );
    assert!(
        favicons(&session.proxy, id, Duration::from_millis(3000)).is_empty(),
        "a locked document's icon is suppressed"
    );
    // Another locked document whose icon is still pending when the page moves on: the next,
    // unlocked document never receives it.
    let late = format!("{origin}/cred/login?icon=900&late");
    page.navigate(&late).expect("navigate");
    let late_doc = session.committed(id, &late);
    assert_eq!(
        fill(
            &page,
            late_doc,
            &origin,
            CredentialField::Password,
            css("#pw"),
            true
        ),
        FillCredentialOutcome::Filled { locked: true },
        "the second document locks too"
    );
    let next = format!("{origin}/plain?after-icon");
    page.navigate(&next).expect("navigate");
    session.committed(id, &next);
    wait_unlocked(&page, "the next document");
    assert!(
        favicons(&session.proxy, id, Duration::from_millis(2500)).is_empty(),
        "no late icon of a locked document reaches the unlocked one"
    );
    page.close().expect("close");
}

/// (29b) A locked document is reloaded at the same URL: its own late icon never arrives, and the
/// reloaded, unlocked document's icon reaches its clients under that URL.
fn a_same_url_reload_after_a_lock_gets_only_its_own_icon(session: &mut Session) {
    let origin = session.site_a.clone();
    // The icon appears 900 ms after load; the document is locked well before.
    let url = format!("{origin}/cred/login?icon=900&reload");
    let (page, document) = session.create(&url);
    let id = page.id();
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Password,
            css("#pw"),
            true
        ),
        FillCredentialOutcome::Filled { locked: true },
        "the fill locks the document"
    );
    assert!(
        favicons(&session.proxy, id, Duration::from_millis(1800)).is_empty(),
        "a locked document's icon is suppressed"
    );
    page.reload().expect("reload");
    let reloaded = session.committed(id, &url);
    assert_ne!(reloaded, document, "a reload commits a new document");
    wait_unlocked(&page, "the reloaded document");
    let icon_url = wait_event_in(
        &session.proxy,
        "the reloaded document's icon",
        |event| match event {
            HostToClient::Favicon { page: p, url, png } if *p == id => {
                Some((url.clone(), png.as_bytes().len()))
            }
            _ => None,
        },
    );
    assert_eq!(
        icon_url.0, url,
        "the icon names the reloaded document's URL"
    );
    assert!(
        (1..=conn_web_proto::MAX_FAVICON_PNG_BYTES).contains(&icon_url.1),
        "bounded PNG bytes: {}",
        icon_url.1
    );
    page.close().expect("close");
}

/// (30) An unmounted panel page (`mounted_origin: None`) holds `about:blank`, takes `data:`
/// subresources and its bridge, and reaches no `http(s)` origin; its initial `about:blank`
/// carries the panel's CSP, so a WebSocket never leaves. It mounts once (`None -> Some`), and a
/// later unmount or move is refused.
fn an_unmounted_panel_holds_about_blank_and_mounts_once(session: &mut Session) {
    let origin = session.site_a.clone();
    let bridge = session.bridge.clone();
    let mount = authority(&origin).to_owned();
    let unmounted = |mounted: Option<String>| PagePolicy {
        network: Some(NetworkPolicy::Panel(PanelNetworkPolicy {
            mounted_origin: mounted,
            bridge_origin: Some(bridge.clone()),
        })),
        ..PagePolicy::default()
    };
    let profile = ProfileSelector::Persistent {
        name: "live-unmounted".into(),
    };
    let (page, document) = session.create_with("about:blank", profile, unmounted(None));
    let id = page.id();
    // The snapshot that follows the commit names the document's (opaque) origin.
    let blank_origin = wait_until(
        "the about:blank snapshot",
        || {
            page.snapshot()
                .filter(|s| s.document == Some(document))
                .and_then(|s| s.origin.clone())
                .map_or(Value::Null, Value::String)
        },
        |origin| !origin.is_null(),
    )
    .as_str()
    .expect("origin")
    .to_owned();
    let run = |expression: &str| settle(&page, document, &blank_origin, expression);

    assert_eq!(
        run(
            "document.querySelector('meta[http-equiv=\"Content-Security-Policy\"]')\
             ?.getAttribute('content')"
        ),
        json!({"ok": format!("connect-src {bridge} data: blob:; worker-src blob:")}),
        "the initial about:blank carries the panel's CSP"
    );
    assert_eq!(
        run("fetch('data:text/plain,unmounted-data').then((r) => r.text())"),
        json!({"ok": "unmounted-data"}),
        "data: subresources load"
    );
    assert_eq!(
        run(&format!(
            "fetch('{bridge}/plain?unmounted-bridge', {{ mode: 'no-cors' }}).then(() => 'sent')"
        )),
        json!({"ok": "sent"}),
        "the bridge is reachable"
    );
    wait_served(authority(&bridge), "unmounted-bridge");
    assert!(
        run(&format!(
            "fetch('{origin}/plain?unmounted-fetch', {{ mode: 'no-cors' }}).then(() => 'sent')"
        ))
        .get("err")
        .is_some(),
        "an http fetch fails"
    );
    assert!(
        run(
            "fetch('https://example.com/?unmounted-https', { mode: 'no-cors' }).then(() => 'sent')"
        )
        .get("err")
        .is_some(),
        "an https fetch fails"
    );
    run(&format!(
        "new Promise((ok) => {{ try {{ const ws = new WebSocket('ws://{mount}/ws?unmounted-ws'); \
         ws.onerror = () => ok('error'); ws.onopen = () => ok('open'); }} \
         catch (e) {{ ok('threw'); }} }})"
    ));
    page.navigate(&format!("{origin}/plain?unmounted-nav"))
        .expect("navigate");
    settle_time();
    for refused in ["unmounted-fetch", "unmounted-ws", "unmounted-nav"] {
        assert!(
            !served_anywhere(refused),
            "{refused} never reached the fixture"
        );
    }
    assert_eq!(
        page.snapshot().and_then(|s| s.document),
        Some(document),
        "the refused navigation committed nothing"
    );

    // Unmount and move are refused before the mount; the mount itself is accepted once.
    let mut log = Vec::new();
    page.set_policy(unmounted(Some(format!("{origin}/"))))
        .expect("mount");
    assert!(
        !rejected_within(
            &session.proxy,
            id,
            RejectReason::InvalidArgument,
            Duration::from_millis(500)
        ),
        "None -> Some is accepted"
    );
    let mounted_url = format!("{origin}/plain?mounted");
    let mounted_doc = session.navigate(&page, &mounted_url);
    assert_eq!(
        settle(
            &page,
            mounted_doc,
            &origin,
            "fetch('/plain?mounted-fetch').then((r) => r.status)"
        ),
        json!({"ok": 200}),
        "the mounted origin is reachable"
    );
    for next in [
        unmounted(None),
        unmounted(Some(session.site_b.clone())),
        PagePolicy {
            network: Some(NetworkPolicy::Panel(PanelNetworkPolicy {
                mounted_origin: Some(origin),
                bridge_origin: None,
            })),
            ..PagePolicy::default()
        },
    ] {
        page.set_policy(next).expect("send");
        wait_rejected(&session.proxy, &mut log, id, RejectReason::InvalidArgument);
    }
    page.close().expect("close");
}

/// A panel policy at `mounted` (or unmounted) with `bridge`.
fn panel_policy(mounted: Option<&str>, bridge: Option<&str>) -> PagePolicy {
    PagePolicy {
        network: Some(NetworkPolicy::Panel(PanelNetworkPolicy {
            mounted_origin: mounted.map(str::to_owned),
            bridge_origin: bridge.map(str::to_owned),
        })),
        ..PagePolicy::default()
    }
}

/// Runs `worker` (a dedicated worker's source, which posts one message) from a blob in the
/// page, and returns what it posted.
fn blob_worker(page: &PageHandle, document: DocumentId, origin: &str, worker: &str) -> Value {
    settle(
        page,
        document,
        origin,
        &format!(
            "new Promise((ok, fail) => {{ const w = new Worker(URL.createObjectURL(\
             new Blob([{worker:?}], {{ type: 'text/javascript' }}))); \
             w.onmessage = (e) => ok(e.data); w.onerror = (e) => fail(String(e.message)); \
             setTimeout(() => fail('timeout'), 8000); }})"
        ),
    )
}

/// Runs `worker` (a shared worker's source, which answers its first port once) from a blob in
/// the page, and returns its answer.
fn blob_shared_worker(
    page: &PageHandle,
    document: DocumentId,
    origin: &str,
    worker: &str,
) -> Value {
    settle(
        page,
        document,
        origin,
        &format!(
            "new Promise((ok, fail) => {{ const w = new SharedWorker(URL.createObjectURL(\
             new Blob([{worker:?}], {{ type: 'text/javascript' }}))); \
             w.port.onmessage = (e) => ok(e.data); w.onerror = () => fail('error'); \
             w.port.start(); setTimeout(() => fail('timeout'), 8000); }})"
        ),
    )
}

/// A worker expression that fetches `url` and settles to its status, or `"blocked"`.
fn worker_fetch(url: &str) -> String {
    format!("fetch('{url}', {{ mode: 'no-cors' }}).then((r) => r.status, () => 'blocked')")
}

/// (32) Two panel pages share one persistent profile: both start unmounted with a bridge each,
/// mount (`None -> Some`) at one origin, and share its `localStorage`. Each page reaches its own
/// bridge and never the other's; another mount cannot join. A dedicated blob worker of page A
/// reaches the mount and never page B's bridge, and the profile's shared worker (held by the
/// profile's browser-less handler) reaches the mount and neither bridge: neither bridge records
/// a request.
fn concurrent_panel_pages_share_a_mount_and_keep_their_own_bridges(session: &mut Session) {
    let origin = session.site_a.clone();
    let mount = authority(&origin).to_owned();
    let bridge_a = session.bridge.clone();
    let bridge_b = format!("http://127.0.0.1:{}", serve_http());
    let profile = ProfileSelector::Persistent {
        name: "live-multi".into(),
    };
    let (a, _) = session.create_with(
        "about:blank",
        profile.clone(),
        panel_policy(None, Some(&bridge_a)),
    );
    let (b, _) = session.create_with(
        "about:blank",
        profile.clone(),
        panel_policy(None, Some(&bridge_b)),
    );
    for (page, bridge) in [(&a, &bridge_a), (&b, &bridge_b)] {
        page.set_policy(panel_policy(Some(&format!("{origin}/")), Some(bridge)))
            .expect("mount");
        assert!(
            !rejected_within(
                &session.proxy,
                page.id(),
                RejectReason::InvalidArgument,
                Duration::from_millis(400)
            ),
            "None -> Some({origin}) with {bridge} is accepted"
        );
    }
    let a_doc = session.navigate(&a, &format!("{origin}/plain?multi-a"));
    let b_doc = session.navigate(&b, &format!("{origin}/plain?multi-b"));

    // One profile: one localStorage.
    settle(
        &a,
        a_doc,
        &origin,
        "localStorage.setItem('multi', 'from-a') ?? 'set'",
    );
    assert_eq!(
        settle(&b, b_doc, &origin, "localStorage.getItem('multi')"),
        json!({"ok": "from-a"}),
        "pages of one persistent profile share its storage"
    );

    // Each page: its own bridge, never the other's, in its hooks and its CSP.
    for (page, doc, own, other, tag) in [
        (&a, a_doc, &bridge_a, &bridge_b, "a"),
        (&b, b_doc, &bridge_b, &bridge_a, "b"),
    ] {
        let csp = value(
            page,
            doc,
            &origin,
            &main_world(),
            "document.querySelector('meta[http-equiv=\"Content-Security-Policy\"]').content",
        );
        assert_eq!(
            csp,
            json!(format!(
                "connect-src {origin} ws://{mount} {own} data: blob:; worker-src blob:"
            )),
            "page {tag}'s CSP names its own bridge only"
        );
        assert_eq!(
            settle(
                page,
                doc,
                &origin,
                &format!(
                    "fetch('{own}/plain?multi-{tag}-own', {{ mode: 'no-cors' }}).then(() => 'sent')"
                )
            ),
            json!({"ok": "sent"}),
            "page {tag} reaches its own bridge"
        );
        wait_served(authority(own), &format!("multi-{tag}-own"));
        assert!(
            settle(
                page,
                doc,
                &origin,
                &format!(
                    "fetch('{other}/plain?multi-{tag}-other', {{ mode: 'no-cors' }}).then(() => 'sent')"
                )
            )
            .get("err")
            .is_some(),
            "page {tag} never reaches the other page's bridge"
        );
    }

    // A dedicated blob worker of page A: the mount, never page B's bridge.
    let dedicated = format!(
        "Promise.all([{}, {}]).then((v) => postMessage(v))",
        worker_fetch(&format!("{origin}/plain?multi-worker-mount")),
        worker_fetch(&format!("{bridge_b}/plain?multi-worker-b")),
    );
    assert_eq!(
        blob_worker(&a, a_doc, &origin, &dedicated),
        json!({"ok": [200, "blocked"]}),
        "page A's dedicated worker reaches the mount only"
    );
    wait_served(&mount, "multi-worker-mount");

    // The profile's shared workers send requests without a browser, so no page's own rules
    // (and own bridge) apply: each page's shared worker reaches the mount and neither bridge,
    // not even the page's own, which its inherited CSP would let through.
    for (page, doc, own, other, tag) in [
        (&a, a_doc, &bridge_a, &bridge_b, "a"),
        (&b, b_doc, &bridge_b, &bridge_a, "b"),
    ] {
        let shared = format!(
            "onconnect = (e) => {{ const port = e.ports[0]; \
             Promise.all([{}, {}, {}]).then((v) => port.postMessage(v)); }};",
            worker_fetch(&format!("{origin}/plain?multi-shared-{tag}-mount")),
            worker_fetch(&format!("{own}/plain?multi-shared-{tag}-own")),
            worker_fetch(&format!("{other}/plain?multi-shared-{tag}-other")),
        );
        assert_eq!(
            blob_shared_worker(page, doc, &origin, &shared),
            json!({"ok": [200, "blocked", "blocked"]}),
            "page {tag}'s shared worker reaches the mount only"
        );
        wait_served(&mount, &format!("multi-shared-{tag}-mount"));
    }

    settle_time();
    for refused in [
        "multi-a-other",
        "multi-b-other",
        "multi-worker-b",
        "multi-shared-a-own",
        "multi-shared-a-other",
        "multi-shared-b-own",
        "multi-shared-b-other",
    ] {
        assert!(
            !served(authority(&bridge_a), refused) && !served(authority(&bridge_b), refused),
            "{refused} reached a bridge"
        );
    }

    // Another mount never joins the profile; a page without a panel policy neither.
    for policy in [
        panel_policy(Some(&session.site_b), Some(&bridge_a)),
        PagePolicy::default(),
    ] {
        let refused = session.proxy.create_page(PageRequest {
            url: "about:blank".into(),
            profile: profile.clone(),
            policy,
            width: WIDTH,
            height: HEIGHT,
            scale_milli: 1000,
        });
        assert!(
            matches!(
                refused,
                Err(ProxyError::Rejected(RejectReason::InvalidArgument))
            ),
            "{refused:?}"
        );
    }
    a.close().expect("close a");
    b.close().expect("close b");
}

/// The names of the folders directly in `dir`.
fn folders(dir: &Path) -> std::collections::BTreeSet<String> {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().is_dir())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// (33) Ephemeral profiles: two panels served by their bridges (`mounted_origin ==
/// bridge_origin`) at different loopback origins run side by side and never reach each other;
/// two ephemeral pages at one origin keep separate cookies and `localStorage`; a page made
/// again after its predecessor closed starts empty; and no profile folder reaches disk.
fn ephemeral_profiles_are_each_pages_own_and_leave_nothing_on_disk(session: &mut Session) {
    let profile_root = session.root().join("profile");
    let before = folders(&profile_root);

    // Two served panels side by side.
    let one = format!("http://127.0.0.1:{}", serve_http());
    let two = format!("http://127.0.0.1:{}", serve_http());
    let (p1, d1) = session.create_with(
        &format!("{one}/plain?eph-one"),
        ProfileSelector::Ephemeral,
        panel_policy(Some(&one), Some(&one)),
    );
    let (p2, d2) = session.create_with(
        &format!("{two}/plain?eph-two"),
        ProfileSelector::Ephemeral,
        panel_policy(Some(&two), Some(&two)),
    );
    for (page, doc, own, other, tag) in [(&p1, d1, &one, &two, "one"), (&p2, d2, &two, &one, "two")]
    {
        assert_eq!(
            settle(
                page,
                doc,
                own,
                &format!("fetch('/plain?eph-{tag}-own').then((r) => r.status)")
            ),
            json!({"ok": 200}),
            "{tag} reaches its own origin, its bridge"
        );
        assert!(
            settle(
                page,
                doc,
                own,
                &format!(
                    "fetch('{other}/plain?eph-{tag}-cross', {{ mode: 'no-cors' }}).then(() => 'sent')"
                )
            )
            .get("err")
            .is_some(),
            "{tag} never reaches the other panel"
        );
        let worker = format!(
            "Promise.all([{}, {}]).then((v) => postMessage(v))",
            worker_fetch(&format!("{own}/plain?eph-{tag}-worker-own")),
            worker_fetch(&format!("{other}/plain?eph-{tag}-worker-cross")),
        );
        assert_eq!(
            blob_worker(page, doc, own, &worker),
            json!({"ok": [200, "blocked"]}),
            "{tag}'s worker reaches its own origin only"
        );
    }
    settle_time();
    for (host, refused) in [
        (&two, "eph-one-cross"),
        (&two, "eph-one-worker-cross"),
        (&one, "eph-two-cross"),
        (&one, "eph-two-worker-cross"),
    ] {
        assert!(!served(authority(host), refused), "{refused} left Chromium");
    }
    p1.close().expect("close");
    p2.close().expect("close");

    // Two ephemeral pages at one origin: separate cookies and storage.
    let origin = session.site_a.clone();
    let url = format!("{origin}/plain?eph-same");
    let same = || panel_policy(Some(&origin), Some(&origin));
    let (q1, e1) = session.create_with(&url, ProfileSelector::Ephemeral, same());
    let (q2, e2) = session.create_with(&url, ProfileSelector::Ephemeral, same());
    let write = |page: &PageHandle, doc, tag: &str| {
        value(
            page,
            doc,
            &origin,
            &main_world(),
            &format!(
                "document.cookie = 'eph={tag}; path=/'; localStorage.setItem('eph', '{tag}'); 1"
            ),
        );
    };
    let read = |page: &PageHandle, doc| {
        value(
            page,
            doc,
            &origin,
            &main_world(),
            "[document.cookie, localStorage.getItem('eph')]",
        )
    };
    assert_eq!(
        read(&q1, e1),
        json!(["", null]),
        "a new ephemeral page starts empty"
    );
    write(&q1, e1, "q1");
    assert_eq!(
        read(&q1, e1),
        json!(["eph=q1", "q1"]),
        "the page keeps what it wrote"
    );
    assert_eq!(
        read(&q2, e2),
        json!(["", null]),
        "the other page sees none of it"
    );
    write(&q2, e2, "q2");
    assert_eq!(read(&q1, e1), json!(["eph=q1", "q1"]), "and keeps its own");
    assert_eq!(
        read(&q2, e2),
        json!(["eph=q2", "q2"]),
        "the other page keeps its own"
    );

    // Closed and made again: empty.
    q1.close().expect("close");
    let (q3, e3) = session.create_with(&url, ProfileSelector::Ephemeral, same());
    assert_eq!(
        read(&q3, e3),
        json!(["", null]),
        "a closed page's storage is gone"
    );
    assert_eq!(
        read(&q2, e2),
        json!(["eph=q2", "q2"]),
        "the open page keeps its own"
    );
    q2.close().expect("close");
    q3.close().expect("close");

    settle_time();
    assert_eq!(
        folders(&profile_root),
        before,
        "no ephemeral profile folder reached disk"
    );
}

/// (34) An any-`https` template injects nothing and sends no token in an `http` document or a
/// `blob:` document, while an exact template for the same origin still runs there (so the
/// pipeline is live). Its `https` matching is proven offline in the renderer's and the stub's
/// shared matcher (`host_page::script_matches`) and the registry tests.
fn an_any_https_template_never_reaches_http_or_blob_documents(session: &mut Session) {
    let origin = session.site_a.clone();
    let (page, _) = session.create(&format!("{origin}/plain?any-https-0"));
    let id = page.id();
    for (template, origins) in [
        ("any", ScriptOrigins::AnyHttps),
        (
            "exact",
            ScriptOrigins::Exact {
                origins: vec![origin.clone()],
            },
        ),
    ] {
        let template = ScriptTokenTemplate {
            id: template.into(),
            source: format!("window.__{template} = {TOKEN_PLACEHOLDER};"),
            placeholder: TOKEN_PLACEHOLDER.into(),
            world: ScriptWorld::Main,
            origins,
            all_frames: false,
        };
        page.send_with_epoch(|page, epoch| ClientToHost::RegisterScriptTemplate {
            page,
            epoch,
            template,
        })
        .expect("register template");
    }
    let tokens = |events: &[HostToClient], document: DocumentId| -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                HostToClient::DocumentToken {
                    page: p,
                    document: d,
                    template,
                    ..
                } if *p == id && *d == document => Some(template.clone()),
                _ => None,
            })
            .collect()
    };

    // An http document: the exact template runs, the any-https one does not.
    page.navigate(&format!("{origin}/plain?any-https-1"))
        .expect("navigate");
    let mut events = Vec::new();
    let http_doc = wait_logged(&session.proxy, &mut events, |event| match event {
        HostToClient::DocumentCommitted(c) if c.page == id && c.url.ends_with("any-https-1") => {
            Some(c.document)
        }
        _ => None,
    });
    events.extend(collect(&session.proxy, Duration::from_millis(600)));
    assert_eq!(
        tokens(&events, http_doc),
        ["exact"],
        "http: no any-https token"
    );
    assert_eq!(
        value(
            &page,
            http_doc,
            &origin,
            &main_world(),
            "[typeof window.__any, typeof window.__exact]"
        ),
        json!(["undefined", "string"]),
        "http: only the exact template ran"
    );

    // A blob document whose origin is the page's: neither the URL nor the scheme is https.
    value(
        &page,
        http_doc,
        &origin,
        &main_world(),
        "location.href = URL.createObjectURL(new Blob(['<!doctype html><p>blob</p>'], \
         { type: 'text/html' })); 1",
    );
    let mut events = Vec::new();
    let blob_doc = wait_logged(&session.proxy, &mut events, |event| match event {
        HostToClient::DocumentCommitted(c) if c.page == id && c.url.starts_with("blob:") => {
            Some(c.document)
        }
        _ => None,
    });
    events.extend(collect(&session.proxy, Duration::from_millis(600)));
    assert!(
        !tokens(&events, blob_doc).contains(&"any".to_owned()),
        "blob: no any-https token"
    );
    assert_eq!(
        value(
            &page,
            blob_doc,
            &origin,
            &main_world(),
            "typeof window.__any"
        ),
        json!("undefined"),
        "blob: the any-https template never ran"
    );
    page.close().expect("close");
}

/// `ps` knows no such process, not even a zombie.
fn reaped(pid: u32) -> bool {
    let output = Command::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .expect("ps");
    !output.status.success() && output.stdout.is_empty()
}

/// Writes a development `Conn.app` under `root` as `scripts/bundle-app.sh` lays it out
/// (the nested `Conn CEF Host.app` holds only `Info.plist` and `conn-cef-host`, a copy of
/// this build's host) and returns Conn's executable path.
fn write_dev_conn_mac(root: &Path) -> PathBuf {
    let app = root.join("Conn.app");
    let macos = app.join("Contents/MacOS");
    let host_app = app
        .join("Contents/Helpers")
        .join(conn_web::OFFICIAL_CEF_HOST_APP_NAME);
    std::fs::create_dir_all(&macos).expect("Conn dirs");
    std::fs::create_dir_all(host_app.join("Contents/MacOS")).expect("host dirs");
    let plist = |id: &str, exe: &str| {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>{id}</string>
  <key>CFBundleExecutable</key><string>{exe}</string>
</dict></plist>
"#
        )
    };
    std::fs::write(
        app.join("Contents/Info.plist"),
        plist("dev.hardimpact.conn.dev", "conn"),
    )
    .expect("Conn Info.plist");
    let conn_mac = macos.join("conn");
    std::fs::write(&conn_mac, b"#!/bin/sh\nexit 0\n").expect("conn");
    std::fs::write(
        host_app.join("Contents/Info.plist"),
        plist("dev.hardimpact.conn.dev.cef-host", "conn-cef-host"),
    )
    .expect("host Info.plist");
    let host = host_app.join("Contents/MacOS/conn-cef-host");
    std::fs::copy(env!("CARGO_BIN_EXE_conn-cef-host"), &host).expect("copy conn-cef-host");
    for exe in [&conn_mac, &host] {
        std::fs::set_permissions(exe, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
    }
    conn_mac
}

/// (35) A bundled development Conn stages its `Conn CEF Host.app` outside its bundle
/// and `HostSession` launches it from there detached: its own session, holding the shared
/// staging lock itself after the launcher let go of its descriptor. After the source
/// `Conn.app` is renamed and deleted, a cross-site navigation still spawns a new renderer
/// process from the staged copy, scripts run in it, and no native window appeared.
fn a_staged_host_spawns_renderers_after_conn_mac_is_deleted(session: &mut Session) {
    use conn_web::host_client::{HostCommand, HostSession};
    use conn_web::host_staging::staging_lock_is_free;
    use conn_web::spawn::{process_path, session_id};

    let root = session.root();
    let apps = root.join("apps");
    let conn_mac = write_dev_conn_mac(&apps);
    let command = HostCommand::for_conn_mac(&conn_mac).expect("a development Conn");
    let source = apps
        .join("Conn.app/Contents/Helpers")
        .join(conn_web::OFFICIAL_CEF_HOST_APP_NAME);
    assert_eq!(
        command.staged_bundle(),
        Some(source.as_path()),
        "the nested host is staged"
    );
    let stage_dir = root.join("cef").join("host-staged-dev");
    let mut options =
        conn_web::host_client::HostOptions::new(root.join("st-ns"), root.join("st-profile"));
    options.stage_dir = Some(stage_dir.clone());
    let command = command.with_log_file(Some(options.socket_dir.join("host.log")));
    options.extra_args = ["--test-hooks", "--frame-interval-ms", "16"]
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
    options.stall_timeout = START_TIMEOUT;
    options.shutdown_grace = EXIT_TIMEOUT;
    let child = HostSession::start(&command, &options).expect("the staged host starts");
    let pid = child.pid();

    let exe = process_path(pid).expect("the host's executable path");
    let staged_root = stage_dir.canonicalize().expect("canonical staging dir");
    assert!(
        exe.starts_with(&staged_root),
        "the host runs from the staged copy: {}",
        exe.display()
    );
    assert_eq!(session_id(pid), Some(pid), "the host leads its own session");
    assert!(
        !staging_lock_is_free(&stage_dir).expect("probe the staging lock"),
        "the host itself holds the shared staging lock"
    );

    let url_a = format!("{}/plain?staged-a", session.site_a);
    let page = child
        .proxy()
        .create_page(PageRequest {
            url: url_a.clone(),
            profile: ProfileSelector::Shared,
            policy: PagePolicy::default(),
            width: WIDTH,
            height: HEIGHT,
            scale_milli: 1000,
        })
        .expect("create a page in the staged host");
    let document_a = wait_event_in(child.proxy(), "site A's commit", |event| match event {
        HostToClient::DocumentCommitted(commit)
            if commit.page == page.id() && commit.url == url_a =>
        {
            Some(commit.document)
        }
        _ => None,
    });
    assert_eq!(
        value(&page, document_a, &session.site_a, &main_world(), "1 + 1"),
        json!(2),
        "a script runs on site A"
    );
    let renderer_a = hook(&page, "ConnHost.state")["renderer_pid"]
        .as_u64()
        .expect("renderer pid on site A");

    // Conn's bundle goes away entirely.
    let moved = apps.join("Conn-old.app");
    std::fs::rename(apps.join("Conn.app"), &moved).expect("rename Conn.app");
    std::fs::remove_dir_all(&moved).expect("delete Conn.app");
    assert!(!source.exists(), "the source bundle is gone");

    let url_b = format!("{}/plain?staged-b", session.site_b);
    page.navigate(&url_b).expect("navigate cross-site");
    let document_b = wait_event_in(child.proxy(), "site B's commit", |event| match event {
        HostToClient::DocumentCommitted(commit)
            if commit.page == page.id() && commit.url == url_b =>
        {
            Some(commit.document)
        }
        _ => None,
    });
    assert_eq!(
        value(
            &page,
            document_b,
            &session.site_b,
            &main_world(),
            "location.hostname"
        ),
        json!("localhost"),
        "a script runs in the new renderer"
    );
    let renderer_b = hook(&page, "ConnHost.state")["renderer_pid"]
        .as_u64()
        .expect("renderer pid on site B");
    assert_ne!(
        renderer_a, renderer_b,
        "the cross-site document has a new renderer process"
    );
    let renderer_b = u32::try_from(renderer_b).expect("pid");
    assert!(!reaped(renderer_b), "and it is alive");
    // Development renderers run from the helper bundle the host built in the CEF cache (a copy
    // of the staged host), never from the deleted `Conn.app`.
    let renderer_exe = process_path(renderer_b).expect("the renderer's executable path");
    let apps_root = apps.canonicalize().expect("canonical apps dir");
    assert!(
        renderer_exe.exists() && !renderer_exe.starts_with(&apps_root),
        "the renderer runs from outside the deleted bundle: {}",
        renderer_exe.display()
    );
    assert_no_native_windows(&page, "the staged host");
    page.close().expect("close");

    let status = child.shutdown().expect("exit status");
    assert!(
        status.success(),
        "the staged host exits on ShutdownHost: {status}\n{}",
        host_log_tail(child.socket_dir())
    );
    assert!(reaped(pid), "and is reaped");
    assert!(
        staging_lock_is_free(&stage_dir).expect("probe the staging lock"),
        "its staging lock went with it"
    );
}

// ---------------------------------------------------------------------------------------------
// Reattach and replacement through `HostSession::connect_or_start` (CEF Host 3b-ii)
// ---------------------------------------------------------------------------------------------

/// SHA-1 of `data` (FIPS 180-1), for the WebSocket handshake of [`serve_ws`] only.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut message = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bits.to_be_bytes());
    for chunk in message.chunks(64) {
        let mut w = [0u32; 80];
        for (i, word) in chunk.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (slot, add) in h.iter_mut().zip([a, b, c, d, e]) {
            *slot = slot.wrapping_add(add);
        }
    }
    let mut out = [0u8; 20];
    for (chunk, word) in out.chunks_mut(4).zip(h) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Standard base64 with padding.
fn base64(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for (i, shift) in [18u32, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(char::from(TABLE[((n >> shift) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A WebSocket server on `127.0.0.1` for one client: it completes the handshake and then sends
/// each string the returned sender gets as a text frame, keeping the connection open for as long
/// as the test runs.
fn serve_ws() -> (u16, mpsc::Sender<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ws");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && head.len() < 16 * 1024 {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                _ => return,
            }
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        let key = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("sec-websocket-key")
                    .then(|| value.trim().to_owned())
            })
            .unwrap_or_default();
        let accept = base64(&sha1(
            format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
        ));
        let _ = write!(
            stream,
            "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Accept: {accept}\r\n\r\n"
        );
        // Drain whatever the client sends, so it never blocks.
        if let Ok(mut reader) = stream.try_clone() {
            std::thread::spawn(move || {
                let mut sink = [0u8; 1024];
                while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
            });
        }
        for text in rx {
            let mut frame = vec![0x81, u8::try_from(text.len()).expect("short frame")];
            frame.extend_from_slice(text.as_bytes());
            if stream.write_all(&frame).is_err() {
                return;
            }
        }
    });
    (port, tx)
}

/// An unbundled development host (this build's `conn-cef-host`), as `connect_or_start` launches
/// and reattaches to it, on `<root>/<name>-ns` and `<root>/<name>-profile`.
fn persistent_launch(
    root: &Path,
    name: &str,
) -> (
    conn_web::host_client::HostCommand,
    conn_web::host_client::HostOptions,
) {
    let command = conn_web::host_client::HostCommand::development(PathBuf::from(env!(
        "CARGO_BIN_EXE_conn-cef-host"
    )));
    let mut options = conn_web::host_client::HostOptions::new(
        root.join(format!("{name}-ns")),
        root.join(format!("{name}-profile")),
    );
    options.extra_args = ["--test-hooks", "--frame-interval-ms", "16"]
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
    options.stall_timeout = START_TIMEOUT;
    (command, options)
}

fn connect_or_start(
    command: &conn_web::host_client::HostCommand,
    options: &conn_web::host_client::HostOptions,
) -> conn_web::host_client::HostSession {
    conn_web::host_client::HostSession::connect_or_start(command, options, &mut |_| {})
        .expect("connect_or_start")
}

/// Every `Load` event (and document commit) of `page` in `events`: a reattach must cause none.
fn loads_of(events: &[HostToClient], page: PageId) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            HostToClient::Load(
                LoadEvent::Start { page: p, .. }
                | LoadEvent::End { page: p, .. }
                | LoadEvent::Error { page: p, .. },
            ) if *p == page => Some(format!("{event:?}")),
            HostToClient::DocumentCommitted(commit) if commit.page == page => {
                Some(format!("{event:?}"))
            }
            _ => None,
        })
        .collect()
}

/// Types `text` into the focused element with trusted key events.
fn type_text(page: &PageHandle, text: &str) {
    page.input(InputEvent::Focus { focused: true })
        .expect("focus");
    for c in text.chars() {
        let code = u32::from(c.to_ascii_uppercase());
        for (phase, text) in [
            // The character comes once, with `Char`.
            (conn_web_proto::KeyPhase::Down, None),
            (conn_web_proto::KeyPhase::Char, Some(c.to_string())),
            (conn_web_proto::KeyPhase::Up, None),
        ] {
            page.input(InputEvent::Key {
                phase,
                key_code: code,
                text,
                modifiers: Modifiers::default(),
            })
            .expect("key");
        }
    }
}

/// (3b-ii a) A Conn detaches from its host, the next one finds it with
/// `connect_or_start` (attached, same pid) and reattaches the page as controller: the DOM, the
/// typed input, the scroll position, the JS heap, a session cookie and a live WebSocket all
/// survive with no load event at all; the controller's emulation is reset with its epoch, and a
/// command under the old epoch is refused `StaleEpoch`.
fn an_unlocked_page_survives_detach_connect_or_start_and_attach(session: &mut Session) {
    let root = session.root();
    let (command, options) = persistent_launch(&root, "pa");
    let first = connect_or_start(&command, &options);
    assert!(!first.is_attached(), "nobody served: launched");
    let pid = first.pid();
    let origin = session.site_a.clone();
    let url = format!("{origin}/persist");
    let (page, document) = open_page(first.proxy(), &url);
    let id = page.id();
    let old_epoch = page.epoch().expect("the creator controls the page");

    let (ws_port, ws) = serve_ws();
    let run =
        |page: &PageHandle, source: &str| value(page, document, &origin, &main_world(), source);
    run(
        &page,
        &format!(
            "window.__sock = new WebSocket('ws://127.0.0.1:{ws_port}/live'); \
             __sock.onmessage = (e) => __ws.push(e.data); 1"
        ),
    );
    wait_value(&page, document, &origin, "__sock.readyState", &json!(1));
    ws.send("before".into()).expect("ws send");
    wait_value(&page, document, &origin, "__ws.join(',')", &json!("before"));
    run(
        &page,
        "window.__heap = { n: 41 }; document.body.dataset.kept = 'yes'; \
         document.cookie = 'conn_session=alive; Path=/'; \
         document.getElementById('field').focus(); 1",
    );
    type_text(&page, "typed");
    wait_value(
        &page,
        document,
        &origin,
        "document.getElementById('field').value",
        &json!("typed"),
    );
    run(&page, "window.scrollTo(0, 1234); 1");
    wait_value(&page, document, &origin, "window.scrollY", &json!(1234));
    let emulated = page
        .cdp(
            "Emulation.setDeviceMetricsOverride",
            json!({ "width": 320, "height": 200, "deviceScaleFactor": 1, "mobile": false }),
        )
        .expect("emulate");
    assert!(
        matches!(emulated, conn_web_proto::CdpOutcome::Ok { .. }),
        "{emulated:?}"
    );
    wait_value(&page, document, &origin, "window.innerWidth", &json!(320));
    assert_no_native_windows(&page, "the persistent host");

    // Conn goes: the session only detaches.
    drop(page);
    drop(first);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!reaped(pid), "the host outlives its Conn");

    // The next Conn finds it.
    let second = connect_or_start(&command, &options);
    assert!(second.is_attached(), "attached, not launched");
    assert_eq!(second.pid(), pid, "the same host");
    let page = second
        .proxy()
        .attach(id, Role::Controller)
        .expect("reattach as controller");
    let new_epoch = page.epoch().expect("controller again");
    assert_ne!(new_epoch, old_epoch, "a new controller epoch");
    assert_eq!(
        page.snapshot().and_then(|s| s.document),
        Some(document),
        "the same document"
    );
    let events = collect(second.proxy(), Duration::from_millis(800));
    assert_eq!(
        loads_of(&events, id),
        Vec::<String>::new(),
        "no synthetic load across detach, connect_or_start and attach"
    );
    assert_eq!(
        run(
            &page,
            "[__heap.n + 1, document.body.dataset.kept, \
              document.getElementById('field').value, window.scrollY, __sock.readyState, \
              document.cookie.includes('conn_session=alive')]"
        ),
        json!([42, "yes", "typed", 1234, 1, true]),
        "heap, DOM, typed input, scroll, socket and session cookie survive"
    );
    wait_value(&page, document, &origin, "window.innerWidth", &json!(WIDTH));
    ws.send("after".into()).expect("ws send");
    wait_value(
        &page,
        document,
        &origin,
        "__ws.join(',')",
        &json!("before,after"),
    );

    // The old epoch is refused.
    second
        .proxy()
        .send(&ClientToHost::Navigate {
            page: id,
            epoch: old_epoch,
            url: format!("{origin}/plain?stale-epoch"),
        })
        .expect("send");
    wait_event_in(
        second.proxy(),
        "the StaleEpoch refusal",
        |event| match event {
            HostToClient::Rejected {
                page: Some(p),
                reason: RejectReason::StaleEpoch,
                ..
            } if *p == id => Some(()),
            _ => None,
        },
    );
    let events = collect(second.proxy(), Duration::from_millis(500));
    assert_eq!(
        loads_of(&events, id),
        Vec::<String>::new(),
        "nothing loaded"
    );
    assert_eq!(page.snapshot().expect("snapshot").url, url, "still there");
    assert_no_native_windows(&page, "the reattached host");
    page.close().expect("close");
    assert_eq!(
        second.shutdown(),
        None,
        "an attached host: no status of ours"
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    while !reaped(pid) {
        assert!(Instant::now() < deadline, "the host exited and was reaped");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// (3b-ii b) A credential-locked document stays locked across detach and reattach: no load,
/// scripts and locked CDP refused `CredentialLocked`, until the next navigation unlocks.
fn a_locked_document_stays_locked_across_detach_and_reattach(session: &mut Session) {
    let root = session.root();
    let (command, options) = persistent_launch(&root, "pl");
    let first = connect_or_start(&command, &options);
    let pid = first.pid();
    let origin = session.site_a.clone();
    let url = format!("{origin}/cred/login");
    let (page, document) = open_page(first.proxy(), &url);
    let id = page.id();
    assert_eq!(
        fill(
            &page,
            document,
            &origin,
            CredentialField::Password,
            auto(false),
            true
        ),
        FillCredentialOutcome::Filled { locked: true },
        "the password fills and locks the document"
    );
    assert!(locked(&page), "locked");
    drop(page);
    drop(first);

    let second = connect_or_start(&command, &options);
    assert!(second.is_attached(), "attached");
    assert_eq!(second.pid(), pid, "the same host");
    let page = second
        .proxy()
        .attach(id, Role::Controller)
        .expect("reattach");
    assert!(locked(&page), "still locked after the reattach");
    assert_eq!(
        page.snapshot().and_then(|s| s.document),
        Some(document),
        "the same document"
    );
    let events = collect(second.proxy(), Duration::from_millis(800));
    assert_eq!(
        loads_of(&events, id),
        Vec::<String>::new(),
        "no synthetic load"
    );
    refused_locked(
        page.execute_js(document, &origin, main_world(), "pw.value", JS_TIMEOUT_MS),
        "ExecuteJs after the reattach",
    );
    for method in [
        "Runtime.evaluate",
        "DOM.getDocument",
        "Page.captureScreenshot",
    ] {
        refused_locked(page.cdp(method, json!({"expression": "1"})), method);
    }
    // The next navigation unlocks.
    let next = format!("{origin}/plain?after-lock");
    page.navigate(&next).expect("navigate");
    let fresh = wait_event_in(second.proxy(), "the next document", |event| match event {
        HostToClient::DocumentCommitted(commit) if commit.page == id && commit.url == next => {
            Some(commit.document)
        }
        _ => None,
    });
    wait_unlocked(&page, "the next document");
    assert_eq!(
        value(&page, fresh, &origin, &main_world(), "1 + 1"),
        json!(2),
        "scripts run again"
    );
    assert_no_native_windows(&page, "the locked-page host");
    page.close().expect("close");
    second.shutdown();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !reaped(pid) {
        assert!(Instant::now() < deadline, "the host exited and was reaped");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// (3b-ii c) A bundled development Conn whose staged host is stale (its source bundle
/// changed) replaces it: the old host gets `Replaced` and exits, the bundle is staged again, and
/// a new host runs from it.
fn a_stale_dev_bundle_is_replaced_by_a_restaged_host(session: &mut Session) {
    use conn_web::host_client::{HostCommand, HostOptions};
    use conn_web::spawn::process_path;

    let root = session.root();
    let apps = root.join("reboot-apps");
    let conn_mac = write_dev_conn_mac(&apps);
    let command = HostCommand::for_conn_mac(&conn_mac).expect("a development Conn");
    let source = apps
        .join("Conn.app/Contents/Helpers")
        .join(conn_web::OFFICIAL_CEF_HOST_APP_NAME);
    let stage_dir = root.join("reboot-cef").join("host-staged-dev");
    let mut options = HostOptions::new(root.join("rb-ns"), root.join("rb-profile"));
    let command = command.with_log_file(Some(options.socket_dir.join("host.log")));
    options.stage_dir = Some(stage_dir.clone());
    options.extra_args = ["--test-hooks", "--frame-interval-ms", "16"]
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
    options.stall_timeout = START_TIMEOUT;
    options.shutdown_grace = EXIT_TIMEOUT;
    let first = connect_or_start(&command, &options);
    let old = first.pid();
    let staged = stage_dir.canonicalize().expect("staging dir");
    assert!(
        process_path(old).is_some_and(|exe| exe.starts_with(&staged)),
        "the first host runs from the staged copy"
    );
    drop(first);
    // Reattaching to a current copy keeps the host.
    let again = connect_or_start(&command, &options);
    assert!(again.is_attached(), "a current copy is attached to");
    assert_eq!(again.pid(), old, "the same host");
    drop(again);

    // The source bundle moves on: the staged copy is stale.
    let plist = source.join("Contents/Info.plist");
    let mut text = std::fs::read_to_string(&plist).expect("plist");
    text.push_str("<!-- rebuilt -->\n");
    std::fs::write(&plist, text.as_bytes()).expect("plist");
    let session_b = connect_or_start(&command, &options);
    assert!(!session_b.is_attached(), "a new host was launched");
    let new = session_b.pid();
    assert_ne!(new, old, "a new pid");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !reaped(old) {
        assert!(Instant::now() < deadline, "the replaced host exited");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        std::fs::read_to_string(
            stage_dir
                .join(conn_web::OFFICIAL_CEF_HOST_APP_NAME)
                .join("Contents/Info.plist")
        )
        .expect("staged plist"),
        text,
        "the bundle was staged again"
    );
    assert!(
        process_path(new).is_some_and(|exe| exe.starts_with(&staged)),
        "the new host runs from the new staged copy"
    );
    let url = format!("{}/plain?rebooted", session.site_a);
    let (page, document) = open_page(session_b.proxy(), &url);
    assert_eq!(
        value(&page, document, &session.site_a, &main_world(), "1 + 1"),
        json!(2),
        "the new host runs pages"
    );
    assert_no_native_windows(&page, "the rebooted host");
    page.close().expect("close");
    let status = session_b.shutdown().expect("our child");
    assert!(
        status.success(),
        "{status}\n{}",
        host_log_tail(session_b.socket_dir())
    );
}

/// Waits for the next frame snapshot of `page` that `want` accepts.
fn wait_snapshot(
    page: &mut PageHandle,
    want: impl Fn(&conn_web::FrameSnapshot) -> bool,
) -> conn_web::FrameSnapshot {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    loop {
        if let Some(snapshot) = page.take_frame_snapshot()
            && want(&snapshot)
        {
            return snapshot;
        }
        assert!(Instant::now() < deadline, "no matching frame snapshot");
        std::thread::sleep(Duration::from_millis(16));
    }
}

/// (31) `HostSession` launches its own `conn-cef-host --backend cef --test-hooks` child with no
/// CEF in the launcher: frame snapshots come out tightly packed with generations that keep
/// rising across a resize, that child shows no native window, and `shutdown()` ends and reaps
/// it, idempotently.
fn a_host_session_child_streams_snapshots_and_is_reaped(session: &mut Session) {
    use conn_web::host_client::{HostCommand, HostOptions, HostSession};

    let root = session.root();
    let command = HostCommand::development(PathBuf::from(env!("CARGO_BIN_EXE_conn-cef-host")));
    let mut options = HostOptions::new(root.join("hs-ns"), root.join("hs-profile"));
    let command = command.with_log_file(Some(options.socket_dir.join("host.log")));
    options.extra_args = ["--test-hooks", "--frame-interval-ms", "16"]
        .iter()
        .map(std::ffi::OsString::from)
        .collect();
    options.stall_timeout = START_TIMEOUT;
    options.shutdown_grace = EXIT_TIMEOUT;
    let mut states = Vec::new();
    let child = HostSession::start_with_progress(&command, &options, &mut |state| {
        states.push(state);
    })
    .expect("the host session starts");
    assert_eq!(
        states,
        vec![
            conn_web::WebRuntimeState::Starting,
            conn_web::WebRuntimeState::Running
        ],
        "an installed runtime downloads nothing"
    );
    let pid = child.pid();
    assert_ne!(pid, session.daemon.id(), "its own child");

    let url = format!("{}/plain?host-session", session.site_a);
    let mut page = child
        .proxy()
        .create_page(PageRequest {
            url: url.clone(),
            profile: ProfileSelector::Shared,
            policy: PagePolicy::default(),
            width: WIDTH,
            height: HEIGHT,
            scale_milli: 1000,
        })
        .expect("create page in the child");
    wait_event(child.proxy(), |event| match event {
        HostToClient::DocumentCommitted(commit)
            if commit.page == page.id() && commit.url == url =>
        {
            Some(())
        }
        _ => None,
    });
    let before = wait_snapshot(&mut page, |s| (s.width, s.height) == (WIDTH, HEIGHT));
    assert_eq!(
        before.bgra.len(),
        WIDTH as usize * HEIGHT as usize * 4,
        "tightly packed"
    );
    let (width, height) = (WIDTH / 2 + 4, HEIGHT / 2 + 2);
    page.resize(width, height, 1000).expect("resize");
    let after = wait_snapshot(&mut page, |s| (s.width, s.height) == (width, height));
    assert!(
        after.generation > before.generation,
        "generations rise across the ring swap ({} -> {})",
        before.generation,
        after.generation
    );
    assert_eq!(
        after.bgra.len(),
        width as usize * height as usize * 4,
        "tightly packed at the new size"
    );
    assert_no_native_windows(&page, "the host session's child");
    page.close().expect("close");

    let status = child.shutdown().expect("exit status");
    assert!(
        status.success(),
        "the child exits on ShutdownHost: {status}\n{}",
        host_log_tail(child.socket_dir())
    );
    assert!(reaped(pid), "and is reaped");
    assert_eq!(child.shutdown(), Some(status), "idempotent");
    drop(child);
    assert!(reaped(pid), "still reaped after drop");
}

// ---------------------------------------------------------------------------------------------
// Persistence: the profile and lock order, the disconnect grace and the idle exit, each on a
// host of its own
// ---------------------------------------------------------------------------------------------

/// A `conn-cef-host --backend cef --test-hooks` of a scenario's own.
struct LiveHost {
    child: Child,
    dir: PathBuf,
    profile: PathBuf,
}

impl LiveHost {
    /// Starts a host on `dir` and `profile` with `extra` arguments and waits for `READY`.
    fn start(dir: &Path, profile: &Path, extra: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_conn-cef-host"))
            .args([
                "--backend",
                "cef",
                "--test-hooks",
                "--cef-archive-sha256",
                ARCHIVE,
                "--channel",
                CHANNEL,
                "--socket-dir",
            ])
            .arg(dir)
            .arg("--log-file")
            .arg(dir.join("host.log"))
            .arg("--profile-dir")
            .arg(profile)
            .args(extra)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn conn-cef-host");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            // The read end closes here: the host must keep running regardless.
            let _ = tx.send(line);
        });
        let line = rx.recv_timeout(START_TIMEOUT).unwrap_or_default();
        if !line.starts_with("READY ") {
            let _ = child.kill();
            let _ = child.wait();
            panic!("conn-cef-host did not start on {}: {line:?}", dir.display());
        }
        Self {
            child,
            dir: dir.to_path_buf(),
            profile: profile.to_path_buf(),
        }
    }

    /// This host's lifecycle lines: a predecessor on the same directory wrote to the same file.
    fn log(&self) -> String {
        let log = std::fs::read_to_string(self.dir.join("host.log")).expect("host.log");
        let own = format!(" starting pid={} ", self.child.id());
        let start = log.find(&own).expect("this host's first line");
        log[start..].to_owned()
    }

    /// The host's `exiting` line, once it decided to leave: why, and with how many pages and
    /// clients. The teardown that follows is not part of it.
    fn exiting(&self) -> Option<String> {
        let log = self.log();
        let (_, line) = log.split_once(" exiting ")?;
        line.split_once('\n').map(|(line, _)| line.to_owned())
    }

    /// Whether the host still serves: a host that only tears Chromium down does not.
    fn serving(&mut self) -> bool {
        self.exiting().is_none() && self.child.try_wait().expect("try_wait").is_none()
    }

    /// Waits at most `limit` for the host to decide to leave; its `exiting` line.
    fn wait_exiting(&self, limit: Duration, why: &str) -> String {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(line) = self.exiting() {
                return line;
            }
            assert!(
                Instant::now() < deadline,
                "{why}: the host did not decide to leave in {limit:?}\n{}",
                host_log_tail(&self.dir)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Waits for the host to exit on its own.
    fn wait_exit(&mut self) -> std::process::ExitStatus {
        let deadline = Instant::now() + LEAVE_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the host did not exit in {LEAVE_TIMEOUT:?}\n{}",
                host_log_tail(&self.dir)
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Asserts the host leaves as it should: status 0, Chromium's teardown complete, socket gone,
    /// lock and profile free.
    fn assert_clean_exit(&mut self, why: &str) {
        let status = self.wait_exit();
        assert!(
            status.success(),
            "{why}: a clean exit: {status}\n{}",
            host_log_tail(&self.dir)
        );
        assert!(
            self.log()
                .ends_with(" cef_shutdown_end profile_locked=false\n"),
            "{why}: the teardown completed\n{}",
            host_log_tail(&self.dir)
        );
        assert!(
            !self.dir.join(conn_web::ipc::SOCKET_FILE).exists(),
            "{why}: socket removed"
        );
        assert!(
            !conn_web::ipc::host_lock_is_held(&self.dir).expect("probe"),
            "{why}: lock released"
        );
        assert!(!profile_locked(&self.profile), "{why}: profile freed");
    }
}

impl Drop for LiveHost {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Whether some process holds the browser profile in `profile` (Conn's `conn-app.lock`).
fn profile_locked(profile: &Path) -> bool {
    let Ok(file) = std::fs::File::open(profile.join("conn-app.lock")) else {
        return false;
    };
    // A shared lock for an instant: refused while the host holds its exclusive one.
    matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

/// Creates a page on `url` through `proxy` and waits for its document.
fn open_page(proxy: &HostProxy, url: &str) -> (PageHandle, DocumentId) {
    let page = proxy
        .create_page(PageRequest {
            url: url.to_owned(),
            profile: ProfileSelector::Shared,
            policy: PagePolicy::default(),
            width: WIDTH,
            height: HEIGHT,
            scale_milli: 1000,
        })
        .expect("create page");
    let id = page.id();
    let document = wait_event(proxy, |event| match event {
        HostToClient::DocumentCommitted(commit) if commit.page == id && commit.url == url => {
            Some(commit.document)
        }
        _ => None,
    });
    (page, document)
}

fn a_shut_down_host_frees_its_profile_before_its_lock_and_keeps_cookies(session: &mut Session) {
    let root = session.root();
    let dir = root.join("order-ns");
    let profile = root.join("order-profile");
    let origin = session.site_a.clone();
    let url = format!("{origin}/plain?order");

    let mut first = LiveHost::start(&dir, &profile, &[]);
    let proxy = connect(&dir);
    let (page, document) = open_page(&proxy, &url);
    let set = value(
        &page,
        document,
        &origin,
        &main_world(),
        "document.cookie = 'conn_persist=kept; Max-Age=86400; Path=/'; document.cookie",
    );
    assert!(
        set.as_str()
            .is_some_and(|c| c.contains("conn_persist=kept")),
        "the cookie is set: {set}"
    );
    assert_no_native_windows(&page, "the first host");
    assert!(
        profile_locked(&profile),
        "the running host holds its profile"
    );
    assert!(
        conn_web::ipc::host_lock_is_held(&dir).expect("probe"),
        "the running host holds its lock"
    );

    // Watch both locks through the whole shutdown: the profile must never still be held once
    // the directory's lock is free.
    proxy.shutdown_host().expect("ShutdownHost");
    let mut violations = Vec::new();
    let mut samples = 0u32;
    let deadline = Instant::now() + LEAVE_TIMEOUT;
    while conn_web::ipc::host_lock_is_held(&dir).expect("probe") {
        assert!(
            Instant::now() < deadline,
            "the host never released its lock"
        );
        samples += 1;
        std::thread::sleep(Duration::from_micros(200));
    }
    // The lock just went: the profile must already be free.
    if profile_locked(&profile) {
        violations.push("the profile was held after the lock was free");
    }
    assert!(violations.is_empty(), "{violations:?} ({samples} samples)");
    drop(page);
    drop(proxy);

    // A successor on the same directory and profile, at once, while the first may still be
    // exiting: it starts, and the cookie written by the first host's clean shutdown is there.
    let mut second = LiveHost::start(&dir, &profile, &[]);
    // The successor owns the socket and lock now; the first only has to exit cleanly.
    let status = first.wait_exit();
    assert!(
        status.success(),
        "the first host: a clean exit: {status}\n{}",
        host_log_tail(&first.dir)
    );
    let proxy = connect(&dir);
    let (page, document) = open_page(&proxy, &format!("{origin}/plain?order-again"));
    let cookies = value(&page, document, &origin, &main_world(), "document.cookie");
    assert!(
        cookies
            .as_str()
            .is_some_and(|c| c.contains("conn_persist=kept")),
        "the persistent cookie survived the hand-over: {cookies}"
    );
    assert_no_native_windows(&page, "the successor");
    drop(page);
    proxy.shutdown_host().expect("ShutdownHost");
    second.assert_clean_exit("the successor");
}

fn the_disconnect_grace_keeps_pages_for_a_returning_client_then_exits(session: &mut Session) {
    let root = session.root();
    let url = format!("{}/plain?grace", session.site_a);

    // Nobody ever connects: the host leaves after its grace, cleanly.
    let mut lonely = LiveHost::start(
        &root.join("grace-lonely-ns"),
        &root.join("grace-lonely-profile"),
        &["--disconnect-grace-ms", "1500", "--idle-exit-ms", "0"],
    );
    // Soon after the grace.
    let line = lonely.wait_exiting(Duration::from_secs(10), "no client");
    assert_eq!(line, "reason=orphaned pages=0 clients=0", "no client");
    lonely.assert_clean_exit("no client");

    // A client comes and goes; one that returns within the grace finds its page.
    let dir = root.join("grace-ns");
    let mut host = LiveHost::start(
        &dir,
        &root.join("grace-profile"),
        &["--disconnect-grace-ms", "2000", "--idle-exit-ms", "0"],
    );
    let proxy = connect(&dir);
    let (page, _) = open_page(&proxy, &url);
    let id = page.id();
    assert_no_native_windows(&page, "the grace host");
    drop(page);
    drop(proxy);
    std::thread::sleep(Duration::from_millis(800));
    assert!(host.serving(), "within the grace");
    let proxy = connect(&dir);
    let page = proxy
        .attach(id, Role::Controller)
        .expect("the page waited for its client");
    std::thread::sleep(Duration::from_millis(2500));
    assert!(host.serving(), "the returning client cancelled the grace");
    assert_eq!(
        page.snapshot().expect("snapshot").url,
        url,
        "the page lives on"
    );
    // The client leaves for good: the host closes the page and exits cleanly.
    let left = Instant::now();
    drop(page);
    drop(proxy);
    let line = host.wait_exiting(EVENT_TIMEOUT, "grace expired");
    let took = left.elapsed();
    assert_eq!(line, "reason=orphaned pages=1 clients=0", "grace expired");
    assert!(
        took >= Duration::from_millis(2000),
        "not before the grace: {took:?}"
    );
    host.assert_clean_exit("grace expired");
}

/// The idle exit is timed up to the host's goodbye, which it sends before it tears Chromium down.
/// The teardown itself is held past Chromium's 10 second watchdog and past the disconnect grace:
/// however slow the machine makes it, it says nothing about the timer and still ends cleanly.
fn the_idle_exit_waits_while_disconnected_and_fires_at_zero_views(session: &mut Session) {
    const GRACE: Duration = Duration::from_secs(8);
    const IDLE: Duration = Duration::from_millis(800);
    let root = session.root();
    let dir = root.join("idle-ns");
    let url = format!("{}/plain?idle", session.site_a);
    let mut host = LiveHost::start(
        &dir,
        &root.join("idle-profile"),
        &[
            "--disconnect-grace-ms",
            &GRACE.as_millis().to_string(),
            "--idle-exit-ms",
            &IDLE.as_millis().to_string(),
        ],
    );
    // No client and no view: only the grace runs.
    std::thread::sleep(Duration::from_millis(2000));
    assert!(
        host.serving(),
        "the idle exit waits while nobody is connected"
    );
    let proxy = connect(&dir);
    let (page, _) = open_page(&proxy, &url);
    assert_no_native_windows(&page, "the idle host");
    std::thread::sleep(Duration::from_millis(1600));
    assert!(host.serving(), "a view keeps the host");
    hook(&page, "ConnHost.slowTeardown");
    // The last view closes: a connected client and zero views.
    let id = page.id();
    let closing = Instant::now();
    page.close().expect("close the last view");
    wait_event(&proxy, |event| match event {
        HostToClient::PageClosed { page, .. } if *page == id => Some(()),
        _ => None,
    });
    // The client is still connected when the host says it is exiting.
    let goodbye = loop {
        match proxy.next_event(GRACE) {
            Ok(_) => {}
            Err(end) => break end,
        }
    };
    let took = closing.elapsed();
    assert!(
        matches!(
            goodbye,
            ProxyError::HostShutdown(conn_web_proto::ShutdownReason::HostExiting)
        ),
        "the idle host says it is exiting: {goodbye:?}"
    );
    assert!(
        (IDLE..GRACE).contains(&took),
        "after the idle time and promptly: {took:?}"
    );
    assert_eq!(
        host.exiting().as_deref(),
        Some("reason=idle pages=0 clients=1"),
        "the idle exit, not the grace"
    );
    let teardown = Instant::now();
    host.assert_clean_exit("idle");
    let took = teardown.elapsed();
    assert!(
        took > SLOW_TEARDOWN - Duration::from_secs(1),
        "the teardown was held: {took:?}"
    );
}

/// Waits for `proxy`'s next `Rejected` that answers `request`; returns its reason.
fn rejection_of(proxy: &HostProxy, request: RequestId, stage: &str) -> RejectReason {
    wait_event_in(proxy, stage, |event| match event {
        HostToClient::Rejected {
            request: Some(r),
            reason,
            ..
        } if *r == request => Some(*reason),
        _ => None,
    })
}

/// (41) A read-only connection only watches: it cannot create a page, take control or shut the
/// host down; it gets the page's frames through an `O_RDONLY` ring descriptor that it cannot map
/// writable, and once its mode is lifted it can take control, which revokes the old controller.
fn a_read_only_observer_watches_through_a_read_only_ring(session: &mut Session) {
    use std::os::fd::AsFd as _;
    let origin = session.site_a.clone();
    let (page, _) = session.create(&format!("{origin}/persist"));
    let id = page.id();
    let watcher = connect(&session.dir);
    watcher.set_read_only(true).expect("read-only");
    let refused = watcher.create_page(PageRequest {
        url: format!("{origin}/plain"),
        profile: ProfileSelector::Shared,
        policy: PagePolicy::default(),
        width: WIDTH,
        height: HEIGHT,
        scale_milli: 1000,
    });
    assert!(
        matches!(
            refused,
            Err(ProxyError::Rejected(RejectReason::NotController))
        ),
        "no page creation: {refused:?}"
    );
    assert!(
        matches!(
            watcher.attach(id, Role::Controller),
            Err(ProxyError::Rejected(RejectReason::NotController))
        ),
        "no controller attach"
    );
    let request = RequestId(4100);
    watcher
        .send(&ClientToHost::ShutdownHost { request })
        .expect("send");
    assert_eq!(
        rejection_of(&watcher, request, "the read-only shutdown's refusal"),
        RejectReason::NotController,
        "no shutdown"
    );
    let mut observed = watcher.attach(id, Role::Observer).expect("observe");
    assert_eq!(observed.role(), Some(Role::Observer), "an observer");
    assert!(
        observed.document_blob().is_none(),
        "an observer gets no blob"
    );
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while observed.read_frame().is_none() {
        assert!(Instant::now() < deadline, "the observer sees live frames");
        std::thread::sleep(Duration::from_millis(10));
    }
    let navigate = observed.navigate(&format!("{origin}/plain"));
    assert!(
        matches!(navigate, Err(ProxyError::NotController)),
        "{navigate:?}"
    );

    // A raw read-only observer's ring descriptor is O_RDONLY and cannot be mapped writable.
    let mut raw = conn_web::ipc::connect(&session.dir, &PeerRequirement::SameUser).expect("raw");
    raw.set_read_timeout(Some(EVENT_TIMEOUT)).expect("timeout");
    raw.handshake(&Hello::new(ARCHIVE, CHANNEL)).expect("hello");
    raw.send_message(
        &ClientToHost::SetConnectionReadOnly {
            request: RequestId(1),
            read_only: true,
        },
        None,
    )
    .expect("read-only");
    raw.send_message(
        &ClientToHost::Attach {
            request: RequestId(2),
            page: id,
            role: Role::Observer,
        },
        None,
    )
    .expect("attach");
    let fd = loop {
        let (message, fd) = raw
            .recv_message::<HostToClient>()
            .expect("the observer's messages");
        if let (HostToClient::FrameRing(_), Some(fd)) = (message, fd) {
            break fd;
        }
    };
    assert!(
        conn_web::ipc::descriptor_is_read_only(fd.as_fd()).expect("flags"),
        "an O_RDONLY ring descriptor"
    );
    match conn_web::ipc::probe_writable_mapping(fd.as_fd()) {
        Err(conn_web::ipc::IpcError::Io(err)) => assert!(
            matches!(err.raw_os_error(), Some(1 | 13)),
            "EPERM (XNU) or EACCES: {err}"
        ),
        other => panic!("a writable mapping of an observer's ring: {other:?}"),
    }
    drop(raw);

    // The host kept running and the controller kept control; lifting the mode allows control.
    assert_eq!(
        page.epoch(),
        Some(conn_web_proto::ControllerEpoch(1)),
        "control never moved"
    );
    watcher.set_read_only(false).expect("lift");
    let epoch = observed.promote_to_controller().expect("promote");
    assert_eq!(epoch, conn_web_proto::ControllerEpoch(2), "the next epoch");
    wait_event_in(
        &session.proxy,
        "the old controller's revocation",
        |event| match event {
            HostToClient::ControlRevoked { page: p, epoch: e } if *p == id && *e == epoch => {
                Some(())
            }
            _ => None,
        },
    );
    observed.close().expect("close");
}

/// The input state the `/seal` fixture's iframe last reported.
fn inner_state(page: &PageHandle, document: DocumentId, origin: &str) -> Value {
    value(page, document, origin, &main_world(), "window.__inner")
}

/// Polls the `/seal` iframe's report until it holds `want` or `within` passes.
fn inner_within(
    page: &PageHandle,
    document: DocumentId,
    origin: &str,
    want: &Value,
    within: Duration,
) -> Result<(), Value> {
    let deadline = Instant::now() + within;
    loop {
        let state = inner_state(page, document, origin);
        if subset_of(want, &state) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(state);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Clicks the `/seal` iframe's input at (`x`, `y`) until the iframe reports it focused.
///
/// The out-of-process iframe's script can report before its compositor surface and hit-test
/// data reach the browser: a click that lands first hit-tests the main frame and focuses
/// nothing (the same off-screen click readiness as `picker_ready`). So this first waits for the
/// main document to be complete with the iframe laid out under the point and a frame painted,
/// then clicks again, bounded, until the iframe's input has focus. Only focus is retried: a
/// click into the empty input types nothing, so the key, IME and seal checks that follow see
/// exactly what they would after one click.
fn focus_inner_by_click(page: &mut PageHandle, document: DocumentId, origin: &str, x: f32, y: f32) {
    wait_value(
        page,
        document,
        origin,
        &format!(
            "document.readyState === 'complete' && (() => {{\
               const r = document.getElementById('inner').getBoundingClientRect();\
               return r.left <= {x} && r.right > {x} && r.top <= {y} && r.bottom > {y};\
             }})()"
        ),
        &json!(true),
    );
    // Any painted frame: the page composited with its iframe laid out.
    wait_pixel(page, |_| true);
    let deadline = Instant::now() + EVENT_TIMEOUT;
    let mut attempts = 0;
    loop {
        attempts += 1;
        click(page, x, y);
        match inner_within(
            page,
            document,
            origin,
            &json!({"focused": true}),
            Duration::from_millis(750),
        ) {
            Ok(()) => return,
            Err(state) => assert!(
                Instant::now() < deadline,
                "the click focuses the iframe's input after {attempts} clicks: the iframe \
                 reports {state}"
            ),
        }
    }
}

fn wait_inner(page: &PageHandle, document: DocumentId, origin: &str, want: &Value, what: &str) {
    let deadline = Instant::now() + EVENT_TIMEOUT;
    loop {
        let state = inner_state(page, document, origin);
        if subset_of(want, &state) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: the iframe reports {state}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether every field of `want` is in `actual` with the same value.
fn subset_of(want: &Value, actual: &Value) -> bool {
    match (want, actual) {
        (Value::Object(want), Value::Object(actual)) => want
            .iter()
            .all(|(key, value)| actual.get(key).is_some_and(|a| subset_of(value, a))),
        _ => want == actual,
    }
}

fn key_contract_blink_inserts_once_and_honors_prevent_default(session: &mut Session) {
    use conn_web::host_runtime::{key_down_inputs, key_input};
    use conn_web::{KeyEvent, KeyEventKind};

    let origin = &session.site_a;
    let (page, document) = session.create(&format!("{origin}/persist"));
    wait_value(
        &page,
        document,
        origin,
        "!!document.getElementById('field')",
        &json!(true),
    );
    page.input(InputEvent::Focus { focused: true })
        .expect("focus");
    let run = |source| value(&page, document, origin, &main_world(), source);
    run("window.downs = 0; window.edits = 0;
         const field = document.getElementById('field');
         field.onkeydown = e => { if (++downs === 2) e.preventDefault(); };
         field.oninput = () => ++edits;
         field.focus(); 1");
    for (code, text) in [(65, "a"), (66, "b"), (49, "!"), (50, "€"), (69, "😀")] {
        let down = KeyEvent {
            kind: KeyEventKind::RawKeyDown,
            windows_key_code: code,
            modifiers: conn_web::Modifiers {
                shift: text == "!",
                alt: text == "€",
                ..Default::default()
            },
            ..Default::default()
        };
        let up = key_input(&KeyEvent {
            kind: KeyEventKind::KeyUp,
            ..down
        });
        for event in key_down_inputs(&down, Some(text)).chain([up]) {
            page.input(event).expect("key");
        }
    }
    page.input(ime("日")).expect("commit");
    page.freeze_and_seal_input(EVENT_TIMEOUT)
        .expect("input delivered");
    page.unfreeze();
    assert_eq!(
        run("[downs, edits, document.getElementById('field').value]"),
        json!([5, 5, "a!€😀日"]),
        "Blink must suppress the second keydown and insert each other character and IME commit once"
    );
}

fn key(page: &PageHandle, character: char) {
    let code = u32::from(character.to_ascii_uppercase());
    for phase in [KeyPhase::Down, KeyPhase::Char, KeyPhase::Up] {
        page.input(InputEvent::Key {
            phase,
            key_code: code,
            text: (phase == KeyPhase::Char).then(|| character.to_string()),
            modifiers: Modifiers::default(),
        })
        .expect("key");
    }
}

fn ime(text: &str) -> InputEvent {
    InputEvent::ImeCommit { text: text.into() }
}

/// (42) `SealInput` fences everything before it: a direct `Input.*` CDP command at `through`
/// 0, sequenced CDP keys and `ImeCommit` text, an edit command, pointer input, and a focused
/// cross-process iframe in its own renderer. Promotion revokes the outgoing controller without a
/// synthetic blur or focus, and replayed input applies exactly once across a successor's crash.
fn an_input_seal_fences_cdp_keys_ime_edits_and_a_focused_oopif(session: &mut Session) {
    let origin = session.site_a.clone();

    // (a) A direct CDP input command in flight, nothing sequenced: the seal answers after it.
    let (fresh, _) = session.create(&format!("{origin}/persist"));
    let fresh_id = fresh.id();
    let epoch = fresh.epoch().expect("epoch");
    let cdp_request = RequestId(4200);
    let seal_request = RequestId(4201);
    session
        .proxy
        .send(&ClientToHost::Cdp(conn_web_proto::CdpRequest {
            request: cdp_request,
            page: fresh_id,
            epoch,
            method: "Input.insertText".into(),
            params: json!({"text": "z"}),
        }))
        .expect("cdp");
    session
        .proxy
        .send(&ClientToHost::SealInput {
            request: seal_request,
            page: fresh_id,
            epoch,
            through: conn_web_proto::InputSeq(0),
        })
        .expect("seal");
    let mut order = Vec::new();
    wait_event_in(&session.proxy, "the direct CDP seal", |event| {
        match event {
            HostToClient::CdpResult { request, .. } if *request == cdp_request => {
                order.push("cdp");
            }
            HostToClient::InputSealed { request, .. } if *request == seal_request => {
                order.push("sealed");
                return Some(());
            }
            HostToClient::Rejected {
                request: Some(r), ..
            } if *r == seal_request => panic!("the seal failed: {event:?}"),
            _ => {}
        }
        None
    });
    assert_eq!(order, ["cdp", "sealed"], "the CDP reply drains first");
    fresh
        .input(InputEvent::Focus { focused: true })
        .expect("the proxy still sends; the host refuses it");
    wait_event_in(
        &session.proxy,
        "a sealed epoch's input refusal",
        |event| match event {
            HostToClient::InputRejected {
                page,
                reason: RejectReason::InputSealed,
                ..
            } if *page == fresh_id => Some(()),
            _ => None,
        },
    );
    drop(fresh);

    // (b) Keys, IME text and an edit command into a focused cross-process iframe.
    let url = format!("{origin}/seal");
    let (mut page, document) = session.create(&url);
    let id = page.id();
    wait_inner(
        &page,
        document,
        &origin,
        &json!({"value": ""}),
        "the iframe loads",
    );
    focus_inner_by_click(&mut page, document, &origin, 100.0, 160.0);
    key(&page, 'a');
    key(&page, 'b');
    page.input(ime("cd")).expect("ime");
    page.execute_edit_command(EditCommand::SelectAll)
        .expect("select all");
    let through = page
        .freeze_and_seal_input(EVENT_TIMEOUT)
        .expect("freeze and seal");
    assert!(through.0 >= 9, "every input acknowledged: {through:?}");
    // Everything before the seal reached the iframe's renderer; the report lags by one tick.
    wait_inner(
        &page,
        document,
        &origin,
        &json!({"value": "abcd", "start": 0, "end": 4, "focused": true}),
        "the sealed input",
    );
    assert!(
        matches!(page.input(ime("late")), Err(ProxyError::InputFrozen)),
        "frozen after the seal"
    );

    // A successor takes over: the outgoing controller is revoked, and nothing blurs the frame.
    let successor = connect(&session.dir);
    successor.set_read_only(true).expect("read-only");
    let watched = successor.attach(id, Role::Observer).expect("observe");
    successor.set_read_only(false).expect("commit");
    let epoch = watched.promote_to_controller().expect("promote");
    wait_event_in(
        &session.proxy,
        "the outgoing controller's revocation",
        |event| match event {
            HostToClient::ControlRevoked { page: p, epoch: e } if *p == id && *e == epoch => {
                Some(())
            }
            _ => None,
        },
    );
    let barrier = hook(&watched, "ConnHost.inputBarrier");
    let last = &barrier["last"];
    assert_eq!(last["outcome"], json!("ok"), "{barrier}");
    let fenced = last["fenced_frames"].as_array().map_or(0, Vec::len);
    assert!(
        fenced >= 2,
        "the main frame and the focused cross-process iframe were fenced: {barrier}"
    );
    assert_eq!(
        barrier["unfenced_frames"],
        json!(0),
        "nothing left unfenced"
    );
    assert_eq!(
        barrier["inflight_inputs"],
        json!(0),
        "every CDP input answered"
    );
    wait_inner(
        &watched,
        document,
        &origin,
        &json!({"focused": true}),
        "the iframe keeps focus across the promotion",
    );

    // Replays apply once each, even when the first successor crashes part way.
    let replay = |seq| conn_web_proto::ReplayId {
        handover_nonce: 0x5ea1,
        seq,
    };
    watched.replay_input(ime("e"), replay(1)).expect("replay");
    watched.replay_input(ime("f"), replay(2)).expect("replay");
    wait_inner(
        &watched,
        document,
        &origin,
        &json!({"value": "ef"}),
        "two replays",
    );
    successor.disconnect();
    let third = connect(&session.dir);
    let resumed = third.attach(id, Role::Controller).expect("take over");
    for (seq, text) in [(1, "e"), (2, "f"), (3, "g")] {
        resumed
            .replay_input(ime(text), replay(seq))
            .expect("replay");
    }
    let last_seq = resumed.replay_input(ime("h"), replay(4)).expect("replay");
    wait_event_in(
        &third,
        "the last replay's acknowledgement",
        |event| match event {
            HostToClient::InputAck { page: p, seq } if *p == id && *seq == last_seq => Some(()),
            _ => None,
        },
    );
    wait_inner(
        &resumed,
        document,
        &origin,
        &json!({"value": "efgh"}),
        "each replay applied exactly once",
    );
    resumed.finalize_handover_replay(0x5ea1).expect("finalize");
    resumed.replay_input(ime("e"), replay(1)).expect("replay");
    wait_inner(
        &resumed,
        document,
        &origin,
        &json!({"value": "efghe"}),
        "a finalized handover deduplicates nothing",
    );
    drop(page);
    resumed.close().expect("close");
}
