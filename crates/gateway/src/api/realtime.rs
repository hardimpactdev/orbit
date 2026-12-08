//! Discovery and peer-bound WebSocket grants for Gateway record events.

use std::net::SocketAddr;

use axum::{
    extract::ConnectInfo,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use laravel::{container::Inject, http::Request};
use serde_json::json;

use super::{ApiError, ApiResult, data};
use crate::AppState;
use crate::access::Caller;

pub fn routes(route: &mut super::Api<'_>) {
    route.get("realtime:show", "/realtime", show);
    route.post("realtime:auth", "/realtime/auth", authenticate);
    route.http_only("realtime:auth");
}

async fn show(state: Inject<AppState>) -> ApiResult {
    Ok(data(json!({
        "url": state.realtime_url.as_deref(),
        "subject": orbit_proto::subject::events_all(&state.subject_prefix),
        "events": crate::realtime::EVENT_TYPES,
    })))
}

async fn authenticate(state: Inject<AppState>, request: Request) -> ApiResult<Response> {
    let (Some(caller), Some(peer)) = (
        request.extension::<Caller>(),
        request.extension::<ConnectInfo<SocketAddr>>(),
    ) else {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        ));
    };
    let (token, expires_at) = state.nats_keys.mint_realtime_grant(
        &caller.node,
        peer.0.ip(),
        &state.subject_prefix,
        chrono::Utc::now().timestamp(),
    );
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        data(json!({ "token": token, "expires_at": expires_at })),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode, header};
    use laravel::Application;
    use laravel::testing::MakesHttpRequests;

    use crate::api::tests::{call, state};

    #[laravel::test(app = crate::app::testing_mcp)]
    async fn secret_responses_are_http_only(app: Application) {
        crate::api::tests::record_serving().await;
        let response = app
            .post("/mcp")
            .json(serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let reply: serde_json::Value = serde_json::from_str(&response.text()).unwrap();
        let tools = reply["result"]["tools"].as_array().unwrap();
        let operations = crate::api::catalogue();
        // Credentials and the encrypted commands these routes disclose in full.
        for name in [
            "realtime:auth",
            "github:token",
            "github:app:register",
            "node:credentials",
            "conn:environment:session",
            "schedule:show",
            "project:schedule:create",
            "project:schedule:show",
            "project:schedule:update",
            "project:schedule:destroy",
            "project:dev-deploy-step:list",
            "project:dev-deploy-step:create",
            "project:dev-deploy-step:update",
            "project:dev-deploy-step:destroy",
            "instance:setup-step:list",
            "instance:setup-step:create",
            "instance:setup-step:update",
            "instance:setup-step:destroy",
            "instance:teardown-step:list",
            "instance:teardown-step:create",
            "instance:teardown-step:update",
            "instance:teardown-step:destroy",
            "instance:deploy-step:list",
            "instance:deploy-step:create",
            "instance:deploy-step:update",
            "instance:deploy-step:destroy",
        ] {
            let route = operations.iter().find(|op| op.name == name).unwrap();
            assert!(!route.tool, "{name} must be HTTP only");
            let tool_name = crate::mcp::tool_name(route);
            assert!(
                tools.iter().all(|tool| tool["name"] != tool_name),
                "{name} is listed as an MCP tool"
            );
        }
        assert!(tools.iter().any(|tool| tool["name"] == "realtime-show"));

        let denied = app
            .post("/mcp")
            .json(serde_json::json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "realtime-auth", "arguments": {}}
            }))
            .await;
        assert_eq!(denied.status(), StatusCode::BAD_REQUEST);
        let error: serde_json::Value = serde_json::from_str(&denied.text()).unwrap();
        assert_eq!(error["error"]["code"], -32602);
    }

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

    #[laravel::test(app = crate::app::testing)]
    async fn realtime_auth_mints_a_fifteen_minute_grant_with_no_store(app: Application) {
        let s = state(&app).await;
        let before = chrono::Utc::now().timestamp();
        let response = s
            .app
            .post("/api/v1/realtime/auth")
            .with_ip(crate::api::tests::SERVING_IP)
            .await;
        let after = chrono::Utc::now().timestamp();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let body: serde_json::Value = serde_json::from_str(&response.text()).unwrap();
        let token = body["data"]["token"].as_str().unwrap();
        assert!(!token.is_empty());
        let expiration = body["data"]["expires_at"].as_i64().unwrap();
        assert!((before + 900..=after + 900).contains(&expiration));
        let attempts = crate::db::activities::list(
            &crate::db::activities::Filter {
                command: Some("realtime:auth"),
                ..Default::default()
            },
            2,
        )
        .await
        .unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].properties["input"], serde_json::Value::Null);
        assert!(!serde_json::to_string(&attempts[0]).unwrap().contains(token));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn realtime_auth_refuses_unknown_peers(app: Application) {
        let s = state(&app).await;
        let response = s
            .app
            .post("/api/v1/realtime/auth")
            .with_ip([10, 44, 0, 99])
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn realtime_auth_refuses_cross_origin_posts_from_known_peers(app: Application) {
        let s = state(&app).await;
        let response = s
            .app
            .post("/api/v1/realtime/auth")
            .with_ip(crate::api::tests::SERVING_IP)
            .header("origin", "https://other.example")
            .header("sec-fetch-site", "cross-site")
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
