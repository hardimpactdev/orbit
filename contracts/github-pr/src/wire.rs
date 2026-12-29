//! Shared Orbit Hub Pull Requests wire DTOs exchanged between Orbit Hub and Conn clients (GPUI + iOS).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Normalized pull request lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PullRequestState {
    /// Open pull request (draft or ready for review).
    Open,
    /// Closed without merging.
    Closed,
    /// Merged into its base branch.
    Merged,
}

impl PullRequestState {
    /// Lowercase wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Merged => "merged",
        }
    }
}

/// Normalized actor metadata on a pull request list row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestActor {
    /// GitHub username (`login`).
    pub login: String,
    /// Optional display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional avatar URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    /// True when the actor is a GitHub bot/app account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_bot: Option<bool>,
}

/// Normalized label metadata on a pull request list row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestLabel {
    /// Label name.
    pub name: String,
    /// Optional 6-digit hex color (without `#`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Optional label description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// How many of the head commit's checks passed, over every check run and commit status in GitHub's rollup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestCheckCounts {
    /// Checks that ended as success, neutral or skipped.
    pub passed: i64,
    /// Every check run and commit status, whatever its state.
    pub total: i64,
}

/// The Orbit task that published a pull request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequestTask {
    /// Task ID, the key in Hub routes.
    pub id: i64,
    /// The task's permanent number within its Project.
    pub number: i64,
    /// The Project's current short code; with `number` it makes the short ID such as `OR-12`.
    pub project_code: String,
    /// The tokens the task card shows. Left out when nothing was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
}

/// One projected pull request row returned by Orbit Hub's `GET /api/v1/pull-requests` endpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubPullRequestEntry {
    /// Orbit project ID (stringified for frontend key compatibility).
    pub project_id: String,
    /// Orbit project slug (used in Hub `{project}` route paths).
    pub project_slug: String,
    /// Orbit project display title.
    pub project_title: String,
    /// Orbit project short code (e.g., `OR`, `CN`).
    pub project_code: String,
    /// GitHub numeric repository ID.
    pub repository_id: i64,
    /// Source host (e.g., `github.com`).
    pub host: String,
    /// Repository `owner/name`.
    pub repository: String,
    /// Pull request number.
    pub number: i64,
    /// Pull request title.
    pub title: String,
    /// Canonical web URL on GitHub.
    pub url: String,
    /// Normalized state (`open`, `closed`, `merged`).
    pub state: PullRequestState,
    /// Whether the pull request is a draft.
    pub is_draft: bool,
    /// Head branch name.
    pub head_branch: String,
    /// Head commit SHA.
    pub head_sha: String,
    /// Base branch name.
    pub base_branch: String,
    /// Author metadata, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<PullRequestActor>,
    /// Labels attached to the PR.
    #[serde(default)]
    pub labels: Vec<PullRequestLabel>,
    /// Directly requested reviewer logins.
    #[serde(default)]
    pub requested_reviewers: Vec<String>,
    /// Requested team slugs (`org/team`).
    #[serde(default)]
    pub requested_teams: Vec<String>,
    /// Normalized review decision (`approved`, `changes-requested`, `review-required`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_decision: Option<String>,
    /// Normalized checks rollup (`passing`, `failing`, `pending`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_state: Option<String>,
    /// Check counts of the head commit. Left out when it has no checks or they are unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_counts: Option<PullRequestCheckCounts>,
    /// The Orbit task that published this pull request, if one did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<PullRequestTask>,
    /// Normalized mergeability (`mergeable`, `conflicting`, `unknown`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mergeability: Option<String>,
    /// Whether it waits in the merge queue of its base branch, for any pull request, with or without a task. Left out
    /// until the Hub has read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_in_merge_queue: Option<bool>,
    /// GitHub's position in that queue. Left out when it is not queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_queue_position: Option<i64>,
    /// Added line count.
    pub additions: i64,
    /// Deleted line count.
    pub deletions: i64,
    /// Changed file count.
    pub changed_files: i64,
    /// Comment count.
    pub comment_count: i64,
    /// Linked Orbit task IDs (when published by Orbit Tasks).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub linked_task_ids: Vec<i64>,
    /// Whether the connected viewer is directly requested to review (when viewer is known).
    #[serde(default)]
    pub viewer_review_requested: bool,
    /// ISO-8601 creation timestamp.
    pub created_at: String,
    /// ISO-8601 last updated timestamp.
    pub updated_at: String,
    /// ISO-8601 merged timestamp, if merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<String>,
    /// ISO-8601 closed timestamp, if closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    /// ISO-8601 timestamp when Hub last synced this row.
    pub synced_at: String,
}

/// Projection freshness metadata returned alongside list responses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubPullRequestsSyncStatus {
    /// Number of Orbit GitHub App projects currently tracked.
    pub tracked_projects: usize,
    /// Number of projects that have completed at least one full sync.
    pub synced_projects: usize,
    /// Most recent successful sync timestamp across tracked projects, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_synced_at: Option<String>,
    /// True when at least one project is rate-limited or degraded, or its merge queue could not be read.
    pub degraded: bool,
    /// Human-readable notice when degraded or missing webhook events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// Response envelope for `GET /api/v1/pull-requests`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubPullRequestListResponse {
    /// Matching pull requests ordered by `(updated_at DESC, repository_id ASC, number DESC)`.
    pub entries: Vec<HubPullRequestEntry>,
    /// True when more entries exist beyond `next_cursor`.
    pub truncated: bool,
    /// Opaque keyset cursor for loading the next page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Authenticated GitHub viewer login, when connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer_login: Option<String>,
    /// True when the calling device has GitHub write permission enabled and a user token connected.
    pub can_write: bool,
    /// Freshness and sync status of the Hub projection.
    pub sync: HubPullRequestsSyncStatus,
}

/// Response envelope for direct lookup `GET /api/v1/pull-requests/lookup`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubPullRequestLookupResponse {
    /// Canonical projected entry (resolved directly or fetched on demand).
    pub entry: HubPullRequestEntry,
}

/// Response envelope for `GET /api/v1/pull-requests/{project}/{number}` (`view=detail|activity|diff|file_contents`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubPullRequestViewResponse {
    /// Canonical project slug.
    pub project_slug: String,
    /// Canonical project ID.
    pub project_id: String,
    /// Source host.
    pub host: String,
    /// Repository `owner/name`.
    pub repository: String,
    /// Pull request number.
    pub number: i64,
    /// Requested view (`detail`, `activity`, `diff`, `file_contents`).
    pub view: String,
    /// True when the calling device may execute personal GitHub writes for this PR.
    pub can_write: bool,
    /// Normalized payload matching Conn's detail/activity/diff/fileContents shapes.
    pub data: Value,
}

/// Response envelope for `POST /api/v1/pull-requests/refresh`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HubPullRequestRefreshResponse {
    /// True when a background sync pass was queued or joined.
    pub queued: bool,
    /// Current sync freshness metadata.
    pub sync: HubPullRequestsSyncStatus,
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::HubPullRequestEntry;

    /// Hub and client versions differ: an entry without the optional fields and one with them both decode, and an
    /// unknown value is left out again.
    #[test]
    fn an_entry_decodes_with_and_without_check_counts_and_task() -> Result<(), serde_json::Error> {
        let plain = json!({
            "projectId": "1", "projectSlug": "shop", "projectTitle": "Shop", "projectCode": "SH",
            "repositoryId": 5, "host": "github.com", "repository": "acme/shop", "number": 7,
            "title": "Cart", "url": "https://github.com/acme/shop/pull/7", "state": "open",
            "isDraft": false, "headBranch": "cart", "headSha": "abc", "baseBranch": "main",
            "labels": [], "requestedReviewers": [], "requestedTeams": [], "additions": 1,
            "deletions": 0, "changedFiles": 1, "commentCount": 0, "viewerReviewRequested": false,
            "createdAt": "2026-12-25T10:00:00Z", "updatedAt": "2026-12-25T10:00:00Z",
            "syncedAt": "2026-12-25T10:00:00Z"
        });
        let entry: HubPullRequestEntry = serde_json::from_value(plain.clone())?;
        assert_eq!((entry.check_counts, &entry.task), (None, &None));
        assert_eq!(
            (entry.is_in_merge_queue, entry.merge_queue_position),
            (None, None)
        );
        assert_eq!(serde_json::to_value(&entry)?, plain);

        let mut full = plain;
        full["checkCounts"] = json!({"passed": 4, "total": 7});
        full["isInMergeQueue"] = json!(true);
        full["mergeQueuePosition"] = json!(2);
        full["task"] = json!({"id": 1238, "number": 12, "projectCode": "SH", "tokens": 1237});
        let entry: HubPullRequestEntry = serde_json::from_value(full.clone())?;
        assert_eq!(serde_json::to_value(&entry)?, full);
        full["task"] = json!({"id": 1238, "number": 12, "projectCode": "SH"});
        let entry: HubPullRequestEntry = serde_json::from_value(full)?;
        assert_eq!(
            serde_json::to_value(&entry)?.pointer("/task/tokens"),
            None::<&Value>
        );
        Ok(())
    }
}
