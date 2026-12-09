//! Gateway model forwarding. Only this process decrypts the upstream client key.

use axum::{
    body::Body,
    http::{HeaderValue, Response, StatusCode, Uri, header},
};
use laravel::{container::Inject, crypt::Encrypted, routing::Router};
use orbit_ai_forwarder::{RELAY_PATH, Route, request_headers, response_headers, route};
use orbit_extension::{Host, HostResult, Refusal};

/// The shared HTTP pool for model requests. Redirects and host proxy variables cannot forward the credential.
#[derive(Debug)]
pub(crate) struct Relay {
    http: Result<reqwest::Client, reqwest::Error>,
}

impl Default for Relay {
    fn default() -> Self {
        laravel_core::tls::install_crypto_provider();
        Self {
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(5))
                .build(),
        }
    }
}

pub(crate) fn routes(router: &mut Router) {
    let path = format!("{RELAY_PATH}/{{*model_path}}");
    router.get(&path, forward);
    router.post(&path, forward);
}

async fn forward(
    host: Inject<dyn Host>,
    relay: Inject<Relay>,
    request: laravel::http::Request,
) -> HostResult<Response<Body>> {
    let request = request.into_http();
    if !host.extension_enabled(crate::SLUG).await? {
        return Err(Refusal::new(
            503,
            "ai_router.disabled",
            "AI Router is disabled.",
        ));
    }
    let path: Uri = request
        .uri()
        .path_and_query()
        .and_then(|path| path.as_str().strip_prefix(RELAY_PATH))
        .and_then(|path| path.parse().ok())
        .ok_or_else(unknown_route)?;
    let route = route(request.method(), &path).ok_or_else(unknown_route)?;
    let row = host
        .database()?
        .query("SELECT router_url, client_key FROM ai_router_setups WHERE id = 1")
        .select_one()
        .await
        .map_err(crate::lifecycle::database_error)?
        .ok_or_else(unconfigured)?;
    let base: String = row.try_get(0).map_err(crate::lifecycle::database_error)?;
    let client_key: Option<Encrypted<String>> =
        row.try_get(1).map_err(crate::lifecycle::database_error)?;
    let client_key = client_key.ok_or_else(unconfigured)?;
    let http = relay.http.as_ref().map_err(|_| upstream_failed())?;
    let (parts, body) = request.into_parts();
    let response = send(
        http,
        &base,
        &client_key.into_inner(),
        route,
        &path,
        parts,
        body,
    )
    .await?;
    Ok(response)
}

async fn send(
    http: &reqwest::Client,
    base: &str,
    key: &str,
    route: Route<'_>,
    path: &Uri,
    parts: axum::http::request::Parts,
    body: Body,
) -> HostResult<Response<Body>> {
    let mut headers = request_headers(&parts.headers);
    let mut bearer = HeaderValue::from_str(&format!("Bearer {key}")).map_err(|_| unconfigured())?;
    bearer.set_sensitive(true);
    headers.insert(header::AUTHORIZATION, bearer);
    let auth_header = if matches!(route, Route::Gemini(_)) {
        Some("x-goog-api-key")
    } else if path.path().starts_with("/v1/messages") {
        Some("x-api-key")
    } else {
        None
    };
    if let Some(name) = auth_header {
        let mut value = HeaderValue::from_str(key).map_err(|_| unconfigured())?;
        value.set_sensitive(true);
        headers.insert(name, value);
    }
    let mut request = http
        .request(parts.method, format!("{base}{path}"))
        .headers(headers);
    if route != Route::Models {
        request = request.body(reqwest::Body::wrap_stream(body.into_data_stream()));
    }
    let upstream = request.send().await.map_err(|_| upstream_failed())?;
    if upstream.status().is_redirection()
        || matches!(
            upstream.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        )
    {
        return Err(upstream_failed());
    }
    let upstream_status = upstream.status();
    let upstream_headers = response_headers(upstream.headers());
    let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
    *response.status_mut() = upstream_status;
    *response.headers_mut() = upstream_headers;
    Ok(response)
}

fn unknown_route() -> Refusal {
    Refusal::new(
        404,
        "ai_router.model_route_not_found",
        "Model route unavailable.",
    )
}

fn unconfigured() -> Refusal {
    Refusal::new(
        503,
        "ai_router.model_relay_unconfigured",
        "Configure a CLIProxyAPI client key to serve models.",
    )
}

fn upstream_failed() -> Refusal {
    Refusal::new(
        502,
        "ai_router.model_upstream_unavailable",
        "CLIProxyAPI could not serve the model request.",
    )
}
