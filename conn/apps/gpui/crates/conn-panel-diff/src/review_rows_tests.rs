//! The Diff panel's new inline comments and review card: gutter clicks in unified and split
//! views, verdict submission, the duplicate guard, failed submissions, late outcomes and drafts
//! whose line left the diff.

use std::cell::RefCell;
use std::rc::Rc;

use conn_contract::{
    PullRequestActivity, PullRequestRef, PullRequestThreadCommentsInput,
    PullRequestThreadCommentsResult, PullRequestThreadReplyInput, PullRequestThreadResolutionInput,
    ReviewDiffFileContentsResult,
};
use conn_state::review_coordinates::{ReviewLinePosition, ReviewSide};
use conn_theme::Tokens;
use futures::channel::oneshot;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext, px};
use serde_json::{Value, json};

use crate::review_submit::{
    DraftDetached, PullRequestKey, PullRequestReviewClient, PullRequestReviewHub, ReviewHubFuture,
    ReviewSubmitError, ReviewVerdict,
};
use crate::review_threads::{
    CurrentRevision, PullRequestThreadsConnServer, PullRequestThreadsLoader, ReviewThreadError,
    ReviewThreadFuture,
};
use crate::{DiffPanel, PullRequestContentsLoader, PullRequestDiffError, PullRequestDiffSource};

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MOVED: &str = "cccccccccccccccccccccccccccccccccccccccc";

fn source() -> PullRequestDiffSource {
    crate::review_submit::tests::source()
}

fn tokens() -> Tokens {
    let theme = conn_theme::theme_by_id("dark-ocean").expect("dark-ocean is built in");
    Tokens::derive(&theme)
}

/// Conn Server: the current head, and how many times threads were read.
#[derive(Default)]
struct ConnServer {
    head: RefCell<Option<String>>,
    activities: RefCell<usize>,
}

struct Threads(Rc<ConnServer>);

impl PullRequestThreadsConnServer for Threads {
    fn revision(&self, _input: PullRequestRef) -> ReviewThreadFuture<CurrentRevision> {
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
        *self.0.activities.borrow_mut() += 1;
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

/// Hub: every review it was sent, answered when the test releases it.
#[derive(Default)]
struct Hub {
    reviews: RefCell<Vec<(String, i64, Value)>>,
    answers: RefCell<Vec<Option<oneshot::Sender<Result<(), ReviewSubmitError>>>>>,
}

impl Hub {
    fn answer(&self, index: usize, result: Result<(), ReviewSubmitError>) {
        let tx = self.answers.borrow_mut()[index]
            .take()
            .expect("each review is answered once");
        let _ = tx.send(result);
    }
}

struct HubClient(Rc<Hub>);

impl PullRequestReviewHub for HubClient {
    fn resolve_project(&self, _host: &str, _repo: &str, _number: i64) -> ReviewHubFuture<String> {
        Box::pin(async { Ok("conn".to_owned()) })
    }

    fn submit_review(&self, project: &str, number: i64, payload: Value) -> ReviewHubFuture<()> {
        self.0
            .reviews
            .borrow_mut()
            .push((project.to_owned(), number, payload));
        let (tx, rx) = oneshot::channel();
        self.0.answers.borrow_mut().push(Some(tx));
        Box::pin(async move {
            rx.await
                .unwrap_or_else(|_| Err(ReviewSubmitError::Failed("dropped".to_owned())))
        })
    }
}

/// Contents whose new line 5 reads `new_five`.
fn contents_loader(new_five: Rc<RefCell<String>>) -> PullRequestContentsLoader {
    PullRequestContentsLoader::new(move |_| {
        let old: String = (1..=20).map(|n| format!("line {n}\n")).collect();
        let new = old
            .replace("line 5\n", &format!("{}\n", new_five.borrow()))
            .replace("line 15\n", "");
        Box::pin(async move {
            Ok::<_, PullRequestDiffError>(ReviewDiffFileContentsResult {
                old_contents: old,
                new_contents: new,
            })
        })
    })
}

struct Fixture {
    window: AnyWindowHandle,
    panel: Entity<DiffPanel>,
    conn_server: Rc<ConnServer>,
    hub: Rc<Hub>,
    new_five: Rc<RefCell<String>>,
}

impl Fixture {
    fn open(&self, cx: &mut TestAppContext, source: PullRequestDiffSource) {
        let threads = PullRequestThreadsLoader::new(Threads(Rc::clone(&self.conn_server)));
        let loader = contents_loader(Rc::clone(&self.new_five));
        let client = PullRequestReviewClient::new(HubClient(Rc::clone(&self.hub)));
        self.panel.update(cx, |panel, cx| {
            panel
                .open_pull_request_review(source, loader, Some(threads), cx)
                .expect("opens");
            panel.set_pull_request_review_client(Some(client), cx);
        });
        cx.run_until_parked();
    }

    fn render(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| window.render_frame(cx))
            .expect("renders");
    }

    fn shown(&self, cx: &mut TestAppContext, id: &str) -> bool {
        let id = id.to_owned();
        cx.update_window(self.window, move |_, window, cx| {
            window.render_frame(cx);
            window
                .find(gpui_kit::SharedString::from(id))
                .bounds()
                .size
                .width
                > px(0.0)
        })
        .expect("renders")
    }

    fn click(&self, cx: &mut TestAppContext, id: &str) {
        let id = id.to_owned();
        cx.update_window(self.window, move |_, window, cx| {
            window.render_frame(cx);
            window.click(gpui_kit::SharedString::from(id), cx);
        })
        .expect("clicks");
        cx.run_until_parked();
    }

    fn rows(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.panel
            .read_with(cx, |panel, _| panel.review_rows_for_test())
    }

    fn submit(
        &self,
        cx: &mut TestAppContext,
        verdict: ReviewVerdict,
    ) -> Result<(), ReviewSubmitError> {
        let result = self.panel.update(cx, |panel, cx| {
            panel.submit_pull_request_review(verdict, cx)
        });
        cx.run_until_parked();
        result
    }

    fn drafts(&self, cx: &mut TestAppContext) -> Vec<(u64, String, Option<DraftDetached>)> {
        self.panel.read_with(cx, |panel, _| {
            panel
                .pull_request_review()
                .map(|review| {
                    review
                        .drafts()
                        .iter()
                        .map(|d| (d.id, d.body.clone(), d.detached))
                        .collect()
                })
                .unwrap_or_default()
        })
    }
}

fn fixture(cx: &mut TestAppContext) -> Fixture {
    let (window, panel) = cx.update(|cx| {
        gpui_kit::init(cx);
        gpui_kit::open_window(Default::default(), cx, |_, cx| {
            cx.new(|_| DiffPanel::new(tokens(), None))
        })
        .expect("test window opens")
    });
    panel.update(cx, |panel, cx| panel.set_active(true, cx));
    let f = Fixture {
        window,
        panel,
        conn_server: Rc::new(ConnServer::default()),
        hub: Rc::new(Hub::default()),
        new_five: Rc::new(RefCell::new("line five".to_owned())),
    };
    f.open(cx, source());
    f
}

/// The row right above the first `D id`.
fn row_above_draft(rows: &[String], id: u64) -> String {
    let at = rows
        .iter()
        .position(|row| *row == format!("D {id}"))
        .unwrap_or_else(|| panic!("draft {id} is placed: {rows:?}"));
    rows[at - 1].clone()
}

#[gpui_kit::test]
fn a_gutter_click_drafts_on_unified_and_split_lines(cx: &mut TestAppContext) {
    let f = fixture(cx);
    // Unified: the added new line 5 is row 4 of the only changed hunk.
    f.click(cx, "panel.diff.comment.0.4.right");
    let rows = f.rows(cx);
    assert_eq!(row_above_draft(&rows, 1), "L 0:4");
    assert!(f.shown(cx, "panel.diff.draft.1"));
    assert!(f.shown(cx, "panel.diff.draft.1.discard"));
    assert!(f.shown(cx, "panel-diff-review"));
    for verdict in ["comment", "request-changes", "approve"] {
        assert!(
            f.shown(cx, &format!("panel.diff.review.{verdict}")),
            "{verdict}"
        );
    }
    cx.update_window(f.window, |_, window, _| {
        for id in ["panel.diff.draft.1", "panel-diff-review"] {
            crate::thread_rows::tests::assert_card_corners(window, id);
        }
    })
    .expect("renders");
    // Typing lands in the draft.
    f.panel.update(cx, |panel, cx| {
        panel.set_review_draft_body(1, "Rename this", cx)
    });
    f.render(cx);

    // Split: the removed old line 5 sits on the left of the same split row.
    f.panel.update(cx, |panel, cx| panel.toggle_view_mode(cx));
    assert_eq!(row_above_draft(&f.rows(cx), 1), "S 0:3/4");
    f.click(cx, "panel.diff.comment.0.3.left");
    let review = f.panel.read_with(cx, |panel, _| {
        let review = panel.pull_request_review().expect("a review");
        review
            .drafts()
            .iter()
            .map(|d| (d.id, d.path.clone(), d.position, d.head_sha.clone()))
            .collect::<Vec<_>>()
    });
    assert_eq!(
        review,
        [
            (
                1,
                "src/lib.rs".to_owned(),
                ReviewLinePosition {
                    line: 5,
                    side: ReviewSide::Right
                },
                HEAD.to_owned()
            ),
            (
                2,
                "src/lib.rs".to_owned(),
                ReviewLinePosition {
                    line: 5,
                    side: ReviewSide::Left
                },
                HEAD.to_owned()
            ),
        ]
    );
    assert!(f.shown(cx, "panel.diff.draft.2"));
    // The typed text is still in its field after the view switch.
    f.panel.read_with(cx, |panel, cx| {
        let (input, _) = panel.draft_inputs.get(&1).expect("draft field");
        assert_eq!(input.read(cx).value().as_ref(), "Rename this");
    });

    // A file read without a provider account offers no gutter at all.
    let mut anonymous = source();
    anonymous.expected_account_id = None;
    anonymous.number = 900;
    f.open(cx, anonymous);
    f.panel.read_with(cx, |panel, _| {
        assert!(!panel.review_line_commentable_for_test(0, 4, ReviewSide::Right));
    });
}

#[gpui_kit::test]
fn submitting_blocks_duplicates_keeps_drafts_on_failure_and_refreshes_on_success(
    cx: &mut TestAppContext,
) {
    let f = fixture(cx);
    let id = f
        .panel
        .update(cx, |panel, cx| {
            panel.add_review_draft(0, 4, ReviewSide::Right, cx)
        })
        .expect("drafts");
    f.panel.update(cx, |panel, cx| {
        panel.set_review_draft_body(id, "Rename this", cx)
    });
    f.render(cx);

    f.submit(cx, ReviewVerdict::Comment).expect("starts");
    assert_eq!(f.hub.reviews.borrow().len(), 1);
    // A second click while the first is out sends nothing.
    assert_eq!(
        f.submit(cx, ReviewVerdict::Approve),
        Err(ReviewSubmitError::Busy)
    );
    f.click(cx, "panel.diff.review.approve");
    assert_eq!(f.hub.reviews.borrow().len(), 1, "no duplicate submission");
    // The draft cannot change while it is out.
    f.panel
        .update(cx, |panel, cx| panel.discard_review_draft(id, cx));
    assert_eq!(f.drafts(cx).len(), 1);

    f.hub
        .answer(0, Err(ReviewSubmitError::Failed("Hub is down".to_owned())));
    cx.run_until_parked();
    assert_eq!(f.drafts(cx), [(id, "Rename this".to_owned(), None)]);
    assert!(f.shown(cx, "panel-diff-review-error"));
    f.panel.read_with(cx, |panel, cx| {
        let (input, _) = panel.draft_inputs.get(&id).expect("draft field kept");
        assert_eq!(input.read(cx).value().as_ref(), "Rename this");
    });

    // Retry through the button; Hub accepts it and the threads refresh.
    let reads = *f.conn_server.activities.borrow();
    f.click(cx, "panel.diff.review.comment");
    assert_eq!(f.hub.reviews.borrow().len(), 2);
    let (project, number, payload) = f.hub.reviews.borrow()[1].clone();
    assert_eq!((project.as_str(), number), ("conn", 715));
    assert_eq!(
        payload,
        json!({
            "verdict": "comment",
            "body": "",
            "commitId": HEAD,
            "comments": [{ "path": "src/lib.rs", "body": "Rename this", "line": 5, "side": "RIGHT" }],
        })
    );
    f.hub.answer(1, Ok(()));
    cx.run_until_parked();
    assert!(f.drafts(cx).is_empty());
    assert!(
        *f.conn_server.activities.borrow() > reads,
        "threads refreshed"
    );
    assert!(f.shown(cx, "panel-diff-review-done"));
    assert!(f.rows(cx).iter().all(|row| !row.starts_with("D ")));

    // A bare approval, no comments.
    f.submit(cx, ReviewVerdict::Approve).expect("approves");
    let (_, _, payload) = f.hub.reviews.borrow()[2].clone();
    assert_eq!(
        payload,
        json!({ "verdict": "approve", "body": "", "commitId": HEAD, "comments": [] })
    );
    f.hub.answer(2, Ok(()));
    cx.run_until_parked();
    f.panel.read_with(cx, |panel, _| {
        assert_eq!(
            panel.pull_request_review().and_then(|r| r.submitted()),
            Some(ReviewVerdict::Approve)
        );
    });
}

#[gpui_kit::test]
fn a_late_outcome_never_lands_on_another_pull_request(cx: &mut TestAppContext) {
    let f = fixture(cx);
    let first_key = f.panel.read_with(cx, |panel, _| {
        PullRequestKey::of(panel.pull_request_source().expect("shown"))
    });
    let id = f
        .panel
        .update(cx, |panel, cx| {
            panel.add_review_draft(0, 4, ReviewSide::Right, cx)
        })
        .expect("drafts");
    f.panel.update(cx, |panel, cx| {
        panel.set_review_draft_body(id, "First PR", cx)
    });
    f.submit(cx, ReviewVerdict::Comment).expect("starts");

    // Another pull request opens before Hub answers, with its own draft.
    let mut other = source();
    other.number = 716;
    f.open(cx, other);
    let other_id = f
        .panel
        .update(cx, |panel, cx| {
            panel.add_review_draft(0, 4, ReviewSide::Right, cx)
        })
        .expect("drafts on the other pull request");
    f.panel.update(cx, |panel, cx| {
        panel.set_review_draft_body(other_id, "Second PR", cx)
    });
    let threads_before = f.panel.read_with(cx, |panel, _| {
        panel.review_threads().map(|r| r.load_state().clone())
    });

    f.hub.answer(0, Ok(()));
    cx.run_until_parked();
    f.panel.read_with(cx, |panel, _| {
        let shown = panel.pull_request_review().expect("the second review");
        assert_eq!(shown.drafts().len(), 1, "the late answer left it alone");
        assert_eq!(shown.submitted(), None);
        assert_eq!(shown.in_flight(), None);
        assert_eq!(
            panel.review_threads().map(|r| r.load_state().clone()),
            threads_before
        );
        // The first pull request's review was posted, so its draft is gone there.
        let first = panel.pull_request_review_of(&first_key).expect("kept");
        assert!(first.drafts().is_empty());
        assert_eq!(first.submitted(), Some(ReviewVerdict::Comment));
    });
    f.render(cx);
}

#[gpui_kit::test]
fn a_draft_whose_line_left_the_diff_is_kept_on_the_review_card(cx: &mut TestAppContext) {
    let f = fixture(cx);
    let id = f
        .panel
        .update(cx, |panel, cx| {
            panel.add_review_draft(0, 4, ReviewSide::Right, cx)
        })
        .expect("drafts");
    f.panel.update(cx, |panel, cx| {
        panel.set_review_draft_body(id, "Keep me", cx)
    });

    // The pull request moved: Conn Server reports the new head and line 5 now reads otherwise.
    *f.conn_server.head.borrow_mut() = Some(MOVED.to_owned());
    // Submitting against the old pin is refused before Hub hears of it.
    f.submit(cx, ReviewVerdict::Comment).expect("starts");
    f.panel.read_with(cx, |panel, _| {
        assert!(matches!(
            panel.pull_request_review().and_then(|r| r.error()),
            Some(ReviewSubmitError::RevisionChanged(_))
        ));
    });
    assert!(f.hub.reviews.borrow().is_empty());
    assert!(f.shown(cx, "panel.diff.review.reload"));
    assert_eq!(f.drafts(cx), [(id, "Keep me".to_owned(), None)]);

    *f.new_five.borrow_mut() = "line FIVE".to_owned();
    f.open(
        cx,
        PullRequestDiffSource {
            head_sha: MOVED.to_owned(),
            ..source()
        },
    );
    assert_eq!(
        f.drafts(cx),
        [(id, "Keep me".to_owned(), Some(DraftDetached::LineGone))]
    );
    assert!(f.rows(cx).iter().all(|row| !row.starts_with("D ")));
    assert!(f.shown(cx, &format!("panel.diff.review.draft.{id}")));
    assert_eq!(
        f.submit(cx, ReviewVerdict::Comment),
        Err(ReviewSubmitError::DraftsNeedAttention(1))
    );
    f.click(cx, &format!("panel.diff.review.draft.{id}.discard"));
    assert!(f.drafts(cx).is_empty());
}
