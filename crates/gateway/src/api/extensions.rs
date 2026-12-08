//! The extension family (`extension:list`, `extension:enable`, `extension:disable`) and the switch in front of every
//! extension's routes.
//!
//! Every extension's routes always register, so the API's schema does not depend on the switch. Each extension's
//! routes sit behind [`RequireEnabledExtension`], which refuses them with 409 `extension.disabled` while the switch is
//! off. The Gateway is the only gate: node agents run what the Gateway sends them and never read a switch.

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Path},
    http::StatusCode,
};
use laravel::{
    http::{Middleware, Next, Request, Response},
    routing::Router,
};
use orbit_extension::{Caller, Extension, SwitchError};
use serde_json::{Value, json};

use super::{ApiError, ApiResult, data, transaction};
use crate::{
    db::{self, extensions::Store},
    extensions::registry,
};

pub fn routes(route: &mut Router) {
    route.get("/extensions", list_route);
    route.post("/extensions/{extension}/enable", enable_route);
    route.post("/extensions/{extension}/disable", disable_route);
    for extension in registry().iter() {
        route
            .middleware(RequireEnabledExtension(extension.slug()))
            .group(|route| extension.routes(route));
    }
}

/// Refuses an extension's routes with 409 `extension.disabled` while its switch is off.
struct RequireEnabledExtension(&'static str);

impl Middleware for RequireEnabledExtension {
    async fn handle(&self, mut request: Request, next: Next) -> laravel::Result<Response> {
        Ok(match db::extensions::is_enabled(self.0).await {
            Ok(true) => {
                let identity = match request.extension::<ConnectInfo<SocketAddr>>() {
                    Some(ConnectInfo(peer)) => crate::extension_host::caller(peer.ip()).await,
                    None => Ok(Caller::Unidentified),
                };
                match identity {
                    Ok(caller) => {
                        request.extensions_mut().insert(caller);
                        next.run(request).await
                    }
                    Err(err) => laravel::http::IntoResponse::into_response(err),
                }
            }
            Ok(false) => laravel::http::IntoResponse::into_response(disabled(self.0)),
            Err(err) => laravel::http::IntoResponse::into_response(ApiError::from(err)),
        })
    }
}

/// The refusal of a disabled extension's route or MCP tool.
pub fn disabled(slug: &str) -> ApiError {
    ApiError::conflict(
        "extension.disabled",
        format!("The {slug} extension is disabled."),
    )
}

fn view(extension: &dyn Extension, enabled: bool) -> Value {
    json!({
        "name": extension.slug(),
        "description": extension.description(),
        "dependencies": extension.dependencies(),
        "enabled": enabled,
    })
}

/// `extension:list`: every extension in registration order, with its switch.
pub async fn list() -> ApiResult<Value> {
    let enabled = db::extensions::enabled().await?;
    Ok(Value::Array(
        registry()
            .iter()
            .map(|e| view(e, enabled.iter().any(|slug| slug == e.slug())))
            .collect(),
    ))
}

/// `extension:enable`: refuses while a dependency is off, runs the enable check, then turns the switch on.
pub async fn enable(slug: &str) -> ApiResult<Value> {
    transaction(async || registry().enable(slug, &Store).await.map_err(refusal)).await?;
    Ok(json!({"name": slug, "enabled": true}))
}

/// `extension:disable`: refuses while an enabled extension depends on it, turns the switch off, then runs the disable
/// hook. The extension's data stays.
pub async fn disable(slug: &str) -> ApiResult<Value> {
    transaction(async || registry().disable(slug, &Store).await.map_err(refusal)).await?;
    Ok(json!({"name": slug, "enabled": false}))
}

fn refusal(error: SwitchError<laravel::Error>) -> ApiError {
    match error {
        SwitchError::Unknown { extension } => {
            let known: Vec<_> = registry().iter().map(Extension::slug).collect();
            ApiError::validation(
                "extension",
                format!(
                    "unknown extension {extension}; the extensions are: {}",
                    known.join(", ")
                ),
            )
        }
        SwitchError::DependencyDisabled {
            extension,
            dependency,
        } => ApiError::conflict(
            "extension.dependency_disabled",
            format!(
                "The {extension} extension needs the {dependency} extension. Enable {dependency} first."
            ),
        )
        .with_details(json!({"extension": extension, "dependency": dependency})),
        SwitchError::Required {
            extension,
            required_by,
        } => ApiError::conflict(
            "extension.required",
            format!(
                "The {required_by} extension needs the {extension} extension. Disable {required_by} first."
            ),
        )
        .with_details(json!({"extension": extension, "required_by": required_by})),
        SwitchError::Hook(refusal) => refusal.into(),
        SwitchError::Store(err) => err.into(),
        _ => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "unexpected extension switch refusal",
        ),
    }
}

async fn list_route() -> ApiResult {
    Ok(data(list().await?))
}

async fn enable_route(Path(extension): Path<String>) -> ApiResult {
    Ok(data(enable(&extension).await?))
}

async fn disable_route(Path(extension): Path<String>) -> ApiResult {
    Ok(data(disable(&extension).await?))
}

#[cfg(test)]
#[path = "extensions_tests.rs"]
mod tests;
