//! The Hub's promoted release set (7B-3): the one place Hub release automation, Technician bootstrap,
//! `dns_pin` and Linux Station promotion take an artifact from.
//!
//! Once the Hub holds an active promotion, every consumer takes the approved entry of the promoted
//! manifest (`release_storage::promotion`), and an independent newer green build on main is never
//! selected. A consumer moves only forward: it adopts the approved build when that build strictly
//! advances what it already runs, and keeps what it runs otherwise. Before the Hub's first
//! promotion there is no promoted set and consumers keep their latest-green selection so continuous
//! fleet auto-deployment keeps working. An active promotion the Hub cannot read, or whose manifest
//! is missing or incomplete, fails closed with [`RELEASE_INVALID`] or [`RELEASE_MISSING`]: no
//! consumer ever falls back to latest-green once a promotion is active.
//!
//! Pending entries (`PENDING_POLICY`) are the carried promoted bytes, built at their own commit; they
//! are consumed as that build and never presented as a build of the candidate's source.
//!
//! Promotion itself ([`promote_candidate`]) verifies the candidate, advances the fenced pointer and
//! then publishes the trusted CI baseline ([`publish_baseline`]): the content-addressed manifest asset
//! first, then the repository variable. Signing never waits for promotion, and promotion never waits
//! for signed output (a candidate binds unsigned Apple signing inputs), so the two cannot form a cycle.

use std::future::Future;

use chrono::{DateTime, Utc};
use orbit_gateway_core::release_storage::promotion::{
    self, NewPromotion, PromotionOutcome, Publication, PublicationStep,
};
use orbit_gateway_projects::github::release::baseline::BaselineError;
use orbit_gateway_projects::github::release::manifest::{
    self, Artifact, Inputs, PromotedRelease, Trust,
};

use crate::github;

/// The Gateway binary.
pub(crate) const HUB: &str = "hub-linux-x86_64";
/// The Linux Technician (`orbit-agent`).
pub(crate) const TECHNICIAN_LINUX: &str = "technician-linux-x86_64";
/// The macOS Technician (`orbit-agent`). Its entry digest is the unsigned Apple signing input, never
/// the signed archive the Hub delivers: the Hub binds the two through its retained signing provenance.
pub(crate) const TECHNICIAN_DARWIN: &str = "technician-darwin-arm64";
/// The `orbit-dns` binary.
pub(crate) const DNS: &str = "dns-linux-x86_64";
/// The Linux Station archive.
pub(crate) const STATION_LINUX: &str = "station-linux-x86_64";
/// The macOS Station (`Conn Server.app`). Like [`TECHNICIAN_DARWIN`], its entry digest is the unsigned
/// Apple signing input; the Hub delivers only the Mini-signed output its signing provenance binds to it.
pub(crate) const STATION_DARWIN: &str = "station-darwin-arm64";

/// The error code of an active promotion whose stored manifest or required artifact entry is missing.
pub(crate) const RELEASE_MISSING: &str = "release_promotion.missing";

/// The error code of an active promotion that could not be read or failed manifest integrity checks.
pub(crate) const RELEASE_INVALID: &str = "release_promotion.invalid";

/// The error code of a build refused because the active promotion does not approve its commit.
pub(crate) const NOT_PROMOTED: &str = "release_promotion.not_promoted";

/// Classifies a promotion error string into [`RELEASE_MISSING`] or [`RELEASE_INVALID`].
pub(crate) fn error_code(message: &str) -> &'static str {
    if message.starts_with(RELEASE_MISSING) {
        RELEASE_MISSING
    } else {
        RELEASE_INVALID
    }
}

/// The stored active promoted release, or `Ok(None)` while the Hub holds no promotion. Fails closed
/// with [`RELEASE_INVALID`] or [`RELEASE_MISSING`] when an active promotion cannot be read.
pub(crate) async fn stored_release() -> Result<Option<PromotedRelease>, String> {
    let stored = promotion::active_manifest()
        .await
        .map_err(|error| format!("{RELEASE_INVALID}: read the active promoted release: {error}"))?;
    let active = promotion::active()
        .await
        .map_err(|error| format!("{RELEASE_INVALID}: read the active promoted release: {error}"))?;
    match (stored, active) {
        (Some(stored), _) => PromotedRelease::read(&stored.manifest)
            .map(Some)
            .map_err(|error| {
                format!(
                    "{RELEASE_INVALID}: read the active promoted release {}: {error}",
                    stored.sha256
                )
            }),
        (None, Some(active)) => Err(format!(
            "{RELEASE_MISSING}: the active promoted release {} is not stored",
            active.active_sha256
        )),
        (None, None) => Ok(None),
    }
}

/// The approved entry of `artifact` in the active promoted release: `Ok(None)` while the Hub holds
/// no promotion, an error when an active promotion cannot be read ([`RELEASE_INVALID`]) or does not
/// list `artifact` ([`RELEASE_MISSING`]).
pub(crate) async fn approved(artifact: &str) -> Result<Option<Artifact>, String> {
    let Some(release) = stored_release().await? else {
        return Ok(None);
    };
    release
        .artifact(artifact)
        .cloned()
        .map(Some)
        .ok_or_else(|| {
            format!(
                "{RELEASE_MISSING}: the promoted release {} does not list {artifact}",
                release.sha256
            )
        })
}

/// Refuses `sha256` as the build of `artifact` at `commit` when the active promotion does not
/// approve exactly that commit with exactly that digest: a replaced or tampered builds-main asset
/// or an unpromoted commit is never installed or pinned while a promotion is active. Without a
/// promotion nothing is compared; an unreadable active promotion fails closed.
pub(crate) async fn check_digest(artifact: &str, commit: &str, sha256: &str) -> Result<(), String> {
    let Some(approved) = approved(artifact).await? else {
        return Ok(());
    };
    verify_entry(&approved, artifact, commit, sha256)
}

/// Refuses `sha256` at `commit` unless both are exactly `approved`'s.
pub(crate) fn verify_entry(
    approved: &Artifact,
    artifact: &str,
    commit: &str,
    sha256: &str,
) -> Result<(), String> {
    if approved.built_at != commit {
        return Err(format!(
            "{NOT_PROMOTED}: {artifact} {commit} is not the promoted build {}",
            approved.built_at
        ));
    }
    if orbit_gateway_core::api::constant_time_eq(approved.sha256.as_bytes(), sha256.as_bytes()) {
        return Ok(());
    }
    Err(format!(
        "{DIGEST_MISMATCH}: {artifact} {commit} has SHA-256 {sha256}, not the promoted {}",
        approved.sha256
    ))
}

/// The error code of a build whose digest is not the promoted entry's.
pub(crate) const DIGEST_MISMATCH: &str = "release_promotion.digest_mismatch";

/// The error code of a converge refused before any order because the active promotion binds no verified recipe
/// the Hub can read: the stored manifest is missing its recipe reference, or it cannot be read at all.
pub(crate) const RECIPE_UNVERIFIED: &str = "release_promotion.recipe_unverified";

/// The error code of a converge refused before any order because the Hub runs the promoted Hub build, but the
/// recipe compiled into it is not the recipe the promotion verified and tested.
pub(crate) const RECIPE_MISMATCH: &str = "release_promotion.recipe_mismatch";

/// The SHA-256 of the machine recipe compiled into this Hub ([`orbit_core_yaml::SOURCE`]), the bytes the
/// promotion's `recipe.sha256` binds at its source commit.
pub(crate) fn built_in_recipe_sha256() -> String {
    manifest::sha256_hex(orbit_core_yaml::SOURCE.as_bytes())
}

/// Which recipe a converge plans roles from, decided before anything is sent. Roles are always planned from the
/// recipe compiled into the Hub (the only one it can apply); this records how that recipe stands against the
/// promotion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum RecipeCheck {
    /// The Hub holds no promotion: there is nothing to verify against.
    Unpromoted,
    /// The built-in recipe is the promoted, verified recipe.
    Verified,
    /// The Hub runs another build than the promoted Hub (mid-rollout or a manual rollback), whose built-in recipe
    /// differs from the promoted one. Planning uses the built-in recipe, and the converge result names both.
    Divergent {
        promoted: manifest::Recipe,
        hub_commit: String,
        built_in_sha256: String,
    },
}

impl RecipeCheck {
    /// What a converge result records: nothing unless the recipes diverge.
    pub(crate) fn report(&self) -> Option<serde_json::Value> {
        let Self::Divergent {
            promoted,
            hub_commit,
            built_in_sha256,
        } = self
        else {
            return None;
        };
        Some(serde_json::json!({
            "status": "divergent",
            "promoted": {"revision": promoted.revision, "sha256": promoted.sha256},
            "hub": {"commit": hub_commit, "sha256": built_in_sha256},
        }))
    }
}

/// A converge refused before any order: an error code of this module and its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecipeRefused {
    pub code: &'static str,
    pub message: String,
}

/// Checks the recipe the Hub plans from against `release` (the active promotion, if any). `hub_commit` is the
/// commit this Hub was built at and `built_in_sha256` its compiled recipe's digest. A Hub that runs the promoted
/// Hub build must carry exactly the promoted recipe; a Hub on another build plans from its own recipe and the
/// divergence is surfaced, so a rollout or rollback is never blocked and an untested recipe is never presented as
/// the promoted one.
pub(crate) fn check_recipe(
    release: Option<&PromotedRelease>,
    hub_commit: &str,
    built_in_sha256: &str,
) -> Result<RecipeCheck, RecipeRefused> {
    let Some(release) = release else {
        return Ok(RecipeCheck::Unpromoted);
    };
    if orbit_gateway_core::api::constant_time_eq(
        release.recipe.sha256.as_bytes(),
        built_in_sha256.as_bytes(),
    ) {
        return Ok(RecipeCheck::Verified);
    }
    let runs_promoted_hub = release
        .artifact(HUB)
        .is_some_and(|hub| hub.built_at == hub_commit);
    if runs_promoted_hub {
        return Err(RecipeRefused {
            code: RECIPE_MISMATCH,
            message: format!(
                "the Hub runs the promoted {HUB} build {hub_commit}, but its recipe has SHA-256 {built_in_sha256}, \
                 not the verified {} at {} of promoted release {}",
                release.recipe.sha256, release.recipe.revision, release.sha256
            ),
        });
    }
    Ok(RecipeCheck::Divergent {
        promoted: release.recipe.clone(),
        hub_commit: hub_commit.to_owned(),
        built_in_sha256: built_in_sha256.to_owned(),
    })
}

/// [`check_recipe`] against the active promotion and this Hub's build. An active promotion that cannot be read
/// (a manifest missing its verified recipe among them) refuses with [`RECIPE_UNVERIFIED`].
pub(crate) async fn converge_recipe() -> Result<RecipeCheck, RecipeRefused> {
    let release = stored_release().await.map_err(|message| RecipeRefused {
        code: RECIPE_UNVERIFIED,
        message,
    })?;
    check_recipe(
        release.as_ref(),
        crate::gateway_release::VERSION,
        &built_in_recipe_sha256(),
    )
}

/// The error code of a macOS Station delivery refused because the promoted `station-darwin-arm64`
/// build has no Hub-retained Mini-signed output whose signing provenance names the promoted entry.
pub(crate) const STATION_NOT_READY: &str = "release_promotion.station_not_ready";

/// The error code of an automatic Technician rollout refused before any pin moved: a required
/// platform's promoted entry, artifact or signing provenance is missing or does not verify.
pub(crate) const TECHNICIAN_BLOCKED: &str = "release_promotion.technician_blocked";

/// The Technician component of both platform entries.
const TECHNICIAN: &str = "technician";
/// The Station component.
const STATION: &str = "station";

/// The approved `station-darwin-arm64` entry of the active promotion: `Ok(None)` while the Hub
/// holds no promotion, an error when an active promotion cannot be read or the entry is not exactly
/// the macOS Station built at a full commit with a SHA-256 digest. Its `built_at` is the entry's
/// own build commit, so a carried Station keeps the commit it was built at.
pub(crate) async fn darwin_station() -> Result<Option<Artifact>, String> {
    let Some(entry) = approved(STATION_DARWIN).await? else {
        return Ok(None);
    };
    exact(&entry, STATION_DARWIN, STATION, "darwin-arm64")?;
    Ok(Some(entry))
}

/// The approved `station-linux-x86_64` entry of the active promotion: `Ok(None)` while the Hub
/// holds no promotion, an error when an active promotion cannot be read or the entry is not exactly
/// the Linux Station built at a full commit with a SHA-256 digest. A carried entry keeps the commit
/// it was built at.
pub(crate) async fn linux_station() -> Result<Option<Artifact>, String> {
    let Some(entry) = approved(STATION_LINUX).await? else {
        return Ok(None);
    };
    exact(&entry, STATION_LINUX, STATION, "linux-x86_64")?;
    Ok(Some(entry))
}

/// Both Technician entries of one promoted release snapshot. Each platform moves to its own entry's
/// `built_at`, which is the release's source commit only when that release rebuilt it: a carried or
/// pending entry keeps the commit it was built at, and a newer unpromoted green build is never used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Technicians {
    /// The promotion digest of the snapshot both entries come from.
    pub release: String,
    pub linux: Artifact,
    pub darwin: Artifact,
}

impl Technicians {
    /// Both Technician entries of `release`, each refused unless it is exactly the Technician of its
    /// platform, built at a full commit, with a SHA-256 digest.
    pub(crate) fn of(release: &PromotedRelease) -> Result<Self, String> {
        let entry = |id: &str, platform: &str| -> Result<Artifact, String> {
            let artifact = release.artifact(id).ok_or_else(|| {
                format!("the promoted release {} does not list {id}", release.sha256)
            })?;
            exact(artifact, id, TECHNICIAN, platform)?;
            // The fleet pin and the agent installer still use the technician component.
            // Keep the promoted manifest itself in its original spelling.
            let mut pin = artifact.clone();
            pin.component = TECHNICIAN.into();
            Ok(pin)
        };
        Ok(Self {
            release: release.sha256.clone(),
            linux: entry(TECHNICIAN_LINUX, "linux-x86_64")?,
            darwin: entry(TECHNICIAN_DARWIN, "darwin-arm64")?,
        })
    }

    /// The Technician entries of the active promotion: `Ok(None)` while the Hub holds no promotion,
    /// an error when an active promotion cannot be read or an entry is not exact.
    pub(crate) async fn active() -> Result<Option<Self>, String> {
        stored_release().await?.as_ref().map(Self::of).transpose()
    }
}

/// Refuses `artifact` as the `id` entry unless it names `component` on `platform`, was built at a
/// full commit and carries a SHA-256 digest.
fn exact(artifact: &Artifact, id: &str, component: &str, platform: &str) -> Result<(), String> {
    let hex = |value: &str, len: usize| {
        value.len() == len
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let renamed = promotion::RENAMED_ARTIFACTS
        .iter()
        .any(|&(legacy, _, new)| legacy == id && artifact.component == new);
    if (artifact.component != component && !renamed) || artifact.platform != platform {
        return Err(format!(
            "the promoted {id} entry is {} {}, not {component} {platform}",
            artifact.component, artifact.platform
        ));
    }
    if !hex(&artifact.built_at, 40) {
        return Err(format!("the promoted {id} entry has no full build commit"));
    }
    if !hex(&artifact.sha256, 64) {
        return Err(format!("the promoted {id} entry has no SHA-256 digest"));
    }
    Ok(())
}

/// The approved build to move to from `running`: the approved commit when it strictly advances
/// `running` (or nothing runs yet), otherwise None, so a consumer never moves back or sideways.
pub(crate) async fn successor<D, F, E>(
    approved: &str,
    running: Option<&str>,
    descends: D,
) -> Result<Option<String>, E>
where
    D: FnOnce(String, String) -> F,
    F: Future<Output = Result<bool, E>>,
{
    match running {
        None => Ok(Some(approved.to_owned())),
        Some(running) if running == approved => Ok(None),
        Some(running) => Ok(descends(approved.to_owned(), running.to_owned())
            .await?
            .then(|| approved.to_owned())),
    }
}

/// Why selecting an artifact failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelectError {
    /// GitHub could not answer the legacy or ancestry check.
    Source(github::GitHubError),
    /// An active promotion exists, or its pointer exists, but could not be read or does not list
    /// the artifact.
    Promotion { code: &'static str, message: String },
}

impl SelectError {
    pub(crate) fn from_promotion_error(message: String) -> Self {
        let code = error_code(&message);
        Self::Promotion { code, message }
    }
}

impl std::fmt::Display for SelectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Source(error) => error.fmt(f),
            Self::Promotion { message, .. } => f.write_str(message),
        }
    }
}

impl From<github::GitHubError> for SelectError {
    fn from(error: github::GitHubError) -> Self {
        Self::Source(error)
    }
}

/// The build of `artifact` a consumer running `running` should move to. With an active promotion:
/// the approved build when it strictly advances `running` and is not `excluded` (a failed release),
/// else None; an independent newer green build is never chosen. Without a promotion: `legacy`
/// (latest green). An active promotion that cannot be read or does not list `artifact` fails closed
/// with [`SelectError::Promotion`] and never falls back to `legacy`.
pub(crate) async fn select<L, LF, D, DF>(
    artifact: &str,
    running: Option<&str>,
    excluded: impl Fn(&str) -> bool,
    legacy: L,
    descends: D,
) -> Result<Option<String>, SelectError>
where
    L: FnOnce() -> LF,
    LF: Future<Output = github::Result<Option<String>>>,
    D: FnOnce(String, String) -> DF,
    DF: Future<Output = github::Result<bool>>,
{
    match approved(artifact).await {
        Ok(None) => legacy().await.map_err(SelectError::Source),
        Ok(Some(approved)) if excluded(&approved.built_at) => Ok(None),
        Ok(Some(approved)) => successor(&approved.built_at, running, descends)
            .await
            .map_err(SelectError::Source),
        Err(error) => {
            tracing::warn!(%error, artifact, "promoted release unreadable; selecting nothing");
            Err(SelectError::from_promotion_error(error))
        }
    }
}

/// What [`promote_candidate`] did.
#[derive(Debug)]
pub(crate) struct Promoted {
    pub outcome: PromotionOutcome,
    /// The baseline publication after this attempt; a failed step is in its attention.
    pub publication: Option<Publication>,
}

impl Promoted {
    /// One line per fact for the operator: the promotion and where its baseline publication stands.
    pub(crate) fn render(&self) -> String {
        let (verb, active) = match &self.outcome {
            PromotionOutcome::Promoted(active) => ("promoted", active),
            PromotionOutcome::AlreadyActive(active) => ("already active", active),
        };
        let mut out = format!(
            "release {verb}: {} (generation {}, rollback {})\n",
            active.active_sha256,
            active.generation,
            active.rollback_sha256.as_deref().unwrap_or("none")
        );
        match &self.publication {
            Some(p) if p.published() => out.push_str("baseline published: asset and variable\n"),
            Some(p) => {
                let asset = if p.asset_published_at.is_some() {
                    "uploaded"
                } else {
                    "pending"
                };
                out.push_str(&format!(
                    "baseline asset {asset}, variable pending; retried by the Hub\n"
                ));
                if let (Some(code), Some(message)) = (&p.attention_code, &p.attention_message) {
                    out.push_str(&format!("attention {code}: {message}\n"));
                }
            }
            None => out.push_str("baseline publication not recorded; retried by the Hub\n"),
        }
        out
    }
}

/// Why a candidate was not promoted. The active promotion is unchanged in every case.
#[derive(Debug)]
pub(crate) enum PromoteError {
    /// GitHub facts about the candidate could not be gathered; retry.
    Source(github::GitHubError),
    /// The verifier refused the candidate.
    Refused(manifest::ManifestError),
    /// The store refused it (a stale predecessor, a conflict) or could not be read.
    Store(promotion::PromotionError),
}

impl std::fmt::Display for PromoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Source(error) => write!(f, "release_promotion.source_unavailable: {error}"),
            Self::Refused(error) => error.fmt(f),
            Self::Store(error) => error.fmt(f),
        }
    }
}

/// The Hub's internal promotion path: verifies `candidate` and `evidence` against the active promotion
/// and GitHub's facts, promotes it, and publishes the baseline.
pub(crate) async fn promote_candidate(
    api: &str,
    source: &github::release::Settings,
    candidate: &[u8],
    evidence: &[u8],
    now: DateTime<Utc>,
) -> Result<Promoted, PromoteError> {
    let promoted = promotion::active_manifest()
        .await
        .map_err(PromoteError::Store)?;
    let promoted = promoted.as_ref().map(|m| m.manifest.as_slice());
    let facts = source
        .source_facts(api, candidate, promoted)
        .await
        .map_err(PromoteError::Source)?;
    let outcome = promote_verified(
        Inputs {
            candidate,
            evidence,
            promoted,
            trust: &Trust::of(source),
            facts: &facts,
        },
        now,
    )
    .await?;
    let publication = publish_baseline(api, source, now).await;
    Ok(Promoted {
        outcome,
        publication,
    })
}

/// Verifies and promotes; the verifier's refusal and the store's fence both leave the active
/// promotion unchanged.
pub(crate) async fn promote_verified(
    inputs: Inputs<'_>,
    now: DateTime<Utc>,
) -> Result<PromotionOutcome, PromoteError> {
    let verified = manifest::verify(inputs).map_err(PromoteError::Refused)?;
    promotion::promote(
        &NewPromotion {
            manifest: &verified.bytes,
            sha256: &verified.sha256,
            evidence: &verified.evidence,
            evidence_sha256: &verified.evidence_sha256,
            version: &verified.version,
            source_commit: &verified.source_commit,
            previous_sha256: verified.previous_sha256.as_deref(),
        },
        now,
    )
    .await
    .map_err(PromoteError::Store)
}

/// Publishes the active promotion as CI's baseline with the configured GitHub App, when it still owes
/// a step. Returns the publication after the attempt.
pub(crate) async fn publish_baseline(
    api: &str,
    source: &github::release::Settings,
    now: DateTime<Utc>,
) -> Option<Publication> {
    publish_baseline_with(
        async |digest, bytes| source.upload_promoted_manifest(api, &digest, &bytes).await,
        async |digest| source.write_promoted_variable(api, &digest).await,
        now,
    )
    .await
}

/// [`publish_baseline`] with injectable GitHub steps. The variable is written only after the asset is
/// recorded as uploaded; a failed step records its attention and keeps every earlier step.
pub(crate) async fn publish_baseline_with<U, UF, V, VF>(
    upload: U,
    write_variable: V,
    now: DateTime<Utc>,
) -> Option<Publication>
where
    U: FnOnce(String, Vec<u8>) -> UF,
    UF: Future<Output = Result<(), BaselineError>>,
    V: FnOnce(String) -> VF,
    VF: Future<Output = Result<(), BaselineError>>,
{
    let stored = match promotion::active_manifest().await {
        Ok(Some(stored)) => stored,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%error, "promoted release baseline: read the active promotion");
            return None;
        }
    };
    let digest = stored.sha256.clone();
    let mut publication = match promotion::publication(&digest).await {
        Ok(Some(publication)) => publication,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(%error, "promoted release baseline: read its publication");
            return None;
        }
    };
    if !publication.in_flight() {
        return Some(publication);
    }
    let attention = async |error: BaselineError| {
        tracing::warn!(code = error.code(), %digest, message = error.message(),
            "promoted release baseline publication needs attention; it is retried");
        promotion::record_publication(
            &digest,
            PublicationStep::Attention {
                code: error.code(),
                message: error.message(),
            },
            now,
        )
        .await
        .ok()
    };
    if publication.asset_published_at.is_none() {
        if let Err(error) = upload(digest.clone(), stored.manifest.clone()).await {
            return attention(error).await;
        }
        publication = match promotion::record_publication(
            &digest,
            PublicationStep::AssetPublished,
            now,
        )
        .await
        {
            Ok(publication) => publication,
            Err(error) => {
                tracing::warn!(%error, "promoted release baseline: record the uploaded asset");
                return None;
            }
        };
    }
    if let Err(error) = write_variable(digest.clone()).await {
        return attention(error).await;
    }
    match promotion::record_publication(&digest, PublicationStep::VariablePublished, now).await {
        Ok(publication) => Some(publication),
        Err(error) => {
            tracing::warn!(%error, "promoted release baseline: record the written variable");
            Some(publication)
        }
    }
}

#[cfg(test)]
#[path = "promoted_tests.rs"]
pub(crate) mod tests;
