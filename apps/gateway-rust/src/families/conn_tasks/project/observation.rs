//! Typed observation result from the watched-PR and findings boundaries.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{Snapshot, repository_identity};

#[derive(Deserialize)]
pub(super) struct ObserveIntent {
    pub project: Snapshot,
    pub groups: Vec<ObserveGroup>,
    pub pr_urls: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct ObserveGroup {
    pub id: i64,
    pub project_id: i64,
    pub status: String,
    pub pr_url: Option<String>,
    pub watched_pr_url: Option<String>,
    pub watched_pr_state: Option<String>,
    pub maintenance: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ObserveEvidence {
    pub project: Snapshot,
    pub readings: Vec<PullReading>,
    pub findings: FindingsRefresh,
    #[serde(default)]
    pub maintenance_finishes: Vec<super::super::tasks_maintenance_finish::Finish>,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum FindingsRefresh {
    NoIndex,
    Refreshed { revision: String },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PullReading {
    pub number: i64,
    pub url: String,
    pub state: PullState,
    #[serde(rename = "headRefOid")]
    pub head: String,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all(deserialize = "UPPERCASE", serialize = "lowercase"))]
pub(super) enum PullState {
    Open,
    Closed,
    Merged,
}

#[derive(Serialize)]
pub(super) struct Observation<'a> {
    pub group_id: i64,
    pub url: &'a str,
    pub state: PullState,
    pub head: &'a str,
    #[serde(skip)]
    pub number: i64,
    #[serde(skip)]
    pub group: &'a ObserveGroup,
}

impl ObserveEvidence {
    pub(super) fn observations<'a>(
        &'a self,
        intent: &'a ObserveIntent,
    ) -> Option<Vec<Observation<'a>>> {
        if self.project != intent.project
            || intent.pr_urls.len() > 128
            || matches!(&self.findings, FindingsRefresh::Refreshed { revision } if revision.is_empty())
            || intent
                .groups
                .iter()
                .any(|group| group.project_id != intent.project.id)
        {
            return None;
        }
        let repository = repository_identity(&intent.project.repository)?;
        let mut urls = Vec::new();
        for group in intent
            .groups
            .iter()
            .filter(|group| !matches!(group.status.as_str(), "completed" | "cancelled" | "failed"))
        {
            for url in [&group.pr_url, &group.watched_pr_url].into_iter().flatten() {
                if !url.is_empty() && !urls.contains(&url) {
                    urls.push(url);
                }
            }
        }
        if !urls.into_iter().eq(intent.pr_urls.iter())
            || self.readings.len() != intent.pr_urls.len()
        {
            return None;
        }
        let mut observations = Vec::new();
        for (reading, url) in self.readings.iter().zip(&intent.pr_urls) {
            if &reading.url != url
                || reading.number <= 0
                || url != &format!("https://github.com/{repository}/pull/{}", reading.number)
                || !super::blob_sha(&reading.head)
            {
                return None;
            }
            for group in intent.groups.iter().filter(|group| {
                group.pr_url.as_ref() == Some(url) || group.watched_pr_url.as_ref() == Some(url)
            }) {
                observations.push(Observation {
                    group_id: group.id,
                    url,
                    state: reading.state,
                    head: &reading.head,
                    number: reading.number,
                    group,
                });
            }
        }
        Some(observations)
    }
}
