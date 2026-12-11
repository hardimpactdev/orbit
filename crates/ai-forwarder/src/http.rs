use std::{
    convert::Infallible,
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result};
use http_body_util::{BodyExt as _, Full, Limited, combinators::UnsyncBoxBody};
use hyper::{
    HeaderMap, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{self, HeaderValue},
    service::service_fn,
};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::TokioExecutor,
};
use orbit_http1_server::Limits;
use serde::{Deserialize, Serialize};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
};

use crate::{
    NODE_PROOF, PORT, RELAY_PATH, Route, Snapshot, TaskGuardClient, TaskGuardDecision,
    authenticate, route,
};

const MAX_JSON: usize = 32 * 1024 * 1024;
/// The bridge's connections: model responses stream for minutes, so only the headers have a deadline.
const LIMITS: Limits = Limits::new(512, Duration::from_secs(10));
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

/// The `model` of a JSON inference request body.
///
/// The relay forwards the body as it came, and an upstream may match JSON keys case-insensitively (Go's
/// `encoding/json` takes the last key that case-folds to a field name). So the body must hold exactly one top-level
/// key that case-folds to `model`, spelled `model`; otherwise the guard could check one model while the upstream runs
/// another.
fn request_model(body: &[u8]) -> Option<String> {
    struct Model;
    impl<'de> serde::de::Visitor<'de> for Model {
        type Value = Option<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut model = None;
            let mut ambiguous = false;
            while let Some(key) = map.next_key::<String>()? {
                if !key.chars().flat_map(char::to_lowercase).eq("model".chars()) {
                    map.next_value::<serde::de::IgnoredAny>()?;
                } else if key != "model" || model.is_some() {
                    ambiguous = true;
                    map.next_value::<serde::de::IgnoredAny>()?;
                } else {
                    model = Some(map.next_value::<String>()?);
                }
            }
            Ok(model.filter(|_| !ambiguous))
        }
    }
    let mut input = serde_json::Deserializer::from_slice(body);
    let model = serde::Deserializer::deserialize_map(&mut input, Model).ok()?;
    input.end().ok()?;
    model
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

    /// Serves the bridge listener, restricting clients to the actual Instance subnet. A refused client never takes one
    /// of the [`LIMITS`] connection slots.
    ///
    /// # Errors
    ///
    /// Returns an error if the listener can no longer accept connections; transient `accept` errors back off.
    pub async fn serve(
        self,
        listener: TcpListener,
        allowed: impl Fn(IpAddr) -> bool,
    ) -> std::io::Result<()> {
        let forwarder = Arc::new(self);
        orbit_http1_server::serve(
            listener,
            LIMITS,
            |_: &TcpStream, peer: &SocketAddr| allowed(peer.ip()).then_some(()),
            |()| {
                let forwarder = Arc::clone(&forwarder);
                service_fn(move |request| {
                    let forwarder = Arc::clone(&forwarder);
                    async move { Ok::<_, Infallible>(forwarder.forward(request).await) }
                })
            },
            std::future::pending(),
        )
        .await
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
                let Some(model) = request_model(&body).filter(|model| !model.is_empty()) else {
                    return refusal(StatusCode::BAD_REQUEST, "model_required");
                };
                Some(model)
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

#[cfg(test)]
mod tests {
    use super::request_model;

    #[test]
    fn request_model_reads_the_one_model_key() {
        assert_eq!(
            request_model(br#"{"model":"claude","messages":[{"model":"x"}],"stream":true}"#)
                .as_deref(),
            Some("claude")
        );
        assert_eq!(
            request_model(br#"{"mod\u0065l":"claude"}"#).as_deref(),
            Some("claude")
        );
    }

    #[test]
    fn request_model_refuses_keys_an_upstream_could_read_instead() {
        for body in [
            &br#"{"model":"allowed","MODEL":"denied"}"#[..],
            br#"{"Model":"denied","model":"allowed"}"#,
            br#"{"model":"allowed","model":"denied"}"#,
            br#"{"mOdEl":"denied"}"#,
            br#"{"model":"allowed","mod\u0045l":"denied"}"#,
        ] {
            assert_eq!(
                request_model(body),
                None,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn request_model_needs_one_json_object_with_a_string_model() {
        for body in [
            &br#"{"model":7}"#[..],
            b"{}",
            br#"["model"]"#,
            br#"{"model":"a"} {"model":"b"}"#,
            b"",
        ] {
            assert_eq!(
                request_model(body),
                None,
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }
}
