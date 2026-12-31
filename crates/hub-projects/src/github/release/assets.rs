use std::collections::HashMap;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::time::Duration;

use orbit_github_api::{CachePolicy, GitHubApi, Priority, RequestSpec};
use reqwest::{Client, Method, Response, StatusCode, Url, header};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use zeroize::Zeroizing;

use super::super::read_cache::{self, Permission};
use super::super::{PAGE_SIZE, PAGES, Repository, TokenError, transient_error, transient_status};
use super::{BUILDS_TAG, GitHubError, Result, Settings, valid_sha};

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
}

impl Builds {
    pub(super) async fn open(settings: &Settings, api: &str, token: String) -> Result<Self> {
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
        };
        let response = builds
            .get_json(&format!("/releases/tags/{BUILDS_TAG}"))
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(builds);
        }
        let release: Release = json(&response)?;
        for page in 1..=PAGES {
            let path = format!(
                "/releases/{}/assets?per_page={PAGE_SIZE}&page={page}",
                release.id
            );
            let assets: Vec<Asset> = json(&builds.get_json(&path).await?)?;
            if assets.len() > PAGE_SIZE {
                return Err(DOWNLOAD_REFUSED);
            }
            let more = assets.len() == PAGE_SIZE;
            for asset in assets.into_iter().filter(|asset| asset.state == "uploaded") {
                if builds.assets.insert(asset.name.clone(), asset).is_some() {
                    return Err(DOWNLOAD_REFUSED);
                }
            }
            if !more {
                return Ok(builds);
            }
        }
        // A truncated listing cannot prove absence.
        Err(DOWNLOAD_REFUSED)
    }

    fn url(&self, path: &str) -> String {
        format!(
            "{}{}/{}",
            self.api,
            self.repository.path(),
            path.trim_start_matches('/')
        )
    }

    async fn get_json(&self, path: &str) -> Result<orbit_github_api::Response> {
        let api = GitHubApi::resolve_current().await;
        let response = api
            .send(
                RequestSpec::new("release.assets", Method::GET, self.url(path))
                    .bearer_token(self.token.as_str())
                    .priority(Priority::Background)
                    .cache(CachePolicy::Conditional)
                    .body_limit(super::super::BODY_LIMIT),
            )
            .await
            .map_err(|error| request_error(&error))?;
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

    async fn download_asset(&self, asset: &Asset, max_inline: usize) -> Result<AssetDownload> {
        let api = GitHubApi::resolve_current().await;
        let response = api
            .send(self.asset_request(asset, max_inline))
            .await
            .map_err(|error| request_error(&error))?;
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

    async fn checksum(&self, asset: &Asset, checksum: &Asset) -> Result<String> {
        let bytes = match self.download_asset(checksum, MAX_CHECKSUM as usize).await? {
            AssetDownload::Inline(bytes) => bytes,
            AssetDownload::Stream(response) => {
                orbit_http::read_bounded_bytes(response, MAX_CHECKSUM as usize)
                    .await
                    .map_err(|error| match error {
                        orbit_http::BodyError::Transport(_) => GitHubError::Unavailable,
                        _ => DOWNLOAD_REFUSED,
                    })?
            }
        };
        parse_checksum(&bytes, &asset.name)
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
async fn download_token(settings: &Settings, api: &str) -> Result<String> {
    read_cache::resolve()
        .await?
        .token_with_installation(api, &settings.repository, Permission::Contents)
        .await
        .map(|(token, _)| token)
        .map_err(|error| match error {
            TokenError::Refused => DOWNLOAD_REFUSED,
            error => error.into(),
        })
}

fn json<T: serde::de::DeserializeOwned>(response: &orbit_github_api::Response) -> Result<T> {
    if response.status() != StatusCode::OK {
        return Err(answer_error(
            response.status(),
            response.rate_limit().is_some(),
        ));
    }
    response.json().map_err(|_| DOWNLOAD_REFUSED)
}

async fn follow_download(
    client: &Client,
    response: orbit_github_api::Response,
) -> Result<AssetDownload> {
    if matches!(
        response.status(),
        StatusCode::FOUND | StatusCode::TEMPORARY_REDIRECT
    ) {
        let storage = storage_request(client, response.headers())
            .ok_or(DOWNLOAD_REFUSED)?
            .send()
            .await
            .map_err(|_| GitHubError::Unavailable)?;
        if storage.status() != StatusCode::OK {
            return Err(answer_error(storage.status(), false));
        }
        return Ok(AssetDownload::Stream(storage));
    }
    if response.status() != StatusCode::OK {
        return Err(answer_error(
            response.status(),
            response.rate_limit().is_some(),
        ));
    }
    Ok(AssetDownload::Inline(response.into_body()))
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
    async fn builds(&self, api: &str) -> Result<Builds> {
        Builds::open(self, api, download_token(self, api).await?).await
    }

    /// Only publication is a precondition. Size, digest and contents are checked by the release job.
    pub async fn hub_published(&self, api: &str, sha: &str) -> Result<bool> {
        Ok(self
            .builds(api)
            .await
            .map_err(lookup_error)?
            .uploaded_pair(Binary::Hub, sha)
            .is_some())
    }

    pub async fn checksum(&self, api: &str, binary: Binary, sha: &str) -> Result<Option<String>> {
        let builds = self.builds(api).await.map_err(lookup_error)?;
        let Some((asset, checksum)) = builds.pair(binary, sha) else {
            return Ok(None);
        };
        builds
            .checksum(asset, checksum)
            .await
            .map(Some)
            .map_err(lookup_error)
    }

    /// Download into a private temporary file and verify before making the file available. A download that GitHub or
    /// the network broke off, or that takes longer than [`DOWNLOAD_TIMEOUT`], starts over up to three times and ends as
    /// [`GitHubError::Unavailable`]. Anything else, such as a refusal ([`DOWNLOAD_REFUSED`]) or a wrong checksum, fails
    /// at once.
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
        retry_unavailable(|| within_deadline(self.download_once(api, binary, sha, directory))).await
    }

    async fn download_once(
        &self,
        api: &str,
        binary: Binary,
        sha: &str,
        directory: &Path,
    ) -> Result<Option<Download>> {
        let builds = self.builds(api).await?;
        let Some((asset, checksum)) = builds.pair(binary, sha) else {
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
                    .map_err(|_| GitHubError::Unavailable)?
                {
                    size += chunk.len() as u64;
                    if size > asset.size {
                        return Err(CHECKSUM_MISMATCH);
                    }
                    digest.update(&chunk);
                    out.write_all(&chunk).await.map_err(|_| STORAGE_FAILED)?;
                }
            }
        }
        out.flush().await.map_err(|_| STORAGE_FAILED)?;
        if size != asset.size || format!("{:x}", digest.finalize()) != sha256 {
            return Err(CHECKSUM_MISMATCH);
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
            assert_eq!(download.err(), Some(error), "asset {status}");
            if status != 302 {
                let listing = builds.get_json("/releases/tags/builds-main").await.unwrap();
                assert_eq!(json::<Release>(&listing).err(), Some(error), "{status}");
            }
        }
        // An answer that is no JSON, and one that is not GitHub's.
        for body in ["<html>", "{}"] {
            let _http = client::fake()
                .with("*/releases/*", client::response().body(body))
                .prevent_stray_requests();
            let listing = unopened("https://api.github.com")
                .get_json("/releases/tags/builds-main")
                .await
                .unwrap();
            assert_eq!(json::<Release>(&listing).err(), Some(DOWNLOAD_REFUSED));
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
}
