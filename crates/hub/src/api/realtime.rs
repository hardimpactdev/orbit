//! Discovery and peer-bound WebSocket grants for Hub record events. While the fleet moves from NATS to the message bus both
//! name the bus too, but only while it can be used: NATS answers every client, with or without it.

use std::net::SocketAddr;
use std::time::Duration;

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
use orbit_hub_core::bus_link;
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, ApiResult, data, optional_json};
use crate::AppState;
use crate::access::Caller;
use crate::{extensions, realtime};
use realtime::replay;

const AUTH_PATH: &str = "/realtime/auth";
/// How long a grant may take longer for its ticket for the message bus. The app asks again well before the grant ends.
const TICKET_WAIT: Duration = Duration::from_secs(2);

pub fn routes(route: &mut super::Api<'_>) {
    route.get("realtime:show", "/realtime", show);
    route.post("realtime:auth", AUTH_PATH, authenticate);
    route.http_only("realtime:auth");
}

async fn show(state: Inject<AppState>, request: Request) -> ApiResult {
    let subject = orbit_proto::subject::events_all(&state.subject_prefix);
    let profile = match request.extension::<Caller>() {
        Some(caller) => extensions::realtime_profile(&caller.node).await?,
        None => None,
    };
    let mut events = realtime::EVENT_TYPES.to_vec();
    for slug in crate::db::extensions::enabled().await? {
        if let Some(extension) = extensions::registry().find(&slug) {
            let types = extension.live_event_types();
            events.extend_from_slice(types.fleet);
            if profile.is_some() {
                events.extend_from_slice(types.profile);
            }
        }
    }
    Ok(data(json!({
        "url": state.realtime_url.as_deref(),
        "subject": subject,
        "subjects": {
            "fleet": subject,
            "profile": profile.map(|id| orbit_proto::subject::profile_events(&state.subject_prefix, id, ">")),
        },
        "auth_endpoint": format!("/api/v1{AUTH_PATH}"),
        "events": events,
        "bus": bus(&state).await,
    })))
}

/// Where the message bus is and what to hear on it, or null while it cannot be used.
async fn bus(state: &AppState) -> Option<serde_json::Value> {
    let bus = bus_link::usable(state).await?;
    Some(json!({
        "endpoints": [bus.endpoint.to_string()],
        "root": bus.root,
        "subject": fleet::CONN_EVENTS,
    }))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantInput {
    profile: Option<i64>,
    replay: Option<ReplayInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplayInput {
    after: Option<u64>,
}

async fn authenticate(
    state: Inject<AppState>,
    caller: Option<Extension<Caller>>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    body: Bytes,
) -> ApiResult<Response> {
    let (Some(Extension(caller)), Some(Extension(ConnectInfo(peer)))) = (caller, peer) else {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        ));
    };
    let input: GrantInput = optional_json(&body).map_err(|_| {
        ApiError::validation(
            "body",
            "Expected a JSON object with optional profile and replay fields.",
        )
    })?;
    if let Some(profile) = input.profile {
        if profile <= 0 {
            return Err(ApiError::validation(
                "profile",
                "The profile ID must be positive.",
            ));
        }
        if extensions::realtime_profile(&caller.node).await? != Some(profile) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "realtime.profile_forbidden",
                "The caller needs an active binding to the requested realtime profile.",
            ));
        }
    }
    let (replay_id, replay) = if let Some(request) = input.replay {
        let profile = input.profile.ok_or_else(|| {
            ApiError::validation("profile", "A profile ID is required for replay.")
        })?;
        let id = uuid::Uuid::new_v4();
        let replay = replay::provision(&state, profile, id, request.after).await?;
        (Some(id), Some(replay))
    } else {
        (None, None)
    };
    let now = chrono::Utc::now().timestamp();
    let (token, expires_at) = state.nats_keys.mint_realtime_grant(
        caller.node_id,
        peer.ip(),
        &state.subject_prefix,
        now,
        input.profile,
        replay_id,
    );
    let mut grant = json!({ "token": token, "expires_at": expires_at });
    if let Some(replay) = replay {
        grant["replay"] = json!(replay);
    }
    let signed = tokio::time::timeout(TICKET_WAIT, ticket(&state, &caller, now, expires_at)).await;
    match signed.unwrap_or(Err("it took too long".into())) {
        Ok(Some(ticket)) => grant["ticket"] = json!(ticket),
        Ok(None) => {}
        // Nothing of the ticket is in the reason.
        Err(why) => {
            tracing::warn!(node = %caller.node, %why, "a realtime grant has no ticket for the message bus");
        }
    }
    Ok(([(header::CACHE_CONTROL, "no-store")], data(grant)).into_response())
}

/// Signs the caller a ticket for the message bus that ends with its grant, or none while the bus cannot be used or does not
/// know this machine. The bus lets it in as the caller's node, and only while that node may read the Hub: a node access
/// grant that ends cuts the app off, however long its ticket still counts.
///
/// The machine that asked may lose the node's identity to another one at any moment. The ticket names the machine that had it
/// when the request came in, so it counts for no other, and for nobody once the records name another. This only looks whether
/// a change of the node's access runs, and never holds one up: NATS refuses the node's connections as long as one is held.
async fn ticket(
    state: &AppState,
    caller: &Caller,
    issued_at: i64,
    expires_at: i64,
) -> Result<Option<String>, String> {
    let Some(bus) = bus_link::usable(state).await else {
        return Ok(None);
    };
    let access_key = crate::locks::Locks::node_access_key(&caller.node);
    if state.locks.held(&access_key) {
        return Ok(None);
    }
    let access = &state.bus_access;
    let read = |error: laravel::Error| error.to_string();
    let user = access.user(&caller.node).await.map_err(read)?;
    let Some(user) = user.filter(|now| now.machine == caller.generation) else {
        return Ok(None);
    };
    let generation = user.tickets(&bus.endpoint);
    // Until the VPN hub took a new key, the machine with the former one still comes from the node's address.
    let peers = crate::vpn::peers_confirmed(state)
        .await
        .map_err(|error| error.message().to_owned())?;
    if !peers
        || !access
            .admits(&bus.endpoint, caller.node_id, &generation)
            .await
    {
        return Ok(None);
    }
    // First the note, then a last look: a revocation that began meanwhile either finds the note, or is seen here.
    let now = chrono::Utc::now();
    crate::db::bus_access::ticketed(&caller.node, &bus.endpoint, &generation, expires_at, now)
        .await
        .map_err(read)?;
    if access.user(&caller.node).await.map_err(read)? != Some(user) {
        return Ok(None);
    }
    let claims = Claims {
        id: Id(*uuid::Uuid::new_v4().as_bytes()),
        user: caller.node_id.to_string(),
        generation,
        issued_at,
        expires_at,
    };
    let key = crate::db::hub_key::signing_key()
        .await
        .map_err(|error| error.to_string())?;
    Ok(Some(URL_SAFE_NO_PAD.encode(claims.sign(&key))))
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
        assert_eq!(body["data"]["subject"], "orbit.events.>");
        assert_eq!(
            body["data"]["subjects"],
            json!({"fleet": "orbit.events.>", "profile": null})
        );
        assert_eq!(body["data"]["auth_endpoint"], "/api/v1/realtime/auth");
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
            .header("host", "hub.orbit")
            .header("origin", "http://hub.orbit")
            .header("sec-fetch-site", "same-origin")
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
    async fn realtime_conn_grants_require_the_enabled_profile_binding(app: Application) {
        let s = state(&app).await;
        let auth = "/api/v1/realtime/auth";
        let forbidden = "realtime.profile_forbidden";
        let (status, body) = call(&s, Method::POST, auth, Some(json!({"profile": 1}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], forbidden);
        s.app
            .post("/api/v1/extensions/conn/enable")
            .with_ip(crate::api::tests::SERVING_IP)
            .await
            .assert_ok();
        let (status, created) = call(
            &s,
            Method::POST,
            "/api/v1/conn/profiles",
            Some(json!({"name": "office"})),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        let profile = created["data"]["id"].as_i64().unwrap();
        let (status, body) = call(&s, Method::POST, auth, Some(json!({"profile": profile}))).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"]["code"], forbidden);
        s.app
            .put("/api/v1/conn/me/profile")
            .with_ip(crate::api::tests::SERVING_IP)
            .json(json!({"profile_id": profile}))
            .await
            .assert_ok();

        let (status, body) = call(&s, Method::GET, "/api/v1/realtime", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["data"]["subjects"]["profile"],
            format!("orbit.profiles.{profile}.>")
        );
        for (requested, expected) in [
            (profile, StatusCode::OK),
            (profile + 1, StatusCode::FORBIDDEN),
            (0, StatusCode::UNPROCESSABLE_ENTITY),
        ] {
            let (status, body) =
                call(&s, Method::POST, auth, Some(json!({"profile": requested}))).await;
            assert_eq!(status, expected, "{body}");
        }
    }

    /// The request and grant fields `docs/openapi.json` documents for `realtime-auth`.
    fn documented_auth() -> Value {
        let openapi: Value =
            serde_json::from_str(include_str!("../../../../docs/openapi.json")).unwrap();
        openapi["paths"]["/api/v1/realtime/auth"]["post"].clone()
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

    /// The replay request Conn sends (`contracts/realtime-auth.json`) is one the Hub accepts.
    #[test]
    fn the_shared_replay_request_is_accepted() {
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../contracts/realtime-auth.json")).unwrap();
        let input: super::GrantInput =
            serde_json::from_value(fixture["replay_request"].clone()).unwrap();
        assert_eq!(input.profile, Some(1));
        assert_eq!(input.replay.and_then(|replay| replay.after), Some(41));
    }

    #[test]
    fn realtime_auth_documents_the_replay_cursor_and_grant() {
        let operation = documented_auth();
        let request = &operation["requestBody"]["content"]["application/json"]["schema"];
        assert_eq!(request["additionalProperties"], false);
        assert_eq!(keys(&request["properties"]), ["profile", "replay"]);
        let replay = &request["properties"]["replay"];
        assert_eq!(replay["additionalProperties"], false);
        assert_eq!(keys(&replay["properties"]), ["after"]);

        let grant = &operation["responses"]["200"]["content"]["application/json"]["schema"]["properties"]
            ["data"];
        assert_eq!(grant["required"], json!(["token", "expires_at"]));
        let replay = &grant["properties"]["replay"];
        assert_eq!(
            replay["required"],
            json!(["stream", "subject", "inbox_prefix", "after"])
        );
        // The documented grant is exactly what `replay::Replay` serializes.
        assert_eq!(
            keys(&replay["properties"]),
            ["after", "inbox_prefix", "stream", "subject"]
        );

        assert_eq!(
            keys(&operation["responses"]),
            ["200", "403", "409", "422", "503"]
        );
        for (status, code) in [
            ("403", "realtime.profile_forbidden"),
            ("409", "realtime.cursor_unavailable"),
            ("503", "realtime.replay_unavailable"),
        ] {
            let description = operation["responses"][status]["description"]
                .as_str()
                .unwrap();
            assert!(description.contains(code), "{status} names {code}");
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn realtime_replay_grants_are_scoped_to_the_bound_profile(app: Application) {
        let s = state(&app).await;
        let auth = "/api/v1/realtime/auth";
        s.app
            .post("/api/v1/extensions/conn/enable")
            .with_ip(crate::api::tests::SERVING_IP)
            .await
            .assert_ok();
        let mut profiles = Vec::new();
        for name in ["bound", "other"] {
            let (status, created) = call(
                &s,
                Method::POST,
                "/api/v1/conn/profiles",
                Some(json!({"name": name})),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{created}");
            profiles.push(created["data"]["id"].as_i64().unwrap());
        }
        let (bound, other) = (profiles[0], profiles[1]);
        s.app
            .put("/api/v1/conn/me/profile")
            .with_ip(crate::api::tests::SERVING_IP)
            .json(json!({"profile_id": bound}))
            .await
            .assert_ok();

        // Each refusal answers before the Hub touches JetStream, so none of them needs NATS.
        for (body, status, code) in [
            (
                json!({"replay": {"after": 0}}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
            ),
            (
                json!({"profile": other, "replay": {"after": 0}}),
                StatusCode::FORBIDDEN,
                "realtime.profile_forbidden",
            ),
            (
                json!({"profile": other, "replay": {}}),
                StatusCode::FORBIDDEN,
                "realtime.profile_forbidden",
            ),
            (
                json!({"profile": bound, "replay": {"before": 3}}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
            ),
            (
                json!({"profile": bound, "replay": {"after": -1}}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
            ),
            (
                json!({"profile": bound, "cursor": 3}),
                StatusCode::UNPROCESSABLE_ENTITY,
                "validation.failed",
            ),
        ] {
            let (actual, reply) = call(&s, Method::POST, auth, Some(body.clone())).await;
            assert_eq!(actual, status, "{body}: {reply}");
            assert_eq!(reply["error"]["code"], code, "{body}");
            assert!(reply["data"].is_null(), "{body} mints no grant");
        }

        // A profile grant without replay carries no replay consumer: the fields of the shared fixture's grant.
        let fixture: Value =
            serde_json::from_str(include_str!("../../../../contracts/realtime-auth.json")).unwrap();
        let (status, reply) = call(&s, Method::POST, auth, Some(json!({"profile": bound}))).await;
        assert_eq!(status, StatusCode::OK, "{reply}");
        assert_eq!(keys(&reply["data"]), ["expires_at", "token"]);
        assert_eq!(
            keys(&reply["data"]),
            keys(&fixture["grant"]["answer"]["data"]),
            "contracts/realtime-auth.json grant"
        );
        assert!(reply["data"]["expires_at"].is_i64() && reply["data"]["token"].is_string());
        let (status, reply) = call(
            &s,
            Method::POST,
            auth,
            Some(json!({"profile": bound, "replay": null})),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "a null replay is no replay: {reply}"
        );
        assert!(reply["data"]["replay"].is_null());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn realtime_auth_refuses_cross_origin_posts_from_known_peers(app: Application) {
        let s = state(&app).await;
        let response = s
            .app
            .post("/api/v1/realtime/auth")
            .with_ip(crate::api::tests::SERVING_IP)
            .header("host", "hub.orbit")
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
