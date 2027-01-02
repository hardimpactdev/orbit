use std::{
    fs::{self, File, Permissions},
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::Path as FsPath,
};

use anyhow::{Context as _, Result, ensure};
use axum::{
    body::Body,
    extract::{Path, Query, rejection::QueryRejection},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use laravel::{container::Inject, http::Request};
use orbit_hub_core::{
    api::constant_time_eq,
    bootstrap::{Agent, ResolvedAgent},
    db::{
        self,
        tools::{AGENT_PACKAGE, ORBIT_MANAGER, Release},
    },
    locks::{Key, ResourceKind},
    macos_signing::{
        RetainedDarwinAgent, SignError, error_code, hub_caller, lookup_retained_darwin_agent,
    },
    release_assets::{AssetOrigin, DARWIN_ASSET_NOT_READY, Grant, VerifiedDarwinPin},
};
use orbit_proto::server_binary::{BinaryPin, Server};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::io::ReaderStream;

use crate::{
    AppState,
    access::Caller,
    api::{ApiError, ApiResult, data},
    github::{
        GitHubError,
        release::{Binary, Download, Platform},
    },
};

const AGENT_BINARY: &str = "bin/orbit-agent";
const TARBALL_SHA256: &str = ".tarball-sha256";
const BINARY_SHA256: &str = ".binary-sha256";
const MAX_AGENT_SIZE: u64 = 256 * 1024 * 1024;

/// Resolves enrollment's agent from GitHub and caches the verified Linux binary on the Hub.
pub(crate) async fn ensure_bootstrap_agent(
    state: &AppState,
    architecture: orbit_proto::role_settings::LinuxArchitecture,
) -> Result<Option<ResolvedAgent>, String> {
    use orbit_proto::role_settings::LinuxArchitecture;
    let platform = match architecture {
        LinuxArchitecture::X86_64 => Platform::LinuxX86_64,
        LinuxArchitecture::Aarch64 => Platform::LinuxAarch64,
    };
    let Ok(service) = super::service().await else {
        return Ok(None);
    };
    let Some(commit) = release_or_local(
        service
            .source
            .latest_green_agent_for(&state.github_api, platform)
            .await,
    )?
    else {
        return Ok(None);
    };
    let _claim = state
        .locks
        .claim([Key::new(ResourceKind::BootstrapAgent, &commit)], None)
        .await
        .expect("an untimed bootstrap agent claim waits until free");
    let dir = service
        .settings
        .layout
        .root
        .join("artifacts/agent")
        .join(platform.as_str())
        .join(&commit);
    let cached = tokio::task::spawn_blocking({
        let (dir, commit) = (dir.clone(), commit.clone());
        move || cached_agent(&dir, &commit)
    })
    .await
    .map_err(|error| error.to_string())?;
    let (agent, tarball_sha256) = match cached {
        Some(cached) => cached,
        None => {
            tokio::fs::create_dir_all(dir.join("bin"))
                .await
                .map_err(|error| format!("create agent cache {}: {error}", dir.display()))?;
            let Some(download) = release_or_local(
                service
                    .source
                    .download(&state.github_api, Binary::Agent(platform), &commit, &dir)
                    .await,
            )?
            else {
                return Ok(None);
            };
            let install_commit = commit.clone();
            tokio::task::spawn_blocking(move || cache_agent(&dir, &install_commit, download))
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| format!("cache agent release {commit}: {error:#}"))?
        }
    };
    let release_url = AssetOrigin::configured()
        .map(|origin| origin.pin(&commit, platform, tarball_sha256.clone()).url);
    Ok(Some(ResolvedAgent {
        agent,
        commit: Some(commit),
        tarball_sha256: Some(tarball_sha256),
        release_url,
    }))
}

/// The build of `server` its role's owner `node` should run: the newest green build on main (found on its own since CI
/// publishes it only when it changes), its published SHA-256, and a short-lived download URL only `node` can use. The Hub
/// fetches and verifies the binary from GitHub itself when the node downloads it, so the node never holds GitHub
/// credentials. `None` when no release origin, GitHub App or published build is there: the node keeps the build it has.
pub(crate) async fn server_pin(
    github_api: &str,
    server: Server,
    node: &str,
) -> Result<Option<BinaryPin>, String> {
    let Some(origin) = AssetOrigin::configured() else {
        return Ok(None);
    };
    let Ok(service) = super::service().await else {
        return Ok(None);
    };
    let Some(commit) =
        release_or_local(service.source.latest_green_server(server, github_api).await)?
    else {
        return Ok(None);
    };
    let Some(sha256) = release_or_local(
        service
            .source
            .checksum(github_api, Binary::Server(server), &commit)
            .await,
    )?
    else {
        return Ok(None);
    };
    let url = origin
        .sign_server(server, &commit, &sha256, node)
        .map_err(|error| format!("sign {} download: {error}", server.binary()))?;
    let pin = BinaryPin {
        commit,
        sha256,
        url,
    };
    pin.validate()?;
    Ok(Some(pin))
}

/// Whether `node` holds the role of `server`, or takes it over: a relocation that moves the role's one row, as the bus's
/// does, gives its target none before the cutover.
async fn runs_server(server: Server, node: &str) -> db::Result<bool> {
    Ok(db::get_role(node, server.role()).await?.is_some()
        || (server == Server::Bus
            && db::role_relocation_running(server.role(), Some(node)).await?))
}

/// Serves the verified binary of `server` to its role's owner, whom the grant names.
async fn download_server(
    state: &AppState,
    server: Server,
    caller: &Caller,
    commit: &str,
    grant: &Grant,
) -> ApiResult<Response> {
    if grant.platform != Platform::LinuxX86_64
        || grant.node.as_deref() != Some(caller.node.as_str())
        || !runs_server(server, &caller.node).await?
    {
        return Err(forbidden());
    }
    let service = super::service().await?;
    let download = service
        .source
        .download(
            &state.github_api,
            Binary::Server(server),
            commit,
            &std::env::temp_dir(),
        )
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(missing)?;
    if !constant_time_eq(download.sha256.as_bytes(), grant.sha256.as_bytes()) {
        return Err(unavailable());
    }
    let file = download.file.into_file();
    let size = file.metadata().map_err(|_| unavailable())?.len();
    let file = tokio::fs::File::from_std(file);
    Ok((
        [
            (header::CONTENT_TYPE, "application/octet-stream".to_owned()),
            (header::CONTENT_LENGTH, size.to_string()),
            (header::CACHE_CONTROL, "private, no-store".to_owned()),
        ],
        Body::from_stream(ReaderStream::new(file)),
    )
        .into_response())
}

fn release_or_local<T>(result: Result<Option<T>, GitHubError>) -> Result<Option<T>, String> {
    match result {
        Ok(asset) => Ok(asset),
        Err(GitHubError::Missing | GitHubError::NotInstalled | GitHubError::Unavailable) => {
            Ok(None)
        }
        Err(error) if error == crate::github::release::DOWNLOAD_REFUSED => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn cached_agent(dir: &FsPath, commit: &str) -> Option<(Agent, String)> {
    let tarball_sha256 = fs::read_to_string(dir.join(TARBALL_SHA256)).ok()?;
    let binary_sha256 = fs::read_to_string(dir.join(BINARY_SHA256)).ok()?;
    let (tarball_sha256, binary_sha256) = (tarball_sha256.trim(), binary_sha256.trim());
    if !super::is_hex(tarball_sha256, 64) || !super::is_hex(binary_sha256, 64) {
        return None;
    }
    let path = dir.join(AGENT_BINARY);
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o111 == 0
        || !(1..=MAX_AGENT_SIZE).contains(&metadata.len())
    {
        return None;
    }
    let mut sha = Sha256::new();
    io::copy(&mut File::open(&path).ok()?, &mut sha).ok()?;
    let sha256 = format!("{:x}", sha.finalize());
    if sha256 != binary_sha256 {
        return None;
    }
    Some((
        Agent {
            path,
            version: commit.into(),
            size: metadata.len(),
            sha256,
        },
        tarball_sha256.into(),
    ))
}

fn cache_agent(dir: &FsPath, commit: &str, download: Download) -> Result<(Agent, String)> {
    let tarball_sha256 = download.sha256;
    let path = dir.join(AGENT_BINARY);
    let mut binary = tempfile::NamedTempFile::new_in(dir.join("bin"))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(download.file.reopen()?));
    let mut entries = archive.entries()?.raw(true);
    let mut entry = entries.next().context("missing orbit-agent in archive")??;
    ensure!(
        entry.path_bytes() == b"orbit-agent".as_slice()
            && entry.header().entry_type().is_file()
            && (1..=MAX_AGENT_SIZE).contains(&entry.size()),
        "invalid orbit-agent archive entry"
    );
    let size = io::copy(&mut entry, &mut binary)?;
    ensure!(size == entry.size(), "truncated orbit-agent archive entry");
    ensure!(
        entries.next().is_none(),
        "expected a single orbit-agent archive entry"
    );
    binary
        .as_file()
        .set_permissions(Permissions::from_mode(0o755))?;
    let mut sha = Sha256::new();
    io::copy(&mut binary.reopen()?, &mut sha)?;
    let sha256 = format!("{:x}", sha.finalize());
    binary.as_file().sync_all()?;
    // Publish the tarball digest last so an interrupted cache write is always a miss.
    match fs::remove_file(dir.join(TARBALL_SHA256)) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    binary.persist(&path)?;
    for (name, value) in [(BINARY_SHA256, &sha256), (TARBALL_SHA256, &tarball_sha256)] {
        let mut digest = tempfile::NamedTempFile::new_in(dir)?;
        writeln!(digest, "{value}")?;
        digest.as_file().sync_all()?;
        digest.persist(dir.join(name))?;
    }
    Ok((
        Agent {
            path,
            version: commit.into(),
            size,
            sha256,
        },
        tarball_sha256,
    ))
}

fn missing() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "hub.agent_asset_missing",
        "No agent build exists for this commit.",
    )
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "hub.agent_asset_unavailable",
        "The agent build could not be verified and downloaded.",
    )
}

fn forbidden() -> ApiError {
    ApiError::new(
        StatusCode::FORBIDDEN,
        "hub.agent_asset_forbidden",
        "An active WireGuard peer and a valid download grant are required.",
    )
}

fn invalid_darwin_pin(message: &'static str) -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "tool.release_invalid",
        message,
    )
}

fn darwin_not_ready(reason: &'static str, retryable: bool, message: &'static str) -> ApiError {
    ApiError::conflict(DARWIN_ASSET_NOT_READY, message).with_details(serde_json::json!({
        "platform": Platform::DarwinArm64.as_str(),
        "reason": reason,
        "retryable": retryable,
    }))
}

fn darwin_lookup_error(error: SignError) -> ApiError {
    match error {
        SignError::InProgress { .. } => darwin_not_ready(
            "in_progress",
            true,
            "A macOS agent signing operation for this commit is still in progress.",
        ),
        SignError::BinaryArtifactNotRetained { .. }
        | SignError::ArtifactNotRetained { .. }
        | SignError::ChromiumArtifactNotRetained { .. } => darwin_not_ready(
            "not_retained",
            false,
            "The signed macOS agent build for this commit was not retained.",
        ),
        SignError::TransferFailed {
            code:
                error_code::OUTPUT_UNAVAILABLE | error_code::OUTPUT_MISMATCH | error_code::BAD_RECEIPT,
            ..
        }
        | SignError::IdempotencyConflict(_)
        | SignError::ArchiveInvalid(_) => darwin_not_ready(
            "corrupt",
            false,
            "The retained signed macOS agent build for this commit failed verification.",
        ),
        SignError::ValidationFailed(_) => missing(),
        SignError::Forbidden { .. }
        | SignError::PolicyViolation(_)
        | SignError::NodeUnavailable { .. }
        | SignError::Busy(_)
        | SignError::InputDigestMismatch { .. }
        | SignError::TimedOut(_)
        | SignError::TransferFailed { .. }
        | SignError::OperationFailed { .. }
        | SignError::Internal(_) => unavailable(),
    }
}

async fn load_verified_darwin_agent(
    state: &AppState,
    database_path: &FsPath,
    commit: &str,
) -> ApiResult<RetainedDarwinAgent> {
    let caller = hub_caller(state).await.map_err(darwin_lookup_error)?;
    let storage_root = super::macos_signing::auto::retention_storage_root(database_path)
        .map_err(darwin_lookup_error)?;
    lookup_retained_darwin_agent(state, &caller, commit, &storage_root)
        .await
        .map_err(darwin_lookup_error)?
        .ok_or_else(|| {
            darwin_not_ready(
                "missing",
                true,
                "No verified retained signed macOS agent build is ready for this commit.",
            )
        })
}

async fn resolve_darwin_pin(
    state: &AppState,
    database_path: &FsPath,
    commit: &str,
    origin: &AssetOrigin,
) -> ApiResult<VerifiedDarwinPin> {
    let retained = load_verified_darwin_agent(state, database_path, commit).await?;
    let release = origin.pin_with_source(
        commit,
        Platform::DarwinArm64,
        retained.archive_sha256().as_str().to_owned(),
        retained.release_source(),
    );
    Ok(VerifiedDarwinPin {
        commit: commit.to_owned(),
        release,
        archive_bytes: retained.archive_bytes(),
        binary_sha256: retained.binary_sha256().as_str().to_owned(),
        binary_bytes: retained.binary_bytes(),
    })
}

/// Validates a macOS `agent` Tool pin strictly against a verified, durably retained signed Darwin
/// Orbit Agent archive.
pub(crate) async fn verify_darwin_pin(
    state: &AppState,
    desired_version: &str,
    release: &Release,
) -> ApiResult<VerifiedDarwinPin> {
    let origin = release_origin()?;
    let service = super::service().await?;
    let mut verified = resolve_darwin_pin(
        state,
        service.settings.database_path(),
        desired_version,
        &origin,
    )
    .await?;
    if origin.current_pin(release).url != verified.release.url
        || release.source != verified.release.source
        || release.unit != verified.release.unit
        || !constant_time_eq(
            release.sha256.as_bytes(),
            verified.release.sha256.as_bytes(),
        )
    {
        return Err(invalid_darwin_pin(
            "macOS agent pin does not match the verified retained signed archive",
        ));
    }
    if let Some(manifest) = release.manifest.as_deref()
        && (manifest.component != orbit_proto::AGENT_COMPONENT
            || manifest.platform != Platform::DarwinArm64.as_str()
            || !manifest.binary_sha256.as_deref().is_some_and(|binary| {
                constant_time_eq(binary.as_bytes(), verified.binary_sha256.as_bytes())
            }))
    {
        return Err(invalid_darwin_pin(
            "macOS agent pin manifest identity does not match the verified retained signed executable",
        ));
    }
    // The identity now verifies against the retained executable, so the verified pin carries it.
    verified.release.manifest.clone_from(&release.manifest);
    Ok(verified)
}

/// Proves that `running_commit` on macOS `node` equals
/// [`super::macos_signing::auto::DARWIN_APP_BUNDLE_CAPABLE_COMMIT`] or is a proven descendant on
/// protected `refs/heads/main` before delivering an `Orbit Agent.app` `.zip` bundle.
pub(crate) async fn verify_darwin_app_bundle_capable(
    state: &AppState,
    node: &str,
    running_commit: &str,
) -> ApiResult<()> {
    let required = super::macos_signing::auto::DARWIN_APP_BUNDLE_CAPABLE_COMMIT;
    if !super::is_hex(running_commit, 40)
        || running_commit == super::macos_signing::auto::TRUSTED_BASELINE_SIGNER_COMMIT
    {
        return Err(ApiError::conflict(
            "tool.darwin_app_bundle_unsupported",
            format!(
                "Refusing to deliver Orbit Agent.app (.zip) to macOS node {node:?}: running orbit-agent commit {running_commit:?} predates app-bundle support ({required}). Upgrade {node:?} to a legacy .tar.gz build at or after {required} first."
            ),
        ));
    }
    if running_commit == required {
        return Ok(());
    }
    let service = super::service().await?;
    match service
        .source
        .is_same_or_descendant_on_main(&state.github_api, running_commit, required)
        .await
    {
        Ok(true) => Ok(()),
        Ok(false) => Err(ApiError::conflict(
            "tool.darwin_app_bundle_unsupported",
            format!(
                "Refusing to deliver Orbit Agent.app (.zip) to macOS node {node:?}: currently running orbit-agent commit {running_commit} predates app-bundle support ({required}) on refs/heads/main. Upgrade {node:?} to a legacy .tar.gz build at or after {required} first."
            ),
        )),
        Err(err) => Err(ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "tool.darwin_app_bundle_check_unavailable",
            format!(
                "Could not verify whether macOS node {node:?} running commit {running_commit} descends from {required} on refs/heads/main: {err}"
            ),
        )),
    }
}

#[derive(Serialize)]
struct Pin {
    desired_version: String,
    release: crate::db::tools::Release,
}

#[derive(Deserialize)]
pub(crate) struct PlatformQuery {
    platform: Option<String>,
}

/// Reads the optional `platform` query parameter. Linux `x86_64` is the default.
fn platform(query: &Result<Query<PlatformQuery>, QueryRejection>) -> ApiResult<Platform> {
    let invalid = || {
        ApiError::validation(
            "platform",
            "The platform must be linux-x86_64, linux-aarch64 or darwin-arm64.",
        )
    };
    match query {
        Ok(Query(PlatformQuery { platform: None })) => Ok(Platform::default()),
        Ok(Query(PlatformQuery {
            platform: Some(value),
        })) => Platform::parse(value).ok_or_else(invalid),
        Err(_) => Err(invalid()),
    }
}

/// Supplies the durable Tool pin. Each Tool order receives its own signed URL.
pub(crate) async fn pin(
    state: Inject<AppState>,
    Path(commit): Path<String>,
    query: Result<Query<PlatformQuery>, QueryRejection>,
) -> ApiResult {
    let platform = platform(&query)?;
    if !super::is_hex(&commit, 40) {
        return Err(missing());
    }
    let origin = release_origin()?;
    let service = super::service().await?;
    let release = match platform {
        Platform::LinuxX86_64 | Platform::LinuxAarch64 => {
            let digest = service
                .source
                .checksum(&state.github_api, Binary::Agent(platform), &commit)
                .await
                .map_err(|_| unavailable())?
                .ok_or_else(missing)?;
            origin.pin(&commit, platform, digest)
        }
        Platform::DarwinArm64 => {
            resolve_darwin_pin(&state, service.settings.database_path(), &commit, &origin)
                .await?
                .release
        }
    };
    Ok(data(Pin {
        release,
        desired_version: commit,
    }))
}

fn release_origin() -> ApiResult<AssetOrigin> {
    AssetOrigin::configured().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "hub.agent_assets_disabled",
            "The Hub has no HTTPS release origin.",
        )
    })
}

/// Verifies the published tarball before an automated rollout writes any Tool pins.
/// `hub.agent_asset_missing` means the commit has no Linux build for `platform`;
/// `hub.agent_asset_not_ready` means no verified retained signed Darwin build is ready.
pub(super) async fn rollout_pin(
    source: &crate::github::release::Settings,
    api: &str,
    commit: &str,
    platform: Platform,
) -> ApiResult<crate::db::tools::Release> {
    let origin = release_origin()?;
    match platform {
        Platform::LinuxX86_64 | Platform::LinuxAarch64 => {
            let asset = source
                .download(api, Binary::Agent(platform), commit, &std::env::temp_dir())
                .await
                .map_err(|_| unavailable())?
                .ok_or_else(missing)?;
            Ok(origin.pin(commit, platform, asset.sha256))
        }
        Platform::DarwinArm64 => {
            if !super::is_hex(commit, 40) {
                return Err(missing());
            }
            let state = laravel::container::resolve::<AppState>().await?;
            let service = super::service().await?;
            Ok(
                resolve_darwin_pin(&state, service.settings.database_path(), commit, &origin)
                    .await?
                    .release,
            )
        }
    }
}

pub(crate) async fn download(
    state: Inject<AppState>,
    Path(commit): Path<String>,
    query: Result<Query<PlatformQuery>, QueryRejection>,
    grant: Result<Query<Grant>, QueryRejection>,
    request: Request,
) -> ApiResult<Response> {
    platform(&query)?;
    let Some(caller) = request.extension::<Caller>() else {
        return Err(forbidden());
    };
    let Ok(Query(grant)) = grant else {
        return Err(forbidden());
    };
    if !grant.valid_for_caller(&commit, &caller.node) {
        return Err(forbidden());
    }
    if let Some(server) = grant.binary.server() {
        return download_server(&state, server, caller, &commit, &grant).await;
    }
    let service = super::service().await?;
    match grant.platform {
        Platform::LinuxX86_64 | Platform::LinuxAarch64 => {
            let node = db::get_node(&caller.node).await?.ok_or_else(forbidden)?;
            if Platform::for_node(&node) != Some(grant.platform) {
                return Err(forbidden());
            }
            let download = service
                .source
                .download(
                    &state.github_api,
                    Binary::Agent(grant.platform),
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
        Platform::DarwinArm64 => {
            let node = db::get_node(&caller.node).await?.ok_or_else(forbidden)?;
            if !node.agent || node.platform != "macos" {
                return Err(forbidden());
            }
            let origin = release_origin()?;
            let expected_legacy_pin =
                origin.pin(&commit, Platform::DarwinArm64, grant.sha256.clone());
            let expected_bundle_pin = origin.pin_with_source(
                &commit,
                Platform::DarwinArm64,
                grant.sha256.clone(),
                orbit_hub_core::release_assets::DARWIN_APP_BUNDLE_SOURCE,
            );
            let tool = db::tools::find(&caller.node, ORBIT_MANAGER, AGENT_PACKAGE)
                .await?
                .ok_or_else(forbidden)?;
            if tool.desired_version.as_deref() != Some(commit.as_str())
                || (tool.release.as_ref() != Some(&expected_legacy_pin)
                    && tool.release.as_ref() != Some(&expected_bundle_pin))
            {
                return Err(forbidden());
            }
            let retained =
                load_verified_darwin_agent(&state, service.settings.database_path(), &commit)
                    .await?;
            let expected_pin = origin.pin_with_source(
                &commit,
                Platform::DarwinArm64,
                grant.sha256.clone(),
                retained.release_source(),
            );
            if tool.release.as_ref() != Some(&expected_pin) {
                return Err(forbidden());
            }
            if !constant_time_eq(
                retained.archive_sha256().as_str().as_bytes(),
                grant.sha256.as_bytes(),
            ) {
                return Err(darwin_not_ready(
                    "digest_mismatch",
                    false,
                    "The download grant digest does not match the verified retained signed macOS agent archive.",
                ));
            }
            let content_type = retained.content_type();
            let size = retained.archive_bytes();
            let bytes = retained.into_archive();
            Ok((
                [
                    (header::CONTENT_TYPE, content_type.to_owned()),
                    (header::CONTENT_LENGTH, size.to_string()),
                    (header::CACHE_CONTROL, "private, no-store".to_owned()),
                ],
                Body::from(bytes),
            )
                .into_response())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tests::{HubRequests as _, SERVING_IP, record_serving};
    use laravel::Application;
    use orbit_hub_core::macos_signing::APPROVED_REPOSITORY;

    fn tarball(entries: &[(&str, tar::EntryType)]) -> Download {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let gzip = flate2::write::GzEncoder::new(&mut file, flate2::Compression::fast());
        let mut archive = tar::Builder::new(gzip);
        for &(name, kind) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(kind);
            header.set_mode(0o644);
            let contents = if kind.is_file() {
                b"agent binary".as_slice()
            } else {
                b""
            };
            header.set_size(contents.len() as u64);
            if kind.is_symlink() {
                header.set_link_name("elsewhere").unwrap();
            }
            archive.append_data(&mut header, name, contents).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        let sha256 = format!("{:x}", Sha256::digest(fs::read(file.path()).unwrap()));
        Download { file, sha256 }
    }

    #[test]
    fn verified_tarball_is_extracted_and_reused_until_binary_changes() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("bin")).unwrap();
        let commit = "a".repeat(40);
        let download = tarball(&[("orbit-agent", tar::EntryType::Regular)]);
        let expected = download.sha256.clone();
        let (installed, digest) = cache_agent(dir.path(), &commit, download).unwrap();
        assert_eq!(digest, expected);
        assert_eq!(fs::read(&installed.path).unwrap(), b"agent binary");
        assert_eq!(
            fs::metadata(&installed.path).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let (cached, cached_digest) = cached_agent(dir.path(), &commit).unwrap();
        assert_eq!(cached.version, commit);
        assert_eq!(cached.sha256, installed.sha256);
        assert_eq!(cached_digest, expected);
        fs::write(&cached.path, b"wrong binary").unwrap();
        assert!(cached_agent(dir.path(), &commit).is_none());
    }

    #[test]
    fn cache_refuses_an_unexpected_path_link_or_second_entry() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("bin")).unwrap();
        let regular = tar::EntryType::Regular;
        for entries in [
            vec![("subdir/orbit-agent", regular)],
            vec![("orbit-agent", tar::EntryType::Symlink)],
            vec![("orbit-agent", regular), ("extra", regular)],
        ] {
            assert!(cache_agent(dir.path(), &"a".repeat(40), tarball(&entries)).is_err());
            assert!(!dir.path().join(AGENT_BINARY).exists());
            assert!(!dir.path().join(TARBALL_SHA256).exists());
        }
    }

    #[test]
    fn a_refused_or_unreachable_release_leaves_the_local_build_and_a_bad_one_is_an_error() {
        for error in [
            crate::github::release::DOWNLOAD_REFUSED,
            GitHubError::Unavailable,
        ] {
            assert_eq!(release_or_local::<()>(Err(error)), Ok(None));
        }
        let bad = GitHubError::Invalid("release asset checksum");
        assert_eq!(release_or_local::<()>(Err(bad)), Err(bad.to_string()));
    }

    fn testing() -> Application {
        crate::app::testing_builder(|_| {})
            .with_config(|config, _| {
                config.set(AssetOrigin::parse("https://hub.orbit").unwrap());
            })
            .create()
    }

    #[laravel::test(app = testing)]
    async fn private_release_download_requires_a_wireguard_peer_and_fresh_grant(app: Application) {
        record_serving().await;
        let origin = AssetOrigin::configured().unwrap();
        let pin = origin.pin(&"a".repeat(40), Platform::LinuxX86_64, "b".repeat(64));
        let signed = orbit_hub_core::release_assets::for_order(&pin, "prod1").unwrap();
        let path = |url: &str| url.strip_prefix("https://hub.orbit").unwrap().to_owned();

        app.get(path(&pin.url))
            .await
            .assert_status(StatusCode::FORBIDDEN)
            .assert_json_path("error.code", "hub.agent_asset_forbidden");
        app.get(path(&signed.url))
            .with_ip([192, 0, 2, 1])
            .await
            .assert_status(StatusCode::FORBIDDEN)
            .assert_json_path("error.code", "hub.agent_asset_forbidden");
        // Only a signed request from a WireGuard peer reaches release retrieval.
        app.get(path(&signed.url))
            .with_ip(SERVING_IP)
            .await
            .assert_status(StatusCode::BAD_GATEWAY);
    }

    fn grant(url: &str) -> Grant {
        let url = reqwest::Url::parse(url).unwrap();
        serde_json::from_value(serde_json::Value::Object(
            url.query_pairs()
                .map(|(key, value)| {
                    let value = match key.as_ref() {
                        "expires" => value.parse::<i64>().unwrap().into(),
                        _ => value.into_owned().into(),
                    };
                    (key.into_owned(), value)
                })
                .collect(),
        ))
        .unwrap()
    }

    #[laravel::test(app = testing)]
    async fn darwin_pins_renew_for_darwin_and_linux_pins_keep_their_format(_app: Application) {
        let origin = AssetOrigin::configured().unwrap();
        let commit = "a".repeat(40);
        let base = format!("https://hub.orbit/api/v1/hub/agent-assets/{commit}/download");

        let linux = origin.pin(&commit, Platform::LinuxX86_64, "b".repeat(64));
        assert_eq!(linux.url, base);
        let signed = orbit_hub_core::release_assets::for_order(&linux, "prod1").unwrap();
        assert!(!signed.url.contains("platform="));
        assert!(!signed.url.contains("node="));
        let linux_grant = grant(&signed.url);
        assert_eq!(linux_grant.platform, Platform::LinuxX86_64);
        assert_eq!(linux_grant.node, None);
        assert!(linux_grant.valid_for_caller(&commit, "prod1"));

        let darwin = origin.pin(&commit, Platform::DarwinArm64, "b".repeat(64));
        assert_eq!(darwin.url, format!("{base}?platform=darwin-arm64"));
        // Renewing a stored macOS pin twice still signs for the macOS build and binds the node.
        for _ in 0..2 {
            let signed = orbit_hub_core::release_assets::for_order(&darwin, "nick").unwrap();
            assert!(
                signed
                    .url
                    .starts_with(&format!("{base}?platform=darwin-arm64&node=nick&"))
            );
            let grant = grant(&signed.url);
            assert_eq!(grant.platform, Platform::DarwinArm64);
            assert_eq!(grant.node.as_deref(), Some("nick"));
            assert!(grant.valid_for_caller(&commit, "nick"));
            assert!(!grant.valid_for_caller(&commit, "mini"));
        }
    }

    #[laravel::test(app = testing)]
    async fn download_refuses_a_grant_for_another_platform_node_or_digest(app: Application) {
        record_serving().await;
        let nick_ip: [u8; 4] = [10, 44, 0, 31];
        let mini_ip: [u8; 4] = [10, 44, 0, 20];
        db::access::insert_operator_node("nick", "10.44.0.31", "macos", chrono::Utc::now())
            .await
            .unwrap();
        db::enable_node_agent("nick", "UNICKKEY").await.unwrap();
        db::access::insert_operator_node("mini", "10.44.0.20", "macos", chrono::Utc::now())
            .await
            .unwrap();
        db::enable_node_agent("mini", "UMINIKEY").await.unwrap();

        let origin = AssetOrigin::configured().unwrap();
        let commit = "a".repeat(40);
        let pin = origin.pin(&commit, Platform::DarwinArm64, "b".repeat(64));
        let tool = db::tools::find("nick", ORBIT_MANAGER, AGENT_PACKAGE)
            .await
            .unwrap()
            .unwrap();
        db::tools::set_intent(
            tool.id,
            Some(&commit),
            None,
            Some(&pin),
            "updating",
            chrono::Utc::now(),
        )
        .await
        .unwrap();

        let path = |url: &str| url.strip_prefix("https://hub.orbit").unwrap().to_owned();
        let darwin = orbit_hub_core::release_assets::for_order(&pin, "nick").unwrap();
        let linux = orbit_hub_core::release_assets::for_order(
            &origin.pin(&commit, Platform::LinuxX86_64, "b".repeat(64)),
            "prod1",
        )
        .unwrap();
        let forged = [
            darwin.url.replace("platform=darwin-arm64&", ""),
            darwin
                .url
                .replace("platform=darwin-arm64", "platform=linux-x86_64"),
            darwin.url.replace("node=nick&", ""),
            darwin.url.replace("node=nick", "node=mini"),
            linux.url.replace("?", "?platform=darwin-arm64&"),
            darwin.url.replace(&"b".repeat(64), &"c".repeat(64)),
            darwin.url.replace(&commit, &"d".repeat(40)),
        ];
        for url in forged {
            app.get(path(&url))
                .with_ip(nick_ip)
                .await
                .assert_status(StatusCode::FORBIDDEN)
                .assert_json_path("error.code", "hub.agent_asset_forbidden");
        }
        // Another WireGuard peer cannot use nick's node-bound grant.
        for wrong_peer in [mini_ip, [10, 44, 0, 1]] {
            app.get(path(&darwin.url))
                .with_ip(wrong_peer)
                .await
                .assert_status(StatusCode::FORBIDDEN)
                .assert_json_path("error.code", "hub.agent_asset_forbidden");
        }
        // A valid node-bound macOS grant reaches retained signed lookup and fails closed when missing.
        app.get(path(&darwin.url))
            .with_ip(nick_ip)
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", DARWIN_ASSET_NOT_READY)
            .assert_json_path("error.details.reason", "missing")
            .assert_json_path("error.details.retryable", true);
    }

    const COMMIT_SIGNED: &str = "1111111111111111111111111111111111111111";
    const COMMIT_UNSIGNED: &str = "2222222222222222222222222222222222222222";
    const COMMIT_EPHEMERAL: &str = "3333333333333333333333333333333333333333";
    const NICK_IP: [u8; 4] = [10, 44, 0, 31];
    const MINI_IP: [u8; 4] = [10, 44, 0, 20];

    fn gzip_tar(entry_name: &str, contents: &[u8]) -> Vec<u8> {
        let mut buf = Vec::new();
        {
            let gzip = flate2::write::GzEncoder::new(&mut buf, flate2::Compression::fast());
            let mut archive = tar::Builder::new(gzip);
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o755);
            header.set_size(contents.len() as u64);
            archive
                .append_data(&mut header, entry_name, contents)
                .unwrap();
            archive.into_inner().unwrap().finish().unwrap();
        }
        buf
    }

    fn sha256_hex(bytes: &[u8]) -> orbit_proto::macos_signing::Sha256Hex {
        orbit_proto::macos_signing::Sha256Hex::parse(&format!("{:x}", Sha256::digest(bytes)))
            .expect("valid sha256")
    }

    fn testing_with_retained_store() -> Application {
        use std::sync::Arc;

        #[expect(
            dead_code,
            reason = "owns the per-test temporary directory until the Application drops"
        )]
        #[derive(Clone)]
        struct TempRootGuard(Arc<tempfile::TempDir>);

        let temp = Arc::new(tempfile::tempdir().expect("tempdir for retained signing store"));
        let db_path = temp.path().join("orbit.db");
        let db_str = db_path.to_string_lossy().into_owned();
        let guard = TempRootGuard(Arc::clone(&temp));

        crate::app::testing_builder(|_| {})
            .with_config(move |config, _| {
                config.set(AssetOrigin::parse("https://hub.orbit").unwrap());
                config.set(guard.clone());
            })
            .with_services(move |services| {
                let db_str = db_str.clone();
                services.singleton(move |_| {
                    let db_str = db_str.clone();
                    async move {
                        Ok(crate::hub_release::Service {
                            settings: crate::hub_release::Settings::from_config(
                                &db_str,
                                "127.0.0.1:8080",
                                3,
                            )
                            .expect("valid test release settings"),
                            source: crate::github::release::Settings::new(
                                crate::github::release::DEFAULT_REPOSITORY,
                                crate::github::release::DEFAULT_CHECK.into(),
                            )
                            .expect("valid test release source"),
                            wake: Default::default(),
                        })
                    }
                });
            })
            .create()
    }

    async fn setup_signing_and_macos_nodes(
        app: &Application,
        signed_tar: Vec<u8>,
        signed_bin: Vec<u8>,
    ) -> (AppState, std::path::PathBuf) {
        use std::sync::{Arc, Mutex};

        use crate::bus::{Bus, fake::Agent};
        use orbit_proto::macos_signing::{
            BinarySignOrder, BinarySignReceipt, MACOS_APP_SIGN_CAPABILITY, OutputObjectRef,
        };
        use orbit_proto::state::KnownRoles;
        use orbit_proto::{action, object};

        const SIGNING_HOST: &str = "signer-mac";
        const TRUSTED_TEAM_ID: &str = "TEAMID1234";

        let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
        let slot_cb = Arc::clone(&slot);
        let agent = Agent::new_with_node(move |node, kind, params| {
            assert_eq!(kind, action::MACOS_APP_SIGN);
            assert_eq!(node, SIGNING_HOST);
            let order: BinarySignOrder =
                serde_json::from_value(params.clone()).expect("valid BinarySignOrder");
            order.validate().expect("order validates");
            let agent = slot_cb.lock().unwrap().clone().unwrap();
            let out_bucket = object::out_bucket(orbit_proto::DEFAULT_SUBJECT_PREFIX, node);
            agent.put_object(
                &out_bucket,
                order.output_object.as_str(),
                signed_tar.clone(),
            );
            let binary_name = order
                .binary
                .as_builtin()
                .expect("builtin binary")
                .binary_name()
                .to_owned();
            let receipt = BinarySignReceipt {
                binary: order.binary,
                binary_name,
                identifier: order.expected_identifier,
                team_id: TRUSTED_TEAM_ID.into(),
                source_commit: order.source_commit,
                sha256: sha256_hex(&signed_tar),
                bytes: signed_tar.len() as u64,
                binary_sha256: sha256_hex(&signed_bin),
                binary_bytes: signed_bin.len() as u64,
                output: OutputObjectRef {
                    bucket: out_bucket,
                    object: order.output_object,
                },
            };
            Ok(serde_json::to_value(receipt).unwrap())
        });
        *slot.lock().unwrap() = Some(Arc::clone(&agent));

        record_serving().await;
        db::access::insert_operator_node("nick", "10.44.0.31", "macos", chrono::Utc::now())
            .await
            .unwrap();
        db::enable_node_agent("nick", "UNICKKEY").await.unwrap();
        db::access::insert_operator_node(SIGNING_HOST, "10.44.0.20", "macos", chrono::Utc::now())
            .await
            .unwrap();
        db::enable_node_agent(SIGNING_HOST, "UMINIKEY")
            .await
            .unwrap();
        db::record_seal_key(SIGNING_HOST, &agent.seal_key(SIGNING_HOST))
            .await
            .unwrap();
        // The fake agent names its buckets by the node's name, as an agent from before the identities does.
        db::node_wire::test_legacy(SIGNING_HOST, None).await;
        crate::presence::test_heartbeat(SIGNING_HOST, chrono::Utc::now())
            .await
            .unwrap();

        let state = (*crate::api::tests::state(app).await).clone();
        let mut signing_state = state;
        signing_state.bus = Arc::new(
            Bus::new(signing_state.nats.clone(), &signing_state.subject_prefix).with_agent(agent),
        );
        signing_state.node_states.record_known_roles(
            SIGNING_HOST,
            KnownRoles {
                known_roles: None,
                capabilities: vec![MACOS_APP_SIGN_CAPABILITY.into()],
                apple_signing_team_id: Some(TRUSTED_TEAM_ID.into()),
                apple_signing_targets: Vec::new(),
                app_install_targets: Vec::new(),
                ios_delivery_targets: Default::default(),
            },
        );
        let service = crate::hub_release::service().await.unwrap();
        let store = crate::hub_release::macos_signing::auto::retention_storage_root(
            service.settings.database_path(),
        )
        .unwrap();
        (signing_state, store)
    }

    async fn sign_retained_agent(
        signing_state: &AppState,
        commit: &str,
        unsigned_tar: &[u8],
        store: &FsPath,
        key: &str,
    ) -> orbit_hub_core::macos_signing::RetainedSignedArtifact {
        use orbit_hub_core::macos_signing::{
            ApprovedArtifact, ApprovedBinaryRelease, BinaryTarget, SignArtifactRequest,
            sign_artifact_retained_bytes,
        };

        let caller = hub_caller(signing_state).await.unwrap();
        let req = SignArtifactRequest::new(
            ApprovedArtifact::Binary(
                ApprovedBinaryRelease::new(
                    BinaryTarget::DarwinAgent,
                    APPROVED_REPOSITORY,
                    commit,
                    sha256_hex(unsigned_tar),
                )
                .unwrap(),
            ),
            key,
        )
        .unwrap();
        sign_artifact_retained_bytes(signing_state, &caller, req, unsigned_tar, store)
            .await
            .unwrap()
    }

    async fn start_fake_github(linux_tar: Vec<u8>, unsigned_darwin_tar: Vec<u8>) -> String {
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
        use serde_json::json;

        store_app(TEST_KEY).await;
        let linux_sha = format!("{:x}", Sha256::digest(&linux_tar));
        let darwin_sha = format!("{:x}", Sha256::digest(&unsigned_darwin_tar));
        let linux_len = linux_tar.len();
        let darwin_len = unsigned_darwin_tar.len();

        let routes = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/installation",
                get(async || Json(json!({"id": 5}))),
            )
            .route(
                "/app/installations/5/access_tokens",
                post(async || {
                    Json(json!({
                        "token": "fixture",
                        "permissions": {"contents": "read"},
                        "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339()
                    }))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/tags/builds-main",
                get(async || Json(json!({"id": 1}))),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/1/assets",
                get(move || async move {
                    let linux_name = format!("orbit-agent-{COMMIT_SIGNED}-linux-x86_64.tar.gz");
                    let darwin_signed_commit =
                        format!("orbit-agent-{COMMIT_SIGNED}-darwin-arm64.tar.gz");
                    let darwin_unsigned_commit =
                        format!("orbit-agent-{COMMIT_UNSIGNED}-darwin-arm64.tar.gz");
                    Json(vec![
                        json!({"id": 1, "name": linux_name, "size": linux_len, "state": "uploaded"}),
                        json!({"id": 2, "name": format!("{linux_name}.sha256"), "size": 140, "state": "uploaded"}),
                        json!({"id": 3, "name": darwin_signed_commit, "size": darwin_len, "state": "uploaded"}),
                        json!({"id": 4, "name": format!("{darwin_signed_commit}.sha256"), "size": 140, "state": "uploaded"}),
                        json!({"id": 5, "name": darwin_unsigned_commit, "size": darwin_len, "state": "uploaded"}),
                        json!({"id": 6, "name": format!("{darwin_unsigned_commit}.sha256"), "size": 140, "state": "uploaded"}),
                    ])
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/1",
                get({
                    let linux_tar = linux_tar.clone();
                    move || {
                        let bytes = linux_tar.clone();
                        async move { bytes }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/2",
                get({
                    let linux_sha = linux_sha.clone();
                    move || {
                        let line = format!(
                            "{linux_sha}  orbit-agent-{COMMIT_SIGNED}-linux-x86_64.tar.gz\n"
                        );
                        async move { line }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/3",
                get({
                    let unsigned_darwin_tar = unsigned_darwin_tar.clone();
                    move || {
                        let bytes = unsigned_darwin_tar.clone();
                        async move { bytes }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/4",
                get({
                    let darwin_sha = darwin_sha.clone();
                    move || {
                        let line = format!(
                            "{darwin_sha}  orbit-agent-{COMMIT_SIGNED}-darwin-arm64.tar.gz\n"
                        );
                        async move { line }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/5",
                get(move || {
                    let bytes = unsigned_darwin_tar.clone();
                    async move { bytes }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/6",
                get(move || {
                    let line = format!(
                        "{darwin_sha}  orbit-agent-{COMMIT_UNSIGNED}-darwin-arm64.tar.gz\n"
                    );
                    async move { line }
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        format!("http://{addr}")
    }

    #[laravel::test(app = testing_with_retained_store)]
    async fn retained_signing_pins_verify_only_with_the_retained_signed_executable(
        app: Application,
    ) {
        let unsigned_darwin_tar = gzip_tar("orbit-agent", b"unsigned-darwin-binary");
        let signed_bin = b"signed-darwin-developer-id-binary".to_vec();
        let signed_tar = gzip_tar("orbit-agent", &signed_bin);
        let signed_archive_sha = format!("{:x}", Sha256::digest(&signed_tar));
        let signed_bin_sha = format!("{:x}", Sha256::digest(&signed_bin));
        let unsigned_darwin_sha = format!("{:x}", Sha256::digest(&unsigned_darwin_tar));

        let (signing_state, store) =
            setup_signing_and_macos_nodes(&app, signed_tar, signed_bin).await;
        sign_retained_agent(
            &signing_state,
            COMMIT_SIGNED,
            &unsigned_darwin_tar,
            &store,
            "retain-signed-provenance",
        )
        .await;
        let caller = hub_caller(&signing_state).await.unwrap();
        let retained = lookup_retained_darwin_agent(&signing_state, &caller, COMMIT_SIGNED, &store)
            .await
            .unwrap()
            .unwrap();

        assert_eq!(retained.archive_sha256().as_str(), signed_archive_sha);
        assert_eq!(retained.binary_sha256().as_str(), signed_bin_sha);

        // A pin carrying a manifest identity verifies only with the retained signed executable.
        let origin = AssetOrigin::configured().unwrap();
        let mut pin = origin.pin(
            COMMIT_SIGNED,
            Platform::DarwinArm64,
            signed_archive_sha.clone(),
        );
        let identity = |component: &str, platform: &str, binary: &str| {
            Some(Box::new(db::tools::ReleaseManifest {
                component: component.into(),
                platform: platform.into(),
                binary_sha256: Some(binary.into()),
            }))
        };
        pin.manifest = identity("agent", "darwin-arm64", &signed_bin_sha);
        let verified = verify_darwin_pin(&signing_state, COMMIT_SIGNED, &pin)
            .await
            .unwrap();
        assert_eq!(verified.release, pin);
        assert_eq!(verified.binary_sha256, signed_bin_sha);
        for wrong in [
            identity("agent", "darwin-arm64", &signed_archive_sha),
            identity("agent", "darwin-arm64", &unsigned_darwin_sha),
            identity("agent", "linux-x86_64", &signed_bin_sha),
            // Only the current component name verifies, whatever else of the identity is right.
            identity("unsupported-agent", "darwin-arm64", &signed_bin_sha),
            identity("conn-server", "darwin-arm64", &signed_bin_sha),
            identity("", "darwin-arm64", &signed_bin_sha),
        ] {
            pin.manifest = wrong;
            let refused = verify_darwin_pin(&signing_state, COMMIT_SIGNED, &pin)
                .await
                .unwrap_err();
            assert_eq!(refused.code, "tool.release_invalid", "{:?}", pin.manifest);
        }
    }

    #[laravel::test(app = testing_with_retained_store)]
    async fn darwin_pin_rollout_and_node_bound_download_serve_only_verified_retained_signed_bytes(
        app: Application,
    ) {
        let unsigned_darwin_tar = gzip_tar("orbit-agent", b"unsigned-darwin-binary");
        let signed_bin = b"signed-darwin-developer-id-binary".to_vec();
        let signed_tar = gzip_tar("orbit-agent", &signed_bin);
        let linux_tar = gzip_tar("orbit-agent", b"linux-agent-binary");
        let signed_archive_sha = format!("{:x}", Sha256::digest(&signed_tar));
        let signed_bin_sha = format!("{:x}", Sha256::digest(&signed_bin));
        let unsigned_darwin_sha = format!("{:x}", Sha256::digest(&unsigned_darwin_tar));
        let linux_sha = format!("{:x}", Sha256::digest(&linux_tar));
        assert_ne!(signed_archive_sha, signed_bin_sha);
        assert_ne!(signed_archive_sha, unsigned_darwin_sha);

        let (signing_state, store) =
            setup_signing_and_macos_nodes(&app, signed_tar.clone(), signed_bin).await;
        sign_retained_agent(
            &signing_state,
            COMMIT_SIGNED,
            &unsigned_darwin_tar,
            &store,
            "retain-signed-commit",
        )
        .await;
        // Take signer offline so every read proves zero re-signing.
        signing_state.presence.forget("signer-mac");

        let github_api = start_fake_github(linux_tar.clone(), unsigned_darwin_tar).await;
        let service = crate::hub_release::service().await.unwrap();
        let origin = AssetOrigin::configured().unwrap();

        // 1. Darwin pin route returns strictly the retained signed archive (not unsigned GitHub).
        let pin_resp = app
            .get(format!(
                "/api/v1/hub/agent-assets/{COMMIT_SIGNED}?platform=darwin-arm64"
            ))
            .with_ip(SERVING_IP)
            .await;
        pin_resp
            .assert_ok()
            .assert_json_path("data.desired_version", COMMIT_SIGNED)
            .assert_json_path(
                "data.release.url",
                format!(
                    "https://hub.orbit/api/v1/hub/agent-assets/{COMMIT_SIGNED}/download?platform=darwin-arm64"
                ),
            )
            .assert_json_path("data.release.sha256", signed_archive_sha.as_str())
            .assert_json_path("data.release.source", "orbit-agent");

        // 2. rollout_pin for Darwin returns the exact same verified signed Release.
        let rolled = rollout_pin(
            &service.source,
            &github_api,
            COMMIT_SIGNED,
            Platform::DarwinArm64,
        )
        .await
        .unwrap();
        assert_eq!(
            rolled,
            origin.pin(
                COMMIT_SIGNED,
                Platform::DarwinArm64,
                signed_archive_sha.clone()
            )
        );

        // 3. Admit the signed pin via tool:update on nick, mint node-bound order URL, and download.
        let nick_tool = db::tools::find("nick", ORBIT_MANAGER, AGENT_PACKAGE)
            .await
            .unwrap()
            .unwrap();
        app.post(format!("/api/v1/tools/{}/update", nick_tool.id))
            .with_ip(SERVING_IP)
            .json(serde_json::json!({
                "desired_version": COMMIT_SIGNED,
                "release": rolled,
            }))
            .await
            .assert_status(StatusCode::ACCEPTED);

        let updated_tool = db::tools::get(nick_tool.id).await.unwrap().unwrap();
        let order_input = crate::operations::tools::input(&updated_tool, false)
            .await
            .unwrap();
        let download_url = order_input["release"]["url"].as_str().unwrap();
        assert!(download_url.contains("platform=darwin-arm64"));
        assert!(download_url.contains("node=nick"));
        let download_path = download_url
            .strip_prefix("https://hub.orbit")
            .unwrap()
            .to_owned();

        async fn get_raw(
            app: &Application,
            uri: &str,
            ip: [u8; 4],
        ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
            use axum::extract::ConnectInfo;
            use std::net::{IpAddr, SocketAddr};
            use tower::ServiceExt as _;

            let mut req = axum::http::Request::builder()
                .method(axum::http::Method::GET)
                .uri(uri)
                .header(header::HOST, "hub.orbit")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::new(IpAddr::from(ip), 44321)));
            let resp = app.clone().into_router().oneshot(req).await.unwrap();
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
                .await
                .unwrap()
                .to_vec();
            (status, headers, body)
        }

        let (dl_status, dl_headers, dl_body) = get_raw(&app, &download_path, NICK_IP).await;
        assert_eq!(dl_status, StatusCode::OK);
        assert_eq!(
            dl_headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/gzip")
        );
        assert_eq!(
            dl_headers
                .get(header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some(signed_tar.len().to_string().as_str())
        );
        assert_eq!(
            dl_headers
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(dl_body, signed_tar);

        // 4. Wrong node (mini, serving), wrong commit, and wrong digest are all refused.
        app.get(&download_path)
            .with_ip(MINI_IP)
            .await
            .assert_status(StatusCode::FORBIDDEN);
        app.get(&download_path)
            .with_ip(SERVING_IP)
            .await
            .assert_status(StatusCode::FORBIDDEN);
        app.get(download_path.replace(COMMIT_SIGNED, COMMIT_UNSIGNED))
            .with_ip(NICK_IP)
            .await
            .assert_status(StatusCode::FORBIDDEN);
        app.get(download_path.replace(&signed_archive_sha, &unsigned_darwin_sha))
            .with_ip(NICK_IP)
            .await
            .assert_status(StatusCode::FORBIDDEN);

        // 5. Clearing or changing nick's stored pin causes the previously minted grant to be refused.
        db::tools::set_intent(
            nick_tool.id,
            Some(COMMIT_UNSIGNED),
            None,
            Some(&origin.pin(
                COMMIT_UNSIGNED,
                Platform::DarwinArm64,
                signed_archive_sha.clone(),
            )),
            "installed",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        app.get(&download_path)
            .with_ip(NICK_IP)
            .await
            .assert_status(StatusCode::FORBIDDEN);

        // 6. Existing Linux rollout_pin and GitHub-backed download stay unchanged.
        let linux_pin = rollout_pin(
            &service.source,
            &github_api,
            COMMIT_SIGNED,
            Platform::LinuxX86_64,
        )
        .await
        .unwrap();
        assert_eq!(
            linux_pin,
            origin.pin(COMMIT_SIGNED, Platform::LinuxX86_64, linux_sha)
        );
    }

    #[laravel::test(app = testing_with_retained_store)]
    async fn darwin_missing_unsigned_not_retained_and_corrupt_fail_closed_with_not_ready_status(
        app: Application,
    ) {
        use orbit_hub_core::macos_signing::{
            ApprovedArtifact, ApprovedBinaryRelease, BinaryTarget, SignArtifactRequest,
            sign_artifact_bytes,
        };

        let unsigned_darwin_tar = gzip_tar("orbit-agent", b"unsigned-darwin-binary");
        let signed_bin = b"signed-darwin-developer-id-binary".to_vec();
        let signed_tar = gzip_tar("orbit-agent", &signed_bin);
        let linux_tar = gzip_tar("orbit-agent", b"linux-agent-binary");
        let signed_archive_sha = format!("{:x}", Sha256::digest(&signed_tar));
        let signed_bin_sha = format!("{:x}", Sha256::digest(&signed_bin));

        let (signing_state, store) =
            setup_signing_and_macos_nodes(&app, signed_tar.clone(), signed_bin).await;
        let retained = sign_retained_agent(
            &signing_state,
            COMMIT_SIGNED,
            &unsigned_darwin_tar,
            &store,
            "retain-for-corruption-test",
        )
        .await;

        // Also run an ephemeral (non-retained) signing operation for COMMIT_EPHEMERAL.
        let caller = hub_caller(&signing_state).await.unwrap();
        let eph_req = SignArtifactRequest::new(
            ApprovedArtifact::Binary(
                ApprovedBinaryRelease::new(
                    BinaryTarget::DarwinAgent,
                    APPROVED_REPOSITORY,
                    COMMIT_EPHEMERAL,
                    sha256_hex(&unsigned_darwin_tar),
                )
                .unwrap(),
            ),
            "ephemeral-non-retained-commit",
        )
        .unwrap();
        sign_artifact_bytes(&signing_state, &caller, eph_req, &unsigned_darwin_tar)
            .await
            .unwrap();

        let github_api = start_fake_github(linux_tar, unsigned_darwin_tar).await;
        let service = crate::hub_release::service().await.unwrap();
        let origin = AssetOrigin::configured().unwrap();
        let nick_tool = db::tools::find("nick", ORBIT_MANAGER, AGENT_PACKAGE)
            .await
            .unwrap()
            .unwrap();

        // 1. Missing (even though GitHub has an unsigned Darwin build for COMMIT_UNSIGNED).
        app.get(format!(
            "/api/v1/hub/agent-assets/{COMMIT_UNSIGNED}?platform=darwin-arm64"
        ))
        .with_ip(SERVING_IP)
        .await
        .assert_status(StatusCode::CONFLICT)
        .assert_json_path("error.code", DARWIN_ASSET_NOT_READY)
        .assert_json_path("error.details.reason", "missing")
        .assert_json_path("error.details.retryable", true);
        let err = rollout_pin(
            &service.source,
            &github_api,
            COMMIT_UNSIGNED,
            Platform::DarwinArm64,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), StatusCode::CONFLICT);
        assert_eq!(err.code, DARWIN_ASSET_NOT_READY);

        // 2. Non-authoritative failed sibling alongside COMMIT_SIGNED still resolves 200 OK,
        //    whereas an active `running` sibling returns retryable `in_progress`.
        let failed_sibling = uuid::Uuid::new_v4();
        db::sql(
            "INSERT INTO operations (id, node, kind, params, status, error_code, error, created_at)
             VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, 'failed', ?5, 'codesign failed', ?6)",
        )
        .unwrap()
        .bind(failed_sibling.to_string())
        .bind("signer-mac")
        .bind(orbit_proto::action::MACOS_APP_SIGN)
        .bind(retained.signed.operation.input.to_string())
        .bind(error_code::SIGN_FAILED)
        .bind(db::ts(chrono::Utc::now()))
        .statement()
        .await
        .unwrap();
        app.get(format!(
            "/api/v1/hub/agent-assets/{COMMIT_SIGNED}?platform=darwin-arm64"
        ))
        .with_ip(SERVING_IP)
        .await
        .assert_ok()
        .assert_json_path("data.release.sha256", signed_archive_sha.as_str());
        db::sql("DELETE FROM operations WHERE id = ?1")
            .unwrap()
            .bind(failed_sibling.to_string())
            .update()
            .await
            .unwrap();

        let running_sibling = uuid::Uuid::new_v4();
        db::sql(
            "INSERT INTO operations (id, node, kind, params, status, created_at)
             VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), ?3, ?4, 'running', ?5)",
        )
        .unwrap()
        .bind(running_sibling.to_string())
        .bind("signer-mac")
        .bind(orbit_proto::action::MACOS_APP_SIGN)
        .bind(retained.signed.operation.input.to_string())
        .bind(db::ts(chrono::Utc::now()))
        .statement()
        .await
        .unwrap();
        app.get(format!(
            "/api/v1/hub/agent-assets/{COMMIT_SIGNED}?platform=darwin-arm64"
        ))
        .with_ip(SERVING_IP)
        .await
        .assert_status(StatusCode::CONFLICT)
        .assert_json_path("error.code", DARWIN_ASSET_NOT_READY)
        .assert_json_path("error.details.reason", "in_progress")
        .assert_json_path("error.details.retryable", true);
        db::sql("DELETE FROM operations WHERE id = ?1")
            .unwrap()
            .bind(running_sibling.to_string())
            .update()
            .await
            .unwrap();

        // 3. Ephemeral non-retained signing fails closed with not_retained.
        app.get(format!(
            "/api/v1/hub/agent-assets/{COMMIT_EPHEMERAL}?platform=darwin-arm64"
        ))
        .with_ip(SERVING_IP)
        .await
        .assert_status(StatusCode::CONFLICT)
        .assert_json_path("error.code", DARWIN_ASSET_NOT_READY)
        .assert_json_path("error.details.reason", "not_retained")
        .assert_json_path("error.details.retryable", false);

        // 3. Validly signed grant whose digest does not match retained signed archive (e.g. binary_sha256)
        //    fails closed at download.
        let wrong_digest_pin =
            origin.pin(COMMIT_SIGNED, Platform::DarwinArm64, signed_bin_sha.clone());
        db::tools::set_intent(
            nick_tool.id,
            Some(COMMIT_SIGNED),
            None,
            Some(&wrong_digest_pin),
            "updating",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let wrong_digest_signed =
            orbit_hub_core::release_assets::for_order(&wrong_digest_pin, "nick").unwrap();
        app.get(
            wrong_digest_signed
                .url
                .strip_prefix("https://hub.orbit")
                .unwrap(),
        )
        .with_ip(NICK_IP)
        .await
        .assert_status(StatusCode::CONFLICT)
        .assert_json_path("error.code", DARWIN_ASSET_NOT_READY)
        .assert_json_path("error.details.reason", "digest_mismatch");

        // 4. Mint a valid grant for COMMIT_SIGNED, then corrupt the retained file on disk:
        //    pin, rollout_pin, tool:update, tool:converge, and download all fail closed as corrupt.
        let valid_pin = origin.pin(
            COMMIT_SIGNED,
            Platform::DarwinArm64,
            signed_archive_sha.clone(),
        );
        db::tools::set_intent(
            nick_tool.id,
            Some(COMMIT_SIGNED),
            None,
            Some(&valid_pin),
            "installed",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let valid_signed = orbit_hub_core::release_assets::for_order(&valid_pin, "nick").unwrap();
        let download_path = valid_signed
            .url
            .strip_prefix("https://hub.orbit")
            .unwrap()
            .to_owned();

        // Corrupt the retained signed archive bytes on disk.
        let mut tampered = fs::read(&retained.retained.artifact).unwrap();
        *tampered.last_mut().unwrap() ^= 0xff;
        fs::write(&retained.retained.artifact, &tampered).unwrap();

        app.get(format!(
            "/api/v1/hub/agent-assets/{COMMIT_SIGNED}?platform=darwin-arm64"
        ))
        .with_ip(SERVING_IP)
        .await
        .assert_status(StatusCode::CONFLICT)
        .assert_json_path("error.code", DARWIN_ASSET_NOT_READY)
        .assert_json_path("error.details.reason", "corrupt")
        .assert_json_path("error.details.retryable", false);

        app.get(&download_path)
            .with_ip(NICK_IP)
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", DARWIN_ASSET_NOT_READY)
            .assert_json_path("error.details.reason", "corrupt")
            .assert_json_path("error.details.retryable", false);

        app.post(format!("/api/v1/tools/{}/update", nick_tool.id))
            .with_ip(SERVING_IP)
            .json(serde_json::json!({
                "desired_version": COMMIT_SIGNED,
                "release": valid_pin,
            }))
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", DARWIN_ASSET_NOT_READY)
            .assert_json_path("error.details.reason", "corrupt");

        app.post("/api/v1/nodes/nick/tools/converge")
            .with_ip(SERVING_IP)
            .json(serde_json::json!({"tool_ids": [nick_tool.id]}))
            .await
            .assert_status(StatusCode::CONFLICT)
            .assert_json_path("error.code", DARWIN_ASSET_NOT_READY)
            .assert_json_path("error.details.reason", "corrupt");
    }

    #[laravel::test(app = testing_with_retained_store)]
    async fn darwin_manual_apply_and_converge_reject_unsupported_pins_while_preserving_reads(
        app: Application,
    ) {
        let unsigned_darwin_tar = gzip_tar("orbit-agent", b"unsigned-darwin-binary");
        let signed_bin = b"signed-darwin-developer-id-binary".to_vec();
        let signed_tar = gzip_tar("orbit-agent", &signed_bin);
        let signed_archive_sha = format!("{:x}", Sha256::digest(&signed_tar));
        let signed_bin_sha = format!("{:x}", Sha256::digest(&signed_bin));
        let unsigned_darwin_sha = format!("{:x}", Sha256::digest(&unsigned_darwin_tar));

        let (signing_state, store) =
            setup_signing_and_macos_nodes(&app, signed_tar, signed_bin).await;
        sign_retained_agent(
            &signing_state,
            COMMIT_SIGNED,
            &unsigned_darwin_tar,
            &store,
            "retain-for-manual-apply",
        )
        .await;

        let origin = AssetOrigin::configured().unwrap();
        let nick_tool = db::tools::find("nick", ORBIT_MANAGER, AGENT_PACKAGE)
            .await
            .unwrap()
            .unwrap();
        let update_uri = format!("/api/v1/tools/{}/update", nick_tool.id);

        // Unsupported direct pins fail with 422 tool.release_invalid: arbitrary URL, Linux URL,
        // non-40-char version, unsigned digest, binary digest instead of archive digest.
        for payload in [
            serde_json::json!({
                "desired_version": COMMIT_SIGNED,
                "release": {
                    "url": "https://evil.example/orbit-agent-darwin.tar.gz",
                    "sha256": signed_archive_sha,
                    "source": "orbit-agent",
                }
            }),
            serde_json::json!({
                "desired_version": COMMIT_SIGNED,
                "release": origin.pin(COMMIT_SIGNED, Platform::LinuxX86_64, signed_archive_sha.clone()),
            }),
            serde_json::json!({
                "desired_version": "v2",
                "release": origin.pin(COMMIT_SIGNED, Platform::DarwinArm64, signed_archive_sha.clone()),
            }),
            serde_json::json!({
                "desired_version": COMMIT_SIGNED,
                "release": origin.pin(COMMIT_SIGNED, Platform::DarwinArm64, unsigned_darwin_sha),
            }),
            serde_json::json!({
                "desired_version": COMMIT_SIGNED,
                "release": origin.pin(COMMIT_SIGNED, Platform::DarwinArm64, signed_bin_sha),
            }),
        ] {
            app.post(&update_uri)
                .with_ip(SERVING_IP)
                .json(payload)
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
                .assert_json_path("error.code", "tool.release_invalid");
        }

        // A pre-existing arbitrary stored pin cannot bypass empty update or converge, while
        // read-only tool inspection and non-agent macOS tools remain operable.
        let legacy = Release {
            url: "https://evil.example/legacy-unsigned.tar.gz".into(),
            sha256: signed_archive_sha,
            source: "orbit-agent".into(),
            unit: None,
            manifest: None,
        };
        db::tools::set_intent(
            nick_tool.id,
            Some(COMMIT_SIGNED),
            None,
            Some(&legacy),
            "installed",
            chrono::Utc::now(),
        )
        .await
        .unwrap();

        app.get("/api/v1/tools?node=nick")
            .with_ip(SERVING_IP)
            .await
            .assert_ok();
        app.get(format!("/api/v1/tools/{}", nick_tool.id))
            .with_ip(SERVING_IP)
            .await
            .assert_ok();
        app.post(&update_uri)
            .with_ip(SERVING_IP)
            .json(serde_json::json!({}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
            .assert_json_path("error.code", "tool.release_invalid");
        app.post("/api/v1/nodes/nick/tools/converge")
            .with_ip(SERVING_IP)
            .json(serde_json::json!({}))
            .await
            .assert_status(StatusCode::UNPROCESSABLE_ENTITY)
            .assert_json_path("error.code", "tool.release_invalid");
    }

    #[laravel::test(app = testing_with_retained_store)]
    async fn darwin_app_bundle_zip_pin_download_and_legacy_tar_gz_compat(app: Application) {
        use std::io::Write as _;
        use std::sync::{Arc, Mutex};

        use crate::bus::{Bus, fake::Agent};
        use orbit_hub_core::macos_signing::{
            ApprovedArtifact, ApprovedBinaryRelease, ApprovedRelease, BinaryTarget, ReleaseTarget,
            SignArtifactRequest, sign_artifact_retained_bytes,
        };
        use orbit_hub_core::release_assets::DARWIN_APP_BUNDLE_SOURCE;
        use orbit_proto::macos_signing::{
            AppSignReceipt, BinarySignReceipt, MACOS_APP_SIGN_CAPABILITY, OutputObjectRef,
            SignOrder,
        };
        use orbit_proto::state::KnownRoles;
        use orbit_proto::{action, object};

        const SIGNING_HOST: &str = "signer-mac";
        const TRUSTED_TEAM_ID: &str = "TEAMID1234";

        const COMMIT_ZIP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const COMMIT_LEGACY: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        let make_zip = |payload: &[u8], signed: bool| -> Vec<u8> {
            let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
            let opts = zip::write::SimpleFileOptions::default();
            writer
                .start_file("Orbit Agent.app/Contents/MacOS/orbit-agent", opts)
                .unwrap();
            writer.write_all(payload).unwrap();
            writer
                .start_file("Orbit Agent.app/Contents/Resources/Orbit.icns", opts)
                .unwrap();
            writer.write_all(b"icns\x00\x00\x00\x08").unwrap();
            if signed {
                writer
                    .start_file(
                        "Orbit Agent.app/Contents/_CodeSignature/CodeResources",
                        opts,
                    )
                    .unwrap();
                writer.write_all(b"sig").unwrap();
            }
            writer.finish().unwrap().into_inner()
        };

        let unsigned_zip = make_zip(b"unsigned-orbit-agent-app", false);
        let signed_zip_bin = b"signed-orbit-agent-app-macho".to_vec();
        let signed_zip = make_zip(&signed_zip_bin, true);
        let signed_zip_sha = format!("{:x}", Sha256::digest(&signed_zip));
        let signed_zip_bin_sha = format!("{:x}", Sha256::digest(&signed_zip_bin));

        let unsigned_tar = gzip_tar("orbit-agent", b"unsigned-legacy-darwin");
        let signed_tar_bin = b"signed-legacy-darwin-macho".to_vec();
        let signed_tar = gzip_tar("orbit-agent", &signed_tar_bin);
        let signed_tar_sha = format!("{:x}", Sha256::digest(&signed_tar));
        let signed_tar_bin_sha = format!("{:x}", Sha256::digest(&signed_tar_bin));

        let slot: Arc<Mutex<Option<Arc<Agent>>>> = Arc::new(Mutex::new(None));
        let slot_cb = Arc::clone(&slot);
        let signed_zip_cb = signed_zip.clone();
        let signed_tar_cb = signed_tar.clone();
        let signed_tar_bin_cb = signed_tar_bin.clone();
        let agent = Agent::new_with_node(move |node, kind, params| {
            assert_eq!(kind, action::MACOS_APP_SIGN);
            assert_eq!(node, SIGNING_HOST);
            let order: SignOrder = serde_json::from_value(params.clone()).unwrap();
            order.validate().unwrap();
            let agent = slot_cb.lock().unwrap().clone().unwrap();
            let out_bucket = object::out_bucket(orbit_proto::DEFAULT_SUBJECT_PREFIX, node);
            match order {
                SignOrder::App(app_order) => {
                    agent.put_object(
                        &out_bucket,
                        app_order.output_object.as_str(),
                        signed_zip_cb.clone(),
                    );
                    let receipt = AppSignReceipt {
                        bundle: app_order.bundle,
                        bundle_id: app_order.expected_bundle_id,
                        team_id: TRUSTED_TEAM_ID.into(),
                        signed_helpers: app_order.helpers,
                        signed_cef_runtime: app_order.signed_cef_runtime,
                        sha256: sha256_hex(&signed_zip_cb),
                        bytes: signed_zip_cb.len() as u64,
                        output: OutputObjectRef {
                            bucket: out_bucket,
                            object: app_order.output_object,
                        },
                    };
                    Ok(serde_json::to_value(receipt).unwrap())
                }
                SignOrder::Binary(bin_order) => {
                    agent.put_object(
                        &out_bucket,
                        bin_order.output_object.as_str(),
                        signed_tar_cb.clone(),
                    );
                    let binary_name = bin_order
                        .binary
                        .as_builtin()
                        .expect("builtin binary")
                        .binary_name()
                        .to_owned();
                    let receipt = BinarySignReceipt {
                        binary: bin_order.binary,
                        binary_name,
                        identifier: bin_order.expected_identifier,
                        team_id: TRUSTED_TEAM_ID.into(),
                        source_commit: bin_order.source_commit,
                        sha256: sha256_hex(&signed_tar_cb),
                        bytes: signed_tar_cb.len() as u64,
                        binary_sha256: sha256_hex(&signed_tar_bin_cb),
                        binary_bytes: signed_tar_bin_cb.len() as u64,
                        output: OutputObjectRef {
                            bucket: out_bucket,
                            object: bin_order.output_object,
                        },
                    };
                    Ok(serde_json::to_value(receipt).unwrap())
                }
                other => panic!("unexpected order {other:?}"),
            }
        });
        *slot.lock().unwrap() = Some(Arc::clone(&agent));

        record_serving().await;
        db::access::insert_operator_node("nick", "10.44.0.31", "macos", chrono::Utc::now())
            .await
            .unwrap();
        db::enable_node_agent("nick", "UNICKKEY").await.unwrap();
        db::access::insert_operator_node(SIGNING_HOST, "10.44.0.20", "macos", chrono::Utc::now())
            .await
            .unwrap();
        db::enable_node_agent(SIGNING_HOST, "UMINIKEY")
            .await
            .unwrap();
        db::record_seal_key(SIGNING_HOST, &agent.seal_key(SIGNING_HOST))
            .await
            .unwrap();
        // The fake agent names its buckets by the node's name, as an agent from before the identities does.
        db::node_wire::test_legacy(SIGNING_HOST, None).await;
        let mut signing_state = (*crate::api::tests::state(&app).await).clone();
        signing_state.bus = Arc::new(
            Bus::new(signing_state.nats.clone(), &signing_state.subject_prefix)
                .with_agent(Arc::clone(&agent)),
        );
        let mut beat = crate::presence::test_beat(SIGNING_HOST);
        beat.seal_key = agent.seal_key(SIGNING_HOST);
        signing_state.presence.test_put(beat, chrono::Utc::now());
        signing_state.node_states.record_known_roles(
            SIGNING_HOST,
            KnownRoles {
                known_roles: None,
                capabilities: vec![MACOS_APP_SIGN_CAPABILITY.into()],
                apple_signing_team_id: Some(TRUSTED_TEAM_ID.into()),
                apple_signing_targets: Vec::new(),
                app_install_targets: Vec::new(),
                ios_delivery_targets: Default::default(),
            },
        );
        let service = super::super::service().await.unwrap();
        let store = super::super::macos_signing::auto::retention_storage_root(
            service.settings.database_path(),
        )
        .unwrap();
        let caller = hub_caller(&signing_state).await.unwrap();

        // Retain 1) new Orbit Agent.app .zip and 2) legacy standalone .tar.gz.
        let zip_req = SignArtifactRequest::new(
            ApprovedArtifact::App(
                ApprovedRelease::new(
                    ReleaseTarget::OrbitAgent,
                    APPROVED_REPOSITORY,
                    "0.1.0",
                    COMMIT_ZIP,
                    sha256_hex(&unsigned_zip),
                )
                .unwrap(),
            ),
            "retain-orbit-agent-zip",
        )
        .unwrap();
        sign_artifact_retained_bytes(&signing_state, &caller, zip_req, &unsigned_zip, &store)
            .await
            .unwrap();

        let tar_req = SignArtifactRequest::new(
            ApprovedArtifact::Binary(
                ApprovedBinaryRelease::new(
                    BinaryTarget::DarwinAgent,
                    APPROVED_REPOSITORY,
                    COMMIT_LEGACY,
                    sha256_hex(&unsigned_tar),
                )
                .unwrap(),
            ),
            "retain-legacy-agent-tar",
        )
        .unwrap();
        sign_artifact_retained_bytes(&signing_state, &caller, tar_req, &unsigned_tar, &store)
            .await
            .unwrap();

        let origin = AssetOrigin::configured().unwrap();
        let nick_tool = db::tools::find("nick", ORBIT_MANAGER, AGENT_PACKAGE)
            .await
            .unwrap()
            .unwrap();

        // 1. New Orbit Agent.app .zip pin & download serve application/zip + DARWIN_APP_BUNDLE_SOURCE.
        let zip_pin_resp = app
            .get(format!(
                "/api/v1/hub/agent-assets/{COMMIT_ZIP}?platform=darwin-arm64"
            ))
            .with_ip(SERVING_IP)
            .await;
        zip_pin_resp.assert_ok();
        let zip_pin_json: serde_json::Value = zip_pin_resp.json();
        assert_eq!(zip_pin_json["data"]["release"]["sha256"], signed_zip_sha);
        assert_eq!(
            zip_pin_json["data"]["release"]["source"],
            DARWIN_APP_BUNDLE_SOURCE
        );
        let zip_release: Release =
            serde_json::from_value(zip_pin_json["data"]["release"].clone()).unwrap();
        let verified_zip = verify_darwin_pin(&signing_state, COMMIT_ZIP, &zip_release)
            .await
            .unwrap();
        assert!(verified_zip.is_app_bundle());
        assert_eq!(verified_zip.binary_sha256, signed_zip_bin_sha);

        db::tools::set_intent(
            nick_tool.id,
            Some(COMMIT_ZIP),
            None,
            Some(&zip_release),
            "updating",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let signed_zip_grant = origin.sign(&zip_release, "nick").unwrap();
        let zip_dl_path = signed_zip_grant
            .url
            .strip_prefix("https://hub.orbit")
            .unwrap();
        async fn get_raw(
            app: &Application,
            uri: &str,
            ip: [u8; 4],
        ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
            use axum::extract::ConnectInfo;
            use std::net::{IpAddr, SocketAddr};
            use tower::ServiceExt as _;

            let mut req = axum::http::Request::builder()
                .method(axum::http::Method::GET)
                .uri(uri)
                .header(header::HOST, "hub.orbit")
                .body(Body::empty())
                .unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::new(IpAddr::from(ip), 44321)));
            let resp = app.clone().into_router().oneshot(req).await.unwrap();
            let status = resp.status();
            let headers = resp.headers().clone();
            let body = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
                .await
                .unwrap()
                .to_vec();
            (status, headers, body)
        }

        let (zip_status, zip_headers, zip_body) = get_raw(&app, zip_dl_path, NICK_IP).await;
        assert_eq!(zip_status, StatusCode::OK);
        assert_eq!(
            zip_headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/zip")
        );
        assert_eq!(zip_body, signed_zip);

        // 2. Legacy retained .tar.gz stays backward-compatible with application/gzip + "orbit-agent".
        let tar_pin_resp = app
            .get(format!(
                "/api/v1/hub/agent-assets/{COMMIT_LEGACY}?platform=darwin-arm64"
            ))
            .with_ip(SERVING_IP)
            .await;
        tar_pin_resp.assert_ok();
        let tar_pin_json: serde_json::Value = tar_pin_resp.json();
        assert_eq!(tar_pin_json["data"]["release"]["sha256"], signed_tar_sha);
        assert_eq!(tar_pin_json["data"]["release"]["source"], AGENT_PACKAGE);
        let tar_release: Release =
            serde_json::from_value(tar_pin_json["data"]["release"].clone()).unwrap();
        let verified_tar = verify_darwin_pin(&signing_state, COMMIT_LEGACY, &tar_release)
            .await
            .unwrap();
        assert!(!verified_tar.is_app_bundle());
        assert_eq!(verified_tar.binary_sha256, signed_tar_bin_sha);

        // An update to the bundle and a rollback to the earlier retained archive both verify with their manifest entry.
        // Neither does under another component's name or with the other archive's executable.
        for (commit, release, binary, other) in [
            (
                COMMIT_ZIP,
                &zip_release,
                &signed_zip_bin_sha,
                &signed_tar_bin_sha,
            ),
            (
                COMMIT_LEGACY,
                &tar_release,
                &signed_tar_bin_sha,
                &signed_zip_bin_sha,
            ),
        ] {
            let with_manifest = |component: &str, binary: &str| Release {
                manifest: Some(Box::new(db::tools::ReleaseManifest {
                    component: component.into(),
                    platform: "darwin-arm64".into(),
                    binary_sha256: Some(binary.into()),
                })),
                ..release.clone()
            };
            let current = with_manifest("agent", binary);
            let verified = verify_darwin_pin(&signing_state, commit, &current)
                .await
                .unwrap();
            assert_eq!(verified.release, current);
            for wrong in [
                with_manifest("unsupported-agent", binary),
                with_manifest("agent", other),
            ] {
                let refused = verify_darwin_pin(&signing_state, commit, &wrong)
                    .await
                    .unwrap_err();
                assert_eq!(refused.code, "tool.release_invalid", "{:?}", wrong.manifest);
            }
        }

        db::tools::set_intent(
            nick_tool.id,
            Some(COMMIT_LEGACY),
            None,
            Some(&tar_release),
            "updating",
            chrono::Utc::now(),
        )
        .await
        .unwrap();
        let signed_tar_grant = origin.sign(&tar_release, "nick").unwrap();
        let tar_dl_path = signed_tar_grant
            .url
            .strip_prefix("https://hub.orbit")
            .unwrap();
        let (tar_status, tar_headers, tar_body) = get_raw(&app, tar_dl_path, NICK_IP).await;
        assert_eq!(tar_status, StatusCode::OK);
        assert_eq!(
            tar_headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/gzip")
        );
        assert_eq!(tar_body, signed_tar);

        // 3. DARWIN_APP_BUNDLE_CAPABLE_COMMIT gate allows exact PR A1 merge commit and blocks pre-A1 baseline.
        let capable = super::super::macos_signing::auto::DARWIN_APP_BUNDLE_CAPABLE_COMMIT;
        verify_darwin_app_bundle_capable(&signing_state, "nick", capable)
            .await
            .expect("exact DARWIN_APP_BUNDLE_CAPABLE_COMMIT must be allowed");
        let err = verify_darwin_app_bundle_capable(
            &signing_state,
            "nick",
            super::super::macos_signing::auto::TRUSTED_BASELINE_SIGNER_COMMIT,
        )
        .await
        .expect_err("pre-A1 baseline must be rejected");
        assert_eq!(err.code, "tool.darwin_app_bundle_unsupported");
        assert!(
            err.message.contains(capable),
            "error must name required commit {capable}: {}",
            err.message
        );
    }

    #[laravel::test(app = testing)]
    async fn an_unknown_platform_is_a_validation_error(app: Application) {
        record_serving().await;
        let commit = "a".repeat(40);
        for path in [
            format!("/api/v1/hub/agent-assets/{commit}?platform=windows"),
            format!("/api/v1/hub/agent-assets/{commit}/download?platform=windows"),
        ] {
            app.get(path)
                .with_ip(SERVING_IP)
                .await
                .assert_status(StatusCode::UNPROCESSABLE_ENTITY);
        }
    }

    #[laravel::test(app = testing_with_retained_store)]
    async fn linux_aarch64_pin_rollout_and_download_enforce_node_architecture(app: Application) {
        use axum::{
            Json, Router,
            response::IntoResponse as _,
            routing::{get, post},
        };
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
        use orbit_proto::role_settings::{LinuxArchitecture, RoleSettings};
        use serde_json::json;
        use std::sync::Arc;

        record_serving().await;
        let arm_ip: [u8; 4] = [10, 44, 0, 41];
        let x86_ip: [u8; 4] = [10, 44, 0, 42];
        let now = chrono::Utc::now();
        db::insert_node_with_settings(
            "arm-web",
            "10.44.0.41",
            &[],
            &RoleSettings {
                linux_architecture: Some(LinuxArchitecture::Aarch64),
                ..RoleSettings::default()
            },
            Some("10.44.0.41"),
            now,
        )
        .await
        .unwrap();
        db::insert_node_with_settings(
            "x86-web",
            "10.44.0.42",
            &[],
            &RoleSettings::default(),
            Some("10.44.0.42"),
            now,
        )
        .await
        .unwrap();

        let x86_tar = gzip_tar("orbit-agent", b"linux-x86_64-agent-binary");
        let arm_tar = gzip_tar("orbit-agent", b"linux-aarch64-agent-binary");
        let x86_sha = format!("{:x}", Sha256::digest(&x86_tar));
        let arm_sha = format!("{:x}", Sha256::digest(&arm_tar));
        assert_ne!(x86_sha, arm_sha);

        store_app(TEST_KEY).await;
        let x86_len = x86_tar.len();
        let arm_len = arm_tar.len();
        let routes = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/installation",
                get(async || Json(json!({"id": 5}))),
            )
            .route(
                "/app/installations/5/access_tokens",
                post(async || {
                    Json(json!({
                        "token": "fixture",
                        "permissions": {"contents": "read"},
                        "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339()
                    }))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/tags/builds-main",
                get(async || Json(json!({"id": 1}))),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/1/assets",
                get(move || async move {
                    let x86_name = format!("orbit-agent-{COMMIT_SIGNED}-linux-x86_64.tar.gz");
                    let arm_name = format!("orbit-agent-{COMMIT_SIGNED}-linux-aarch64.tar.gz");
                    Json(vec![
                        json!({"id": 1, "name": x86_name, "size": x86_len, "state": "uploaded"}),
                        json!({"id": 2, "name": format!("{x86_name}.sha256"), "size": 140, "state": "uploaded"}),
                        json!({"id": 3, "name": arm_name, "size": arm_len, "state": "uploaded"}),
                        json!({"id": 4, "name": format!("{arm_name}.sha256"), "size": 140, "state": "uploaded"}),
                    ])
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/1",
                get({
                    let x86_tar = x86_tar.clone();
                    move || {
                        let bytes = x86_tar.clone();
                        async move { bytes }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/2",
                get({
                    let x86_sha = x86_sha.clone();
                    move || {
                        let line = format!(
                            "{x86_sha}  orbit-agent-{COMMIT_SIGNED}-linux-x86_64.tar.gz\n"
                        );
                        async move { line }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/3",
                get({
                    let arm_tar = arm_tar.clone();
                    move || {
                        let bytes = arm_tar.clone();
                        async move { bytes }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/4",
                get({
                    let arm_sha = arm_sha.clone();
                    move || {
                        let line = format!(
                            "{arm_sha}  orbit-agent-{COMMIT_SIGNED}-linux-aarch64.tar.gz\n"
                        );
                        async move { line }
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let github_api = format!("http://{addr}");

        // Point app state's github_api at the fake server via a fresh test router sharing the DB.
        let service = crate::hub_release::service().await.unwrap();
        let origin = AssetOrigin::configured().unwrap();

        let arm_pin = rollout_pin(
            &service.source,
            &github_api,
            COMMIT_SIGNED,
            Platform::LinuxAarch64,
        )
        .await
        .unwrap();
        assert_eq!(
            arm_pin,
            origin.pin(COMMIT_SIGNED, Platform::LinuxAarch64, arm_sha.clone())
        );
        let x86_pin = rollout_pin(
            &service.source,
            &github_api,
            COMMIT_SIGNED,
            Platform::LinuxX86_64,
        )
        .await
        .unwrap();
        assert_eq!(
            x86_pin,
            origin.pin(COMMIT_SIGNED, Platform::LinuxX86_64, x86_sha.clone())
        );

        let arm_signed = orbit_hub_core::release_assets::for_order(&arm_pin, "arm-web").unwrap();
        assert!(arm_signed.url.contains("platform=linux-aarch64&"));
        assert!(!arm_signed.url.contains("node="));
        let x86_signed = orbit_hub_core::release_assets::for_order(&x86_pin, "x86-web").unwrap();
        assert!(!x86_signed.url.contains("platform="));

        // Cross-architecture downloads fail closed with 403 before ever reaching GitHub.
        let path = |url: &str| url.strip_prefix("https://hub.orbit").unwrap().to_owned();
        app.get(path(&arm_signed.url))
            .with_ip(x86_ip)
            .await
            .assert_status(StatusCode::FORBIDDEN)
            .assert_json_path("error.code", "hub.agent_asset_forbidden");
        app.get(path(&x86_signed.url))
            .with_ip(arm_ip)
            .await
            .assert_status(StatusCode::FORBIDDEN)
            .assert_json_path("error.code", "hub.agent_asset_forbidden");

        // Tampering platform query between x86_64 and aarch64 fails grant verification.
        for forged in [
            arm_signed.url.replace("platform=linux-aarch64&", ""),
            arm_signed
                .url
                .replace("platform=linux-aarch64", "platform=linux-x86_64"),
            x86_signed.url.replace("?", "?platform=linux-aarch64&"),
        ] {
            app.get(path(&forged))
                .with_ip(arm_ip)
                .await
                .assert_status(StatusCode::FORBIDDEN)
                .assert_json_path("error.code", "hub.agent_asset_forbidden");
        }

        // Verify live pin and download handlers directly against our fake GitHub API.
        let mut live_state = (*crate::api::tests::state(&app).await).clone();
        live_state.github_api = github_api.into();
        let live_state = Arc::new(live_state);

        // Pin handler returns the linux-aarch64 pin URL and digest.
        let pin_resp = pin(
            Arc::clone(&live_state).into(),
            Path(COMMIT_SIGNED.into()),
            Ok(Query(PlatformQuery {
                platform: Some("linux-aarch64".into()),
            })),
        )
        .await
        .unwrap()
        .into_response();
        assert_eq!(pin_resp.status(), StatusCode::OK);
        let pin_body = axum::body::to_bytes(pin_resp.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let pin_json: serde_json::Value = serde_json::from_slice(&pin_body).unwrap();
        assert_eq!(
            pin_json["data"]["release"]["url"],
            format!(
                "https://hub.orbit/api/v1/hub/agent-assets/{COMMIT_SIGNED}/download?platform=linux-aarch64"
            )
        );
        assert_eq!(pin_json["data"]["release"]["sha256"], arm_sha);

        let call_download = |signed_url: &str, platform_param: Option<&str>, node_name: &str| {
            let live_state = Arc::clone(&live_state);
            let parsed_grant = grant(signed_url);
            let platform_param = platform_param.map(str::to_owned);
            let node_name = node_name.to_owned();
            async move {
                let node_record = db::get_node(&node_name).await.unwrap().unwrap();
                let mut req = axum::http::Request::new(Body::empty());
                req.extensions_mut().insert(Caller {
                    node_id: node_record.id,
                    node: node_name,
                    idempotency_scope: node_record.id.to_string(),
                    generation: [1; 16],
                });
                download(
                    live_state.into(),
                    Path(COMMIT_SIGNED.into()),
                    Ok(Query(PlatformQuery {
                        platform: platform_param,
                    })),
                    Ok(Query(parsed_grant)),
                    Request::from_http(req),
                )
                .await
            }
        };

        // ARM64 node downloads the ARM64 tarball; x86_64 node downloads the x86_64 tarball.
        let arm_resp = call_download(&arm_signed.url, Some("linux-aarch64"), "arm-web")
            .await
            .unwrap();
        assert_eq!(arm_resp.status(), StatusCode::OK);
        let arm_body = axum::body::to_bytes(arm_resp.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(arm_body.as_ref(), arm_tar.as_slice());

        let x86_resp = call_download(&x86_signed.url, None, "x86-web")
            .await
            .unwrap();
        assert_eq!(x86_resp.status(), StatusCode::OK);
        let x86_body = axum::body::to_bytes(x86_resp.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(x86_body.as_ref(), x86_tar.as_slice());

        // Cross-architecture calls to the handler fail closed with 403 even with a valid grant.
        let cross_arm_to_x86 = call_download(&arm_signed.url, Some("linux-aarch64"), "x86-web")
            .await
            .unwrap_err();
        assert_eq!(cross_arm_to_x86.code, "hub.agent_asset_forbidden");
        let cross_x86_to_arm = call_download(&x86_signed.url, None, "arm-web")
            .await
            .unwrap_err();
        assert_eq!(cross_x86_to_arm.code, "hub.agent_asset_forbidden");
    }
}
