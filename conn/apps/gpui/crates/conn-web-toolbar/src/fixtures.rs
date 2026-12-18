//! The synthetic php-data-bridge v0.3.1 responses under
//! `tests/fixtures/php-data-bridge-v0.3.1/`, for the unit tests.

use conn_api_client::{ApiHeader, ApiResponse, BodyEncoding};
use serde_json::Value;

use crate::model::ToolbarData;

/// Every fixture file, by name.
pub(crate) const FILES: &[(&str, &str)] = &[
    (
        "laravel-html",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/laravel-html.json"),
    ),
    (
        "laravel-forced-header",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/laravel-forced-header.json"),
    ),
    (
        "laravel-xhr",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/laravel-xhr.json"),
    ),
    (
        "laravel-inline",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/laravel-inline.json"),
    ),
    (
        "laravel-large",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/laravel-large.json"),
    ),
    (
        "symfony-html",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/symfony-html.json"),
    ),
    (
        "symfony-forced-header",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/symfony-forced-header.json"),
    ),
    (
        "symfony-xhr",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/symfony-xhr.json"),
    ),
    (
        "symfony-inline",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/symfony-inline.json"),
    ),
    (
        "symfony-large",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/symfony-large.json"),
    ),
    (
        "unrelated",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/unrelated.json"),
    ),
    (
        "malformed",
        include_str!("../tests/fixtures/php-data-bridge-v0.3.1/malformed.json"),
    ),
];

/// The two apps of the fixtures.
pub(crate) const APPS: [&str; 2] = ["laravel", "symfony"];

/// A fixture file as JSON.
pub(crate) fn load(name: &str) -> Value {
    let (_, text) = FILES
        .iter()
        .find(|(file, _)| *file == name)
        .unwrap_or_else(|| panic!("no fixture {name}"));
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn headers_of(part: &Value) -> Vec<ApiHeader> {
    part["headers"]
        .as_array()
        .map(|pairs| {
            pairs
                .iter()
                .filter_map(|pair| Some(ApiHeader::new(pair[0].as_str()?, pair[1].as_str()?)))
                .collect()
        })
        .unwrap_or_default()
}

fn response_of(part: &Value) -> ApiResponse {
    ApiResponse {
        error: None,
        status: part["status"]
            .as_u64()
            .and_then(|s| u16::try_from(s).ok())
            .unwrap_or(0),
        status_text: "OK".to_owned(),
        url: part["url"].as_str().unwrap_or_default().to_owned(),
        headers: headers_of(part),
        body: part["body"].as_str().unwrap_or_default().to_owned(),
        body_encoding: BodyEncoding::Text,
        size: 0,
        truncated: false,
        duration_ms: 1.0,
    }
}

/// The fixture's main response, as the API client would hand it over.
pub(crate) fn response(fixture: &Value) -> ApiResponse {
    response_of(&fixture["response"])
}

/// The same-origin `/_toolbar/requests/{id}` reply of a large fixture.
pub(crate) fn details_response(fixture: &Value) -> ApiResponse {
    response_of(&fixture["details"]["response"])
}

/// The request's method and URL.
pub(crate) fn request(fixture: &Value) -> (String, String) {
    (
        fixture["request"]["method"]
            .as_str()
            .unwrap_or("GET")
            .to_owned(),
        fixture["request"]["url"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    )
}

/// A response header's value, in any case.
pub(crate) fn header<'a>(fixture: &'a Value, name: &str) -> Option<&'a str> {
    fixture["response"]["headers"]
        .as_array()?
        .iter()
        .find(|pair| {
            pair[0]
                .as_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
        .and_then(|pair| pair[1].as_str())
}

/// The `window.__LARAVEL_TOOLBAR_DATA__` object an inline page carries, as the page's script
/// would read it.
pub(crate) fn inline_data(fixture: &Value) -> Option<ToolbarData> {
    const MARK: &str = "window.__LARAVEL_TOOLBAR_DATA__=";
    let body = fixture["response"]["body"].as_str()?;
    let start = body.find(MARK)? + MARK.len();
    let mut stream = serde_json::Deserializer::from_str(&body[start..])
        .into_iter::<serde_json::Map<String, Value>>();
    stream.next()?.ok()
}
