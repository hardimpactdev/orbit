//! Which page requests become Conn browser tabs (Conn's `previewWindowOpenAction`). A link with
//! `target=_blank`, or one opened with Cmd or the middle button, asks for a new tab; Conn opens
//! it as a peer browser tab. The view is windowless, so it cannot show a popup window.
//!
//! CEF asks in two places. `OnBeforePopup` covers `target=_blank` and `window.open`; it is
//! always suppressed, and a tab opens only for a user gesture, so a script cannot open tabs on
//! its own. `OnOpenURLFromTab` covers Cmd-click and middle-click on ordinary links; a tab
//! request there is consumed so the page does not also navigate.
//!
//! A view held to one origin (a Conn web panel) also passes every main-frame navigation and
//! redirect through [`before_browse`], which `OnBeforeBrowse` runs before the load commits.
//!
//! A view made with a [`RequestPolicy`] (a Conn web panel) asks it about every request before it
//! leaves: [`before_browse`] for each frame's navigations and redirects, [`admits_request`] for
//! every resource request Chromium is about to send, and [`admits_redirect`] for each redirect a
//! resource request follows. A view without a policy (a Browser tab) is never restricted here.
//! Popups never open, with or without a policy; a policy view still hands a user's new-tab click
//! to the host as an ordinary Browser tab, which the panel's page itself never loads.

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
use crate::request_policy::{RequestKind, RequestPolicy};

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// How the page asked to open the URL (the parts of CEF's `WindowOpenDisposition` that matter).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Disposition {
    ForegroundTab,
    BackgroundTab,
    Other,
}

/// A page's request for a new browser tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewTabRequest {
    pub url: String,
    /// Opened behind the current tab (Cmd-click, middle click).
    pub background: bool,
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// What to do with a request CEF hands over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Decision {
    /// The tab to open, if any.
    pub(crate) tab: Option<NewTabRequest>,
    /// Stop CEF's own handling (the popup, or the navigation).
    pub(crate) cancel: bool,
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
fn is_web_url(url: &str) -> bool {
    let lower = url.trim_start().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// The tab a request asks for: a tab disposition, an `http(s)` URL (`POPUP_PROTOCOLS`) and a
/// user gesture.
fn new_tab_for(disposition: Disposition, url: &str, user_gesture: bool) -> Option<NewTabRequest> {
    let background = match disposition {
        Disposition::ForegroundTab => false,
        Disposition::BackgroundTab => true,
        Disposition::Other => return None,
    };
    (user_gesture && is_web_url(url)).then(|| NewTabRequest {
        url: url.trim().to_owned(),
        background,
    })
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// `OnBeforePopup`: every popup is suppressed; a tab opens as [`new_tab_for`] allows.
pub(crate) fn before_popup(disposition: Disposition, url: &str, user_gesture: bool) -> Decision {
    Decision {
        tab: new_tab_for(disposition, url, user_gesture),
        cancel: true,
    }
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// `OnOpenURLFromTab`: a tab request for an `http(s)` URL is Conn's, so CEF's handling stops
/// (with or without a gesture); anything else goes on as CEF would.
pub(crate) fn open_url_from_tab(
    disposition: Disposition,
    url: &str,
    user_gesture: bool,
) -> Decision {
    let tab_request = disposition != Disposition::Other && is_web_url(url);
    Decision {
        tab: new_tab_for(disposition, url, user_gesture),
        cancel: tab_request,
    }
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// Whether `url` is on `origin` (`scheme://host[:port]`).
fn on_origin(url: &str, origin: &str) -> bool {
    url::Url::parse(url.trim()).is_ok_and(|parsed| {
        let found = parsed.origin();
        found.is_tuple() && found.ascii_serialization() == origin
    })
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// `OnBeforeBrowse` for a view held to `origin` and to `policy`: a main-frame navigation or
/// redirect off `origin` is cancelled, and so is any frame's navigation or redirect `policy`
/// refuses. A user's click on such a link in the main frame opens it as a browser tab instead; a
/// redirect, a subframe, or a script's navigation opens nothing. Views with neither go on.
pub(crate) fn before_browse(
    origin: Option<&str>,
    policy: Option<&dyn RequestPolicy>,
    url: &str,
    main_frame: bool,
    user_gesture: bool,
    redirect: bool,
) -> Decision {
    let off_origin = main_frame && origin.is_some_and(|origin| !on_origin(url, origin));
    let kind = if main_frame {
        RequestKind::Navigation
    } else {
        RequestKind::Subframe
    };
    let refused = policy.is_some_and(|policy| {
        if redirect {
            !policy.allows_redirect(kind, url)
        } else {
            !policy.allows(kind, url)
        }
    });
    let cancel = off_origin || refused;
    Decision {
        tab: (cancel && main_frame && !redirect)
            .then(|| new_tab_for(Disposition::ForegroundTab, url, user_gesture))
            .flatten(),
        cancel,
    }
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// `OnBeforeResourceLoad`: whether a request of `kind` for `url` may leave. Every request goes
/// for a view without a policy.
pub(crate) fn admits_request(
    policy: Option<&dyn RequestPolicy>,
    kind: RequestKind,
    url: &str,
) -> bool {
    policy.is_none_or(|policy| policy.allows(kind, url))
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// `OnBeforeResourceLoad` for a worker's script loaded from a URL: only a view without a policy
/// loads one. The page's Content-Security-Policy, which holds WebSockets the hooks cannot see,
/// never reaches a worker loaded from a URL, so a policy view's workers must come from blobs,
/// which inherit it.
pub(crate) fn admits_worker_script(policy: Option<&dyn RequestPolicy>) -> bool {
    policy.is_none()
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// `OnResourceRedirect`: whether a request of `kind` may follow its redirect to `to`.
pub(crate) fn admits_redirect(
    policy: Option<&dyn RequestPolicy>,
    kind: RequestKind,
    to: &str,
) -> bool {
    policy.is_none_or(|policy| policy.allows_redirect(kind, to))
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// Where a refused resource redirect is sent instead: a URL no network loader can fetch, which
/// the view's own hooks refuse again, so the redirect fails without a request leaving.
pub(crate) const REFUSED_REDIRECT_URL: &str = "conn-refused://redirect/";

#[cfg(test)]
mod tests {
    use super::*;

    fn tab(url: &str, background: bool) -> Option<NewTabRequest> {
        Some(NewTabRequest {
            url: url.into(),
            background,
        })
    }

    #[test]
    fn target_blank_links_with_a_gesture_open_tabs() {
        assert_eq!(
            before_popup(Disposition::ForegroundTab, "https://a.dev/x", true),
            Decision {
                tab: tab("https://a.dev/x", false),
                cancel: true
            }
        );
        assert_eq!(
            before_popup(Disposition::BackgroundTab, "HTTP://localhost:3000", true).tab,
            tab("HTTP://localhost:3000", true)
        );
    }

    #[test]
    fn scripted_window_open_without_a_gesture_is_suppressed() {
        // `window.open(url, "_blank")` from a timer or load handler.
        assert_eq!(
            before_popup(Disposition::ForegroundTab, "https://a.dev", false),
            Decision {
                tab: None,
                cancel: true
            }
        );
        // The same call from a click opens a tab.
        assert_eq!(
            before_popup(Disposition::ForegroundTab, "https://a.dev", true).tab,
            tab("https://a.dev", false)
        );
    }

    #[test]
    fn popups_and_other_schemes_stay_suppressed() {
        for (disposition, url) in [
            (Disposition::Other, "https://a.dev"),
            (Disposition::ForegroundTab, "about:blank"),
            (Disposition::ForegroundTab, "javascript:alert(1)"),
        ] {
            assert_eq!(
                before_popup(disposition, url, true),
                Decision {
                    tab: None,
                    cancel: true
                }
            );
        }
    }

    #[test]
    fn modified_clicks_on_ordinary_links_open_tabs_and_stop_the_navigation() {
        // Cmd-click: background tab; Cmd-Shift-click: foreground tab.
        assert_eq!(
            open_url_from_tab(Disposition::BackgroundTab, "https://a.dev/b", true),
            Decision {
                tab: tab("https://a.dev/b", true),
                cancel: true
            }
        );
        assert_eq!(
            open_url_from_tab(Disposition::ForegroundTab, "https://a.dev/f", true),
            Decision {
                tab: tab("https://a.dev/f", false),
                cancel: true
            }
        );
        // Without a gesture no tab opens, and the page does not navigate either.
        assert_eq!(
            open_url_from_tab(Disposition::ForegroundTab, "https://a.dev", false),
            Decision {
                tab: None,
                cancel: true
            }
        );
    }

    #[test]
    fn other_open_url_requests_go_on_as_cef_would() {
        for (disposition, url) in [
            (Disposition::Other, "https://a.dev"),
            (Disposition::BackgroundTab, "mailto:a@b.dev"),
        ] {
            assert_eq!(
                open_url_from_tab(disposition, url, true),
                Decision {
                    tab: None,
                    cancel: false
                }
            );
        }
    }

    #[test]
    fn a_view_held_to_an_origin_never_leaves_it_in_the_main_frame() {
        let origin = Some("https://orbit-panel.test");
        let go_on = Decision {
            tab: None,
            cancel: false,
        };
        // On the origin, any path, query or fragment goes on.
        assert_eq!(
            before_browse(
                origin,
                None,
                "https://orbit-panel.test/nodes?x=1#a",
                true,
                true,
                false
            ),
            go_on
        );
        // A click off the origin opens a browser tab; the panel stays.
        assert_eq!(
            before_browse(origin, None, "https://example.com/docs", true, true, false),
            Decision {
                tab: tab("https://example.com/docs", false),
                cancel: true
            }
        );
        // A redirect, a script's navigation, a look-alike host, another scheme or port, and
        // non-web schemes are cancelled without a tab.
        for (url, gesture, redirect) in [
            ("https://example.com/", true, true),
            ("https://example.com/", false, false),
            ("https://orbit-panel.test.evil.com/", false, false),
            ("http://orbit-panel.test/", false, true),
            ("https://orbit-panel.test:8443/", false, false),
            ("data:text/html,hi", true, false),
            ("file:///etc/hosts", true, false),
            ("about:blank", false, false),
        ] {
            assert_eq!(
                before_browse(origin, None, url, true, gesture, redirect),
                Decision {
                    tab: None,
                    cancel: true
                },
                "{url}"
            );
        }
        // Subframes and views without an origin are not held.
        assert_eq!(
            before_browse(origin, None, "https://example.com/", false, true, false),
            go_on
        );
        assert_eq!(
            before_browse(None, None, "https://example.com/", true, true, false),
            go_on
        );
    }

    /// The rule a panel's policy follows, kept small: navigations at the mounted origin, fetches
    /// there or at the bridge, WebSockets at the mounted origin, never a popup.
    #[derive(Debug)]
    struct Lock;

    impl RequestPolicy for Lock {
        fn allows(&self, kind: RequestKind, url: &str) -> bool {
            let mounted = on_origin(url, "https://panel.test");
            let bridge = on_origin(url, "http://127.0.0.1:40000");
            match kind {
                RequestKind::Navigation | RequestKind::Subframe => mounted,
                RequestKind::Subresource | RequestKind::Fetch => mounted || bridge,
                RequestKind::WebSocket => url.starts_with("wss://panel.test/"),
                RequestKind::Popup => false,
            }
        }
    }

    const GO_ON: Decision = Decision {
        tab: None,
        cancel: false,
    };
    const STOP: Decision = Decision {
        tab: None,
        cancel: true,
    };

    #[test]
    fn a_policy_view_admits_only_what_its_policy_allows_before_a_request_leaves() {
        let policy: Option<&dyn RequestPolicy> = Some(&Lock);
        for (kind, url) in [
            (RequestKind::Navigation, "https://panel.test/route"),
            (RequestKind::Subresource, "https://panel.test/app.js"),
            (RequestKind::Fetch, "http://127.0.0.1:40000/api/send"),
            (RequestKind::WebSocket, "wss://panel.test/live"),
        ] {
            assert!(admits_request(policy, kind, url), "{kind:?} {url}");
        }
        for (kind, url) in [
            (RequestKind::Navigation, "http://127.0.0.1:40000/"),
            (RequestKind::Subframe, "https://evil.test/frame"),
            (RequestKind::Subresource, "https://cdn.evil.test/app.js"),
            (RequestKind::Subresource, "http://127.0.0.1:40001/a.png"),
            (RequestKind::Fetch, "http://127.0.0.1:40001/api/send"),
            (RequestKind::WebSocket, "ws://127.0.0.1:40001/"),
            (RequestKind::Popup, "https://panel.test/"),
        ] {
            assert!(!admits_request(policy, kind, url), "{kind:?} {url}");
        }
        assert!(admits_redirect(
            policy,
            RequestKind::Fetch,
            "https://panel.test/next"
        ));
        assert!(!admits_redirect(
            policy,
            RequestKind::Subresource,
            "http://127.0.0.1:40001/a.js"
        ));
        assert!(
            !admits_request(policy, RequestKind::Subresource, REFUSED_REDIRECT_URL),
            "the refused-redirect URL is refused again"
        );
        assert!(
            !admits_worker_script(policy),
            "a worker script from a URL would escape the page's CSP"
        );
    }

    #[test]
    fn a_policy_view_cancels_refused_navigations_in_every_frame() {
        let policy: Option<&dyn RequestPolicy> = Some(&Lock);
        let origin = Some("https://panel.test");
        assert_eq!(
            before_browse(origin, policy, "https://panel.test/a", true, false, false),
            GO_ON
        );
        assert_eq!(
            before_browse(origin, policy, "https://panel.test/f", false, false, false),
            GO_ON
        );
        // A subframe off the policy is cancelled and never offered as a tab.
        assert_eq!(
            before_browse(origin, policy, "https://evil.test/f", false, true, false),
            STOP
        );
        // A subframe redirect, and a main-frame redirect to the bridge, are cancelled.
        assert_eq!(
            before_browse(origin, policy, "https://evil.test/f", false, false, true),
            STOP
        );
        assert_eq!(
            before_browse(origin, policy, "http://127.0.0.1:40000/", true, false, true),
            STOP
        );
        // A user's click off the panel still becomes an ordinary Browser tab.
        assert_eq!(
            before_browse(origin, policy, "https://github.com/x", true, true, false),
            Decision {
                tab: tab("https://github.com/x", false),
                cancel: true
            }
        );
        // The policy alone holds the main frame, without an origin hold.
        assert_eq!(
            before_browse(None, policy, "https://evil.test/", true, false, false),
            STOP
        );
    }

    #[test]
    fn a_policy_view_never_opens_a_popup() {
        // A scripted popup opens nothing; a user's new-tab click is handed to the host as a
        // Browser tab, and CEF's own popup is always cancelled.
        assert_eq!(
            before_popup(Disposition::ForegroundTab, "https://evil.test/", false),
            STOP
        );
        assert_eq!(
            before_popup(Disposition::Other, "https://panel.test/", true),
            STOP
        );
        assert!(before_popup(Disposition::ForegroundTab, "https://github.com/", true).cancel);
    }

    #[test]
    fn a_browser_tab_without_a_policy_is_never_restricted() {
        // Browser tabs are made without a policy or an origin hold: every request, redirect and
        // navigation goes on, in every frame, at any origin or loopback port.
        for kind in [
            RequestKind::Navigation,
            RequestKind::Subframe,
            RequestKind::Subresource,
            RequestKind::Fetch,
            RequestKind::WebSocket,
        ] {
            for url in [
                "https://example.com/",
                "http://127.0.0.1:40001/api",
                "ws://127.0.0.1:40001/socket",
                "data:text/html,hi",
            ] {
                assert!(admits_request(None, kind, url), "{kind:?} {url}");
                assert!(admits_redirect(None, kind, url), "{kind:?} {url}");
            }
        }
        for (url, main_frame, gesture, redirect) in [
            ("https://example.com/", true, false, false),
            ("https://example.com/", true, false, true),
            ("http://127.0.0.1:40001/", false, false, false),
            ("https://evil.test/", false, false, true),
        ] {
            assert_eq!(
                before_browse(None, None, url, main_frame, gesture, redirect),
                GO_ON,
                "{url}"
            );
        }
        assert!(admits_worker_script(None), "a Browser tab's workers load");
        // Their new-tab links still open tabs as before.
        assert_eq!(
            before_popup(Disposition::ForegroundTab, "https://a.dev/", true).tab,
            tab("https://a.dev/", false)
        );
    }
}
