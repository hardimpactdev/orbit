//! Gateway model forwarding. Only this process decrypts the upstream client key.

use axum::{
    body::{Body, Bytes},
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

/// Subscriptions for forwarding activation, guard snapshots, and task guard admission.
#[derive(Default)]
pub(crate) struct GuardResponder {
    worker: tokio::sync::Mutex<Option<Worker>>,
}

struct Worker {
    stop: tokio::sync::oneshot::Sender<()>,
    done: tokio::sync::oneshot::Receiver<()>,
}

impl GuardResponder {
    pub(crate) async fn reconcile(&self, host: Inject<dyn Host>) -> HostResult<()> {
        let mut worker = self.worker.lock().await;
        let enabled = host.extension_enabled(crate::SLUG).await? && configured(&*host).await?;
        let nats = host.nats()?;
        if enabled {
            if !worker.as_mut().is_some_and(|worker| {
                matches!(
                    worker.done.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                )
            }) {
                *worker = Some(start_responder(host.clone(), &nats).await?);
            }
        } else if let Some(worker) = worker.take() {
            let _ = worker.stop.send(());
            let _ = worker.done.await;
        }
        // Subscribe first on enable and unsubscribe first on disable. Agents query the
        // current state after this notification and again when their NATS connection returns.
        nats.publish(
            orbit_ai_forwarder::activation_changed(host.subject_prefix()),
            Bytes::new(),
        )
        .await
        .map_err(|_| guard_unavailable())
    }
}

async fn configured(host: &dyn Host) -> HostResult<bool> {
    Ok(host
        .database()?
        .query("SELECT 1 FROM ai_router_setups WHERE id = 1 AND client_key IS NOT NULL")
        .select_one()
        .await
        .map_err(crate::lifecycle::database_error)?
        .is_some())
}

async fn start_responder(host: Inject<dyn Host>, nats: &async_nats::Client) -> HostResult<Worker> {
    use futures::StreamExt as _;
    use laravel::context::Context;
    use laravel_core::context::Internals as _;
    use orbit_ai_forwarder::{
        GuardStore, activation_subject, snapshot_subject, task_guard_subject,
    };

    let prefix = host.subject_prefix();
    let store = GuardStore::open(nats.clone(), prefix)
        .await
        .map_err(|_| guard_unavailable())?;
    let mut guards = nats
        .subscribe(snapshot_subject(prefix, "*"))
        .await
        .map_err(|_| guard_unavailable())?;
    let mut activation = nats
        .subscribe(activation_subject(prefix, "*"))
        .await
        .map_err(|_| guard_unavailable())?;
    let mut tasks = nats
        .subscribe(task_guard_subject(prefix, "*"))
        .await
        .map_err(|_| guard_unavailable())?;
    nats.flush().await.map_err(|_| guard_unavailable())?;
    let nats = nats.clone();
    let shutting_down = Context::current().ok_or_else(guard_unavailable)?.shutdown();
    let (stop, mut cancel) = tokio::sync::oneshot::channel();
    let (finished, done) = tokio::sync::oneshot::channel();
    laravel::task::background(async move {
        let serve = async {
            loop {
                let (request, store) = tokio::select! {
                    request = guards.next() => (request, Some(&store)),
                    request = activation.next() => (request, None),
                };
                let Some(request) = request else { break };
                if let Err(error) = answer(&*host, &nats, request, store).await {
                    tracing::warn!(code = error.code, "AI Router node request failed");
                }
            }
        };
        let task_admissions = (&mut tasks).for_each_concurrent(64, |request| async {
            if let Err(error) = answer_task(&*host, &nats, &store, request).await {
                tracing::warn!(code = error.code, "AI Router task guard request failed");
            }
        });
        tokio::select! {
            biased;
            _ = &mut cancel => (),
            () = shutting_down => (),
            () = serve => tracing::warn!("AI Router guard subscriptions ended"),
            () = task_admissions => tracing::warn!("AI Router task guard subscription ended"),
        }
        let _ = guards.unsubscribe().await;
        let _ = activation.unsubscribe().await;
        let _ = tasks.unsubscribe().await;
        let _ = nats.flush().await;
        let _ = finished.send(());
        Ok(())
    })
    .map_err(|_| guard_unavailable())?;
    Ok(Worker { stop, done })
}

async fn answer_task(
    host: &dyn Host,
    nats: &async_nats::Client,
    store: &orbit_ai_forwarder::GuardStore,
    request: async_nats::Message,
) -> HostResult<()> {
    use orbit_ai_forwarder::{TaskGuardDecision, TaskGuardRequest};

    let Some((node, reply)) = node_reply(&request) else {
        return Ok(());
    };
    let decision = match serde_json::from_slice::<TaskGuardRequest>(&request.payload) {
        Ok(input) if input.instance_id > 0 => {
            match crate::task_guard::check(host, store, node, &input).await {
                Ok(decision) => decision,
                Err(error) => {
                    tracing::warn!(code = error.code, "AI Router task guard unavailable");
                    TaskGuardDecision::Unavailable
                }
            }
        }
        _ => TaskGuardDecision::InstanceDenied,
    };
    let payload = serde_json::to_vec(&decision).map_err(|_| guard_unavailable())?;
    nats.publish(reply, payload.into())
        .await
        .map_err(|_| guard_unavailable())
}

fn node_reply(request: &async_nats::Message) -> Option<(&str, async_nats::Subject)> {
    let node = request.subject.split('.').nth(2)?;
    let reply = request
        .reply
        .as_ref()
        .filter(|reply| orbit_proto::subject::own_inbox(node, reply))?;
    Some((node, reply.clone()))
}

async fn answer(
    host: &dyn Host,
    nats: &async_nats::Client,
    request: async_nats::Message,
    store: Option<&orbit_ai_forwarder::GuardStore>,
) -> HostResult<()> {
    let Some((node, reply)) = node_reply(&request) else {
        return Ok(());
    };
    let payload = if let Some(store) = store {
        if !host
            .node(node)
            .await?
            .is_some_and(|node| node.roles.iter().any(|role| role == "app-dev"))
        {
            return Ok(());
        }
        let guards = store
            .snapshot(node)
            .await
            .map_err(|_| guard_unavailable())?;
        serde_json::to_vec(&orbit_ai_forwarder::Snapshot {
            origin: host.node_http_address(),
            guards,
        })
        .map_err(|_| guard_unavailable())?
        .into()
    } else {
        // The activation reply carries no policy or credentials. All managed nodes can
        // discover it so adding app-dev uses the current desired state on its first install.
        Bytes::new()
    };
    nats.publish(reply, payload)
        .await
        .map_err(|_| guard_unavailable())
}

fn guard_unavailable() -> Refusal {
    Refusal::new(
        503,
        "ai_router.guards_unavailable",
        "AI Router guard snapshots are unavailable.",
    )
}
