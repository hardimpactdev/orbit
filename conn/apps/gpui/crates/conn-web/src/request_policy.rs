//! A view's network policy: what its page may load before a request leaves.
//!
//! A view made with a [`RequestPolicy`] ([`crate::BrowserView::create_with_policy`]) asks it about
//! every request Chromium is about to send for the page: main-frame and subframe navigations and
//! their redirects, subresources, fetch/XHR, WebSocket handshakes, and the requests of the page's
//! service and shared workers. A request the policy refuses is cancelled in the browser process,
//! so it never reaches the network. Popups never open in any view; a policy view's page cannot
//! make one either.
//!
//! Chromium's request hooks never see a WebSocket handshake, so a policy also names a
//! Content-Security-Policy ([`RequestPolicy::content_security_policy`]), whose `connect-src`
//! Chromium enforces in the page itself. The view adds it to every HTML document the page loads,
//! main frame and subframes, as the first element of the document's head; blob and `srcdoc`
//! documents and workers made from the page's blobs inherit it. An XML document (XHTML, SVG),
//! which could run script without the meta, loads empty in a policy view. A worker script loaded from a URL
//! would carry no such policy, so a policy view refuses every one (dedicated, shared and service
//! workers), in its hooks and with `worker-src blob:` in the same document policy (Chromium
//! fetches a service worker's script past the hooks): a panel makes its workers from blobs.
//!
//! Only Conn web panels get a policy. Browser tabs and the app's other pages are made without
//! one and load as they always have.

use std::fmt;

/// What a page is about to load, as the view's request hooks classify it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RequestKind {
    /// A main-frame navigation (link, form, `location`, reload, the host's own `load_url`).
    Navigation,
    /// A subframe (`<iframe>`, `<frame>`) document.
    Subframe,
    /// A script, style, image, font, media, worker script, or other subresource.
    Subresource,
    /// `fetch`, `XMLHttpRequest`, `EventSource`, or a beacon.
    Fetch,
    /// A WebSocket handshake (`ws://` or `wss://`).
    WebSocket,
    /// A new window (`window.open`, `target="_blank"`, a modified click).
    Popup,
}

/// Decides, for one view, which URLs its page may load.
///
/// The hooks call it on Chromium's IO and UI threads, so it must be cheap and must not block.
pub trait RequestPolicy: Send + Sync + fmt::Debug {
    /// True when the page may load `url` as `kind`.
    fn allows(&self, kind: RequestKind, url: &str) -> bool;

    /// True when a request of `kind` may follow a redirect to `to`. By default a redirect may
    /// land only where the page could have asked to go itself.
    fn allows_redirect(&self, kind: RequestKind, to: &str) -> bool {
        self.allows(kind, to)
    }

    /// A Content-Security-Policy the view adds to each HTML document of the page, such as
    /// `connect-src https://panel.test wss://panel.test`. Chromium enforces it in the page for
    /// requests the hooks cannot see: WebSocket handshakes, above all. `None` adds nothing.
    fn content_security_policy(&self) -> Option<String> {
        None
    }

    /// The same policy as the persistent CEF host enforces it, which evaluates plain data in its
    /// own process. `None` admits everything there, as an ordinary tab.
    fn host_network_policy(&self) -> Option<conn_web_proto::NetworkPolicy> {
        None
    }

    /// The policy the page's profile holds its service and shared workers to: their requests
    /// carry no browser, so the view's own hooks never see them, and one profile's workers serve
    /// every page in it. `None` holds them to this policy itself. A page whose own policy admits
    /// something its profile's workers must not reach (a web panel's own bridge) names a
    /// narrower one. The view holds the profile to it when the view is made; the policy may
    /// change what it admits later (a panel's first mount), as long as it stays cheap.
    fn worker_policy(&self) -> Option<std::sync::Arc<dyn RequestPolicy>> {
        None
    }
}

/// What a policy view's worker scripts may be: blobs only. A worker loaded from a URL (or a
/// service worker, whose script Chromium fetches past the request hooks) would carry none of the
/// page's policy.
pub(crate) const WORKER_SRC: &str = "worker-src blob:";

/// The Content-Security-Policy a policy view adds to each HTML document: the policy's own, then
/// [`WORKER_SRC`].
pub(crate) fn document_csp(policy: &dyn RequestPolicy) -> String {
    with_worker_src(policy.content_security_policy())
}

/// `own`, then [`WORKER_SRC`].
pub(crate) fn with_worker_src(own: Option<String>) -> String {
    match own {
        Some(own) if !own.trim().is_empty() => {
            format!("{}; {WORKER_SRC}", own.trim().trim_end_matches(';'))
        }
        _ => WORKER_SRC.to_owned(),
    }
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// What a policy view does to a document a frame loads, by its MIME type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DocumentTreatment {
    /// HTML: the view's Content-Security-Policy goes in as its first `<meta>`.
    InjectCsp,
    /// An XML document (XHTML, SVG, XSLT-styled XML) can run script but cannot carry the
    /// `<meta>`, so its body is dropped: the frame shows an empty document.
    Blank,
    /// Anything else (an image, a PDF, text) runs no script of its own.
    Leave,
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// How a policy view treats a frame document of MIME type `mime`.
pub(crate) fn document_treatment(mime: &str) -> DocumentTreatment {
    let mime = mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if mime == "text/html" {
        DocumentTreatment::InjectCsp
    } else if mime == "text/xml"
        || mime == "application/xml"
        || mime == "text/xsl"
        || mime.ends_with("+xml")
    {
        DocumentTreatment::Blank
    } else {
        DocumentTreatment::Leave
    }
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// The `<meta>` element that carries `policy` into a document.
pub(crate) fn csp_meta(policy: &str) -> String {
    let mut escaped = String::with_capacity(policy.len());
    for ch in policy.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    format!(r#"<meta http-equiv="Content-Security-Policy" content="{escaped}">"#)
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// Where in a document's first bytes `meta` goes: right after a leading `<!doctype …>`, so the
/// document keeps its rendering mode, or at the very start (after a byte-order mark) when the
/// document has none. Either way the HTML parser opens the head for it, and the page's own
/// `<html>` and `<head>` tags that follow merge into the same elements.
pub(crate) fn insert_csp_meta(head: &[u8], meta: &str) -> Vec<u8> {
    const BOM: &[u8] = b"\xEF\xBB\xBF";
    let start = if head.starts_with(BOM) { BOM.len() } else { 0 };
    let rest = &head[start..];
    let lead = rest
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(rest.len());
    let doctype = rest[lead..]
        .get(..9)
        .is_some_and(|tag| tag.eq_ignore_ascii_case(b"<!doctype"));
    let at = if doctype {
        rest[lead..]
            .iter()
            .position(|byte| *byte == b'>')
            .map_or(start, |end| start + lead + end + 1)
    } else {
        start
    };
    let mut out = Vec::with_capacity(head.len() + meta.len());
    out.extend_from_slice(&head[..at]);
    out.extend_from_slice(meta.as_bytes());
    out.extend_from_slice(&head[at..]);
    out
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// The kind of a request Chromium is about to send, from its scheme and Chromium's resource
/// type. A `ws:`/`wss:` URL is a WebSocket handshake whatever type Chromium gives it.
pub(crate) fn classify(url: &str, resource: ResourceClass) -> RequestKind {
    let scheme = url
        .trim_start()
        .split_once(':')
        .map(|(scheme, _)| scheme.to_ascii_lowercase());
    if matches!(scheme.as_deref(), Some("ws" | "wss")) {
        return RequestKind::WebSocket;
    }
    match resource {
        ResourceClass::MainFrame => RequestKind::Navigation,
        ResourceClass::SubFrame => RequestKind::Subframe,
        ResourceClass::Fetch => RequestKind::Fetch,
        ResourceClass::Worker | ResourceClass::Other => RequestKind::Subresource,
    }
}

#[cfg(any(all(target_os = "macos", feature = "cef"), test))]
/// The part of Chromium's resource type the policy cares about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResourceClass {
    MainFrame,
    SubFrame,
    /// fetch/XHR/`EventSource`, beacons and CSP reports.
    Fetch,
    /// A dedicated, shared or service worker's script.
    Worker,
    /// Everything else: scripts, styles, images, fonts, media, workers, prefetches, favicons.
    Other,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn websocket_urls_are_websockets_whatever_the_resource_type() {
        for url in [
            "ws://127.0.0.1:1/x",
            "WSS://panel.test/live",
            " wss://a.test",
        ] {
            for resource in [
                ResourceClass::MainFrame,
                ResourceClass::SubFrame,
                ResourceClass::Fetch,
                ResourceClass::Worker,
                ResourceClass::Other,
            ] {
                assert_eq!(classify(url, resource), RequestKind::WebSocket, "{url}");
            }
        }
    }

    #[test]
    fn the_csp_meta_goes_after_the_doctype_or_first() {
        let meta = csp_meta("connect-src https://panel.test");
        assert_eq!(
            meta,
            r#"<meta http-equiv="Content-Security-Policy" content="connect-src https://panel.test">"#
        );
        let out = insert_csp_meta(b"<!DOCTYPE html>\n<html><head>", &meta);
        assert_eq!(
            String::from_utf8(out).expect("utf-8"),
            format!("<!DOCTYPE html>{meta}\n<html><head>")
        );
        let out = insert_csp_meta(b"\xEF\xBB\xBF  <!doctype html><p>x", &meta);
        assert_eq!(
            out,
            [
                &b"\xEF\xBB\xBF  <!doctype html>"[..],
                meta.as_bytes(),
                b"<p>x"
            ]
            .concat()
        );
        let out = insert_csp_meta(b"<html><p>x", &meta);
        assert_eq!(out, [meta.as_bytes(), b"<html><p>x"].concat());
        let out = insert_csp_meta(b"\xEF\xBB\xBF<p>x", &meta);
        assert_eq!(
            out,
            [&b"\xEF\xBB\xBF"[..], meta.as_bytes(), b"<p>x"].concat()
        );
        assert_eq!(insert_csp_meta(b"", &meta), meta.as_bytes());
        // A doctype cut off in the first bytes puts the meta first rather than inside it.
        let out = insert_csp_meta(b"<!doctype ht", &meta);
        assert_eq!(out, [meta.as_bytes(), b"<!doctype ht"].concat());
    }

    #[derive(Debug)]
    struct Csp(Option<&'static str>);

    impl RequestPolicy for Csp {
        fn allows(&self, _kind: RequestKind, _url: &str) -> bool {
            false
        }

        fn content_security_policy(&self) -> Option<String> {
            self.0.map(str::to_owned)
        }
    }

    #[test]
    fn a_policy_document_allows_only_blob_workers() {
        assert_eq!(document_csp(&Csp(None)), "worker-src blob:");
        assert_eq!(document_csp(&Csp(Some("  "))), "worker-src blob:");
        assert_eq!(
            document_csp(&Csp(Some("connect-src https://panel.test;"))),
            "connect-src https://panel.test; worker-src blob:"
        );
    }

    #[test]
    fn html_gets_the_csp_and_scriptable_xml_is_blanked() {
        assert_eq!(
            document_treatment("text/html"),
            DocumentTreatment::InjectCsp
        );
        assert_eq!(
            document_treatment("Text/HTML; charset=utf-8"),
            DocumentTreatment::InjectCsp
        );
        for mime in [
            "application/xhtml+xml",
            "image/svg+xml",
            "text/xml",
            "application/xml",
            "text/xsl",
            "application/rss+xml",
        ] {
            assert_eq!(document_treatment(mime), DocumentTreatment::Blank, "{mime}");
        }
        for mime in [
            "image/png",
            "application/pdf",
            "text/plain",
            "application/json",
            "",
        ] {
            assert_eq!(document_treatment(mime), DocumentTreatment::Leave, "{mime}");
        }
    }

    #[test]
    fn the_csp_meta_escapes_its_policy() {
        assert_eq!(
            csp_meta(r#"a"><script>&"#),
            r#"<meta http-equiv="Content-Security-Policy" content="a&quot;&gt;&lt;script&gt;&amp;">"#
        );
    }

    #[test]
    fn resource_types_map_to_request_kinds() {
        let url = "https://panel.test/x";
        assert_eq!(
            classify(url, ResourceClass::MainFrame),
            RequestKind::Navigation
        );
        assert_eq!(
            classify(url, ResourceClass::SubFrame),
            RequestKind::Subframe
        );
        assert_eq!(classify(url, ResourceClass::Fetch), RequestKind::Fetch);
        assert_eq!(
            classify(url, ResourceClass::Other),
            RequestKind::Subresource
        );
        assert_eq!(
            classify(url, ResourceClass::Worker),
            RequestKind::Subresource
        );
        assert_eq!(
            classify("wsx://panel.test", ResourceClass::Other),
            RequestKind::Subresource
        );
    }
}
