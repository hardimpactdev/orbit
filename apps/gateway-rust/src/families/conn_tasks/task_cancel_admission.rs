use std::{net::SocketAddr, time::Duration};

use laravel::{
    axum::{
        body::Bytes,
        extract::{ConnectInfo, FromRequest, Path, Request as HttpRequest},
        http::{HeaderValue, StatusCode, header},
        response::{IntoResponse, Response},
    },
    routing::Routing,
};
use serde_json::{Value, json};

use crate::{
    activity_http::{self, Answer, error, gateway_db},
    credential_admission::{self, Operation, Replay, Request},
    public_http::{CommandAudit, PublicInput},
};

use super::{
    task_copy_cancel::discard_requested,
    task_group_cancel::{extension_refusal, replay_answer},
};

const COMMAND: &str = "task:cancel";

pub(super) fn register(routing: &mut Routing) {
    routing.api(|route| {
        route.post("/v1/tasks/{task}/cancel", cancel);
    });
}

async fn cancel(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(task): Path<String>,
    request: HttpRequest,
) -> Response {
    let request_id = activity_http::request_id(request.headers());
    let id = request_id.clone();
    laravel::task::spawn(async move {
        let uri = request.uri().clone();
        let mut audit = match CommandAudit::start(COMMAND, &id, peer, &uri, &json!({})).await {
            Ok(audit) => audit,
            Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
        };
        let headers = request.headers().clone();
        let (response, body, subject) = match Bytes::from_request(request, &()).await {
            Ok(body) => {
                let input = PublicInput::from_http(&headers, &uri, body);
                audit.record_input(&input.fields);
                let mut subject = None;
                let reply = admit(peer, &task, &headers, &input.bytes, &id, &mut subject).await;
                let (response, body) = match reply {
                    Ok(reply) => reply,
                    Err(_) => serialize(internal(), &id),
                };
                (response, body, subject)
            }
            Err(error) => (error.into_response(), Value::Null, None),
        };
        if audit
            .finish_subject(
                subject.map(|id| ("App\\Models\\Task", id, None)),
                response.status().as_u16(),
                &body,
            )
            .await
            .is_err()
        {
            tracing::error!("Tasks cancel Activity completion failed");
        }
        let mut response = response;
        if let Ok(value) = HeaderValue::from_str(&id) {
            response.headers_mut().insert("x-orbit-request-id", value);
        }
        response
    })
    .await
    .unwrap_or_else(|_| serialize(internal(), &request_id).0)
}

async fn admit(
    peer: SocketAddr,
    selector: &str,
    headers: &laravel::axum::http::HeaderMap,
    body: &[u8],
    id: &str,
    subject: &mut Option<i64>,
) -> laravel::Result<(Response, Value)> {
    let caller = match activity_http::active_peer(peer).await? {
        Ok(caller) => caller,
        Err(mut answer) => {
            answer.1["error"]["details"] = json!([]);
            return Ok(serialize(answer, id));
        }
    };
    let task = selector
        .parse::<i64>()
        .ok()
        .filter(|_| selector.bytes().all(|byte| byte.is_ascii_digit()));
    let Some(task) = task else {
        return Ok(serialize(missing(), id));
    };
    let store = gateway_db()?;
    let Some(parent) = store
        .query("select parent_id from tasks where id=? and type is not 'work'")
        .bind(task)
        .scalar::<Option<i64>>()
        .await?
    else {
        return Ok(serialize(missing(), id));
    };
    *subject = Some(task);
    if let Some(answer) = activity_http::gateway_access(&caller).await? {
        return Ok(serialize(answer, id));
    }
    if let Some(answer) = extension_refusal().await? {
        return Ok(serialize(answer, id));
    }
    let replay = if parent.is_none() {
        let replay = match Replay::from_headers(headers, true, || {
            crate::public_http::operation_fingerprint_preserving_fractions(
                None,
                &format!(r#"{{"group":{task}}}"#),
                body,
            )
        }) {
            Ok(Some(replay)) => replay,
            Ok(None) => return Ok(serialize(internal(), id)),
            Err(answer) => return Ok(serialize(answer, id)),
        };
        let mut tx = store.begin().await?;
        if let Some(answer) = replay_answer(&mut tx, &replay, id).await? {
            return Ok(serialize(answer, id));
        }
        tx.commit().await?;
        Some(replay)
    } else {
        None
    };
    let discard = match discard_requested(body) {
        Ok(discard) => discard,
        Err(answer) => return Ok(serialize(answer, id)),
    };
    let request = Request {
        request_id: id.to_owned(),
        caller: caller.id,
        replay,
        operation: parent.map_or(
            Operation::TaskGroupCancel {
                group: task,
                discard,
            },
            |group| Operation::TaskSubtaskCancel { group, task },
        ),
    };
    let Some(response) = credential_admission::post(
        credential_admission::PATH,
        &request,
        Duration::from_secs(90),
    )
    .await
    else {
        return Ok(serialize(unavailable(), id));
    };
    let status = response.status();
    let Ok(bytes) = response.bytes().await else {
        return Ok(serialize(unavailable(), id));
    };
    let Ok(body) = serde_json::from_slice(&bytes) else {
        return Ok(serialize(unavailable(), id));
    };
    if parent.is_none() {
        return Ok(serialize((status, body, None), id));
    }
    Ok((
        (status, [(header::CONTENT_TYPE, "application/json")], bytes).into_response(),
        body,
    ))
}

fn serialize((status, body, _): Answer, request: &str) -> (Response, Value) {
    let encoded = crate::php_json::encode(&body);
    let response = (
        status,
        [
            (header::CONTENT_TYPE.as_str(), "application/json"),
            ("x-orbit-request-id", request),
        ],
        encoded,
    )
        .into_response();
    (response, body)
}

fn unavailable() -> Answer {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "tasks.gateway_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!([]),
    )
}

fn missing() -> Answer {
    error(
        StatusCode::NOT_FOUND,
        "http.404",
        "Resource not found.",
        json!([]),
    )
}

fn internal() -> Answer {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "gateway.unhandled",
        "The gateway could not complete the request.",
        json!([]),
    )
}
