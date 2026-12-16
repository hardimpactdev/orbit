//! Typed contract for the bounded opt-in GitHub Actions Scale Set single-job runner order
//! (`action::CI_SCALESET_RUN`).
//!
//! The Hub seals [`RunRequest`] (or [`RunAssignment`]) inside an [`crate::Order`] bound to the
//! selected Technician's X25519 seal key. [`JitConfig`] and [`ProtectedJitConfig`] never appear
//! in `Debug` output, logs, errors, receipts, argv, or Incus container configuration.

use std::fmt;
use std::time::Duration;

use serde::de::{self, MapAccess, Visitor};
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

/// Bounded runner stdout/stderr tail retained in receipts (16 KiB).
pub const MAX_OUTPUT_TAIL_BYTES: usize = 16 * 1024;

/// Error code emitted when a Technician receives a [`RunAssignment`] targeting another platform
/// (for example, `macos_native` delivered to a Linux Incus Technician or `linux_incus` delivered
/// to a native macOS Technician).
pub const TARGET_MISMATCH_CODE: &str = "ci.scaleset_target_mismatch";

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

    /// Borrows this validated secret as a non-serializable [`ProtectedJitConfig`] view.
    #[must_use]
    pub fn as_protected(&self) -> ProtectedJitConfig<'_> {
        ProtectedJitConfig(self.0.as_str())
    }
}

/// Protected borrowed view of a one-use GitHub Actions encoded JIT configuration.
///
/// Never exposes its value in [`fmt::Debug`], never implements [`fmt::Display`], and is not a
/// serializable wire type.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ProtectedJitConfig<'a>(&'a str);

impl fmt::Debug for ProtectedJitConfig<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProtectedJitConfig([REDACTED])")
    }
}

impl<'a> ProtectedJitConfig<'a> {
    /// Validates and borrows a single-line encoded JIT configuration.
    ///
    /// # Errors
    ///
    /// Returns an error if the value is empty, exceeds [`MAX_JIT_CONFIG_BYTES`], or contains
    /// whitespace or ASCII control characters (which would break single-line stdin handoff).
    pub fn try_new(value: &'a str) -> Result<Self, &'static str> {
        if !valid_jit_config(value) {
            return Err(
                "jit_config must be 1..=65536 printable non-whitespace ASCII bytes without control characters",
            );
        }
        Ok(Self(value))
    }

    /// Exposes the secret value solely for private stdin pipe handoff and output redaction.
    #[must_use]
    pub const fn expose(&self) -> &'a str {
        self.0
    }
}

/// Execution and verified-cleanup timeout budgets for a single Scale Set job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobTimeouts {
    /// Maximum runtime of the runner process before forced termination.
    pub run: Duration,
    /// Maximum time reserved for teardown and verified absence checks.
    pub cleanup: Duration,
}

impl JobTimeouts {
    /// Constructs timeout budgets from whole seconds.
    #[must_use]
    pub const fn from_seconds(timeout_seconds: u64, cleanup_timeout_seconds: u64) -> Self {
        Self {
            run: Duration::from_secs(timeout_seconds),
            cleanup: Duration::from_secs(cleanup_timeout_seconds),
        }
    }

    /// Total Gateway order budget in seconds (`run + cleanup + ORDER_TIMEOUT_MARGIN_SECONDS`).
    #[must_use]
    pub const fn order_timeout_seconds(&self) -> u64 {
        self.run
            .as_secs()
            .saturating_add(self.cleanup.as_secs())
            .saturating_add(ORDER_TIMEOUT_MARGIN_SECONDS)
    }
}

impl Default for JobTimeouts {
    fn default() -> Self {
        Self::from_seconds(DEFAULT_JOB_TIMEOUT_SECONDS, DEFAULT_CLEANUP_TIMEOUT_SECONDS)
    }
}

/// Admissible execution and cleanup timeout ranges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeoutBounds {
    pub min_run: Duration,
    pub max_run: Duration,
    pub min_cleanup: Duration,
    pub max_cleanup: Duration,
}

impl Default for TimeoutBounds {
    fn default() -> Self {
        Self {
            min_run: Duration::from_secs(MIN_JOB_TIMEOUT_SECONDS),
            max_run: Duration::from_secs(MAX_JOB_TIMEOUT_SECONDS),
            min_cleanup: Duration::from_secs(MIN_CLEANUP_TIMEOUT_SECONDS),
            max_cleanup: Duration::from_secs(MAX_CLEANUP_TIMEOUT_SECONDS),
        }
    }
}

impl TimeoutBounds {
    /// Validates `timeouts` against these bounds.
    ///
    /// # Errors
    ///
    /// Returns a concise static message when either timeout is zero or outside the allowed range.
    pub fn validate(&self, timeouts: JobTimeouts) -> Result<(), &'static str> {
        if timeouts.run.is_zero() || timeouts.run < self.min_run || timeouts.run > self.max_run {
            return Err("timeout_seconds is outside the allowed execution budget");
        }
        if timeouts.cleanup.is_zero()
            || timeouts.cleanup < self.min_cleanup
            || timeouts.cleanup > self.max_cleanup
        {
            return Err("cleanup_timeout_seconds is outside the allowed cleanup budget");
        }
        Ok(())
    }
}

/// Common borrowed platform-neutral projection of a [`crate::action::CI_SCALESET_RUN`] assignment.
///
/// Consumed by both Linux Incus and native macOS Technicians without duplicating wire types or
/// inventing Incus metadata for macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommonAssignment<'a> {
    /// Unique identifier for this CI run (`1..=64` ASCII `[A-Za-z0-9_-]`, starting alphanumeric).
    pub run_id: &'a str,
    /// Ephemeral GitHub Actions runner name (`1..=63` ASCII `[A-Za-z0-9_.-]`, starting alphanumeric).
    pub runner_name: &'a str,
    /// Protected one-use GitHub Actions encoded JIT configuration (redacted in `Debug`).
    pub jit_config: ProtectedJitConfig<'a>,
    /// Execution and verified-cleanup timeout budgets.
    pub timeouts: JobTimeouts,
}

impl CommonAssignment<'_> {
    /// Validates every common assignment field against `bounds`.
    ///
    /// # Errors
    ///
    /// Returns a concise validation message describing the first invalid field.
    pub fn validate(&self, bounds: &TimeoutBounds) -> Result<(), &'static str> {
        if !valid_run_id(self.run_id) {
            return Err("run_id must be 1..=64 ASCII letters, digits, '-' or '_'");
        }
        if !valid_runner_or_alias_name(self.runner_name) {
            return Err("runner_name must be 1..=63 ASCII letters, digits, '-', '_' or '.'");
        }
        if !valid_jit_config(self.jit_config.expose()) {
            return Err("jit_config is invalid");
        }
        bounds.validate(self.timeouts)
    }

    /// Validates every common assignment field against production [`TimeoutBounds::default`].
    ///
    /// # Errors
    ///
    /// Returns a concise validation message describing the first invalid field.
    pub fn validate_default(&self) -> Result<(), &'static str> {
        self.validate(&TimeoutBounds::default())
    }
}

/// Target Technician execution environment for [`crate::action::CI_SCALESET_RUN`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunTarget {
    /// Disposable unprivileged Linux Incus container (`orbit-ci` profile).
    LinuxIncus,
    /// Native headless Apple Silicon macOS runner (`ci-runner`, UID 503, fixed host-wide slots).
    MacosNative,
}

impl RunTarget {
    /// Wire tag string (`linux_incus` or `macos_native`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxIncus => "linux_incus",
            Self::MacosNative => "macos_native",
        }
    }
}

impl fmt::Display for RunTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MacosNativeTag;

impl Serialize for MacosNativeTag {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(RunTarget::MacosNative.as_str())
    }
}

impl<'de> Deserialize<'de> for MacosNativeTag {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match RunTarget::deserialize(deserializer)? {
            RunTarget::MacosNative => Ok(Self),
            RunTarget::LinuxIncus => Err(de::Error::custom(
                "expected target 'macos_native', found 'linux_incus'",
            )),
        }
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

/// Whether `name` is a valid GitHub Actions ephemeral runner name.
#[must_use]
pub fn valid_runner_name(name: &str) -> bool {
    valid_runner_or_alias_name(name)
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
    /// Borrows the common platform-neutral assignment fields from this Linux Incus request.
    #[must_use]
    pub fn common(&self) -> CommonAssignment<'_> {
        CommonAssignment {
            run_id: &self.run_id,
            runner_name: &self.runner_name,
            jit_config: self.jit_config.as_protected(),
            timeouts: JobTimeouts::from_seconds(self.timeout_seconds, self.cleanup_timeout_seconds),
        }
    }

    /// Validates every field of the request against production [`TimeoutBounds::default`] before
    /// any Incus call.
    ///
    /// # Errors
    ///
    /// Returns a concise validation message describing the first invalid field.
    pub fn validate(&self) -> Result<(), &'static str> {
        self.validate_with(&TimeoutBounds::default())
    }

    /// Validates every field of the request against `bounds` before any Incus call.
    ///
    /// # Errors
    ///
    /// Returns a concise validation message describing the first invalid field.
    pub fn validate_with(&self, bounds: &TimeoutBounds) -> Result<(), &'static str> {
        self.common().validate(bounds)?;
        if !valid_container_name(&self.container_name) {
            return Err(
                "container_name must start with 'orbit-ci-' and use 1..=63 lowercase letters, digits or '-'",
            );
        }
        if !valid_runner_or_alias_name(&self.image_alias) {
            return Err("image_alias must be 1..=63 ASCII letters, digits, '-', '_' or '.'");
        }
        if !valid_sha256_hex(&self.image_fingerprint) {
            return Err("image_fingerprint must be a 64-character lowercase hex SHA-256 digest");
        }
        self.limits.validate()?;
        Ok(())
    }

    /// Total Gateway order budget in seconds for this request.
    #[must_use]
    pub fn order_timeout_seconds(&self) -> u64 {
        self.common().timeouts.order_timeout_seconds()
    }
}

/// Sealed order payload for a native macOS [`crate::action::CI_SCALESET_RUN`] assignment.
///
/// Carries explicit `"target": "macos_native"` and ONLY the platform-neutral assignment fields —
/// never Linux Incus container, image, or cgroup limit metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacosRunRequest {
    /// Unique identifier for this CI run.
    pub run_id: String,
    /// Ephemeral GitHub runner name registered for this job.
    pub runner_name: String,
    /// One-use GitHub Actions encoded JIT configuration, redacted in `Debug`.
    pub jit_config: JitConfig,
    /// Maximum seconds the runner process may execute before forced termination.
    pub timeout_seconds: u64,
    /// Maximum seconds reserved for verified process-group and directory teardown.
    pub cleanup_timeout_seconds: u64,
}

impl MacosRunRequest {
    /// Borrows the common platform-neutral assignment fields from this native macOS request.
    #[must_use]
    pub fn common(&self) -> CommonAssignment<'_> {
        CommonAssignment {
            run_id: &self.run_id,
            runner_name: &self.runner_name,
            jit_config: self.jit_config.as_protected(),
            timeouts: JobTimeouts::from_seconds(self.timeout_seconds, self.cleanup_timeout_seconds),
        }
    }

    /// Validates every field against production [`TimeoutBounds::default`].
    ///
    /// # Errors
    ///
    /// Returns a concise validation message describing the first invalid field.
    pub fn validate(&self) -> Result<(), &'static str> {
        self.common().validate_default()
    }

    /// Validates every field against `bounds`.
    ///
    /// # Errors
    ///
    /// Returns a concise validation message describing the first invalid field.
    pub fn validate_with(&self, bounds: &TimeoutBounds) -> Result<(), &'static str> {
        self.common().validate(bounds)
    }

    /// Total Gateway order budget in seconds for this request.
    #[must_use]
    pub fn order_timeout_seconds(&self) -> u64 {
        self.common().timeouts.order_timeout_seconds()
    }
}

#[derive(Serialize)]
struct MacosRunRequestRef<'a> {
    target: MacosNativeTag,
    run_id: &'a str,
    runner_name: &'a str,
    jit_config: &'a JitConfig,
    timeout_seconds: u64,
    cleanup_timeout_seconds: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MacosRunRequestWire {
    #[expect(
        dead_code,
        reason = "validated as 'macos_native' during deserialization"
    )]
    target: MacosNativeTag,
    run_id: String,
    runner_name: String,
    jit_config: JitConfig,
    timeout_seconds: u64,
    cleanup_timeout_seconds: u64,
}

impl Serialize for MacosRunRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        MacosRunRequestRef {
            target: MacosNativeTag,
            run_id: &self.run_id,
            runner_name: &self.runner_name,
            jit_config: &self.jit_config,
            timeout_seconds: self.timeout_seconds,
            cleanup_timeout_seconds: self.cleanup_timeout_seconds,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for MacosRunRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = MacosRunRequestWire::deserialize(deserializer)?;
        Ok(Self {
            run_id: wire.run_id,
            runner_name: wire.runner_name,
            jit_config: wire.jit_config,
            timeout_seconds: wire.timeout_seconds,
            cleanup_timeout_seconds: wire.cleanup_timeout_seconds,
        })
    }
}

/// Shared wire assignment for [`crate::action::CI_SCALESET_RUN`] across Linux Incus and native
/// macOS Technicians.
///
/// - [`RunAssignment::LinuxIncus`] preserves the exact existing flat [`RunRequest`] wire format on
///   serialization and accepts both flat Linux payloads (no `target` field) and explicit
///   `"target": "linux_incus"` payloads on deserialization.
/// - [`RunAssignment::MacosNative`] requires explicit `"target": "macos_native"` and refuses any
///   Linux Incus metadata (`container_name`, `image_alias`, `image_fingerprint`, `limits`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunAssignment {
    /// Disposable unprivileged Linux Incus container assignment.
    LinuxIncus(RunRequest),
    /// Native headless Apple Silicon macOS assignment (zero Incus metadata).
    MacosNative(MacosRunRequest),
}

impl RunAssignment {
    /// Target Technician environment for this assignment.
    #[must_use]
    pub const fn target(&self) -> RunTarget {
        match self {
            Self::LinuxIncus(_) => RunTarget::LinuxIncus,
            Self::MacosNative(_) => RunTarget::MacosNative,
        }
    }

    /// Borrows the common platform-neutral assignment projection.
    #[must_use]
    pub fn common(&self) -> CommonAssignment<'_> {
        match self {
            Self::LinuxIncus(req) => req.common(),
            Self::MacosNative(req) => req.common(),
        }
    }

    /// Validates this assignment against production [`TimeoutBounds::default`].
    ///
    /// # Errors
    ///
    /// Returns a concise validation message describing the first invalid field.
    pub fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::LinuxIncus(req) => req.validate(),
            Self::MacosNative(req) => req.validate(),
        }
    }

    /// Validates this assignment against `bounds` (useful for offline injected-host tests).
    ///
    /// # Errors
    ///
    /// Returns a concise validation message describing the first invalid field.
    pub fn validate_with(&self, bounds: &TimeoutBounds) -> Result<(), &'static str> {
        match self {
            Self::LinuxIncus(req) => req.validate_with(bounds),
            Self::MacosNative(req) => req.validate_with(bounds),
        }
    }

    /// Total Gateway order budget in seconds for this assignment.
    #[must_use]
    pub fn order_timeout_seconds(&self) -> u64 {
        self.common().timeouts.order_timeout_seconds()
    }
}

impl Serialize for RunAssignment {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::LinuxIncus(req) => req.serialize(serializer),
            Self::MacosNative(req) => req.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RunAssignment {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        const FIELDS: &[&str] = &[
            "target",
            "run_id",
            "container_name",
            "runner_name",
            "image_alias",
            "image_fingerprint",
            "jit_config",
            "limits",
            "timeout_seconds",
            "cleanup_timeout_seconds",
        ];

        struct AssignmentVisitor;

        impl<'de> Visitor<'de> for AssignmentVisitor {
            type Value = RunAssignment;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a ci.scaleset_run assignment object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut target: Option<RunTarget> = None;
                let mut run_id: Option<String> = None;
                let mut container_name: Option<String> = None;
                let mut runner_name: Option<String> = None;
                let mut image_alias: Option<String> = None;
                let mut image_fingerprint: Option<String> = None;
                let mut jit_config: Option<JitConfig> = None;
                let mut limits: Option<ResourceLimits> = None;
                let mut timeout_seconds: Option<u64> = None;
                let mut cleanup_timeout_seconds: Option<u64> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "target" => {
                            if target.is_some() {
                                return Err(de::Error::duplicate_field("target"));
                            }
                            target = Some(map.next_value()?);
                        }
                        "run_id" => {
                            if run_id.is_some() {
                                return Err(de::Error::duplicate_field("run_id"));
                            }
                            run_id = Some(map.next_value()?);
                        }
                        "container_name" => {
                            if container_name.is_some() {
                                return Err(de::Error::duplicate_field("container_name"));
                            }
                            container_name = Some(map.next_value()?);
                        }
                        "runner_name" => {
                            if runner_name.is_some() {
                                return Err(de::Error::duplicate_field("runner_name"));
                            }
                            runner_name = Some(map.next_value()?);
                        }
                        "image_alias" => {
                            if image_alias.is_some() {
                                return Err(de::Error::duplicate_field("image_alias"));
                            }
                            image_alias = Some(map.next_value()?);
                        }
                        "image_fingerprint" => {
                            if image_fingerprint.is_some() {
                                return Err(de::Error::duplicate_field("image_fingerprint"));
                            }
                            image_fingerprint = Some(map.next_value()?);
                        }
                        "jit_config" => {
                            if jit_config.is_some() {
                                return Err(de::Error::duplicate_field("jit_config"));
                            }
                            jit_config = Some(map.next_value()?);
                        }
                        "limits" => {
                            if limits.is_some() {
                                return Err(de::Error::duplicate_field("limits"));
                            }
                            limits = Some(map.next_value()?);
                        }
                        "timeout_seconds" => {
                            if timeout_seconds.is_some() {
                                return Err(de::Error::duplicate_field("timeout_seconds"));
                            }
                            timeout_seconds = Some(map.next_value()?);
                        }
                        "cleanup_timeout_seconds" => {
                            if cleanup_timeout_seconds.is_some() {
                                return Err(de::Error::duplicate_field("cleanup_timeout_seconds"));
                            }
                            cleanup_timeout_seconds = Some(map.next_value()?);
                        }
                        other => return Err(de::Error::unknown_field(other, FIELDS)),
                    }
                }

                let run_id = run_id.ok_or_else(|| de::Error::missing_field("run_id"))?;
                let runner_name =
                    runner_name.ok_or_else(|| de::Error::missing_field("runner_name"))?;
                let jit_config =
                    jit_config.ok_or_else(|| de::Error::missing_field("jit_config"))?;
                let timeout_seconds =
                    timeout_seconds.ok_or_else(|| de::Error::missing_field("timeout_seconds"))?;
                let cleanup_timeout_seconds = cleanup_timeout_seconds
                    .ok_or_else(|| de::Error::missing_field("cleanup_timeout_seconds"))?;

                match target {
                    None | Some(RunTarget::LinuxIncus) => {
                        let container_name = container_name
                            .ok_or_else(|| de::Error::missing_field("container_name"))?;
                        let image_alias =
                            image_alias.ok_or_else(|| de::Error::missing_field("image_alias"))?;
                        let image_fingerprint = image_fingerprint
                            .ok_or_else(|| de::Error::missing_field("image_fingerprint"))?;
                        Ok(RunAssignment::LinuxIncus(RunRequest {
                            run_id,
                            container_name,
                            runner_name,
                            image_alias,
                            image_fingerprint,
                            jit_config,
                            limits: limits.unwrap_or_default(),
                            timeout_seconds,
                            cleanup_timeout_seconds,
                        }))
                    }
                    Some(RunTarget::MacosNative) => {
                        if container_name.is_some()
                            || image_alias.is_some()
                            || image_fingerprint.is_some()
                            || limits.is_some()
                        {
                            return Err(de::Error::custom(
                                "macos_native assignment must not include Linux Incus metadata",
                            ));
                        }
                        Ok(RunAssignment::MacosNative(MacosRunRequest {
                            run_id,
                            runner_name,
                            jit_config,
                            timeout_seconds,
                            cleanup_timeout_seconds,
                        }))
                    }
                }
            }
        }

        deserializer.deserialize_map(AssignmentVisitor)
    }
}

/// Common borrowed platform-neutral execution result fields shared across Linux Incus and native
/// macOS Technicians.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommonRunResult<'a> {
    pub target: RunTarget,
    pub run_id: &'a str,
    pub runner_name: &'a str,
    pub exit_code: i64,
    pub cleanup_verified: bool,
    pub output_tail: &'a str,
}

impl CommonRunResult<'_> {
    /// Returns `true` when `target`, `run_id`, and `runner_name` match the dispatched assignment.
    #[must_use]
    pub fn matches_identity(&self, target: RunTarget, run_id: &str, runner_name: &str) -> bool {
        self.target == target && self.run_id == run_id && self.runner_name == runner_name
    }
}

/// Common borrowed platform-neutral cleanup attestation fields shared across Linux Incus and
/// native macOS Technicians.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommonCleanupEvidence<'a> {
    pub target: RunTarget,
    pub run_id: &'a str,
    pub runner_name: &'a str,
    pub cleanup_verified: bool,
    pub disposition: CleanupDisposition,
}

impl CommonCleanupEvidence<'_> {
    /// Returns `true` only when `cleanup_verified == true` and `target`, `run_id`, and
    /// `runner_name` match the dispatched assignment verbatim.
    #[must_use]
    pub fn matches_assignment(&self, target: RunTarget, run_id: &str, runner_name: &str) -> bool {
        self.cleanup_verified
            && self.target == target
            && self.run_id == run_id
            && self.runner_name == runner_name
    }
}

/// Secret-free receipt payload returned by the Linux Incus Technician for
/// [`crate::action::CI_SCALESET_RUN`].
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

impl RunResult {
    /// Borrows the common platform-neutral execution result fields.
    #[must_use]
    pub fn common(&self) -> CommonRunResult<'_> {
        CommonRunResult {
            target: RunTarget::LinuxIncus,
            run_id: &self.run_id,
            runner_name: &self.runner_name,
            exit_code: self.exit_code,
            cleanup_verified: self.cleanup_verified,
            output_tail: &self.output_tail,
        }
    }
}

/// Secret-free receipt payload returned by a native macOS Technician for
/// [`crate::action::CI_SCALESET_RUN`].
///
/// Carries explicit `"target": "macos_native"` and never invents Linux Incus metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacosRunResult {
    /// Run ID that executed.
    pub run_id: String,
    /// Ephemeral GitHub runner name.
    pub runner_name: String,
    /// Host-wide slot label (`slot-0` or `slot-1`) that executed the job.
    pub slot: String,
    /// Exit code of the unprivileged runner process (`0` on normal completion).
    pub exit_code: i64,
    /// Whether process-group, pipe, and job-directory absence was verified after teardown.
    pub cleanup_verified: bool,
    /// Bounded, redacted tail of runner stdout/stderr diagnostics.
    pub output_tail: String,
}

impl MacosRunResult {
    /// Borrows the common platform-neutral execution result fields.
    #[must_use]
    pub fn common(&self) -> CommonRunResult<'_> {
        CommonRunResult {
            target: RunTarget::MacosNative,
            run_id: &self.run_id,
            runner_name: &self.runner_name,
            exit_code: self.exit_code,
            cleanup_verified: self.cleanup_verified,
            output_tail: &self.output_tail,
        }
    }
}

#[derive(Serialize)]
struct MacosRunResultRef<'a> {
    target: MacosNativeTag,
    run_id: &'a str,
    runner_name: &'a str,
    slot: &'a str,
    exit_code: i64,
    cleanup_verified: bool,
    output_tail: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MacosRunResultWire {
    #[expect(
        dead_code,
        reason = "validated as 'macos_native' during deserialization"
    )]
    target: MacosNativeTag,
    run_id: String,
    runner_name: String,
    slot: String,
    exit_code: i64,
    cleanup_verified: bool,
    output_tail: String,
}

impl Serialize for MacosRunResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        MacosRunResultRef {
            target: MacosNativeTag,
            run_id: &self.run_id,
            runner_name: &self.runner_name,
            slot: &self.slot,
            exit_code: self.exit_code,
            cleanup_verified: self.cleanup_verified,
            output_tail: &self.output_tail,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for MacosRunResult {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = MacosRunResultWire::deserialize(deserializer)?;
        Ok(Self {
            run_id: wire.run_id,
            runner_name: wire.runner_name,
            slot: wire.slot,
            exit_code: wire.exit_code,
            cleanup_verified: wire.cleanup_verified,
            output_tail: wire.output_tail,
        })
    }
}

/// Shared execution receipt payload for [`crate::action::CI_SCALESET_RUN`] across Linux Incus and
/// native macOS Technicians.
///
/// - [`RunOutcome::LinuxIncus`] serializes with the exact existing flat [`RunResult`] wire format
///   (no `target` field) and accepts both flat Linux JSON and explicit `"target": "linux_incus"`.
/// - [`RunOutcome::MacosNative`] requires explicit `"target": "macos_native"` and refuses any
///   Linux Incus metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunOutcome {
    LinuxIncus(RunResult),
    MacosNative(MacosRunResult),
}

impl RunOutcome {
    /// Target Technician environment that produced this receipt.
    #[must_use]
    pub const fn target(&self) -> RunTarget {
        match self {
            Self::LinuxIncus(_) => RunTarget::LinuxIncus,
            Self::MacosNative(_) => RunTarget::MacosNative,
        }
    }

    /// Borrows the common platform-neutral execution result fields.
    #[must_use]
    pub fn common(&self) -> CommonRunResult<'_> {
        match self {
            Self::LinuxIncus(res) => res.common(),
            Self::MacosNative(res) => res.common(),
        }
    }
}

impl Serialize for RunOutcome {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::LinuxIncus(res) => res.serialize(serializer),
            Self::MacosNative(res) => res.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RunOutcome {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        const FIELDS: &[&str] = &[
            "target",
            "run_id",
            "container_name",
            "runner_name",
            "image_alias",
            "image_fingerprint",
            "slot",
            "exit_code",
            "cleanup_verified",
            "output_tail",
        ];

        struct OutcomeVisitor;

        impl<'de> Visitor<'de> for OutcomeVisitor {
            type Value = RunOutcome;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a ci.scaleset_run result object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut target: Option<RunTarget> = None;
                let mut run_id: Option<String> = None;
                let mut container_name: Option<String> = None;
                let mut runner_name: Option<String> = None;
                let mut image_alias: Option<String> = None;
                let mut image_fingerprint: Option<String> = None;
                let mut slot: Option<String> = None;
                let mut exit_code: Option<i64> = None;
                let mut cleanup_verified: Option<bool> = None;
                let mut output_tail: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "target" => {
                            if target.is_some() {
                                return Err(de::Error::duplicate_field("target"));
                            }
                            target = Some(map.next_value()?);
                        }
                        "run_id" => {
                            if run_id.is_some() {
                                return Err(de::Error::duplicate_field("run_id"));
                            }
                            run_id = Some(map.next_value()?);
                        }
                        "container_name" => {
                            if container_name.is_some() {
                                return Err(de::Error::duplicate_field("container_name"));
                            }
                            container_name = Some(map.next_value()?);
                        }
                        "runner_name" => {
                            if runner_name.is_some() {
                                return Err(de::Error::duplicate_field("runner_name"));
                            }
                            runner_name = Some(map.next_value()?);
                        }
                        "image_alias" => {
                            if image_alias.is_some() {
                                return Err(de::Error::duplicate_field("image_alias"));
                            }
                            image_alias = Some(map.next_value()?);
                        }
                        "image_fingerprint" => {
                            if image_fingerprint.is_some() {
                                return Err(de::Error::duplicate_field("image_fingerprint"));
                            }
                            image_fingerprint = Some(map.next_value()?);
                        }
                        "slot" => {
                            if slot.is_some() {
                                return Err(de::Error::duplicate_field("slot"));
                            }
                            slot = Some(map.next_value()?);
                        }
                        "exit_code" => {
                            if exit_code.is_some() {
                                return Err(de::Error::duplicate_field("exit_code"));
                            }
                            exit_code = Some(map.next_value()?);
                        }
                        "cleanup_verified" => {
                            if cleanup_verified.is_some() {
                                return Err(de::Error::duplicate_field("cleanup_verified"));
                            }
                            cleanup_verified = Some(map.next_value()?);
                        }
                        "output_tail" => {
                            if output_tail.is_some() {
                                return Err(de::Error::duplicate_field("output_tail"));
                            }
                            output_tail = Some(map.next_value()?);
                        }
                        other => return Err(de::Error::unknown_field(other, FIELDS)),
                    }
                }

                let run_id = run_id.ok_or_else(|| de::Error::missing_field("run_id"))?;
                let runner_name =
                    runner_name.ok_or_else(|| de::Error::missing_field("runner_name"))?;
                let exit_code = exit_code.ok_or_else(|| de::Error::missing_field("exit_code"))?;
                let cleanup_verified =
                    cleanup_verified.ok_or_else(|| de::Error::missing_field("cleanup_verified"))?;
                let output_tail =
                    output_tail.ok_or_else(|| de::Error::missing_field("output_tail"))?;

                match target {
                    None | Some(RunTarget::LinuxIncus) => {
                        if slot.is_some() {
                            return Err(de::Error::custom(
                                "linux_incus result must not include macOS slot metadata",
                            ));
                        }
                        let container_name = container_name
                            .ok_or_else(|| de::Error::missing_field("container_name"))?;
                        let image_alias =
                            image_alias.ok_or_else(|| de::Error::missing_field("image_alias"))?;
                        let image_fingerprint = image_fingerprint
                            .ok_or_else(|| de::Error::missing_field("image_fingerprint"))?;
                        Ok(RunOutcome::LinuxIncus(RunResult {
                            run_id,
                            container_name,
                            runner_name,
                            image_alias,
                            image_fingerprint,
                            exit_code,
                            cleanup_verified,
                            output_tail,
                        }))
                    }
                    Some(RunTarget::MacosNative) => {
                        if container_name.is_some()
                            || image_alias.is_some()
                            || image_fingerprint.is_some()
                        {
                            return Err(de::Error::custom(
                                "macos_native result must not include Linux Incus metadata",
                            ));
                        }
                        let slot = slot.ok_or_else(|| de::Error::missing_field("slot"))?;
                        Ok(RunOutcome::MacosNative(MacosRunResult {
                            run_id,
                            runner_name,
                            slot,
                            exit_code,
                            cleanup_verified,
                            output_tail,
                        }))
                    }
                }
            }
        }

        deserializer.deserialize_map(OutcomeVisitor)
    }
}

/// How the Technician established verified absence of disposable CI runner resources (a Linux
/// Incus container, or native macOS slot processes/pipes/directories) on a failed or cancelled
/// [`crate::action::CI_SCALESET_RUN`] order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupDisposition {
    /// Refused or cancelled before any disposable container or host slot/job directory was
    /// created.
    NotCreated,
    /// Verified teardown confirmed the disposable container (Linux) or process group, pipes, and
    /// job directory (macOS) absent and cleared durable Technician intent state.
    RemovedAndAbsent,
}

/// Explicit, strictly non-secret Linux Incus Technician attestation that no disposable CI
/// container for a specific assignment remains on the node, carried in `ActionResult.output` on a
/// failed or cancelled `ci.scaleset_run` receipt.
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
    /// Borrows the common platform-neutral cleanup attestation fields.
    #[must_use]
    pub fn common(&self) -> CommonCleanupEvidence<'_> {
        CommonCleanupEvidence {
            target: RunTarget::LinuxIncus,
            run_id: &self.run_id,
            runner_name: &self.runner_name,
            cleanup_verified: self.cleanup_verified,
            disposition: self.disposition,
        }
    }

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
        self.common()
            .matches_assignment(RunTarget::LinuxIncus, run_id, runner_name)
            && self.container_name == container_name
            && self.image_alias == image_alias
            && self.image_fingerprint == image_fingerprint
    }
}

/// Explicit, strictly non-secret native macOS Technician attestation that no slot resources
/// (process group, open pipes, or job directory) for a specific assignment remain on the host.
///
/// Carries explicit `"target": "macos_native"` and never invents Linux Incus metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacosCleanupEvidence {
    /// Run ID bound to this assignment.
    pub run_id: String,
    /// Ephemeral GitHub runner name bound to this assignment.
    pub runner_name: String,
    /// Explicit attestation that all slot resources are verified absent and durable state is clear.
    pub cleanup_verified: bool,
    /// How absence was verified (`not_created` or `removed_and_absent`).
    pub disposition: CleanupDisposition,
}

impl MacosCleanupEvidence {
    /// Borrows the common platform-neutral cleanup attestation fields.
    #[must_use]
    pub fn common(&self) -> CommonCleanupEvidence<'_> {
        CommonCleanupEvidence {
            target: RunTarget::MacosNative,
            run_id: &self.run_id,
            runner_name: &self.runner_name,
            cleanup_verified: self.cleanup_verified,
            disposition: self.disposition,
        }
    }

    /// Returns `true` only when this evidence explicitly attests `cleanup_verified == true` and
    /// `run_id` and `runner_name` match the dispatched assignment verbatim.
    #[must_use]
    pub fn matches_assignment(&self, run_id: &str, runner_name: &str) -> bool {
        self.common()
            .matches_assignment(RunTarget::MacosNative, run_id, runner_name)
    }
}

#[derive(Serialize)]
struct MacosCleanupEvidenceRef<'a> {
    target: MacosNativeTag,
    run_id: &'a str,
    runner_name: &'a str,
    cleanup_verified: bool,
    disposition: CleanupDisposition,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MacosCleanupEvidenceWire {
    #[expect(
        dead_code,
        reason = "validated as 'macos_native' during deserialization"
    )]
    target: MacosNativeTag,
    run_id: String,
    runner_name: String,
    cleanup_verified: bool,
    disposition: CleanupDisposition,
}

impl Serialize for MacosCleanupEvidence {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        MacosCleanupEvidenceRef {
            target: MacosNativeTag,
            run_id: &self.run_id,
            runner_name: &self.runner_name,
            cleanup_verified: self.cleanup_verified,
            disposition: self.disposition,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for MacosCleanupEvidence {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = MacosCleanupEvidenceWire::deserialize(deserializer)?;
        Ok(Self {
            run_id: wire.run_id,
            runner_name: wire.runner_name,
            cleanup_verified: wire.cleanup_verified,
            disposition: wire.disposition,
        })
    }
}

/// Shared failed/cancelled cleanup attestation carried in `ActionResult.output` across Linux Incus
/// and native macOS Technicians.
///
/// - [`CleanupAttestation::LinuxIncus`] serializes with the exact existing flat
///   [`CleanupEvidence`] wire format (no `target` field) and accepts both flat Linux JSON and
///   explicit `"target": "linux_incus"`.
/// - [`CleanupAttestation::MacosNative`] requires explicit `"target": "macos_native"` and refuses
///   any Linux Incus metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupAttestation {
    LinuxIncus(CleanupEvidence),
    MacosNative(MacosCleanupEvidence),
}

impl CleanupAttestation {
    /// Target Technician environment that produced this cleanup attestation.
    #[must_use]
    pub const fn target(&self) -> RunTarget {
        match self {
            Self::LinuxIncus(_) => RunTarget::LinuxIncus,
            Self::MacosNative(_) => RunTarget::MacosNative,
        }
    }

    /// Borrows the common platform-neutral cleanup attestation fields.
    #[must_use]
    pub fn common(&self) -> CommonCleanupEvidence<'_> {
        match self {
            Self::LinuxIncus(ev) => ev.common(),
            Self::MacosNative(ev) => ev.common(),
        }
    }

    /// Returns `true` only when `cleanup_verified == true` and `target`, `run_id`, and
    /// `runner_name` match the dispatched assignment verbatim.
    #[must_use]
    pub fn matches_common(&self, target: RunTarget, run_id: &str, runner_name: &str) -> bool {
        self.common()
            .matches_assignment(target, run_id, runner_name)
    }
}

impl Serialize for CleanupAttestation {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::LinuxIncus(ev) => ev.serialize(serializer),
            Self::MacosNative(ev) => ev.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for CleanupAttestation {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        const FIELDS: &[&str] = &[
            "target",
            "run_id",
            "container_name",
            "runner_name",
            "image_alias",
            "image_fingerprint",
            "cleanup_verified",
            "disposition",
        ];

        struct CleanupVisitor;

        impl<'de> Visitor<'de> for CleanupVisitor {
            type Value = CleanupAttestation;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a ci.scaleset_run cleanup attestation object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut target: Option<RunTarget> = None;
                let mut run_id: Option<String> = None;
                let mut container_name: Option<String> = None;
                let mut runner_name: Option<String> = None;
                let mut image_alias: Option<String> = None;
                let mut image_fingerprint: Option<String> = None;
                let mut cleanup_verified: Option<bool> = None;
                let mut disposition: Option<CleanupDisposition> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "target" => {
                            if target.is_some() {
                                return Err(de::Error::duplicate_field("target"));
                            }
                            target = Some(map.next_value()?);
                        }
                        "run_id" => {
                            if run_id.is_some() {
                                return Err(de::Error::duplicate_field("run_id"));
                            }
                            run_id = Some(map.next_value()?);
                        }
                        "container_name" => {
                            if container_name.is_some() {
                                return Err(de::Error::duplicate_field("container_name"));
                            }
                            container_name = Some(map.next_value()?);
                        }
                        "runner_name" => {
                            if runner_name.is_some() {
                                return Err(de::Error::duplicate_field("runner_name"));
                            }
                            runner_name = Some(map.next_value()?);
                        }
                        "image_alias" => {
                            if image_alias.is_some() {
                                return Err(de::Error::duplicate_field("image_alias"));
                            }
                            image_alias = Some(map.next_value()?);
                        }
                        "image_fingerprint" => {
                            if image_fingerprint.is_some() {
                                return Err(de::Error::duplicate_field("image_fingerprint"));
                            }
                            image_fingerprint = Some(map.next_value()?);
                        }
                        "cleanup_verified" => {
                            if cleanup_verified.is_some() {
                                return Err(de::Error::duplicate_field("cleanup_verified"));
                            }
                            cleanup_verified = Some(map.next_value()?);
                        }
                        "disposition" => {
                            if disposition.is_some() {
                                return Err(de::Error::duplicate_field("disposition"));
                            }
                            disposition = Some(map.next_value()?);
                        }
                        other => return Err(de::Error::unknown_field(other, FIELDS)),
                    }
                }

                let run_id = run_id.ok_or_else(|| de::Error::missing_field("run_id"))?;
                let runner_name =
                    runner_name.ok_or_else(|| de::Error::missing_field("runner_name"))?;
                let cleanup_verified =
                    cleanup_verified.ok_or_else(|| de::Error::missing_field("cleanup_verified"))?;
                let disposition =
                    disposition.ok_or_else(|| de::Error::missing_field("disposition"))?;

                match target {
                    None | Some(RunTarget::LinuxIncus) => {
                        let container_name = container_name
                            .ok_or_else(|| de::Error::missing_field("container_name"))?;
                        let image_alias =
                            image_alias.ok_or_else(|| de::Error::missing_field("image_alias"))?;
                        let image_fingerprint = image_fingerprint
                            .ok_or_else(|| de::Error::missing_field("image_fingerprint"))?;
                        Ok(CleanupAttestation::LinuxIncus(CleanupEvidence {
                            run_id,
                            container_name,
                            runner_name,
                            image_alias,
                            image_fingerprint,
                            cleanup_verified,
                            disposition,
                        }))
                    }
                    Some(RunTarget::MacosNative) => {
                        if container_name.is_some()
                            || image_alias.is_some()
                            || image_fingerprint.is_some()
                        {
                            return Err(de::Error::custom(
                                "macos_native cleanup attestation must not include Linux Incus metadata",
                            ));
                        }
                        Ok(CleanupAttestation::MacosNative(MacosCleanupEvidence {
                            run_id,
                            runner_name,
                            cleanup_verified,
                            disposition,
                        }))
                    }
                }
            }
        }

        deserializer.deserialize_map(CleanupVisitor)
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

    fn sample_macos_request() -> MacosRunRequest {
        MacosRunRequest {
            run_id: "mac-run-1".into(),
            runner_name: "orbit-ci-mac-1".into(),
            jit_config: JitConfig::try_new("eyJzdWIiOiJtYWMtc2VjcmV0LWppdCJ9".into()).unwrap(),
            timeout_seconds: DEFAULT_JOB_TIMEOUT_SECONDS,
            cleanup_timeout_seconds: DEFAULT_CLEANUP_TIMEOUT_SECONDS,
        }
    }

    #[test]
    fn linux_wire_format_is_preserved_without_target_field() {
        let req = sample_request();
        let req_json = serde_json::to_value(&req).unwrap();
        let assigned_json = serde_json::to_value(RunAssignment::LinuxIncus(req.clone())).unwrap();
        assert_eq!(req_json, assigned_json);
        assert!(assigned_json.get("target").is_none());

        // Flat Linux JSON deserializes as LinuxIncus; explicit target also deserializes.
        assert_eq!(
            serde_json::from_value::<RunAssignment>(req_json.clone()).unwrap(),
            RunAssignment::LinuxIncus(req.clone())
        );
        let mut tagged = req_json;
        tagged["target"] = serde_json::json!("linux_incus");
        assert_eq!(
            serde_json::from_value::<RunAssignment>(tagged).unwrap(),
            RunAssignment::LinuxIncus(req.clone())
        );

        let res = RunResult {
            run_id: req.run_id.clone(),
            container_name: req.container_name.clone(),
            runner_name: req.runner_name.clone(),
            image_alias: req.image_alias.clone(),
            image_fingerprint: req.image_fingerprint.clone(),
            exit_code: 0,
            cleanup_verified: true,
            output_tail: "ok".into(),
        };
        let res_json = serde_json::to_value(&res).unwrap();
        let outcome_json = serde_json::to_value(RunOutcome::LinuxIncus(res.clone())).unwrap();
        assert_eq!(res_json, outcome_json);
        assert!(outcome_json.get("target").is_none());
        assert_eq!(
            serde_json::from_value::<RunOutcome>(res_json).unwrap(),
            RunOutcome::LinuxIncus(res)
        );

        let ev = CleanupEvidence {
            run_id: req.run_id,
            container_name: req.container_name,
            runner_name: req.runner_name,
            image_alias: req.image_alias,
            image_fingerprint: req.image_fingerprint,
            cleanup_verified: true,
            disposition: CleanupDisposition::RemovedAndAbsent,
        };
        let ev_json = serde_json::to_value(&ev).unwrap();
        let att_json = serde_json::to_value(CleanupAttestation::LinuxIncus(ev.clone())).unwrap();
        assert_eq!(ev_json, att_json);
        assert!(att_json.get("target").is_none());
        assert_eq!(
            serde_json::from_value::<CleanupAttestation>(ev_json).unwrap(),
            CleanupAttestation::LinuxIncus(ev)
        );
    }

    #[test]
    fn macos_assignment_and_results_omit_incus_metadata_and_reject_mixing() {
        let secret = "MACOS_SECRET_JIT_CANARY_112233";
        let mac = MacosRunRequest {
            jit_config: JitConfig::try_new(secret.into()).unwrap(),
            ..sample_macos_request()
        };
        assert!(mac.validate().is_ok());

        // Common borrowed projection redacts JIT in Debug and shares validated fields.
        let assignment = RunAssignment::MacosNative(mac.clone());
        let common = assignment.common();
        assert_eq!(common.run_id, "mac-run-1");
        assert_eq!(common.runner_name, "orbit-ci-mac-1");
        assert_eq!(
            common.timeouts,
            JobTimeouts::from_seconds(DEFAULT_JOB_TIMEOUT_SECONDS, DEFAULT_CLEANUP_TIMEOUT_SECONDS)
        );
        assert!(!format!("{common:?}").contains(secret));
        assert!(!format!("{assignment:?}").contains(secret));
        assert!(!format!("{:?}", common.jit_config).contains(secret));
        assert!(common.validate_default().is_ok());

        let json = serde_json::to_value(&assignment).unwrap();
        assert_eq!(json["target"], "macos_native");
        for forbidden in [
            "container_name",
            "image_alias",
            "image_fingerprint",
            "limits",
        ] {
            assert!(json.get(forbidden).is_none(), "unexpected {forbidden}");
        }
        assert_eq!(
            serde_json::from_value::<RunAssignment>(json.clone()).unwrap(),
            assignment
        );

        // Inventing any Incus metadata on macos_native must fail deserialization.
        for (key, value) in [
            ("container_name", serde_json::json!("orbit-ci-fake")),
            ("image_alias", serde_json::json!("orbit-ci-runner")),
            ("image_fingerprint", serde_json::json!("a".repeat(64))),
            ("limits", serde_json::json!(ResourceLimits::default())),
            ("unknown_extra", serde_json::json!(1)),
        ] {
            let mut polluted = json.clone();
            polluted[key] = value;
            assert!(
                serde_json::from_value::<RunAssignment>(polluted.clone()).is_err(),
                "macos_native must reject {key}"
            );
            assert!(
                serde_json::from_value::<MacosRunRequest>(polluted).is_err(),
                "MacosRunRequest must reject {key}"
            );
        }

        // Missing target without Linux Incus fields cannot sneak through as macos_native.
        let mut untagged = json.clone();
        untagged.as_object_mut().unwrap().remove("target");
        assert!(serde_json::from_value::<RunAssignment>(untagged).is_err());

        // Unknown or null target is rejected.
        for bad_target in [serde_json::json!("windows"), serde_json::Value::Null] {
            let mut bad = json.clone();
            bad["target"] = bad_target;
            assert!(serde_json::from_value::<RunAssignment>(bad).is_err());
        }

        // Shared MacosRunResult and MacosCleanupEvidence reject Incus fields and project cleanly.
        let mac_res = MacosRunResult {
            run_id: "mac-run-1".into(),
            runner_name: "orbit-ci-mac-1".into(),
            slot: "slot-0".into(),
            exit_code: 0,
            cleanup_verified: true,
            output_tail: "done".into(),
        };
        let res_val = serde_json::to_value(RunOutcome::MacosNative(mac_res.clone())).unwrap();
        assert_eq!(res_val["target"], "macos_native");
        assert!(res_val.get("container_name").is_none());
        let decoded_res: RunOutcome = serde_json::from_value(res_val.clone()).unwrap();
        assert_eq!(decoded_res, RunOutcome::MacosNative(mac_res));
        assert!(decoded_res.common().matches_identity(
            RunTarget::MacosNative,
            "mac-run-1",
            "orbit-ci-mac-1"
        ));
        let mut bad_res = res_val;
        bad_res["container_name"] = serde_json::json!("orbit-ci-x");
        assert!(serde_json::from_value::<RunOutcome>(bad_res).is_err());

        let mac_ev = MacosCleanupEvidence {
            run_id: "mac-run-1".into(),
            runner_name: "orbit-ci-mac-1".into(),
            cleanup_verified: true,
            disposition: CleanupDisposition::RemovedAndAbsent,
        };
        let ev_val = serde_json::to_value(CleanupAttestation::MacosNative(mac_ev.clone())).unwrap();
        assert_eq!(ev_val["target"], "macos_native");
        assert!(ev_val.get("container_name").is_none());
        let decoded_ev: CleanupAttestation = serde_json::from_value(ev_val.clone()).unwrap();
        assert_eq!(decoded_ev, CleanupAttestation::MacosNative(mac_ev));
        assert!(decoded_ev.matches_common(RunTarget::MacosNative, "mac-run-1", "orbit-ci-mac-1"));
        assert!(!decoded_ev.matches_common(RunTarget::LinuxIncus, "mac-run-1", "orbit-ci-mac-1"));
        let mut bad_ev = ev_val;
        bad_ev["image_alias"] = serde_json::json!("orbit-ci-runner");
        assert!(serde_json::from_value::<CleanupAttestation>(bad_ev).is_err());
    }
}
