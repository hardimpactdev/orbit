//! Typed receipts carried by Conn turn completion.

use orbit_proto::conn::ReceiptFile;
use serde::{Deserialize, Deserializer, Serialize, de};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub(crate) struct Commit(String);

impl Commit {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        (matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| Self(text.to_ascii_lowercase()))
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Commit {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| de::Error::custom("expected a full Git commit SHA"))
    }
}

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

pub(crate) fn read<T: for<'de> Deserialize<'de>>(file: &ReceiptFile) -> Option<T> {
    match file {
        ReceiptFile::Present(text) if text.len() <= 128 * 1024 => serde_json::from_str(text).ok(),
        _ => None,
    }
}
