//! [`WebPanelHost`] on the persistent panel service, against the scripted
//! [`AutoService`](crate::panel_session::AutoService): lazy sessions, recovery and continuity,
//! connection and context updates, the race-free close, and replacing only affected views.

#![expect(clippy::panic, reason = "test helpers panic as assertions")]

use super::*;
use crate::isolated_surface::TestPageHost;
use crate::panel_service::{CefHostIncarnation, RuntimeEvent};
use crate::panel_session::{AutoService, PanelSessions};
use conn_desktop::orbit::hub::HUB_URL_VAR;
use conn_panel_service_proto::ServiceToShell;
use gpui_kit::{TestAppContext, WindowOptions};

/// A page whose `flushSavedRequests` acknowledges at once.
struct FlushingCdp;

impl Cdp for FlushingCdp {
    fn send(&self, _: &str, _: Value) -> conn_preview_driver::CdpFuture {
        Box::pin(async { Ok(json!({ "result": { "value": true } })) })
    }

    fn on_event(&self, _: conn_preview_driver::EventListener) -> conn_preview_driver::Subscription {
        conn_preview_driver::Subscription::new(|| {})
    }
}

fn config(id: &str, external: Option<&str>, switch: bool) -> WebPanelConfig {
    WebPanelConfig {
        id: id.to_owned(),
        label: id.to_owned(),
        external_url: external.map(str::to_owned),
        is_preview_route: false,
        static_root: external.is_none().then(|| StaticAddonRoot {
            root_dir: std::path::PathBuf::from(format!("/panels/{id}")),
            entry_rel_path: "dist/index.html".to_owned(),
        }),
        capabilities: if switch {
            vec![CAPABILITY_API_SEND.to_owned()]
        } else {
            Vec::new()
        },
        registered_origins: external
            .and_then(super::super::addons::origin_of_url)
            .into_iter()
            .collect(),
        requests_store: None,
        orbit_route: None,
        identity: AddonIdentity::default(),
    }
}

/// A local static panel its bridge serves.
fn static_panel() -> WebPanelConfig {
    config("notes", None, true)
}

/// A loopback dev panel that gets its credentials in its URL.
fn loopback_panel() -> WebPanelConfig {
    config("dev-panel", Some("http://127.0.0.1:5199/"), true)
}

/// A remote panel that gets its credentials through `setBridge`.
fn remote_panel() -> WebPanelConfig {
    config("orbit", Some("https://orbit-panel.test/app"), true)
}

/// A panel without a bridge.
fn plain_panel() -> WebPanelConfig {
    config("plain", Some("https://plain.test/"), false)
}

fn context(owner: &str) -> WebPanelContext {
    WebPanelContext {
        #[cfg(feature = "panel-api")]
        requests_scope: None,
        owner_key: owner.to_owned(),
        environment_id: Some("env".to_owned()),
        thread_id: Some("thread".to_owned()),
        project_id: None,
        workspace_root: None,
        settings: None,
        mcp: WebPanelMcpScope::default(),
    }
}

fn install(
    cx: &mut TestAppContext,
    service: &Arc<AutoService>,
    ledger: Option<std::path::PathBuf>,
) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        cx.set_global(TestPanelPages {
            make_page: |_| Arc::new(FlushingCdp),
            loaded: false,
        });
        PanelSessions::install(service.clone(), ledger, cx);
    });
}

/// An empty window root.
struct Root;

impl Render for Root {
    fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
        div()
    }
}

fn mount(
    cx: &mut TestAppContext,
    panels: Vec<(WebPanelConfig, WebPanelContext)>,
) -> (gpui_kit::AnyWindowHandle, Vec<Entity<WebPanelHost>>) {
    let handle = cx.update(|cx| {
        let theme = conn_theme::theme_by_id("dark-ocean").unwrap_or_else(|| panic!("theme"));
        let tokens = conn_theme::Tokens::derive(&theme);
        gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| cx.new(|_| Root))
            .map(|(window, _root)| (window, tokens))
            .unwrap_or_else(|err| panic!("window: {err}"))
    });
    let (window, tokens) = handle;
    let hosts = panels
        .into_iter()
        .map(|(config, context)| {
            cx.update_window(window, |_, window, cx| {
                cx.new(|cx| {
                    WebPanelHost::new(
                        config,
                        tokens.clone(),
                        context,
                        conn_ui::chrome::CardClip::default(),
                        window,
                        cx,
                    )
                })
            })
            .unwrap_or_else(|err| panic!("host: {err}"))
        })
        .collect();
    cx.run_until_parked();
    (window, hosts)
}

fn creates(service: &AutoService) -> usize {
    service
        .sent()
        .iter()
        .filter(|command| matches!(command, ShellToService::CreateSession { .. }))
        .count()
}

fn sent_since(service: &AutoService, from: usize) -> Vec<ShellToService> {
    service.sent()[from..].to_vec()
}

fn revoked(commands: &[ShellToService], session: BridgeSessionId) -> Vec<String> {
    commands
        .iter()
        .filter_map(|command| match command {
            ShellToService::RevokeNodes { session_id, reason } if *session_id == session => {
                Some(reason.clone())
            }
            _ => None,
        })
        .collect()
}

#[gpui_kit::test]
fn only_a_panel_that_needs_a_bridge_starts_the_service(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(plain_panel(), context("env:a"))]);
    assert_eq!(
        service.requests(),
        0,
        "a panel without a bridge starts nothing"
    );
    assert_eq!(creates(&service), 0);
    hosts[0].read_with(cx, |host, _| {
        assert_eq!(host.session_id(), None);
        assert_eq!(host.views_for_test(), 1, "its page is made at once");
    });

    let (_window, bridged) = mount(cx, vec![(static_panel(), context("env:a"))]);
    assert_eq!(
        service.requests(),
        1,
        "a bridged panel starts the service once"
    );
    assert_eq!(creates(&service), 1);
    bridged[0].read_with(cx, |host, _| {
        let session = host.session_id().unwrap_or_else(|| panic!("a session"));
        let (url, token) = host.bridge_for_test().unwrap_or_else(|| panic!("bridge"));
        assert_eq!(
            host.views_for_test(),
            2,
            "a view for the session, replacing none"
        );
        assert!(
            host.target_url
                .starts_with(&format!("{url}/panels/notes/dist/index.html"))
        );
        assert!(host.target_url.contains(&format!("token={token}")));
        assert!(session.0 > 0);
    });
    // The session records who owns it and what its host fits.
    let config = bridged[0].read_with(cx, |host, cx| host.session_config_for_test(cx));
    assert_eq!(
        config.owner_panel_key.as_deref(),
        Some("env:a\u{1f}notes"),
        "the owner key"
    );
    assert!(config.host_compat_fingerprint.is_some());
    assert!(config.webmcp_invocation_key.is_some());
}

#[gpui_kit::test]
fn every_bridge_path_gets_its_credentials_from_the_session(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(
        cx,
        vec![
            (static_panel(), context("env:a")),
            (loopback_panel(), context("env:a")),
            (remote_panel(), context("env:a")),
        ],
    );
    let read = |host: &Entity<WebPanelHost>, cx: &mut TestAppContext| {
        host.read_with(cx, |host, _| {
            (
                host.target_url.clone(),
                host.attach_bridge_credentials,
                host.bridge_for_test(),
            )
        })
    };
    let (static_url, _, static_bridge) = read(&hosts[0], cx);
    let (_, token) = static_bridge.unwrap_or_else(|| panic!("static bridge"));
    assert!(
        static_url.contains(&format!("token={token}")),
        "{static_url}"
    );
    let (loopback_url, loopback_creds, loopback_bridge) = read(&hosts[1], cx);
    let (_, token) = loopback_bridge.unwrap_or_else(|| panic!("loopback bridge"));
    assert!(loopback_creds);
    assert!(loopback_url.starts_with("http://127.0.0.1:5199/"));
    assert!(
        loopback_url.contains(&format!("token={token}")),
        "query credentials"
    );
    let (remote_url, remote_creds, remote_bridge) = read(&hosts[2], cx);
    assert!(remote_bridge.is_some());
    assert!(remote_creds, "setBridge after load");
    assert_eq!(
        remote_url, "https://orbit-panel.test/app",
        "a clean remote URL"
    );
}

/// What [`HUB_URL_VAR`] was called. Nothing reads it.
const FORMER_HUB_URL_VAR: &str = "ORBIT_GATEWAY_URL";

/// A page learns another Hub from `ORBIT_HUB_URL` alone, in its first address or document-start call and in every later
/// `setBridge`. The setting's former name tells it nothing, so its requests go to the default Hub.
#[gpui_kit::test]
fn a_page_learns_its_hub_only_from_the_current_setting(cx: &mut TestAppContext) {
    let (current, former) = (HUB_URL_VAR, FORMER_HUB_URL_VAR);
    let old = "https://old-hub.example.com";
    let new = "https://hub.example.com";
    for (env, expected) in [
        (vec![], None),
        (vec![(former, old)], None),
        (vec![(former, old), (current, "ftp://x")], None),
        (vec![(former, old), (current, new)], Some(new)),
        (vec![(current, new)], Some(new)),
    ] {
        HUB_ENV_FOR_TEST.set(env.iter().copied().collect());
        let service = AutoService::new();
        install(cx, &service, None);
        let (_window, hosts) = mount(
            cx,
            vec![
                (loopback_panel(), context("env:a")),
                (remote_panel(), context("env:a")),
            ],
        );
        let told = |text: &str, what: &str| {
            assert!(!text.contains("old-hub"), "{what} for {env:?}: {text}");
            assert_eq!(
                text.contains("hub.example.com"),
                expected.is_some(),
                "{what} for {env:?}: {text}"
            );
        };
        hosts[0].read_with(cx, |host, _| {
            assert!(host.target_url.contains("token="), "{}", host.target_url);
            told(&host.target_url, "the loopback address");
            let delivery = host
                .bridge_delivery(&host.target_url)
                .unwrap_or_else(|| panic!("a loopback delivery"));
            told(&delivery, "the loopback setBridge");
        });
        hosts[1].read_with(cx, |host, _| {
            let plan = WebPanelHost::plan_view(&host.config, host.session.as_ref());
            let first = build_document_start_bridge_js("https://orbit-panel.test", &plan)
                .unwrap_or_else(|| panic!("a document-start call"));
            told(&first, "the document-start setBridge");
            let delivery = host
                .bridge_delivery("https://orbit-panel.test/app")
                .unwrap_or_else(|| panic!("a remote delivery"));
            told(&delivery, "the remote setBridge");
        });
    }
}

#[gpui_kit::test]
fn a_reboot_replaces_only_bridge_backed_views(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(
        cx,
        vec![
            (static_panel(), context("env:a")),
            (loopback_panel(), context("env:a")),
            (remote_panel(), context("env:a")),
            (plain_panel(), context("env:a")),
        ],
    );
    let before: Vec<(Option<BridgeSessionId>, usize)> = hosts
        .iter()
        .map(|host| host.read_with(cx, |host, _| (host.session_id(), host.views_for_test())))
        .collect();
    let created_before = creates(&service);
    // The service died (or the machine rebooted it away).
    service.inject(&RuntimeEvent::Lost);
    cx.run_until_parked();
    assert_eq!(
        creates(&service),
        created_before + 3,
        "each bridge-backed panel asked the new service for a session"
    );
    for (index, host) in hosts.iter().enumerate() {
        let (session, views, owner) = host.read_with(cx, |host, _| {
            (
                host.session_id(),
                host.views_for_test(),
                host.owner_panel_key.clone(),
            )
        });
        if index < 3 {
            // A fresh service numbers its sessions from 1 again, so the id itself may repeat:
            // the session is new when the new service holds it for this panel.
            let session = session.unwrap_or_else(|| panic!("panel {index} has a new session"));
            let held = service
                .session(session)
                .unwrap_or_else(|| panic!("panel {index}: the new service holds its session"));
            assert_eq!(
                held.config.owner_panel_key,
                Some(owner),
                "panel {index}: the session is its own"
            );
            assert_eq!(views, before[index].1 + 1, "panel {index}: one new view");
        } else {
            assert_eq!(session, None);
            assert_eq!(views, before[index].1, "the plain panel is untouched");
        }
    }
    assert_eq!(service.requests(), 2, "the service started again once");
}

#[gpui_kit::test]
fn a_session_the_service_ends_replaces_only_its_own_view(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(
        cx,
        vec![
            (static_panel(), context("env:a")),
            (remote_panel(), context("env:a")),
        ],
    );
    let gone = hosts[0]
        .read_with(cx, |host, _| host.session_id())
        .unwrap_or_else(|| panic!("session"));
    let kept = hosts[1].read_with(cx, |host, _| (host.session_id(), host.views_for_test()));
    service.inject(&RuntimeEvent::Message(
        ServiceToShell::SessionClosed {
            request_id: None,
            session_id: gone,
            reason: conn_panel_service_proto::CloseReason::Expired,
        },
        service.reply_handle(),
    ));
    cx.run_until_parked();
    assert_ne!(
        hosts[0].read_with(cx, |host, _| host.session_id()),
        Some(gone)
    );
    assert_eq!(
        hosts[1].read_with(cx, |host, _| (host.session_id(), host.views_for_test())),
        kept,
        "another panel keeps its session and view"
    );
}

/// Panels one above the other, each 300px high.
#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
struct Stack(Vec<Entity<WebPanelHost>>);

#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
impl Render for Stack {
    fn render(&mut self, _: &mut Window, _: &mut Context<'_, Self>) -> impl IntoElement {
        div().size_full().children(
            self.0
                .iter()
                .map(|host| div().w_full().h(gpui_kit::px(300.0)).child(host.clone())),
        )
    }
}

/// The API panel docks its toolbar with the panel bars' controls, under what its page keeps of
/// the panel. Another panel with the same bridge has the bar it had.
#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
#[gpui_kit::test]
fn only_the_api_panel_docks_its_toolbar(cx: &mut TestAppContext) {
    use super::super::addons;
    use conn_panel_service_proto::{ApiHeader, ApiResponse, BodyEncoding};
    use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
    let service = AutoService::new();
    install(cx, &service, None);
    // Two registrations: the API Client, and a panel of its own that is called `api`.
    let row = |id: &str| {
        json!({"id": id, "driver": "orbit", "url": format!("https://{id}.orbit.test/"),
               "capabilities": ["api.send"]})
    };
    let mounted = |rows: Value| {
        let section =
            conn_desktop::orbit::parse_profile_panels(&json!({"schema": 2, "items": rows}))
                .unwrap_or_else(|| panic!("a profile"));
        let addons = addons::load_profile_addons(Some(&section), &section.orbit_descriptors());
        // What a reference to the old id `api` reaches.
        let panel = addons::find_addon(addons::LEGACY_API_PANEL_ID, &addons);
        let panel = panel.unwrap_or_else(|| panic!("a panel"));
        WebPanelConfig::for_addon(panel)
    };
    let temp = tempfile::tempdir().unwrap_or_else(|err| panic!("a folder: {err}"));
    let _user = addons::set_test_panels_dir(temp.path().to_path_buf());
    let client = mounted(json!([row(addons::API_CLIENT_ADDON_ID)]));
    let other = mounted(json!([row(addons::API_CLIENT_ADDON_ID), row("api")]));
    assert_eq!(client.id, addons::API_CLIENT_ADDON_ID, "the alias");
    assert_eq!(other.id, "api", "claimed by its own registration");
    let (_window, hosts) = mount(
        cx,
        vec![
            (client, context("env:a")),
            (other, context("env:a")),
            (plain_panel(), context("env:a")),
        ],
    );
    let stacked = hosts.clone();
    let window = cx.update(|cx| {
        gpui_kit::open_window(WindowOptions::default(), cx, |_, cx| {
            cx.new(|_| Stack(stacked))
        })
        .unwrap_or_else(|err| panic!("window: {err}"))
        .0
    });
    let bars = |cx: &mut TestAppContext| {
        cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            window
                .find_all_by_label("Laravel toolbar")
                .iter()
                .map(|bar| {
                    let bounds = bar.bounds();
                    (f32::from(bounds.top()), f32::from(bounds.bottom()))
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_else(|err| panic!("frame: {err}"))
    };
    assert_eq!(bars(cx), [], "nothing before a response has data");
    for host in &hosts {
        let response = ApiResponse {
            error: None,
            status: 200,
            status_text: "OK".to_owned(),
            url: "https://app.test/posts".to_owned(),
            headers: vec![ApiHeader {
                name: "x-toolbar".to_owned(),
                value: "eyJyZXF1ZXN0X2lkIjoicjEiLCJwcm9maWxlciI6e30sInJlcXVlc3QiOnsibWV0aG9kIjoiR0VUIiwidXJpIjoiL3Bvc3RzIiwicm91dGVfbmFtZSI6InBvc3RzLmluZGV4In0sInJlc3BvbnNlIjp7InN0YXR1c19jb2RlIjoyMDB9fQ==".to_owned(),
            }],
            body: String::new(),
            body_encoding: BodyEncoding::Text,
            size: 0,
            truncated: false,
            duration_ms: 1.0,
        };
        host.update(cx, |host, cx| {
            host.api_response_observed(
                "GET".to_owned(),
                "https://app.test/posts".to_owned(),
                response,
                cx,
            );
        });
    }
    assert_eq!(bars(cx), [(263.0, 300.0), (552.0, 600.0)]);
    let area = hosts[0].read_with(cx, |host, _| {
        host.toolbar_area.as_ref().and_then(|a| a.get())
    });
    let area = area.unwrap_or_else(|| panic!("the page's area"));
    assert_eq!(
        (area.y, area.height),
        (0.0, 263.0),
        "what the flyout may cover"
    );
}

#[cfg(feature = "panel-api")]
#[gpui_kit::test]
fn an_ambiguous_requests_scope_replaces_only_that_panels_session_and_view(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let mut api = static_panel();
    api.id = "api".into();
    api.requests_store = Some(std::path::PathBuf::from("/tmp/conn-test-api-requests.json"));
    let mut scoped = context("env:a");
    scoped.requests_scope = conn_api_client::store::ApiProjectScope::new("env-1", "proj", false);
    let (_window, hosts) = mount(
        cx,
        vec![(api, scoped.clone()), (remote_panel(), context("env:a"))],
    );
    let (first, views) =
        hosts[0].read_with(cx, |host, _| (host.session_id(), host.views_for_test()));
    let other = hosts[1].read_with(cx, |host, _| (host.session_id(), host.views_for_test()));
    let first = first.unwrap_or_else(|| panic!("session"));
    // The same project id under another environment.
    let mut moved = scoped;
    moved.requests_scope = conn_api_client::store::ApiProjectScope::new("env-2", "proj", false);
    hosts[0].update(cx, |host, cx| host.set_context(moved, cx));
    cx.run_until_parked();
    let (next, next_views) =
        hosts[0].read_with(cx, |host, _| (host.session_id(), host.views_for_test()));
    assert_ne!(next, Some(first), "a new session, a new bearer");
    assert_eq!(next_views, views + 1, "and a new view");
    assert!(
        service.session(first).is_none(),
        "the old session is closed"
    );
    assert_eq!(
        hosts[1].read_with(cx, |host, _| (host.session_id(), host.views_for_test())),
        other,
        "no other panel is touched"
    );
}

#[gpui_kit::test]
fn set_connection_updates_only_that_panels_session(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let mut shown = static_panel();
    shown.capabilities.clear();
    let mut parked = static_panel();
    parked.id = "parked".into();
    parked.capabilities.clear();
    let (_window, hosts) = mount(
        cx,
        vec![(shown, context("env:a")), (parked, context("env:b"))],
    );
    let shown_session = hosts[0]
        .read_with(cx, |host, _| host.session_id())
        .unwrap_or_else(|| panic!("a"));
    let parked_session = hosts[1]
        .read_with(cx, |host, _| host.session_id())
        .unwrap_or_else(|| panic!("b"));
    let (connection, _events) = conn_client::Connection::start(
        conn_client::ServerConfig {
            http_base_url: url::Url::parse("http://127.0.0.1:1")
                .unwrap_or_else(|err| panic!("{err}")),
            credential: conn_client::Credential::Bearer("tok".to_owned()),
        },
        conn_ui::RT.handle(),
    );
    hosts[0].update(cx, |host, cx| {
        host.set_connection(Some(connection.clone()), cx)
    });
    cx.run_until_parked();
    let shown_config = service
        .session(shown_session)
        .unwrap_or_else(|| panic!("shown"));
    assert!(
        shown_config.config.upstream_connected,
        "the owner's connection is there"
    );
    assert_eq!(shown_config.config.upstream_key.as_deref(), Some("env"));
    let parked_config = service
        .session(parked_session)
        .unwrap_or_else(|| panic!("parked"));
    assert!(
        !parked_config.config.upstream_connected,
        "a parked owner keeps its own"
    );
    // The same connection again changes nothing.
    let before = service.sent().len();
    hosts[0].update(cx, |host, cx| host.set_connection(Some(connection), cx));
    cx.run_until_parked();
    assert_eq!(service.sent().len(), before, "no churn");
}

#[gpui_kit::test]
fn tab_closed_takes_the_session_flushes_saved_requests_then_closes(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let mut api = static_panel();
    api.id = "api".into();
    api.requests_store = Some(std::path::PathBuf::from("/tmp/conn-test-api-requests.json"));
    let (_window, hosts) = mount(cx, vec![(api, context("env:a"))]);
    let session = hosts[0]
        .read_with(cx, |host, _| host.session_id())
        .unwrap_or_else(|| panic!("session"));
    let from = service.sent().len();
    hosts[0].update(cx, |host, cx| {
        host.tab_closed(cx);
        assert_eq!(
            host.session_id(),
            None,
            "the panel took its session at once"
        );
    });
    // Closing twice (the host's drop after the tab) never closes it again.
    hosts[0].update(cx, |host, cx| host.tab_closed(cx));
    cx.run_until_parked();
    let sent = sent_since(&service, from);
    let begin = sent
        .iter()
        .position(|command| matches!(command, ShellToService::BeginRequestsClose { session_id, .. } if *session_id == session))
        .unwrap_or_else(|| panic!("BeginRequestsClose: {sent:?}"));
    let closes: Vec<usize> = sent
        .iter()
        .enumerate()
        .filter(|(_, command)| matches!(command, ShellToService::CloseSession { session_id, .. } if *session_id == session))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(closes.len(), 1, "closed once: {sent:?}");
    assert!(begin < closes[0], "after the page's last save");
    assert_eq!(revoked(&sent, session), vec!["Panel closed".to_owned()]);
    assert!(service.session(session).is_none());
}

#[gpui_kit::test]
fn a_close_that_outlasts_its_service_never_closes_the_new_services_session(
    cx: &mut TestAppContext,
) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(
        cx,
        vec![
            (static_panel(), context("env:a")),
            (remote_panel(), context("env:a")),
        ],
    );
    // Close the panel holding session 1: the fresh service hands that id out first.
    let closing = BridgeSessionId(1);
    let (closed, other) = if hosts[0].read_with(cx, |host, _| host.session_id()) == Some(closing) {
        (0, 1)
    } else {
        (1, 0)
    };
    assert_eq!(
        hosts[closed].read_with(cx, |host, _| host.session_id()),
        Some(closing)
    );
    // The close waits on the page's last save while the service dies and starts again.
    service.set_manual(true);
    hosts[closed].update(cx, |host, cx| host.tab_closed(cx));
    service.set_manual(false);
    let from = service.sent().len();
    service.inject(&RuntimeEvent::Lost);
    cx.run_until_parked();
    let reopened = hosts[other]
        .read_with(cx, |host, _| host.session_id())
        .unwrap_or_else(|| panic!("the other panel reopened"));
    assert_eq!(
        reopened, closing,
        "the fresh service reuses the closing panel's old id"
    );
    let sent = sent_since(&service, from);
    assert!(
        !sent
            .iter()
            .any(|command| matches!(command, ShellToService::CloseSession { .. })),
        "the old session ended with its service; nothing is closed: {sent:?}"
    );
    assert!(
        service.session(reopened).is_some(),
        "the other panel's new session stays open"
    );
    assert_eq!(
        hosts[closed].read_with(cx, |host, _| host.session_id()),
        None,
        "the closed panel never asks the new service for a session"
    );
}

#[gpui_kit::test]
fn dropping_a_panel_closes_its_session_unless_this_conn_mac_detaches(cx: &mut TestAppContext) {
    for detaching in [false, true] {
        let service = AutoService::new();
        install(cx, &service, None);
        let (window, hosts) = mount(cx, vec![(static_panel(), context("env:a"))]);
        let session = hosts[0]
            .read_with(cx, |host, _| host.session_id())
            .unwrap_or_else(|| panic!("session"));
        service.set_detaching(detaching);
        drop(hosts);
        cx.update_window(window, |_, window, _| window.remove_window())
            .unwrap_or_else(|err| panic!("close window: {err}"));
        cx.run_until_parked();
        let closed = service.sent().iter().any(|command| {
            matches!(command, ShellToService::CloseSession { session_id, .. } if *session_id == session)
        });
        assert_eq!(closed, !detaching, "detaching: {detaching}");
    }
}

/// The session an earlier Conn left for `panel` under `owner`, as the service holds it.
fn left_session(
    cx: &mut TestAppContext,
    panel: WebPanelConfig,
    owner: &str,
    fingerprint: Option<String>,
) -> SessionSnapshot {
    let earlier = AutoService::new();
    install(cx, &earlier, None);
    let (_window, hosts) = mount(cx, vec![(panel, context(owner))]);
    let session = hosts[0]
        .read_with(cx, |host, _| host.session_id())
        .unwrap_or_else(|| panic!("session"));
    let mut snapshot = earlier
        .session(session)
        .unwrap_or_else(|| panic!("snapshot"));
    snapshot.config.cef_page_id = Some(1);
    snapshot.config.cef_document_id = Some(7);
    snapshot.config.cef_nav_seq = Some(3);
    snapshot.config.cef_host_incarnation = Some(CefHostIncarnation {
        pid: 4242,
        start_time_us: 99,
    });
    if let Some(fingerprint) = fingerprint {
        snapshot.config.host_compat_fingerprint = Some(fingerprint);
    }
    earlier.set_detaching(true);
    drop(hosts);
    cx.run_until_parked();
    snapshot
}

/// A ledger recorded with `service` (`None`: with no service at all, as a stale file is).
fn ledger_for(
    service: Option<&AutoService>,
    sessions: &[(&str, BridgeSessionId)],
) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap_or_else(|err| panic!("tempdir: {err}"));
    let path = dir.path().join("panel-sessions.json");
    let mut ledger = crate::panel_service::SessionLedger {
        service: service.map(AutoService::identity),
        ..Default::default()
    };
    for (owner, session) in sessions {
        ledger.sessions.insert((*owner).to_owned(), *session);
    }
    ledger
        .save(&path)
        .unwrap_or_else(|err| panic!("ledger: {err}"));
    (dir, path)
}

fn record(document: u64, nav_seq: u64) -> crate::isolated_surface::PageRecord {
    crate::isolated_surface::PageRecord {
        page: conn_web_proto::PageId(1),
        document: Some(conn_web_proto::DocumentId(document)),
        nav_seq,
        url: String::new(),
        incarnation: Some(conn_web::ipc::ProcessIncarnation {
            pid: 4242,
            start_time_us: 99,
        }),
    }
}

#[gpui_kit::test]
fn visibility_is_sent_on_load_and_only_on_changes_afterward(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    hosts[0].update(cx, |host, cx| {
        host.set_visible(false, cx);
        assert!(host.take_deliveries_for_test().is_empty());
        host.surface_event_for_test(
            &SurfaceEvent::PageLoaded {
                url: host.target_url.clone(),
            },
            cx,
        );
        assert_eq!(
            host.take_deliveries_for_test(),
            ["bridge", "theme", "context", "visibility:false"]
        );
        for visible in [false, true, true, false, false] {
            host.set_visible(visible, cx);
        }
        assert_eq!(
            host.take_deliveries_for_test(),
            ["visibility:true", "visibility:false"]
        );
    });
}

/// Park the placeholder before the bridge session arrives, without ever laying it out.
fn mount_parked(
    cx: &mut TestAppContext,
    service: &Arc<AutoService>,
    snapshot: Option<SessionSnapshot>,
    attach: TestPageHost,
) -> Entity<WebPanelHost> {
    let ledger = snapshot.map(|snapshot| {
        let session = snapshot.session_id;
        service.leave_running(vec![snapshot]);
        ledger_for(Some(service), &[("env:a\u{1f}orbit", session)])
    });
    service.set_manual(true);
    install(cx, service, ledger.as_ref().map(|(_, path)| path.clone()));
    cx.update(|cx| cx.set_global(attach));
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    hosts[0].update(cx, |host, cx| {
        assert!(host.session.is_none());
        host.set_visible(false, cx);
    });
    service.set_manual(false);
    service.release_held();
    cx.run_until_parked();
    hosts[0].read_with(cx, |host, cx| {
        assert!(host.session.is_some());
        let surface = host.surface.read(cx);
        assert!(!surface.is_visible());
        assert_eq!(surface.hidden_mode(), conn_web::HiddenMode::KeepRunning);
        assert_eq!(
            surface.unavailable_reason(),
            None,
            "no fresh view while parked"
        );
    });
    hosts[0].clone()
}

#[gpui_kit::test]
fn parked_recovery_claims_the_recorded_page_before_layout(cx: &mut TestAppContext) {
    let snapshot = left_session(cx, remote_panel(), "env:a", None);
    let service = AutoService::new();
    let host = mount_parked(
        cx,
        &service,
        Some(snapshot),
        TestPageHost(|(incarnation, page)| {
            let live = record(7, 3);
            assert_eq!(Some(incarnation), live.incarnation);
            assert_eq!(page, live.page);
            Ok(live)
        }),
    );
    host.read_with(cx, |host, _| {
        assert!(host.page_loaded);
        assert!(host.recovered.is_none());
        assert_eq!(
            host.take_deliveries_for_test(),
            ["theme", "context", "visibility:false"]
        );
    });
}

#[gpui_kit::test]
fn missing_parked_page_waits_for_show_before_opening_a_fresh_view(cx: &mut TestAppContext) {
    use conn_web::host_runtime::ReattachError;
    for attach in [
        TestPageHost(|_| Err(ReattachError::UnknownPage)),
        TestPageHost(|_| Err(ReattachError::IncarnationChanged)),
    ] {
        let snapshot = left_session(cx, remote_panel(), "env:a", None);
        let session = snapshot.session_id;
        let service = AutoService::new();
        let host = mount_parked(cx, &service, Some(snapshot), attach);
        let saved = service
            .session(session)
            .unwrap_or_else(|| panic!("still attached"));
        assert_eq!(saved.config.cef_page_id, None);
        assert_eq!(saved.config.cef_host_incarnation, None);
        host.update(cx, |host, cx| {
            assert!(host.recovered.is_none());
            assert!(!host.page_loaded);
            assert!(!host.surface.read(cx).has_view());
            assert!(host.take_deliveries_for_test().is_empty());
            host.set_visible(true, cx);
        });
        cx.run_until_parked();
        host.read_with(cx, |host, cx| {
            let surface = host.surface.read(cx);
            assert!(surface.is_visible());
            assert!(host.page_loaded, "show loaded a new page");
            assert_eq!(
                host.take_deliveries_for_test(),
                ["bridge", "theme", "context", "visibility:true"]
            );
        });
    }
}

#[gpui_kit::test]
fn parked_sessions_without_a_recorded_page_stay_lazy(cx: &mut TestAppContext) {
    let mut missing_page = left_session(cx, remote_panel(), "env:a", None);
    missing_page.config.cef_page_id = None;
    let mut missing_host = left_session(cx, remote_panel(), "env:a", None);
    missing_host.config.cef_host_incarnation = None;
    for snapshot in [None, Some(missing_page), Some(missing_host)] {
        let service = AutoService::new();
        let host = mount_parked(
            cx,
            &service,
            snapshot,
            TestPageHost(|_| panic!("no page to reclaim")),
        );
        host.read_with(cx, |host, cx| {
            assert!(!host.page_loaded);
            assert!(!host.surface.read(cx).has_view());
            assert!(
                host.recovered.is_none(),
                "no pending record can mask the next load"
            );
        });
    }
}

#[gpui_kit::test]
fn a_recovered_page_with_the_same_document_keeps_nodes_and_webmcp(cx: &mut TestAppContext) {
    let snapshot = left_session(cx, remote_panel(), "env:a", None);
    let session = snapshot.session_id;
    let prefix = snapshot.config.webmcp_console_prefix.clone();
    let service = AutoService::new();
    service.leave_running(vec![snapshot]);
    let (_dir, ledger) = ledger_for(Some(&service), &[("env:a\u{1f}orbit", session)]);
    install(cx, &service, Some(ledger));
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    assert_eq!(
        creates(&service),
        0,
        "the earlier session is attached to, not replaced"
    );
    assert_eq!(service.requests(), 0, "recovery never starts a service");
    hosts[0].update(cx, |host, cx| {
        assert_eq!(host.session_id(), Some(session));
        assert_eq!(
            Some(host.webmcp_console_prefix.clone()),
            prefix,
            "the page's WebMCP prefix"
        );
        host.live_tools = Some(Vec::new());
        host.deliveries_for_test.borrow_mut().clear();
        host.surface_event_for_test(&SurfaceEvent::Reattached(record(7, 3)), cx);
    });
    cx.run_until_parked();
    let sent = service.sent();
    assert!(
        revoked(&sent, session).is_empty(),
        "Nodes stays live: {sent:?}"
    );
    hosts[0].read_with(cx, |host, _| {
        assert!(host.page_loaded, "taken over without a load");
        assert!(host.live_tools.is_some(), "the WebMCP catalog stays");
        assert_eq!(
            *host.deliveries_for_test.borrow(),
            ["theme", "context", "visibility:true"],
            "current panel state without a bridge or synthesized load"
        );
    });
}

#[gpui_kit::test]
fn a_recovered_page_keeps_its_live_route(cx: &mut TestAppContext) {
    let snapshot = left_session(cx, remote_panel(), "env:a", None);
    let session = snapshot.session_id;
    let service = AutoService::new();
    service.leave_running(vec![snapshot]);
    let (_dir, ledger) = ledger_for(Some(&service), &[("env:a\u{1f}orbit", session)]);
    install(cx, &service, Some(ledger));
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let routed = hosts[0].read_with(cx, |host, _| format!("{}#/tasks", host.target_url));
    hosts[0].update(cx, |host, cx| {
        // The view heard the live route before the takeover was handled.
        host.surface_event_for_test(
            &SurfaceEvent::AddressChanged {
                url: routed.clone(),
            },
            cx,
        );
        let mut live = record(7, 3);
        live.url.clone_from(&routed);
        host.surface_event_for_test(&SurfaceEvent::Reattached(live), cx);
    });
    cx.run_until_parked();
    hosts[0].read_with(cx, |host, _| {
        assert_eq!(
            host.address.as_deref(),
            Some(routed.as_str()),
            "#/tasks kept"
        );
        assert!(
            host.current_url().ends_with("#/tasks"),
            "{}",
            host.current_url()
        );
    });

    // With no live address, the configured URL.
    let snapshot = left_session(cx, remote_panel(), "env:b", None);
    let session = snapshot.session_id;
    let service = AutoService::new();
    service.leave_running(vec![snapshot]);
    let (_dir, ledger) = ledger_for(Some(&service), &[("env:b\u{1f}orbit", session)]);
    install(cx, &service, Some(ledger));
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:b"))]);
    hosts[0].update(cx, |host, cx| {
        host.surface_event_for_test(&SurfaceEvent::Reattached(record(7, 3)), cx);
        assert_eq!(host.address.as_deref(), Some(host.target_url.as_str()));
    });
}

/// A page an update carries over stays where it is, though its panel was saved at another route.
#[gpui_kit::test]
fn a_page_an_update_carries_over_stays_where_it_is(cx: &mut TestAppContext) {
    let snapshot = left_session(cx, remote_panel(), "env:a", None);
    let session = snapshot.session_id;
    let service = AutoService::new();
    service.leave_running(vec![snapshot]);
    let (_dir, ledger) = ledger_for(Some(&service), &[("env:a\u{1f}orbit", session)]);
    install(cx, &service, Some(ledger));
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let live = hosts[0].read_with(cx, |host, _| format!("{}#/nodes", host.target_url));
    hosts[0].update(cx, |host, cx| {
        host.follow_route("/#/tasks", cx);
        let page = record(7, 3);
        host.take_over(
            page.incarnation.expect("a host"),
            conn_web_proto::PageId(1),
            cx,
        );
        let mut page = page;
        page.url.clone_from(&live);
        host.surface_event_for_test(&SurfaceEvent::Reattached(page), cx);
        assert_eq!(host.current_url(), live, "it goes to no saved route");
        assert_eq!(host.route, None, "and not later either");
        assert_eq!(host.session_id(), Some(session), "with the session it had");
    });
}

/// A new copy that was started long before an update takes over read the ledger then. What the old
/// copy recorded since counts: a panel opened meanwhile keeps its session and page.
#[gpui_kit::test]
fn a_panel_opened_since_the_new_copy_started_keeps_its_session(cx: &mut TestAppContext) {
    let snapshot = left_session(cx, remote_panel(), "env:a", None);
    let session = snapshot.session_id;
    let service = AutoService::new();
    service.leave_running(vec![snapshot]);
    let (_dir, path) = ledger_for(Some(&service), &[]);
    install(cx, &service, Some(path.clone()));
    let mut ledger = ledger_on_disk(&path);
    ledger
        .sessions
        .insert("env:a\u{1f}orbit".to_owned(), session);
    ledger.save(&path).expect("saved");
    cx.update(crate::panel_session::PanelSessions::reload_ledger);
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    cx.run_until_parked();
    assert_eq!(session_of(&hosts[0], cx), session);
    assert_eq!(creates(&service), 0, "no new session");
}

#[gpui_kit::test]
fn a_recovered_page_that_navigated_or_failed_while_detached_revokes_nodes_and_resets_webmcp(
    cx: &mut TestAppContext,
) {
    for (document, nav_seq) in [(8, 4), (7, 4)] {
        let snapshot = left_session(cx, remote_panel(), "env:a", None);
        let session = snapshot.session_id;
        let service = AutoService::new();
        service.leave_running(vec![snapshot]);
        let (_dir, ledger) = ledger_for(Some(&service), &[("env:a\u{1f}orbit", session)]);
        install(cx, &service, Some(ledger));
        let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
        let from = service.sent().len();
        hosts[0].update(cx, |host, cx| {
            host.live_tools = Some(Vec::new());
            host.surface_event_for_test(&SurfaceEvent::Reattached(record(document, nav_seq)), cx);
        });
        cx.run_until_parked();
        let sent = sent_since(&service, from);
        assert_eq!(
            revoked(&sent, session),
            vec!["Panel navigated".to_owned()],
            "({document}, {nav_seq})"
        );
        hosts[0].read_with(cx, |host, _| {
            assert!(host.live_tools.is_none(), "WebMCP reset");
            assert_eq!(
                host.take_deliveries_for_test(),
                ["bridge", "theme", "context", "visibility:true"]
            );
        });
    }
}

#[gpui_kit::test]
fn a_recovered_session_whose_host_no_longer_fits_is_closed_and_replaced(cx: &mut TestAppContext) {
    let snapshot = left_session(cx, remote_panel(), "env:a", Some("stale".into()));
    let session = snapshot.session_id;
    let service = AutoService::new();
    service.leave_running(vec![snapshot]);
    let (_dir, ledger) = ledger_for(Some(&service), &[("env:a\u{1f}orbit", session)]);
    install(cx, &service, Some(ledger));
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let sent = service.sent();
    assert!(
        sent.iter().any(|command| matches!(command, ShellToService::CloseSession { session_id, .. } if *session_id == session)),
        "the mismatched session is closed: {sent:?}"
    );
    assert_eq!(creates(&service), 1, "and a new one made");
    assert_ne!(
        hosts[0].read_with(cx, |host, _| host.session_id()),
        Some(session)
    );
}

/// The fingerprints a Conn from before `conn-panel-host-compat-v2` recorded for [`remote_panel`] and [`loopback_panel`]
/// at the bridge `http://127.0.0.1:41001`. Its pages could hold the Hub the setting's former name gave them.
const V1_FINGERPRINTS: [&str; 2] = [
    "1e911a6328de55f15fa33eefd25ddc1672baddd4ffe5c5633322456904d73b9d",
    "aea039cc6ada032d41d058f1950ee000b843f895968bc0ffe0da073e6ef5b4c1",
];

/// Asserts that `host` got a session and page of its own in place of `old`, told of `hub` and no other.
fn assert_replaced(
    cx: &mut TestAppContext,
    service: &AutoService,
    host: &Entity<WebPanelHost>,
    old: BridgeSessionId,
    hub: Option<&str>,
) {
    let sent = service.sent();
    assert_eq!(closes(&sent, old), 1, "the old session is closed: {sent:?}");
    assert_eq!(creates(service), 1, "and one new session made");
    host.read_with(cx, |host, _| {
        assert_ne!(host.session_id(), Some(old));
        assert!(host.recovered.is_none(), "no page is taken over");
        let plan = WebPanelHost::plan_view(&host.config, host.session.as_ref());
        assert_eq!(plan.hub_url.as_deref(), hub);
        assert_eq!(plan.target_url, host.target_url);
        let delivery = host
            .bridge_delivery(&host.target_url)
            .unwrap_or_else(|| panic!("a delivery"));
        assert_eq!(delivery.contains("hubUrl"), hub.is_some(), "{delivery}");
        assert!(hub.is_none_or(|hub| delivery.contains(hub)), "{delivery}");
    });
}

/// An update keeps the pages of open and parked panels. One an earlier Conn made may hold a Hub this Conn no longer
/// reads, so it is replaced before it can send a request, whatever the settings say now.
#[gpui_kit::test]
fn a_page_from_before_the_hub_cutover_is_replaced_on_recovery(cx: &mut TestAppContext) {
    let (current, former) = (HUB_URL_VAR, FORMER_HUB_URL_VAR);
    let old_hub = (former, "https://old-hub.example.com");
    let hub = "https://hub.example.com";
    for (env, expected) in [
        (vec![], None),
        (vec![old_hub], None),
        (vec![old_hub, (current, "ftp://x")], None),
        (vec![old_hub, (current, hub)], Some(hub)),
    ] {
        HUB_ENV_FOR_TEST.set(env.into_iter().collect());
        for (panel, fingerprint) in [remote_panel(), loopback_panel()]
            .into_iter()
            .zip(V1_FINGERPRINTS)
        {
            let snapshot = left_session(cx, panel.clone(), "env:a", Some(fingerprint.into()));
            assert_eq!(snapshot.base_url(), "http://127.0.0.1:41001");
            let session = snapshot.session_id;
            let service = AutoService::new();
            service.leave_running(vec![snapshot]);
            let owner = format!("env:a\u{1f}{}", panel.id);
            let (_dir, ledger) = ledger_for(Some(&service), &[(&owner, session)]);
            install(cx, &service, Some(ledger));
            let (_window, hosts) = mount(cx, vec![(panel, context("env:a"))]);
            assert_replaced(cx, &service, &hosts[0], session, expected);
        }

        let parked = left_session(cx, remote_panel(), "env:a", Some(V1_FINGERPRINTS[0].into()));
        let session = parked.session_id;
        let service = AutoService::new();
        let host = mount_parked(
            cx,
            &service,
            Some(parked),
            TestPageHost(|_| panic!("the old page is not reclaimed")),
        );
        assert_replaced(cx, &service, &host, session, expected);
    }
}

/// A page keeps the Hub it was told, so a restart under another setting replaces it. The former setting changes nothing.
#[gpui_kit::test]
fn a_recovered_page_is_kept_only_under_the_hub_it_was_told(cx: &mut TestAppContext) {
    let (current, former) = (HUB_URL_VAR, FORMER_HUB_URL_VAR);
    let (one, two) = ("https://hub.example.com", "https://hub2.example.com");
    for (before, after, kept) in [
        (vec![(current, one)], vec![(current, one)], true),
        (vec![(former, one)], vec![(former, two)], true),
        (vec![(current, one)], vec![(current, two)], false),
        (vec![(current, one)], vec![], false),
        (vec![], vec![(current, one)], false),
    ] {
        HUB_ENV_FOR_TEST.set(before.iter().copied().collect());
        let snapshot = left_session(cx, remote_panel(), "env:a", None);
        let session = snapshot.session_id;
        HUB_ENV_FOR_TEST.set(after.iter().copied().collect());
        let service = AutoService::new();
        service.leave_running(vec![snapshot]);
        let (_dir, ledger) = ledger_for(Some(&service), &[("env:a\u{1f}orbit", session)]);
        install(cx, &service, Some(ledger));
        let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
        let held = hosts[0].read_with(cx, |host, _| host.session_id());
        assert_eq!(held == Some(session), kept, "{before:?} -> {after:?}");
        assert_eq!(creates(&service), usize::from(!kept));
    }
}

#[gpui_kit::test]
fn recovery_is_one_coalesced_pass_for_open_and_parked_panels_and_closes_the_unclaimed(
    cx: &mut TestAppContext,
) {
    let open = left_session(cx, remote_panel(), "env:a", None);
    let parked = left_session(cx, static_panel(), "env:b", None);
    let orphan = left_session(cx, loopback_panel(), "env:c", None);
    let ids = (open.session_id, parked.session_id, orphan.session_id);
    // Distinct ids, as one service would have handed out.
    let mut parked = parked;
    parked.session_id = BridgeSessionId(ids.0.0 + 100);
    let mut orphan = orphan;
    orphan.session_id = BridgeSessionId(ids.0.0 + 200);
    let service = AutoService::new();
    service.leave_running(vec![open.clone(), parked.clone(), orphan.clone()]);
    let (_dir, ledger) = ledger_for(
        Some(&service),
        &[
            ("env:a\u{1f}orbit", open.session_id),
            ("env:b\u{1f}notes", parked.session_id),
            ("env:c\u{1f}dev-panel", orphan.session_id),
        ],
    );
    install(cx, &service, Some(ledger));
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = Arc::clone(&seen);
    cx.update(|cx| {
        PanelSessions::on_recovered(cx, move |owners, _| {
            observed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(owners.clone());
        });
    });
    let (_window, hosts) = mount(
        cx,
        vec![
            (remote_panel(), context("env:a")),
            (static_panel(), context("env:b")),
        ],
    );
    assert_eq!(service.recoveries(), 1, "one recovery pass for both panels");
    assert_eq!(
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len(),
        1,
        "one recovery generation"
    );
    assert_eq!(
        hosts[0].read_with(cx, |host, _| host.session_id()),
        Some(open.session_id)
    );
    assert_eq!(
        hosts[1].read_with(cx, |host, _| host.session_id()),
        Some(parked.session_id)
    );
    assert_eq!(creates(&service), 0);
    cx.executor()
        .advance_clock(crate::panel_session::UNCLAIMED_GRACE);
    cx.run_until_parked();
    assert!(
        service.session(orphan.session_id).is_none(),
        "the unclaimed session is closed"
    );
    assert!(
        service.session(open.session_id).is_some(),
        "the claimed ones stay"
    );
    assert!(service.session(parked.session_id).is_some());
}

#[gpui_kit::test]
fn a_page_load_records_its_navigation_in_the_session(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let session = hosts[0]
        .read_with(cx, |host, _| host.session_id())
        .unwrap_or_else(|| panic!("session"));
    let from = service.sent().len();
    hosts[0].update(cx, |host, cx| {
        host.surface_event_for_test(
            &SurfaceEvent::PageLoaded {
                url: "https://orbit-panel.test/app".into(),
            },
            cx,
        );
    });
    cx.run_until_parked();
    let sent = sent_since(&service, from);
    assert_eq!(revoked(&sent, session), vec!["Panel navigated".to_owned()]);
    assert!(
        sent.iter().any(|command| matches!(command, ShellToService::UpdateSession { session_id, .. } if *session_id == session)),
        "the new navigation is recorded: {sent:?}"
    );
}

fn ledger_on_disk(path: &std::path::Path) -> crate::panel_service::SessionLedger {
    crate::panel_service::SessionLedger::load(path)
}

/// The reviewer's case: Cmd+Q left panel A's record (session 1) behind; the next Conn
/// starts a fresh service, panel B opens first and gets session 1 again. Opening A must never
/// attach to, or close, B's session: the stale record is dropped with the old service.
#[gpui_kit::test]
fn a_stale_record_never_closes_another_panels_session_after_a_fresh_start(cx: &mut TestAppContext) {
    let service = AutoService::new();
    // Recorded with a service that is gone: nothing is left running.
    let (_dir, ledger) = ledger_for(None, &[("env:a\u{1f}orbit", BridgeSessionId(1))]);
    install(cx, &service, Some(ledger.clone()));
    let (_window, b) = mount(cx, vec![(static_panel(), context("env:b"))]);
    let b_session = b[0]
        .read_with(cx, |host, _| host.session_id())
        .unwrap_or_else(|| panic!("B's session"));
    assert_eq!(
        b_session,
        BridgeSessionId(1),
        "a fresh service numbers from 1 again"
    );
    let b_views = b[0].read_with(cx, |host, _| host.views_for_test());
    let (_window, a) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let sent = service.sent();
    assert!(
        !sent.iter().any(|command| matches!(
            command,
            ShellToService::AttachSession { session_id, .. } | ShellToService::CloseSession { session_id, .. }
                if *session_id == b_session
        )),
        "nothing touches B's session: {sent:?}"
    );
    assert!(service.session(b_session).is_some(), "B's bridge is open");
    assert_eq!(
        b[0].read_with(cx, |host, _| (host.session_id(), host.views_for_test())),
        (Some(b_session), b_views),
        "B keeps its session and view"
    );
    let a_session = a[0].read_with(cx, |host, _| host.session_id());
    assert!(
        a_session.is_some() && a_session != Some(b_session),
        "A gets its own"
    );
    let on_disk = ledger_on_disk(&ledger);
    assert_eq!(
        on_disk.service,
        Some(service.identity()),
        "the ledger is the new service's"
    );
    assert_eq!(on_disk.sessions.get("env:b\u{1f}notes"), Some(&b_session));
}

/// A recovery pass that finds no service drops every record: none of those sessions exists.
#[gpui_kit::test]
fn a_recovery_pass_that_finds_no_service_drops_the_ledger(cx: &mut TestAppContext) {
    let service = AutoService::new();
    let (_dir, ledger) = ledger_for(Some(&service), &[("env:a\u{1f}orbit", BridgeSessionId(1))]);
    install(cx, &service, Some(ledger.clone()));
    // A recorded panel opens: it waits for the recovery pass, which finds nothing.
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    assert_eq!(service.recoveries(), 1);
    let sent = service.sent();
    assert!(
        !sent
            .iter()
            .any(|command| matches!(command, ShellToService::AttachSession { .. })),
        "nothing to attach to: {sent:?}"
    );
    assert!(
        hosts[0]
            .read_with(cx, |host, _| host.session_id())
            .is_some(),
        "a new session"
    );
    let on_disk = ledger_on_disk(&ledger);
    assert_eq!(
        on_disk.sessions.len(),
        1,
        "only the new session is recorded"
    );
    assert_eq!(on_disk.service, Some(service.identity()));
}

/// A record whose session another owner holds now is forgotten, and that session is left alone.
#[gpui_kit::test]
fn a_record_naming_another_owners_session_is_forgotten_not_closed(cx: &mut TestAppContext) {
    let snapshot = left_session(cx, static_panel(), "env:b", None);
    let session = snapshot.session_id;
    let service = AutoService::new();
    service.leave_running(vec![snapshot]);
    // A's record wrongly names B's session (written by the same service).
    let (_dir, ledger) = ledger_for(Some(&service), &[("env:a\u{1f}orbit", session)]);
    install(cx, &service, Some(ledger));
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let sent = service.sent();
    assert!(
        !sent.iter().any(|command| matches!(command, ShellToService::CloseSession { session_id, .. } if *session_id == session)),
        "B's session is never closed: {sent:?}"
    );
    assert!(service.session(session).is_some());
    assert_ne!(
        hosts[0].read_with(cx, |host, _| host.session_id()),
        Some(session)
    );
}

// ---------------------------------------------------------------------------------------------
// The link drops while the service survives
// ---------------------------------------------------------------------------------------------

fn session_of(host: &Entity<WebPanelHost>, cx: &mut TestAppContext) -> BridgeSessionId {
    host.read_with(cx, |host, _| host.session_id())
        .unwrap_or_else(|| panic!("a session"))
}

fn views(hosts: &[Entity<WebPanelHost>], cx: &mut TestAppContext) -> Vec<usize> {
    hosts
        .iter()
        .map(|host| host.read_with(cx, |host, _| host.views_for_test()))
        .collect()
}

/// The session a command names, if it names one.
fn named(command: &ShellToService) -> Option<BridgeSessionId> {
    match command {
        ShellToService::AttachSession { session_id, .. }
        | ShellToService::UpdateSession { session_id, .. }
        | ShellToService::UpdateRequestsScope { session_id, .. }
        | ShellToService::SetMcpContext { session_id, .. }
        | ShellToService::SetMcpEditorVisible { session_id, .. }
        | ShellToService::CloseSession { session_id, .. }
        | ShellToService::BeginRequestsClose { session_id, .. }
        | ShellToService::RevokeNodes { session_id, .. }
        | ShellToService::NotifyNodesUserInput { session_id, .. }
        | ShellToService::PushSseEvent { session_id, .. } => Some(*session_id),
        _ => None,
    }
}

fn closes(commands: &[ShellToService], session: BridgeSessionId) -> usize {
    commands
        .iter()
        .filter(|command| matches!(command, ShellToService::CloseSession { session_id, .. } if *session_id == session))
        .count()
}

fn test_connection() -> conn_client::Connection {
    conn_client::Connection::start(
        conn_client::ServerConfig {
            http_base_url: url::Url::parse("http://127.0.0.1:1")
                .unwrap_or_else(|err| panic!("{err}")),
            credential: conn_client::Credential::Bearer("tok".to_owned()),
        },
        conn_ui::RT.handle(),
    )
    .0
}

fn moved_thread(owner: &str) -> WebPanelContext {
    let mut moved = context(owner);
    moved.thread_id = Some("another-thread".to_owned());
    moved
}

#[gpui_kit::test]
fn a_surviving_service_reattaches_every_session_in_place(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(
        cx,
        vec![
            (static_panel(), context("env:a")),
            (remote_panel(), context("env:a")),
            (plain_panel(), context("env:a")),
        ],
    );
    hosts[0].update(cx, |host, cx| {
        host.set_connection(Some(test_connection()), cx)
    });
    cx.run_until_parked();
    let (first, second) = (session_of(&hosts[0], cx), session_of(&hosts[1], cx));
    let before_views = views(&hosts, cx);
    let created = creates(&service);
    let incarnation = service.incarnation();
    assert!(hosts[0].read_with(cx, |host, _| host.upstream_pumping_for_test()));

    // The link drops; the service keeps both sessions in their grace.
    service.hold_connect();
    service.inject_link_drop();
    cx.run_until_parked();
    for host in &hosts[..2] {
        host.read_with(cx, |host, _| {
            assert!(host.session_suspended(), "suspended, not dropped");
            assert!(!host.upstream_pumping_for_test(), "the pump stopped");
        });
    }
    assert_eq!(views(&hosts, cx), before_views, "no view replaced");
    // Pages call while no shell holds their sessions: one under the context that is about to
    // change, one under a context that stays.
    service.queue_grace_call(first);
    service.queue_grace_call(second);
    // The panels change meanwhile: nothing names a suspended session to the service.
    hosts[0].update(cx, |host, cx| {
        host.set_context(moved_thread("env:a"), cx);
        host.surface_event_for_test(&SurfaceEvent::UserInput { typed: false }, cx);
    });
    hosts[1].update(cx, |host, cx| host.set_visible(true, cx));
    cx.run_until_parked();
    let from = service.sent().len();
    let changed = std::rc::Rc::new(std::cell::Cell::new(0));
    let seen = std::rc::Rc::clone(&changed);
    let _heard = cx.update(|cx| {
        cx.subscribe(&hosts[1], move |_, event: &WebPanelEvent, _| {
            if matches!(event, WebPanelEvent::PageChanged) {
                seen.set(seen.get() + 1);
            }
        })
    });
    service.release_connect();
    cx.run_until_parked();

    assert_eq!(changed.get(), 1, "its page may have reported in vain");
    assert_eq!(service.incarnation(), incarnation, "the same service");
    assert_eq!(creates(&service), created, "no new session");
    assert_eq!(views(&hosts, cx), before_views, "every view kept");
    let sent = sent_since(&service, from);
    for (index, session) in [first, second].into_iter().enumerate() {
        assert_eq!(
            session_of(&hosts[index], cx),
            session,
            "panel {index} keeps its session"
        );
        hosts[index].read_with(cx, |host, _| assert!(!host.session_suspended()));
        // Its first command on the new link is the attachment, carrying the configuration.
        let first_named = sent
            .iter()
            .find(|command| named(command) == Some(session))
            .unwrap_or_else(|| panic!("panel {index}: nothing sent: {sent:?}"));
        match first_named {
            ShellToService::AttachSession { config, .. } => {
                assert!(config.is_some(), "panel {index}: with its configuration")
            }
            other => panic!("panel {index}: {other:?} before the attachment"),
        }
    }
    let held = service.session(first).unwrap_or_else(|| panic!("held"));
    assert!(
        held.config
            .context_key
            .as_deref()
            .is_some_and(|key| key.contains("another-thread")),
        "the attachment carried the new context: {:?}",
        held.config.context_key
    );
    assert_eq!(
        service
            .session(second)
            .map(|session| session.config.mcp_editor_visible),
        Some(true),
        "and what changed while suspended"
    );
    let mut outcomes = service.grace_outcomes();
    outcomes.sort();
    let mut expected = vec![
        (first, 409, "context_changed".to_owned()),
        (second, 200, "forwarded".to_owned()),
    ];
    expected.sort();
    assert_eq!(
        outcomes, expected,
        "the call made under the old context is refused, the other runs"
    );
    assert!(
        sent.iter()
            .any(|command| matches!(command, ShellToService::ForwardReply { .. })),
        "the forwarded call is answered on the new link: {sent:?}"
    );
    assert!(
        hosts[0].read_with(cx, |host, _| host.upstream_pumping_for_test()),
        "the pump resumed"
    );
    assert!(
        !sent
            .iter()
            .any(|command| matches!(command, ShellToService::UpdateSession { .. })),
        "nothing changed while attaching: no update follows: {sent:?}"
    );
}

#[gpui_kit::test]
fn a_reattachment_for_another_owner_forgets_the_record_without_closing(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let session = session_of(&hosts[0], cx);
    let before = views(&hosts, cx);
    hosts[0].update(cx, |host, _| {
        if let Some(held) = host.session.as_mut() {
            held.config.owner_panel_key = Some("env:b\u{1f}orbit".to_owned());
        }
    });
    let from = service.sent().len();
    service.inject_link_drop();
    cx.run_until_parked();
    let sent = sent_since(&service, from);
    assert!(
        !sent.iter().any(|command| named(command) == Some(session)),
        "never attached, never closed: {sent:?}"
    );
    assert!(service.session(session).is_some(), "left to its owner");
    assert_ne!(session_of(&hosts[0], cx), session, "a session of its own");
    assert_eq!(views(&hosts, cx)[0], before[0] + 1, "and a new view");
}

#[gpui_kit::test]
fn a_reattachment_whose_host_no_longer_fits_closes_on_the_same_service(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let session = session_of(&hosts[0], cx);
    let incarnation = service.incarnation();
    hosts[0].update(cx, |host, _| {
        if let Some(held) = host.session.as_mut() {
            held.config.host_compat_fingerprint = Some("stale".to_owned());
        }
    });
    let from = service.sent_to(incarnation).len();
    service.inject_link_drop();
    cx.run_until_parked();
    assert_eq!(service.incarnation(), incarnation);
    let sent = service.sent_to(incarnation)[from..].to_vec();
    assert_eq!(closes(&sent, session), 1, "closed there: {sent:?}");
    assert!(
        !sent
            .iter()
            .any(|command| matches!(command, ShellToService::AttachSession { .. })),
        "never attached: {sent:?}"
    );
    assert!(service.session(session).is_none());
    assert_ne!(session_of(&hosts[0], cx), session, "a new session");
}

#[gpui_kit::test]
fn a_reattachment_answering_with_another_bridge_is_closed_and_replaced(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(static_panel(), context("env:a"))]);
    let session = session_of(&hosts[0], cx);
    let before = views(&hosts, cx);
    service.hold_connect();
    service.inject_link_drop();
    cx.run_until_parked();
    // The bridge moved while the link was down.
    service.edit_session(session, |held| held.port += 1);
    let from = service.sent().len();
    service.release_connect();
    cx.run_until_parked();
    let sent = sent_since(&service, from);
    assert_eq!(closes(&sent, session), 1, "{sent:?}");
    assert_ne!(session_of(&hosts[0], cx), session);
    assert_eq!(views(&hosts, cx)[0], before[0] + 1);
}

#[gpui_kit::test]
fn an_attachment_cut_by_a_reboot_never_reaches_the_replacement(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(
        cx,
        vec![
            (static_panel(), context("env:a")),
            (remote_panel(), context("env:a")),
        ],
    );
    let incarnation = service.incarnation();
    service.hold_connect();
    service.inject_link_drop();
    cx.run_until_parked();
    // The attachments go out but are never answered: the service dies under them.
    service.set_manual(true);
    service.release_connect();
    cx.run_until_parked();
    assert!(
        service
            .sent_to(incarnation)
            .iter()
            .any(|command| matches!(command, ShellToService::AttachSession { .. }))
    );
    service.set_manual(false);
    service.inject(&RuntimeEvent::Lost);
    cx.run_until_parked();
    let replacement = service.incarnation();
    assert_ne!(replacement, incarnation, "a fresh service");
    let sent = service.sent_to(replacement);
    assert!(
        sent.iter().all(|command| matches!(
            command,
            ShellToService::CreateSession { .. } | ShellToService::UpdateSession { .. }
        )),
        "only new sessions on the replacement: {sent:?}"
    );
    assert_eq!(creates(&service), 4, "each panel starts over once");
    for host in &hosts {
        let session = session_of(host, cx);
        host.read_with(cx, |host, _| assert!(!host.session_suspended()));
        assert_eq!(
            service
                .session(session)
                .and_then(|held| held.config.owner_panel_key),
            host.read_with(cx, |host, _| Some(host.owner_panel_key.clone()))
        );
    }
}

#[gpui_kit::test]
fn a_second_link_drop_mid_attachment_still_reattaches_in_place(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let session = session_of(&hosts[0], cx);
    let before = views(&hosts, cx);
    service.hold_connect();
    service.inject_link_drop();
    cx.run_until_parked();
    service.set_manual(true);
    service.release_connect();
    cx.run_until_parked();
    // The link drops again before the attachment is answered.
    service.set_manual(false);
    service.inject_link_drop();
    cx.run_until_parked();
    // The late answer to the first attachment is never delivered.
    service.release_held();
    cx.run_until_parked();
    assert_eq!(session_of(&hosts[0], cx), session, "the same session");
    assert_eq!(views(&hosts, cx), before, "the same view");
    hosts[0].read_with(cx, |host, _| assert!(!host.session_suspended()));
    assert_eq!(creates(&service), 1);
}

#[gpui_kit::test]
fn a_failed_reconnect_settles_suspended_panels(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let requests = service.requests();
    service.set_connect_fails(true);
    service.inject_link_drop();
    cx.run_until_parked();
    hosts[0].read_with(cx, |host, _| {
        assert!(!host.session_suspended(), "no longer waits");
        assert_eq!(host.session_id(), None, "its session went");
    });
    assert_eq!(
        service.requests(),
        requests + 2,
        "one reconnect, then one start for the new session, and no loop"
    );
    // The next start works: showing or reloading the panel opens a new session automatically.
    service.set_connect_fails(false);
    hosts[0].update(cx, |host, cx| host.set_visible(true, cx));
    cx.run_until_parked();
    assert!(
        hosts[0]
            .read_with(cx, |host, _| host.session_id())
            .is_some(),
        "showing a panel whose session failed to open retries open_session"
    );

    // Reloading after another failed reconnect also recovers without requiring session_lost.
    service.set_connect_fails(true);
    service.inject_link_drop();
    cx.run_until_parked();
    assert_eq!(hosts[0].read_with(cx, |host, _| host.session_id()), None);
    service.set_connect_fails(false);
    hosts[0].update(cx, |host, cx| host.reload(cx));
    cx.run_until_parked();
    assert!(
        hosts[0]
            .read_with(cx, |host, _| host.session_id())
            .is_some(),
        "reloading a panel with no session reopens its bridge session"
    );
}

#[gpui_kit::test]
fn suspended_teardown_never_reaches_a_replacement_service(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, mut hosts) = mount(
        cx,
        vec![
            (static_panel(), context("env:a")),
            (remote_panel(), context("env:a")),
        ],
    );
    service.hold_connect();
    service.inject_link_drop();
    cx.run_until_parked();
    // One tab closes, one panel goes, while the link is down.
    hosts[0].update(cx, |host, cx| host.tab_closed(cx));
    drop(hosts.remove(1));
    cx.run_until_parked();
    // The service dies too: what comes back is another.
    service.inject(&RuntimeEvent::Lost);
    service.release_connect();
    cx.run_until_parked();
    let replacement = service.incarnation();
    let sent = service.sent_to(replacement);
    assert!(
        sent.iter().all(|command| named(command).is_none()),
        "nothing names a session to the replacement: {sent:?}"
    );
    assert_eq!(hosts[0].read_with(cx, |host, _| host.session_id()), None);
}

#[gpui_kit::test]
fn suspended_teardown_closes_on_the_surviving_service(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, mut hosts) = mount(
        cx,
        vec![
            (static_panel(), context("env:a")),
            (remote_panel(), context("env:a")),
        ],
    );
    let (closed, dropped) = (session_of(&hosts[0], cx), session_of(&hosts[1], cx));
    let incarnation = service.incarnation();
    service.hold_connect();
    service.inject_link_drop();
    cx.run_until_parked();
    hosts[0].update(cx, |host, cx| host.tab_closed(cx));
    drop(hosts.remove(1));
    cx.run_until_parked();
    service.release_connect();
    cx.run_until_parked();
    assert_eq!(service.incarnation(), incarnation);
    let sent = service.sent_to(incarnation);
    assert_eq!(closes(&sent, closed), 1, "{sent:?}");
    assert_eq!(closes(&sent, dropped), 1, "{sent:?}");
    assert!(service.session(closed).is_none() && service.session(dropped).is_none());
    assert_eq!(
        hosts[0].read_with(cx, |host, _| host.session_id()),
        None,
        "a closed tab never asks again"
    );
}

#[gpui_kit::test]
fn a_late_attachment_never_resurrects_a_closed_panel(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let session = session_of(&hosts[0], cx);
    let before = views(&hosts, cx);
    service.hold_connect();
    service.inject_link_drop();
    cx.run_until_parked();
    service.set_manual(true);
    service.release_connect();
    cx.run_until_parked();
    // The tab closes while the attachment is under way.
    hosts[0].update(cx, |host, cx| host.tab_closed(cx));
    service.set_manual(false);
    let from = service.sent().len();
    service.release_held();
    cx.run_until_parked();
    let sent = sent_since(&service, from);
    assert_eq!(
        closes(&sent, session),
        1,
        "closed where it was attached: {sent:?}"
    );
    assert!(service.session(session).is_none());
    hosts[0].read_with(cx, |host, _| {
        assert_eq!(host.session_id(), None, "not resurrected");
        assert!(!host.session_suspended());
    });
    assert_eq!(views(&hosts, cx), before);
    assert_eq!(creates(&service), 1, "no new session for a closed tab");
}

#[gpui_kit::test]
fn answers_go_only_to_the_connection_their_request_came_on(cx: &mut TestAppContext) {
    let service = AutoService::new();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let session = session_of(&hosts[0], cx);
    let forward = |id: u64, session_id: BridgeSessionId, context_key: Option<String>| {
        ServiceToShell::ForwardRequest {
            forward_id: conn_panel_service_proto::ForwardedRequestId(id),
            session_id,
            upstream_key: None,
            context_key,
            request: conn_panel_service_proto::ForwardKind::Rpc {
                method: "pullRequests.list".into(),
                payload: Value::Null,
            },
        }
    };
    let replies = |service: &AutoService| {
        service
            .sent()
            .into_iter()
            .filter_map(|command| match command {
                ShellToService::ForwardReply {
                    forward_id,
                    outcome,
                } => Some((forward_id.0, outcome)),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // Live: a request made under another context is refused.
    service.inject(&RuntimeEvent::Message(
        forward(1, session, Some("stale|context".into())),
        service.reply_handle(),
    ));
    cx.run_until_parked();
    assert_eq!(
        replies(&service),
        vec![(
            1,
            conn_panel_service_proto::ForwardOutcome::Forbidden {
                message: "Panel context changed".into()
            }
        )]
    );
    // Two requests are queued for the app; the link drops and comes back before it handles
    // them. Their answers are bound to the old connection and never reach the new one, the
    // missing panel's included.
    let stale = service.reply_handle();
    service.inject(&RuntimeEvent::Message(forward(2, session, None), stale));
    service.inject(&RuntimeEvent::Message(
        forward(3, BridgeSessionId(999), None),
        stale,
    ));
    service.inject_link_drop();
    crate::panel_session::ServiceTransport::request(&*service);
    cx.run_until_parked();
    assert_eq!(
        replies(&service).len(),
        1,
        "no stale answer: {:?}",
        replies(&service)
    );
    assert_eq!(session_of(&hosts[0], cx), session, "reattached in place");
}

/// What the next Conn learns of typed text: that there is some, from the first key until the page's
/// next document, and also when it was typed after that Conn had read the ledger.
#[gpui_kit::test]
fn the_ledger_says_which_page_holds_typed_text(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("a folder");
    let path = dir.path().join("panel-sessions.json");
    let service = AutoService::new();
    install(cx, &service, Some(path.clone()));
    let (_window, hosts) = mount(
        cx,
        vec![
            (remote_panel(), context("env:a")),
            (remote_panel(), context("env:b")),
        ],
    );
    let session = session_of(&hosts[0], cx);
    let key = hosts[0].read_with(cx, |host, _| host.owner_panel_key().to_owned());
    let event = |cx: &mut TestAppContext, event: SurfaceEvent| {
        hosts[0].update(cx, |host, cx| host.surface_event_for_test(&event, cx));
    };
    event(cx, SurfaceEvent::UserInput { typed: false });
    assert!(ledger_on_disk(&path).typed.is_empty(), "a click is no text");
    event(cx, SurfaceEvent::UserInput { typed: true });
    assert!(
        ledger_on_disk(&path).typed.iter().eq([&session]),
        "one page"
    );
    let url = "https://panel.test/next".to_owned();
    event(cx, SurfaceEvent::PageLoaded { url });
    assert!(ledger_on_disk(&path).typed.is_empty(), "a new document");

    // The next Conn reads the ledger, and connects only once this one is gone.
    let next = AutoService::new();
    next.leave_running(vec![service.session(session).expect("it lives")]);
    let mut ledger = ledger_on_disk(&path);
    ledger.service = Some(next.identity());
    ledger.save(&path).expect("saved");
    install(cx, &next, Some(path.clone()));
    let holds = |cx: &mut TestAppContext| {
        cx.update(|cx| crate::panel_session::PanelSessions::holds_text(&key, cx))
    };
    assert!(!holds(cx));
    ledger.typed.insert(session);
    ledger.save(&path).expect("saved");
    crate::panel_session::ServiceTransport::recover(&*next);
    cx.run_until_parked();
    assert!(holds(cx), "what was typed last counts");
    cx.update(|cx| crate::panel_session::PanelSessions::forget_session(session, cx));
    assert!(!holds(cx));
    assert!(
        ledger_on_disk(&path).typed.is_empty(),
        "it goes with its session"
    );
}

/// A bridged panel has no page, only a placeholder, until the service made its session. A call or a
/// wait made then lasts until the real page is there, shown or hidden, and the page is made for it.
#[gpui_kit::test]
fn a_call_made_before_the_session_waits_for_the_page(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    for hidden in [false, true] {
        let service = AutoService::new();
        service.set_manual(true);
        install(cx, &service, None);
        cx.update(|cx| cx.set_global(TestPageHost(|_| panic!("no page to reclaim"))));
        let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
        let host = &hosts[0];
        let (mut tools, mut loaded, mut call) = host.update(cx, |host, cx| {
            assert!(host.session.is_none(), "still asked for");
            host.set_visible(!hidden, cx);
            host.make_page_for_agent(cx);
            (
                host.wait_for_tools(PAGE_LOAD_WAIT_TIMEOUT, cx),
                host.wait_for_load(PAGE_LOAD_WAIT_TIMEOUT, cx),
                host.invoke_tool_with(
                    "ping",
                    json!({}),
                    TOOL_CALL_TIMEOUT,
                    ToolCallContextScope::Any,
                    cx,
                ),
            )
        });
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        assert!(tools.try_recv().is_err() && loaded.try_recv().is_err());
        assert!(call.try_recv().is_err(), "hidden: {hidden}: it waits");
        assert!(host.read_with(cx, |host, cx| host.is_loading(cx)));

        service.set_manual(false);
        service.release_held();
        cx.run_until_parked();
        host.read_with(cx, |host, cx| {
            assert!(host.page_loaded, "hidden: {hidden}: its page was made");
            assert_eq!(host.surface.read(cx).is_visible(), !hidden);
        });
        assert!(loaded.try_recv().is_ok());
        let began = std::time::Instant::now();
        let answer = loop {
            cx.run_until_parked();
            if let Ok(answer) = call.try_recv() {
                break answer;
            }
            assert!(began.elapsed() < Duration::from_secs(5), "no answer");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(answer, Ok(json!(true)), "hidden: {hidden}");
    }
}

/// No session comes, as the service cannot start. Whoever waits hears that at once, and the next
/// load asks for a session again.
#[gpui_kit::test]
fn a_session_that_cannot_open_ends_the_wait_and_is_asked_for_again(cx: &mut TestAppContext) {
    let service = AutoService::new();
    service.set_connect_fails(true);
    service.hold_connect();
    install(cx, &service, None);
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let host = &hosts[0];
    let (mut loaded, mut call) = host.update(cx, |host, cx| {
        (
            host.wait_for_load(PAGE_LOAD_WAIT_TIMEOUT, cx),
            host.invoke_tool_with(
                "ping",
                json!({}),
                TOOL_CALL_TIMEOUT,
                ToolCallContextScope::Any,
                cx,
            ),
        )
    });
    cx.run_until_parked();
    assert!(loaded.try_recv().is_err() && call.try_recv().is_err());
    service.release_connect();
    cx.run_until_parked();
    assert!(loaded.try_recv().is_ok(), "nothing more to wait for");
    let error = call.try_recv().expect("answered").expect_err("no page");
    assert!(error.contains("unavailable"), "{error}");
    host.read_with(cx, |host, cx| {
        assert!(!host.is_loading(cx) && host.page_needs_load());
    });
    service.set_connect_fails(false);
    host.update(cx, |host, cx| host.reload(cx));
    cx.run_until_parked();
    assert!(host.read_with(cx, |host, _| host.session.is_some()));
}

/// A session an earlier Conn left without a page, or whose page cannot be taken over, gets a new page.
/// Its first address is where the tab was left, whatever that Conn recorded of typed text: no document
/// is there that could hold any.
#[gpui_kit::test]
fn a_new_page_of_an_earlier_session_opens_where_its_tab_is(cx: &mut TestAppContext) {
    use conn_web::host_runtime::ReattachError;

    const ROUTE: &str = "/#/pull-requests/github.com/acme/app/7";
    // Whether the session had a page, had text typed in it, still fits the panel, and is hidden.
    for (has_page, typed, fits, hidden) in [
        (false, false, true, false),
        (false, false, true, true),
        (false, true, true, false),
        (true, false, true, false),
        (true, false, true, true),
        (true, true, true, false),
        (true, true, false, false),
    ] {
        let case = format!("page: {has_page}, typed: {typed}, fits: {fits}, hidden: {hidden}");
        let changed = (!fits).then(|| "another host".to_owned());
        let mut snapshot = left_session(cx, remote_panel(), "env:a", changed);
        let session = snapshot.session_id;
        if !has_page {
            snapshot.config.cef_page_id = None;
            snapshot.config.cef_host_incarnation = None;
        }
        let service = AutoService::new();
        service.leave_running(vec![snapshot]);
        let (_dir, path) = ledger_for(Some(&service), &[("env:a\u{1f}orbit", session)]);
        if typed {
            let mut ledger = ledger_on_disk(&path);
            record_typed(&mut ledger, session);
            ledger.save(&path).expect("saved");
        }
        service.set_manual(true);
        install(cx, &service, Some(path));
        cx.update(|cx| cx.set_global(TestPageHost(|_| Err(ReattachError::UnknownPage))));
        let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
        let host = &hosts[0];
        let loads = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = loads.clone();
        cx.update(|cx| {
            cx.subscribe(host, move |host, event: &WebPanelEvent, cx| {
                if matches!(event, WebPanelEvent::PageChanged) {
                    seen.borrow_mut().push(host.read(cx).current_url());
                }
            })
            .detach();
        });
        host.update(cx, |host, cx| {
            host.set_visible(!hidden, cx);
            host.follow_route(ROUTE, cx);
        });
        service.set_manual(false);
        service.release_held();
        cx.run_until_parked();
        host.update(cx, |host, cx| {
            assert_eq!(host.session_id() == Some(session), fits, "{case}");
            // As its first layout does, once it shows.
            host.set_visible(true, cx);
            host.make_page_for_agent(cx);
        });
        cx.run_until_parked();
        let there = format!("https://orbit-panel.test{ROUTE}");
        assert_eq!(loads.borrow().first(), Some(&there), "{case}");
        host.read_with(cx, |host, cx| {
            assert!(host.page_loaded, "{case}");
            assert_eq!(host.current_url(), there, "{case}");
            assert!(!host.has_unsaved_work(cx), "{case}");
        });
    }
}

fn record_typed(ledger: &mut crate::panel_service::SessionLedger, session: BridgeSessionId) {
    ledger.typed.insert(session);
}

/// A reload starts a new document wherever the page is, and that document gets the bridge. Going
/// to another part of the document shown (`#/tasks`) starts none, so a panel that followed such a
/// route used to keep its old document and its failed state, and never counted as loaded again.
#[gpui_kit::test]
fn a_reload_starts_a_document_and_hands_it_the_bridge(cx: &mut TestAppContext) {
    use crate::isolated_surface::TestViewOpener;
    use conn_web::host_runtime::testing::{ScriptedHost, SentNavigation};
    use std::cell::RefCell;
    use std::rc::Rc;

    const APP: &str = "https://orbit-panel.test/app";
    const ORIGIN: &str = "https://orbit-panel.test";
    cx.executor().allow_parking();
    let service = AutoService::new();
    install(cx, &service, None);
    let chromium = Rc::new(RefCell::new(ScriptedHost::default()));
    let opener = chromium.clone();
    cx.update(|cx| {
        cx.set_global(TestViewOpener(Rc::new(move |_, _| {
            Ok(opener.borrow_mut().open())
        })));
    });
    let (_window, hosts) = mount(cx, vec![(remote_panel(), context("env:a"))]);
    let host = &hosts[0];
    host.update(cx, |host, cx| {
        host.surface.update(cx, |surface, cx| {
            surface.make_view_while_hidden(HIDDEN_PAGE_BOUNDS, cx);
        });
    });
    cx.run_until_parked();
    let loads = |url: &str, cx: &mut TestAppContext| {
        let mut chromium = chromium.borrow_mut();
        chromium.commit(url, ORIGIN);
        chromium.show(url);
        chromium.load(url, 200);
        drop(chromium);
        cx.run_until_parked();
        host.update(cx, |host, _| {
            assert!(host.page_loaded, "{url} loaded");
            assert_eq!(host.take_deliveries_for_test()[0], "bridge", "{url}");
        });
    };
    let reloads = |cx: &mut TestAppContext| {
        host.update(cx, |host, cx| {
            host.reload(cx);
            assert!(!host.page_loaded, "the old document no longer counts");
        });
        chromium.borrow_mut().next_navigation()
    };
    loads(APP, cx);
    let session = session_of(host, cx);

    // The page went on by itself: the panel's own address is another document's.
    chromium.borrow_mut().show(&format!("{APP}#/nodes"));
    assert_eq!(reloads(cx), SentNavigation::To(APP.to_owned()));
    loads(APP, cx);

    // It followed another Mac to a part of the page, and went on from there.
    let tasks = format!("{APP}#/tasks");
    host.update(cx, |host, cx| host.follow_route("/app#/tasks", cx));
    assert_eq!(
        chromium.borrow_mut().next_navigation(),
        SentNavigation::To(tasks.clone())
    );
    for shown in [tasks, format!("{APP}#/nodes")] {
        chromium.borrow_mut().show(&shown);
        assert_eq!(reloads(cx), SentNavigation::Reload, "{shown}");
        loads(&shown, cx);
    }

    // Another document is shown: the panel goes back to its own.
    chromium.borrow_mut().show(&format!("{ORIGIN}/elsewhere"));
    assert!(matches!(reloads(cx), SentNavigation::To(url) if url == format!("{APP}#/tasks")));
    assert_eq!(session_of(host, cx), session, "the same session throughout");
}

/// A profile may register a panel without the slash Chromium writes after the host. That is the same
/// document all the same, so a reload must load it again; another path or query is another document,
/// and the panel goes back to its address.
#[gpui_kit::test]
fn a_reload_knows_its_document_however_the_address_is_written(cx: &mut TestAppContext) {
    use crate::isolated_surface::TestViewOpener;
    use conn_web::host_runtime::testing::{ScriptedHost, SentNavigation};
    use std::cell::RefCell;
    use std::rc::Rc;

    const ORIGIN: &str = "https://mission-control.test";
    const REGISTERED: &str = "https://mission-control.test#/tasks";
    cx.executor().allow_parking();
    let service = AutoService::new();
    install(cx, &service, None);
    let chromium = Rc::new(RefCell::new(ScriptedHost::default()));
    let opener = chromium.clone();
    cx.update(|cx| {
        cx.set_global(TestViewOpener(Rc::new(move |_, _| {
            Ok(opener.borrow_mut().open())
        })));
    });
    let panel = config("orbit", Some(REGISTERED), true);
    let (_window, hosts) = mount(cx, vec![(panel, context("env:a"))]);
    let host = &hosts[0];
    host.update(cx, |host, cx| {
        assert_eq!(host.target_url, REGISTERED, "as it was registered");
        host.surface.update(cx, |surface, cx| {
            surface.make_view_while_hidden(HIDDEN_PAGE_BOUNDS, cx);
        });
    });
    cx.run_until_parked();
    let session = session_of(host, cx);
    for (shown, wanted) in [
        ("/#/nodes", SentNavigation::Reload),
        ("/#/tasks", SentNavigation::Reload),
        ("/", SentNavigation::Reload),
        ("/other#/nodes", SentNavigation::To(REGISTERED.to_owned())),
        ("/?view=2#/nodes", SentNavigation::To(REGISTERED.to_owned())),
    ] {
        let shown = format!("{ORIGIN}{shown}");
        chromium.borrow_mut().show(&shown);
        host.update(cx, |host, cx| {
            host.reload(cx);
            assert!(
                !host.page_loaded,
                "{shown}: the old document counts no more"
            );
            host.take_deliveries_for_test();
        });
        assert_eq!(chromium.borrow_mut().next_navigation(), wanted, "{shown}");
        let next = match wanted {
            SentNavigation::Reload => shown.clone(),
            SentNavigation::To(_) => format!("{ORIGIN}/#/tasks"),
        };
        {
            let mut chromium = chromium.borrow_mut();
            chromium.commit(&next, ORIGIN);
            chromium.show(&next);
            chromium.load(&next, 200);
        }
        cx.run_until_parked();
        host.update(cx, |host, _| {
            assert!(host.page_loaded, "{shown}: loaded again");
            let delivered = host.take_deliveries_for_test();
            assert_eq!(delivered[0], "bridge", "{shown}: with the bridge");
        });
    }

    // Following another Mac to a part of the page starts no document: the one there still counts.
    host.update(cx, |host, cx| {
        host.follow_route("/#/nodes", cx);
        assert!(host.page_loaded, "the same document");
    });
    assert_eq!(
        chromium.borrow_mut().next_navigation(),
        SentNavigation::To(format!("{ORIGIN}/#/nodes"))
    );
    assert_eq!(session_of(host, cx), session, "the same session throughout");
}
