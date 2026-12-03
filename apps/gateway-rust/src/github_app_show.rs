//! Project the redacted observation admitted by the ordinary PHP Show route.
use std::net::SocketAddr;

use laravel::axum::{
    Extension, Json,
    extract::{ConnectInfo, rejection::JsonRejection},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use crate::firewall_ingress::PhpIngress;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Projection {
    app: App,
    installations: Vec<Installation>,
    time: Option<ObservationTime>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct App {
    name: String,
    slug: String,
    app_id: i64,
    owner: String,
    url: String,
    settings_url: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Installation {
    id: i64,
    account: String,
    r#type: AccountType,
    repositories: Repositories,
    suspended: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum AccountType {
    User,
    Organization,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Repositories {
    All,
    Selected,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObservationTime {
    literal: String,
    observed: Instant,
    cutoff: Instant,
}

#[derive(Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
struct Instant {
    seconds: i64,
    microseconds: u32,
}

#[derive(Serialize)]
struct AppData {
    status: &'static str,
    #[serde(flatten)]
    app: App,
    installations: Vec<Installation>,
    installations_status: &'static str,
    observed_at: Option<String>,
}

impl Projection {
    fn project(self) -> Option<AppData> {
        if self.installations.iter().any(|row| row.id <= 0) {
            return None;
        }
        let (installations_status, observed_at) = match self.time {
            None => ("unknown", None),
            Some(time)
                if time.observed.microseconds >= 1_000_000
                    || time.cutoff.microseconds >= 1_000_000 =>
            {
                return None;
            }
            Some(time) => (
                if time.observed > time.cutoff {
                    "current"
                } else {
                    "stale"
                },
                Some(time.literal),
            ),
        };
        Some(AppData {
            status: "registered",
            app: self.app,
            installations: self.installations,
            installations_status,
            observed_at,
        })
    }
}

pub async fn from_gateway(
    Extension(_ingress): Extension<PhpIngress>,
    ConnectInfo(_peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    payload: Result<Json<Projection>, JsonRejection>,
) -> Response {
    if !headers
        .get("x-orbit-request-id")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| uuid::Uuid::parse_str(value).is_ok())
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match payload.ok().and_then(|Json(payload)| payload.project()) {
        Some(data) => Json(data).into_response(),
        None => StatusCode::BAD_REQUEST.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn payload(time: Value) -> Value {
        json!({
            "app": {"name": "Fixture", "slug": "fixture", "app_id": 17, "owner": "example",
                "url": "https://example.invalid/app", "settings_url": "https://github.com/settings/apps/fixture"},
            "installations": [
                {"id": 8, "account": "first", "type": "organization", "repositories": "selected", "suspended": true},
                {"id": 2, "account": "second", "type": "user", "repositories": "all", "suspended": false}
            ],
            "time": time,
        })
    }

    #[test]
    fn compares_signed_instants_at_the_microsecond_and_keeps_the_literal() {
        for (observed, cutoff, status) in [
            ((-1, 123_001), (-1, 123_000), "current"),
            ((-1, 123_000), (-1, 123_000), "stale"),
            ((-1, 122_999), (-1, 123_000), "stale"),
            ((-1, 999_999), (0, 0), "stale"),
        ] {
            let input = payload(json!({
                "literal": "1969-12-31T23:59:59.123Z",
                "observed": {"seconds": observed.0, "microseconds": observed.1},
                "cutoff": {"seconds": cutoff.0, "microseconds": cutoff.1},
            }));
            let result = serde_json::from_value::<Projection>(input)
                .unwrap()
                .project()
                .unwrap();
            assert_eq!(result.installations_status, status);
            assert_eq!(
                result.observed_at.as_deref(),
                Some("1969-12-31T23:59:59.123Z")
            );
        }
    }

    #[test]
    fn projects_typed_public_fields_in_order_and_rejects_extra_fields() {
        let input = payload(Value::Null);
        let result = serde_json::from_value::<Projection>(input.clone())
            .unwrap()
            .project()
            .unwrap();
        let wire = serde_json::to_string(&result).unwrap();
        assert!(wire.starts_with(r#"{"status":"registered","name":"Fixture","slug":"fixture","app_id":17,"owner":"example","url":"https://example.invalid/app","settings_url":"https://github.com/settings/apps/fixture","installations":["#));
        assert!(wire.contains(r#"{"id":8,"account":"first","type":"organization","repositories":"selected","suspended":true},{"id":2,"account":"second","type":"user","repositories":"all","suspended":false}"#));
        assert!(wire.ends_with(r#""installations_status":"unknown","observed_at":null}"#));
        let mut bad = input;
        bad["app"]["private_key"] = json!("synthetic");
        assert!(serde_json::from_value::<Projection>(bad).is_err());
    }
}
