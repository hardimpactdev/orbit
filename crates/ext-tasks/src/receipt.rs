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
pub(crate) struct Review {
    pub commit: Commit,
    #[serde(flatten)]
    pub verdict: Verdict,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub(crate) enum Verdict {
    Approved {
        blocking_findings: [Finding; 0],
        #[serde(deserialize_with = "nonblank")]
        title: String,
        #[serde(deserialize_with = "nonblank")]
        body: String,
    },
    ChangesRequested {
        #[serde(deserialize_with = "findings")]
        blocking_findings: Vec<Finding>,
    },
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

fn findings<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Finding>, D::Error> {
    let findings = Vec::deserialize(deserializer)?;
    if findings.is_empty() {
        return Err(de::Error::custom(
            "changes_requested requires a blocking finding",
        ));
    }
    Ok(findings)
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

/// `text` as one line of at most [`MAX_DIAGNOSIS`] bytes, control characters replaced.
pub(crate) fn bounded(text: &str) -> String {
    let line: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if line.len() <= MAX_DIAGNOSIS {
        return line;
    }
    let mut end = MAX_DIAGNOSIS - '…'.len_utf8();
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
