//! New inline review comments and review verdicts for one pull request, submitted through
//! Orbit Hub's review route (`POST /api/v1/pull-requests/{project}/{number}/review`).
//!
//! A draft is bound to the file path, side, line and the exact `(baseSha, headSha)` pair it was
//! written on, and to the one diff row the pinned diff holds for it, by the same rule review
//! threads are placed by. Drafts live in [`ReviewDrafts`], one per pull request, so they survive
//! file switches, revision reloads and failed submissions; only a submission Hub accepted
//! removes the drafts it sent.
//!
//! Before anything is written, [`PullRequestReviewClient::submit`] checks through Conn Server that
//! the pull request still compares the pinned pair, resolves the Hub project slug of the pull
//! request (a Conn Server project ID is never used as one) and sends the pinned head as `commitId`.
//! One submission per pull request may be in flight; an outcome for any other submission is
//! dropped.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use conn_state::diff_parser::DiffFile;
use conn_state::review_coordinates::{
    ReviewFileId, ReviewLinePosition, ReviewLineSelection, ReviewSide,
};
use serde_json::{Value, json};

use crate::pull_request::PullRequestDiffSource;
use crate::review_threads::{
    PinnedFile, PullRequestThreadsLoader, ReviewThreadError, ReviewThreadLayout, UnplacedReason,
};

/// The verdict a review is submitted with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReviewVerdict {
    Comment,
    RequestChanges,
    Approve,
}

impl ReviewVerdict {
    pub const ALL: [Self; 3] = [Self::Comment, Self::RequestChanges, Self::Approve];

    /// Hub's `verdict` value.
    #[must_use]
    pub const fn as_hub(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::RequestChanges => "request-changes",
            Self::Approve => "approve",
        }
    }

    /// The button label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Comment => "Comment",
            Self::RequestChanges => "Request changes",
            Self::Approve => "Approve",
        }
    }

    /// What the panel says once Hub accepted the review.
    #[must_use]
    pub const fn done(self) -> &'static str {
        match self {
            Self::Comment => "Review submitted.",
            Self::RequestChanges => "Changes requested.",
            Self::Approve => "Pull request approved.",
        }
    }
}

/// One pull request, whatever file or revision of it shows.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PullRequestKey {
    pub environment_id: String,
    pub host: String,
    pub repository: String,
    pub number: i64,
}

impl PullRequestKey {
    #[must_use]
    pub fn of(source: &PullRequestDiffSource) -> Self {
        Self {
            environment_id: source.environment_id.clone(),
            host: source.host.to_ascii_lowercase(),
            repository: source.repository.to_ascii_lowercase(),
            number: source.number,
        }
    }
}

/// Why a draft cannot be submitted as it stands. Its text is always kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DraftDetached {
    /// A reload of its file no longer shows its line, unchanged, on its side.
    LineGone,
    /// The pull request moved to another revision and the draft's file has not been checked
    /// against it yet.
    RevisionChanged,
}

impl fmt::Display for DraftDetached {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineGone => f.write_str(
                "This line is no longer in the diff. Copy the comment or discard it to submit.",
            ),
            Self::RevisionChanged => f.write_str(
                "The pull request changed since this was written. Open its file to check the line.",
            ),
        }
    }
}

/// A new inline comment not yet submitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineDraft {
    pub id: u64,
    /// GitHub's `path`: the file's review path.
    pub path: String,
    /// GitHub's `line` and `side`.
    pub position: ReviewLinePosition,
    /// The line's text when the draft was written, to recognise the line after a reload.
    pub line_text: String,
    /// The revision the draft's line belongs to.
    pub base_sha: String,
    pub head_sha: String,
    pub body: String,
    pub detached: Option<DraftDetached>,
}

impl InlineDraft {
    fn pinned_to(&self, source: &PullRequestDiffSource) -> bool {
        self.base_sha.eq_ignore_ascii_case(&source.base_sha)
            && self.head_sha.eq_ignore_ascii_case(&source.head_sha)
    }

    /// Where the draft is, as its own coordinates say.
    #[must_use]
    pub fn location(&self) -> String {
        let side = match self.position.side {
            ReviewSide::Left => "old",
            ReviewSide::Right => "new",
        };
        format!("{}:{} ({side})", self.path, self.position.line)
    }
}

/// Why no review was submitted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewSubmitError {
    /// A submission for this pull request is still in flight.
    Busy,
    /// The pull request was read without a provider account.
    NoAccount,
    /// No Orbit Hub client is available to this panel.
    Unavailable,
    /// This many drafts are detached or bound to an older revision.
    DraftsNeedAttention(usize),
    /// A draft has no text.
    EmptyComment,
    /// Requesting changes needs a summary.
    NeedsSummary,
    /// A comment review needs a summary or at least one inline comment.
    NothingToSubmit,
    /// The pull request no longer compares the pinned pair.
    RevisionChanged(String),
    AccessDenied(String),
    /// Hub has no project for this pull request.
    ProjectNotFound(String),
    /// The panel reloaded or moved to another pull request since the submission began.
    Stale,
    Failed(String),
}

impl fmt::Display for ReviewSubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("The review is still being submitted."),
            Self::NoAccount => {
                f.write_str("This pull request was read without a provider account.")
            }
            Self::Unavailable => f.write_str("Orbit is not connected, so reviews cannot be sent."),
            Self::DraftsNeedAttention(1) => {
                f.write_str("1 comment is no longer on a line of this diff. Check or discard it.")
            }
            Self::DraftsNeedAttention(n) => write!(
                f,
                "{n} comments are no longer on a line of this diff. Check or discard them."
            ),
            Self::EmptyComment => f.write_str("Write each comment first, or discard it."),
            Self::NeedsSummary => f.write_str("Say what needs to change in the summary."),
            Self::NothingToSubmit => f.write_str("Write a summary or an inline comment first."),
            Self::AccessDenied(detail) => write!(f, "Access denied. {detail}"),
            Self::RevisionChanged(detail)
            | Self::ProjectNotFound(detail)
            | Self::Failed(detail) => f.write_str(detail),
            Self::Stale => f.write_str("The diff was reloaded. Try again."),
        }
    }
}

impl From<ReviewThreadError> for ReviewSubmitError {
    fn from(error: ReviewThreadError) -> Self {
        match error {
            ReviewThreadError::AccessDenied(detail) => Self::AccessDenied(detail),
            ReviewThreadError::RevisionChanged(detail) => Self::RevisionChanged(detail),
            ReviewThreadError::NoAccount => Self::NoAccount,
            ReviewThreadError::Stale => Self::Stale,
            ReviewThreadError::Busy => Self::Busy,
            other => Self::Failed(other.to_string()),
        }
    }
}

/// A pending Hub call.
pub type ReviewHubFuture<T> = Pin<Box<dyn Future<Output = Result<T, ReviewSubmitError>>>>;

/// The Orbit Hub calls a review needs. The app implements it on `conn-orbit`'s pull request
/// client; tests substitute their own.
pub trait PullRequestReviewHub {
    /// The slug of the Hub project that owns `host`/`repository`#`number`.
    fn resolve_project(&self, host: &str, repository: &str, number: i64)
    -> ReviewHubFuture<String>;
    /// `POST /api/v1/pull-requests/{project}/{number}/review` with `payload`.
    fn submit_review(&self, project: &str, number: i64, payload: Value) -> ReviewHubFuture<()>;
}

/// One inline comment of a submission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewComment {
    pub draft_id: u64,
    pub path: String,
    pub position: ReviewLinePosition,
    pub body: String,
}

/// A review on its way to Hub, bound to the drafts state that started it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewSubmission {
    pub key: PullRequestKey,
    id: u64,
    pub verdict: ReviewVerdict,
    pub body: String,
    pub base_sha: String,
    pub head_sha: String,
    pub comments: Vec<ReviewComment>,
}

impl ReviewSubmission {
    /// Hub's review body: the pinned head as `commitId`, and each comment's path, line and side.
    #[must_use]
    pub fn payload(&self) -> Value {
        let comments: Vec<Value> = self
            .comments
            .iter()
            .map(|comment| {
                json!({
                    "path": comment.path,
                    "body": comment.body,
                    "line": comment.position.line,
                    "side": comment.position.side.as_github(),
                })
            })
            .collect();
        json!({
            "verdict": self.verdict.as_hub(),
            "body": self.body,
            "commitId": self.head_sha,
            "comments": comments,
        })
    }
}

/// What became of a [`ReviewSubmission`].
#[derive(Clone, Debug, PartialEq)]
pub enum ReviewSubmitOutcome {
    /// Nothing was written, or Hub refused it.
    Refused(ReviewSubmitError),
    /// Hub accepted the review; `refreshed` is the threads reload that followed, when a file
    /// with lines was on show.
    Submitted {
        refreshed: Option<Result<ReviewThreadLayout, ReviewThreadError>>,
    },
}

/// Submits reviews through a [`PullRequestReviewHub`].
#[derive(Clone)]
pub struct PullRequestReviewClient(Rc<dyn PullRequestReviewHub>);

impl fmt::Debug for PullRequestReviewClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PullRequestReviewClient")
    }
}

impl PullRequestReviewClient {
    pub fn new(hub: impl PullRequestReviewHub + 'static) -> Self {
        Self(Rc::new(hub))
    }

    /// Checks the pinned revision, resolves the Hub project, sends the review and reloads the
    /// shown file's threads.
    ///
    /// Nothing is sent unless `submission` is pinned to `source`'s revision and Conn Server says the
    /// pull request still compares that pair.
    pub async fn submit(
        &self,
        threads: &PullRequestThreadsLoader,
        source: &PullRequestDiffSource,
        file: Option<&DiffFile>,
        submission: &ReviewSubmission,
    ) -> ReviewSubmitOutcome {
        if submission.key != PullRequestKey::of(source)
            || !submission.base_sha.eq_ignore_ascii_case(&source.base_sha)
            || !submission.head_sha.eq_ignore_ascii_case(&source.head_sha)
        {
            return ReviewSubmitOutcome::Refused(ReviewSubmitError::Stale);
        }
        if let Err(error) = threads.ensure_revision(source).await {
            return ReviewSubmitOutcome::Refused(error.into());
        }
        let project = match self
            .0
            .resolve_project(&source.host, &source.repository, source.number)
            .await
        {
            Ok(project) if !project.trim().is_empty() => project,
            Ok(_) => {
                return ReviewSubmitOutcome::Refused(ReviewSubmitError::ProjectNotFound(
                    "Orbit has no project for this pull request.".to_owned(),
                ));
            }
            Err(error) => return ReviewSubmitOutcome::Refused(error),
        };
        if let Err(error) = self
            .0
            .submit_review(&project, source.number, submission.payload())
            .await
        {
            return ReviewSubmitOutcome::Refused(error);
        }
        let refreshed = match file {
            Some(file) if !file.is_binary => Some(threads.load(source, file).await),
            _ => None,
        };
        ReviewSubmitOutcome::Submitted { refreshed }
    }
}

/// Where a draft sits in the pinned diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DraftAnchor {
    pub hunk: usize,
    pub row: usize,
    pub id: u64,
}

/// The pending review of one pull request: inline drafts, the summary, and the submission in
/// flight.
#[derive(Debug)]
pub struct ReviewDrafts {
    key: PullRequestKey,
    drafts: Vec<InlineDraft>,
    next_draft: u64,
    summary: String,
    in_flight: Option<(u64, ReviewVerdict)>,
    next_submission: u64,
    error: Option<ReviewSubmitError>,
    submitted: Option<ReviewVerdict>,
}

impl ReviewDrafts {
    #[must_use]
    pub fn new(key: PullRequestKey) -> Self {
        Self {
            key,
            drafts: Vec::new(),
            next_draft: 1,
            summary: String::new(),
            in_flight: None,
            next_submission: 1,
            error: None,
            submitted: None,
        }
    }

    #[must_use]
    pub fn key(&self) -> &PullRequestKey {
        &self.key
    }

    #[must_use]
    pub fn drafts(&self) -> &[InlineDraft] {
        &self.drafts
    }

    #[must_use]
    pub fn draft(&self, id: u64) -> Option<&InlineDraft> {
        self.drafts.iter().find(|draft| draft.id == id)
    }

    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    pub fn set_summary(&mut self, text: String) {
        self.summary = text;
    }

    /// The refusal of the last submission, until the next one starts.
    #[must_use]
    pub fn error(&self) -> Option<&ReviewSubmitError> {
        self.error.as_ref()
    }

    /// The verdict of the last submission Hub accepted, until the next one starts.
    #[must_use]
    pub fn submitted(&self) -> Option<ReviewVerdict> {
        self.submitted
    }

    /// The verdict of the submission in flight.
    #[must_use]
    pub fn in_flight(&self) -> Option<ReviewVerdict> {
        self.in_flight.map(|(_, verdict)| verdict)
    }

    /// Starts a draft on row `row` of hunk `hunk` of `source`'s loaded `file`, on `side`.
    /// A draft already on that line comes back instead of a second one.
    ///
    /// # Errors
    ///
    /// Refuses a row that is not exactly one line of the pinned diff on that side, as review
    /// threads are refused, and a source of another pull request.
    pub fn add(
        &mut self,
        source: &PullRequestDiffSource,
        file: &DiffFile,
        hunk: usize,
        row: usize,
        side: ReviewSide,
    ) -> Result<u64, UnplacedReason> {
        if PullRequestKey::of(source) != self.key {
            return Err(UnplacedReason::LineNotInDiff);
        }
        let path = ReviewFileId::of(file)
            .review_path()
            .map(str::to_owned)
            .ok_or(UnplacedReason::NoLine)?;
        let line = file
            .hunks
            .get(hunk)
            .and_then(|h| h.lines.get(row))
            .ok_or(UnplacedReason::LineNotInDiff)?;
        let position = ReviewLineSelection::of(line, Some(side))
            .position()
            .map_err(UnplacedReason::Refused)?;
        let anchor = PinnedFile::new(source, file).locate(position)?;
        if (anchor.hunk, anchor.row) != (hunk, row) {
            return Err(UnplacedReason::Ambiguous);
        }
        if let Some(existing) = self.drafts.iter().find(|draft| {
            draft.detached.is_none()
                && draft.path == path
                && draft.position == position
                && draft.pinned_to(source)
        }) {
            return Ok(existing.id);
        }
        let id = self.next_draft;
        self.next_draft += 1;
        self.drafts.push(InlineDraft {
            id,
            path,
            position,
            line_text: line.text.clone(),
            base_sha: source.base_sha.clone(),
            head_sha: source.head_sha.clone(),
            body: String::new(),
            detached: None,
        });
        Ok(id)
    }

    /// Replaces a draft's text. Returns `false` for an unknown draft.
    pub fn set_body(&mut self, id: u64, text: String) -> bool {
        match self.drafts.iter_mut().find(|draft| draft.id == id) {
            Some(draft) => {
                draft.body = text;
                true
            }
            None => false,
        }
    }

    /// Drops a draft. Returns `false` for an unknown draft.
    pub fn discard(&mut self, id: u64) -> bool {
        let before = self.drafts.len();
        self.drafts.retain(|draft| draft.id != id);
        self.drafts.len() != before
    }

    /// Checks every draft against `source` after its `file` (re)loaded.
    ///
    /// A draft on this file keeps its place when its row is still the one line on its side. A
    /// draft from an older revision moves to this one only when the same line number on the
    /// same side still holds the same text; otherwise it is marked [`DraftDetached::LineGone`].
    /// Drafts on other files of an older revision wait as [`DraftDetached::RevisionChanged`]
    /// until their file is opened. No draft is ever dropped.
    pub fn revalidate(&mut self, source: &PullRequestDiffSource, file: &DiffFile) {
        if PullRequestKey::of(source) != self.key {
            return;
        }
        let path = ReviewFileId::of(file).review_path().map(str::to_owned);
        let pinned = PinnedFile::new(source, file);
        for draft in &mut self.drafts {
            if path.as_deref() == Some(draft.path.as_str()) {
                let found = pinned.locate(draft.position).ok().and_then(|anchor| {
                    pinned
                        .file()?
                        .hunks
                        .get(anchor.hunk)
                        .and_then(|hunk| hunk.lines.get(anchor.row))
                });
                let same = found
                    .is_some_and(|line| draft.pinned_to(source) || line.text == draft.line_text);
                if same {
                    draft.base_sha.clone_from(&source.base_sha);
                    draft.head_sha.clone_from(&source.head_sha);
                    draft.detached = None;
                } else {
                    draft.detached = Some(DraftDetached::LineGone);
                }
            } else if !draft.pinned_to(source) && draft.detached.is_none() {
                draft.detached = Some(DraftDetached::RevisionChanged);
            }
        }
    }

    /// The drafts shown on rows of `source`'s loaded `file`.
    #[must_use]
    pub fn anchored(&self, source: &PullRequestDiffSource, file: &DiffFile) -> Vec<DraftAnchor> {
        let path = ReviewFileId::of(file).review_path().map(str::to_owned);
        let mut shown = self
            .drafts
            .iter()
            .filter(|draft| {
                draft.detached.is_none()
                    && draft.pinned_to(source)
                    && path.as_deref() == Some(draft.path.as_str())
            })
            .peekable();
        if shown.peek().is_none() {
            return Vec::new();
        }
        let pinned = PinnedFile::new(source, file);
        shown
            .filter_map(|draft| {
                pinned
                    .locate(draft.position)
                    .ok()
                    .map(|anchor| DraftAnchor {
                        hunk: anchor.hunk,
                        row: anchor.row,
                        id: draft.id,
                    })
            })
            .collect()
    }

    /// Drafts that cannot be submitted against `source` as they stand.
    #[must_use]
    pub fn needing_attention(&self, source: &PullRequestDiffSource) -> Vec<&InlineDraft> {
        self.drafts
            .iter()
            .filter(|draft| draft.detached.is_some() || !draft.pinned_to(source))
            .collect()
    }

    /// Starts a submission of every draft and the summary with `verdict`, pinned to `source`.
    ///
    /// # Errors
    ///
    /// Refuses while another submission is in flight, without a provider account, while any
    /// draft is detached or bound to another revision or has no text, a request for changes
    /// without a summary, and a comment review with nothing in it. The refusal is kept for
    /// [`Self::error`], except [`ReviewSubmitError::Busy`], which leaves the running one alone.
    pub fn begin_submit(
        &mut self,
        source: &PullRequestDiffSource,
        verdict: ReviewVerdict,
    ) -> Result<ReviewSubmission, ReviewSubmitError> {
        if self.in_flight.is_some() {
            return Err(ReviewSubmitError::Busy);
        }
        let checked = self.check_submit(source, verdict);
        if let Err(error) = checked {
            self.error = Some(error.clone());
            self.submitted = None;
            return Err(error);
        }
        let id = self.next_submission;
        self.next_submission += 1;
        self.in_flight = Some((id, verdict));
        self.error = None;
        self.submitted = None;
        Ok(ReviewSubmission {
            key: self.key.clone(),
            id,
            verdict,
            body: self.summary.trim().to_owned(),
            base_sha: source.base_sha.clone(),
            head_sha: source.head_sha.clone(),
            comments: self
                .drafts
                .iter()
                .map(|draft| ReviewComment {
                    draft_id: draft.id,
                    path: draft.path.clone(),
                    position: draft.position,
                    body: draft.body.trim().to_owned(),
                })
                .collect(),
        })
    }

    fn check_submit(
        &self,
        source: &PullRequestDiffSource,
        verdict: ReviewVerdict,
    ) -> Result<(), ReviewSubmitError> {
        if PullRequestKey::of(source) != self.key {
            return Err(ReviewSubmitError::Stale);
        }
        if source
            .expected_account_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            return Err(ReviewSubmitError::NoAccount);
        }
        let attention = self.needing_attention(source).len();
        if attention > 0 {
            return Err(ReviewSubmitError::DraftsNeedAttention(attention));
        }
        if self.drafts.iter().any(|draft| draft.body.trim().is_empty()) {
            return Err(ReviewSubmitError::EmptyComment);
        }
        let summary = self.summary.trim();
        match verdict {
            ReviewVerdict::RequestChanges if summary.is_empty() => {
                Err(ReviewSubmitError::NeedsSummary)
            }
            ReviewVerdict::Comment if summary.is_empty() && self.drafts.is_empty() => {
                Err(ReviewSubmitError::NothingToSubmit)
            }
            _ => Ok(()),
        }
    }

    /// Records a submission that never started, such as one with no Hub client or no loaded
    /// file. Returns `false` when it is not the one in flight.
    pub fn abandon(&mut self, submission: &ReviewSubmission, error: ReviewSubmitError) -> bool {
        self.finish(submission, ReviewSubmitOutcome::Refused(error))
    }

    /// Applies a submission's outcome. Returns `false`, changing nothing, unless it is the
    /// submission in flight.
    ///
    /// A refusal keeps every draft and the summary and records why. An accepted review removes
    /// exactly the drafts it sent, and the summary when it is unchanged.
    pub fn finish(&mut self, submission: &ReviewSubmission, outcome: ReviewSubmitOutcome) -> bool {
        if submission.key != self.key || self.in_flight.map(|(id, _)| id) != Some(submission.id) {
            return false;
        }
        self.in_flight = None;
        match outcome {
            ReviewSubmitOutcome::Refused(error) => self.error = Some(error),
            ReviewSubmitOutcome::Submitted { .. } => {
                self.drafts.retain(|draft| {
                    !submission
                        .comments
                        .iter()
                        .any(|sent| sent.draft_id == draft.id)
                });
                if self.summary.trim() == submission.body {
                    self.summary.clear();
                }
                self.submitted = Some(submission.verdict);
            }
        }
        true
    }
}

#[cfg(test)]
#[path = "review_submit_tests.rs"]
pub(crate) mod tests;
