//! How a person's app hears the Hub's notices: where the message bus is, and the ticket that lets the app in.

use std::net::SocketAddr;

use axum::{
    Extension,
    body::Bytes,
    extract::ConnectInfo,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use laravel::{container::Inject, http::Request};
use orbit_bus_proto::{Id, fleet, ticket::Claims};
use serde_json::json;

use super::{ApiError, ApiResult, data, optional_json};
use crate::AppState;
use crate::access::Caller;
use crate::{extensions, pki, realtime};
use orbit_hub_core::bus_link;

const AUTH_PATH: &str = "/realtime/auth";
/// How long a ticket lets an app in, in seconds. The app asks for the next one before, and keeps its connection.
const TICKET: i64 = 15 * 60;
/// How long a request for a ticket waits for the VPN hub to take the newest peers. The app asks again.
const PEERS: std::time::Duration = std::time::Duration::from_secs(2);

pub fn routes(route: &mut super::Api<'_>) {
    route.get("realtime:show", "/realtime", show);
    route.post("realtime:auth", AUTH_PATH, authenticate);
    route.http_only("realtime:auth");
}

async fn show(state: Inject<AppState>, request: Request) -> ApiResult {
    let bound = match request.extension::<Caller>() {
        Some(caller) => extensions::realtime_profile(&caller.node).await?.is_some(),
        None => false,
    };
    let mut events = realtime::EVENT_TYPES.to_vec();
    for slug in crate::db::extensions::enabled().await? {
        if let Some(extension) = extensions::registry().find(&slug) {
            let types = extension.live_event_types();
            events.extend_from_slice(types.fleet);
            if bound {
                events.extend_from_slice(types.profile);
            }
        }
    }
    let endpoint = bus_link::endpoint(&state).await?;
    let root = pki::root()
        .await
        .map_err(|error| laravel::Error::msg(error.to_string()))?;
    Ok(data(json!({
        "endpoints": endpoint.map(|endpoint| endpoint.to_string()).into_iter().collect::<Vec<_>>(),
        "root": root.certificate,
        "subject": fleet::CONN_EVENTS,
        "auth_endpoint": format!("/api/v1{AUTH_PATH}"),
        "events": events,
    })))
}

/// Signs the caller a ticket. The bus lets it in as the caller's node, and only while that node may read the Hub: a grant that
/// ends cuts the app off, however long its ticket still counts. The machine that asked may lose the node's identity to another
/// one meanwhile. Nothing changes that identity from here on, and only the machine that has it gets the ticket.
async fn authenticate(
    state: Inject<AppState>,
    caller: Option<Extension<Caller>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> ApiResult<Response> {
    let (Some(Extension(caller)), Some(_)) = (caller, peer) else {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        ));
    };
    let _: serde_json::Map<String, serde_json::Value> = optional_json(&body)
        .map_err(|_| ApiError::validation("body", "Expected no body or a JSON object."))?;
    let _claim = state.locks.claim_revoking([&*caller.node]).await?;
    let Some(generation) = state.access.user(&caller.node).await? else {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "The caller needs a grant to the Hub.",
        ));
    };
    if generation != caller.generation {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Another machine has this node's identity now.",
        ));
    }
    // Until the VPN hub took a new key, the machine with the former one still comes from the node's address. Afterwards the
    // answer reaches only the machine with the new key.
    let peers = tokio::time::timeout(PEERS, crate::vpn::peers_confirmed(&state)).await;
    if !matches!(peers, Ok(Ok(true))) || !bus_link::admits(&state, &caller.node, &generation).await
    {
        return Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "bus.unavailable",
            "The VPN hub or the message bus does not know this machine yet. Try again.",
        ));
    }
    let now = chrono::Utc::now().timestamp();
    let expires_at = now + TICKET;
    let claims = Claims {
        id: Id(*uuid::Uuid::new_v4().as_bytes()),
        user: caller.node,
        generation,
        issued_at: now,
        expires_at,
    };
    let key = crate::db::hub_key::signing_key().await?;
    let ticket = URL_SAFE_NO_PAD.encode(claims.sign(&key));
    let grant = json!({ "ticket": ticket, "expires_at": expires_at });
    Ok(([(header::CACHE_CONTROL, "no-store")], data(grant)).into_response())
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
                        fields.iter().any(|(name, schema)| {
                            let name = name.to_ascii_lowercase();
                            // Task usage and task insights report token counts as integers.
                            let integer = schema["type"] == "integer"
                                || schema["type"] == json!(["integer", "null"]);
                            if integer
                                && matches!(
                                    name.as_str(),
                                    "tokens"
                                        | "tokens_per_merged_pr"
                                        | "inputtokens"
                                        | "cachedinputtokens"
                                        | "cachecreationtokens"
                                        | "outputtokens"
                                        | "reasoningtokens"
                                        | "otherinputtokens"
                                        | "otheroutputtokens"
                                )
                            {
                                return false;
                            }
                            // These fields describe credentials without carrying their values.
                            if name == "credentials_configured" && schema["type"] == "boolean" {
                                return false;
                            }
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

    #[test]
    fn secret_responses_are_http_only_ignores_integer_task_token_counts() {
        let openapi = Value::Null;
        let response = |schema| json!({"properties": {"inputTokens": {"type": schema}}});
        assert!(!exposes_secret(
            &openapi,
            &response("integer"),
            &mut HashSet::new()
        ));
        assert!(exposes_secret(
            &openapi,
            &response("string"),
            &mut HashSet::new()
        ));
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
        // The API document leaves the routes of test-only extensions out.
        for route in crate::api::catalogue()
            .iter()
            .filter(|route| !crate::extensions::is_test_only(route))
        {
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
        assert_eq!(body["data"]["subject"], "conn.events");
        assert_eq!(body["data"]["auth_endpoint"], "/api/v1/realtime/auth");
        // This Hub has no address in the fleet's network, and no node holds the `bus` role.
        assert_eq!(body["data"]["endpoints"], json!([]));
        assert!(
            body["data"]["root"]
                .as_str()
                .unwrap()
                .starts_with("-----BEGIN CERTIFICATE-----")
        );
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
    async fn realtime_auth_signs_a_fifteen_minute_ticket_with_no_store(app: Application) {
        let s = state(&app).await;
        let before = chrono::Utc::now().timestamp();
        let response = s
            .app
            .post("/api/v1/realtime/auth")
            .with_ip(crate::api::tests::SERVING_IP)
            .header("host", "gateway.orbit")
            .header("origin", "http://gateway.orbit")
            .header("sec-fetch-site", "same-origin")
            .await;
        let after = chrono::Utc::now().timestamp();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let body: serde_json::Value = serde_json::from_str(&response.text()).unwrap();
        let ticket = body["data"]["ticket"].as_str().unwrap();
        assert!(!ticket.is_empty());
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
        assert!(
            !serde_json::to_string(&attempts[0])
                .unwrap()
                .contains(ticket)
        );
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

    /// A grant to the Hub is what lets an app hear the notices.
    #[laravel::test(app = crate::app::testing)]
    async fn realtime_auth_needs_a_grant_to_the_hub(app: Application) {
        let s = state(&app).await;
        let now = chrono::Utc::now();
        crate::db::access::insert_operator_node("phone", "10.44.0.13", "ipados", now)
            .await
            .unwrap();
        let ask = || s.app.post("/api/v1/realtime/auth").with_ip([10, 44, 0, 13]);
        let refused = ask().await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN);
        assert_eq!(refused.json()["error"]["code"], "node_access.required");
        crate::db::access::add_grant("phone", crate::api::tests::SERVING_NODE, now)
            .await
            .unwrap();
        assert_eq!(ask().await.status(), StatusCode::OK);
    }

    fn keys(value: &Value) -> Vec<&str> {
        let mut keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        keys
    }

    /// What the Hub answers, what `docs/openapi.json` documents and what Conn's tests read (`contracts/realtime-auth.json`)
    /// have the same fields.
    #[laravel::test(app = crate::app::testing)]
    async fn realtime_answers_are_the_documented_and_the_shared_ones(app: Application) {
        let s = state(&app).await;
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../contracts/realtime-auth.json")).unwrap();
        let openapi: Value =
            serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
        let answer = "/responses/200/content/application~1json/schema/properties/data";
        let auth = &openapi["paths"]["/api/v1/realtime/auth"]["post"];
        for (method, path, documented, shared) in [
            (
                Method::GET,
                "/api/v1/realtime",
                &openapi["components"]["schemas"]["RealtimeInfo"],
                "config",
            ),
            (
                Method::POST,
                "/api/v1/realtime/auth",
                auth.pointer(answer).unwrap(),
                "grant",
            ),
        ] {
            let (status, body) = call(&s, method, path, None).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let served = keys(&body["data"]);
            assert_eq!(served, keys(&documented["properties"]), "{path}");
            assert_eq!(served, keys(&fixture[shared]["answer"]["data"]), "{path}");
            let mut required: Vec<&str> = documented["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|field| field.as_str().unwrap())
                .collect();
            required.sort_unstable();
            assert_eq!(served, required, "{path}");
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn realtime_auth_refuses_cross_origin_posts_from_known_peers(app: Application) {
        let s = state(&app).await;
        let response = s
            .app
            .post("/api/v1/realtime/auth")
            .with_ip(crate::api::tests::SERVING_IP)
            .header("host", "gateway.orbit")
            .header("origin", "https://other.example")
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response.json()["error"]["code"], "peer.origin_forbidden");
        assert!(
            !response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
    }
}
