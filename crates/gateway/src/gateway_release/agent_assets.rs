use axum::{
    body::Body,
    extract::{Path, Query, rejection::QueryRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use laravel::{container::Inject, http::Request};
use orbit_gateway_core::release_assets::{AssetOrigin, Grant};
use serde::Serialize;
use tokio_util::io::ReaderStream;

use crate::{
    AppState,
    access::Caller,
    api::{ApiError, ApiResult, data},
    github::release::Binary,
};

fn missing() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "gateway.agent_asset_missing",
        "No agent build exists for this commit.",
    )
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "gateway.agent_asset_unavailable",
        "The agent build could not be verified and downloaded.",
    )
}

#[derive(Serialize)]
struct Pin {
    desired_version: String,
    release: crate::db::tools::Release,
}

/// Supplies the durable Tool pin. Each Tool order receives its own signed URL.
pub(crate) async fn pin(state: Inject<AppState>, Path(commit): Path<String>) -> ApiResult {
    if !super::is_hex(&commit, 40) {
        return Err(missing());
    }
    let origin = AssetOrigin::configured().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "gateway.agent_assets_disabled",
            "The Gateway has no HTTPS release origin.",
        )
    })?;
    let service = super::service().await?;
    let digest = service
        .source
        .checksum(&state.github_api, Binary::Agent, &commit)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(missing)?;
    Ok(data(Pin {
        release: origin.pin(&commit, digest),
        desired_version: commit,
    }))
}

pub(crate) async fn download(
    state: Inject<AppState>,
    Path(commit): Path<String>,
    grant: Result<Query<Grant>, QueryRejection>,
    request: Request,
) -> ApiResult<Response> {
    if request.extension::<Caller>().is_none()
        || !grant
            .as_ref()
            .is_ok_and(|Query(grant)| grant.valid(&commit))
    {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "gateway.agent_asset_forbidden",
            "An active WireGuard peer and a valid download grant are required.",
        ));
    }
    let Query(grant) = grant.map_err(|_| unavailable())?;
    let service = super::service().await?;
    let download = service
        .source
        .download(
            &state.github_api,
            Binary::Agent,
            &commit,
            &std::env::temp_dir(),
        )
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(missing)?;
    if download.sha256 != grant.sha256 {
        return Err(unavailable());
    }
    let file = download.file.into_file();
    let size = file.metadata().map_err(|_| unavailable())?.len();
    let file = tokio::fs::File::from_std(file);
    Ok((
        [
            (header::CONTENT_TYPE, "application/gzip".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
        ],
        Body::from_stream(ReaderStream::new(file)),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::{GatewayRequests as _, SERVING_IP, record_serving};
    use laravel::Application;

    fn testing() -> Application {
        crate::app::testing_builder(|_| {})
            .with_config(|config, _| {
                config.set(AssetOrigin::parse("https://gateway.orbit").unwrap());
            })
            .create()
    }

    #[laravel::test(app = testing)]
    async fn private_release_download_requires_a_wireguard_peer_and_fresh_grant(app: Application) {
        record_serving().await;
        let origin = AssetOrigin::configured().unwrap();
        let pin = origin.pin(&"a".repeat(40), "b".repeat(64));
        let signed = orbit_gateway_core::release_assets::for_order(&pin).unwrap();
        let path = |url: &str| {
            url.strip_prefix("https://gateway.orbit")
                .unwrap()
                .to_owned()
        };

        app.get(path(&pin.url))
            .await
            .assert_status(StatusCode::FORBIDDEN);
        app.get(path(&signed.url))
            .with_ip([192, 0, 2, 1])
            .await
            .assert_status(StatusCode::FORBIDDEN);
        // Only a signed request from a WireGuard peer reaches release retrieval.
        app.get(path(&signed.url))
            .with_ip(SERVING_IP)
            .await
            .assert_status(StatusCode::BAD_GATEWAY);
    }
}
