//! The `conn` extension: what Conn devices read from the Gateway besides held sessions.
//!
//! Profiles: a profile is a named settings document that the nodes bound to it share (Conn on the Mac, the Mini and
//! the iPhone). Its sections are versioned one by one, so devices that change different sections never conflict.
//!
//! | Command | Route | MCP tool |
//! | --- | --- | --- |
//! | `conn:me` | `GET /conn/me` | `conn-me` |
//! | `conn:me:profile` | `PUT /conn/me/profile` | `conn-me-profile` |
//! | `conn:profile:list` | `GET /conn/profiles` | `conn-profile-list` |
//! | `conn:profile:create` | `POST /conn/profiles` | `conn-profile-create` |
//! | `conn:profile:settings:show` | `GET /conn/profiles/{profile}/settings` | `conn-profile-settings-show` |
//! | `conn:profile:settings:patch` | `PATCH /conn/profiles/{profile}/settings` | `conn-profile-settings-patch` |

use axum::Extension as Ext;
use axum::body::Bytes;
use axum::extract::Path;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use laravel::db::Migrations;
use laravel::routing::Router;
use orbit_extension::{Caller, Extension, Refusal, Registry, Tool, ToolResult};
use serde_json::{Value, json};

mod profiles;
mod sections;
mod store;
#[cfg(test)]
mod testing;
mod validation;

/// The extension's switch slug.
pub const SLUG: &str = "conn";

#[derive(Debug)]
struct Conn;

impl Extension for Conn {
    fn slug(&self) -> &'static str {
        SLUG
    }

    fn description(&self) -> &'static str {
        "Conn devices share their settings through profiles."
    }

    fn routes(&self, route: &mut Router) {
        route.get("/conn/me", me_route);
        route.put("/conn/me/profile", bind_route);
        route.get("/conn/profiles", list_route);
        route.post("/conn/profiles", create_route);
        route.get("/conn/profiles/{profile}/settings", show_route);
        route.patch("/conn/profiles/{profile}/settings", patch_route);
    }

    fn tools(&self) -> Vec<Tool> {
        tools()
    }

    fn migrations(&self) -> Migrations {
        laravel::db::migrations!("database/migrations")
    }
}

/// Adds the conn extension to the Gateway's registry.
pub fn register(registry: &mut Registry) {
    registry.register(Conn);
}

// ---- HTTP ----

/// The Gateway's error envelope, `{"error": {"code", "message", "details"?}}`.
fn refused(refusal: &Refusal) -> Response {
    let mut error = json!({"code": refusal.code, "message": refusal.message});
    if let Some(details) = &refusal.details {
        error["details"] = details.clone();
    }
    let status = StatusCode::from_u16(refusal.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, axum::Json(json!({ "error": error }))).into_response()
}

fn respond(status: StatusCode, outcome: Result<Value, Refusal>) -> Response {
    match outcome {
        Ok(body) => (status, axum::Json(body)).into_response(),
        Err(refusal) => refused(&refusal),
    }
}

/// The request body as JSON, or 422 `validation_failed`.
fn json_body(body: &Bytes) -> Result<Value, Refusal> {
    serde_json::from_slice(body).map_err(|e| {
        Refusal::new(
            422,
            "validation_failed",
            format!("the body must be JSON: {e}"),
        )
    })
}

fn caller(extension: Option<&Ext<Caller>>) -> Option<&Caller> {
    extension.map(|Ext(caller)| caller)
}

async fn me_route(by: Option<Ext<Caller>>) -> Response {
    respond(StatusCode::OK, profiles::me(caller(by.as_ref())).await)
}

async fn bind_route(by: Option<Ext<Caller>>, body: Bytes) -> Response {
    let outcome = match json_body(&body) {
        Ok(body) => profiles::bind(caller(by.as_ref()), &body).await,
        Err(refusal) => Err(refusal),
    };
    respond(StatusCode::OK, outcome)
}

async fn list_route() -> Response {
    respond(StatusCode::OK, profiles::list().await)
}

async fn create_route(body: Bytes) -> Response {
    let outcome = match json_body(&body) {
        Ok(body) => profiles::create(&body).await,
        Err(refusal) => Err(refusal),
    };
    respond(StatusCode::CREATED, outcome)
}

async fn show_route(Path(profile): Path<String>) -> Response {
    respond(StatusCode::OK, profiles::show(&profile).await)
}

async fn patch_route(
    by: Option<Ext<Caller>>,
    Path(profile): Path<String>,
    body: Bytes,
) -> Response {
    let outcome = match json_body(&body) {
        Ok(body) => profiles::patch(caller(by.as_ref()), &profile, &body).await,
        Err(refusal) => Err(refusal),
    };
    respond(StatusCode::OK, outcome)
}

// ---- MCP ----

/// The `profile` argument: a profile id or name.
fn profile_argument(arguments: &Value) -> Result<String, Refusal> {
    match &arguments["profile"] {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err(Refusal::new(
            422,
            "validation_failed",
            "profile must be a profile id or name",
        )),
    }
}

fn profile_schema() -> Value {
    json!({
        "type": ["integer", "string"],
        "description": "The profile's id, or its name.",
    })
}

fn tools() -> Vec<Tool> {
    vec![
        Tool::new(
            "conn-me",
            "Show the calling node and the Conn profile it is bound to (null before it binds).",
            json!({"type": "object", "properties": {}}),
            async |_| -> ToolResult { profiles::me(Caller::current().as_ref()).await },
        )
        .read_only(),
        Tool::new(
            "conn-me-profile",
            "Bind the calling node to one Conn profile, replacing any earlier binding.",
            json!({
                "type": "object",
                "properties": {"profile_id": {"type": "integer", "description": "The profile's id."}},
                "required": ["profile_id"],
            }),
            async |arguments| -> ToolResult { profiles::bind(Caller::current().as_ref(), &arguments).await },
        ),
        Tool::new(
            "conn-profile-list",
            "List every Conn profile by name, with its settings version.",
            json!({"type": "object", "properties": {}}),
            async |_| -> ToolResult { profiles::list().await },
        )
        .read_only(),
        Tool::new(
            "conn-profile-create",
            "Create a Conn profile with an empty settings document. Names are unique, at most 100 characters.",
            json!({
                "type": "object",
                "properties": {"name": {"type": "string", "maxLength": 100}},
                "required": ["name"],
            }),
            async |arguments| -> ToolResult { profiles::create(&arguments).await },
        ),
        Tool::new(
            "conn-profile-settings-show",
            "Show a Conn profile's settings document (workspaces, appearance, attachedThreads, sidebarHiddenThreads, panels, devices) with the version of each section.",
            json!({
                "type": "object",
                "properties": {"profile": profile_schema()},
                "required": ["profile"],
            }),
            async |arguments| -> ToolResult { profiles::show(&profile_argument(&arguments)?).await },
        )
        .read_only(),
        Tool::new(
            "conn-profile-settings-patch",
            "Change sections of a Conn profile's settings document. Send each section with the version you read and its new value; null removes it. A section at another version refuses the whole patch with conn.settings_version_conflict.",
            json!({
                "type": "object",
                "properties": {
                    "profile": profile_schema(),
                    "sections": {
                        "type": "object",
                        "description": "By section name (workspaces, appearance, attachedThreads, sidebarHiddenThreads, panels or devices.<type>): {\"version\": <the version read>, \"value\": <the new value, or null>}.",
                        "additionalProperties": {
                            "type": "object",
                            "properties": {"version": {"type": "integer", "minimum": 0}, "value": {}},
                            "required": ["version", "value"],
                        },
                    },
                },
                "required": ["profile", "sections"],
            }),
            async |arguments| -> ToolResult {
                let profile = profile_argument(&arguments)?;
                profiles::patch(Caller::current().as_ref(), &profile, &arguments).await
            },
        ),
    ]
}
