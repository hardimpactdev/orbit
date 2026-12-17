//! Operator HTTP API for singleton UpCloud S3 release artifact storage configuration and
//! on-demand max-`N` retention pruning.
//!
//! - `GET  /api/v1/release-artifact-storage`       (`gateway:release-storage:show`)
//! - `PUT  /api/v1/release-artifact-storage`       (`gateway:release-storage:update`)
//! - `POST /api/v1/release-artifact-storage/prune` (`gateway:release-storage:prune`)

use axum::{
    Json,
    body::Bytes,
    extract::Extension,
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
};
use laravel::container::Inject;
use orbit_gateway_core::release_storage::{
    ConfigError, PruneOptions, ReleaseStorageUpdate, config, http_client, run_prune_with_config,
};
use serde_json::json;

use super::{ApiError, ApiResult, audit::RequestId};
use crate::AppState;
use crate::access::Caller;
use crate::gateway_release::macos_signing::auto as macos_auto;

pub(super) fn routes(route: &mut super::Api<'_>) {
    route.get(
        "gateway:release-storage:show",
        "/release-artifact-storage",
        show,
    );
    route.put(
        "gateway:release-storage:update",
        "/release-artifact-storage",
        update,
    );
    route.post(
        "gateway:release-storage:prune",
        "/release-artifact-storage/prune",
        prune,
    );
}

fn no_store_response(data: impl serde::Serialize, request_id: &RequestId) -> Response {
    (
        StatusCode::OK,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"data": data, "meta": {"request_id": request_id.0}})),
    )
        .into_response()
}

fn map_config_error(err: ConfigError) -> ApiError {
    match err {
        ConfigError::Validation { field, message } => ApiError::validation(&field, message),
        ConfigError::Unavailable(message) => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "release_storage.unavailable",
            message,
        ),
        ConfigError::Database(message) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
        }
    }
}

async fn show(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    let status = config::load_status().await.map_err(map_config_error)?;
    Ok(no_store_response(status, &request_id))
}

async fn update(
    Extension(request_id): Extension<RequestId>,
    Extension(caller): Extension<Caller>,
    body: Bytes,
) -> ApiResult<Response> {
    let input = ReleaseStorageUpdate::parse(&body).map_err(map_config_error)?;
    let http = http_client().map_err(|_| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "release_storage.unavailable",
            "Could not build outbound S3 HTTP client.",
        )
    })?;
    let status = config::configure(input, Some(caller.node.as_str()), &http)
        .await
        .map_err(map_config_error)?;
    Ok(no_store_response(status, &request_id))
}

async fn prune(
    state: Inject<AppState>,
    Extension(request_id): Extension<RequestId>,
) -> ApiResult<Response> {
    let storage_cfg = config::load_config().await.map_err(map_config_error)?;
    let http = if storage_cfg.is_some() {
        Some(http_client().map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "release_storage.unavailable",
                "Could not build outbound S3 HTTP client.",
            )
        })?)
    } else {
        None
    };

    let local_root = crate::gateway_release::service()
        .await
        .ok()
        .and_then(|svc| macos_auto::retention_storage_root(svc.settings.database_path()).ok());

    let report = run_prune_with_config(
        storage_cfg.as_ref(),
        http.as_ref(),
        &PruneOptions {
            local_storage_root: local_root.as_deref(),
            node_states: Some(&state.node_states),
            ..PruneOptions::default()
        },
    )
    .await;

    Ok(no_store_response(report, &request_id))
}

#[cfg(test)]
mod tests {
    use axum::http::{Method, StatusCode};
    use serde_json::json;

    use crate::api::tests::{GatewayRequests as _, record_serving};

    const STORAGE_PATH: &str = "/api/v1/release-artifact-storage";
    const PRUNE_PATH: &str = "/api/v1/release-artifact-storage/prune";

    #[laravel::test(app = crate::app::testing)]
    async fn release_storage_routes_show_validate_and_prune_when_unconfigured(
        app: laravel::Application,
    ) {
        record_serving().await;
        let resp = app.get(STORAGE_PATH).await;
        resp.assert_ok()
            .assert_header("cache-control", "no-store")
            .assert_json_path("data.configured", false)
            .assert_json_path("data.credentials_configured", false)
            .assert_json_path("data.max_releases_per_artifact", 5)
            .assert_json_path("data.active_publications_count", 0);

        for invalid in [
            json!({
                "endpoint": "http://insecure.example.test",
                "region": "nl-ams1",
                "bucket": "orbit-releases",
                "access_key_id": "k",
                "secret_access_key": "s"
            }),
            json!({
                "endpoint": "https://127.0.0.1",
                "region": "nl-ams1",
                "bucket": "orbit-releases",
                "access_key_id": "k",
                "secret_access_key": "s"
            }),
            json!({
                "endpoint": "https://169.254.169.254",
                "region": "nl-ams1",
                "bucket": "orbit-releases",
                "access_key_id": "k",
                "secret_access_key": "s"
            }),
            json!({
                "endpoint": "https://s3.internal",
                "region": "nl-ams1",
                "bucket": "orbit-releases",
                "access_key_id": "k",
                "secret_access_key": "s"
            }),
            json!({
                "endpoint": "https://s3.nl-ams1.upcloudobjects.com",
                "region": "nl-ams1",
                "bucket": "INVALID_BUCKET",
                "access_key_id": "k",
                "secret_access_key": "s"
            }),
            json!({
                "endpoint": "https://s3.nl-ams1.upcloudobjects.com",
                "region": "nl-ams1",
                "bucket": "orbit-releases",
                "access_key_id": "k"
            }),
            json!({
                "endpoint": "https://s3.nl-ams1.upcloudobjects.com",
                "region": "nl-ams1",
                "bucket": "orbit-releases",
                "access_key_id": "k",
                "secret_access_key": "s",
                "max_releases_per_artifact": 0
            }),
        ] {
            app.request(Method::PUT, STORAGE_PATH)
                .json(invalid)
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
                .assert_json_path("error.code", "validation.failed");
        }

        app.post(PRUNE_PATH)
            .await
            .assert_ok()
            .assert_header("cache-control", "no-store")
            .assert_json_path("data.s3_configured", false)
            .assert_json_path("data.max_releases_per_artifact", 5);
    }
}
