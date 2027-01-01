//! The Diff panel's inline review threads: exact anchoring in unified and split views, the
//! unplaced section, comment pages, replies, resolution and draft preservation.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use conn_contract::{
    PullRequestActivity, PullRequestDiffSide, PullRequestRef, PullRequestReviewThread,
    PullRequestThreadComment, PullRequestThreadCommentsInput, PullRequestThreadCommentsResult,
    PullRequestThreadReplyInput, PullRequestThreadResolutionInput, ReviewDiffChangeType,
    ReviewDiffFileContentsResult,
};
use conn_theme::Tokens;
use futures::channel::oneshot;
use gpui_kit::{AppContext as _, Entity, TestAppContext};

use crate::review_threads::{
    CurrentRevision, PullRequestThreadsConnServer, PullRequestThreadsLoader, ReviewThreadError,
    ReviewThreadFuture, ThreadsLoad,
};
use crate::{DiffPanel, PullRequestContentsLoader, PullRequestDiffError, PullRequestDiffSource};

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MOVED: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// A review comment is a thread card: the painted card of `id` has the corners of one.
pub(crate) fn assert_card_corners(window: &gpui_kit::Window, id: &str) {
    use gpui_kit::px;
    use gpui_kit::test::TestWindowExt as _;

    let scale = window.scale_factor();
    let bounds = window
        .find(gpui_kit::SharedString::from(id.to_owned()))
        .bounds()
        .scale(scale);
    let near = |a: gpui_kit::ScaledPixels, b: gpui_kit::ScaledPixels| {
        (a.as_f32() - b.as_f32()).abs() <= 1.0
    };
    let corners: Vec<_> = window
        .painted_quads()
        .into_iter()
        .filter(|quad| {
            near(quad.bounds.left(), bounds.left())
                && near(quad.bounds.right(), bounds.right())
                && near(quad.bounds.top(), bounds.top())
                && near(quad.bounds.bottom(), bounds.bottom())
        })
        .map(|quad| quad.corner_radii)
        .collect();
    assert!(!corners.is_empty(), "{id} is painted");
    for corner in corners {
        assert_eq!(
            corner,
            gpui_kit::Corners::all(px(10.0)).scale(scale),
            "{id}"
        );
    }
}

fn source() -> PullRequestDiffSource {
    PullRequestDiffSource {
        environment_id: "env-1".to_owned(),
        project_id: "project-1".to_owned(),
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

/// Lines 1..=20 with line 5 replaced and line 15 deleted: hunk 0 holds old/new lines 2..=8
/// (rows 0..=7, the removed line 5 on row 3 and the added one on row 4).
fn contents() -> ReviewDiffFileContentsResult {
    let old: String = (1..=20).map(|n| format!("line {n}\n")).collect();
    let new = old
        .replace("line 5\n", "line five\n")
        .replace("line 15\n", "");
    ReviewDiffFileContentsResult {
        old_contents: old,
        new_contents: new,
    }
}

fn comment(id: &str) -> PullRequestThreadComment {
    PullRequestThreadComment {
        id: id.to_owned(),
        author: None,
        body: format!("comment {id}"),
        created_at: "2026-12-01T00:00:00Z".to_owned(),
        edited_at: None,
        url: None,
        review_url: None,
        reactions: None,
        can_edit: None,
    }
}

fn thread(id: &str, line: Option<i64>, side: PullRequestDiffSide) -> PullRequestReviewThread {
    PullRequestReviewThread {
        id: id.to_owned(),
        path: "src/lib.rs".to_owned(),
        line,
        side,
        is_resolved: false,
        is_outdated: false,
        comments: vec![comment(&format!("{id}-c1"))],
        comment_count: Some(1),
        next_comments_cursor: None,
        can_resolve: Some(true),
    }
}

fn activity(threads: Vec<PullRequestReviewThread>) -> PullRequestActivity {
    PullRequestActivity {
        author: None,
        reviewers: None,
        comments: Vec::new(),
        comment_count: 0,
        comments_truncated: false,
        review_threads_truncated: Some(false),
        review_threads: threads,
        overview_threads: None,
        commits: Vec::new(),
        reactions: None,
    }
}

/// Every kind of thread: three exact anchors and three that must never be guessed.
fn mixed_threads() -> Vec<PullRequestReviewThread> {
    let mut outdated = thread("outdated", Some(5), PullRequestDiffSide::Right);
    outdated.is_outdated = true;
    vec![
        thread("removed", Some(5), PullRequestDiffSide::Left),
        thread("added", Some(5), PullRequestDiffSide::Right),
        thread("context", Some(3), PullRequestDiffSide::Left),
        outdated,
        // Line 10 lies between the hunks, so the pinned diff does not show it.
        thread("missing", Some(10), PullRequestDiffSide::Right),
        thread("noline", None, PullRequestDiffSide::Right),
    ]
}

/// A Conn Server answering from queues. Writes wait for `gate` while one is set.
#[derive(Default)]
struct Fake {
    /// Head SHAs `pullRequests.detail` answers in turn; the last repeats.
    heads: RefCell<VecDeque<String>>,
    activities: RefCell<VecDeque<PullRequestActivity>>,
    pages: RefCell<VecDeque<PullRequestThreadCommentsResult>>,
    write_error: RefCell<Option<ReviewThreadError>>,
    gate: RefCell<Option<oneshot::Receiver<()>>>,
    calls: RefCell<Vec<&'static str>>,
    replies: RefCell<Vec<PullRequestThreadReplyInput>>,
    resolutions: RefCell<Vec<PullRequestThreadResolutionInput>>,
    page_inputs: RefCell<Vec<PullRequestThreadCommentsInput>>,
}

impl Fake {
    fn writes(&self) -> usize {
        self.replies.borrow().len() + self.resolutions.borrow().len()
    }

    fn write_future(&self) -> ReviewThreadFuture<()> {
        let error = self.write_error.borrow().clone();
        let gate = self.gate.borrow_mut().take();
        Box::pin(async move {
            if let Some(gate) = gate {
                let _ = gate.await;
            }
            error.map_or(Ok(()), Err)
        })
    }
}

struct FakeConnServer(Rc<Fake>);

impl PullRequestThreadsConnServer for FakeConnServer {
    fn revision(&self, input: PullRequestRef) -> ReviewThreadFuture<CurrentRevision> {
        assert_eq!(input.allow_stale, Some(false));
        self.0.calls.borrow_mut().push("detail");
        let mut heads = self.0.heads.borrow_mut();
        let head = if heads.len() > 1 {
            heads.pop_front()
        } else {
            heads.front().cloned()
        }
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
        let mut activities = self.0.activities.borrow_mut();
        let next = if activities.len() > 1 {
            activities.pop_front()
        } else {
            activities.front().cloned()
        }
        .unwrap_or_else(|| activity(Vec::new()));
        Box::pin(async move { Ok(next) })
    }

    fn thread_comments(
        &self,
        input: PullRequestThreadCommentsInput,
    ) -> ReviewThreadFuture<PullRequestThreadCommentsResult> {
        self.0.calls.borrow_mut().push("threadComments");
        self.0.page_inputs.borrow_mut().push(input);
        let page = self.0.pages.borrow_mut().pop_front();
        Box::pin(async move { page.ok_or_else(|| ReviewThreadError::Failed("no page".to_owned())) })
    }

    fn reply_to_thread(&self, input: PullRequestThreadReplyInput) -> ReviewThreadFuture<()> {
        self.0.calls.borrow_mut().push("replyToThread");
        self.0.replies.borrow_mut().push(input);
        self.0.write_future()
    }

    fn set_thread_resolution(
        &self,
        input: PullRequestThreadResolutionInput,
    ) -> ReviewThreadFuture<()> {
        self.0.calls.borrow_mut().push("setThreadResolution");
        self.0.resolutions.borrow_mut().push(input);
        self.0.write_future()
    }
}

fn contents_loader() -> PullRequestContentsLoader {
    PullRequestContentsLoader::new(|_| {
        Box::pin(async { Ok::<_, PullRequestDiffError>(contents()) })
    })
}

fn tokens() -> Tokens {
    let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
    Tokens::derive(&theme)
}

/// An active panel showing `source` with threads from `activities`.
fn open(
    cx: &mut TestAppContext,
    source: PullRequestDiffSource,
    activities: Vec<PullRequestActivity>,
) -> (Entity<DiffPanel>, Rc<Fake>) {
    let fake = Rc::new(Fake::default());
    fake.activities.borrow_mut().extend(activities);
    let panel = cx.new(|_| DiffPanel::new(tokens(), None));
    let loader = PullRequestThreadsLoader::new(FakeConnServer(Rc::clone(&fake)));
    panel.update(cx, |panel, cx| {
        panel.set_active(true, cx);
        panel
            .open_pull_request_review(source, contents_loader(), Some(loader), cx)
            .expect("a full revision pair opens");
    });
    cx.run_until_parked();
    (panel, fake)
}

fn rows(panel: &Entity<DiffPanel>, cx: &mut TestAppContext) -> Vec<String> {
    panel.read_with(cx, |panel, _| panel.review_rows_for_test())
}

/// The diff row right above thread `id`, skipping the threads stacked under the same row.
fn row_above(rows: &[String], id: &str) -> String {
    let at = rows
        .iter()
        .position(|row| *row == format!("T {id}"))
        .unwrap_or_else(|| panic!("thread {id} is placed: {rows:?}"));
    rows[..at]
        .iter()
        .rev()
        .find(|row| !row.starts_with("T "))
        .cloned()
        .unwrap_or_default()
}

fn draft(panel: &Entity<DiffPanel>, cx: &mut TestAppContext, id: &str) -> String {
    panel.read_with(cx, |panel, _| {
        panel
            .review_threads()
            .map(|review| review.draft(id).to_owned())
            .unwrap_or_default()
    })
}

fn thread_error(
    panel: &Entity<DiffPanel>,
    cx: &mut TestAppContext,
    id: &str,
) -> Option<ReviewThreadError> {
    panel.read_with(cx, |panel, _| {
        panel
            .review_threads()
            .and_then(|review| review.error(id).cloned())
    })
}

#[gpui_kit::test]
fn unified_view_places_threads_under_their_exact_rows(cx: &mut TestAppContext) {
    let (panel, _) = open(cx, source(), vec![activity(mixed_threads())]);
    let rows = rows(&panel, cx);
    assert_eq!(row_above(&rows, "removed"), "L 0:3");
    assert_eq!(row_above(&rows, "added"), "L 0:4");
    assert_eq!(row_above(&rows, "context"), "L 0:1");
    assert_eq!(
        rows.iter().filter(|row| row.starts_with("T ")).count(),
        3,
        "only the three exact threads sit on rows: {rows:?}"
    );
    // The others follow every line of the file, under the status heading, never on a row.
    let last_line = rows
        .iter()
        .rposition(|row| row.starts_with("L "))
        .expect("lines");
    assert_eq!(
        rows[last_line + 1..],
        ["status", "U outdated", "U missing", "U noline"]
    );
}

#[gpui_kit::test]
fn split_view_places_threads_under_the_row_holding_their_side(cx: &mut TestAppContext) {
    let (panel, _) = open(cx, source(), vec![activity(mixed_threads())]);
    panel.update(cx, |panel, cx| panel.toggle_view_mode(cx));
    let rows = rows(&panel, cx);
    // The removed line 5 (row 3) and added line 5 (row 4) pair on one split row.
    assert_eq!(row_above(&rows, "removed"), "S 0:3/4");
    assert_eq!(row_above(&rows, "added"), "S 0:3/4");
    let removed = rows.iter().position(|row| row == "T removed");
    let added = rows.iter().position(|row| row == "T added");
    assert!(removed < added, "provider order is kept: {rows:?}");
    // A context line shows on both sides; its thread comes once.
    assert_eq!(row_above(&rows, "context"), "S 0:1/1");
    assert_eq!(rows.iter().filter(|row| *row == "T context").count(), 1);
    assert!(rows.ends_with(&[
        "status".to_owned(),
        "U outdated".to_owned(),
        "U missing".to_owned(),
        "U noline".to_owned(),
    ]));
    // And back again.
    panel.update(cx, |panel, cx| panel.toggle_view_mode(cx));
    let unified = panel.read_with(cx, |panel, _| panel.review_rows_for_test());
    assert_eq!(row_above(&unified, "added"), "L 0:4");
}

#[gpui_kit::test]
fn a_renamed_file_lists_threads_on_its_old_path_unplaced(cx: &mut TestAppContext) {
    let mut renamed = source();
    renamed.change_type = ReviewDiffChangeType::RenameChanged;
    renamed.old_path = "src/old.rs".to_owned();
    renamed.new_path = "src/lib.rs".to_owned();
    let mut on_old_path = thread("old-path", Some(5), PullRequestDiffSide::Left);
    on_old_path.path = "src/old.rs".to_owned();
    let (panel, _) = open(
        cx,
        renamed,
        vec![activity(vec![
            on_old_path,
            thread("added", Some(5), PullRequestDiffSide::Right),
        ])],
    );
    let rows = rows(&panel, cx);
    assert!(!rows.contains(&"T old-path".to_owned()), "{rows:?}");
    assert!(rows.ends_with(&["status".to_owned(), "U old-path".to_owned()]));
    assert_eq!(row_above(&rows, "added"), "L 0:4");
}

#[gpui_kit::test]
fn a_reply_is_sent_unstale_for_the_account_then_refreshes_and_clears_its_draft(
    cx: &mut TestAppContext,
) {
    let mut replied = thread("added", Some(5), PullRequestDiffSide::Right);
    replied.comments.push(comment("added-c2"));
    let (panel, fake) = open(
        cx,
        source(),
        vec![
            activity(vec![thread("added", Some(5), PullRequestDiffSide::Right)]),
            activity(vec![replied]),
        ],
    );
    panel.update(cx, |panel, cx| {
        panel.set_review_reply_draft("added", "  Looks right.  ", cx);
        panel
            .submit_review_reply("added", cx)
            .expect("a loaded thread with a draft can be replied to");
        assert!(
            panel
                .review_threads()
                .is_some_and(|review| review.is_pending("added"))
        );
    });
    cx.run_until_parked();
    let sent = fake.replies.borrow()[0].clone();
    assert_eq!(sent.allow_stale, Some(false));
    assert_eq!(sent.expected_account_id.as_deref(), Some("acct-1"));
    assert_eq!(sent.thread_id, "added");
    assert_eq!(sent.body, "Looks right.");
    assert_eq!(
        (sent.repository.as_str(), sent.number),
        ("nckrtl/conn", 715)
    );
    panel.read_with(cx, |panel, _| {
        let review = panel.review_threads().expect("review");
        let thread = review
            .layout()
            .and_then(|l| l.thread("added"))
            .expect("thread");
        assert_eq!(thread.comments.len(), 2, "the refresh shows the reply");
        assert!(!review.is_pending("added"));
        assert_eq!(review.draft("added"), "");
    });
    assert_eq!(fake.replies.borrow().len(), 1, "sent once");
}

#[gpui_kit::test]
fn a_refused_reply_keeps_its_draft_and_says_why(cx: &mut TestAppContext) {
    let (panel, fake) = open(
        cx,
        source(),
        vec![activity(vec![thread(
            "added",
            Some(5),
            PullRequestDiffSide::Right,
        )])],
    );
    *fake.write_error.borrow_mut() = Some(ReviewThreadError::AccessDenied(
        "The connection lacks source-control:write.".to_owned(),
    ));
    panel.update(cx, |panel, cx| {
        panel.set_review_reply_draft("added", "Unsent words", cx);
        panel.submit_review_reply("added", cx).expect("sent");
    });
    cx.run_until_parked();
    assert_eq!(draft(&panel, cx, "added"), "Unsent words");
    let error = thread_error(&panel, cx, "added").expect("the refusal shows");
    assert!(matches!(error, ReviewThreadError::AccessDenied(_)));
    assert!(error.to_string().contains("source-control:write"));
    // The threads stay on screen and the reply can be tried again.
    assert_eq!(row_above(&rows(&panel, cx), "added"), "L 0:4");
    *fake.write_error.borrow_mut() = None;
    panel.update(cx, |panel, cx| {
        panel.submit_review_reply("added", cx).expect("retry")
    });
    cx.run_until_parked();
    assert_eq!(draft(&panel, cx, "added"), "");
    assert_eq!(thread_error(&panel, cx, "added"), None);
}

#[gpui_kit::test]
fn a_moved_head_refuses_the_reply_unsent_and_keeps_the_draft(cx: &mut TestAppContext) {
    let (panel, fake) = open(
        cx,
        source(),
        vec![activity(vec![thread(
            "added",
            Some(5),
            PullRequestDiffSide::Right,
        )])],
    );
    *fake.heads.borrow_mut() = VecDeque::from([MOVED.to_owned()]);
    panel.update(cx, |panel, cx| {
        panel.set_review_reply_draft("added", "Keep me", cx);
        panel.submit_review_reply("added", cx).expect("started");
    });
    cx.run_until_parked();
    assert_eq!(fake.writes(), 0, "nothing is written against a moved head");
    assert_eq!(draft(&panel, cx, "added"), "Keep me");
    assert!(matches!(
        thread_error(&panel, cx, "added"),
        Some(ReviewThreadError::RevisionChanged(_))
    ));
    panel.read_with(cx, |panel, _| {
        let review = panel.review_threads().expect("review");
        assert!(matches!(
            review.load_state(),
            ThreadsLoad::Failed(ReviewThreadError::RevisionChanged(_))
        ));
    });
    // The threads leave the rows and the status asks for a reload.
    let rows = rows(&panel, cx);
    assert!(rows.iter().all(|row| !row.starts_with("T ")), "{rows:?}");
    assert!(rows.contains(&"status".to_owned()));
}

#[gpui_kit::test]
fn a_reply_finishing_after_a_reload_never_overwrites_the_newer_threads(cx: &mut TestAppContext) {
    let (panel, fake) = open(
        cx,
        source(),
        vec![activity(vec![thread(
            "added",
            Some(5),
            PullRequestDiffSide::Right,
        )])],
    );
    let (release, gate) = oneshot::channel();
    *fake.gate.borrow_mut() = Some(gate);
    panel.update(cx, |panel, cx| {
        panel.set_review_reply_draft("added", "Slow reply", cx);
        panel.submit_review_reply("added", cx).expect("sent");
    });
    cx.run_until_parked();
    assert_eq!(fake.replies.borrow().len(), 1, "the reply is in flight");
    // The diff reloads meanwhile and finds a newer thread set.
    *fake.activities.borrow_mut() = VecDeque::from([
        activity(vec![thread("newer", Some(4), PullRequestDiffSide::Right)]),
        activity(vec![thread(
            "from-the-old-reply",
            Some(4),
            PullRequestDiffSide::Right,
        )]),
    ]);
    panel.update(cx, |panel, cx| panel.reload(cx));
    cx.run_until_parked();
    assert!(rows(&panel, cx).contains(&"T newer".to_owned()));
    let _ = release.send(());
    cx.run_until_parked();
    let rows = rows(&panel, cx);
    assert!(rows.contains(&"T newer".to_owned()), "{rows:?}");
    assert!(
        !rows.contains(&"T from-the-old-reply".to_owned()),
        "{rows:?}"
    );
    panel.read_with(cx, |panel, _| {
        assert!(
            !panel
                .review_threads()
                .is_some_and(|review| review.is_pending("added"))
        );
    });
}

#[gpui_kit::test]
fn resolving_follows_the_provider_permission(cx: &mut TestAppContext) {
    let mut locked = thread("locked", Some(5), PullRequestDiffSide::Right);
    locked.can_resolve = Some(false);
    let mut resolved = thread("open", Some(3), PullRequestDiffSide::Left);
    resolved.is_resolved = true;
    let (panel, fake) = open(
        cx,
        source(),
        vec![
            activity(vec![
                locked.clone(),
                thread("open", Some(3), PullRequestDiffSide::Left),
            ]),
            activity(vec![locked, resolved]),
        ],
    );
    let refused = panel.update(cx, |panel, cx| {
        panel.set_review_thread_resolved("locked", true, cx)
    });
    assert_eq!(refused, Err(ReviewThreadError::NotPermitted));
    assert_eq!(
        thread_error(&panel, cx, "locked"),
        Some(ReviewThreadError::NotPermitted)
    );
    panel.update(cx, |panel, cx| {
        panel
            .set_review_thread_resolved("open", true, cx)
            .expect("permitted");
    });
    cx.run_until_parked();
    assert_eq!(
        fake.resolutions.borrow().len(),
        1,
        "only the permitted one is sent"
    );
    let sent = fake.resolutions.borrow()[0].clone();
    assert_eq!(sent.thread_id, "open");
    assert!(sent.resolved);
    assert_eq!(sent.allow_stale, Some(false));
    assert_eq!(sent.expected_account_id.as_deref(), Some("acct-1"));
    panel.read_with(cx, |panel, _| {
        let layout = panel
            .review_threads()
            .and_then(|r| r.layout())
            .expect("layout");
        assert!(
            layout.thread("open").expect("thread").is_resolved,
            "refreshed"
        );
    });
}

#[gpui_kit::test]
fn without_a_provider_account_nothing_is_written(cx: &mut TestAppContext) {
    let mut anonymous = source();
    anonymous.expected_account_id = None;
    let (panel, fake) = open(
        cx,
        anonymous,
        vec![activity(vec![thread(
            "added",
            Some(5),
            PullRequestDiffSide::Right,
        )])],
    );
    let reply = panel.update(cx, |panel, cx| {
        panel.set_review_reply_draft("added", "hello", cx);
        panel.submit_review_reply("added", cx)
    });
    assert_eq!(reply, Err(ReviewThreadError::NoAccount));
    let resolve = panel.update(cx, |panel, cx| {
        panel.set_review_thread_resolved("added", true, cx)
    });
    assert_eq!(resolve, Err(ReviewThreadError::NoAccount));
    cx.run_until_parked();
    assert_eq!(fake.writes(), 0);
    assert_eq!(draft(&panel, cx, "added"), "hello");
}

#[gpui_kit::test]
fn more_comments_load_onto_their_thread(cx: &mut TestAppContext) {
    let mut paged = thread("added", Some(5), PullRequestDiffSide::Right);
    paged.next_comments_cursor = Some("cursor-1".to_owned());
    paged.comment_count = Some(2);
    let (panel, fake) = open(cx, source(), vec![activity(vec![paged])]);
    fake.pages
        .borrow_mut()
        .push_back(PullRequestThreadCommentsResult {
            comments: vec![comment("added-c1"), comment("added-c2")],
            next_cursor: None,
            hidden_count: None,
        });
    panel.update(cx, |panel, cx| {
        panel
            .load_more_review_comments("added", cx)
            .expect("has a page");
    });
    cx.run_until_parked();
    let input = fake.page_inputs.borrow()[0].clone();
    assert_eq!(input.cursor, "cursor-1");
    assert_eq!(input.allow_stale, Some(false));
    panel.read_with(cx, |panel, _| {
        let thread = panel
            .review_threads()
            .and_then(|r| r.layout())
            .and_then(|l| l.thread("added"))
            .expect("thread");
        let ids: Vec<_> = thread.comments.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["added-c1", "added-c2"]);
        assert_eq!(thread.next_comments_cursor, None);
    });
    let again = panel.update(cx, |panel, cx| panel.load_more_review_comments("added", cx));
    assert_eq!(again, Err(ReviewThreadError::NoMoreComments));
}

#[gpui_kit::test]
fn closing_the_pull_request_drops_its_threads_and_a_plain_diff_loads_none(cx: &mut TestAppContext) {
    let (panel, fake) = open(
        cx,
        source(),
        vec![activity(vec![thread(
            "added",
            Some(5),
            PullRequestDiffSide::Right,
        )])],
    );
    panel.update(cx, |panel, cx| panel.close_pull_request_diff(cx));
    panel.read_with(cx, |panel, _| {
        assert!(panel.review_threads().is_none());
        assert!(
            panel
                .review_rows_for_test()
                .iter()
                .all(|row| !row.starts_with("T "))
        );
    });
    let calls = fake.calls.borrow().len();
    // A pull request diff opened without a threads loader reads no threads.
    panel.update(cx, |panel, cx| {
        panel
            .open_pull_request_diff(source(), contents_loader(), cx)
            .expect("opens");
    });
    cx.run_until_parked();
    assert_eq!(fake.calls.borrow().len(), calls);
    panel.read_with(cx, |panel, _| {
        assert!(panel.review_threads().is_none());
        assert!(
            panel
                .review_rows_for_test()
                .iter()
                .any(|row| row.starts_with("L "))
        );
    });
}

#[gpui_kit::test]
fn thread_cards_render_with_their_reply_field_in_both_views(cx: &mut TestAppContext) {
    use gpui_kit::px;
    use gpui_kit::test::TestWindowExt as _;
    let fake = Rc::new(Fake::default());
    fake.activities
        .borrow_mut()
        .push_back(activity(mixed_threads()));
    let (window, panel) = cx.update(|cx| {
        gpui_kit::init(cx);
        gpui_kit::open_window(Default::default(), cx, |_, cx| {
            cx.new(|_| DiffPanel::new(tokens(), None))
        })
        .expect("test window opens")
    });
    let loader = PullRequestThreadsLoader::new(FakeConnServer(Rc::clone(&fake)));
    panel.update(cx, |panel, cx| {
        panel.set_active(true, cx);
        panel
            .open_pull_request_review(source(), contents_loader(), Some(loader), cx)
            .expect("opens");
    });
    cx.run_until_parked();
    panel.update(cx, |panel, cx| {
        panel.set_review_reply_draft("added", "Draft text", cx)
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert_card_corners(window, "panel.diff.thread.added");
        assert!(window.find("panel.diff.thread.added").bounds().size.width > px(0.0));
        assert!(
            window
                .find("panel.diff.thread.added.reply-send")
                .bounds()
                .size
                .width
                > px(0.0)
        );
        assert!(
            window
                .find("panel.diff.thread.added.resolve")
                .bounds()
                .size
                .width
                > px(0.0)
        );
    })
    .expect("renders unified");
    panel.read_with(cx, |panel, cx| {
        let (input, _) = panel.reply_inputs.get("added").expect("a reply field");
        assert_eq!(
            input.read(cx).value().as_ref(),
            "Draft text",
            "the draft shows"
        );
    });
    panel.update(cx, |panel, cx| panel.toggle_view_mode(cx));
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("panel.diff.thread.added").bounds().size.width > px(0.0));
    })
    .expect("renders split");
    // A refused reply leaves the typed text in its field.
    *fake.write_error.borrow_mut() = Some(ReviewThreadError::Failed("offline".to_owned()));
    panel.update(cx, |panel, cx| {
        panel.submit_review_reply("added", cx).expect("sent")
    });
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| window.render_frame(cx))
        .expect("renders after the refusal");
    panel.read_with(cx, |panel, cx| {
        let (input, _) = panel.reply_inputs.get("added").expect("kept");
        assert_eq!(input.read(cx).value().as_ref(), "Draft text");
    });
}
