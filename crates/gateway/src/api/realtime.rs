//! `realtime:show`: where a client subscribes to record events, as Orbit's `GET /api/v1/realtime` tells a client
//! where its Reverb server and channel are. Here the transport is the Gateway's NATS: the client connects to `url`
//! with the API's bearer token as its NATS token and subscribes to `subject`. The answer holds no secret.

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
        assert!(
            body["data"]["events"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("instance.updated"))
        );
        let refused = s.app.get("/api/v1/realtime").with_ip([10, 44, 0, 99]).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    }
}
