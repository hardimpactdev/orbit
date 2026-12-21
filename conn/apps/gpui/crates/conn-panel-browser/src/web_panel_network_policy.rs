//! The network policy of a hosted panel page: what its WebView may reach before a request leaves.
//!
//! A mounted panel reaches two origins and nothing else: the exact origin it is mounted at
//! (scheme, host and port, as the registration names it) and, when the page may hold the bridge,
//! the exact loopback origin of its own desktop [`WebBridge`](super::super::web_bridge::WebBridge).
//! Another loopback port, another host, a subdomain, the other scheme, and every popup are
//! refused. Origins compare as [`url::Url::origin`] tuples, the same identity
//! [`origin_of_url`](super::super::addons::origin_of_url) and the bridge's origin rule use, never
//! by prefix or substring.
//!
//! The policy is pure: the CEF request and popup hooks ask it for each URL, through
//! [`conn_web::RequestPolicy`], from the panel view's first request
//! ([`IsolatedSurface::set_request_policy`](crate::isolated_surface::IsolatedSurface::set_request_policy)).
//! Ordinary Browser tabs and other WebViews never get one.

use super::super::addons::{is_loopback_url, origin_of_url, panel_url_origin};
use super::WebPanelConfig;

/// What a panel page is about to load, as the WebView's request hooks classify it: Conn's
/// [`conn_web::RequestKind`], which the CEF hooks hand the policy.
pub use conn_web::RequestKind as PanelRequestKind;

/// The exact origins one mounted panel page may reach.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelNetworkPolicy {
    mounted_origin: Option<String>,
    bridge_origin: Option<String>,
}

impl PanelNetworkPolicy {
    /// The policy of `config` mounted with the bridge at `bridge_url` (its
    /// [`WebBridge::url`](super::super::web_bridge::WebBridge::url)), if one was started.
    ///
    /// The mounted origin is the origin of the URL the panel loads: the registered URL, or the
    /// bridge itself for files the bridge serves. The bridge origin is admitted only when it is a
    /// loopback `http` origin and the page may use it: the page is served by the bridge, or the
    /// registration grants bridge credentials at the mounted URL.
    #[must_use]
    pub fn for_panel(config: &WebPanelConfig, bridge_url: Option<&str>) -> Self {
        let target = config.resolved_base_url(bridge_url);
        let mounted_origin = panel_url_origin(&target);
        let bridge_origin = bridge_url
            .filter(|url| is_loopback_url(url) && url.trim_start().starts_with("http://"))
            .and_then(origin_of_url)
            .filter(|bridge| {
                mounted_origin.as_deref() == Some(bridge.as_str())
                    || config.should_attach_bridge_credentials(&target)
            });
        Self {
            mounted_origin,
            bridge_origin,
        }
    }

    /// A policy from already-checked origins. Each is normalized to its serialized origin; one
    /// that is not a valid panel origin admits nothing.
    #[must_use]
    pub fn new(mounted_origin: Option<&str>, bridge_origin: Option<&str>) -> Self {
        Self {
            mounted_origin: mounted_origin.and_then(panel_url_origin),
            bridge_origin: bridge_origin
                .filter(|url| is_loopback_url(url) && url.trim_start().starts_with("http://"))
                .and_then(origin_of_url),
        }
    }

    /// The exact origin the panel is mounted at (`scheme://host[:port]`).
    #[must_use]
    pub fn mounted_origin(&self) -> Option<&str> {
        self.mounted_origin.as_deref()
    }

    /// The exact loopback origin of the panel's assigned bridge, when the page may use it.
    #[must_use]
    pub fn bridge_origin(&self) -> Option<&str> {
        self.bridge_origin.as_deref()
    }

    /// True when the page may load `url` as `kind`.
    ///
    /// - Navigation and subframes: the mounted origin over `http(s)`, or `about:blank` and
    ///   `about:srcdoc`, which a WebView creates without a request.
    /// - Subresources and fetch/XHR: the mounted origin or the bridge origin over `http(s)`, a
    ///   `data:` URL (no request leaves), or a `blob:` URL the mounted origin created.
    /// - WebSockets: the mounted origin over `ws` for an `http` mount and `wss` for an `https`
    ///   mount (this covers the Nodes relay path, `/__conn/nodes-v1`). The bridge serves no
    ///   WebSocket.
    /// - Popups: never. A panel hands a link to the user's browser through a host action.
    #[must_use]
    pub fn allows(&self, kind: PanelRequestKind, url: &str) -> bool {
        let Ok(parsed) = url::Url::parse(url.trim()) else {
            return false;
        };
        match kind {
            PanelRequestKind::Popup => false,
            PanelRequestKind::Navigation | PanelRequestKind::Subframe => {
                is_inert_document(&parsed) || self.is_mounted_http(&parsed)
            }
            PanelRequestKind::Subresource | PanelRequestKind::Fetch => {
                parsed.scheme() == "data"
                    || self.is_mounted_blob(&parsed)
                    || self.is_mounted_http(&parsed)
                    || self.is_bridge_http(&parsed)
            }
            PanelRequestKind::WebSocket => self.is_mounted_websocket(&parsed),
        }
    }

    /// True when a request of `kind` may follow a redirect to `to`. The target must be a network
    /// URL the page could have requested as `kind` itself; a redirect to `data:`, `blob:` or
    /// `about:` is refused.
    #[must_use]
    pub fn allows_redirect(&self, kind: PanelRequestKind, to: &str) -> bool {
        let network = url::Url::parse(to.trim())
            .is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https" | "ws" | "wss"));
        network && self.allows(kind, to)
    }

    /// The Content-Security-Policy that holds what Chromium's request hooks cannot see:
    /// `connect-src` names the mounted origin over `http(s)` and its matching `ws(s)`, the bridge,
    /// and `data:`/`blob:`, exactly what [`Self::allows`] admits for fetch/XHR and WebSockets.
    /// Chromium never shows a WebSocket handshake to the hooks, so this is what holds them.
    #[must_use]
    pub fn content_security_policy(&self) -> String {
        let mut sources = Vec::new();
        if let Some(mounted) = self.mounted_origin.as_deref() {
            sources.push(mounted.to_owned());
            if let Some(rest) = mounted.strip_prefix("https://") {
                sources.push(format!("wss://{rest}"));
            } else if let Some(rest) = mounted.strip_prefix("http://") {
                sources.push(format!("ws://{rest}"));
            }
        }
        if let Some(bridge) = self.bridge_origin.as_deref()
            && !sources.iter().any(|source| source == bridge)
        {
            sources.push(bridge.to_owned());
        }
        if sources.is_empty() {
            return "connect-src 'none'".to_owned();
        }
        sources.push("data:".to_owned());
        sources.push("blob:".to_owned());
        format!("connect-src {}", sources.join(" "))
    }

    fn is_mounted_http(&self, url: &url::Url) -> bool {
        is_network(url, &["http", "https"]) && same_origin(url, self.mounted_origin.as_deref())
    }

    fn is_bridge_http(&self, url: &url::Url) -> bool {
        url.scheme() == "http"
            && is_network(url, &["http"])
            && same_origin(url, self.bridge_origin.as_deref())
    }

    fn is_mounted_blob(&self, url: &url::Url) -> bool {
        // `blob:https://panel.test/<uuid>` carries the origin that created it.
        url.scheme() == "blob" && same_origin(url, self.mounted_origin.as_deref())
    }

    fn is_mounted_websocket(&self, url: &url::Url) -> bool {
        if !is_network(url, &["ws", "wss"]) {
            return false;
        }
        let http_scheme = if url.scheme() == "wss" {
            "https"
        } else {
            "http"
        };
        let mut as_http = url.clone();
        // ws/wss and http/https are special schemes with the same default ports, so the switch
        // always succeeds and keeps the port identity.
        if as_http.set_scheme(http_scheme).is_err() {
            return false;
        }
        same_origin(&as_http, self.mounted_origin.as_deref())
    }
}

impl conn_web::RequestPolicy for PanelNetworkPolicy {
    fn allows(&self, kind: PanelRequestKind, url: &str) -> bool {
        Self::allows(self, kind, url)
    }

    fn allows_redirect(&self, kind: PanelRequestKind, to: &str) -> bool {
        Self::allows_redirect(self, kind, to)
    }

    fn content_security_policy(&self) -> Option<String> {
        Some(Self::content_security_policy(self))
    }

    fn host_network_policy(&self) -> Option<conn_web_proto::NetworkPolicy> {
        Some(self.host_policy())
    }
}

impl PanelNetworkPolicy {
    /// The same isolation for the persistent CEF host, which derives it from the same two
    /// origins: [`conn_web_proto::NetworkPolicy::Panel`], one to one.
    #[must_use]
    pub fn host_policy(&self) -> conn_web_proto::NetworkPolicy {
        conn_web_proto::NetworkPolicy::Panel(conn_web_proto::PanelNetworkPolicy {
            mounted_origin: self.mounted_origin.clone(),
            bridge_origin: self.bridge_origin.clone(),
        })
    }

    /// Whether the panel is a static page its own bridge serves (`mounted_origin ==
    /// bridge_origin`, both set): such a page gets a memory-only profile of its own, so static
    /// panels open side by side, or parked, never share one. A panel with no mounted origin is
    /// never one, even with no bridge either.
    #[must_use]
    pub fn is_bridge_served(&self) -> bool {
        self.mounted_origin.is_some() && self.mounted_origin == self.bridge_origin
    }
}

/// `about:blank` and `about:srcdoc`: documents a WebView makes without a request.
fn is_inert_document(url: &url::Url) -> bool {
    url.scheme() == "about" && matches!(url.path(), "blank" | "srcdoc")
}

/// A URL of one of `schemes` with a host and no userinfo.
fn is_network(url: &url::Url, schemes: &[&str]) -> bool {
    schemes.contains(&url.scheme())
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

/// True when `url`'s origin tuple serializes to exactly `origin`.
fn same_origin(url: &url::Url, origin: Option<&str>) -> bool {
    let Some(origin) = origin else {
        return false;
    };
    let actual = url.origin();
    actual.is_tuple() && actual.ascii_serialization() == origin
}

#[cfg(test)]
mod tests {
    use super::PanelRequestKind::{Fetch, Navigation, Popup, Subframe, Subresource, WebSocket};
    use super::*;
    use crate::web_bridge::StaticAddonRoot;

    const BRIDGE: &str = "http://127.0.0.1:40000";

    fn config(
        external_url: Option<&str>,
        capabilities: &[&str],
        origins: &[&str],
    ) -> WebPanelConfig {
        WebPanelConfig {
            id: "fleet-tools".to_owned(),
            label: "Fleet tools".to_owned(),
            external_url: external_url.map(str::to_owned),
            is_preview_route: false,
            static_root: None,
            capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
            registered_origins: origins.iter().map(|origin| (*origin).to_owned()).collect(),
            requests_store: None,
            orbit_route: None,
        }
    }

    /// A hosted panel with the bridge switch at its registered `https` origin.
    fn hosted() -> PanelNetworkPolicy {
        PanelNetworkPolicy::for_panel(
            &config(
                Some("https://fleet-tools.example.test:8443/app?x=1"),
                &["api.send"],
                &["https://fleet-tools.example.test:8443"],
            ),
            Some(BRIDGE),
        )
    }

    /// A loopback dev panel with the bridge switch.
    fn dev() -> PanelNetworkPolicy {
        PanelNetworkPolicy::for_panel(
            &config(
                Some("http://127.0.0.1:5173/"),
                &["api.send"],
                &["http://127.0.0.1:5173"],
            ),
            Some(BRIDGE),
        )
    }

    const EVERY_KIND: [PanelRequestKind; 6] =
        [Navigation, Subframe, Subresource, Fetch, WebSocket, Popup];

    #[test]
    fn a_hosted_panel_reaches_its_exact_mounted_origin_and_its_bridge() {
        let policy = hosted();
        assert_eq!(
            policy.mounted_origin(),
            Some("https://fleet-tools.example.test:8443")
        );
        assert_eq!(policy.bridge_origin(), Some(BRIDGE));
        for kind in [Navigation, Subframe, Subresource, Fetch] {
            assert!(
                policy.allows(
                    kind,
                    "https://fleet-tools.example.test:8443/assets/app.js?v=2#x"
                ),
                "{kind:?} at the mounted origin"
            );
        }
        for kind in [Subresource, Fetch] {
            assert!(
                policy.allows(kind, &format!("{BRIDGE}/api/send")),
                "{kind:?} at the bridge"
            );
        }
        assert!(policy.allows(WebSocket, "wss://fleet-tools.example.test:8443/live"));
    }

    #[test]
    fn origins_compare_as_normalized_tuples() {
        let policy = PanelNetworkPolicy::for_panel(
            &config(
                Some("https://Panel.Example.Test/"),
                &["api.send"],
                &["https://panel.example.test"],
            ),
            Some(BRIDGE),
        );
        assert_eq!(policy.mounted_origin(), Some("https://panel.example.test"));
        assert!(policy.allows(Fetch, "https://PANEL.example.test:443/data"));
        assert!(policy.allows(WebSocket, "wss://panel.example.test:443/socket"));
        assert!(policy.allows(Fetch, " https://panel.example.test/padded "));
    }

    #[test]
    fn alternate_loopback_ports_and_hosts_are_refused() {
        for policy in [hosted(), dev()] {
            for url in [
                "http://127.0.0.1:40001/api/send",
                "http://127.0.0.1:5174/",
                "http://127.0.0.1/",
                "http://localhost:40000/api/send",
                "http://[::1]:40000/api/send",
                "https://127.0.0.1:40000/api/send",
                "http://0.0.0.0:40000/",
                "http://127.0.0.2:40000/",
            ] {
                for kind in EVERY_KIND {
                    assert!(!policy.allows(kind, url), "{kind:?} {url}");
                }
            }
            for url in [
                "ws://127.0.0.1:40001/",
                "ws://127.0.0.1:40000/",
                "ws://localhost:5173/",
            ] {
                assert!(!policy.allows(WebSocket, url), "{url}");
            }
        }
    }

    #[test]
    fn a_dev_panel_reaches_its_own_loopback_port_and_bridge_only() {
        let policy = dev();
        assert_eq!(policy.mounted_origin(), Some("http://127.0.0.1:5173"));
        assert!(policy.allows(Navigation, "http://127.0.0.1:5173/route"));
        assert!(policy.allows(WebSocket, "ws://127.0.0.1:5173/@vite/client"));
        assert!(!policy.allows(WebSocket, "wss://127.0.0.1:5173/@vite/client"));
        assert!(policy.allows(Fetch, "http://127.0.0.1:40000/api/send"));
        assert!(!policy.allows(Navigation, "http://127.0.0.1:40000/"));
        assert!(!policy.allows(Navigation, "http://localhost:5173/"));
    }

    #[test]
    fn cross_host_scheme_and_subdomain_tricks_are_refused() {
        let policy = hosted();
        for url in [
            "http://fleet-tools.example.test:8443/",
            "https://fleet-tools.example.test/",
            "https://fleet-tools.example.test:8444/",
            "https://evil.fleet-tools.example.test:8443/",
            "https://fleet-tools.example.test.evil.test:8443/",
            "https://example.test:8443/",
            "https://fleet-tools.example.test:8443@evil.test/",
            "https://user:pass@fleet-tools.example.test:8443/",
            "https://evil.test/?u=https://fleet-tools.example.test:8443",
            "https://evil.test/https://fleet-tools.example.test:8443/",
            "//fleet-tools.example.test:8443/",
            "/relative/path",
            "file:///etc/passwd",
            "ftp://fleet-tools.example.test:8443/",
            "javascript:alert(1)",
            "chrome://settings",
            "conn://panel",
            "",
            "not a url",
        ] {
            for kind in EVERY_KIND {
                assert!(!policy.allows(kind, url), "{kind:?} {url}");
            }
        }
        for url in [
            "ws://fleet-tools.example.test:8443/live",
            "wss://fleet-tools.example.test/live",
            "wss://evil.fleet-tools.example.test:8443/live",
            "wss://evil.test/live",
            "wss://user@fleet-tools.example.test:8443/live",
        ] {
            assert!(!policy.allows(WebSocket, url), "{url}");
        }
        assert!(
            !policy.allows(WebSocket, "https://fleet-tools.example.test:8443/live"),
            "a WebSocket handshake is a ws or wss URL"
        );
        assert!(
            !policy.allows(Fetch, "wss://fleet-tools.example.test:8443/live"),
            "fetch takes http(s) only"
        );
    }

    #[test]
    fn popups_are_refused_at_every_origin() {
        let policy = hosted();
        for url in [
            "https://fleet-tools.example.test:8443/other",
            "http://127.0.0.1:40000/",
            "https://github.com/hardimpactdev",
            "about:blank",
            "data:text/html,hi",
        ] {
            assert!(!policy.allows(Popup, url), "{url}");
        }
    }

    #[test]
    fn redirects_follow_the_same_rule_and_never_land_on_local_schemes() {
        let policy = hosted();
        assert!(policy.allows_redirect(Navigation, "https://fleet-tools.example.test:8443/login"));
        assert!(policy.allows_redirect(Fetch, "http://127.0.0.1:40000/api/send"));
        for (kind, url) in [
            (Navigation, "https://accounts.evil.test/login"),
            (Navigation, "http://127.0.0.1:40000/"),
            (Subframe, "http://127.0.0.1:40001/"),
            (Subresource, "https://cdn.example.test/app.js"),
            (Fetch, "http://127.0.0.1:40001/api/send"),
            (Fetch, "http://localhost:40000/api/send"),
            (WebSocket, "wss://evil.test/live"),
            (Navigation, "about:blank"),
            (Subresource, "data:text/javascript,alert(1)"),
            (Fetch, "blob:https://fleet-tools.example.test:8443/0f1e"),
            (Popup, "https://fleet-tools.example.test:8443/"),
        ] {
            assert!(!policy.allows_redirect(kind, url), "{kind:?} {url}");
        }
    }

    #[test]
    fn local_schemes_are_admitted_only_where_no_request_leaves() {
        let policy = hosted();
        for kind in [Navigation, Subframe] {
            assert!(policy.allows(kind, "about:blank"), "{kind:?}");
            assert!(policy.allows(kind, "about:srcdoc"), "{kind:?}");
            assert!(!policy.allows(kind, "about:version"), "{kind:?}");
            assert!(!policy.allows(kind, "data:text/html,hi"), "{kind:?}");
            assert!(
                !policy.allows(kind, "blob:https://fleet-tools.example.test:8443/0f1e"),
                "{kind:?}"
            );
        }
        for kind in [Subresource, Fetch] {
            assert!(
                policy.allows(kind, "data:image/png;base64,iVBORw0KGgo="),
                "{kind:?}"
            );
            assert!(
                policy.allows(kind, "blob:https://fleet-tools.example.test:8443/0f1e"),
                "{kind:?}"
            );
            assert!(
                !policy.allows(kind, "blob:https://evil.test/0f1e"),
                "{kind:?}"
            );
            assert!(!policy.allows(kind, "blob:null/0f1e"), "{kind:?}");
            assert!(!policy.allows(kind, "about:blank"), "{kind:?}");
        }
        assert!(!policy.allows(WebSocket, "data:text/plain,hi"));
    }

    #[test]
    fn a_bundled_panel_is_mounted_at_the_bridge_itself() {
        let mut bundled = config(None, &["api.send"], &[]);
        bundled.static_root = Some(StaticAddonRoot {
            root_dir: std::path::PathBuf::from("/tmp/fleet-tools"),
            entry_rel_path: "dist/index.html".to_owned(),
        });
        let policy = PanelNetworkPolicy::for_panel(&bundled, Some(BRIDGE));
        assert_eq!(policy.mounted_origin(), Some(BRIDGE));
        assert_eq!(policy.bridge_origin(), Some(BRIDGE));
        assert!(policy.allows(
            Navigation,
            "http://127.0.0.1:40000/panels/fleet-tools/dist/index.html"
        ));
        assert!(policy.allows(
            Subresource,
            "http://127.0.0.1:40000/panels/fleet-tools/dist/a.css"
        ));
        assert!(!policy.allows(
            Subresource,
            "http://127.0.0.1:40001/panels/fleet-tools/a.css"
        ));

        // Without the switch the bridge still serves the files, so the page still reaches it.
        let mut files_only = bundled;
        files_only.capabilities.clear();
        let policy = PanelNetworkPolicy::for_panel(&files_only, Some(BRIDGE));
        assert_eq!(policy.bridge_origin(), Some(BRIDGE));
    }

    #[test]
    fn the_bridge_is_admitted_only_when_the_page_may_hold_it() {
        // No bridge was started.
        let policy = PanelNetworkPolicy::for_panel(
            &config(
                Some("https://fleet-tools.example.test:8443/"),
                &["api.send"],
                &["https://fleet-tools.example.test:8443"],
            ),
            None,
        );
        assert_eq!(policy.bridge_origin(), None);
        assert!(!policy.allows(Fetch, "http://127.0.0.1:40000/api/send"));

        // The registration grants no bridge.
        let policy = PanelNetworkPolicy::for_panel(
            &config(
                Some("https://fleet-tools.example.test:8443/"),
                &[],
                &["https://fleet-tools.example.test:8443"],
            ),
            Some(BRIDGE),
        );
        assert_eq!(policy.bridge_origin(), None);
        assert!(!policy.allows(Fetch, "http://127.0.0.1:40000/api/send"));

        // A route override at an origin the registration does not name gets no bridge, and only
        // its own origin.
        let mut preview = config(
            Some("https://preview.example.test/"),
            &["api.send"],
            &["https://fleet-tools.example.test:8443"],
        );
        preview.is_preview_route = true;
        let policy = PanelNetworkPolicy::for_panel(&preview, Some(BRIDGE));
        assert_eq!(
            policy.mounted_origin(),
            Some("https://preview.example.test")
        );
        assert_eq!(policy.bridge_origin(), None);
        assert!(!policy.allows(Fetch, "https://fleet-tools.example.test:8443/"));

        // A bridge URL that is not a loopback http origin is never admitted.
        for bridge in [
            "https://127.0.0.1:40000",
            "http://bridge.example.test:40000",
            "http://user@127.0.0.1:40000",
            "ws://127.0.0.1:40000",
        ] {
            let policy = PanelNetworkPolicy::for_panel(
                &config(
                    Some("https://fleet-tools.example.test:8443/"),
                    &["api.send"],
                    &["https://fleet-tools.example.test:8443"],
                ),
                Some(bridge),
            );
            assert_eq!(policy.bridge_origin(), None, "{bridge}");
        }
    }

    #[test]
    fn an_invalid_mount_reaches_nothing_but_inert_documents() {
        for url in [
            "http://panel.example.test/",
            "ftp://panel.example.test/",
            "file:///tmp/index.html",
            "",
        ] {
            let policy = PanelNetworkPolicy::for_panel(&config(Some(url), &[], &[]), None);
            assert_eq!(policy.mounted_origin(), None, "{url}");
            assert!(policy.allows(Navigation, "about:blank"));
            assert!(!policy.allows(Navigation, url), "{url}");
            assert!(!policy.allows(Fetch, "http://127.0.0.1:40000/"), "{url}");
        }
        let empty = PanelNetworkPolicy::new(None, None);
        assert!(!empty.allows(Fetch, "https://panel.example.test/"));
        assert!(!empty.allows(Fetch, "blob:https://panel.example.test/1"));
    }

    #[test]
    fn the_nodes_relay_path_at_the_mounted_origin_is_admitted() {
        let mut row = config(
            Some("https://fleet-tools.example.test:8443/"),
            &["api.send"],
            &["https://fleet-tools.example.test:8443"],
        );
        row.orbit_route = Some(super::super::super::addons::OrbitRoute {
            project_id: 31,
            instance_id: 502,
        });
        let policy = PanelNetworkPolicy::for_panel(&row, Some(BRIDGE));
        let nodes = row
            .bridge_config()
            .nodes
            .expect("the bridged route binds the relay");
        assert_eq!(policy.mounted_origin(), Some(nodes.origin.as_str()));
        let endpoint = "wss://fleet-tools.example.test:8443/__conn/nodes-v1";
        #[cfg(feature = "panel-api")]
        assert_eq!(
            crate::nodes_relay::endpoint_for(&nodes.origin).as_deref(),
            Some(endpoint)
        );
        assert!(policy.allows(WebSocket, endpoint));
        assert!(policy.allows(Fetch, "http://127.0.0.1:40000/api/desktop-nodes/status"));
        assert!(!policy.allows(WebSocket, "wss://other.example.test:8443/__conn/nodes-v1"));
        assert!(!policy.allows(WebSocket, "ws://127.0.0.1:40000/__conn/nodes-v1"));
    }

    #[test]
    fn the_csp_names_exactly_the_origins_fetch_and_websockets_may_reach() {
        assert_eq!(
            hosted().content_security_policy(),
            "connect-src https://fleet-tools.example.test:8443 wss://fleet-tools.example.test:8443 http://127.0.0.1:40000 data: blob:"
        );
        assert_eq!(
            dev().content_security_policy(),
            "connect-src http://127.0.0.1:5173 ws://127.0.0.1:5173 http://127.0.0.1:40000 data: blob:"
        );
        let mut bundled = config(None, &["api.send"], &[]);
        bundled.static_root = Some(StaticAddonRoot {
            root_dir: std::path::PathBuf::from("/tmp/fleet-tools"),
            entry_rel_path: "index.html".to_owned(),
        });
        assert_eq!(
            PanelNetworkPolicy::for_panel(&bundled, Some(BRIDGE)).content_security_policy(),
            "connect-src http://127.0.0.1:40000 ws://127.0.0.1:40000 data: blob:"
        );
        assert_eq!(
            PanelNetworkPolicy::new(Some("https://panel.example.test"), None)
                .content_security_policy(),
            "connect-src https://panel.example.test wss://panel.example.test data: blob:"
        );
        assert_eq!(
            PanelNetworkPolicy::new(None, None).content_security_policy(),
            "connect-src 'none'"
        );
        // Chromium's hooks ask the policy itself; the CSP is the same rule.
        let policy: &dyn conn_web::RequestPolicy = &hosted();
        assert_eq!(
            policy.content_security_policy(),
            Some(hosted().content_security_policy())
        );
    }

    #[test]
    fn new_normalizes_and_validates_its_origins() {
        let policy = PanelNetworkPolicy::new(
            Some("https://Panel.Example.Test:443/index.html"),
            Some("http://127.0.0.1:40000/"),
        );
        assert_eq!(policy.mounted_origin(), Some("https://panel.example.test"));
        assert_eq!(policy.bridge_origin(), Some(BRIDGE));
        let refused = PanelNetworkPolicy::new(
            Some("http://panel.example.test"),
            Some("http://example.test:40000"),
        );
        assert_eq!(refused, PanelNetworkPolicy::new(None, None));
    }

    /// A profile registration served from its own address, as the bridge switch tests make one.
    fn registration(capabilities: &[&str]) -> WebPanelConfig {
        let addon =
            crate::addons::addon_from_orbit_panel(&conn_desktop::orbit::OrbitPanelDescriptor {
                id: "bridge-fixture".to_owned(),
                name: "Bridge fixture".to_owned(),
                icon: None,
                url: "https://bridge-fixture.example.test/app".to_owned(),
                preview_url: None,
                orbit_project: None,
                orbit_project_id: None,
                orbit_instance_id: None,
                needs_project: false,
                platforms: Vec::new(),
                capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
                webmcp: false,
                tools: Vec::new(),
            })
            .expect("a profile registration");
        WebPanelConfig::for_addon(&addon)
    }

    /// The bridge switch decides what the page's WebView may reach, through the same
    /// [`conn_web::RequestPolicy`] Chromium's hooks ask before a request leaves: with it, the
    /// registered origin and the panel's own started bridge; without it, the registered origin
    /// alone. Another loopback port, another host, a WebSocket to the bridge and every popup are
    /// refused either way.
    #[test]
    fn bridge_switch_holds_the_page_to_its_registered_origin_and_its_own_bridge() {
        use crate::web_bridge::{CAPABILITY_API_SEND, WebBridge};
        use conn_web::RequestPolicy;
        use std::sync::Arc;

        const ORIGIN: &str = "https://bridge-fixture.example.test";
        let bridged = registration(&[CAPABILITY_API_SEND]);
        let bridge = WebBridge::start_with_config(bridged.bridge_config()).expect("bridge");
        let bridge_url = bridge.url();
        let port = url::Url::parse(&bridge_url)
            .ok()
            .and_then(|url| url.port())
            .expect("the bridge listens on a loopback port");
        let other_port = format!("http://127.0.0.1:{}", port.wrapping_add(1));
        let policy: Arc<dyn RequestPolicy> =
            Arc::new(PanelNetworkPolicy::for_panel(&bridged, Some(&bridge_url)));
        assert!(policy.allows(Navigation, &format!("{ORIGIN}/app")));
        assert!(policy.allows(Fetch, &format!("{ORIGIN}/api/items")));
        assert!(policy.allows(Fetch, &format!("{bridge_url}/api/send")));
        assert!(policy.allows(Subresource, &format!("{bridge_url}/api/pull-requests/diff")));
        assert!(policy.allows_redirect(Fetch, &format!("{bridge_url}/api/send")));
        for (kind, url) in [
            (Fetch, format!("{other_port}/api/send")),
            (Subresource, format!("{other_port}/a.js")),
            (Navigation, format!("{bridge_url}/")),
            (WebSocket, bridge_url.replacen("http", "ws", 1)),
            (Fetch, "https://evil.example.test/".to_owned()),
            (Popup, format!("{ORIGIN}/app")),
        ] {
            assert!(!policy.allows(kind, &url), "{kind:?} {url}");
        }
        assert!(!policy.allows_redirect(Fetch, &format!("{other_port}/api/send")));

        for capabilities in [&[][..], &["conn.host.actions", "mcp.call"][..]] {
            let config = registration(capabilities);
            let policy = PanelNetworkPolicy::for_panel(&config, Some(&bridge_url));
            assert_eq!(policy.mounted_origin(), Some(ORIGIN), "{capabilities:?}");
            assert_eq!(policy.bridge_origin(), None, "{capabilities:?}: no bridge");
            assert!(!policy.allows(Fetch, &format!("{bridge_url}/api/send")));
        }
    }

    #[test]
    fn the_host_gets_the_same_two_origins() {
        let policy = PanelNetworkPolicy::new(
            Some("https://panel.test/app?x=1"),
            Some("http://127.0.0.1:4100/bridge"),
        );
        assert_eq!(
            policy.host_policy(),
            conn_web_proto::NetworkPolicy::Panel(conn_web_proto::PanelNetworkPolicy {
                mounted_origin: Some("https://panel.test".into()),
                bridge_origin: Some("http://127.0.0.1:4100".into()),
            })
        );
        let dyn_policy: &dyn conn_web::RequestPolicy = &policy;
        assert_eq!(dyn_policy.host_network_policy(), Some(policy.host_policy()));
        let unmounted = PanelNetworkPolicy::new(None, None);
        assert_eq!(
            unmounted.host_policy(),
            conn_web_proto::NetworkPolicy::Panel(conn_web_proto::PanelNetworkPolicy {
                mounted_origin: None,
                bridge_origin: None,
            })
        );
    }

    #[test]
    fn only_a_page_its_own_bridge_serves_is_bridge_served() {
        let bridge = "http://127.0.0.1:4100/";
        assert!(PanelNetworkPolicy::new(Some(bridge), Some(bridge)).is_bridge_served());
        assert!(
            !PanelNetworkPolicy::new(Some("https://panel.test"), Some(bridge)).is_bridge_served()
        );
        // `None == None` is not a static page.
        assert!(!PanelNetworkPolicy::new(None, None).is_bridge_served());
        assert!(!PanelNetworkPolicy::new(None, Some(bridge)).is_bridge_served());
    }
}
