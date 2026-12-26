//! Inline pull request review threads, bound to the pinned revision a [`PullRequestDiffSource`]
//! shows.
//!
//! Conn Server's `pullRequests.activity`, `pullRequests.threadComments`, `pullRequests.replyToThread`
//! and `pullRequests.setThreadResolution` carry no `(baseSha, headSha)` pair, unlike the diff
//! read. So every load and every write here is fenced by `pullRequests.detail`: the pull request
//! must still compare the pinned pair before a write is sent and after a load returns, or the
//! result is refused as [`ReviewThreadError::RevisionChanged`]. A generation counter in
//! [`ReviewThreadsState`] drops results that arrive after a reload or a rebind.
//!
//! A thread is placed on a row only when it is current (`isOutdated == false`), has a line, its
//! path is the file's review path, exactly one row of the pinned diff holds that line on its side,
//! and [`map_review_coordinates`] maps that row back to the same `line`/`side`. Every other
//! thread is listed as [`UnplacedThread`] with its reason; no position is ever guessed.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use conn_client::Connection;
use conn_contract::{
    PullRequestActivity, PullRequestDiffSide, PullRequestRef, PullRequestReviewThread,
    PullRequestThreadComment, PullRequestThreadCommentsInput, PullRequestThreadCommentsResult,
    PullRequestThreadReplyInput, PullRequestThreadResolutionInput, ReviewDiffChangeType,
};
use conn_state::diff_parser::DiffFile;
use conn_state::review_coordinates::{
    ReviewCoordinateRefusal, ReviewCoordinateRequest, ReviewFileId, ReviewLinePosition,
    ReviewLineSelection, ReviewPatch, ReviewRevision, ReviewSide, map_review_coordinates,
};

use crate::pull_request::{PullRequestDiffError, PullRequestDiffSource};

/// Why a thread load or change did not happen, as the panel tells the reader.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReviewThreadError {
    /// The connection or provider account may not read or change this pull request, such as a
    /// missing `source-control:write` scope.
    AccessDenied(String),
    /// The pull request no longer compares the pinned revision; the diff must be reloaded.
    RevisionChanged(String),
    /// The panel reloaded or moved to another comparison since the action began.
    Stale,
    /// The provider does not let this account resolve or reopen the thread.
    NotPermitted,
    /// The pull request was read without a provider account, so nothing may be written to it.
    NoAccount,
    /// No thread with this ID is loaded for the current file.
    UnknownThread,
    /// The thread has no further comment page.
    NoMoreComments,
    /// A reply needs text.
    EmptyReply,
    /// Another change to this thread is still in flight.
    Busy,
    Failed(String),
}

impl fmt::Display for ReviewThreadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AccessDenied(detail) => write!(f, "Access denied. {detail}"),
            Self::RevisionChanged(detail) | Self::Failed(detail) => f.write_str(detail),
            Self::Stale => f.write_str("The diff was reloaded. Try again."),
            Self::NotPermitted => f.write_str("You cannot resolve this thread."),
            Self::NoAccount => {
                f.write_str("This pull request was read without a provider account.")
            }
            Self::UnknownThread => f.write_str("This thread is no longer loaded."),
            Self::NoMoreComments => f.write_str("All comments are loaded."),
            Self::EmptyReply => f.write_str("Write a reply first."),
            Self::Busy => f.write_str("This thread is still being updated."),
        }
    }
}

impl ReviewThreadError {
    /// Maps a Conn Server failure or transport error the same way the diff read does.
    #[must_use]
    pub fn from_client(error: &conn_client::ClientError) -> Self {
        match PullRequestDiffError::from_client(error) {
            PullRequestDiffError::AccessDenied(detail) => Self::AccessDenied(detail),
            PullRequestDiffError::RevisionChanged(detail) => Self::RevisionChanged(detail),
            PullRequestDiffError::FileNotFound(detail)
            | PullRequestDiffError::Unreadable(detail)
            | PullRequestDiffError::Failed(detail) => Self::Failed(detail),
        }
    }
}

/// A pending Conn Server call.
pub type ReviewThreadFuture<T> = Pin<Box<dyn Future<Output = Result<T, ReviewThreadError>>>>;

/// The revision the pull request compares now, from `pullRequests.detail`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurrentRevision {
    pub base_sha: Option<String>,
    pub head_sha: Option<String>,
}

/// The Conn Server calls review threads need. [`PullRequestThreadsLoader::conn_server`] uses the
/// authorized environment connection; tests substitute their own.
pub trait PullRequestThreadsConnServer {
    fn revision(&self, input: PullRequestRef) -> ReviewThreadFuture<CurrentRevision>;
    fn activity(&self, input: PullRequestRef) -> ReviewThreadFuture<PullRequestActivity>;
    fn thread_comments(
        &self,
        input: PullRequestThreadCommentsInput,
    ) -> ReviewThreadFuture<PullRequestThreadCommentsResult>;
    fn reply_to_thread(&self, input: PullRequestThreadReplyInput) -> ReviewThreadFuture<()>;
    fn set_thread_resolution(
        &self,
        input: PullRequestThreadResolutionInput,
    ) -> ReviewThreadFuture<()>;
}

struct ConnServerThreads(Connection);

fn map<T>(result: Result<T, conn_client::ClientError>) -> Result<T, ReviewThreadError> {
    result.map_err(|error| ReviewThreadError::from_client(&error))
}

impl PullRequestThreadsConnServer for ConnServerThreads {
    fn revision(&self, input: PullRequestRef) -> ReviewThreadFuture<CurrentRevision> {
        let connection = self.0.clone();
        Box::pin(async move {
            let detail = map(connection.pull_request_detail(input).await)?;
            Ok(CurrentRevision {
                base_sha: detail.base_sha,
                head_sha: detail.head_sha,
            })
        })
    }

    fn activity(&self, input: PullRequestRef) -> ReviewThreadFuture<PullRequestActivity> {
        let connection = self.0.clone();
        Box::pin(async move { map(connection.pull_request_activity(input).await) })
    }

    fn thread_comments(
        &self,
        input: PullRequestThreadCommentsInput,
    ) -> ReviewThreadFuture<PullRequestThreadCommentsResult> {
        let connection = self.0.clone();
        Box::pin(async move { map(connection.pull_request_thread_comments(input).await) })
    }

    fn reply_to_thread(&self, input: PullRequestThreadReplyInput) -> ReviewThreadFuture<()> {
        let connection = self.0.clone();
        Box::pin(async move { map(connection.pull_request_reply_to_thread(input).await) })
    }

    fn set_thread_resolution(
        &self,
        input: PullRequestThreadResolutionInput,
    ) -> ReviewThreadFuture<()> {
        let connection = self.0.clone();
        Box::pin(async move { map(connection.pull_request_set_thread_resolution(input).await) })
    }
}

/// Loads and changes the review threads of one pinned pull request file.
#[derive(Clone)]
pub struct PullRequestThreadsLoader(Rc<dyn PullRequestThreadsConnServer>);

impl fmt::Debug for PullRequestThreadsLoader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PullRequestThreadsLoader")
    }
}

impl PullRequestThreadsLoader {
    /// Reads and writes through the authorized environment's Conn Server connection.
    #[must_use]
    pub fn conn_server(connection: Connection) -> Self {
        Self(Rc::new(ConnServerThreads(connection)))
    }

    /// Any other implementation, such as a test double.
    pub fn new(conn_server: impl PullRequestThreadsConnServer + 'static) -> Self {
        Self(Rc::new(conn_server))
    }

    /// Fails unless the pull request still compares the pinned pair.
    pub(crate) async fn ensure_revision(
        &self,
        source: &PullRequestDiffSource,
    ) -> Result<(), ReviewThreadError> {
        let now = self.0.revision(pr_ref(source)).await?;
        let same = |pinned: &str, now: Option<&String>| {
            now.is_some_and(|sha| sha.eq_ignore_ascii_case(pinned))
        };
        if same(&source.base_sha, now.base_sha.as_ref())
            && same(&source.head_sha, now.head_sha.as_ref())
        {
            Ok(())
        } else {
            Err(ReviewThreadError::RevisionChanged(
                "The pull request changed since this diff was loaded. Reload it first.".to_owned(),
            ))
        }
    }

    /// Loads `file`'s review threads and places them on the pinned diff.
    ///
    /// The revision is checked before and after `pullRequests.activity`, so threads read while
    /// the head moved are refused rather than placed on the wrong lines.
    ///
    /// # Errors
    ///
    /// Returns the Conn Server failure, or [`ReviewThreadError::RevisionChanged`] when the pull
    /// request does not compare the pinned pair on either side of the read.
    pub async fn load(
        &self,
        source: &PullRequestDiffSource,
        file: &DiffFile,
    ) -> Result<ReviewThreadLayout, ReviewThreadError> {
        self.ensure_revision(source).await?;
        let activity = self.0.activity(pr_ref(source)).await?;
        self.ensure_revision(source).await?;
        Ok(place_threads(
            source,
            file,
            &activity.review_threads,
            activity.review_threads_truncated.unwrap_or(false),
        ))
    }

    /// Reads the next page of a thread's comments, fenced like [`Self::load`].
    ///
    /// # Errors
    ///
    /// Returns the Conn Server failure or [`ReviewThreadError::RevisionChanged`].
    pub async fn comments_page(
        &self,
        source: &PullRequestDiffSource,
        request: &CommentsPageRequest,
    ) -> Result<PullRequestThreadCommentsResult, ReviewThreadError> {
        self.ensure_revision(source).await?;
        let page = self
            .0
            .thread_comments(PullRequestThreadCommentsInput {
                project_id: source.project_id.clone(),
                host: Some(source.host.clone()),
                expected_account_id: source.expected_account_id.clone(),
                allow_stale: Some(false),
                repository: source.repository.clone(),
                number: source.number,
                thread_id: request.thread_id.clone(),
                cursor: request.cursor.clone(),
            })
            .await?;
        self.ensure_revision(source).await?;
        Ok(page)
    }

    /// Sends a reply or resolution change, then reloads the file's threads.
    ///
    /// Nothing is sent unless the pull request still compares the pinned pair. Once the write
    /// went out, the outcome is [`MutationOutcome::Applied`] even if the reload fails, so the
    /// caller never sends the same reply twice.
    pub async fn mutate(
        &self,
        source: &PullRequestDiffSource,
        file: &DiffFile,
        request: &MutationRequest,
    ) -> MutationOutcome {
        if let Err(error) = self.ensure_revision(source).await {
            return MutationOutcome::Refused(error);
        }
        let Some(account) = source.expected_account_id.clone() else {
            return MutationOutcome::Refused(ReviewThreadError::NoAccount);
        };
        let sent = match &request.action {
            MutationAction::Reply { body } => {
                self.0
                    .reply_to_thread(PullRequestThreadReplyInput {
                        project_id: source.project_id.clone(),
                        host: Some(source.host.clone()),
                        expected_account_id: Some(account),
                        allow_stale: Some(false),
                        repository: source.repository.clone(),
                        number: source.number,
                        thread_id: request.thread_id.clone(),
                        body: body.clone(),
                    })
                    .await
            }
            MutationAction::SetResolved { resolved } => {
                self.0
                    .set_thread_resolution(PullRequestThreadResolutionInput {
                        project_id: source.project_id.clone(),
                        host: Some(source.host.clone()),
                        expected_account_id: Some(account),
                        allow_stale: Some(false),
                        repository: source.repository.clone(),
                        number: source.number,
                        thread_id: request.thread_id.clone(),
                        resolved: *resolved,
                    })
                    .await
            }
        };
        match sent {
            Err(error) => MutationOutcome::Refused(error),
            Ok(()) => MutationOutcome::Applied {
                refreshed: self.load(source, file).await,
            },
        }
    }
}

fn pr_ref(source: &PullRequestDiffSource) -> PullRequestRef {
    PullRequestRef {
        project_id: source.project_id.clone(),
        host: Some(source.host.clone()),
        expected_account_id: source.expected_account_id.clone(),
        allow_stale: Some(false),
        repository: source.repository.clone(),
        number: source.number,
    }
}

/// Where a placed thread sits in the pinned diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadAnchor {
    /// Index into [`DiffFile::hunks`].
    pub hunk: usize,
    /// Index into that hunk's lines.
    pub row: usize,
    /// GitHub's `line` and `side`, as [`map_review_coordinates`] confirmed them.
    pub position: ReviewLinePosition,
}

/// A thread shown inline on its row.
#[derive(Clone, Debug, PartialEq)]
pub struct PlacedThread {
    pub thread: PullRequestReviewThread,
    pub anchor: ThreadAnchor,
}

/// Why a thread of this file is not shown on a row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnplacedReason {
    /// The provider marked the thread outdated: its line belongs to an older revision.
    Outdated,
    /// The thread names no line, such as a file-level or range-only thread.
    NoLine,
    /// The pinned diff does not show this line on the thread's side.
    LineNotInDiff,
    /// The thread names the base path of a renamed file, so its line cannot be told apart.
    RenamedFile,
    /// More than one row holds the line.
    Ambiguous,
    /// The coordinate mapper refused the row, such as for a binary or approximate file.
    Refused(ReviewCoordinateRefusal),
}

impl fmt::Display for UnplacedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Outdated => f.write_str("Outdated: this comment is on an earlier revision."),
            Self::NoLine => f.write_str("This comment is not on a single line."),
            Self::LineNotInDiff => f.write_str("This line is not shown in the diff."),
            Self::RenamedFile => f.write_str("This comment is on the file's previous path."),
            Self::Ambiguous => f.write_str("This line appears more than once in the diff."),
            Self::Refused(refusal) => fmt::Display::fmt(refusal, f),
        }
    }
}

/// A thread of this file listed apart from the rows.
#[derive(Clone, Debug, PartialEq)]
pub struct UnplacedThread {
    pub thread: PullRequestReviewThread,
    pub reason: UnplacedReason,
}

/// The review threads of one pinned file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReviewThreadLayout {
    pub placed: Vec<PlacedThread>,
    pub unplaced: Vec<UnplacedThread>,
    /// Conn Server returned only some of the pull request's threads.
    pub truncated: bool,
}

impl ReviewThreadLayout {
    /// Threads anchored on `(hunk, row)`, in provider order.
    pub fn at(&self, hunk: usize, row: usize) -> impl Iterator<Item = &PlacedThread> {
        self.placed
            .iter()
            .filter(move |placed| placed.anchor.hunk == hunk && placed.anchor.row == row)
    }

    /// Every thread of the file, placed or not.
    pub fn threads(&self) -> impl Iterator<Item = &PullRequestReviewThread> {
        self.placed
            .iter()
            .map(|placed| &placed.thread)
            .chain(self.unplaced.iter().map(|unplaced| &unplaced.thread))
    }

    pub fn thread(&self, id: &str) -> Option<&PullRequestReviewThread> {
        self.threads().find(|thread| thread.id == id)
    }

    fn thread_mut(&mut self, id: &str) -> Option<&mut PullRequestReviewThread> {
        self.placed
            .iter_mut()
            .map(|placed| &mut placed.thread)
            .chain(
                self.unplaced
                    .iter_mut()
                    .map(|unplaced| &mut unplaced.thread),
            )
            .find(|thread| thread.id == id)
    }
}

/// Places the threads that belong to `file` on the pinned diff of `source`.
///
/// Threads on other files are left out. Threads of this file that cannot be placed exactly are
/// listed with their reason.
#[must_use]
pub fn place_threads(
    source: &PullRequestDiffSource,
    file: &DiffFile,
    threads: &[PullRequestReviewThread],
    truncated: bool,
) -> ReviewThreadLayout {
    let file_id = ReviewFileId::of(file);
    let review_path = file_id.review_path().map(str::to_owned);
    let renamed = matches!(
        source.change_type,
        ReviewDiffChangeType::RenamePure | ReviewDiffChangeType::RenameChanged
    );
    let patch = ReviewPatch {
        revision: ReviewRevision::new(&source.base_sha, &source.head_sha),
        truncated: false,
        omitted_file_stats: Vec::new(),
        approximate: false,
        files: vec![file.clone()],
    };
    let mut layout = ReviewThreadLayout {
        truncated,
        ..ReviewThreadLayout::default()
    };
    for thread in threads {
        let unplaced = |reason| UnplacedThread {
            thread: thread.clone(),
            reason,
        };
        if review_path.as_deref() != Some(thread.path.as_str()) {
            // A thread on the old path of a rename belongs here, but its lines cannot be read.
            if renamed && file.old_path.as_deref() == Some(thread.path.as_str()) {
                layout.unplaced.push(unplaced(UnplacedReason::RenamedFile));
            }
            continue;
        }
        match anchor(&patch, &file_id, file, thread) {
            Ok(anchor) => layout.placed.push(PlacedThread {
                thread: thread.clone(),
                anchor,
            }),
            Err(reason) => layout.unplaced.push(unplaced(reason)),
        }
    }
    layout
}

fn anchor(
    patch: &ReviewPatch,
    file_id: &ReviewFileId,
    file: &DiffFile,
    thread: &PullRequestReviewThread,
) -> Result<ThreadAnchor, UnplacedReason> {
    if thread.is_outdated {
        return Err(UnplacedReason::Outdated);
    }
    let line = thread
        .line
        .and_then(|line| u32::try_from(line).ok())
        .filter(|line| *line > 0)
        .ok_or(UnplacedReason::NoLine)?;
    let side = match thread.side {
        PullRequestDiffSide::Left => ReviewSide::Left,
        PullRequestDiffSide::Right => ReviewSide::Right,
    };
    anchor_position(patch, file_id, file, ReviewLinePosition { line, side })
}

/// One pinned file, ready to locate review lines on it many times over.
pub(crate) struct PinnedFile {
    patch: ReviewPatch,
    file_id: ReviewFileId,
}

impl PinnedFile {
    pub(crate) fn new(source: &PullRequestDiffSource, file: &DiffFile) -> Self {
        Self {
            patch: ReviewPatch {
                revision: ReviewRevision::new(&source.base_sha, &source.head_sha),
                truncated: false,
                omitted_file_stats: Vec::new(),
                approximate: false,
                files: vec![file.clone()],
            },
            file_id: ReviewFileId::of(file),
        }
    }

    /// The one row that holds `position`, confirmed by [`map_review_coordinates`]. Threads and
    /// new inline drafts share this rule: exactly one row, mapped back to the same
    /// `line`/`side`.
    pub(crate) fn locate(
        &self,
        position: ReviewLinePosition,
    ) -> Result<ThreadAnchor, UnplacedReason> {
        let file = self
            .patch
            .files
            .first()
            .ok_or(UnplacedReason::LineNotInDiff)?;
        anchor_position(&self.patch, &self.file_id, file, position)
    }

    pub(crate) fn file(&self) -> Option<&DiffFile> {
        self.patch.files.first()
    }
}

fn anchor_position(
    patch: &ReviewPatch,
    file_id: &ReviewFileId,
    file: &DiffFile,
    position: ReviewLinePosition,
) -> Result<ThreadAnchor, UnplacedReason> {
    let ReviewLinePosition { line, side } = position;
    let mut rows = file.hunks.iter().enumerate().flat_map(|(h, hunk)| {
        hunk.lines
            .iter()
            .enumerate()
            .filter(move |(_, row)| match side {
                ReviewSide::Left => row.old_line == Some(line),
                ReviewSide::Right => row.new_line == Some(line),
            })
            .map(move |(r, row)| (h, r, row))
    });
    let (hunk, row, diff_line) = rows.next().ok_or(UnplacedReason::LineNotInDiff)?;
    if rows.next().is_some() {
        return Err(UnplacedReason::Ambiguous);
    }
    let coordinates = map_review_coordinates(
        patch,
        &ReviewCoordinateRequest {
            revision: patch.revision.clone(),
            file: file_id.clone(),
            start: None,
            end: ReviewLineSelection::of(diff_line, Some(side)),
        },
    )
    .map_err(UnplacedReason::Refused)?;
    if coordinates.end != position || coordinates.start.is_some() {
        return Err(UnplacedReason::LineNotInDiff);
    }
    Ok(ThreadAnchor {
        hunk,
        row,
        position,
    })
}

/// The generation an async action began in. Its result is applied only if the state is still
/// in that generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadsTicket {
    generation: u64,
}

/// A request for one more page of a thread's comments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommentsPageRequest {
    pub ticket: ThreadsTicket,
    pub thread_id: String,
    pub cursor: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MutationAction {
    Reply { body: String },
    SetResolved { resolved: bool },
}

/// A reply or resolution change, bound to the generation it was made in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MutationRequest {
    pub ticket: ThreadsTicket,
    pub thread_id: String,
    pub action: MutationAction,
}

/// What became of a [`MutationRequest`].
#[derive(Clone, Debug, PartialEq)]
pub enum MutationOutcome {
    /// Nothing was written.
    Refused(ReviewThreadError),
    /// The write went out; `refreshed` is the reload that followed it.
    Applied {
        refreshed: Result<ReviewThreadLayout, ReviewThreadError>,
    },
}

/// The load state of a file's threads.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum ThreadsLoad {
    #[default]
    Idle,
    Loading,
    Loaded(ReviewThreadLayout),
    Failed(ReviewThreadError),
}

/// Review threads of the pinned file the panel shows, with reply drafts and in-flight changes.
///
/// The view owns one per [`PullRequestDiffSource`]. Every async action takes a ticket from it
/// and hands its result back with that ticket; a result from an older generation is dropped.
#[derive(Debug)]
pub struct ReviewThreadsState {
    source: PullRequestDiffSource,
    generation: u64,
    load: ThreadsLoad,
    drafts: HashMap<String, String>,
    pending: HashMap<String, MutationAction>,
    errors: HashMap<String, ReviewThreadError>,
}

impl ReviewThreadsState {
    #[must_use]
    pub fn new(source: PullRequestDiffSource) -> Self {
        Self {
            source,
            generation: 0,
            load: ThreadsLoad::Idle,
            drafts: HashMap::new(),
            pending: HashMap::new(),
            errors: HashMap::new(),
        }
    }

    #[must_use]
    pub fn source(&self) -> &PullRequestDiffSource {
        &self.source
    }

    #[must_use]
    pub fn load_state(&self) -> &ThreadsLoad {
        &self.load
    }

    #[must_use]
    pub fn layout(&self) -> Option<&ReviewThreadLayout> {
        match &self.load {
            ThreadsLoad::Loaded(layout) => Some(layout),
            _ => None,
        }
    }

    /// Binds the state to another comparison. Results of the old one are dropped; drafts stay
    /// only when the pull request file is the same and only the revision moved.
    pub fn rebind(&mut self, source: PullRequestDiffSource) {
        let same_file = self.source.environment_id == source.environment_id
            && self.source.repository == source.repository
            && self.source.number == source.number
            && self.source.new_path == source.new_path
            && self.source.old_path == source.old_path;
        if !same_file {
            self.drafts.clear();
        }
        self.source = source;
        self.generation += 1;
        self.load = ThreadsLoad::Idle;
        self.pending.clear();
        self.errors.clear();
    }

    /// Starts a (re)load. Every earlier action becomes stale.
    pub fn begin_load(&mut self) -> ThreadsTicket {
        self.generation += 1;
        self.pending.clear();
        self.load = ThreadsLoad::Loading;
        ThreadsTicket {
            generation: self.generation,
        }
    }

    /// The current generation, for a refresh that follows a write made outside this state (a
    /// submitted review). Its result is applied with [`Self::finish_load`].
    #[must_use]
    pub fn ticket(&self) -> ThreadsTicket {
        ThreadsTicket {
            generation: self.generation,
        }
    }

    /// Applies a load result. Returns `false` for a stale one, which is dropped.
    pub fn finish_load(
        &mut self,
        ticket: ThreadsTicket,
        result: Result<ReviewThreadLayout, ReviewThreadError>,
    ) -> bool {
        if ticket.generation != self.generation {
            return false;
        }
        self.load = match result {
            Ok(layout) => ThreadsLoad::Loaded(layout),
            Err(error) => ThreadsLoad::Failed(error),
        };
        true
    }

    #[must_use]
    pub fn draft(&self, thread_id: &str) -> &str {
        self.drafts.get(thread_id).map_or("", String::as_str)
    }

    pub fn set_draft(&mut self, thread_id: &str, text: String) {
        if text.is_empty() {
            self.drafts.remove(thread_id);
        } else {
            self.drafts.insert(thread_id.to_owned(), text);
        }
    }

    /// The last refusal of a change to this thread, until the next attempt.
    #[must_use]
    pub fn error(&self, thread_id: &str) -> Option<&ReviewThreadError> {
        self.errors.get(thread_id)
    }

    #[must_use]
    pub fn is_pending(&self, thread_id: &str) -> bool {
        self.pending.contains_key(thread_id)
    }

    fn loaded_thread(
        &self,
        thread_id: &str,
    ) -> Result<&PullRequestReviewThread, ReviewThreadError> {
        self.layout()
            .ok_or(ReviewThreadError::Stale)?
            .thread(thread_id)
            .ok_or(ReviewThreadError::UnknownThread)
    }

    /// The next comment page of a loaded thread.
    ///
    /// # Errors
    ///
    /// Refuses when nothing is loaded, the thread is unknown or it has no further page.
    pub fn begin_comments_page(
        &self,
        thread_id: &str,
    ) -> Result<CommentsPageRequest, ReviewThreadError> {
        let cursor = self
            .loaded_thread(thread_id)?
            .next_comments_cursor
            .clone()
            .filter(|cursor| !cursor.is_empty())
            .ok_or(ReviewThreadError::NoMoreComments)?;
        Ok(CommentsPageRequest {
            ticket: ThreadsTicket {
                generation: self.generation,
            },
            thread_id: thread_id.to_owned(),
            cursor,
        })
    }

    /// Appends a comment page to its thread. Returns `false` for a stale or failed page.
    pub fn finish_comments_page(
        &mut self,
        request: &CommentsPageRequest,
        result: Result<PullRequestThreadCommentsResult, ReviewThreadError>,
    ) -> bool {
        if request.ticket.generation != self.generation {
            return false;
        }
        let page = match result {
            Ok(page) => page,
            Err(error) => {
                if matches!(error, ReviewThreadError::RevisionChanged(_)) {
                    self.load = ThreadsLoad::Failed(error);
                } else {
                    self.errors.insert(request.thread_id.clone(), error);
                }
                return false;
            }
        };
        let ThreadsLoad::Loaded(layout) = &mut self.load else {
            return false;
        };
        let Some(thread) = layout.thread_mut(&request.thread_id) else {
            return false;
        };
        // A page is applied once, and only onto the cursor it was read from.
        if thread.next_comments_cursor.as_deref() != Some(request.cursor.as_str()) {
            return false;
        }
        append_comments(&mut thread.comments, page.comments);
        thread.next_comments_cursor = page.next_cursor;
        true
    }

    /// Sends the thread's draft as a reply. The draft stays until the reply is applied.
    ///
    /// # Errors
    ///
    /// Refuses when nothing is loaded, the thread is unknown or busy, the source has no
    /// provider account, or the draft is blank.
    pub fn begin_reply(&mut self, thread_id: &str) -> Result<MutationRequest, ReviewThreadError> {
        let body = self.draft(thread_id).trim().to_owned();
        let result = self.check_write(thread_id).and(if body.is_empty() {
            Err(ReviewThreadError::EmptyReply)
        } else {
            Ok(())
        });
        self.start(thread_id, result, MutationAction::Reply { body })
    }

    /// Resolves or reopens a thread.
    ///
    /// # Errors
    ///
    /// As [`Self::begin_reply`], and [`ReviewThreadError::NotPermitted`] when the provider
    /// says this account cannot resolve the thread.
    pub fn begin_set_resolved(
        &mut self,
        thread_id: &str,
        resolved: bool,
    ) -> Result<MutationRequest, ReviewThreadError> {
        let result = self.check_write(thread_id).and_then(|()| {
            match self.loaded_thread(thread_id)?.can_resolve {
                Some(false) => Err(ReviewThreadError::NotPermitted),
                _ => Ok(()),
            }
        });
        self.start(thread_id, result, MutationAction::SetResolved { resolved })
    }

    fn check_write(&self, thread_id: &str) -> Result<(), ReviewThreadError> {
        self.loaded_thread(thread_id)?;
        if self
            .source
            .expected_account_id
            .as_deref()
            .is_none_or(|id| id.trim().is_empty())
        {
            return Err(ReviewThreadError::NoAccount);
        }
        if self.is_pending(thread_id) {
            return Err(ReviewThreadError::Busy);
        }
        Ok(())
    }

    fn start(
        &mut self,
        thread_id: &str,
        checked: Result<(), ReviewThreadError>,
        action: MutationAction,
    ) -> Result<MutationRequest, ReviewThreadError> {
        if let Err(error) = checked {
            if error != ReviewThreadError::Busy {
                self.errors.insert(thread_id.to_owned(), error.clone());
            }
            return Err(error);
        }
        self.errors.remove(thread_id);
        self.pending.insert(thread_id.to_owned(), action.clone());
        Ok(MutationRequest {
            ticket: ThreadsTicket {
                generation: self.generation,
            },
            thread_id: thread_id.to_owned(),
            action,
        })
    }

    /// Applies a change's outcome. A refused reply keeps its draft and records the refusal; an
    /// applied one clears the draft it sent and shows the refreshed threads. Returns `false`
    /// when the outcome's generation is over: the refresh is dropped, though an applied reply
    /// still clears the draft it sent.
    pub fn finish_mutation(&mut self, request: &MutationRequest, outcome: MutationOutcome) -> bool {
        let current = request.ticket.generation == self.generation;
        if let MutationOutcome::Applied { .. } = &outcome
            && let MutationAction::Reply { body } = &request.action
            && self.draft(&request.thread_id).trim() == body
        {
            self.drafts.remove(&request.thread_id);
        }
        if !current {
            return false;
        }
        self.pending.remove(&request.thread_id);
        match outcome {
            MutationOutcome::Refused(ReviewThreadError::RevisionChanged(detail)) => {
                self.errors.insert(
                    request.thread_id.clone(),
                    ReviewThreadError::RevisionChanged(detail.clone()),
                );
                self.load = ThreadsLoad::Failed(ReviewThreadError::RevisionChanged(detail));
            }
            MutationOutcome::Refused(error) => {
                self.errors.insert(request.thread_id.clone(), error);
            }
            MutationOutcome::Applied { refreshed } => {
                self.load = match refreshed {
                    Ok(layout) => ThreadsLoad::Loaded(layout),
                    Err(error) => ThreadsLoad::Failed(error),
                };
            }
        }
        true
    }
}

fn append_comments(
    comments: &mut Vec<PullRequestThreadComment>,
    page: Vec<PullRequestThreadComment>,
) {
    for comment in page {
        if !comments.iter().any(|known| known.id == comment.id) {
            comments.push(comment);
        }
    }
}

#[cfg(test)]
#[path = "review_threads_tests.rs"]
mod tests;
