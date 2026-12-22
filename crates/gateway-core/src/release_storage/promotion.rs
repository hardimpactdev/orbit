//! Durable promotion of verified release manifests (7B-3).
//!
//! `release_manifests` keeps every candidate the Hub promoted as its exact bytes, so the promotion
//! digest stays the SHA-256 of what CI emitted and what the Hub publishes. `release_promotion` is the
//! single active pointer: it moves only from the predecessor a candidate binds (predecessor fencing),
//! in one transaction, and keeps the promotion it replaced as the previous known-good rollback
//! reference. Retrying the promotion of the active candidate is a no-op that reports it as already
//! active.
//!
//! This store checks the digests it is given and the fence. The manifest's rules are checked before:
//! `orbit_gateway_projects::github::release::manifest::verify`. A refused or stale candidate leaves
//! the active promotion exactly as it was.

use std::fmt;

use chrono::{DateTime, Utc};
use data_encoding::HEXLOWER;
use sha2::{Digest as _, Sha256};

use crate::db::{self, opt_time, time, ts};

/// Renamed schema-1 artifacts (legacy ID, harmonized ID, harmonized component).
/// Storage pins and manifest verification must agree on each logical build.
pub const RENAMED_ARTIFACTS: [(&str, &str, &str); 6] = [
    ("commander-darwin-arm64", "conn-darwin-arm64", "conn"),
    ("commander-ios-arm64", "conn-ios-arm64", "conn"),
    (
        "station-darwin-arm64",
        "conn-server-darwin-arm64",
        "conn-server",
    ),
    (
        "station-linux-x86_64",
        "conn-server-linux-x86_64",
        "conn-server",
    ),
    ("technician-darwin-arm64", "agent-darwin-arm64", "agent"),
    ("technician-linux-x86_64", "agent-linux-x86_64", "agent"),
];

/// Stable key for comparing verified builds across manifests and looking up their storage pins.
#[must_use]
pub fn logical_artifact(id: &str) -> &str {
    RENAMED_ARTIFACTS
        .iter()
        .find(|(_, new, _)| *new == id)
        .map_or(id, |(old, ..)| old)
}

/// A verified candidate to promote.
#[derive(Clone, Copy, Debug)]
pub struct NewPromotion<'a> {
    /// The candidate's exact bytes.
    pub manifest: &'a [u8],
    /// Their SHA-256: the promotion digest.
    pub sha256: &'a str,
    pub evidence: &'a [u8],
    pub evidence_sha256: &'a str,
    pub version: &'a str,
    pub source_commit: &'a str,
    /// The promotion digest the candidate binds as its predecessor (None for a bootstrap).
    pub previous_sha256: Option<&'a str>,
}

/// A stored, immutable promoted manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredManifest {
    pub sha256: String,
    pub manifest: Vec<u8>,
    pub evidence_sha256: String,
    pub evidence: Vec<u8>,
    pub version: String,
    pub source_commit: String,
    pub previous_sha256: Option<String>,
    pub verified_at: DateTime<Utc>,
}

/// The active promotion pointer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivePromotion {
    pub active_sha256: String,
    /// The promotion the active one replaced: the previous known-good release.
    pub rollback_sha256: Option<String>,
    /// Counts every advance of the pointer.
    pub generation: i64,
    pub promoted_at: DateTime<Utc>,
}

/// What [`promote`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromotionOutcome {
    /// The pointer advanced to the candidate.
    Promoted(ActivePromotion),
    /// The candidate was already active (an identical retry); nothing changed.
    AlreadyActive(ActivePromotion),
}

impl PromotionOutcome {
    #[must_use]
    pub const fn active(&self) -> &ActivePromotion {
        match self {
            Self::Promoted(active) | Self::AlreadyActive(active) => active,
        }
    }
}

/// Why a promotion was refused. The active promotion is unchanged in every case.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromotionError {
    /// The digests or fields do not describe the given bytes.
    Invalid(String),
    /// The candidate binds another predecessor than the active promotion: it was built on a release
    /// that is no longer active, or another promotion advanced the pointer first.
    StalePredecessor {
        expected: Option<String>,
        active: Option<String>,
    },
    /// A manifest with this digest is stored with other bytes or bindings.
    ImmutableConflict(String),
    Database(String),
}

impl PromotionError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Invalid(_) => "release_promotion.invalid",
            Self::StalePredecessor { .. } => "release_promotion.stale_predecessor",
            Self::ImmutableConflict(_) => "release_promotion.immutable_conflict",
            Self::Database(_) => "release_promotion.database",
        }
    }
}

impl fmt::Display for PromotionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) | Self::ImmutableConflict(message) | Self::Database(message) => {
                write!(f, "{}: {message}", self.code())
            }
            Self::StalePredecessor { expected, active } => write!(
                f,
                "{}: the candidate follows {}, but the active promotion is {}",
                self.code(),
                expected.as_deref().unwrap_or("no promotion (bootstrap)"),
                active.as_deref().unwrap_or("none")
            ),
        }
    }
}

impl std::error::Error for PromotionError {}

fn database(error: impl fmt::Display) -> PromotionError {
    PromotionError::Database(error.to_string())
}

fn sha256_hex(bytes: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(bytes))
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate(new: &NewPromotion<'_>) -> Result<(), PromotionError> {
    if sha256_hex(new.manifest) != new.sha256 {
        return Err(PromotionError::Invalid(
            "the manifest bytes do not have the promotion digest".into(),
        ));
    }
    if sha256_hex(new.evidence) != new.evidence_sha256 {
        return Err(PromotionError::Invalid(
            "the evidence bytes do not have the bound digest".into(),
        ));
    }
    if std::str::from_utf8(new.manifest).is_err() || std::str::from_utf8(new.evidence).is_err() {
        return Err(PromotionError::Invalid(
            "manifest and evidence must be UTF-8 JSON".into(),
        ));
    }
    if !is_hex(new.source_commit, 40) || new.version.is_empty() {
        return Err(PromotionError::Invalid(
            "a full source commit and a version are required".into(),
        ));
    }
    if new
        .previous_sha256
        .is_some_and(|p| !is_hex(p, 64) || p == new.sha256)
    {
        return Err(PromotionError::Invalid(
            "the predecessor digest is not another SHA-256".into(),
        ));
    }
    Ok(())
}

/// Promotes a verified candidate: stores its bytes and advances the active pointer from the predecessor
/// it binds, atomically. An identical retry of the active candidate is [`PromotionOutcome::AlreadyActive`].
pub async fn promote(
    new: &NewPromotion<'_>,
    now: DateTime<Utc>,
) -> Result<PromotionOutcome, PromotionError> {
    validate(new)?;
    let mut refusal = None;
    let result = db::transaction(async |_| {
        let outcome = promote_within(new, now).await;
        match outcome {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                refusal = Some(error);
                Err(laravel::Error::msg("release promotion refused"))
            }
        }
    })
    .await;
    match (result, refusal) {
        (Ok(outcome), _) => Ok(outcome),
        (Err(_), Some(refusal)) => Err(refusal),
        (Err(error), None) => Err(database(error)),
    }
}

/// The promotion's steps, inside the caller's transaction; an error rolls every write back.
async fn promote_within(
    new: &NewPromotion<'_>,
    now: DateTime<Utc>,
) -> Result<PromotionOutcome, PromotionError> {
    let current = active().await?;
    if let Some(current) = &current
        && current.active_sha256 == new.sha256
    {
        same_as_stored(new).await?;
        return Ok(PromotionOutcome::AlreadyActive(current.clone()));
    }
    let active_sha256 = current.as_ref().map(|c| c.active_sha256.as_str());
    if active_sha256 != new.previous_sha256 {
        return Err(PromotionError::StalePredecessor {
            expected: new.previous_sha256.map(str::to_owned),
            active: active_sha256.map(str::to_owned),
        });
    }
    store(new, now).await?;
    let stamp = ts(now);
    let moved = match &current {
        None => db::sql(
            "INSERT INTO release_promotion (id, active_sha256, rollback_sha256, generation, promoted_at)
             VALUES (1, ?1, NULL, 1, ?2)
             ON CONFLICT (id) DO NOTHING",
        )
        .map_err(database)?
        .bind(new.sha256)
        .bind(stamp.as_str())
        .update()
        .await
        .map_err(database)?,
        Some(current) => db::sql(
            "UPDATE release_promotion
             SET active_sha256 = ?1, rollback_sha256 = active_sha256,
                 generation = generation + 1, promoted_at = ?2
             WHERE id = 1 AND active_sha256 = ?3 AND generation = ?4",
        )
        .map_err(database)?
        .bind(new.sha256)
        .bind(stamp.as_str())
        .bind(current.active_sha256.as_str())
        .bind(current.generation)
        .update()
        .await
        .map_err(database)?,
    };
    if moved != 1 {
        let now_active = active().await?.map(|a| a.active_sha256);
        return Err(PromotionError::StalePredecessor {
            expected: new.previous_sha256.map(str::to_owned),
            active: now_active,
        });
    }
    // The new promotion awaits its baseline publication; an older one still unpublished is
    // superseded, so a late retry can never move the CI baseline back to it.
    db::sql(
        "UPDATE release_promotion_publications SET superseded_at = ?1, updated_at = ?1
         WHERE superseded_at IS NULL AND variable_published_at IS NULL AND sha256 <> ?2",
    )
    .map_err(database)?
    .bind(stamp.as_str())
    .bind(new.sha256)
    .update()
    .await
    .map_err(database)?;
    db::sql(
        "INSERT INTO release_promotion_publications (sha256, updated_at) VALUES (?1, ?2)
         ON CONFLICT (sha256) DO NOTHING",
    )
    .map_err(database)?
    .bind(new.sha256)
    .bind(stamp.as_str())
    .update()
    .await
    .map_err(database)?;
    let promoted = active()
        .await?
        .ok_or_else(|| database("the promotion pointer is missing after it moved"))?;
    Ok(PromotionOutcome::Promoted(promoted))
}

/// Stores the candidate's bytes once; a stored manifest with this digest must match exactly.
async fn store(new: &NewPromotion<'_>, now: DateTime<Utc>) -> Result<(), PromotionError> {
    if stored(new.sha256).await?.is_some() {
        return same_as_stored(new).await;
    }
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    db::sql(
        "INSERT INTO release_manifests
            (sha256, manifest, evidence_sha256, evidence, version, source_commit, previous_sha256, verified_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )
    .map_err(database)?
    .bind(new.sha256)
    .bind(text(new.manifest))
    .bind(new.evidence_sha256)
    .bind(text(new.evidence))
    .bind(new.version)
    .bind(new.source_commit)
    .bind(new.previous_sha256)
    .bind(ts(now))
    .update()
    .await
    .map_err(database)?;
    Ok(())
}

async fn same_as_stored(new: &NewPromotion<'_>) -> Result<(), PromotionError> {
    let Some(stored) = stored(new.sha256).await? else {
        return Err(database("the active manifest is not stored"));
    };
    if stored.manifest != new.manifest
        || stored.evidence_sha256 != new.evidence_sha256
        || stored.evidence != new.evidence
        || stored.version != new.version
        || stored.source_commit != new.source_commit
        || stored.previous_sha256.as_deref() != new.previous_sha256
    {
        return Err(PromotionError::ImmutableConflict(format!(
            "release manifest {} is stored with other bytes or bindings",
            new.sha256
        )));
    }
    Ok(())
}

/// The active promotion pointer, or None while the Hub holds no promotion.
pub async fn active() -> Result<Option<ActivePromotion>, PromotionError> {
    let row = db::sql(
        "SELECT active_sha256, rollback_sha256, generation, promoted_at
         FROM release_promotion WHERE id = 1",
    )
    .map_err(database)?
    .select_one()
    .await
    .map_err(database)?;
    row.map(|row| {
        Ok(ActivePromotion {
            active_sha256: row.try_get(0).map_err(database)?,
            rollback_sha256: row.try_get(1).map_err(database)?,
            generation: row.try_get(2).map_err(database)?,
            promoted_at: time(&row, 3).map_err(database)?,
        })
    })
    .transpose()
}

/// A stored promoted manifest by its promotion digest.
pub async fn stored(sha256: &str) -> Result<Option<StoredManifest>, PromotionError> {
    let row = db::sql(
        "SELECT sha256, manifest, evidence_sha256, evidence, version, source_commit, previous_sha256, verified_at
         FROM release_manifests WHERE sha256 = ?1",
    )
    .map_err(database)?
    .bind(sha256)
    .select_one()
    .await
    .map_err(database)?;
    row.map(|row| {
        Ok(StoredManifest {
            sha256: row.try_get(0).map_err(database)?,
            manifest: row.try_get::<String>(1).map_err(database)?.into_bytes(),
            evidence_sha256: row.try_get(2).map_err(database)?,
            evidence: row.try_get::<String>(3).map_err(database)?.into_bytes(),
            version: row.try_get(4).map_err(database)?,
            source_commit: row.try_get(5).map_err(database)?,
            previous_sha256: row.try_get(6).map_err(database)?,
            verified_at: time(&row, 7).map_err(database)?,
        })
    })
    .transpose()
}

/// The active promoted manifest, the baseline the next candidate is verified against.
pub async fn active_manifest() -> Result<Option<StoredManifest>, PromotionError> {
    match active().await? {
        Some(active) => stored(&active.active_sha256).await,
        None => Ok(None),
    }
}

/// The previous known-good promoted manifest the active one replaced.
pub async fn rollback_manifest() -> Result<Option<StoredManifest>, PromotionError> {
    match active().await?.and_then(|a| a.rollback_sha256) {
        Some(sha256) => stored(&sha256).await,
        None => Ok(None),
    }
}

/// Where publishing a promotion as the trusted CI baseline stands (`tools/ci-plan/github.py`
/// `release_base`): the content-addressed manifest asset on `releases-promoted` first, then the
/// `ORBIT_PROMOTED_RELEASE_SHA256` repository variable. The variable never names a promotion whose
/// asset was not uploaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Publication {
    pub sha256: String,
    pub asset_published_at: Option<DateTime<Utc>>,
    pub variable_published_at: Option<DateTime<Utc>>,
    /// Why the last attempt stopped and what it needs, such as a GitHub App permission.
    pub attention_code: Option<String>,
    pub attention_message: Option<String>,
    /// A newer promotion replaced this one before its variable was written; it is never published.
    pub superseded_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

impl Publication {
    /// The baseline names this promotion.
    #[must_use]
    pub const fn published(&self) -> bool {
        self.variable_published_at.is_some()
    }

    /// Publication still owes a step: the promotion is in flight.
    #[must_use]
    pub const fn in_flight(&self) -> bool {
        !self.published() && self.superseded_at.is_none()
    }
}

fn publication_row(row: &laravel::db::Row) -> Result<Publication, PromotionError> {
    Ok(Publication {
        sha256: row.try_get(0).map_err(database)?,
        asset_published_at: opt_time(row, 1).map_err(database)?,
        variable_published_at: opt_time(row, 2).map_err(database)?,
        attention_code: row.try_get(3).map_err(database)?,
        attention_message: row.try_get(4).map_err(database)?,
        superseded_at: opt_time(row, 5).map_err(database)?,
        updated_at: time(row, 6).map_err(database)?,
    })
}

/// The baseline publication of the promotion `sha256`.
pub async fn publication(sha256: &str) -> Result<Option<Publication>, PromotionError> {
    db::sql(
        "SELECT sha256, asset_published_at, variable_published_at, attention_code,
                attention_message, superseded_at, updated_at
         FROM release_promotion_publications WHERE sha256 = ?1",
    )
    .map_err(database)?
    .bind(sha256)
    .select_one()
    .await
    .map_err(database)?
    .map(|row| publication_row(&row))
    .transpose()
}

/// The promoted manifests still in flight: those whose baseline publication is unfinished, and the
/// one the published baseline names, which CI runs may still be building candidates from.
pub async fn in_flight_manifests() -> Result<Vec<StoredManifest>, PromotionError> {
    let rows = db::sql(
        "SELECT sha256 FROM release_promotion_publications
         WHERE variable_published_at IS NULL AND superseded_at IS NULL
         UNION
         SELECT sha256 FROM (
             SELECT sha256 FROM release_promotion_publications
             WHERE variable_published_at IS NOT NULL
             ORDER BY variable_published_at DESC LIMIT 1
         )
         ORDER BY sha256",
    )
    .map_err(database)?
    .select()
    .await
    .map_err(database)?;
    let mut manifests = Vec::new();
    for row in rows {
        let sha256: String = row.try_get(0).map_err(database)?;
        if let Some(manifest) = stored(&sha256).await? {
            manifests.push(manifest);
        }
    }
    Ok(manifests)
}

/// Records the step that finished, clearing any attention; or the attention a step needs.
#[derive(Clone, Copy, Debug)]
pub enum PublicationStep<'a> {
    /// The manifest asset is on `releases-promoted` with the promotion digest.
    AssetPublished,
    /// The repository variable names the promotion.
    VariablePublished,
    /// The last attempt stopped; the earlier finished steps stay recorded.
    Attention { code: &'a str, message: &'a str },
}

/// Records a publication step of the promotion `sha256`. The variable is only recorded after the
/// asset, and only for a promotion that is still the active one.
pub async fn record_publication(
    sha256: &str,
    step: PublicationStep<'_>,
    now: DateTime<Utc>,
) -> Result<Publication, PromotionError> {
    let stamp = ts(now);
    let changed = match step {
        PublicationStep::AssetPublished => db::sql(
            "UPDATE release_promotion_publications
             SET asset_published_at = coalesce(asset_published_at, ?2),
                 attention_code = NULL, attention_message = NULL, updated_at = ?2
             WHERE sha256 = ?1",
        )
        .map_err(database)?
        .bind(sha256)
        .bind(stamp.as_str())
        .update()
        .await
        .map_err(database)?,
        PublicationStep::VariablePublished => db::sql(
            "UPDATE release_promotion_publications
             SET variable_published_at = coalesce(variable_published_at, ?2),
                 attention_code = NULL, attention_message = NULL, updated_at = ?2
             WHERE sha256 = ?1 AND asset_published_at IS NOT NULL AND superseded_at IS NULL
               AND sha256 = (SELECT active_sha256 FROM release_promotion WHERE id = 1)",
        )
        .map_err(database)?
        .bind(sha256)
        .bind(stamp.as_str())
        .update()
        .await
        .map_err(database)?,
        PublicationStep::Attention { code, message } => db::sql(
            "UPDATE release_promotion_publications
             SET attention_code = ?2, attention_message = ?3, updated_at = ?4
             WHERE sha256 = ?1",
        )
        .map_err(database)?
        .bind(sha256)
        .bind(code)
        .bind(message)
        .bind(stamp.as_str())
        .update()
        .await
        .map_err(database)?,
    };
    if changed != 1 {
        return Err(PromotionError::Invalid(format!(
            "release manifest {sha256} has no publication this step can record"
        )));
    }
    publication(sha256)
        .await?
        .ok_or_else(|| database("the publication vanished after it was recorded"))
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;

    use super::*;

    const S0: &str = "a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0";
    const S1: &str = "b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1";
    const S2: &str = "c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2";

    /// A candidate's bytes and evidence; `previous` is the predecessor's promotion digest.
    struct Candidate {
        manifest: Vec<u8>,
        sha256: String,
        evidence: Vec<u8>,
        evidence_sha256: String,
        version: &'static str,
        source: &'static str,
        previous: Option<String>,
    }

    impl Candidate {
        fn new(version: &'static str, source: &'static str, previous: Option<&Candidate>) -> Self {
            let previous = previous.map(|p| p.sha256.clone());
            let evidence = format!("{{\"version\": \"{version}\"}}\n").into_bytes();
            let manifest = format!(
                "{{\n  \"previous\": {:?},\n  \"source_commit\": \"{source}\",\n  \"version\": \"{version}\"\n}}\n",
                previous.as_deref().unwrap_or("null")
            )
            .into_bytes();
            Self {
                sha256: sha256_hex(&manifest),
                evidence_sha256: sha256_hex(&evidence),
                manifest,
                evidence,
                version,
                source,
                previous,
            }
        }

        fn promotion(&self) -> NewPromotion<'_> {
            NewPromotion {
                manifest: &self.manifest,
                sha256: &self.sha256,
                evidence: &self.evidence,
                evidence_sha256: &self.evidence_sha256,
                version: self.version,
                source_commit: self.source,
                previous_sha256: self.previous.as_deref(),
            }
        }
    }

    fn at(minute: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 19, 12, minute, 0)
            .single()
            .unwrap()
    }

    #[tokio::test]
    async fn release_storage_promotion_advances_from_its_predecessor_and_keeps_rollback() {
        crate::testing::testing()
            .scope(async || {
                assert_eq!(active().await.unwrap(), None);
                let first = Candidate::new("1.0.0", S0, None);
                let promoted = promote(&first.promotion(), at(0)).await.unwrap();
                assert!(matches!(promoted, PromotionOutcome::Promoted(_)));
                assert_eq!(
                    *promoted.active(),
                    ActivePromotion {
                        active_sha256: first.sha256.clone(),
                        rollback_sha256: None,
                        generation: 1,
                        promoted_at: at(0),
                    }
                );

                let second = Candidate::new("1.0.1", S1, Some(&first));
                let promoted = promote(&second.promotion(), at(1)).await.unwrap();
                let active_now = promoted.active();
                assert_eq!(active_now.active_sha256, second.sha256);
                assert_eq!(
                    active_now.rollback_sha256.as_deref(),
                    Some(first.sha256.as_str())
                );
                assert_eq!(active_now.generation, 2);

                // The stored bytes are exactly what was promoted, so the promotion digest stays theirs.
                let stored = active_manifest().await.unwrap().unwrap();
                assert_eq!(stored.manifest, second.manifest);
                assert_eq!(sha256_hex(&stored.manifest), second.sha256);
                assert_eq!(
                    stored.previous_sha256.as_deref(),
                    Some(first.sha256.as_str())
                );
                let rollback = rollback_manifest().await.unwrap().unwrap();
                assert_eq!(rollback.manifest, first.manifest);
            })
            .await;
    }

    #[tokio::test]
    async fn release_storage_promotion_retry_is_idempotent_and_stale_candidates_change_nothing() {
        crate::testing::testing()
            .scope(async || {
                let first = Candidate::new("1.0.0", S0, None);
                promote(&first.promotion(), at(0)).await.unwrap();
                let second = Candidate::new("1.0.1", S1, Some(&first));
                promote(&second.promotion(), at(1)).await.unwrap();
                let before = active().await.unwrap().unwrap();

                // An identical retry reports the active promotion and changes nothing.
                let retry = promote(&second.promotion(), at(5)).await.unwrap();
                assert_eq!(retry, PromotionOutcome::AlreadyActive(before.clone()));

                // A candidate built on the release before the active one is stale.
                let stale = Candidate::new("1.0.2", S2, Some(&first));
                let refused = promote(&stale.promotion(), at(6)).await.unwrap_err();
                assert_eq!(
                    refused,
                    PromotionError::StalePredecessor {
                        expected: Some(first.sha256.clone()),
                        active: Some(second.sha256.clone()),
                    }
                );
                // So is a second bootstrap, and re-promoting the earlier release by its old binding.
                let bootstrap = Candidate::new("2.0.0", S2, None);
                assert!(matches!(
                    promote(&bootstrap.promotion(), at(7)).await,
                    Err(PromotionError::StalePredecessor { .. })
                ));
                assert!(matches!(
                    promote(&first.promotion(), at(8)).await,
                    Err(PromotionError::StalePredecessor { .. })
                ));
                assert_eq!(active().await.unwrap().unwrap(), before);
                assert_eq!(
                    stored(&stale.sha256).await.unwrap(),
                    None,
                    "a refused candidate is not stored"
                );

                // Bytes that are not the digest, or evidence that is not the bound one, are refused.
                let mut tampered = Candidate::new("1.0.2", S2, Some(&second));
                tampered.manifest.push(b' ');
                assert!(matches!(
                    promote(&tampered.promotion(), at(9)).await,
                    Err(PromotionError::Invalid(_))
                ));
                let mut unbound = Candidate::new("1.0.2", S2, Some(&second));
                unbound.evidence = b"{}\n".to_vec();
                assert!(matches!(
                    promote(&unbound.promotion(), at(9)).await,
                    Err(PromotionError::Invalid(_))
                ));
                // A retry of the active digest with other bindings is a conflict, not a promotion.
                let mut rebound = Candidate::new("1.0.1", S1, Some(&first));
                rebound.version = "9.9.9";
                assert!(matches!(
                    promote(&rebound.promotion(), at(9)).await,
                    Err(PromotionError::ImmutableConflict(_))
                ));
                assert_eq!(active().await.unwrap().unwrap(), before);

                // Stored manifests never change.
                let update = db::sql("UPDATE release_manifests SET version = 'x'")
                    .unwrap()
                    .statement()
                    .await;
                assert!(
                    update
                        .unwrap_err()
                        .to_string()
                        .contains("release_manifest.immutable")
                );
            })
            .await;
    }

    #[tokio::test]
    async fn release_storage_concurrent_promotions_of_one_predecessor_advance_once() {
        crate::testing::testing()
            .scope(async || {
                let first = Candidate::new("1.0.0", S0, None);
                promote(&first.promotion(), at(0)).await.unwrap();
                let left = Candidate::new("1.0.1", S1, Some(&first));
                let right = Candidate::new("1.0.2", S2, Some(&first));
                let (left_new, right_new) = (left.promotion(), right.promotion());
                let (a, b) = tokio::join!(promote(&left_new, at(1)), promote(&right_new, at(1)),);
                let winners = [&a, &b]
                    .iter()
                    .filter(|r| matches!(r, Ok(PromotionOutcome::Promoted(_))))
                    .count();
                assert_eq!(winners, 1, "{a:?} {b:?}");
                assert!(
                    [&a, &b]
                        .iter()
                        .any(|r| matches!(r, Err(PromotionError::StalePredecessor { .. })))
                );
                let active_now = active().await.unwrap().unwrap();
                assert_eq!(active_now.generation, 2);
                assert_eq!(
                    active_now.rollback_sha256.as_deref(),
                    Some(first.sha256.as_str())
                );

                // Concurrent bootstraps: one wins.
                db::sql("DELETE FROM release_promotion")
                    .unwrap()
                    .statement()
                    .await
                    .unwrap();
                let one = Candidate::new("3.0.0", S1, None);
                let two = Candidate::new("3.0.1", S2, None);
                let (one_new, two_new) = (one.promotion(), two.promotion());
                let (a, b) = tokio::join!(promote(&one_new, at(2)), promote(&two_new, at(2)),);
                assert_eq!(
                    [a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count(),
                    1,
                    "{a:?} {b:?}"
                );
            })
            .await;
    }

    #[tokio::test]
    async fn release_storage_publication_writes_the_variable_only_after_the_asset() {
        crate::testing::testing()
            .scope(async || {
                let first = Candidate::new("1.0.0", S0, None);
                promote(&first.promotion(), at(0)).await.unwrap();
                let fresh = publication(&first.sha256).await.unwrap().unwrap();
                assert!(fresh.in_flight());
                assert_eq!(fresh.asset_published_at, None);

                // The variable cannot be recorded before the asset.
                assert!(matches!(
                    record_publication(&first.sha256, PublicationStep::VariablePublished, at(1))
                        .await,
                    Err(PromotionError::Invalid(_))
                ));
                record_publication(&first.sha256, PublicationStep::AssetPublished, at(1))
                    .await
                    .unwrap();
                let waiting = record_publication(
                    &first.sha256,
                    PublicationStep::Attention {
                        code: "release_promotion.github_permission_required",
                        message: "GitHub App needs the repository Variables (write) permission",
                    },
                    at(2),
                )
                .await
                .unwrap();
                // The attention keeps the uploaded asset and the promotion stays in flight.
                assert_eq!(waiting.asset_published_at, Some(at(1)));
                assert_eq!(
                    waiting.attention_code.as_deref(),
                    Some("release_promotion.github_permission_required")
                );
                assert!(waiting.in_flight());
                assert_eq!(active().await.unwrap().unwrap().active_sha256, first.sha256);

                let published =
                    record_publication(&first.sha256, PublicationStep::VariablePublished, at(3))
                        .await
                        .unwrap();
                assert!(published.published());
                assert_eq!(published.attention_code, None);
                assert_eq!(published.asset_published_at, Some(at(1)));
            })
            .await;
    }

    #[tokio::test]
    async fn release_storage_newer_promotion_supersedes_an_unpublished_one() {
        crate::testing::testing()
            .scope(async || {
                let first = Candidate::new("1.0.0", S0, None);
                promote(&first.promotion(), at(0)).await.unwrap();
                record_publication(&first.sha256, PublicationStep::AssetPublished, at(1))
                    .await
                    .unwrap();
                record_publication(&first.sha256, PublicationStep::VariablePublished, at(1))
                    .await
                    .unwrap();
                let second = Candidate::new("1.0.1", S1, Some(&first));
                promote(&second.promotion(), at(2)).await.unwrap();
                record_publication(&second.sha256, PublicationStep::AssetPublished, at(3))
                    .await
                    .unwrap();
                let third = Candidate::new("1.0.2", S2, Some(&second));
                promote(&third.promotion(), at(4)).await.unwrap();

                // The second never reached the variable: superseded, so a late retry cannot move the
                // baseline back to it.
                let second_now = publication(&second.sha256).await.unwrap().unwrap();
                assert_eq!(second_now.superseded_at, Some(at(4)));
                assert!(!second_now.in_flight());
                assert!(matches!(
                    record_publication(&second.sha256, PublicationStep::VariablePublished, at(5))
                        .await,
                    Err(PromotionError::Invalid(_))
                ));
                // The published first one is not superseded: it is what CI still reads.
                let first_now = publication(&first.sha256).await.unwrap().unwrap();
                assert_eq!(first_now.superseded_at, None);

                // In flight: the third (unpublished) and the first (the published baseline).
                let in_flight: Vec<String> = in_flight_manifests()
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|m| m.sha256)
                    .collect();
                let mut expected = vec![first.sha256.clone(), third.sha256.clone()];
                expected.sort();
                assert_eq!(in_flight, expected);
            })
            .await;
    }
}
