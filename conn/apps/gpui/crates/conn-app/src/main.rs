//! Conn native desktop application entry point (GPUI).

pub(crate) use conn_ui::a11y;
mod app;
#[cfg(feature = "automation")]
mod automation;
#[cfg(all(target_os = "macos", feature = "badge-bench"))]
mod badge_bench;
mod colour_space;
mod commander_transition;
pub(crate) use conn_client::commands;
mod drafts;
pub(crate) use conn_panel_files::editor_settings;
pub(crate) use conn_ui::file_icons;
mod fixture;
pub(crate) use conn_assets::fonts;
mod handover;
mod header;
pub(crate) use conn_ui::icons;
mod live;
mod menus;
mod orbit_documents;
mod orbit_sync;
pub(crate) use conn_panel_browser::orbit_tasks;
#[cfg(test)]
mod overlay_guard_tests;
mod palette;
mod panic_log;
pub(crate) mod pr_link;
pub(crate) use conn_panel_browser::preview_host;
#[cfg(any(test, feature = "badge-bench"))]
mod render_stats;
pub(crate) use conn_panel_browser::runtime_warmup;
mod reload_prefs;
mod session_state;
pub(crate) use conn_settings_ui as settings;
mod shell;
mod sidebar;
mod stderr_log;
pub(crate) use conn_assets::superhero;
pub(crate) use conn_panel_terminal::settings as terminal_settings;
mod theme;
mod theme_boot;
mod turning;
#[cfg(test)]
mod ui_tests;
mod update_check;
mod vibrancy;

use std::sync::Arc;
use std::time::Duration;

use app::ConnApp;
use futures::AsyncReadExt as _;
use futures::future::BoxFuture;
use gpui_kit::http_client::{
    AsyncBody, HttpClient, Inner as AsyncBodyInner, RedirectPolicy, RequestTimeout, Url, anyhow,
    http,
};
use gpui_kit::{
    AppContext as _, TitlebarOptions, WindowBackgroundAppearance, WindowOptions, point, px, size,
};

/// Default request timeout for GPUI asset fetches (avatars, remote images).
const HTTP_CLIENT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_CLIENT_USER_AGENT: &str = "conn-gpui/0.1";

/// Minimal GPUI [`HttpClient`] backed by the workspace `reqwest` client on [`live::RT`].
///
/// GPUI's background executor is not a Tokio runtime, so every `reqwest` call executes inside
/// `live::RT` and resolves back into GPUI's future cleanly.
#[derive(Debug)]
struct ReqwestHttpClient {
    follow_client: reqwest::Client,
    no_redirect_client: reqwest::Client,
    user_agent: http::HeaderValue,
}

impl ReqwestHttpClient {
    fn new() -> Result<Self, reqwest::Error> {
        let follow_client = reqwest::Client::builder()
            .user_agent(HTTP_CLIENT_USER_AGENT)
            .timeout(HTTP_CLIENT_TIMEOUT)
            .build()?;
        let no_redirect_client = reqwest::Client::builder()
            .user_agent(HTTP_CLIENT_USER_AGENT)
            .timeout(HTTP_CLIENT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            follow_client,
            no_redirect_client,
            user_agent: http::HeaderValue::from_static(HTTP_CLIENT_USER_AGENT),
        })
    }
}

impl HttpClient for ReqwestHttpClient {
    fn user_agent(&self) -> Option<&http::HeaderValue> {
        Some(&self.user_agent)
    }

    fn proxy(&self) -> Option<&Url> {
        None
    }

    fn send(
        &self,
        req: http::Request<AsyncBody>,
    ) -> BoxFuture<'static, gpui_kit::http_client::Result<http::Response<AsyncBody>>> {
        let (parts, mut body) = req.into_parts();
        let redirect_policy = parts
            .extensions
            .get::<RedirectPolicy>()
            .cloned()
            .unwrap_or_default();
        let request_timeout = parts.extensions.get::<RequestTimeout>().copied();
        let client = match redirect_policy {
            RedirectPolicy::NoFollow => self.no_redirect_client.clone(),
            RedirectPolicy::FollowLimit(_) | RedirectPolicy::FollowAll => {
                self.follow_client.clone()
            }
        };

        Box::pin(async move {
            let body_bytes = if matches!(body.0, AsyncBodyInner::Empty) {
                Vec::new()
            } else {
                let mut buf = Vec::new();
                body.read_to_end(&mut buf).await?;
                buf
            };

            let method = reqwest::Method::from_bytes(parts.method.as_str().as_bytes())
                .map_err(|err| anyhow!("invalid HTTP method: {err}"))?;
            let uri = parts.uri.to_string();
            let headers = parts.headers;

            let task = live::RT.spawn(async move {
                let mut builder = client.request(method, uri);
                for (name, value) in &headers {
                    builder = builder.header(name.as_str(), value.as_bytes());
                }
                if let Some(RequestTimeout(timeout)) = request_timeout {
                    builder = builder.timeout(timeout);
                }
                if !body_bytes.is_empty() {
                    builder = builder.body(body_bytes);
                }

                let response = builder.send().await?;
                let status = response.status().as_u16();
                let resp_headers = response.headers().clone();
                let resp_bytes = response.bytes().await?;
                Ok::<_, reqwest::Error>((status, resp_headers, resp_bytes))
            });

            let (status, resp_headers, resp_bytes) = task
                .await
                .map_err(|err| anyhow!("HTTP task join error: {err}"))?
                .map_err(|err| anyhow!("HTTP request failed: {err}"))?;

            let mut response_builder = http::Response::builder().status(status);
            for (name, value) in &resp_headers {
                if let (Ok(h_name), Ok(h_val)) = (
                    http::header::HeaderName::from_bytes(name.as_str().as_bytes()),
                    http::header::HeaderValue::from_bytes(value.as_bytes()),
                ) {
                    response_builder = response_builder.header(h_name, h_val);
                }
            }
            response_builder
                .body(AsyncBody::from(resp_bytes.to_vec()))
                .map_err(|err| anyhow!("failed to build HTTP response: {err}"))
        })
    }
}

/// Default window size matching a comfortable Conn desktop workspace.
const DEFAULT_WINDOW_WIDTH_PX: f32 = 1440.0;
const DEFAULT_WINDOW_HEIGHT_PX: f32 = 900.0;
/// Minimum usable window size.
const MIN_WINDOW_WIDTH_PX: f32 = 760.0;
const MIN_WINDOW_HEIGHT_PX: f32 = 480.0;

/// macOS traffic-light position matching `apps/desktop/src/window/DesktopWindow.ts`:
/// - `x = 16.0` (Conn's `setWindowButtonPosition({ x: 16, ... })`).
/// - `y = 15.0` (`MACOS_SHELL_HEADER_HEIGHT (44) / 2 - MACOS_WINDOW_BUTTON_RADIUS (7) = 15`).
///
/// In `gpui-pre-macos`, `titlebar_container` height is set to
/// `button_height (14) + 2 * y (30) = 44px`, placing the buttons' vertical center
/// at `y + button_height / 2 = 22px` — centered on the 44px glass header.
const MACOS_TRAFFIC_LIGHT_X_PX: f32 = 16.0;
const MACOS_TRAFFIC_LIGHT_Y_PX: f32 = 15.0;

mod chat;

mod panels;

fn main() {
    // Commander links no Chromium: web pages live in the persistent CEF host
    // (`runtime_warmup`), so there is no malloc-zone setup or helper dispatch here.
    stderr_log::install();
    panic_log::install();
    // An update handover's new copy tells the outgoing app it started (`handover.rs`).
    handover::announce_start();
    // Whether each attach kept, skipped or replaced the running CEF host, and why.
    conn_web::host_client::attach::set_attach_observer(Some(|note| handover::note(note)));
    // The CEF host's own lifecycle log, and a note in `handover.log` whenever a host session ends.
    handover::install_cef_host_diagnostics();
    // The panel service's own lifecycle log, and a note in `handover.log` whenever Commander
    // loses its connection to the service.
    handover::install_panel_service_diagnostics();
    let guest = handover::incoming();
    if guest.is_some() {
        if let Some(ms) = ms_since_process_start() {
            handover::note(format_args!("main_enter since_birth_ms={ms}"));
        }
        // Before the window opens: GPUI draws once while opening it, and a surface that starts
        // Chromium then must wait for the old process to exit.
        runtime_warmup::hold();
    }
    // Capture the canonical `.app` install path and launch-time commit SHA once at startup,
    // before Orbit's silent `macos.app_install` swap can rename the running bundle on disk.
    let running_bundle = update_check::RunningBundle::detect_at_launch();
    if guest.is_none() {
        // Before any state is read: a Commander from before the rename writes the same files.
        commander_transition::own_the_state();
    }
    if conn_client::perf::enabled()
        && let Some(started) = process_start_epoch_ms()
    {
        conn_client::perf::set_process_start(started);
    }
    if update_check::answers_only_development_links() {
        conn_desktop::control::copy_development_links();
    }
    let (url_tx, url_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    for arg in std::env::args().skip(1) {
        if conn_desktop::control::parse_deep_link(&arg).is_some() {
            let _ = url_tx.send(arg);
        }
    }

    let mut application = gpui_kit::application().with_assets(superhero::AppAssets);
    // The turning-glyph bench runs as an accessory app: no Dock icon; only its `focused` phase activates it.
    #[cfg(all(target_os = "macos", feature = "badge-bench"))]
    if badge_bench::requested().is_some() {
        application = application.with_windowing(gpui_kit::WindowingRequest::Headless);
    }
    // A pre-warmed new copy starts as an accessory app: its policy is set before the run loop
    // (GPUI applies an accessory policy ahead of `did_finish_launching`), so no Dock icon ever
    // shows and it never becomes active. GO promotes it to a regular app (`handover_flow.rs`).
    if guest.is_some_and(|incoming| incoming.prewarm) {
        application = application.with_windowing(gpui_kit::WindowingRequest::Headless);
    }
    application.on_open_urls(move |urls| {
        for url in urls {
            let _ = url_tx.send(url);
        }
    });
    match ReqwestHttpClient::new() {
        Ok(http_client) => {
            application = application.with_http_client(Arc::new(http_client));
        }
        Err(error) => {
            eprintln!("conn-app: could not initialize HTTP client for remote assets: {error}");
        }
    }
    application.run(move |cx| {
        gpui_kit::init(cx);
        fonts::register(cx);
        editor_settings::init(cx);
        colour_space::install(cx);
        vibrancy::install(cx);
        // The saved theme, read before the window opens so the first frame already uses it
        // (the Orbit profile arrives later, over the network).
        let boot = theme_boot::BootTheme::load();
        let (theme, tokens) = theme_boot::startup_theme(
            &boot,
            live::theme_from_env().as_deref(),
            vibrancy::system_appearance(),
        );
        theme::apply_kit_theme(&tokens, cx);
        vibrancy::sync_appearance(tokens.appearance);
        #[cfg(all(target_os = "macos", feature = "badge-bench"))]
        if let Some(turning) = badge_bench::requested() {
            app::register_keybindings(cx);
            badge_bench::run(turning, theme.id, tokens, cx);
            return;
        }
        let session = session_state::SessionState::load();
        app::register_keybindings(cx);
        terminal_settings::init(cx);
        menus::install(cx);
        app::start_frame_log(cx);

        // `CONN_GPUI_WINDOW=x,y,width,height` (points, top-left origin) places the window
        // exactly, so captures line up with a reference app at the same frame. Otherwise restore
        // the last saved window bounds (clamped against currently attached displays).
        let (window_bounds, display_id) = session_state::resolve_startup_window_bounds(
            live::window_from_env(),
            session.window.as_ref(),
            DEFAULT_WINDOW_WIDTH_PX,
            DEFAULT_WINDOW_HEIGHT_PX,
            MIN_WINDOW_WIDTH_PX,
            MIN_WINDOW_HEIGHT_PX,
            cx,
        );

        let window_opening = std::time::Instant::now();
        #[expect(
            clippy::expect_used,
            reason = "with no main window there is no desktop app to run"
        )]
        let (window, app) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(window_bounds),
                display_id,
                titlebar: Some(TitlebarOptions {
                    title: Some("Conn".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(
                        px(MACOS_TRAFFIC_LIGHT_X_PX),
                        px(MACOS_TRAFFIC_LIGHT_Y_PX),
                    )),
                }),
                // Transparent: `vibrancy.rs` adds Conn's untouched under-window material behind it.
                window_background: WindowBackgroundAppearance::Transparent,
                app_owns_titlebar_drag: true,
                window_min_size: Some(size(px(MIN_WINDOW_WIDTH_PX), px(MIN_WINDOW_HEIGHT_PX))),
                app_id: Some("conn".into()),
                // A handover guest renders behind the outgoing window and never takes focus.
                show: guest.is_none(),
                focus: guest.is_none(),
                ..Default::default()
            },
            cx,
            move |window, cx| {
                if let Some(incoming) = guest {
                    handover::conceal(window, incoming.frame, incoming.below);
                }
                cx.new(|cx| {
                    ConnApp::new_with_boot_state(
                        theme.id,
                        tokens,
                        boot,
                        session,
                        running_bundle,
                        // Launch never connects on its own: Orbit targets wait for the Hub.
                        None,
                        window,
                        cx,
                    )
                })
            },
        )
        .expect("failed to open Conn main window");
        let window_open = window_opening.elapsed();
        if guest.is_none() {
            // Become the active app with the window in front, as a launched app should.
            cx.activate(true);
            // Window creation and its first draw never wait for Chromium.
            runtime_warmup::start_exclusive(cx, handover::exclusive);
        }
        window
            .update(cx, |_, window, cx| {
                menus::install_main_window(window, cx);
                if guest.is_none() {
                    window.activate_window();
                }
            })
            .ok();
        let (control_tx, control_rx) =
            tokio::sync::mpsc::unbounded_channel::<conn_desktop::control::IncomingControlRequest>();
        // The outgoing app still serves the control socket; a guest starts it at takeover.
        let (control_server, deferred_control) = if guest.is_some() {
            let start: app::DeferredControl =
                Box::new(move || start_desktop_control_socket(control_tx));
            (None, Some(start))
        } else {
            (start_desktop_control_socket(control_tx), None)
        };
        app.update(cx, |app, cx| {
            app.attach_activation_channels(url_rx, control_rx, control_server, window, cx);
        });
        if let Some(deferred_control) = deferred_control {
            window
                .update(cx, |_, window, cx| {
                    app.update(cx, |app, cx| {
                        app.begin_quiet_guest(window_open, deferred_control, window, cx);
                    });
                })
                .ok();
        }
        #[cfg(feature = "automation")]
        automation::serve(&app, window, cx);
        #[cfg(not(feature = "automation"))]
        let _ = (window, app);
    });
}

fn start_desktop_control_socket(
    tx: tokio::sync::mpsc::UnboundedSender<conn_desktop::control::IncomingControlRequest>,
) -> Option<conn_desktop::control::ControlServerHandle> {
    if std::env::var_os("CONN_GPUI_DISABLE_CONTROL_SOCKET").is_some() {
        return None;
    }
    let state_dir = std::env::var_os("CONN_GPUI_CONTROL_STATE_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os("HOME")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            home.join(".t3").join("userdata")
        });
    let uid = nix_uid();
    let address = conn_desktop::control::resolve_control_socket_address(
        &state_dir,
        &std::env::temp_dir(),
        uid,
    );
    let _guard = live::RT.enter();
    match conn_desktop::control::start_control_server(&address, tx) {
        Ok(handle) => {
            eprintln!(
                "conn-app: control socket listening at {}",
                handle.address().display()
            );
            Some(handle)
        }
        Err(err) => {
            eprintln!("conn-app: could not start desktop control socket: {err}");
            None
        }
    }
}

#[cfg(unix)]
fn nix_uid() -> Option<u32> {
    // SAFETY: `libc::getuid` is an always-safe POSIX syscall returning the process's real UID.
    Some(unsafe { libc::getuid() })
}

/// How long ago this process started, in whole milliseconds (`handover.log`).
fn ms_since_process_start() -> Option<u64> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs_f64()
        * 1000.0;
    let since = now - process_start_epoch_ms()?;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a finite, non-negative span of milliseconds well under u64::MAX"
    )]
    (since.is_finite() && since >= 0.0).then_some(since as u64)
}

/// When this process started (Unix ms), for the `sync.*` perf lines.
#[cfg(target_os = "macos")]
fn process_start_epoch_ms() -> Option<f64> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
    // SAFETY: `proc_pidinfo` writes at most `size` bytes into `info`, a buffer of that size.
    let written = unsafe {
        libc::proc_pidinfo(
            i32::try_from(std::process::id()).ok()?,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    // SAFETY: `proc_pidinfo` filled the whole struct (checked above).
    let info = unsafe { info.assume_init() };
    #[expect(clippy::cast_precision_loss, reason = "epoch milliseconds fit an f64")]
    Some(info.pbi_start_tvsec as f64 * 1000.0 + info.pbi_start_tvusec as f64 / 1000.0)
}

#[cfg(not(target_os = "macos"))]
fn process_start_epoch_ms() -> Option<f64> {
    None
}

#[cfg(not(unix))]
fn nix_uid() -> Option<u32> {
    None
}

#[cfg(test)]
mod http_client_tests {
    use futures::AsyncReadExt as _;
    use gpui_kit::http_client::{AsyncBody, HttpClient as _};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    use super::ReqwestHttpClient;

    #[test]
    fn reqwest_http_client_fetches_and_follows_redirects() {
        let client = ReqwestHttpClient::new().ok();
        assert!(client.is_some(), "ReqwestHttpClient should construct");
        let Some(client) = client else {
            return;
        };
        assert_eq!(
            client.user_agent().and_then(|v| v.to_str().ok()),
            Some("conn-gpui/0.1"),
            "user agent header should identify conn-gpui"
        );

        let result: gpui_kit::http_client::Result<_> = crate::live::RT.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;

            let server = tokio::spawn(async move {
                for _ in 0..2 {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let mut req_buf = [0_u8; 1024];
                    let n = stream.read(&mut req_buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let response = if req.starts_with("GET /redirect ") {
                        "HTTP/1.1 302 Found\r\nLocation: /avatar.png\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    } else {
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 4\r\nConnection: close\r\n\r\nPNG!"
                    };
                    let _ = stream.write_all(response.as_bytes()).await;
                }
            });

            let url = format!("http://{addr}/redirect");
            let mut resp = client.get(&url, AsyncBody::empty(), true).await?;
            let status = resp.status();
            let mut bytes = Vec::new();
            resp.body_mut().read_to_end(&mut bytes).await?;
            let _ = server.await;
            gpui_kit::http_client::Result::Ok((status, bytes))
        });

        let Ok((status, bytes)) = result else {
            panic!("loopback HTTP GET should succeed: {result:?}");
        };
        assert_eq!(status, 200, "redirect should resolve to 200 OK");
        assert_eq!(bytes, b"PNG!", "response body bytes should round-trip");
    }
}
