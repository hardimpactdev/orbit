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

/// The two exact commits an implementer must bring together in a merge round.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeRound {
    pub head: Commit,
    pub base: Commit,
    pub base_branch: String,
}

/// A Gateway-selected command and verified-delivery target.
#[derive(Serialize, Deserialize)]
pub struct Check {
    pub instance_id: u64,
    pub candidate_commit: Commit,
    pub application: String,
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_round: Option<MergeRound>,
    /// The task branch the checkout must have checked out, when the Gateway names it. Older Gateways omit it and
    /// older agents ignore it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
}

/// The check's exit status and redacted output tail.
#[derive(Debug, Serialize, Deserialize)]
pub struct Checked {
    pub exit_code: i64,
    pub output: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::Check;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn the_branch_is_optional_on_the_wire_both_ways() {
        let older = json!({
            "instance_id": 7,
            "candidate_commit": SHA,
            "application": "/srv/workspace",
            "command": "true",
        });
        let check: Check = serde_json::from_value(older.clone()).unwrap();
        assert_eq!(check.branch, None);
        assert_eq!(
            serde_json::to_value(&check).unwrap(),
            older,
            "no branch key"
        );

        let mut newer = older;
        newer["branch"] = json!("task/7");
        let check: Check = serde_json::from_value(newer.clone()).unwrap();
        assert_eq!(check.branch.as_deref(), Some("task/7"));
        assert_eq!(serde_json::to_value(&check).unwrap(), newer);
    }
}
