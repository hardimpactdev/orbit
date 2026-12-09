//! HTTP API. Each resource family lives in its own module and adds its routes in `routes`.

pub(crate) mod activity;
pub(crate) mod audit;
pub use orbit_gateway_nodes::api::clusters;
pub(crate) mod conn;
pub(crate) mod converge;
pub use orbit_gateway_databases::api::databases;
pub(crate) mod extensions;
pub use orbit_gateway_nodes::api::firewall_rules;
mod gateway;
mod gateway_releases;
pub use orbit_gateway_projects::api::github;
pub use orbit_gateway_projects::api::github_token;
pub(crate) mod idempotency;
pub use orbit_gateway_instances::api::instances;
pub use orbit_gateway_nodes::api::node_access;
pub use orbit_gateway_nodes::api::node_settings;
mod node_relocate;
pub use orbit_gateway_core::api::operations;
pub use orbit_gateway_nodes::api::nodes;
pub use orbit_gateway_processes::api::processes;
pub use orbit_gateway_projects::api::projects;
mod realtime;
pub use orbit_gateway_instances::api::seed_archives;
pub use orbit_gateway_nodes::api::vpn;
pub use orbit_gateway_routes::api::routes;
pub use orbit_gateway_schedules::api::schedules;
pub use orbit_gateway_tools::api::tools;
pub use orbit_gateway_websockets::api::websockets;

#[cfg(test)]
mod conn_client_tests;
#[cfg(test)]
mod conn_profiles_tests;
#[cfg(test)]
mod conn_tests;
#[cfg(test)]
mod idempotency_tests;
#[cfg(test)]
mod resume_tests;
#[cfg(test)]
mod tasks_extension_tests;
#[cfg(test)]
pub(crate) mod tests;

use axum::{
    Json,
    http::{Method, StatusCode, header},
    response::IntoResponse,
};
use laravel::{
    container::Inject,
    http::{Next, Request, middleware},
    routing::Router,
};

use crate::AppState;

/// Finds the operation for a matched route. Laravel also serves HEAD on GET routes.
pub(crate) fn operation(method: &Method, uri: &str) -> Option<&'static Operation> {
    let method = if *method == Method::HEAD {
        &Method::GET
    } else {
        method
    };
    catalogue()
        .iter()
        .find(|op| op.method == *method && op.path == uri)
}

/// Registers `/health`, the peer-authenticated API and MCP, and the GitHub App callbacks.
pub fn routes(route: &mut Router) {
    crate::model_forwarder::routes(route);
    let mut operations = Vec::new();
    let mut api = Api::new(route, &mut operations, "");
    api.get("gateway:health", "/health", async || {
        Json(crate::gateway_release::Health {
            status: "ok".into(),
            version: crate::gateway_release::VERSION.into(),
        })
    });
    api.http_only("gateway:health");
    // The GitHub callbacks verify their own state or webhook signature.
    route.prefix(PREFIX).group(|route| {
        github::public_routes(&mut Api::new(route, &mut operations, PREFIX));
    });
    // A grant's query string carries a short-lived credential. The download stays outside activity auditing.
    route
        .prefix(PREFIX)
        .middleware(identify_caller)
        .group(|route| {
            let api = &mut Api::new(route, &mut operations, PREFIX);
            api.get(
                "gateway:agent-asset:download",
                orbit_gateway_core::release_assets::DOWNLOAD_ROUTE,
                crate::gateway_release::agent_assets::download,
            );
            api.http_only("gateway:agent-asset:download");
        });
    route
        .prefix(PREFIX)
        .middleware(identify_caller)
        .middleware(audit::record_activity)
        .middleware(admit_caller)
        .middleware(idempotency::handle)
        .group(|route| {
            let route = &mut Api::new(route, &mut operations, PREFIX);
            activity::routes(route);
            clusters::routes(route);
            realtime::routes(route);
            gateway::routes(route);
            gateway_releases::routes(route);
            github::routes(route);
            github_token::routes(route);
            nodes::routes(route);
            crate::node_maintenance::routes(route);
            node_access::routes(route);
            node_settings::routes(route);
            node_relocate::routes(route);
            firewall_rules::routes(route);
            conn::routes(route);
            converge::routes(route);
            operations::routes(route);
            processes::routes(route);
            projects::routes(route);
            instances::routes(route);
            routes::routes(route);
            databases::routes(route);
            websockets::routes(route);
            schedules::routes(route);
            seed_archives::routes(route);
            tools::routes(route);
            vpn::routes(route);
            extensions::routes(route);
        });
    route
        .middleware(identify_caller)
        .middleware(admit_caller)
        // MCP dispatches the slow synchronous database reads in-process, so it needs their budget, not the default.
        .middleware(laravel::http::middleware::Timeout::after(
            crate::operations::DATABASE_READ_TIMEOUT + std::time::Duration::from_secs(10),
        ))
        .group(|route| {
            let mut api = Api::new(route, &mut operations, "");
            api.post("mcp:tools", "/mcp", crate::mcp::handle);
            api.http_only("mcp:tools");
        });
    // Each application registers the same routes. That includes all extensions, independent of their switches.
    register_catalogue(operations);
}

#[middleware]
async fn admit_caller(
    state: Inject<AppState>,
    request: Request,
    next: Next,
) -> laravel::http::Response {
    match authorize_caller(&state, &request).await {
        Ok(()) => next.run(request).await,
        Err(err) if request.uri().path() == "/mcp" => {
            laravel::http::Response::from_http(crate::mcp::record_refusal(request, err).await)
        }
        Err(err) => laravel::http::Response::from_http(err.into_response()),
    }
}

async fn authorize_caller(state: &AppState, request: &Request) -> ApiResult<()> {
    use crate::access::{self, Caller};

    let caller = request.extension::<Caller>().ok_or_else(|| {
        ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.identity_unknown",
            "Active WireGuard peer identity required.",
        )
    })?;
    // Even a simple cross-origin browser request can change records. Refuse it before dispatch.
    if !browser_origin_allowed(request) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "peer.origin_forbidden",
            "Cross-origin browser requests are forbidden.",
        ));
    }
    let scope = request
        .current_route()
        .map_or(access::Scope::Gateway, |route| {
            let operation = operation(request.method(), route.uri());
            if operation.is_some_and(|op| op.peer) {
                access::Scope::Peer
            } else if operation.is_some_and(|op| op.extension.is_some())
                && let Some((_, project)) =
                    route.params().iter().find(|(name, _)| name == "project")
            {
                access::Scope::Project(project.clone())
            } else {
                access::scope(request.method(), route.uri(), route.params())
            }
        });
    require_access(state, caller, &scope).await
}

fn browser_origin_allowed(request: &Request) -> bool {
    if request.headers().contains_key("sec-fetch-site")
        && !matches!(
            request.header("sec-fetch-site"),
            Some("same-origin" | "none")
        )
    {
        return false;
    }
    if !request.headers().contains_key(header::ORIGIN) {
        return true;
    }
    let scheme = if request
        .extension::<crate::access::TrustedProxyForwarded>()
        .is_some()
    {
        match request
            .header("x-orbit-forwarded-proto")
            .or_else(|| request.header("x-forwarded-proto"))
        {
            Some(proto) if proto.eq_ignore_ascii_case("https") => "https",
            Some(proto) if proto.eq_ignore_ascii_case("http") => "http",
            _ => request.uri().scheme_str().unwrap_or("http"),
        }
    } else {
        request.uri().scheme_str().unwrap_or("http")
    };
    let host = request
        .header(header::HOST)
        .or_else(|| request.uri().authority().map(|value| value.as_str()));
    match (request.header(header::ORIGIN), host) {
        (Some(origin), Some(host)) => origin.eq_ignore_ascii_case(&format!("{scheme}://{host}")),
        _ => false,
    }
}

pub use orbit_gateway_core::api::*;
/// Release admissions return a release record whose run phase links the Operation.
fn accepted_operation_id(body: &serde_json::Value) -> Option<&str> {
    body["data"]["id"]
        .as_str()
        .or_else(|| body["data"]["phases"]["run"]["operation_id"].as_str())
}

#[cfg(test)]
mod resource_tests;
