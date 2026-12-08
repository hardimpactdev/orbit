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

    use std::collections::HashSet;

    use serde_json::{Value, json};

    fn exposes_secret(openapi: &Value, response: &Value, seen: &mut HashSet<String>) -> bool {
        match response {
            Value::Object(object) => {
                if let Some(reference) = response["$ref"].as_str()
                    && seen.insert(reference.to_owned())
                {
                    let target = reference
                        .strip_prefix('#')
                        .and_then(|pointer| openapi.pointer(pointer))
                        .unwrap_or_else(|| {
                            panic!("unresolved OpenAPI response reference {reference}")
                        });
                    if exposes_secret(openapi, target, seen) {
                        return true;
                    }
                }
                ["properties", "headers"].into_iter().any(|key| {
                    response[key].as_object().is_some_and(|fields| {
                        fields.keys().any(|name| {
                            let name = name.to_ascii_lowercase();
                            // These fields describe credentials without carrying their values.
                            !matches!(
                                name.as_str(),
                                "has_password" | "credential_generation" | "token_type"
                            ) && ["token", "secret", "password", "credential"]
                                .iter()
                                .any(|word| name.contains(word))
                        })
                    })
                }) || object
                    .values()
                    .any(|child| exposes_secret(openapi, child, seen))
            }
            Value::Array(values) => values
                .iter()
                .any(|child| exposes_secret(openapi, child, seen)),
            Value::String(value) => value.to_ascii_lowercase().contains("no-store"),
            _ => false,
        }
    }

    #[test]
    fn nested_response_references_and_cache_headers_identify_secret_routes() {
        let openapi = json!({"components": {"schemas": {
            "Credentials": {"properties": {"accessToken": {"type": "string"}}}
        }}});
        for response in [
            json!({"content": {"application/json": {"schema": {
                "type": "array", "items": {"$ref": "#/components/schemas/Credentials"}
            }}}}),
            json!({"headers": {"Cache-Control": {"schema": {"const": "no-store"}}}}),
        ] {
            assert!(
                exposes_secret(&openapi, &response, &mut HashSet::new()),
                "{response}"
            );
        }
    }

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
        let openapi: Value =
            serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
        let paths = openapi["paths"].as_object().unwrap();
        for route in crate::api::catalogue() {
            let name = crate::mcp::tool_name(route);
            let method = route.method.as_str().to_ascii_lowercase();
            let operation = paths
                .values()
                .map(|path| &path[&method])
                .find(|op| op["operationId"] == name);
            let Some(operation) = operation else {
                assert!(!route.tool, "{name} has no OpenAPI operation");
                continue;
            };
            if exposes_secret(&openapi, &operation["responses"], &mut HashSet::new()) {
                assert!(!route.tool, "{name} exposes a secret and must be HTTP only");
                assert!(
                    tools.iter().all(|tool| tool["name"] != name),
                    "{name} is listed as an MCP tool"
                );
            }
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
