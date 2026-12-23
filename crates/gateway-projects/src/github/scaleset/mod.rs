//! Bounded opt-in GitHub Actions Scale Set integration (`actions/scaleset` v0.5.0).
//!
//! Supports:
//! - The existing #189 public organization-scoped proof (`hardimpactdev/orbit`), and
//! - One temporary private repository-scoped proof on Sabre
//!   (`hardimpactdev/orbit-ci-sabre-proof-20261215`, pinned by immutable repository and owner IDs).
//!
//! Ownership boundaries:
//! - Hub owns existing GitHub App auth (`Credentials::stored`/`jwt`), restricted runner-token
//!   minting (org-scoped for public #189; strictly `repository_ids`-scoped for private repo),
//!   Actions Service registration, unique Scale Set and session lifecycle, fail-closed synthetic
//!   job correlation, and one-use JIT config generation.
//! - The one-use `encodedJITConfig` travels ONLY inside a libsodium-sealed `ci.scaleset_run` order
//!   to the selected Technician and is never persisted or exposed in logs, Debug output, API
//!   inputs, diagnostics, or receipts.

pub mod auth;
pub mod client;
pub mod correlate;
pub mod macos;
pub mod orchestrator;

use std::fmt;

use orbit_gateway_core::operations::JobError;
use reqwest::Url;
use zeroize::Zeroizing;

pub use correlate::{ApprovedJob, QueueJobIdentity, VerifiedJob};
pub use macos::{
    MacosApprovedJob, MacosAssignmentConfig, MacosAssignmentOutcome, MacosScaleSetHub,
    reconcile_quarantined_macos_on_startup, reconcile_quarantined_macos_state,
    resume_interrupted_macos_assignment, run_macos_assignment,
};
pub use orchestrator::{
    CleanupTarget, HubTeardownReport, ProofCleanupOutcome, ProofConfig, ProofOutcome,
    ScaleSetLookupOutcome, resume_interrupted_proof, run_proof, run_proof_cleanup,
    validate_cleanup_target,
};

/// Execution scope of a bounded single-job Scale Set proof.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleSetScope {
    /// Existing #189 public organization-scoped proof (`hardimpactdev/orbit`).
    PublicOrganization,
    /// Temporary private repository-scoped proof on Sabre
    /// (`hardimpactdev/orbit-ci-sabre-proof-20261215`).
    PrivateRepository,
}

/// Approved GitHub App ID pinned for the temporary private repository-scoped proof.
pub const PRIVATE_PROOF_APP_ID: i64 = 5_011_494;

/// Approved organization owner login for the temporary private repository-scoped Sabre proof.
pub const PRIVATE_PROOF_ORGANIZATION: &str = "hardimpactdev";

/// Approved immutable numeric GitHub organization owner ID for [`PRIVATE_PROOF_ORGANIZATION`].
pub const PRIVATE_PROOF_ORGANIZATION_ID: i64 = 217_877_383;

/// Approved GitHub App installation ID for the temporary private repository-scoped Sabre proof.
pub const PRIVATE_PROOF_INSTALLATION_ID: i64 = 164_772_419;

/// Approved private repository (`owner/name`) for the temporary Sabre Scale Set proof.
pub const PRIVATE_PROOF_REPOSITORY: &str = "hardimpactdev/orbit-ci-sabre-proof-20261215";

/// Approved private repository name (without owner prefix).
pub const PRIVATE_PROOF_REPOSITORY_NAME: &str = "orbit-ci-sabre-proof-20261215";

/// Single pinned immutable numeric GitHub repository ID for [`PRIVATE_PROOF_REPOSITORY`].
///
/// Must remain positive; a non-positive value fails closed on admission, auth, and recovery.
pub const PRIVATE_PROOF_REPOSITORY_ID: i64 = 1_498_393_018;

/// Environment variable configuring the approved Orbit Technician node name for private
/// repository-scoped Scale Set proofs. Unset fails closed.
pub const ENV_PRIVATE_PROOF_NODE: &str = "ORBIT_PRIVATE_PROOF_NODE";

/// Environment variable configuring the approved GitHub actor login permitted to trigger
/// private repository-scoped Scale Set proofs via `workflow_dispatch`. Unset fails closed.
pub const ENV_PRIVATE_PROOF_ACTOR: &str = "ORBIT_PRIVATE_PROOF_ACTOR";

#[cfg(test)]
std::thread_local! {
    static TEST_PRIVATE_PROOF_NODE: std::cell::RefCell<Option<Option<String>>> =
        const { std::cell::RefCell::new(None) };
    static TEST_PRIVATE_PROOF_ACTOR: std::cell::RefCell<Option<Option<String>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_test_private_proof_node<T>(node: Option<&str>, f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_PRIVATE_PROOF_NODE.with(|cell| *cell.borrow_mut() = None);
        }
    }
    TEST_PRIVATE_PROOF_NODE.with(|cell| *cell.borrow_mut() = Some(node.map(str::to_owned)));
    let _reset = Reset;
    f()
}

#[cfg(test)]
pub(crate) fn with_test_private_proof_actor<T>(actor: Option<&str>, f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_PRIVATE_PROOF_ACTOR.with(|cell| *cell.borrow_mut() = None);
        }
    }
    TEST_PRIVATE_PROOF_ACTOR.with(|cell| *cell.borrow_mut() = Some(actor.map(str::to_owned)));
    let _reset = Reset;
    f()
}

/// Returns the configured private proof Technician node name from [`ENV_PRIVATE_PROOF_NODE`],
/// or `None` (failing closed) when unset or blank.
#[must_use]
pub fn configured_private_proof_node() -> Option<String> {
    #[cfg(test)]
    if let Some(overridden) = TEST_PRIVATE_PROOF_NODE.with(|cell| cell.borrow().clone()) {
        return overridden;
    }
    std::env::var(ENV_PRIVATE_PROOF_NODE)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Returns the configured private proof GitHub actor login from [`ENV_PRIVATE_PROOF_ACTOR`],
/// or `None` (failing closed) when unset or blank.
#[must_use]
pub fn configured_private_proof_actor() -> Option<String> {
    #[cfg(test)]
    if let Some(overridden) = TEST_PRIVATE_PROOF_ACTOR.with(|cell| cell.borrow().clone()) {
        return overridden;
    }
    std::env::var(ENV_PRIVATE_PROOF_ACTOR)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Approved workflow file path for the temporary private repository-scoped Sabre proof.
pub const PRIVATE_PROOF_WORKFLOW_PATH: &str = ".github/workflows/orbit-sabre-proof.yml";

/// Approved full git ref for the temporary private repository-scoped Sabre proof.
pub const PRIVATE_PROOF_GIT_REF: &str = "refs/heads/main";

/// Approved pinned commit SHA for the temporary private repository-scoped Sabre proof.
pub const PRIVATE_PROOF_HEAD_SHA: &str = "7f53dbc7aafed29125647916abdd3726c6df9efc";

/// Approved pinned job display name for the temporary private repository-scoped Sabre proof.
pub const PRIVATE_PROOF_JOB_NAME: &str = "sabre-proof-6ca419be";

/// Approved pinned unique Scale Set name and sole runner label for the temporary private
/// repository-scoped Sabre proof.
pub const PRIVATE_PROOF_SCALE_SET_NAME: &str = "orbit-ci-sabre-6ca419be";

/// Approved GitHub Actions event trigger for the temporary private repository-scoped Sabre proof.
pub const PRIVATE_PROOF_EVENT: &str = "workflow_dispatch";

/// Approved workflow run attempt number for the temporary private repository-scoped proof.
pub const PRIVATE_PROOF_RUN_ATTEMPT: u32 = 1;

/// Returns the pinned immutable positive repository ID for [`PRIVATE_PROOF_REPOSITORY`], or
/// `None` (failing closed) if the pin is not positive.
#[must_use]
pub const fn pinned_private_proof_repository_id() -> Option<i64> {
    if PRIVATE_PROOF_REPOSITORY_ID > 0 {
        Some(PRIVATE_PROOF_REPOSITORY_ID)
    } else {
        None
    }
}

/// Verified immutable tuple for the temporary private repository-scoped proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateRepoTarget {
    pub app_id: i64,
    pub organization: String,
    pub organization_id: i64,
    pub installation_id: i64,
    pub repository_name: String,
    pub repository_id: i64,
}

impl PrivateRepoTarget {
    /// Constructs and validates the exact pinned private repository target tuple.
    /// Fails closed if the single repository ID pin is unset/non-positive or any field disagrees.
    pub fn try_pinned(
        organization: &str,
        installation_id: i64,
        repository: &str,
        repository_id: i64,
    ) -> Result<Self, ScaleSetError> {
        let Some(pinned_id) = pinned_private_proof_repository_id() else {
            return Err(ScaleSetError::NotAuthorized(
                "private repository proof is disabled until PRIVATE_PROOF_REPOSITORY_ID is pinned"
                    .into(),
            ));
        };
        if !organization.eq_ignore_ascii_case(PRIVATE_PROOF_ORGANIZATION) {
            return Err(ScaleSetError::NotAuthorized(format!(
                "organization {organization:?} does not match approved private proof organization {PRIVATE_PROOF_ORGANIZATION}"
            )));
        }
        if installation_id != PRIVATE_PROOF_INSTALLATION_ID {
            return Err(ScaleSetError::NotAuthorized(format!(
                "installation_id {installation_id} does not match approved private proof installation {PRIVATE_PROOF_INSTALLATION_ID}"
            )));
        }
        if !repository.eq_ignore_ascii_case(PRIVATE_PROOF_REPOSITORY) {
            return Err(ScaleSetError::NotAuthorized(format!(
                "repository {repository:?} does not match approved private proof repository {PRIVATE_PROOF_REPOSITORY}"
            )));
        }
        if repository_id <= 0 || repository_id != pinned_id {
            return Err(ScaleSetError::NotAuthorized(format!(
                "repository_id {repository_id} does not match pinned private repository ID {pinned_id}"
            )));
        }
        Ok(Self {
            app_id: PRIVATE_PROOF_APP_ID,
            organization: PRIVATE_PROOF_ORGANIZATION.to_owned(),
            organization_id: PRIVATE_PROOF_ORGANIZATION_ID,
            installation_id: PRIVATE_PROOF_INSTALLATION_ID,
            repository_name: PRIVATE_PROOF_REPOSITORY_NAME.to_owned(),
            repository_id: pinned_id,
        })
    }

    /// Canonical `owner/name` repository slug.
    #[must_use]
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.organization, self.repository_name)
    }
}

/// A secret token held strictly in Hub RAM, zeroized on drop, and redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct RedactedSecret(Zeroizing<String>);

impl RedactedSecret {
    /// Wraps a non-empty secret string.
    #[must_use]
    pub fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    /// Exposes the secret solely for attaching an HTTP `Authorization` header.
    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RedactedSecret([REDACTED])")
    }
}

/// Typed failure modes for Scale Set authentication, correlation, lifecycle, and teardown.
/// None carries secret material or raw upstream error bodies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScaleSetError {
    /// The Gateway has no configured GitHub App or its key cannot sign.
    AppMissing,
    /// The GitHub App is not installed on the target org/repo, suspended, mismatched installation
    /// ID, or missing required runner write / actions read permissions.
    NotAuthorized(String),
    /// A Scale Set with the requested unique name already exists (protecting existing resources).
    ScaleSetExists(String),
    /// The received Scale Set job or GitHub REST run/attempt/job does not match the approved tuple.
    CorrelationMismatch(String),
    /// Multiple jobs matched the approved selector; failing closed on ambiguity.
    AmbiguousJob(String),
    /// An unexpected second or foreign job arrived on the Max-1 proof Scale Set.
    UnexpectedJob(String),
    /// Wait for the approved synthetic job timed out before arrival.
    WaitTimeout,
    /// Runner exited 0, but GitHub Actions did not deliver a matching authoritative `JobCompleted`
    /// with a conclusion within the bounded observation window.
    CompletionUnverified(String),
    /// GitHub Actions reported a matching `JobCompleted` with a non-successful conclusion (e.g.
    /// `failed`, `canceled`, `abandoned`, `skipped`) despite runner exit 0.
    JobNotSucceeded(String),
    /// GitHub or Actions Service returned an untrusted URL, malformed JSON, or upstream error.
    UpstreamUnavailable(String),
    /// The proof entered quarantine because an outcome or cleanup verification was ambiguous or
    /// failed; single-proof admission stays blocked across restarts.
    Quarantined(String),
    /// The selected Operation is not eligible for guarded pre-JIT private proof cleanup.
    CleanupIneligible(String),
    /// The selected eligible private proof was already verified clean.
    AlreadyCleaned(String),
    /// The Operation was cancelled by the caller.
    Cancelled,
}

impl ScaleSetError {
    /// Stable coded error string for Orbit Operations and API responses.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::AppMissing => "github.app_missing",
            Self::NotAuthorized(_) => "scaleset.not_authorized",
            Self::ScaleSetExists(_) => "scaleset.already_exists",
            Self::CorrelationMismatch(_) => "scaleset.correlation_mismatch",
            Self::AmbiguousJob(_) => "scaleset.ambiguous_job",
            Self::UnexpectedJob(_) => "scaleset.unexpected_job",
            Self::WaitTimeout => "scaleset.wait_timeout",
            Self::CompletionUnverified(_) => "scaleset.completion_unverified",
            Self::JobNotSucceeded(_) => "scaleset.job_not_succeeded",
            Self::UpstreamUnavailable(_) => "scaleset.upstream_unavailable",
            Self::Quarantined(_) => "scaleset.quarantined",
            Self::CleanupIneligible(_) => "scaleset.cleanup_ineligible",
            Self::AlreadyCleaned(_) => "scaleset.already_cleaned",
            Self::Cancelled => orbit_proto::rpc::CANCELLED,
        }
    }

    /// Converts into an Orbit [`JobError`] carrying the stable error code.
    #[must_use]
    pub fn into_job_error(self) -> JobError {
        JobError::coded(self.code(), self.to_string())
    }
}

impl fmt::Display for ScaleSetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AppMissing => f.write_str("the Gateway has no usable GitHub App"),
            Self::NotAuthorized(msg)
            | Self::ScaleSetExists(msg)
            | Self::CorrelationMismatch(msg)
            | Self::AmbiguousJob(msg)
            | Self::UnexpectedJob(msg)
            | Self::CompletionUnverified(msg)
            | Self::JobNotSucceeded(msg)
            | Self::UpstreamUnavailable(msg)
            | Self::Quarantined(msg)
            | Self::CleanupIneligible(msg)
            | Self::AlreadyCleaned(msg) => f.write_str(msg),
            Self::WaitTimeout => {
                f.write_str("timed out waiting for the approved synthetic job on the Scale Set")
            }
            Self::Cancelled => f.write_str("operation cancelled"),
        }
    }
}

impl std::error::Error for ScaleSetError {}

/// Validates an Actions Service or Message Queue URL returned by GitHub against an origin
/// allowlist so tokens can never be redirected to an untrusted host.
///
/// - When `github_api` is GitHub's default API (`https://api.github.com`), `candidate` MUST use
///   `https` on a subdomain of `.actions.githubusercontent.com` on port 443.
/// - When `github_api` is a non-default base URL (e.g., an isolated synthetic test server),
///   `candidate` MUST match `github_api`'s exact scheme, host, and port.
pub(crate) fn validate_actions_url(
    github_api: &str,
    candidate: &str,
) -> Result<Url, ScaleSetError> {
    let parsed = Url::parse(candidate)
        .map_err(|_| ScaleSetError::UpstreamUnavailable("invalid Actions Service URL".into()))?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err(ScaleSetError::UpstreamUnavailable(
            "Actions Service URL must not contain credentials or fragment".into(),
        ));
    }
    let api_url = Url::parse(github_api).map_err(|_| {
        ScaleSetError::UpstreamUnavailable("invalid configured GitHub API URL".into())
    })?;
    let default_github = api_url.scheme() == "https"
        && api_url.host_str() == Some("api.github.com")
        && api_url.port_or_known_default() == Some(443);

    if default_github {
        let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
        let valid_host = host
            .strip_suffix(".actions.githubusercontent.com")
            .is_some_and(|prefix| {
                !prefix.is_empty()
                    && !prefix.starts_with('.')
                    && !prefix.ends_with('.')
                    && prefix
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
            });
        if parsed.scheme() != "https" || parsed.port_or_known_default() != Some(443) || !valid_host
        {
            return Err(ScaleSetError::UpstreamUnavailable(
                "Actions Service URL host is outside *.actions.githubusercontent.com".into(),
            ));
        }
    } else if parsed.scheme() != api_url.scheme()
        || parsed.host_str() != api_url.host_str()
        || parsed.port_or_known_default() != api_url.port_or_known_default()
    {
        return Err(ScaleSetError::UpstreamUnavailable(
            "Actions Service URL origin does not match configured GitHub API".into(),
        ));
    }

    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacted_secret_never_leaks_in_debug() {
        let secret = RedactedSecret::new("ghs_super_secret_org_token_12345".into());
        let dbg = format!("{secret:?}");
        assert!(!dbg.contains("ghs_super_secret_org_token_12345"), "{dbg}");
        assert!(dbg.contains("REDACTED"), "{dbg}");
    }

    #[test]
    fn actions_url_origin_validation_blocks_ssrf() {
        assert!(
            validate_actions_url(
                "https://api.github.com",
                "https://pipelinesghubeus1.actions.githubusercontent.com/abc"
            )
            .is_ok()
        );
        for bad in [
            "http://pipelinesghubeus1.actions.githubusercontent.com/abc",
            "https://evil.example.com/abc",
            "https://actions.githubusercontent.com.evil.com/abc",
            "https://user:pass@pipelinesghubeus1.actions.githubusercontent.com/abc",
            "https://127.0.0.1/abc",
        ] {
            assert!(
                validate_actions_url("https://api.github.com", bad).is_err(),
                "{bad}"
            );
        }

        // Local synthetic server must match exact scheme + host + port.
        assert!(
            validate_actions_url("http://127.0.0.1:41234", "http://127.0.0.1:41234/actions")
                .is_ok()
        );
        assert!(
            validate_actions_url("http://127.0.0.1:41234", "http://127.0.0.1:49999/actions")
                .is_err()
        );
        assert!(
            validate_actions_url("http://127.0.0.1:41234", "https://evil.example.com/actions")
                .is_err()
        );
    }
}
