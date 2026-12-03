//! Credential-free results of the operation-bound forge step.

use serde::Deserialize;
use serde_json::{Value, json};

use super::{object_sha, repository_identity};

#[derive(Deserialize)]
pub(super) struct MergeIntent {
    pub project_id: i64,
    pub repository: String,
    pub pr_number: i64,
    pub head_sha: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MergeEvidence {
    pub project_id: i64,
    pub repository: String,
    pub pr_number: i64,
    pub head_sha: String,
    pub outcome: MergeOutcome,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum MergeOutcome {
    Squashed { sha: String },
    Ambiguous { readback: MergeReadback },
    Refused,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MergeReadback {
    repository: String,
    number: i64,
    head_sha: String,
    merged: bool,
    merge_commit_sha: Option<String>,
}

pub(super) const MERGE_REFUSED: &str = "tasks_pr.merge_refused";

impl MergeEvidence {
    pub(super) fn project(self, intent: &MergeIntent) -> Option<Result<Value, &'static str>> {
        let repository = repository_identity(&format!("https://github.com/{}", intent.repository))?;
        if self.project_id != intent.project_id
            || self.repository != intent.repository
            || self.pr_number != intent.pr_number
            || self.pr_number <= 0
            || self.head_sha != intent.head_sha
            || !object_sha(&self.head_sha)
        {
            return None;
        }
        let sha = match self.outcome {
            MergeOutcome::Squashed { sha } if object_sha(&sha) => sha,
            MergeOutcome::Squashed { .. } => return None,
            MergeOutcome::Refused => return Some(Err(MERGE_REFUSED)),
            MergeOutcome::Ambiguous { readback } => {
                let read_repository =
                    repository_identity(&format!("https://github.com/{}", readback.repository));
                if read_repository.as_deref() != Some(&repository)
                    || readback.number != intent.pr_number
                    || readback.head_sha != intent.head_sha
                    || !readback.merged
                {
                    return Some(Err(MERGE_REFUSED));
                }
                match readback.merge_commit_sha {
                    Some(sha) if object_sha(&sha) => sha,
                    _ => return Some(Err(MERGE_REFUSED)),
                }
            }
        };
        Some(Ok(json!({
            "pull_request_number": intent.pr_number,
            "head_sha": intent.head_sha,
            "merged": true,
            "merge_sha": sha,
        })))
    }
}
