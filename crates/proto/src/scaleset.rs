//! Typed contract for the bounded opt-in GitHub Actions Scale Set single-job runner order
//! (`action::CI_SCALESET_RUN`).
//!
//! The Hub seals [`RunRequest`] inside an [`crate::Order`] bound to the selected Technician's
//! X25519 seal key. [`JitConfig`] never appears in `Debug` output, logs, errors, receipts, argv,
//! or Incus container configuration.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

/// Pinned GitHub Actions runner version supporting `ACTIONS_RUNNER_INPUT_JITCONFIG` via
/// `CommandSettings.cs`.
pub const RUNNER_VERSION: &str = "2.339.0";

/// Default approved organization for the first bounded Scale Set proof.
pub const APPROVED_ORGANIZATION: &str = "hardimpactdev";

/// Verified GitHub App installation ID (`orbit-nckrtl`) on [`APPROVED_ORGANIZATION`].
pub const APPROVED_INSTALLATION_ID: i64 = 164_772_419;

/// Approved repository (`owner/name`) for the first bounded Scale Set proof.
pub const APPROVED_REPOSITORY: &str = "hardimpactdev/orbit";

/// Verified GitHub repository ID for [`APPROVED_REPOSITORY`].
pub const APPROVED_REPOSITORY_ID: i64 = 1_486_801_149;

/// Incus configuration key marking a disposable CI Scale Set container owned by Orbit.
pub const OWNER_KEY: &str = "user.orbit.ci-scaleset-owner";

/// Expected value of [`OWNER_KEY`] on containers created for [`crate::action::CI_SCALESET_RUN`].
pub const OWNER_VALUE: &str = "orbit-ci-scaleset";

/// Incus configuration key binding a disposable CI container to one specific proof run ID.
pub const RUN_ID_KEY: &str = "user.orbit.ci-scaleset-run";

/// Required prefix for disposable CI runner container names.
pub const CONTAINER_NAME_PREFIX: &str = "orbit-ci-";

/// Protected root-owned in-guest bootstrap path invoked without secrets in `argv`.
pub const BOOTSTRAP_PATH: &str = "/usr/local/libexec/orbit-ci-bootstrap";

/// Unprivileged UID inside the runner container (never root).
pub const RUNNER_UID: u32 = 1001;

/// Unprivileged GID inside the runner container (never root).
pub const RUNNER_GID: u32 = 1001;

/// Working directory inside the runner container containing `run.sh`.
pub const RUNNER_WORKDIR: &str = "/home/runner/actions-runner";

/// Environment variable consumed by GitHub Actions Runner 2.339.0 `CommandSettings.cs`.
pub const JIT_CONFIG_ENV_VAR: &str = "ACTIONS_RUNNER_INPUT_JITCONFIG";

/// Maximum encoded JIT config length accepted (64 KiB).
pub const MAX_JIT_CONFIG_BYTES: usize = 64 * 1024;

/// Bounded resource limits for disposable CI runner containers.
pub const MIN_CPU: u32 = 1;
pub const MAX_CPU: u32 = 4;
pub const DEFAULT_CPU: u32 = 2;

pub const MIN_MEMORY_MIB: u32 = 512;
pub const MAX_MEMORY_MIB: u32 = 4096;
pub const DEFAULT_MEMORY_MIB: u32 = 2048;

pub const MIN_PROCESSES: u32 = 64;
pub const MAX_PROCESSES: u32 = 1024;
pub const DEFAULT_PROCESSES: u32 = 512;

pub const MIN_ROOT_DISK_GIB: u32 = 4;
pub const MAX_ROOT_DISK_GIB: u32 = 20;
pub const DEFAULT_ROOT_DISK_GIB: u32 = 10;

/// Bounded execution and cleanup timeout limits (in seconds).
pub const MIN_JOB_TIMEOUT_SECONDS: u64 = 5;
pub const MAX_JOB_TIMEOUT_SECONDS: u64 = 900;
pub const DEFAULT_JOB_TIMEOUT_SECONDS: u64 = 300;

pub const MIN_CLEANUP_TIMEOUT_SECONDS: u64 = 10;
pub const MAX_CLEANUP_TIMEOUT_SECONDS: u64 = 120;
pub const DEFAULT_CLEANUP_TIMEOUT_SECONDS: u64 = 60;

/// Margin added to the Gateway's order deadline above Technician execution + cleanup budgets.
pub const ORDER_TIMEOUT_MARGIN_SECONDS: u64 = 60;

/// A one-use GitHub Actions encoded JIT runner configuration.
///
/// Memory is zeroized on drop and `Debug` always redacts the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct JitConfig(Zeroizing<String>);

impl fmt::Debug for JitConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JitConfig([REDACTED])")
    }
}

impl JitConfig {
    /// Validates and wraps a raw `encodedJITConfig` string.
    ///
    /// # Errors
    ///
    /// Returns an error when the value is empty, exceeds [`MAX_JIT_CONFIG_BYTES`], or contains
    /// control characters or whitespace (which would break line-based stdin handoff).
    pub fn try_new(value: String) -> Result<Self, &'static str> {
        let secret = Zeroizing::new(value);
        if !valid_jit_config(&secret) {
            return Err(
                "jit_config must be 1..=65536 printable non-whitespace ASCII bytes without control characters",
            );
        }
        Ok(Self(secret))
    }

    /// Exposes the secret value solely for sealed order serialization or private in-guest stdin
    /// handoff.
    #[must_use]
    pub fn expose(&self) -> &str {
        self.0.as_str()
    }
}

impl Serialize for JitConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.as_str())
    }
}

impl<'de> Deserialize<'de> for JitConfig {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

/// Whether `value` is a syntactically safe single-line encoded JIT configuration.
#[must_use]
pub fn valid_jit_config(value: &str) -> bool {
    (1..=MAX_JIT_CONFIG_BYTES).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
}

/// Whether `value` is a 64-character lowercase hexadecimal SHA-256 digest / Incus image fingerprint.
#[must_use]
pub fn valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether `name` is a valid disposable CI runner container name (`orbit-ci-...`).
#[must_use]
pub fn valid_container_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name.starts_with(CONTAINER_NAME_PREFIX)
        && name.len() > CONTAINER_NAME_PREFIX.len()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.ends_with('-')
}

/// Whether `id` is a safe run identifier suitable for Incus metadata and logs.
#[must_use]
pub fn valid_run_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// Whether `name` is a valid GitHub Actions runner name or Incus image alias.
#[must_use]
pub fn valid_runner_or_alias_name(name: &str) -> bool {
    (1..=63).contains(&name.len())
        && name
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

/// Resource bounds enforced on the disposable unprivileged Incus runner container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceLimits {
    /// CPU core limit (`1..=4`).
    pub cpu: u32,
    /// Memory limit in MiB (`512..=4096`).
    pub memory_mib: u32,
    /// Process count limit (`64..=1024`).
    pub processes: u32,
    /// Root disk size limit in GiB (`4..=20`).
    pub root_disk_gib: u32,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            cpu: DEFAULT_CPU,
            memory_mib: DEFAULT_MEMORY_MIB,
            processes: DEFAULT_PROCESSES,
            root_disk_gib: DEFAULT_ROOT_DISK_GIB,
        }
    }
}

impl ResourceLimits {
    /// Validates that every resource limit stays within its bounded range.
    ///
    /// # Errors
    ///
    /// Returns a static field description if any limit is out of bounds.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !(MIN_CPU..=MAX_CPU).contains(&self.cpu) {
            return Err("limits.cpu must be within 1..=4");
        }
        if !(MIN_MEMORY_MIB..=MAX_MEMORY_MIB).contains(&self.memory_mib) {
            return Err("limits.memory_mib must be within 512..=4096");
        }
        if !(MIN_PROCESSES..=MAX_PROCESSES).contains(&self.processes) {
            return Err("limits.processes must be within 64..=1024");
        }
        if !(MIN_ROOT_DISK_GIB..=MAX_ROOT_DISK_GIB).contains(&self.root_disk_gib) {
            return Err("limits.root_disk_gib must be within 4..=20");
        }
        Ok(())
    }
}

/// Sealed order payload for [`crate::action::CI_SCALESET_RUN`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    /// Unique identifier for this proof run, stamped into container identity metadata.
    pub run_id: String,
    /// Disposable container name (`orbit-ci-<id>`). Refused if a container with this name already exists.
    pub container_name: String,
    /// Ephemeral GitHub runner name registered for this job.
    pub runner_name: String,
    /// Local Incus image alias in the node's Instance project.
    pub image_alias: String,
    /// Required SHA-256 fingerprint the local image alias must resolve to.
    pub image_fingerprint: String,
    /// One-use GitHub Actions encoded JIT configuration, redacted in `Debug`.
    pub jit_config: JitConfig,
    /// Resource bounds for the disposable container.
    #[serde(default)]
    pub limits: ResourceLimits,
    /// Maximum seconds the runner process may execute before forced termination.
    pub timeout_seconds: u64,
    /// Maximum seconds reserved for verified container teardown.
    pub cleanup_timeout_seconds: u64,
}

impl RunRequest {
    /// Validates every field of the request before any Incus call.
    ///
    /// # Errors
    ///
    /// Returns a concise validation message describing the first invalid field.
    pub fn validate(&self) -> Result<(), &'static str> {
        if !valid_run_id(&self.run_id) {
            return Err("run_id must be 1..=64 ASCII letters, digits, '-' or '_'");
        }
        if !valid_container_name(&self.container_name) {
            return Err(
                "container_name must start with 'orbit-ci-' and use 1..=63 lowercase letters, digits or '-'",
            );
        }
        if !valid_runner_or_alias_name(&self.runner_name) {
            return Err("runner_name must be 1..=63 ASCII letters, digits, '-', '_' or '.'");
        }
        if !valid_runner_or_alias_name(&self.image_alias) {
            return Err("image_alias must be 1..=63 ASCII letters, digits, '-', '_' or '.'");
        }
        if !valid_sha256_hex(&self.image_fingerprint) {
            return Err("image_fingerprint must be a 64-character lowercase hex SHA-256 digest");
        }
        if !valid_jit_config(self.jit_config.expose()) {
            return Err("jit_config is invalid");
        }
        self.limits.validate()?;
        if !(MIN_JOB_TIMEOUT_SECONDS..=MAX_JOB_TIMEOUT_SECONDS).contains(&self.timeout_seconds) {
            return Err("timeout_seconds must be within 5..=900");
        }
        if !(MIN_CLEANUP_TIMEOUT_SECONDS..=MAX_CLEANUP_TIMEOUT_SECONDS)
            .contains(&self.cleanup_timeout_seconds)
        {
            return Err("cleanup_timeout_seconds must be within 10..=120");
        }
        Ok(())
    }

    /// Total Gateway order budget in seconds for this request.
    #[must_use]
    pub fn order_timeout_seconds(&self) -> u64 {
        self.timeout_seconds
            .saturating_add(self.cleanup_timeout_seconds)
            .saturating_add(ORDER_TIMEOUT_MARGIN_SECONDS)
    }
}

/// Secret-free receipt payload returned by the Technician for [`crate::action::CI_SCALESET_RUN`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunResult {
    /// Proof run ID that executed.
    pub run_id: String,
    /// Disposable container name that was created and cleaned up.
    pub container_name: String,
    /// Ephemeral GitHub runner name.
    pub runner_name: String,
    /// Local image alias verified prior to creation.
    pub image_alias: String,
    /// SHA-256 image fingerprint verified prior to creation.
    pub image_fingerprint: String,
    /// Exit code of the unprivileged runner process (`0` on normal completion).
    pub exit_code: i64,
    /// Whether the disposable container was verified absent after identity-checked cleanup.
    pub cleanup_verified: bool,
    /// Bounded, redacted tail of runner stdout/stderr diagnostics.
    pub output_tail: String,
}

/// How the Technician established verified absence of a disposable CI container on a failed or
/// cancelled [`crate::action::CI_SCALESET_RUN`] order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupDisposition {
    /// Refused or cancelled on a clear Technician before `instance_create` was ever called.
    NotCreated,
    /// Identity-checked teardown confirmed the container absent from Incus and cleared durable
    /// Technician intent state.
    RemovedAndAbsent,
}

/// Explicit, strictly non-secret Technician attestation that no disposable CI container for a
/// specific assignment remains on the node, carried in `ActionResult.output` on a failed or
/// cancelled `ci.scaleset_run` receipt.
///
/// The Hub NEVER infers container absence from an error code or error class alone; it clears
/// Technician quarantine only when a received receipt carries a valid [`CleanupEvidence`] whose
/// assignment fields match the dispatched order verbatim and `cleanup_verified == true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupEvidence {
    /// Proof run ID bound to this assignment.
    pub run_id: String,
    /// Disposable container name bound to this assignment (`orbit-ci-<id>`).
    pub container_name: String,
    /// Ephemeral GitHub runner name bound to this assignment.
    pub runner_name: String,
    /// Local image alias bound to this assignment.
    pub image_alias: String,
    /// SHA-256 image fingerprint bound to this assignment.
    pub image_fingerprint: String,
    /// Explicit attestation that the container is verified absent and durable intent is clear.
    pub cleanup_verified: bool,
    /// How absence was verified (`not_created` or `removed_and_absent`).
    pub disposition: CleanupDisposition,
}

impl CleanupEvidence {
    /// Returns `true` only when this evidence explicitly attests `cleanup_verified == true` and
    /// every identity field matches the dispatched assignment verbatim.
    #[must_use]
    pub fn matches_assignment(
        &self,
        run_id: &str,
        container_name: &str,
        runner_name: &str,
        image_alias: &str,
        image_fingerprint: &str,
    ) -> bool {
        self.cleanup_verified
            && self.run_id == run_id
            && self.container_name == container_name
            && self.runner_name == runner_name
            && self.image_alias == image_alias
            && self.image_fingerprint == image_fingerprint
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_evidence_binds_assignment_and_rejects_unknown_fields() {
        let fp = "a".repeat(64);
        let ev = CleanupEvidence {
            run_id: "proof-run-1".into(),
            container_name: "orbit-ci-proof1".into(),
            runner_name: "orbit-ci-runner-1".into(),
            image_alias: "orbit-ci-runner-2.339.0".into(),
            image_fingerprint: fp.clone(),
            cleanup_verified: true,
            disposition: CleanupDisposition::RemovedAndAbsent,
        };
        assert!(ev.matches_assignment(
            "proof-run-1",
            "orbit-ci-proof1",
            "orbit-ci-runner-1",
            "orbit-ci-runner-2.339.0",
            &fp,
        ));
        assert!(!ev.matches_assignment(
            "proof-run-other",
            "orbit-ci-proof1",
            "orbit-ci-runner-1",
            "orbit-ci-runner-2.339.0",
            &fp,
        ));
        assert!(!ev.matches_assignment(
            "proof-run-1",
            "orbit-ci-other",
            "orbit-ci-runner-1",
            "orbit-ci-runner-2.339.0",
            &fp,
        ));
        let mut unverified = ev.clone();
        unverified.cleanup_verified = false;
        assert!(!unverified.matches_assignment(
            "proof-run-1",
            "orbit-ci-proof1",
            "orbit-ci-runner-1",
            "orbit-ci-runner-2.339.0",
            &fp,
        ));

        let mut raw = serde_json::to_value(&ev).unwrap();
        raw["extra"] = serde_json::json!(true);
        assert!(serde_json::from_value::<CleanupEvidence>(raw).is_err());
    }

    fn sample_request() -> RunRequest {
        RunRequest {
            run_id: "proof-run-1".into(),
            container_name: "orbit-ci-proof1".into(),
            runner_name: "orbit-ci-runner-1".into(),
            image_alias: "orbit-ci-runner-2.339.0".into(),
            image_fingerprint: "a".repeat(64),
            jit_config: JitConfig::try_new("eyJzdWIiOiJzZWNyZXQtaml0In0=".into()).unwrap(),
            limits: ResourceLimits::default(),
            timeout_seconds: DEFAULT_JOB_TIMEOUT_SECONDS,
            cleanup_timeout_seconds: DEFAULT_CLEANUP_TIMEOUT_SECONDS,
        }
    }

    #[test]
    fn jit_config_never_appears_in_debug_and_rejects_control_chars() {
        let secret = "SUPER_SECRET_JIT_CONFIG_CANARY_987654321";
        let jit = JitConfig::try_new(secret.into()).unwrap();
        let debug = format!("{jit:?}");
        assert!(!debug.contains(secret), "{debug}");
        assert!(debug.contains("REDACTED"), "{debug}");

        let req = RunRequest {
            jit_config: jit,
            ..sample_request()
        };
        assert!(!format!("{req:?}").contains(secret));

        for bad in ["", "has space", "line\nbreak", "has\0nul", "tab\there"] {
            assert!(JitConfig::try_new(bad.into()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn run_request_validates_bounds_and_naming() {
        let valid = sample_request();
        assert!(valid.validate().is_ok());

        let mut bad_name = valid.clone();
        bad_name.container_name = "instance-1".into();
        assert!(bad_name.validate().is_err());

        let mut bad_fp = valid.clone();
        bad_fp.image_fingerprint = "not-a-sha256".into();
        assert!(bad_fp.validate().is_err());

        let mut bad_cpu = valid.clone();
        bad_cpu.limits.cpu = MAX_CPU + 1;
        assert!(bad_cpu.validate().is_err());

        let mut bad_mem = valid.clone();
        bad_mem.limits.memory_mib = MAX_MEMORY_MIB + 1;
        assert!(bad_mem.validate().is_err());

        let mut bad_timeout = valid;
        bad_timeout.timeout_seconds = MAX_JOB_TIMEOUT_SECONDS + 1;
        assert!(bad_timeout.validate().is_err());
    }
}
