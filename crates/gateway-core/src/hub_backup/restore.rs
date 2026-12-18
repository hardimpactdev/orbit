//! The read side of a Hub backup, for `orbit-gateway hub-restore` on a new host.
//!
//! [`fetch`] reads exactly the generation the operator selected, decrypts and authenticates both
//! objects and checks every digest and size the pointer and manifest name. It reads nothing outside
//! [`GENERATION_PREFIX`] except the one selected pointer, never falls back from [`LATEST_KEY`] to
//! [`PREVIOUS_KEY`], and needs no SQLite database.

use std::fmt;

use zeroize::Zeroizing;

use super::{
    BackupKey, CIPHER, GENERATION_PREFIX, LATEST_KEY, MAGIC, MAX_POINTER_BYTES, Manifest,
    NONCE_BYTES, ObjectStore, POINTER_VERSION, PREVIOUS_KEY, Pointer, TAG_BYTES, decrypt,
    generation_db_key, generation_manifest_key, is_sha256_hex, sha256_hex,
};

/// Largest encrypted manifest a restore reads.
const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// The generation an operator chose. There is no default and no fallback between choices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// The generation `hub-backups/latest.json` names.
    Latest,
    /// The generation `hub-backups/previous.json` names.
    Previous,
    /// One generation by its `<utc-ts>-<sha256>` ID.
    Generation(String),
}

impl Selection {
    /// Parses `latest`, `previous` or a generation ID.
    ///
    /// # Errors
    /// A message naming the accepted forms when `raw` is none of them.
    pub fn parse(raw: &str) -> Result<Self, RestoreError> {
        match raw {
            "latest" => Ok(Self::Latest),
            "previous" => Ok(Self::Previous),
            id if is_generation_id(id) => Ok(Self::Generation(id.to_owned())),
            _ => Err(RestoreError::Selection),
        }
    }

    /// The pointer object this selection reads, if any.
    #[must_use]
    pub const fn pointer_key(&self) -> Option<&'static str> {
        match self {
            Self::Latest => Some(LATEST_KEY),
            Self::Previous => Some(PREVIOUS_KEY),
            Self::Generation(_) => None,
        }
    }
}

impl fmt::Display for Selection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Latest => f.write_str("latest"),
            Self::Previous => f.write_str("previous"),
            Self::Generation(id) => f.write_str(id),
        }
    }
}

/// Whether `id` has the `<YYYYMMDDTHHMMSSZ>-<sha256>` form [`super::publish`] writes, so it can
/// only name an object directly under [`GENERATION_PREFIX`].
#[must_use]
pub fn is_generation_id(id: &str) -> bool {
    let Some((stamp, digest)) = id.split_once('-') else {
        return false;
    };
    let stamp = stamp.as_bytes();
    stamp.len() == 16
        && stamp[8] == b'T'
        && stamp[15] == b'Z'
        && stamp[..8].iter().all(u8::is_ascii_digit)
        && stamp[9..15].iter().all(u8::is_ascii_digit)
        && is_sha256_hex(digest)
}

/// Why a restore refused the selected generation. Never carries key, credential or plaintext.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum RestoreError {
    /// `--generation` is not `latest`, `previous` or a generation ID.
    Selection,
    /// The selected pointer does not exist.
    PointerMissing(&'static str),
    /// The pointer names a schema version this binary does not know.
    PointerVersion { key: &'static str, version: u64 },
    /// The pointer is not a valid version-1 pointer.
    PointerInvalid(&'static str),
    /// An object the generation needs does not exist.
    ObjectMissing(String),
    /// Reading from S3 failed. The message is already sanitized by `S3Error`'s `Display`.
    Storage { key: String, message: String },
    /// An object failed decryption or authentication.
    Decrypt { key: String, message: String },
    /// The manifest does not describe the selected generation.
    Manifest(String),
    /// A digest or size differs from the one recorded for it.
    Mismatch(String),
}

impl fmt::Display for RestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Selection => f.write_str(
                "--generation must be latest, previous or a backup ID such as 20261218T140000Z-<sha256>",
            ),
            Self::PointerMissing(key) => write!(f, "{key} does not exist"),
            Self::PointerVersion { key, version } => write!(
                f,
                "{key} has pointer version {version}; this orbit-gateway reads only version {POINTER_VERSION}"
            ),
            Self::PointerInvalid(key) => write!(f, "{key} is not a valid Hub backup pointer"),
            Self::ObjectMissing(key) => write!(f, "{key} does not exist"),
            Self::Storage { key, message } => write!(f, "read {key}: {message}"),
            Self::Decrypt { key, message } => write!(f, "{key}: {message}"),
            Self::Manifest(message) => write!(f, "manifest: {message}"),
            Self::Mismatch(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for RestoreError {}

/// A verified, decrypted generation.
pub struct Fetched {
    /// The selected pointer, when the selection was `latest` or `previous`.
    pub pointer: Option<Pointer>,
    /// The decrypted manifest.
    pub manifest: Manifest,
    /// The decrypted SQLite file, matching `manifest.snapshot_sha256` and `snapshot_bytes`.
    pub database: Zeroizing<Vec<u8>>,
}

impl fmt::Debug for Fetched {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Fetched")
            .field("pointer", &self.pointer)
            .field("manifest", &self.manifest)
            .field("database", &format_args!("<{} bytes>", self.database.len()))
            .finish()
    }
}

/// Parses a pointer strictly, telling an unknown version apart from a malformed pointer.
///
/// # Errors
/// [`RestoreError::PointerVersion`] for any version other than [`POINTER_VERSION`],
/// [`RestoreError::PointerInvalid`] for anything else [`Pointer::parse`] refuses.
pub fn parse_pointer(key: &'static str, bytes: &[u8]) -> Result<Pointer, RestoreError> {
    let version = serde_json::from_slice::<serde_json::Value>(bytes)
        .map_err(|_| RestoreError::PointerInvalid(key))?
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .ok_or(RestoreError::PointerInvalid(key))?;
    if version != u64::from(POINTER_VERSION) {
        return Err(RestoreError::PointerVersion { key, version });
    }
    let pointer = Pointer::parse(bytes).ok_or(RestoreError::PointerInvalid(key))?;
    if !is_generation_id(&pointer.generation) {
        return Err(RestoreError::PointerInvalid(key));
    }
    Ok(pointer)
}

async fn get(
    store: &impl ObjectStore,
    key: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, RestoreError> {
    // Only the two pointers and objects directly below the generation prefix are ever read.
    debug_assert!(key == LATEST_KEY || key == PREVIOUS_KEY || key.starts_with(GENERATION_PREFIX));
    store
        .get(key, max_bytes)
        .await
        .map_err(|err| RestoreError::Storage {
            key: key.to_owned(),
            message: err.to_string(),
        })?
        .ok_or_else(|| RestoreError::ObjectMissing(key.to_owned()))
}

/// Downloads, decrypts and verifies the selected generation.
///
/// Checks, in order: the pointer's version and form; the encrypted manifest's SHA-256 against the
/// pointer; manifest authentication; that the manifest names the same generation, snapshot key,
/// digest and cipher; the encrypted snapshot's SHA-256 against the generation ID, pointer and
/// manifest and its size against the pointer and the manifest's plaintext size; snapshot
/// authentication; and the plaintext's SHA-256 and size against the manifest.
///
/// # Errors
/// A [`RestoreError`] for the first check that fails. Nothing is returned for a generation that
/// fails any check.
pub async fn fetch(
    store: &impl ObjectStore,
    key: &BackupKey,
    selection: &Selection,
) -> Result<Fetched, RestoreError> {
    let (pointer, generation) = match selection.pointer_key() {
        Some(pointer_key) => {
            let bytes = match store.get(pointer_key, MAX_POINTER_BYTES).await {
                Ok(Some(bytes)) => bytes,
                Ok(None) => return Err(RestoreError::PointerMissing(pointer_key)),
                Err(err) => {
                    return Err(RestoreError::Storage {
                        key: pointer_key.to_owned(),
                        message: err.to_string(),
                    });
                }
            };
            let pointer = parse_pointer(pointer_key, &bytes)?;
            let generation = pointer.generation.clone();
            (Some(pointer), generation)
        }
        None => match selection {
            Selection::Generation(id) if is_generation_id(id) => (None, id.clone()),
            _ => return Err(RestoreError::Selection),
        },
    };
    let db_key = generation_db_key(&generation);
    let manifest_key = generation_manifest_key(&generation);
    // The generation ID ends in the encrypted snapshot's digest.
    let id_digest = generation
        .rsplit_once('-')
        .map(|(_, digest)| digest.to_owned())
        .unwrap_or_default();

    let encrypted_manifest = get(store, &manifest_key, MAX_MANIFEST_BYTES).await?;
    if let Some(pointer) = &pointer
        && sha256_hex(&encrypted_manifest) != pointer.manifest_sha256
    {
        return Err(RestoreError::Mismatch(format!(
            "{manifest_key} does not match the SHA-256 its pointer names"
        )));
    }
    let manifest_json = decrypt(key, &encrypted_manifest).map_err(|err| RestoreError::Decrypt {
        key: manifest_key.clone(),
        message: err.to_string(),
    })?;
    let manifest: Manifest = serde_json::from_slice(&manifest_json)
        .map_err(|_| RestoreError::Manifest("not a Hub backup manifest".into()))?;
    if manifest.version != POINTER_VERSION {
        return Err(RestoreError::Manifest(format!(
            "version {} is not {POINTER_VERSION}",
            manifest.version
        )));
    }
    if manifest.generation != generation
        || manifest.db_key != db_key
        || manifest.db_sha256 != id_digest
        || manifest.cipher != CIPHER
    {
        return Err(RestoreError::Manifest(format!(
            "it does not describe generation {generation}"
        )));
    }
    if manifest.integrity_check != "ok" {
        return Err(RestoreError::Manifest(
            "the snapshot did not pass PRAGMA integrity_check when it was taken".into(),
        ));
    }
    let encrypted_len = usize::try_from(manifest.snapshot_bytes)
        .ok()
        .and_then(|n| n.checked_add(MAGIC.len() + NONCE_BYTES + TAG_BYTES))
        .ok_or_else(|| RestoreError::Manifest("the snapshot size is out of range".into()))?;
    if let Some(pointer) = &pointer
        && (pointer.db_sha256 != id_digest || pointer.db_bytes != encrypted_len as u64)
    {
        return Err(RestoreError::Mismatch(format!(
            "the pointer and manifest of {generation} disagree on the snapshot"
        )));
    }

    let encrypted_db = get(store, &db_key, encrypted_len.saturating_add(1)).await?;
    if encrypted_db.len() != encrypted_len {
        return Err(RestoreError::Mismatch(format!(
            "{db_key} is {} bytes, not {encrypted_len}",
            encrypted_db.len()
        )));
    }
    if sha256_hex(&encrypted_db) != id_digest {
        return Err(RestoreError::Mismatch(format!(
            "{db_key} does not match the SHA-256 in its backup ID"
        )));
    }
    let database = decrypt(key, &encrypted_db).map_err(|err| RestoreError::Decrypt {
        key: db_key.clone(),
        message: err.to_string(),
    })?;
    if database.len() as u64 != manifest.snapshot_bytes
        || sha256_hex(&database) != manifest.snapshot_sha256
    {
        return Err(RestoreError::Mismatch(format!(
            "the decrypted {db_key} does not match its manifest"
        )));
    }
    Ok(Fetched {
        pointer,
        manifest,
        database,
    })
}
