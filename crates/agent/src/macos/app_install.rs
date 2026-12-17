//! `macos.app_install`: fail-closed download, cryptographic verification, and atomic swap of
//! approved signed macOS `.app` bundles with 1-version local rollback.
//!
//! Executes 7 strictly fail-closed steps serialized under a dedicated [`APP_INSTALL_LOCK`]
//! (independent of `macos.app_sign` and `macos.polar_release`):
//!
//! 1. Static policy validation of [`AppInstallOrder`] (closed app enum, bundle ID, Team ID
//!    `9SVJ4SYB9B`, strict HTTPS URL matching `allowed_download_hosts`, `restart_if_running == false`
//!    for Commander).
//! 2. Idempotent short-circuit: when `<state_dir>/app-installs/<app>.json` matches
//!    `(source_commit, release_version, archive_sha256)` AND live `<dest>/<app>` passes `Info.plist`
//!    + deep `codesign` verification, return `outcome = "unchanged"` with zero HTTP requests.
//! 3. Direct streaming HTTPS download via `orbit_http::hardened_client` (`redirect::Policy::none()`,
//!    `no_proxy()`, explicit connect/read/total timeouts) into a `0700` staging directory, aborting
//!    immediately on byte-cap overrun and verifying exact byte count + SHA-256 (always redacting
//!    presigned query params and credentials from every log and error).
//! 4. Hardened two-pass ZIP extraction rejecting `..`, absolute paths, AppleDouble (`__MACOSX`,
//!    `._*`, `.DS_Store`), duplicate entries, special device nodes, zip bombs, and escaping symlinks
//!    while preserving Unix executable permissions and internal relative `.app`/`.framework` symlinks.
//! 5. Deep macOS code-signature, Team ID, Developer ID Application authority chain, hardened
//!    runtime, secure timestamp, `Info.plist` (including optional `expected_cef_runtime`), and
//!    bundled helper verification.
//! 6. Atomic swap into `<dest>/<app>` with 1-version local rollback under
//!    `<state_dir>/app-install-rollback/<app>/<prev_id>/`, post-swap `codesign --verify --deep --strict`
//!    re-verification with automatic atomic rollback on failure, max-1 rollback retention pruning,
//!    and non-destructive running-process detection (`running_relaunch_needed`).
//! 7. Atomic `0600` receipt persistence at `<state_dir>/app-installs/<app>.json`, unconditional
//!    RAII staging cleanup, and sanitized [`AppInstallReceipt`] return.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::OnceLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use orbit_proto::ActionError;
use orbit_proto::macos_app_install::{
    AppInstallOrder, AppInstallOutcome, AppInstallReceipt, ApprovedMacApp,
    DOWNLOAD_CONNECT_TIMEOUT, DOWNLOAD_READ_TIMEOUT, DOWNLOAD_TOTAL_TIMEOUT,
    MAX_APP_ARCHIVE_ENTRIES, MAX_APP_EXTRACTED_BYTES, MacAppInstallScope, error_code,
    redact_download_url,
};
use orbit_proto::macos_signing::{
    COMMANDER_CEF_PLIST_KEYS, SignedCefRuntimeBinding, is_valid_source_commit,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;
use zip::read::{ArchiveOffset, Config as ZipConfig, ZipArchive};

#[cfg(all(test, not(target_os = "macos")))]
use crate::mac_app_sign as app_sign;
#[cfg(target_os = "macos")]
use crate::macos::app_sign;

use app_sign::{
    CODESIGN_PATH, PLUTIL_PATH, RunControls, SystemToolRunner, ToolOutput, ToolRunError,
    ToolRunner, bounded_label, check_not_fenced, hex_digest, parse_top_level_plist_values,
    verify_signature_details,
};

/// Fixed system tool path for non-destructive running-process detection on macOS.
const PGREP_PATH: &str = "/usr/bin/pgrep";

/// Bounded timeouts for individual read-only verification system tool invocations.
const QUICK_VERIFY_TIMEOUT: Duration = Duration::from_secs(60);
const DEEP_VERIFY_TIMEOUT: Duration = Duration::from_secs(120);
const PGREP_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum byte length allowed for a symlink target stored inside an `.app` ZIP archive.
const MAX_SYMLINK_TARGET_BYTES: u64 = 4096;

/// Maximum symlink resolution hops allowed when verifying internal bundle symlink containment.
const MAX_SYMLINK_DEPTH: usize = 32;

/// Maximum number of local rollback versions retained per approved app.
const MAX_ROLLBACK_COPIES: usize = 1;

/// Hard byte cap on any sanitized diagnostic message returned by `macos.app_install`.
const MAX_ERROR_BYTES: usize = 512;

/// Process-wide lock serializing concurrent `macos.app_install` executions without blocking
/// `macos.app_sign` or `macos.polar_release`.
static APP_INSTALL_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn app_install_lock() -> &'static tokio::sync::Mutex<()> {
    APP_INSTALL_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Host filesystem context for executing `macos.app_install`.
#[derive(Debug, Clone)]
pub(crate) struct InstallEnv {
    /// Agent state root (`<state_dir>`).
    pub(crate) state_dir: PathBuf,
    /// System Applications directory (defaults to `/Applications` in production).
    pub(crate) system_applications_dir: PathBuf,
    /// Resolved `primary_user` home directory for [`MacAppInstallScope::UserApplications`].
    pub(crate) user_home_dir: Option<PathBuf>,
}

impl InstallEnv {
    /// Builds production macOS host environment using `/Applications` and the resolved user home.
    pub(crate) fn for_host(state_dir: PathBuf, user_home_dir: Option<PathBuf>) -> Self {
        Self {
            state_dir,
            system_applications_dir: PathBuf::from("/Applications"),
            user_home_dir,
        }
    }

    fn target_applications_dir(&self, scope: MacAppInstallScope) -> Result<PathBuf, ActionError> {
        match scope {
            MacAppInstallScope::Applications => Ok(self.system_applications_dir.clone()),
            MacAppInstallScope::UserApplications => {
                let home = self.user_home_dir.as_ref().ok_or_else(|| {
                    ActionError::coded(
                        error_code::HOST_REFUSED,
                        "user_applications install_scope requires a configured non-root primary_user",
                    )
                })?;
                if !home.is_absolute() {
                    return Err(ActionError::coded(
                        error_code::HOST_REFUSED,
                        "resolved primary_user home directory must be absolute",
                    ));
                }
                Ok(home.join("Applications"))
            }
        }
    }

    fn receipt_path(&self, app: ApprovedMacApp) -> PathBuf {
        self.state_dir
            .join("app-installs")
            .join(format!("{}.json", app.slug()))
    }

    fn staging_root(&self) -> PathBuf {
        self.state_dir.join("app-install-staging")
    }

    fn rollback_app_root(&self, app: ApprovedMacApp) -> PathBuf {
        self.state_dir.join("app-install-rollback").join(app.slug())
    }
}

/// Persisted local state record at `<state_dir>/app-installs/<app>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct InstalledAppRecord {
    app: ApprovedMacApp,
    source_commit: String,
    release_version: String,
    archive_sha256: String,
    install_path: String,
    install_scope: MacAppInstallScope,
    installed_at: DateTime<Utc>,
}

/// Boxed future helper for object-safe async archive fetching.
pub(crate) type FetchFuture<'a> =
    Pin<Box<dyn Future<Output = Result<(u64, String), ActionError>> + Send + 'a>>;

/// Seam for streaming a signed release archive from `download_url` into a private staging file.
pub(crate) trait ArchiveFetcher: Send + Sync {
    /// Streams `download_url` into `dest`, aborting immediately if bytes exceed `expected_bytes`,
    /// verifying exact byte length + SHA-256, and never leaking query params in errors.
    fn fetch<'a>(
        &'a self,
        download_url: &'a str,
        dest: &'a Path,
        expected_bytes: u64,
        expected_sha256: &'a str,
        controls: &'a RunControls,
    ) -> FetchFuture<'a>;
}

/// Production streaming HTTPS fetcher built on [`orbit_http::hardened_client`] (`Policy::none()`).
pub(crate) struct HttpArchiveFetcher;

impl ArchiveFetcher for HttpArchiveFetcher {
    fn fetch<'a>(
        &'a self,
        download_url: &'a str,
        dest: &'a Path,
        expected_bytes: u64,
        expected_sha256: &'a str,
        controls: &'a RunControls,
    ) -> FetchFuture<'a> {
        Box::pin(async move {
            download_archive_streaming(
                download_url,
                download_url,
                dest,
                expected_bytes,
                expected_sha256,
                controls,
            )
            .await
        })
    }
}

/// Streams an archive from `request_url` into `dest` using Orbit's hardened HTTP client
/// (`redirect::Policy::none()`, `no_proxy()`, explicit connect/read/total timeouts).
///
/// `display_url` is redacted before appearing in any diagnostic; `request_url` is never echoed.
async fn download_archive_streaming(
    request_url: &str,
    display_url: &str,
    dest: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    controls: &RunControls,
) -> Result<(u64, String), ActionError> {
    check_not_fenced(controls)?;
    let redacted = redact_download_url(display_url);

    let client = orbit_http::hardened_client(DOWNLOAD_CONNECT_TIMEOUT, DOWNLOAD_READ_TIMEOUT)
        .timeout(DOWNLOAD_TOTAL_TIMEOUT)
        .build()
        .map_err(|_| {
            ActionError::coded(
                error_code::DOWNLOAD_FAILED,
                format!("failed to build hardened HTTP client for {redacted}"),
            )
        })?;

    let mut response = client.get(request_url).send().await.map_err(|err| {
        let reason = classify_reqwest_error(&err);
        ActionError::coded(
            error_code::DOWNLOAD_FAILED,
            format!("archive download failed ({reason}) for {redacted}"),
        )
    })?;

    let status = response.status();
    if status.is_redirection() {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_FAILED,
            format!(
                "archive download refused unexpected HTTP redirect ({}) for {redacted}",
                status.as_u16()
            ),
        ));
    }
    if !status.is_success() {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_FAILED,
            format!(
                "archive download returned HTTP {} for {redacted}",
                status.as_u16()
            ),
        ));
    }

    if let Some(declared_len) = response.content_length()
        && declared_len != expected_bytes
    {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_MISMATCH,
            format!(
                "archive Content-Length ({declared_len}) does not match expected_archive_bytes ({expected_bytes}) for {redacted}"
            ),
        ));
    }

    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dest)
        .map_err(|_| {
            ActionError::coded(
                error_code::DOWNLOAD_FAILED,
                "failed to create private staging archive file",
            )
        })?;

    let mut hasher = Sha256::new();
    let mut total_bytes: u64 = 0;

    while let Some(chunk) = response.chunk().await.map_err(|err| {
        let reason = classify_reqwest_error(&err);
        ActionError::coded(
            error_code::DOWNLOAD_FAILED,
            format!("archive stream interrupted ({reason}) for {redacted}"),
        )
    })? {
        check_not_fenced(controls)?;
        let chunk_len = u64::try_from(chunk.len()).map_err(|_| {
            ActionError::coded(error_code::DOWNLOAD_MISMATCH, "archive chunk size overflow")
        })?;
        total_bytes = total_bytes.checked_add(chunk_len).ok_or_else(|| {
            ActionError::coded(error_code::DOWNLOAD_MISMATCH, "archive byte count overflow")
        })?;
        if total_bytes > expected_bytes {
            return Err(ActionError::coded(
                error_code::DOWNLOAD_MISMATCH,
                format!(
                    "archive stream exceeded expected_archive_bytes ({expected_bytes}) for {redacted}"
                ),
            ));
        }
        hasher.update(&chunk);
        out.write_all(&chunk).map_err(|_| {
            ActionError::coded(
                error_code::DOWNLOAD_FAILED,
                "failed to write staging archive chunk",
            )
        })?;
    }

    out.flush().and_then(|()| out.sync_all()).map_err(|_| {
        ActionError::coded(
            error_code::DOWNLOAD_FAILED,
            "failed to flush staging archive file",
        )
    })?;

    if total_bytes != expected_bytes {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_MISMATCH,
            format!(
                "downloaded archive size ({total_bytes}) does not match expected_archive_bytes ({expected_bytes}) for {redacted}"
            ),
        ));
    }

    let actual_sha256 = hex_digest(&hasher.finalize());
    if actual_sha256 != expected_sha256 {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_MISMATCH,
            format!("downloaded archive SHA-256 mismatch for {redacted}"),
        ));
    }

    Ok((total_bytes, actual_sha256))
}

/// Classifies a `reqwest::Error` without ever reading or formatting its embedded URL.
fn classify_reqwest_error(err: &reqwest::Error) -> &'static str {
    if err.is_timeout() {
        "timeout"
    } else if err.is_connect() {
        "connect error"
    } else if err.is_redirect() {
        "redirect refused"
    } else if err.is_body() {
        "body read error"
    } else if err.is_decode() {
        "decode error"
    } else if err.is_request() {
        "request error"
    } else {
        "transport error"
    }
}

/// Verification and process-observation seam for macOS `.app` bundles.
///
/// Production code uses [`SystemBundleVerifier`] invoking fixed `/usr/bin/codesign`,
/// `/usr/bin/plutil`, and `/usr/bin/pgrep`; unit tests inject deterministic fakes on both Linux
/// and macOS.
pub(crate) trait BundleVerifier: Send + Sync {
    /// Reads `Contents/Info.plist` as XML text.
    fn read_info_plist_xml(
        &self,
        app_path: &Path,
        controls: &RunControls,
    ) -> Result<String, ActionError>;

    /// Runs `codesign --verify [--deep] --strict --verbose=2 <target>`.
    fn codesign_verify(
        &self,
        target: &Path,
        deep: bool,
        controls: &RunControls,
    ) -> Result<(), ActionError>;

    /// Runs `codesign -dvv <target>` and returns combined stdout + stderr.
    fn codesign_details(
        &self,
        target: &Path,
        controls: &RunControls,
    ) -> Result<String, ActionError>;

    /// Non-destructively checks whether `app` is currently running.
    fn is_app_running(&self, app: ApprovedMacApp) -> bool;
}

/// Real macOS bundle verifier invoking fixed `/usr/bin/codesign`, `/usr/bin/plutil`, and
/// `/usr/bin/pgrep` binaries.
pub(crate) struct SystemBundleVerifier;

impl SystemBundleVerifier {
    fn run_fixed(
        tool: &str,
        args: &[&str],
        timeout: Duration,
        controls: &RunControls,
        context: &str,
    ) -> Result<ToolOutput, ActionError> {
        check_not_fenced(controls)?;
        let runner = SystemToolRunner {
            cancel: controls.cancel.clone(),
        };
        let mut argv = Vec::with_capacity(args.len() + 1);
        argv.push(tool.to_owned());
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        runner.run(&argv, timeout).map_err(|err| match err {
            ToolRunError::Cancelled => orbit_proto::rpc::cancelled(),
            ToolRunError::Failed(detail) => {
                ActionError::coded(error_code::VERIFY_FAILED, format!("{context}: {detail}"))
            }
        })
    }
}

impl BundleVerifier for SystemBundleVerifier {
    fn read_info_plist_xml(
        &self,
        app_path: &Path,
        controls: &RunControls,
    ) -> Result<String, ActionError> {
        let plist_path = app_path.join("Contents").join("Info.plist");
        let plist_str = path_str(&plist_path, error_code::VERIFY_FAILED)?;
        let out = Self::run_fixed(
            PLUTIL_PATH,
            &["-convert", "xml1", "-o", "-", plist_str],
            QUICK_VERIFY_TIMEOUT,
            controls,
            "plutil convert Info.plist",
        )?;
        if !out.success {
            let code = out
                .code
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("plutil convert Info.plist failed (exit status {code})"),
            ));
        }
        Ok(out.stdout)
    }

    fn codesign_verify(
        &self,
        target: &Path,
        deep: bool,
        controls: &RunControls,
    ) -> Result<(), ActionError> {
        let target_str = path_str(target, error_code::VERIFY_FAILED)?;
        let args: Vec<&str> = if deep {
            vec!["--verify", "--deep", "--strict", "--verbose=2", target_str]
        } else {
            vec!["--verify", "--strict", "--verbose=2", target_str]
        };
        let out = Self::run_fixed(
            CODESIGN_PATH,
            &args,
            if deep {
                DEEP_VERIFY_TIMEOUT
            } else {
                QUICK_VERIFY_TIMEOUT
            },
            controls,
            "codesign verify",
        )?;
        if !out.success {
            let code = out
                .code
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("codesign verify failed (exit status {code})"),
            ));
        }
        Ok(())
    }

    fn codesign_details(
        &self,
        target: &Path,
        controls: &RunControls,
    ) -> Result<String, ActionError> {
        let target_str = path_str(target, error_code::VERIFY_FAILED)?;
        let out = Self::run_fixed(
            CODESIGN_PATH,
            &["-dvv", target_str],
            QUICK_VERIFY_TIMEOUT,
            controls,
            "codesign details",
        )?;
        if !out.success {
            let code = out
                .code
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("codesign -dvv failed (exit status {code})"),
            ));
        }
        Ok(format!("{}\n{}", out.stdout, out.stderr))
    }

    fn is_app_running(&self, app: ApprovedMacApp) -> bool {
        let runner = SystemToolRunner { cancel: None };
        let argv = vec![
            PGREP_PATH.to_owned(),
            "-x".to_owned(),
            app.executable_name().to_owned(),
        ];
        matches!(runner.run(&argv, PGREP_TIMEOUT), Ok(out) if out.success)
    }
}

/// RAII staging directory guard: unconditionally removes `<state_dir>/app-install-staging/<uuid>`
/// on drop so no partially downloaded or unverified artifacts remain on disk.
struct StagingGuard {
    dir: PathBuf,
}

impl StagingGuard {
    fn create(staging_root: &Path) -> Result<Self, ActionError> {
        ensure_private_dir(staging_root, error_code::STATE_FAILED)?;
        let dir = staging_root.join(Uuid::new_v4().to_string());
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .map_err(|_| {
                ActionError::coded(
                    error_code::STATE_FAILED,
                    "failed to create private app-install staging directory",
                )
            })?;
        Ok(Self { dir })
    }

    fn archive_path(&self) -> PathBuf {
        self.dir.join("archive.zip")
    }

    fn extract_root(&self) -> PathBuf {
        self.dir.join("extracted")
    }

    fn failed_swap_path(&self, app_name: &str) -> PathBuf {
        self.dir.join("failed-swap").join(app_name)
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Executes one sealed `macos.app_install` order using production HTTP download and macOS
/// verification tools.
pub(crate) async fn run_with_controls(
    env: &InstallEnv,
    params: &Value,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    let fetcher = HttpArchiveFetcher;
    let verifier = SystemBundleVerifier;
    run_with_deps(env, &fetcher, &verifier, params, controls).await
}

/// Executes one sealed `macos.app_install` order with injectable archive fetcher and bundle
/// verifier dependencies (shared by production and deterministic tests).
pub(crate) async fn run_with_deps(
    env: &InstallEnv,
    fetcher: &dyn ArchiveFetcher,
    verifier: &dyn BundleVerifier,
    params: &Value,
    controls: &RunControls,
) -> Result<Value, ActionError> {
    let result = execute_install(env, fetcher, verifier, params, controls).await;
    match result {
        Ok(receipt) => serde_json::to_value(receipt).map_err(|_| {
            ActionError::coded(
                error_code::STATE_FAILED,
                "failed to encode macos.app_install receipt",
            )
        }),
        Err(err) => Err(sanitize_install_error(err)),
    }
}

async fn execute_install(
    env: &InstallEnv,
    fetcher: &dyn ArchiveFetcher,
    verifier: &dyn BundleVerifier,
    params: &Value,
    controls: &RunControls,
) -> Result<AppInstallReceipt, ActionError> {
    // Step 1: Parse and statically validate AppInstallOrder before touching lock, disk, or network.
    let order: AppInstallOrder = serde_json::from_value(params.clone()).map_err(|err| {
        ActionError::coded(
            error_code::VALIDATION_FAILED,
            format!("invalid macos.app_install order parameters: {err}"),
        )
    })?;
    order
        .validate()
        .map_err(|msg| ActionError::coded(error_code::VALIDATION_FAILED, msg))?;
    check_not_fenced(controls)?;

    let dest_dir = env.target_applications_dir(order.install_scope)?;
    let live_app_path = dest_dir.join(order.app.app_name());
    let live_app_path_str = path_str(&live_app_path, error_code::POLICY_VIOLATION)?.to_owned();

    // Serialize concurrent macos.app_install operations without blocking app_sign / polar_release.
    let _guard = app_install_lock().lock().await;
    check_not_fenced(controls)?;

    let receipt_path = env.receipt_path(order.app);
    let existing_record = read_installed_record(&receipt_path);
    let previous_commit = existing_record
        .as_ref()
        .map(|rec| rec.source_commit.clone())
        .filter(|sha| is_valid_source_commit(sha));

    // Step 2: Idempotent short-circuit (zero download when persisted record AND live signed bundle match).
    if let Some(rec) = &existing_record
        && rec.app == order.app
        && rec.source_commit == order.source_commit
        && rec.release_version == order.release_version
        && rec.archive_sha256 == order.expected_archive_sha256
        && rec.install_path == live_app_path_str
        && is_real_directory(&live_app_path)
        && verify_bundle_against_order(&live_app_path, &order, verifier, controls).is_ok()
    {
        let running_relaunch_needed = verifier.is_app_running(order.app);
        return Ok(AppInstallReceipt {
            app: order.app,
            outcome: AppInstallOutcome::Unchanged,
            source_commit: order.source_commit,
            release_version: order.release_version,
            archive_sha256: order.expected_archive_sha256,
            install_path: live_app_path_str,
            previous_commit,
            running_relaunch_needed,
        });
    }

    // Refuse symlinked destination path before downloading anything.
    if let Ok(meta) = fs::symlink_metadata(&live_app_path)
        && (meta.file_type().is_symlink() || !meta.file_type().is_dir())
    {
        return Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "existing destination app path is not a regular directory",
        ));
    }

    // Step 3: Direct streaming download into private 0700 staging dir with exact size + SHA-256 verification.
    let staging = StagingGuard::create(&env.staging_root())?;
    let archive_path = staging.archive_path();
    let (_downloaded_bytes, downloaded_sha256) = fetcher
        .fetch(
            &order.download_url,
            &archive_path,
            order.expected_archive_bytes,
            &order.expected_archive_sha256,
            controls,
        )
        .await?;
    if downloaded_sha256 != order.expected_archive_sha256 {
        return Err(ActionError::coded(
            error_code::DOWNLOAD_MISMATCH,
            "verified archive SHA-256 does not match order expected_archive_sha256",
        ));
    }
    check_not_fenced(controls)?;

    // Step 4: Hardened ZIP extraction (pure Rust, two-pass, strict containment, preserves internal symlinks).
    let extract_root = staging.extract_root();
    let staged_app_path = extract_hardened_app_zip(&archive_path, &extract_root, order.app)?;
    check_not_fenced(controls)?;

    // Step 5: Deep macOS code-signature, Team ID, Info.plist (+ CEF binding), and helper verification.
    verify_bundle_against_order(&staged_app_path, &order, verifier, controls)?;
    check_not_fenced(controls)?;

    // Step 6: Atomic swap into destination Applications dir + 1-version local rollback + post-swap re-verify.
    ensure_target_applications_dir(&dest_dir, order.install_scope)?;
    swap_with_rollback(
        env,
        &staging,
        &staged_app_path,
        &live_app_path,
        &order,
        verifier,
        controls,
    )?;

    // Step 7: Atomically persist local install record (0600) and return sanitized receipt.
    let record = InstalledAppRecord {
        app: order.app,
        source_commit: order.source_commit.clone(),
        release_version: order.release_version.clone(),
        archive_sha256: order.expected_archive_sha256.clone(),
        install_path: live_app_path_str.clone(),
        install_scope: order.install_scope,
        installed_at: Utc::now(),
    };
    let record_bytes = serde_json::to_vec_pretty(&record).map_err(|_| {
        ActionError::coded(
            error_code::STATE_FAILED,
            "failed to serialize app install state record",
        )
    })?;
    orbit_atomic_file::publish_file(&receipt_path, &record_bytes, 0o600).map_err(|_| {
        ActionError::coded(
            error_code::STATE_FAILED,
            "failed to atomically persist app install state record",
        )
    })?;

    let running_relaunch_needed = verifier.is_app_running(order.app);
    Ok(AppInstallReceipt {
        app: order.app,
        outcome: AppInstallOutcome::Installed,
        source_commit: order.source_commit,
        release_version: order.release_version,
        archive_sha256: order.expected_archive_sha256,
        install_path: live_app_path_str,
        previous_commit,
        running_relaunch_needed,
    })
}

/// Verifies a staged or live `.app` bundle against every policy requirement in `order`:
/// 1. Deep `codesign --verify --deep --strict --verbose=2`
/// 2. `codesign -dvv` (exact `Identifier`, Team ID `9SVJ4SYB9B`, Developer ID Application chain,
///    hardened runtime, secure timestamp)
/// 3. `Contents/Info.plist` (`CFBundleIdentifier`, `CFBundleExecutable`,
///    `CFBundleShortVersionString`, `OrbitSourceCommit`, and `expected_cef_runtime` when provided)
/// 4. Every bundled helper executable exists as a regular executable file and passes
///    `codesign --verify --strict --verbose=2` + `codesign -dvv` with exact helper identifier.
fn verify_bundle_against_order(
    app_path: &Path,
    order: &AppInstallOrder,
    verifier: &dyn BundleVerifier,
    controls: &RunControls,
) -> Result<(), ActionError> {
    check_not_fenced(controls)?;

    // 1. Deep bundle signature verification.
    verifier.codesign_verify(app_path, true, controls)?;

    // 2. Outer bundle codesign details verification.
    let details = verifier.codesign_details(app_path, controls)?;
    verify_signature_details(&details, &order.expected_bundle_id).map_err(remap_verify_error)?;

    // 3. Info.plist metadata & optional CEF runtime binding verification.
    let plist_xml = verifier.read_info_plist_xml(app_path, controls)?;
    let plist = parse_top_level_plist_values(&plist_xml).map_err(remap_verify_error)?;
    let expect_str = |key: &str, want: &str| -> Result<(), ActionError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            Some(_) => Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("Info.plist {key} does not match expected order value"),
            )),
            None => Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!("Info.plist is missing required string key {key}"),
            )),
        }
    };
    expect_str("CFBundleIdentifier", &order.expected_bundle_id)?;
    expect_str("CFBundleExecutable", order.app.executable_name())?;
    expect_str("CFBundleShortVersionString", &order.release_version)?;
    expect_str(order.app.source_commit_plist_key(), &order.source_commit)?;

    if let Some(expected_cef) = &order.expected_cef_runtime {
        verify_cef_plist_binding(&plist, expected_cef)?;
    }

    // Main executable must exist as a real executable file.
    let main_exec = app_path.join(order.app.main_executable_path());
    verify_regular_executable(&main_exec, "main bundle executable")?;

    // 4. Bundled helper signature verification.
    for helper in order.app.expected_helpers() {
        check_not_fenced(controls)?;
        let helper_path = app_path.join(helper.relative_path());
        verify_regular_executable(&helper_path, helper.relative_path())?;
        verifier.codesign_verify(&helper_path, false, controls)?;
        let helper_details = verifier.codesign_details(&helper_path, controls)?;
        verify_signature_details(&helper_details, helper.identifier())
            .map_err(remap_verify_error)?;
    }

    Ok(())
}

fn verify_cef_plist_binding(
    plist: &app_sign::TopLevelPlistValues,
    expected: &SignedCefRuntimeBinding,
) -> Result<(), ActionError> {
    let keys = COMMANDER_CEF_PLIST_KEYS;
    match plist.strings.get(keys.version).map(String::as_str) {
        Some(v) if v == expected.cef_version => {}
        _ => {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!(
                    "Info.plist {} does not match expected_cef_runtime",
                    keys.version
                ),
            ));
        }
    }
    match plist.strings.get(keys.archive_sha256).map(String::as_str) {
        Some(s) if s == expected.archive_sha256.as_str() => {}
        _ => {
            return Err(ActionError::coded(
                error_code::VERIFY_FAILED,
                format!(
                    "Info.plist {} does not match expected_cef_runtime",
                    keys.archive_sha256
                ),
            ));
        }
    }
    let want_bytes = i64::try_from(expected.archive_bytes).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            "expected_cef_runtime.archive_bytes exceeds plist integer range",
        )
    })?;
    match plist.integers.get(keys.archive_bytes).copied() {
        Some(actual) if actual == want_bytes => Ok(()),
        _ => Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "Info.plist {} does not match expected_cef_runtime",
                keys.archive_bytes
            ),
        )),
    }
}

fn verify_regular_executable(path: &Path, label: &str) -> Result<(), ActionError> {
    let meta = fs::symlink_metadata(path).map_err(|_| {
        ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("required executable {label} is missing"),
        )
    })?;
    if !meta.file_type().is_file() {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("required executable {label} is not a regular file"),
        ));
    }
    if meta.permissions().mode() & 0o100 == 0 {
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!("required executable {label} lacks executable permission"),
        ));
    }
    Ok(())
}

/// Hardened two-pass ZIP extractor for macOS `.app` bundles.
///
/// Enforces:
/// - Plain ZIP starting at offset 0 (no prepended polyglot junk)
/// - Entry count `1..=MAX_APP_ARCHIVE_ENTRIES` and actual extracted bytes `<= MAX_APP_EXTRACTED_BYTES`
/// - Exact single top-level `<app_name>/` directory; rejects `..`, `.`, absolute paths,
///   backslashes, control chars, duplicate entries, `__MACOSX`, `._*`, `.DS_Store`, encrypted
///   entries, and special device/FIFO/socket file types
/// - Two-pass extraction: directories and regular files are extracted first (never traversing
///   symlinks), then validated internal relative symlinks are created, and finally every symlink
///   chain is resolved up to `MAX_SYMLINK_DEPTH` hops to prove strict containment within
///   `<extract_root>/<app_name>`.
pub(crate) fn extract_hardened_app_zip(
    archive_path: &Path,
    extract_root: &Path,
    app: ApprovedMacApp,
) -> Result<PathBuf, ActionError> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(extract_root)
        .map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "failed to create staging extraction directory",
            )
        })?;

    let file = File::open(archive_path).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "failed to open staged release archive",
        )
    })?;
    let mut archive = ZipArchive::with_config(
        ZipConfig {
            archive_offset: ArchiveOffset::Known(0),
        },
        file,
    )
    .map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "downloaded archive is not a valid plain ZIP file",
        )
    })?;

    let entry_count = archive.len();
    if entry_count == 0 || entry_count > MAX_APP_ARCHIVE_ENTRIES {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!(
                "archive entry count ({entry_count}) must be within 1..={MAX_APP_ARCHIVE_ENTRIES}"
            ),
        ));
    }

    let expected_root = app.app_name();
    let app_root = extract_root.join(expected_root);
    fs::DirBuilder::new()
        .mode(0o755)
        .create(&app_root)
        .map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "failed to initialize extracted app root directory",
            )
        })?;

    let mut seen_paths = BTreeSet::new();
    let mut total_extracted_bytes: u64 = 0;
    let mut deferred_symlinks: Vec<(Vec<String>, String)> = Vec::new();

    // Pass 1: Validate every entry, extract directories & regular files, collect internal symlinks.
    for index in 0..entry_count {
        let mut entry = archive.by_index(index).map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "failed to read ZIP archive entry",
            )
        })?;
        if entry.encrypted() {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "encrypted ZIP archive entries are refused",
            ));
        }

        let raw_name = entry
            .name()
            .map_err(|_| {
                ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive entry name is not valid UTF-8",
                )
            })?
            .into_owned();
        let (rel_segments, trailing_slash) = validate_zip_entry_name(&raw_name, expected_root)?;
        let normalized_key = rel_segments.join("/");
        if !seen_paths.insert(normalized_key) {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive contains duplicate entry path",
            ));
        }

        let unix_mode = entry.unix_mode().unwrap_or(0);
        let file_type = unix_mode & 0o170000;

        if file_type == 0o120000 {
            // Symlink entry: never allowed as the top-level .app root itself.
            if rel_segments.is_empty() || trailing_slash {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive top-level bundle root must not be a symlink",
                ));
            }
            let target = read_bounded_symlink_target(&mut entry)?;
            validate_relative_symlink_containment(&rel_segments, &target)?;
            deferred_symlinks.push((rel_segments, target));
        } else if file_type == 0o040000 || trailing_slash || entry.is_dir() {
            if !rel_segments.is_empty() {
                create_real_dir_chain(&app_root, &rel_segments)?;
            }
        } else if file_type == 0o100000 || file_type == 0 {
            if rel_segments.is_empty() {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive top-level bundle entry must be a directory",
                ));
            }
            let (parent_segments, file_name) = rel_segments.split_at(rel_segments.len() - 1);
            let parent_dir = create_real_dir_chain(&app_root, parent_segments)?;
            let dest_path = parent_dir.join(&file_name[0]);
            if fs::symlink_metadata(&dest_path).is_ok() {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive entry collides with an existing extracted path",
                ));
            }

            let remaining = MAX_APP_EXTRACTED_BYTES
                .checked_sub(total_extracted_bytes)
                .ok_or_else(|| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "extracted archive exceeded maximum uncompressed byte limit",
                    )
                })?;

            // Safe mode: strip SUID/SGID/sticky and group/other write bits while preserving
            // executable permission on binaries/scripts.
            let file_mode = if unix_mode & 0o100 != 0 { 0o755 } else { 0o644 };
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(file_mode)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&dest_path)
                .map_err(|_| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "failed to create extracted regular file",
                    )
                })?;

            let mut limited = entry.take(remaining.saturating_add(1));
            let written = io::copy(&mut limited, &mut out).map_err(|_| {
                ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "failed to decompress archive entry",
                )
            })?;
            if written > remaining {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "extracted archive exceeded maximum uncompressed byte limit",
                ));
            }
            total_extracted_bytes = total_extracted_bytes.saturating_add(written);
            out.set_permissions(fs::Permissions::from_mode(file_mode))
                .map_err(|_| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "failed to set extracted file permissions",
                    )
                })?;
        } else {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive contains unsupported special file type",
            ));
        }
    }

    // Pass 2: Materialize validated internal relative symlinks.
    for (rel_segments, target) in &deferred_symlinks {
        let (parent_segments, link_name) = rel_segments.split_at(rel_segments.len() - 1);
        let parent_dir = create_real_dir_chain(&app_root, parent_segments)?;
        let link_path = parent_dir.join(&link_name[0]);
        if fs::symlink_metadata(&link_path).is_ok() {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive symlink collides with an existing extracted entry",
            ));
        }
        symlink(target, &link_path).map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "failed to create internal bundle symlink",
            )
        })?;
    }

    // Pass 3: Verify every symlink chain resolves strictly inside `app_root` without loops or escape.
    for (rel_segments, _) in &deferred_symlinks {
        verify_symlink_chain_contained(&app_root, rel_segments)?;
    }

    // Confirm `extract_root` contains strictly one top-level entry: `expected_root`.
    let mut top_entries = Vec::new();
    for item in fs::read_dir(extract_root).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "failed to inspect extracted archive root",
        )
    })? {
        let entry = item.map_err(|_| {
            ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "failed to read extracted archive root entry",
            )
        })?;
        top_entries.push(entry.file_name());
    }
    if top_entries.len() != 1 || top_entries[0] != expected_root {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive did not extract to exact single expected .app bundle",
        ));
    }

    // Verify required bundle skeleton files exist as regular files.
    let info_plist = app_root.join("Contents").join("Info.plist");
    if !fs::symlink_metadata(&info_plist).is_ok_and(|m| m.file_type().is_file()) {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "extracted bundle is missing Contents/Info.plist",
        ));
    }
    let main_exec = app_root.join(app.main_executable_path());
    if !fs::symlink_metadata(&main_exec).is_ok_and(|m| m.file_type().is_file()) {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "extracted bundle is missing main executable",
        ));
    }

    Ok(app_root)
}

/// Validates one ZIP entry path and returns its segments strictly beneath `expected_root`.
fn validate_zip_entry_name(
    raw_name: &str,
    expected_root: &str,
) -> Result<(Vec<String>, bool), ActionError> {
    if raw_name.is_empty()
        || raw_name.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f)
        || raw_name.contains('\\')
        || raw_name.starts_with('/')
    {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive contains illegal or absolute entry path",
        ));
    }

    let trailing_slash = raw_name.ends_with('/');
    let trimmed = raw_name.strip_suffix('/').unwrap_or(raw_name);
    if trimmed.is_empty() || trimmed.ends_with('/') {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive contains malformed entry path",
        ));
    }

    let segments: Vec<&str> = trimmed.split('/').collect();
    if segments.is_empty() {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive entry path is empty",
        ));
    }

    for &seg in &segments {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive contains path traversal or empty path segment",
            ));
        }
        if seg == "__MACOSX" || seg.starts_with("._") || seg == ".DS_Store" {
            return Err(ActionError::coded(
                error_code::ARCHIVE_INVALID,
                "archive contains disallowed macOS metadata or AppleDouble entry",
            ));
        }
    }

    if segments[0] != expected_root {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            format!("archive contains unexpected top-level entry outside {expected_root}"),
        ));
    }

    let rel = segments[1..].iter().map(|s| (*s).to_owned()).collect();
    Ok((rel, trailing_slash))
}

fn read_bounded_symlink_target(reader: &mut impl io::Read) -> Result<String, ActionError> {
    let mut buf = Vec::new();
    let mut limited = reader.take(MAX_SYMLINK_TARGET_BYTES + 1);
    limited.read_to_end(&mut buf).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "failed to read symlink target from archive",
        )
    })?;
    if buf.is_empty() || u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_SYMLINK_TARGET_BYTES {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive symlink target is empty or oversized",
        ));
    }
    let target = String::from_utf8(buf).map_err(|_| {
        ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive symlink target is not valid UTF-8",
        )
    })?;
    if target.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) || target.contains('\\') {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive symlink target contains illegal characters",
        ));
    }
    Ok(target)
}

/// Lexically validates that `target` (interpreted relative to `link_rel_segments`'s parent inside
/// the app bundle) is relative and never escapes the app bundle root.
fn validate_relative_symlink_containment(
    link_rel_segments: &[String],
    target: &str,
) -> Result<(), ActionError> {
    if target.starts_with('/') {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive contains absolute symlink target",
        ));
    }
    let parent_len = link_rel_segments.len().saturating_sub(1);
    let mut stack: Vec<&str> = link_rel_segments[..parent_len]
        .iter()
        .map(String::as_str)
        .collect();
    for component in Path::new(target).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "archive symlink escapes app bundle root",
                    ));
                }
            }
            Component::Normal(seg) => {
                let seg_str = seg.to_str().ok_or_else(|| {
                    ActionError::coded(
                        error_code::ARCHIVE_INVALID,
                        "archive symlink contains non-UTF-8 segment",
                    )
                })?;
                stack.push(seg_str);
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive contains absolute symlink target",
                ));
            }
        }
    }
    if stack.is_empty() {
        return Err(ActionError::coded(
            error_code::ARCHIVE_INVALID,
            "archive symlink must resolve inside the app bundle",
        ));
    }
    Ok(())
}

/// Resolves a created symlink inside `app_root` step-by-step (following intermediate symlinks up to
/// [`MAX_SYMLINK_DEPTH`]) to guarantee that chained symlinks cannot escape `app_root` or loop.
fn verify_symlink_chain_contained(
    app_root: &Path,
    initial_rel: &[String],
) -> Result<(), ActionError> {
    let mut pending: Vec<String> = initial_rel.to_vec();
    let mut resolved: Vec<String> = Vec::new();
    let mut hops: usize = 0;

    while !pending.is_empty() {
        let seg = pending.remove(0);
        if seg == "." || seg.is_empty() {
            continue;
        }
        if seg == ".." {
            if resolved.pop().is_none() {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive symlink chain escapes app bundle root",
                ));
            }
            continue;
        }
        resolved.push(seg);
        let mut candidate = app_root.to_path_buf();
        for part in &resolved {
            candidate.push(part);
        }
        if let Ok(meta) = fs::symlink_metadata(&candidate)
            && meta.file_type().is_symlink()
        {
            hops += 1;
            if hops > MAX_SYMLINK_DEPTH {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive contains cyclic or overly deep symlink chain",
                ));
            }
            let target_path = fs::read_link(&candidate).map_err(|_| {
                ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "failed to inspect extracted symlink target",
                )
            })?;
            let target_str = target_path.to_str().ok_or_else(|| {
                ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "extracted symlink target is not UTF-8",
                )
            })?;
            if target_str.starts_with('/') {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive symlink chain targets an absolute path",
                ));
            }
            // Pop the symlink itself; prepend target's segments ahead of remaining path segments.
            resolved.pop();
            let mut next_pending: Vec<String> = target_str
                .split('/')
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect();
            next_pending.extend(pending);
            pending = next_pending;
        }
    }
    Ok(())
}

/// Ensures every directory component beneath `app_root` exists as a real directory (never following
/// a symlink).
fn create_real_dir_chain(app_root: &Path, segments: &[String]) -> Result<PathBuf, ActionError> {
    let mut current = app_root.to_path_buf();
    for seg in segments {
        current.push(seg);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "archive attempts to traverse non-directory or symlink parent",
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::DirBuilder::new()
                    .mode(0o755)
                    .create(&current)
                    .map_err(|_| {
                        ActionError::coded(
                            error_code::ARCHIVE_INVALID,
                            "failed to create extracted bundle directory",
                        )
                    })?;
            }
            Err(_) => {
                return Err(ActionError::coded(
                    error_code::ARCHIVE_INVALID,
                    "failed to stat extracted bundle directory",
                ));
            }
        }
    }
    Ok(current)
}

/// Atomically swaps `staged_app_path` into `live_app_path`, retaining at most 1 prior rollback
/// copy under `<state_dir>/app-install-rollback/<app>/<prev_id>/`, and re-verifying the live
/// bundle with automatic rollback if post-swap verification fails.
fn swap_with_rollback(
    env: &InstallEnv,
    staging: &StagingGuard,
    staged_app_path: &Path,
    live_app_path: &Path,
    order: &AppInstallOrder,
    verifier: &dyn BundleVerifier,
    controls: &RunControls,
) -> Result<(), ActionError> {
    let rollback_app_root = env.rollback_app_root(order.app);
    let mut active_rollback_slot: Option<(PathBuf, PathBuf)> = None;

    // 1. Move any existing live bundle into a fresh rollback slot.
    if fs::symlink_metadata(live_app_path).is_ok() {
        ensure_private_dir(&rollback_app_root, error_code::SWAP_FAILED)?;
        let prev_id = format!(
            "{:016}-{:.8}",
            Utc::now().timestamp_millis().max(0),
            Uuid::new_v4().simple()
        );
        let slot_dir = rollback_app_root.join(prev_id);
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&slot_dir)
            .map_err(|_| {
                ActionError::coded(
                    error_code::SWAP_FAILED,
                    "failed to create local rollback directory",
                )
            })?;
        let rollback_app = slot_dir.join(order.app.app_name());
        if let Err(err) = move_dir_atomic_or_copy(live_app_path, &rollback_app) {
            let _ = fs::remove_dir_all(&slot_dir);
            return Err(ActionError::coded(
                error_code::SWAP_FAILED,
                format!("failed to move existing app into rollback slot: {err}"),
            ));
        }
        active_rollback_slot = Some((slot_dir, rollback_app));
    }

    // 2. Atomically rename staged bundle into live destination.
    if let Err(err) = move_dir_atomic_or_copy(staged_app_path, live_app_path) {
        let restored = restore_rollback(active_rollback_slot.as_ref(), live_app_path);
        return Err(ActionError::coded(
            error_code::SWAP_FAILED,
            format!(
                "failed to swap staged app into destination ({err}); {}",
                if restored {
                    "previous app restored cleanly"
                } else {
                    "rollback restoration failed"
                }
            ),
        ));
    }

    // 3. Post-swap deep signature re-verification; restore rollback copy automatically on failure.
    let post_verify = verifier
        .codesign_verify(live_app_path, true, controls)
        .and_then(|()| {
            let details = verifier.codesign_details(live_app_path, controls)?;
            verify_signature_details(&details, &order.expected_bundle_id)
                .map_err(remap_verify_error)
        });

    if let Err(verify_err) = post_verify {
        // Park failed live app inside staging dir (cleaned on drop), or remove directly.
        let failed_dest = staging.failed_swap_path(order.app.app_name());
        if let Some(parent) = failed_dest.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if move_dir_atomic_or_copy(live_app_path, &failed_dest).is_err() {
            let _ = fs::remove_dir_all(live_app_path);
        }
        let restored = restore_rollback(active_rollback_slot.as_ref(), live_app_path);
        return Err(ActionError::coded(
            error_code::VERIFY_FAILED,
            format!(
                "post-swap signature verification failed ({}); {}",
                verify_err.message(),
                if restored {
                    "previous app restored via automatic rollback"
                } else {
                    "no prior app to restore or rollback failed"
                }
            ),
        ));
    }

    // 4. Prune older rollback directories, keeping at most MAX_ROLLBACK_COPIES (1).
    prune_rollback_dirs(&rollback_app_root, MAX_ROLLBACK_COPIES);
    Ok(())
}

fn restore_rollback(slot: Option<&(PathBuf, PathBuf)>, live_app_path: &Path) -> bool {
    let Some((slot_dir, rollback_app)) = slot else {
        return true;
    };
    if move_dir_atomic_or_copy(rollback_app, live_app_path).is_ok() {
        let _ = fs::remove_dir_all(slot_dir);
        true
    } else {
        false
    }
}

/// Retains at most `keep` newest rollback subdirectories (sorted lexicographically by timestamped
/// name) under `rollback_app_root`.
fn prune_rollback_dirs(rollback_app_root: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(rollback_app_root) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_owned();
            let path = e.path();
            fs::symlink_metadata(&path)
                .ok()
                .filter(|m| m.file_type().is_dir())
                .map(|_| (name, path))
        })
        .collect();
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    while dirs.len() > keep {
        let (_, old_path) = dirs.remove(0);
        let _ = fs::remove_dir_all(old_path);
    }
}

/// Moves directory `src` to `dst` using atomic `rename(2)`. Only if `src` and `dst` reside on
/// different filesystems (`EXDEV`), copies `src` into a sibling temporary directory beside `dst`,
/// atomically `rename(2)`s that sibling into `dst`, and removes `src`.
fn move_dir_atomic_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.raw_os_error() == Some(libc::EXDEV) => {
            let parent = dst.parent().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "destination has no parent")
            })?;
            let tmp_name = format!(".orbit-app-swap-{}", Uuid::new_v4().simple());
            let tmp_dst = parent.join(tmp_name);
            if let Err(copy_err) = copy_dir_preserving_symlinks(src, &tmp_dst) {
                let _ = fs::remove_dir_all(&tmp_dst);
                return Err(copy_err);
            }
            if let Err(rename_err) = fs::rename(&tmp_dst, dst) {
                let _ = fs::remove_dir_all(&tmp_dst);
                return Err(rename_err);
            }
            let _ = fs::remove_dir_all(src);
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn copy_dir_preserving_symlinks(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    let mode = meta.permissions().mode() & 0o777;
    fs::DirBuilder::new().mode(mode).create(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let child_src = entry.path();
        let child_dst = dst.join(entry.file_name());
        let child_meta = fs::symlink_metadata(&child_src)?;
        let ft = child_meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&child_src)?;
            symlink(&target, &child_dst)?;
        } else if ft.is_dir() {
            copy_dir_preserving_symlinks(&child_src, &child_dst)?;
        } else if ft.is_file() {
            fs::copy(&child_src, &child_dst)?;
            let child_mode = child_meta.permissions().mode() & 0o777;
            fs::set_permissions(&child_dst, fs::Permissions::from_mode(child_mode))?;
        }
    }
    Ok(())
}

fn ensure_target_applications_dir(
    dest_dir: &Path,
    scope: MacAppInstallScope,
) -> Result<(), ActionError> {
    match fs::symlink_metadata(dest_dir) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(ActionError::coded(
            error_code::POLICY_VIOLATION,
            "target Applications path is not a directory",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => match scope {
            MacAppInstallScope::UserApplications => fs::DirBuilder::new()
                .recursive(true)
                .mode(0o755)
                .create(dest_dir)
                .map_err(|_| {
                    ActionError::coded(
                        error_code::SWAP_FAILED,
                        "failed to create user ~/Applications directory",
                    )
                }),
            MacAppInstallScope::Applications => Err(ActionError::coded(
                error_code::HOST_REFUSED,
                "system Applications directory does not exist",
            )),
        },
        Err(_) => Err(ActionError::coded(
            error_code::SWAP_FAILED,
            "failed to inspect target Applications directory",
        )),
    }
}

fn ensure_private_dir(path: &Path, err_code: &'static str) -> Result<(), ActionError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(ActionError::coded(
            err_code,
            "expected private state directory, found non-directory",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|_| ActionError::coded(err_code, "failed to create private state directory")),
        Err(_) => Err(ActionError::coded(
            err_code,
            "failed to inspect private state directory",
        )),
    }
}

fn read_installed_record(path: &Path) -> Option<InstalledAppRecord> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn is_real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

fn path_str<'a>(path: &'a Path, code: &'static str) -> Result<&'a str, ActionError> {
    path.to_str()
        .ok_or_else(|| ActionError::coded(code, "filesystem path is not valid UTF-8"))
}

fn remap_verify_error(err: ActionError) -> ActionError {
    ActionError::coded(error_code::VERIFY_FAILED, err.message().to_owned())
}

fn sanitize_install_error(err: ActionError) -> ActionError {
    let code = err.code().to_owned();
    let redacted = orbit_redact::redact_credentials(err.message());
    let bounded = bounded_label(&redacted, MAX_ERROR_BYTES);
    ActionError::coded(code, bounded)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse as _;
    use axum::routing::get;
    use orbit_proto::macos_signing::{
        ApprovedHelper, CEF_PLATFORM, CEF_VERSION, MIN_CEF_SIGNED_ZIP_BYTES, Sha256Hex,
        TRUSTED_TEAM_ID,
    };
    use serde_json::json;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::*;

    const COMMIT_V1: &str = "1111111111111111111111111111111111111111";
    const COMMIT_V2: &str = "2222222222222222222222222222222222222222";
    const COMMIT_V3: &str = "3333333333333333333333333333333333333333";
    const CEF_SHA: &str = "11223344556677889900aabbccddeeff00112233445566778899aabbccddeeff";
    const PRESIGNED_SECRET: &str = "AWS_PRESIGNED_SECRET_TOKEN_DO_NOT_LEAK_42";

    fn sample_cef_binding() -> SignedCefRuntimeBinding {
        SignedCefRuntimeBinding::new(
            CEF_VERSION,
            CEF_PLATFORM,
            Sha256Hex::parse(CEF_SHA).expect("cef sha"),
            MIN_CEF_SIGNED_ZIP_BYTES,
        )
        .expect("cef binding")
    }

    fn build_info_plist(
        bundle_id: &str,
        version: &str,
        commit: &str,
        cef: Option<&SignedCefRuntimeBinding>,
    ) -> String {
        let cef_block = match cef {
            Some(b) => format!(
                "  <key>{}</key>\n  <string>{}</string>\n  <key>{}</key>\n  <string>{}</string>\n  <key>{}</key>\n  <integer>{}</integer>\n",
                COMMANDER_CEF_PLIST_KEYS.version,
                b.cef_version,
                COMMANDER_CEF_PLIST_KEYS.archive_sha256,
                b.archive_sha256,
                COMMANDER_CEF_PLIST_KEYS.archive_bytes,
                b.archive_bytes,
            ),
            None => String::new(),
        };
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>{bundle_id}</string>
  <key>CFBundleExecutable</key>
  <string>conn-app</string>
  <key>CFBundleShortVersionString</key>
  <string>{version}</string>
  <key>OrbitSourceCommit</key>
  <string>{commit}</string>
{cef_block}</dict>
</plist>
"#
        )
    }

    fn valid_codesign_details(identifier: &str) -> String {
        format!(
            "Executable=/Applications/Conn GPUI.app/Contents/MacOS/conn-app\n\
             Identifier={identifier}\n\
             Format=app bundle with Mach-O thin (arm64)\n\
             CodeDirectory v=20500 size=1024 flags=0x10000(runtime) hashes=10+7 location=embedded\n\
             Authority=Developer ID Application: Hard Impact B.V. ({TRUSTED_TEAM_ID})\n\
             Authority=Developer ID Certification Authority\n\
             Authority=Apple Root CA\n\
             Timestamp=17 Dec 2026 at 12:00:00\n\
             TeamIdentifier={TRUSTED_TEAM_ID}\n"
        )
    }

    fn build_commander_zip(
        version: &str,
        commit: &str,
        cef: Option<&SignedCefRuntimeBinding>,
        include_framework_symlink: bool,
    ) -> (Vec<u8>, String) {
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut zip = ZipWriter::new(&mut cursor);
            let dir_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Stored)
                .unix_permissions(0o755);
            let file_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o644);
            let exec_opts = SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .unix_permissions(0o755);

            zip.add_directory("Conn GPUI.app/", dir_opts).unwrap();
            zip.add_directory("Conn GPUI.app/Contents/", dir_opts)
                .unwrap();
            zip.add_directory("Conn GPUI.app/Contents/MacOS/", dir_opts)
                .unwrap();
            zip.start_file("Conn GPUI.app/Contents/Info.plist", file_opts)
                .unwrap();
            zip.write_all(build_info_plist("com.nckrtl.conn", version, commit, cef).as_bytes())
                .unwrap();

            zip.start_file("Conn GPUI.app/Contents/MacOS/conn-app", exec_opts)
                .unwrap();
            zip.write_all(format!("#!/bin/sh\necho {commit}\n").as_bytes())
                .unwrap();

            for helper in ApprovedMacApp::Commander.expected_helpers() {
                zip.start_file(
                    format!("Conn GPUI.app/{}", helper.relative_path()),
                    exec_opts,
                )
                .unwrap();
                zip.write_all(format!("helper-{}-{commit}", helper.identifier()).as_bytes())
                    .unwrap();
            }

            if include_framework_symlink {
                zip.add_directory("Conn GPUI.app/Contents/Frameworks/", dir_opts)
                    .unwrap();
                zip.add_directory(
                    "Conn GPUI.app/Contents/Frameworks/Sample.framework/",
                    dir_opts,
                )
                .unwrap();
                zip.add_directory(
                    "Conn GPUI.app/Contents/Frameworks/Sample.framework/Versions/",
                    dir_opts,
                )
                .unwrap();
                zip.add_directory(
                    "Conn GPUI.app/Contents/Frameworks/Sample.framework/Versions/A/",
                    dir_opts,
                )
                .unwrap();
                zip.start_file(
                    "Conn GPUI.app/Contents/Frameworks/Sample.framework/Versions/A/Sample",
                    exec_opts,
                )
                .unwrap();
                zip.write_all(b"sample-framework-binary").unwrap();
                zip.add_symlink(
                    "Conn GPUI.app/Contents/Frameworks/Sample.framework/Versions/Current",
                    "A",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.add_symlink(
                    "Conn GPUI.app/Contents/Frameworks/Sample.framework/Sample",
                    "Versions/Current/Sample",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            }
            zip.finish().unwrap();
        }
        let bytes = cursor.into_inner();
        let sha = hex_digest(&Sha256::digest(&bytes));
        (bytes, sha)
    }

    fn make_order(
        version: &str,
        commit: &str,
        archive_bytes: u64,
        archive_sha: &str,
        cef: Option<SignedCefRuntimeBinding>,
        path_suffix: &str,
    ) -> AppInstallOrder {
        AppInstallOrder {
            app: ApprovedMacApp::Commander,
            source_commit: commit.into(),
            release_version: version.into(),
            download_url: format!(
                "https://orbit-releases.eu-central.upcloudobjects.com/{path_suffix}?X-Amz-Signature={PRESIGNED_SECRET}"
            ),
            allowed_download_hosts: vec!["orbit-releases.eu-central.upcloudobjects.com".into()],
            expected_archive_sha256: archive_sha.into(),
            expected_archive_bytes: archive_bytes,
            expected_bundle_id: "com.nckrtl.conn".into(),
            expected_team_id: TRUSTED_TEAM_ID.into(),
            expected_cef_runtime: cef,
            install_scope: MacAppInstallScope::Applications,
            restart_if_running: false,
        }
    }

    /// Rewrites validated production HTTPS URLs onto a local `axum` test HTTP server so tests
    /// exercise the exact real `download_archive_streaming` + `orbit_http::hardened_client` path
    /// without relaxing `AppInstallOrder::validate()`.
    struct LocalHttpTestFetcher {
        base_url: String,
        requests: Arc<AtomicUsize>,
    }

    impl ArchiveFetcher for LocalHttpTestFetcher {
        fn fetch<'a>(
            &'a self,
            download_url: &'a str,
            dest: &'a Path,
            expected_bytes: u64,
            expected_sha256: &'a str,
            controls: &'a RunControls,
        ) -> FetchFuture<'a> {
            self.requests.fetch_add(1, Ordering::SeqCst);
            let after_scheme = download_url
                .strip_prefix("https://")
                .expect("validated https url");
            let path_and_query = after_scheme
                .find('/')
                .map_or("/", |idx| &after_scheme[idx..]);
            let local_url = format!("{}{}", self.base_url, path_and_query);
            Box::pin(async move {
                download_archive_streaming(
                    &local_url,
                    download_url,
                    dest,
                    expected_bytes,
                    expected_sha256,
                    controls,
                )
                .await
            })
        }
    }

    struct FakeVerifier {
        fail_staged_verify: AtomicBool,
        fail_live_verify_after_swap: AtomicBool,
        live_app_path: PathBuf,
        running: AtomicBool,
        bad_team_id: AtomicBool,
        verify_calls: Mutex<Vec<(PathBuf, bool)>>,
    }

    impl FakeVerifier {
        fn new(live_app_path: PathBuf) -> Self {
            Self {
                fail_staged_verify: AtomicBool::new(false),
                fail_live_verify_after_swap: AtomicBool::new(false),
                live_app_path,
                running: AtomicBool::new(false),
                bad_team_id: AtomicBool::new(false),
                verify_calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl BundleVerifier for FakeVerifier {
        fn read_info_plist_xml(
            &self,
            app_path: &Path,
            _controls: &RunControls,
        ) -> Result<String, ActionError> {
            fs::read_to_string(app_path.join("Contents").join("Info.plist")).map_err(|_| {
                ActionError::coded(error_code::VERIFY_FAILED, "missing Info.plist in fake")
            })
        }

        fn codesign_verify(
            &self,
            target: &Path,
            deep: bool,
            _controls: &RunControls,
        ) -> Result<(), ActionError> {
            self.verify_calls
                .lock()
                .unwrap()
                .push((target.to_path_buf(), deep));
            if self.fail_staged_verify.load(Ordering::SeqCst) {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "codesign verify failed (injected)",
                ));
            }
            if target == self.live_app_path
                && self.fail_live_verify_after_swap.load(Ordering::SeqCst)
            {
                return Err(ActionError::coded(
                    error_code::VERIFY_FAILED,
                    "post-swap codesign verify failed (injected)",
                ));
            }
            Ok(())
        }

        fn codesign_details(
            &self,
            target: &Path,
            _controls: &RunControls,
        ) -> Result<String, ActionError> {
            let name = target
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let id = match name {
                "conn-browser-panel" => ApprovedHelper::ConnBrowserPanel.identifier(),
                "conn-database-helper" => ApprovedHelper::ConnDatabaseHelper.identifier(),
                "conn-cef-helper" => ApprovedHelper::ConnCefHelper.identifier(),
                "conn-cef-renderer" => ApprovedHelper::ConnCefRenderer.identifier(),
                _ => ApprovedMacApp::Commander.bundle_id(),
            };
            let mut details = valid_codesign_details(id);
            if self.bad_team_id.load(Ordering::SeqCst) {
                details = details.replace(TRUSTED_TEAM_ID, "BADTEAM999");
            }
            Ok(details)
        }

        fn is_app_running(&self, _app: ApprovedMacApp) -> bool {
            self.running.load(Ordering::SeqCst)
        }
    }

    async fn spawn_archive_server(router: Router) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        (format!("http://{addr}"), handle)
    }

    fn test_env(tmp: &tempfile::TempDir) -> InstallEnv {
        let apps_dir = tmp.path().join("Applications");
        fs::create_dir_all(&apps_dir).unwrap();
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).unwrap();
        let user_home = tmp.path().join("home");
        fs::create_dir_all(&user_home).unwrap();
        InstallEnv {
            state_dir,
            system_applications_dir: apps_dir,
            user_home_dir: Some(user_home),
        }
    }

    #[tokio::test]
    async fn full_install_preserves_framework_symlinks_and_short_circuits_idempotently() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let cef = sample_cef_binding();
        let (zip_bytes, sha) = build_commander_zip("0.5.0", COMMIT_V1, Some(&cef), true);
        let zip_len = zip_bytes.len() as u64;
        let payload = Arc::new(zip_bytes);

        let router = Router::new().route(
            "/release.zip",
            get({
                let payload = Arc::clone(&payload);
                move || {
                    let body = (*payload).clone();
                    async move { (StatusCode::OK, body) }
                }
            }),
        );
        let (base_url, server) = spawn_archive_server(router).await;
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::clone(&requests),
        };

        let live_app = env.system_applications_dir.join("Conn GPUI.app");
        let verifier = FakeVerifier::new(live_app.clone());
        verifier.running.store(true, Ordering::SeqCst);

        let order = make_order("0.5.0", COMMIT_V1, zip_len, &sha, Some(cef), "release.zip");
        let params = serde_json::to_value(&order).unwrap();

        // 1. Fresh install succeeds.
        let out = run_with_deps(&env, &fetcher, &verifier, &params, &RunControls::default())
            .await
            .expect("first install should succeed");
        let receipt: AppInstallReceipt = serde_json::from_value(out).unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt.source_commit, COMMIT_V1);
        assert_eq!(receipt.archive_sha256, sha);
        assert_eq!(receipt.previous_commit, None);
        assert!(receipt.running_relaunch_needed);
        assert_eq!(requests.load(Ordering::SeqCst), 1);

        // Verify executable bit and legitimate internal relative .framework symlinks survived!
        let main_exec = live_app.join("Contents/MacOS/conn-app");
        assert_eq!(
            fs::metadata(&main_exec).unwrap().permissions().mode() & 0o777,
            0o755
        );
        let current_link = live_app.join("Contents/Frameworks/Sample.framework/Versions/Current");
        assert!(
            fs::symlink_metadata(&current_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&current_link).unwrap(), PathBuf::from("A"));
        let fw_binary_link = live_app.join("Contents/Frameworks/Sample.framework/Sample");
        assert_eq!(
            fs::read(&fw_binary_link).unwrap(),
            b"sample-framework-binary"
        );

        // Staging dir must be empty after drop guard runs.
        assert_eq!(fs::read_dir(env.staging_root()).unwrap().count(), 0);

        // Receipt file persisted with 0600 permissions.
        let rec_path = env.receipt_path(ApprovedMacApp::Commander);
        assert_eq!(
            fs::metadata(&rec_path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // 2. Identical replay short-circuits with outcome = "unchanged" and ZERO HTTP requests!
        let out2 = run_with_deps(&env, &fetcher, &verifier, &params, &RunControls::default())
            .await
            .expect("idempotent replay should succeed");
        let receipt2: AppInstallReceipt = serde_json::from_value(out2).unwrap();
        assert_eq!(receipt2.outcome, AppInstallOutcome::Unchanged);
        assert_eq!(receipt2.previous_commit.as_deref(), Some(COMMIT_V1));
        assert_eq!(
            requests.load(Ordering::SeqCst),
            1,
            "unchanged replay must make zero HTTP requests"
        );

        server.abort();
    }

    #[tokio::test]
    async fn download_rejects_redirect_byte_cap_overrun_sha_mismatch_and_redacts_url() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let (zip_bytes, sha) = build_commander_zip("0.5.0", COMMIT_V1, None, false);
        let zip_len = zip_bytes.len() as u64;
        let payload = Arc::new(zip_bytes);

        let router = Router::new()
            .route(
                "/redirect.zip",
                get(|| async {
                    (
                        StatusCode::FOUND,
                        [(header::LOCATION, "https://evil.example.com/payload.zip")],
                    )
                        .into_response()
                }),
            )
            .route(
                "/oversized.zip",
                get(|| async {
                    // Chunked stream without Content-Length exceeding expected_archive_bytes.
                    let stream = futures::stream::iter(vec![
                        Ok::<_, io::Error>(vec![b'A'; 1024]),
                        Ok::<_, io::Error>(vec![b'B'; 1024]),
                    ]);
                    axum::body::Body::from_stream(stream)
                }),
            )
            .route(
                "/corrupted.zip",
                get({
                    let payload = Arc::clone(&payload);
                    move || {
                        let mut bad = (*payload).clone();
                        bad[0] ^= 0xFF;
                        async move { (StatusCode::OK, bad) }
                    }
                }),
            );

        let (base_url, server) = spawn_archive_server(router).await;
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher { base_url, requests };
        let live_app = env.system_applications_dir.join("Conn GPUI.app");
        let verifier = FakeVerifier::new(live_app);

        // 1. Redirect refused & secret query param never leaked in error.
        let redirect_order = make_order("0.5.0", COMMIT_V1, zip_len, &sha, None, "redirect.zip");
        let err = run_with_deps(
            &env,
            &fetcher,
            &verifier,
            &serde_json::to_value(&redirect_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("redirect must fail");
        assert_eq!(err.code(), error_code::DOWNLOAD_FAILED);
        assert!(
            !err.message().contains(PRESIGNED_SECRET),
            "error leaked presigned query secret: {}",
            err.message()
        );

        // 2. Chunked stream exceeding expected_archive_bytes aborts immediately.
        let over_order = make_order("0.5.0", COMMIT_V1, 512, &sha, None, "oversized.zip");
        let err = run_with_deps(
            &env,
            &fetcher,
            &verifier,
            &serde_json::to_value(&over_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("oversized stream must abort");
        assert_eq!(err.code(), error_code::DOWNLOAD_MISMATCH);
        assert!(!err.message().contains(PRESIGNED_SECRET));

        // 3. Exact byte length with tampered byte fails SHA-256 verification.
        let corrupt_order = make_order("0.5.0", COMMIT_V1, zip_len, &sha, None, "corrupted.zip");
        let err = run_with_deps(
            &env,
            &fetcher,
            &verifier,
            &serde_json::to_value(&corrupt_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("SHA mismatch must fail");
        assert_eq!(err.code(), error_code::DOWNLOAD_MISMATCH);
        assert!(!err.message().contains(PRESIGNED_SECRET));

        // Staging dir cleaned up after every failure.
        assert_eq!(fs::read_dir(env.staging_root()).unwrap().count(), 0);
        server.abort();
    }

    #[test]
    fn hardened_zip_rejects_traversal_escaping_symlink_and_appledouble_entries() {
        type ZipBuilder = fn(&mut ZipWriter<Cursor<Vec<u8>>>);
        let cases: &[(&str, ZipBuilder)] = &[
            ("path_traversal", |zip| {
                zip.start_file(
                    "Conn GPUI.app/Contents/../../escape.txt",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(b"evil").unwrap();
            }),
            ("escaping_relative_symlink", |zip| {
                zip.add_symlink(
                    "Conn GPUI.app/Contents/evil_link",
                    "../../etc/passwd",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            }),
            ("absolute_symlink", |zip| {
                zip.add_symlink(
                    "Conn GPUI.app/Contents/abs_link",
                    "/etc/passwd",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            }),
            ("chained_escaping_symlink", |zip| {
                zip.add_symlink(
                    "Conn GPUI.app/Contents/link_a",
                    "sub/link_b",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.add_symlink(
                    "Conn GPUI.app/Contents/sub/link_b",
                    "../../../outside",
                    SimpleFileOptions::default(),
                )
                .unwrap();
            }),
            ("appledouble_macosx", |zip| {
                zip.start_file(
                    "__MACOSX/Conn GPUI.app/._Info.plist",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(b"junk").unwrap();
            }),
            ("unexpected_top_level", |zip| {
                zip.start_file(
                    "Other.app/Contents/Info.plist",
                    SimpleFileOptions::default(),
                )
                .unwrap();
                zip.write_all(b"other").unwrap();
            }),
        ];

        for (label, builder) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let zip_path = tmp.path().join("bad.zip");
            let cursor = Cursor::new(Vec::new());
            let mut zip = ZipWriter::new(cursor);
            builder(&mut zip);
            let bytes = zip.finish().unwrap().into_inner();
            fs::write(&zip_path, bytes).unwrap();

            let err = extract_hardened_app_zip(
                &zip_path,
                &tmp.path().join("out"),
                ApprovedMacApp::Commander,
            )
            .expect_err(&format!("case {label} must be rejected"));
            assert_eq!(err.code(), error_code::ARCHIVE_INVALID, "case {label}");
        }
    }

    #[tokio::test]
    async fn signature_failure_leaves_destination_untouched_and_cleans_staging() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let (zip_v1, sha_v1) = build_commander_zip("0.5.0", COMMIT_V1, None, false);
        let (zip_v2, sha_v2) = build_commander_zip("0.6.0", COMMIT_V2, None, false);
        let p1 = Arc::new(zip_v1);
        let p2 = Arc::new(zip_v2);

        let router = Router::new()
            .route(
                "/v1.zip",
                get({
                    let p1 = Arc::clone(&p1);
                    move || {
                        let b = (*p1).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/v2.zip",
                get({
                    let p2 = Arc::clone(&p2);
                    move || {
                        let b = (*p2).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
        let (base_url, server) = spawn_archive_server(router).await;
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("Conn GPUI.app");
        let verifier = FakeVerifier::new(live_app.clone());

        // Install v1 cleanly.
        let order_v1 = make_order("0.5.0", COMMIT_V1, p1.len() as u64, &sha_v1, None, "v1.zip");
        run_with_deps(
            &env,
            &fetcher,
            &verifier,
            &serde_json::to_value(&order_v1).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("v1 install");

        // Now inject Team ID mismatch during v2 staged verification.
        verifier.bad_team_id.store(true, Ordering::SeqCst);
        let order_v2 = make_order("0.6.0", COMMIT_V2, p2.len() as u64, &sha_v2, None, "v2.zip");
        let err = run_with_deps(
            &env,
            &fetcher,
            &verifier,
            &serde_json::to_value(&order_v2).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("v2 with bad team id must fail");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);

        // Live destination still holds v1 untouched, and staging is completely cleaned up!
        let live_exec = fs::read_to_string(live_app.join("Contents/MacOS/conn-app")).unwrap();
        assert!(live_exec.contains(COMMIT_V1), "v1 must stay untouched");
        assert_eq!(fs::read_dir(env.staging_root()).unwrap().count(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn post_swap_verify_failure_rolls_back_atomically_and_rollback_prunes_to_max_one() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let (zip_v1, sha_v1) = build_commander_zip("0.5.0", COMMIT_V1, None, false);
        let (zip_v2, sha_v2) = build_commander_zip("0.6.0", COMMIT_V2, None, false);
        let (zip_v3, sha_v3) = build_commander_zip("0.7.0", COMMIT_V3, None, false);
        let p1 = Arc::new(zip_v1);
        let p2 = Arc::new(zip_v2);
        let p3 = Arc::new(zip_v3);

        let router = Router::new()
            .route(
                "/v1.zip",
                get({
                    let p = Arc::clone(&p1);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/v2.zip",
                get({
                    let p = Arc::clone(&p2);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/v3.zip",
                get({
                    let p = Arc::clone(&p3);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
        let (base_url, server) = spawn_archive_server(router).await;
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let live_app = env.system_applications_dir.join("Conn GPUI.app");
        let verifier = FakeVerifier::new(live_app.clone());

        // 1. Install v1 cleanly.
        let order_v1 = make_order("0.5.0", COMMIT_V1, p1.len() as u64, &sha_v1, None, "v1.zip");
        run_with_deps(
            &env,
            &fetcher,
            &verifier,
            &serde_json::to_value(&order_v1).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect("v1 install");

        // 2. Fail post-swap verification on v2 -> automatic rollback restores v1 cleanly!
        verifier
            .fail_live_verify_after_swap
            .store(true, Ordering::SeqCst);
        let order_v2 = make_order("0.6.0", COMMIT_V2, p2.len() as u64, &sha_v2, None, "v2.zip");
        let err = run_with_deps(
            &env,
            &fetcher,
            &verifier,
            &serde_json::to_value(&order_v2).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("post-swap verify failure must fail closed");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(err.message().contains("automatic rollback"));
        let restored_exec = fs::read_to_string(live_app.join("Contents/MacOS/conn-app")).unwrap();
        assert!(
            restored_exec.contains(COMMIT_V1),
            "v1 must be atomically restored after post-swap verify failure"
        );
        // Persisted receipt must still reflect v1.
        let rec = read_installed_record(&env.receipt_path(ApprovedMacApp::Commander)).unwrap();
        assert_eq!(rec.source_commit, COMMIT_V1);

        // 3. Re-enable verification: install v2, then install v3 -> rollback dir retains AT MOST 1 copy (v2)!
        verifier
            .fail_live_verify_after_swap
            .store(false, Ordering::SeqCst);
        let out_v2: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                &verifier,
                &serde_json::to_value(&order_v2).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("v2 install"),
        )
        .unwrap();
        assert_eq!(out_v2.previous_commit.as_deref(), Some(COMMIT_V1));

        // Sleep 2ms so rollback timestamped directory name for v3 strictly sorts after v2's rollback slot.
        tokio::time::sleep(Duration::from_millis(2)).await;

        let order_v3 = make_order("0.7.0", COMMIT_V3, p3.len() as u64, &sha_v3, None, "v3.zip");
        let out_v3: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                &verifier,
                &serde_json::to_value(&order_v3).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("v3 install"),
        )
        .unwrap();
        assert_eq!(out_v3.previous_commit.as_deref(), Some(COMMIT_V2));

        let rollback_root = env.rollback_app_root(ApprovedMacApp::Commander);
        let rollback_slots: Vec<PathBuf> = fs::read_dir(&rollback_root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(
            rollback_slots.len(),
            1,
            "rollback retention must keep at most 1 prior copy"
        );
        let retained_exec =
            fs::read_to_string(rollback_slots[0].join("Conn GPUI.app/Contents/MacOS/conn-app"))
                .unwrap();
        assert!(
            retained_exec.contains(COMMIT_V2),
            "retained rollback copy must be immediately prior version v2"
        );

        server.abort();
    }

    #[tokio::test]
    async fn invalid_order_params_fail_validation_before_network_or_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let requests = Arc::new(AtomicUsize::new(0));
        let fetcher = LocalHttpTestFetcher {
            base_url: "http://127.0.0.1:1".into(),
            requests: Arc::clone(&requests),
        };
        let verifier = FakeVerifier::new(env.system_applications_dir.join("Conn GPUI.app"));

        let err = run_with_deps(
            &env,
            &fetcher,
            &verifier,
            &json!({"app": "commander", "unknown_field": true}),
            &RunControls::default(),
        )
        .await
        .expect_err("invalid order must fail");
        assert_eq!(err.code(), error_code::VALIDATION_FAILED);
        assert_eq!(requests.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn user_applications_scope_creates_dir_and_rejects_mismatched_cef_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let env = test_env(&tmp);
        let cef = sample_cef_binding();
        let (zip_without_cef, sha_no_cef) = build_commander_zip("0.5.0", COMMIT_V1, None, false);
        let (zip_with_cef, sha_with_cef) =
            build_commander_zip("0.5.0", COMMIT_V1, Some(&cef), false);
        let p_no_cef = Arc::new(zip_without_cef);
        let p_with_cef = Arc::new(zip_with_cef);

        let router = Router::new()
            .route(
                "/no-cef.zip",
                get({
                    let p = Arc::clone(&p_no_cef);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            )
            .route(
                "/with-cef.zip",
                get({
                    let p = Arc::clone(&p_with_cef);
                    move || {
                        let b = (*p).clone();
                        async move { (StatusCode::OK, b) }
                    }
                }),
            );
        let (base_url, server) = spawn_archive_server(router).await;
        let fetcher = LocalHttpTestFetcher {
            base_url,
            requests: Arc::new(AtomicUsize::new(0)),
        };

        let user_apps_app = env
            .user_home_dir
            .as_ref()
            .unwrap()
            .join("Applications/Conn GPUI.app");
        let verifier = FakeVerifier::new(user_apps_app.clone());

        // Order expects CEF binding, archive lacks CEF plist keys -> VERIFY_FAILED.
        let mut bad_order = make_order(
            "0.5.0",
            COMMIT_V1,
            p_no_cef.len() as u64,
            &sha_no_cef,
            Some(cef.clone()),
            "no-cef.zip",
        );
        bad_order.install_scope = MacAppInstallScope::UserApplications;
        let err = run_with_deps(
            &env,
            &fetcher,
            &verifier,
            &serde_json::to_value(&bad_order).unwrap(),
            &RunControls::default(),
        )
        .await
        .expect_err("missing CEF plist keys must fail verification");
        assert_eq!(err.code(), error_code::VERIFY_FAILED);
        assert!(!user_apps_app.exists());

        // Matching CEF binding succeeds and creates ~/Applications automatically.
        let mut ok_order = make_order(
            "0.5.0",
            COMMIT_V1,
            p_with_cef.len() as u64,
            &sha_with_cef,
            Some(cef),
            "with-cef.zip",
        );
        ok_order.install_scope = MacAppInstallScope::UserApplications;
        let receipt: AppInstallReceipt = serde_json::from_value(
            run_with_deps(
                &env,
                &fetcher,
                &verifier,
                &serde_json::to_value(&ok_order).unwrap(),
                &RunControls::default(),
            )
            .await
            .expect("user_applications install should succeed"),
        )
        .unwrap();
        assert_eq!(receipt.outcome, AppInstallOutcome::Installed);
        assert_eq!(receipt.install_path, user_apps_app.display().to_string());
        assert!(user_apps_app.is_dir());

        server.abort();
    }
}
