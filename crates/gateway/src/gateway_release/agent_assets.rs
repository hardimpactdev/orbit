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
use orbit_gateway_core::{
    bootstrap::{Agent, ResolvedAgent},
    locks::{Key, ResourceKind},
    release_assets::{AssetOrigin, Grant},
};
use serde::Serialize;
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

/// Resolves enrollment's agent from GitHub and caches the verified Linux binary on the Gateway.
pub(crate) async fn ensure_bootstrap_agent(
    state: &AppState,
) -> Result<Option<ResolvedAgent>, String> {
    let Ok(service) = super::service().await else {
        return Ok(None);
    };
    let Some(commit) =
        release_or_local(service.source.latest_green_agent(&state.github_api).await)?
    else {
        return Ok(None);
    };
    let _claim = state
        .locks
        .claim([Key::new(ResourceKind::BootstrapAgent, &commit)], None)
        .await
        .expect("an untimed bootstrap agent claim waits until free");
    let dir = service.settings.root.join("artifacts/agent").join(&commit);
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
                    .download(
                        &state.github_api,
                        Binary::Agent(Platform::LinuxX86_64),
                        &commit,
                        &dir,
                    )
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
    let release_url =
        AssetOrigin::configured().map(|origin| origin.pin(&commit, tarball_sha256.clone()).url);
    Ok(Some(ResolvedAgent {
        agent,
        commit: Some(commit),
        tarball_sha256: Some(tarball_sha256),
        release_url,
    }))
}

fn release_or_local<T>(result: Result<Option<T>, GitHubError>) -> Result<Option<T>, String> {
    match result {
        Ok(asset) => Ok(asset),
        Err(GitHubError::Missing | GitHubError::NotInstalled | GitHubError::Unavailable) => {
            Ok(None)
        }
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
    let origin = release_origin()?;
    let service = super::service().await?;
    let digest = service
        .source
        .checksum(
            &state.github_api,
            Binary::Agent(Platform::LinuxX86_64),
            &commit,
        )
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(missing)?;
    Ok(data(Pin {
        release: origin.pin(&commit, digest),
        desired_version: commit,
    }))
}

fn release_origin() -> ApiResult<AssetOrigin> {
    AssetOrigin::configured().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "gateway.agent_assets_disabled",
            "The Gateway has no HTTPS release origin.",
        )
    })
}

/// Verifies the published tarball before an automated rollout writes any Tool pins.
pub(super) async fn rollout_pin(
    source: &crate::github::release::Settings,
    api: &str,
    commit: &str,
) -> ApiResult<crate::db::tools::Release> {
    let origin = release_origin()?;
    let asset = source
        .download(
            api,
            Binary::Agent(Platform::LinuxX86_64),
            commit,
            &std::env::temp_dir(),
        )
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(missing)?;
    Ok(origin.pin(commit, asset.sha256))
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
            Binary::Agent(Platform::LinuxX86_64),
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
