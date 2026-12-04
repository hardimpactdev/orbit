//! Public admission for Analytics and Metrics publication changes.
use std::{net::SocketAddr, time::Duration};

use laravel::{
    axum::{
        body::Bytes,
        extract::{FromRequest, Request},
        http::{HeaderMap, StatusCode},
        response::Response,
    },
    db::AnyTransaction,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{analytics_http, metrics_http};
use crate::{
    activity_http::{self, Answer, error},
    engine,
    public_http::{self, CommandAudit, PublicInput},
};

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Deadline(i64);

impl Deadline {
    pub(crate) fn from_headers(headers: &HeaderMap) -> Self {
        let cap = engine::now_ms() + 14_750;
        Self(
            headers
                .get("x-orbit-admission-deadline-ms")
                .map_or(cap, |raw| {
                    raw.to_str()
                        .ok()
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(0)
                        .min(cap)
                }),
        )
    }

    pub(crate) fn remaining(self) -> Duration {
        Duration::from_millis(self.0.saturating_sub(engine::now_ms()).clamp(0, 15_000) as u64)
    }

    pub(crate) async fn commit(self, tx: AnyTransaction<'_>) -> laravel::Result<()> {
        if self.remaining().is_zero() {
            return Err(laravel::abort_with(
                503,
                "Gateway admission deadline elapsed",
            ));
        }
        tx.commit().await?;
        Ok(())
    }
}

pub(super) enum Action {
    AnalyticsEnable(String),
    AnalyticsDisable(String),
    MetricsEnable,
    MetricsDisable,
    ExporterEnable(String),
    ExporterDisable(String),
}

impl Action {
    fn command(&self) -> &'static str {
        match self {
            Self::AnalyticsEnable(_) => "instance:analytics:enable",
            Self::AnalyticsDisable(_) => "instance:analytics:disable",
            Self::MetricsEnable => "metrics:enable",
            Self::MetricsDisable => "metrics:disable",
            Self::ExporterEnable(_) => "metrics:exporter:enable",
            Self::ExporterDisable(_) => "metrics:exporter:disable",
        }
    }

    pub(super) async fn serve(self, peer: SocketAddr, request: Request) -> Response {
        let command = self.command();
        let id = activity_http::request_id(request.headers());
        let response_id = id.clone();
        let deadline = Deadline::from_headers(request.headers());
        laravel::task::spawn(async move {
            let mut audit = match CommandAudit::start_for(
                command,
                &id,
                peer,
                request.method(),
                request.uri(),
                &json!({}),
            )
            .await
            {
                Ok(audit) => audit,
                Err(cause) => return activity_http::gateway_response(command, &id, Err(cause)),
            };
            let mut target = None;
            let unavailable = match &self {
                Self::AnalyticsEnable(_) | Self::AnalyticsDisable(_) => {
                    "analytics.gateway_unavailable"
                }
                _ => "metrics.gateway_unavailable",
            };
            let result = tokio::time::timeout(deadline.remaining(), async {
                let uri = request.uri().clone();
                let mut headers = request.headers().clone();
                headers.remove("x-orbit-ingress-peer");
                let bytes = match Bytes::from_request(request, &()).await {
                    Ok(bytes) => bytes,
                    Err(rejection) => {
                        return Ok(error(
                            rejection.status(),
                            if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                                "http.413"
                            } else {
                                "http.400"
                            },
                            "The Gateway could not read the request body.",
                            json!({}),
                        ));
                    }
                };
                if let Err(answer) = validate_encoding(&headers, &bytes) {
                    return Ok(answer);
                }
                let input = PublicInput::from_http(&headers, &uri, bytes);
                audit.record_input(&input.fields);
                let admission = Admission {
                    peer,
                    headers: &headers,
                    id: &id,
                    deadline,
                };
                match self {
                    Self::AnalyticsEnable(instance) => {
                        analytics_http::prepare_enable(admission, &instance, input, &mut audit)
                            .await
                    }
                    Self::AnalyticsDisable(instance) => {
                        analytics_http::prepare_disable(admission, &instance, input, &mut audit)
                            .await
                    }
                    Self::MetricsEnable => {
                        metrics_http::prepare_enable(admission, &input.bytes).await
                    }
                    Self::MetricsDisable => {
                        metrics_http::prepare_disable(admission, &input.bytes).await
                    }
                    Self::ExporterEnable(node) => {
                        metrics_http::prepare_exporter(
                            admission,
                            true,
                            &node,
                            &input.bytes,
                            &mut target,
                        )
                        .await
                    }
                    Self::ExporterDisable(node) => {
                        metrics_http::prepare_exporter(
                            admission,
                            false,
                            &node,
                            &input.bytes,
                            &mut target,
                        )
                        .await
                    }
                }
            })
            .await;
            let (status, body, _) = match result {
                Ok(Ok(answer)) => answer,
                Ok(Err(cause)) => {
                    public_http::report_failure(
                        &id,
                        command,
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
                Err(_) => error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    unavailable,
                    "The Gateway could not reach the handler for this family.",
                    json!({}),
                ),
            };
            if audit.finish(target, status.as_u16(), &body).await.is_err() {
                tracing::error!(command, "Activity completion failed");
            }
            activity_http::respond(status, &id, body)
        })
        .await
        .unwrap_or_else(|cause| {
            activity_http::gateway_response(command, &response_id, Err(cause.into()))
        })
    }
}

pub(super) struct Admission<'a> {
    pub peer: SocketAddr,
    pub headers: &'a HeaderMap,
    pub id: &'a str,
    pub deadline: Deadline,
}

fn validate_encoding(headers: &HeaderMap, bytes: &[u8]) -> Result<(), Answer> {
    if headers.get_all("content-type").iter().any(|value| {
        let media = value
            .as_bytes()
            .split(|&b| b == b';')
            .next()
            .unwrap_or_default()
            .trim_ascii();
        media
            .get(..10)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"multipart/"))
    }) {
        return Err(public_http::validation_error(
            "body",
            "Multipart form data is not supported on this route.",
        ));
    }
    let Some(value) = headers.get("content-type") else {
        return Ok(());
    };
    // PHP-FPM can supply an empty CONTENT_TYPE parameter for an untyped DELETE.
    if value.as_bytes().iter().all(u8::is_ascii_whitespace) {
        return Ok(());
    }
    let media = value
        .to_str()
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if bytes.is_empty()
        || ((media.ends_with("/json") || media.ends_with("+json"))
            && serde_json::from_slice::<Value>(bytes).is_err())
    {
        return Err(public_http::validation_error(
            "body",
            "The request body must be a valid JSON object.",
        ));
    }
    Ok(())
}
