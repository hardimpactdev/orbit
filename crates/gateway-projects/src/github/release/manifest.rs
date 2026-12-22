//! The Hub's verifier of `orbit-release-manifest/1` candidates (7B-3).
//!
//! The schema authority is `tools/ci-plan/release_manifest.py` (7B-2): `MANIFEST_SCHEMA`,
//! `EVIDENCE_SCHEMA`, `EXTERNAL_PRODUCERS`, `PENDING_POLICY` and the Hub `pending` contract. This module
//! re-checks every rule CI applied when it emitted the candidate, against the Hub's own promoted
//! predecessor and the facts GitHub reports for the candidate's source, and never trusts CI's word:
//!
//! - the candidate's bytes are canonical (`release_manifest.canonical`), so no duplicate key or
//!   alternative encoding can mean one thing to CI and another to the Hub;
//! - its provenance is the trusted repository and workflow, and the exact run and attempt, which
//!   GitHub reports as a successful push run on the trusted branch at the source commit;
//! - its source commit is on the trusted branch with a passing required check, and its source tree is
//!   that commit's tree;
//! - its recipe is `crates/core-yaml/core.yaml` at its source commit, bound by revision and SHA-256;
//! - its predecessor is exactly the Hub's active promotion (digest, version, source commit), an
//!   ancestor of the source; a bootstrap candidate is accepted only while the Hub holds no promotion;
//! - every artifact of every platform is present with an immutable reference to its digest. A
//!   rebuilt artifact was built at the source commit with the candidate's version by the candidate's
//!   run attempt (or its external producer's verified run); every other artifact is the promoted entry,
//!   value for value except for the verified component rename;
//! - `pending` satisfies the deferral policy: a pending artifact is always the carried promoted entry
//!   and never a build of the candidate, an earlier pending artifact stays pending (from the same
//!   commit) until a candidate rebuilds it, and the first release defers nothing;
//! - the compatibility evidence has the digest the candidate binds, passed, tested exactly this recipe
//!   and every artifact digest on its platform from this source and run attempt, and ran the recipe's
//!   baseline proofs when the recipe changed.
//!
//! [`verify`] is a pure function of the bytes and the [`SourceFacts`]; [`Settings::source_facts`]
//! collects those facts from GitHub. A refusal is a [`ManifestError`]; nothing here writes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use base64::Engine as _;
use laravel::http::client::reqwest::Method;
use orbit_gateway_core::release_storage::promotion::{RENAMED_ARTIFACTS, logical_artifact};
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

use super::super::checks::valid_sha;
use super::super::{GitHubError, Result, ok_json, request, send};
use super::{BRANCH, Settings, Source};

pub const MANIFEST_SCHEMA: &str = "orbit-release-manifest/1";
pub const EVIDENCE_SCHEMA: &str = "orbit-compatibility-evidence/1";
pub const RECIPE: &str = "crates/core-yaml/core.yaml";
/// The workflow whose run emits candidates (ci.yml's Release candidate job).
pub const CANDIDATE_WORKFLOW: &str = ".github/workflows/ci.yml";
/// The recipe's baseline proofs (`release_manifest.BASELINE_PROOFS`), on the node platform.
pub const BASELINE_PROOFS: [&str; 2] = ["node-convergence", "doctor"];
pub const NODE_PLATFORM: &str = "linux-x86_64";
/// Reference namespaces only previews and fixtures use.
const SIMULATED_REFS: [&str; 2] = ["preview:", "fixture:"];

/// The legacy spelling of every artifact a release lists (`release_selection.COMPONENTS`): ID, component, platform.
pub const COMPONENTS: [(&str, &str, &str); 10] = [
    ("commander-darwin-arm64", "commander", "darwin-arm64"),
    ("commander-ios-arm64", "commander", "ios-arm64"),
    ("dns-linux-x86_64", "dns", "linux-x86_64"),
    ("hub-linux-x86_64", "hub", "linux-x86_64"),
    ("orbit-darwin-arm64", "orbit", "darwin-arm64"),
    (
        "remote-control-darwin-arm64",
        "remote-control",
        "darwin-arm64",
    ),
    ("station-darwin-arm64", "station", "darwin-arm64"),
    ("station-linux-x86_64", "station", "linux-x86_64"),
    ("technician-darwin-arm64", "technician", "darwin-arm64"),
    ("technician-linux-x86_64", "technician", "linux-x86_64"),
];

/// Artifacts another workflow's run builds (`release_manifest.EXTERNAL_PRODUCERS`).
pub const EXTERNAL_PRODUCERS: [(&str, &str); 1] = [(
    "station-linux-x86_64",
    ".github/workflows/station-linux.yml",
)];

/// Artifacts CI may defer, and the reasons it may give (`release_manifest.PENDING_POLICY`).
pub const PENDING_POLICY: [(&str, &[&str]); 2] = [
    ("commander-ios-arm64", &["private-apple-build"]),
    ("commander-darwin-arm64", &["unpinned-cef-bootstrap"]),
];

const CANDIDATE_KEYS: [&str; 12] = [
    "artifacts",
    "bootstrap",
    "evidence_sha256",
    "outcome",
    "pending",
    "previous",
    "provenance",
    "recipe",
    "schema",
    "source_commit",
    "source_tree",
    "version",
];
const ENTRY_KEYS: [&str; 6] = ["build", "component", "platform", "ref", "sha256", "version"];
const BUILD_KEYS: [&str; 3] = ["run_attempt", "run_id", "source_commit"];
const PROVENANCE_KEYS: [&str; 4] = ["repository", "run_attempt", "run_id", "workflow"];

/// What a refusal is about, for callers and tests; the message says exactly what failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The bytes are not a canonical `orbit-release-manifest/1` production candidate.
    Schema,
    /// The repository, workflow, run or attempt is not the trusted, successful one.
    Provenance,
    /// The source commit, tree, branch or required check does not hold.
    Source,
    /// The recipe reference is not the recipe at the source commit.
    Recipe,
    /// The predecessor is not the Hub's active promotion, or not an ancestor.
    Predecessor,
    /// An artifact is missing, unknown, malformed, or not an immutable reference to its digest.
    Artifacts,
    /// A rebuilt artifact was not built by this candidate, or a carried one is not the promoted entry.
    CarriedForward,
    /// `pending` breaks the deferral policy.
    Pending,
    /// The compatibility evidence does not match the candidate.
    Evidence,
    /// Downloaded bytes do not have the digest the manifest binds.
    Digest,
}

impl Refusal {
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Schema => "release_manifest.schema",
            Self::Provenance => "release_manifest.provenance",
            Self::Source => "release_manifest.source",
            Self::Recipe => "release_manifest.recipe",
            Self::Predecessor => "release_manifest.predecessor",
            Self::Artifacts => "release_manifest.artifacts",
            Self::CarriedForward => "release_manifest.carried_forward",
            Self::Pending => "release_manifest.pending",
            Self::Evidence => "release_manifest.evidence",
            Self::Digest => "release_manifest.digest",
        }
    }
}

/// A refused candidate: it must never be promoted, and the active promotion stays as it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestError {
    pub refusal: Refusal,
    pub message: String,
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.refusal.code(), self.message)
    }
}

impl std::error::Error for ManifestError {}

fn refuse<T>(refusal: Refusal, message: impl Into<String>) -> Verdict<T> {
    Err(ManifestError {
        refusal,
        message: message.into(),
    })
}

pub type Verdict<T> = std::result::Result<T, ManifestError>;

/// Where candidates may come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Trust {
    /// `owner/name`, compared without case as GitHub does.
    pub repository: String,
    pub workflow: String,
    pub branch: String,
}

impl Trust {
    /// The trusted repository of `settings`, its `main` branch and ci.yml.
    #[must_use]
    pub fn of(settings: &Settings) -> Self {
        Self {
            repository: format!("{}/{}", settings.repository.owner, settings.repository.name),
            workflow: CANDIDATE_WORKFLOW.to_owned(),
            branch: BRANCH.to_owned(),
        }
    }
}

/// A GitHub Actions run attempt as GitHub reports it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RunFacts {
    pub id: u64,
    pub run_attempt: u64,
    pub path: String,
    pub event: String,
    pub head_branch: Option<String>,
    pub head_sha: String,
    pub status: Option<String>,
    pub conclusion: Option<String>,
    pub repository: String,
}

/// What GitHub reports about a candidate's source, gathered by [`Settings::source_facts`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceFacts {
    /// The tree of the candidate's source commit.
    pub source_tree: String,
    /// The source commit is on the trusted branch.
    pub source_on_branch: bool,
    /// The trusted required check passed at the source commit.
    pub required_check_passed: bool,
    /// The SHA-256 of `crates/core-yaml/core.yaml` at the source commit, if it exists there.
    pub recipe_at_source: Option<String>,
    /// The recipe revision is the source commit or an ancestor of it.
    pub recipe_revision_is_ancestor: bool,
    /// The predecessor's source commit is an ancestor of the source (None: no predecessor).
    pub predecessor_is_ancestor: Option<bool>,
    /// The candidate's run attempt.
    pub run: RunFacts,
    /// The run attempts of external producers that built an artifact of this candidate.
    pub external_runs: BTreeMap<String, RunFacts>,
}

/// Where a promoted artifact entry came from. Consumers present only [`Origin::Built`] entries as
/// builds of the candidate's source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Built at the candidate's source commit by its run attempt or external producer.
    Built,
    /// The promoted entry, unchanged: the artifact was unaffected.
    Carried,
    /// The promoted entry, unchanged, while the candidate's change to it awaits a build
    /// (`PENDING_POLICY`). Never a build of the candidate.
    Pending,
}

/// One artifact of a verified candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artifact {
    pub component: String,
    pub platform: String,
    pub version: String,
    pub reference: String,
    pub sha256: String,
    /// The commit this entry was built at (the candidate's source only for [`Origin::Built`]).
    pub built_at: String,
    pub origin: Origin,
}

impl Artifact {
    /// Refuses `bytes` unless they have this entry's digest.
    pub fn verify_bytes(&self, bytes: &[u8]) -> Verdict<()> {
        let digest = sha256_hex(bytes);
        if digest != self.sha256 {
            return refuse(
                Refusal::Digest,
                format!(
                    "{} {} has SHA-256 {digest}, not the promoted {}",
                    self.component, self.platform, self.sha256
                ),
            );
        }
        Ok(())
    }
}

/// A candidate that passed every rule, with the exact bytes the Hub stores and the digest it promotes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedCandidate {
    /// The candidate's exact bytes; the promotion digest is their SHA-256.
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub evidence: Vec<u8>,
    pub evidence_sha256: String,
    pub version: String,
    pub source_commit: String,
    pub bootstrap: bool,
    /// The promotion digest of the predecessor (None for a bootstrap).
    pub previous_sha256: Option<String>,
    pub recipe_sha256: String,
    pub run_id: u64,
    pub run_attempt: u64,
    pub artifacts: BTreeMap<String, Artifact>,
    /// Artifact -> (reason, since_commit), carried unchanged until a candidate builds it.
    pub pending: BTreeMap<String, (String, String)>,
}

/// The SHA-256 of `bytes`, lowercase hex.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    data_encoding::HEXLOWER.encode(&Sha256::digest(bytes))
}

/// `release_manifest.canonical`: sorted keys, two-space indent, UTF-8, one trailing newline.
#[must_use]
pub fn canonical(value: &Value) -> Vec<u8> {
    fn sorted(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let mut out = Map::new();
                for key in keys {
                    out.insert(key.clone(), sorted(&map[key]));
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    let mut bytes = serde_json::to_vec_pretty(&sorted(value)).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

/// A manifest's bytes, parsed and refused unless canonical.
fn parse_canonical(bytes: &[u8], what: &str) -> Verdict<Map<String, Value>> {
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return refuse(Refusal::Schema, format!("{what} is not JSON"));
    };
    if canonical(&value) != bytes {
        return refuse(
            Refusal::Schema,
            format!("{what} is not canonical JSON (sorted keys, two-space indent, one newline)"),
        );
    }
    match value {
        Value::Object(map) => Ok(map),
        _ => refuse(Refusal::Schema, format!("{what} is not a JSON object")),
    }
}

fn is_commit(value: &Value) -> bool {
    value.as_str().is_some_and(valid_sha)
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn positive(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n >= 1)
}

fn keys(map: &Map<String, Value>) -> BTreeSet<&str> {
    map.keys().map(String::as_str).collect()
}

fn exactly(map: &Map<String, Value>, expected: &[&str]) -> bool {
    keys(map) == expected.iter().copied().collect()
}

/// `release_manifest.release_version`: None for a real release version.
fn release_version(value: &Value) -> Option<&'static str> {
    let Some(text) = value.as_str() else {
        return Some("is not a release version (MAJOR.MINOR.PATCH[-pre])");
    };
    let (core, pre) = match text.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (text, None),
    };
    let numeric = |part: &str| {
        !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_digit())
            && (part == "0" || !part.starts_with('0'))
    };
    let parts: Vec<&str> = core.split('.').collect();
    let pre_ok = pre.is_none_or(|pre| {
        pre.split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric()))
    });
    if parts.len() != 3 || !parts.iter().all(|p| numeric(p)) || !pre_ok {
        return Some("is not a release version (MAJOR.MINOR.PATCH[-pre])");
    }
    if core == "0.0.0" {
        return Some("is a preview or fixture version (0.0.0-*), not a release");
    }
    None
}

/// `release_manifest.production_ref`: an immutable, non-simulated reference to `digest`.
fn production_ref(reference: &str, digest: &str) -> Option<&'static str> {
    if SIMULATED_REFS.iter().any(|p| reference.starts_with(p)) {
        return Some("is a preview or fixture reference");
    }
    let Some(location) = reference.strip_suffix(&format!("@sha256:{digest}")) else {
        return Some("is not immutable (…@sha256:<its digest>)");
    };
    if location.is_empty() || location.chars().any(char::is_whitespace) {
        return Some("is not an immutable reference");
    }
    None
}

/// The other spelling of a known logical artifact, for lookups between verified naming sets.
fn alternate_id(name: &str) -> Option<&'static str> {
    RENAMED_ARTIFACTS
        .iter()
        .find_map(|&(legacy, new, _)| match name {
            id if id == legacy => Some(new),
            id if id == new => Some(legacy),
            _ => None,
        })
}

fn external_producer(name: &str) -> Option<&'static str> {
    EXTERNAL_PRODUCERS
        .iter()
        .find(|(artifact, _)| *artifact == logical_artifact(name))
        .map(|(_, workflow)| *workflow)
}

fn pending_reasons(name: &str) -> Option<&'static [&'static str]> {
    PENDING_POLICY
        .iter()
        .find(|(artifact, _)| *artifact == logical_artifact(name))
        .map(|(_, reasons)| *reasons)
}

fn object<'a>(value: &'a Value, refusal: Refusal, what: &str) -> Verdict<&'a Map<String, Value>> {
    match value.as_object() {
        Some(map) => Ok(map),
        None => refuse(refusal, format!("{what} must be a JSON object")),
    }
}

/// `release_manifest.verify_entries` and `verify_build` for one entry.
fn verify_entry(
    name: &str,
    entry: &Value,
    component: &str,
    platform: &str,
    what: &str,
) -> Verdict<()> {
    let entry = object(entry, Refusal::Artifacts, &format!("{what}: {name}"))?;
    if !exactly(entry, &ENTRY_KEYS) {
        return refuse(
            Refusal::Artifacts,
            format!("{what}: {name} must be exactly {}", ENTRY_KEYS.join(", ")),
        );
    }
    if entry["component"] != component || entry["platform"] != platform {
        return refuse(
            Refusal::Artifacts,
            format!("{what}: {name} is not {component} on {platform}"),
        );
    }
    if let Some(why) = release_version(&entry["version"]) {
        return refuse(
            Refusal::Artifacts,
            format!("{what}: {name} version {} {why}", entry["version"]),
        );
    }
    let Some(digest) = entry["sha256"].as_str().filter(|d| is_sha256(d)) else {
        return refuse(Refusal::Artifacts, format!("{what}: {name} has no SHA-256"));
    };
    let Some(reference) = entry["ref"].as_str() else {
        return refuse(Refusal::Artifacts, format!("{what}: {name} has no ref"));
    };
    if let Some(why) = production_ref(reference, digest) {
        return refuse(
            Refusal::Artifacts,
            format!("{what}: {name} ref {reference:?} {why}"),
        );
    }
    let build = object(
        &entry["build"],
        Refusal::Artifacts,
        &format!("{what}: {name} build"),
    )?;
    let mut build = build.clone();
    if let Some(workflow) = build.remove("workflow")
        && external_producer(name).is_none_or(|expected| workflow != expected)
    {
        return refuse(
            Refusal::Artifacts,
            format!("{what}: {name} build workflow {workflow} is not its external producer"),
        );
    }
    if !exactly(&build, &BUILD_KEYS)
        || !is_commit(&build["source_commit"])
        || positive(&build["run_id"]).is_none()
        || positive(&build["run_attempt"]).is_none()
    {
        return refuse(
            Refusal::Artifacts,
            format!(
                "{what}: {name} build must be exactly a full source_commit and positive run_id and run_attempt"
            ),
        );
    }
    Ok(())
}

/// Every artifact of every platform, each a valid entry.
fn verify_artifacts(artifacts: &Value, what: &str, promoted: bool) -> Verdict<Map<String, Value>> {
    let artifacts = object(artifacts, Refusal::Artifacts, &format!("{what}: artifacts"))?;
    // Choose one complete vocabulary before matching any entry. An alias must never
    // shadow another entry or make a partially renamed manifest valid.
    let harmonized = RENAMED_ARTIFACTS
        .iter()
        .any(|(_, id, _)| artifacts.contains_key(*id));
    let expected = COMPONENTS.map(|(id, component, platform)| {
        if harmonized
            && let Some(&(_, new, renamed)) = RENAMED_ARTIFACTS.iter().find(|(old, ..)| *old == id)
        {
            return (new, renamed, platform);
        }
        (id, component, platform)
    });
    let mut ids: BTreeSet<_> = expected.iter().map(|(id, ..)| *id).collect();
    // An immutable predecessor can predate the first Remote Control build.
    if promoted && !artifacts.contains_key("remote-control-darwin-arm64") {
        ids.remove("remote-control-darwin-arm64");
    }
    let present = keys(artifacts);
    if present != ids {
        let missing: Vec<_> = ids.difference(&present).collect();
        let extra: Vec<_> = present.difference(&ids).collect();
        return refuse(
            Refusal::Artifacts,
            format!("{what}: incomplete artifacts (missing {missing:?}, unknown {extra:?})"),
        );
    }
    for (name, component, platform) in expected {
        if let Some(entry) = artifacts.get(name) {
            verify_entry(name, entry, component, platform, what)?;
        }
    }
    Ok(artifacts.clone())
}

/// `release_manifest.verify_pending`: artifact -> {reason, since_commit}, each allowed by the policy.
fn verify_pending(
    manifest: &Map<String, Value>,
    what: &str,
) -> Verdict<BTreeMap<String, (String, String)>> {
    let pending = object(
        &manifest["pending"],
        Refusal::Pending,
        &format!("{what}: pending"),
    )?;
    let mut out = BTreeMap::new();
    for (name, item) in pending {
        let Some(reasons) =
            pending_reasons(name).filter(|_| manifest["artifacts"].get(name).is_some())
        else {
            return refuse(
                Refusal::Pending,
                format!("{what}: {name:?} may not be pending (it has a CI producer)"),
            );
        };
        let valid = item.as_object().filter(|item| {
            exactly(item, &["reason", "since_commit"])
                && item["reason"]
                    .as_str()
                    .is_some_and(|r| reasons.contains(&r))
                && is_commit(&item["since_commit"])
        });
        let Some(item) = valid else {
            return refuse(
                Refusal::Pending,
                format!(
                    "{what}: pending {name} must be a reason the policy allows ({}) and a full since_commit",
                    reasons.join(", ")
                ),
            );
        };
        out.insert(
            name.clone(),
            (
                item["reason"].as_str().unwrap_or_default().to_owned(),
                item["since_commit"].as_str().unwrap_or_default().to_owned(),
            ),
        );
    }
    Ok(out)
}

/// A promoted manifest the Hub stored: its structure, re-read for carry-forward and pending rules.
/// The Hub verified it fully when it promoted it.
fn read_promoted(bytes: &[u8]) -> Verdict<Map<String, Value>> {
    let manifest = parse_canonical(bytes, "promoted manifest")?;
    if manifest.get("schema") != Some(&Value::from(MANIFEST_SCHEMA))
        || manifest.get("outcome") != Some(&Value::from("candidate"))
        || !exactly(&manifest, &CANDIDATE_KEYS)
    {
        return refuse(
            Refusal::Predecessor,
            "promoted manifest: not a production candidate manifest",
        );
    }
    verify_artifacts(&manifest["artifacts"], "promoted manifest", true)?;
    verify_pending(&manifest, "promoted manifest")?;
    Ok(manifest)
}

/// The verified machine recipe a promoted release binds: [`RECIPE`] at `revision`, with the SHA-256
/// of its bytes. The Hub verified both against the candidate's source commit when it promoted it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipe {
    /// The commit the recipe was read at: the source commit or an ancestor of it.
    pub revision: String,
    /// The SHA-256 of [`RECIPE`]'s bytes at `revision`, lowercase hex.
    pub sha256: String,
}

/// A promoted manifest the Hub stored, read for its consumers: the approved entry of every artifact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromotedRelease {
    /// The promotion digest: the SHA-256 of the stored bytes.
    pub sha256: String,
    pub version: String,
    pub source_commit: String,
    /// The verified recipe the release was tested with. A stored manifest without an exact recipe
    /// reference is refused whole, so a consumer never plans from a missing or altered recipe.
    pub recipe: Recipe,
    pub artifacts: BTreeMap<String, Artifact>,
    /// Artifact -> (reason, since_commit) for the entries deferred under `PENDING_POLICY`.
    pub pending: BTreeMap<String, (String, String)>,
}

impl PromotedRelease {
    /// Reads promoted bytes. Their structure is re-checked; a manifest that is not a complete
    /// production candidate is refused, never partly used.
    pub fn read(bytes: &[u8]) -> Verdict<Self> {
        let manifest = read_promoted(bytes)?;
        let source = manifest["source_commit"]
            .as_str()
            .filter(|s| valid_sha(s))
            .map(str::to_owned);
        let Some(source) = source else {
            return refuse(
                Refusal::Predecessor,
                "promoted manifest: the source commit is not a full commit id",
            );
        };
        let recipe = read_recipe(&manifest["recipe"], "promoted manifest")?;
        let pending = verify_pending(&manifest, "promoted manifest")?;
        let entries = verify_artifacts(&manifest["artifacts"], "promoted manifest", true)?;
        let artifacts = entries
            .iter()
            .map(|(name, entry)| {
                let text = |key: &str| entry[key].as_str().unwrap_or_default().to_owned();
                let built_at = entry["build"]["source_commit"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let origin = if pending.contains_key(name) {
                    Origin::Pending
                } else if built_at == source {
                    Origin::Built
                } else {
                    Origin::Carried
                };
                let artifact = Artifact {
                    component: text("component"),
                    platform: text("platform"),
                    version: text("version"),
                    reference: text("ref"),
                    sha256: text("sha256"),
                    built_at,
                    origin,
                };
                (name.clone(), artifact)
            })
            .collect();
        Ok(Self {
            sha256: sha256_hex(bytes),
            version: manifest["version"].as_str().unwrap_or_default().to_owned(),
            source_commit: source,
            recipe,
            artifacts,
            pending,
        })
    }

    /// The approved entry in its original spelling, looked up by either schema-1 ID.
    #[must_use]
    pub fn artifact(&self, artifact: &str) -> Option<&Artifact> {
        self.artifacts
            .get(artifact)
            .or_else(|| self.artifacts.get(alternate_id(artifact)?))
    }

    /// The commit the approved build of `artifact` was built at: the candidate's source only when this
    /// release built it, otherwise the carried (or pending) promoted entry's own build commit.
    #[must_use]
    pub fn approved_commit(&self, artifact: &str) -> Option<&str> {
        self.artifact(artifact).map(|a| a.built_at.as_str())
    }
}

/// The inputs of [`verify`].
#[derive(Clone, Copy, Debug)]
pub struct Inputs<'a> {
    /// The candidate's exact bytes.
    pub candidate: &'a [u8],
    /// The compatibility evidence's exact bytes.
    pub evidence: &'a [u8],
    /// The Hub's active promoted manifest bytes, or None while it holds no promotion.
    pub promoted: Option<&'a [u8]>,
    pub trust: &'a Trust,
    pub facts: &'a SourceFacts,
}

/// Verifies a candidate against the Hub's active promotion and GitHub's facts.
pub fn verify(inputs: Inputs<'_>) -> Verdict<VerifiedCandidate> {
    let Inputs {
        candidate,
        evidence,
        promoted,
        trust,
        facts,
    } = inputs;
    let manifest = parse_canonical(candidate, "candidate")?;
    if manifest.get("schema") != Some(&Value::from(MANIFEST_SCHEMA)) {
        return refuse(
            Refusal::Schema,
            format!("candidate: schema is not {MANIFEST_SCHEMA}"),
        );
    }
    if manifest.get("outcome") != Some(&Value::from("candidate"))
        || !exactly(&manifest, &CANDIDATE_KEYS)
    {
        return refuse(
            Refusal::Schema,
            "candidate: not a production candidate manifest (a preview, fixture or failed attempt is never promoted)",
        );
    }
    if let Some(why) = release_version(&manifest["version"]) {
        return refuse(
            Refusal::Schema,
            format!("candidate: version {} {why}", manifest["version"]),
        );
    }
    let version = manifest["version"].as_str().unwrap_or_default().to_owned();
    if !is_commit(&manifest["source_commit"]) || !is_commit(&manifest["source_tree"]) {
        return refuse(
            Refusal::Schema,
            "candidate: source commit and tree must be full object ids",
        );
    }
    let source = manifest["source_commit"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let Some(bootstrap) = manifest["bootstrap"].as_bool() else {
        return refuse(Refusal::Schema, "candidate: bootstrap must be a boolean");
    };
    let Some(evidence_sha256) = manifest["evidence_sha256"]
        .as_str()
        .filter(|d| is_sha256(d))
        .map(str::to_owned)
    else {
        return refuse(
            Refusal::Schema,
            "candidate: evidence_sha256 is not a SHA-256",
        );
    };

    let (run_id, run_attempt) = verify_provenance(&manifest["provenance"], &source, trust, facts)?;
    verify_source(&manifest, &source, facts)?;
    let recipe_sha256 = verify_recipe(&manifest["recipe"], facts, "candidate")?;

    let prior = promoted.map(read_promoted).transpose()?;
    let previous_sha256 = verify_predecessor(
        &manifest,
        promoted,
        prior.as_ref(),
        bootstrap,
        &version,
        facts,
    )?;

    let artifacts = verify_artifacts(&manifest["artifacts"], "candidate", false)?;
    let pending = verify_pending(&manifest, "candidate")?;
    let context = Context {
        source: &source,
        version: &version,
        run_id,
        run_attempt,
        trust,
        facts,
    };
    let origins = classify(&artifacts, &pending, prior.as_ref(), &context)?;

    let recipe_changed = prior
        .as_ref()
        .is_none_or(|prior| prior["recipe"]["sha256"] != manifest["recipe"]["sha256"]);
    verify_evidence(
        evidence,
        &evidence_sha256,
        &manifest,
        &artifacts,
        recipe_changed,
    )?;

    let artifacts = artifacts
        .iter()
        .map(|(name, entry)| {
            let text = |key: &str| entry[key].as_str().unwrap_or_default().to_owned();
            let artifact = Artifact {
                component: text("component"),
                platform: text("platform"),
                version: text("version"),
                reference: text("ref"),
                sha256: text("sha256"),
                built_at: entry["build"]["source_commit"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                origin: origins[name.as_str()],
            };
            (name.clone(), artifact)
        })
        .collect();
    Ok(VerifiedCandidate {
        sha256: sha256_hex(candidate),
        bytes: candidate.to_vec(),
        evidence: evidence.to_vec(),
        evidence_sha256,
        version,
        source_commit: source,
        bootstrap,
        previous_sha256,
        recipe_sha256,
        run_id,
        run_attempt,
        artifacts,
        pending,
    })
}

/// The trusted repository and workflow, and the exact run attempt GitHub reports as a successful push
/// run on the trusted branch at the source commit.
fn verify_provenance(
    provenance: &Value,
    source: &str,
    trust: &Trust,
    facts: &SourceFacts,
) -> Verdict<(u64, u64)> {
    let run = object(provenance, Refusal::Provenance, "candidate: provenance")?;
    let (Some(run_id), Some(run_attempt)) =
        (positive(&run["run_id"]), positive(&run["run_attempt"]))
    else {
        return refuse(
            Refusal::Provenance,
            "candidate: provenance must be exactly repository, workflow and positive run_id and run_attempt",
        );
    };
    if !exactly(run, &PROVENANCE_KEYS) {
        return refuse(
            Refusal::Provenance,
            "candidate: provenance must be exactly repository, workflow, run_id and run_attempt",
        );
    }
    let repository = run["repository"].as_str().unwrap_or_default();
    if !repository.eq_ignore_ascii_case(&trust.repository) {
        return refuse(
            Refusal::Provenance,
            format!(
                "candidate: repository {repository:?} is not {}",
                trust.repository
            ),
        );
    }
    if run["workflow"] != trust.workflow.as_str() {
        return refuse(
            Refusal::Provenance,
            format!(
                "candidate: workflow {} is not {}",
                run["workflow"], trust.workflow
            ),
        );
    }
    trusted_run(
        &facts.run,
        run_id,
        run_attempt,
        &trust.workflow,
        source,
        trust,
        "candidate run",
    )?;
    Ok((run_id, run_attempt))
}

/// A run attempt GitHub reports as this exact, completed, successful push run on the trusted branch.
fn trusted_run(
    run: &RunFacts,
    id: u64,
    attempt: u64,
    workflow: &str,
    source: &str,
    trust: &Trust,
    what: &str,
) -> Verdict<()> {
    if (run.id, run.run_attempt) != (id, attempt) {
        return refuse(
            Refusal::Provenance,
            format!(
                "{what}: GitHub reports run {} attempt {}, not run {id} attempt {attempt}",
                run.id, run.run_attempt
            ),
        );
    }
    if !run.repository.eq_ignore_ascii_case(&trust.repository)
        || run.path != workflow
        || run.event != "push"
        || run.head_branch.as_deref() != Some(trust.branch.as_str())
        || run.head_sha != source
    {
        return refuse(
            Refusal::Provenance,
            format!(
                "{what}: run {id} is not a {workflow} push run of {} on {} at {source}",
                trust.repository, trust.branch
            ),
        );
    }
    if run.status.as_deref() != Some("completed") || run.conclusion.as_deref() != Some("success") {
        return refuse(
            Refusal::Provenance,
            format!(
                "{what}: run {id} attempt {attempt} is {}/{}, not completed/success",
                run.status.as_deref().unwrap_or("unknown"),
                run.conclusion.as_deref().unwrap_or("none")
            ),
        );
    }
    Ok(())
}

fn verify_source(manifest: &Map<String, Value>, source: &str, facts: &SourceFacts) -> Verdict<()> {
    if !facts.source_on_branch {
        return refuse(
            Refusal::Source,
            format!("candidate: source commit {source} is not on the trusted branch"),
        );
    }
    if manifest["source_tree"] != facts.source_tree.as_str() {
        return refuse(
            Refusal::Source,
            format!(
                "candidate: source tree {} is not the tree of {source}",
                manifest["source_tree"]
            ),
        );
    }
    if !facts.required_check_passed {
        return refuse(
            Refusal::Source,
            format!("candidate: the required check did not pass at {source}"),
        );
    }
    Ok(())
}

/// The shape of a recipe reference: exactly a full revision, the path [`RECIPE`] and a SHA-256.
fn read_recipe(recipe: &Value, what: &str) -> Verdict<Recipe> {
    let recipe = object(recipe, Refusal::Recipe, &format!("{what}: recipe"))?;
    let digest = recipe
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|d| is_sha256(d));
    let revision = recipe
        .get("revision")
        .filter(|r| is_commit(r))
        .and_then(Value::as_str);
    let (true, Some(sha256), Some(revision)) = (
        exactly(recipe, &["path", "revision", "sha256"]),
        digest,
        revision,
    ) else {
        return refuse(
            Refusal::Recipe,
            format!("{what}: recipe must be exactly a full revision, path and sha256"),
        );
    };
    if recipe["path"] != RECIPE {
        return refuse(
            Refusal::Recipe,
            format!("{what}: recipe path {} is not {RECIPE}", recipe["path"]),
        );
    }
    Ok(Recipe {
        revision: revision.to_owned(),
        sha256: sha256.to_owned(),
    })
}

/// `release_manifest.verified_recipe` and the source binding of `verified_source`: the recipe digest.
fn verify_recipe(recipe: &Value, facts: &SourceFacts, what: &str) -> Verdict<String> {
    let recipe = read_recipe(recipe, what)?;
    if facts.recipe_at_source.as_deref() != Some(recipe.sha256.as_str())
        || !facts.recipe_revision_is_ancestor
    {
        return refuse(
            Refusal::Recipe,
            format!("{what}: its recipe reference is not the recipe at its source commit"),
        );
    }
    Ok(recipe.sha256)
}

/// The predecessor is exactly the Hub's active promotion; a bootstrap only while it holds none.
fn verify_predecessor(
    manifest: &Map<String, Value>,
    promoted: Option<&[u8]>,
    prior: Option<&Map<String, Value>>,
    bootstrap: bool,
    version: &str,
    facts: &SourceFacts,
) -> Verdict<Option<String>> {
    let previous = &manifest["previous"];
    let (Some(bytes), Some(prior)) = (promoted, prior) else {
        if !bootstrap || !previous.is_null() {
            return refuse(
                Refusal::Predecessor,
                "candidate: the Hub holds no promoted release, so only an explicit bootstrap candidate (previous null) is accepted",
            );
        }
        return Ok(None);
    };
    if bootstrap || previous.is_null() {
        return refuse(
            Refusal::Predecessor,
            "candidate: a bootstrap candidate is accepted only while the Hub holds no promoted release",
        );
    }
    let digest = sha256_hex(bytes);
    let expected = serde_json::json!({
        "manifest_sha256": digest,
        "version": prior["version"],
        "source_commit": prior["source_commit"],
    });
    if *previous != expected {
        return refuse(
            Refusal::Predecessor,
            format!(
                "candidate: previous {previous} is not the active promotion {digest} ({} at {})",
                prior["version"], prior["source_commit"]
            ),
        );
    }
    if facts.predecessor_is_ancestor != Some(true) {
        return refuse(
            Refusal::Predecessor,
            format!(
                "candidate: the active promotion's source commit {} is not an ancestor of the candidate",
                prior["source_commit"]
            ),
        );
    }
    let used: BTreeSet<&str> = std::iter::once(&prior["version"])
        .chain(
            prior["artifacts"]
                .as_object()
                .into_iter()
                .flat_map(|a| a.values().map(|e| &e["version"])),
        )
        .filter_map(Value::as_str)
        .collect();
    if used.contains(version) {
        return refuse(
            Refusal::Predecessor,
            format!("candidate: version {version} was already used by the promoted release"),
        );
    }
    Ok(Some(digest))
}

/// The candidate's own bindings a rebuilt artifact must match.
struct Context<'a> {
    source: &'a str,
    version: &'a str,
    run_id: u64,
    run_attempt: u64,
    trust: &'a Trust,
    facts: &'a SourceFacts,
}

/// Each artifact's origin: a rebuilt entry must be this candidate's build, every other the promoted
/// entry except for its verified component spelling, and `pending` must follow the deferral policy across promotions.
fn classify<'a>(
    artifacts: &'a Map<String, Value>,
    pending: &BTreeMap<String, (String, String)>,
    prior: Option<&Map<String, Value>>,
    context: &Context<'_>,
) -> Verdict<BTreeMap<&'a str, Origin>> {
    let source = context.source;
    let empty = Map::new();
    let prior_artifacts = prior
        .and_then(|p| p["artifacts"].as_object())
        .unwrap_or(&empty);
    let prior_pending = prior
        .and_then(|p| p["pending"].as_object())
        .unwrap_or(&empty);
    if prior.is_none() && !pending.is_empty() {
        return refuse(
            Refusal::Pending,
            "candidate: the first release cannot defer an artifact: there is no promoted entry to carry forward",
        );
    }
    let mut origins = BTreeMap::new();
    for (name, entry) in artifacts {
        // Both manifests have already bound their components and platforms to exact IDs.
        // Look up the build and its pending history under the same predecessor ID.
        let previous = if prior_artifacts.contains_key(name) {
            name.as_str()
        } else {
            alternate_id(name).unwrap_or(name)
        };
        let carried = prior_artifacts.get(previous).is_some_and(|old| {
            ENTRY_KEYS
                .iter()
                .all(|&key| key == "component" || old[key] == entry[key])
        });
        let origin = if !carried {
            if pending.contains_key(name) {
                return refuse(
                    Refusal::Pending,
                    format!(
                        "candidate: {name} is pending but is not the promoted entry; a pending artifact is never a build of the candidate"
                    ),
                );
            }
            verify_built(name, entry, context, prior.is_some())?;
            Origin::Built
        } else if let Some((_, since)) = pending.get(name) {
            if let Some(item) = prior_pending.get(previous) {
                if item["since_commit"] != since.as_str() {
                    return refuse(
                        Refusal::Pending,
                        format!(
                            "candidate: pending {name} must keep the commit it first became pending at ({})",
                            item["since_commit"]
                        ),
                    );
                }
            } else if since != source {
                return refuse(
                    Refusal::Pending,
                    format!(
                        "candidate: newly pending {name} must be pending since the candidate's source commit"
                    ),
                );
            }
            Origin::Pending
        } else if prior_pending.contains_key(previous) {
            return refuse(
                Refusal::Pending,
                format!(
                    "candidate: {name} was pending and was not rebuilt, so it must stay pending (its change would be dropped)"
                ),
            );
        } else {
            Origin::Carried
        };
        origins.insert(name.as_str(), origin);
    }
    Ok(origins)
}

/// A rebuilt entry: built at the source commit with the candidate's version by its run attempt, or
/// by its external producer's verified run.
fn verify_built(name: &str, entry: &Value, context: &Context<'_>, has_prior: bool) -> Verdict<()> {
    let Context {
        source,
        version,
        run_id,
        run_attempt,
        trust,
        facts,
    } = *context;
    let build = &entry["build"];
    let what = if has_prior {
        "differs from the promoted entry, so it must be a build of the candidate"
    } else {
        "must be built by the bootstrap candidate"
    };
    if build["source_commit"] != source || entry["version"] != version {
        return refuse(
            Refusal::CarriedForward,
            format!(
                "candidate: {name} {what}, but it was built at {} as {} (carry-forward must preserve the promoted build)",
                build["source_commit"], entry["version"]
            ),
        );
    }
    let built = (
        build["run_id"].as_u64().unwrap_or_default(),
        build["run_attempt"].as_u64().unwrap_or_default(),
    );
    match build.get("workflow").and_then(Value::as_str) {
        None if built == (run_id, run_attempt) => Ok(()),
        None => refuse(
            Refusal::CarriedForward,
            format!(
                "candidate: {name} comes from run {} attempt {}, not run {run_id} attempt {run_attempt} (mixed run attempts)",
                built.0, built.1
            ),
        ),
        Some(workflow) => {
            if built.0 == run_id {
                return refuse(
                    Refusal::CarriedForward,
                    format!(
                        "candidate: {name}'s external producer cannot be the candidate's own run"
                    ),
                );
            }
            let Some(run) = facts
                .external_runs
                .get(name)
                .or_else(|| facts.external_runs.get(alternate_id(name)?))
            else {
                return refuse(
                    Refusal::Provenance,
                    format!("candidate: GitHub reported no run for {name}'s external producer"),
                );
            };
            trusted_run(run, built.0, built.1, workflow, source, trust, name)
        }
    }
}

/// `release_manifest.verify_evidence` and the candidate's bindings of it.
fn verify_evidence(
    bytes: &[u8],
    digest: &str,
    manifest: &Map<String, Value>,
    artifacts: &Map<String, Value>,
    recipe_changed: bool,
) -> Verdict<()> {
    let actual = sha256_hex(bytes);
    if actual != digest {
        return refuse(
            Refusal::Evidence,
            format!("evidence: its bytes have SHA-256 {actual}, not the bound {digest}"),
        );
    }
    let Ok(Value::Object(evidence)) = serde_json::from_slice::<Value>(bytes) else {
        return refuse(Refusal::Evidence, "evidence: not a JSON object");
    };
    let get = |key: &str| evidence.get(key).unwrap_or(&Value::Null);
    if get("schema") != EVIDENCE_SCHEMA {
        return refuse(
            Refusal::Evidence,
            format!("evidence: schema is not {EVIDENCE_SCHEMA}"),
        );
    }
    if get("result") != "pass" {
        return refuse(
            Refusal::Evidence,
            format!("evidence: result is {}, not pass", get("result")),
        );
    }
    if get("source_commit") != &manifest["source_commit"] {
        return refuse(
            Refusal::Evidence,
            format!(
                "evidence: tested {}, not the candidate",
                get("source_commit")
            ),
        );
    }
    if get("run") != &manifest["provenance"] {
        return refuse(
            Refusal::Evidence,
            "evidence: from another run or attempt than the candidate (mixed run attempts)",
        );
    }
    if get("recipe") != &manifest["recipe"] {
        return refuse(
            Refusal::Evidence,
            "evidence: tested a different recipe than the candidate binds",
        );
    }
    let tested = object(get("artifacts"), Refusal::Evidence, "evidence: artifacts")?;
    if keys(tested) != keys(artifacts) {
        return refuse(
            Refusal::Evidence,
            "evidence: does not cover exactly the candidate's artifacts",
        );
    }
    for (name, entry) in artifacts {
        let seen = &tested[name];
        if seen.get("sha256") != Some(&entry["sha256"]) {
            return refuse(
                Refusal::Evidence,
                format!("evidence: {name} was tested with a different digest"),
            );
        }
        if seen.get("platform") != Some(&entry["platform"]) {
            return refuse(
                Refusal::Evidence,
                format!("evidence: {name} was tested on another platform"),
            );
        }
    }
    let Some(ran) = get("checks").as_array().filter(|c| !c.is_empty()) else {
        return refuse(
            Refusal::Evidence,
            "evidence: no compatibility checks ran; digests alone are not evidence",
        );
    };
    let no_list = Value::Array(Vec::new());
    let mut exercised = BTreeSet::new();
    for check in ran {
        let name = check.get("name").and_then(Value::as_str);
        let listed = check.get("artifacts").unwrap_or(&no_list);
        let roles = check.get("roles").unwrap_or(&no_list);
        let (Some(name), Some(listed), true) = (name, listed.as_array(), roles.is_array()) else {
            return refuse(
                Refusal::Evidence,
                format!("evidence: unreadable check {check}"),
            );
        };
        if check.get("result") != Some(&Value::from("pass")) {
            return refuse(
                Refusal::Evidence,
                format!("evidence: check {name} did not pass"),
            );
        }
        let platform = check.get("platform").unwrap_or(&Value::Null);
        for artifact in listed {
            let Some(entry) = artifact.as_str().and_then(|a| artifacts.get(a)) else {
                return refuse(
                    Refusal::Evidence,
                    format!("evidence: check {name} names unknown artifact {artifact}"),
                );
            };
            if &entry["platform"] != platform {
                return refuse(
                    Refusal::Evidence,
                    format!("evidence: check {name} ran {artifact} on {platform}"),
                );
            }
            exercised.insert(artifact.as_str().unwrap_or_default());
        }
    }
    let unexercised: Vec<&str> = artifacts
        .keys()
        .map(String::as_str)
        .filter(|name| !exercised.contains(name))
        .collect();
    if !unexercised.is_empty() {
        return refuse(
            Refusal::Evidence,
            format!("evidence: no passing check exercised {unexercised:?}"),
        );
    }
    if recipe_changed {
        for proof in BASELINE_PROOFS {
            let ran_on_node = ran.iter().any(|check| {
                check.get("name") == Some(&Value::from(proof))
                    && check.get("platform") == Some(&Value::from(NODE_PLATFORM))
            });
            if !ran_on_node {
                return refuse(
                    Refusal::Evidence,
                    format!(
                        "evidence: the recipe changed but {proof} did not run on {NODE_PLATFORM}"
                    ),
                );
            }
        }
    }
    Ok(())
}

// GitHub: the facts the verifier checks a candidate against.

#[derive(Deserialize)]
struct RunReply {
    id: u64,
    run_attempt: u64,
    path: String,
    event: String,
    head_branch: Option<String>,
    head_sha: String,
    status: Option<String>,
    conclusion: Option<String>,
    repository: RunRepository,
}

#[derive(Deserialize)]
struct RunRepository {
    full_name: String,
}

/// A run attempt reply (`GET /repos/{repo}/actions/runs/{id}/attempts/{attempt}`).
pub(crate) fn parse_run(value: Value) -> Result<RunFacts> {
    let run: RunReply = serde_json::from_value(value).map_err(|_| GitHubError::Unavailable)?;
    Ok(RunFacts {
        id: run.id,
        run_attempt: run.run_attempt,
        path: run.path,
        event: run.event,
        head_branch: run.head_branch,
        head_sha: run.head_sha,
        status: run.status,
        conclusion: run.conclusion,
        repository: run.repository.full_name,
    })
}

/// The tree of a commit reply (`GET /repos/{repo}/git/commits/{sha}`).
pub(crate) fn parse_tree(value: &Value, commit: &str) -> Result<String> {
    if value["sha"] != commit {
        return Err(GitHubError::Unavailable);
    }
    value["tree"]["sha"]
        .as_str()
        .filter(|sha| valid_sha(sha))
        .map(str::to_owned)
        .ok_or(GitHubError::Unavailable)
}

/// The SHA-256 of a file contents reply (`GET /repos/{repo}/contents/{path}?ref=`).
pub(crate) fn parse_contents_sha256(value: &Value) -> Result<String> {
    if value["type"] != "file" || value["encoding"] != "base64" {
        return Err(GitHubError::Unavailable);
    }
    let encoded: String = value["content"]
        .as_str()
        .ok_or(GitHubError::Unavailable)?
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| GitHubError::Unavailable)?;
    Ok(sha256_hex(&bytes))
}

/// The candidate fields [`Settings::source_facts`] needs, read without verifying anything.
struct Claims {
    source: String,
    run_id: u64,
    run_attempt: u64,
    recipe_revision: Option<String>,
    predecessor_source: Option<String>,
    external: Vec<(String, u64, u64)>,
}

fn claims(candidate: &[u8], promoted: Option<&[u8]>) -> Option<Claims> {
    let manifest: Value = serde_json::from_slice(candidate).ok()?;
    let source = manifest["source_commit"]
        .as_str()
        .filter(|s| valid_sha(s))?;
    let external = manifest["artifacts"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, entry)| {
            entry["build"]["source_commit"] == source && entry["build"].get("workflow").is_some()
        })
        .filter_map(|(name, entry)| {
            Some((
                name.clone(),
                positive(&entry["build"]["run_id"])?,
                positive(&entry["build"]["run_attempt"])?,
            ))
        })
        .collect();
    let predecessor_source = promoted
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok())
        .and_then(|p| p["source_commit"].as_str().map(str::to_owned));
    Some(Claims {
        source: source.to_owned(),
        run_id: positive(&manifest["provenance"]["run_id"])?,
        run_attempt: positive(&manifest["provenance"]["run_attempt"])?,
        recipe_revision: manifest["recipe"]["revision"]
            .as_str()
            .filter(|s| valid_sha(s))
            .map(str::to_owned),
        predecessor_source: predecessor_source.filter(|s| valid_sha(s)),
        external,
    })
}

impl Source<'_> {
    async fn get(&self, path: String, query: &[(&str, &str)]) -> Result<Value> {
        let reply = send(
            request(Method::GET, self.api, &path)
                .token(&self.token)
                .query(query),
        )
        .await?;
        ok_json(&reply)
    }

    async fn run_attempt(&self, id: u64, attempt: u64) -> Result<RunFacts> {
        let path = format!(
            "{}/actions/runs/{id}/attempts/{attempt}",
            self.settings.repository.path()
        );
        parse_run(self.get(path, &[]).await?)
    }
}

impl Settings {
    /// Collects what GitHub reports about `candidate`'s source, run attempt, recipe and predecessor.
    /// A candidate too malformed to name them is refused by [`verify`]; this returns
    /// [`GitHubError::Invalid`] for it.
    pub async fn source_facts(
        &self,
        api: &str,
        candidate: &[u8],
        promoted: Option<&[u8]>,
    ) -> Result<SourceFacts> {
        let claims = claims(candidate, promoted).ok_or(GitHubError::Invalid("release manifest"))?;
        let source = Source::open_with(self, api, &["contents", "checks", "actions"]).await?;
        let repo = self.repository.path();
        let commit = source
            .get(format!("{repo}/git/commits/{}", claims.source), &[])
            .await?;
        let source_tree = parse_tree(&commit, &claims.source)?;
        let source_on_branch = self
            .is_same_or_descendant_on_main(api, &claims.source, &claims.source)
            .await?;
        let required_check_passed = source.passed(&claims.source).await?;
        let reply = send(
            request(Method::GET, api, &format!("{repo}/contents/{RECIPE}"))
                .token(&source.token)
                .query([("ref", claims.source.as_str())]),
        )
        .await?;
        let recipe_at_source = if reply.status() == laravel::http::StatusCode::NOT_FOUND {
            None
        } else {
            Some(parse_contents_sha256(&ok_json(&reply)?)?)
        };
        let recipe_revision_is_ancestor = match &claims.recipe_revision {
            Some(revision) if *revision == claims.source => true,
            Some(revision) => source.descends_from(&claims.source, revision).await?,
            None => false,
        };
        let predecessor_is_ancestor = match &claims.predecessor_source {
            Some(base) => Some(source.descends_from(&claims.source, base).await?),
            None => None,
        };
        let run = source
            .run_attempt(claims.run_id, claims.run_attempt)
            .await?;
        let mut external_runs = BTreeMap::new();
        for (name, id, attempt) in claims.external {
            external_runs.insert(name, source.run_attempt(id, attempt).await?);
        }
        Ok(SourceFacts {
            source_tree,
            source_on_branch,
            required_check_passed,
            recipe_at_source,
            recipe_revision_is_ancestor,
            predecessor_is_ancestor,
            run,
            external_runs,
        })
    }
}

#[cfg(test)]
#[path = "manifest_tests.rs"]
mod tests;
