//! Revision-bound pull request diff source.
//!
//! A pull request diff is read from Conn Server with `pullRequests.diffFileContents`: the full old
//! and new contents of one changed file at one exact `(baseSha, headSha)` pair. It needs no
//! thread, workspace, checkout or worktree, so it never provisions one. The contents are diffed
//! here into the same [`DiffFile`] the local Git and turn scopes produce, so the panel's
//! highlighting and unified/split rendering apply unchanged.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::time::Duration;

use conn_client::{ClientError, Connection, is_full_commit_sha};
use conn_contract::{
    PullRequestDiffFileContentsInput, ReviewDiffChangeType, ReviewDiffFileContentsResult,
};
use conn_state::diff_parser::{DiffFile, DiffHunk, DiffLine, DiffLineKind};
use serde_json::Value;
use similar::{Algorithm, ChangeTag, TextDiff};

/// Unchanged lines kept around each change, as `git diff` does.
const CONTEXT_LINES: usize = 3;
/// A pathological file falls back to a coarser diff instead of stalling the panel.
const DIFF_TIMEOUT: Duration = Duration::from_secs(2);

/// One changed file of one pull request, bound to the exact comparison the caller showed.
///
/// Every field is explicit. The panel never fills one in from the selected thread, its project
/// or its workspace.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PullRequestDiffSource {
    /// The authorized Conn Server environment the pull request was read from.
    pub environment_id: String,
    /// The Conn Server project that owns the repository.
    pub project_id: String,
    /// The provider host, such as `github.com`.
    pub host: String,
    /// The provider account the caller saw, when it named one.
    pub expected_account_id: Option<String>,
    /// `owner/name`.
    pub repository: String,
    pub number: i64,
    /// Full 40- or 64-character hex commit hashes.
    pub base_sha: String,
    pub head_sha: String,
    pub change_type: ReviewDiffChangeType,
    pub old_path: String,
    pub new_path: String,
    /// The provider reported the file as binary: it is shown as such and its bytes not read.
    pub binary: bool,
}

/// Why a [`PullRequestDiffSource`] cannot be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InvalidPullRequestSource {
    MissingField(&'static str),
    NotAPullRequestNumber,
    AbbreviatedRevision,
    PathsDoNotMatchChange,
}

impl fmt::Display for InvalidPullRequestSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingField(field) => write!(f, "The pull request diff has no {field}."),
            Self::NotAPullRequestNumber => f.write_str("The pull request number is not valid."),
            Self::AbbreviatedRevision => f.write_str(
                "The pull request diff needs the full 40- or 64-character base and head commits.",
            ),
            Self::PathsDoNotMatchChange => {
                f.write_str("The file paths do not match the kind of change.")
            }
        }
    }
}

impl PullRequestDiffSource {
    /// Checks the identity before anything is read.
    ///
    /// # Errors
    ///
    /// Returns the first problem: an empty field, a non-positive number, a missing or
    /// abbreviated commit, or paths that contradict the change type.
    pub fn validate(&self) -> Result<(), InvalidPullRequestSource> {
        for (field, value) in [
            ("environment", &self.environment_id),
            ("project", &self.project_id),
            ("host", &self.host),
            ("repository", &self.repository),
        ] {
            if value.trim().is_empty() {
                return Err(InvalidPullRequestSource::MissingField(field));
            }
        }
        if self.number <= 0 {
            return Err(InvalidPullRequestSource::NotAPullRequestNumber);
        }
        if !is_full_commit_sha(&self.base_sha) || !is_full_commit_sha(&self.head_sha) {
            return Err(InvalidPullRequestSource::AbbreviatedRevision);
        }
        let old = !self.old_path.is_empty();
        let new = !self.new_path.is_empty();
        let paths_fit = match self.change_type {
            ReviewDiffChangeType::Change => old && self.old_path == self.new_path,
            ReviewDiffChangeType::RenamePure | ReviewDiffChangeType::RenameChanged => {
                old && new && self.old_path != self.new_path
            }
            ReviewDiffChangeType::New => new,
            ReviewDiffChangeType::Deleted => old,
        };
        if !paths_fit {
            return Err(InvalidPullRequestSource::PathsDoNotMatchChange);
        }
        Ok(())
    }

    /// The Conn Server request for this file: always the caller's full revision pair, never stale.
    #[must_use]
    pub fn input(&self) -> PullRequestDiffFileContentsInput {
        PullRequestDiffFileContentsInput {
            project_id: self.project_id.clone(),
            host: Some(self.host.clone()),
            expected_account_id: self.expected_account_id.clone(),
            allow_stale: Some(false),
            repository: self.repository.clone(),
            number: self.number,
            commit: None,
            change_type: self.change_type,
            old_path: self.old_path.clone(),
            new_path: self.new_path.clone(),
            base_sha: Some(self.base_sha.clone()),
            head_sha: Some(self.head_sha.clone()),
        }
    }

    /// Toolbar label, such as `PR #715`.
    #[must_use]
    pub fn label(&self) -> String {
        format!("PR #{}", self.number)
    }

    /// Viewed marks of one comparison never carry to another.
    pub(crate) fn scope_key(&self) -> String {
        format!(
            "pr:{}:{}:{}#{}@{}...{}",
            self.environment_id,
            self.host,
            self.repository,
            self.number,
            self.base_sha.to_ascii_lowercase(),
            self.head_sha.to_ascii_lowercase()
        )
    }

    fn old_side(&self) -> Option<String> {
        (self.change_type != ReviewDiffChangeType::New).then(|| self.old_path.clone())
    }

    fn new_side(&self) -> Option<String> {
        (self.change_type != ReviewDiffChangeType::Deleted).then(|| self.new_path.clone())
    }

    fn display_path(&self) -> String {
        match (self.old_side(), self.new_side()) {
            (Some(old), Some(new)) if old != new => format!("{old} -> {new}"),
            (_, Some(new)) => new,
            (Some(old), None) => old,
            (None, None) => "(unknown)".to_owned(),
        }
    }

    /// A binary file, shown with its identity and no lines.
    pub(crate) fn binary_file(&self) -> DiffFile {
        DiffFile {
            old_path: self.old_side(),
            new_path: self.new_side(),
            display_path: self.display_path(),
            additions: 0,
            deletions: 0,
            is_binary: true,
            is_approximate: false,
            index: Some(format!("{}..{}", self.base_sha, self.head_sha)),
            hunks: Vec::new(),
        }
    }

    /// Diffs the exact old and new contents into one file. A pure rename has no hunks.
    #[must_use]
    pub fn diff_file(&self, contents: &ReviewDiffFileContentsResult) -> DiffFile {
        let mut file = self.binary_file();
        file.is_binary = false;
        file.hunks = diff_hunks(&contents.old_contents, &contents.new_contents);
        for line in file.hunks.iter().flat_map(|hunk| &hunk.lines) {
            match line.kind {
                DiffLineKind::Added => file.additions += 1,
                DiffLineKind::Removed => file.deletions += 1,
                DiffLineKind::Context => {}
            }
        }
        file
    }
}

/// Line hunks between `old` and `new`, with git's three lines of context.
fn diff_hunks(old: &str, new: &str) -> Vec<DiffHunk> {
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .timeout(DIFF_TIMEOUT)
        .diff_lines(old, new);
    let mut hunks = Vec::new();
    for group in diff.grouped_ops(CONTEXT_LINES) {
        let (Some(first), Some(last)) = (group.first(), group.last()) else {
            continue;
        };
        let old_range = first.old_range().start..last.old_range().end;
        let new_range = first.new_range().start..last.new_range().end;
        let mut lines = Vec::new();
        for op in &group {
            for change in diff.iter_changes(op) {
                let text = change.value();
                let text = text.strip_suffix('\n').unwrap_or(text);
                let text = text.strip_suffix('\r').unwrap_or(text).to_owned();
                let line_no = |index: Option<usize>| index.and_then(|i| u32::try_from(i + 1).ok());
                let (kind, old_line, new_line) = match change.tag() {
                    ChangeTag::Equal => (
                        DiffLineKind::Context,
                        line_no(change.old_index()),
                        line_no(change.new_index()),
                    ),
                    ChangeTag::Delete => (DiffLineKind::Removed, line_no(change.old_index()), None),
                    ChangeTag::Insert => (DiffLineKind::Added, None, line_no(change.new_index())),
                };
                lines.push(DiffLine {
                    kind,
                    old_line,
                    new_line,
                    text,
                });
            }
        }
        let count = |range: &std::ops::Range<usize>| u32::try_from(range.len()).unwrap_or(u32::MAX);
        // Git numbers an empty side from the line before it.
        let start = |range: &std::ops::Range<usize>| {
            let start = if range.is_empty() {
                range.start
            } else {
                range.start + 1
            };
            u32::try_from(start).unwrap_or(u32::MAX)
        };
        let (old_start, old_count) = (start(&old_range), count(&old_range));
        let (new_start, new_count) = (start(&new_range), count(&new_range));
        hunks.push(DiffHunk {
            header: format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@"),
            old_start,
            old_count,
            new_start,
            new_count,
            lines,
        });
    }
    hunks
}

/// Why a pull request diff read failed, as the panel tells the reader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PullRequestDiffError {
    /// The environment or provider account may not read this pull request.
    AccessDenied(String),
    /// The pull request moved past the bound revision; the caller must reload it.
    RevisionChanged(String),
    /// The file is no longer part of the pull request.
    FileNotFound(String),
    /// The provider's contents are binary, or over Conn Server's expansion limit.
    Unreadable(String),
    Failed(String),
}

impl fmt::Display for PullRequestDiffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AccessDenied(detail) => write!(f, "Access denied. {detail}"),
            Self::RevisionChanged(detail)
            | Self::FileNotFound(detail)
            | Self::Unreadable(detail)
            | Self::Failed(detail) => f.write_str(detail),
        }
    }
}

impl PullRequestDiffError {
    /// Maps a Conn Server failure (`PullRequestsActivityError`) or transport error.
    #[must_use]
    pub fn from_client(error: &ClientError) -> Self {
        let ClientError::Rpc(exit) = error else {
            return Self::Failed(error.to_string());
        };
        // A failure exit is an Effect cause: `[{"_tag":"Fail","error":{...}}]`.
        let value = exit
            .as_array()
            .and_then(|causes| {
                causes
                    .iter()
                    .find(|cause| cause.get("_tag").and_then(Value::as_str) == Some("Fail"))
            })
            .and_then(|cause| cause.get("error"))
            .unwrap_or(exit);
        let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or_default();
        match text("_tag") {
            "EnvironmentAuthorizationError" => Self::AccessDenied(text("message").to_owned()),
            "PullRequestUnavailableError" => {
                let requirement = text("requirement");
                if requirement.is_empty() {
                    Self::AccessDenied(format!(
                        "Pull requests are unavailable ({}).",
                        text("reason")
                    ))
                } else {
                    Self::AccessDenied(requirement.to_owned())
                }
            }
            "PullRequestOperationError" => {
                let detail = text("detail").to_owned();
                let reason = value
                    .pointer("/cause/reason")
                    .and_then(Value::as_str)
                    .or_else(|| value.get("reason").and_then(Value::as_str))
                    .unwrap_or_default();
                if detail.contains("pull request changed") {
                    Self::RevisionChanged(detail)
                } else if reason == "forbidden" {
                    Self::AccessDenied(detail)
                } else if reason == "not-found" {
                    Self::FileNotFound(detail)
                } else if detail.contains("is binary") || detail.contains("expansion limit") {
                    Self::Unreadable(detail)
                } else {
                    Self::Failed(detail)
                }
            }
            _ => Self::Failed(error.to_string()),
        }
    }
}

/// A pending contents read.
pub type PullRequestContentsFuture =
    Pin<Box<dyn Future<Output = Result<ReviewDiffFileContentsResult, PullRequestDiffError>>>>;

/// Reads one file's contents for a validated source.
#[derive(Clone)]
pub struct PullRequestContentsLoader(
    Rc<dyn Fn(PullRequestDiffFileContentsInput) -> PullRequestContentsFuture>,
);

impl fmt::Debug for PullRequestContentsLoader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PullRequestContentsLoader")
    }
}

impl PullRequestContentsLoader {
    /// Reads from the authorized environment's Conn Server connection.
    #[must_use]
    pub fn conn_server(connection: Connection) -> Self {
        Self::new(move |input| {
            let connection = connection.clone();
            Box::pin(async move {
                connection
                    .pull_request_diff_file_contents(input)
                    .await
                    .map_err(|error| PullRequestDiffError::from_client(&error))
            })
        })
    }

    /// Any other reader, such as a test double.
    pub fn new(
        read: impl Fn(PullRequestDiffFileContentsInput) -> PullRequestContentsFuture + 'static,
    ) -> Self {
        Self(Rc::new(read))
    }

    pub(crate) fn read(
        &self,
        input: PullRequestDiffFileContentsInput,
    ) -> PullRequestContentsFuture {
        (self.0)(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    pub(crate) fn source() -> PullRequestDiffSource {
        PullRequestDiffSource {
            environment_id: "env-1".to_owned(),
            project_id: "project-1".to_owned(),
            host: "github.com".to_owned(),
            expected_account_id: Some("acct-1".to_owned()),
            repository: "nckrtl/conn".to_owned(),
            number: 715,
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(64),
            change_type: ReviewDiffChangeType::Change,
            old_path: "src/lib.rs".to_owned(),
            new_path: "src/lib.rs".to_owned(),
            binary: false,
        }
    }

    #[test]
    fn a_source_needs_the_full_revision_pair_and_consistent_paths() {
        assert_eq!(source().validate(), Ok(()));
        let with = |edit: fn(&mut PullRequestDiffSource)| {
            let mut s = source();
            edit(&mut s);
            s.validate()
        };
        assert_eq!(
            with(|s| s.base_sha = "abc1234".to_owned()),
            Err(InvalidPullRequestSource::AbbreviatedRevision)
        );
        assert_eq!(
            with(|s| s.head_sha = String::new()),
            Err(InvalidPullRequestSource::AbbreviatedRevision)
        );
        assert_eq!(
            with(|s| s.head_sha = "z".repeat(40)),
            Err(InvalidPullRequestSource::AbbreviatedRevision)
        );
        assert_eq!(
            with(|s| s.project_id = " ".to_owned()),
            Err(InvalidPullRequestSource::MissingField("project"))
        );
        assert_eq!(
            with(|s| s.number = 0),
            Err(InvalidPullRequestSource::NotAPullRequestNumber)
        );
        assert_eq!(
            with(|s| s.change_type = ReviewDiffChangeType::RenamePure),
            Err(InvalidPullRequestSource::PathsDoNotMatchChange)
        );
        assert_eq!(
            with(|s| {
                s.change_type = ReviewDiffChangeType::New;
                s.old_path = String::new();
            }),
            Ok(())
        );
    }

    #[test]
    fn the_request_always_pins_the_bound_revision() {
        let input = source().input();
        assert_eq!(input.base_sha.as_deref(), Some("a".repeat(40).as_str()));
        assert_eq!(input.head_sha.as_deref(), Some("b".repeat(64).as_str()));
        assert_eq!(input.allow_stale, Some(false));
        assert_eq!(input.project_id, "project-1");
        assert_eq!(input.expected_account_id.as_deref(), Some("acct-1"));
        assert_eq!(input.commit, None);
    }

    #[test]
    fn contents_diff_into_hunks_with_git_line_numbers() {
        let old: String = (1..=10).map(|n| format!("line {n}\n")).collect();
        let mut new = old.replace("line 5\n", "line five\n");
        new.push_str("line 11\n");
        let file = source().diff_file(&ReviewDiffFileContentsResult {
            old_contents: old,
            new_contents: new,
        });
        assert_eq!((file.additions, file.deletions), (2, 1));
        assert_eq!(file.display_path, "src/lib.rs");
        assert_eq!(file.hunks.len(), 1, "changes within 6 lines share a hunk");
        let hunk = &file.hunks[0];
        assert_eq!((hunk.old_start, hunk.old_count), (2, 9));
        assert_eq!((hunk.new_start, hunk.new_count), (2, 10));
        let removed = hunk
            .lines
            .iter()
            .find(|l| l.kind == DiffLineKind::Removed)
            .expect("removed line");
        assert_eq!(
            (removed.old_line, removed.text.as_str()),
            (Some(5), "line 5")
        );
        let added = hunk.lines.last().expect("last line");
        assert_eq!(
            (added.kind, added.new_line, added.text.as_str()),
            (DiffLineKind::Added, Some(11), "line 11")
        );
    }

    #[test]
    fn renames_new_deleted_and_binary_files_keep_their_identity() {
        let mut rename = source();
        rename.change_type = ReviewDiffChangeType::RenamePure;
        rename.new_path = "src/moved.rs".to_owned();
        let same = ReviewDiffFileContentsResult {
            old_contents: "a\n".to_owned(),
            new_contents: "a\n".to_owned(),
        };
        let file = rename.diff_file(&same);
        assert_eq!(file.display_path, "src/lib.rs -> src/moved.rs");
        assert_eq!(file.old_path.as_deref(), Some("src/lib.rs"));
        assert_eq!(file.new_path.as_deref(), Some("src/moved.rs"));
        assert!(file.hunks.is_empty(), "a pure rename has no lines");

        let mut added = source();
        added.change_type = ReviewDiffChangeType::New;
        let file = added.diff_file(&ReviewDiffFileContentsResult {
            old_contents: String::new(),
            new_contents: "x\ny\n".to_owned(),
        });
        assert_eq!((file.old_path, file.additions), (None, 2));
        assert_eq!(file.hunks[0].old_start, 0);

        let mut deleted = source();
        deleted.change_type = ReviewDiffChangeType::Deleted;
        let file = deleted.diff_file(&ReviewDiffFileContentsResult {
            old_contents: "x\n".to_owned(),
            new_contents: String::new(),
        });
        assert_eq!((file.new_path, file.deletions), (None, 1));

        let binary = source().binary_file();
        assert!(binary.is_binary && binary.hunks.is_empty());
    }

    #[test]
    fn conn_server_failures_map_to_reader_facing_errors() {
        let map = |value| {
            PullRequestDiffError::from_client(&ClientError::Rpc(
                json!([{"_tag":"Fail","error":value}]),
            ))
        };
        // A bare error object decodes too.
        assert!(matches!(
            PullRequestDiffError::from_client(&ClientError::Rpc(
                json!({"_tag":"EnvironmentAuthorizationError","message":"x"})
            )),
            PullRequestDiffError::AccessDenied(_)
        ));
        assert!(matches!(
            map(
                json!({"_tag":"EnvironmentAuthorizationError","message":"No pull request access.","requiredScope":"read"})
            ),
            PullRequestDiffError::AccessDenied(_)
        ));
        assert!(matches!(
            map(
                json!({"_tag":"PullRequestOperationError","operation":"diffFileContents",
                "detail":"The pull request changed: it now compares a with b, not c with d. Reload it first."})
            ),
            PullRequestDiffError::RevisionChanged(_)
        ));
        assert!(matches!(
            map(
                json!({"_tag":"PullRequestOperationError","operation":"diffFileContents","reason":"not-found",
                "detail":"This file is not part of the change request."})
            ),
            PullRequestDiffError::FileNotFound(_)
        ));
        assert!(matches!(
            map(
                json!({"_tag":"PullRequestOperationError","operation":"diffFileContents",
                "detail":"denied","cause":{"reason":"forbidden"}})
            ),
            PullRequestDiffError::AccessDenied(_)
        ));
        assert!(matches!(
            map(
                json!({"_tag":"PullRequestOperationError","operation":"diffFileContents",
                "detail":"The diff file 'a.png' is binary."})
            ),
            PullRequestDiffError::Unreadable(_)
        ));
        assert!(matches!(
            PullRequestDiffError::from_client(&ClientError::Closed),
            PullRequestDiffError::Failed(_)
        ));
    }
}
