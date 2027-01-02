use std::collections::HashMap;
use std::fmt;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use orbit_github_api::{CachePolicy, GitHubApi, Priority, RequestSpec};
use reqwest::{Client, Method, Response, StatusCode, Url, header};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use zeroize::Zeroizing;

use super::super::read_cache::{self, Permission, TokenOrigin};
use super::super::{PAGE_SIZE, PAGES, Repository, TokenError, transient_error, transient_status};
use super::{BUILDS_TAG, GitHubError, Result, Settings, token_rejected, valid_sha};

const MAX_ASSET: u64 = 256 * 1024 * 1024;
const MAX_CHECKSUM: u64 = 512;
/// A download may be slow but never silent: a connection that sends nothing for this long is dropped.
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// The cap on one whole attempt, from the token to the last byte, however steadily it trickles.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// Waits before the second, third and fourth attempt of a download that GitHub or the network broke off.
const DOWNLOAD_RETRIES: [Duration; 3] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
];
/// The one file in the Hub's `.tar.gz` asset.
const HUB_MEMBER: &str = "orbit-hub";
/// tar pads an archive to a full record, 10 KiB by default, after its end marker.
const MAX_ARCHIVE_PADDING: u64 = 1024 * 1024;
/// GitHub turned a request down (401, 403, 404 and the like) or sent an answer or redirect that makes no sense. Another
/// attempt would get the same, so unlike [`GitHubError::Unavailable`] this is never retried.
pub const DOWNLOAD_REFUSED: GitHubError = GitHubError::Invalid("release download answer");
const CHECKSUM_MISMATCH: GitHubError = GitHubError::Invalid("release asset checksum");
const INVALID_ARCHIVE: GitHubError = GitHubError::Invalid("release asset archive");
/// The Hub's own disk failed. Another download would meet the same disk, so this is never retried.
const STORAGE_FAILED: GitHubError = GitHubError::Invalid("release asset storage");

/// The step of a download that failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    Token,
    Release,
    Listing,
    Asset,
    /// The file storage GitHub redirects to, which never sees the installation token.
    Storage,
}

/// What a failed step got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
    Status {
        status: StatusCode,
        rate_limited: bool,
    },
    /// No whole answer: a connection error, a timeout, or a request the shared client held back or cut off.
    NoAnswer,
    Malformed,
    /// No token: GitHub turned the App down, or its answer was malformed.
    Refused,
    InvalidRedirect,
    /// The listing changed while it was read.
    Drift,
    /// More assets than one page may hold, or than the pages the Hub reads.
    TooManyAssets,
}

/// Why an attempt ended. Its text names the stage and the cause alone: no token, URL or body ever gets here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Failure {
    error: GitHubError,
    /// Nothing for an error that already says what was wrong, such as [`CHECKSUM_MISMATCH`].
    step: Option<(Stage, Cause)>,
}

impl Failure {
    fn new(error: GitHubError, stage: Stage, cause: Cause) -> Self {
        Self {
            error,
            step: Some((stage, cause)),
        }
    }

    fn unavailable(stage: Stage, cause: Cause) -> Self {
        Self::new(GitHubError::Unavailable, stage, cause)
    }

    fn refused(stage: Stage, cause: Cause) -> Self {
        Self::new(DOWNLOAD_REFUSED, stage, cause)
    }

    /// An answer without what was asked for.
    fn status(stage: Stage, status: StatusCode, rate_limited: bool) -> Self {
        let cause = Cause::Status {
            status,
            rate_limited,
        };
        Self::new(answer_error(status, rate_limited), stage, cause)
    }

    /// Whether GitHub turned the installation token down. The storage never gets it, so its 403 says nothing about it.
    fn rejects_token(&self) -> bool {
        matches!(
            self.step,
            Some((
                Stage::Release | Stage::Listing | Stage::Asset,
                Cause::Status { status, rate_limited },
            )) if token_rejected(status, rate_limited)
        )
    }

    /// Logs what failed and leaves the error that callers match on.
    fn report(self) -> GitHubError {
        tracing::warn!(failure = %self, "a release read failed");
        self.error
    }

    /// [`Self::report`] for a lookup.
    pub(super) fn lookup(self) -> GitHubError {
        lookup_error(self.report())
    }
}

impl From<GitHubError> for Failure {
    fn from(error: GitHubError) -> Self {
        Self { error, step: None }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some((stage, cause)) = self.step else {
            return self.error.fmt(f);
        };
        f.write_str(match stage {
            Stage::Token => "installation token: ",
            Stage::Release => "release lookup: ",
            Stage::Listing => "asset listing: ",
            Stage::Asset => "asset download: ",
            Stage::Storage => "asset storage: ",
        })?;
        match cause {
            Cause::Status {
                status,
                rate_limited,
            } => {
                write!(f, "HTTP {}", status.as_u16())?;
                if rate_limited {
                    f.write_str(", rate limited")?;
                }
                Ok(())
            }
            Cause::NoAnswer => f.write_str("no complete answer"),
            Cause::Malformed => f.write_str("malformed answer"),
            Cause::Refused => f.write_str("refused"),
            Cause::InvalidRedirect => f.write_str("invalid redirect"),
            Cause::Drift => f.write_str("changed while it was read"),
            Cause::TooManyAssets => f.write_str("too many assets"),
        }
    }
}

type Attempt<T> = std::result::Result<T, Failure>;

pub use orbit_hub_core::release_assets::Platform;

pub use orbit_proto::server_binary::Server;

/// A published build. Only Linux publishes a Hub, the private DNS server or the message bus, so none has a platform.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Binary {
    Hub,
    Agent(Platform),
    ConnServer(Platform),
    /// One of Orbit's own servers, `orbit-dns` or `orbit-bus`: a bare Linux binary.
    Server(Server),
}

impl Binary {
    /// The build's asset name: the Hub's is `orbit-hub-<sha>`, the Conn Server's `conn-server-<sha>`.
    pub fn asset(self, sha: &str) -> String {
        match self {
            Self::Hub => format!("orbit-hub-{sha}-{}", Platform::LinuxX86_64.as_str()),
            Self::Server(server) => format!(
                "{}-{sha}-{}",
                server.binary(),
                Platform::LinuxX86_64.as_str()
            ),
            Self::Agent(platform) => format!("orbit-agent-{sha}-{}.tar.gz", platform.as_str()),
            Self::ConnServer(platform) => format!("conn-server-{sha}-{}.tar.gz", platform.as_str()),
        }
    }

    /// Every name the build may be published under, preferred first. The Hub's compressed archive comes before the
    /// bare binary.
    fn published_names(self, sha: &str) -> Vec<String> {
        let name = self.asset(sha);
        match self {
            Self::Hub => vec![format!("{name}.tar.gz"), name],
            Self::Agent(_) | Self::ConnServer(_) | Self::Server(_) => vec![name],
        }
    }
}

#[derive(Deserialize)]
struct Release {
    id: u64,
}

#[derive(Deserialize)]
struct Asset {
    id: u64,
    name: String,
    state: String,
    size: u64,
}

pub(super) struct Builds {
    api: String,
    repository: Repository,
    token: Zeroizing<String>,
    client: Client,
    assets: HashMap<String, Asset>,
    /// The path and asset IDs of every page that another one followed.
    full_pages: Vec<(String, Vec<u64>)>,
}

impl Builds {
    pub(super) async fn open(settings: &Settings, api: &str, token: String) -> Attempt<Self> {
        let mut builds = Self {
            api: api.trim_end_matches('/').into(),
            repository: settings.repository.clone(),
            token: Zeroizing::new(token),
            // Refuses redirects: `follow_download` makes the storage request itself, without the token.
            client: orbit_http::hardened_client(Duration::from_secs(5), IDLE_TIMEOUT)
                .timeout(DOWNLOAD_TIMEOUT)
                .build()
                .map_err(|_| GitHubError::Unavailable)?,
            assets: HashMap::new(),
            full_pages: Vec::new(),
        };
        let response = builds
            .get_json(
                Stage::Release,
                &format!("/releases/tags/{BUILDS_TAG}"),
                CachePolicy::Conditional,
            )
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(builds);
        }
        let release: Release = json(Stage::Release, &response)?;
        for page in 1..=PAGES {
            let path = format!(
                "/releases/{}/assets?per_page={PAGE_SIZE}&page={page}",
                release.id
            );
            let assets = builds.page(&path).await?;
            let more = assets.len() == PAGE_SIZE;
            if more {
                let ids = assets.iter().map(|asset| asset.id).collect();
                builds.full_pages.push((path, ids));
            }
            let uploaded: Vec<Asset> = assets
                .into_iter()
                .filter(|asset| asset.state == "uploaded")
                .collect();
            // An upload in between moved an asset on to this page, or replaced it.
            if uploaded
                .iter()
                .any(|asset| builds.assets.contains_key(&asset.name))
            {
                return Err(Failure::unavailable(Stage::Listing, Cause::Drift));
            }
            for asset in uploaded {
                // GitHub never has one name twice, so within one answer that is nonsense.
                if builds.assets.insert(asset.name.clone(), asset).is_some() {
                    return Err(Failure::refused(Stage::Listing, Cause::Malformed));
                }
            }
            if !more {
                return Ok(builds);
            }
        }
        // A truncated listing cannot prove absence.
        Err(Failure::refused(Stage::Listing, Cause::TooManyAssets))
    }

    /// One page of the listing as it is now. Builds come and go between two pages, so none is ever taken from the cache.
    async fn page(&self, path: &str) -> Attempt<Vec<Asset>> {
        let response = self
            .get_json(Stage::Listing, path, CachePolicy::Bypass)
            .await?;
        let assets: Vec<Asset> = json(Stage::Listing, &response)?;
        if assets.len() > PAGE_SIZE {
            return Err(Failure::refused(Stage::Listing, Cause::TooManyAssets));
        }
        Ok(assets)
    }

    /// Proves that what the listing lacks was not there. An asset deleted from a page already read moves every later one
    /// forward, the first of the next page out of sight, and leaves that earlier page different. GitHub never gives an
    /// ID again, so full pages that still hold the same ones show that nothing moved before the last page was read.
    async fn confirm_absence(&self) -> Attempt<()> {
        for (path, ids) in &self.full_pages {
            if !self.page(path).await?.iter().map(|asset| &asset.id).eq(ids) {
                return Err(Failure::unavailable(Stage::Listing, Cause::Drift));
            }
        }
        Ok(())
    }

    fn url(&self, path: &str) -> String {
        format!(
            "{}{}/{}",
            self.api,
            self.repository.path(),
            path.trim_start_matches('/')
        )
    }

    async fn get_json(
        &self,
        stage: Stage,
        path: &str,
        cache: CachePolicy,
    ) -> Attempt<orbit_github_api::Response> {
        let api = GitHubApi::resolve_current().await;
        let response = api
            .send(
                RequestSpec::new("release.assets", Method::GET, self.url(path))
                    .bearer_token(self.token.as_str())
                    .priority(Priority::Background)
                    .cache(cache)
                    .body_limit(super::super::BODY_LIMIT),
            )
            .await
            .map_err(|error| request_failure(stage, &error))?;
        super::evict_if_rejected(
            &self.repository,
            response.status(),
            response.rate_limit().is_some(),
        )
        .await;
        Ok(response)
    }

    /// The first published name whose own archive and checksum are both uploaded and `accept`ed. A pair
    /// never takes its archive from one name and its checksum from another.
    fn find_pair(
        &self,
        binary: Binary,
        sha: &str,
        accept: impl Fn(&Asset, &Asset) -> bool,
    ) -> Option<(&Asset, &Asset)> {
        if !valid_sha(sha) {
            return None;
        }
        binary.published_names(sha).into_iter().find_map(|name| {
            let asset = self.assets.get(&name)?;
            let checksum = self.assets.get(&format!("{name}.sha256"))?;
            accept(asset, checksum).then_some((asset, checksum))
        })
    }

    fn uploaded_pair(&self, binary: Binary, sha: &str) -> Option<(&Asset, &Asset)> {
        self.find_pair(binary, sha, |_, _| true)
    }

    fn pair(&self, binary: Binary, sha: &str) -> Option<(&Asset, &Asset)> {
        self.find_pair(binary, sha, |asset, checksum| {
            asset.size > 0
                && asset.size <= MAX_ASSET
                && checksum.size > 0
                && checksum.size <= MAX_CHECKSUM
        })
    }

    pub(super) fn contains(&self, binary: Binary, sha: &str) -> bool {
        self.pair(binary, sha).is_some()
    }

    async fn download_asset(&self, asset: &Asset, max_inline: usize) -> Attempt<AssetDownload> {
        let api = GitHubApi::resolve_current().await;
        let response = api
            .send(self.asset_request(asset, max_inline))
            .await
            .map_err(|error| request_failure(Stage::Asset, &error))?;
        super::evict_if_rejected(
            &self.repository,
            response.status(),
            response.rate_limit().is_some(),
        )
        .await;
        follow_download(&self.client, response).await
    }

    fn asset_request(&self, asset: &Asset, max_inline: usize) -> RequestSpec {
        RequestSpec::new(
            "release.assets",
            Method::GET,
            self.url(&format!("/releases/assets/{}", asset.id)),
        )
        .accept("application/octet-stream")
        .bearer_token(self.token.as_str())
        .priority(Priority::Background)
        .cache(CachePolicy::Bypass)
        .body_limit(max_inline)
        .timeout(DOWNLOAD_TIMEOUT)
        .idle_timeout(IDLE_TIMEOUT)
    }

    async fn checksum(&self, asset: &Asset, checksum: &Asset) -> Attempt<String> {
        let bytes = match self.download_asset(checksum, MAX_CHECKSUM as usize).await? {
            AssetDownload::Inline(bytes) => bytes,
            AssetDownload::Stream(response) => {
                orbit_http::read_bounded_bytes(response, MAX_CHECKSUM as usize)
                    .await
                    .map_err(|error| match error {
                        orbit_http::BodyError::Transport(_) => {
                            Failure::unavailable(Stage::Storage, Cause::NoAnswer)
                        }
                        _ => Failure::refused(Stage::Storage, Cause::Malformed),
                    })?
            }
        };
        Ok(parse_checksum(&bytes, &asset.name)?)
    }
}

enum AssetDownload {
    Inline(Vec<u8>),
    Stream(Response),
}

fn request_error(error: &orbit_github_api::ApiError) -> GitHubError {
    if transient_error(error) {
        GitHubError::Unavailable
    } else {
        DOWNLOAD_REFUSED
    }
}

fn request_failure(stage: Stage, error: &orbit_github_api::ApiError) -> Failure {
    let cause = match error {
        orbit_github_api::ApiError::BodyTooLarge { .. } => Cause::Malformed,
        _ => Cause::NoAnswer,
    };
    Failure::new(request_error(error), stage, cause)
}

/// What an answer without the asset means for the next attempt.
fn answer_error(status: StatusCode, rate_limited: bool) -> GitHubError {
    if transient_status(status, rate_limited) {
        GitHubError::Unavailable
    } else {
        DOWNLOAD_REFUSED
    }
}

/// A lookup that downloads nothing asks again later either way, so it does not tell the two apart.
pub(super) fn lookup_error(error: GitHubError) -> GitHubError {
    if error == DOWNLOAD_REFUSED {
        GitHubError::Unavailable
    } else {
        error
    }
}

/// A token that reads the release, telling a refusal from an outage.
async fn download_token(settings: &Settings, api: &str) -> Attempt<(String, TokenOrigin)> {
    read_cache::resolve()
        .await?
        .token_with_origin(api, &settings.repository, Permission::Contents)
        .await
        .map_err(|error| match error {
            TokenError::Refused => Failure::refused(Stage::Token, Cause::Refused),
            error => match error.into() {
                GitHubError::Unavailable => Failure::unavailable(Stage::Token, Cause::NoAnswer),
                error => error.into(),
            },
        })
}

fn json<T: serde::de::DeserializeOwned>(
    stage: Stage,
    response: &orbit_github_api::Response,
) -> Attempt<T> {
    if response.status() != StatusCode::OK {
        return Err(Failure::status(
            stage,
            response.status(),
            response.rate_limit().is_some(),
        ));
    }
    response
        .json()
        .map_err(|_| Failure::refused(stage, Cause::Malformed))
}

async fn follow_download(
    client: &Client,
    response: orbit_github_api::Response,
) -> Attempt<AssetDownload> {
    if matches!(
        response.status(),
        StatusCode::FOUND | StatusCode::TEMPORARY_REDIRECT
    ) {
        // The request's own error would name the signed URL, so it goes no further.
        let storage = storage_request(client, response.headers())
            .ok_or(Failure::refused(Stage::Asset, Cause::InvalidRedirect))?
            .send()
            .await
            .map_err(|_| Failure::unavailable(Stage::Storage, Cause::NoAnswer))?;
        return storage_download(storage);
    }
    if response.status() != StatusCode::OK {
        return Err(Failure::status(
            Stage::Asset,
            response.status(),
            response.rate_limit().is_some(),
        ));
    }
    Ok(AssetDownload::Inline(response.into_body()))
}

fn storage_download(storage: Response) -> Attempt<AssetDownload> {
    if storage.status() != StatusCode::OK {
        return Err(Failure::status(
            Stage::Storage,
            storage.status(),
            storage_rate_limited(storage.status(), storage.headers()),
        ));
    }
    Ok(AssetDownload::Stream(storage))
}

/// The storage's answers pass by the shared GitHub client, which reads the same headers on GitHub's own.
fn storage_rate_limited(status: StatusCode, headers: &header::HeaderMap) -> bool {
    matches!(
        status,
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) && (headers.contains_key(header::RETRY_AFTER)
        || headers
            .get("x-ratelimit-remaining")
            .is_some_and(|remaining| remaining.as_bytes() == b"0"))
}

fn storage_request(
    client: &Client,
    headers: &header::HeaderMap,
) -> Option<reqwest::RequestBuilder> {
    let destination = Url::parse(headers.get(header::LOCATION)?.to_str().ok()?).ok()?;
    if destination.scheme() != "https"
        || !destination.username().is_empty()
        || destination.password().is_some()
        || destination.host_str().is_none()
    {
        return None;
    }
    // GitHub signs the storage URL. A fresh request never carries the installation token.
    Some(client.get(destination))
}

fn parse_checksum(bytes: &[u8], name: &str) -> Result<String> {
    let line = std::str::from_utf8(bytes)
        .map_err(|_| CHECKSUM_MISMATCH)?
        .trim_end_matches(['\r', '\n']);
    let (digest, file) = line.split_once("  ").ok_or(CHECKSUM_MISMATCH)?;
    if file != name
        || digest.len() != 64
        || !digest
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(CHECKSUM_MISMATCH);
    }
    Ok(digest.into())
}

#[derive(Debug)]
pub struct Download {
    pub file: tempfile::NamedTempFile,
    pub sha256: String,
}

impl Settings {
    async fn builds(&self, api: &str) -> Attempt<Builds> {
        let (token, _) = download_token(self, api).await?;
        Builds::open(self, api, token).await
    }

    /// Only publication is a precondition. Size, digest and contents are checked by the release job.
    pub async fn hub_published(&self, api: &str, sha: &str) -> Result<bool> {
        let published = async {
            let builds = self.builds(api).await?;
            let published = builds.uploaded_pair(Binary::Hub, sha).is_some();
            if !published {
                builds.confirm_absence().await?;
            }
            Ok(published)
        };
        published.await.map_err(Failure::lookup)
    }

    pub async fn checksum(&self, api: &str, binary: Binary, sha: &str) -> Result<Option<String>> {
        let checksum = async {
            let builds = self.builds(api).await?;
            let Some((asset, checksum)) = builds.pair(binary, sha) else {
                builds.confirm_absence().await?;
                return Ok(None);
            };
            builds.checksum(asset, checksum).await.map(Some)
        };
        checksum.await.map_err(Failure::lookup)
    }

    /// Download into a private temporary file and verify before making the file available. A download that GitHub or
    /// the network broke off, whose listing changed while it was read, or that takes longer than [`DOWNLOAD_TIMEOUT`],
    /// starts over up to three times and ends as [`GitHubError::Unavailable`]. Anything else, such as a refusal
    /// ([`DOWNLOAD_REFUSED`]) or a wrong checksum, fails at once.
    ///
    /// GitHub may have revoked a cached token. When it rejects one, the attempt runs again with another, at most once in
    /// the whole download and never once the download minted a token itself.
    ///
    /// The Hub's compressed archive is verified against its published checksum, then unpacked: the file and the digest
    /// returned are always those of the bare Hub binary.
    pub async fn download(
        &self,
        api: &str,
        binary: Binary,
        sha: &str,
        directory: &Path,
    ) -> Result<Option<Download>> {
        let replaceable = AtomicBool::new(true);
        let attempt = async || {
            let (token, origin) = download_token(self, api).await?;
            if origin == TokenOrigin::Minted {
                replaceable.store(false, Ordering::Relaxed);
            }
            match self.download_with(api, token, binary, sha, directory).await {
                Err(failure)
                    if failure.rejects_token() && replaceable.swap(false, Ordering::Relaxed) =>
                {
                    tracing::warn!(%failure, "GitHub rejected a cached token; trying a fresh one");
                    let (token, _) = download_token(self, api).await?;
                    self.download_with(api, token, binary, sha, directory).await
                }
                result => result,
            }
        };
        retry_unavailable(|| within_deadline(async { attempt().await.map_err(Failure::report) }))
            .await
    }

    async fn download_with(
        &self,
        api: &str,
        token: String,
        binary: Binary,
        sha: &str,
        directory: &Path,
    ) -> Attempt<Option<Download>> {
        let builds = Builds::open(self, api, token).await?;
        let Some((asset, checksum)) = builds.pair(binary, sha) else {
            builds.confirm_absence().await?;
            return Ok(None);
        };
        let sha256 = builds.checksum(asset, checksum).await?;
        let file = tempfile::NamedTempFile::new_in(directory).map_err(|_| STORAGE_FAILED)?;
        let mut out = tokio::fs::File::from_std(file.reopen().map_err(|_| STORAGE_FAILED)?);
        let max_inline = usize::try_from(asset.size.min(MAX_ASSET)).unwrap_or(usize::MAX);
        let mut digest = Sha256::new();
        let mut size = 0u64;
        match builds.download_asset(asset, max_inline).await? {
            AssetDownload::Inline(bytes) => {
                size = bytes.len() as u64;
                digest.update(&bytes);
                out.write_all(&bytes).await.map_err(|_| STORAGE_FAILED)?;
            }
            AssetDownload::Stream(mut response) => {
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|_| Failure::unavailable(Stage::Storage, Cause::NoAnswer))?
                {
                    size += chunk.len() as u64;
                    if size > asset.size {
                        return Err(CHECKSUM_MISMATCH.into());
                    }
                    digest.update(&chunk);
                    out.write_all(&chunk).await.map_err(|_| STORAGE_FAILED)?;
                }
            }
        }
        out.flush().await.map_err(|_| STORAGE_FAILED)?;
        if size != asset.size || format!("{:x}", digest.finalize()) != sha256 {
            return Err(CHECKSUM_MISMATCH.into());
        }
        let download = Download { file, sha256 };
        if binary != Binary::Hub || !asset.name.ends_with(".tar.gz") {
            return Ok(Some(download));
        }
        let directory = directory.to_owned();
        tokio::task::spawn_blocking(move || unpack_hub(&download, &directory, MAX_ASSET))
            .await
            .map_err(|_| STORAGE_FAILED)?
            .map(Some)
            .map_err(Failure::from)
    }
}

/// One download attempt may take [`DOWNLOAD_TIMEOUT`] for all of its requests together.
async fn within_deadline<T>(attempt: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(DOWNLOAD_TIMEOUT, attempt)
        .await
        .unwrap_or(Err(GitHubError::Unavailable))
}

/// Runs `attempt` again after each of [`DOWNLOAD_RETRIES`] while it ends in [`GitHubError::Unavailable`].
async fn retry_unavailable<T, F>(mut attempt: impl FnMut() -> F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    for delay in DOWNLOAD_RETRIES {
        match attempt().await {
            Err(GitHubError::Unavailable) => {
                tracing::warn!(
                    retry_in_secs = delay.as_secs(),
                    "a release download was broken off; starting it over"
                );
                tokio::time::sleep(delay).await;
            }
            result => return result,
        }
    }
    attempt().await
}

/// Unpacks the Hub binary, at most `max` bytes, from its verified archive, which holds nothing else.
fn unpack_hub(archive: &Download, directory: &Path, max: u64) -> Result<Download> {
    let packed = archive.file.reopen().map_err(|_| STORAGE_FAILED)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(packed));
    let mut entries = archive.entries().map_err(|_| INVALID_ARCHIVE)?.raw(true);
    let mut entry = entries
        .next()
        .ok_or(INVALID_ARCHIVE)?
        .map_err(|_| INVALID_ARCHIVE)?;
    if entry.path_bytes() != HUB_MEMBER.as_bytes()
        || !entry.header().entry_type().is_file()
        || !(1..=max).contains(&entry.size())
    {
        return Err(INVALID_ARCHIVE);
    }
    let mut file = tempfile::NamedTempFile::new_in(directory).map_err(|_| STORAGE_FAILED)?;
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = entry.read(&mut buffer).map_err(|_| INVALID_ARCHIVE)?;
        if read == 0 {
            break;
        }
        size += read as u64;
        digest.update(&buffer[..read]);
        file.write_all(&buffer[..read])
            .map_err(|_| STORAGE_FAILED)?;
    }
    if size != entry.size() || entries.next().is_some() {
        return Err(INVALID_ARCHIVE);
    }
    // tar stops at its own end marker. Only reading on to the end of the gzip stream checks its CRC and length.
    let mut rest = archive.into_inner().take(MAX_ARCHIVE_PADDING + 1);
    let padding = std::io::copy(&mut rest, &mut std::io::sink()).map_err(|_| INVALID_ARCHIVE)?;
    if padding > MAX_ARCHIVE_PADDING {
        return Err(INVALID_ARCHIVE);
    }
    file.flush().map_err(|_| STORAGE_FAILED)?;
    Ok(Download {
        file,
        sha256: format!("{:x}", digest.finalize()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[laravel::test(app = crate::app::testing)]
    async fn release_redirect_creates_a_fresh_https_request_without_authorization(
        _app: laravel::Application,
    ) {
        #[expect(clippy::disallowed_methods, reason = "unit test request builder")]
        let client = Client::new();
        let mut headers = header::HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_static("Bearer app-token"),
        );
        let location =
            "https://release-assets.githubusercontent.com/asset?signature=storage-signature";
        headers.insert(header::LOCATION, header::HeaderValue::from_static(location));
        let request = storage_request(&client, &headers).unwrap().build().unwrap();
        assert_eq!(request.url().as_str(), location);
        assert!(!request.headers().contains_key(header::AUTHORIZATION));

        headers.insert(
            header::LOCATION,
            header::HeaderValue::from_static("http://storage.example/asset"),
        );
        assert!(storage_request(&client, &headers).is_none());
    }

    #[test]
    fn asset_names_follow_the_binary_and_platform() {
        let sha = "a".repeat(40);
        assert_eq!(
            Binary::Hub.asset(&sha),
            format!("orbit-hub-{sha}-linux-x86_64")
        );
        assert_eq!(
            Binary::Agent(Platform::LinuxX86_64).asset(&sha),
            format!("orbit-agent-{sha}-linux-x86_64.tar.gz")
        );
        assert_eq!(
            Binary::Agent(Platform::DarwinArm64).asset(&sha),
            format!("orbit-agent-{sha}-darwin-arm64.tar.gz")
        );
        assert_eq!(
            Binary::ConnServer(Platform::LinuxX86_64).asset(&sha),
            format!("conn-server-{sha}-linux-x86_64.tar.gz")
        );
        assert_eq!(
            Binary::Server(Server::Dns).asset(&sha),
            format!("orbit-dns-{sha}-linux-x86_64")
        );
        assert_eq!(
            Binary::Server(Server::Bus).asset(&sha),
            format!("orbit-bus-{sha}-linux-x86_64")
        );
    }

    #[test]
    fn a_compressed_hub_is_preferred_and_the_bare_binary_still_counts() {
        let sha = "a".repeat(40);
        let bare = Binary::Hub.asset(&sha);
        assert_eq!(
            Binary::Hub.published_names(&sha),
            [format!("{bare}.tar.gz"), bare]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_broken_off_download_starts_over_three_times_and_a_bad_one_never_does() {
        let attempts = std::cell::Cell::new(0);
        let run = |fail: usize, error: GitHubError| {
            attempts.set(0);
            let attempts = &attempts;
            retry_unavailable(move || {
                attempts.set(attempts.get() + 1);
                let result = if attempts.get() <= fail {
                    Err(error)
                } else {
                    Ok(())
                };
                async move { result }
            })
        };
        let started = tokio::time::Instant::now();
        assert_eq!(run(3, GitHubError::Unavailable).await, Ok(()));
        assert_eq!(attempts.get(), 4);
        assert_eq!(started.elapsed(), Duration::from_secs(17));
        assert_eq!(
            run(9, GitHubError::Unavailable).await,
            Err(GitHubError::Unavailable)
        );
        assert_eq!(attempts.get(), 4);
        for terminal in [
            DOWNLOAD_REFUSED,
            CHECKSUM_MISMATCH,
            INVALID_ARCHIVE,
            STORAGE_FAILED,
        ] {
            assert_eq!(run(9, terminal).await, Err(terminal));
            assert_eq!(attempts.get(), 1);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_attempt_ends_at_its_deadline_whatever_it_waits_for() {
        let started = tokio::time::Instant::now();
        let trickle = async {
            loop {
                // Never idle for long, never done.
                tokio::time::sleep(IDLE_TIMEOUT / 2).await;
            }
        };
        assert_eq!(
            within_deadline::<()>(trickle).await,
            Err(GitHubError::Unavailable)
        );
        assert_eq!(started.elapsed(), DOWNLOAD_TIMEOUT);
        assert_eq!(within_deadline(async { Ok(7) }).await, Ok(7));
    }

    fn unopened(api: &str) -> Builds {
        Builds {
            api: api.into(),
            repository: Repository::parse("a/shop").unwrap(),
            token: Zeroizing::new("fixture".into()),
            client: orbit_http::hardened_client(Duration::from_secs(1), Duration::from_secs(1))
                .build()
                .unwrap(),
            assets: HashMap::new(),
            full_pages: Vec::new(),
        }
    }

    impl Settings {
        /// One attempt with the token at hand, which never replaces it.
        async fn download_once(
            &self,
            api: &str,
            binary: Binary,
            sha: &str,
            directory: &Path,
        ) -> Result<Option<Download>> {
            let attempt = async {
                let (token, _) = download_token(self, api).await?;
                self.download_with(api, token, binary, sha, directory).await
            };
            attempt.await.map_err(Failure::report)
        }
    }

    fn uploaded(id: u64, name: &str) -> Asset {
        Asset {
            id,
            name: name.into(),
            state: "uploaded".into(),
            size: 3,
        }
    }

    #[test]
    fn the_first_request_of_a_download_has_its_own_idle_limit() {
        for max_inline in [MAX_CHECKSUM as usize, MAX_ASSET as usize] {
            let request = unopened("https://api.github.com")
                .asset_request(&uploaded(1, "orbit-hub"), max_inline);
            assert_eq!(request.idle_timeout, Some(Duration::from_secs(30)));
            assert_eq!(request.timeout, Duration::from_secs(600));
        }
    }

    /// The Hub's own transport gives up on a silent server at the idle limit, not at the limit of the whole download.
    #[laravel::test(app = crate::app::testing)]
    async fn a_silent_first_request_ends_at_the_idle_limit(_app: laravel::Application) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                open.push(stream);
            }
        });
        let started = std::time::Instant::now();
        let request = unopened(&api)
            .asset_request(&uploaded(1, "orbit-hub"), MAX_ASSET as usize)
            .idle_timeout(Duration::from_millis(200));
        let error = GitHubApi::laravel().send(request).await.unwrap_err();
        assert_eq!(
            error,
            orbit_github_api::ApiError::Transport { timeout: true }
        );
        assert_eq!(request_error(&error), GitHubError::Unavailable);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// Every step to the last byte, the token's included, ends a download at once when GitHub refuses it or answers
    /// nonsense, and leaves it to a retry when GitHub is down.
    #[laravel::test(app = crate::app::testing)]
    async fn each_step_of_a_download_tells_a_refusal_from_an_outage(_app: laravel::Application) {
        use laravel::http::client;
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
        use serde_json::json;

        store_app(TEST_KEY).await;
        let sha = "a".repeat(40);
        let name = Binary::Server(Server::Dns).asset(&sha);
        let digest = format!("{:x}", Sha256::digest(b"abc"));
        let steps = [
            ("*/installation", json!({"id": 5}).to_string()),
            (
                "*/access_tokens",
                json!({
                    "token": "fixture", "permissions": {"contents": "read"},
                    "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339(),
                })
                .to_string(),
            ),
            ("*/releases/tags/*", json!({"id": 1}).to_string()),
            (
                "*/releases/1/assets?*",
                json!([
                    {"id": 1, "name": name, "size": 3, "state": "uploaded"},
                    {"id": 2, "name": format!("{name}.sha256"), "size": 99, "state": "uploaded"},
                ])
                .to_string(),
            ),
            ("*/releases/assets/2", format!("{digest}  {name}\n")),
            ("*/releases/assets/1", "abc".to_owned()),
        ];
        let settings = Settings::new("a/shop", "Required checks".into()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let github = |broken: Option<(usize, u16, &str)>| {
            let mut http = client::fake();
            for (index, (url, body)) in steps.iter().enumerate() {
                let answer = match broken {
                    Some((step, status, body)) if step == index => {
                        client::response().status(status).body(body.to_owned())
                    }
                    _ => client::response().body(body.clone()),
                };
                http = http.with(url, answer);
            }
            http.prevent_stray_requests()
        };
        let download = async || {
            settings
                .download_once(
                    "https://api.github.com",
                    Binary::Server(Server::Dns),
                    &sha,
                    directory.path(),
                )
                .await
                .map(|found| found.map(|download| download.sha256))
        };
        {
            let _http = github(None);
            assert_eq!(download().await, Ok(Some(digest.clone())));
        }
        // Each injected fault starts with a cold cache so it reaches the selected step.
        let cache = read_cache::resolve().await.unwrap();
        for (step, (url, _)) in steps.iter().enumerate() {
            for (status, body) in [(401, "{}"), (403, "{}"), (404, "{}"), (200, "nonsense")] {
                cache.clear();
                let http = github(Some((step, status, body)));
                // The whole download, which would retry an outage: a refusal is asked for only once.
                let refused = settings
                    .download(
                        "https://api.github.com",
                        Binary::Server(Server::Dns),
                        &sha,
                        directory.path(),
                    )
                    .await
                    .map(|found| found.is_some());
                let expected = match (step, status) {
                    // The App is not on the repository; nothing was ever published.
                    (0, 404) => Err(GitHubError::NotInstalled),
                    (2, 404) => Ok(false),
                    (4, 200) => Err(CHECKSUM_MISMATCH),
                    _ => Err(DOWNLOAD_REFUSED),
                };
                assert_eq!(refused, expected, "{url} {status}");
                http.assert_sent_count(step + 1);
            }
            for status in [408, 500, 503] {
                cache.clear();
                let _http = github(Some((step, status, "")));
                assert_eq!(
                    download().await,
                    Err(GitHubError::Unavailable),
                    "{url} {status}"
                );
            }
        }
        // A proxy's error page is larger than any checksum, and than this asset. It is an outage all the same.
        let page = "<html>".repeat(200);
        assert!(page.len() > MAX_CHECKSUM as usize);
        for step in [4, 5] {
            for status in [502, 503] {
                let _http = github(Some((step, status, &page)));
                assert_eq!(
                    download().await,
                    Err(GitHubError::Unavailable),
                    "{status} with a large page at step {step}"
                );
            }
            let _http = github(Some((step, 404, &page)));
            assert_eq!(download().await, Err(DOWNLOAD_REFUSED));
        }
        // Last, as the shared client then holds further requests back.
        let _http = github(Some((5, 429, "")));
        assert_eq!(download().await, Err(GitHubError::Unavailable));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn only_an_outage_is_worth_another_download(_app: laravel::Application) {
        use laravel::http::client;

        for (status, error) in [
            (400, DOWNLOAD_REFUSED),
            (401, DOWNLOAD_REFUSED),
            (403, DOWNLOAD_REFUSED),
            (404, DOWNLOAD_REFUSED),
            (410, DOWNLOAD_REFUSED),
            (302, DOWNLOAD_REFUSED), // A redirect to nowhere.
            (408, GitHubError::Unavailable),
            (500, GitHubError::Unavailable),
            (502, GitHubError::Unavailable),
            (503, GitHubError::Unavailable),
        ] {
            let _http = client::fake()
                .with("*/releases/*", client::response().status(status).body("no"))
                .prevent_stray_requests();
            let builds = unopened("https://api.github.com");
            let download = builds.download_asset(&uploaded(1, "orbit-hub"), 9).await;
            let failure = download.err().unwrap();
            assert_eq!(failure.error, error, "asset {status}");
            // A cached token is replaced for these two alone.
            assert_eq!(failure.rejects_token(), matches!(status, 401 | 403));
            if status != 302 {
                let listing = builds
                    .get_json(
                        Stage::Release,
                        "/releases/tags/builds-main",
                        CachePolicy::Conditional,
                    )
                    .await
                    .unwrap();
                let failure = json::<Release>(Stage::Release, &listing).err().unwrap();
                assert_eq!(failure.error, error, "{status}");
                assert_eq!(
                    failure.to_string(),
                    format!("release lookup: HTTP {status}")
                );
            }
        }
        // An answer that is no JSON, and one that is not GitHub's.
        for body in ["<html>", "{}"] {
            let _http = client::fake()
                .with("*/releases/*", client::response().body(body))
                .prevent_stray_requests();
            let listing = unopened("https://api.github.com")
                .get_json(
                    Stage::Release,
                    "/releases/tags/builds-main",
                    CachePolicy::Conditional,
                )
                .await
                .unwrap();
            assert_eq!(
                json::<Release>(Stage::Release, &listing).err(),
                Some(Failure::refused(Stage::Release, Cause::Malformed))
            );
        }
        // GitHub also says "too many requests" with 403.
        assert!(transient_status(StatusCode::FORBIDDEN, true));
        assert!(transient_status(StatusCode::TOO_MANY_REQUESTS, false));
        use orbit_github_api::ApiError;
        for (failed, error) in [
            (
                ApiError::Transport { timeout: true },
                GitHubError::Unavailable,
            ),
            (
                ApiError::Transport { timeout: false },
                GitHubError::Unavailable,
            ),
            (ApiError::BodyTooLarge { limit: 1 }, DOWNLOAD_REFUSED),
            (ApiError::InvalidRequest("url"), DOWNLOAD_REFUSED),
        ] {
            assert_eq!(request_error(&failed), error);
        }
        // A lookup asks again later whatever GitHub said.
        assert_eq!(lookup_error(DOWNLOAD_REFUSED), GitHubError::Unavailable);
        assert_eq!(lookup_error(CHECKSUM_MISMATCH), CHECKSUM_MISMATCH);
    }

    #[test]
    fn a_hub_archive_without_its_whole_gzip_trailer_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let archive = hub_archive(&[("orbit-hub", b"hub bytes")]);
        let bytes = std::fs::read(archive.file.path()).unwrap();
        let mut wrong_crc = bytes.clone();
        let crc = wrong_crc.len() - 8;
        wrong_crc[crc] ^= 1;
        for damaged in [
            &bytes[..bytes.len() - 1],
            &bytes[..bytes.len() - 8],
            &wrong_crc,
        ] {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            file.write_all(damaged).unwrap();
            let damaged = Download {
                file,
                sha256: String::new(),
            };
            assert_eq!(
                unpack_hub(&damaged, directory.path(), 9).unwrap_err(),
                INVALID_ARCHIVE
            );
        }
        assert!(unpack_hub(&archive, directory.path(), 9).is_ok());
    }

    fn hub_archive(members: &[(&str, &[u8])]) -> Download {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
            &mut file,
            flate2::Compression::fast(),
        ));
        for (name, bytes) in members {
            let mut header = tar::Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            archive.append_data(&mut header, name, *bytes).unwrap();
        }
        archive.into_inner().unwrap().finish().unwrap();
        Download {
            file,
            sha256: String::new(),
        }
    }

    /// The archive as CI packs it (`ci.yml`'s release build, GNU tar): the binary's own header comes first, with no
    /// extended header before it. A `pax` archive of the same file begins with one and is refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_hub_archive_ci_packs_unpacks_and_one_with_an_extended_header_does_not() {
        let directory = tempfile::tempdir().unwrap();
        let built = directory.path().join("release");
        std::fs::create_dir(&built).unwrap();
        std::fs::write(built.join("orbit-hub"), b"hub bytes").unwrap();
        let pack = |options: &[&str]| {
            let file = tempfile::NamedTempFile::new().unwrap();
            let packed = std::process::Command::new("tar")
                .args(options)
                .arg("-czf")
                .arg(file.path())
                .arg("-C")
                .arg(&built)
                .arg("orbit-hub")
                .status()
                .unwrap();
            assert!(packed.success(), "{options:?}");
            Download {
                file,
                sha256: String::new(),
            }
        };
        let hub = unpack_hub(&pack(&["--format=ustar"]), directory.path(), 9).unwrap();
        assert_eq!(std::fs::read(hub.file.path()).unwrap(), b"hub bytes");
        assert_eq!(hub.sha256, format!("{:x}", Sha256::digest(b"hub bytes")));
        let extended = pack(&["--format=pax", "--pax-option=comment=x"]);
        assert_eq!(
            unpack_hub(&extended, directory.path(), 9).unwrap_err(),
            INVALID_ARCHIVE
        );
    }

    #[test]
    fn a_hub_archive_yields_the_binary_with_its_own_digest() {
        let directory = tempfile::tempdir().unwrap();
        let unpack = |members: &[(&str, &[u8])], max| {
            unpack_hub(&hub_archive(members), directory.path(), max)
        };
        let hub = unpack(&[("orbit-hub", b"hub bytes")], 9).unwrap();
        assert_eq!(std::fs::read(hub.file.path()).unwrap(), b"hub bytes");
        assert_eq!(hub.sha256, format!("{:x}", Sha256::digest(b"hub bytes")));
        for members in [
            &[][..],
            &[("other", &b"hub bytes"[..])],
            &[("orbit-hub", b"")],
            &[("orbit-hub", b"over the limit")],
            &[("orbit-hub", b"hub bytes"), ("other", b"x")],
        ] {
            assert_eq!(unpack(members, 9).unwrap_err(), INVALID_ARCHIVE);
        }
        let mut broken = tempfile::NamedTempFile::new().unwrap();
        broken.write_all(b"not gzip").unwrap();
        let broken = Download {
            file: broken,
            sha256: String::new(),
        };
        assert_eq!(
            unpack_hub(&broken, directory.path(), 9).unwrap_err(),
            INVALID_ARCHIVE
        );
    }

    #[test]
    fn a_pair_is_found_only_whole_and_under_the_builds_own_name() {
        let sha = "a".repeat(40);
        for binary in [
            Binary::ConnServer(Platform::LinuxX86_64),
            Binary::Hub,
            Binary::Agent(Platform::LinuxX86_64),
            Binary::Agent(Platform::LinuxAarch64),
        ] {
            let own = binary.asset(&sha);
            let other = format!("other-{own}");
            let (own_sum, other_sum) = (format!("{own}.sha256"), format!("{other}.sha256"));
            let found = |assets: &[(&str, u64)]| {
                let mut builds = unopened("");
                builds.assets = assets
                    .iter()
                    .map(|&(name, size)| {
                        let asset = Asset {
                            id: 1,
                            name: name.into(),
                            state: "uploaded".into(),
                            size,
                        };
                        (name.to_owned(), asset)
                    })
                    .collect();
                builds
                    .pair(binary, &sha)
                    .map(|(asset, checksum)| (asset.name.clone(), checksum.name.clone()))
            };
            let other_pair = [(&*other, 9), (&*other_sum, 9)];
            let pair = Some((own.clone(), own_sum.clone()));
            assert_eq!(found(&[(&*own, 9), (&*own_sum, 9)]), pair);
            assert_eq!(found(&other_pair), None);
            assert_eq!(found(&[(&*own, 9), other_pair[0], other_pair[1]]), None);
            assert_eq!(found(&[(&*own_sum, 9), other_pair[0]]), None);
            assert_eq!(found(&[(&*own, 0), (&*own_sum, 9)]), None);
        }
        // An x86_64 Linux agent asset never satisfies a linux-aarch64 lookup and vice versa.
        let x86_name = Binary::Agent(Platform::LinuxX86_64).asset(&sha);
        let x86_sum = format!("{x86_name}.sha256");
        let arm_name = Binary::Agent(Platform::LinuxAarch64).asset(&sha);
        let arm_sum = format!("{arm_name}.sha256");
        let mut x86_only = unopened("");
        for name in [&x86_name, &x86_sum] {
            x86_only.assets.insert(
                name.clone(),
                Asset {
                    id: 1,
                    name: name.clone(),
                    state: "uploaded".into(),
                    size: 9,
                },
            );
        }
        assert!(x86_only.contains(Binary::Agent(Platform::LinuxX86_64), &sha));
        assert!(!x86_only.contains(Binary::Agent(Platform::LinuxAarch64), &sha));
        let mut arm_only = unopened("");
        for name in [&arm_name, &arm_sum] {
            arm_only.assets.insert(
                name.clone(),
                Asset {
                    id: 1,
                    name: name.clone(),
                    state: "uploaded".into(),
                    size: 9,
                },
            );
        }
        assert!(arm_only.contains(Binary::Agent(Platform::LinuxAarch64), &sha));
        assert!(!arm_only.contains(Binary::Agent(Platform::LinuxX86_64), &sha));
    }

    #[test]
    fn platform_names_round_trip() {
        for platform in [
            Platform::LinuxX86_64,
            Platform::LinuxAarch64,
            Platform::DarwinArm64,
        ] {
            assert_eq!(Platform::parse(platform.as_str()), Some(platform));
        }
        assert_eq!(Platform::parse("darwin-x86_64"), None);
    }

    #[test]
    fn checksum_must_name_the_requested_asset() {
        let name = "orbit-agent.tar.gz";
        let digest = "a".repeat(64);
        assert_eq!(
            parse_checksum(format!("{digest}  {name}\n").as_bytes(), name).unwrap(),
            digest
        );
        for wrong in [
            format!("{digest}  another.tar.gz"),
            format!("{digest}  {name}\n{digest}  {name}"),
        ] {
            assert!(parse_checksum(wrong.as_bytes(), name).is_err());
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rejected_asset_token_is_evicted_while_rate_limited_token_is_kept(
        _app: laravel::Application,
    ) {
        use laravel::http::client;
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
        use serde_json::json;

        store_app(TEST_KEY).await;
        let api = "https://api.github.com";
        let sha = "a".repeat(40);
        let name = Binary::Server(Server::Dns).asset(&sha);
        let digest = format!("{:x}", Sha256::digest(b"abc"));
        let settings = Settings::new("a/shop", "Required checks".into()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let expires = (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339();
        let mint_reply = |tok: &str| {
            json!({
                "token": tok,
                "permissions": {"contents": "read"},
                "expires_at": expires,
            })
        };
        let assets_reply = json!([
            {"id": 1, "name": name, "size": 3, "state": "uploaded"},
            {"id": 2, "name": format!("{name}.sha256"), "size": 99, "state": "uploaded"},
        ]);

        // 1. Warm the read cache via download_once, then hit a rate-limited 403 on release lookup.
        let http = client::fake()
            .with("*/installation", json!({"id": 5}))
            .with("*/access_tokens", mint_reply("asset-tok-1"))
            .with(
                "*/releases/tags/*",
                client::sequence()
                    .push(json!({"id": 1}))
                    .push(client::response().status(403).header("retry-after", "60")),
            )
            .with("*/releases/1/assets?*", assets_reply.clone())
            .with("*/releases/assets/2", format!("{digest}  {name}\n"))
            .with("*/releases/assets/1", "abc")
            .prevent_stray_requests();
        assert_eq!(
            settings
                .download_once(api, Binary::Server(Server::Dns), &sha, directory.path())
                .await
                .unwrap()
                .unwrap()
                .sha256,
            digest
        );
        assert_eq!(
            settings
                .download_once(api, Binary::Server(Server::Dns), &sha, directory.path())
                .await
                .unwrap_err(),
            GitHubError::Unavailable
        );
        http.assert_sent_count(7);
        drop(http);

        // Cached token is retained and secondary backoff still holds the next lookup back.
        let no_net = client::fake().prevent_stray_requests();
        assert_eq!(
            read_cache::resolve()
                .await
                .unwrap()
                .token(api, &settings.repository, Permission::Contents)
                .await
                .unwrap(),
            "asset-tok-1"
        );
        assert_eq!(
            settings
                .download_once(api, Binary::Server(Server::Dns), &sha, directory.path())
                .await
                .unwrap_err(),
            GitHubError::Unavailable
        );
        no_net.assert_sent_count(0);
        drop(no_net);

        // 2. Clear backoff, then reject the cached token with non-rate-limited 401 on tag lookup
        //    and non-rate-limited 403 on asset download: both evict and allow fresh recovery.
        orbit_github_api::GitHubApi::resolve_current()
            .await
            .clear_quotas();
        let http = client::fake()
            .with("*/installation", json!({"id": 5}))
            .with("*/access_tokens", mint_reply("asset-tok-2"))
            .with(
                "*/releases/tags/*",
                client::sequence()
                    .push(client::response().status(401).body("{}"))
                    .push(json!({"id": 1})),
            )
            .with("*/releases/1/assets?*", assets_reply.clone())
            .with("*/releases/assets/2", format!("{digest}  {name}\n"))
            .with("*/releases/assets/1", "abc")
            .prevent_stray_requests();
        assert_eq!(
            settings
                .download_once(api, Binary::Server(Server::Dns), &sha, directory.path())
                .await
                .unwrap_err(),
            DOWNLOAD_REFUSED
        );
        assert_eq!(
            settings
                .download_once(api, Binary::Server(Server::Dns), &sha, directory.path())
                .await
                .unwrap()
                .unwrap()
                .sha256,
            digest
        );
        // 1 rejected tag lookup + 1 installation + 1 fresh mint + 4 download requests.
        http.assert_sent_count(7);
        drop(http);

        let http = client::fake()
            .with("*/installation", json!({"id": 5}))
            .with("*/access_tokens", mint_reply("asset-tok-3"))
            .with("*/releases/tags/*", json!({"id": 1}))
            .with("*/releases/1/assets?*", assets_reply)
            .with("*/releases/assets/2", format!("{digest}  {name}\n"))
            .with(
                "*/releases/assets/1",
                client::sequence()
                    .push(client::response().status(403).body("{}"))
                    .push("abc"),
            )
            .prevent_stray_requests();
        assert_eq!(
            settings
                .download_once(api, Binary::Server(Server::Dns), &sha, directory.path())
                .await
                .unwrap_err(),
            DOWNLOAD_REFUSED
        );
        assert_eq!(
            settings
                .download_once(api, Binary::Server(Server::Dns), &sha, directory.path())
                .await
                .unwrap()
                .unwrap()
                .sha256,
            digest
        );
        // 4 calls in failed attempt + 1 installation + 1 fresh mint + 4 calls in recovered attempt.
        http.assert_sent_count(10);
    }

    use laravel::http::client;
    use serde_json::{Value, json};

    const API: &str = "https://api.github.com";
    const DNS: Binary = Binary::Server(Server::Dns);

    fn sha() -> String {
        "a".repeat(40)
    }

    async fn shop() -> Settings {
        use orbit_hub_test_support::github::{TEST_KEY, store_app};
        store_app(TEST_KEY).await;
        Settings::new("a/shop", "Required checks".into()).unwrap()
    }

    fn row(id: u64, name: &str) -> Value {
        json!({"id": id, "name": name, "size": 3, "state": "uploaded"})
    }

    /// Other builds' assets with these IDs.
    fn others(ids: std::ops::RangeInclusive<u64>) -> Vec<Value> {
        ids.map(|id| row(id, &format!("other-{id}"))).collect()
    }

    /// The binary and its checksum as the assets 901 and 902, which [`github`] serves.
    fn wanted() -> [Value; 2] {
        let name = DNS.asset(&sha());
        [row(901, &name), row(902, &format!("{name}.sha256"))]
    }

    fn minted(token: &str) -> Value {
        json!({
            "token": token, "permissions": {"contents": "read"},
            "expires_at": (chrono::Utc::now() + chrono::TimeDelta::minutes(55)).to_rfc3339(),
        })
    }

    /// GitHub with a listing that answers page N with the Nth entry, one answer after the other. Every page has an
    /// `ETag`, so a conditional read would show.
    fn github(pages: Vec<Vec<Vec<Value>>>) -> client::HttpFake {
        let name = DNS.asset(&sha());
        let tagged = |body: Value| client::response().header("etag", "\"v1\"").json(body);
        let mut http = client::fake()
            .with("*/installation", json!({"id": 5}))
            .with("*/access_tokens", minted("fixture"))
            .with("*/releases/tags/*", tagged(json!({"id": 1})))
            .with("*/releases/assets/901", "abc")
            .with(
                "*/releases/assets/902",
                format!("{:x}  {name}\n", Sha256::digest(b"abc")),
            );
        for (index, answers) in pages.into_iter().enumerate() {
            let mut page = client::sequence();
            for answer in answers {
                page = page.push(tagged(json!(answer)));
            }
            http = http.with(&format!("*/releases/1/assets?*&page={}", index + 1), page);
        }
        http.prevent_stray_requests()
    }

    fn page_reads(http: &client::HttpFake) -> Vec<String> {
        http.recorded()
            .iter()
            .filter_map(|(request, _)| Some(request.url().split_once("&page=")?.1.to_owned()))
            .collect()
    }

    /// One attempt: whether it found the binary.
    async fn attempt(settings: &Settings) -> Result<bool> {
        let directory = tempfile::tempdir().unwrap();
        settings
            .download_once(API, DNS, &sha(), directory.path())
            .await
            .map(|found| found.is_some())
    }

    /// The whole download, with its retries and its replaced token.
    async fn whole(settings: &Settings) -> Result<bool> {
        let directory = tempfile::tempdir().unwrap();
        settings
            .download(API, DNS, &sha(), directory.path())
            .await
            .map(|found| found.is_some())
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_name_on_two_listing_pages_is_read_again_and_never_from_the_cache(
        _app: laravel::Application,
    ) {
        let settings = shop().await;
        // The same asset moved on by an upload, and one that was replaced between the pages.
        for repeated in [row(100, "other-100"), row(700, "other-100")] {
            read_cache::resolve().await.unwrap().clear();
            let http = github(vec![
                vec![others(1..=100), others(1..=100)],
                vec![[vec![repeated], wanted().into()].concat(), wanted().into()],
            ]);
            assert_eq!(attempt(&settings).await, Err(GitHubError::Unavailable));
            assert_eq!(attempt(&settings).await, Ok(true));
            // A build that is found costs no further listing request.
            assert_eq!(page_reads(&http), ["1", "2", "1", "2"]);
            http.assert_not_sent(|request| {
                request.url().contains("/assets?") && request.header("if-none-match").is_some()
            });
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_build_that_slipped_past_a_page_boundary_is_not_taken_for_absent(
        _app: laravel::Application,
    ) {
        let settings = shop().await;
        let [binary, checksum] = wanted();
        // Either of the two is the first of page two until `other-1` goes, and then the last of page one.
        for (skipped, left) in [(binary.clone(), checksum.clone()), (checksum, binary)] {
            read_cache::resolve().await.unwrap().clear();
            let after = [others(2..=100), vec![skipped]].concat();
            let pages = || {
                vec![
                    vec![others(1..=100), after.clone(), after.clone()],
                    vec![vec![left.clone()], vec![left.clone()]],
                ]
            };
            let http = github(pages());
            assert_eq!(attempt(&settings).await, Err(GitHubError::Unavailable));
            assert_eq!(attempt(&settings).await, Ok(true));
            assert_eq!(page_reads(&http), ["1", "2", "1", "1", "2"]);
            drop(http);

            // The lookups tell it from absence as well.
            let _http = github(pages());
            assert_eq!(
                settings.checksum(API, DNS, &sha()).await,
                Err(GitHubError::Unavailable)
            );
            assert!(settings.checksum(API, DNS, &sha()).await.unwrap().is_some());
        }
        // Between the first two of three pages, where the second one reads the same twice.
        let second = || others(102..=201);
        let http = github(vec![
            vec![
                others(1..=100),
                [others(2..=100), vec![row(101, "x")]].concat(),
            ],
            vec![second(), second()],
            vec![others(202..=203)],
        ]);
        assert_eq!(attempt(&settings).await, Err(GitHubError::Unavailable));
        assert_eq!(page_reads(&http), ["1", "2", "3", "1"]);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_build_missing_from_a_steady_listing_is_absent(_app: laravel::Application) {
        let settings = shop().await;
        let twice = |page: Vec<Value>| vec![page.clone(), page];
        for (pages, reads) in [
            // One page is one answer: there is nothing to compare.
            (vec![vec![others(1..=3)]], &["1"][..]),
            (vec![twice(others(1..=100)), vec![vec![]]], &["1", "2", "1"]),
            (
                vec![
                    twice(others(1..=100)),
                    twice(others(101..=200)),
                    vec![others(201..=221)],
                ],
                &["1", "2", "3", "1", "2"],
            ),
        ] {
            let http = github(pages.clone());
            assert_eq!(attempt(&settings).await, Ok(false));
            assert_eq!(page_reads(&http), reads);
            drop(http);
            let _http = github(pages);
            assert_eq!(settings.hub_published(API, &sha()).await, Ok(false));
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_truncated_or_impossible_listing_is_refused_at_once(_app: laravel::Application) {
        let settings = shop().await;
        let ten_full = (0..10)
            .map(|page| vec![others(page * 100 + 1..=page * 100 + 100)])
            .collect();
        for (pages, reads) in [
            (ten_full, 10),
            (vec![vec![others(1..=101)]], 1),
            // One answer that names an asset twice is no shift between two.
            (vec![vec![[others(1..=2), others(2..=2)].concat()]], 1),
        ] {
            let http = github(pages);
            assert_eq!(whole(&settings).await, Err(DOWNLOAD_REFUSED));
            assert_eq!(page_reads(&http).len(), reads);
        }
    }

    /// The bearer tokens sent to the release's routes, without repeats in a row.
    fn tokens_used(http: &client::HttpFake) -> Vec<String> {
        let mut tokens: Vec<_> = http
            .recorded()
            .iter()
            .filter(|(request, _)| request.url().contains("/releases/"))
            .map(|(request, _)| request.header("authorization").unwrap().to_owned())
            .collect();
        tokens.dedup();
        tokens
    }

    fn mints(http: &client::HttpFake) -> usize {
        http.recorded()
            .iter()
            .filter(|(request, _)| request.url().ends_with("/access_tokens"))
            .count()
    }

    /// Puts `cached` into the read cache, then answers with one page and, first of all, with `faults`.
    async fn with_cached_token(
        faults: Vec<(&str, client::Sequence)>,
        mint: client::Sequence,
    ) -> client::HttpFake {
        let cache = read_cache::resolve().await.unwrap();
        cache.clear();
        {
            let _http = client::fake()
                .with("*/installation", json!({"id": 5}))
                .with("*/access_tokens", minted("cached"))
                .prevent_stray_requests();
            let repository = Repository::parse("a/shop").unwrap();
            cache
                .token(API, &repository, Permission::Contents)
                .await
                .unwrap();
        }
        let name = DNS.asset(&sha());
        let mut http = client::fake();
        for (url, answers) in faults {
            http = http.with(url, answers);
        }
        http.with("*/installation", json!({"id": 5}))
            .with("*/access_tokens", mint)
            .with("*/releases/tags/*", json!({"id": 1}))
            .with("*/releases/1/assets?*", json!(wanted()))
            .with("*/releases/assets/901", "abc")
            .with(
                "*/releases/assets/902",
                format!("{:x}  {name}\n", Sha256::digest(b"abc")),
            )
            .prevent_stray_requests()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_rejected_cached_token_is_replaced_once_and_a_fresh_one_never(
        _app: laravel::Application,
    ) {
        let settings = shop().await;
        let rejected = |status: u16| client::response().status(status).body("{}");
        let fresh = || client::sequence().push(minted("fresh"));
        for (url, answer) in [
            ("*/releases/tags/*", json!({"id": 1}).to_string()),
            ("*/releases/1/assets?*", json!(wanted()).to_string()),
            (
                "*/releases/assets/902",
                format!("{:x}  {}\n", Sha256::digest(b"abc"), DNS.asset(&sha())),
            ),
            ("*/releases/assets/901", "abc".to_owned()),
        ] {
            for status in [401, 403] {
                let once = client::sequence()
                    .push(rejected(status))
                    .push(client::response().body(answer.clone()));
                let http = with_cached_token(vec![(url, once)], fresh()).await;
                assert_eq!(whole(&settings).await, Ok(true), "{url} {status}");
                assert_eq!(tokens_used(&http), ["Bearer cached", "Bearer fresh"]);
                assert_eq!(mints(&http), 1);
                drop(http);

                // The fresh token is rejected as well, so it was not the token.
                let twice = client::sequence()
                    .push(rejected(status))
                    .push(rejected(status));
                let http = with_cached_token(vec![(url, twice)], fresh()).await;
                assert_eq!(
                    whole(&settings).await,
                    Err(DOWNLOAD_REFUSED),
                    "{url} {status}"
                );
                assert_eq!(tokens_used(&http), ["Bearer cached", "Bearer fresh"]);
                assert_eq!(mints(&http), 1);
            }
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn an_outage_while_a_cached_token_is_replaced_is_retried(_app: laravel::Application) {
        let settings = shop().await;
        let http = with_cached_token(
            vec![(
                "*/releases/tags/*",
                client::sequence().push(401).push(json!({"id": 1})),
            )],
            client::sequence().push(503).push(minted("fresh")),
        )
        .await;
        assert_eq!(whole(&settings).await, Ok(true));
        assert_eq!(tokens_used(&http), ["Bearer cached", "Bearer fresh"]);
        assert_eq!(mints(&http), 2);
    }

    /// The second attempt finds the token of the first in the cache. It is this download's own, so it is not replaced.
    #[laravel::test(app = crate::app::testing)]
    async fn a_download_never_replaces_the_token_it_minted(_app: laravel::Application) {
        let settings = shop().await;
        let http = client::fake()
            .with("*/installation", json!({"id": 5}))
            .with("*/access_tokens", minted("fresh"))
            .with("*/releases/tags/*", client::sequence().push(503).push(401))
            .prevent_stray_requests();
        assert_eq!(whole(&settings).await, Err(DOWNLOAD_REFUSED));
        assert_eq!(mints(&http), 1);
    }

    #[test]
    fn a_busy_storage_is_an_outage_and_its_refusal_is_none() {
        let answer = |status: u16, header: Option<(&str, &str)>| {
            let mut answer = axum::http::Response::builder().status(status);
            if let Some((name, value)) = header {
                answer = answer.header(name, value);
            }
            let answer = answer.body("raw storage body").unwrap();
            storage_download(Response::from(answer)).err()
        };
        let retry_after = Some(("retry-after", "30"));
        let spent = Some(("x-ratelimit-remaining", "0"));
        for (status, header, error, text) in [
            (408, None, GitHubError::Unavailable, "HTTP 408"),
            (429, None, GitHubError::Unavailable, "HTTP 429"),
            (500, None, GitHubError::Unavailable, "HTTP 500"),
            (503, retry_after, GitHubError::Unavailable, "HTTP 503"),
            (
                429,
                retry_after,
                GitHubError::Unavailable,
                "HTTP 429, rate limited",
            ),
            (
                403,
                retry_after,
                GitHubError::Unavailable,
                "HTTP 403, rate limited",
            ),
            (
                403,
                spent,
                GitHubError::Unavailable,
                "HTTP 403, rate limited",
            ),
            (403, None, DOWNLOAD_REFUSED, "HTTP 403"),
            (
                403,
                Some(("x-ratelimit-remaining", "10")),
                DOWNLOAD_REFUSED,
                "HTTP 403",
            ),
            (404, None, DOWNLOAD_REFUSED, "HTTP 404"),
        ] {
            let failure = answer(status, header).unwrap();
            assert_eq!(failure.error, error, "{status} {header:?}");
            assert_eq!(failure.to_string(), format!("asset storage: {text}"));
            // The storage never saw the token, so its 403 says nothing about it.
            assert!(!failure.rejects_token());
        }
        assert!(answer(200, None).is_none());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_failure_names_its_stage_and_nothing_that_was_sent(_app: laravel::Application) {
        let builds = unopened(API);
        for (status, location, error, text) in [
            (
                302,
                "https://127.0.0.1:1/asset?sig=synthetic-signature",
                GitHubError::Unavailable,
                "asset storage: no complete answer",
            ),
            (
                302,
                "http://127.0.0.1:1/asset?sig=synthetic-signature",
                DOWNLOAD_REFUSED,
                "asset download: invalid redirect",
            ),
            (404, "", DOWNLOAD_REFUSED, "asset download: HTTP 404"),
        ] {
            let _http = client::fake()
                .with(
                    "*/releases/assets/1",
                    client::response()
                        .status(status)
                        .header("location", location)
                        .body("raw github body"),
                )
                .prevent_stray_requests();
            let failure = builds.download_asset(&uploaded(1, "orbit-hub"), 99).await;
            let failure = failure.err().unwrap();
            assert_eq!(failure.error, error);
            assert_eq!(failure.to_string(), text);
            for secret in ["synthetic-signature", "raw github body", "fixture"] {
                assert!(!format!("{failure:?}").contains(secret));
            }
        }
        // An error that already names its cause stays as it is.
        assert_eq!(
            Failure::from(CHECKSUM_MISMATCH).to_string(),
            CHECKSUM_MISMATCH.to_string()
        );
        for (cause, text) in [
            (Cause::Drift, "asset listing: changed while it was read"),
            (Cause::TooManyAssets, "asset listing: too many assets"),
        ] {
            assert_eq!(Failure::refused(Stage::Listing, cause).to_string(), text);
        }
    }
}
