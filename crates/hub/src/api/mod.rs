//! HTTP API. Each resource family lives in its own module and adds its routes in `routes`.

pub(crate) mod activity;
pub(crate) mod annotations;
pub(crate) mod audit;
pub use orbit_hub_nodes::api::clusters;
pub(crate) mod conn;
pub(crate) mod conn_thread_filings;
pub(crate) mod converge;
pub use orbit_hub_databases::api::databases;
pub(crate) mod extensions;
pub use orbit_hub_nodes::api::firewall_access;
pub use orbit_hub_nodes::api::firewall_audit;
pub use orbit_hub_nodes::api::firewall_rules;
pub use orbit_hub_nodes::api::ufw_retire;
mod hub;
mod hub_releases;
mod release_pipelines;
mod release_storage;
pub use orbit_hub_projects::api::ci_inventory;
pub use orbit_hub_projects::api::ci_jobs;
pub use orbit_hub_projects::api::github;
pub use orbit_hub_projects::api::github_oauth;
pub use orbit_hub_projects::api::github_token;
pub use orbit_hub_projects::api::scaleset;
pub(crate) mod idempotency;
pub(crate) mod insights;
pub use orbit_hub_instances::api::instances;
pub use orbit_hub_nodes::api::node_access;
pub use orbit_hub_nodes::api::node_settings;
mod node_relocate;
pub use orbit_hub_core::api::operations;
pub use orbit_hub_nodes::api::nodes;
pub use orbit_hub_processes::api::processes;
pub use orbit_hub_projects::api::projects;
pub use orbit_hub_projects::api::pull_requests;
mod realtime;
pub(crate) mod remote_control;
pub use orbit_hub_instances::api::seed_archives;
pub use orbit_hub_nodes::api::vpn;
pub use orbit_hub_routes::api::routes;
pub use orbit_hub_schedules::api::schedules;
pub use orbit_hub_tools::api::tools;
pub use orbit_hub_websockets::api::websockets;

#[cfg(test)]
mod ai_router_credentials_tests;
#[cfg(test)]
mod ai_router_nodes_tests;
#[cfg(test)]
mod annotation_screenshot_tests;
#[cfg(test)]
mod annotations_tests;
#[cfg(test)]
mod conn_client_tests;
#[cfg(test)]
mod conn_profiles_tests;
#[cfg(test)]
mod conn_tests;
#[cfg(test)]
mod conn_thread_filings_tests;
#[cfg(test)]
mod idempotency_tests;
#[cfg(test)]
mod instance_caller_tests;
#[cfg(test)]
mod node_fifo_tests;
#[cfg(test)]
mod remote_control_tests;
#[cfg(test)]
mod resolve_tests;
#[cfg(test)]
mod resume_tests;
#[cfg(test)]
mod scaleset_macos_tests;
#[cfg(all(test, target_os = "linux"))]
mod scaleset_tests;
#[cfg(test)]
mod secret_json_tests;
#[cfg(test)]
mod tasks_extension_tests;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod wake_and_me_tests;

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
    let mut operations = Vec::new();
    let mut api = Api::new(route, &mut operations, "");
    api.get("hub:health", "/health", async || {
        Json(crate::hub_release::Health {
            status: "ok".into(),
            version: crate::hub_release::VERSION.into(),
        })
    });
    api.http_only("hub:health");
    // These routes authenticate independently of the peer API. None accepts an Instance caller.
    route.middleware(refuse_instance_caller).group(|route| {
        crate::hub_release::macos_signing::routes(route);
        route.prefix(PREFIX).group(|route| {
            github::public_routes(&mut Api::new(route, &mut operations, PREFIX));
        });
    });
    // A grant's query string carries a short-lived credential. The download stays outside activity auditing.
    route
        .prefix(PREFIX)
        .middleware(identify_caller)
        .middleware(vouch_instance_caller)
        .group(|route| {
            let api = &mut Api::new(route, &mut operations, PREFIX);
            api.get(
                "hub:agent-asset:download",
                orbit_hub_core::release_assets::DOWNLOAD_ROUTE,
                crate::hub_release::agent_assets::download,
            );
            api.http_only("hub:agent-asset:download");
            github_oauth::callback_routes(api);
        });
    route
        .prefix(PREFIX)
        .middleware(identify_caller)
        .middleware(audit::record_activity)
        .middleware(vouch_instance_caller)
        .middleware(admit_caller)
        .middleware(idempotency::handle)
        .group(|route| {
            let route = &mut Api::new(route, &mut operations, PREFIX);
            activity::routes(route);
            annotations::routes(route);
            clusters::routes(route);
            realtime::routes(route);
            hub::routes(route);
            hub_releases::routes(route);
            insights::routes(route);
            release_pipelines::routes(route);
            release_storage::routes(route);
            github::routes(route);
            github_oauth::routes(route);
            ci_inventory::routes(route);
            ci_jobs::routes(route);
            github_token::routes(route);
            pull_requests::routes(route);
            scaleset::routes(route);
            nodes::routes(route);
            crate::node_maintenance::routes(route);
            crate::provider_check::routes(route);
            node_access::routes(route);
            node_settings::routes(route);
            node_relocate::routes(route);
            firewall_access::routes(route);
            ufw_retire::routes(route);
            firewall_audit::routes(route);
            firewall_rules::routes(route);
            conn::routes(route);
            remote_control::routes(route);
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
        .middleware(vouch_instance_caller)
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
async fn refuse_instance_caller(request: Request, next: Next) -> laravel::http::Response {
    use crate::access::instance_caller;

    if request.headers().contains_key(instance_caller::HEADER) {
        return laravel::http::Response::from_http(instance_caller::refused().into_response());
    }
    next.run(request).await
}

/// Narrows a call that names an Instance (`X-Orbit-Instance`) to that Instance, or refuses it
/// ([`crate::access::instance_caller`]). The call keeps acting as its node; its idempotency keys are scoped to the
/// Instance. A call without the header passes unchanged.
#[middleware]
async fn vouch_instance_caller(
    state: Inject<AppState>,
    mut request: Request,
    next: Next,
) -> laravel::http::Response {
    use crate::access::{Caller, instance_caller};

    if !request.headers().contains_key(instance_caller::HEADER) {
        return next.run(request).await;
    }
    let operation = request
        .current_route()
        .and_then(|route| operation(request.method(), route.uri()))
        .map(|op| op.name);
    let node = request
        .extension::<Caller>()
        .map(|caller| caller.node.clone());
    match instance_caller::vouch(
        &state.subject_prefix,
        node.as_deref(),
        operation,
        request.headers(),
    )
    .await
    {
        Ok(Some(instance)) => {
            if let Some(caller) = request.extensions_mut().get_mut::<Caller>() {
                caller.idempotency_scope = instance.idempotency_scope(&caller.idempotency_scope);
            }
            request.extensions_mut().insert(instance);
            next.run(request).await
        }
        Ok(None) => next.run(request).await,
        Err(err) => laravel::http::Response::from_http(err.into_response()),
    }
}

#[middleware]
async fn admit_caller(
    state: Inject<AppState>,
    request: Request,
    next: Next,
) -> laravel::http::Response {
    // Whoever is authorized here is whom the names of the request mean until it ends.
    let handled = async {
        match authorize_caller(&state, &request).await {
            Ok(()) => next.run(request).await,
            Err(err) if request.uri().path() == "/mcp" => {
                laravel::http::Response::from_http(crate::mcp::record_refusal(request, err).await)
            }
            Err(err) => laravel::http::Response::from_http(err.into_response()),
        }
    };
    orbit_hub_core::node_rename::request(&state, handled).await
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
    let scope = request.current_route().map_or(access::Scope::Hub, |route| {
        let operation = operation(request.method(), route.uri());
        if operation.is_some_and(|op| op.peer) {
            access::Scope::Peer
        } else if operation.is_some_and(|op| op.extension.is_some())
            && let Some((_, project)) = route.params().iter().find(|(name, _)| name == "project")
        {
            access::Scope::Project(project.clone())
        } else {
            access::scope(request.method(), route.uri(), route.params())
        }
    });
    require_access(state, caller, &scope).await
}

fn browser_origin_allowed(request: &Request) -> bool {
    request_origin_allowed(
        request.headers(),
        request.uri(),
        request
            .extension::<crate::access::TrustedProxyForwarded>()
            .is_some(),
    )
}

pub(crate) fn request_origin_allowed(
    headers: &axum::http::HeaderMap,
    uri: &axum::http::Uri,
    forwarded: bool,
) -> bool {
    origin_allowed(
        &crate::access::HubHosts::configured(),
        headers,
        uri,
        forwarded,
    )
}

/// Whether a request is no cross-origin browser request, and no same-origin one from a rebound DNS name.
///
/// A browser cannot hide where a request comes from: it sets `Sec-Fetch-Site`, sends `Origin` on every request that
/// changes records, and names the page's host in `Host`. DNS rebinding makes a foreign page same-origin with the
/// Hub's address, so `Origin` and `Sec-Fetch-Site` agree with `Host` there. The `Host` itself gives it away: it is
/// not one of the Hub's names. `forwarded` is true when a trusted proxy supplied the request scheme.
fn origin_allowed(
    hosts: &crate::access::HubHosts,
    headers: &axum::http::HeaderMap,
    uri: &axum::http::Uri,
    forwarded: bool,
) -> bool {
    let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
    if headers.contains_key("sec-fetch-site")
        && !matches!(text("sec-fetch-site"), Some("same-origin" | "none"))
    {
        return false;
    }
    let mut named = headers.get_all(header::HOST).iter();
    let host = match (named.next(), named.next()) {
        (Some(value), None) => match value.to_str() {
            Ok(host) => Some(host),
            Err(_) => return false,
        },
        (Some(_), Some(_)) => return false,
        (None, _) => uri.authority().map(|authority| authority.as_str()),
    };
    // Only a client that is no browser leaves the host out; a browser always names one.
    if host.is_some_and(|host| !hosts.allows(host)) {
        return false;
    }
    if !headers.contains_key(header::ORIGIN) {
        return true;
    }
    #[expect(clippy::double_ended_iterator_last)]
    let forwarded_scheme = if forwarded {
        headers
            .get_all("x-forwarded-proto")
            .iter()
            .last()
            .and_then(|value| value.to_str().ok())
            .and_then(|raw| raw.rsplit(',').next())
            .map(str::trim)
    } else {
        None
    };
    let scheme = match forwarded_scheme {
        Some(proto) if proto.eq_ignore_ascii_case("https") => "https",
        Some(proto) if proto.eq_ignore_ascii_case("http") => "http",
        _ => uri.scheme_str().unwrap_or("http"),
    };
    match (text(header::ORIGIN.as_str()), host) {
        (Some(origin), Some(host)) => origin.eq_ignore_ascii_case(&format!("{scheme}://{host}")),
        _ => false,
    }
}

pub use orbit_hub_core::api::*;
/// Release admissions return a release record whose run phase links the Operation.
fn accepted_operation_id(body: &serde_json::Value) -> Option<&str> {
    body["data"]["id"]
        .as_str()
        .or_else(|| body["data"]["phases"]["run"]["operation_id"].as_str())
}

#[cfg(test)]
mod origin_tests {
    use axum::http::{HeaderMap, Uri, header};

    use super::origin_allowed;
    use crate::access::HubHosts;
    use crate::vpn::zone::LEGACY_HUB_NAME;

    fn allowed(pairs: &[(&'static str, &str)], forwarded: bool) -> bool {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(*name, value.parse().unwrap());
        }
        let hosts = HubHosts::for_suffix("orbit");
        origin_allowed(
            &hosts,
            &headers,
            &Uri::from_static("/api/v1/nodes"),
            forwarded,
        )
    }

    /// The zone publishes the fixed private names whatever `ORBIT_DOMAIN_SUFFIX` is, and agents and clients use them: a
    /// Hub under another suffix admits both, beside its own names and a release origin still at the older one.
    #[test]
    fn a_custom_domain_suffix_admits_the_fixed_private_names() {
        let hosts = HubHosts::for_suffix("mesh").with(LEGACY_HUB_NAME);
        let admitted = |host: &str| {
            let mut headers = HeaderMap::new();
            headers.append("host", host.parse().unwrap());
            origin_allowed(&hosts, &headers, &Uri::from_static("/api/v1/nodes"), false)
        };
        for host in ["hub.orbit", LEGACY_HUB_NAME, "hub.mesh", "gateway.mesh"] {
            assert!(admitted(host), "{host}");
        }
        for host in ["hub.orbit.mesh", "evil.hub.orbit", "node.orbit", "hub.test"] {
            assert!(!admitted(host), "{host}");
        }
    }

    #[test]
    fn requests_to_the_hubs_own_names_and_addresses_pass() {
        // Agents and scripts: a host, no browser headers.
        assert!(allowed(&[("host", "10.44.0.1:8080")], false));
        for host in ["hub.orbit", LEGACY_HUB_NAME] {
            assert!(allowed(&[("host", host)], false), "{host}");
        }
        // A client that is no browser may leave the host out.
        assert!(allowed(&[], false));
        // A same-origin browser request, by address and by name.
        assert!(allowed(
            &[
                ("host", "10.44.0.1:8080"),
                ("origin", "http://10.44.0.1:8080"),
                ("sec-fetch-site", "same-origin"),
            ],
            false,
        ));
        assert!(allowed(
            &[("host", "hub.orbit"), ("sec-fetch-site", "none")],
            false,
        ));
        // Behind the trusted proxy the browser's scheme is the forwarded one.
        let proxied = [
            ("host", "hub.orbit"),
            ("origin", "https://hub.orbit"),
            ("x-forwarded-proto", "https"),
            ("sec-fetch-site", "same-origin"),
        ];
        assert!(allowed(&proxied, true));
        assert!(
            !allowed(&proxied, false),
            "an untrusted peer sets no scheme"
        );
    }

    #[test]
    fn origin_allowed_uses_only_the_last_forwarded_proto_entry() {
        let mut headers = vec![
            ("host", "hub.orbit"),
            ("origin", "https://hub.orbit"),
            ("x-orbit-forwarded-proto", "https"),
        ];
        assert!(!allowed(&headers, true));

        headers.push(("x-forwarded-proto", "http"));
        assert!(!allowed(&headers, true));
        headers.push(("x-forwarded-proto", "http, HTTPS "));
        assert!(allowed(&headers, true));
    }

    #[test]
    fn a_rebound_host_is_refused_even_when_the_browser_calls_it_same_origin() {
        // After rebinding, the attacker's page is same-origin with the Hub's address: a read has no Origin.
        assert!(!allowed(
            &[
                ("host", "attacker.example:8080"),
                ("sec-fetch-site", "same-origin"),
            ],
            false,
        ));
        // A write carries an Origin that matches the rebound Host exactly.
        assert!(!allowed(
            &[
                ("host", "attacker.example:8080"),
                ("origin", "http://attacker.example:8080"),
                ("sec-fetch-site", "same-origin"),
            ],
            false,
        ));
        // An older browser sends no Sec-Fetch-Site at all.
        assert!(!allowed(&[("host", "attacker.example:8080")], false));
        // Names that only resemble the Hub's.
        for host in ["hub.orbit.attacker.example", "evil.hub.orbit"] {
            assert!(!allowed(&[("host", host)], false), "{host}");
        }
        // A forwarded host does not stand in for the Host the request arrived with.
        assert!(!allowed(
            &[
                ("host", "attacker.example"),
                ("x-forwarded-host", "hub.orbit"),
                ("origin", "https://attacker.example"),
                ("x-forwarded-proto", "https"),
            ],
            true,
        ));
    }

    #[test]
    fn cross_origin_and_malformed_requests_are_refused() {
        assert!(!allowed(
            &[
                ("host", "hub.orbit"),
                ("origin", "https://attacker.example"),
            ],
            false,
        ));
        assert!(!allowed(
            &[("host", "hub.orbit"), ("sec-fetch-site", "cross-site")],
            false,
        ));
        assert!(!allowed(
            &[("host", "hub.orbit"), ("sec-fetch-site", "same-site")],
            false,
        ));
        // An Origin needs a host to compare with.
        assert!(!allowed(&[("origin", "http://hub.orbit")], false));
        // Two Host headers name no single host.
        assert!(!allowed(
            &[("host", "hub.orbit"), ("host", "attacker.example")],
            false,
        ));
        let mut headers = HeaderMap::new();
        headers.insert(
            header::HOST,
            axum::http::HeaderValue::from_bytes(b"hub.orbit\xff").unwrap(),
        );
        assert!(!origin_allowed(
            &HubHosts::for_suffix("orbit"),
            &headers,
            &Uri::from_static("/"),
            false,
        ));
    }

    #[test]
    fn an_http2_authority_is_checked_like_a_host_header() {
        let hosts = HubHosts::for_suffix("orbit");
        let headers = HeaderMap::new();
        assert!(origin_allowed(
            &hosts,
            &headers,
            &Uri::from_static("https://hub.orbit/api/v1/nodes"),
            false,
        ));
        assert!(!origin_allowed(
            &hosts,
            &headers,
            &Uri::from_static("https://attacker.example/api/v1/nodes"),
            false,
        ));
    }
}

#[cfg(test)]
pub(crate) mod metrics_node_tests;
#[cfg(test)]
mod resource_tests;
