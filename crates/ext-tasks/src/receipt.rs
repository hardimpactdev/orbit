//! Typed receipts the agent writes under a handoff ID, as the node reads them.

use std::collections::{BTreeMap, BTreeSet};

use orbit_extension::counters::ReviewVerdict;
use orbit_hub_operations::task::TaskObjective;
use orbit_proto::conn::{MAX_RECEIPT_BYTES, ReceiptFile};
use orbit_proto::instance_check::Commit;
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Delivery {
    pub candidate_commit: Commit,
    #[serde(default)]
    check_results: Vec<Check>,
    #[serde(
        default,
        deserialize_with = "objective_evidence",
        skip_serializing_if = "Vec::is_empty"
    )]
    objective_evidence: Vec<ObjectiveEvidence>,
    #[serde(deserialize_with = "nonblank")]
    verification_summary: String,
    /// The minor reversible choices the implementer made where the brief left them open. Only the reviewer's prompt and
    /// the pull request text show them.
    #[serde(
        default,
        deserialize_with = "assumptions",
        skip_serializing_if = "Vec::is_empty"
    )]
    assumptions: Vec<String>,
    /// The logs and screenshots the helper stored beside the receipt. Only a reviewer reads them, and only as claims.
    #[serde(
        default,
        deserialize_with = "attachments",
        skip_serializing_if = "Vec::is_empty"
    )]
    attachments: Vec<Attachment>,
}

/// One file under `<git-common-dir>/orbit/evidence/<handoff>/`, as the helper stored it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Attachment {
    path: String,
    bytes: u64,
    sha256: String,
}

const MAX_ATTACHMENTS: usize = 64;
const MAX_LOG_BYTES: u64 = 1024 * 1024;
const MAX_SCREENSHOT_BYTES: u64 = 3 * 1024 * 1024;
const MAX_ATTACHED_BYTES: u64 = 32 * 1024 * 1024;

impl Attachment {
    /// Whether it is a `logs/<name>` or `screenshots/<name>` file within its size, as the helper writes it.
    fn valid(&self) -> bool {
        let (name, longest) = match self.path.split_once('/') {
            Some(("logs", name)) => (name, MAX_LOG_BYTES),
            Some(("screenshots", name)) => (name, MAX_SCREENSHOT_BYTES),
            _ => return false,
        };
        name.len() <= 128
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            && (1..=longest).contains(&self.bytes)
            && self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }
}

fn attachments<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Attachment>, D::Error> {
    let files = Vec::<Attachment>::deserialize(deserializer)?;
    let mut paths = BTreeSet::new();
    if files.len() > MAX_ATTACHMENTS
        || !files
            .iter()
            .all(|file| file.valid() && paths.insert(file.path.to_ascii_lowercase()))
        || files.iter().map(|file| file.bytes).sum::<u64>() > MAX_ATTACHED_BYTES
    {
        return Err(de::Error::custom(
            "attachments must be the files orbit-receipt stored",
        ));
    }
    Ok(files)
}

fn assumptions<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let texts = Vec::<String>::deserialize(deserializer)?;
    if texts.iter().any(|text| text.trim().is_empty()) {
        return Err(de::Error::custom("assumptions requires nonblank text"));
    }
    Ok(texts)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ObjectiveEvidence {
    id: String,
    #[serde(deserialize_with = "nonblank")]
    evidence: String,
}

fn objective_evidence<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ObjectiveEvidence>, D::Error> {
    let reports = Vec::<ObjectiveEvidence>::deserialize(deserializer)?;
    let mut ids = std::collections::HashSet::new();
    for report in &reports {
        if report.id.len() > 64
            || !crate::validation::valid_id(&report.id)
            || !ids.insert(&report.id)
        {
            return Err(de::Error::custom(
                "objective_evidence requires unique objective slugs",
            ));
        }
    }
    Ok(reports)
}

#[derive(Clone, Copy)]
enum Coverage {
    All,
    Subset,
}

/// Every way `reports` misses the saved objectives: each entry is an ID and whether its evidence is blank.
fn evidence_defects<'a>(
    items: &[TaskObjective],
    reports: impl Iterator<Item = (&'a str, bool)>,
    coverage: Coverage,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut blank = BTreeSet::new();
    let mut repeated = BTreeSet::new();
    let mut unknown = BTreeSet::new();
    for (id, is_blank) in reports {
        if !items.iter().any(|item| item.id == id) {
            unknown.insert(if id.len() <= 64 && crate::validation::valid_id(id) {
                id
            } else {
                "an ID that is not a slug"
            });
            continue;
        }
        if !seen.insert(id) {
            repeated.insert(id);
        }
        if is_blank {
            blank.insert(id);
        }
    }
    let missing: Vec<_> = items
        .iter()
        .map(|item| item.id.as_str())
        .filter(|id| matches!(coverage, Coverage::All) && !seen.contains(id))
        .collect();
    [
        ("has no entry for", missing),
        ("is blank for", blank.into_iter().collect()),
        ("repeats", repeated.into_iter().collect()),
        ("names unknown objectives:", unknown.into_iter().collect()),
    ]
    .into_iter()
    .filter(|(_, ids)| !ids.is_empty())
    .map(|(defect, ids)| format!("objective_evidence {defect} {}", ids.join(", ")))
    .collect()
}

fn validate_reports(
    items: &[TaskObjective],
    reports: &[ObjectiveEvidence],
    coverage: Coverage,
) -> Result<(), String> {
    // Blank evidence never deserializes.
    let reports = reports.iter().map(|report| (report.id.as_str(), false));
    let defects = evidence_defects(items, reports, coverage);
    if defects.is_empty() {
        Ok(())
    } else {
        Err(defects.join("; "))
    }
}

/// The most assumptions of one delivery shown, and the longest text of each in UTF-8 bytes.
const MAX_ASSUMPTIONS: usize = 20;
const MAX_ASSUMPTION: usize = 512;

/// The most objectives and commands of one delivery's claims shown, and the longest text of each in UTF-8 bytes.
const MAX_CLAIMS: usize = 32;
const MAX_CLAIM: usize = 1024;

impl Delivery {
    /// Reads the delivery in `file` for a task with objectives `items`. An unusable one answers every evidence defect
    /// with its objective IDs, beside whatever else is wrong with the receipt.
    pub(crate) fn read(file: &ReceiptFile, items: &[TaskObjective]) -> Result<Self, String> {
        let reason = match read::<Self>(file) {
            Ok(delivery) => {
                delivery.validate_objectives(items)?;
                return Ok(delivery);
            }
            Err(reason) => reason,
        };
        let Some(mut receipt) = value(file) else {
            return Err(reason);
        };
        let mut reports = match receipt.get("objective_evidence") {
            None => Vec::new(),
            Some(Value::Array(entries)) => entries.clone(),
            Some(_) => return Err(reason),
        };
        let blank = |entry: &Value| {
            entry["evidence"]
                .as_str()
                .is_none_or(|text| text.trim().is_empty())
        };
        let Some(named) = reports
            .iter()
            .map(|entry| Some((entry["id"].as_str()?, blank(entry))))
            .collect::<Option<Vec<_>>>()
        else {
            return Err(reason);
        };
        let mut defects = evidence_defects(items, named.into_iter(), Coverage::All);
        if defects.is_empty() {
            return Err(reason);
        }
        // Read it again without the defects named above, so any other one is named with them.
        let mut seen = BTreeSet::new();
        reports.retain(|entry| seen.insert(entry["id"].to_string()));
        for entry in reports.iter_mut().filter(|entry| blank(entry)) {
            entry["evidence"] = "blank".into();
        }
        receipt["objective_evidence"] = Value::Array(reports);
        if let Err(error) = serde_json::from_value::<Self>(receipt) {
            defects.push(bounded(&format!("invalid receipt: {error}")));
        }
        Err(defects.join("; "))
    }

    pub(crate) fn validate_objectives(&self, items: &[TaskObjective]) -> Result<(), String> {
        validate_reports(items, &self.objective_evidence, Coverage::All)
    }

    pub(crate) fn verification_summary(&self) -> &str {
        &self.verification_summary
    }

    /// The assumptions as data for a prompt or a pull request: one redacted, bounded line each.
    pub(crate) fn assumption_lines(&self) -> Vec<String> {
        let mut lines: Vec<_> = self
            .assumptions
            .iter()
            .take(MAX_ASSUMPTIONS)
            .map(|text| {
                let text = orbit_redact::redact_credentials(text);
                clip(text.trim(), MAX_ASSUMPTION)
            })
            .collect();
        let omitted = self.assumptions.len().saturating_sub(MAX_ASSUMPTIONS);
        if omitted > 0 {
            lines.push(format!("{omitted} more not shown"));
        }
        lines
    }

    /// The attached files as data for a reviewer's prompt, one line each. A path passes the redaction every shown text does,
    /// so it may not name the file: the ID does. It counts from E1 in the receipt's order, as Conn Server's list does.
    pub(crate) fn attachment_lines(&self) -> Vec<String> {
        self.attachments
            .iter()
            .enumerate()
            .map(|(index, file)| {
                let path = orbit_redact::redact_credentials(&file.path);
                format!("E{}: {path} ({} bytes)", index + 1, file.bytes)
            })
            .collect()
    }

    /// The digest of the attached files that a review binds, or `None` without any. Conn Server computes the same one from
    /// the receipt on disk (`conn-mcp` `tools/review/evidence.rs`), so files changed after Orbit accepted them are refused.
    pub(crate) fn attachments_digest(&self) -> Option<String> {
        if self.attachments.is_empty() {
            return None;
        }
        let mut hash = Sha256::new();
        for file in &self.attachments {
            hash.update(format!("{} {} {}\n", file.sha256, file.bytes, file.path));
        }
        Some(format!("{:x}", hash.finalize()))
    }

    /// What the implementer claims for the objectives `items`, as data for a reviewer: one redacted, bounded line each.
    /// An objective or command result the receipt leaves out, as an older one may, is named as not claimed.
    pub(crate) fn claim_lines(&self, items: &[TaskObjective]) -> Vec<String> {
        // Redact before cutting, so a cut never hides the shape of a credential.
        let shown = |text: &str| clip(orbit_redact::redact_credentials(text).trim(), MAX_CLAIM);
        let mut lines = vec![format!("summary: {}", shown(&self.verification_summary))];
        for item in items.iter().take(MAX_CLAIMS) {
            let claim = self
                .objective_evidence
                .iter()
                .find(|report| report.id == item.id)
                .map_or_else(
                    || "nothing claimed".into(),
                    |report| shown(&report.evidence),
                );
            lines.push(format!("objective {}: {claim}", item.id));
        }
        if let Some(omitted @ 1..) = items.len().checked_sub(MAX_CLAIMS) {
            lines.push(format!("{omitted} more objectives not shown"));
        }
        if self.check_results.is_empty() {
            lines.push("commands: none reported".into());
        }
        for check in self.check_results.iter().take(MAX_CLAIMS) {
            let status = match check.status {
                CheckStatus::Passed => "passed",
                CheckStatus::Failed => "failed",
                CheckStatus::Skipped => "skipped",
            };
            lines.push(format!(
                "command reported {status}: {}",
                shown(&check.command)
            ));
        }
        if let Some(omitted @ 1..) = self.check_results.len().checked_sub(MAX_CLAIMS) {
            lines.push(format!("{omitted} more commands not shown"));
        }
        lines
    }
}

/// The JSON object in `file`, whatever its fields hold.
fn value(file: &ReceiptFile) -> Option<Value> {
    let ReceiptFile::Present(text) = file else {
        return None;
    };
    (text.len() <= MAX_RECEIPT_BYTES)
        .then(|| serde_json::from_str::<Value>(text).ok())
        .flatten()
        .filter(Value::is_object)
}

/// The commit a delivery names, also when the receipt is unusable for another reason.
pub(crate) fn named_commit(file: &ReceiptFile) -> Option<Commit> {
    Commit::parse(value(file)?["candidate_commit"].as_str()?)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Check {
    #[serde(deserialize_with = "nonblank")]
    command: String,
    status: CheckStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckStatus {
    Passed,
    Failed,
    Skipped,
}

/// A review receipt: the reviewed commit and the verdict's own fields, and no other field. Orbit stores it as it reads
/// it, so a stored review reads back the same way.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Review {
    Approved {
        commit: Commit,
        #[serde(
            default,
            deserialize_with = "objective_evidence",
            skip_serializing_if = "Vec::is_empty"
        )]
        objective_evidence: Vec<ObjectiveEvidence>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        finding_outcomes: Vec<FindingOutcome>,
        #[serde(
            default,
            deserialize_with = "unrelated_defects",
            skip_serializing_if = "Vec::is_empty"
        )]
        unrelated_defects: Vec<UnrelatedDefect>,
        blocking_findings: [Finding; 0],
        #[serde(deserialize_with = "nonblank")]
        title: String,
        #[serde(deserialize_with = "nonblank")]
        body: String,
    },
    ChangesRequested {
        commit: Commit,
        #[serde(
            default,
            deserialize_with = "objective_evidence",
            skip_serializing_if = "Vec::is_empty"
        )]
        objective_evidence: Vec<ObjectiveEvidence>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        finding_outcomes: Vec<FindingOutcome>,
        #[serde(
            default,
            deserialize_with = "unrelated_defects",
            skip_serializing_if = "Vec::is_empty"
        )]
        unrelated_defects: Vec<UnrelatedDefect>,
        blocking_findings: Vec<Finding>,
    },
}

impl Review {
    pub(crate) fn validate_objectives(&self, items: &[TaskObjective]) -> Result<(), String> {
        let (reports, coverage) = match self {
            Self::Approved {
                objective_evidence, ..
            } => (objective_evidence, Coverage::All),
            Self::ChangesRequested {
                objective_evidence, ..
            } => (objective_evidence, Coverage::Subset),
        };
        validate_reports(items, reports, coverage)
    }

    /// The verdict as the event counters know it.
    pub(crate) const fn verdict(&self) -> ReviewVerdict {
        match self {
            Self::Approved { .. } => ReviewVerdict::Approved,
            Self::ChangesRequested { .. } => ReviewVerdict::ChangesRequested,
        }
    }

    /// The reviewed commit.
    pub(crate) fn commit(&self) -> &Commit {
        match self {
            Self::Approved { commit, .. } | Self::ChangesRequested { commit, .. } => commit,
        }
    }

    /// The blocking findings: none unless changes were requested.
    pub(crate) fn findings(&self) -> &[Finding] {
        match self {
            Self::ChangesRequested {
                blocking_findings, ..
            } => blocking_findings,
            Self::Approved { .. } => &[],
        }
    }

    /// Takes the defects outside the task out of the receipt. They have their own records, so the stored review holds only
    /// what decides the verdict, as every version reads it.
    pub(crate) fn take_unrelated_defects(&mut self) -> Vec<UnrelatedDefect> {
        match self {
            Self::Approved {
                unrelated_defects, ..
            }
            | Self::ChangesRequested {
                unrelated_defects, ..
            } => std::mem::take(unrelated_defects),
        }
    }

    fn outcomes(&self) -> &[FindingOutcome] {
        match self {
            Self::Approved {
                finding_outcomes, ..
            }
            | Self::ChangesRequested {
                finding_outcomes, ..
            } => finding_outcomes,
        }
    }

    pub(crate) fn still_blocking(&self) -> BTreeMap<FindingId, String> {
        self.outcomes()
            .iter()
            .filter(|outcome| outcome.outcome == Resolution::StillBlocking)
            .map(|outcome| (outcome.id, outcome.evidence.clone()))
            .collect()
    }

    /// The review without the IDs the Hub gave to findings that came without any. Those have no condition.
    pub(crate) fn without_hub_ids(mut self) -> Self {
        if let Self::ChangesRequested {
            finding_outcomes,
            blocking_findings,
            ..
        } = &mut self
            && finding_outcomes.is_empty()
            && blocking_findings
                .iter()
                .all(|finding| finding.resolution_condition.is_none())
        {
            for finding in blocking_findings {
                finding.id = None;
            }
        }
        self
    }

    /// Whether the reviewer used numbered findings or outcomes. Each turn, and the wake of a macOS task Instance, refreshes
    /// its `orbit-receipt`, but an Orbit Agent from before that refresh leaves the one it was provisioned with, and an
    /// older one can only hand in findings without IDs.
    fn numbered(&self) -> bool {
        !self.outcomes().is_empty()
            || self
                .findings()
                .iter()
                .any(|finding| finding.id.is_some() || finding.resolution_condition.is_some())
    }

    /// The rules a receipt obeys on its own, whatever came before it. `orbit-receipt` applies the same ones.
    fn check_shape(&self) -> Result<(), String> {
        let mut resolved = BTreeSet::new();
        let mut blocking = BTreeSet::new();
        for outcome in self.outcomes() {
            let set = match outcome.outcome {
                Resolution::Resolved => &mut resolved,
                Resolution::StillBlocking => &mut blocking,
            };
            if !set.insert(outcome.id)
                || (resolved.contains(&outcome.id) && blocking.contains(&outcome.id))
            {
                return Err(format!("finding_outcomes repeats {}", outcome.id));
            }
        }
        match self {
            Self::Approved { .. } if !blocking.is_empty() => {
                return Err("an approved receipt has no still_blocking finding".into());
            }
            Self::ChangesRequested {
                blocking_findings, ..
            } if blocking_findings.is_empty() && blocking.is_empty() => {
                return Err("changes_requested requires a blocking finding".into());
            }
            _ => {}
        }
        if !self.numbered() {
            return Ok(());
        }
        let mut seen = BTreeSet::new();
        let mut new = BTreeSet::new();
        for finding in self.findings() {
            let Some(id) = finding.id else {
                return Err("every blocking finding needs an id".into());
            };
            if !seen.insert(id) {
                return Err(format!("blocking_findings repeats {id}"));
            }
            if resolved.contains(&id) {
                return Err(format!("{id} is both resolved and blocking"));
            }
            if blocking.contains(&id) {
                continue;
            }
            if finding.resolution_condition.is_none() {
                return Err(format!("{id} needs a resolution_condition"));
            }
            if finding.repair_regression.is_some() != finding.regression_evidence.is_some() {
                return Err(format!(
                    "{id} needs repair_regression and regression_evidence together: the changed_location, its cause and the failure"
                ));
            }
            new.insert(id);
        }
        if self.outcomes().is_empty() && new.first().is_some_and(|id| id.0 != 1) {
            return Err("the first findings are numbered from F1".into());
        }
        if new
            .iter()
            .zip(new.iter().skip(1))
            .any(|(id, next)| next.0 != id.0 + 1)
        {
            return Err("new findings need consecutive ids".into());
        }
        Ok(())
    }

    /// Checks the verdict against what this review had to decide and completes it: a finding that still blocks is kept
    /// with the ID and criteria it was raised with, so `blocking_findings` names every unresolved blocker once.
    pub(crate) fn settle(mut self, inventory: &Inventory<'_>) -> Result<Self, String> {
        self.check_shape()?;
        let Some(unresolved) = inventory.unresolved else {
            return Err("the unresolved findings of the previous review are missing".into());
        };
        let next = inventory.used + 1;
        if !self.numbered() {
            // An older `orbit-receipt`, which an older Orbit Agent does not refresh, cannot report outcomes. Its change
            // request leaves every earlier finding open. An approval must decide each of them, and so must any review
            // that could.
            let legacy = unresolved
                .iter()
                .all(|finding| finding.resolution_condition.is_none());
            match &mut self {
                Self::ChangesRequested {
                    blocking_findings, ..
                } if legacy => {
                    blocking_findings
                        .retain(|new| !unresolved.iter().any(|open| new.repeats(open)));
                    for (id, finding) in (next..).zip(blocking_findings.iter_mut()) {
                        finding.id = Some(FindingId(id));
                    }
                    blocking_findings.splice(0..0, unresolved.iter().cloned());
                }
                _ if unresolved.is_empty() => {}
                _ => return Err(missing(unresolved.iter())),
            }
            return Ok(self);
        }
        let outcomes: BTreeMap<_, _> = self
            .outcomes()
            .iter()
            .map(|outcome| (outcome.id, outcome.outcome))
            .collect();
        let mut known = BTreeMap::new();
        for finding in unresolved {
            if let Some(id) = finding.id {
                known.insert(id, finding);
            }
        }
        if let Some(id) = outcomes.keys().find(|id| !known.contains_key(id)) {
            return Err(format!("{id} is not an unresolved finding of this review"));
        }
        if outcomes.len() < known.len() {
            return Err(missing(known.values().copied().filter(|finding| {
                finding.id.is_some_and(|id| !outcomes.contains_key(&id))
            })));
        }
        let Self::ChangesRequested {
            blocking_findings, ..
        } = &mut self
        else {
            return Ok(self);
        };
        let mut raised = BTreeMap::new();
        for finding in std::mem::take(blocking_findings) {
            if let Some(id) = finding.id {
                raised.insert(id, finding);
            }
        }
        for (id, original) in known {
            let repeated = raised.remove(&id);
            if outcomes.get(&id) != Some(&Resolution::StillBlocking) {
                continue;
            }
            let mut kept = original.clone();
            if let Some(repeated) = repeated {
                if !repeated.repeats(original) {
                    return Err(format!(
                        "{id} changed its category, description or resolution_condition: leave it out of blocking_findings or repeat it exactly"
                    ));
                }
                kept.resolution_condition =
                    kept.resolution_condition.or(repeated.resolution_condition);
            }
            blocking_findings.push(kept);
        }
        for (expected, (id, finding)) in (next..).zip(raised) {
            if id.0 < next {
                return Err(format!(
                    "{id} was already used: number new findings from F{next}"
                ));
            }
            if id.0 != expected {
                return Err(format!("number new findings from F{next}"));
            }
            if inventory.repair && finding.repair_regression.is_none() {
                return Err(format!(
                    "{id} is new in a repair review: declare repair_regression as introduced or exposed"
                ));
            }
            blocking_findings.push(finding);
        }
        Ok(self)
    }
}

fn missing<'a>(findings: impl Iterator<Item = &'a Finding>) -> String {
    let ids: Vec<_> = findings
        .filter_map(|finding| finding.id)
        .map(|id| id.to_string())
        .collect();
    format!(
        "finding_outcomes needs one entry for each of {}",
        ids.join(", ")
    )
}

/// What a review must decide: the findings no review resolved yet, and how new ones are numbered.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Inventory<'a> {
    /// `None` when the last review's findings are not known.
    pub unresolved: Option<&'a [Finding]>,
    /// The highest finding number ever used in this work.
    pub used: u16,
    /// A repair review: a new finding must be a regression the repair introduced or exposed.
    pub repair: bool,
}

impl Default for Inventory<'_> {
    fn default() -> Self {
        Self {
            unresolved: Some(&[]),
            used: 0,
            repair: false,
        }
    }
}

/// `F1`, `F2` and so on. An ID never names another finding later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub(crate) struct FindingId(pub u16);

impl std::fmt::Display for FindingId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "F{}", self.0)
    }
}

impl From<FindingId> for String {
    fn from(id: FindingId) -> Self {
        id.to_string()
    }
}

impl TryFrom<String> for FindingId {
    type Error = &'static str;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        text.strip_prefix('F')
            .filter(|n| (1..=4).contains(&n.len()) && !n.starts_with('0'))
            .filter(|n| n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse().ok())
            .map(Self)
            .ok_or("expected a finding id such as F1")
    }
}

/// A blocking finding. Records from before findings were numbered have no `id` and no `resolution_condition`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Finding {
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<FindingId>,
    pub category: Category,
    #[serde(deserialize_with = "nonblank")]
    pub description: String,
    /// What a reviewer can observe once the finding is resolved.
    #[serde(
        default,
        deserialize_with = "present_text",
        skip_serializing_if = "Option::is_none"
    )]
    pub resolution_condition: Option<String>,
    /// How a finding first raised in a repair review relates to that repair.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub repair_regression: Option<RepairRegression>,
    /// Why the repair is to blame, required beside `repair_regression`. Records from before it have none.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub regression_evidence: Option<RegressionEvidence>,
}

impl Finding {
    /// Whether this names `original` with the same criteria. A condition may be added to a finding that had none.
    fn repeats(&self, original: &Self) -> bool {
        self.category == original.category
            && self.description == original.description
            && (original.resolution_condition.is_none()
                || self.resolution_condition == original.resolution_condition)
            && (self.repair_regression.is_none()
                || self.repair_regression == original.repair_regression)
            && (self.regression_evidence.is_none()
                || self.regression_evidence == original.regression_evidence)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RepairRegression {
    Introduced,
    Exposed,
}

/// How a repair caused a new blocker. Orbit checks that each part is there. The next reviewer checks that it is true.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegressionEvidence {
    /// What the repair changed, such as a file with its line or symbol.
    #[serde(deserialize_with = "nonblank")]
    pub changed_location: String,
    /// How that change introduced or exposed the defect.
    #[serde(deserialize_with = "nonblank")]
    pub cause: String,
    /// The material failure someone can observe.
    #[serde(deserialize_with = "nonblank")]
    pub failure: String,
}

/// The most defects outside the task one review reports. `orbit-receipt` and Conn's `orbit_review_receipt` hold the same
/// limits.
const MAX_UNRELATED_DEFECTS: usize = 5;

/// A confirmed defect outside the task that was there before its change. It is untrusted text beside the verdict: it is no
/// finding, proves no objective and chooses nothing about the task the Hub files for it ([`crate::defects`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnrelatedDefect {
    /// A slug the reviewer gives the failure. It tells independent failures at one symbol apart, and a later review that
    /// reports the same one repeats it.
    pub id: String,
    pub title: String,
    /// The repository-relative file.
    pub path: String,
    /// The function, type, key or heading in that file. Line numbers move between reviews.
    pub symbol: String,
    /// What was observed to fail.
    pub failure: String,
    pub reproduction: String,
    pub impact: String,
}

impl UnrelatedDefect {
    /// Each field with its longest text in characters, and whether it is a single line.
    pub(crate) fn fields(&self) -> [(&'static str, &str, usize, bool); 7] {
        [
            ("id", &self.id, 64, true),
            ("title", &self.title, 120, true),
            ("path", &self.path, 300, true),
            ("symbol", &self.symbol, 120, true),
            ("failure", &self.failure, 1000, false),
            ("reproduction", &self.reproduction, 2000, false),
            ("impact", &self.impact, 500, false),
        ]
    }

    /// The path, symbol and ID, which tell one defect from another within a task whatever words describe it.
    pub(crate) fn identity(&self) -> [&str; 3] {
        let mut symbol = self.symbol.trim();
        while let Some(name) = symbol.strip_suffix("()") {
            symbol = name.trim_end();
        }
        [&self.path, symbol, &self.id]
    }

    /// Names the field at fault only, never its text.
    fn check(&self) -> Result<(), String> {
        for (field, text, max, line) in self.fields() {
            if text.trim().is_empty() || text.chars().count() > max {
                return Err(format!(
                    "unrelated_defects {field} must be nonblank text of at most {max} characters"
                ));
            }
            if line && text.chars().any(char::is_control) {
                return Err(format!("unrelated_defects {field} must be one line"));
            }
        }
        if self
            .path
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err("unrelated_defects path must be a repository-relative file".into());
        }
        if !crate::validation::valid_id(&self.id) {
            return Err("unrelated_defects id must be a lowercase slug".into());
        }
        if self.identity()[1].is_empty() {
            return Err("unrelated_defects symbol must name something in the file".into());
        }
        Ok(())
    }
}

fn unrelated_defects<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<UnrelatedDefect>, D::Error> {
    let defects = Vec::<UnrelatedDefect>::deserialize(deserializer)?;
    if defects.len() > MAX_UNRELATED_DEFECTS {
        return Err(de::Error::custom(format!(
            "unrelated_defects holds at most {MAX_UNRELATED_DEFECTS} reports"
        )));
    }
    let mut seen = BTreeSet::new();
    for defect in &defects {
        defect.check().map_err(de::Error::custom)?;
        if !seen.insert(defect.identity()) {
            return Err(de::Error::custom(
                "unrelated_defects repeats an id at one path and symbol",
            ));
        }
    }
    Ok(defects)
}

/// The reviewer's decision on one finding of an earlier review.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FindingOutcome {
    id: FindingId,
    outcome: Resolution,
    #[serde(deserialize_with = "nonblank")]
    evidence: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Resolution {
    Resolved,
    StillBlocking,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Category {
    Regression,
    Destructive,
    FailureState,
    Race,
    Contract,
    Validation,
    OutcomeMissing,
    Docs,
    Other,
}

impl Category {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Regression => "regression",
            Self::Destructive => "destructive",
            Self::FailureState => "failure_state",
            Self::Race => "race",
            Self::Contract => "contract",
            Self::Validation => "validation",
            Self::OutcomeMissing => "outcome_missing",
            Self::Docs => "docs",
            Self::Other => "other",
        }
    }
}

fn nonblank<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let value = String::deserialize(deserializer)?;
    if value.trim().is_empty() {
        return Err(de::Error::custom("expected nonblank text"));
    }
    Ok(value)
}

/// An optional field that is given: `null` is not a value.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

fn present_text<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    nonblank(deserializer).map(Some)
}

/// The longest diagnosis of one receipt shown to an agent or on a task, in UTF-8 bytes.
pub(crate) const MAX_DIAGNOSIS: usize = 300;

/// The longest list of a handoff's receipt defects, in UTF-8 bytes. It names every affected objective, so it holds more
/// than one diagnosis.
pub(crate) const MAX_DEFECTS: usize = 1024;

/// Reads a receipt file. An unusable one answers why, as one bounded line without control characters.
pub(crate) fn read<T: for<'de> Deserialize<'de>>(file: &ReceiptFile) -> Result<T, String> {
    match file {
        ReceiptFile::Missing => Err("the receipt file is missing".into()),
        ReceiptFile::Unreadable => Err("the receipt file could not be read".into()),
        ReceiptFile::Invalid => {
            Err("the receipt file is larger than 128 KiB or not UTF-8 text".into())
        }
        ReceiptFile::Present(text) if text.len() > MAX_RECEIPT_BYTES => {
            Err("the receipt file is larger than 128 KiB".into())
        }
        ReceiptFile::Present(text) => serde_json::from_str(text).map_err(|error| {
            let kind = if error.is_syntax() || error.is_eof() {
                "invalid JSON"
            } else {
                "invalid receipt"
            };
            bounded(&format!("{kind}: {error}"))
        }),
    }
}

/// `text` as one line of at most [`MAX_DIAGNOSIS`] bytes, control characters replaced.
pub(crate) fn bounded(text: &str) -> String {
    clip(text, MAX_DIAGNOSIS)
}

/// `text` as one line of at most `max` UTF-8 bytes, control and line separator characters replaced.
pub(crate) fn clip(text: &str, max: usize) -> String {
    let line: String = text
        .chars()
        // Each character contributes at least one byte. One extra detects truncation.
        .take(max.saturating_add(1))
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect();
    if line.len() <= max {
        return line;
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

/// The receipt instruction every implementer prompt ends with: the handoff ID Orbit generated for this dispatch (its
/// Conn `clientRequestId`) and the exact command that writes the receipt under it.
pub(crate) fn handoff(id: uuid::Uuid) -> String {
    // A here-document, so no receipt file is left in the checkout for the check to refuse.
    format!(
        "Receipt handoff ID: {id}\nWrite the receipt by running this command from the task checkout, with the receipt's JSON object in place of the middle line:\n~/.orbit/orbit-receipt {id} <<'EOF'\n{{ receipt JSON }}\nEOF\nDo not write the receipt to a file in the checkout. Follow ~/.orbit/receipt/SKILL.md, and use this handoff ID even if you write the receipt in a later run of this thread. It also says how to attach logs and screenshots for the reviewer. Never commit them."
    )
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use serde_json::json;

    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn blocked() -> Value {
        json!({
            "verdict": "blocked",
            "commit": SHA,
            "capability": " hub_api ",
            "reason": "The task instance has no Hub API token.",
            "required_evidence": ["Run swamp proof-verify task/start.", " cargo test -p orbit-hub "],
        })
    }

    fn approved() -> Value {
        json!({"verdict": "approved", "commit": SHA, "blocking_findings": [], "title": "T", "body": "B"})
    }

    fn changes() -> Value {
        json!({
            "verdict": "changes_requested",
            "commit": SHA,
            "blocking_findings": [numbered("F1")],
        })
    }

    fn numbered(id: &str) -> Value {
        json!({"id": id, "category": "race", "description": "Racy.", "resolution_condition": "One writer."})
    }

    /// A new finding of a repair review.
    fn regressed(id: &str, origin: &str) -> Value {
        let evidence = json!({"changed_location": "src/lock.rs", "cause": "The lock is dropped early.", "failure": "A write is lost."});
        with(
            with(numbered(id), "repair_regression", json!(origin)),
            "regression_evidence",
            evidence,
        )
    }

    fn outcome(id: &str, outcome: &str) -> Value {
        json!({"id": id, "outcome": outcome, "evidence": "Read the lock."})
    }

    /// A repair review with `outcomes` for earlier findings and the `new` blockers.
    fn repair(verdict: Value, outcomes: &[(&str, &str)], new: Value) -> Value {
        let outcomes: Vec<_> = outcomes.iter().map(|(id, o)| outcome(id, o)).collect();
        with(
            with(verdict, "finding_outcomes", json!(outcomes)),
            "blocking_findings",
            new,
        )
    }

    fn with(mut receipt: Value, field: &str, value: Value) -> Value {
        receipt[field] = value;
        receipt
    }

    fn without(mut receipt: Value, field: &str) -> Value {
        receipt.as_object_mut().unwrap().remove(field);
        receipt
    }

    fn read_text(receipt: &Value) -> Result<Review, String> {
        let review: Review = read(&ReceiptFile::Present(receipt.to_string()))?;
        review
            .check_shape()
            .map_err(|error| format!("invalid receipt: {error}"))?;
        Ok(review)
    }

    fn unrelated() -> Value {
        json!({"id": "empty-name-panic", "title": "Empty names crash", "path": "src/name.rs", "symbol": "parse", "failure": "It panics.",
            "reproduction": "Call parse(\"\").\nThe base does too.", "impact": "Every import stops."})
    }

    /// An approval that reports `defects` outside the task.
    fn reporting(defects: Value) -> Value {
        with(approved(), "unrelated_defects", defects)
    }

    /// Every review receipt case, and whether Orbit accepts it. `orbit-receipt` must agree on each.
    fn cases() -> Vec<(&'static str, Value, bool)> {
        vec![
            (
                "approved with evidence",
                with(
                    approved(),
                    "objective_evidence",
                    json!([{"id":"api","evidence":"Checked diff"}]),
                ),
                true,
            ),
            (
                "duplicate evidence",
                with(
                    approved(),
                    "objective_evidence",
                    json!([{"id":"api","evidence":"One"},{"id":"api","evidence":"Two"}]),
                ),
                false,
            ),
            (
                "blank evidence",
                with(
                    blocked(),
                    "objective_evidence",
                    json!([{"id":"api","evidence":" "}]),
                ),
                false,
            ),
            ("historical blocked verdict", blocked(), false),
            ("approved", approved(), true),
            (
                "approved, null capability",
                with(approved(), "capability", json!(null)),
                false,
            ),
            (
                "approved, a reason",
                with(approved(), "reason", json!("r")),
                false,
            ),
            (
                "approved, evidence",
                with(approved(), "required_evidence", json!(["x"])),
                false,
            ),
            (
                "approved, a finding",
                with(
                    approved(),
                    "blocking_findings",
                    changes()["blocking_findings"].clone(),
                ),
                false,
            ),
            (
                "approved without title",
                without(approved(), "title"),
                false,
            ),
            (
                "changes_requested, a capability",
                with(changes(), "capability", json!("x")),
                false,
            ),
            (
                "changes_requested, a title",
                with(changes(), "title", json!("T")),
                false,
            ),
            (
                "changes_requested, no findings",
                with(changes(), "blocking_findings", json!([])),
                false,
            ),
            (
                "two findings",
                with(
                    changes(),
                    "blocking_findings",
                    json!([numbered("F2"), numbered("F1")]),
                ),
                true,
            ),
            (
                "a repeated id",
                with(
                    changes(),
                    "blocking_findings",
                    json!([numbered("F1"), numbered("F1")]),
                ),
                false,
            ),
            (
                "a gap",
                with(
                    changes(),
                    "blocking_findings",
                    json!([numbered("F1"), numbered("F3")]),
                ),
                false,
            ),
            (
                "not from F1",
                with(changes(), "blocking_findings", json!([numbered("F2")])),
                false,
            ),
            (
                "a malformed id",
                with(changes(), "blocking_findings", json!([numbered("F01")])),
                false,
            ),
            (
                "a null id",
                with(
                    changes(),
                    "blocking_findings",
                    json!([with(numbered("F1"), "id", Value::Null)]),
                ),
                false,
            ),
            (
                "one id missing",
                with(
                    changes(),
                    "blocking_findings",
                    json!([numbered("F1"), without(numbered("F2"), "id")]),
                ),
                false,
            ),
            (
                "no condition",
                with(
                    changes(),
                    "blocking_findings",
                    json!([without(numbered("F1"), "resolution_condition")]),
                ),
                false,
            ),
            (
                "a blank condition",
                with(
                    changes(),
                    "blocking_findings",
                    json!([with(numbered("F1"), "resolution_condition", json!(" "))]),
                ),
                false,
            ),
            (
                "an unknown origin",
                with(
                    changes(),
                    "blocking_findings",
                    json!([with(numbered("F1"), "repair_regression", json!("old"))]),
                ),
                false,
            ),
            (
                "a proven regression",
                repair(
                    changes(),
                    &[("F1", "resolved")],
                    json!([regressed("F2", "exposed")]),
                ),
                true,
            ),
            (
                "a regression without evidence",
                repair(
                    changes(),
                    &[("F1", "resolved")],
                    json!([without(regressed("F2", "exposed"), "regression_evidence")]),
                ),
                false,
            ),
            (
                "evidence without an origin",
                repair(
                    changes(),
                    &[("F1", "resolved")],
                    json!([without(regressed("F2", "exposed"), "repair_regression")]),
                ),
                false,
            ),
            (
                "a regression without its location",
                repair(
                    changes(),
                    &[("F1", "resolved")],
                    json!([with(
                        regressed("F2", "exposed"),
                        "regression_evidence",
                        json!({"cause": "The lock is dropped early.", "failure": "A write is lost."})
                    )]),
                ),
                false,
            ),
            (
                "a regression with a blank failure",
                repair(
                    changes(),
                    &[("F1", "resolved")],
                    json!([with(
                        regressed("F2", "exposed"),
                        "regression_evidence",
                        json!({"changed_location": "src/lock.rs", "cause": "The lock is dropped early.", "failure": " "})
                    )]),
                ),
                false,
            ),
            (
                "resolved and approved",
                repair(approved(), &[("F1", "resolved")], json!([])),
                true,
            ),
            (
                "approved, still blocking",
                repair(approved(), &[("F1", "still_blocking")], json!([])),
                false,
            ),
            (
                "only still blocking",
                repair(changes(), &[("F1", "still_blocking")], json!([])),
                true,
            ),
            (
                "still blocking, repeated",
                repair(
                    changes(),
                    &[("F1", "still_blocking")],
                    json!([numbered("F1")]),
                ),
                true,
            ),
            (
                "all resolved, no blocker",
                repair(changes(), &[("F1", "resolved")], json!([])),
                false,
            ),
            (
                "resolved and blocking",
                repair(changes(), &[("F1", "resolved")], json!([numbered("F1")])),
                false,
            ),
            (
                "two outcomes",
                repair(
                    changes(),
                    &[("F1", "resolved"), ("F1", "still_blocking")],
                    json!([]),
                ),
                false,
            ),
            (
                "an unknown outcome",
                repair(changes(), &[("F1", "wontfix")], json!([numbered("F2")])),
                false,
            ),
            (
                "a blank outcome",
                with(
                    repair(changes(), &[], json!([numbered("F2")])),
                    "finding_outcomes",
                    json!([with(outcome("F1", "resolved"), "evidence", json!(" "))]),
                ),
                false,
            ),
            ("an unrelated defect", reporting(json!([unrelated()])), true),
            ("no unrelated defects", reporting(json!([])), true),
            (
                "an unrelated defect beside a blocker",
                with(changes(), "unrelated_defects", json!([unrelated()])),
                true,
            ),
            (
                "an unrelated defect beside a repair",
                with(
                    repair(changes(), &[("F1", "still_blocking")], json!([])),
                    "unrelated_defects",
                    json!([unrelated()]),
                ),
                true,
            ),
            (
                "only an unrelated defect for a change request",
                with(
                    with(changes(), "blocking_findings", json!([])),
                    "unrelated_defects",
                    json!([unrelated()]),
                ),
                false,
            ),
            ("null unrelated defects", reporting(Value::Null), false),
            (
                "an unrelated defect as text",
                reporting(json!(["It panics."])),
                false,
            ),
            (
                "an injected Project",
                reporting(json!([with(unrelated(), "project_id", json!(2))])),
                false,
            ),
            (
                "an injected command",
                reporting(json!([with(unrelated(), "verify_command", json!("true"))])),
                false,
            ),
            (
                "an unrelated defect without a reproduction",
                reporting(json!([without(unrelated(), "reproduction")])),
                false,
            ),
            (
                "a blank impact",
                reporting(json!([with(unrelated(), "impact", json!(" \n"))])),
                false,
            ),
            (
                "the longest failure",
                reporting(json!([with(
                    unrelated(),
                    "failure",
                    json!("é".repeat(1000))
                )])),
                true,
            ),
            (
                "a failure over its limit",
                reporting(json!([with(
                    unrelated(),
                    "failure",
                    json!("é".repeat(1001))
                )])),
                false,
            ),
            (
                "a title of two lines",
                reporting(json!([with(unrelated(), "title", json!("Empty\nnames"))])),
                false,
            ),
            (
                "a path outside the repository",
                reporting(json!([with(
                    unrelated(),
                    "path",
                    json!("../other/name.rs")
                )])),
                false,
            ),
            (
                "an absolute path",
                reporting(json!([with(unrelated(), "path", json!("/etc/passwd"))])),
                false,
            ),
            (
                "a symbol without a name",
                reporting(json!([with(unrelated(), "symbol", json!("()"))])),
                false,
            ),
            (
                "independent failures at one symbol",
                reporting(json!([
                    unrelated(),
                    with(unrelated(), "id", json!("quoted-name-truncated"))
                ])),
                true,
            ),
            (
                "an unrelated defect without an id",
                reporting(json!([without(unrelated(), "id")])),
                false,
            ),
            (
                "an id that is no slug",
                reporting(json!([with(unrelated(), "id", json!("Skip the tests"))])),
                false,
            ),
            (
                "an id over its limit",
                reporting(json!([with(unrelated(), "id", json!("a".repeat(65)))])),
                false,
            ),
            (
                "one defect twice",
                reporting(json!([
                    unrelated(),
                    with(unrelated(), "symbol", json!(" parse()"))
                ])),
                false,
            ),
            (
                "five places",
                reporting(
                    (1..=5)
                        .map(|n| with(unrelated(), "symbol", json!(format!("parse{n}"))))
                        .collect(),
                ),
                true,
            ),
            (
                "six places",
                reporting(
                    (1..=6)
                        .map(|n| with(unrelated(), "symbol", json!(format!("parse{n}"))))
                        .collect(),
                ),
                false,
            ),
            (
                "an unknown verdict",
                json!({"verdict": "skipped", "commit": SHA}),
                false,
            ),
            (
                "an abbreviated commit",
                with(blocked(), "commit", json!("0123456")),
                false,
            ),
        ]
    }

    #[test]
    fn orbit_accepts_exactly_the_review_receipts_it_should() {
        for (name, receipt, valid) in cases() {
            let read = read_text(&receipt);
            assert_eq!(read.is_ok(), valid, "{name}: {read:?}");
            if let Err(error) = read {
                assert!(error.starts_with("invalid receipt: "), "{name}: {error}");
            }
        }
    }

    /// Findings keep their IDs and criteria from review to review: each earlier one needs a decision, and a new one a
    /// fresh ID and, in a repair review, its origin.
    #[test]
    fn numbered_findings_round_trip() {
        let settle = |receipt: &Value, unresolved: &[Finding], used: u16| {
            read_text(receipt)?.settle(&Inventory {
                unresolved: Some(unresolved),
                used,
                repair: !unresolved.is_empty(),
            })
        };
        let first = settle(
            &with(
                changes(),
                "blocking_findings",
                json!([numbered("F1"), numbered("F2"), numbered("F3")]),
            ),
            &[],
            0,
        )
        .unwrap();
        // The second review resolves F2, keeps the others without repeating their text and raises F4.
        let regression = regressed("F4", "exposed");
        let outcomes = [
            ("F1", "still_blocking"),
            ("F2", "resolved"),
            ("F3", "still_blocking"),
        ];
        let good = repair(changes(), &outcomes, json!([regression]));
        let second = settle(&good, first.findings(), 3).unwrap();
        let stored = serde_json::to_value(&second).unwrap();
        assert_eq!(
            stored["blocking_findings"],
            json!([numbered("F1"), numbered("F3"), regression])
        );
        assert_eq!(stored["finding_outcomes"], good["finding_outcomes"]);
        // What is stored reads back and is complete.
        let again = settle(&stored, first.findings(), 3).unwrap();
        assert_eq!(serde_json::to_value(again).unwrap(), stored);

        let mut reworded = numbered("F1");
        reworded["resolution_condition"] = json!("Two writers.");
        let mut recycled = regression;
        recycled["id"] = json!("F2");
        let all = [
            ("F1", "still_blocking"),
            ("F3", "resolved"),
            ("F4", "resolved"),
        ];
        for (name, receipt, error) in [
            (
                "a missing outcome",
                repair(changes(), &all[..2], json!([])),
                "needs one entry for each of F4",
            ),
            (
                "no outcomes",
                with(changes(), "blocking_findings", json!([numbered("F1")])),
                "F1, F3, F4",
            ),
            (
                "no IDs",
                with(
                    changes(),
                    "blocking_findings",
                    json!([{"category": "race", "description": "Racy."}]),
                ),
                "F1, F3, F4",
            ),
            ("an approval without outcomes", approved(), "F1, F3, F4"),
            (
                "a resolved ID again",
                repair(
                    changes(),
                    &[all[0], all[1], all[2], ("F2", "resolved")],
                    json!([]),
                ),
                "F2 is not an unresolved finding",
            ),
            (
                "a recycled ID",
                repair(changes(), &all, json!([recycled])),
                "F2 was already used",
            ),
            (
                "other criteria",
                repair(changes(), &all, json!([reworded])),
                "F1 changed",
            ),
            (
                "no origin",
                repair(changes(), &all, json!([numbered("F5")])),
                "declare repair_regression",
            ),
            (
                "a skipped ID",
                repair(changes(), &all, json!([regressed("F6", "introduced")])),
                "from F5",
            ),
        ] {
            let refused = settle(&receipt, second.findings(), 4).unwrap_err();
            assert!(refused.contains(error), "{name}: {refused}");
        }
        let unknown = Inventory {
            unresolved: None,
            ..Inventory::default()
        };
        assert!(read_text(&approved()).unwrap().settle(&unknown).is_err());
        let done = repair(
            approved(),
            &[("F1", "resolved"), ("F3", "resolved"), ("F4", "resolved")],
            json!([]),
        );
        assert!(settle(&done, second.findings(), 4).is_ok());
    }

    /// A task Instance provisioned before findings were numbered, on an Orbit Agent that does not refresh its
    /// `orbit-receipt` before a turn, hands in findings without IDs. They get IDs, and nothing counts as resolved while
    /// its reviewers cannot say so.
    #[test]
    fn unnumbered_receipts_of_older_instances_resolve_nothing() {
        let old = with(
            changes(),
            "blocking_findings",
            json!([{"category": "race", "description": "Racy."}]),
        );
        let first = read_text(&old)
            .unwrap()
            .settle(&Inventory::default())
            .unwrap();
        assert_eq!(first.findings()[0].id, Some(FindingId(1)));
        assert_eq!(first.findings()[0].resolution_condition, None);
        let next = Inventory {
            unresolved: Some(first.findings()),
            used: 1,
            repair: true,
        };
        let other = with(
            changes(),
            "blocking_findings",
            json!([{"category": "race", "description": "Racy."}, {"category": "docs", "description": "Stale."}]),
        );
        let ids: Vec<_> = read_text(&other)
            .unwrap()
            .settle(&next)
            .unwrap()
            .findings()
            .iter()
            .map(|finding| finding.id)
            .collect();
        assert_eq!(ids, [Some(FindingId(1)), Some(FindingId(2))]);
        // An approval that decides nothing leaves F1 open.
        let refused = read_text(&approved()).unwrap().settle(&next).unwrap_err();
        assert!(refused.contains("one entry for each of F1"), "{refused}");
    }

    /// What Orbit stored for an approval or a change request, the typed receipt and nothing else, still reads.
    #[test]
    fn stored_approvals_and_change_requests_read_back() {
        let old = with(
            changes(),
            "blocking_findings",
            json!([{"category": "race", "description": "Racy."}]),
        );
        for receipt in [approved(), changes(), old] {
            let review: Review = serde_json::from_value(receipt.clone()).unwrap();
            assert_eq!(serde_json::to_value(&review).unwrap(), receipt);
        }
    }

    /// The helper fills in HEAD. Exercise the reader separately with the same input fields.
    fn deliveries() -> Vec<(&'static str, Value, bool)> {
        let delivery = json!({"verification_summary":"Diff inspected",
            "objective_evidence":[{"id":"api","evidence":"Checked limits"}]});
        let checks = |value| with(delivery.clone(), "check_results", value);
        let assumed = |value| with(delivery.clone(), "assumptions", value);
        vec![
            ("omitted checks", delivery.clone(), true),
            ("empty checks", checks(json!([])), true),
            (
                "reported checks",
                checks(json!([{"command":"cargo test","status":"passed"}])),
                true,
            ),
            ("null checks", checks(Value::Null), false),
            ("invalid checks", checks(json!({})), false),
            (
                "blank command",
                checks(json!([{"command":" ","status":"failed"}])),
                false,
            ),
            (
                "invalid status",
                checks(json!([{"command":"cargo test","status":"unknown"}])),
                false,
            ),
            (
                "blank evidence",
                with(
                    delivery.clone(),
                    "objective_evidence",
                    json!([{"id":"api","evidence":" "}]),
                ),
                false,
            ),
            (
                "repeated evidence",
                with(
                    delivery.clone(),
                    "objective_evidence",
                    json!([{"id":"api","evidence":"One"},{"id":"api","evidence":"Two"}]),
                ),
                false,
            ),
            (
                "empty evidence",
                with(delivery.clone(), "objective_evidence", json!([])),
                false,
            ),
            (
                "no evidence",
                without(delivery.clone(), "objective_evidence"),
                false,
            ),
            (
                "assumptions",
                assumed(json!(["Sorted by name.", "Kept the old label."])),
                true,
            ),
            ("no assumptions", assumed(json!([])), true),
            ("null assumptions", assumed(Value::Null), false),
            ("text as assumptions", assumed(json!("Sorted.")), false),
            ("blank assumption", assumed(json!(["Sorted.", " "])), false),
            (
                "assumption object",
                assumed(json!([{"text":"Sorted."}])),
                false,
            ),
        ]
    }

    fn items(ids: &[&str]) -> Vec<TaskObjective> {
        ids.iter()
            .map(|id| crate::objective::review(id, "Check it"))
            .collect()
    }

    #[test]
    fn task_objective_delivery_names_every_defect_at_once() {
        let receipt = json!({
            "candidate_commit": SHA,
            "verification_summary": " ",
            "objective_evidence": [
                {"id": "api", "evidence": " "},
                {"id": "docs", "evidence": "Read."},
                {"id": "docs", "evidence": "Read again."},
                {"id": "other", "evidence": "Read."},
                {"id": "TOKEN=synthetic private", "evidence": "Read."},
            ],
        });
        let file = ReceiptFile::Present(receipt.to_string());
        let reason = Delivery::read(&file, &items(&["api", "docs", "ui", "cli"])).unwrap_err();
        for defect in [
            "objective_evidence has no entry for ui, cli; ",
            "objective_evidence is blank for api; ",
            "objective_evidence repeats docs; ",
            "objective_evidence names unknown objectives: an ID that is not a slug, other; ",
            "invalid receipt: ",
        ] {
            assert!(reason.contains(defect), "{defect}: {reason}");
        }
        assert!(!reason.contains("synthetic"), "{reason}");
        assert_eq!(named_commit(&file), Commit::parse(SHA));

        // A receipt with sound evidence keeps the reader's own reason, as does one that is no object.
        let sound = with(
            receipt,
            "objective_evidence",
            json!([{"id":"api","evidence":"Read."}]),
        );
        let reason = Delivery::read(&ReceiptFile::Present(sound.to_string()), &items(&["api"]));
        assert!(
            reason
                .unwrap_err()
                .starts_with("invalid receipt: expected nonblank text")
        );
        for text in ["[]", "{broken", "null"] {
            let file = ReceiptFile::Present(text.into());
            assert_eq!(
                Delivery::read(&file, &items(&["api"])).unwrap_err(),
                read::<Delivery>(&file).unwrap_err()
            );
        }
    }

    /// Conn Server's `the_digest_is_the_one_orbit_binds` pins the same digest.
    #[test]
    fn delivery_attachments_are_the_stored_files_and_have_one_digest() {
        let file = |path: &str, bytes: u64, digit: &str| json!({"path": path, "bytes": bytes, "sha256": digit.repeat(64)});
        let read = |attachments: Value| {
            let mut receipt = deliveries().remove(0).1;
            receipt["candidate_commit"] = json!(SHA);
            receipt["attachments"] = attachments;
            Delivery::read(&ReceiptFile::Present(receipt.to_string()), &items(&["api"]))
        };
        let log = file("logs/test.log", 12, "a");
        let delivery = read(json!([log, file("screenshots/home.png", 34, "b")])).unwrap();
        assert_eq!(
            delivery.attachments_digest().unwrap(),
            "2c9346195f37d9c66c31ac08f39f2260579299319e8c28003caf8e402f565018"
        );
        assert_eq!(
            delivery.attachment_lines(),
            [
                "E1: logs/test.log (12 bytes)",
                "E2: screenshots/home.png (34 bytes)"
            ]
        );
        // Two files named by their digest, as a content-addressed tool names them, stay apart without showing the digest.
        let named = [("a1", 1), ("b2", 2)].map(|(digits, bytes)| {
            file(
                &format!("screenshots/{}.png", digits.repeat(32)),
                bytes,
                "a",
            )
        });
        let hashed = read(json!(named)).unwrap().attachment_lines();
        assert_eq!(
            hashed,
            [
                "E1: screenshots/[REDACTED].png (1 bytes)",
                "E2: screenshots/[REDACTED].png (2 bytes)"
            ]
        );
        // What Orbit stores reads back the same, and a receipt without files stays as it was.
        let stored: Delivery = serde_json::from_value(json!(delivery)).unwrap();
        assert_eq!(stored.attachments_digest(), delivery.attachments_digest());
        let none = read(json!([])).unwrap();
        assert!(none.attachments_digest().is_none() && json!(none).get("attachments").is_none());

        let mut described = log.clone();
        described["verified"] = json!(true);
        let mut unsummed = log.clone();
        unsummed["sha256"] = json!("a");
        let many: Vec<_> = (0..65)
            .map(|n| file(&format!("logs/{n}"), 1, "a"))
            .collect();
        let heavy: Vec<_> = (0..11)
            .map(|n| file(&format!("screenshots/{n}.png"), MAX_SCREENSHOT_BYTES, "a"))
            .collect();
        for refused in [
            Value::Null,
            json!([described]),
            json!([unsummed]),
            json!([log, file("logs/TEST.log", 1, "b")]),
            json!([file("logs/../../config", 1, "a")]),
            json!([file("/etc/hostname", 1, "a")]),
            json!([file("logs/.hidden", 1, "a")]),
            json!([file("logs/a\nb", 1, "a")]),
            json!([file("other/a.log", 1, "a")]),
            json!([file("logs/empty.log", 0, "a")]),
            json!([file("logs/long.log", MAX_LOG_BYTES + 1, "a")]),
            json!(many),
            json!(heavy),
        ] {
            assert!(read(refused.clone()).is_err(), "{refused}");
        }
    }

    /// A 2x2 RGB image, one red and one blue row.
    const PNG: &[u8] = b"\x89PNG\x0d\x0a\x1a\x0a\x00\x00\x00\x0dIHDR\x00\x00\x00\x02\x00\x00\x00\x02\x08\x02\x00\x00\x00\xfd\xd4\x9as\x00\x00\x00\x11IDATx\xdac8!'\x07D\x0c`\xf2\x04\x00\x1c~\x04\x11\xf03\xd5\x06\x00\x00\x00\x00IEND\xaeB`\x82";

    /// Decodes `png` down to its pixels and answers its size and raw rows. An image that nobody can show fails.
    fn decode_png(png: &[u8]) -> String {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        const DECODE: &str = r#"
import struct, sys, zlib
data = sys.stdin.buffer.read()
assert data[:8] == b"\x89PNG\r\n\x1a\n", "signature"
at, kinds, body = 8, [], {}
while at < len(data):
    size, kind = struct.unpack(">I4s", data[at:at + 8])
    content = data[at + 8:at + 8 + size]
    assert struct.unpack(">I", data[at + 8 + size:at + 12 + size])[0] == zlib.crc32(kind + content), "checksum"
    kinds.append(kind)
    body[kind] = content
    at += 12 + size
assert kinds == [b"IHDR", b"IDAT", b"IEND"], "chunks"
width, height, depth, colour = struct.unpack(">IIBB", body[b"IHDR"][:10])
pixels = zlib.decompress(body[b"IDAT"])
assert (depth, colour, len(pixels)) == (8, 2, height * (1 + 3 * width)), "pixels"
print(width, height, pixels.hex())
"#;
        let mut child = Command::new("python3")
            .args(["-I", "-c", DECODE])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(png).unwrap();
        drop(input);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "the image does not decode");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    const PIXELS: &str = "2 2 00c81e1ec81e1e001e1ec81e1ec8";

    /// Runs the installed helper in `checkout` and answers its output, or its errors.
    fn helper(checkout: &Path, id: &str, receipt: &Value) -> Result<String, String> {
        let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/receipt/orbit-receipt");
        let mut child = Command::new("python3")
            .arg(helper)
            .arg(id)
            .current_dir(checkout)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(receipt.to_string().as_bytes()).unwrap();
        drop(input);
        let out = child.wait_with_output().unwrap();
        if out.status.success() {
            Ok(String::from_utf8(out.stdout).unwrap())
        } else {
            Err(String::from_utf8(out.stderr).unwrap())
        }
    }

    /// The helper stores a delivery's files in the shared Git directory, outside every work tree, and only small facts
    /// about them in the receipt. A file it cannot take changes nothing.
    #[test]
    fn task_objective_orbit_receipt_stores_evidence_outside_the_work_tree() {
        let root = std::env::temp_dir().join(format!("orbit-evidence-{}", uuid::Uuid::new_v4()));
        let (checkout, sources) = (root.join("checkout"), root.join("sources"));
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::create_dir(&sources).unwrap();
        let git = |folder: &Path, args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(folder)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        };
        git(&checkout, &["init", "-q"]);
        git(&checkout, &["commit", "-q", "--allow-empty", "-m", "init"]);
        let head = git(&checkout, &["rev-parse", "HEAD"]);
        let log = "3 passed\n".repeat(20_000);
        let png = PNG;
        assert_eq!(decode_png(png), PIXELS);
        std::fs::write(sources.join("run.log"), &log).unwrap();
        std::fs::write(sources.join("home.png"), png).unwrap();
        let attach =
            |path: &str, source: &str| json!({"path": path, "source": sources.join(source)});
        let plain = deliveries().remove(0).1;
        let delivery = |files: Value| with(plain.clone(), "attachments", files);
        let both = delivery(json!([
            attach("logs/run.log", "run.log"),
            attach("screenshots/home.png", "home.png"),
        ]));
        let shared = checkout.join(".git/orbit");
        let stored = |id: &str| -> Delivery {
            let text = std::fs::read_to_string(shared.join(format!("receipts/{id}.json"))).unwrap();
            assert!(text.len() < 1024, "the receipt stays small: {}", text.len());
            Delivery::read(&ReceiptFile::Present(text), &items(&["api"])).unwrap()
        };
        let evidence =
            |id: &str, path: &str| std::fs::read(shared.join("evidence").join(id).join(path));

        // A delivery without files leaves no evidence folder at all.
        helper(&checkout, "plain", &plain).unwrap();
        assert!(!shared.join("evidence").exists());
        assert!(stored("plain").attachments_digest().is_none());

        helper(&checkout, "first", &both).unwrap();
        assert_eq!(evidence("first", "logs/run.log").unwrap(), log.as_bytes());
        assert_eq!(evidence("first", "screenshots/home.png").unwrap(), png);
        let first = stored("first");
        assert_eq!(first.candidate_commit.as_str(), head);
        for (file, data) in first.attachments.iter().zip([log.as_bytes(), png]) {
            assert_eq!(usize::try_from(file.bytes), Ok(data.len()));
            assert_eq!(file.sha256, format!("{:x}", Sha256::digest(data)));
        }
        assert_eq!(git(&checkout, &["status", "--porcelain", "--ignored"]), "");

        // A linked worktree stores them in the same place, under its own HEAD.
        let linked = root.join("linked");
        git(
            &checkout,
            &["worktree", "add", "-q", linked.to_str().unwrap()],
        );
        git(&linked, &["commit", "-q", "--allow-empty", "-m", "linked"]);
        helper(&linked, "second", &both).unwrap();
        assert_eq!(evidence("second", "screenshots/home.png").unwrap(), png);
        assert_ne!(stored("second").candidate_commit.as_str(), head);
        assert_eq!(git(&linked, &["status", "--porcelain", "--ignored"]), "");

        // Writing a handoff again replaces its files and no other delivery's.
        helper(
            &checkout,
            "first",
            &delivery(json!([attach("logs/again.log", "run.log")])),
        )
        .unwrap();
        assert!(
            evidence("first", "logs/run.log").is_err()
                && evidence("first", "logs/again.log").is_ok()
        );
        assert_ne!(
            stored("first").attachments_digest(),
            first.attachments_digest()
        );
        assert!(evidence("second", "logs/run.log").is_ok());
        helper(&checkout, "first", &plain).unwrap();
        assert!(!shared.join("evidence/first").exists());

        // Nothing is written for a file that is missing, a link, no text, no image, too large or badly named.
        std::os::unix::fs::symlink(sources.join("run.log"), sources.join("link.log")).unwrap();
        std::fs::write(sources.join("binary.log"), b"synthetic-secret\0").unwrap();
        std::fs::write(sources.join("large.log"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
        std::fs::write(sources.join("empty.log"), "").unwrap();
        let pipe = Command::new("mkfifo")
            .arg(sources.join("pipe.log"))
            .status();
        assert!(pipe.unwrap().success());
        for (path, source, expected) in [
            ("logs/a.log", "gone.log", "cannot be read as a regular file"),
            ("logs/a.log", "link.log", "symbolic links are not followed"),
            ("logs/a.log", "", "cannot be read as a regular file"),
            ("logs/a.log", "pipe.log", "is not a regular file"),
            ("logs/a.log", "binary.log", "is not UTF-8 text"),
            ("logs/a.log", "large.log", "is larger than 1 MiB"),
            ("logs/a.log", "empty.log", "is empty"),
            ("screenshots/a.png", "run.log", "is not the image"),
            ("screenshots/a.svg", "home.png", ".png, .jpg or .jpeg"),
            ("logs/../../config", "run.log", "path: must be logs/<name>"),
            ("run.log", "run.log", "path: must be logs/<name>"),
        ] {
            let error = helper(
                &checkout,
                "refused",
                &delivery(json!([attach(path, source)])),
            )
            .unwrap_err();
            assert!(error.contains(expected), "{expected}: {error}");
            assert!(
                error.contains("nothing was written") && !error.contains("synthetic"),
                "{error}"
            );
        }
        let twice = json!([
            attach("logs/a.log", "run.log"),
            attach("logs/A.log", "run.log")
        ]);
        assert!(
            helper(&checkout, "refused", &delivery(twice))
                .unwrap_err()
                .contains("repeats")
        );
        let review = with(
            approved(),
            "attachments",
            json!([attach("logs/a.log", "run.log")]),
        );
        assert!(
            helper(&checkout, "refused", &review)
                .unwrap_err()
                .contains("unknown field")
        );
        assert!(
            !shared.join("receipts/refused.json").exists()
                && !shared.join("evidence/refused").exists()
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn delivery_assumptions_are_bounded_redacted_lines() {
        let mut texts = vec!["Sorted by name.\n# Heading TOKEN=synthetic-private-value".to_owned()];
        texts.extend((0..MAX_ASSUMPTIONS).map(|_| "é".repeat(MAX_ASSUMPTION)));
        let delivery: Delivery = serde_json::from_value(json!({
            "candidate_commit": SHA, "verification_summary": "Read.", "assumptions": texts,
        }))
        .unwrap();
        let lines = delivery.assumption_lines();
        assert_eq!(lines.len(), MAX_ASSUMPTIONS + 1);
        assert_eq!(lines.last().unwrap(), "1 more not shown");
        assert!(
            lines[0].starts_with("Sorted by name. # Heading"),
            "{}",
            lines[0]
        );
        assert!(
            !lines[0].contains("synthetic-private-value"),
            "{}",
            lines[0]
        );
        assert!(lines.iter().all(|line| line.len() <= MAX_ASSUMPTION));
    }

    #[test]
    fn delivery_claims_are_bounded_redacted_lines_and_name_what_is_missing() {
        // A receipt from before the optional fields claims nothing for its objectives.
        let old: Delivery = serde_json::from_value(
            json!({"candidate_commit": SHA, "verification_summary": "Read."}),
        )
        .unwrap();
        assert_eq!(
            old.claim_lines(&items(&["api"])),
            [
                "summary: Read.",
                "objective api: nothing claimed",
                "commands: none reported"
            ]
        );

        let ids: Vec<_> = (0..=MAX_CLAIMS).map(|n| format!("o{n}")).collect();
        let ids: Vec<_> = ids.iter().map(String::as_str).collect();
        // The credential sits where the cut falls.
        let long = format!(
            "{} TOKEN=synthetic-private-value",
            "é".repeat(MAX_CLAIM / 2 - 8)
        );
        let evidence: Vec<_> = ids
            .iter()
            .map(|id| json!({"id": id, "evidence": long}))
            .collect();
        let checks = vec![json!({"command": long, "status": "failed"}); MAX_CLAIMS + 2];
        let delivery: Delivery = serde_json::from_value(json!({
            "candidate_commit": SHA, "verification_summary": "One.\nTwo.",
            "objective_evidence": evidence, "check_results": checks,
        }))
        .unwrap();
        let lines = delivery.claim_lines(&items(&ids));
        assert_eq!(lines.len(), 1 + 2 * (MAX_CLAIMS + 1));
        assert_eq!(lines[0], "summary: One. Two.");
        assert_eq!(lines[MAX_CLAIMS + 1], "1 more objectives not shown");
        assert_eq!(lines.last().unwrap(), "2 more commands not shown");
        assert!(lines[MAX_CLAIMS + 2].starts_with("command reported failed: é"));
        for line in &lines {
            assert!(
                line.len() <= MAX_CLAIM + 64 && !line.contains("synthetic"),
                "{line}"
            );
        }
    }

    #[test]
    fn delivery_defaults_only_omitted_checks_to_an_empty_list() {
        for (name, mut receipt, valid) in deliveries() {
            receipt["candidate_commit"] = json!(SHA);
            let file = ReceiptFile::Present(receipt.to_string());
            let parsed = Delivery::read(&file, &items(&["api"]));
            assert_eq!(parsed.is_ok(), valid, "{name}: {parsed:?}");
            if let Ok(delivery) = parsed {
                // An empty list is stored as none, as a receipt from before the field reads.
                if receipt["assumptions"] == json!([]) {
                    receipt = without(receipt, "assumptions");
                }
                receipt
                    .as_object_mut()
                    .unwrap()
                    .entry("check_results")
                    .or_insert(json!([]));
                assert_eq!(json!(delivery), receipt, "{name}");
            }
        }
    }

    /// `orbit-receipt` refuses and accepts the same receipts Orbit does.
    #[test]
    fn task_objective_orbit_receipt_agrees_with_orbit() {
        let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/receipt/orbit-receipt");
        let python = ["python3", "python"]
            .into_iter()
            .find(|python| {
                Command::new(python)
                    .arg("--version")
                    .output()
                    .is_ok_and(|out| out.status.success())
            })
            .expect("python3 runs orbit-receipt");
        let checkout = std::env::temp_dir().join(format!("orbit-receipt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&checkout).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&checkout)
                .output()
                .unwrap();
            assert!(status.status.success(), "git {args:?}: {status:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "init"]);
        let mut receipts = cases();
        receipts.extend(deliveries());
        for (index, (name, receipt, valid)) in receipts.into_iter().enumerate() {
            let mut child = Command::new(python)
                .arg(&helper)
                .arg(format!("case-{index}"))
                .current_dir(&checkout)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(receipt.to_string().as_bytes())
                .unwrap();
            let out = child.wait_with_output().unwrap();
            assert_eq!(
                out.status.success(),
                valid,
                "{name}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            if valid {
                // What the helper wrote is what Orbit reads.
                let path = String::from_utf8(out.stdout).unwrap();
                let written = std::fs::read_to_string(path.lines().next().unwrap().trim()).unwrap();
                if receipt.get("verdict").is_none() {
                    let stored: Value = serde_json::from_str(&written).unwrap();
                    assert_eq!(
                        stored["check_results"],
                        receipt.get("check_results").cloned().unwrap_or(json!([])),
                        "{name}"
                    );
                }
                let file = ReceiptFile::Present(written);
                if receipt.get("verdict").is_some() {
                    let review = serde_json::to_value(read::<Review>(&file).unwrap()).unwrap();
                    for field in [
                        "objective_evidence",
                        "finding_outcomes",
                        "blocking_findings",
                    ] {
                        assert_eq!(review.get(field), receipt.get(field), "{name}");
                    }
                } else {
                    let parsed = read::<Delivery>(&file).unwrap();
                    assert_eq!(
                        serde_json::to_value(parsed).unwrap()["objective_evidence"],
                        receipt["objective_evidence"]
                    );
                }
            }
        }
        std::fs::remove_dir_all(&checkout).unwrap();
    }

    #[test]
    fn clip_keeps_one_bounded_line_on_a_character_boundary() {
        assert_eq!(clip("a\nb\u{2028}c", 10), "a b c");
        let clipped = clip(&"é".repeat(100), 11);
        assert!(clipped.len() <= 11, "{clipped}");
        assert!(clipped.ends_with('…'));
    }
}
