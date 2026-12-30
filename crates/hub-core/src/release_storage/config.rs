//! Encrypted SQLite configuration (`release_artifact_storage`) and publication ledger
//! (`release_publications`) for UpCloud S3 release artifact storage.

use std::fmt;
use std::net::IpAddr;

use chrono::{DateTime, SecondsFormat, Utc};
use orbit_proto::role_settings::LinuxArchitecture;
use serde::{Deserialize, Deserializer, Serialize};
use url::{Host, Url};

use crate::api::constant_time_eq;
use crate::db::{self, Encrypted, opt_time, time, ts};

use super::s3::{S3Client, S3Credentials, S3Destination};

/// Default number of most recent verified releases retained per artifact key.
pub const DEFAULT_MAX_RELEASES_PER_ARTIFACT: i64 = 5;

/// Upper cap for `max_releases_per_artifact` to keep pruning bounds reasonable.
pub const MAX_RELEASES_PER_ARTIFACT_LIMIT: i64 = 100;

const MAX_ENDPOINT: usize = 255;
const MAX_REGION: usize = 63;
const MAX_BUCKET: usize = 63;
const MAX_CREDENTIAL: usize = 1024;

/// Decrypted singleton configuration for S3 release artifact storage.
///
/// Intentionally does not implement [`Serialize`] and redacts credentials in [`fmt::Debug`].
pub struct ReleaseStorageConfig {
    pub destination: S3Destination,
    access_key_id: Encrypted<String>,
    secret_access_key: Encrypted<String>,
    pub max_releases_per_artifact: usize,
    pub updated_at: String,
    pub updated_by_node: Option<String>,
}

impl fmt::Debug for ReleaseStorageConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReleaseStorageConfig")
            .field("destination", &self.destination)
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .field("max_releases_per_artifact", &self.max_releases_per_artifact)
            .field("updated_at", &self.updated_at)
            .field("updated_by_node", &self.updated_by_node)
            .finish()
    }
}

impl ReleaseStorageConfig {
    /// Builds a path-style SigV4 [`S3Client`] backed by `http`.
    #[must_use]
    pub fn s3<'a>(&'a self, http: &'a reqwest::Client) -> S3Client<'a> {
        S3Client::new(
            http,
            &self.destination,
            S3Credentials {
                access_key_id: self.access_key_id.as_ref(),
                secret_access_key: self.secret_access_key.as_ref(),
            },
        )
    }

    #[must_use]
    pub fn credentials(&self) -> S3Credentials<'_> {
        S3Credentials {
            access_key_id: self.access_key_id.as_ref(),
            secret_access_key: self.secret_access_key.as_ref(),
        }
    }
}

/// Safe, redacted status view returned by `GET` and `PUT /api/v1/release-artifact-storage`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ReleaseStorageStatus {
    pub configured: bool,
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub bucket: Option<String>,
    pub credentials_configured: bool,
    pub max_releases_per_artifact: i64,
    pub updated_at: Option<String>,
    pub updated_by_node: Option<String>,
    pub active_publications_count: u64,
}

impl Default for ReleaseStorageStatus {
    fn default() -> Self {
        Self {
            configured: false,
            endpoint: None,
            region: None,
            bucket: None,
            credentials_configured: false,
            max_releases_per_artifact: DEFAULT_MAX_RELEASES_PER_ARTIFACT,
            updated_at: None,
            updated_by_node: None,
            active_publications_count: 0,
        }
    }
}

/// Validated update payload for `PUT /api/v1/release-artifact-storage`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseStorageUpdate {
    #[serde(default, deserialize_with = "present_string")]
    pub endpoint: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    pub region: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    pub bucket: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    pub access_key_id: Option<String>,
    #[serde(default, deserialize_with = "present_string")]
    pub secret_access_key: Option<String>,
    #[serde(default, deserialize_with = "present_i64")]
    pub max_releases_per_artifact: Option<i64>,
}

fn present_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

fn present_i64<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<i64>, D::Error> {
    i64::deserialize(deserializer).map(Some)
}

/// Errors returned while validating, probing, or persisting release storage configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    Validation { field: String, message: String },
    Unavailable(String),
    Database(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation { field, message } => write!(f, "{field}: {message}"),
            Self::Unavailable(msg) | Self::Database(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for ConfigError {}

impl ConfigError {
    fn validation(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Validation {
            field: field.into(),
            message: message.into(),
        }
    }
}

impl ReleaseStorageUpdate {
    /// Parses a JSON object body strictly (rejecting unknown fields, nulls, and non-objects).
    pub fn parse(body: &[u8]) -> Result<Self, ConfigError> {
        if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(ConfigError::validation("body", "Send a JSON object."));
        }
        serde_json::from_slice(body).map_err(|_| {
            ConfigError::validation(
                "body",
                "Use only endpoint, region, bucket, access_key_id, secret_access_key (strings), and max_releases_per_artifact (integer >= 1).",
            )
        })
    }
}

#[cfg(test)]
tokio::task_local! {
    static ALLOW_LOOPBACK_ENDPOINT: bool;
}

/// Test-only scope permitting `https://127.0.0.1:<port>` for local MockS3 HTTPS fixtures.
#[cfg(test)]
pub(crate) async fn allow_loopback_for_test<F: std::future::Future>(fut: F) -> F::Output {
    ALLOW_LOOPBACK_ENDPOINT.scope(true, fut).await
}

fn loopback_endpoint_allowed() -> bool {
    #[cfg(test)]
    {
        ALLOW_LOOPBACK_ENDPOINT.try_with(|v| *v).unwrap_or(false)
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Strict HTTPS origin validator (no userinfo, path, query, fragment, port 0, IP literals,
/// single-label hosts, or private/local hostnames such as `localhost`, `.localhost`, `.local`,
/// `.internal`, and `.home.arpa`).
pub fn validate_https_origin(value: &str) -> Result<Url, ConfigError> {
    validate_https_origin_inner(value, false)
}

fn validate_https_origin_inner(value: &str, allow_loopback: bool) -> Result<Url, ConfigError> {
    let error = || {
        ConfigError::validation(
            "endpoint",
            "Use a public HTTPS origin without userinfo, path, query, fragment, IP literal, or local/internal hostname.",
        )
    };
    let authority = value.strip_prefix("https://").ok_or_else(error)?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    if value.len() > MAX_ENDPOINT
        || !value.is_ascii()
        || authority.is_empty()
        || authority.contains(['@', '/', '\\', '?', '#'])
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(error());
    }
    let url = Url::parse(value).map_err(|_| error())?;
    if url.port() == Some(0) {
        return Err(error());
    }
    match url.host() {
        Some(Host::Domain(raw_domain)) => {
            if !is_public_hostname(raw_domain) {
                return Err(error());
            }
        }
        Some(Host::Ipv4(ip)) if allow_loopback && ip.is_loopback() => {}
        Some(Host::Ipv6(ip)) if allow_loopback && ip.is_loopback() => {}
        _ => return Err(error()),
    }
    Ok(url)
}

fn is_public_hostname(raw_domain: &str) -> bool {
    let domain = raw_domain.to_ascii_lowercase();
    if domain.is_empty()
        || domain.starts_with('.')
        || domain.ends_with('.')
        || !domain.contains('.')
    {
        return false;
    }
    if domain == "localhost"
        || domain.ends_with(".localhost")
        || domain.ends_with(".local")
        || domain.ends_with(".internal")
        || domain.ends_with(".home.arpa")
    {
        return false;
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return false;
    }
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return false;
        }
    }
    // Reject all-numeric / hex / octal IPv4 shorthands (e.g. `0177.0.0.1`, `127.1`, `0x7f.1`):
    // every real public DNS TLD contains at least one ASCII letter (or punycode `xn--...`).
    let tld = labels[labels.len() - 1];
    tld.bytes().any(|b| b.is_ascii_lowercase())
}

/// Validates an S3 bucket name against AWS/UpCloud naming rules (rejecting IP literals, uppercase,
/// consecutive dots, and reserved prefixes/suffixes).
#[must_use]
pub fn is_valid_bucket(bucket: &str) -> bool {
    let letter_or_digit = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    (3..=MAX_BUCKET).contains(&bucket.len())
        && bucket.bytes().next().is_some_and(letter_or_digit)
        && bucket.bytes().last().is_some_and(letter_or_digit)
        && bucket
            .bytes()
            .all(|b| letter_or_digit(b) || matches!(b, b'.' | b'-'))
        && bucket.parse::<IpAddr>().is_err()
        && !["..", ".-", "-."].iter().any(|part| bucket.contains(part))
        && !["xn--", "sthn-", "amzn-s3-demo-"]
            .iter()
            .any(|prefix| bucket.starts_with(prefix))
        && !["-s3alias", "--ol-s3", ".mrap", "--x-s3", "--table-s3"]
            .iter()
            .any(|suffix| bucket.ends_with(suffix))
}

/// Validates an S3 region: 1 to 63 visible ASCII characters.
#[must_use]
pub fn is_valid_region(region: &str) -> bool {
    (1..=MAX_REGION).contains(&region.len()) && region.bytes().all(|b| b.is_ascii_graphic())
}

/// Validates one S3 credential value: 1 to 1024 bytes.
#[must_use]
pub fn is_valid_credential(value: &str) -> bool {
    (1..=MAX_CREDENTIAL).contains(&value.len())
}

/// Returns whether singleton S3 release artifact storage is currently configured (without
/// decrypting stored credentials).
pub async fn is_configured() -> Result<bool, ConfigError> {
    let row = db::sql("SELECT 1 FROM release_artifact_storage WHERE id = 1")
        .map_err(|_| ConfigError::Database("Could not read release artifact storage.".into()))?
        .select_one()
        .await
        .map_err(|_| ConfigError::Database("Could not read release artifact storage.".into()))?;
    Ok(row.is_some())
}

/// Loads the configured S3 release artifact storage row, or `Ok(None)` when not configured.
pub async fn load_config() -> Result<Option<ReleaseStorageConfig>, ConfigError> {
    let row = db::sql(
        "SELECT endpoint, region, bucket, access_key_id, secret_access_key_ciphertext,
                max_releases_per_artifact, updated_at, (SELECT name FROM nodes WHERE id = updated_by_node)
         FROM release_artifact_storage
         WHERE id = 1",
    )
    .map_err(|_| ConfigError::Database("Could not read release artifact storage.".into()))?
    .select_one()
    .await
    .map_err(|_| ConfigError::Database("Could not read release artifact storage.".into()))?;

    let Some(row) = row else {
        return Ok(None);
    };

    let endpoint_raw: String = row
        .try_get(0)
        .map_err(|_| ConfigError::Database("Invalid release storage endpoint column.".into()))?;
    let endpoint = validate_https_origin_inner(&endpoint_raw, loopback_endpoint_allowed())
        .map_err(|_| {
            ConfigError::Unavailable("Stored release storage endpoint is invalid.".into())
        })?;
    let region: String = row
        .try_get(1)
        .map_err(|_| ConfigError::Database("Invalid release storage region column.".into()))?;
    let bucket: String = row
        .try_get(2)
        .map_err(|_| ConfigError::Database("Invalid release storage bucket column.".into()))?;
    let access_key_id: Encrypted<String> = row.try_get(3).map_err(|_| {
        ConfigError::Unavailable("Could not decrypt release storage access key.".into())
    })?;
    let secret_access_key: Encrypted<String> = row.try_get(4).map_err(|_| {
        ConfigError::Unavailable("Could not decrypt release storage secret key.".into())
    })?;
    let max_releases_i64: i64 = row
        .try_get(5)
        .map_err(|_| ConfigError::Database("Invalid max_releases_per_artifact column.".into()))?;
    let max_releases_per_artifact = usize::try_from(max_releases_i64.max(1)).unwrap_or(5);
    let updated_at: String = row
        .try_get(6)
        .map_err(|_| ConfigError::Database("Invalid updated_at column.".into()))?;
    let updated_by_node: Option<String> = row
        .try_get(7)
        .map_err(|_| ConfigError::Database("Invalid updated_by_node column.".into()))?;

    Ok(Some(ReleaseStorageConfig {
        destination: S3Destination {
            endpoint,
            region,
            bucket,
        },
        access_key_id,
        secret_access_key,
        max_releases_per_artifact,
        updated_at,
        updated_by_node,
    }))
}

/// Returns the configured `max_releases_per_artifact` (or [`DEFAULT_MAX_RELEASES_PER_ARTIFACT`] if
/// S3 storage is not yet configured).
pub async fn configured_max_releases() -> usize {
    let row = match db::sql(
        "SELECT max_releases_per_artifact FROM release_artifact_storage WHERE id = 1",
    ) {
        Ok(q) => q.select_one().await.ok().flatten(),
        Err(_) => None,
    };
    let raw = row
        .and_then(|r| r.try_get::<i64>(0).ok())
        .unwrap_or(DEFAULT_MAX_RELEASES_PER_ARTIFACT);
    usize::try_from(raw.max(1)).unwrap_or(DEFAULT_MAX_RELEASES_PER_ARTIFACT as usize)
}

/// Loads the safe, redacted public status view for `GET /api/v1/release-artifact-storage`.
pub async fn load_status() -> Result<ReleaseStorageStatus, ConfigError> {
    let active_publications_count = active_publications_count().await?;
    let row = db::sql(
        "SELECT endpoint, region, bucket, max_releases_per_artifact, updated_at, (SELECT name FROM nodes WHERE id = updated_by_node)
         FROM release_artifact_storage
         WHERE id = 1",
    )
    .map_err(|_| ConfigError::Database("Could not read release artifact storage.".into()))?
    .select_one()
    .await
    .map_err(|_| ConfigError::Database("Could not read release artifact storage.".into()))?;

    let Some(row) = row else {
        return Ok(ReleaseStorageStatus {
            active_publications_count,
            ..ReleaseStorageStatus::default()
        });
    };

    Ok(ReleaseStorageStatus {
        configured: true,
        endpoint: row
            .try_get(0)
            .map_err(|_| ConfigError::Database("Invalid endpoint column.".into()))?,
        region: row
            .try_get(1)
            .map_err(|_| ConfigError::Database("Invalid region column.".into()))?,
        bucket: row
            .try_get(2)
            .map_err(|_| ConfigError::Database("Invalid bucket column.".into()))?,
        credentials_configured: true,
        max_releases_per_artifact: row.try_get(3).map_err(|_| {
            ConfigError::Database("Invalid max_releases_per_artifact column.".into())
        })?,
        updated_at: row
            .try_get(4)
            .map_err(|_| ConfigError::Database("Invalid updated_at column.".into()))?,
        updated_by_node: row
            .try_get(5)
            .map_err(|_| ConfigError::Database("Invalid updated_by_node column.".into()))?,
        active_publications_count,
    })
}

async fn active_publications_count() -> Result<u64, ConfigError> {
    let count: i64 = db::sql("SELECT COUNT(*) FROM release_publications WHERE pruned_at IS NULL")
        .map_err(|_| ConfigError::Database("Could not count release publications.".into()))?
        .scalar()
        .await
        .map_err(|_| ConfigError::Database("Could not count release publications.".into()))?
        .unwrap_or(0);
    Ok(u64::try_from(count).unwrap_or(0))
}

/// Validates, probes (non-mutating), encrypts, and stores singleton release artifact storage
/// settings. Preserves existing settings if validation or the S3 probe fails.
pub async fn configure(
    mut input: ReleaseStorageUpdate,
    updated_by_node: Option<&str>,
    http: &reqwest::Client,
) -> Result<ReleaseStorageStatus, ConfigError> {
    let saved = load_status().await?;

    let endpoint_str =
        required_setting(input.endpoint.take(), saved.endpoint.as_deref(), "endpoint")?;
    let region = required_setting(input.region.take(), saved.region.as_deref(), "region")?;
    let bucket = required_setting(input.bucket.take(), saved.bucket.as_deref(), "bucket")?;

    let endpoint = validate_https_origin_inner(&endpoint_str, loopback_endpoint_allowed())?;
    if !is_valid_region(&region) {
        return Err(ConfigError::validation(
            "region",
            "Use 1 to 63 visible ASCII characters.",
        ));
    }
    if !is_valid_bucket(&bucket) {
        return Err(ConfigError::validation(
            "bucket",
            "Use a valid S3 bucket name.",
        ));
    }

    let max_releases = input
        .max_releases_per_artifact
        .unwrap_or(saved.max_releases_per_artifact);
    if !(1..=MAX_RELEASES_PER_ARTIFACT_LIMIT).contains(&max_releases) {
        return Err(ConfigError::validation(
            "max_releases_per_artifact",
            format!("Use an integer between 1 and {MAX_RELEASES_PER_ARTIFACT_LIMIT}."),
        ));
    }

    let destination = S3Destination {
        endpoint,
        region,
        bucket,
    };
    let (access_key_id, secret_access_key) = resolve_credentials(input, &saved).await?;

    // Non-mutating S3 bucket probe BEFORE writing to SQLite so invalid credentials or unreachable
    // buckets never overwrite a working configuration.
    S3Client::new(
        http,
        &destination,
        S3Credentials {
            access_key_id: access_key_id.as_ref(),
            secret_access_key: secret_access_key.as_ref(),
        },
    )
    .probe()
    .await
    .map_err(|_| {
        ConfigError::Unavailable("Release artifact storage verification probe failed.".into())
    })?;

    let canonical_endpoint = destination.endpoint.origin().ascii_serialization();
    let updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);

    db::sql(
        "INSERT INTO release_artifact_storage
            (id, endpoint, region, bucket, access_key_id, secret_access_key_ciphertext,
             max_releases_per_artifact, updated_at, updated_by_node)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, COALESCE((SELECT id FROM nodes WHERE name = ?8), ?8))
         ON CONFLICT (id) DO UPDATE SET
            endpoint = excluded.endpoint,
            region = excluded.region,
            bucket = excluded.bucket,
            access_key_id = excluded.access_key_id,
            secret_access_key_ciphertext = excluded.secret_access_key_ciphertext,
            max_releases_per_artifact = excluded.max_releases_per_artifact,
            updated_at = excluded.updated_at,
            updated_by_node = excluded.updated_by_node",
    )
    .map_err(|_| ConfigError::Database("Could not prepare release storage update.".into()))?
    .bind(&canonical_endpoint)
    .bind(&destination.region)
    .bind(&destination.bucket)
    .bind(access_key_id)
    .bind(secret_access_key)
    .bind(max_releases)
    .bind(&updated_at)
    .bind(updated_by_node)
    .update()
    .await
    .map_err(|_| ConfigError::Database("Could not save release artifact storage.".into()))?;

    load_status().await
}

fn required_setting(
    input: Option<String>,
    stored: Option<&str>,
    field: &str,
) -> Result<String, ConfigError> {
    input.or_else(|| stored.map(str::to_owned)).ok_or_else(|| {
        ConfigError::validation(
            field,
            "This field is required when configuring release artifact storage.",
        )
    })
}

async fn resolve_credentials(
    input: ReleaseStorageUpdate,
    saved: &ReleaseStorageStatus,
) -> Result<(Encrypted<String>, Encrypted<String>), ConfigError> {
    match (input.access_key_id, input.secret_access_key) {
        (Some(access_key), Some(secret_key)) => {
            let access_key = encrypt_credential(access_key, "access_key_id").await?;
            let secret_key = encrypt_credential(secret_key, "secret_access_key").await?;
            Ok((access_key, secret_key))
        }
        (None, None) if saved.configured => {
            let row = db::sql(
                "SELECT access_key_id, secret_access_key_ciphertext
                 FROM release_artifact_storage
                 WHERE id = 1",
            )
            .map_err(|_| ConfigError::Database("Could not read stored credentials.".into()))?
            .select_one()
            .await
            .map_err(|_| ConfigError::Database("Could not read stored credentials.".into()))?
            .ok_or_else(|| {
                ConfigError::Unavailable("Stored release storage credentials are missing.".into())
            })?;
            Ok((
                row.try_get(0).map_err(|_| {
                    ConfigError::Unavailable("Could not decrypt stored access key.".into())
                })?,
                row.try_get(1).map_err(|_| {
                    ConfigError::Unavailable("Could not decrypt stored secret key.".into())
                })?,
            ))
        }
        (None, _) => Err(ConfigError::validation(
            "access_key_id",
            "Supply both S3 credentials together.",
        )),
        (_, None) => Err(ConfigError::validation(
            "secret_access_key",
            "Supply both S3 credentials together.",
        )),
    }
}

async fn encrypt_credential(value: String, field: &str) -> Result<Encrypted<String>, ConfigError> {
    if !is_valid_credential(&value) {
        return Err(ConfigError::validation(
            field,
            "Use a credential of 1 to 1024 bytes.",
        ));
    }
    db::encrypt(value)
        .await
        .map_err(|_| ConfigError::Database("Could not encrypt release storage credential.".into()))
}

// ---- release_publications ledger ----

/// One persisted row in `release_publications`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicationRecord {
    pub id: i64,
    pub artifact_key: String,
    pub revision: String,
    pub s3_prefix: String,
    pub archive_filename: String,
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub signing_operation_id: Option<String>,
    pub published_at: DateTime<Utc>,
    pub pruned_at: Option<DateTime<Utc>>,
}

impl PublicationRecord {
    /// Full immutable S3 object key for the published archive (`<s3_prefix><archive_filename>`).
    #[must_use]
    pub fn archive_key(&self) -> String {
        if self.s3_prefix.ends_with('/') {
            format!("{}{}", self.s3_prefix, self.archive_filename)
        } else {
            format!("{}/{}", self.s3_prefix, self.archive_filename)
        }
    }

    /// Full immutable S3 object key for the commit-marker manifest (`<s3_prefix>manifest.json`).
    #[must_use]
    pub fn manifest_key(&self) -> String {
        if self.s3_prefix.ends_with('/') {
            format!("{}manifest.json", self.s3_prefix)
        } else {
            format!("{}/manifest.json", self.s3_prefix)
        }
    }

    /// Builds a validated [`orbit_proto::conn_server::ConnServerIdentity`] from this publication row, or
    /// `None` if any field is invalid.
    #[must_use]
    pub fn conn_server_identity(&self) -> Option<orbit_proto::conn_server::ConnServerIdentity> {
        let identity = orbit_proto::conn_server::ConnServerIdentity {
            commit: self.revision.clone(),
            sha256: self.archive_sha256.clone(),
            bytes: self.archive_bytes,
        };
        identity.validate().ok()?;
        Some(identity)
    }
}

/// Parameters for inserting or verifying a `release_publications` row.
#[derive(Debug, Clone)]
pub struct NewPublication<'a> {
    pub artifact_key: &'a str,
    pub revision: &'a str,
    pub s3_prefix: &'a str,
    pub archive_filename: &'a str,
    pub archive_sha256: &'a str,
    pub archive_bytes: u64,
    pub signing_operation_id: Option<&'a str>,
    pub published_at: DateTime<Utc>,
}

/// Outcome of recording a publication row against the immutable `(artifact_key, revision)` unique key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerError {
    ImmutableConflict(String),
    Database(String),
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ImmutableConflict(msg) | Self::Database(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for LedgerError {}

/// Finds one publication row by `(artifact_key, revision)`.
pub async fn find_publication(
    artifact_key: &str,
    revision: &str,
) -> Result<Option<PublicationRecord>, LedgerError> {
    let row = db::sql(
        "SELECT id, artifact_key, revision, s3_prefix, archive_filename, archive_sha256,
                archive_bytes, signing_operation_id, published_at, pruned_at
         FROM release_publications
         WHERE artifact_key = ?1 AND revision = ?2",
    )
    .map_err(|e| LedgerError::Database(e.to_string()))?
    .bind(artifact_key)
    .bind(revision)
    .select_one()
    .await
    .map_err(|e| LedgerError::Database(e.to_string()))?;

    row.as_ref().map(parse_publication_row).transpose()
}

/// Returns the newest unpruned publication for `artifact_key` ordered by
/// `(published_at DESC, id DESC)`.
pub async fn latest_active_publication(
    artifact_key: &str,
) -> Result<Option<PublicationRecord>, LedgerError> {
    let row = db::sql(
        "SELECT id, artifact_key, revision, s3_prefix, archive_filename, archive_sha256,
                archive_bytes, signing_operation_id, published_at, pruned_at
         FROM release_publications
         WHERE artifact_key = ?1 AND pruned_at IS NULL
         ORDER BY published_at DESC, id DESC
         LIMIT 1",
    )
    .map_err(|e| LedgerError::Database(e.to_string()))?
    .bind(artifact_key)
    .select_one()
    .await
    .map_err(|e| LedgerError::Database(e.to_string()))?;

    row.as_ref().map(parse_publication_row).transpose()
}

/// Returns the newest unpruned Linux x86_64 Conn Server publication.
pub async fn latest_active_linux_conn_server() -> Result<Option<PublicationRecord>, LedgerError> {
    latest_active_linux_conn_server_for_arch(LinuxArchitecture::X86_64).await
}

/// Returns the newest unpruned Linux Conn Server publication for `arch`.
pub async fn latest_active_linux_conn_server_for_arch(
    arch: LinuxArchitecture,
) -> Result<Option<PublicationRecord>, LedgerError> {
    latest_active_publication(&super::ArtifactKey::linux_conn_server_for_arch(arch).as_str()).await
}

/// Lists every unpruned Linux x86_64 Conn Server publication.
pub async fn list_active_linux_conn_server() -> Result<Vec<PublicationRecord>, LedgerError> {
    list_active_linux_conn_server_for_arch(LinuxArchitecture::X86_64).await
}

/// Lists every unpruned Linux Conn Server publication for `arch`.
pub async fn list_active_linux_conn_server_for_arch(
    arch: LinuxArchitecture,
) -> Result<Vec<PublicationRecord>, LedgerError> {
    list_active_publications(&super::ArtifactKey::linux_conn_server_for_arch(arch).as_str()).await
}

/// Lists all unpruned (`pruned_at IS NULL`) publications for `artifact_key` ordered newest-first
/// `(published_at DESC, id DESC)`.
pub async fn list_active_publications(
    artifact_key: &str,
) -> Result<Vec<PublicationRecord>, LedgerError> {
    let rows = db::sql(
        "SELECT id, artifact_key, revision, s3_prefix, archive_filename, archive_sha256,
                archive_bytes, signing_operation_id, published_at, pruned_at
         FROM release_publications
         WHERE artifact_key = ?1 AND pruned_at IS NULL
         ORDER BY published_at DESC, id DESC",
    )
    .map_err(|e| LedgerError::Database(e.to_string()))?
    .bind(artifact_key)
    .select()
    .await
    .map_err(|e| LedgerError::Database(e.to_string()))?;

    rows.iter().map(parse_publication_row).collect()
}

/// Lists distinct `artifact_key` values that have at least one unpruned publication.
pub async fn list_active_artifact_keys() -> Result<Vec<String>, LedgerError> {
    let rows = db::sql(
        "SELECT DISTINCT artifact_key
         FROM release_publications
         WHERE pruned_at IS NULL
         ORDER BY artifact_key ASC",
    )
    .map_err(|e| LedgerError::Database(e.to_string()))?
    .select()
    .await
    .map_err(|e| LedgerError::Database(e.to_string()))?;

    rows.into_iter()
        .map(|row| {
            row.try_get::<String>(0)
                .map_err(|e| LedgerError::Database(e.to_string()))
        })
        .collect()
}

/// Records an immutable publication row, failing closed with [`LedgerError::ImmutableConflict`] if
/// an existing row for `(artifact_key, revision)` holds a different digest, byte count, or filename.
pub async fn record_publication(
    new: &NewPublication<'_>,
) -> Result<PublicationRecord, LedgerError> {
    if let Some(existing) = find_publication(new.artifact_key, new.revision).await? {
        let same_digest = constant_time_eq(
            existing.archive_sha256.as_bytes(),
            new.archive_sha256.as_bytes(),
        );
        if !same_digest
            || existing.archive_bytes != new.archive_bytes
            || existing.archive_filename != new.archive_filename
            || existing.s3_prefix != new.s3_prefix
        {
            return Err(LedgerError::ImmutableConflict(format!(
                "immutable conflict for {}/{}: existing sha256={} bytes={} disagrees with sha256={} bytes={}",
                new.artifact_key,
                new.revision,
                existing.archive_sha256,
                existing.archive_bytes,
                new.archive_sha256,
                new.archive_bytes
            )));
        }
        if existing.pruned_at.is_some() {
            let published_at_str = ts(new.published_at);
            db::sql(
                "UPDATE release_publications
                 SET pruned_at = NULL, published_at = ?1,
                     signing_operation_id = COALESCE(?2, signing_operation_id)
                 WHERE id = ?3",
            )
            .map_err(|e| LedgerError::Database(e.to_string()))?
            .bind(&published_at_str)
            .bind(new.signing_operation_id)
            .bind(existing.id)
            .update()
            .await
            .map_err(|e| LedgerError::Database(e.to_string()))?;
            return find_publication(new.artifact_key, new.revision)
                .await?
                .ok_or_else(|| LedgerError::Database("re-activated publication missing".into()));
        }
        return Ok(existing);
    }

    let published_at_str = ts(new.published_at);
    let bytes_i64 = i64::try_from(new.archive_bytes)
        .map_err(|_| LedgerError::Database("archive_bytes exceeds i64::MAX".into()))?;
    db::sql(
        "INSERT INTO release_publications
            (artifact_key, revision, s3_prefix, archive_filename, archive_sha256, archive_bytes,
             signing_operation_id, published_at, pruned_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL)",
    )
    .map_err(|e| LedgerError::Database(e.to_string()))?
    .bind(new.artifact_key)
    .bind(new.revision)
    .bind(new.s3_prefix)
    .bind(new.archive_filename)
    .bind(new.archive_sha256)
    .bind(bytes_i64)
    .bind(new.signing_operation_id)
    .bind(&published_at_str)
    .update()
    .await
    .map_err(|e| LedgerError::Database(e.to_string()))?;

    find_publication(new.artifact_key, new.revision)
        .await?
        .ok_or_else(|| LedgerError::Database("inserted publication row missing".into()))
}

/// Marks a publication row as pruned at `pruned_at`.
pub async fn mark_publication_pruned(
    artifact_key: &str,
    revision: &str,
    pruned_at: DateTime<Utc>,
) -> Result<u64, LedgerError> {
    let pruned_str = ts(pruned_at);
    let updated = db::sql(
        "UPDATE release_publications
         SET pruned_at = ?1
         WHERE artifact_key = ?2 AND revision = ?3 AND pruned_at IS NULL",
    )
    .map_err(|e| LedgerError::Database(e.to_string()))?
    .bind(&pruned_str)
    .bind(artifact_key)
    .bind(revision)
    .update()
    .await
    .map_err(|e| LedgerError::Database(e.to_string()))?;
    Ok(updated)
}

fn parse_publication_row(row: &laravel::db::Row) -> Result<PublicationRecord, LedgerError> {
    let archive_bytes_i64: i64 = row
        .try_get(6)
        .map_err(|e| LedgerError::Database(e.to_string()))?;
    Ok(PublicationRecord {
        id: row
            .try_get(0)
            .map_err(|e| LedgerError::Database(e.to_string()))?,
        artifact_key: row
            .try_get(1)
            .map_err(|e| LedgerError::Database(e.to_string()))?,
        revision: row
            .try_get(2)
            .map_err(|e| LedgerError::Database(e.to_string()))?,
        s3_prefix: row
            .try_get(3)
            .map_err(|e| LedgerError::Database(e.to_string()))?,
        archive_filename: row
            .try_get(4)
            .map_err(|e| LedgerError::Database(e.to_string()))?,
        archive_sha256: row
            .try_get(5)
            .map_err(|e| LedgerError::Database(e.to_string()))?,
        archive_bytes: u64::try_from(archive_bytes_i64).unwrap_or(0),
        signing_operation_id: row
            .try_get(7)
            .map_err(|e| LedgerError::Database(e.to_string()))?,
        published_at: time(row, 8).map_err(|e| LedgerError::Database(e.to_string()))?,
        pruned_at: opt_time(row, 9).map_err(|e| LedgerError::Database(e.to_string()))?,
    })
}
