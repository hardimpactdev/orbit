//! Control-plane HTTP API for generic, config-driven Hub release pipeline definitions.
//!
//! - `GET    /api/v1/release-pipelines`        (`gateway:release-pipelines:list`)
//! - `PUT    /api/v1/release-pipelines/{id}`   (`gateway:release-pipelines:upsert`)
//! - `DELETE /api/v1/release-pipelines/{id}`   (`gateway:release-pipelines:delete`)
//! - `POST   /api/v1/release-pipelines/import` (`gateway:release-pipelines:import`)

use axum::{
    Json,
    body::Bytes,
    extract::{Extension, Path},
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
};
use orbit_gateway_core::release_pipelines::{
    MAX_PIPELINES_TOML_BYTES, PipelineConfigError, ReleasePipeline, delete_release_pipeline,
    import_release_pipelines_toml, list_release_pipelines, upsert_release_pipeline,
};
use serde_json::json;

use super::{ApiError, ApiResult, audit::RequestId};

pub(super) fn routes(route: &mut super::Api<'_>) {
    route.get("gateway:release-pipelines:list", "/release-pipelines", list);
    route.put(
        "gateway:release-pipelines:upsert",
        "/release-pipelines/{id}",
        upsert,
    );
    route.delete(
        "gateway:release-pipelines:delete",
        "/release-pipelines/{id}",
        delete,
    );
    route.post(
        "gateway:release-pipelines:import",
        "/release-pipelines/import",
        import_toml,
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

fn map_pipeline_error(err: PipelineConfigError) -> ApiError {
    match err {
        PipelineConfigError::Validation { field, message } => ApiError::validation(&field, message),
        PipelineConfigError::NotFound(id) => ApiError::new(
            StatusCode::NOT_FOUND,
            "release_pipeline.not_found",
            format!("Release pipeline {id:?} was not found."),
        ),
        PipelineConfigError::Database(message) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
        }
    }
}

async fn list(Extension(request_id): Extension<RequestId>) -> ApiResult<Response> {
    let pipelines = list_release_pipelines().await.map_err(map_pipeline_error)?;
    Ok(no_store_response(
        json!({ "pipelines": pipelines }),
        &request_id,
    ))
}

async fn upsert(
    Path(id): Path<String>,
    Extension(request_id): Extension<RequestId>,
    body: Bytes,
) -> ApiResult<Response> {
    if body.len() > MAX_PIPELINES_TOML_BYTES {
        return Err(ApiError::validation(
            "body",
            format!("request body exceeds maximum size of {MAX_PIPELINES_TOML_BYTES} bytes"),
        ));
    }
    let pipeline: ReleasePipeline = serde_json::from_slice(&body).map_err(|err| {
        ApiError::validation("body", format!("invalid release pipeline JSON: {err}"))
    })?;
    if pipeline.id.as_str() != id {
        return Err(ApiError::validation(
            "id",
            format!(
                "path id {id:?} does not match payload id {:?}",
                pipeline.id.as_str()
            ),
        ));
    }
    let record = upsert_release_pipeline(&pipeline)
        .await
        .map_err(map_pipeline_error)?;
    Ok(no_store_response(record, &request_id))
}

async fn delete(
    Path(id): Path<String>,
    Extension(request_id): Extension<RequestId>,
) -> ApiResult<Response> {
    let deleted = delete_release_pipeline(&id)
        .await
        .map_err(map_pipeline_error)?;
    if !deleted {
        return Err(map_pipeline_error(PipelineConfigError::NotFound(id)));
    }
    Ok(no_store_response(
        json!({ "id": id, "deleted": true }),
        &request_id,
    ))
}

async fn import_toml(
    Extension(request_id): Extension<RequestId>,
    body: Bytes,
) -> ApiResult<Response> {
    if body.len() > MAX_PIPELINES_TOML_BYTES {
        return Err(ApiError::validation(
            "body",
            format!("TOML body exceeds maximum size of {MAX_PIPELINES_TOML_BYTES} bytes"),
        ));
    }
    let text = std::str::from_utf8(&body)
        .map_err(|_| ApiError::validation("body", "request body must be valid UTF-8"))?;
    let trimmed = text.trim_start();
    let toml_source: std::borrow::Cow<'_, str> = if trimmed.starts_with('{') {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct JsonTomlEnvelope {
            toml: String,
        }
        let parsed: JsonTomlEnvelope = serde_json::from_str(trimmed).map_err(|err| {
            ApiError::validation(
                "body",
                format!("JSON import envelope must contain only a 'toml' string field: {err}"),
            )
        })?;
        std::borrow::Cow::Owned(parsed.toml)
    } else {
        std::borrow::Cow::Borrowed(text)
    };
    let summary = import_release_pipelines_toml(&toml_source)
        .await
        .map_err(map_pipeline_error)?;
    Ok(no_store_response(summary, &request_id))
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};

    use axum::http::{Method, StatusCode};
    use laravel::Application;
    use serde_json::{Value, json};

    use crate::api::tests::{GatewayRequests, SERVING_IP, record_serving};
    use crate::db;

    const UNPRIVILEGED_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 44, 0, 51));

    #[laravel::test(app = crate::app::testing)]
    async fn release_pipelines_crud_import_and_node_tags_api_endpoints(app: Application) {
        record_serving().await;
        let now = chrono::Utc::now();
        db::insert_node("workstation-mac", "10.44.0.51", &[], now)
            .await
            .expect("insert workstation node");
        db::sql("UPDATE nodes SET platform = 'macos', wireguard_ip = '10.44.0.51' WHERE name = 'workstation-mac'")
            .expect("sql")
            .update()
            .await
            .expect("update workstation");

        // 0. Unprivileged peer is refused with 403 Forbidden.
        let denied = app
            .request(Method::GET, "/api/v1/release-pipelines")
            .with_ip(UNPRIVILEGED_IP)
            .await;
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);

        // 1. Initial list is empty for an authorized Gateway caller.
        let res = app
            .request(Method::GET, "/api/v1/release-pipelines")
            .with_ip(SERVING_IP)
            .await;
        assert_eq!(res.status(), StatusCode::OK, "body: {}", res.text());
        let body: Value = serde_json::from_str(&res.text()).expect("json");
        assert_eq!(body["data"]["pipelines"], json!([]));

        // 2. PUT /api/v1/release-pipelines/acme-app creates a pipeline.
        let pipeline_body = json!({
            "id": "acme-app",
            "kind": "macos_app",
            "enabled": true,
            "source": {
                "repository": "acme/desktop-app",
                "branch": "main",
                "workflow_path": ".github/workflows/release.yml",
                "gate_jobs": ["Required checks"],
                "build_job": "Build Acme",
                "attest_job": "Attest Acme",
                "verify_job": "Verify Acme",
                "verify_steps": ["Verify build provenance attestation"],
                "verified_artifact_prefix": "acme-verified"
            },
            "signing": {
                "target_id": "acme-app",
                "commit_plist_key": "AcmeSourceCommit",
                "node_selector": { "tags": ["signing-pool"] }
            },
            "storage": {
                "artifact_key": "macos/acme-app",
                "archive_filename": "acme-app-{commit}-macos-arm64.zip",
                "max_releases": 3
            },
            "delivery": {
                "enabled": true,
                "target_id": "acme-app",
                "scope": "user_applications",
                "node_selector": { "tags": ["workstation"] },
                "restart_if_running": true
            }
        });
        let put_res = app
            .request(Method::PUT, "/api/v1/release-pipelines/acme-app")
            .with_ip(SERVING_IP)
            .json(&pipeline_body)
            .await;
        assert_eq!(put_res.status(), StatusCode::OK, "body: {}", put_res.text());

        // Path ID mismatch fails closed with 422.
        let mismatch = app
            .request(Method::PUT, "/api/v1/release-pipelines/other-app")
            .with_ip(SERVING_IP)
            .json(&pipeline_body)
            .await;
        assert_eq!(mismatch.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // 3. POST /api/v1/release-pipelines/import upserts from TOML body.
        let toml_payload = r#"
schema = 1
[[pipelines]]
id = "acme-cli"
kind = "macos_binary"
enabled = true
[pipelines.source]
repository = "acme/cli"
workflow_path = ".github/workflows/ci.yml"
build_job = "Build CLI"
attest_job = "Attest CLI"
verify_job = "Verify CLI"
verify_steps = ["Verify build provenance attestation"]
verified_artifact_prefix = "acme-cli-verified"
[pipelines.signing]
target_id = "acme-cli"
identifier = "com.example.acme.cli"
[pipelines.storage]
artifact_key = "macos/acme-cli"
archive_filename = "acme-cli.zip"
max_releases = 2
"#;
        let import_res = app
            .request(Method::POST, "/api/v1/release-pipelines/import")
            .with_ip(SERVING_IP)
            .json(json!({ "toml": toml_payload }))
            .await;
        assert_eq!(
            import_res.status(),
            StatusCode::OK,
            "body: {}",
            import_res.text()
        );
        let import_json: Value = serde_json::from_str(&import_res.text()).expect("json");
        assert_eq!(import_json["data"]["imported"], json!(1));
        assert_eq!(import_json["data"]["pipeline_ids"], json!(["acme-cli"]));

        // 4. GET lists both pipelines; DELETE removes one and 404s on repeat.
        let list_res = app
            .request(Method::GET, "/api/v1/release-pipelines")
            .with_ip(SERVING_IP)
            .await;
        assert_eq!(list_res.status(), StatusCode::OK);
        let list_json: Value = serde_json::from_str(&list_res.text()).expect("json");
        assert_eq!(list_json["data"]["pipelines"].as_array().unwrap().len(), 2);

        let del_res = app
            .request(Method::DELETE, "/api/v1/release-pipelines/acme-cli")
            .with_ip(SERVING_IP)
            .await;
        assert_eq!(del_res.status(), StatusCode::OK);

        let del_missing = app
            .request(Method::DELETE, "/api/v1/release-pipelines/acme-cli")
            .with_ip(SERVING_IP)
            .await;
        assert_eq!(del_missing.status(), StatusCode::NOT_FOUND);

        // 5. PATCH /api/v1/nodes/workstation-mac updates tags and GET /api/v1/nodes exposes them.
        let patch_res = app
            .request(Method::PATCH, "/api/v1/nodes/workstation-mac")
            .with_ip(SERVING_IP)
            .json(json!({ "tags": ["workstation", "canary-mac"] }))
            .await;
        assert_eq!(
            patch_res.status(),
            StatusCode::OK,
            "body: {}",
            patch_res.text()
        );
        let patch_json: Value = serde_json::from_str(&patch_res.text()).expect("json");
        assert_eq!(
            patch_json["data"]["tags"],
            json!(["workstation", "canary-mac"])
        );
    }
}
