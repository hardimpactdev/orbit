use std::{convert::Infallible, net::IpAddr, sync::Arc, time::Duration};

use anyhow::{Context as _, Result};
use http_body_util::{BodyExt as _, Full, Limited, combinators::UnsyncBoxBody};
use hyper::{
    HeaderMap, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{self, HeaderValue},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo, TokioTimer},
};
use serde::{Deserialize, Serialize};
use tokio::{net::TcpListener, sync::watch};

use crate::{
    NODE_PROOF, PORT, RELAY_PATH, Route, Snapshot, TaskGuardClient, TaskGuardDecision,
    authenticate, route,
};

const MAX_JSON: usize = 32 * 1024 * 1024;
type Body = UnsyncBoxBody<Bytes, hyper::Error>;

/// Conn and task runners pass these values to Claude, Codex, and Grok. The token is only a bridge credential.
pub fn container_environment(gateway: std::net::Ipv4Addr, token: &str) -> String {
    format!(
        concat!(
            "ANTHROPIC_BASE_URL=http://{gateway}:{port}\n",
            "ANTHROPIC_AUTH_TOKEN={token}\n",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1\n",
            "DISABLE_TELEMETRY=1\n",
            "DISABLE_ERROR_REPORTING=1\n",
            "ORBIT_MODEL_KEY={token}\n",
            "GROK_MODELS_BASE_URL=http://{gateway}:{port}/v1\n",
            "GROK_AUTH_PROVIDER_COMMAND='printf %s \"$ROUTER_TOKEN\"'\n",
            "ROUTER_TOKEN={token}\n",
        ),
        gateway = gateway,
        port = PORT,
        token = token,
    )
}

/// The model protocol request headers we keep when replacing authentication.
pub fn request_headers(headers: &HeaderMap) -> HeaderMap {
    pick_headers(
        headers,
        &[
            "accept",
            "content-type",
            "anthropic-version",
            "anthropic-beta",
        ],
    )
}

/// The upstream response headers exposed to model clients.
pub fn response_headers(headers: &HeaderMap) -> HeaderMap {
    pick_headers(
        headers,
        &[
            "content-type",
            "cache-control",
            "retry-after",
            "x-request-id",
        ],
    )
}

fn pick_headers(headers: &HeaderMap, names: &[&'static str]) -> HeaderMap {
    let mut selected = HeaderMap::new();
    for &name in names {
        for value in headers.get_all(name) {
            selected.append(name, value.clone());
        }
    }
    selected
}

fn full(body: Bytes) -> Body {
    Full::new(body)
        .map_err(|error| match error {})
        .boxed_unsync()
}

fn json(status: StatusCode, body: Bytes) -> Response<Body> {
    let mut response = Response::new(full(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn refusal(status: StatusCode, code: &'static str) -> Response<Body> {
    json(
        status,
        Bytes::from(format!(r#"{{"error":{{"code":"{code}"}}}}"#)),
    )
}

fn authorization(headers: &HeaderMap) -> Option<&str> {
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        let (scheme, key) = value.to_str().ok()?.split_once(' ')?;
        return scheme.eq_ignore_ascii_case("bearer").then_some(key);
    }
    headers
        .get("x-api-key")
        .or_else(|| headers.get("x-goog-api-key"))?
        .to_str()
        .ok()
}

#[derive(Deserialize)]
struct ModelRequest {
    model: String,
}

#[derive(Deserialize, Serialize)]
struct ModelList {
    object: String,
    data: Vec<ModelEntry>,
}

#[derive(Deserialize, Serialize)]
struct ModelEntry {
    id: String,
    #[serde(flatten)]
    metadata: serde_json::Map<String, serde_json::Value>,
}

/// The bridge HTTP server. The published policy is withdrawn on NATS disconnect.
pub struct Forwarder {
    seed: String,
    proof: HeaderValue,
    snapshot: watch::Receiver<Option<Snapshot>>,
    task_guards: TaskGuardClient,
    relay: Client<HttpConnector, Full<Bytes>>,
}

impl std::fmt::Debug for Forwarder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Forwarder").finish_non_exhaustive()
    }
}

impl Forwarder {
    /// Constructs the node HTTP forwarder.
    ///
    /// # Errors
    ///
    /// The node proof must be a valid HTTP header.
    pub fn new(
        seed: String,
        proof: &str,
        snapshot: watch::Receiver<Option<Snapshot>>,
        task_guards: TaskGuardClient,
    ) -> Result<Self> {
        let mut proof = HeaderValue::from_str(proof).context("invalid model forwarder proof")?;
        proof.set_sensitive(true);
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(Duration::from_secs(5)));
        let relay = Client::builder(TokioExecutor::new()).build(connector);
        Ok(Self {
            seed,
            proof,
            snapshot,
            task_guards,
            relay,
        })
    }

    /// Serves the bridge listener, restricting clients to the actual Instance subnet.
    ///
    /// # Errors
    ///
    /// Returns an error if the listener can no longer accept connections.
    pub async fn serve(
        self,
        listener: TcpListener,
        allowed: impl Fn(IpAddr) -> bool,
    ) -> std::io::Result<()> {
        let forwarder = Arc::new(self);
        loop {
            let (socket, peer) = listener.accept().await?;
            if !allowed(peer.ip()) {
                continue;
            }
            let forwarder = Arc::clone(&forwarder);
            tokio::spawn(async move {
                let service = service_fn(|request| async {
                    Ok::<_, Infallible>(forwarder.forward(request).await)
                });
                let _ = http1::Builder::new()
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(10))
                    .serve_connection(TokioIo::new(socket), service)
                    .await;
            });
        }
    }

    async fn forward(&self, request: Request<Incoming>) -> Response<Body> {
        let (parts, body) = request.into_parts();
        let Some(container) =
            authorization(&parts.headers).and_then(|token| authenticate(&self.seed, token))
        else {
            return refusal(StatusCode::UNAUTHORIZED, "invalid_model_key");
        };
        let Some(route) = route(&parts.method, &parts.uri) else {
            return refusal(StatusCode::NOT_FOUND, "model_route_not_found");
        };
        let body = if route == Route::Models {
            Bytes::new()
        } else {
            let Ok(collected) = Limited::new(body, MAX_JSON).collect().await else {
                return refusal(StatusCode::BAD_REQUEST, "invalid_model_body");
            };
            collected.to_bytes()
        };
        let model = match route {
            Route::Models => None,
            Route::Gemini(model) => Some(model.to_owned()),
            Route::JsonModel => {
                let Ok(input) = serde_json::from_slice::<ModelRequest>(&body) else {
                    return refusal(StatusCode::BAD_REQUEST, "model_required");
                };
                if input.model.is_empty() {
                    return refusal(StatusCode::BAD_REQUEST, "model_required");
                }
                Some(input.model)
            }
        };
        let target = {
            let current = self.snapshot.borrow();
            let Some(snapshot) = current.as_ref() else {
                return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_guards_unavailable");
            };
            if model
                .as_ref()
                .is_some_and(|model| !snapshot.guards.allows(container, model))
            {
                return refusal(StatusCode::FORBIDDEN, "model_not_allowed");
            }
            let Some(origin) = &snapshot.origin else {
                return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_relay_unavailable");
            };
            let Some(path) = parts.uri.path_and_query() else {
                return refusal(StatusCode::NOT_FOUND, "model_route_not_found");
            };
            format!("http://{origin}{RELAY_PATH}{path}")
        };
        let task_models = match self.task_guards.check(container, model.as_deref()).await {
            TaskGuardDecision::Allow => None,
            TaskGuardDecision::Filter { models } if route == Route::Models => Some(models),
            TaskGuardDecision::ModelDenied => {
                return refusal(StatusCode::FORBIDDEN, "model_not_allowed");
            }
            TaskGuardDecision::QuotaExceeded => {
                return refusal(StatusCode::TOO_MANY_REQUESTS, "model_quota_exceeded");
            }
            TaskGuardDecision::InstanceDenied => {
                return refusal(StatusCode::FORBIDDEN, "model_instance_refused");
            }
            _ => return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_guards_unavailable"),
        };
        let mut upstream = Request::new(Full::new(body));
        let Ok(uri) = target.parse() else {
            return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_relay_unavailable");
        };
        *upstream.uri_mut() = uri;
        *upstream.method_mut() = parts.method;
        *upstream.headers_mut() = request_headers(&parts.headers);
        upstream
            .headers_mut()
            .insert(NODE_PROOF, self.proof.clone());
        let Ok(response) = self.relay.request(upstream).await else {
            return refusal(StatusCode::BAD_GATEWAY, "model_relay_unavailable");
        };
        let (mut output, body) = response.into_parts();
        output.headers = response_headers(&output.headers);
        if route != Route::Models || output.status != StatusCode::OK {
            return Response::from_parts(output, body.boxed_unsync());
        }
        let Ok(body) = Limited::new(body, MAX_JSON).collect().await else {
            return refusal(StatusCode::BAD_GATEWAY, "invalid_model_list");
        };
        let Ok(mut list) = serde_json::from_slice::<ModelList>(&body.to_bytes()) else {
            return refusal(StatusCode::BAD_GATEWAY, "invalid_model_list");
        };
        {
            let current = self.snapshot.borrow();
            let Some(snapshot) = current.as_ref() else {
                return refusal(StatusCode::SERVICE_UNAVAILABLE, "model_guards_unavailable");
            };
            list.data.retain(|entry| {
                snapshot.guards.allows(container, &entry.id)
                    && task_models
                        .as_ref()
                        .is_none_or(|models| models.contains(&entry.id))
            });
        }
        match serde_json::to_vec(&list) {
            Ok(body) => json(StatusCode::OK, body.into()),
            Err(_) => refusal(StatusCode::BAD_GATEWAY, "invalid_model_list"),
        }
    }
}
