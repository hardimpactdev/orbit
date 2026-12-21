//! Web panel isolation ([`conn_web_proto::NetworkPolicy::Panel`]), derived by the host.
//!
//! A controller names two origins; the host validates and normalizes them ([`PanelRules::new`])
//! and derives everything else itself, as `conn-panel-browser`'s in-process panel policy does:
//!
//! - **Unmounted panels.** A panel may start without a mounted origin. Its page then holds only
//!   `about:blank` and `about:srcdoc` documents, `data:` subresources and the bridge, and its
//!   `connect-src` names only the bridge (or `'none'`). It may be mounted once
//!   ([`PanelRules::may_become`]); it is never unmounted or moved to another origin.
//! - **Origins.** The mounted origin is `https` on any host, or `http` on `localhost`,
//!   `127.0.0.1` or `[::1]` only. The bridge origin is loopback `http` only. URLs with userinfo
//!   or without a host are refused. Origins compare as serialized origin tuples, never by prefix
//!   or substring.
//! - **Navigation and subframes:** the mounted origin over `http(s)`, or `about:blank` and
//!   `about:srcdoc`, which a view makes without a request.
//! - **Subresources and fetch/XHR:** the mounted origin or the bridge over `http(s)`, `data:`
//!   (no request leaves), or a `blob:` URL the mounted origin made.
//! - **WebSockets:** the mounted origin over `ws` for an `http` mount and `wss` for an `https`
//!   mount, on the same port. The bridge serves none.
//! - **Popups:** never. A user's new-tab click still reaches the controller when the page's
//!   popup policy is `request_tab`: the view hands it over without the page loading anything.
//! - **Redirects** must land on a network URL (`http(s)`, `ws(s)`) the request could have asked
//!   for itself.
//! - **Content-Security-Policy:** `connect-src` names exactly what fetch/XHR and WebSockets may
//!   reach, which holds the handshakes Chromium's request hooks never see. The view adds
//!   `worker-src blob:` and blanks scriptable XML documents.

use conn_web::RequestKind;
use conn_web_proto::PanelNetworkPolicy;
use std::net::{Ipv4Addr, Ipv6Addr};
use url::{Host, Url};

/// A validated panel policy with normalized origins. Which pages may share a persistent profile
/// is the registry's call (`panels_may_share`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PanelRules {
    mounted_origin: Option<String>,
    bridge_origin: Option<String>,
}

fn is_loopback_host(host: Option<Host<&str>>) -> bool {
    match host {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        None => false,
    }
}

fn has_userinfo(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// The serialized origin of `url`, when it is a tuple origin.
fn serialized_origin(url: &Url) -> Option<String> {
    let origin = url.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// The mounted origin of `raw`: `https` with a host, or loopback `http`; no userinfo.
fn mounted_origin(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    if has_userinfo(&url) || url.host().is_none() {
        return None;
    }
    match url.scheme() {
        "https" => serialized_origin(&url),
        "http" if is_loopback_host(url.host()) => serialized_origin(&url),
        _ => None,
    }
}

/// The bridge origin of `raw`: loopback `http`, no userinfo.
fn bridge_origin(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    (url.scheme() == "http" && !has_userinfo(&url) && is_loopback_host(url.host()))
        .then(|| serialized_origin(&url))
        .flatten()
}

/// A URL of one of `schemes` with a host and no userinfo.
fn is_network(url: &Url, schemes: &[&str]) -> bool {
    schemes.contains(&url.scheme()) && url.host().is_some() && !has_userinfo(url)
}

/// True when `url`'s origin tuple serializes to exactly `origin`.
fn same_origin(url: &Url, origin: Option<&str>) -> bool {
    origin.is_some_and(|origin| serialized_origin(url).as_deref() == Some(origin))
}

/// `about:blank` and `about:srcdoc`: documents a view makes without a request.
fn is_inert_document(url: &Url) -> bool {
    url.scheme() == "about" && matches!(url.path(), "blank" | "srcdoc")
}

impl PanelRules {
    /// Validates and normalizes `policy`; `None` when either origin is not one a panel may use.
    /// An absent mounted origin is valid: the panel is not mounted yet.
    #[must_use]
    pub fn new(policy: &PanelNetworkPolicy) -> Option<Self> {
        let mounted_origin = match policy.mounted_origin.as_deref() {
            None => None,
            Some(raw) => Some(mounted_origin(raw)?),
        };
        let bridge_origin = match policy.bridge_origin.as_deref() {
            None => None,
            Some(raw) => Some(bridge_origin(raw)?),
        };
        Some(Self {
            mounted_origin,
            bridge_origin,
        })
    }

    /// A panel not mounted yet and without a bridge: `about:blank`, `about:srcdoc` and `data:`
    /// only.
    #[must_use]
    pub fn unmounted() -> Self {
        Self {
            mounted_origin: None,
            bridge_origin: None,
        }
    }

    /// The normalized wire form.
    #[must_use]
    pub fn to_policy(&self) -> PanelNetworkPolicy {
        PanelNetworkPolicy {
            mounted_origin: self.mounted_origin.clone(),
            bridge_origin: self.bridge_origin.clone(),
        }
    }

    /// The normalized mounted origin, once the panel is mounted.
    #[must_use]
    pub fn mounted(&self) -> Option<&str> {
        self.mounted_origin.as_deref()
    }

    /// Whether the panel is served by its own bridge: mounted, at exactly the bridge's origin.
    /// Its static files and the bridge's API then share one origin, so its workers reaching the
    /// mounted origin reach that bridge too (its API still wants the page's bearer token).
    #[must_use]
    pub fn serves_itself(&self) -> bool {
        self.mounted_origin.is_some() && self.mounted_origin == self.bridge_origin
    }

    /// What the service and shared workers of a profile holding these rules may reach: the
    /// mounted origin, and never a bridge as such. Every page sharing a persistent profile is
    /// mounted at one origin, but each may hold a bridge of its own, and the profile's workers
    /// serve all of them. A panel served by its bridge ([`Self::serves_itself`]) shares its
    /// profile with no other bridge, so its workers still reach its mounted origin.
    #[must_use]
    pub fn for_workers(&self) -> Self {
        Self {
            mounted_origin: self.mounted_origin.clone(),
            bridge_origin: None,
        }
    }

    /// Whether a page under these rules may take `next` with `SetPolicy`: the same rules, or a
    /// first mount (no mounted origin to one) with the same bridge. A mounted panel is never
    /// unmounted or moved, and its bridge never changes.
    #[must_use]
    pub fn may_become(&self, next: &Self) -> bool {
        self == next
            || (self.mounted_origin.is_none()
                && next.mounted_origin.is_some()
                && self.bridge_origin == next.bridge_origin)
    }

    /// True when the page may load `url` as `kind`.
    #[must_use]
    pub fn allows(&self, kind: RequestKind, url: &str) -> bool {
        let Ok(parsed) = Url::parse(url.trim()) else {
            return false;
        };
        match kind {
            RequestKind::Popup => false,
            RequestKind::Navigation | RequestKind::Subframe => {
                is_inert_document(&parsed) || self.is_mounted_http(&parsed)
            }
            RequestKind::Subresource | RequestKind::Fetch => {
                parsed.scheme() == "data"
                    || self.is_mounted_blob(&parsed)
                    || self.is_mounted_http(&parsed)
                    || self.is_bridge_http(&parsed)
            }
            RequestKind::WebSocket => self.is_mounted_websocket(&parsed),
        }
    }

    /// True when a request of `kind` may follow a redirect to `to`: a network URL the page
    /// could have asked for as `kind` itself. A redirect to `data:`, `blob:` or `about:` is
    /// refused.
    #[must_use]
    pub fn allows_redirect(&self, kind: RequestKind, to: &str) -> bool {
        let network = Url::parse(to.trim())
            .is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https" | "ws" | "wss"));
        network && self.allows(kind, to)
    }

    /// `connect-src` with the mounted origin over `http(s)` and its `ws(s)`, the bridge, and
    /// `data:`/`blob:`: exactly what [`Self::allows`] admits for fetch/XHR and WebSockets. An
    /// unmounted panel without a bridge connects nowhere (`connect-src 'none'`).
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

    fn is_mounted_http(&self, url: &Url) -> bool {
        is_network(url, &["http", "https"]) && same_origin(url, self.mounted_origin.as_deref())
    }

    fn is_bridge_http(&self, url: &Url) -> bool {
        is_network(url, &["http"]) && same_origin(url, self.bridge_origin.as_deref())
    }

    fn is_mounted_blob(&self, url: &Url) -> bool {
        // `blob:https://panel.test/<uuid>` carries the origin that made it.
        url.scheme() == "blob" && same_origin(url, self.mounted_origin.as_deref())
    }

    fn is_mounted_websocket(&self, url: &Url) -> bool {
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
        // keeps the port identity.
        as_http.set_scheme(http_scheme).is_ok()
            && same_origin(&as_http, self.mounted_origin.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RequestKind::{Fetch, Navigation, Popup, Subframe, Subresource, WebSocket};

    fn rules(mounted: &str, bridge: Option<&str>) -> Option<PanelRules> {
        PanelRules::new(&PanelNetworkPolicy {
            mounted_origin: Some(mounted.to_owned()),
            bridge_origin: bridge.map(str::to_owned),
        })
    }

    fn dev() -> PanelRules {
        rules(
            "http://127.0.0.1:5173/app?x=1",
            Some("http://127.0.0.1:40000/"),
        )
        .expect("valid dev panel")
    }

    fn hosted() -> PanelRules {
        rules(
            "https://panel.example.test:8443",
            Some("http://127.0.0.1:40000"),
        )
        .expect("valid hosted panel")
    }

    #[test]
    fn origins_are_validated_and_normalized() {
        assert_eq!(
            dev().to_policy(),
            PanelNetworkPolicy {
                mounted_origin: Some("http://127.0.0.1:5173".into()),
                bridge_origin: Some("http://127.0.0.1:40000".into()),
            }
        );
        assert_eq!(
            rules("HTTPS://Panel.Test:443/x", None).and_then(|r| r.to_policy().mounted_origin),
            Some("https://panel.test".into())
        );
        for ok in [
            "http://localhost:3000",
            "http://[::1]:8080",
            "https://a.test",
        ] {
            assert!(rules(ok, None).is_some(), "{ok}");
        }
        for bad in [
            // Plain http only on loopback.
            "http://panel.test",
            "http://10.0.0.1:80",
            "ws://127.0.0.1:1",
            "file:///tmp/x",
            "data:text/html,x",
            // Userinfo and hostless URLs.
            "https://user@panel.test",
            "https://user:pw@panel.test",
            "http://u@127.0.0.1:1",
            "https:///",
            "about:blank",
            "not a url",
            "",
        ] {
            assert!(rules(bad, None).is_none(), "mounted {bad}");
        }
        for bad in [
            "https://127.0.0.1:40000",
            "http://panel.test:40000",
            "http://user@127.0.0.1:40000",
            "ws://127.0.0.1:40000",
        ] {
            assert!(
                rules("https://panel.test", Some(bad)).is_none(),
                "bridge {bad}"
            );
        }
    }

    #[test]
    fn documents_stay_on_the_mounted_origin() {
        let p = dev();
        for kind in [Navigation, Subframe] {
            assert!(p.allows(kind, "http://127.0.0.1:5173/next"));
            assert!(p.allows(kind, "about:blank"));
            assert!(p.allows(kind, "about:srcdoc"));
            assert!(!p.allows(kind, "http://127.0.0.1:5174/"), "another port");
            assert!(
                !p.allows(kind, "https://127.0.0.1:5173/"),
                "the other scheme"
            );
            assert!(
                !p.allows(kind, "http://localhost:5173/"),
                "another host name"
            );
            assert!(
                !p.allows(kind, "http://127.0.0.1:40000/"),
                "the bridge is no document"
            );
            assert!(!p.allows(kind, "http://u:p@127.0.0.1:5173/"), "userinfo");
            assert!(!p.allows(kind, "data:text/html,x"));
            assert!(!p.allows(kind, "https://third.party/"));
        }
    }

    #[test]
    fn resources_reach_the_mount_the_bridge_data_and_own_blobs() {
        let p = hosted();
        for kind in [Subresource, Fetch] {
            assert!(p.allows(kind, "https://panel.example.test:8443/app.js"));
            assert!(p.allows(kind, "http://127.0.0.1:40000/api"));
            assert!(p.allows(kind, "data:image/png;base64,AA=="));
            assert!(p.allows(kind, "blob:https://panel.example.test:8443/uuid"));
            assert!(!p.allows(kind, "blob:https://third.party/uuid"));
            assert!(
                !p.allows(kind, "https://panel.example.test/app.js"),
                "default port"
            );
            assert!(!p.allows(kind, "https://cdn.third.party/x.js"));
            assert!(!p.allows(kind, "http://127.0.0.1:40001/api"));
        }
    }

    #[test]
    fn websockets_follow_the_mount_scheme_and_port() {
        let p = dev();
        assert!(p.allows(WebSocket, "ws://127.0.0.1:5173/__conn/nodes-v1"));
        assert!(!p.allows(WebSocket, "wss://127.0.0.1:5173/x"));
        assert!(!p.allows(WebSocket, "ws://127.0.0.1:5174/x"));
        assert!(
            !p.allows(WebSocket, "ws://127.0.0.1:40000/x"),
            "the bridge serves none"
        );
        let p = hosted();
        assert!(p.allows(WebSocket, "wss://panel.example.test:8443/live"));
        assert!(!p.allows(WebSocket, "ws://panel.example.test:8443/live"));
        assert!(!p.allows(WebSocket, "wss://panel.example.test/live"));
        let default_port = rules("https://panel.test", None).expect("valid");
        assert!(default_port.allows(WebSocket, "wss://panel.test:443/x"));
        assert!(default_port.allows(WebSocket, "wss://panel.test/x"));
    }

    #[test]
    fn popups_and_inert_redirects_are_refused() {
        let p = dev();
        assert!(!p.allows(Popup, "http://127.0.0.1:5173/"));
        assert!(p.allows_redirect(Navigation, "http://127.0.0.1:5173/after"));
        assert!(!p.allows_redirect(Navigation, "about:blank"));
        assert!(!p.allows_redirect(Fetch, "data:text/plain,x"));
        assert!(!p.allows_redirect(Fetch, "blob:http://127.0.0.1:5173/uuid"));
        assert!(!p.allows_redirect(Subframe, "https://third.party/"));
        assert!(p.allows_redirect(WebSocket, "ws://127.0.0.1:5173/x"));
    }

    #[test]
    fn the_csp_names_exactly_the_connectable_origins() {
        assert_eq!(
            dev().content_security_policy(),
            "connect-src http://127.0.0.1:5173 ws://127.0.0.1:5173 http://127.0.0.1:40000 data: blob:"
        );
        assert_eq!(
            rules("http://127.0.0.1:40000/", Some("http://127.0.0.1:40000"))
                .expect("valid")
                .content_security_policy(),
            "connect-src http://127.0.0.1:40000 ws://127.0.0.1:40000 data: blob:",
            "a bridge-served panel names its origin once"
        );
        assert_eq!(
            hosted().content_security_policy(),
            "connect-src https://panel.example.test:8443 wss://panel.example.test:8443 \
             http://127.0.0.1:40000 data: blob:"
        );
    }

    fn unmounted(bridge: Option<&str>) -> PanelRules {
        PanelRules::new(&PanelNetworkPolicy {
            mounted_origin: None,
            bridge_origin: bridge.map(str::to_owned),
        })
        .expect("valid unmounted panel")
    }

    #[test]
    fn an_unmounted_panel_holds_inert_documents_data_and_the_bridge() {
        for p in [unmounted(None), unmounted(Some("http://127.0.0.1:40000/"))] {
            assert_eq!(p.mounted(), None);
            for kind in [Navigation, Subframe] {
                assert!(p.allows(kind, "about:blank"));
                assert!(p.allows(kind, "about:srcdoc"));
                assert!(!p.allows(kind, "http://127.0.0.1:5173/"));
                assert!(!p.allows(kind, "https://panel.test/"));
                assert!(!p.allows(kind, "data:text/html,x"));
                assert!(
                    !p.allows(kind, "http://127.0.0.1:40000/"),
                    "the bridge is no document"
                );
            }
            for kind in [Subresource, Fetch] {
                assert!(p.allows(kind, "data:image/png;base64,AA=="));
                assert!(!p.allows(kind, "https://panel.test/app.js"));
                assert!(!p.allows(kind, "http://127.0.0.1:5173/app.js"));
                assert!(!p.allows(kind, "blob:http://127.0.0.1:40000/uuid"));
                assert!(!p.allows(kind, "blob:null/uuid"));
            }
            assert!(!p.allows(WebSocket, "ws://127.0.0.1:40000/x"));
            assert!(!p.allows(WebSocket, "ws://127.0.0.1:5173/x"));
            assert!(!p.allows(Popup, "about:blank"));
            assert!(!p.allows_redirect(Navigation, "about:blank"));
        }
        let bridged = unmounted(Some("http://127.0.0.1:40000/"));
        for kind in [Subresource, Fetch] {
            assert!(bridged.allows(kind, "http://127.0.0.1:40000/api"));
            assert!(!bridged.allows(kind, "http://127.0.0.1:40001/api"));
        }
        assert!(!unmounted(None).allows(Fetch, "http://127.0.0.1:40000/api"));
        assert_eq!(
            unmounted(None).content_security_policy(),
            "connect-src 'none'"
        );
        assert_eq!(
            bridged.content_security_policy(),
            "connect-src http://127.0.0.1:40000 data: blob:"
        );
        assert_eq!(
            bridged.to_policy(),
            PanelNetworkPolicy {
                mounted_origin: None,
                bridge_origin: Some("http://127.0.0.1:40000".into()),
            }
        );
        assert!(
            PanelRules::new(&PanelNetworkPolicy {
                mounted_origin: Some("http://panel.test".into()),
                bridge_origin: None,
            })
            .is_none(),
            "a present origin must still be valid"
        );
    }

    #[test]
    fn a_panel_mounts_once_and_never_moves() {
        let bridge = Some("http://127.0.0.1:40000");
        let none = unmounted(bridge);
        let a = rules("https://a.test", bridge).expect("a");
        let b = rules("https://b.test", bridge).expect("b");
        assert!(none.may_become(&none), "no-op");
        assert!(a.may_become(&a), "no-op");
        assert!(none.may_become(&a), "None -> Some");
        assert!(!a.may_become(&none), "Some -> None");
        assert!(!a.may_become(&b), "Some(A) -> Some(B)");
        assert!(
            !none.may_become(&rules("https://a.test", None).expect("a")),
            "the bridge cannot change on mount"
        );
        assert!(!none.may_become(&unmounted(None)), "nor while unmounted");
    }
}
