//! Hourly rolling encrypted Hub database backups in Hub's private S3 release storage.
//!
//! The Hub keeps exactly one rolling `latest` / `previous` pair off-host. Multi-day retention
//! stays with the VPS daily backups; this module adds no retention tiers and no replication.
//!
//! ## Object layout (all under [`PREFIX`], outside every release [`ArtifactKey`] family)
//! - `hub-backups/gen/<utc-ts>-<sha256>.db.enc`: the AES-256-GCM encrypted SQLite snapshot.
//! - `hub-backups/gen/<utc-ts>-<sha256>.manifest.enc`: encrypted recovery metadata.
//! - `hub-backups/latest.json` and `hub-backups/previous.json`: plaintext [`Pointer`]s. They name
//!   objects and digests only and hold no secret.
//!
//! `<sha256>` is the digest of the encrypted snapshot object, so a key never fingerprints plaintext.
//!
//! ## Promotion order
//! 1. Upload `.db.enc` and `.manifest.enc`.
//! 2. Read both back and compare their SHA-256 with the local digests (never a multipart ETag).
//! 3. Copy the existing `latest.json` to `previous.json`, when one exists.
//! 4. Write the new `latest.json`.
//! 5. Re-read both pointers and delete generations outside `{latest, previous}`.
//!
//! A failure before step 3 leaves both pointers untouched. A prune failure leaves both pointers
//! written and only delays cleanup.
//!
//! ## Restore (`3F-3b`)
//! Decryption needs only the downloaded objects and the operator's `ORBIT_HUB_BACKUP_KEY`: each
//! encrypted object is [`MAGIC`] ‖ 96-bit nonce ‖ ciphertext ‖ 128-bit tag, authenticated with
//! [`MAGIC`] as associated data. Nothing depends on the Hub's SQLite being intact.
//!
//! [`ArtifactKey`]: crate::release_storage::ArtifactKey

pub mod restore;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;

use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead as _, Generate as _, KeyInit as _, Nonce, Payload};
use base64::Engine as _;
use chrono::{DateTime, Utc};
use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::release_storage::{ListedObject, S3Client, S3Error};

/// Root of every Hub backup object. Kept outside the closed release `ArtifactKey` enum, so the
/// release pruner never lists or deletes below it.
pub const PREFIX: &str = "hub-backups/";
/// Prefix of the encrypted generation objects.
pub const GENERATION_PREFIX: &str = "hub-backups/gen/";
/// Pointer to the newest verified generation.
pub const LATEST_KEY: &str = "hub-backups/latest.json";
/// Pointer to the generation `latest` named before the newest promotion.
pub const PREVIOUS_KEY: &str = "hub-backups/previous.json";
/// The dedicated 32-byte backup key, independent of `APP_KEY`.
pub const KEY_ENV: &str = "ORBIT_HUB_BACKUP_KEY";
/// The only cipher a pointer names.
pub const CIPHER: &str = "aes-256-gcm";
/// Header and associated data of every encrypted object (format version 1).
pub const MAGIC: &[u8; 8] = b"ORBHUB1\0";
/// Pointer schema version.
pub const POINTER_VERSION: u32 = 1;

const NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const MAX_POINTER_BYTES: usize = 64 * 1024;

/// Returns whether `key` lies in the Hub backup namespace.
#[must_use]
pub fn is_hub_backup_key(key: &str) -> bool {
    key == PREFIX.trim_end_matches('/') || key.starts_with(PREFIX)
}

/// The 32-byte AES-256-GCM backup key. Its `Debug` never prints the key.
#[derive(Clone)]
pub struct BackupKey(Zeroizing<[u8; 32]>);

impl fmt::Debug for BackupKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BackupKey(<redacted>)")
    }
}

/// Why `ORBIT_HUB_BACKUP_KEY` cannot be used. Never contains the value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyError {
    /// The variable is unset or blank.
    Missing,
    /// The value is not 32 bytes as `base64:<b64>`, base64 or 64 hex digits.
    Invalid,
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "{KEY_ENV} is not set"),
            Self::Invalid => write!(
                f,
                "{KEY_ENV} must be 32 bytes as base64:<base64>, base64 or 64 hex digits"
            ),
        }
    }
}

impl std::error::Error for KeyError {}

impl BackupKey {
    /// Wraps raw key bytes.
    #[must_use]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(Zeroizing::new(bytes))
    }

    /// Parses `base64:<b64>`, plain base64 or 64 hex digits.
    ///
    /// # Errors
    /// [`KeyError::Missing`] for a blank value, [`KeyError::Invalid`] for anything else that does
    /// not decode to exactly 32 bytes.
    pub fn parse(raw: &str) -> Result<Self, KeyError> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(KeyError::Missing);
        }
        let decoded: Zeroizing<Vec<u8>> =
            if raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
                Zeroizing::new(
                    data_encoding::HEXLOWER_PERMISSIVE
                        .decode(raw.as_bytes())
                        .map_err(|_| KeyError::Invalid)?,
                )
            } else {
                let b64 = raw.strip_prefix("base64:").unwrap_or(raw);
                Zeroizing::new(
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|_| KeyError::Invalid)?,
                )
            };
        let bytes: [u8; 32] = decoded
            .as_slice()
            .try_into()
            .map_err(|_| KeyError::Invalid)?;
        Ok(Self::from_bytes(bytes))
    }

    /// Reads [`KEY_ENV`].
    ///
    /// # Errors
    /// See [`BackupKey::parse`].
    pub fn from_env() -> Result<Self, KeyError> {
        match std::env::var(KEY_ENV) {
            Ok(value) => Self::parse(&Zeroizing::new(value)),
            Err(_) => Err(KeyError::Missing),
        }
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new((&*self.0).into())
    }
}

/// Encryption or decryption failed. Never carries key or plaintext material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CryptoError {
    /// The OS random source failed while drawing a nonce.
    Random,
    /// AES-GCM refused to encrypt (input too large).
    Encrypt,
    /// The object is not a version-1 Hub backup object.
    Format,
    /// Authentication failed: wrong key or tampered object.
    Authentication,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Random => "could not draw a random nonce",
            Self::Encrypt => "encryption failed",
            Self::Format => "not a Hub backup object",
            Self::Authentication => "decryption failed: wrong key or tampered object",
        })
    }
}

impl std::error::Error for CryptoError {}

/// Encrypts `plaintext` with a fresh random 96-bit nonce: [`MAGIC`] ‖ nonce ‖ ciphertext ‖ tag.
///
/// # Errors
/// [`CryptoError::Random`] when the OS has no randomness, [`CryptoError::Encrypt`] otherwise.
pub fn encrypt(key: &BackupKey, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let nonce = Nonce::<Aes256Gcm>::try_generate().map_err(|_| CryptoError::Random)?;
    let sealed = key
        .cipher()
        .encrypt(
            &nonce,
            Payload {
                msg: plaintext,
                aad: MAGIC,
            },
        )
        .map_err(|_| CryptoError::Encrypt)?;
    let mut out = Vec::with_capacity(MAGIC.len() + NONCE_BYTES + sealed.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&nonce);
    out.extend_from_slice(&sealed);
    Ok(out)
}

/// Reverses [`encrypt`]. The result is zeroized on drop.
///
/// # Errors
/// [`CryptoError::Format`] for a foreign object, [`CryptoError::Authentication`] for a wrong key
/// or a modified object.
pub fn decrypt(key: &BackupKey, object: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    let body = object
        .strip_prefix(MAGIC.as_slice())
        .ok_or(CryptoError::Format)?;
    if body.len() < NONCE_BYTES + TAG_BYTES {
        return Err(CryptoError::Format);
    }
    let (nonce, sealed) = body.split_at(NONCE_BYTES);
    let nonce: &Nonce<Aes256Gcm> = nonce.try_into().map_err(|_| CryptoError::Format)?;
    key.cipher()
        .decrypt(
            nonce,
            Payload {
                msg: sealed,
                aad: MAGIC,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| CryptoError::Authentication)
}

/// Plaintext `latest.json` / `previous.json`. Holds names and digests only, never a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pointer {
    /// Always [`POINTER_VERSION`].
    pub version: u32,
    /// `<utc-ts>-<sha256>`.
    pub generation: String,
    /// Key of the encrypted snapshot.
    pub db_key: String,
    /// Key of the encrypted manifest.
    pub manifest_key: String,
    /// SHA-256 of the encrypted snapshot object as stored.
    pub db_sha256: String,
    /// SHA-256 of the encrypted manifest object as stored.
    pub manifest_sha256: String,
    /// Size of the encrypted snapshot object.
    pub db_bytes: u64,
    /// Always [`CIPHER`].
    pub cipher: String,
    /// When the snapshot was taken.
    pub created_at: DateTime<Utc>,
}

impl Pointer {
    fn parse(bytes: &[u8]) -> Option<Self> {
        let pointer: Self = serde_json::from_slice(bytes).ok()?;
        let valid = pointer.version == POINTER_VERSION
            && pointer.cipher == CIPHER
            && pointer.db_key == generation_db_key(&pointer.generation)
            && pointer.manifest_key == generation_manifest_key(&pointer.generation)
            && is_sha256_hex(&pointer.db_sha256)
            && is_sha256_hex(&pointer.manifest_sha256);
        valid.then_some(pointer)
    }
}

/// Encrypted recovery metadata stored next to each snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    /// Manifest schema version.
    pub version: u32,
    /// `<utc-ts>-<sha256>`.
    pub generation: String,
    /// When the snapshot was taken.
    pub created_at: DateTime<Utc>,
    /// Key of the encrypted snapshot.
    pub db_key: String,
    /// SHA-256 of the encrypted snapshot object.
    pub db_sha256: String,
    /// SHA-256 of the decrypted SQLite file.
    pub snapshot_sha256: String,
    /// Size of the decrypted SQLite file.
    pub snapshot_bytes: u64,
    /// Result of `PRAGMA integrity_check` on the copy before encryption.
    pub integrity_check: String,
    /// Always [`CIPHER`].
    pub cipher: String,
    /// The Hub version that took the snapshot. A manifest from before the rename calls it `gateway_version`.
    #[serde(alias = "gateway_version")]
    pub hub_version: String,
    /// The serving host (`ORBIT_SERVING_NODE` at `ORBIT_SERVING_ADDRESS`) the snapshot was taken
    /// on, so a restore compares it with the new host instead of guessing. `None` when the Gateway
    /// had no serving host, or in a manifest written before the field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serving: Option<ServingIdentity>,
}

/// The serving host's node name and WireGuard address, as the Gateway records them in `nodes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServingIdentity {
    /// `ORBIT_SERVING_NODE`.
    pub node: String,
    /// `ORBIT_SERVING_ADDRESS`, in the form the Gateway stores in `nodes.wireguard_ip`.
    pub address: String,
}

impl fmt::Display for ServingIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "node {} at {}", self.node, self.address)
    }
}

fn generation_db_key(generation: &str) -> String {
    format!("{GENERATION_PREFIX}{generation}.db.enc")
}

fn generation_manifest_key(generation: &str) -> String {
    format!("{GENERATION_PREFIX}{generation}.manifest.enc")
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn sha256_hex(bytes: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(bytes))
}

/// The S3 operations a backup needs. [`S3Client`] is the production store.
pub trait ObjectStore: Sync {
    /// Single `PUT` of `bytes`.
    fn put(
        &self,
        key: &str,
        bytes: Vec<u8>,
        content_type: &str,
    ) -> impl Future<Output = Result<(), S3Error>> + Send;
    /// Bounded `GET`; `Ok(None)` when absent.
    fn get(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, S3Error>> + Send;
    /// Lists keys under `prefix`.
    fn list(&self, prefix: &str) -> impl Future<Output = Result<Vec<String>, S3Error>> + Send;
    /// Deletes one key; absent keys succeed.
    fn delete(&self, key: &str) -> impl Future<Output = Result<(), S3Error>> + Send;
}

impl ObjectStore for S3Client<'_> {
    async fn put(&self, key: &str, bytes: Vec<u8>, content_type: &str) -> Result<(), S3Error> {
        self.put_object_bytes(key, bytes, content_type)
            .await
            .map(drop)
    }

    async fn get(&self, key: &str, max_bytes: usize) -> Result<Option<Vec<u8>>, S3Error> {
        self.get_object_bytes(key, max_bytes).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, S3Error> {
        Ok(self
            .list_objects_v2(prefix)
            .await?
            .into_iter()
            .map(|ListedObject { key, .. }| key)
            .collect())
    }

    async fn delete(&self, key: &str) -> Result<(), S3Error> {
        self.delete_object(key).await
    }
}

/// The step of a backup run that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Stage {
    /// Reading the key or the S3 configuration.
    Config,
    /// Taking the `VACUUM INTO` copy.
    Snapshot,
    /// `PRAGMA integrity_check` refused the copy.
    Integrity,
    /// Encrypting the snapshot or manifest.
    Encrypt,
    /// Uploading a generation object.
    Upload,
    /// Reading back a generation object or comparing its digest.
    Verify,
    /// Copying `latest` to `previous` or writing the new `latest`.
    Promote,
    /// Deleting generations outside `{latest, previous}`.
    Prune,
}

impl Stage {
    /// The value stored in `hub_backup_status.last_failure_stage`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Snapshot => "snapshot",
            Self::Integrity => "integrity",
            Self::Encrypt => "encrypt",
            Self::Upload => "upload",
            Self::Verify => "verify",
            Self::Promote => "promote",
            Self::Prune => "prune",
        }
    }
}

impl fmt::Display for Stage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A failed backup step. `message` never holds keys, credentials or URLs: S3 errors are already
/// sanitized by [`S3Error`]'s `Display`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupError {
    /// The failing step.
    pub stage: Stage,
    /// What went wrong.
    pub message: String,
}

impl BackupError {
    /// A failure at `stage`.
    pub fn new(stage: Stage, message: impl Into<String>) -> Self {
        Self {
            stage,
            message: message.into(),
        }
    }
}

impl fmt::Display for BackupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.stage, self.message)
    }
}

impl std::error::Error for BackupError {}

/// A promoted generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Published {
    /// The new `latest` pointer.
    pub latest: Pointer,
    /// Whether an earlier `latest` became `previous`.
    pub rotated_previous: bool,
    /// Generation objects deleted after both pointers were written.
    pub pruned: Vec<String>,
    /// A prune failure, after the pointers were safely written.
    pub prune_error: Option<BackupError>,
}

/// One snapshot ready for upload: the SQLite file bytes, already integrity-checked.
#[derive(Debug)]
pub struct Snapshot<'a> {
    /// The checked SQLite copy.
    pub bytes: &'a [u8],
    /// When it was taken.
    pub created_at: DateTime<Utc>,
    /// The serving host the snapshot was taken on, recorded in the encrypted manifest.
    pub serving: Option<ServingIdentity>,
}

/// Encrypts, uploads, verifies and promotes one snapshot, then prunes older generations.
///
/// # Errors
/// A [`BackupError`] for any step up to and including promotion; both pointers are untouched
/// unless the failure is at [`Stage::Promote`] after `previous` was written, in which case
/// `latest` and `previous` still name verified generations.
pub async fn publish(
    store: &impl ObjectStore,
    key: &BackupKey,
    snapshot: Snapshot<'_>,
) -> Result<Published, BackupError> {
    let encrypted_db = encrypt(key, snapshot.bytes)
        .map_err(|err| BackupError::new(Stage::Encrypt, err.to_string()))?;
    let db_sha256 = sha256_hex(&encrypted_db);
    let generation = format!(
        "{}-{db_sha256}",
        snapshot.created_at.format("%Y%m%dT%H%M%SZ")
    );
    let db_key = generation_db_key(&generation);
    let manifest_key = generation_manifest_key(&generation);
    let manifest = Manifest {
        version: POINTER_VERSION,
        generation: generation.clone(),
        created_at: snapshot.created_at,
        db_key: db_key.clone(),
        db_sha256: db_sha256.clone(),
        snapshot_sha256: sha256_hex(snapshot.bytes),
        snapshot_bytes: snapshot.bytes.len() as u64,
        integrity_check: "ok".into(),
        cipher: CIPHER.into(),
        hub_version: env!("CARGO_PKG_VERSION").into(),
        serving: snapshot.serving,
    };
    let manifest_json = Zeroizing::new(
        serde_json::to_vec(&manifest)
            .map_err(|err| BackupError::new(Stage::Encrypt, err.to_string()))?,
    );
    let encrypted_manifest = encrypt(key, &manifest_json)
        .map_err(|err| BackupError::new(Stage::Encrypt, err.to_string()))?;
    let manifest_sha256 = sha256_hex(&encrypted_manifest);
    let db_bytes = encrypted_db.len() as u64;
    let objects = [
        (db_key.as_str(), encrypted_db, db_sha256.as_str()),
        (
            manifest_key.as_str(),
            encrypted_manifest,
            manifest_sha256.as_str(),
        ),
    ];

    // (1) Upload, (2) read back and compare digests. Abandoned objects are removed best effort;
    // they are never named by a pointer, and the next successful prune removes any leftovers.
    if let Err(err) = upload_and_verify(store, &objects).await {
        for (object, _, _) in &objects {
            let _ = store.delete(object).await;
        }
        return Err(err);
    }

    let latest = Pointer {
        version: POINTER_VERSION,
        generation,
        db_key,
        manifest_key,
        db_sha256,
        manifest_sha256,
        db_bytes,
        cipher: CIPHER.into(),
        created_at: snapshot.created_at,
    };
    let latest_json = serde_json::to_vec_pretty(&latest)
        .map_err(|err| BackupError::new(Stage::Promote, err.to_string()))?;

    // (3) Copy the current latest to previous. An unreadable or invalid latest is not copied: it
    // would replace a good previous with garbage.
    let current = store
        .get(LATEST_KEY, MAX_POINTER_BYTES)
        .await
        .map_err(|err| BackupError::new(Stage::Promote, format!("read {LATEST_KEY}: {err}")))?;
    let mut rotated_previous = false;
    if let Some(current) = current
        && Pointer::parse(&current).is_some()
    {
        store
            .put(PREVIOUS_KEY, current, "application/json")
            .await
            .map_err(|err| {
                BackupError::new(Stage::Promote, format!("write {PREVIOUS_KEY}: {err}"))
            })?;
        rotated_previous = true;
    }

    // (4) Promote.
    store
        .put(LATEST_KEY, latest_json, "application/json")
        .await
        .map_err(|err| BackupError::new(Stage::Promote, format!("write {LATEST_KEY}: {err}")))?;

    // (5) Prune only what neither pointer, as now stored, names.
    let (pruned, prune_error) = match prune(store).await {
        Ok(pruned) => (pruned, None),
        Err((pruned, err)) => (pruned, Some(err)),
    };
    Ok(Published {
        latest,
        rotated_previous,
        pruned,
        prune_error,
    })
}

async fn upload_and_verify(
    store: &impl ObjectStore,
    objects: &[(&str, Vec<u8>, &str)],
) -> Result<(), BackupError> {
    for (object, bytes, _) in objects {
        store
            .put(object, bytes.clone(), "application/octet-stream")
            .await
            .map_err(|err| BackupError::new(Stage::Upload, format!("upload {object}: {err}")))?;
    }
    for (object, bytes, digest) in objects {
        let stored = store
            .get(object, bytes.len().saturating_add(1))
            .await
            .map_err(|err| BackupError::new(Stage::Verify, format!("read back {object}: {err}")))?
            .ok_or_else(|| {
                BackupError::new(Stage::Verify, format!("{object} is missing after upload"))
            })?;
        if sha256_hex(&stored) != *digest {
            return Err(BackupError::new(
                Stage::Verify,
                format!("{object} does not match its local SHA-256"),
            ));
        }
    }
    Ok(())
}

async fn prune(store: &impl ObjectStore) -> Result<Vec<String>, (Vec<String>, BackupError)> {
    let fail = |message: String| (Vec::new(), BackupError::new(Stage::Prune, message));
    let mut keep = BTreeSet::new();
    for pointer_key in [LATEST_KEY, PREVIOUS_KEY] {
        match store.get(pointer_key, MAX_POINTER_BYTES).await {
            Ok(Some(bytes)) => {
                let pointer = Pointer::parse(&bytes)
                    .ok_or_else(|| fail(format!("{pointer_key} is not a valid pointer")))?;
                keep.insert(pointer.db_key);
                keep.insert(pointer.manifest_key);
            }
            Ok(None) if pointer_key == PREVIOUS_KEY => {}
            Ok(None) => return Err(fail(format!("{pointer_key} is missing"))),
            Err(err) => return Err(fail(format!("read {pointer_key}: {err}"))),
        }
    }
    let listed = store
        .list(GENERATION_PREFIX)
        .await
        .map_err(|err| fail(format!("list {GENERATION_PREFIX}: {err}")))?;
    let mut pruned = Vec::new();
    for object in listed {
        if !object.starts_with(GENERATION_PREFIX) || keep.contains(&object) {
            continue;
        }
        if let Err(err) = store.delete(&object).await {
            return Err((
                pruned,
                BackupError::new(Stage::Prune, format!("delete {object}: {err}")),
            ));
        }
        pruned.push(object);
    }
    Ok(pruned)
}
