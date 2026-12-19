//! Saved requests and the docked debug toolbar follow the registration's bridge grant, for any
//! registered panel: a bridged remote panel gets both at its registered origin, keyed by its
//! registration id; a panel without the grant, or a page at another origin, gets neither. The
//! toolbar's "Open in Database" only hands SQL to the app after a click, and never runs it.

#![expect(
    clippy::expect_used,
    reason = "test fixtures and fake servers fail the test loudly"
)]

use std::cell::RefCell;
use std::collections::HashSet;
use std::io::{Read as _, Write as _};
use std::net::Ipv4Addr;
use std::rc::Rc;

use conn_desktop::orbit::OrbitPanelDescriptor;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{Bounds, Point, WindowBounds, WindowOptions, px, size};

use super::*;
use crate::addons::{API_CLIENT_ADDON_ID, PanelAddon, addon_from_orbit_panel};

const PANEL_ID: &str = "hosted-api";
const PANEL_ORIGIN: &str = "https://hosted-api.example.test";
const PANEL_URL: &str = "https://hosted-api.example.test/app";

fn registration(id: &str, capabilities: &[&str], preview_url: Option<&str>) -> PanelAddon {
    addon_from_orbit_panel(&OrbitPanelDescriptor {
        id: id.to_owned(),
        name: "API".to_owned(),
        icon: None,
        url: PANEL_URL.to_owned(),
        preview_url: preview_url.map(str::to_owned),
        orbit_project: None,
        orbit_project_id: None,
        orbit_instance_id: None,
        needs_project: false,
        platforms: Vec::new(),
        capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
        webmcp: false,
        tools: Vec::new(),
    })
    .expect("profile registration")
}

fn context() -> WebPanelContext {
    WebPanelContext {
        requests_scope: None,
        owner_key: "env:thread".to_owned(),
        environment_id: None,
        thread_id: Some("thread".to_owned()),
        project_id: Some("project".to_owned()),
        workspace_root: None,
        settings: None,
        mcp: WebPanelMcpScope::default(),
    }
}

/// A local HTTP server answering `count` requests with `200 ok`, so `/api/send` stays offline.
fn echo_server(count: usize) -> (u16, std::thread::JoinHandle<()>) {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("bind echo");
    let port = listener.local_addr().expect("echo addr").port();
    let thread = std::thread::spawn(move || {
        for _ in 0..count {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf);
            let reply = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
            let _ = stream.write_all(reply.as_bytes());
            let _ = stream.flush();
        }
    });
    (port, thread)
}

struct DummyCdp;
impl Cdp for DummyCdp {
    fn send(&self, _: &str, _: Value) -> conn_preview_driver::CdpFuture {
        Box::pin(async { Ok(json!({})) })
    }
    fn on_event(&self, _: conn_preview_driver::EventListener) -> conn_preview_driver::Subscription {
        conn_preview_driver::Subscription::new(|| {})
    }
}

fn mount_host(
    cx: &mut gpui_kit::TestAppContext,
    config: WebPanelConfig,
) -> (gpui_kit::AnyWindowHandle, Entity<WebPanelHost>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(DummyCdp),
            loaded: false,
        });
        let theme = conn_theme::theme_by_id("dark-ocean").expect("theme");
        let tokens = conn_theme::Tokens::derive(&theme);
        conn_ui::theme::apply_kit_theme(&tokens, cx);
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Point::default(),
                    size(px(1000.0), px(800.0)),
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| {
                window.activate_window();
                cx.new(|cx| {
                    WebPanelHost::new(
                        config,
                        tokens,
                        context(),
                        conn_ui::chrome::CardClip::default(),
                        window,
                        cx,
                    )
                })
            },
        )
        .expect("window")
    })
}

#[test]
fn requests_and_toolbar_allow_bridged_registered_remote_panel() {
    let addon = registration(PANEL_ID, &[CAPABILITY_API_SEND], None);
    assert!(addon.synced && !addon.bundled, "a hosted registration");
    let mut config = WebPanelConfig::for_addon(&addon);

    // The store is keyed by the canonical registration id, beside the API Client's own file.
    let api_store = std::path::Path::new("/support/conn-gpui/api-requests.json");
    assert_eq!(
        requests_store_for_id(api_store, PANEL_ID).as_deref(),
        Some(std::path::Path::new(
            "/support/conn-gpui/panel-requests/hosted-api.json"
        ))
    );
    assert_eq!(
        requests_store_for_id(api_store, API_CLIENT_ADDON_ID).as_deref(),
        Some(api_store),
        "the API Client keeps its saved requests"
    );
    if let Some(api) = conn_api_client::store::default_store_path() {
        assert_eq!(
            config.requests_store,
            requests_store_for_id(&api, PANEL_ID),
            "the grant gives the panel its own store"
        );
    }

    let dir = tempfile::tempdir().expect("tempdir");
    config.requests_store = Some(dir.path().join("hosted-api.json"));
    let mut bridge_config = config.bridge_config();
    assert_eq!(
        bridge_config.requests_store, config.requests_store,
        "a remote bridged panel keeps its saved requests"
    );
    assert_eq!(bridge_config.requests_origin.as_deref(), Some(PANEL_ORIGIN));
    assert_eq!(
        bridge_config.allowed_origins,
        HashSet::from([PANEL_ORIGIN.to_owned()])
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    bridge_config.api_response_tx = Some(tx);
    let bridge = WebBridge::start_with_config(bridge_config).expect("bridge");
    let scope =
        conn_api_client::store::ApiProjectScope::new("primary", "project", true).expect("scope");
    bridge.set_requests_scope(Some(&scope));
    let (port, echo) = echo_server(1);
    conn_ui::RT.block_on(async {
        let client = reqwest::Client::new();
        let requests = client
            .get(format!("{}/api/requests", bridge.url()))
            .bearer_auth(bridge.token())
            .header("Origin", PANEL_ORIGIN)
            .send()
            .await
            .expect("requests");
        assert_eq!(
            requests.status(),
            200,
            "the registered origin reads its requests"
        );
        let target = format!("http://127.0.0.1:{port}/ping");
        let sent = client
            .post(format!("{}/api/send", bridge.url()))
            .bearer_auth(bridge.token())
            .header("Origin", PANEL_ORIGIN)
            .json(&json!({"method": "GET", "url": target, "headers": [], "body": null}))
            .send()
            .await
            .expect("send");
        assert_eq!(sent.status(), 200);
        let (method, url, response) = rx.try_recv().expect("the toolbar feed gets the response");
        assert_eq!((method.as_str(), url.as_str()), ("GET", target.as_str()));
        assert_eq!(response.status, 200);
    });
    echo.join().expect("echo");
    assert!(
        bridge.begin_requests_close().is_some(),
        "a page that used its saved requests flushes them on close"
    );
}

#[test]
fn requests_and_toolbar_refuse_unbridged_or_wrong_origin_panel() {
    // No bridge grant: no store, no bridge, nothing for the toolbar.
    let unbridged =
        WebPanelConfig::for_addon(&registration(PANEL_ID, &["conn.host.actions"], None));
    assert!(unbridged.requests_store.is_none());
    assert!(!unbridged.needs_bridge());
    assert!(unbridged.bridge_config().requests_store.is_none());

    // The grant, but the page is routed to another origin: the registration grants nothing.
    let rerouted = WebPanelConfig::for_addon(&registration(
        PANEL_ID,
        &[CAPABILITY_API_SEND],
        Some("https://elsewhere.example.test/app"),
    ));
    assert!(rerouted.requests_store.is_none());
    assert!(rerouted.bridge_config().requests_store.is_none());

    // A store handed over without the grant is dropped by the bridge setup.
    let forced = WebPanelConfig {
        requests_store: Some(std::path::PathBuf::from("/tmp/forced.json")),
        orbit_route: None,
        ..unbridged
    };
    assert!(forced.bridge_config().requests_store.is_none());

    // A panel sharing the API Client's display name has its own store, and an id that is not a
    // safe file name gets none.
    let api_store = std::path::Path::new("/support/api-requests.json");
    assert_ne!(
        requests_store_for_id(api_store, "my-api"),
        requests_store_for_id(api_store, API_CLIENT_ADDON_ID)
    );
    for bad in ["", "../api-addon", "api.addon", "API"] {
        assert!(requests_store_for_id(api_store, bad).is_none(), "{bad:?}");
    }

    // A bridged panel refuses a page at another origin, for saved requests and for the feed.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config =
        WebPanelConfig::for_addon(&registration(PANEL_ID, &[CAPABILITY_API_SEND], None));
    config.requests_store = Some(dir.path().join("hosted-api.json"));
    let mut bridge_config = config.bridge_config();
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    bridge_config.api_response_tx = Some(tx);
    let bridge = WebBridge::start_with_config(bridge_config).expect("bridge");
    conn_ui::RT.block_on(async {
        let client = reqwest::Client::new();
        for other in ["https://evil.example.test", "http://127.0.0.1:5173"] {
            let requests = client
                .get(format!("{}/api/requests", bridge.url()))
                .bearer_auth(bridge.token())
                .header("Origin", other)
                .send()
                .await
                .expect("requests");
            assert_eq!(requests.status(), 403, "{other} reads no saved requests");
            let sent = client
                .post(format!("{}/api/send", bridge.url()))
                .bearer_auth(bridge.token())
                .header("Origin", other)
                .json(&json!({"method": "GET", "url": "http://127.0.0.1:9/", "headers": [], "body": null}))
                .send()
                .await
                .expect("send");
            assert_eq!(sent.status(), 403, "{other} sends nothing");
        }
    });
    assert!(rx.try_recv().is_err(), "the toolbar feed got nothing");
    assert!(
        bridge.begin_requests_close().is_none(),
        "no close handshake for a page that never used its saved requests"
    );
}

#[gpui_kit::test]
fn toolbar_follows_the_bridge_grant_on_the_host(cx: &mut gpui_kit::TestAppContext) {
    let dir = tempfile::tempdir().expect("tempdir");
    for (capabilities, bridged) in [(vec![CAPABILITY_API_SEND], true), (vec![], false)] {
        let mut config = WebPanelConfig::for_addon(&registration(PANEL_ID, &capabilities, None));
        config.requests_store = Some(dir.path().join("hosted-api.json"));
        let (_window, host) = mount_host(cx, config);
        let (toolbar, feed) = host.read_with(cx, |host, _| {
            (
                host.laravel_toolbar.is_some(),
                host._api_response_tx.is_some(),
            )
        });
        assert_eq!((toolbar, feed), (bridged, bridged), "bridged: {bridged}");
    }
}

/// Standard base64, enough for a toolbar header in a test.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[gpui_kit::test]
fn toolbar_open_query_requires_explicit_user_click_and_never_autoruns(
    cx: &mut gpui_kit::TestAppContext,
) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config =
        WebPanelConfig::for_addon(&registration(PANEL_ID, &[CAPABILITY_API_SEND], None));
    config.requests_store = Some(dir.path().join("hosted-api.json"));
    let (window, host) = mount_host(cx, config);
    let opened = Rc::new(RefCell::new(Vec::new()));
    let sink = opened.clone();
    cx.update(|cx| {
        cx.subscribe(&host, move |_, event: &WebPanelEvent, _| {
            if let WebPanelEvent::OpenQuery(sql) = event {
                sink.borrow_mut().push(sql.clone());
            }
        })
        .detach();
    });

    // A response with toolbar data and a query arrives through the bridge's feed.
    let data = json!({
        "request_id": "r1",
        "request": { "method": "GET", "uri": "/posts" },
        "response": { "status_code": 200 },
        "queries": {
            "databases": [{ "driver": "mysql", "name": "app" }],
            "queries": [{ "sql": "delete from posts", "duration": 1.0, "bindings": [] }]
        }
    });
    let response = conn_api_client::ApiResponse {
        error: None,
        status: 200,
        status_text: "OK".to_owned(),
        url: format!("{PANEL_ORIGIN}/posts"),
        headers: vec![conn_api_client::ApiHeader::new(
            "x-toolbar",
            base64(data.to_string().as_bytes()),
        )],
        body: String::new(),
        body_encoding: conn_api_client::BodyEncoding::Text,
        size: 0,
        truncated: false,
        duration_ms: 1.0,
    };
    let tx = host.read_with(cx, |host, _| host._api_response_tx.clone().expect("feed"));
    tx.try_send(("GET".to_owned(), format!("{PANEL_ORIGIN}/posts"), response))
        .expect("queued");
    cx.run_until_parked();
    let toolbar = host.read_with(cx, |host, _| host.laravel_toolbar.clone().expect("toolbar"));
    assert!(
        cx.update(|cx| toolbar.read(cx).is_visible()),
        "the bar shows the response"
    );
    let render = |cx: &mut gpui_kit::TestAppContext| {
        cx.update_window(window, |_, window, cx| window.render_frame(cx))
            .expect("render");
    };
    render(cx);
    assert!(
        opened.borrow().is_empty(),
        "receiving and showing a query opens nothing"
    );

    // Opening the Database queries panel is not a request to open one either.
    cx.update_window(window, |_, window, cx| {
        window.click("laravel-toolbar-item-database", cx);
    })
    .expect("open queries");
    render(cx);
    assert!(
        opened.borrow().is_empty(),
        "showing the queries opens nothing"
    );

    // The user's click on "Open in Database" hands the SQL over, once, to be shown, not run:
    // `WebPanelEvent::OpenQuery` carries only the text, and the app populates the editor.
    cx.update_window(window, |_, window, cx| {
        window.click("open-query-0", cx);
    })
    .expect("click");
    cx.run_until_parked();
    assert_eq!(*opened.borrow(), vec!["delete from posts".to_owned()]);
}
