//! Error-isolated post-signing publish & max-`N` retention prune hook for Hub release automation.
//!
//! Runs right after signed macOS artifacts (`Commander`, `AgentStation`, `DarwinTechnician`,
//! `ChromiumCefArm64`) are verified and retained on Hub disk:
//! - When `release_artifact_storage` is configured, publishes the verified archive to S3
//!   (idempotent if already published) and prunes S3 + Hub local retained storage to the keep set
//!   `K = P ∪ Top-N`.
//! - When `release_artifact_storage` is NOT configured yet, skips S3 upload gracefully without
//!   error and still prunes Hub local retained storage to `K = P ∪ Top-N` so Hub disk stays
//!   bounded.
//!
//! All failures are logged and audited best-effort; this module NEVER returns an error or pauses
//! Gateway, Fleet, Signing, or Polar automation.

use std::collections::BTreeMap;
use std::path::Path;

use chrono::Utc;
use orbit_gateway_core::release_pipelines::{PipelineStorage, render_archive_filename};
use orbit_gateway_core::release_storage::{
    ArtifactKey, PruneOptions, PublishOutcome, PublishRequest, config, http_client,
    publish_artifact, run_prune_with_config,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::db::{self, activities::NewActivity};
use crate::github::release::SigningProduct;

const AUDIT_COMMAND: &str = "gateway:release-storage:sync";
const AUDIT_PATH: &str = "/api/v1/release-artifact-storage";

/// Maps a [`SigningProduct`] + 40-hex commit SHA to its immutable S3 [`ArtifactKey`] and archive
/// filename, or `None` for products delivered directly without S3 publication (e.g. Polar iOS).
#[must_use]
pub(crate) fn product_artifact(
    product: SigningProduct,
    source_commit: &str,
) -> Option<(ArtifactKey, String)> {
    match product {
        SigningProduct::Commander => Some((
            ArtifactKey::macos_commander(),
            "conn-commander-macos-arm64.zip".to_owned(),
        )),
        SigningProduct::AgentStation => Some((
            ArtifactKey::macos_station(),
            "conn-station-macos-arm64.zip".to_owned(),
        )),
        SigningProduct::DarwinTechnician => Some((
            ArtifactKey::macos_technician(),
            format!("orbit-agent-{source_commit}-darwin-arm64.zip"),
        )),
        SigningProduct::OrbitApp => Some((
            ArtifactKey::macos_orbit(),
            "orbit-macos-arm64.zip".to_owned(),
        )),
        SigningProduct::RemoteControl => Some((
            ArtifactKey::macos_remote_control(),
            "orbit-remote-control-macos-arm64.zip".to_owned(),
        )),
        SigningProduct::CommanderIos => None,
    }
}

/// Resolves `(ArtifactKey, archive_filename, max_releases)` from a configured
/// [`PipelineStorage`] and 40-hex `source_commit`, safely rendering `{commit}`.
pub(crate) fn pipeline_storage_artifact(
    storage: &PipelineStorage,
    source_commit: &str,
) -> Result<(ArtifactKey, String, Option<usize>), String> {
    let key = storage.parsed_artifact_key()?;
    let filename = render_archive_filename(&storage.archive_filename, source_commit)?;
    Ok((key, filename, storage.max_releases))
}

/// Error-isolated post-signing hook: publishes the verified retained artifact to UpCloud S3 when
/// configured, and always enforces max-`N` retention pruning on S3 (when configured) and Hub local
/// retained signing disk.
#[expect(
    clippy::too_many_arguments,
    reason = "post-signing hook takes verified artifact coordinates directly from the signing outcome"
)]
pub(crate) async fn publish_and_prune_after_signing(
    storage_root: &Path,
    artifact_key: ArtifactKey,
    revision: &str,
    archive_filename: &str,
    archive_path: &Path,
    expected_sha256: &str,
    expected_bytes: u64,
    signing_operation_id: Uuid,
    metadata: Value,
) {
    publish_and_prune_after_signing_with_retention(
        storage_root,
        artifact_key,
        revision,
        archive_filename,
        archive_path,
        expected_sha256,
        expected_bytes,
        signing_operation_id,
        metadata,
        None,
    )
    .await;
}

/// Same as [`publish_and_prune_after_signing`] with an optional per-artifact `max_releases`
/// retention override from a [`PipelineStorage`] config row.
#[expect(
    clippy::too_many_arguments,
    reason = "post-signing hook takes verified artifact coordinates and optional per-pipeline retention directly from signing outcome"
)]
pub(crate) async fn publish_and_prune_after_signing_with_retention(
    storage_root: &Path,
    artifact_key: ArtifactKey,
    revision: &str,
    archive_filename: &str,
    archive_path: &Path,
    expected_sha256: &str,
    expected_bytes: u64,
    signing_operation_id: Uuid,
    metadata: Value,
    max_releases_override: Option<usize>,
) {
    let artifact_key_str = artifact_key.as_str();
    let op_id_str = signing_operation_id.to_string();

    let storage_cfg = match config::load_config().await {
        Ok(cfg) => cfg,
        Err(err) => {
            tracing::warn!(
                artifact_key = %artifact_key_str,
                revision = %revision,
                operation_id = %op_id_str,
                error = %err,
                "post-signing release storage config load failed; skipping S3 publish and running local prune"
            );
            record_sync_audit(
                &artifact_key_str,
                revision,
                signing_operation_id,
                "failed",
                Some("release_storage.config_unavailable"),
                Some(&err.to_string()),
                json!({"stage": "load_config"}),
            )
            .await;
            None
        }
    };

    let mut http_opt = None;
    if let Some(cfg) = storage_cfg.as_ref() {
        match http_client() {
            Ok(client) => {
                let s3 = cfg.s3(&client);
                let req = PublishRequest {
                    artifact_key: artifact_key.clone(),
                    revision,
                    archive_filename,
                    archive_path,
                    expected_sha256,
                    expected_bytes,
                    signing_operation_id: Some(&op_id_str),
                    metadata,
                };
                match publish_artifact(&s3, &req).await {
                    Ok(PublishOutcome::Published { paths, .. }) => {
                        tracing::info!(
                            artifact_key = %artifact_key_str,
                            revision = %revision,
                            operation_id = %op_id_str,
                            archive_key = %paths.archive_key,
                            manifest_key = %paths.manifest_key,
                            bytes = expected_bytes,
                            "published verified signed release artifact to S3"
                        );
                        record_sync_audit(
                            &artifact_key_str,
                            revision,
                            signing_operation_id,
                            "succeeded",
                            None,
                            None,
                            json!({
                                "stage": "publish",
                                "outcome": "published",
                                "archive_key": paths.archive_key,
                                "manifest_key": paths.manifest_key,
                                "bytes": expected_bytes,
                                "sha256": expected_sha256,
                            }),
                        )
                        .await;
                    }
                    Ok(PublishOutcome::AlreadyPublished { paths, .. }) => {
                        tracing::debug!(
                            artifact_key = %artifact_key_str,
                            revision = %revision,
                            operation_id = %op_id_str,
                            manifest_key = %paths.manifest_key,
                            "signed release artifact already published to S3 (idempotent no-op)"
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            artifact_key = %artifact_key_str,
                            revision = %revision,
                            operation_id = %op_id_str,
                            error_code = err.code(),
                            error = %err,
                            "post-signing S3 publish failed (error-isolated; continuing automation)"
                        );
                        record_sync_audit(
                            &artifact_key_str,
                            revision,
                            signing_operation_id,
                            "failed",
                            Some(err.code()),
                            Some(&err.to_string()),
                            json!({"stage": "publish"}),
                        )
                        .await;
                    }
                }
                http_opt = Some(client);
            }
            Err(err) => {
                tracing::warn!(
                    artifact_key = %artifact_key_str,
                    revision = %revision,
                    operation_id = %op_id_str,
                    error = %err,
                    "could not build hardened S3 HTTP client for post-signing publish"
                );
            }
        }
    }

    // Always run max-N retention prune (S3 when configured + Hub local retained disk always).
    let mut max_releases_by_artifact = BTreeMap::new();
    if let Some(limit) = max_releases_override {
        max_releases_by_artifact.insert(artifact_key_str.clone(), limit.max(1));
    }
    let report = run_prune_with_config(
        storage_cfg.as_ref(),
        http_opt.as_ref(),
        &PruneOptions {
            local_storage_root: Some(storage_root),
            artifact_keys: Some(vec![artifact_key.clone()]),
            newly_published: Some((artifact_key, revision.to_owned())),
            max_releases_by_artifact,
            ..PruneOptions::default()
        },
    )
    .await;

    let pruned_s3_revisions: usize = report
        .artifacts
        .iter()
        .map(|a| a.pruned_s3_revisions.len())
        .sum();
    if !report.errors.is_empty() {
        tracing::warn!(
            artifact_key = %artifact_key_str,
            revision = %revision,
            pruned_s3_revisions,
            pruned_local_dirs = report.pruned_local_dirs.len(),
            errors = ?report.errors,
            "post-signing release retention prune completed with non-fatal warnings"
        );
        record_sync_audit(
            &artifact_key_str,
            revision,
            signing_operation_id,
            "failed",
            Some("release_storage.prune_partial"),
            report.errors.first().map(String::as_str),
            json!({
                "stage": "prune",
                "s3_configured": report.s3_configured,
                "pruned_s3_revisions": pruned_s3_revisions,
                "pruned_local_dirs": report.pruned_local_dirs.len(),
                "error_count": report.errors.len(),
            }),
        )
        .await;
    } else if pruned_s3_revisions > 0 || !report.pruned_local_dirs.is_empty() {
        tracing::info!(
            artifact_key = %artifact_key_str,
            revision = %revision,
            s3_configured = report.s3_configured,
            pruned_s3_revisions,
            pruned_local_dirs = report.pruned_local_dirs.len(),
            "post-signing release retention prune completed"
        );
    }
}

async fn record_sync_audit(
    artifact_key: &str,
    revision: &str,
    operation_id: Uuid,
    status: &'static str,
    error_code: Option<&str>,
    message: Option<&str>,
    properties: Value,
) {
    let target_id = format!("{artifact_key}:{revision}");
    if let Err(err) = db::activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status,
        http_status: None,
        error_code: error_code.map(str::to_owned),
        message: message.map(str::to_owned),
        caller_node: None,
        caller_ip: None,
        target_node: None,
        target_type: Some("release_artifact_storage".into()),
        target_id: Some(target_id),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties,
        created_at: Utc::now(),
    })
    .await
    {
        tracing::debug!(%err, "failed to record release storage sync audit activity");
    }
}
