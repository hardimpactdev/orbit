//! `realtime:show`: where a client follows live events, as Orbit's `GET /api/v1/realtime` tells a client where its
//! server is. The transport is the Gateway's NATS (Orbit's ADR 0275): `url` is the TLS WebSocket listener. An API
//! client connects with the API's bearer token and subscribes to `subject`. A profile's client (Conn) asks
//! `realtime:auth` for a credential and reads `stream`, which keeps every event for `replay_seconds`, through its own
//! consumers. The answer holds no secret.

use laravel::{container::Inject, routing::Router};
use serde_json::json;

use super::{ApiResult, data};
use crate::AppState;

pub fn routes(route: &mut Router) {
    route.get("/realtime", show);
}

async fn show(state: Inject<AppState>) -> ApiResult {
    Ok(data(json!({
        "url": state.realtime_url.as_deref(),
        "subject": orbit_proto::subject::events_all(&state.subject_prefix),
        "profile_subject": format!("{}.profiles.{{profile}}.>", state.subject_prefix),
        "stream": orbit_proto::stream::events(&state.subject_prefix),
        "replay_seconds": crate::realtime::STALE_SECS,
        "events": crate::realtime::EVENT_TYPES,
    })))
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use laravel::Application;
    use laravel::testing::MakesHttpRequests;

    use crate::api::tests::{call, state};

    #[laravel::test(app = crate::app::testing)]
    async fn realtime_names_the_subject_and_event_types(app: Application) {
        let s = state(&app).await;
        let (status, body) = call(&s, Method::GET, "/api/v1/realtime", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["subject"], "orbit.events.>");
        assert_eq!(body["data"]["url"], serde_json::Value::Null);
        assert_eq!(body["data"]["stream"], "ORBIT_EVENTS");
        assert_eq!(
            body["data"]["profile_subject"],
            "orbit.profiles.{profile}.>"
        );
        assert_eq!(body["data"]["replay_seconds"], 3600);
        assert!(
            body["data"]["events"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("instance.updated"))
        );
        let refused = s.app.request(Method::GET, "/api/v1/realtime").await;
        assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    }
}
