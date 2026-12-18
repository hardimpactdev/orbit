//! Where a browser tab's toolbar data comes from, and in what order it counts
//! (`apps/desktop/src/preview/LaravelToolbarPreload.ts`, `ResponseHeaderRelay.ts`,
//! `apps/web/src/laravelToolbar/bridge.ts`).
//!
//! Three sources feed a tab:
//! - the page's own data: `window.__LARAVEL_TOOLBAR_DATA__` on DOMContentLoaded and the
//!   `laravel-toolbar:update` events of its fetch/XHR calls;
//! - the response headers `x-toolbar` / `x-toolbar-summary`, read natively, for pages with a CSP
//!   that get no inline data. The document's payload waits for the page; fetch/XHR payloads go
//!   straight through once the document's source is known;
//! - nothing: a page that is not a Laravel page clears the tab (`none`).
//!
//! [`ToolbarFeed`] orders them; [`apply_message`] writes the result to the [`ToolbarStore`].

use serde_json::Value;

use super::model::{ToolbarData, ToolbarHistoryRow};
use super::store::ToolbarStore;
use crate::headers::{ToolbarHeaderPayload, decode_toolbar_headers, minimal_toolbar_row};

/// Hides the page's own toolbar while the client draws it under the page
/// (`HIDE_PAGE_TOOLBAR_CSS`). Only nckrtl/laravel-toolbar draws one (in this shadow host);
/// php-data-bridge 0.3.1 draws none, so on its pages the rule matches nothing.
pub const HIDE_PAGE_TOOLBAR_CSS: &str =
    "#laravel-toolbar-shadow-host { display: none !important; }";

/// What the client tells the page's toolbar it is hosted by (`__LARAVEL_TOOLBAR_HOST__`): from
/// laravel-toolbar 0.3.7 on, the page then reports requests but draws no bar of its own.
/// php-data-bridge 0.3.1 never reads it: its page script only sets
/// `__LARAVEL_TOOLBAR_DATA__` and turns fetch/XHR headers into `laravel-toolbar:update` events,
/// so the bar under the page is the only one either way.
pub const TOOLBAR_HOST_NAME: &str = "Conn";

/// The in-page request a summary's full payload comes from: a same-origin fetch, so the session
/// cookie applies. The toolbar answers `{ summary, raw }`; `raw` is the payload. Always a path:
/// the page's own origin serves it.
#[must_use]
pub fn details_path(id: &str) -> String {
    format!("/_toolbar/requests/{}", encode_component(id))
}

fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Two URLs of the same document: only the fragment may differ (`sameDocumentUrl`).
#[must_use]
pub fn same_document_url(a: &str, b: &str) -> bool {
    let strip = |url: &str| url.split('#').next().unwrap_or(url).to_owned();
    strip(a) == strip(b)
}

/// The toolbar payload of one response, with a summary without a row given one made from the
/// request (`toolbarPayloadFromResponse`).
#[must_use]
pub fn payload_from_response(
    full: Option<&str>,
    summary: Option<&str>,
    method: &str,
    url: &str,
) -> Option<ToolbarHeaderPayload> {
    match decode_toolbar_headers(full, summary)? {
        ToolbarHeaderPayload::Summary { id, row: None } => {
            let row = minimal_toolbar_row(&id, Some(method), Some(url));
            Some(ToolbarHeaderPayload::Summary { id, row: Some(row) })
        }
        other => Some(other),
    }
}

/// What a tab's toolbar is told (`{ kind, data }` of the preload).
#[derive(Debug, Clone, PartialEq)]
pub enum ToolbarMessage {
    /// A full page load: start over from the document's payload.
    Page(ToolbarData),
    /// The document's payload was too big for a header: show its row now; the bar loads the
    /// details through [`details_path`].
    PageSummary {
        request_id: String,
        history_row: Option<ToolbarHistoryRow>,
    },
    /// A later request: a full payload, or `{ request_id, history_row }` for a summary.
    Update(ToolbarData),
    /// The page left Laravel or reloaded without the toolbar.
    None,
}

/// Which kind of response a header payload came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseKind {
    /// The main frame's document (redirects pass through; the last response is the document's).
    Document,
    /// A fetch or XHR.
    Fetch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeaderUpdates {
    /// The document's source is not known yet: updates wait.
    Pending,
    /// The page sends no inline data: the headers carry the requests.
    Relay,
    /// The page reports its own requests: the headers are ignored.
    Ignore,
}

#[derive(Debug, Clone)]
struct DocumentResponse {
    url: String,
    /// Taken once, for this document only.
    payload: Option<ToolbarHeaderPayload>,
}

/// One browser tab's feed.
#[derive(Debug)]
pub struct ToolbarFeed {
    updates: HeaderUpdates,
    pending: Vec<ToolbarHeaderPayload>,
    document: Option<DocumentResponse>,
}

impl Default for ToolbarFeed {
    fn default() -> Self {
        Self {
            updates: HeaderUpdates::Pending,
            pending: Vec::new(),
            document: None,
        }
    }
}

fn relay(payload: ToolbarHeaderPayload) -> ToolbarMessage {
    match payload {
        ToolbarHeaderPayload::Full { data } => ToolbarMessage::Update(data),
        ToolbarHeaderPayload::Summary { id, row } => {
            let mut data = ToolbarData::new();
            data.insert("request_id".to_owned(), Value::String(id));
            if let Some(row) = row
                && let Ok(value) = serde_json::to_value(row)
            {
                data.insert("history_row".to_owned(), value);
            }
            ToolbarMessage::Update(data)
        }
    }
}

impl ToolbarFeed {
    /// A response read natively (`onHeadersReceived`). Returns what the tab is told now.
    pub fn response(
        &mut self,
        kind: ResponseKind,
        url: &str,
        payload: Option<ToolbarHeaderPayload>,
    ) -> Vec<ToolbarMessage> {
        match kind {
            ResponseKind::Document => {
                self.document = Some(DocumentResponse {
                    url: url.to_owned(),
                    payload,
                });
                Vec::new()
            }
            ResponseKind::Fetch => {
                let Some(payload) = payload else {
                    return Vec::new();
                };
                match self.updates {
                    HeaderUpdates::Relay => vec![relay(payload)],
                    HeaderUpdates::Pending => {
                        self.pending.push(payload);
                        Vec::new()
                    }
                    HeaderUpdates::Ignore => Vec::new(),
                }
            }
        }
    }

    /// A new document starts loading: what waited for the old one is dropped.
    pub fn new_document(&mut self) {
        self.updates = HeaderUpdates::Pending;
        self.pending.clear();
    }

    /// DOMContentLoaded with `__LARAVEL_TOOLBAR_DATA__`: the page reports for itself.
    pub fn page_data(&mut self, data: ToolbarData) -> Vec<ToolbarMessage> {
        self.updates = HeaderUpdates::Ignore;
        self.pending.clear();
        vec![ToolbarMessage::Page(data)]
    }

    /// DOMContentLoaded without inline data: the document's header payload decides, then the
    /// updates that waited follow.
    pub fn page_ready(&mut self, url: &str) -> Vec<ToolbarMessage> {
        let payload = self
            .document
            .as_mut()
            .filter(|document| same_document_url(&document.url, url))
            .and_then(|document| document.payload.take());
        let mut messages = vec![match payload {
            Some(ToolbarHeaderPayload::Full { data }) => ToolbarMessage::Page(data),
            Some(ToolbarHeaderPayload::Summary { id, row }) => ToolbarMessage::PageSummary {
                request_id: id,
                history_row: row,
            },
            None => ToolbarMessage::None,
        }];
        self.updates = HeaderUpdates::Relay;
        messages.extend(self.pending.drain(..).map(relay));
        messages
    }

    /// A `laravel-toolbar:update` event of the page's own toolbar.
    #[must_use]
    pub fn page_update(data: ToolbarData) -> ToolbarMessage {
        ToolbarMessage::Update(data)
    }

    /// The main frame moved to `url` without loading a new document (pushState, Inertia visits).
    pub fn navigated_in_page(&mut self, url: &str) {
        if let Some(document) = &mut self.document {
            url.clone_into(&mut document.url);
        }
    }
}

/// Writes a message to a tab's toolbar (`relayLaravelToolbarMessage`).
pub fn apply_message(store: &mut ToolbarStore, tab_id: &str, message: ToolbarMessage) {
    match message {
        ToolbarMessage::Page(data) => store.tab_mut(tab_id).receive_page(data),
        ToolbarMessage::PageSummary {
            request_id,
            history_row,
        } => {
            let row = history_row.unwrap_or_else(|| minimal_toolbar_row(&request_id, None, None));
            store.forget(tab_id);
            store.tab_mut(tab_id).receive_request(row, None);
        }
        ToolbarMessage::Update(data) => store.tab_mut(tab_id).receive_update(data),
        ToolbarMessage::None => {
            store.forget(tab_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use serde_json::json;

    use super::*;

    fn data(value: Value) -> ToolbarData {
        match value {
            Value::Object(map) => map,
            _ => ToolbarData::new(),
        }
    }

    fn header(value: &Value) -> String {
        base64::engine::general_purpose::STANDARD.encode(value.to_string())
    }

    fn full(id: &str) -> ToolbarHeaderPayload {
        ToolbarHeaderPayload::Full {
            data: data(
                json!({ "request_id": id, "profiler": {}, "request": { "method": "GET", "uri": format!("/{id}") } }),
            ),
        }
    }

    fn summary(id: &str) -> ToolbarHeaderPayload {
        ToolbarHeaderPayload::Summary {
            id: id.to_owned(),
            row: Some(minimal_toolbar_row(
                id,
                Some("GET"),
                Some("https://app.test/x"),
            )),
        }
    }

    #[test]
    fn a_page_with_inline_data_reports_for_itself_and_the_headers_are_ignored() {
        let mut feed = ToolbarFeed::default();
        assert!(
            feed.response(
                ResponseKind::Fetch,
                "https://app.test/a",
                Some(full("early"))
            )
            .is_empty()
        );
        let messages = feed.page_data(data(json!({ "request_id": "page", "profiler": {} })));
        assert!(matches!(messages.as_slice(), [ToolbarMessage::Page(_)]));
        assert!(
            feed.response(
                ResponseKind::Fetch,
                "https://app.test/a",
                Some(full("late"))
            )
            .is_empty()
        );
    }

    #[test]
    fn a_csp_page_takes_its_document_payload_then_relays_the_updates_that_waited() {
        let mut feed = ToolbarFeed::default();
        feed.response(
            ResponseKind::Document,
            "https://app.test/home#top",
            Some(full("doc")),
        );
        assert!(
            feed.response(
                ResponseKind::Fetch,
                "https://app.test/api",
                Some(full("early"))
            )
            .is_empty()
        );
        let messages = feed.page_ready("https://app.test/home");
        assert_eq!(messages.len(), 2);
        assert!(
            matches!(&messages[0], ToolbarMessage::Page(d) if d.get("request_id") == Some(&json!("doc")))
        );
        assert!(
            matches!(&messages[1], ToolbarMessage::Update(d) if d.get("request_id") == Some(&json!("early")))
        );
        // From now on updates go straight through.
        let live = feed.response(
            ResponseKind::Fetch,
            "https://app.test/api",
            Some(full("live")),
        );
        assert!(matches!(live.as_slice(), [ToolbarMessage::Update(_)]));
        // The document's payload is taken once.
        assert!(matches!(
            feed.page_ready("https://app.test/home").first(),
            Some(ToolbarMessage::None)
        ));
    }

    #[test]
    fn a_document_summary_shows_its_row_and_a_summary_update_carries_its_row() {
        let mut feed = ToolbarFeed::default();
        feed.response(
            ResponseKind::Document,
            "https://app.test/",
            Some(summary("big")),
        );
        let messages = feed.page_ready("https://app.test/");
        assert!(
            matches!(&messages[0], ToolbarMessage::PageSummary { request_id, history_row: Some(row) }
            if request_id == "big" && row.uri == "/x")
        );
        let update = feed.response(
            ResponseKind::Fetch,
            "https://app.test/x",
            Some(summary("next")),
        );
        let ToolbarMessage::Update(update) = &update[0] else {
            panic!("an update");
        };
        assert_eq!(update.get("request_id"), Some(&json!("next")));
        assert_eq!(update["history_row"]["id"], json!("next"));
    }

    #[test]
    fn a_page_that_is_not_laravel_clears_the_tab() {
        let mut feed = ToolbarFeed::default();
        feed.response(ResponseKind::Document, "https://app.test/", None);
        assert!(matches!(
            feed.page_ready("https://app.test/").as_slice(),
            [ToolbarMessage::None]
        ));
        // A document of another url never lends its payload.
        let mut other = ToolbarFeed::default();
        other.response(
            ResponseKind::Document,
            "https://app.test/a",
            Some(full("a")),
        );
        assert!(matches!(
            other.page_ready("https://app.test/b").first(),
            Some(ToolbarMessage::None)
        ));
    }

    #[test]
    fn an_in_page_navigation_keeps_the_document_and_a_new_document_drops_what_waited() {
        let mut feed = ToolbarFeed::default();
        feed.response(
            ResponseKind::Document,
            "https://app.test/a",
            Some(full("a")),
        );
        feed.navigated_in_page("https://app.test/b");
        assert!(matches!(
            feed.page_ready("https://app.test/b").first(),
            Some(ToolbarMessage::Page(_))
        ));
        feed.new_document();
        feed.response(ResponseKind::Fetch, "https://app.test/x", Some(full("old")));
        feed.new_document();
        let messages = feed.page_ready("https://app.test/b");
        assert_eq!(
            messages.len(),
            1,
            "the update that waited for the old document is gone"
        );
    }

    #[test]
    fn response_headers_decode_with_a_minimal_row_for_a_summary_without_one() {
        let big = header(&json!({ "request_id": "r9" }));
        let payload = payload_from_response(None, Some(&big), "post", "https://app.test/api?x=1");
        let Some(ToolbarHeaderPayload::Summary { id, row: Some(row) }) = payload else {
            panic!("a summary with a row");
        };
        assert_eq!(
            (id.as_str(), row.method.as_str(), row.uri.as_str()),
            ("r9", "POST", "/api?x=1")
        );
        assert!(payload_from_response(None, None, "GET", "https://app.test/").is_none());
    }

    #[test]
    fn messages_reach_the_tabs_store_and_none_clears_only_that_tab() {
        let mut store = ToolbarStore::default();
        apply_message(
            &mut store,
            "a",
            ToolbarMessage::Page(data(json!({ "request_id": "r1", "profiler": {} }))),
        );
        apply_message(
            &mut store,
            "b",
            ToolbarMessage::PageSummary {
                request_id: "r2".to_owned(),
                history_row: None,
            },
        );
        assert_eq!(
            store.tab("a").and_then(|t| t.current_id.clone()).as_deref(),
            Some("r1")
        );
        assert_eq!(
            store.tab("b").and_then(|t| t.current_id.clone()).as_deref(),
            Some("r2")
        );
        assert!(
            store.tab("b").is_some_and(|t| t.details.is_empty()),
            "a summary has no details yet"
        );
        apply_message(&mut store, "a", ToolbarMessage::None);
        assert!(store.tab("a").is_none());
        assert!(store.tab("b").is_some(), "another tab's data stays");
    }

    #[test]
    fn the_details_request_path_encodes_the_id() {
        assert_eq!(details_path("9f3a"), "/_toolbar/requests/9f3a");
        assert_eq!(details_path("a/b c"), "/_toolbar/requests/a%2Fb%20c");
        assert!(same_document_url("https://a/b#x", "https://a/b#y"));
        assert!(!same_document_url("https://a/b", "https://a/c"));
    }

    // ─── php-data-bridge v0.3.1 fixtures ────────────────────────────────────

    use crate::fixtures;

    /// What the browser reads natively from a fixture's response.
    fn native(fixture: &Value) -> Option<ToolbarHeaderPayload> {
        let (method, url) = fixtures::request(fixture);
        payload_from_response(
            fixtures::header(fixture, "x-toolbar"),
            fixtures::header(fixture, "x-toolbar-summary"),
            &method,
            &url,
        )
    }

    fn url_of(fixture: &Value) -> String {
        fixtures::request(fixture).1
    }

    fn shown(store: &ToolbarStore) -> (Option<String>, usize, bool) {
        let tab = store.tab("page");
        (
            tab.and_then(|t| t.current_id.clone()),
            tab.map_or(0, |t| t.history.len()),
            tab.and_then(|t| t.shown_data()).is_some(),
        )
    }

    #[test]
    fn fixtures_are_synthetic() {
        let allowed_hosts = ["laravel-app.test", "symfony-app.test", "unrelated.test"];
        for (name, text) in fixtures::FILES {
            // The bodies and headers are scanned decoded too: Base64 hides nothing.
            let mut texts = vec![(*text).to_owned()];
            let fixture: Value = serde_json::from_str(text).expect("json");
            for part in [&fixture["response"], &fixture["details"]["response"]] {
                for pair in part["headers"].as_array().into_iter().flatten() {
                    if let Some(value) = pair[1].as_str()
                        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(value)
                    {
                        texts.push(String::from_utf8_lossy(&bytes).into_owned());
                    }
                }
            }
            for text in &texts {
                let text = text.replace("\\/", "/");
                for scheme in ["http://", "https://"] {
                    for (at, _) in text.match_indices(scheme) {
                        let host: String = text[at + scheme.len()..]
                            .chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
                            .collect();
                        assert!(
                            allowed_hosts.contains(&host.as_str()),
                            "{name}: host {host}"
                        );
                    }
                }
                // JWT headers (`{"alg`, `{"typ`) and words that would only come with a credential.
                for jwt in ["eyJhbGci", "eyJ0eXAi"] {
                    assert!(!text.contains(jwt), "{name}: {jwt}");
                }
                let lower = text.to_ascii_lowercase();
                for secret in ["bearer ", "password", "secret", "token=", "_session="] {
                    assert!(!lower.contains(secret), "{name}: {secret}");
                }
            }
            // Every cookie and header secret is the bridge's own redaction marker.
            let mut payloads: Vec<ToolbarData> = Vec::new();
            payloads.extend(fixtures::inline_data(&fixture));
            if let Some(ToolbarHeaderPayload::Full { data }) = native(&fixture) {
                payloads.push(data);
            }
            if let Some(raw) = fixture["details"]["response"]["body"]
                .as_str()
                .and_then(|b| serde_json::from_str::<Value>(b).ok())
                .and_then(|v| v.get("raw").and_then(Value::as_object).cloned())
            {
                payloads.push(raw);
            }
            for data in payloads {
                for (part, header) in [
                    ("request", "cookie"),
                    ("response", "set-cookie"),
                    ("request", "authorization"),
                ] {
                    for value in data[part]["headers"][header]
                        .as_array()
                        .into_iter()
                        .flatten()
                    {
                        assert_eq!(value, &json!("[redacted]"), "{name}: {part} {header}");
                    }
                }
                for cookie in data["response"]["cookies"].as_array().into_iter().flatten() {
                    assert_eq!(cookie["value"], json!("[redacted]"), "{name}: cookie");
                }
                assert_eq!(data["request"]["ip_address"], json!("192.0.2.10"), "{name}");
            }
        }
    }

    #[test]
    fn v031_csp_html_documents_show_their_header_payload_once_the_page_is_ready() {
        for app in fixtures::APPS {
            let fixture = fixtures::load(&format!("{app}-html"));
            let url = url_of(&fixture);
            let mut feed = ToolbarFeed::default();
            let mut store = ToolbarStore::default();
            feed.new_document();
            assert!(
                feed.response(ResponseKind::Document, &url, native(&fixture))
                    .is_empty()
            );
            assert!(
                fixtures::inline_data(&fixture).is_none(),
                "{app}: no inline data"
            );
            for message in feed.page_ready(&url) {
                apply_message(&mut store, "page", message);
            }
            let (current, rows, data) = shown(&store);
            assert_eq!(current.as_deref().map(str::len), Some(16), "{app}");
            assert_eq!(
                (rows, data),
                (1, true),
                "{app}: one request, with its payload"
            );
            let tab = store.tab("page").expect("tab");
            let shown = tab.shown_data().expect("data");
            let app_name = crate::model::framework(Some(shown)).name;
            assert_eq!(
                app_name,
                if app == "laravel" {
                    "Laravel"
                } else {
                    "Symfony"
                }
            );
        }
    }

    #[test]
    fn v031_inline_pages_report_for_themselves_and_their_xhr_is_counted_once() {
        for app in fixtures::APPS {
            let page = fixtures::load(&format!("{app}-inline"));
            let xhr = fixtures::load(&format!("{app}-xhr"));
            let data = fixtures::inline_data(&page).expect("inline data");
            assert_eq!(data["selected_request_id"], data["request_id"], "{app}");
            let page_id = data["request_id"].as_str().expect("id").to_owned();
            let mut feed = ToolbarFeed::default();
            let mut store = ToolbarStore::default();
            feed.new_document();
            // The inline page has no toolbar header: the document's response carries nothing.
            assert!(native(&page).is_none(), "{app}");
            feed.response(ResponseKind::Document, &url_of(&page), None);
            for message in feed.page_data(data) {
                apply_message(&mut store, "page", message);
            }
            assert_eq!(shown(&store).1, 1, "{app}");
            // The bridge's page script reports the XHR, and the browser reads its header too:
            // the header copy is ignored, so the request shows once.
            let Some(ToolbarHeaderPayload::Full { data: update }) = native(&xhr) else {
                panic!("{app}: xhr payload");
            };
            apply_message(&mut store, "page", ToolbarFeed::page_update(update.clone()));
            assert!(
                feed.response(ResponseKind::Fetch, &url_of(&xhr), native(&xhr))
                    .is_empty(),
                "{app}"
            );
            apply_message(&mut store, "page", ToolbarFeed::page_update(update));
            let (current, rows, _) = shown(&store);
            assert_eq!(rows, 2, "{app}: page and xhr, each once");
            assert_eq!(
                current,
                Some(page_id),
                "{app}: the page stays the current request"
            );
        }
    }

    #[test]
    fn v031_csp_pages_relay_xhr_headers_after_the_document() {
        for app in fixtures::APPS {
            let page = fixtures::load(&format!("{app}-html"));
            let xhr = fixtures::load(&format!("{app}-xhr"));
            let mut feed = ToolbarFeed::default();
            let mut store = ToolbarStore::default();
            feed.new_document();
            feed.response(ResponseKind::Document, &url_of(&page), native(&page));
            // An XHR answered before DOMContentLoaded waits for the document.
            assert!(
                feed.response(ResponseKind::Fetch, &url_of(&xhr), native(&xhr))
                    .is_empty()
            );
            for message in feed.page_ready(&url_of(&page)) {
                apply_message(&mut store, "page", message);
            }
            let tab = store.tab("page").expect("tab");
            assert_eq!(tab.history.len(), 2, "{app}");
            assert_eq!(tab.history[1].row.is_xhr, Some(true), "{app}");
            assert_eq!(
                tab.current_id.as_deref(),
                tab.history[0].row.id.as_str().into(),
                "{app}: the document stays the current request"
            );
        }
    }

    #[test]
    fn v031_a_large_document_shows_its_row_and_waits_for_the_same_origin_details() {
        for app in fixtures::APPS {
            let fixture = fixtures::load(&format!("{app}-large"));
            let url = url_of(&fixture);
            let mut feed = ToolbarFeed::default();
            let mut store = ToolbarStore::default();
            feed.new_document();
            feed.response(ResponseKind::Document, &url, native(&fixture));
            let messages = feed.page_ready(&url);
            let [
                ToolbarMessage::PageSummary {
                    request_id,
                    history_row: Some(row),
                },
            ] = messages.as_slice()
            else {
                panic!("{app}: a page summary with the bridge's row");
            };
            assert_eq!(row.is_xhr, Some(false), "{app}");
            let id = request_id.clone();
            for message in messages {
                apply_message(&mut store, "page", message);
            }
            assert_eq!(
                shown(&store),
                (Some(id.clone()), 1, false),
                "{app}: row only"
            );
            // The details come from the page's own origin, at a path.
            let path = details_path(&id);
            let details_url = fixture["details"]["request"]["url"].as_str().expect("url");
            assert_eq!(
                crate::headers::http_origin(details_url),
                crate::headers::http_origin(&url),
                "{app}: same origin"
            );
            assert!(details_url.ends_with(&path), "{app}");
            let origin = crate::headers::http_origin(&url).expect("origin");
            let raw = crate::headers::parse_toolbar_details(
                &origin,
                &id,
                &fixtures::details_response(&fixture),
            )
            .expect("details");
            store.tab_mut("page").receive_details(&id, raw);
            assert_eq!(
                shown(&store),
                (Some(id), 1, true),
                "{app}: now with the payload"
            );
        }
    }

    #[test]
    fn v031_a_new_document_drops_the_xhr_that_waited_for_the_old_one() {
        let old = fixtures::load("laravel-html");
        let xhr = fixtures::load("laravel-xhr");
        let next = fixtures::load("symfony-html");
        let mut feed = ToolbarFeed::default();
        feed.new_document();
        feed.response(ResponseKind::Document, &url_of(&old), native(&old));
        feed.response(ResponseKind::Fetch, &url_of(&xhr), native(&xhr));
        feed.new_document();
        feed.response(ResponseKind::Document, &url_of(&next), native(&next));
        let messages = feed.page_ready(&url_of(&next));
        assert!(
            matches!(messages.as_slice(), [ToolbarMessage::Page(d)] if d["request_id"] == json!("5f00000000000001")),
            "only the new document's payload"
        );
        // The old document's payload never lends itself to the new URL.
        let mut feed = ToolbarFeed::default();
        feed.response(ResponseKind::Document, &url_of(&old), native(&old));
        feed.new_document();
        assert!(matches!(
            feed.page_ready(&url_of(&next)).as_slice(),
            [ToolbarMessage::None]
        ));
    }

    #[test]
    fn v031_unrelated_and_malformed_pages_clear_the_tab() {
        let html = fixtures::load("laravel-html");
        let unrelated = fixtures::load("unrelated");
        let malformed = fixtures::load("malformed");
        let mut store = ToolbarStore::default();
        let mut feed = ToolbarFeed::default();
        feed.response(ResponseKind::Document, &url_of(&html), native(&html));
        for message in feed.page_ready(&url_of(&html)) {
            apply_message(&mut store, "page", message);
        }
        assert!(store.tab("page").is_some());
        feed.new_document();
        feed.response(
            ResponseKind::Document,
            &url_of(&unrelated),
            native(&unrelated),
        );
        for message in feed.page_ready(&url_of(&unrelated)) {
            apply_message(&mut store, "page", message);
        }
        assert!(
            store.tab("page").is_none(),
            "an unrelated page shows nothing"
        );
        let (method, url) = fixtures::request(&malformed);
        for case in malformed["cases"].as_array().expect("cases") {
            let payload = payload_from_response(
                case["x-toolbar"].as_str(),
                case["x-toolbar-summary"].as_str(),
                &method,
                &url,
            );
            assert!(payload.is_none(), "{case}");
            let mut feed = ToolbarFeed::default();
            feed.response(ResponseKind::Document, &url, payload);
            for message in feed.page_ready(&url) {
                apply_message(&mut store, "page", message);
            }
            assert!(store.tab("page").is_none(), "{case}: nothing shows");
        }
    }

    #[test]
    fn v031_the_bridge_page_script_draws_no_toolbar_of_its_own() {
        // Single-toolbar ownership: the bridge's inline script sets the data and relays
        // fetch/XHR headers as events; it neither reads the host flag nor makes a bar, so Conn's
        // bar is the only one and the hide rule has nothing to hide on these pages.
        for app in fixtures::APPS {
            let page = fixtures::load(&format!("{app}-inline"));
            let body = page["response"]["body"].as_str().expect("body");
            assert!(body.contains("laravel-toolbar:update"), "{app}");
            for absent in [
                "__LARAVEL_TOOLBAR_HOST__",
                "laravel-toolbar-shadow-host",
                "attachShadow",
            ] {
                assert!(!body.contains(absent), "{app}: {absent}");
            }
            assert_eq!(
                body.matches("window.__LARAVEL_TOOLBAR_DATA__=").count(),
                1,
                "{app}"
            );
        }
        assert!(HIDE_PAGE_TOOLBAR_CSS.contains("#laravel-toolbar-shadow-host"));
    }
}
