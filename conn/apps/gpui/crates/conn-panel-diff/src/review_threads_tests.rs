use std::cell::RefCell;
use std::collections::VecDeque;

use conn_contract::ReviewDiffFileContentsResult;
use futures::executor::block_on;

use super::*;

const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const MOVED: &str = "cccccccccccccccccccccccccccccccccccccccc";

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

/// Lines 1..=20; line 5 replaced and line 15 deleted, so the diff shows two hunks.
fn file_of(source: &PullRequestDiffSource) -> DiffFile {
    let old: String = (1..=20).map(|n| format!("line {n}\n")).collect();
    let new = old
        .replace("line 5\n", "line five\n")
        .replace("line 15\n", "");
    source.diff_file(&ReviewDiffFileContentsResult {
        old_contents: old,
        new_contents: new,
    })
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

fn thread_on(
    id: &str,
    path: &str,
    line: Option<i64>,
    side: PullRequestDiffSide,
) -> PullRequestReviewThread {
    PullRequestReviewThread {
        id: id.to_owned(),
        path: path.to_owned(),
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

#[derive(Default)]
struct Fake {
    /// Head SHAs `pullRequests.detail` answers in turn; the last repeats.
    heads: RefCell<VecDeque<String>>,
    activities: RefCell<VecDeque<PullRequestActivity>>,
    pages: RefCell<VecDeque<PullRequestThreadCommentsResult>>,
    write_error: RefCell<Option<ReviewThreadError>>,
    calls: RefCell<Vec<String>>,
    replies: RefCell<Vec<PullRequestThreadReplyInput>>,
    resolutions: RefCell<Vec<PullRequestThreadResolutionInput>>,
    page_inputs: RefCell<Vec<PullRequestThreadCommentsInput>>,
}

struct FakeConnServer(Rc<Fake>);

impl PullRequestThreadsConnServer for FakeConnServer {
    fn revision(&self, input: PullRequestRef) -> ReviewThreadFuture<CurrentRevision> {
        assert_eq!(input.allow_stale, Some(false));
        let fake = &self.0;
        fake.calls.borrow_mut().push("detail".to_owned());
        let mut heads = fake.heads.borrow_mut();
        let head = if heads.len() > 1 {
            heads.pop_front()
        } else {
            heads.front().cloned()
        }
        .unwrap_or_else(|| HEAD.to_owned());
        Box::pin(async move {
            Ok(CurrentRevision {
                base_sha: Some(BASE.to_uppercase()),
                head_sha: Some(head),
            })
        })
    }

    fn activity(&self, input: PullRequestRef) -> ReviewThreadFuture<PullRequestActivity> {
        assert_eq!(input.expected_account_id.as_deref(), Some("acct-1"));
        self.0.calls.borrow_mut().push("activity".to_owned());
        let activity = self
            .0
            .activities
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| activity(vec![]));
        Box::pin(async move { Ok(activity) })
    }

    fn thread_comments(
        &self,
        input: PullRequestThreadCommentsInput,
    ) -> ReviewThreadFuture<PullRequestThreadCommentsResult> {
        self.0.calls.borrow_mut().push("threadComments".to_owned());
        self.0.page_inputs.borrow_mut().push(input);
        let page = self.0.pages.borrow_mut().pop_front();
        Box::pin(async move { page.ok_or_else(|| ReviewThreadError::Failed("no page".to_owned())) })
    }

    fn reply_to_thread(&self, input: PullRequestThreadReplyInput) -> ReviewThreadFuture<()> {
        self.0.calls.borrow_mut().push("replyToThread".to_owned());
        self.0.replies.borrow_mut().push(input);
        let error = self.0.write_error.borrow().clone();
        Box::pin(async move { error.map_or(Ok(()), Err) })
    }

    fn set_thread_resolution(
        &self,
        input: PullRequestThreadResolutionInput,
    ) -> ReviewThreadFuture<()> {
        self.0
            .calls
            .borrow_mut()
            .push("setThreadResolution".to_owned());
        self.0.resolutions.borrow_mut().push(input);
        let error = self.0.write_error.borrow().clone();
        Box::pin(async move { error.map_or(Ok(()), Err) })
    }
}

fn conn_server() -> (Rc<Fake>, PullRequestThreadsLoader) {
    let fake = Rc::new(Fake::default());
    (
        Rc::clone(&fake),
        PullRequestThreadsLoader::new(FakeConnServer(Rc::clone(&fake))),
    )
}

fn loaded_state(loader: &PullRequestThreadsLoader) -> ReviewThreadsState {
    let mut state = ReviewThreadsState::new(source());
    let ticket = state.begin_load();
    let result = block_on(loader.load(&source(), &file_of(&source())));
    assert!(state.finish_load(ticket, result));
    state
}

#[test]
fn current_threads_on_shown_lines_are_placed_exactly() {
    let source = source();
    let file = file_of(&source);
    let layout = place_threads(
        &source,
        &file,
        &[
            thread_on("added", "src/lib.rs", Some(5), PullRequestDiffSide::Right),
            thread_on("removed", "src/lib.rs", Some(5), PullRequestDiffSide::Left),
            thread_on(
                "context-left",
                "src/lib.rs",
                Some(3),
                PullRequestDiffSide::Left,
            ),
            thread_on("deleted", "src/lib.rs", Some(15), PullRequestDiffSide::Left),
            thread_on(
                "other-file",
                "src/other.rs",
                Some(5),
                PullRequestDiffSide::Right,
            ),
        ],
        false,
    );
    let placed: Vec<_> = layout
        .placed
        .iter()
        .map(|p| {
            (
                p.thread.id.as_str(),
                p.anchor.position.line,
                p.anchor.position.side,
            )
        })
        .collect();
    assert_eq!(
        placed,
        vec![
            ("added", 5, ReviewSide::Right),
            ("removed", 5, ReviewSide::Left),
            ("context-left", 3, ReviewSide::Left),
            ("deleted", 15, ReviewSide::Left),
        ]
    );
    assert!(
        layout.unplaced.is_empty(),
        "threads on other files are not this file's"
    );
    for placed in &layout.placed {
        let row = &file.hunks[placed.anchor.hunk].lines[placed.anchor.row];
        let line = match placed.anchor.position.side {
            ReviewSide::Left => row.old_line,
            ReviewSide::Right => row.new_line,
        };
        assert_eq!(line, Some(placed.anchor.position.line));
    }
    assert_eq!(layout.at(1, layout.placed[3].anchor.row).count(), 1);
}

#[test]
fn outdated_missing_line_range_and_renamed_threads_are_never_guessed() {
    let source = source();
    let file = file_of(&source);
    let mut outdated = thread_on(
        "outdated",
        "src/lib.rs",
        Some(5),
        PullRequestDiffSide::Right,
    );
    outdated.is_outdated = true;
    let layout = place_threads(
        &source,
        &file,
        &[
            outdated,
            thread_on("hidden", "src/lib.rs", Some(11), PullRequestDiffSide::Right),
            thread_on(
                "beyond",
                "src/lib.rs",
                Some(400),
                PullRequestDiffSide::Right,
            ),
            thread_on("range-only", "src/lib.rs", None, PullRequestDiffSide::Right),
            thread_on("zero", "src/lib.rs", Some(0), PullRequestDiffSide::Right),
        ],
        true,
    );
    assert!(layout.placed.is_empty());
    assert!(layout.truncated);
    let reasons: Vec<_> = layout
        .unplaced
        .iter()
        .map(|u| (u.thread.id.as_str(), u.reason.clone()))
        .collect();
    assert_eq!(
        reasons,
        vec![
            ("outdated", UnplacedReason::Outdated),
            ("hidden", UnplacedReason::LineNotInDiff),
            ("beyond", UnplacedReason::LineNotInDiff),
            ("range-only", UnplacedReason::NoLine),
            ("zero", UnplacedReason::NoLine),
        ]
    );

    // A renamed file: threads on the head path place; on the base path they do not.
    let mut renamed = source.clone();
    renamed.change_type = ReviewDiffChangeType::RenameChanged;
    renamed.new_path = "src/moved.rs".to_owned();
    let file = file_of(&renamed);
    let layout = place_threads(
        &renamed,
        &file,
        &[
            thread_on("head", "src/moved.rs", Some(5), PullRequestDiffSide::Right),
            thread_on("base", "src/lib.rs", Some(5), PullRequestDiffSide::Left),
        ],
        false,
    );
    assert_eq!(layout.placed.len(), 1);
    assert_eq!(layout.placed[0].thread.id, "head");
    assert_eq!(layout.unplaced[0].reason, UnplacedReason::RenamedFile);

    // A binary file has no rows: the mapper is never bypassed.
    let binary = source.binary_file();
    let layout = place_threads(
        &source,
        &binary,
        &[thread_on(
            "bin",
            "src/lib.rs",
            Some(1),
            PullRequestDiffSide::Right,
        )],
        false,
    );
    assert_eq!(layout.unplaced[0].reason, UnplacedReason::LineNotInDiff);

    // An approximate file is refused by the mapper.
    let mut approximate = file_of(&source);
    approximate.is_approximate = true;
    let layout = place_threads(
        &source,
        &approximate,
        &[thread_on(
            "approx",
            "src/lib.rs",
            Some(5),
            PullRequestDiffSide::Right,
        )],
        false,
    );
    assert_eq!(
        layout.unplaced[0].reason,
        UnplacedReason::Refused(ReviewCoordinateRefusal::ApproximateFile)
    );
}

#[test]
fn a_load_is_fenced_by_the_pinned_revision_on_both_sides() {
    let (fake, loader) = conn_server();
    fake.activities
        .borrow_mut()
        .push_back(activity(vec![thread_on(
            "t1",
            "src/lib.rs",
            Some(5),
            PullRequestDiffSide::Right,
        )]));
    let layout = block_on(loader.load(&source(), &file_of(&source()))).expect("loads");
    assert_eq!(layout.placed.len(), 1);
    assert_eq!(*fake.calls.borrow(), ["detail", "activity", "detail"]);

    // The head moved while activity was read: nothing is placed.
    let (fake, loader) = conn_server();
    fake.heads
        .borrow_mut()
        .extend([HEAD.to_owned(), MOVED.to_owned()]);
    let error = block_on(loader.load(&source(), &file_of(&source()))).expect_err("refused");
    assert!(matches!(error, ReviewThreadError::RevisionChanged(_)));

    // Already moved: activity is never read.
    let (fake, loader) = conn_server();
    fake.heads.borrow_mut().push_back(MOVED.to_owned());
    let error = block_on(loader.load(&source(), &file_of(&source()))).expect_err("refused");
    assert!(matches!(error, ReviewThreadError::RevisionChanged(_)));
    assert_eq!(*fake.calls.borrow(), ["detail"]);
}

#[test]
fn comment_pages_follow_the_cursor_and_drop_stale_generations() {
    let (fake, loader) = conn_server();
    let mut paged = thread_on("t1", "src/lib.rs", Some(5), PullRequestDiffSide::Right);
    paged.comment_count = Some(3);
    paged.next_comments_cursor = Some("cur-1".to_owned());
    fake.activities
        .borrow_mut()
        .push_back(activity(vec![paged]));
    let mut state = loaded_state(&loader);

    fake.pages
        .borrow_mut()
        .push_back(PullRequestThreadCommentsResult {
            comments: vec![comment("t1-c1"), comment("t1-c2")],
            next_cursor: Some("cur-2".to_owned()),
            hidden_count: None,
        });
    let request = state.begin_comments_page("t1").expect("has a page");
    assert_eq!(request.cursor, "cur-1");
    let page = block_on(loader.comments_page(state.source(), &request));
    assert!(state.finish_comments_page(&request, page.clone()));
    assert!(
        !state.finish_comments_page(&request, page),
        "a page applies once"
    );
    let input = fake.page_inputs.borrow()[0].clone();
    assert_eq!(
        (input.cursor.as_str(), input.thread_id.as_str()),
        ("cur-1", "t1")
    );
    assert_eq!(input.allow_stale, Some(false));
    let thread = state.layout().and_then(|l| l.thread("t1")).expect("thread");
    let ids: Vec<_> = thread.comments.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, ["t1-c1", "t1-c2"], "duplicates are dropped");
    assert_eq!(thread.next_comments_cursor.as_deref(), Some("cur-2"));

    // A reload in between makes the page stale.
    fake.pages
        .borrow_mut()
        .push_back(PullRequestThreadCommentsResult {
            comments: vec![comment("t1-c3")],
            next_cursor: None,
            hidden_count: None,
        });
    let request = state.begin_comments_page("t1").expect("next page");
    let page = block_on(loader.comments_page(state.source(), &request));
    let _ = state.begin_load();
    assert!(!state.finish_comments_page(&request, page));

    // A thread with no cursor has nothing more.
    let (fake, loader) = conn_server();
    fake.activities
        .borrow_mut()
        .push_back(activity(vec![thread_on(
            "t2",
            "src/lib.rs",
            Some(5),
            PullRequestDiffSide::Right,
        )]));
    let state = loaded_state(&loader);
    assert_eq!(
        state.begin_comments_page("t2"),
        Err(ReviewThreadError::NoMoreComments)
    );
}

#[test]
fn a_reply_is_sent_fresh_and_refreshes_the_threads() {
    let (fake, loader) = conn_server();
    let first = thread_on("t1", "src/lib.rs", Some(5), PullRequestDiffSide::Right);
    let mut replied = first.clone();
    replied.comments.push(comment("t1-c2"));
    fake.activities
        .borrow_mut()
        .extend([activity(vec![first]), activity(vec![replied])]);
    let mut state = loaded_state(&loader);
    fake.calls.borrow_mut().clear();

    assert_eq!(state.begin_reply("t1"), Err(ReviewThreadError::EmptyReply));
    state.set_draft("t1", "  Fixed in the next commit. ".to_owned());
    let request = state.begin_reply("t1").expect("starts");
    assert_eq!(state.begin_reply("t1"), Err(ReviewThreadError::Busy));
    let outcome = block_on(loader.mutate(state.source(), &file_of(state.source()), &request));
    assert!(state.finish_mutation(&request, outcome));

    assert_eq!(
        *fake.calls.borrow(),
        ["detail", "replyToThread", "detail", "activity", "detail"]
    );
    let sent = fake.replies.borrow()[0].clone();
    assert_eq!(sent.allow_stale, Some(false));
    assert_eq!(sent.expected_account_id.as_deref(), Some("acct-1"));
    assert_eq!(sent.body, "Fixed in the next commit.");
    assert_eq!(state.draft("t1"), "", "an applied reply clears its draft");
    assert!(!state.is_pending("t1"));
    let thread = state.layout().and_then(|l| l.thread("t1")).expect("thread");
    assert_eq!(thread.comments.len(), 2, "the refresh shows the reply");
}

#[test]
fn a_moved_head_refuses_the_write_and_keeps_the_draft() {
    let (fake, loader) = conn_server();
    fake.activities
        .borrow_mut()
        .push_back(activity(vec![thread_on(
            "t1",
            "src/lib.rs",
            Some(5),
            PullRequestDiffSide::Right,
        )]));
    let mut state = loaded_state(&loader);
    fake.heads.borrow_mut().clear();
    fake.heads.borrow_mut().push_back(MOVED.to_owned());

    state.set_draft("t1", "Looks good".to_owned());
    let request = state.begin_reply("t1").expect("starts");
    let outcome = block_on(loader.mutate(state.source(), &file_of(state.source()), &request));
    assert!(matches!(
        outcome,
        MutationOutcome::Refused(ReviewThreadError::RevisionChanged(_))
    ));
    assert!(state.finish_mutation(&request, outcome));
    assert!(fake.replies.borrow().is_empty(), "nothing was written");
    assert_eq!(state.draft("t1"), "Looks good");
    assert!(matches!(
        state.error("t1"),
        Some(ReviewThreadError::RevisionChanged(_))
    ));
    assert!(matches!(
        state.load_state(),
        ThreadsLoad::Failed(ReviewThreadError::RevisionChanged(_))
    ));
    assert_eq!(
        state.begin_reply("t1"),
        Err(ReviewThreadError::Stale),
        "reload first"
    );
}

#[test]
fn a_stale_generation_drops_the_outcome_but_never_resends() {
    let (fake, loader) = conn_server();
    let t1 = thread_on("t1", "src/lib.rs", Some(5), PullRequestDiffSide::Right);
    fake.activities
        .borrow_mut()
        .extend([activity(vec![t1.clone()]), activity(vec![t1])]);
    let mut state = loaded_state(&loader);

    // Refused after a reload: the draft stays.
    state.set_draft("t1", "Kept".to_owned());
    let request = state.begin_reply("t1").expect("starts");
    let _ = state.begin_load();
    assert!(!state.finish_mutation(
        &request,
        MutationOutcome::Refused(ReviewThreadError::Failed("x".to_owned()))
    ));
    assert_eq!(state.draft("t1"), "Kept");

    // Applied after a rebind to a newer head of the same file: the sent draft is cleared, the
    // old refresh is dropped.
    let mut state = loaded_state(&loader);
    state.set_draft("t1", "Sent".to_owned());
    let request = state.begin_reply("t1").expect("starts");
    let mut moved = source();
    moved.head_sha = MOVED.to_owned();
    state.rebind(moved);
    assert!(!state.finish_mutation(
        &request,
        MutationOutcome::Applied {
            refreshed: Ok(ReviewThreadLayout::default())
        }
    ));
    assert_eq!(state.draft("t1"), "");
    assert_eq!(state.load_state(), &ThreadsLoad::Idle);
}

#[test]
fn permission_and_scope_refusals_surface_and_keep_the_draft() {
    let (fake, loader) = conn_server();
    let mut locked = thread_on("t1", "src/lib.rs", Some(5), PullRequestDiffSide::Right);
    locked.can_resolve = Some(false);
    let open = thread_on("t2", "src/lib.rs", Some(3), PullRequestDiffSide::Right);
    fake.activities
        .borrow_mut()
        .push_back(activity(vec![locked, open]));
    let mut state = loaded_state(&loader);

    assert_eq!(
        state.begin_set_resolved("t1", true),
        Err(ReviewThreadError::NotPermitted)
    );
    assert_eq!(state.error("t1"), Some(&ReviewThreadError::NotPermitted));

    // Conn Server refuses a connection without `source-control:write`.
    let denied =
        ReviewThreadError::from_client(&conn_client::ClientError::Rpc(serde_json::json!([{
            "_tag": "Fail",
            "error": {
                "_tag": "EnvironmentAuthorizationError",
                "message": "This connection may not change source control.",
                "requiredScope": "source-control:write",
            },
        }])));
    assert!(matches!(denied, ReviewThreadError::AccessDenied(_)));
    *fake.write_error.borrow_mut() = Some(denied.clone());
    state.set_draft("t2", "Draft".to_owned());
    let request = state.begin_reply("t2").expect("starts");
    let outcome = block_on(loader.mutate(state.source(), &file_of(state.source()), &request));
    assert!(state.finish_mutation(&request, outcome));
    assert_eq!(state.error("t2"), Some(&denied));
    assert_eq!(state.draft("t2"), "Draft");
    assert!(state.layout().is_some(), "the threads stay shown");

    let request = state.begin_set_resolved("t2", true).expect("starts");
    let outcome = block_on(loader.mutate(state.source(), &file_of(state.source()), &request));
    assert!(state.finish_mutation(&request, outcome));
    assert_eq!(state.error("t2"), Some(&denied));

    // Without a provider account nothing may be written.
    let mut anonymous = source();
    anonymous.expected_account_id = None;
    let mut state = loaded_state(&loader);
    state.rebind(anonymous.clone());
    let ticket = state.begin_load();
    assert!(state.finish_load(
        ticket,
        Ok(place_threads(
            &anonymous,
            &file_of(&anonymous),
            &[thread_on(
                "thread3",
                "src/lib.rs",
                Some(5),
                PullRequestDiffSide::Right
            )],
            false,
        ))
    ));
    state.set_draft("thread3", "Hi".to_owned());
    assert_eq!(
        state.begin_reply("thread3"),
        Err(ReviewThreadError::NoAccount)
    );
}

#[test]
fn resolving_sends_fresh_and_refreshes() {
    let (fake, loader) = conn_server();
    let open = thread_on("t1", "src/lib.rs", Some(5), PullRequestDiffSide::Right);
    let mut resolved = open.clone();
    resolved.is_resolved = true;
    fake.activities
        .borrow_mut()
        .extend([activity(vec![open]), activity(vec![resolved])]);
    let mut state = loaded_state(&loader);

    let request = state.begin_set_resolved("t1", true).expect("starts");
    let outcome = block_on(loader.mutate(state.source(), &file_of(state.source()), &request));
    assert!(state.finish_mutation(&request, outcome));
    let sent = fake.resolutions.borrow()[0].clone();
    assert_eq!((sent.allow_stale, sent.resolved), (Some(false), true));
    assert_eq!(sent.expected_account_id.as_deref(), Some("acct-1"));
    assert!(
        state
            .layout()
            .and_then(|l| l.thread("t1"))
            .is_some_and(|t| t.is_resolved)
    );
    assert_eq!(state.error("t1"), None);
}
