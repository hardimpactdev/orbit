use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::{ConnectInfo, Path},
    http::{HeaderMap, Method, StatusCode, Uri},
    response::Response,
};
use serde_json::{Value, json};

use crate::{
    activity_http::{self, Answer, error, gateway_db},
    credential_admission::{self, Operation, Request},
    public_http::{self, CommandAudit, PublicInput, validation_error},
};

const DISABLE: &str = "instance:analytics:disable";

const ENABLE: &str = "instance:analytics:enable";

const UPDATE: &str = "analytics:update";

pub(super) async fn update(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let id = activity_http::request_id(&headers);
    let response = laravel::task::spawn(run_update(peer, uri, headers, bytes, id.clone())).await;
    response.unwrap_or_else(|_| {
        activity_http::gateway_response(
            UPDATE,
            &id,
            Err(std::io::Error::other("Analytics update admission task failed").into()),
        )
    })
}

async fn run_update(
    peer: SocketAddr,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    id: String,
) -> Response {
    let input = PublicInput::from_http(&headers, &uri, bytes);
    let audit = match CommandAudit::start(UPDATE, &id, peer, &uri, &input.fields).await {
        Ok(audit) => audit,
        Err(error) => return activity_http::gateway_response(UPDATE, &id, Err(error)),
    };
    let (status, body, _) = prepare(peer, &headers, input, &id)
        .await
        .unwrap_or_else(|_| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "gateway.unhandled",
                "The gateway could not complete the request.",
                json!({}),
            )
        });
    if audit.finish(None, status.as_u16(), &body).await.is_err() {
        tracing::error!("Analytics update Activity completion failed");
    }
    activity_http::respond(status, &id, body)
}

fn version(fields: &Value) -> Result<&str, Answer> {
    let value = &fields["version"];
    if value.is_null()
        || value.as_array().is_some_and(Vec::is_empty)
        || value.as_object().is_some_and(serde_json::Map::is_empty)
    {
        return Err(validation_error(
            "version",
            "The version field is required.",
        ));
    }
    let Some(value) = value.as_str() else {
        return Err(error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"version":["The version field must be a string.", "The version field format is invalid."]}),
        ));
    };
    if !valid_version(value) {
        return Err(validation_error(
            "version",
            "The version field format is invalid.",
        ));
    }
    Ok(value)
}

pub(crate) fn valid_version(version: &str) -> bool {
    let mut parts = version.split('.');
    for part in parts.by_ref().take(3) {
        if part.is_empty() || !part.bytes().all(|c| c.is_ascii_digit()) {
            return false;
        }
    }
    version.matches('.').count() == 2 && parts.next().is_none()
}

async fn prepare(
    peer: SocketAddr,
    headers: &HeaderMap,
    input: PublicInput,
    id: &str,
) -> laravel::Result<Answer> {
    let consumer = match activity_http::active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&consumer).await? {
        return Ok(answer);
    }
    let replay = match public_http::operation_identity(headers, &input.bytes, &json!([])) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    if let Some(identity) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, "analytics.update", identity, id).await?
        {
            return Ok(answer);
        }
    }
    let version = match version(&input.fields) {
        Ok(version) => version,
        Err(answer) => return Ok(answer),
    };
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: consumer.id,
        replay,
        operation: Operation::AnalyticsUpdate {
            version: version.to_owned(),
        },
    })
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "analytics.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        )
    }))
}

pub(super) async fn enable(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(instance): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let id = activity_http::request_id(&headers);
    laravel::task::spawn(run_enable(peer, instance, uri, headers, bytes, id.clone()))
        .await
        .unwrap_or_else(|_| {
            activity_http::gateway_response(
                ENABLE,
                &id,
                Err(std::io::Error::other("Analytics enable admission task failed").into()),
            )
        })
}

async fn run_enable(
    peer: SocketAddr,
    instance: String,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    id: String,
) -> Response {
    let input = PublicInput::from_http(&headers, &uri, bytes);
    let mut audit = match CommandAudit::start(ENABLE, &id, peer, &uri, &input.fields).await {
        Ok(audit) => audit,
        Err(error) => return activity_http::gateway_response(ENABLE, &id, Err(error)),
    };
    let (status, body, _) =
        match prepare_enable(peer, &instance, &headers, input, &id, &mut audit).await {
            Ok(answer) => answer,
            Err(cause) => {
                public_http::report_failure(
                    &id,
                    ENABLE,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Some("gateway.unhandled"),
                    Some(&cause),
                );
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "gateway.unhandled",
                    "The gateway could not complete the request.",
                    json!({}),
                )
            }
        };
    if audit.finish(None, status.as_u16(), &body).await.is_err() {
        tracing::error!("Analytics enable Activity completion failed");
    }
    activity_http::respond(status, &id, body)
}

#[derive(laravel::db::FromRow)]
struct AnalyticsInstance {
    id: i64,
    node_id: i64,
    source_layout: String,
    branch_override: Option<String>,
}

async fn resolve_instance_caller(
    peer: SocketAddr,
    selector: &str,
    audit: &mut CommandAudit,
) -> laravel::Result<Result<(activity_http::NodeRow, AnalyticsInstance), Answer>> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(answer) => return Ok(Err(answer)),
    };
    let missing = || {
        error(
            StatusCode::NOT_FOUND,
            "http.404",
            "Resource not found.",
            json!({}),
        )
    };
    if selector.is_empty() || !selector.bytes().all(|byte| byte.is_ascii_digit()) {
        return Ok(Err(missing()));
    }
    let Ok(instance) = selector.parse::<i64>() else {
        return Ok(Err(missing()));
    };
    let db = gateway_db()?;
    let Some(target) = db
        .query("select id,node_id,source_layout,branch_override from instances where id=?")
        .bind(instance)
        .select_one_as::<AnalyticsInstance>()
        .await?
    else {
        return Ok(Err(missing()));
    };
    audit.record_instance(
        target.id,
        target.node_id,
        &target.source_layout,
        target.branch_override.as_deref(),
    );
    let Some(serving) = db
        .query("select id,name from nodes where id=?")
        .bind(target.node_id)
        .select_one_as::<activity_http::NodeRow>()
        .await?
    else {
        return Ok(Err(missing()));
    };
    if !activity_http::allows_serving(caller.id, serving.id).await? {
        return Ok(Err(error(
            StatusCode::FORBIDDEN,
            "node_access.required",
            "Node access is required.",
            json!({"consumer_node":{"id":caller.id,"name":caller.name},
                   "serving_node":{"id":serving.id,"name":serving.name}}),
        )));
    }
    Ok(Ok((caller, target)))
}

async fn prepare_enable(
    peer: SocketAddr,
    selector: &str,
    headers: &HeaderMap,
    input: PublicInput,
    request_id: &str,
    audit: &mut CommandAudit,
) -> laravel::Result<Answer> {
    let (caller, target) = match resolve_instance_caller(peer, selector, audit).await? {
        Ok(pair) => pair,
        Err(answer) => return Ok(answer),
    };
    if let Err(answer) = super::reject_multipart(headers) {
        return Ok(answer);
    }
    let instance = target.id;
    let db = gateway_db()?;
    let replay = match public_http::operation_identity(
        headers,
        &input.bytes,
        &json!({"instance":target.id}),
    ) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    if let Some(identity) = &replay {
        let mut tx = db.begin().await?;
        if let Some(answer) =
            public_http::operation_replay_receipt(&mut tx, "analytics.enable", identity, request_id)
                .await?
        {
            return Ok(answer);
        }
    }
    let input =
        match super::analytics_admission::input::enable(&input.bytes, Some(&input.fields["goals"]))
        {
            Ok(input) => input,
            Err(answer) => return Ok(answer),
        };
    let unavailable = || {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "analytics.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        )
    };
    let (nodes, needs_dns) =
        super::analytics_admission::admit_enable::requirements(instance).await?;
    let Ok(caddy) = super::analytics_admission::publication::contributions_from_worker(
        request_id, caller.id, nodes,
    )
    .await
    else {
        return Ok(unavailable());
    };
    let dns = if needs_dns {
        let Ok(hostnames) = credential_admission::dns_contributions(request_id, caller.id).await
        else {
            return Ok(unavailable());
        };
        Some(hostnames)
    } else {
        None
    };
    Ok(credential_admission::send(&Request {
        request_id: request_id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::AnalyticsEnable {
            payload: super::analytics_admission::admit_enable::Request {
                instance,
                instance_node: target.node_id,
                input,
                caddy: caddy.into_iter().collect(),
                dns,
            },
        },
    })
    .await
    .unwrap_or_else(unavailable))
}

pub(super) async fn disable(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(instance): Path<String>,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let id = activity_http::request_id(&headers);
    laravel::task::spawn(run_disable(peer, instance, uri, headers, bytes, id.clone()))
        .await
        .unwrap_or_else(|_| {
            activity_http::gateway_response(
                DISABLE,
                &id,
                Err(std::io::Error::other("Analytics disable admission task failed").into()),
            )
        })
}

async fn run_disable(
    peer: SocketAddr,
    instance: String,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    id: String,
) -> Response {
    let input = PublicInput::from_http(&headers, &uri, bytes);
    let mut audit =
        match CommandAudit::start_for(DISABLE, &id, peer, &Method::DELETE, &uri, &input.fields)
            .await
        {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(DISABLE, &id, Err(error)),
        };
    let (status, body, _) =
        match prepare_disable(peer, &instance, &headers, input, &id, &mut audit).await {
            Ok(answer) => answer,
            Err(cause) => {
                public_http::report_failure(
                    &id,
                    DISABLE,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Some("gateway.unhandled"),
                    Some(&cause),
                );
                error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "gateway.unhandled",
                    "The gateway could not complete the request.",
                    json!({}),
                )
            }
        };
    if audit.finish(None, status.as_u16(), &body).await.is_err() {
        tracing::error!("Analytics disable Activity completion failed");
    }
    activity_http::respond(status, &id, body)
}

async fn prepare_disable(
    peer: SocketAddr,
    selector: &str,
    headers: &HeaderMap,
    input: PublicInput,
    request_id: &str,
    audit: &mut CommandAudit,
) -> laravel::Result<Answer> {
    let (caller, target) = match resolve_instance_caller(peer, selector, audit).await? {
        Ok(pair) => pair,
        Err(answer) => return Ok(answer),
    };
    if let Err(answer) = super::reject_multipart(headers) {
        return Ok(answer);
    }
    let instance = target.id;
    let db = gateway_db()?;
    let replay = match public_http::operation_identity(
        headers,
        &input.bytes,
        &json!({"instance":target.id}),
    ) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    if let Some(identity) = &replay {
        let mut tx = db.begin().await?;
        if let Some(answer) = public_http::operation_replay_receipt(
            &mut tx,
            "analytics.disable",
            identity,
            request_id,
        )
        .await?
        {
            return Ok(answer);
        }
    }
    let unavailable = || {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "analytics.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        )
    };
    let (nodes, needs_dns) =
        super::analytics_admission::admit_disable::requirements(instance).await?;
    let Ok(caddy) = super::analytics_admission::publication::contributions_from_worker(
        request_id, caller.id, nodes,
    )
    .await
    else {
        return Ok(unavailable());
    };
    let dns = if needs_dns {
        let Ok(hostnames) = credential_admission::dns_contributions(request_id, caller.id).await
        else {
            return Ok(unavailable());
        };
        Some(hostnames)
    } else {
        None
    };
    Ok(credential_admission::send(&Request {
        request_id: request_id.to_owned(),
        caller: caller.id,
        replay,
        operation: Operation::AnalyticsDisable {
            payload: super::analytics_admission::admit_disable::Request {
                instance,
                instance_node: target.node_id,
                caddy: caddy.into_iter().collect(),
                dns,
            },
        },
    })
    .await
    .unwrap_or_else(unavailable))
}
