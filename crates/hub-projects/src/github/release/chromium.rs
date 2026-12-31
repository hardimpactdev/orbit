//! Fail-closed GitHub CI provenance verification, fixed upstream download, narrow single-repo
//! release publishing, and unauthenticated public download verification for the pinned Conn
//! Chromium (CEF) runtime.
//!
//! Aligns strictly with `.github/workflows/ci.yml`, `tools/ci-plan/apple_signing_plan.py`, and
//! `conn/apps/gpui/scripts/chromium-pin.json`:
//! - Detects the positive `'Authorize pinned Chromium runtime'` step strictly after
//!   `'Verify every stage'` inside hosted `Required checks` (with hosted `Checks verdict` in the
//!   same latest `(run_id, run_attempt)` of `.github/workflows/ci.yml` on a `push` to protected
//!   `refs/heads/main` on `hardimpactdev/orbit`).
//! - Walks strictly along the first-parent `refs/heads/main` chain (`parents[0]`) and locates the
//!   exact first-parent merge/push commit where `conn/apps/gpui/scripts/chromium-pin.json`
//!   transitioned to the compiled-in CEF policy via `O(log N)` bounded lookup (immune to 2-parent
//!   merge-queue graphs where `commits?path=...` returns the second-parent feature commit instead
//!   of the first-parent merge commit that ran canonical `main` CI).
//! - Verifies `conn/apps/gpui/scripts/chromium-pin.json` at both `refs/heads/main` head and the
//!   marker commit against the compiled-in CEF policy constants.
//! - Downloads the pinned upstream `.tar.bz2` from the fixed CEF CDN URL with zero credentials,
//!   HTTPS-only redirects, strict byte cap, bzip2 magic check, and constant-time SHA-256 check.
//! - Publishes strictly ONE asset (`CEF_ASSET_NAME`, no `.sha256` sidecar) to the dedicated
//!   `CEF_RELEASE_TAG` prerelease (`prerelease: true`, `make_latest: "false"`) using a separate
//!   single-repo `contents: write`-only GitHub App token for `hardimpactdev/orbit`, never
//!   overwriting an existing asset and always verifying the public unauthenticated download.

use std::io::Write as _;
use std::path::Path;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, TimeDelta, Utc};
use data_encoding::HEXLOWER;
use laravel::http::client::reqwest::{Client, Method, Response, StatusCode, Url, header};
use orbit_hub_core::api::constant_time_eq;
use orbit_hub_core::db::github as db_github;
use orbit_proto::macos_signing::Sha256Hex;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

use super::super::checks::valid_sha;
use super::super::repository::{Commit, repository_installation};
use super::super::{
    Credentials, GitHubError, PAGE_SIZE, Repository, Result, ok_json, request, send,
};
use super::{BRANCH, Permission, Settings, evict_if_rejected, send_cached, token};

/// Sole repository approved for pinned Chromium runtime signing and release publication.
pub const CHROMIUM_APPROVED_REPOSITORY: &str = "hardimpactdev/orbit";

/// Canonical workflow path permitted to authorize pinned Chromium runtime delivery.
pub const CHROMIUM_WORKFLOW_PATH: &str = ".github/workflows/ci.yml";

/// Workflow filename segment used for GitHub's `/actions/workflows/{id}/runs` API.
const CHROMIUM_WORKFLOW_FILE: &str = "ci.yml";

/// Repository path of the pinned Chromium runtime JSON file.
pub const CHROMIUM_PIN_PATH: &str = "conn/apps/gpui/scripts/chromium-pin.json";

/// Job name for the complete check verdict gate in `.github/workflows/ci.yml`.
pub const CHECKS_VERDICT_JOB_NAME: &str = "Checks verdict";

/// Job name for the required checks gate in `.github/workflows/ci.yml`.
pub const REQUIRED_CHECKS_JOB_NAME: &str = "Required checks";

/// Step inside `Required checks` that enforces every CI stage succeeded.
pub const VERIFY_EVERY_STAGE_STEP_NAME: &str = "Verify every stage";

/// Positive authorization marker step inside `Required checks` for a new Chromium pin.
pub const AUTHORIZE_CHROMIUM_STEP_NAME: &str = "Authorize pinned Chromium runtime";

/// Official Spotify CEF binary distribution CDN origin.
pub const CEF_CDN_BASE: &str = "https://cef-builds.spotifycdn.com";

/// Public GitHub web download origin.
pub const PUBLIC_GITHUB_BASE: &str = "https://github.com";

/// Allowed GitHub-hosted runner labels for `Checks verdict` and `Required checks`.
const HOSTED_LINUX_LABELS: &[&str] = &["ubuntu-24.04"];

/// Maximum first-parent `refs/heads/main` pages walked when proving ancestry and locating the
/// transition merge commit (3 x 100 commits max, preventing huge lookbacks or API rate spikes).
const MAX_MAIN_ANCESTRY_PAGES: usize = 3;

/// Maximum HTTP redirects permitted on unauthenticated upstream or public download fetches.
const MAX_PUBLIC_REDIRECTS: usize = 5;

/// Maximum `chromium-pin.json` payload size (16 KiB).
const MAX_PIN_FILE_BYTES: usize = 16 * 1024;

/// Bzip2 file header magic (`BZh`).
const BZIP2_MAGIC: [u8; 3] = *b"BZh";

/// Maximum signed Chromium runtime ZIP size (256 MiB) matching the CEF-only runtime contract.
pub const MAX_SIGNED_CHROMIUM_ZIP_BYTES: u64 = 256 * 1024 * 1024;

/// Local ZIP file header magic (`PK\x03\x04`).
const ZIP_LOCAL_HEADER_MAGIC: [u8; 4] = *b"PK\x03\x04";

/// Compiled-in pinned Chromium (CEF) policy values supplied by core/proto.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromiumPinPolicy {
    pub cef_version: String,
    pub platform: String,
    pub upstream_sha256: String,
    pub upstream_bytes: u64,
    pub release_tag: String,
    pub asset_name: String,
}

impl ChromiumPinPolicy {
    /// Validates internal invariants of the compiled-in pin policy.
    pub fn validate(&self) -> std::result::Result<(), &'static str> {
        let expected_tag = chromium_release_tag(&self.cef_version)
            .ok_or("invalid CEF_VERSION format for Chromium release tag")?;
        if self.platform != "macosarm64" {
            return Err("CEF_PLATFORM must be macosarm64");
        }
        if Sha256Hex::parse(&self.upstream_sha256).is_none()
            || self.upstream_sha256.bytes().any(|b| b.is_ascii_uppercase())
        {
            return Err("CEF_UPSTREAM_SHA256 must be 64 lowercase hex chars");
        }
        if self.upstream_bytes == 0 {
            return Err("CEF_UPSTREAM_BYTES must be positive");
        }
        if self.release_tag != expected_tag {
            return Err("CEF_RELEASE_TAG disagrees with CEF_VERSION");
        }
        if self.asset_name.is_empty()
            || self.asset_name.contains('/')
            || self.asset_name.contains('\\')
            || !self.asset_name.ends_with(".zip")
        {
            return Err("CEF_ASSET_NAME must be a flat .zip filename");
        }
        Ok(())
    }

    /// Full 64-char lowercase hex `SHA-256(CEF_VERSION + NUL + CEF_PLATFORM)`.
    #[must_use]
    pub fn pin_digest_hex(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.cef_version.as_bytes());
        hasher.update([0u8]);
        hasher.update(self.platform.as_bytes());
        HEXLOWER.encode(&hasher.finalize())
    }

    /// Canonical primary durable idempotency key strictly bound to `(CEF_VERSION, CEF_PLATFORM)`:
    /// `auto:chromium:<full 64 lowerhex sha256(CEF_VERSION + NUL + CEF_PLATFORM)>`.
    #[must_use]
    pub fn idempotency_key(&self) -> String {
        format!("auto:chromium:{}", self.pin_digest_hex())
    }

    /// Fixed official upstream CEF `.tar.bz2` archive filename.
    #[must_use]
    pub fn upstream_filename(&self) -> String {
        format!(
            "cef_binary_{}_{}_minimal.tar.bz2",
            self.cef_version, self.platform
        )
    }

    /// Fixed official upstream CEF CDN URL (`+` percent-encoded as `%2B`).
    #[must_use]
    pub fn upstream_url(&self) -> String {
        self.upstream_url_with_base(CEF_CDN_BASE)
    }

    /// Upstream CEF CDN URL against an explicit base origin (used in tests).
    #[must_use]
    pub fn upstream_url_with_base(&self, base: &str) -> String {
        format!(
            "{}/{}",
            base.trim_end_matches('/'),
            self.upstream_filename().replace('+', "%2B")
        )
    }

    /// Fixed public GitHub release download URL for the signed Chromium runtime ZIP.
    #[must_use]
    pub fn public_download_url(&self) -> String {
        self.public_download_url_with_base(PUBLIC_GITHUB_BASE)
    }

    /// Public GitHub release download URL against an explicit base origin (used in tests).
    #[must_use]
    pub fn public_download_url_with_base(&self, base: &str) -> String {
        format!(
            "{}/{CHROMIUM_APPROVED_REPOSITORY}/releases/download/{}/{}",
            base.trim_end_matches('/'),
            self.release_tag,
            self.asset_name
        )
    }
}

/// Derives the canonical release tag (`cef-<ver>-g<rev>`) from a validated CEF version string
/// matching `tools/ci-plan/apple_signing_plan.py::chromium_release_tag`.
#[must_use]
pub fn chromium_release_tag(cef_version: &str) -> Option<String> {
    let (ver, rest) = cef_version.split_once("+g")?;
    let (rev, chromium) = rest.split_once("+chromium-")?;
    if !is_dot_digits(ver, 3) || !is_dot_digits(chromium, 4) {
        return None;
    }
    if rev.len() < 7 || !rev.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    Some(format!("cef-{ver}-g{rev}"))
}

fn is_dot_digits(text: &str, parts: usize) -> bool {
    let split: Vec<&str> = text.split('.').collect();
    split.len() == parts
        && split
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

/// Parsed `conn/apps/gpui/scripts/chromium-pin.json` (exact 4 keys, strict types).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChromiumPinFile {
    pub cef_version: String,
    pub platform: String,
    pub upstream_sha256: String,
    pub upstream_bytes: u64,
}

impl ChromiumPinFile {
    /// Validates `chromium-pin.json` contents against the strict pin schema.
    pub fn parse(raw: &[u8]) -> std::result::Result<Self, String> {
        if raw.is_empty() || raw.len() > MAX_PIN_FILE_BYTES {
            return Err(format!(
                "{CHROMIUM_PIN_PATH} size {} must be within 1..={MAX_PIN_FILE_BYTES}",
                raw.len()
            ));
        }
        let pin: Self = serde_json::from_slice(raw)
            .map_err(|err| format!("invalid {CHROMIUM_PIN_PATH} JSON: {err}"))?;
        if chromium_release_tag(&pin.cef_version).is_none() {
            return Err(format!(
                "{CHROMIUM_PIN_PATH}: invalid cef_version {:?}",
                pin.cef_version
            ));
        }
        if pin.platform != "macosarm64" {
            return Err(format!(
                "{CHROMIUM_PIN_PATH}: platform must be 'macosarm64', got {:?}",
                pin.platform
            ));
        }
        if Sha256Hex::parse(&pin.upstream_sha256).is_none()
            || pin.upstream_sha256.bytes().any(|b| b.is_ascii_uppercase())
        {
            return Err(format!(
                "{CHROMIUM_PIN_PATH}: upstream_sha256 must be 64 lowercase hex chars"
            ));
        }
        if pin.upstream_bytes == 0 {
            return Err(format!(
                "{CHROMIUM_PIN_PATH}: upstream_bytes must be positive"
            ));
        }
        Ok(pin)
    }

    /// True iff all four pinned fields match the compiled-in [`ChromiumPinPolicy`].
    #[must_use]
    pub fn matches_policy(&self, policy: &ChromiumPinPolicy) -> bool {
        self.cef_version == policy.cef_version
            && self.platform == policy.platform
            && constant_time_eq(
                self.upstream_sha256.as_bytes(),
                policy.upstream_sha256.as_bytes(),
            )
            && self.upstream_bytes == policy.upstream_bytes
    }
}

/// Verified canonical CI authorization for the pinned Chromium runtime on `refs/heads/main`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedChromiumRelease {
    pub repository: String,
    pub repository_id: i64,
    pub source_commit: String,
    pub workflow_path: String,
    pub run_id: i64,
    pub run_number: i64,
    pub run_attempt: u32,
    pub checks_verdict_job_id: i64,
    pub required_checks_job_id: i64,
    pub pin: ChromiumPinFile,
}

/// Truthful fail-closed verification refusal for a detected Chromium CI candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromiumVerificationError {
    pub code: &'static str,
    pub source_commit: Option<String>,
    pub run_id: Option<i64>,
    pub run_attempt: Option<u32>,
    pub message: String,
}

impl std::fmt::Display for ChromiumVerificationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ChromiumVerificationError {}

/// Outcome of inspecting `refs/heads/main` for the compiled-in Chromium runtime pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChromiumDiscovery {
    /// Current `refs/heads/main` has no matching active Chromium pin authorization (either pin does
    /// not match compiled policy or no positive marker exists for this pin).
    None,
    /// Verified canonical CI authorization for the compiled-in Chromium pin.
    Candidate(VerifiedChromiumRelease),
    /// A matching pin commit failed CI provenance, hosted runner, attempt, or step verification.
    Rejected(ChromiumVerificationError),
}

/// Snapshot of one `refs/heads/main` inspection pass for the pinned Chromium runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChromiumInspection {
    pub branch_head: String,
    /// Ordered first-parent commits on `refs/heads/main`, newest first (`[0] == branch_head`).
    pub main_commits: Vec<String>,
    pub discovery: ChromiumDiscovery,
}

impl ChromiumInspection {
    /// Returns `true` when `newer` is proven on `main_commits` to equal or descend from `older`.
    #[must_use]
    pub fn is_same_or_descendant_on_main(&self, newer: &str, older: &str) -> bool {
        let newer_pos = self.main_commits.iter().position(|sha| sha == newer);
        let older_pos = self.main_commits.iter().position(|sha| sha == older);
        matches!((newer_pos, older_pos), (Some(n), Some(o)) if n <= o)
    }
}

/// Verified upstream `.tar.bz2` archive staged in a private `0700` temporary file.
#[derive(Debug)]
pub struct DownloadedUpstreamTarball {
    pub file: NamedTempFile,
    pub bytes: u64,
    pub sha256: Sha256Hex,
}

/// Error downloading or verifying the pinned upstream CEF `.tar.bz2` archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpstreamDownloadError {
    /// Transient transport, timeout, or upstream 5xx/429 failure.
    Unavailable(String),
    /// Fail-closed integrity, URL, redirect, magic, size, or SHA-256 refusal.
    Integrity { code: &'static str, message: String },
}

impl std::fmt::Display for UpstreamDownloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(msg) => f.write_str(msg),
            Self::Integrity { code, message } => write!(f, "{code}: {message}"),
        }
    }
}

impl std::error::Error for UpstreamDownloadError {}

/// Minimum age before an interrupted 0-byte `state == "starter"` release asset owned by this
/// Hub's GitHub App bot is considered definitively stale and eligible for cleanup before retry
/// (strictly greater than the 5-minute upload timeout so concurrent uploads are never touched).
const STALE_STARTER_AGE: Duration = Duration::from_secs(10 * 60);

/// Current state of the dedicated Chromium GitHub release tag (`CEF_RELEASE_TAG`) on
/// `hardimpactdev/orbit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExistingChromiumRelease {
    /// No release exists yet for `CEF_RELEASE_TAG`.
    MissingRelease,
    /// Release exists for `CEF_RELEASE_TAG` (published, non-draft), but `CEF_ASSET_NAME` is not
    /// uploaded yet.
    MissingAsset { release_id: u64, upload_url: String },
    /// Release has a fresh 0-byte `starter` asset owned by this Hub's GitHub App bot (potentially
    /// a concurrent upload in flight). Caller must schedule a transient retry and NEVER delete it.
    PendingStarterAsset { release_id: u64, asset_id: u64 },
    /// Release has a definitively stale (>= 10 min old) 0-byte `starter` asset owned by this Hub's
    /// GitHub App bot left behind by an interrupted upload. Eligible for recheck-then-delete
    /// cleanup before uploading verified retained bytes.
    StaleStarterAsset {
        release_id: u64,
        asset_id: u64,
        upload_url: String,
    },
    /// Release and `CEF_ASSET_NAME` already exist on GitHub. Must NEVER be overwritten; caller
    /// must verify the public download bytes against the Hub's verified retained signed ZIP.
    AssetPresent {
        release_id: u64,
        asset_id: u64,
        size: u64,
        browser_download_url: String,
    },
}

/// Result of publishing the single signed Chromium runtime asset to `CEF_RELEASE_TAG`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedChromiumAsset {
    pub release_id: u64,
    pub asset_id: u64,
    pub asset_name: String,
    pub size: u64,
    pub browser_download_url: String,
    /// `true` if the asset already existed (e.g. concurrent race) and was NOT re-uploaded.
    pub already_existed: bool,
}

/// Error during Chromium release inspection, narrow publication, or public download verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChromiumPublishError {
    /// Transient GitHub API / network / 5xx / timeout error (safe to retry later).
    Unavailable(String),
    /// GitHub App token lacked `contents: write` or returned unexpected extra write permissions.
    AuthRefused { code: &'static str, message: String },
    /// Existing GitHub release/asset state is malformed (draft, duplicate, wrong tag/state).
    InvalidReleaseState { code: &'static str, message: String },
    /// Publicly downloaded bytes on GitHub disagreed with the verified signed ZIP (fail closed!).
    PublishedAssetMismatch {
        expected_sha256: String,
        actual_sha256: String,
        expected_bytes: u64,
        actual_bytes: u64,
    },
}

impl ChromiumPublishError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "macos_signing.publish_unavailable",
            Self::AuthRefused { code, .. } => code,
            Self::InvalidReleaseState { code, .. } => code,
            Self::PublishedAssetMismatch { .. } => "macos_signing.published_asset_mismatch",
        }
    }
}

impl std::fmt::Display for ChromiumPublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(msg) => f.write_str(msg),
            Self::AuthRefused { code, message } | Self::InvalidReleaseState { code, message } => {
                write!(f, "{code}: {message}")
            }
            Self::PublishedAssetMismatch {
                expected_sha256,
                actual_sha256,
                expected_bytes,
                actual_bytes,
            } => write!(
                f,
                "published Chromium release asset mismatch (expected {expected_bytes} bytes sha256={expected_sha256}, got {actual_bytes} bytes sha256={actual_sha256})"
            ),
        }
    }
}

impl std::error::Error for ChromiumPublishError {}

#[derive(Debug, Clone, Deserialize)]
struct RunRepository {
    id: i64,
    full_name: String,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowRunsPage {
    #[serde(default)]
    workflow_runs: Vec<WorkflowRun>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowRun {
    id: i64,
    run_number: i64,
    run_attempt: u32,
    path: String,
    event: String,
    head_branch: Option<String>,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
    repository: RunRepository,
    head_repository: Option<RunRepository>,
}

#[derive(Debug, Clone, Deserialize)]
struct JobsPage {
    #[serde(default)]
    total_count: usize,
    #[serde(default)]
    jobs: Vec<WorkflowJob>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowJob {
    id: i64,
    run_id: i64,
    run_attempt: u32,
    head_sha: String,
    name: String,
    status: String,
    conclusion: Option<String>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    labels: Vec<String>,
    runner_group_name: Option<String>,
    #[serde(default)]
    steps: Vec<WorkflowStep>,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkflowStep {
    name: String,
    status: String,
    conclusion: Option<String>,
    number: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
struct GitHubContentFile {
    #[serde(rename = "type")]
    kind: String,
    encoding: Option<String>,
    content: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct GitHubRelease {
    id: u64,
    tag_name: String,
    draft: bool,
    upload_url: String,
    #[serde(default)]
    assets: Vec<GitHubReleaseAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GitHubAssetUploader {
    login: String,
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct GitHubReleaseAsset {
    id: u64,
    name: String,
    state: String,
    size: u64,
    browser_download_url: String,
    #[serde(default)]
    created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    uploader: Option<GitHubAssetUploader>,
}

impl Settings {
    /// Inspects `refs/heads/main` on `hardimpactdev/orbit` for a positive, verified CI
    /// `'Authorize pinned Chromium runtime'` marker matching `policy`.
    ///
    /// Merge-queue and rate-limit safe:
    /// - Reads `chromium-pin.json` at `refs/heads/main` head first; if absent or already moved to
    ///   a different version/platform/digest, returns `ChromiumDiscovery::None` with zero Actions
    ///   API calls.
    /// - Follows strictly `parents[0]` (first-parent `refs/heads/main`) across at most
    ///   [`MAX_MAIN_ANCESTRY_PAGES`] pages and binary-searches (`O(log N)`) for the exact
    ///   first-parent merge/push commit where `chromium-pin.json` transitioned to `policy` (so
    ///   2-parent merge-queue commits are selected accurately instead of 2nd-parent PR feature
    ///   commits).
    pub async fn inspect_chromium_release(
        &self,
        api: &str,
        policy: &ChromiumPinPolicy,
    ) -> Result<ChromiumInspection> {
        if !self.matches_repository(CHROMIUM_APPROVED_REPOSITORY) {
            return Err(GitHubError::Invalid("chromium signing repository"));
        }
        if policy.validate().is_err() {
            return Err(GitHubError::Invalid("chromium pin policy"));
        }

        let read_token = Zeroizing::new(token(self, api, Permission::ReleaseRead).await?);
        let (branch_head, mut main_commits, mut next_parent) =
            fetch_main_first_parents(api, &self.repository, &read_token, BRANCH).await?;

        // Check `chromium-pin.json` at current `refs/heads/main` head first. If `main` has moved
        // to a different CEF version/platform/digest (or does not have the pin file), this
        // compiled-in pin is not active on `main`.
        let head_pin =
            match fetch_pin_file_at_ref(api, &self.repository, &read_token, &branch_head).await? {
                PinFileLookup::Missing => {
                    return Ok(ChromiumInspection {
                        branch_head,
                        main_commits,
                        discovery: ChromiumDiscovery::None,
                    });
                }
                PinFileLookup::Invalid(message) => {
                    return Ok(ChromiumInspection {
                        branch_head: branch_head.clone(),
                        main_commits,
                        discovery: ChromiumDiscovery::Rejected(ChromiumVerificationError {
                            code: "macos_signing.chromium_pin_invalid",
                            source_commit: Some(branch_head),
                            run_id: None,
                            run_attempt: None,
                            message,
                        }),
                    });
                }
                PinFileLookup::Valid(pin) => pin,
            };
        if !head_pin.matches_policy(policy) {
            return Ok(ChromiumInspection {
                branch_head,
                main_commits,
                discovery: ChromiumDiscovery::None,
            });
        }

        // Locate the exact first-parent `refs/heads/main` commit `k` where `chromium-pin.json`
        // transitioned to `policy` (`main_commits[k]` matches `policy` and `main_commits[k + 1]`
        // either lacks the pin file or has different pin values).
        let (transition_index, transition_pin) = match find_first_parent_pin_transition(
            api,
            &self.repository,
            &read_token,
            policy,
            head_pin,
            &mut main_commits,
            &mut next_parent,
        )
        .await?
        {
            TransitionLookup::Found { index, pin } => (index, pin),
            TransitionLookup::OutOfWindow => {
                return Ok(ChromiumInspection {
                    branch_head,
                    main_commits,
                    discovery: ChromiumDiscovery::None,
                });
            }
            TransitionLookup::Rejected(err) => {
                return Ok(ChromiumInspection {
                    branch_head,
                    main_commits,
                    discovery: ChromiumDiscovery::Rejected(err),
                });
            }
        };

        // In a batched merge-queue push, the transition commit `k` may not be the batch tip that
        // received GitHub Actions' `push` event. Walk `k, k - 1, ..., 0` to the FIRST first-parent
        // commit that has a canonical `ci.yml` main push run, verify the exact pin at that commit,
        // and verify its run + marker. Never skip past that first commit if its run is ineligible.
        let actions_token = Zeroizing::new(token(self, api, Permission::Actions).await?);
        let mut transition_pin = Some(transition_pin);
        for idx in (0..=transition_index).rev() {
            let candidate_sha = &main_commits[idx];
            let runs =
                list_commit_main_push_runs(api, &self.repository, &actions_token, candidate_sha)
                    .await?;
            if runs.is_empty() {
                continue;
            }

            let commit_pin = if idx == transition_index {
                transition_pin.take().expect("transition pin present once")
            } else {
                match fetch_pin_file_at_ref(api, &self.repository, &read_token, candidate_sha)
                    .await?
                {
                    PinFileLookup::Valid(pin) if pin.matches_policy(policy) => pin,
                    PinFileLookup::Valid(_) => {
                        return Ok(ChromiumInspection {
                            branch_head,
                            main_commits,
                            discovery: ChromiumDiscovery::None,
                        });
                    }
                    PinFileLookup::Missing => {
                        return Ok(ChromiumInspection {
                            branch_head,
                            main_commits,
                            discovery: ChromiumDiscovery::None,
                        });
                    }
                    PinFileLookup::Invalid(message) => {
                        return Ok(ChromiumInspection {
                            branch_head,
                            main_commits: main_commits.clone(),
                            discovery: ChromiumDiscovery::Rejected(ChromiumVerificationError {
                                code: "macos_signing.chromium_pin_invalid",
                                source_commit: Some(candidate_sha.clone()),
                                run_id: None,
                                run_attempt: None,
                                message,
                            }),
                        });
                    }
                }
            };

            return match verify_commit_chromium_marker_from_runs(
                api,
                &self.repository,
                &actions_token,
                candidate_sha,
                commit_pin,
                runs,
            )
            .await?
            {
                CommitMarkerCheck::NotAuthorized => Ok(ChromiumInspection {
                    branch_head,
                    main_commits,
                    discovery: ChromiumDiscovery::None,
                }),
                CommitMarkerCheck::Authorized(verified) => Ok(ChromiumInspection {
                    branch_head,
                    main_commits,
                    discovery: ChromiumDiscovery::Candidate(verified),
                }),
                CommitMarkerCheck::Rejected(err) => Ok(ChromiumInspection {
                    branch_head,
                    main_commits,
                    discovery: ChromiumDiscovery::Rejected(err),
                }),
            };
        }

        Ok(ChromiumInspection {
            branch_head,
            main_commits,
            discovery: ChromiumDiscovery::None,
        })
    }

    /// Inspects the dedicated Chromium release tag (`CEF_RELEASE_TAG`) on `hardimpactdev/orbit`
    /// using a read-only `contents: read` token.
    pub async fn inspect_chromium_release_asset(
        &self,
        api: &str,
        policy: &ChromiumPinPolicy,
    ) -> std::result::Result<ExistingChromiumRelease, ChromiumPublishError> {
        if !self.matches_repository(CHROMIUM_APPROVED_REPOSITORY) {
            return Err(ChromiumPublishError::AuthRefused {
                code: "macos_signing.policy_violation",
                message: "refusing Chromium release inspection for non-approved repository".into(),
            });
        }
        policy
            .validate()
            .map_err(|msg| ChromiumPublishError::InvalidReleaseState {
                code: "macos_signing.policy_violation",
                message: msg.to_owned(),
            })?;

        let expected_bot_login = stored_app_bot_login().await?;
        let read_token = Zeroizing::new(
            token(self, api, Permission::Contents)
                .await
                .map_err(map_github_read_err)?,
        );
        inspect_release_with_token(
            api,
            &self.repository,
            &read_token,
            policy,
            &expected_bot_login,
            Utc::now(),
        )
        .await
    }

    /// Publishes strictly ONE signed Chromium runtime ZIP (`CEF_ASSET_NAME`, no `.sha256` sidecar)
    /// to the dedicated `CEF_RELEASE_TAG` prerelease (`prerelease: true`, `make_latest: "false"`)
    /// on `hardimpactdev/orbit` using a dedicated single-repo `contents: write`-only installation
    /// token.
    ///
    /// Never overwrites or deletes an uploaded, concurrent, non-empty, or foreign-owned asset:
    /// - If `CEF_ASSET_NAME` already exists (`state == "uploaded"`), returns `already_existed: true`
    ///   so the caller verifies the public download against retained bytes and fails closed on
    ///   mismatch.
    /// - Only if an interrupted upload left a definitively stale (>= 10 min old) 0-byte
    ///   `state == "starter"` asset owned by this Hub's GitHub App bot under `CEF_RELEASE_TAG` and
    ///   `CEF_ASSET_NAME`, rechecks the exact asset by ID before deleting it and uploading the
    ///   verified retained ZIP (moving `signed_zip_bytes` without cloning).
    pub async fn publish_chromium_release_asset(
        &self,
        api: &str,
        policy: &ChromiumPinPolicy,
        source_commit: &str,
        signed_zip_bytes: Vec<u8>,
    ) -> std::result::Result<PublishedChromiumAsset, ChromiumPublishError> {
        if !self.matches_repository(CHROMIUM_APPROVED_REPOSITORY) {
            return Err(ChromiumPublishError::AuthRefused {
                code: "macos_signing.policy_violation",
                message: "refusing Chromium release publication for non-approved repository".into(),
            });
        }
        policy
            .validate()
            .map_err(|msg| ChromiumPublishError::InvalidReleaseState {
                code: "macos_signing.policy_violation",
                message: msg.to_owned(),
            })?;
        if !valid_sha(source_commit) {
            return Err(ChromiumPublishError::InvalidReleaseState {
                code: "validation.failed",
                message: "Chromium release target_commitish must be a 40-char lowercase Git SHA"
                    .into(),
            });
        }
        let expected_upload_len = signed_zip_bytes.len() as u64;
        if signed_zip_bytes.is_empty()
            || expected_upload_len > MAX_SIGNED_CHROMIUM_ZIP_BYTES
            || !signed_zip_bytes.starts_with(&ZIP_LOCAL_HEADER_MAGIC)
        {
            return Err(ChromiumPublishError::InvalidReleaseState {
                code: "macos_signing.archive_invalid",
                message: format!(
                    "signed Chromium runtime payload must be a non-empty ZIP within 1..={MAX_SIGNED_CHROMIUM_ZIP_BYTES} bytes"
                ),
            });
        }

        let expected_bot_login = stored_app_bot_login().await?;
        // Mint a separate, dedicated single-repo `contents: write`-only installation token.
        let write_token =
            Zeroizing::new(repository_contents_write_token(api, &self.repository).await?);

        // Re-check tag state right before creating/cleaning/uploading to avoid unnecessary writes.
        let now = Utc::now();
        let (release_id, upload_url) = match inspect_release_with_token(
            api,
            &self.repository,
            &write_token,
            policy,
            &expected_bot_login,
            now,
        )
        .await?
        {
            ExistingChromiumRelease::AssetPresent {
                release_id,
                asset_id,
                size,
                browser_download_url,
            } => {
                return Ok(PublishedChromiumAsset {
                    release_id,
                    asset_id,
                    asset_name: policy.asset_name.clone(),
                    size,
                    browser_download_url,
                    already_existed: true,
                });
            }
            ExistingChromiumRelease::PendingStarterAsset { asset_id, .. } => {
                return Err(ChromiumPublishError::Unavailable(format!(
                    "Chromium release asset {} is currently in fresh starter state (possible concurrent upload); retrying later",
                    asset_id
                )));
            }
            ExistingChromiumRelease::StaleStarterAsset {
                release_id,
                asset_id,
                upload_url,
            } => {
                match recheck_and_delete_stale_starter_asset(
                    api,
                    &self.repository,
                    &write_token,
                    policy,
                    asset_id,
                    &expected_bot_login,
                    Utc::now(),
                )
                .await?
                {
                    StarterCleanupOutcome::Deleted => (release_id, upload_url),
                    StarterCleanupOutcome::Completed(asset) => {
                        return Ok(PublishedChromiumAsset {
                            release_id,
                            asset_id: asset.id,
                            asset_name: policy.asset_name.clone(),
                            size: asset.size,
                            browser_download_url: asset.browser_download_url,
                            already_existed: true,
                        });
                    }
                }
            }
            ExistingChromiumRelease::MissingAsset {
                release_id,
                upload_url,
            } => (release_id, upload_url),
            ExistingChromiumRelease::MissingRelease => {
                match create_chromium_release(
                    api,
                    &self.repository,
                    &write_token,
                    policy,
                    source_commit,
                )
                .await?
                {
                    CreateReleaseOutcome::Created {
                        release_id,
                        upload_url,
                    } => (release_id, upload_url),
                    CreateReleaseOutcome::AlreadyExists => {
                        match inspect_release_with_token(
                            api,
                            &self.repository,
                            &write_token,
                            policy,
                            &expected_bot_login,
                            Utc::now(),
                        )
                        .await?
                        {
                            ExistingChromiumRelease::AssetPresent {
                                release_id,
                                asset_id,
                                size,
                                browser_download_url,
                            } => {
                                return Ok(PublishedChromiumAsset {
                                    release_id,
                                    asset_id,
                                    asset_name: policy.asset_name.clone(),
                                    size,
                                    browser_download_url,
                                    already_existed: true,
                                });
                            }
                            ExistingChromiumRelease::PendingStarterAsset { asset_id, .. } => {
                                return Err(ChromiumPublishError::Unavailable(format!(
                                    "Chromium release asset {} is currently in fresh starter state; retrying later",
                                    asset_id
                                )));
                            }
                            ExistingChromiumRelease::StaleStarterAsset {
                                release_id,
                                asset_id,
                                upload_url,
                            } => {
                                match recheck_and_delete_stale_starter_asset(
                                    api,
                                    &self.repository,
                                    &write_token,
                                    policy,
                                    asset_id,
                                    &expected_bot_login,
                                    Utc::now(),
                                )
                                .await?
                                {
                                    StarterCleanupOutcome::Deleted => (release_id, upload_url),
                                    StarterCleanupOutcome::Completed(asset) => {
                                        return Ok(PublishedChromiumAsset {
                                            release_id,
                                            asset_id: asset.id,
                                            asset_name: policy.asset_name.clone(),
                                            size: asset.size,
                                            browser_download_url: asset.browser_download_url,
                                            already_existed: true,
                                        });
                                    }
                                }
                            }
                            ExistingChromiumRelease::MissingAsset {
                                release_id,
                                upload_url,
                            } => (release_id, upload_url),
                            ExistingChromiumRelease::MissingRelease => {
                                return Err(ChromiumPublishError::Unavailable(
                                    "GitHub reported Chromium release already exists, then returned 404".into(),
                                ));
                            }
                        }
                    }
                }
            }
        };

        let upload_target = build_checked_upload_url(api, &upload_url, &policy.asset_name)?;
        let github_api = orbit_github_api::GitHubApi::resolve_current().await;
        let response = github_api
            .send(
                orbit_github_api::RequestSpec::new(
                    "release.chromium.upload",
                    Method::POST,
                    upload_target.as_str(),
                )
                .bearer_token(write_token.as_str())
                .priority(orbit_github_api::Priority::Critical)
                .raw_body(signed_zip_bytes, "application/zip")
                .timeout(Duration::from_secs(300)),
            )
            .await
            .map_err(|err| {
                ChromiumPublishError::Unavailable(format!("upload Chromium release asset: {err}"))
            })?;

        let status = response.status();
        if status.is_redirection() {
            return Err(ChromiumPublishError::InvalidReleaseState {
                code: "macos_signing.publish_redirect_refused",
                message: format!(
                    "refusing redirect ({status}) during authenticated Chromium asset upload"
                ),
            });
        }
        if status == StatusCode::UNPROCESSABLE_ENTITY {
            // Concurrent upload race or lingering starter asset: re-inspect and NEVER overwrite.
            match inspect_release_with_token(
                api,
                &self.repository,
                &write_token,
                policy,
                &expected_bot_login,
                Utc::now(),
            )
            .await?
            {
                ExistingChromiumRelease::AssetPresent {
                    release_id,
                    asset_id,
                    size,
                    browser_download_url,
                } => {
                    return Ok(PublishedChromiumAsset {
                        release_id,
                        asset_id,
                        asset_name: policy.asset_name.clone(),
                        size,
                        browser_download_url,
                        already_existed: true,
                    });
                }
                ExistingChromiumRelease::PendingStarterAsset { asset_id, .. }
                | ExistingChromiumRelease::StaleStarterAsset { asset_id, .. } => {
                    return Err(ChromiumPublishError::Unavailable(format!(
                        "Chromium asset upload raced with starter asset {asset_id}; retrying later"
                    )));
                }
                ExistingChromiumRelease::MissingRelease
                | ExistingChromiumRelease::MissingAsset { .. } => {
                    return Err(ChromiumPublishError::InvalidReleaseState {
                        code: "macos_signing.publish_rejected",
                        message: "GitHub rejected Chromium release asset upload with 422".into(),
                    });
                }
            }
        }
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(ChromiumPublishError::AuthRefused {
                code: "macos_signing.publish_auth_refused",
                message: format!(
                    "GitHub App write token refused for Chromium release upload ({status})"
                ),
            });
        }
        if status != StatusCode::CREATED {
            return Err(ChromiumPublishError::Unavailable(format!(
                "unexpected status {status} uploading Chromium release asset"
            )));
        }

        let uploaded: GitHubReleaseAsset = response.json().map_err(|_| {
            ChromiumPublishError::Unavailable("parse uploaded Chromium asset JSON".into())
        })?;
        if uploaded.state != "uploaded"
            || uploaded.name != policy.asset_name
            || uploaded.size != expected_upload_len
        {
            return Err(ChromiumPublishError::InvalidReleaseState {
                code: "macos_signing.publish_receipt_mismatch",
                message: format!(
                    "uploaded Chromium asset metadata disagreed with upload (name={:?}, state={:?}, size={})",
                    uploaded.name, uploaded.state, uploaded.size
                ),
            });
        }

        Ok(PublishedChromiumAsset {
            release_id,
            asset_id: uploaded.id,
            asset_name: uploaded.name,
            size: uploaded.size,
            browser_download_url: uploaded.browser_download_url,
            already_existed: false,
        })
    }
}

/// Downloads the exact pinned upstream CEF `.tar.bz2` archive from the fixed official Spotify CEF
/// CDN URL (`policy.upstream_url()`), verifying HTTPS-only unauthenticated transport, bzip2 magic,
/// exact byte length (`policy.upstream_bytes`), and constant-time SHA-256 (`policy.upstream_sha256`).
pub async fn download_chromium_upstream_tarball(
    policy: &ChromiumPinPolicy,
    staging_dir: &Path,
) -> std::result::Result<DownloadedUpstreamTarball, UpstreamDownloadError> {
    policy
        .validate()
        .map_err(|msg| UpstreamDownloadError::Integrity {
            code: "macos_signing.policy_violation",
            message: msg.to_owned(),
        })?;
    let expected_url = policy.upstream_url();
    download_chromium_upstream_tarball_from_url(&expected_url, policy, staging_dir, true).await
}

/// Internal upstream download helper with configurable HTTPS enforcement for local unit-test
/// servers. Production callers MUST use [`download_chromium_upstream_tarball`].
pub async fn download_chromium_upstream_tarball_from_url(
    url: &str,
    policy: &ChromiumPinPolicy,
    staging_dir: &Path,
    require_https: bool,
) -> std::result::Result<DownloadedUpstreamTarball, UpstreamDownloadError> {
    let parsed = Url::parse(url).map_err(|err| UpstreamDownloadError::Integrity {
        code: "macos_signing.upstream_url_invalid",
        message: format!("invalid upstream Chromium URL: {err}"),
    })?;
    if require_https {
        validate_fixed_upstream_url(&parsed, policy)?;
    }

    let client = hardened_no_redirect_client(Duration::from_secs(300))
        .map_err(|_| UpstreamDownloadError::Unavailable("build upstream download client".into()))?;
    let response = fetch_unauthenticated_following_redirects(&client, parsed, require_https)
        .await
        .map_err(|err| match err {
            RedirectFetchError::Unavailable(msg) => UpstreamDownloadError::Unavailable(msg),
            RedirectFetchError::UnsafeRedirect(msg) => UpstreamDownloadError::Integrity {
                code: "macos_signing.unsafe_redirect",
                message: msg,
            },
        })?;

    if !response.status().is_success() {
        return Err(UpstreamDownloadError::Unavailable(format!(
            "upstream CEF download returned HTTP {}",
            response.status()
        )));
    }

    let mut file = NamedTempFile::new_in(staging_dir).map_err(|err| {
        UpstreamDownloadError::Unavailable(format!("create upstream staging file: {err}"))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = file
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }

    let mut response = response;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut prefix = Vec::with_capacity(BZIP2_MAGIC.len());
    let limit = policy.upstream_bytes;

    while let Some(chunk) = response.chunk().await.map_err(|err| {
        UpstreamDownloadError::Unavailable(format!(
            "stream upstream CEF tarball: {}",
            err.without_url()
        ))
    })? {
        total = total.saturating_add(chunk.len() as u64);
        if total > limit {
            return Err(UpstreamDownloadError::Integrity {
                code: "macos_signing.archive_invalid",
                message: format!(
                    "upstream CEF tarball exceeded pinned byte count ({total} > {limit})"
                ),
            });
        }
        if prefix.len() < BZIP2_MAGIC.len() {
            let need = BZIP2_MAGIC.len() - prefix.len();
            prefix.extend_from_slice(&chunk[..chunk.len().min(need)]);
        }
        hasher.update(&chunk);
        file.write_all(&chunk).map_err(|err| {
            UpstreamDownloadError::Unavailable(format!("write upstream staging file: {err}"))
        })?;
    }

    file.flush().map_err(|err| {
        UpstreamDownloadError::Unavailable(format!("flush upstream staging file: {err}"))
    })?;
    file.as_file().sync_all().map_err(|err| {
        UpstreamDownloadError::Unavailable(format!("sync upstream staging file: {err}"))
    })?;

    if total != limit {
        return Err(UpstreamDownloadError::Integrity {
            code: "macos_signing.input_mismatch",
            message: format!(
                "upstream CEF tarball length {total} disagreed with pinned {limit} bytes"
            ),
        });
    }
    if prefix.as_slice() != BZIP2_MAGIC {
        return Err(UpstreamDownloadError::Integrity {
            code: "macos_signing.archive_invalid",
            message: "upstream CEF tarball is missing bzip2 'BZh' header".into(),
        });
    }

    let actual_hex = HEXLOWER.encode(&hasher.finalize());
    let sha256 = Sha256Hex::parse(&actual_hex).ok_or_else(|| UpstreamDownloadError::Integrity {
        code: "macos_signing.input_mismatch",
        message: "computed upstream SHA-256 invalid".into(),
    })?;
    if !constant_time_eq(
        sha256.as_str().as_bytes(),
        policy.upstream_sha256.as_bytes(),
    ) {
        return Err(UpstreamDownloadError::Integrity {
            code: "macos_signing.input_mismatch",
            message: format!(
                "upstream CEF tarball SHA-256 {} disagreed with pinned {}",
                sha256, policy.upstream_sha256
            ),
        });
    }

    Ok(DownloadedUpstreamTarball {
        file,
        bytes: total,
        sha256,
    })
}

/// Verifies the public unauthenticated GitHub release download at `policy.public_download_url()`
/// against the Hub's verified signed ZIP digest and byte count.
///
/// Never sends any GitHub credentials, enforces HTTPS-only redirects, verifies `PK\x03\x04`,
/// exact byte length, and constant-time SHA-256. Fails closed on any mismatch.
pub async fn verify_public_chromium_download(
    policy: &ChromiumPinPolicy,
    expected_sha256: &Sha256Hex,
    expected_bytes: u64,
) -> std::result::Result<(), ChromiumPublishError> {
    policy
        .validate()
        .map_err(|msg| ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.policy_violation",
            message: msg.to_owned(),
        })?;
    let url = policy.public_download_url();
    verify_public_chromium_download_from_url(&url, expected_sha256, expected_bytes, true).await
}

/// Internal public-download verifier with configurable HTTPS enforcement for local unit-test
/// servers. Production callers MUST use [`verify_public_chromium_download`].
pub async fn verify_public_chromium_download_from_url(
    url: &str,
    expected_sha256: &Sha256Hex,
    expected_bytes: u64,
    require_https: bool,
) -> std::result::Result<(), ChromiumPublishError> {
    if expected_bytes == 0 || expected_bytes > MAX_SIGNED_CHROMIUM_ZIP_BYTES {
        return Err(ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.archive_invalid",
            message: format!(
                "expected signed Chromium ZIP size {expected_bytes} must be within 1..={MAX_SIGNED_CHROMIUM_ZIP_BYTES}"
            ),
        });
    }
    let parsed = Url::parse(url).map_err(|err| ChromiumPublishError::InvalidReleaseState {
        code: "macos_signing.public_url_invalid",
        message: format!("invalid public Chromium download URL: {err}"),
    })?;
    if require_https && parsed.scheme() != "https" {
        return Err(ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.unsafe_redirect",
            message: "public Chromium download URL must use https".into(),
        });
    }

    let client = hardened_no_redirect_client(Duration::from_secs(300))
        .map_err(|_| ChromiumPublishError::Unavailable("build public verify client".into()))?;
    let response = fetch_unauthenticated_following_redirects(&client, parsed, require_https)
        .await
        .map_err(|err| match err {
            RedirectFetchError::Unavailable(msg) => ChromiumPublishError::Unavailable(msg),
            RedirectFetchError::UnsafeRedirect(msg) => ChromiumPublishError::InvalidReleaseState {
                code: "macos_signing.unsafe_redirect",
                message: msg,
            },
        })?;

    if !response.status().is_success() {
        return Err(ChromiumPublishError::Unavailable(format!(
            "public Chromium download returned HTTP {}",
            response.status()
        )));
    }

    let mut response = response;
    let mut hasher = Sha256::new();
    let mut total: u64 = 0;
    let mut prefix = Vec::with_capacity(ZIP_LOCAL_HEADER_MAGIC.len());

    while let Some(chunk) = response.chunk().await.map_err(|err| {
        ChromiumPublishError::Unavailable(format!(
            "stream public Chromium download: {}",
            err.without_url()
        ))
    })? {
        total = total.saturating_add(chunk.len() as u64);
        if total > expected_bytes {
            return Err(ChromiumPublishError::PublishedAssetMismatch {
                expected_sha256: expected_sha256.as_str().to_owned(),
                actual_sha256: "<exceeded-expected-bytes>".into(),
                expected_bytes,
                actual_bytes: total,
            });
        }
        if prefix.len() < ZIP_LOCAL_HEADER_MAGIC.len() {
            let need = ZIP_LOCAL_HEADER_MAGIC.len() - prefix.len();
            prefix.extend_from_slice(&chunk[..chunk.len().min(need)]);
        }
        hasher.update(&chunk);
    }

    let actual_hex = HEXLOWER.encode(&hasher.finalize());
    if prefix.as_slice() != ZIP_LOCAL_HEADER_MAGIC
        || total != expected_bytes
        || !constant_time_eq(actual_hex.as_bytes(), expected_sha256.as_str().as_bytes())
    {
        return Err(ChromiumPublishError::PublishedAssetMismatch {
            expected_sha256: expected_sha256.as_str().to_owned(),
            actual_sha256: actual_hex,
            expected_bytes,
            actual_bytes: total,
        });
    }

    Ok(())
}

fn validate_fixed_upstream_url(
    url: &Url,
    policy: &ChromiumPinPolicy,
) -> std::result::Result<(), UpstreamDownloadError> {
    let expected =
        Url::parse(&policy.upstream_url()).map_err(|_| UpstreamDownloadError::Integrity {
            code: "macos_signing.upstream_url_invalid",
            message: "expected upstream CEF URL invalid".into(),
        })?;
    if url.scheme() != "https" || url.as_str() != expected.as_str() {
        return Err(UpstreamDownloadError::Integrity {
            code: "macos_signing.upstream_url_invalid",
            message: format!(
                "refusing non-pinned upstream URL (expected {})",
                expected.as_str()
            ),
        });
    }
    Ok(())
}

enum RedirectFetchError {
    Unavailable(String),
    UnsafeRedirect(String),
}

async fn fetch_unauthenticated_following_redirects(
    client: &Client,
    initial: Url,
    require_https: bool,
) -> std::result::Result<Response, RedirectFetchError> {
    let mut current = initial;
    for _ in 0..=MAX_PUBLIC_REDIRECTS {
        if require_https && current.scheme() != "https" {
            return Err(RedirectFetchError::UnsafeRedirect(
                "refusing non-HTTPS download URL".into(),
            ));
        }
        if !current.username().is_empty() || current.password().is_some() {
            return Err(RedirectFetchError::UnsafeRedirect(
                "refusing embedded credentials in download URL".into(),
            ));
        }
        let response = client
            .get(current.clone())
            .header(header::USER_AGENT, "orbit-hub")
            .send()
            .await
            .map_err(|err| {
                RedirectFetchError::Unavailable(format!(
                    "download request failed: {}",
                    err.without_url()
                ))
            })?;
        if !response.status().is_redirection() {
            return Ok(response);
        }
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| {
                RedirectFetchError::UnsafeRedirect("redirect response missing Location".into())
            })?;
        let next = current.join(location).map_err(|_| {
            RedirectFetchError::UnsafeRedirect("invalid redirect Location URL".into())
        })?;
        if require_https && next.scheme() != "https" {
            return Err(RedirectFetchError::UnsafeRedirect(
                "refusing downgrade redirect to non-HTTPS URL".into(),
            ));
        }
        current = next;
    }
    Err(RedirectFetchError::UnsafeRedirect(
        "exceeded maximum unauthenticated redirect hops".into(),
    ))
}

fn hardened_no_redirect_client(timeout: Duration) -> std::result::Result<Client, String> {
    orbit_http::hardened_client(Duration::from_secs(10), Duration::from_secs(30))
        .timeout(timeout)
        .build()
        .map_err(|err| err.to_string())
}

/// Mints a dedicated, single-repository GitHub App installation token with strictly
/// `contents: write` on `hardimpactdev/orbit`, refusing any extra write permissions or scopes.
async fn repository_contents_write_token(
    api: &str,
    repository: &Repository,
) -> std::result::Result<String, ChromiumPublishError> {
    if !format!("{}/{}", repository.owner, repository.name)
        .eq_ignore_ascii_case(CHROMIUM_APPROVED_REPOSITORY)
    {
        return Err(ChromiumPublishError::AuthRefused {
            code: "macos_signing.policy_violation",
            message: "refusing Chromium write token outside hardimpactdev/orbit".into(),
        });
    }
    let credentials = Credentials::stored().await.map_err(map_github_read_err)?;
    let installation = repository_installation(api, &credentials, repository)
        .await
        .map_err(map_github_read_err)?;
    let jwt = credentials.jwt().await.map_err(map_github_read_err)?;

    let response = send(
        request(
            Method::POST,
            api,
            &format!("/app/installations/{installation}/access_tokens"),
        )
        .token(&jwt)
        .json(json!({
            "repositories": [repository.name],
            "permissions": { "contents": "write" }
        })),
    )
    .await
    .map_err(map_github_read_err)?;

    if response.status() == 401 || response.status() == 403 || response.status() == 422 {
        return Err(ChromiumPublishError::AuthRefused {
            code: "macos_signing.publish_auth_refused",
            message: format!(
                "GitHub App denied narrowly scoped contents:write token ({})",
                response.status()
            ),
        });
    }
    let body = ok_json(&response).map_err(map_github_read_err)?;
    let perms =
        body["permissions"]
            .as_object()
            .ok_or_else(|| ChromiumPublishError::AuthRefused {
                code: "macos_signing.publish_auth_refused",
                message: "GitHub installation token response missing permissions".into(),
            })?;
    // Strictly verify ONLY `contents: write` (plus optional `metadata: read`) was granted.
    if perms.get("contents").and_then(Value::as_str) != Some("write") {
        return Err(ChromiumPublishError::AuthRefused {
            code: "macos_signing.publish_auth_refused",
            message: "minted GitHub token did not grant contents:write".into(),
        });
    }
    for (perm, level) in perms {
        let allowed = (perm == "contents" && level.as_str() == Some("write"))
            || (perm == "metadata" && level.as_str() == Some("read"));
        if !allowed {
            return Err(ChromiumPublishError::AuthRefused {
                code: "macos_signing.publish_scope_excessive",
                message: format!(
                    "refusing overly broad GitHub write token permission {perm}={level}"
                ),
            });
        }
    }

    let token = body["token"]
        .as_str()
        .filter(|t| !t.is_empty())
        .ok_or_else(|| ChromiumPublishError::AuthRefused {
            code: "macos_signing.publish_auth_refused",
            message: "GitHub installation token response missing token".into(),
        })?;
    orbit_github_api::GitHubApi::resolve_current()
        .await
        .bind_token_installation(token, installation);
    Ok(token.to_owned())
}

async fn stored_app_bot_login() -> std::result::Result<String, ChromiumPublishError> {
    let app = db_github::app()
        .await
        .map_err(|_| ChromiumPublishError::Unavailable("read stored GitHub App identity".into()))?
        .ok_or_else(|| ChromiumPublishError::AuthRefused {
            code: "macos_signing.github_not_configured",
            message: "the Hub has no GitHub App".into(),
        })?;
    if app.identity.slug.is_empty() {
        return Err(ChromiumPublishError::AuthRefused {
            code: "macos_signing.github_not_configured",
            message: "stored GitHub App identity has empty slug".into(),
        });
    }
    Ok(format!("{}[bot]", app.identity.slug))
}

enum StarterAssetClassification {
    /// Definitively stale (>= 10 min) 0-byte starter asset owned by this repo's GitHub App bot.
    Stale,
    /// Fresh 0-byte starter asset owned by this repo's GitHub App bot (possible concurrent upload).
    Pending,
    /// Non-starter, non-zero, missing timestamp, or foreign/non-bot owner -> fail closed!
    Invalid(String),
}

fn classify_starter_asset(
    asset: &GitHubReleaseAsset,
    expected_asset_name: &str,
    expected_bot_login: &str,
    now: DateTime<Utc>,
) -> StarterAssetClassification {
    if asset.name != expected_asset_name {
        return StarterAssetClassification::Invalid(format!(
            "asset name {:?} disagreed with expected {expected_asset_name:?}",
            asset.name
        ));
    }
    if asset.state != "starter" || asset.size != 0 {
        return StarterAssetClassification::Invalid(format!(
            "existing Chromium asset {:?} has invalid state={:?} size={}",
            asset.name, asset.state, asset.size
        ));
    }
    let Some(uploader) = &asset.uploader else {
        return StarterAssetClassification::Invalid(format!(
            "starter Chromium asset {} omitted uploader identity; refusing cleanup",
            asset.id
        ));
    };
    if uploader.kind.as_deref() != Some("Bot")
        || !uploader.login.eq_ignore_ascii_case(expected_bot_login)
    {
        return StarterAssetClassification::Invalid(format!(
            "starter Chromium asset {} is owned by {:?} (type={:?}), not expected app bot {expected_bot_login:?}; refusing cleanup",
            asset.id, uploader.login, uploader.kind
        ));
    }
    let last_touch = match (asset.created_at, asset.updated_at) {
        (Some(c), Some(u)) => c.max(u),
        (Some(c), None) => c,
        (None, Some(u)) => u,
        (None, None) => {
            return StarterAssetClassification::Invalid(format!(
                "starter Chromium asset {} omitted timestamps; refusing cleanup",
                asset.id
            ));
        }
    };
    let stale_threshold =
        TimeDelta::from_std(STALE_STARTER_AGE).unwrap_or_else(|_| TimeDelta::seconds(600));
    if now.signed_duration_since(last_touch) >= stale_threshold {
        StarterAssetClassification::Stale
    } else {
        StarterAssetClassification::Pending
    }
}

enum StarterCleanupOutcome {
    Deleted,
    Completed(GitHubReleaseAsset),
}

async fn recheck_and_delete_stale_starter_asset(
    api: &str,
    repository: &Repository,
    write_token: &Zeroizing<String>,
    policy: &ChromiumPinPolicy,
    asset_id: u64,
    expected_bot_login: &str,
    now: DateTime<Utc>,
) -> std::result::Result<StarterCleanupOutcome, ChromiumPublishError> {
    // Recheck the exact single asset by ID right before DELETE so an asset that transitioned to
    // `uploaded` or changed owner/size between tag inspection and cleanup is NEVER deleted.
    let asset_path = format!("{}/releases/assets/{asset_id}", repository.path());
    let check_resp = send(request(Method::GET, api, &asset_path).token(write_token.as_str()))
        .await
        .map_err(map_github_read_err)?;
    if check_resp.status() == 404 {
        return Ok(StarterCleanupOutcome::Deleted);
    }
    if check_resp.status() == 401 || check_resp.status() == 403 {
        return Err(ChromiumPublishError::AuthRefused {
            code: "macos_signing.publish_auth_refused",
            message: format!(
                "GitHub refused pre-delete starter asset check ({})",
                check_resp.status()
            ),
        });
    }
    let body = ok_json(&check_resp).map_err(map_github_read_err)?;
    let asset: GitHubReleaseAsset = serde_json::from_value(body).map_err(|_| {
        ChromiumPublishError::Unavailable("parse Chromium release asset JSON before cleanup".into())
    })?;
    if asset.id != asset_id || asset.name != policy.asset_name {
        return Err(ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.release_asset_incomplete",
            message: format!(
                "rechecked Chromium asset id/name ({}/{:?}) disagreed with target ({asset_id}/{:?})",
                asset.id, asset.name, policy.asset_name
            ),
        });
    }
    if asset.state == "uploaded" && asset.size > 0 {
        return Ok(StarterCleanupOutcome::Completed(asset));
    }
    match classify_starter_asset(&asset, &policy.asset_name, expected_bot_login, now) {
        StarterAssetClassification::Stale => {}
        StarterAssetClassification::Pending => {
            return Err(ChromiumPublishError::Unavailable(format!(
                "Chromium starter asset {asset_id} is not stale on recheck; retrying later"
            )));
        }
        StarterAssetClassification::Invalid(message) => {
            return Err(ChromiumPublishError::InvalidReleaseState {
                code: "macos_signing.release_asset_incomplete",
                message,
            });
        }
    }

    let del_resp = send(request(Method::DELETE, api, &asset_path).token(write_token.as_str()))
        .await
        .map_err(map_github_read_err)?;
    let del_status = del_resp.status();
    if matches!(del_status, StatusCode::NO_CONTENT | StatusCode::NOT_FOUND) {
        return Ok(StarterCleanupOutcome::Deleted);
    }
    if matches!(del_status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        return Err(ChromiumPublishError::AuthRefused {
            code: "macos_signing.publish_auth_refused",
            message: format!(
                "GitHub refused deleting stale empty Chromium starter asset ({del_status})"
            ),
        });
    }
    if del_status.is_redirection() {
        return Err(ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.publish_redirect_refused",
            message: format!(
                "refusing redirect ({del_status}) during stale starter asset deletion"
            ),
        });
    }
    Err(ChromiumPublishError::Unavailable(format!(
        "unexpected status {del_status} deleting stale empty Chromium starter asset {asset_id}"
    )))
}

async fn inspect_release_with_token(
    api: &str,
    repository: &Repository,
    auth_token: &Zeroizing<String>,
    policy: &ChromiumPinPolicy,
    expected_bot_login: &str,
    now: DateTime<Utc>,
) -> std::result::Result<ExistingChromiumRelease, ChromiumPublishError> {
    let response = send(
        request(
            Method::GET,
            api,
            &format!("{}/releases/tags/{}", repository.path(), policy.release_tag),
        )
        .token(auth_token.as_str()),
    )
    .await
    .map_err(map_github_read_err)?;

    evict_if_rejected(
        repository,
        response.status(),
        response.rate_limit().is_some(),
    )
    .await;
    if response.status() == 404 {
        return Ok(ExistingChromiumRelease::MissingRelease);
    }
    if response.status() == 401 || response.status() == 403 {
        return Err(ChromiumPublishError::AuthRefused {
            code: "macos_signing.publish_auth_refused",
            message: format!(
                "GitHub refused release tag inspection ({})",
                response.status()
            ),
        });
    }
    let body = ok_json(&response).map_err(map_github_read_err)?;
    let release: GitHubRelease = serde_json::from_value(body).map_err(|_| {
        ChromiumPublishError::Unavailable("parse Chromium GitHub release JSON".into())
    })?;
    if release.tag_name != policy.release_tag {
        return Err(ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.release_tag_mismatch",
            message: format!(
                "GitHub release tag {:?} disagreed with pinned {:?}",
                release.tag_name, policy.release_tag
            ),
        });
    }
    if release.draft {
        return Err(ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.release_draft_refused",
            message: format!(
                "existing Chromium release {} is a draft; refusing automatic publication",
                policy.release_tag
            ),
        });
    }

    let matching: Vec<&GitHubReleaseAsset> = release
        .assets
        .iter()
        .filter(|asset| asset.name == policy.asset_name)
        .collect();
    if matching.len() > 1 {
        return Err(ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.release_asset_duplicate",
            message: format!(
                "multiple {:?} assets found on release {}",
                policy.asset_name, policy.release_tag
            ),
        });
    }
    if let Some(asset) = matching.first() {
        if asset.state == "uploaded" && asset.size > 0 {
            return Ok(ExistingChromiumRelease::AssetPresent {
                release_id: release.id,
                asset_id: asset.id,
                size: asset.size,
                browser_download_url: asset.browser_download_url.clone(),
            });
        }
        return match classify_starter_asset(asset, &policy.asset_name, expected_bot_login, now) {
            StarterAssetClassification::Stale => Ok(ExistingChromiumRelease::StaleStarterAsset {
                release_id: release.id,
                asset_id: asset.id,
                upload_url: release.upload_url,
            }),
            StarterAssetClassification::Pending => {
                Ok(ExistingChromiumRelease::PendingStarterAsset {
                    release_id: release.id,
                    asset_id: asset.id,
                })
            }
            StarterAssetClassification::Invalid(message) => {
                Err(ChromiumPublishError::InvalidReleaseState {
                    code: "macos_signing.release_asset_incomplete",
                    message,
                })
            }
        };
    }

    Ok(ExistingChromiumRelease::MissingAsset {
        release_id: release.id,
        upload_url: release.upload_url,
    })
}

enum CreateReleaseOutcome {
    Created { release_id: u64, upload_url: String },
    AlreadyExists,
}

async fn create_chromium_release(
    api: &str,
    repository: &Repository,
    write_token: &Zeroizing<String>,
    policy: &ChromiumPinPolicy,
    source_commit: &str,
) -> std::result::Result<CreateReleaseOutcome, ChromiumPublishError> {
    let response = send(
        request(Method::POST, api, &format!("{}/releases", repository.path()))
            .token(write_token.as_str())
            .json(json!({
                "tag_name": policy.release_tag,
                "target_commitish": source_commit,
                "name": format!("Chromium runtime {} ({})", policy.cef_version, policy.platform),
                "body": format!(
                    "Signed Conn Chromium (CEF) runtime for pinned CEF `{}` (`{}`).\n\nUpstream archive SHA-256: `{}` (`{}` bytes).",
                    policy.cef_version,
                    policy.platform,
                    policy.upstream_sha256,
                    policy.upstream_bytes
                ),
                "draft": false,
                "prerelease": true,
                "make_latest": "false"
            })),
    )
    .await
    .map_err(map_github_read_err)?;

    if response.status() == 422 {
        return Ok(CreateReleaseOutcome::AlreadyExists);
    }
    if response.status() == 401 || response.status() == 403 {
        return Err(ChromiumPublishError::AuthRefused {
            code: "macos_signing.publish_auth_refused",
            message: format!(
                "GitHub App write token refused release creation ({})",
                response.status()
            ),
        });
    }
    if response.status() != 201 {
        return Err(ChromiumPublishError::Unavailable(format!(
            "unexpected status {} creating Chromium release {}",
            response.status(),
            policy.release_tag
        )));
    }
    let body = ok_json(&response).map_err(map_github_read_err)?;
    let release: GitHubRelease = serde_json::from_value(body).map_err(|_| {
        ChromiumPublishError::Unavailable("parse created Chromium GitHub release JSON".into())
    })?;
    if release.tag_name != policy.release_tag || release.draft {
        return Err(ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.release_tag_mismatch",
            message: "created Chromium release metadata disagreed with request".into(),
        });
    }
    Ok(CreateReleaseOutcome::Created {
        release_id: release.id,
        upload_url: release.upload_url,
    })
}

fn build_checked_upload_url(
    api: &str,
    upload_url_template: &str,
    asset_name: &str,
) -> std::result::Result<Url, ChromiumPublishError> {
    let base = upload_url_template
        .split_once('{')
        .map_or(upload_url_template, |(prefix, _)| prefix);
    let mut url = Url::parse(base).map_err(|err| ChromiumPublishError::InvalidReleaseState {
        code: "macos_signing.upload_url_invalid",
        message: format!("invalid GitHub release upload_url: {err}"),
    })?;
    let api_url = Url::parse(api).map_err(|_| ChromiumPublishError::InvalidReleaseState {
        code: "macos_signing.upload_url_invalid",
        message: "invalid GitHub API base URL".into(),
    })?;
    let is_local_test_api =
        api_url.scheme() == "http" && matches!(api_url.host_str(), Some("127.0.0.1" | "localhost"));
    if is_local_test_api {
        if url.host_str() != api_url.host_str() || url.port() != api_url.port() {
            return Err(ChromiumPublishError::InvalidReleaseState {
                code: "macos_signing.upload_url_invalid",
                message: "upload_url host/port did not match local test API origin".into(),
            });
        }
    } else if url.scheme() != "https" || url.host_str() != Some("uploads.github.com") {
        return Err(ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.upload_url_invalid",
            message: format!(
                "refusing unexpected Chromium release upload_url host {:?}",
                url.host_str()
            ),
        });
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ChromiumPublishError::InvalidReleaseState {
            code: "macos_signing.upload_url_invalid",
            message: "refusing embedded credentials in upload_url".into(),
        });
    }
    url.query_pairs_mut()
        .clear()
        .append_pair("name", asset_name);
    Ok(url)
}

fn map_github_read_err(err: GitHubError) -> ChromiumPublishError {
    match err {
        GitHubError::Missing | GitHubError::Key | GitHubError::NotInstalled => {
            ChromiumPublishError::AuthRefused {
                code: "macos_signing.github_not_configured",
                message: err.to_string(),
            }
        }
        GitHubError::Invalid(what) => ChromiumPublishError::InvalidReleaseState {
            code: "validation.failed",
            message: format!("invalid GitHub parameter: {what}"),
        },
        GitHubError::Unavailable => {
            ChromiumPublishError::Unavailable("GitHub API unavailable".into())
        }
    }
}

async fn fetch_main_first_parents(
    api: &str,
    repository: &Repository,
    auth_token: &Zeroizing<String>,
    sha: &str,
) -> Result<(String, Vec<String>, Option<String>)> {
    let response = send_cached(
        repository,
        request(
            Method::GET,
            api,
            &format!(
                "{}/commits?sha={sha}&per_page={PAGE_SIZE}",
                repository.path()
            ),
        )
        .token(auth_token.as_str()),
    )
    .await?;
    let rows: Vec<Commit> =
        serde_json::from_value(ok_json(&response)?).map_err(|_| GitHubError::Unavailable)?;
    let Some(head_commit) = rows.first() else {
        return Err(GitHubError::Unavailable);
    };
    if !valid_sha(&head_commit.sha) {
        return Err(GitHubError::Unavailable);
    }
    let head = head_commit.sha.clone();
    let mut chain = Vec::new();
    let mut at = head_commit;
    let mut next_parent = None;
    loop {
        if !valid_sha(&at.sha) {
            return Err(GitHubError::Unavailable);
        }
        chain.push(at.sha.clone());
        let Some(parent) = at.parents.first() else {
            break;
        };
        if !valid_sha(&parent.sha) {
            return Err(GitHubError::Unavailable);
        }
        if let Some(next) = rows.iter().find(|row| row.sha == parent.sha) {
            at = next;
        } else {
            next_parent = Some(parent.sha.clone());
            break;
        }
    }
    Ok((head, chain, next_parent))
}

enum TransitionLookup {
    Found { index: usize, pin: ChromiumPinFile },
    OutOfWindow,
    Rejected(ChromiumVerificationError),
}

enum PinAtCommit {
    Matches(ChromiumPinFile),
    DifferentOrMissing,
    Invalid(String),
}

async fn check_pin_at_commit(
    api: &str,
    repository: &Repository,
    auth_token: &Zeroizing<String>,
    policy: &ChromiumPinPolicy,
    commit: &str,
) -> Result<PinAtCommit> {
    match fetch_pin_file_at_ref(api, repository, auth_token, commit).await? {
        PinFileLookup::Missing => Ok(PinAtCommit::DifferentOrMissing),
        PinFileLookup::Invalid(message) => Ok(PinAtCommit::Invalid(message)),
        PinFileLookup::Valid(pin) => {
            if pin.matches_policy(policy) {
                Ok(PinAtCommit::Matches(pin))
            } else {
                Ok(PinAtCommit::DifferentOrMissing)
            }
        }
    }
}

/// Finds the exact first-parent `refs/heads/main` commit where `chromium-pin.json` transitioned
/// to `policy` using a fast path for index 0 followed by `O(log N)` binary search over bounded
/// first-parent history (at most [`MAX_MAIN_ANCESTRY_PAGES`] pages).
async fn find_first_parent_pin_transition(
    api: &str,
    repository: &Repository,
    auth_token: &Zeroizing<String>,
    policy: &ChromiumPinPolicy,
    head_pin: ChromiumPinFile,
    main_commits: &mut Vec<String>,
    next_parent: &mut Option<String>,
) -> Result<TransitionLookup> {
    if main_commits.is_empty() {
        return Ok(TransitionLookup::OutOfWindow);
    }

    // Single-commit history (root commit introduced the pin).
    if main_commits.len() == 1 && next_parent.is_none() {
        return Ok(TransitionLookup::Found {
            index: 0,
            pin: head_pin,
        });
    }

    // Fast path for immediate deployment: if the immediate first-parent (`main_commits[1]`) does
    // not match `policy`, then `main_commits[0]` is the exact introducing merge/push commit.
    if main_commits.len() >= 2 {
        match check_pin_at_commit(api, repository, auth_token, policy, &main_commits[1]).await? {
            PinAtCommit::DifferentOrMissing | PinAtCommit::Invalid(_) => {
                return Ok(TransitionLookup::Found {
                    index: 0,
                    pin: head_pin,
                });
            }
            PinAtCommit::Matches(_) => {}
        }
    }

    // Ensure our bounded first-parent window ends at a commit before `policy` was introduced.
    let mut pages_loaded = 1usize;
    let mut lo = 0usize;
    let mut lo_pin = head_pin;
    let mut hi_opt: Option<usize> = None;

    loop {
        let last_idx = main_commits.len() - 1;
        match check_pin_at_commit(api, repository, auth_token, policy, &main_commits[last_idx])
            .await?
        {
            PinAtCommit::DifferentOrMissing | PinAtCommit::Invalid(_) => {
                hi_opt = Some(last_idx);
                break;
            }
            PinAtCommit::Matches(pin) => {
                lo = last_idx;
                lo_pin = pin;
                if let Some(parent) = next_parent.take()
                    && pages_loaded < MAX_MAIN_ANCESTRY_PAGES
                {
                    let (_, extra, older_parent) =
                        fetch_main_first_parents(api, repository, auth_token, &parent).await?;
                    pages_loaded += 1;
                    let prev_len = main_commits.len();
                    for sha in extra {
                        if !main_commits.contains(&sha) {
                            main_commits.push(sha);
                        }
                    }
                    *next_parent = older_parent;
                    if main_commits.len() == prev_len {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
    }

    let Some(mut hi) = hi_opt else {
        if next_parent.is_none() {
            // Reached the very first commit on `main` and it already had `policy`.
            return Ok(TransitionLookup::Found {
                index: lo,
                pin: lo_pin,
            });
        }
        return Ok(TransitionLookup::OutOfWindow);
    };

    // Binary search `[lo, hi]` (`main_commits[lo]` matches `policy`, `main_commits[hi]` does not).
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        match check_pin_at_commit(api, repository, auth_token, policy, &main_commits[mid]).await? {
            PinAtCommit::Matches(pin) => {
                lo = mid;
                lo_pin = pin;
            }
            PinAtCommit::DifferentOrMissing => {
                hi = mid;
            }
            PinAtCommit::Invalid(message) => {
                return Ok(TransitionLookup::Rejected(ChromiumVerificationError {
                    code: "macos_signing.chromium_pin_invalid",
                    source_commit: Some(main_commits[mid].clone()),
                    run_id: None,
                    run_attempt: None,
                    message,
                }));
            }
        }
    }

    Ok(TransitionLookup::Found {
        index: lo,
        pin: lo_pin,
    })
}

enum PinFileLookup {
    Missing,
    Valid(ChromiumPinFile),
    Invalid(String),
}

async fn fetch_pin_file_at_ref(
    api: &str,
    repository: &Repository,
    auth_token: &Zeroizing<String>,
    git_ref: &str,
) -> Result<PinFileLookup> {
    let response = send_cached(
        repository,
        request(
            Method::GET,
            api,
            &format!(
                "{}/contents/{CHROMIUM_PIN_PATH}?ref={git_ref}",
                repository.path()
            ),
        )
        .token(auth_token.as_str()),
    )
    .await?;
    if response.status() == 404 {
        return Ok(PinFileLookup::Missing);
    }
    let body = ok_json(&response)?;
    let file: GitHubContentFile =
        serde_json::from_value(body).map_err(|_| GitHubError::Unavailable)?;
    if file.kind != "file" {
        return Ok(PinFileLookup::Invalid(format!(
            "{CHROMIUM_PIN_PATH} at {git_ref} is not a regular file (type={:?})",
            file.kind
        )));
    }
    if file.encoding.as_deref() != Some("base64") {
        return Ok(PinFileLookup::Invalid(format!(
            "{CHROMIUM_PIN_PATH} at {git_ref} has unexpected encoding {:?}",
            file.encoding
        )));
    }
    let Some(content) = file.content else {
        return Ok(PinFileLookup::Invalid(format!(
            "{CHROMIUM_PIN_PATH} at {git_ref} missing base64 content"
        )));
    };
    let compact: String = content.chars().filter(|c| !c.is_whitespace()).collect();
    let decoded = match STANDARD.decode(compact.as_bytes()) {
        Ok(bytes) => bytes,
        Err(err) => {
            return Ok(PinFileLookup::Invalid(format!(
                "{CHROMIUM_PIN_PATH} at {git_ref} base64 decode failed: {err}"
            )));
        }
    };
    match ChromiumPinFile::parse(&decoded) {
        Ok(pin) => Ok(PinFileLookup::Valid(pin)),
        Err(err) => Ok(PinFileLookup::Invalid(err)),
    }
}

enum CommitMarkerCheck {
    NotAuthorized,
    Authorized(VerifiedChromiumRelease),
    Rejected(ChromiumVerificationError),
}

async fn list_commit_main_push_runs(
    api: &str,
    repository: &Repository,
    actions_token: &Zeroizing<String>,
    commit: &str,
) -> Result<Vec<WorkflowRun>> {
    let response = send_cached(
        repository,
        request(
            Method::GET,
            api,
            &format!(
                "{}/actions/workflows/{CHROMIUM_WORKFLOW_FILE}/runs?branch={BRANCH}&event=push&head_sha={commit}&per_page=10",
                repository.path()
            ),
        )
        .token(actions_token.as_str()),
    )
    .await?;
    let page: WorkflowRunsPage =
        serde_json::from_value(ok_json(&response)?).map_err(|_| GitHubError::Unavailable)?;
    Ok(page.workflow_runs)
}

async fn verify_commit_chromium_marker_from_runs(
    api: &str,
    repository: &Repository,
    actions_token: &Zeroizing<String>,
    commit: &str,
    pin: ChromiumPinFile,
    workflow_runs: Vec<WorkflowRun>,
) -> Result<CommitMarkerCheck> {
    let Some(latest) = workflow_runs.into_iter().max_by_key(|run| run.id) else {
        return Ok(CommitMarkerCheck::NotAuthorized);
    };

    // Fetch canonical run record to verify latest run_attempt and metadata.
    let run_resp = send_cached(
        repository,
        request(
            Method::GET,
            api,
            &format!("{}/actions/runs/{}", repository.path(), latest.id),
        )
        .token(actions_token.as_str()),
    )
    .await?;
    let run: WorkflowRun =
        serde_json::from_value(ok_json(&run_resp)?).map_err(|_| GitHubError::Unavailable)?;

    if run.path != CHROMIUM_WORKFLOW_PATH
        || run.event != "push"
        || run.head_branch.as_deref() != Some(BRANCH)
        || run.head_sha != commit
        || !run
            .repository
            .full_name
            .eq_ignore_ascii_case(CHROMIUM_APPROVED_REPOSITORY)
    {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_run_untrusted",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message: "workflow run failed trusted repository/workflow/push/main checks".into(),
        }));
    }
    let Some(head_repo) = &run.head_repository else {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_run_untrusted",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message: "workflow run missing head_repository".into(),
        }));
    };
    if head_repo.id != run.repository.id
        || !head_repo
            .full_name
            .eq_ignore_ascii_case(CHROMIUM_APPROVED_REPOSITORY)
    {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_fork_refused",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message: "refusing Chromium CI run from forked head_repository".into(),
        }));
    }
    if run.status != "completed" {
        return Ok(CommitMarkerCheck::NotAuthorized);
    }
    if run.conclusion.as_deref() != Some("success") {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_run_failed",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message: format!(
                "latest ci.yml run {} attempt {} did not succeed (conclusion={:?})",
                run.id, run.run_attempt, run.conclusion
            ),
        }));
    }

    // Fetch jobs strictly for `(run.id, run.run_attempt)` (latest attempt only).
    let jobs = fetch_attempt_jobs(api, repository, actions_token, run.id, run.run_attempt).await?;

    let verdict_jobs: Vec<&WorkflowJob> = jobs
        .iter()
        .filter(|job| job.name == CHECKS_VERDICT_JOB_NAME)
        .collect();
    let required_jobs: Vec<&WorkflowJob> = jobs
        .iter()
        .filter(|job| job.name == REQUIRED_CHECKS_JOB_NAME)
        .collect();
    if verdict_jobs.len() != 1 || required_jobs.len() != 1 {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_jobs_invalid",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message: format!(
                "expected unique Checks verdict and Required checks jobs (got {}, {})",
                verdict_jobs.len(),
                required_jobs.len()
            ),
        }));
    }
    let verdict = verdict_jobs[0];
    let required = required_jobs[0];

    for job in [verdict, required] {
        if let Err(message) = verify_hosted_job(job, &run, commit) {
            return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
                code: "macos_signing.ci_job_untrusted",
                source_commit: Some(commit.to_owned()),
                run_id: Some(run.id),
                run_attempt: Some(run.run_attempt),
                message,
            }));
        }
    }

    // Causal ordering: `Checks verdict` must complete before or at `Required checks` completion.
    if let (Some(v_done), Some(r_done)) = (verdict.completed_at, required.completed_at)
        && v_done > r_done
    {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_job_order_invalid",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message: "Checks verdict completed after Required checks".into(),
        }));
    }

    // Verify unique successful `'Verify every stage'` strictly before unique successful
    // `'Authorize pinned Chromium runtime'` inside `Required checks`.
    let verify_steps: Vec<(usize, &WorkflowStep)> = required
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| step.name == VERIFY_EVERY_STAGE_STEP_NAME)
        .collect();
    let auth_steps: Vec<(usize, &WorkflowStep)> = required
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| step.name == AUTHORIZE_CHROMIUM_STEP_NAME)
        .collect();

    if auth_steps.is_empty() {
        return Ok(CommitMarkerCheck::NotAuthorized);
    }
    if auth_steps.len() != 1 {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_marker_ambiguous",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message: "duplicate Authorize pinned Chromium runtime steps in Required checks".into(),
        }));
    }
    let (auth_idx, auth_step) = auth_steps[0];
    if auth_step.status == "completed" && auth_step.conclusion.as_deref() == Some("skipped") {
        // Unchanged pin (e.g. formatting-only touch): ignore cleanly.
        return Ok(CommitMarkerCheck::NotAuthorized);
    }
    if auth_step.status != "completed" || auth_step.conclusion.as_deref() != Some("success") {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_marker_failed",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message: format!(
                "Authorize pinned Chromium runtime step did not succeed (status={:?}, conclusion={:?})",
                auth_step.status, auth_step.conclusion
            ),
        }));
    }

    if verify_steps.len() != 1 {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_marker_order_invalid",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message: "expected unique Verify every stage step in Required checks".into(),
        }));
    }
    let (verify_idx, verify_step) = verify_steps[0];
    if verify_step.status != "completed" || verify_step.conclusion.as_deref() != Some("success") {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_marker_order_invalid",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message: "Verify every stage step did not succeed".into(),
        }));
    }
    let ordered = match (verify_step.number, auth_step.number) {
        (Some(v_num), Some(a_num)) => v_num < a_num,
        _ => verify_idx < auth_idx,
    };
    if !ordered {
        return Ok(CommitMarkerCheck::Rejected(ChromiumVerificationError {
            code: "macos_signing.ci_marker_order_invalid",
            source_commit: Some(commit.to_owned()),
            run_id: Some(run.id),
            run_attempt: Some(run.run_attempt),
            message:
                "Authorize pinned Chromium runtime must appear strictly after Verify every stage"
                    .into(),
        }));
    }

    Ok(CommitMarkerCheck::Authorized(VerifiedChromiumRelease {
        repository: run.repository.full_name,
        repository_id: run.repository.id,
        source_commit: commit.to_owned(),
        workflow_path: run.path,
        run_id: run.id,
        run_number: run.run_number,
        run_attempt: run.run_attempt,
        checks_verdict_job_id: verdict.id,
        required_checks_job_id: required.id,
        pin,
    }))
}

fn verify_hosted_job(
    job: &WorkflowJob,
    run: &WorkflowRun,
    commit: &str,
) -> std::result::Result<(), String> {
    if job.run_id != run.id || job.run_attempt != run.run_attempt || job.head_sha != commit {
        return Err(format!(
            "job {:?} run/attempt/sha mismatch (expected {}/{}/{commit})",
            job.name, run.id, run.run_attempt
        ));
    }
    if job.status != "completed" || job.conclusion.as_deref() != Some("success") {
        return Err(format!(
            "job {:?} did not succeed (status={:?}, conclusion={:?})",
            job.name, job.status, job.conclusion
        ));
    }
    if job.runner_group_name.as_deref() != Some("GitHub Actions") {
        return Err(format!(
            "job {:?} was not executed by GitHub Actions hosted runner group (got {:?})",
            job.name, job.runner_group_name
        ));
    }
    if job.labels.is_empty()
        || !job
            .labels
            .iter()
            .all(|label| HOSTED_LINUX_LABELS.contains(&label.as_str()))
    {
        return Err(format!(
            "job {:?} ran on non-hosted runner labels {:?}",
            job.name, job.labels
        ));
    }
    if let (Some(start), Some(end)) = (job.started_at, job.completed_at)
        && start > end
    {
        return Err(format!("job {:?} has inverted timestamps", job.name));
    }
    Ok(())
}

async fn fetch_attempt_jobs(
    api: &str,
    repository: &Repository,
    actions_token: &Zeroizing<String>,
    run_id: i64,
    attempt: u32,
) -> Result<Vec<WorkflowJob>> {
    let mut all = Vec::new();
    for page in 1..=5 {
        let response = send_cached(
            repository,
            request(
                Method::GET,
                api,
                &format!(
                    "{}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page={PAGE_SIZE}&page={page}",
                    repository.path()
                ),
            )
            .token(actions_token.as_str()),
        )
        .await?;
        let data: JobsPage =
            serde_json::from_value(ok_json(&response)?).map_err(|_| GitHubError::Unavailable)?;
        let count = data.jobs.len();
        all.extend(data.jobs);
        if all.len() >= data.total_count || count < PAGE_SIZE {
            return Ok(all);
        }
    }
    Err(GitHubError::Unavailable)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{
        Json, Router,
        body::Bytes,
        extract::{Path as AxumPath, Query, State},
        http::{HeaderMap, StatusCode},
        routing::{get, post},
    };
    use chrono::TimeDelta;
    use orbit_hub_test_support::github::{TEST_KEY, store_app};
    use tokio::net::TcpListener;

    use super::*;

    const OLDER_MERGE: &str = "0000000000000000000000000000000000000001";
    const FEATURE_PIN_COMMIT: &str = "ffffffffffffffffffffffffffffffffffffffff";
    const FEATURE_NEWER_1: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
    const FEATURE_NEWER_2: &str = "dddddddddddddddddddddddddddddddddddddddd";
    const PIN_COMMIT: &str = "1111111111111111111111111111111111111111";
    const NEWER_COMMIT_1: &str = "2222222222222222222222222222222222222222";
    const NEWER_COMMIT_2: &str = "3333333333333333333333333333333333333333";
    const TEST_CEF_VERSION: &str = "156.0.26+g8ea0c73+chromium-156.0.8078.88";
    const TEST_PLATFORM: &str = "macosarm64";
    const TEST_TAG: &str = "cef-156.0.26-g8ea0c73";
    const TEST_ASSET: &str = "conn-cef-macos-arm64.zip";

    fn test_upstream_bytes() -> Vec<u8> {
        b"BZh91AY&SYfake-pinned-cef-tar-bz2-payload".to_vec()
    }

    fn test_signed_zip_bytes() -> Vec<u8> {
        b"PK\x03\x04signed-chromium-runtime-zip".to_vec()
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        HEXLOWER.encode(&Sha256::digest(bytes))
    }

    fn test_policy(upstream: &[u8]) -> ChromiumPinPolicy {
        ChromiumPinPolicy {
            cef_version: TEST_CEF_VERSION.into(),
            platform: TEST_PLATFORM.into(),
            upstream_sha256: sha256_hex(upstream),
            upstream_bytes: upstream.len() as u64,
            release_tag: TEST_TAG.into(),
            asset_name: TEST_ASSET.into(),
        }
    }

    async fn store_test_github_credentials() {
        store_app(TEST_KEY).await;
    }

    #[test]
    fn policy_key_tag_urls_and_pin_parsing_match_contract() {
        let upstream = test_upstream_bytes();
        let policy = test_policy(&upstream);
        policy.validate().unwrap();

        assert_eq!(
            policy.public_download_url(),
            "https://github.com/hardimpactdev/orbit/releases/download/cef-156.0.26-g8ea0c73/conn-cef-macos-arm64.zip"
        );
        assert_eq!(
            policy.upstream_url(),
            "https://cef-builds.spotifycdn.com/cef_binary_156.0.26%2Bg8ea0c73%2Bchromium-156.0.8078.88_macosarm64_minimal.tar.bz2"
        );

        let key = policy.idempotency_key();
        assert!(key.starts_with("auto:chromium:"));
        assert_eq!(key.len(), "auto:chromium:".len() + 64);
        assert!(orbit_hub_core::db::idempotency::is_valid_key(&key));

        let expected_hash = {
            let mut h = Sha256::new();
            h.update(TEST_CEF_VERSION.as_bytes());
            h.update([0u8]);
            h.update(TEST_PLATFORM.as_bytes());
            HEXLOWER.encode(&h.finalize())
        };
        assert_eq!(key, format!("auto:chromium:{expected_hash}"));

        // Pin JSON strict validation (unknown field refused).
        let raw = json!({
            "cef_version": TEST_CEF_VERSION,
            "platform": TEST_PLATFORM,
            "upstream_sha256": sha256_hex(&upstream),
            "upstream_bytes": upstream.len(),
        })
        .to_string();
        let pin = ChromiumPinFile::parse(raw.as_bytes()).unwrap();
        assert!(pin.matches_policy(&policy));

        let extra = json!({
            "cef_version": TEST_CEF_VERSION,
            "platform": TEST_PLATFORM,
            "upstream_sha256": sha256_hex(&upstream),
            "upstream_bytes": upstream.len(),
            "extra": true
        })
        .to_string();
        assert!(ChromiumPinFile::parse(extra.as_bytes()).is_err());
    }

    type UploadedAssets = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    #[derive(Clone)]
    struct MockServer {
        base_url: String,
        pin_json: Vec<u8>,
        upstream_bytes: Vec<u8>,
        requested_tokens: Arc<Mutex<Vec<Value>>>,
        release_created: Arc<Mutex<Option<Value>>>,
        uploaded_assets: UploadedAssets,
        public_download_override: Arc<Mutex<Option<Vec<u8>>>>,
        extra_write_permission: Arc<Mutex<bool>>,
        step_order_swapped: Arc<Mutex<bool>>,
        auth_headers_seen_on_public: Arc<Mutex<usize>>,
    }

    async fn start_mock_server(pin_json: Vec<u8>, upstream_bytes: Vec<u8>) -> (String, MockServer) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://{addr}");
        let state = MockServer {
            base_url: base_url.clone(),
            pin_json,
            upstream_bytes,
            requested_tokens: Arc::new(Mutex::new(Vec::new())),
            release_created: Arc::new(Mutex::new(None)),
            uploaded_assets: Arc::new(Mutex::new(Vec::new())),
            public_download_override: Arc::new(Mutex::new(None)),
            extra_write_permission: Arc::new(Mutex::new(false)),
            step_order_swapped: Arc::new(Mutex::new(false)),
            auth_headers_seen_on_public: Arc::new(Mutex::new(0)),
        };

        let app = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/installation",
                get(|| async { Json(json!({"id": 77})) }),
            )
            .route(
                "/app/installations/77/access_tokens",
                post(|State(s): State<MockServer>, Json(body): Json<Value>| async move {
                    s.requested_tokens.lock().unwrap().push(body.clone());
                    let mut perms = body["permissions"].clone();
                    if *s.extra_write_permission.lock().unwrap()
                        && let Some(map) = perms.as_object_mut()
                    {
                        map.insert("workflows".into(), json!("write"));
                    }
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "token": "ghs_narrow_test_token",
                            "expires_at": (Utc::now() + TimeDelta::hours(1)).to_rfc3339(),
                            "permissions": perms
                        })),
                    )
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/commits",
                get(
                    |Query(q): Query<std::collections::HashMap<String, String>>| async move {
                        if q.get("path").map(String::as_str) == Some(CHROMIUM_PIN_PATH) {
                            // Real GitHub merge-queue behavior: `commits?path=...` returns the
                            // 2nd-parent introducing feature commit `FEATURE_PIN_COMMIT`, NOT the
                            // 1st-parent merge-queue merge commit `PIN_COMMIT`!
                            return Json(json!([
                                {"sha": FEATURE_PIN_COMMIT, "parents": [{"sha": OLDER_MERGE}]}
                            ]));
                        }
                        // Realistic 2-parent merge-queue graph interleaved with feature commits:
                        //   NEWER_COMMIT_2 (M3) -> [M2=NEWER_COMMIT_1, F3=FEATURE_NEWER_2]
                        //   NEWER_COMMIT_1 (M2) -> [M1=PIN_COMMIT,     F2=FEATURE_NEWER_1]
                        //   PIN_COMMIT     (M1) -> [M0=OLDER_MERGE,    F1=FEATURE_PIN_COMMIT]
                        //   OLDER_MERGE    (M0) -> [] (before chromium-pin.json existed)
                        Json(json!([
                            {"sha": NEWER_COMMIT_2, "parents": [{"sha": NEWER_COMMIT_1}, {"sha": FEATURE_NEWER_2}]},
                            {"sha": FEATURE_NEWER_2, "parents": [{"sha": NEWER_COMMIT_1}]},
                            {"sha": NEWER_COMMIT_1, "parents": [{"sha": PIN_COMMIT}, {"sha": FEATURE_NEWER_1}]},
                            {"sha": FEATURE_NEWER_1, "parents": [{"sha": PIN_COMMIT}]},
                            {"sha": PIN_COMMIT, "parents": [{"sha": OLDER_MERGE}, {"sha": FEATURE_PIN_COMMIT}]},
                            {"sha": FEATURE_PIN_COMMIT, "parents": [{"sha": OLDER_MERGE}]},
                            {"sha": OLDER_MERGE, "parents": []}
                        ]))
                    },
                ),
            )
            .route(
                "/repos/hardimpactdev/orbit/contents/conn/apps/gpui/scripts/chromium-pin.json",
                get(
                    |State(s): State<MockServer>,
                     Query(q): Query<std::collections::HashMap<String, String>>| async move {
                        if q.get("ref").map(String::as_str) == Some(OLDER_MERGE) {
                            return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
                        }
                        (
                            StatusCode::OK,
                            Json(json!({
                                "type": "file",
                                "encoding": "base64",
                                "content": STANDARD.encode(&s.pin_json)
                            })),
                        )
                    },
                ),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/workflows/ci.yml/runs",
                get(
                    |Query(q): Query<std::collections::HashMap<String, String>>| async move {
                        if q.get("head_sha").map(String::as_str) != Some(PIN_COMMIT) {
                            return Json(json!({"workflow_runs": []}));
                        }
                        Json(json!({
                            "workflow_runs": [{
                                "id": 9001,
                                "run_number": 500,
                                "run_attempt": 1,
                                "path": CHROMIUM_WORKFLOW_PATH,
                                "event": "push",
                                "head_branch": "main",
                                "head_sha": PIN_COMMIT,
                                "status": "completed",
                                "conclusion": "success",
                                "repository": {"id": 42, "full_name": CHROMIUM_APPROVED_REPOSITORY},
                                "head_repository": {"id": 42, "full_name": CHROMIUM_APPROVED_REPOSITORY}
                            }]
                        }))
                    },
                ),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9001",
                get(|| async {
                    Json(json!({
                        "id": 9001,
                        "run_number": 500,
                        "run_attempt": 1,
                        "path": CHROMIUM_WORKFLOW_PATH,
                        "event": "push",
                        "head_branch": "main",
                        "head_sha": PIN_COMMIT,
                        "status": "completed",
                        "conclusion": "success",
                        "repository": {"id": 42, "full_name": CHROMIUM_APPROVED_REPOSITORY},
                        "head_repository": {"id": 42, "full_name": CHROMIUM_APPROVED_REPOSITORY}
                    }))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9001/attempts/1/jobs",
                get(|State(s): State<MockServer>| async move {
                    let t0 = Utc::now() - TimeDelta::minutes(5);
                    let swapped = *s.step_order_swapped.lock().unwrap();
                    let steps = if swapped {
                        json!([
                            {"name": AUTHORIZE_CHROMIUM_STEP_NAME, "status": "completed", "conclusion": "success", "number": 2},
                            {"name": VERIFY_EVERY_STAGE_STEP_NAME, "status": "completed", "conclusion": "success", "number": 3}
                        ])
                    } else {
                        json!([
                            {"name": VERIFY_EVERY_STAGE_STEP_NAME, "status": "completed", "conclusion": "success", "number": 2},
                            {"name": AUTHORIZE_CHROMIUM_STEP_NAME, "status": "completed", "conclusion": "success", "number": 3}
                        ])
                    };
                    Json(json!({
                        "total_count": 2,
                        "jobs": [
                            {
                                "id": 101,
                                "run_id": 9001,
                                "run_attempt": 1,
                                "head_sha": PIN_COMMIT,
                                "name": CHECKS_VERDICT_JOB_NAME,
                                "status": "completed",
                                "conclusion": "success",
                                "started_at": (t0 + TimeDelta::seconds(10)).to_rfc3339(),
                                "completed_at": (t0 + TimeDelta::seconds(20)).to_rfc3339(),
                                "labels": ["ubuntu-24.04"],
                                "runner_group_name": "GitHub Actions",
                                "steps": []
                            },
                            {
                                "id": 102,
                                "run_id": 9001,
                                "run_attempt": 1,
                                "head_sha": PIN_COMMIT,
                                "name": REQUIRED_CHECKS_JOB_NAME,
                                "status": "completed",
                                "conclusion": "success",
                                "started_at": (t0 + TimeDelta::seconds(25)).to_rfc3339(),
                                "completed_at": (t0 + TimeDelta::seconds(35)).to_rfc3339(),
                                "labels": ["ubuntu-24.04"],
                                "runner_group_name": "GitHub Actions",
                                "steps": steps
                            }
                        ]
                    }))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/tags/{tag}",
                get(
                    |State(s): State<MockServer>, AxumPath(tag): AxumPath<String>| async move {
                        if s.release_created.lock().unwrap().is_none() {
                            return (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})));
                        }
                        let assets: Vec<Value> = s
                            .uploaded_assets
                            .lock()
                            .unwrap()
                            .iter()
                            .enumerate()
                            .map(|(idx, (name, bytes))| {
                                json!({
                                    "id": 500 + idx as u64,
                                    "name": name,
                                    "state": "uploaded",
                                    "size": bytes.len(),
                                    "browser_download_url": format!("{}/hardimpactdev/orbit/releases/download/{tag}/{name}", s.base_url)
                                })
                            })
                            .collect();
                        (
                            StatusCode::OK,
                            Json(json!({
                                "id": 300,
                                "tag_name": tag,
                                "draft": false,
                                "upload_url": format!("{}/uploads/releases/300/assets{{?name,label}}", s.base_url),
                                "assets": assets
                            })),
                        )
                    },
                ),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases",
                post(|State(s): State<MockServer>, Json(body): Json<Value>| async move {
                    *s.release_created.lock().unwrap() = Some(body.clone());
                    let tag = body["tag_name"].as_str().unwrap_or(TEST_TAG);
                    (
                        StatusCode::CREATED,
                        Json(json!({
                            "id": 300,
                            "tag_name": tag,
                            "draft": false,
                            "upload_url": format!("{}/uploads/releases/300/assets{{?name,label}}", s.base_url),
                            "assets": []
                        })),
                    )
                }),
            )
            .route(
                "/uploads/releases/300/assets",
                post(
                    |State(s): State<MockServer>,
                     Query(q): Query<std::collections::HashMap<String, String>>,
                     body: Bytes| async move {
                        let name = q.get("name").cloned().unwrap_or_default();
                        let mut assets = s.uploaded_assets.lock().unwrap();
                        if assets.iter().any(|(existing, _)| existing == &name) {
                            return (
                                StatusCode::UNPROCESSABLE_ENTITY,
                                Json(json!({"message": "already_exists"})),
                            );
                        }
                        assets.push((name.clone(), body.to_vec()));
                        (
                            StatusCode::CREATED,
                            Json(json!({
                                "id": 500,
                                "name": name,
                                "state": "uploaded",
                                "size": body.len(),
                                "browser_download_url": format!("{}/hardimpactdev/orbit/releases/download/{TEST_TAG}/{name}", s.base_url)
                            })),
                        )
                    },
                ),
            )
            .route(
                "/hardimpactdev/orbit/releases/download/{tag}/{name}",
                get(|State(s): State<MockServer>, headers: HeaderMap| async move {
                    if headers.contains_key(header::AUTHORIZATION) {
                        *s.auth_headers_seen_on_public.lock().unwrap() += 1;
                    }
                    let mut resp_headers = HeaderMap::new();
                    resp_headers.insert(
                        header::LOCATION,
                        format!("{}/cdn/signed.zip", s.base_url).parse().unwrap(),
                    );
                    (StatusCode::FOUND, resp_headers)
                }),
            )
            .route(
                "/cdn/signed.zip",
                get(|State(s): State<MockServer>, headers: HeaderMap| async move {
                    if headers.contains_key(header::AUTHORIZATION) {
                        *s.auth_headers_seen_on_public.lock().unwrap() += 1;
                    }
                    if let Some(override_bytes) = s.public_download_override.lock().unwrap().clone() {
                        return (StatusCode::OK, override_bytes);
                    }
                    let bytes = s
                        .uploaded_assets
                        .lock()
                        .unwrap()
                        .first()
                        .map(|(_, b)| b.clone())
                        .unwrap_or_default();
                    (StatusCode::OK, bytes)
                }),
            )
            .route(
                "/cef_binary_156.0.26%2Bg8ea0c73%2Bchromium-156.0.8078.88_macosarm64_minimal.tar.bz2",
                get(|State(s): State<MockServer>| async move {
                    (StatusCode::OK, s.upstream_bytes.clone())
                }),
            )
            .with_state(state.clone());

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (base_url, state)
    }

    #[laravel::test(app = crate::app::testing)]
    async fn discovers_marker_after_newer_commits_publishes_narrowly_and_verifies_public_download(
        _app: laravel::Application,
    ) {
        store_test_github_credentials().await;
        let upstream = test_upstream_bytes();
        let signed = test_signed_zip_bytes();
        let policy = test_policy(&upstream);
        let pin_json = json!({
            "cef_version": TEST_CEF_VERSION,
            "platform": TEST_PLATFORM,
            "upstream_sha256": policy.upstream_sha256,
            "upstream_bytes": policy.upstream_bytes,
        })
        .to_string()
        .into_bytes();

        let (base_url, server) = start_mock_server(pin_json, upstream.clone()).await;
        let settings = Settings::new(
            CHROMIUM_APPROVED_REPOSITORY,
            REQUIRED_CHECKS_JOB_NAME.into(),
        )
        .unwrap();

        // 1. In a realistic 2-parent merge-queue graph, the exact first-parent merge commit
        //    `PIN_COMMIT` (NOT 2nd-parent feature commit `FEATURE_PIN_COMMIT`) is selected even
        //    after newer 2-parent merges (`NEWER_COMMIT_1`, `NEWER_COMMIT_2`) landed on `main`!
        let inspection = settings
            .inspect_chromium_release(&base_url, &policy)
            .await
            .unwrap();
        assert_eq!(inspection.branch_head, NEWER_COMMIT_2);
        assert_eq!(
            inspection.main_commits,
            vec![
                NEWER_COMMIT_2.to_owned(),
                NEWER_COMMIT_1.to_owned(),
                PIN_COMMIT.to_owned(),
                OLDER_MERGE.to_owned(),
            ],
            "first-parent main chain must exclude 2nd-parent PR feature commits"
        );
        assert!(inspection.is_same_or_descendant_on_main(NEWER_COMMIT_2, PIN_COMMIT));
        let ChromiumDiscovery::Candidate(cand) = inspection.discovery else {
            panic!(
                "expected verified Chromium candidate, got {:?}",
                inspection.discovery
            );
        };
        assert_eq!(cand.source_commit, PIN_COMMIT);
        assert_eq!(cand.run_id, 9001);
        assert_eq!(cand.run_attempt, 1);

        // 2. Upstream download verifies exact bytes, bzip2 magic, and SHA-256.
        let staging = tempfile::tempdir().unwrap();
        let downloaded = download_chromium_upstream_tarball_from_url(
            &policy.upstream_url_with_base(&base_url),
            &policy,
            staging.path(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(downloaded.bytes, upstream.len() as u64);
        assert_eq!(downloaded.sha256.as_str(), policy.upstream_sha256);

        // 3. Narrow release publish uses separate `contents: write`-only token, prerelease=true,
        //    make_latest="false", ONE asset (no .sha256 sidecar).
        let published = settings
            .publish_chromium_release_asset(&base_url, &policy, PIN_COMMIT, signed.clone())
            .await
            .unwrap();
        assert!(!published.already_existed);
        assert_eq!(published.asset_name, TEST_ASSET);
        assert_eq!(published.size, signed.len() as u64);

        let created = server.release_created.lock().unwrap().clone().unwrap();
        assert_eq!(created["tag_name"], TEST_TAG);
        assert_eq!(created["prerelease"], true);
        assert_eq!(created["draft"], false);
        assert_eq!(created["make_latest"], "false");
        assert_eq!(server.uploaded_assets.lock().unwrap().len(), 1);

        // Second publish call must NOT reupload or overwrite!
        let second = settings
            .publish_chromium_release_asset(&base_url, &policy, PIN_COMMIT, signed.clone())
            .await
            .unwrap();
        assert!(second.already_existed);
        assert_eq!(server.uploaded_assets.lock().unwrap().len(), 1);

        // 4. Verify public unauthenticated download across redirect (zero auth headers sent!).
        let signed_sha = Sha256Hex::parse(&sha256_hex(&signed)).unwrap();
        verify_public_chromium_download_from_url(
            &policy.public_download_url_with_base(&base_url),
            &signed_sha,
            signed.len() as u64,
            false,
        )
        .await
        .unwrap();
        assert_eq!(*server.auth_headers_seen_on_public.lock().unwrap(), 0);

        // 5. Mismatching bytes on GitHub fail closed!
        *server.public_download_override.lock().unwrap() =
            Some(b"PK\x03\x04tampered-public-bytes".to_vec());
        assert!(matches!(
            verify_public_chromium_download_from_url(
                &policy.public_download_url_with_base(&base_url),
                &signed_sha,
                signed.len() as u64,
                false,
            )
            .await,
            Err(ChromiumPublishError::PublishedAssetMismatch { .. })
        ));

        // 6. Verify exact token scopes requested (read tokens separate from contents:write token).
        let tokens = server.requested_tokens.lock().unwrap().clone();
        assert_eq!(
            tokens[0],
            json!({"repositories": ["orbit"], "permissions": {"contents": "read", "checks": "read"}})
        );
        assert_eq!(
            tokens[1],
            json!({"repositories": ["orbit"], "permissions": {"actions": "read"}})
        );
        assert_eq!(
            tokens[2],
            json!({"repositories": ["orbit"], "permissions": {"contents": "write"}})
        );

        // 7. Overly broad write token (e.g. unexpected `workflows: write`) must be refused!
        *server.extra_write_permission.lock().unwrap() = true;
        assert!(matches!(
            settings
                .publish_chromium_release_asset(&base_url, &policy, PIN_COMMIT, signed.clone())
                .await,
            Err(ChromiumPublishError::AuthRefused {
                code: "macos_signing.publish_scope_excessive",
                ..
            })
        ));
        *server.extra_write_permission.lock().unwrap() = false;

        // 8. Marker appearing BEFORE `Verify every stage` must be rejected!
        *server.step_order_swapped.lock().unwrap() = true;
        let bad = settings
            .inspect_chromium_release(&base_url, &policy)
            .await
            .unwrap();
        assert!(matches!(
            bad.discovery,
            ChromiumDiscovery::Rejected(ChromiumVerificationError {
                code: "macos_signing.ci_marker_order_invalid",
                ..
            })
        ));
        *server.step_order_swapped.lock().unwrap() = false;

        // 9. Only exact same CEF version and arch (`macosarm64`) are admitted: different version
        //    returns `None` before any Actions API call; non-arm64 platform is refused as invalid.
        // Start cold so an unexpected Actions read cannot hide behind an earlier token.
        crate::github::read_cache::resolve().await.unwrap().clear();
        let tokens_before = server.requested_tokens.lock().unwrap().len();
        let mut wrong_version_policy = policy.clone();
        wrong_version_policy.cef_version = "157.0.1+g1234567+chromium-157.0.0.1".into();
        wrong_version_policy.release_tag = "cef-157.0.1-g1234567".into();
        let mismatch = settings
            .inspect_chromium_release(&base_url, &wrong_version_policy)
            .await
            .unwrap();
        assert_eq!(mismatch.discovery, ChromiumDiscovery::None);
        // Only the read token was requested; no Actions token was minted.
        let tokens_after = server.requested_tokens.lock().unwrap().clone();
        assert_eq!(tokens_after.len(), tokens_before + 1);
        assert_eq!(
            tokens_after[tokens_before],
            json!({"repositories": ["orbit"], "permissions": {"contents": "read", "checks": "read"}})
        );

        let mut wrong_arch_policy = policy.clone();
        wrong_arch_policy.platform = "macosx64".into();
        assert_eq!(
            settings
                .inspect_chromium_release(&base_url, &wrong_arch_policy)
                .await
                .unwrap_err(),
            GitHubError::Invalid("chromium pin policy")
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn batched_merge_queue_walks_from_transition_to_first_ci_push_and_never_skips_ineligible(
        _app: laravel::Application,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        store_test_github_credentials().await;
        let upstream = test_upstream_bytes();
        let policy = test_policy(&upstream);
        let pin_json = json!({
            "cef_version": TEST_CEF_VERSION,
            "platform": TEST_PLATFORM,
            "upstream_sha256": policy.upstream_sha256,
            "upstream_bytes": policy.upstream_bytes,
        })
        .to_string()
        .into_bytes();

        // Batched merge-queue push:
        //   main_commits = [NEWER_COMMIT_2, NEWER_COMMIT_1 (batch tip), PIN_COMMIT (k=2, non-tip), OLDER_MERGE]
        // `PIN_COMMIT` introduced the pin inside a 2-commit merge-queue batch and has ZERO `ci.yml`
        // push runs; `NEWER_COMMIT_1` is the batch tip that ran `ci.yml` push and emitted the marker.
        let batch_tip_run_failed = Arc::new(AtomicBool::new(false));
        let tip_failed_runs = Arc::clone(&batch_tip_run_failed);
        let tip_failed_run = Arc::clone(&batch_tip_run_failed);
        let pin_b64 = STANDARD.encode(&pin_json);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());

        let app = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/installation",
                get(async || Json(json!({"id": 77}))),
            )
            .route(
                "/app/installations/77/access_tokens",
                post(|Json(body): Json<Value>| async move {
                    Json(json!({
                        "token": "ghs_batch_token",
                        "permissions": body["permissions"],
                        "expires_at": (Utc::now() + TimeDelta::minutes(55)).to_rfc3339()
                    }))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/commits",
                get(async || {
                    Json(json!([
                        {
                            "sha": NEWER_COMMIT_2,
                            "parents": [{"sha": NEWER_COMMIT_1}, {"sha": FEATURE_NEWER_2}]
                        },
                        {
                            "sha": NEWER_COMMIT_1,
                            "parents": [{"sha": PIN_COMMIT}, {"sha": FEATURE_NEWER_1}]
                        },
                        {
                            "sha": PIN_COMMIT,
                            "parents": [{"sha": OLDER_MERGE}, {"sha": FEATURE_PIN_COMMIT}]
                        },
                        {
                            "sha": OLDER_MERGE,
                            "parents": []
                        }
                    ]))
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/contents/conn/apps/gpui/scripts/chromium-pin.json",
                get({
                    let pin_b64 = pin_b64.clone();
                    move |Query(q): Query<std::collections::HashMap<String, String>>| {
                        let pin_b64 = pin_b64.clone();
                        async move {
                            match q.get("ref").map(String::as_str) {
                                Some(OLDER_MERGE) => {
                                    (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"})))
                                }
                                _ => (
                                    StatusCode::OK,
                                    Json(json!({
                                        "type": "file",
                                        "encoding": "base64",
                                        "content": pin_b64
                                    })),
                                ),
                            }
                        }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/workflows/ci.yml/runs",
                get(move |Query(q): Query<std::collections::HashMap<String, String>>| {
                    let failed = tip_failed_runs.load(Ordering::SeqCst);
                    async move {
                        match q.get("head_sha").map(String::as_str) {
                            // Transition commit k=2 was NOT the batch tip -> zero main push runs!
                            Some(PIN_COMMIT) => Json(json!({"workflow_runs": []})),
                            // Batch tip k=1 HAS the first main push run.
                            Some(NEWER_COMMIT_1) => Json(json!({
                                "workflow_runs": [{
                                    "id": 9101,
                                    "run_number": 510,
                                    "run_attempt": 1,
                                    "path": ".github/workflows/ci.yml",
                                    "event": "push",
                                    "head_branch": "main",
                                    "head_sha": NEWER_COMMIT_1,
                                    "status": "completed",
                                    "conclusion": if failed { "failure" } else { "success" },
                                    "repository": {"id": 42, "full_name": "hardimpactdev/orbit"},
                                    "head_repository": {"id": 42, "full_name": "hardimpactdev/orbit"}
                                }]
                            })),
                            // Newer commit k=0 also has a successful run (must NEVER be skipped to
                            // if k=1's run is ineligible!).
                            Some(NEWER_COMMIT_2) => Json(json!({
                                "workflow_runs": [{
                                    "id": 9102,
                                    "run_number": 511,
                                    "run_attempt": 1,
                                    "path": ".github/workflows/ci.yml",
                                    "event": "push",
                                    "head_branch": "main",
                                    "head_sha": NEWER_COMMIT_2,
                                    "status": "completed",
                                    "conclusion": "success",
                                    "repository": {"id": 42, "full_name": "hardimpactdev/orbit"},
                                    "head_repository": {"id": 42, "full_name": "hardimpactdev/orbit"}
                                }]
                            })),
                            _ => Json(json!({"workflow_runs": []})),
                        }
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9101",
                get(move || {
                    let failed = tip_failed_run.load(Ordering::SeqCst);
                    async move {
                        Json(json!({
                            "id": 9101,
                            "run_number": 510,
                            "run_attempt": 1,
                            "path": ".github/workflows/ci.yml",
                            "event": "push",
                            "head_branch": "main",
                            "head_sha": NEWER_COMMIT_1,
                            "status": "completed",
                            "conclusion": if failed { "failure" } else { "success" },
                            "repository": {"id": 42, "full_name": "hardimpactdev/orbit"},
                            "head_repository": {"id": 42, "full_name": "hardimpactdev/orbit"}
                        }))
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/actions/runs/9101/attempts/1/jobs",
                get(async || {
                    Json(json!({
                        "total_count": 2,
                        "jobs": [
                            {
                                "id": 91011,
                                "run_id": 9101,
                                "run_attempt": 1,
                                "head_sha": NEWER_COMMIT_1,
                                "name": CHECKS_VERDICT_JOB_NAME,
                                "status": "completed",
                                "conclusion": "success",
                                "runner_group_name": "GitHub Actions",
                                "labels": ["ubuntu-24.04"],
                                "steps": []
                            },
                            {
                                "id": 91012,
                                "run_id": 9101,
                                "run_attempt": 1,
                                "head_sha": NEWER_COMMIT_1,
                                "name": REQUIRED_CHECKS_JOB_NAME,
                                "status": "completed",
                                "conclusion": "success",
                                "runner_group_name": "GitHub Actions",
                                "labels": ["ubuntu-24.04"],
                                "steps": [
                                    {
                                        "name": VERIFY_EVERY_STAGE_STEP_NAME,
                                        "status": "completed",
                                        "conclusion": "success",
                                        "number": 10
                                    },
                                    {
                                        "name": AUTHORIZE_CHROMIUM_STEP_NAME,
                                        "status": "completed",
                                        "conclusion": "success",
                                        "number": 11
                                    }
                                ]
                            }
                        ]
                    }))
                }),
            );

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let settings = Settings::new(
            CHROMIUM_APPROVED_REPOSITORY,
            REQUIRED_CHECKS_JOB_NAME.into(),
        )
        .unwrap();

        // 1. Positive: walks k=2 (no ci.yml push) -> k=1 (batch tip with pin + marker) and authorizes k=1!
        let ok = settings
            .inspect_chromium_release(&base_url, &policy)
            .await
            .unwrap();
        match ok.discovery {
            ChromiumDiscovery::Candidate(cand) => {
                assert_eq!(cand.source_commit, NEWER_COMMIT_1);
                assert_eq!(cand.run_id, 9101);
            }
            other => panic!("expected batch tip NEWER_COMMIT_1 candidate, got {other:?}"),
        }

        // 2. Negative: if the first ci.yml run at k=1 failed / is ineligible, MUST reject k=1 and
        //    NEVER skip forward to k=0 (`NEWER_COMMIT_2`)!
        batch_tip_run_failed.store(true, Ordering::SeqCst);
        let rejected = settings
            .inspect_chromium_release(&base_url, &policy)
            .await
            .unwrap();
        assert!(matches!(
            rejected.discovery,
            ChromiumDiscovery::Rejected(ChromiumVerificationError {
                code: "macos_signing.ci_run_failed",
                source_commit: Some(commit),
                ..
            }) if commit == NEWER_COMMIT_1
        ));
    }

    #[laravel::test(app = crate::app::testing)]
    async fn recovers_definitively_stale_empty_starter_asset_without_touching_concurrent_foreign_or_uploaded(
        _app: laravel::Application,
    ) {
        store_test_github_credentials().await;
        let upstream = test_upstream_bytes();
        let signed = test_signed_zip_bytes();
        let policy = test_policy(&upstream);

        let current_asset: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let deleted_ids: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let rechecked_ids: Arc<Mutex<Vec<u64>>> = Arc::new(Mutex::new(Vec::new()));
        let uploaded_count: Arc<Mutex<usize>> = Arc::new(Mutex::new(0));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());

        let asset_tag = Arc::clone(&current_asset);
        let asset_get = Arc::clone(&current_asset);
        let asset_del = Arc::clone(&current_asset);
        let asset_up = Arc::clone(&current_asset);
        let recheck_cb = Arc::clone(&rechecked_ids);
        let del_cb = Arc::clone(&deleted_ids);
        let up_cb = Arc::clone(&uploaded_count);
        let base_tag = base_url.clone();
        let base_up = base_url.clone();

        let app = Router::new()
            .route(
                "/repos/hardimpactdev/orbit/installation",
                get(async || Json(json!({"id": 77}))),
            )
            .route(
                "/app/installations/77/access_tokens",
                post(|Json(body): Json<Value>| async move {
                    Json(json!({
                        "token": "ghs_starter_token",
                        "permissions": body["permissions"],
                        "expires_at": (Utc::now() + TimeDelta::minutes(55)).to_rfc3339()
                    }))
                }),
            )
            .route(
                &format!("/repos/hardimpactdev/orbit/releases/tags/{TEST_TAG}"),
                get(move || {
                    let asset = asset_tag.lock().unwrap().clone();
                    let base = base_tag.clone();
                    async move {
                        let assets = asset.into_iter().collect::<Vec<_>>();
                        Json(json!({
                            "id": 300,
                            "tag_name": TEST_TAG,
                            "draft": false,
                            "upload_url": format!("{base}/uploads/releases/300/assets{{?name,label}}"),
                            "assets": assets
                        }))
                    }
                }),
            )
            .route(
                "/repos/hardimpactdev/orbit/releases/assets/{id}",
                get(move |AxumPath(id): AxumPath<u64>| {
                    recheck_cb.lock().unwrap().push(id);
                    let asset = asset_get.lock().unwrap().clone();
                    async move {
                        match asset {
                            Some(val) if val["id"].as_u64() == Some(id) => (StatusCode::OK, Json(val)),
                            _ => (StatusCode::NOT_FOUND, Json(json!({"message": "Not Found"}))),
                        }
                    }
                })
                .delete(move |AxumPath(id): AxumPath<u64>| {
                    del_cb.lock().unwrap().push(id);
                    let mut guard = asset_del.lock().unwrap();
                    let matched = guard.as_ref().is_some_and(|v| v["id"].as_u64() == Some(id));
                    if matched {
                        *guard = None;
                    }
                    async move {
                        if matched {
                            StatusCode::NO_CONTENT
                        } else {
                            StatusCode::NOT_FOUND
                        }
                    }
                }),
            )
            .route(
                "/uploads/releases/300/assets",
                post(
                    move |Query(q): Query<std::collections::HashMap<String, String>>,
                          body: Bytes| {
                        let name = q.get("name").cloned().unwrap_or_default();
                        let asset_up = Arc::clone(&asset_up);
                        let base = base_up.clone();
                        let up_cb = Arc::clone(&up_cb);
                        async move {
                            let mut guard = asset_up.lock().unwrap();
                            if guard.is_some() {
                                return (
                                    StatusCode::UNPROCESSABLE_ENTITY,
                                    Json(json!({"message": "already_exists"})),
                                );
                            }
                            *up_cb.lock().unwrap() += 1;
                            let created = json!({
                                "id": 601,
                                "name": name,
                                "state": "uploaded",
                                "size": body.len(),
                                "browser_download_url": format!("{base}/hardimpactdev/orbit/releases/download/{TEST_TAG}/{TEST_ASSET}"),
                                "created_at": Utc::now().to_rfc3339(),
                                "updated_at": Utc::now().to_rfc3339(),
                                "uploader": {"login": "orbit-acme[bot]", "type": "Bot"}
                            });
                            *guard = Some(created.clone());
                            (StatusCode::CREATED, Json(created))
                        }
                    },
                ),
            );

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let settings = Settings::new(
            CHROMIUM_APPROVED_REPOSITORY,
            REQUIRED_CHECKS_JOB_NAME.into(),
        )
        .unwrap();

        let fresh_ts = (Utc::now() - TimeDelta::seconds(30)).to_rfc3339();
        let stale_ts = (Utc::now() - TimeDelta::minutes(15)).to_rfc3339();

        // 1. Fresh 0-byte starter owned by our App bot -> PendingStarterAsset / Unavailable retry,
        //    ZERO deletes!
        *current_asset.lock().unwrap() = Some(json!({
            "id": 501,
            "name": TEST_ASSET,
            "state": "starter",
            "size": 0,
            "browser_download_url": format!("{base_url}/download"),
            "created_at": fresh_ts,
            "updated_at": fresh_ts,
            "uploader": {"login": "orbit-acme[bot]", "type": "Bot"}
        }));
        assert!(matches!(
            settings
                .inspect_chromium_release_asset(&base_url, &policy)
                .await,
            Ok(ExistingChromiumRelease::PendingStarterAsset {
                release_id: 300,
                asset_id: 501
            })
        ));
        assert!(matches!(
            settings
                .publish_chromium_release_asset(&base_url, &policy, PIN_COMMIT, signed.clone())
                .await,
            Err(ChromiumPublishError::Unavailable(_))
        ));
        assert!(deleted_ids.lock().unwrap().is_empty());

        // 2. Stale 0-byte starter owned by a DIFFERENT user/app -> fail closed, ZERO deletes!
        *current_asset.lock().unwrap() = Some(json!({
            "id": 502,
            "name": TEST_ASSET,
            "state": "starter",
            "size": 0,
            "browser_download_url": format!("{base_url}/download"),
            "created_at": stale_ts,
            "updated_at": stale_ts,
            "uploader": {"login": "other-actor", "type": "User"}
        }));
        assert!(matches!(
            settings
                .publish_chromium_release_asset(&base_url, &policy, PIN_COMMIT, signed.clone())
                .await,
            Err(ChromiumPublishError::InvalidReleaseState {
                code: "macos_signing.release_asset_incomplete",
                ..
            })
        ));
        assert!(deleted_ids.lock().unwrap().is_empty());

        // 3. Stale starter with non-zero size -> fail closed, ZERO deletes!
        *current_asset.lock().unwrap() = Some(json!({
            "id": 503,
            "name": TEST_ASSET,
            "state": "starter",
            "size": 128,
            "browser_download_url": format!("{base_url}/download"),
            "created_at": stale_ts,
            "updated_at": stale_ts,
            "uploader": {"login": "orbit-acme[bot]", "type": "Bot"}
        }));
        assert!(matches!(
            settings
                .publish_chromium_release_asset(&base_url, &policy, PIN_COMMIT, signed.clone())
                .await,
            Err(ChromiumPublishError::InvalidReleaseState {
                code: "macos_signing.release_asset_incomplete",
                ..
            })
        ));
        assert!(deleted_ids.lock().unwrap().is_empty());

        // 4. Definitively stale (>= 10 min) 0-byte starter owned by our App bot (`orbit-acme[bot]`,
        //    type=Bot): inspect returns `StaleStarterAsset`; publish rechecks asset 504 by ID,
        //    deletes ONLY 504, and uploads our verified retained ZIP cleanly!
        *current_asset.lock().unwrap() = Some(json!({
            "id": 504,
            "name": TEST_ASSET,
            "state": "starter",
            "size": 0,
            "browser_download_url": format!("{base_url}/download"),
            "created_at": stale_ts,
            "updated_at": stale_ts,
            "uploader": {"login": "orbit-acme[bot]", "type": "Bot"}
        }));
        assert!(matches!(
            settings
                .inspect_chromium_release_asset(&base_url, &policy)
                .await,
            Ok(ExistingChromiumRelease::StaleStarterAsset {
                release_id: 300,
                asset_id: 504,
                ..
            })
        ));
        let published = settings
            .publish_chromium_release_asset(&base_url, &policy, PIN_COMMIT, signed.clone())
            .await
            .unwrap();
        assert!(!published.already_existed);
        assert_eq!(published.asset_id, 601);
        assert_eq!(published.size, signed.len() as u64);
        assert_eq!(*rechecked_ids.lock().unwrap(), vec![504]);
        assert_eq!(*deleted_ids.lock().unwrap(), vec![504]);
        assert_eq!(*uploaded_count.lock().unwrap(), 1);

        // 5. Once uploaded (`state == "uploaded"`), subsequent publish NEVER deletes or overwrites!
        let again = settings
            .publish_chromium_release_asset(&base_url, &policy, PIN_COMMIT, signed)
            .await
            .unwrap();
        assert!(again.already_existed);
        assert_eq!(again.asset_id, 601);
        assert_eq!(*deleted_ids.lock().unwrap(), vec![504]);
        assert_eq!(*uploaded_count.lock().unwrap(), 1);
    }
}
