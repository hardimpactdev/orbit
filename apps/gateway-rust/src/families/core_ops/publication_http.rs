//! Public admission for Analytics and Metrics publication changes.
use std::{net::SocketAddr, sync::OnceLock, time::Duration};

use laravel::{
    axum::{
        body::Bytes,
        extract::{FromRequest, Request},
        http::{HeaderMap, StatusCode, Uri},
        response::Response,
    },
    db::AnyTransaction,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{analytics_http, metrics_http};
use crate::{
    activity_http::{self, Answer, error, gateway_db},
    credential_admission::Replay,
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
            let mut body = None;
            let result = tokio::time::timeout(deadline.remaining(), async {
                let uri = request.uri().clone();
                let mut headers = request.headers().clone();
                headers.remove("x-orbit-ingress-peer");
                let bytes = match Bytes::from_request(request, &()).await {
                    Ok(bytes) => bytes,
                    Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                        return Ok(public_http::payload_too_large());
                    }
                    Err(rejection) => {
                        return Ok(error(
                            rejection.status(),
                            "http.400",
                            "The Gateway could not read the request body.",
                            json!({}),
                        ));
                    }
                };
                let media = match public_http::media_type(&headers) {
                    Ok(media) => media,
                    Err(answer) => return Ok(answer),
                };
                let body = body.insert(PublicationBody {
                    bytes,
                    media,
                    uri,
                    parsed: OnceLock::new(),
                });
                let admission = Admission {
                    peer,
                    headers: &headers,
                    id: &id,
                    deadline,
                    body,
                };
                match self {
                    Self::AnalyticsEnable(instance) => {
                        analytics_http::prepare_enable(admission, &instance, &mut audit).await
                    }
                    Self::AnalyticsDisable(instance) => {
                        analytics_http::prepare_disable(admission, &instance, &mut audit).await
                    }
                    Self::MetricsEnable => metrics_http::prepare_enable(admission).await,
                    Self::MetricsDisable => metrics_http::prepare_disable(admission).await,
                    Self::ExporterEnable(node) => {
                        metrics_http::prepare_exporter(admission, true, &node, &mut target).await
                    }
                    Self::ExporterDisable(node) => {
                        metrics_http::prepare_exporter(admission, false, &node, &mut target).await
                    }
                }
            })
            .await;
            if let Some(body) = body
                && let Ok(input) = body.input()
            {
                audit.record_input(&input.fields);
            }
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
    body: &'a PublicationBody,
}

struct PublicationBody {
    bytes: Bytes,
    media: String,
    uri: Uri,
    parsed: OnceLock<Result<PublicInput, Answer>>,
}

impl PublicationBody {
    fn input(&self) -> Result<&PublicInput, Answer> {
        self.parsed
            .get_or_init(|| PublicInput::from_media(&self.media, &self.uri, self.bytes.clone()))
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl<'a> Admission<'a> {
    /// Activity records parsed fields even on a replay. As in PHP middleware, access
    /// and an existing start key decide the response before the Form Request can refuse it.
    pub(super) async fn input(
        self,
        kind: &str,
        target: &serde_json::Value,
    ) -> laravel::Result<Result<(&'a PublicInput, Option<Replay>), Answer>> {
        let replay = match public_http::operation_identity(self.headers, &self.body.bytes, target) {
            Ok(identity) => identity,
            Err(answer) => return Ok(Err(answer)),
        };
        if let Some(identity) = &replay {
            let mut tx = gateway_db()?.begin().await?;
            if let Some(answer) =
                public_http::operation_replay_receipt(&mut tx, kind, identity, self.id).await?
            {
                return Ok(Err(answer));
            }
        }
        Ok(self.body.input().map(|input| (input, replay)))
    }
}
