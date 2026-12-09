use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Path, rejection::JsonRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use laravel::container::Inject;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{ApiError, ApiResult, audit::RequestId, optional_json};
use crate::{
    AppState, access,
    gateway_release::{
        self as release, Outcome,
        automation::{self, Change},
        is_hex,
        records::{self, Record, Trigger},
        release_id,
    },
};

pub(super) fn routes(route: &mut super::Api<'_>) {
    route.get(
        "gateway:agent-asset:pin",
        "/gateway/agent-assets/{commit}",
        release::agent_assets::pin,
    );
    route.http_only("gateway:agent-asset:pin");
    route.get("gateway:release:list", "/gateway/releases", list);
    route.get("gateway:release:show", "/gateway/releases/{release}", show);
    route.post("gateway:release:deploy", "/gateway/releases", deploy);
    route.post(
        "gateway:release:rollback",
        "/gateway/releases/{release}/rollback",
        rollback,
    );
    route.get(
        "gateway:auto-release:status",
        "/gateway/release-automation",
        automation_status,
    );
    route.post(
        "gateway:auto-release:enable",
        "/gateway/release-automation/enable",
        enable,
    );
    route.post(
        "gateway:auto-release:disable",
        "/gateway/release-automation/disable",
        disable,
    );
    route.post(
        "gateway:auto-release:resume",
        "/gateway/release-automation/resume",
        resume,
    );
}

fn view(rec: Record) -> Value {
    let finished = rec.outcome.finished();
    json!({
        "id": rec.id,
        "release": release_id(&rec.sha),
        "sha": rec.sha,
        "requested": match rec.trigger {
            Trigger::Deploy | Trigger::Auto => rec.sha.as_str(),
            Trigger::Rollback => release_id(&rec.sha),
        },
        "trigger": rec.trigger,
        "force": rec.trigger == Trigger::Rollback,
        "outcome": rec.outcome,
        "finished": finished,
        "migrations_ran": false,
        "retryable": finished && rec.outcome != Outcome::Verified,
        "cleanup_paused": false,
        "snapshot": rec.snapshot,
        "previous": release_id(&rec.previous),
        "phases": {"run": {
            "operation_id": rec.operation_id,
            "status": match rec.outcome {
                Outcome::Queued => "queued",
                Outcome::Running => "running",
                Outcome::Verified => "succeeded",
                Outcome::SwitchedBack | Outcome::Failed => "failed",
            }
        }},
        "error_code": rec.error_code,
        "message": rec.message,
        "duration_ms": (rec.updated_at - rec.created_at).num_milliseconds(),
        "alert": null,
        "created_at": rec.created_at,
        "updated_at": rec.updated_at,
    })
}

fn response(data: impl serde::Serialize, request_id: &RequestId, status: StatusCode) -> Response {
    (
        status,
        Json(json!({"data": data, "meta": {"request_id": request_id.0}})),
    )
        .into_response()
}

async fn automation_status(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    let status = automation::state()
        .await?
        .status(&*crate::gateway_release::service().await?);
    Ok(response(status, &request_id, StatusCode::OK))
}

async fn change_automation(request_id: &RequestId, change: Change) -> ApiResult<Response> {
    let status = automation::change(change)
        .await?
        .ok_or_else(|| {
            ApiError::conflict(
                "gateway.release_not_paused",
                "Automatic Gateway releases are not paused.",
            )
        })?
        .status(&*crate::gateway_release::service().await?);
    Ok(response(status, request_id, StatusCode::OK))
}

async fn enable(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    change_automation(&request_id, Change::Enable).await
}

async fn disable(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    change_automation(&request_id, Change::Disable).await
}

async fn resume(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    change_automation(&request_id, Change::Resume).await
}

pub(super) async fn replay(id: Uuid, request_id: &RequestId) -> ApiResult<Response> {
    let rec = records::by_operation(id).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Stored Gateway release is missing.",
        )
    })?;
    Ok(response(view(rec), request_id, StatusCode::ACCEPTED))
}

async fn list(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    let items: Vec<_> = records::list().await?.into_iter().map(view).collect();
    Ok(response(items, &request_id, StatusCode::OK))
}

async fn show(
    Path(selector): Path<String>,
    Extension(request_id): Extension<RequestId>,
) -> ApiResult<Response> {
    let selector = selector.trim().to_ascii_lowercase();
    let rec = if selector.len() <= 6
        && matches!(selector.as_bytes().first(), Some(b'1'..=b'9'))
        && selector.bytes().all(|b| b.is_ascii_digit())
    {
        // At most six ASCII digits.
        records::by_id(selector.parse().expect("a six-digit positive record ID")).await?
    } else if (7..=40).contains(&selector.len()) && is_hex(&selector, selector.len()) {
        records::by_sha(&selector).await?
    } else {
        return Err(invalid_id(
            "Name a release by its record ID or by a hex SHA of 7 to 40 characters.",
        ));
    };
    let rec = rec.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "gateway.release_not_found",
            "No release record matches the selector.",
        )
    })?;
    Ok(response(view(rec), &request_id, StatusCode::OK))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Deploy {
    #[serde(default)]
    commit: String,
    #[serde(default)]
    reconcile: bool,
}

async fn deploy(
    state: Inject<AppState>,
    Extension(request_id): Extension<RequestId>,
    body: Result<Json<Deploy>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(body) = body?;
    if !is_hex(&body.commit, 40) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "gateway.release_commit_invalid",
            "The commit must be a full 40-character lowercase Git SHA.",
        ));
    }
    if body.reconcile {
        return Err(ApiError::validation(
            "reconcile",
            "Native Gateway releases do not use workflow reconciliation.",
        ));
    }
    start(&state, &request_id, Request::Deploy(body.commit)).await
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rollback {
    #[serde(default)]
    restore_database: bool,
}

async fn rollback(
    state: Inject<AppState>,
    Path(id): Path<String>,
    Extension(request_id): Extension<RequestId>,
    bytes: Bytes,
) -> ApiResult<Response> {
    if !is_hex(&id, 12) {
        return Err(invalid_id(
            "Name a retained release by its 12-character release ID.",
        ));
    }
    // Older clients send an empty JSON array for a command without inputs.
    let body: Rollback = if std::str::from_utf8(&bytes).is_ok_and(|text| text.trim() == "[]") {
        Rollback::default()
    } else {
        optional_json(&bytes)?
    };
    start(&state, &request_id, Request::Rollback(id, body)).await
}

enum Request {
    Deploy(String),
    Rollback(String, Rollback),
}

async fn start(state: &AppState, request_id: &RequestId, request: Request) -> ApiResult<Response> {
    let release = crate::gateway_release::service().await?;
    let (op, record) = super::transaction(async || {
        if records::active().await? {
            return Err(ApiError::conflict(
                "gateway.release_in_progress",
                "Another Gateway release is queued or running.",
            ));
        }
        let current = release.settings.current().map_err(|err| {
            tracing::debug!(%err, "Gateway release layout unavailable");
            not_adopted()
        })?;
        let serving = access::gateway_node(state).await?.ok_or_else(not_adopted)?;
        let (target, trigger, restore_from) = match request {
            Request::Deploy(commit) => {
                if commit == current.commit {
                    return Err(already_current());
                }
                (commit, Trigger::Deploy, None)
            }
            Request::Rollback(id, body) => {
                if id == release_id(&current.commit) {
                    return Err(already_current());
                }
                let last = records::verified(&current.commit)
                    .await?
                    .ok_or_else(not_prepared)?;
                if id != release_id(&last.previous) {
                    return Err(not_prepared());
                }
                let target = release.settings.version(&id).map_err(|_| not_prepared())?;
                if target.commit != last.previous {
                    return Err(not_prepared());
                }
                let snapshot = if body.restore_database {
                    Some(
                        last.snapshot
                            .filter(|p| p.is_dir())
                            .ok_or_else(not_prepared)?,
                    )
                } else {
                    None
                };
                (target.commit, Trigger::Rollback, snapshot)
            }
        };
        Ok(records::admit(
            &serving,
            records::Admission {
                commit: &target,
                trigger,
                previous: &current.commit,
                restore_from,
            },
        )
        .await?)
    })
    .await?;
    let mut response = response(view(record), request_id, StatusCode::ACCEPTED);
    response.extensions_mut().insert(Admitted {
        state: state.clone(),
        operation: op,
    });
    Ok(response)
}

/// Starts after the outer middleware has saved the accepted record's activity and replay key.
#[derive(Clone)]
pub(super) struct Admitted {
    state: AppState,
    operation: crate::db::Operation,
}

impl Admitted {
    pub fn start(self) {
        release::start(&self.state, self.operation);
    }
}

fn invalid_id(message: &'static str) -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "gateway.release_id_invalid",
        message,
    )
}

fn not_adopted() -> ApiError {
    ApiError::conflict(
        "gateway.release_not_adopted",
        "The Gateway is not running from a managed release.",
    )
}

fn not_prepared() -> ApiError {
    ApiError::conflict(
        "gateway.release_not_prepared",
        "The requested release is not the previous kept release, or its requested backup is unavailable.",
    )
}

fn already_current() -> ApiError {
    ApiError::conflict(
        "gateway.release_already_current",
        "The release is already current.",
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::api::tests::{GatewayRequests, SERVING_NODE, record_serving};

    const PATH: &str = "/api/v1/gateway/releases";
    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const PREVIOUS: &str = "abcdef0123456789abcdef0123456789abcdef01";

    #[laravel::test(app = crate::app::testing)]
    async fn rollback_pause_survives_enable_and_disable_until_resume(app: laravel::Application) {
        const AUTOMATION: &str = "/api/v1/gateway/release-automation";
        record_serving().await;
        app.get(AUTOMATION)
            .await
            .assert_ok()
            .assert_json_path("data.enabled", false)
            .assert_json_path("data.paused", false);
        app.post(format!("{AUTOMATION}/enable"))
            .await
            .assert_ok()
            .assert_json_path("data.enabled", true);
        let (_, record) = crate::db::transaction(async |_| {
            records::admit(
                SERVING_NODE,
                records::Admission {
                    commit: PREVIOUS,
                    trigger: Trigger::Rollback,
                    previous: SHA,
                    restore_from: None,
                },
            )
            .await
        })
        .await
        .unwrap();
        app.get(AUTOMATION)
            .await
            .assert_ok()
            .assert_json_path("data.pause.reason", "rollback")
            .assert_json_path("data.pause.record", record.id);
        app.post(format!("{AUTOMATION}/disable"))
            .await
            .assert_ok()
            .assert_json_path("data.enabled", false)
            .assert_json_path("data.paused", true);
        app.post(format!("{AUTOMATION}/enable"))
            .await
            .assert_ok()
            .assert_json_path("data.enabled", true)
            .assert_json_path("data.paused", true);
        app.post(format!("{AUTOMATION}/resume"))
            .await
            .assert_ok()
            .assert_json_path("data.enabled", true)
            .assert_json_path("data.paused", false);
        app.post(format!("{AUTOMATION}/resume"))
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", "gateway.release_not_paused");
        let activity = crate::db::activities::list(
            &crate::db::activities::Filter {
                command: Some("gateway:auto-release:resume"),
                ..Default::default()
            },
            3,
        )
        .await
        .unwrap();
        assert_eq!(activity.len(), 2);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn release_routes_use_the_record_contract_and_refuse_a_second_release(
        app: laravel::Application,
    ) {
        record_serving().await;
        app.post(PATH)
            .json(json!({"commit": "short"}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
            .assert_json_path("error.code", "gateway.release_commit_invalid");
        app.get(format!("{PATH}/invalid"))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
            .assert_json_path("error.code", "gateway.release_id_invalid");
        app.get(format!("{PATH}/1"))
            .await
            .assert_not_found()
            .assert_json_path("error.code", "gateway.release_not_found");

        let (op, record) = records::admit(
            SERVING_NODE,
            records::Admission {
                commit: SHA,
                trigger: Trigger::Deploy,
                previous: PREVIOUS,
                restore_from: None,
            },
        )
        .await
        .unwrap();
        app.post(PATH)
            .json(json!({"commit": SHA}))
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", "gateway.release_in_progress");
        app.post(format!("{PATH}/{}/rollback", release_id(PREVIOUS)))
            .json(json!({}))
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", "gateway.release_in_progress");

        for selector in [record.id.to_string(), "0123456".into()] {
            let response = app.get(format!("{PATH}/{selector}")).await;
            response
                .assert_ok()
                .assert_json_path("data.outcome", "queued")
                .assert_json_path("data.sha", SHA)
                .assert_json_path("data.phases.run.operation_id", op.id.to_string());
            let body: serde_json::Value = serde_json::from_str(&response.text()).unwrap();
            let request_id = body["meta"]["request_id"].as_str().unwrap();
            assert!(Uuid::parse_str(request_id).is_ok());
            response.assert_header("x-orbit-request-id", request_id);
        }
        app.get(PATH)
            .await
            .assert_ok()
            .assert_json_path("data.0.sha", SHA);
    }
}
