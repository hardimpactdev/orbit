//! Typed receipts the agent writes under a handoff ID, as the node reads them.

use orbit_hub_operations::task::TaskObjective;
use orbit_proto::conn::{MAX_RECEIPT_BYTES, ReceiptFile};
use orbit_proto::instance_check::Commit;
use serde::{Deserialize, Deserializer, Serialize, de};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Delivery {
    pub candidate_commit: Commit,
    check_results: Vec<Check>,
    #[serde(
        default,
        deserialize_with = "objective_evidence",
        skip_serializing_if = "Vec::is_empty"
    )]
    objective_evidence: Vec<ObjectiveEvidence>,
    #[serde(deserialize_with = "nonblank")]
    verification_summary: String,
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
            || !crate::deliverable::valid_id(&report.id)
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

fn validate_reports(
    items: &[TaskObjective],
    reports: &[ObjectiveEvidence],
    coverage: Coverage,
) -> Result<(), String> {
    let mut missing: std::collections::HashSet<_> = items.iter().map(|item| &item.id).collect();
    for report in reports {
        if !missing.remove(&report.id) {
            return Err("objective_evidence must use only saved objective IDs".into());
        }
    }
    if matches!(coverage, Coverage::All) && !missing.is_empty() {
        return Err("objective_evidence needs one entry for every objective ID".into());
    }
    Ok(())
}

impl Delivery {
    pub(crate) fn validate_objectives(&self, items: &[TaskObjective]) -> Result<(), String> {
        validate_reports(items, &self.objective_evidence, Coverage::All)
    }

    pub(crate) fn verification_summary(&self) -> &str {
        &self.verification_summary
    }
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
        #[serde(deserialize_with = "findings")]
        blocking_findings: Vec<Finding>,
    },
    /// The reviewer could not verify the commit: a capability or environment it needs is missing. Neither an
    /// approval nor a rejection, so it never counts as a review round.
    Blocked {
        commit: Commit,
        #[serde(
            default,
            deserialize_with = "objective_evidence",
            skip_serializing_if = "Vec::is_empty"
        )]
        objective_evidence: Vec<ObjectiveEvidence>,
        /// The missing capability or environment, for example `gateway_api` or `macos_runtime`.
        #[serde(deserialize_with = "trimmed")]
        capability: String,
        /// Why the commit could not be verified.
        #[serde(deserialize_with = "trimmed")]
        reason: String,
        /// The evidence or checks that would verify the commit.
        #[serde(deserialize_with = "evidence")]
        required_evidence: Vec<String>,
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
            }
            | Self::Blocked {
                objective_evidence, ..
            } => (objective_evidence, Coverage::Subset),
        };
        validate_reports(items, reports, coverage)
    }

    /// The reviewed commit.
    pub(crate) fn commit(&self) -> &Commit {
        match self {
            Self::Approved { commit, .. }
            | Self::ChangesRequested { commit, .. }
            | Self::Blocked { commit, .. } => commit,
        }
    }

    /// The blocking findings: none unless changes were requested.
    pub(crate) fn findings(&self) -> &[Finding] {
        match self {
            Self::ChangesRequested {
                blocking_findings, ..
            } => blocking_findings,
            Self::Approved { .. } | Self::Blocked { .. } => &[],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Finding {
    pub category: Category,
    #[serde(deserialize_with = "nonblank")]
    pub description: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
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

fn trimmed<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    nonblank(deserializer).map(|value| value.trim().to_owned())
}

fn findings<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Finding>, D::Error> {
    let findings = Vec::deserialize(deserializer)?;
    if findings.is_empty() {
        return Err(de::Error::custom(
            "changes_requested requires a blocking finding",
        ));
    }
    Ok(findings)
}

fn evidence<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let items = Vec::<String>::deserialize(deserializer)?;
    if items.is_empty() {
        return Err(de::Error::custom(
            "required_evidence: a blocked review needs at least one entry",
        ));
    }
    items
        .into_iter()
        .enumerate()
        .map(|(index, item)| {
            let item = item.trim();
            if item.is_empty() {
                return Err(de::Error::custom(format!(
                    "required_evidence[{index}]: expected nonblank text"
                )));
            }
            Ok(item.to_owned())
        })
        .collect()
}

/// The longest diagnosis of one receipt shown to an agent or on a task, in UTF-8 bytes.
pub(crate) const MAX_DIAGNOSIS: usize = 300;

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
        "Receipt handoff ID: {id}\nWrite the receipt by running this command from the task checkout, with the receipt's JSON object in place of the middle line:\n~/.orbit/orbit-receipt {id} <<'EOF'\n{{ receipt JSON }}\nEOF\nDo not write the receipt to a file in the checkout. Follow ~/.orbit/receipt/SKILL.md, and use this handoff ID even if you write the receipt in a later run of this thread."
    )
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use serde_json::{Value, json};

    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn blocked() -> Value {
        json!({
            "verdict": "blocked",
            "commit": SHA,
            "capability": " gateway_api ",
            "reason": "The task instance has no Gateway API token.",
            "required_evidence": ["Run swamp proof-verify task/start.", " cargo test -p orbit-gateway "],
        })
    }

    fn approved() -> Value {
        json!({"verdict": "approved", "commit": SHA, "blocking_findings": [], "title": "T", "body": "B"})
    }

    fn changes() -> Value {
        json!({
            "verdict": "changes_requested",
            "commit": SHA,
            "blocking_findings": [{"category": "race", "description": "Racy."}],
        })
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
        read(&ReceiptFile::Present(receipt.to_string()))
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
            ("blocked", blocked(), true),
            (
                "blocked, uppercase commit",
                with(blocked(), "commit", json!(SHA.to_uppercase())),
                true,
            ),
            ("approved", approved(), true),
            ("changes_requested", changes(), true),
            (
                "blocked without capability",
                without(blocked(), "capability"),
                false,
            ),
            (
                "blocked, blank capability",
                with(blocked(), "capability", json!("  ")),
                false,
            ),
            (
                "blocked, blank reason",
                with(blocked(), "reason", json!("")),
                false,
            ),
            (
                "blocked without evidence",
                without(blocked(), "required_evidence"),
                false,
            ),
            (
                "blocked, empty evidence",
                with(blocked(), "required_evidence", json!([])),
                false,
            ),
            (
                "blocked, blank evidence entry",
                with(blocked(), "required_evidence", json!(["ok", " "])),
                false,
            ),
            (
                "blocked, evidence as text",
                with(blocked(), "required_evidence", json!("ok")),
                false,
            ),
            (
                "blocked, null findings",
                with(blocked(), "blocking_findings", json!(null)),
                false,
            ),
            (
                "blocked, empty findings",
                with(blocked(), "blocking_findings", json!([])),
                false,
            ),
            (
                "blocked, a title",
                with(blocked(), "title", json!("T")),
                false,
            ),
            (
                "blocked, a blank body",
                with(blocked(), "body", json!("")),
                false,
            ),
            (
                "blocked, unknown field",
                with(blocked(), "notes", json!("n")),
                false,
            ),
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

    #[test]
    fn a_blocked_review_is_trimmed_and_stores_as_read() {
        let review = read_text(&blocked()).unwrap();
        let Review::Blocked {
            capability,
            required_evidence,
            ..
        } = &review
        else {
            panic!("expected blocked, got {review:?}")
        };
        assert_eq!(capability, "gateway_api");
        assert_eq!(required_evidence[1], "cargo test -p orbit-gateway");
        assert_eq!(review.commit().as_str(), SHA);
        assert!(review.findings().is_empty());
        let stored = serde_json::to_string(&review).unwrap();
        let again: Review = serde_json::from_str(&stored).unwrap();
        assert_eq!(
            serde_json::to_value(&again).unwrap(),
            serde_json::to_value(&review).unwrap()
        );
    }

    /// What Orbit stored for an approval or a change request, the typed receipt and nothing else, still reads.
    #[test]
    fn stored_approvals_and_change_requests_read_back() {
        for receipt in [approved(), changes()] {
            let review: Review = serde_json::from_value(receipt.clone()).unwrap();
            assert_eq!(serde_json::to_value(&review).unwrap(), receipt);
        }
    }

    /// `orbit-receipt` refuses and accepts the same review receipts Orbit does.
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
        let delivery = json!({"check_results":[],"verification_summary":"Diff inspected",
            "objective_evidence":[{"id":"api","evidence":"Checked limits"}]});
        let mut receipts = cases();
        receipts.push(("delivery with evidence", delivery.clone(), true));
        receipts.push((
            "invalid delivery",
            with(
                delivery,
                "objective_evidence",
                json!([{"id":"api","evidence":" "}]),
            ),
            false,
        ));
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
                let file = ReceiptFile::Present(written);
                if receipt.get("verdict").is_some() {
                    let review = read::<Review>(&file).unwrap();
                    assert_eq!(
                        serde_json::to_value(review)
                            .unwrap()
                            .get("objective_evidence"),
                        receipt.get("objective_evidence")
                    );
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
