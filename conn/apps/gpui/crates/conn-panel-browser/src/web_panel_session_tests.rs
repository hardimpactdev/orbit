//! [`WebPanelHost`] on the persistent panel service, against the scripted
//! [`AutoService`](crate::panel_session::AutoService): lazy sessions, recovery and continuity,
//! connection and context updates, the race-free close, and replacing only affected views.

#![expect(clippy::panic, reason = "test helpers panic as assertions")]

use super::*;
use crate::panel_service::{CefHostIncarnation, RuntimeEvent};
use crate::panel_session::{AutoService, PanelSessions};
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
    service.inject(&RuntimeEvent::Message(ServiceToShell::SessionClosed {
        request_id: None,
        session_id: gone,
        reason: conn_panel_service_proto::CloseReason::Expired,
    }));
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
fn dropping_a_panel_closes_its_session_unless_this_commander_detaches(cx: &mut TestAppContext) {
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

/// The session an earlier Commander left for `panel` under `owner`, as the service holds it.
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
            vec!["theme", "context"],
            "theme and context again, no bridge or synthesized load"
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
            assert!(host.live_tools.is_none(), "WebMCP reset")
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

/// The reviewer's case: Cmd+Q left panel A's record (session 1) behind; the next Commander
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
