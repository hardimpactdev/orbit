//! One closed request envelope for admission on the key-holding worker.
//! The private worker listener checks the Unix peer UID before this route is reached.
pub(crate) mod conn;
pub(crate) mod project_merge;
pub(crate) mod task_deadline;
pub(crate) mod task_final_review;

use std::time::Duration;

use laravel::axum::{
    Json,
    extract::rejection::JsonRejection,
    http::{HeaderMap, StatusCode},
    response::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::activity_http::{self, Answer};
use crate::families::conn_tasks::conn::public::relay::Deadline;
use crate::families::core_ops::vault_public;
use crate::families::core_ops::{analytics_http, analytics_update, metrics_credential_admission};
use crate::families::database::{
    public_create, public_destroy, public_server_create, public_sql, public_update, server_close,
    server_create, user_create,
};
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

impl Replay {
    fn valid_key(key: &str) -> bool {
        (1..=128).contains(&key.len())
            && key
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._:-".contains(&c))
    }

    pub(crate) fn from_headers(
        headers: &HeaderMap,
        required: bool,
        fingerprint: impl FnOnce() -> String,
    ) -> Result<Option<Self>, Answer> {
        let values = headers.get_all("idempotency-key");
        let mut values = values.iter();
        let message = match values.next() {
            None if !required => return Ok(None),
            None => "Idempotency-Key is required.",
            Some(value) => {
                if let Some(key) = value
                    .to_str()
                    .ok()
                    .filter(|key| Self::valid_key(key) && values.next().is_none())
                {
                    return Ok(Some(Self {
                        key: key.to_owned(),
                        fingerprint: fingerprint(),
                    }));
                }
                "The Idempotency-Key header must have 1 to 128 characters from A-Z a-z 0-9 . _ : -."
            }
        };
        Err(activity_http::error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "validation.failed",
            "The request data is invalid.",
            json!({"Idempotency-Key": [message]}),
        ))
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Operation {
    AnalyticsUpdate {
        version: String,
    },
    MetricsCredentialReset {},
    CaddyContributions {
        node: i64,
    },
    NodeWorkWaits {
        nodes: Vec<i64>,
    },
    DnsContributions {},
    WebsocketAppCreate {
        name: String,
    },
    WebsocketAppRotate {
        name: String,
    },
    TaskFinalReview {
        group: i64,
    },
    TaskGroupCancel {
        group: i64,
        discard: bool,
    },
    TaskSubtaskCancel {
        group: i64,
        task: i64,
    },
    TaskComplete {
        group: i64,
    },
    TaskDependencyMerge {
        group: i64,
        publish_operation_id: i64,
        head_sha: String,
    },
    TaskPrReady {
        group: i64,
        head_sha: String,
        mode: String,
    },
    TaskPrMerge {
        group: i64,
        head_sha: String,
    },
    TaskPublish {
        group: i64,
        check: Option<i64>,
        pull_request:
            Option<crate::families::conn_tasks::task_publish_check_admission::PublishPullRequest>,
    },
    TaskCheck {
        group: i64,
        subtask: i64,
        phase: String,
    },
    TaskTurn {
        group: i64,
        subtask: i64,
        role: String,
        prompt: String,
        thread: Option<String>,
        check: Option<i64>,
    },
    TaskSync {
        group: i64,
    },
    ProofPoolDrain {},
    ProofVerify {
        command: String,
        group: Option<i64>,
    },
    DatabaseSql {
        slug: String,
        connection: i64,
        input: public_sql::Sql,
    },
    Conn {
        input: conn::Request,
    },
    ConnAliasCreate {
        deadline: Deadline,
        project_id: i64,
        body: Vec<u8>,
    },
    ConnAliasDestroy {
        deadline: Deadline,
        instance_id: i64,
        acknowledge_unsaved: bool,
    },
    ConnEnvironmentRenew {
        deadline: Deadline,
        environment_id: String,
    },
    ProjectMergeEvidence {
        project: i64,
        number: i64,
        head: String,
    },
    DatabaseUserCreate {
        slug: String,
        connection: i64,
        input: user_create::Input,
    },
    #[serde(rename = "database_server_close")]
    ServerClose {
        slug: String,
        server: i64,
    },
    #[serde(rename = "database_server_destroy")]
    ServerDestroy {
        slug: String,
        server: i64,
    },
    DatabaseServerCreate {
        input: server_create::Input,
    },
    DatabaseCreate {
        fields: serde_json::Map<String, Value>,
    },
    DatabaseDestroy {
        slug: String,
    },
    DatabaseUpdate {
        slug: String,
        connection: i64,
        fields: serde_json::Map<String, serde_json::Value>,
    },
    Vault {
        input: vault_public::Admission,
    },
}

pub(crate) async fn post(
    path: &str,
    body: &impl Serialize,
    timeout: Duration,
) -> Option<reqwest::Response> {
    post_with_deadline(path, body, timeout, None).await
}

async fn post_with_deadline(
    path: &str,
    body: &impl Serialize,
    timeout: Duration,
    deadline: Option<(&'static str, i64)>,
) -> Option<reqwest::Response> {
    let Some(socket) = std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").filter(|p| !p.is_empty())
    else {
        eprintln!("Credential admission socket is unconfigured");
        return None;
    };
    let Ok(client) = reqwest::Client::builder()
        .unix_socket(std::path::PathBuf::from(socket))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
    else {
        eprintln!("Could not configure the credential admission client");
        return None;
    };
    let mut call = client.post(format!("http://127.0.0.1{path}"));
    if let Some((header, ms)) = deadline {
        call = call.header(header, ms);
    }
    let Ok(response) = call.json(body).send().await else {
        eprintln!("Credential admission worker did not answer");
        return None;
    };
    Some(response)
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

#[allow(dead_code, reason = "Shared worker client for DNS admission families")]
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
    let mut response = post(PATH, request, Duration::from_secs(8))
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
    let timeout = match &request.operation {
        Operation::ProjectMergeEvidence { .. } => Duration::from_secs(120),
        Operation::ConnAliasCreate { deadline, .. }
        | Operation::ConnAliasDestroy { deadline, .. }
        | Operation::ConnEnvironmentRenew { deadline, .. } => deadline.remaining(),
        _ => Duration::from_secs(8),
    };
    let response = post(PATH, request, timeout).await?;
    let status = response.status();
    match response.json().await {
        Ok(body) => Some((status, body, None)),
        Err(_) => {
            eprintln!("Credential admission worker returned an invalid envelope (HTTP {status})");
            None
        }
    }
}

pub(crate) async fn admit(
    headers: HeaderMap,
    request: Result<Json<Request>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = request else {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (status, body, _) = invalid();
        return activity_http::respond(status, &request_id, body);
    };
    task_deadline::dispatch(&headers, request).await
}

async fn dispatch(request: Request) -> Response {
    let valid = uuid::Uuid::parse_str(&request.request_id).is_ok()
        && request.caller > 0
        && request.replay.as_ref().is_none_or(|value| {
            Replay::valid_key(&value.key)
                && value.fingerprint.len() == 64
                && value.fingerprint.bytes().all(|c| c.is_ascii_hexdigit())
        });
    let conn = matches!(&request.operation, Operation::Conn { .. });
    let result = if valid {
        match request.operation {
            Operation::AnalyticsUpdate { version } if analytics_http::valid_version(&version) => {
                analytics_update::admit(&version, &request.request_id, request.replay).await
            }
            Operation::AnalyticsUpdate { .. } => Ok(invalid()),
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
            Operation::NodeWorkWaits { nodes } => {
                if nodes.is_empty()
                    || nodes.iter().any(|&node| node < 1)
                    || request.replay.is_some()
                {
                    Ok(invalid())
                } else {
                    crate::node_work_admission::read_php_waits(&nodes)
                        .await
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
            Operation::TaskFinalReview { group } if group > 0 && request.replay.is_none() => {
                task_final_review::check(request.caller, group).await
            }
            Operation::TaskFinalReview { .. } => Ok(invalid()),
            Operation::TaskGroupCancel { group, discard }
                if group > 0 && request.replay.is_some() =>
            {
                match request.replay {
                    Some(replay) => {
                        crate::families::conn_tasks::task_group_cancel::admit(
                            request.caller,
                            group,
                            replay,
                            &request.request_id,
                            discard,
                        )
                        .await
                    }
                    None => Ok(invalid()),
                }
            }
            Operation::TaskGroupCancel { .. } => Ok(invalid()),
            Operation::TaskSubtaskCancel { group, task }
                if group > 0 && task > 0 && request.replay.is_none() =>
            {
                return match crate::families::conn_tasks::task_subtask_cancel::admit(
                    request.caller,
                    group,
                    task,
                    &request.request_id,
                )
                .await
                {
                    Ok(response) => response,
                    Err(_) => {
                        let (status, body, _) = unavailable();
                        activity_http::respond(status, &request.request_id, body)
                    }
                };
            }
            Operation::TaskSubtaskCancel { .. } => Ok(invalid()),
            Operation::TaskComplete { group } if group > 0 && request.replay.is_none() => {
                return match crate::families::conn_tasks::task_complete_worker::admit(
                    request.caller,
                    group,
                    &request.request_id,
                )
                .await
                {
                    Ok(response) => response,
                    Err(_) => {
                        let (status, body, _) = unavailable();
                        activity_http::respond(status, &request.request_id, body)
                    }
                };
            }
            Operation::TaskComplete { .. } => Ok(invalid()),
            Operation::TaskDependencyMerge {
                group,
                publish_operation_id,
                head_sha,
            } if group > 0 && publish_operation_id > 0 && request.replay.is_some() => {
                crate::families::conn_tasks::task_pr_admission::commit_dependency_merge(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    group,
                    publish_operation_id,
                    head_sha,
                )
                .await
            }
            Operation::TaskDependencyMerge { .. } => Ok(invalid()),
            Operation::TaskPrReady {
                group,
                head_sha,
                mode,
            } if group > 0 && request.replay.is_some() => {
                crate::families::conn_tasks::task_pr_admission::commit_pr_ready(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    group,
                    head_sha,
                    mode,
                )
                .await
            }
            Operation::TaskPrReady { .. } => Ok(invalid()),
            Operation::TaskPrMerge { group, head_sha } if group > 0 && request.replay.is_some() => {
                crate::families::conn_tasks::task_pr_admission::commit_pr_merge(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    group,
                    head_sha,
                )
                .await
            }
            Operation::TaskPrMerge { .. } => Ok(invalid()),
            Operation::TaskPublish {
                group,
                check,
                pull_request,
            } if group > 0 => {
                crate::families::conn_tasks::task_publish_check_admission::commit_publish(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    group,
                    check,
                    pull_request,
                )
                .await
            }
            Operation::TaskPublish { .. } => Ok(invalid()),
            Operation::TaskCheck {
                group,
                subtask,
                phase,
            } if group > 0 && subtask > 0 => {
                crate::families::conn_tasks::task_publish_check_admission::commit_check(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    group,
                    subtask,
                    phase,
                )
                .await
            }
            Operation::TaskCheck { .. } => Ok(invalid()),
            Operation::TaskTurn {
                group,
                subtask,
                role,
                prompt,
                thread,
                check,
            } if group > 0 && subtask > 0 => {
                crate::families::conn_tasks::task_turn_admission::commit_turn(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    group,
                    subtask,
                    role,
                    prompt,
                    thread,
                    check,
                )
                .await
            }
            Operation::TaskTurn { .. } => Ok(invalid()),
            Operation::TaskSync { group } => {
                crate::families::conn_tasks::task_sync_admission::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    group,
                )
                .await
            }
            Operation::ProofPoolDrain {} if request.replay.is_none() => {
                crate::families::conn_tasks::proof_pool_drain_admission::commit(
                    request.caller,
                    &request.request_id,
                )
                .await
            }
            Operation::ProofPoolDrain {} => Ok(invalid()),
            Operation::ProofVerify { command, group } if request.replay.is_some() => {
                crate::families::conn_tasks::proof_verify_admission::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    command,
                    group,
                )
                .await
            }
            Operation::ProofVerify { .. } => Ok(invalid()),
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
            Operation::Conn { input } => conn::apply(request.caller, request.replay, input).await,
            Operation::ConnAliasCreate {
                project_id,
                body,
                deadline,
            } => {
                crate::families::conn_tasks::conn::public::create_alias::commit(
                    deadline,
                    &request.request_id,
                    request.caller,
                    request.replay,
                    project_id,
                    body,
                )
                .await
            }
            Operation::ConnAliasDestroy {
                deadline,
                instance_id,
                acknowledge_unsaved,
            } => {
                crate::families::conn_tasks::conn::public::destroy_alias::commit(
                    deadline,
                    &request.request_id,
                    request.caller,
                    request.replay,
                    instance_id,
                    acknowledge_unsaved,
                )
                .await
            }
            Operation::ConnEnvironmentRenew {
                environment_id,
                deadline,
            } => {
                crate::families::conn_tasks::conn::public::renew::commit(
                    deadline,
                    &request.request_id,
                    request.caller,
                    request.replay,
                    &environment_id,
                )
                .await
            }
            Operation::ProjectMergeEvidence {
                project,
                number,
                head,
            } => project_merge::evidence(request.caller, project, number, head).await,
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
            Operation::ServerClose { slug, server } => {
                server_close::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    server,
                    slug,
                )
                .await
            }
            Operation::DatabaseServerCreate { input } => {
                public_server_create::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    &input,
                )
                .await
            }
            Operation::DatabaseCreate { fields } => {
                public_create::commit(&request.request_id, request.caller, request.replay, fields)
                    .await
            }
            Operation::DatabaseDestroy { slug } => {
                public_destroy::commit(&request.request_id, request.caller, request.replay, &slug)
                    .await
            }
            Operation::DatabaseUpdate {
                slug,
                connection,
                fields,
            } => {
                public_update::commit(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    slug,
                    connection,
                    fields,
                )
                .await
            }
            Operation::Vault { input } => {
                vault_public::commit(&request.request_id, request.caller, request.replay, input)
                    .await
            }
            Operation::ServerDestroy { slug, server } => {
                server_close::destroy(
                    &request.request_id,
                    request.caller,
                    request.replay,
                    server,
                    slug,
                )
                .await
            }
        }
        .unwrap_or_else(|err| {
            crate::public_http::report_failure(
                &request.request_id,
                "credential_admission",
                StatusCode::SERVICE_UNAVAILABLE,
                Some("operation.admission_unavailable"),
                Some(&err),
            );
            unavailable()
        })
    } else {
        invalid()
    };
    let mut response = activity_http::respond(result.0, &request.request_id, result.1);
    if conn {
        response.headers_mut().insert(
            laravel::axum::http::header::CACHE_CONTROL,
            laravel::axum::http::HeaderValue::from_static("no-store"),
        );
    }
    response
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

pub(crate) fn fingerprint(
    target: &str,
    id: impl Serialize,
    body: &[u8],
    secret: Option<&str>,
) -> String {
    let target = crate::php_json::encode(&json!({(target): id}));
    fingerprint_target(&target, body, secret.as_slice())
}

pub(crate) fn untargeted_replay(
    headers: &HeaderMap,
    body: &[u8],
    secrets: &[&str],
) -> Result<Option<Replay>, Answer> {
    Replay::from_headers(headers, false, || fingerprint_target("[]", body, secrets))
}

fn fingerprint_target(target: &str, body: &[u8], secrets: &[&str]) -> String {
    let input = match crate::public_http::unique_json(body) {
        Some(mut value) => {
            if let Some(fields) = value.as_object_mut() {
                for secret in secrets {
                    fields.remove(*secret);
                }
            }
            crate::php_json::encode(&canonical(value))
        }
        None => format!("invalid-json:{}", hex::encode(Sha256::digest(body))),
    };
    let input = crate::php_json::encode(&json!(input));
    hex::encode(Sha256::digest(format!(
        r#"{{"target":{target},"input":{input}}}"#
    )))
}

fn canonical(value: Value) -> Value {
    match value {
        Value::Array(values) => Value::Array(values.into_iter().map(canonical).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, canonical(value)))
                .collect::<std::collections::BTreeMap<_, _>>()
                .into_iter()
                .collect(),
        ),
        value => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_headers_distinguish_optional_required_and_duplicate_keys() {
        let mut headers = HeaderMap::new();
        assert!(
            Replay::from_headers(&headers, false, || unreachable!())
                .unwrap()
                .is_none()
        );
        let missing = Replay::from_headers(&headers, true, || unreachable!())
            .err()
            .unwrap();
        assert_eq!(missing.0, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            missing.1["error"]["details"]["Idempotency-Key"][0],
            "Idempotency-Key is required."
        );

        headers.append("idempotency-key", "task:check.2".parse().unwrap());
        let replay = Replay::from_headers(&headers, true, || "fingerprint".into())
            .unwrap()
            .unwrap();
        assert_eq!(replay.key, "task:check.2");
        assert_eq!(replay.fingerprint, "fingerprint");
        headers.append("idempotency-key", "task:check.2".parse().unwrap());
        let duplicate = Replay::from_headers(&headers, true, || unreachable!())
            .err()
            .unwrap();
        assert_eq!(duplicate.0, StatusCode::UNPROCESSABLE_ENTITY);
    }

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
                admit(HeaderMap::new(), Ok(Json(request))).await.status(),
                StatusCode::BAD_REQUEST
            );
        }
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
