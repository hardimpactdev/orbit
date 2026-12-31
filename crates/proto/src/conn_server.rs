//! Dynamic Conn Server ("Conn Server") pin and identity shared by the Orbit Hub and agents.
//!
//! The Hub delivers a [`ConnServerPin`] on `node.converge` (and `role.add`) containing a canonical
//! [`ConnServerIdentity`] (`commit`, `sha256`, `bytes`) and an ephemeral presigned HTTPS `url`.
//! The agent persists only [`ConnServerIdentity`] to `<state>/conn-server.json` once the Conn Server is
//! verified and published under `/opt/<prefix>-runtime/conn-server/<commit>`, excludes the
//! ephemeral `url` from plan digests and logs, and reports [`ConnServerIdentity::digest`] in
//! [`crate::state::NodeState::conn_server`].

use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Maximum accepted Conn Server archive size (512 MiB).
pub const MAX_CONN_SERVER_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum accepted Conn Server download URL length in bytes (generous for presigned S3 URLs).
pub const MAX_CONN_SERVER_URL_BYTES: usize = 4096;

/// Whether `commit` is a 40-character lowercase ASCII hexadecimal Git commit SHA.
#[must_use]
pub fn is_valid_commit(commit: &str) -> bool {
    commit.len() == 40
        && commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `sha256` is a 64-character lowercase ASCII hexadecimal SHA-256 digest.
#[must_use]
pub fn is_valid_sha256(sha256: &str) -> bool {
    sha256.len() == 64
        && sha256
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates a Conn Server download URL: strictly ASCII `https://` with a non-empty, non-loopback,
/// non-link-local, non-unspecified host, no embedded credentials (`user:pass@`), no ASCII control
/// characters, whitespace, quotes, or backslashes, and within [`MAX_CONN_SERVER_URL_BYTES`].
///
/// # Errors
///
/// Returns a static error message (never echoing the URL) when validation fails.
pub fn validate_url(url: &str) -> Result<(), &'static str> {
    if url.is_empty() || url.len() > MAX_CONN_SERVER_URL_BYTES {
        return Err("conn_server.url must be a non-empty HTTPS URL within the length limit");
    }
    if url
        .bytes()
        .any(|b| !b.is_ascii() || b <= b' ' || b == 0x7f || b == b'"' || b == b'\\')
    {
        return Err("conn_server.url contains invalid characters");
    }
    let Some(rest) = url.strip_prefix("https://") else {
        return Err("conn_server.url must use the https scheme");
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err("conn_server.url must have a host without embedded credentials");
    }
    let (host, bracketed) = if let Some(inner) = authority.strip_prefix('[') {
        let Some((ipv6, after)) = inner.split_once(']') else {
            return Err("conn_server.url has an invalid bracketed host");
        };
        if ipv6.is_empty()
            || (!after.is_empty()
                && !after.strip_prefix(':').is_some_and(|port| {
                    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
                }))
        {
            return Err("conn_server.url has an invalid host or port");
        }
        (ipv6, true)
    } else if let Some((host, port)) = authority.split_once(':') {
        if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err("conn_server.url has an invalid port");
        }
        (host, false)
    } else {
        (authority, false)
    };
    if host.is_empty() {
        return Err("conn_server.url must specify a host");
    }
    validate_host(host, bracketed)?;
    Ok(())
}

fn validate_host(host: &str, bracketed: bool) -> Result<(), &'static str> {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    if normalized.is_empty() || normalized == "localhost" || normalized.ends_with(".localhost") {
        return Err("conn_server.url host is not allowed");
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err("conn_server.url host is not allowed");
        }
        return Ok(());
    }
    if bracketed {
        return Err("conn_server.url has an invalid IPv6 literal");
    }
    // Reject non-canonical numeric IPv4 forms (e.g. `127.1`, `0177.0.0.1`, `0x7f000001`,
    // `2130706433`) where the final label starts with a digit; valid DNS TLDs start with a letter.
    let last_label = normalized.rsplit('.').next().unwrap_or("");
    if last_label.starts_with(|c: char| c.is_ascii_digit()) {
        return Err("conn_server.url host is not allowed");
    }
    Ok(())
}

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_link_local() || v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_link_local() || v4.is_unspecified())
        }
    }
}

/// Strips query strings, fragments, and any embedded credentials from `url` for safe logging.
#[must_use]
pub fn redact_url(url: &str) -> String {
    let without_query = url.split(['?', '#']).next().unwrap_or("");
    let Some((scheme, rest)) = without_query.split_once("://") else {
        return "[REDACTED]".to_owned();
    };
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let redacted = format!("{scheme}://{host}{path}");
    if without_query.len() < url.len() {
        format!("{redacted}?[REDACTED]")
    } else {
        redacted
    }
}

/// The content-addressed identity of a Conn Server release (persisted to `<state>/conn-server.json` and
/// hashed into [`crate::state::NodeState::conn_server`]). Contains no ephemeral download URL or secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnServerIdentity {
    /// 40-character lowercase hex Git commit SHA of the Conn Server build.
    pub commit: String,
    /// 64-character lowercase hex SHA-256 of the Conn Server `.tar.gz` archive.
    pub sha256: String,
    /// Exact byte length of the Conn Server `.tar.gz` archive.
    pub bytes: u64,
}

impl ConnServerIdentity {
    /// Validates `commit`, `sha256`, and `bytes`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable validation message naming the failing field.
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_commit(&self.commit) {
            return Err("conn_server.commit must be a 40-character lowercase hex SHA".into());
        }
        if !is_valid_sha256(&self.sha256) {
            return Err("conn_server.sha256 must be a 64-character lowercase hex SHA-256".into());
        }
        if self.bytes == 0 || self.bytes > MAX_CONN_SERVER_BYTES {
            return Err(format!(
                "conn_server.bytes must be between 1 and {MAX_CONN_SERVER_BYTES}"
            ));
        }
        Ok(())
    }

    /// Canonical SHA-256 hex digest of this identity (`v1:{commit}:{sha256}:{bytes}`), reported in
    /// [`crate::state::NodeState::conn_server`] for drift detection.
    #[must_use]
    pub fn digest(&self) -> String {
        let canonical = format!("v1:{}:{}:{}", self.commit, self.sha256, self.bytes);
        Sha256::digest(canonical.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }
}

/// Wire payload delivered from the Hub to an agent on `node.converge` / `role.add`:
/// a [`ConnServerIdentity`] paired with an ephemeral presigned HTTPS download `url`.
///
/// The `url` is never persisted to disk, never hashed into plan digests, and always redacted in
/// [`fmt::Debug`].
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnServerPin {
    #[serde(flatten)]
    pub identity: ConnServerIdentity,
    /// Ephemeral HTTPS download URL (e.g. presigned S3 GET URL).
    pub url: String,
}

impl fmt::Debug for ConnServerPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnServerPin")
            .field("identity", &self.identity)
            .field("url", &redact_url(&self.url))
            .finish()
    }
}

impl ConnServerPin {
    /// Validates both [`Self::identity`] and [`Self::url`].
    ///
    /// # Errors
    ///
    /// Returns a human-readable validation message without echoing the URL.
    pub fn validate(&self) -> Result<(), String> {
        self.identity.validate()?;
        validate_url(&self.url).map_err(str::to_owned)?;
        Ok(())
    }
}

/// What an Orbit Agent observed about its host Conn Server and the Conn Servers of its running Instances, reported in
/// [`crate::state::NodeState::conn_server_observation`]. Carries release IDs and states only: never a download URL, a
/// session token or an error message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnServerObservation {
    /// Last host registration problem, independent of the installed release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<HostConnServerProblem>,
    /// Independent Linux service. Absent on older agents and nodes without the service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostConnServerObservation>,
    /// Local provider work still needs a node order, even on a host without roles.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provider_cli_pending: bool,
    /// The state of the host install under `<runtime_root>/conn-server`.
    pub install: ConnServerInstall,
    /// The release ID `<runtime_root>/conn-server/current` names when that release is complete: the archive SHA-256
    /// of a pinned release, or the semver or commit ID of an embedded or earlier-layout one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    /// The last Conn Server reconciliation outcome of each running development Instance's Conn Server, by Instance ID.
    /// An Instance the Orbit Agent has not reconciled since it started, or that stopped, has no entry.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub instances: BTreeMap<u64, InstanceConnServer>,
}

/// Safe to report to the Hub. Never include discovery output or session details.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostConnServerProblem {
    PermissionDenied,
    Missing,
    Unavailable,
    #[serde(other)]
    Unknown,
}

/// An unreadable service reports Unknown. A confirmed absence omits the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConnServerObservation {
    /// Release containing the running executable, independent of the Instance runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    /// The serving process answered for the configured environment.
    #[serde(default)]
    pub healthy: bool,
    #[serde(default)]
    pub outcome: HostConnServerOutcome,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostConnServerOutcome {
    Ready,
    Deferred,
    Failed,
    Inactive,
    /// A running archive release lost its marker or part of its installation.
    Unverified,
    #[default]
    #[serde(other)]
    Unknown,
}

/// The state of the Instance runtime Conn Server install.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnServerInstall {
    /// No Conn Server is installed: `<runtime_root>/conn-server/current` does not exist.
    Missing,
    /// `current` exists but is not a link to a complete release folder.
    Corrupt,
    /// A complete release is active, but it is not the verified release persisted in `<state>/conn-server.json` (or
    /// none is persisted).
    Mismatched,
    /// The verified persisted release is installed, complete and active.
    Current,
    /// The install could not be read (for example a permission or I/O error).
    Unavailable,
    /// A state this build does not know, from a newer Orbit Agent.
    #[serde(other)]
    Unknown,
}

/// The last Conn Server reconciliation outcome of one running Instance's Conn Server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceConnServer {
    pub state: InstanceConnServerState,
    /// The host release ID the reconciliation compared the Conn Server against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
}

/// How one running Instance's Conn Server stands against the host's active Conn Server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceConnServerState {
    /// Runs the host's active Conn Server (already, or after an idle restart).
    Current,
    /// Runs an older Conn Server; the restart waits for its active turns to finish.
    DeferredBusy,
    /// Runs an older Conn Server; the active-turn probe failed, so the restart waits (fail-closed).
    DeferredProbeFailed,
    /// Reconciling it failed (for example the idle restart or its health check failed).
    Failed,
    /// A state this build does not know, from a newer Orbit Agent.
    #[serde(other)]
    Unknown,
}

impl InstanceConnServerState {
    /// Whether the Conn Server still waits for a restart onto the host's active Conn Server.
    #[must_use]
    pub fn is_deferred(self) -> bool {
        matches!(self, Self::DeferredBusy | Self::DeferredProbeFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_conn_server_rollout_optional_and_mixed_reports() {
        use serde_json::json;
        let old = json!({"install":"missing"});
        let mut report: ConnServerObservation = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(report.host, None);
        assert_eq!(serde_json::to_value(&report).unwrap(), old);
        report.active = Some("a".repeat(64));
        report.install = ConnServerInstall::Current;
        report.instances.insert(
            7,
            InstanceConnServer {
                state: InstanceConnServerState::Current,
                target: report.active.clone(),
            },
        );
        report.host = Some(HostConnServerObservation {
            active: Some("0.7.7".into()),
            healthy: true,
            outcome: HostConnServerOutcome::Deferred,
        });
        let wire = serde_json::to_value(&report).unwrap();
        assert_eq!(
            serde_json::from_value::<ConnServerObservation>(wire.clone()).unwrap(),
            report
        );
        assert_eq!(wire["host"].as_object().unwrap().len(), 3);
        report.host.as_mut().unwrap().outcome = HostConnServerOutcome::Unverified;
        assert_eq!(
            serde_json::from_slice::<ConnServerObservation>(&serde_json::to_vec(&report).unwrap())
                .unwrap(),
            report
        );
        for unknown in [json!({}), json!({"outcome":"future"})] {
            let host: HostConnServerObservation = serde_json::from_value(unknown).unwrap();
            assert_eq!(host.outcome, HostConnServerOutcome::Unknown);
            assert!(!host.healthy);
        }
    }

    fn valid_identity() -> ConnServerIdentity {
        ConnServerIdentity {
            commit: "a".repeat(40),
            sha256: "b".repeat(64),
            bytes: 12_345_678,
        }
    }

    #[test]
    fn identity_validation_enforces_commit_sha256_and_byte_bounds() {
        assert_eq!(valid_identity().validate(), Ok(()));

        for bad_commit in [
            "",
            "a".repeat(39).as_str(),
            "a".repeat(41).as_str(),
            &"A".repeat(40),
            &format!("{}g", "a".repeat(39)),
        ] {
            let mut id = valid_identity();
            id.commit = bad_commit.to_owned();
            assert!(id.validate().is_err(), "commit={bad_commit:?}");
        }

        for bad_sha in [
            "",
            "b".repeat(63).as_str(),
            "b".repeat(65).as_str(),
            &"B".repeat(64),
            &format!("{}z", "b".repeat(63)),
        ] {
            let mut id = valid_identity();
            id.sha256 = bad_sha.to_owned();
            assert!(id.validate().is_err(), "sha256={bad_sha:?}");
        }

        for bad_bytes in [0, MAX_CONN_SERVER_BYTES + 1] {
            let mut id = valid_identity();
            id.bytes = bad_bytes;
            assert!(id.validate().is_err(), "bytes={bad_bytes}");
        }

        let mut max_ok = valid_identity();
        max_ok.bytes = MAX_CONN_SERVER_BYTES;
        assert_eq!(max_ok.validate(), Ok(()));
    }

    #[test]
    fn identity_digest_is_deterministic_and_sensitive_to_every_field() {
        let base = valid_identity();
        let d1 = base.digest();
        assert_eq!(d1.len(), 64);
        assert_eq!(d1, base.digest());

        let expected: String =
            Sha256::digest(format!("v1:{}:{}:{}", base.commit, base.sha256, base.bytes).as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
        assert_eq!(d1, expected);

        let mut diff_commit = base.clone();
        diff_commit.commit = "c".repeat(40);
        assert_ne!(d1, diff_commit.digest());

        let mut diff_sha = base.clone();
        diff_sha.sha256 = "d".repeat(64);
        assert_ne!(d1, diff_sha.digest());

        let mut diff_bytes = base.clone();
        diff_bytes.bytes += 1;
        assert_ne!(d1, diff_bytes.digest());
    }

    #[test]
    fn pin_serializes_flat_validates_https_url_and_redacts_debug() {
        let pin = ConnServerPin {
            identity: valid_identity(),
            url: "https://s3.example.test/builds/conn-server.tar.gz?X-Amz-Signature=supersecret"
                .into(),
        };
        assert_eq!(pin.validate(), Ok(()));

        let json = serde_json::to_value(&pin).unwrap();
        assert_eq!(json["commit"], pin.identity.commit);
        assert_eq!(json["sha256"], pin.identity.sha256);
        assert_eq!(json["bytes"], pin.identity.bytes);
        assert_eq!(json["url"], pin.url);
        let roundtrip: ConnServerPin = serde_json::from_value(json).unwrap();
        assert_eq!(roundtrip, pin);

        let dbg = format!("{pin:?}");
        assert!(!dbg.contains("supersecret"), "{dbg}");
        assert!(dbg.contains("https://s3.example.test/builds/conn-server.tar.gz?[REDACTED]"));

        for bad_url in [
            "",
            "http://s3.example.test/a.tar.gz",
            "file:///tmp/a.tar.gz",
            "https:///no-host.tar.gz",
            "https://user:pass@s3.example.test/a.tar.gz",
            "https://s3.example.test/has space.tar.gz",
            "https://s3.example.test/has\nnewline.tar.gz",
            "https://s3.example.test/caf\u{00e9}.tar.gz",
            "https://localhost/conn-server.tar.gz",
            "https://LOCALHOST./conn-server.tar.gz",
            "https://sub.localhost/conn-server.tar.gz",
            "https://127.0.0.1/conn-server.tar.gz",
            "https://127.0.0.2:8443/conn-server.tar.gz",
            "https://127.1/conn-server.tar.gz",
            "https://0177.0.0.1/conn-server.tar.gz",
            "https://2130706433/conn-server.tar.gz",
            "https://0x7f000001/conn-server.tar.gz",
            "https://0.0.0.0/conn-server.tar.gz",
            "https://169.254.169.254/latest/meta-data",
            "https://[::1]/conn-server.tar.gz",
            "https://[::]/conn-server.tar.gz",
            "https://[fe80::1]/conn-server.tar.gz",
            "https://[::ffff:127.0.0.1]/conn-server.tar.gz",
            "https://[::ffff:169.254.169.254]/latest",
            &format!(
                "https://s3.example.test/{}",
                "a".repeat(MAX_CONN_SERVER_URL_BYTES)
            ),
        ] {
            let mut bad = pin.clone();
            bad.url = bad_url.to_owned();
            let err = bad.validate().unwrap_err();
            assert!(!err.contains("pass"), "must not echo URL: {err}");
        }

        // Public IPv4 and IPv6 HTTPS URLs remain allowed.
        for ok_url in [
            "https://198.51.100.10/conn-server.tar.gz",
            "https://[2001:db8::1]:443/conn-server.tar.gz",
        ] {
            let mut ok = pin.clone();
            ok.url = ok_url.to_owned();
            assert_eq!(ok.validate(), Ok(()), "{ok_url}");
        }
    }

    #[test]
    fn redact_url_strips_query_fragment_and_credentials() {
        assert_eq!(
            redact_url("https://user:secret@s3.example.test/obj.tar.gz?X-Amz-Credential=abc#frag"),
            "https://s3.example.test/obj.tar.gz?[REDACTED]"
        );
        assert_eq!(
            redact_url("https://s3.example.test/obj.tar.gz"),
            "https://s3.example.test/obj.tar.gz"
        );
        assert_eq!(redact_url("not-a-url"), "[REDACTED]");
    }
}
