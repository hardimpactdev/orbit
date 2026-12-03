//! One closed request envelope for admission on the key-holding worker.
//! The private worker listener checks the Unix peer UID before this route is reached.
use std::time::Duration;

use laravel::axum::{
    Json, extract::rejection::JsonRejection, http::StatusCode, response::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::activity_http::{self, Answer};
use crate::families::core_ops::{analytics_http, analytics_update, metrics_credential_admission};
use crate::families::database::{public_sql, user_create};
use crate::route_publication::{
    contributions::{Contributions, MAX_BYTES},
    dns,
};

pub(crate) const PATH: &str = "/engine/credential-admission";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Request {
    pub(crate) request_id: String,
    pub(crate) caller: i64,
    pub(crate) replay: Option<Replay>,
    pub(crate) operation: Operation,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Replay {
    pub(crate) key: String,
    pub(crate) fingerprint: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Operation {
    AnalyticsUpdate {
        version: String,
    },
    AnalyticsEnable {
        payload: crate::families::core_ops::analytics_admission::admit_enable::Request,
    },
    MetricsCredentialReset {},
    CaddyContributions {
        node: i64,
    },
    DnsContributions {},
    WebsocketAppCreate {
        name: String,
    },
    WebsocketAppRotate {
        name: String,
    },
    DatabaseSql {
        slug: String,
        connection: i64,
        input: public_sql::Sql,
    },
    DatabaseUserCreate {
        slug: String,
        connection: i64,
        input: user_create::Input,
    },
}

async fn request_worker(request: &Request) -> Option<reqwest::Response> {
    let socket = std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").filter(|p| !p.is_empty())?;
    let client = reqwest::Client::builder()
        .unix_socket(std::path::PathBuf::from(socket))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(8))
        .build()
        .ok()?;
    client
        .post(format!("http://127.0.0.1{PATH}"))
        .json(request)
        .send()
        .await
        .ok()
}

#[allow(
    dead_code,
    reason = "Shared worker client for Caddy admission families"
)]
pub(crate) async fn caddy_contributions(
    request_id: &str,
    caller: i64,
    node: i64,
) -> laravel::Result<Contributions> {
    let request = Request {
        request_id: request_id.to_owned(),
        caller,
        replay: None,
        operation: Operation::CaddyContributions { node },
    };
    let bytes = contribution_bytes(&request, contributions_unavailable).await?;
    Contributions::from_provider(node, &bytes).map_err(|_| contributions_unavailable())
}

pub(crate) async fn dns_contributions(
    request_id: &str,
    caller: i64,
) -> laravel::Result<Vec<dns::Hostname>> {
    let request = Request {
        request_id: request_id.to_owned(),
        caller,
        replay: None,
        operation: Operation::DnsContributions {},
    };
    let bytes = contribution_bytes(&request, || {
        laravel::abort_with(503, "private_dns.contributions_unavailable")
    })
    .await?;
    dns::decode_contributions(&bytes)
}

async fn contribution_bytes(
    request: &Request,
    unavailable: impl Fn() -> laravel::Error + Copy,
) -> laravel::Result<Vec<u8>> {
    let mut response = request_worker(request)
        .await
        .filter(|reply| reply.status() == StatusCode::OK)
        .ok_or_else(unavailable)?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
        if chunk.len() > MAX_BYTES - bytes.len() {
            return Err(unavailable());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn contributions_unavailable() -> laravel::Error {
    laravel::abort_with(503, "caddy.contributions_unavailable")
}

pub(crate) async fn send(request: &Request) -> Option<Answer> {
    let Some(response) = request_worker(request).await else {
        eprintln!("Credential admission worker did not answer");
        return None;
    };
    let status = response.status();
    match response.json().await {
        Ok(body) => Some((status, body, None)),
        Err(_) => {
            eprintln!("Credential admission worker returned an invalid envelope (HTTP {status})");
            None
        }
    }
}

pub(crate) async fn admit(request: Result<Json<Request>, JsonRejection>) -> Response {
    let Ok(Json(request)) = request else {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (status, body, _) = invalid();
        return activity_http::respond(status, &request_id, body);
    };
    let valid = uuid::Uuid::parse_str(&request.request_id).is_ok()
        && request.caller > 0
        && request.replay.as_ref().is_none_or(|value| {
            (1..=128).contains(&value.key.len())
                && value
                    .key
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
                && value.fingerprint.len() == 64
                && value.fingerprint.bytes().all(|c| c.is_ascii_hexdigit())
        });
    let result = if valid {
        match request.operation {
            Operation::AnalyticsUpdate { version } if analytics_http::valid_version(&version) => {
                analytics_update::admit(&version, &request.request_id, request.replay).await
            }
            Operation::AnalyticsUpdate { .. } => Ok(invalid()),
            Operation::AnalyticsEnable { payload } => {
                crate::families::core_ops::analytics_admission::admit_enable::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    payload,
                )
                .await
                .or_else(|cause| {
                    crate::public_http::report_failure(
                        &request.request_id,
                        "instance:analytics:enable",
                        StatusCode::SERVICE_UNAVAILABLE,
                        Some("analytics.gateway_unavailable"),
                        Some(&cause),
                    );
                    Ok(activity_http::error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "analytics.gateway_unavailable",
                        "The Gateway could not reach the handler for this family.",
                        json!({}),
                    ))
                })
            }
            Operation::MetricsCredentialReset {} => {
                metrics_credential_admission::commit(&request.request_id, request.replay).await
            }
            Operation::CaddyContributions { node } => {
                if node <= 0 || request.replay.is_some() {
                    Ok(invalid())
                } else {
                    Contributions::read(node)
                        .await
                        .and_then(|sites| serde_json::to_value(sites).map_err(Into::into))
                        .map(|body| (StatusCode::OK, body, None))
                }
            }
            Operation::DnsContributions {} if request.replay.is_none() => dns::read_contributions()
                .await
                .and_then(|records| serde_json::to_value(records).map_err(Into::into))
                .map(|body| (StatusCode::OK, body, None)),
            Operation::DnsContributions {} => Ok(invalid()),
            Operation::WebsocketAppCreate { name } => Ok(
                crate::families::core_ops::websocket_admission::commit_create(
                    &name,
                    request.caller,
                    request.replay,
                )
                .await,
            ),
            Operation::WebsocketAppRotate { name } => Ok(
                crate::families::core_ops::websocket_admission::commit_rotate(
                    &name,
                    request.caller,
                    request.replay,
                )
                .await,
            ),
            Operation::DatabaseSql {
                slug,
                connection,
                input,
            } => {
                public_sql::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    slug,
                    connection,
                    input,
                )
                .await
            }
            Operation::DatabaseUserCreate {
                slug,
                connection,
                input,
            } => {
                user_create::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    connection,
                    slug,
                    input,
                )
                .await
            }
        }
        .unwrap_or_else(|_| unavailable())
    } else {
        invalid()
    };
    activity_http::respond(result.0, &request.request_id, result.1)
}

fn invalid() -> Answer {
    activity_http::error(
        StatusCode::BAD_REQUEST,
        "operation.admission_invalid",
        "The worker admission request is invalid.",
        json!({}),
    )
}

fn unavailable() -> Answer {
    activity_http::error(
        StatusCode::SERVICE_UNAVAILABLE,
        "operation.admission_unavailable",
        "The Gateway could not reach the handler for this family.",
        json!({}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn caddy_rpc_rejects_bad_nodes_and_operation_replay() {
        for (node, replay) in [
            (0, None),
            (
                7,
                Some(Replay {
                    key: "key".into(),
                    fingerprint: "a".repeat(64),
                }),
            ),
        ] {
            let request = Request {
                request_id: uuid::Uuid::new_v4().to_string(),
                caller: 1,
                replay,
                operation: Operation::CaddyContributions { node },
            };
            let encoded = serde_json::to_value(&request).unwrap();
            assert_eq!(
                encoded["operation"],
                json!({"kind":"caddy_contributions","node":node})
            );
            assert_eq!(
                admit(Ok(Json(request))).await.status(),
                StatusCode::BAD_REQUEST
            );
        }
    }

    #[test]
    fn analytics_enable_round_trips_publication_descriptors() {
        let caddy = Contributions::from_provider(1, br#"{"node_id":1,"sites":[]}"#).unwrap();
        let request = Request {
            request_id: uuid::Uuid::new_v4().to_string(),
            caller: 1,
            replay: Some(Replay {
                key: "key".into(),
                fingerprint: "a".repeat(64),
            }),
            operation: Operation::AnalyticsEnable {
                payload: crate::families::core_ops::analytics_admission::admit_enable::Request {
                    instance: 1,
                    instance_node: 1,
                    input: crate::families::core_ops::analytics_admission::input::EnableInput {
                        hosts: vec![],
                        timezone: "UTC".into(),
                        goals: vec![],
                    },
                    caddy: vec![(1, caddy)],
                    dns: Some(
                        dns::decode_contributions(
                            br#"[{"name":"collector.example","address":"10.44.0.1"}]"#,
                        )
                        .unwrap(),
                    ),
                },
            },
        };
        let encoded = serde_json::to_vec(&request).unwrap();
        let decoded: Request = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(encoded, serde_json::to_vec(&decoded).unwrap());
    }

    #[test]
    fn caddy_reply_requires_the_requested_node_and_a_complete_typed_envelope() {
        for reply in [
            br#"{"node_id":8,"sites":[]}"#.as_slice(),
            br#"{"node_id":7,"error":"provider failed"}"#,
            br#"{"node_id":7,"sites":null}"#,
        ] {
            assert!(Contributions::from_provider(7, reply).is_err());
        }
        assert!(Contributions::from_provider(7, br#"{"node_id":7,"sites":[]}"#).is_ok());
    }
}
