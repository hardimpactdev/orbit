use std::net::SocketAddr;

use laravel::axum::{
    body::Bytes,
    extract::ConnectInfo,
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header::CACHE_CONTROL},
    response::Response,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::metrics_credential_admission;
use crate::activity_http::{self, Answer, error, gateway_db};
use crate::credential_admission::{self, Operation, Replay, Request};
use crate::public_http::{CommandAudit, PublicInput, unique_json};

const COMMAND: &str = "metrics:credentials:reset";

pub(super) async fn reset(
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    mut headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    headers.remove("x-orbit-ingress-peer");
    let id = activity_http::request_id(&headers);
    let response = laravel::task::spawn(run(peer, uri, headers, bytes, id.clone())).await;
    response.unwrap_or_else(|_| {
        activity_http::gateway_response(
            COMMAND,
            &id,
            Err(std::io::Error::other("Metrics credential admission task failed").into()),
        )
    })
}

async fn run(peer: SocketAddr, uri: Uri, headers: HeaderMap, bytes: Bytes, id: String) -> Response {
    let input = PublicInput::from_http(&headers, &uri, bytes);
    let audit = match CommandAudit::start(COMMAND, &id, peer, &uri, &input.fields).await {
        Ok(audit) => audit,
        Err(error) => return activity_http::gateway_response(COMMAND, &id, Err(error)),
    };
    let (status, body, _) = prepare(peer, &headers, &input.bytes, &id)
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
        tracing::error!("Metrics credential Activity completion failed");
    }
    response(status, &id, body)
}

fn response(status: StatusCode, id: &str, body: Value) -> Response {
    let mut response = activity_http::respond(status, id, body);
    if status == StatusCode::ACCEPTED {
        response
            .headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("no-store, private"));
    }
    response
}

fn invalid(field: &str, message: &str) -> Answer {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "validation.failed",
        "The request data is invalid.",
        json!({field:[message]}),
    )
}

fn identity(headers: &HeaderMap, bytes: &[u8]) -> Result<Option<Replay>, Answer> {
    let keys = headers.get_all("idempotency-key");
    let mut keys = keys.iter();
    let Some(value) = keys.next() else {
        return Ok(None);
    };
    let Some(key) = value.to_str().ok().filter(|key| {
        keys.next().is_none()
            && (1..=128).contains(&key.len())
            && key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
    }) else {
        return Err(invalid(
            "Idempotency-Key",
            "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -.",
        ));
    };
    let input = unique_json(bytes).map_or_else(
        || format!("invalid-json:{}", hex::encode(Sha256::digest(bytes))),
        |value| crate::php_json::encode(&canonical(value)),
    );
    let outer = format!(
        "{{\"target\":[],\"input\":{}}}",
        crate::php_json::encode(&json!(input))
    );
    Ok(Some(Replay {
        key: key.to_owned(),
        fingerprint: hex::encode(Sha256::digest(outer)),
    }))
}

fn canonical(value: Value) -> Value {
    match value {
        Value::Object(fields) => {
            let sorted: std::collections::BTreeMap<_, _> = fields.into_iter().collect();
            Value::Object(
                sorted
                    .into_iter()
                    .map(|(key, value)| (key, canonical(value)))
                    .collect(),
            )
        }
        Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
        value => value,
    }
}

fn validate(bytes: &[u8]) -> Result<(), Answer> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    let Some(Value::Object(fields)) = serde_json::from_slice::<Value>(bytes).ok() else {
        return Err(invalid(
            "body",
            "The request body must be a valid JSON object.",
        ));
    };
    if unique_json(bytes).is_none() {
        return Err(invalid(
            "body",
            "The request body contains duplicate top-level keys.",
        ));
    }
    if !fields.is_empty() {
        return Err(invalid(
            "body",
            "The request body contains unsupported top-level keys.",
        ));
    }
    Ok(())
}

async fn prepare(
    peer: SocketAddr,
    headers: &HeaderMap,
    bytes: &[u8],
    id: &str,
) -> laravel::Result<Answer> {
    let consumer = match activity_http::active_peer(peer).await? {
        Ok(consumer) => consumer,
        Err(answer) => return Ok(answer),
    };
    if let Some(answer) = activity_http::gateway_access(&consumer).await? {
        return Ok(answer);
    }
    let replay = match identity(headers, bytes) {
        Ok(identity) => identity,
        Err(answer) => return Ok(answer),
    };
    if let Some(identity) = &replay {
        let mut tx = gateway_db()?.begin().await?;
        if let Some(answer) = metrics_credential_admission::replay(&mut tx, identity, id).await? {
            return Ok(answer);
        }
    }
    if let Err(answer) = validate(bytes) {
        return Ok(answer);
    }
    Ok(credential_admission::send(&Request {
        request_id: id.to_owned(),
        caller: consumer.id,
        replay,
        operation: Operation::MetricsCredentialReset {},
    })
    .await
    .unwrap_or_else(|| {
        error(
            StatusCode::SERVICE_UNAVAILABLE,
            "metrics.gateway_unavailable",
            "The Gateway could not reach the handler for this family.",
            json!({}),
        )
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepted_reset_disables_caching() {
        let reply = response(StatusCode::ACCEPTED, "request", json!({}));
        assert_eq!(reply.headers()[CACHE_CONTROL], "no-store, private");
    }

    #[test]
    fn reset_rejects_fields_and_duplicate_keys_before_worker_admission() {
        assert!(validate(b"").is_ok());
        assert!(validate(b" {} ").is_ok());
        for (body, reason) in [
            (r#"[]"#, "The request body must be a valid JSON object."),
            (
                r#"{"password":"fixture"}"#,
                "The request body contains unsupported top-level keys.",
            ),
            (
                r#"{"a":1,"\u0061":2}"#,
                "The request body contains duplicate top-level keys.",
            ),
        ] {
            let (status, reply, _) = validate(body.as_bytes()).unwrap_err();
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(reply["error"]["details"]["body"][0], reason);
            assert!(!reply.to_string().contains("fixture"));
        }
    }

    #[test]
    fn stock_fingerprint_preserves_empty_body_retries_and_canonical_objects() {
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", "rotate-1".parse().unwrap());
        let hash = |body: &[u8]| identity(&headers, body).unwrap().unwrap().fingerprint;
        assert_eq!(hash(b"{}"), hash(b" { }"));
        assert_ne!(hash(b""), hash(b"{}"));
        headers.append("idempotency-key", "rotate-2".parse().unwrap());
        assert_eq!(
            identity(&headers, b"").err().unwrap().0,
            StatusCode::UNPROCESSABLE_ENTITY
        );
    }
}
