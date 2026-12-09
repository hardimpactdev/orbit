//! The node order for checking a delivery in its restricted Instance.

use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, de};

/// Maximum time for the guest command, including checkout verification.
pub const TIMEOUT: Duration = Duration::from_secs(3600);

/// A full Git object ID from a task receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct Commit(String);

impl Commit {
    pub fn parse(text: &str) -> Option<Self> {
        (matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| Self(text.to_ascii_lowercase()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for Commit {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| de::Error::custom("expected a full Git commit SHA"))
    }
}

/// A Gateway-selected command and verified-delivery target.
#[derive(Serialize, Deserialize)]
pub struct Check {
    pub instance_id: u64,
    pub candidate_commit: Commit,
    pub application: String,
    pub command: Option<String>,
}

/// The check's exit status and redacted output tail.
#[derive(Debug, Serialize, Deserialize)]
pub struct Checked {
    pub exit_code: i64,
    pub output: String,
}
