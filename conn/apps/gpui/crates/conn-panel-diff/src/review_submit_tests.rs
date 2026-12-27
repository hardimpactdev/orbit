//! Inline drafts, verdicts and Hub submission: pinned coordinates and `commitId`, the revision
//! fence, refusals that keep every draft, the one-submission-in-flight guard, stale outcomes and
//! drafts whose line went away.

use std::cell::RefCell;
use std::rc::Rc;

use conn_contract::{
    PullRequestActivity, PullRequestRef, PullRequestThreadCommentsInput,
    PullRequestThreadCommentsResult, PullRequestThreadReplyInput, PullRequestThreadResolutionInput,
    ReviewDiffChangeType, ReviewDiffFileContentsResult,
};
use conn_state::diff_parser::DiffFile;
use conn_state::review_coordinates::{ReviewCoordinateRefusal, ReviewLinePosition, ReviewSide};
use futures::executor::block_on;
use serde_json::{Value, json};

use super::*;
use crate::review_threads::{CurrentRevision, PullRequestThreadsConnServer, ReviewThreadFuture};

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MOVED: &str = "cccccccccccccccccccccccccccccccccccccccc";

pub(crate) fn source() -> PullRequestDiffSource {
    PullRequestDiffSource {
        environment_id: "env-1".to_owned(),
        project_id: "conn-server-project-7".to_owned(),
        host: "github.com".to_owned(),
        expected_account_id: Some("acct-1".to_owned()),
        repository: "nckrtl/conn".to_owned(),
        number: 715,
        base_sha: BASE.to_owned(),
        head_sha: HEAD.to_owned(),
        change_type: ReviewDiffChangeType::Change,
        old_path: "src/lib.rs".to_owned(),
        new_path: "src/lib.rs".to_owned(),
        binary: false,
    }
}

fn moved() -> PullRequestDiffSource {
    PullRequestDiffSource {
        head_sha: MOVED.to_owned(),
        ..source()
    }
}

/// Lines 1..=20 with line 5 replaced and line 15 deleted. Hunk 0 rows: context 2, 3, 4
/// (rows 0..=2), removed old 5 (row 3), added new 5 (row 4), context 6, 7, 8 (rows 5..=7).
fn file_of(source: &PullRequestDiffSource, new_five: &str) -> DiffFile {
    let old: String = (1..=20).map(|n| format!("line {n}\n")).collect();
    let new = old
        .replace("line 5\n", &format!("{new_five}\n"))
        .replace("line 15\n", "");
    source.diff_file(&ReviewDiffFileContentsResult {
        old_contents: old,
        new_contents: new,
    })
}

fn file() -> DiffFile {
    file_of(&source(), "line five")
}

fn drafts() -> ReviewDrafts {
    ReviewDrafts::new(PullRequestKey::of(&source()))
}

#[test]
fn a_draft_keeps_the_path_side_line_and_pinned_revision_of_its_row() {
    let mut drafts = drafts();
    let (source, file) = (source(), file());
    let added = drafts
        .add(&source, &file, 0, 4, ReviewSide::Right)
        .expect("the added line takes a comment");
    let removed = drafts
        .add(&source, &file, 0, 3, ReviewSide::Left)
        .expect("the removed line takes a comment");
    let context_left = drafts
        .add(&source, &file, 0, 1, ReviewSide::Left)
        .expect("a context line on the base side");
    let context_right = drafts
        .add(&source, &file, 0, 1, ReviewSide::Right)
        .expect("a context line on the head side");
    let at = |id| {
        let draft = drafts.draft(id).expect("draft");
        (
            draft.path.clone(),
            draft.position,
            draft.base_sha.clone(),
            draft.head_sha.clone(),
        )
    };
    let pos = |line, side| ReviewLinePosition { line, side };
    assert_eq!(
        at(added),
        (
            "src/lib.rs".to_owned(),
            pos(5, ReviewSide::Right),
            BASE.to_owned(),
            HEAD.to_owned()
        )
    );
    assert_eq!(at(removed).1, pos(5, ReviewSide::Left));
    assert_eq!(at(context_left).1, pos(3, ReviewSide::Left));
    assert_eq!(at(context_right).1, pos(3, ReviewSide::Right));
    assert_eq!(drafts.draft(added).expect("draft").line_text, "line five");

    // The same line again is the same draft.
    assert_eq!(
        drafts.add(&source, &file, 0, 4, ReviewSide::Right),
        Ok(added)
    );
    assert_eq!(drafts.drafts().len(), 4);

    // A removed line has no head side, and a row past the hunk has no line at all.
    assert_eq!(
        drafts.add(&source, &file, 0, 3, ReviewSide::Right),
        Err(UnplacedReason::Refused(
            ReviewCoordinateRefusal::SideMismatch
        ))
    );
    assert_eq!(
        drafts.add(&source, &file, 0, 99, ReviewSide::Right),
        Err(UnplacedReason::LineNotInDiff)
    );
    // Another pull request's file never lands in this review.
    let mut other = source.clone();
    other.number = 716;
    assert!(drafts.add(&other, &file, 0, 4, ReviewSide::Right).is_err());

    // Only the drafts' own rows hold them.
    let anchored: Vec<_> = drafts
        .anchored(&source, &file)
        .into_iter()
        .map(|a| (a.hunk, a.row, a.id))
        .collect();
    assert_eq!(
        anchored,
        [
            (0, 4, added),
            (0, 3, removed),
            (0, 1, context_left),
            (0, 1, context_right)
        ]
    );
}

#[test]
fn the_payload_carries_the_verdict_summary_pinned_head_and_each_comment() {
    let mut drafts = drafts();
    let id = drafts
        .add(&source(), &file(), 0, 4, ReviewSide::Right)
        .expect("added");
    drafts.set_body(id, "  Rename this  ".to_owned());
    let left = drafts
        .add(&source(), &file(), 0, 3, ReviewSide::Left)
        .expect("removed");
    drafts.set_body(left, "Why remove it?".to_owned());
    drafts.set_summary(" Two things ".to_owned());
    let submission = drafts
        .begin_submit(&source(), ReviewVerdict::RequestChanges)
        .expect("starts");
    assert_eq!(
        submission.payload(),
        json!({
            "verdict": "request-changes",
            "body": "Two things",
            "commitId": HEAD,
            "comments": [
                { "path": "src/lib.rs", "body": "Rename this", "line": 5, "side": "RIGHT" },
                { "path": "src/lib.rs", "body": "Why remove it?", "line": 5, "side": "LEFT" },
            ],
        })
    );
    assert_eq!(drafts.in_flight(), Some(ReviewVerdict::RequestChanges));
}

#[test]
fn submissions_that_would_post_nothing_useful_are_refused_and_keep_every_draft() {
    let mut anonymous = source();
    anonymous.expected_account_id = None;
    let mut drafts = drafts();
    assert_eq!(
        drafts.begin_submit(&anonymous, ReviewVerdict::Approve),
        Err(ReviewSubmitError::NoAccount)
    );
    assert_eq!(
        drafts.begin_submit(&source(), ReviewVerdict::Comment),
        Err(ReviewSubmitError::NothingToSubmit)
    );
    assert_eq!(
        drafts.begin_submit(&source(), ReviewVerdict::RequestChanges),
        Err(ReviewSubmitError::NeedsSummary)
    );
    assert_eq!(drafts.error(), Some(&ReviewSubmitError::NeedsSummary));
    let id = drafts
        .add(&source(), &file(), 0, 4, ReviewSide::Right)
        .expect("added");
    assert_eq!(
        drafts.begin_submit(&source(), ReviewVerdict::Approve),
        Err(ReviewSubmitError::EmptyComment)
    );
    assert_eq!(drafts.drafts().len(), 1);
    assert!(drafts.discard(id));
    // An approval needs neither a summary nor a comment.
    let approval = drafts
        .begin_submit(&source(), ReviewVerdict::Approve)
        .expect("a bare approval starts");
    assert_eq!(
        approval.payload(),
        json!({ "verdict": "approve", "body": "", "commitId": HEAD, "comments": [] })
    );
}

#[test]
fn one_submission_runs_at_a_time_and_only_its_outcome_applies() {
    let mut drafts = drafts();
    let id = drafts
        .add(&source(), &file(), 0, 4, ReviewSide::Right)
        .expect("added");
    drafts.set_body(id, "Looks off".to_owned());
    let first = drafts
        .begin_submit(&source(), ReviewVerdict::Comment)
        .expect("starts");
    assert_eq!(
        drafts.begin_submit(&source(), ReviewVerdict::Approve),
        Err(ReviewSubmitError::Busy)
    );
    assert_eq!(drafts.error(), None, "a duplicate click records nothing");
    assert_eq!(drafts.in_flight(), Some(ReviewVerdict::Comment));

    // A failure keeps the draft and says why; the next attempt is a new submission.
    assert!(drafts.finish(
        &first,
        ReviewSubmitOutcome::Refused(ReviewSubmitError::Failed("Hub is down".to_owned()))
    ));
    assert_eq!(drafts.drafts().len(), 1);
    assert_eq!(drafts.draft(id).expect("kept").body, "Looks off");
    assert_eq!(
        drafts.error(),
        Some(&ReviewSubmitError::Failed("Hub is down".to_owned()))
    );
    let second = drafts
        .begin_submit(&source(), ReviewVerdict::Comment)
        .expect("retries");
    // A draft started while the review is out is not part of it.
    let later = drafts
        .add(&source(), &file(), 0, 1, ReviewSide::Right)
        .expect("context line");

    // The first submission's outcome arriving again is stale and ignored.
    assert!(!drafts.finish(&first, ReviewSubmitOutcome::Submitted { refreshed: None }));
    assert_eq!(drafts.in_flight(), Some(ReviewVerdict::Comment));
    assert_eq!(drafts.drafts().len(), 2);

    assert!(drafts.finish(&second, ReviewSubmitOutcome::Submitted { refreshed: None }));
    let left: Vec<u64> = drafts.drafts().iter().map(|d| d.id).collect();
    assert_eq!(left, [later], "only the sent draft is removed");
    assert_eq!(drafts.submitted(), Some(ReviewVerdict::Comment));
    assert_eq!(drafts.in_flight(), None);

    // Another pull request's submission never touches this one.
    let mut elsewhere = ReviewDrafts::new(PullRequestKey {
        number: 716,
        ..PullRequestKey::of(&source())
    });
    assert!(!elsewhere.finish(&second, ReviewSubmitOutcome::Submitted { refreshed: None }));
}

#[test]
fn drafts_whose_line_went_away_are_kept_and_block_submission() {
    let mut drafts = drafts();
    let keep = drafts
        .add(&source(), &file(), 0, 1, ReviewSide::Right)
        .expect("context line 3");
    let gone = drafts
        .add(&source(), &file(), 0, 4, ReviewSide::Right)
        .expect("added line 5");
    for id in [keep, gone] {
        drafts.set_body(id, format!("note {id}"));
    }
    let mut elsewhere = source();
    elsewhere.old_path = "src/other.rs".to_owned();
    elsewhere.new_path = "src/other.rs".to_owned();
    let other = drafts
        .add(
            &elsewhere,
            &file_of(&elsewhere, "line five"),
            0,
            4,
            ReviewSide::Right,
        )
        .expect("a draft on another file");
    drafts.set_body(other, "on another file".to_owned());

    // The head moved: line 3 is unchanged, new line 5 now reads differently.
    let moved = moved();
    let reloaded = file_of(&moved, "line FIVE");
    assert_eq!(
        drafts.begin_submit(&moved, ReviewVerdict::Comment),
        Err(ReviewSubmitError::DraftsNeedAttention(3)),
        "nothing is sent against a revision the drafts were not checked on"
    );
    drafts.revalidate(&moved, &reloaded);
    let state = |id| {
        let draft = drafts.draft(id).expect("never dropped");
        (draft.detached, draft.head_sha.clone())
    };
    assert_eq!(state(keep), (None, MOVED.to_owned()), "re-pinned");
    assert_eq!(
        state(gone),
        (Some(DraftDetached::LineGone), HEAD.to_owned())
    );
    assert_eq!(
        state(other),
        (Some(DraftDetached::RevisionChanged), HEAD.to_owned())
    );
    assert_eq!(
        drafts.draft(gone).expect("kept").body,
        format!("note {gone}")
    );
    let anchored: Vec<u64> = drafts
        .anchored(&moved, &reloaded)
        .iter()
        .map(|a| a.id)
        .collect();
    assert_eq!(anchored, [keep], "a detached draft holds no row");
    assert_eq!(
        drafts.begin_submit(&moved, ReviewVerdict::Comment),
        Err(ReviewSubmitError::DraftsNeedAttention(2))
    );
    drafts.discard(gone);
    drafts.discard(other);
    assert!(drafts.begin_submit(&moved, ReviewVerdict::Comment).is_ok());
}

/// Conn Server's revision, with every call recorded.
#[derive(Default)]
struct ConnServer {
    head: RefCell<Option<String>>,
    calls: RefCell<Vec<&'static str>>,
}

struct ConnServerThreads(Rc<ConnServer>);

impl PullRequestThreadsConnServer for ConnServerThreads {
    fn revision(&self, input: PullRequestRef) -> ReviewThreadFuture<CurrentRevision> {
        assert_eq!(input.allow_stale, Some(false));
        self.0.calls.borrow_mut().push("detail");
        let head = self
            .0
            .head
            .borrow()
            .clone()
            .unwrap_or_else(|| HEAD.to_owned());
        Box::pin(async move {
            Ok(CurrentRevision {
                base_sha: Some(BASE.to_owned()),
                head_sha: Some(head),
            })
        })
    }

    fn activity(&self, _input: PullRequestRef) -> ReviewThreadFuture<PullRequestActivity> {
        self.0.calls.borrow_mut().push("activity");
        Box::pin(async {
            Ok(PullRequestActivity {
                author: None,
                reviewers: None,
                comments: Vec::new(),
                comment_count: 0,
                comments_truncated: false,
                review_threads_truncated: Some(false),
                review_threads: Vec::new(),
                overview_threads: None,
                commits: Vec::new(),
                reactions: None,
            })
        })
    }

    fn thread_comments(
        &self,
        _input: PullRequestThreadCommentsInput,
    ) -> ReviewThreadFuture<PullRequestThreadCommentsResult> {
        Box::pin(async { Err(ReviewThreadError::NoMoreComments) })
    }

    fn reply_to_thread(&self, _input: PullRequestThreadReplyInput) -> ReviewThreadFuture<()> {
        Box::pin(async { Ok(()) })
    }

    fn set_thread_resolution(
        &self,
        _input: PullRequestThreadResolutionInput,
    ) -> ReviewThreadFuture<()> {
        Box::pin(async { Ok(()) })
    }
}

/// Hub, recording every lookup and review.
#[derive(Default)]
pub(crate) struct Hub {
    pub(crate) lookups: RefCell<Vec<(String, String, i64)>>,
    pub(crate) reviews: RefCell<Vec<(String, i64, Value)>>,
    pub(crate) error: RefCell<Option<ReviewSubmitError>>,
}

pub(crate) struct HubClient(pub(crate) Rc<Hub>);

impl PullRequestReviewHub for HubClient {
    fn resolve_project(
        &self,
        host: &str,
        repository: &str,
        number: i64,
    ) -> ReviewHubFuture<String> {
        self.0
            .lookups
            .borrow_mut()
            .push((host.to_owned(), repository.to_owned(), number));
        Box::pin(async { Ok("conn".to_owned()) })
    }

    fn submit_review(&self, project: &str, number: i64, payload: Value) -> ReviewHubFuture<()> {
        self.0
            .reviews
            .borrow_mut()
            .push((project.to_owned(), number, payload));
        let error = self.0.error.borrow().clone();
        Box::pin(async move { error.map_or(Ok(()), Err) })
    }
}

fn approval() -> ReviewSubmission {
    drafts()
        .begin_submit(&source(), ReviewVerdict::Approve)
        .expect("starts")
}

#[test]
fn a_review_goes_to_the_resolved_hub_project_after_the_revision_check() {
    let conn_server = Rc::new(ConnServer::default());
    let threads = PullRequestThreadsLoader::new(ConnServerThreads(Rc::clone(&conn_server)));
    let hub = Rc::new(Hub::default());
    let client = PullRequestReviewClient::new(HubClient(Rc::clone(&hub)));
    let outcome = block_on(client.submit(&threads, &source(), Some(&file()), &approval()));
    assert!(
        matches!(
            outcome,
            ReviewSubmitOutcome::Submitted {
                refreshed: Some(Ok(_))
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(
        *hub.lookups.borrow(),
        [("github.com".to_owned(), "nckrtl/conn".to_owned(), 715)]
    );
    let reviews = hub.reviews.borrow();
    let (project, number, payload) = &reviews[0];
    // Hub's slug, never the Conn Server project ID.
    assert_eq!((project.as_str(), *number), ("conn", 715));
    assert_ne!(project, "conn-server-project-7");
    assert_eq!(payload["commitId"], json!(HEAD));
    assert_eq!(
        *conn_server.calls.borrow(),
        ["detail", "detail", "activity", "detail"],
        "the revision is checked first, then the threads refresh"
    );
}

#[test]
fn nothing_is_sent_when_the_pinned_revision_changed() {
    let conn_server = Rc::new(ConnServer::default());
    *conn_server.head.borrow_mut() = Some(MOVED.to_owned());
    let threads = PullRequestThreadsLoader::new(ConnServerThreads(Rc::clone(&conn_server)));
    let hub = Rc::new(Hub::default());
    let client = PullRequestReviewClient::new(HubClient(Rc::clone(&hub)));
    let outcome = block_on(client.submit(&threads, &source(), Some(&file()), &approval()));
    assert!(
        matches!(
            outcome,
            ReviewSubmitOutcome::Refused(ReviewSubmitError::RevisionChanged(_))
        ),
        "{outcome:?}"
    );
    assert!(hub.lookups.borrow().is_empty());
    assert!(hub.reviews.borrow().is_empty());

    // A submission pinned to another revision than the shown one is stale before any call.
    *conn_server.head.borrow_mut() = None;
    let outcome = block_on(client.submit(&threads, &moved(), Some(&file()), &approval()));
    assert_eq!(
        outcome,
        ReviewSubmitOutcome::Refused(ReviewSubmitError::Stale)
    );
    assert!(hub.reviews.borrow().is_empty());

    // Hub refusing the review is a refusal too.
    *hub.error.borrow_mut() = Some(ReviewSubmitError::AccessDenied("No write".to_owned()));
    let outcome = block_on(client.submit(&threads, &source(), Some(&file()), &approval()));
    assert_eq!(
        outcome,
        ReviewSubmitOutcome::Refused(ReviewSubmitError::AccessDenied("No write".to_owned()))
    );
}
