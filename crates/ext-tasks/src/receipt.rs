//! Typed receipts carried by Conn turn completion.

use orbit_proto::conn::ReceiptFile;
use orbit_proto::instance_check::Commit;
use serde::{Deserialize, Deserializer, Serialize, de};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Delivery {
    pub candidate_commit: Commit,
    check_results: Vec<Check>,
    #[serde(deserialize_with = "nonblank")]
    verification_summary: String,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "RawReview")]
pub(crate) struct Review {
    pub commit: Commit,
    #[serde(flatten)]
    pub verdict: Verdict,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub(crate) enum Verdict {
    Approved {
        blocking_findings: [Finding; 0],
        title: String,
        body: String,
    },
    ChangesRequested {
        blocking_findings: Vec<Finding>,
    },
    /// The reviewer could not verify the commit: a capability or environment it needs is missing. Neither an
    /// approval nor a rejection, so it never counts as a review round.
    Blocked {
        /// The missing capability or environment, for example `gateway_api` or `macos_runtime`.
        capability: String,
        /// Why the commit could not be verified.
        reason: String,
        /// The evidence or checks that would verify the commit.
        required_evidence: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum VerdictKind {
    Approved,
    ChangesRequested,
    Blocked,
}

/// A review receipt as written. [`Review`] accepts it only with the fields its verdict allows: a stored `approved` or
/// `changes_requested` receipt reads as it always did, and verdicts never mix their fields.
#[derive(Deserialize)]
struct RawReview {
    commit: Commit,
    verdict: VerdictKind,
    #[serde(default)]
    blocking_findings: Option<Vec<Finding>>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    capability: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    required_evidence: Option<Vec<String>>,
}

impl RawReview {
    /// The rules a fresh receipt meets beyond what a stored one does: its verdict's fields only. Stored receipts
    /// predate them and may carry extra fields, which a read ignores.
    fn unmixed(&self) -> Result<(), String> {
        if self.verdict == VerdictKind::Blocked {
            return Ok(());
        }
        for (field, given) in [
            ("capability", self.capability.is_some()),
            ("reason", self.reason.is_some()),
            ("required_evidence", self.required_evidence.is_some()),
        ] {
            if given {
                return Err(format!("{field} belongs only to a blocked review"));
            }
        }
        if self.verdict == VerdictKind::ChangesRequested
            && (self.title.is_some() || self.body.is_some())
        {
            return Err("title and body belong only to an approved review".into());
        }
        Ok(())
    }
}

impl TryFrom<RawReview> for Review {
    type Error = String;

    fn try_from(raw: RawReview) -> Result<Self, String> {
        let RawReview {
            commit,
            verdict,
            blocking_findings,
            title,
            body,
            capability,
            reason,
            required_evidence,
        } = raw;
        let verdict = match verdict {
            VerdictKind::Approved => {
                let findings = blocking_findings.ok_or("missing field `blocking_findings`")?;
                if !findings.is_empty() {
                    return Err("an approved review has no blocking findings".into());
                }
                Verdict::Approved {
                    blocking_findings: [],
                    title: present(title, "title")?,
                    body: present(body, "body")?,
                }
            }
            VerdictKind::ChangesRequested => {
                let findings = blocking_findings.ok_or("missing field `blocking_findings`")?;
                if findings.is_empty() {
                    return Err("changes_requested requires a blocking finding".into());
                }
                Verdict::ChangesRequested {
                    blocking_findings: findings,
                }
            }
            VerdictKind::Blocked => {
                if blocking_findings.is_some_and(|findings| !findings.is_empty()) {
                    return Err("a blocked review has no blocking findings".into());
                }
                if [&title, &body]
                    .iter()
                    .any(|text| text.as_deref().is_some_and(|text| !text.trim().is_empty()))
                {
                    return Err("a blocked review has no title or body".into());
                }
                let evidence = required_evidence.ok_or("missing field `required_evidence`")?;
                if evidence.is_empty() {
                    return Err(
                        "required_evidence: a blocked review needs at least one entry".into(),
                    );
                }
                let required_evidence = evidence
                    .into_iter()
                    .enumerate()
                    .map(|(index, item)| {
                        trimmed(Some(item), &format!("required_evidence[{index}]"))
                    })
                    .collect::<Result<_, _>>()?;
                Verdict::Blocked {
                    capability: trimmed(capability, "capability")?,
                    reason: trimmed(reason, "reason")?,
                    required_evidence,
                }
            }
        };
        Ok(Self { commit, verdict })
    }
}

/// `value` when it is nonblank text.
fn present(value: Option<String>, field: &str) -> Result<String, String> {
    let value = value.ok_or_else(|| format!("missing field `{field}`"))?;
    if value.trim().is_empty() {
        return Err(format!("{field}: expected nonblank text"));
    }
    Ok(value)
}

/// `value`, trimmed, when it is nonblank text.
fn trimmed(value: Option<String>, field: &str) -> Result<String, String> {
    present(value, field).map(|value| value.trim().to_owned())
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

/// The largest receipt read, in bytes, as the node reads it.
const MAX_RECEIPT_BYTES: usize = 128 * 1024;
/// The longest diagnosis of one receipt shown to an agent or on a task, in UTF-8 bytes.
pub(crate) const MAX_DIAGNOSIS: usize = 300;

/// Reads a receipt file. An unusable one answers why, as one bounded line without control characters.
pub(crate) fn read<T: for<'de> Deserialize<'de>>(file: &ReceiptFile) -> Result<T, String> {
    match file {
        ReceiptFile::Missing => Err("the receipt file is missing".into()),
        ReceiptFile::Unreadable => Err("the receipt file could not be read".into()),
        ReceiptFile::Invalid => {
            Err("the receipt file is larger than 128 KiB, too large to relay once JSON-encoded (for example many control characters), or not UTF-8 text".into())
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

/// Reads a fresh review receipt: [`read`], and its verdict's fields only.
pub(crate) fn read_review(file: &ReceiptFile) -> Result<Review, String> {
    let raw: RawReview = read(file)?;
    raw.unmixed()
        .and_then(|()| Review::try_from(raw))
        .map_err(|error| bounded(&format!("invalid receipt: {error}")))
}

/// `text` as one line of at most [`MAX_DIAGNOSIS`] bytes, control characters replaced.
pub(crate) fn bounded(text: &str) -> String {
    clip(text, MAX_DIAGNOSIS)
}

/// `text` as one line of at most `max` UTF-8 bytes, control and line separator characters replaced.
pub(crate) fn clip(text: &str, max: usize) -> String {
    let line: String = text
        .chars()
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

/// The receipt instruction every task prompt ends with: the handoff ID Orbit generated for this dispatch (its
/// Conn `clientRequestId`) and the exact command that writes the receipt under it.
pub(crate) fn handoff(id: uuid::Uuid) -> String {
    // A here-document, so no receipt file is left in the checkout for the check to refuse.
    format!(
        "Receipt handoff ID: {id}\nWrite the receipt by running this command from the task checkout, with the receipt's JSON object in place of the middle line:\n~/.orbit/orbit-receipt {id} <<'EOF'\n{{ receipt JSON }}\nEOF\nDo not write the receipt to a file in the checkout. Follow ~/.orbit/receipt/SKILL.md, and use this handoff ID even if you write the receipt in a later run of this thread."
    )
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn fresh(receipt: &Value) -> Result<Review, String> {
        read_review(&ReceiptFile::Present(receipt.to_string()))
    }

    fn blocked() -> Value {
        json!({
            "verdict": "blocked",
            "commit": SHA,
            "capability": " gateway_api ",
            "reason": "The task instance has no Gateway API token.",
            "required_evidence": ["Run the task:start proof against a Gateway.", " cargo test -p orbit-gateway "],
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

    fn refused(receipt: &Value, expected: &str) {
        let error = fresh(receipt).unwrap_err();
        assert!(error.starts_with("invalid receipt: "), "{error}");
        assert!(error.contains(expected), "{receipt}: {error}");
    }

    #[test]
    fn a_blocked_review_names_its_capability_reason_and_evidence_trimmed() {
        let review = fresh(&blocked()).unwrap();
        assert_eq!(review.commit.as_str(), SHA);
        let Verdict::Blocked {
            capability,
            reason,
            required_evidence,
        } = &review.verdict
        else {
            panic!("expected blocked, got {review:?}")
        };
        assert_eq!(capability, "gateway_api");
        assert_eq!(reason, "The task instance has no Gateway API token.");
        assert_eq!(
            required_evidence,
            &[
                "Run the task:start proof against a Gateway.",
                "cargo test -p orbit-gateway"
            ]
        );
        // Empty findings and blank title or body are the same as leaving them out.
        let tolerant = with(
            with(
                with(blocked(), "blocking_findings", json!([])),
                "title",
                json!(" "),
            ),
            "body",
            json!(""),
        );
        assert!(matches!(
            fresh(&tolerant).unwrap().verdict,
            Verdict::Blocked { .. }
        ));
        // It stores and reads back as it was accepted.
        let stored = serde_json::to_string(&review).unwrap();
        let again: Review = serde_json::from_str(&stored).unwrap();
        assert!(
            matches!(again.verdict, Verdict::Blocked { ref capability, .. } if capability == "gateway_api")
        );
        assert_eq!(
            serde_json::from_str::<Value>(&stored).unwrap()["verdict"],
            "blocked"
        );
    }

    #[test]
    fn a_blocked_review_needs_every_blocker_field_nonblank() {
        refused(
            &without(blocked(), "capability"),
            "missing field `capability`",
        );
        refused(
            &with(blocked(), "capability", json!("  ")),
            "capability: expected nonblank text",
        );
        refused(&without(blocked(), "reason"), "missing field `reason`");
        refused(
            &with(blocked(), "reason", json!("\n")),
            "reason: expected nonblank text",
        );
        refused(
            &without(blocked(), "required_evidence"),
            "missing field `required_evidence`",
        );
        refused(
            &with(blocked(), "required_evidence", json!([])),
            "at least one entry",
        );
        refused(
            &with(blocked(), "required_evidence", json!(["ok", " "])),
            "required_evidence[1]: expected nonblank text",
        );
        refused(
            &with(blocked(), "required_evidence", json!("one check")),
            "invalid type",
        );
        refused(&with(blocked(), "capability", json!(7)), "invalid type");
    }

    #[test]
    fn a_blocked_review_has_no_findings_title_or_body() {
        let finding = json!([{"category": "regression", "description": "Breaks."}]);
        refused(
            &with(blocked(), "blocking_findings", finding),
            "no blocking findings",
        );
        refused(&with(blocked(), "title", json!("Fix")), "no title or body");
        refused(&with(blocked(), "body", json!("Body")), "no title or body");
    }

    #[test]
    fn approvals_and_change_requests_refuse_blocker_fields() {
        let approved = json!({"verdict": "approved", "commit": SHA, "blocking_findings": [], "title": "T", "body": "B"});
        let changes = json!({
            "verdict": "changes_requested",
            "commit": SHA,
            "blocking_findings": [{"category": "race", "description": "Racy."}],
        });
        for base in [&approved, &changes] {
            assert!(fresh(base).is_ok(), "{base}");
            for (field, value) in [
                ("capability", json!("gateway_api")),
                ("reason", json!("No token.")),
                ("required_evidence", json!(["Run it."])),
            ] {
                refused(
                    &with(base.clone(), field, value),
                    "belongs only to a blocked review",
                );
            }
        }
        refused(
            &with(changes.clone(), "title", json!("T")),
            "belong only to an approved review",
        );
        refused(&without(approved.clone(), "title"), "missing field `title`");
        refused(
            &with(approved, "body", json!(" ")),
            "body: expected nonblank text",
        );
        refused(
            &with(changes, "blocking_findings", json!([])),
            "requires a blocking finding",
        );
        refused(
            &json!({"verdict": "skipped", "commit": SHA}),
            "unknown variant `skipped`",
        );
        refused(&with(blocked(), "commit", json!("0123456")), "");
    }

    /// Receipts stored before `blocked` existed, written before the helper checked fields, still read.
    #[test]
    fn stored_approvals_and_change_requests_still_read() {
        let approved: Review = serde_json::from_value(json!({
            "verdict": "approved", "commit": SHA, "blocking_findings": [], "title": " Fix checkout ", "body": "B",
            "reason": "an old extra field", "notes": "ignored",
        }))
        .unwrap();
        assert!(
            matches!(&approved.verdict, Verdict::Approved { title, .. } if title == " Fix checkout ")
        );
        let changes: Review = serde_json::from_value(json!({
            "verdict": "changes_requested", "commit": SHA, "title": "old",
            "blocking_findings": [{"category": "docs", "description": "Stale."}],
        }))
        .unwrap();
        assert!(
            matches!(&changes.verdict, Verdict::ChangesRequested { blocking_findings } if blocking_findings.len() == 1)
        );
        // What Orbit stores for them is unchanged.
        assert_eq!(
            serde_json::to_value(&approved).unwrap(),
            json!({"commit": SHA, "verdict": "approved", "blocking_findings": [], "title": " Fix checkout ", "body": "B"})
        );
    }

    #[test]
    fn clip_keeps_one_bounded_line_on_a_character_boundary() {
        assert_eq!(clip("a\nb\u{2028}c", 10), "a b c");
        let clipped = clip(&"é".repeat(100), 11);
        assert!(clipped.len() <= 11, "{clipped}");
        assert!(clipped.ends_with('…'));
    }
}
