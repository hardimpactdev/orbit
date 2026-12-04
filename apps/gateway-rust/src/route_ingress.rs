//! Private Route-family admission for reads captured by Laravel and written here.
use std::net::SocketAddr;

use laravel::axum::{
    Extension, Json,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde_json::{Value, json};

use crate::{
    activity_http::{active_peer, error, request_id, respond},
    engine,
    firewall_ingress::PhpIngress,
    route_admission::{self, RouteMutation},
};

pub(crate) async fn destroy(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(route): Path<i64>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    Json(capture): Json<Value>,
) -> Response {
    change(
        RouteMutation::Destroy,
        peer,
        route,
        ingress,
        headers,
        capture,
    )
    .await
}

pub(crate) async fn update(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(route): Path<i64>,
    Extension(ingress): Extension<PhpIngress>,
    headers: HeaderMap,
    Json(capture): Json<Value>,
) -> Response {
    change(
        RouteMutation::Update,
        peer,
        route,
        ingress,
        headers,
        capture,
    )
    .await
}

async fn change(
    mutation: RouteMutation,
    peer: SocketAddr,
    route: i64,
    ingress: PhpIngress,
    headers: HeaderMap,
    capture: Value,
) -> Response {
    let request = request_id(&headers);
    let key = headers
        .get("idempotency-key")
        .and_then(|header| header.to_str().ok());
    let keyed = key.zip(ingress.fingerprint.as_deref());
    let kind = mutation.kind();
    let admission = match active_peer(peer).await {
        Ok(Ok(caller)) => {
            route_admission::admit_change(mutation, caller.id, route, capture, keyed, &request)
                .await
        }
        Ok(Err(answer)) => Ok(Err(answer)),
        Err(failure) => Err(failure),
    };
    let (status, body, _) = match admission {
        Ok(Ok((result, operation))) => {
            if let Some(operation) = operation
                && let Err(error) = engine::publish_start(operation).await
            {
                tracing::error!(kind, operation, %error, "Route start publish was not confirmed");
            }
            (
                StatusCode::ACCEPTED,
                json!({"data":result,"meta":{"request_id":request}}),
                None,
            )
        }
        Ok(Err(answer)) => answer,
        Err(failure) => {
            tracing::warn!(kind, %failure, "Route admission failed");
            error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "route.engine_plan_unavailable",
                "The private Route plan could not be admitted.",
                json!({}),
            )
        }
    };
    respond(status, &request, body)
}
