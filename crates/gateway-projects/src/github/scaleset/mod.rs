//! Bounded opt-in GitHub Actions Organization Scale Set integration (`actions/scaleset` v0.5.0).
//!
//! Ownership boundaries:
//! - Hub owns existing GitHub App auth (`Credentials::stored`/`jwt`), restricted organization
//!   runner-token minting, Actions Service registration, unique Scale Set and session lifecycle,
//!   fail-closed synthetic job correlation, and one-use JIT config generation.
//! - The one-use `encodedJITConfig` travels ONLY inside a libsodium-sealed `ci.scaleset_run` order
//!   to the selected Technician and is never persisted or exposed in logs, Debug output, API
//!   inputs, diagnostics, or receipts.

pub mod auth;
pub mod client;
pub mod correlate;
pub mod orchestrator;

use std::fmt;

use orbit_gateway_core::operations::JobError;
use reqwest::Url;
use zeroize::Zeroizing;

pub use correlate::{ApprovedJob, VerifiedJob};
pub use orchestrator::{ProofConfig, ProofOutcome, resume_interrupted_proof, run_proof};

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
            | Self::Quarantined(msg) => f.write_str(msg),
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
