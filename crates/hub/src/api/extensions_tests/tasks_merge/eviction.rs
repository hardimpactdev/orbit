//! Recovery of Orbit's own pull requests from a merge conflict eviction: one more queue request per head and tip of
//! `main`, for clean work evicted after its predecessor failed and for a conflict GitHub never reports alike.

use orbit_extension::task_merge::MergeEvent;
use orbit_proto::instance_check::Commit;

use super::super::webhook::{SECRET, conflict_node_order, conflict_task, deliver_signed};
use super::*;

const CONFLICT: &str = "tasks.pr_merge.conflict";
const MANUAL: &str = "tasks.pr_merge.manually_dequeued";
const PENDING_REASON: &str = "tasks.pr_merge.dequeue_pending";
const RED: &str = "tasks.pr_merge.failed_check";
/// Tips of `main` past the base GitHub last tested the pull requests with.
const TIP: &str = "1111111111111111111111111111111111111111";
const NEXT_TIP: &str = "2222222222222222222222222222222222222222";

/// The spent re-entries as `(head, tip)`, oldest first.
async fn spent() -> Vec<(String, String)> {
    db::sql("SELECT head_sha, base_sha FROM task_conflict_reentries ORDER BY rowid")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
        .collect()
}

fn pair(head: &str, tip: &str) -> (String, String) {
    (head.to_owned(), tip.to_owned())
}

impl Orbit<'_> {
    fn count(&self) -> usize {
        let asked = enqueues(self.github);
        asked.iter().filter(|&&pr| pr == self.number).count()
    }

    async fn deliver(&self, event: &str, mut payload: Value) {
        payload["repository"] = json!({"full_name": "hardimpactdev/orbit"});
        deliver_signed(&self.s, event, &payload).await;
        self.settle().await;
    }

    async fn dequeued(&self, head: &str, reason: impl Into<Option<&str>>) {
        let reason = reason.into();
        let pull = json!({"number": self.number, "head": {"sha": head}});
        let payload = json!({"action": "dequeued", "reason": reason, "pull_request": pull});
        self.deliver("pull_request", payload).await;
    }

    /// A person queues the pull request on GitHub, and Orbit does not see it there.
    fn queued_unseen(&self) {
        let mut github = self.github.lock().unwrap();
        github.queued.push(self.number);
        github.queue_event(self.number, json!({"__typename": "AddedToMergeQueueEvent"}));
    }

    /// GitHub gives the newest removal its reason after all.
    fn explain(&self, reason: &str) {
        let mut github = self.github.lock().unwrap();
        let events = github.timeline.get_mut(&self.number).unwrap();
        events.last_mut().unwrap()["reason"] = json!(reason);
    }

    /// GitHub removes the pull request, without telling the Hub.
    fn evict(&self, reason: Option<&str>, named: Option<&str>) {
        let mut github = self.github.lock().unwrap();
        assert!(github.queued.contains(&self.number));
        github.evict(self.number, reason, named);
    }

    /// GitHub evicts the pull request for a conflict and says so.
    async fn conflict_evicts(&self, head: &str, named: Option<&str>) {
        self.evict(Some("MERGE_CONFLICT"), named);
        self.dequeued(head, "MERGE_CONFLICT").await;
    }

    /// The merge group of the pull request is gone. Its delivery names no head.
    async fn group_destroyed(&self, reason: &str) {
        let payload = json!({"action": "destroyed", "reason": reason, "merge_group": {
            "head_ref": format!("refs/heads/gh-readonly-queue/main/pr-{}-0123", self.number),
            "base_ref": "refs/heads/main", "head_sha": GROUP
        }});
        self.deliver("merge_group", payload).await;
    }

    async fn main_moves(&self, tip: &'static str) {
        self.github.lock().unwrap().tip = Some(tip);
        self.deliver("push", json!({"ref": "refs/heads/main", "after": tip}))
            .await;
    }

    /// Someone pushes `head`, green and approved, before any delivery says so.
    async fn push(&self, head: &'static str) {
        {
            let mut github = self.github.lock().unwrap();
            github.moved_green = true;
            github.pulls.get_mut(&self.number).unwrap()["head"]["sha"] = json!(head);
            let review = json!([{"user": owner(), "state": "APPROVED", "commit_id": head}]);
            github.reviews.insert(70, review);
        }
        if let Some(task) = self.task {
            // Going back to an approved head approves it again.
            db::sql("DELETE FROM task_handoffs WHERE task_id = ?1 AND run_id = ?2")
                .unwrap()
                .bind(task)
                .bind(head)
                .statement()
                .await
                .unwrap();
            approve(task, head).await;
            publication(task, self.number, head).await;
        }
    }

    async fn head_moves(&self, head: &'static str) {
        self.push(head).await;
        let pull = json!({"number": self.number, "head": {"sha": head}});
        self.deliver(
            "pull_request",
            json!({"action": "synchronize", "pull_request": pull}),
        )
        .await;
    }

    /// A sweep, whose log must say why a pull request without a task stays out, or the task must.
    async fn held(&self, code: &str) {
        let before = self.count();
        let logs = logged(async {
            tick().await;
            self.settle().await;
        })
        .await;
        assert_eq!(self.count(), before, "{:?}: {code}", self.entry);
        assert!(!logs.contains(TOKEN), "{logs}");
        if let Some(task) = self.task {
            assert_eq!(admission_refusal(&self.s, task).await, code);
        } else {
            let line = logs.lines().find(|line| line.contains(code));
            let line = line.unwrap_or_else(|| panic!("{logs}"));
            if code == CONFLICT {
                let live = self.github.lock().unwrap().pulls[&self.number]["head"]["sha"].clone();
                for word in ["WARN", "pr=70", "head=", "base=", live.as_str().unwrap()] {
                    assert!(line.contains(word), "{line}");
                }
            }
        }
    }
}

/// Clean work evicted because its predecessor failed goes back at once, whatever base GitHub last tested it with. When
/// GitHub evicts it again and still calls it clean, that head and tip are done; another head or tip is not.
#[tokio::test]
async fn orbit_reenters_once_per_head_and_tip_after_a_conflict_eviction() {
    for entry in [Entry::Sweep, Entry::Dependency, Entry::Trusted, Entry::App] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, entry).await;
            github.lock().unwrap().tip = Some(TIP);
            orbit.admit().await;
            assert_eq!(orbit.count(), 1);
            assert!(spent().await.is_empty(), "a first entry spends nothing");

            // The delivery alone, without a sweep. GitHub may name no head.
            orbit.conflict_evicts(HEAD, None).await;
            assert_eq!(orbit.count(), 2, "{entry:?}");
            assert_eq!(spent().await, [pair(HEAD, TIP)]);
            // A duplicate, late delivery finds it queued.
            orbit.dequeued(HEAD, "MERGE_CONFLICT").await;
            tick().await;
            assert_eq!(orbit.count(), 2);

            orbit.conflict_evicts(HEAD, Some(HEAD)).await;
            let kinds = ["tasks.pr_merge", "tasks.dependency_merge"];
            let started = operations(kinds[0]).await.len() + operations(kinds[1]).await.len();
            for _ in 0..2 {
                orbit.held(CONFLICT).await;
                orbit.dequeued(HEAD, "MERGE_CONFLICT").await;
            }
            let after = operations(kinds[0]).await.len() + operations(kinds[1]).await.len();
            assert_eq!(after, started, "a held pair starts nothing");
            if let Some(task) = orbit.task.filter(|_| entry == Entry::Sweep) {
                let queue = app.resolve::<dyn TaskMergeQueue>().await;
                let manual = run(&app, &*queue, task, 61).await;
                assert_eq!(manual.error_code.as_deref(), Some(CONFLICT));
            }
            assert_eq!(orbit.count(), 2);

            // A newer main decides again at once, and going back to the spent one does not.
            orbit.main_moves(NEXT_TIP).await;
            assert_eq!(orbit.count(), 3, "{entry:?}");
            orbit.conflict_evicts(HEAD, None).await;
            orbit.main_moves(TIP).await;
            orbit.held(CONFLICT).await;

            // So does a new head: its first entry is an ordinary one.
            orbit.head_moves(MOVED).await;
            assert_eq!(orbit.count(), 4, "{entry:?}");
            assert_eq!(spent().await, [pair(HEAD, TIP), pair(HEAD, NEXT_TIP)]);
            orbit.evict(Some("QUEUE_CLEARED"), None);
            orbit.head_moves(HEAD).await;
            orbit.held(CONFLICT).await;
            assert_eq!(orbit.count(), 4);
        })
        .await;
    }
}

/// No delivery says how the pull request left: GitHub's own events do, for the head Orbit knows was queued.
#[tokio::test]
async fn orbit_finds_a_missed_eviction_in_the_queue_events() {
    for entry in [Entry::Sweep, Entry::Trusted] {
        for (reason, named, held) in [
            (Some("merge_conflict"), None, None),
            (Some("MERGE_CONFLICT"), Some(HEAD), None),
            // A merge group's commit instead of the head.
            (Some("MERGE_CONFLICT"), Some(GROUP), None),
            (Some("MANUAL"), None, Some(MANUAL)),
            (Some("failed_checks"), None, Some(RED)),
            (Some("CI_TIMEOUT"), Some(HEAD), Some(RED)),
            (None, Some(HEAD), Some(PENDING_REASON)),
            (Some("UNKNOWN_REMOVAL_REASON"), None, Some(PENDING_REASON)),
        ] {
            let github = MockGitHub::default();
            let app = merge_app(Arc::clone(&github));
            app.scope(async || {
                let orbit = Orbit::new(&app, &github, entry).await;
                // A conflict of an earlier head says nothing about this one.
                github
                    .lock()
                    .unwrap()
                    .evict(orbit.number, Some("MERGE_CONFLICT"), Some(MOVED));
                orbit.admit().await;
                assert_eq!(orbit.count(), 1);
                assert!(spent().await.is_empty());

                orbit.evict(reason, named);
                let Some(code) = held else {
                    orbit.admit().await;
                    assert_eq!(orbit.count(), 2, "{entry:?}: {reason:?} {named:?}");
                    assert_eq!(spent().await, [pair(HEAD, BASE)]);
                    return;
                };
                orbit.held(code).await;
                assert_eq!(orbit.count(), 1);
                assert!(spent().await.is_empty(), "{reason:?} recovers nothing");
            })
            .await;
        }
    }
}

/// A late conflict delivery never ends a newer manual hold or CI hold, and a removal GitHub does not show yet waits.
#[tokio::test]
async fn orbit_orders_removals_by_the_queue_events() {
    for entry in [Entry::Sweep, Entry::Trusted] {
        for (reason, code) in [("MANUAL", MANUAL), ("CI_FAILURE", RED)] {
            // Late for this head, or for an earlier one, whose record replaces this head's.
            for late in [HEAD, MOVED] {
                let github = MockGitHub::default();
                let app = merge_app(Arc::clone(&github));
                app.scope(async || {
                    let orbit = Orbit::new(&app, &github, entry).await;
                    orbit.admit().await;
                    orbit.evict(Some(reason), None);
                    sql("UPDATE task_pull_state SET dequeued_sha = NULL, dequeued_reason = NULL")
                        .await;
                    orbit.dequeued(late, "MERGE_CONFLICT").await;
                    orbit.held(code).await;
                    assert_eq!(orbit.count(), 1, "{entry:?}: {reason} {late}");
                    assert!(spent().await.is_empty());
                })
                .await;
            }
        }

        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, entry).await;
            orbit.admit().await;
            // The delivery is ahead of the timeline.
            github.lock().unwrap().queued.clear();
            orbit.dequeued(HEAD, "MERGE_CONFLICT").await;
            orbit.held(PENDING_REASON).await;
            assert_eq!(orbit.count(), 1);

            // Only the destroyed group is told; the events explain it once they are there.
            github
                .lock()
                .unwrap()
                .evict(orbit.number, Some("MERGE_CONFLICT"), None);
            orbit.group_destroyed("dequeued").await;
            assert_eq!(orbit.count(), 2, "{entry:?}");
            // Its duplicate comes while the pull request is queued again.
            orbit.group_destroyed("dequeued").await;
            tick().await;
            assert_eq!(orbit.count(), 2);
            if let Some(task) = orbit.task {
                assert_eq!(admission_refusal(&orbit.s, task).await, Value::Null);
            }
        })
        .await;
    }
}

/// The group's delivery puts the pull request back before its own delivery comes. That one, late, never explains how the
/// later entry ended: a newer `main` waits until GitHub does.
#[tokio::test]
async fn orbit_never_explains_a_later_removal_by_a_late_delivery() {
    for entry in [Entry::Sweep, Entry::Trusted] {
        for (reason, named) in [
            (None, None),
            (None, Some(HEAD)),
            (Some("UNKNOWN_REMOVAL_REASON"), None),
        ] {
            let github = MockGitHub::default();
            let app = merge_app(Arc::clone(&github));
            app.scope(async || {
                let orbit = Orbit::new(&app, &github, entry).await;
                github.lock().unwrap().tip = Some(TIP);
                orbit.admit().await;
                orbit.evict(Some("MERGE_CONFLICT"), None);
                orbit.group_destroyed("dequeued").await;
                assert_eq!(orbit.count(), 2, "{entry:?}");
                orbit.dequeued(HEAD, "MERGE_CONFLICT").await;

                orbit.evict(reason, named);
                orbit.main_moves(NEXT_TIP).await;
                orbit.held(PENDING_REASON).await;
                // A delivery that comes now can still be about the first removal.
                orbit.dequeued(HEAD, "MERGE_CONFLICT").await;
                orbit.held(PENDING_REASON).await;
                assert_eq!(orbit.count(), 2, "{entry:?}: {reason:?} {named:?}");
                assert_eq!(spent().await, [pair(HEAD, TIP)]);

                // GitHub explains that very removal, which then recovers once.
                orbit.explain("MERGE_CONFLICT");
                orbit.admit().await;
                assert_eq!(orbit.count(), 3, "{entry:?}");
                assert_eq!(spent().await, [pair(HEAD, TIP), pair(HEAD, NEXT_TIP)]);
                orbit.conflict_evicts(HEAD, named).await;
                orbit.held(CONFLICT).await;
                assert_eq!(orbit.count(), 3);
            })
            .await;
        }
    }
}

/// A push lands before the delivery of the earlier head's destroyed group. The new head inherits nothing: its first entry
/// is an ordinary one, and its own first conflict recovers once.
#[tokio::test]
async fn orbit_keeps_an_earlier_heads_removal_from_the_new_head() {
    for entry in [Entry::Sweep, Entry::Trusted] {
        for (reason, named, group) in [
            ("MERGE_CONFLICT", Some(HEAD), "dequeued"),
            ("MERGE_CONFLICT", None, "invalidated"),
            ("MANUAL", Some(HEAD), "invalidated"),
            ("CI_FAILURE", None, "dequeued"),
        ] {
            let github = MockGitHub::default();
            let app = merge_app(Arc::clone(&github));
            app.scope(async || {
                let orbit = Orbit::new(&app, &github, entry).await;
                orbit.admit().await;
                orbit.evict(Some(reason), named);
                orbit.push(MOVED).await;
                orbit.group_destroyed(group).await;
                assert_eq!(orbit.count(), 2, "{entry:?}: {reason} {group}");
                assert!(spent().await.is_empty());
                let inherited: Option<i64> = db::sql(
                    "SELECT (SELECT COUNT(*) FROM task_conflict_evictions WHERE head_sha = ?1)
                          + (SELECT COUNT(*) FROM task_pull_state WHERE dequeued_sha = ?1)",
                )
                .unwrap()
                .bind(MOVED)
                .scalar()
                .await
                .unwrap();
                assert_eq!(inherited, Some(0), "{entry:?}: {reason} {group}");

                orbit.conflict_evicts(MOVED, None).await;
                assert_eq!(orbit.count(), 3, "{entry:?}: {reason} {group}");
                assert_eq!(spent().await, [pair(MOVED, BASE)]);
                orbit.conflict_evicts(MOVED, None).await;
                tick().await;
                orbit.settle().await;
                assert_eq!(orbit.count(), 3);
            })
            .await;
        }
    }
}

/// Orbit never saw the pull request queued, as for one queued before it kept memberships. A delivery that names the head
/// without a reason holds it, until GitHub or a later delivery explains that removal.
#[tokio::test]
async fn orbit_holds_a_dequeue_without_a_reason_or_a_known_membership() {
    for entry in [Entry::Sweep, Entry::Trusted] {
        for by_delivery in [false, true] {
            let github = MockGitHub::default();
            let app = merge_app(Arc::clone(&github));
            app.scope(async || {
                let orbit = Orbit::new(&app, &github, entry).await;
                orbit.queued_unseen();
                orbit.evict(None, None);
                orbit.dequeued(HEAD, None).await;
                orbit.held(PENDING_REASON).await;
                orbit.group_destroyed("dequeued").await;
                orbit.main_moves(TIP).await;
                orbit.held(PENDING_REASON).await;
                assert_eq!(orbit.count(), 0, "{entry:?}");
                assert!(spent().await.is_empty());

                if by_delivery {
                    orbit.dequeued(HEAD, "MERGE_CONFLICT").await;
                } else {
                    orbit.explain("MERGE_CONFLICT");
                    orbit.admit().await;
                }
                assert_eq!(orbit.count(), 1, "{entry:?}: {by_delivery}");
                assert_eq!(spent().await, [pair(HEAD, TIP)]);
                orbit.conflict_evicts(HEAD, None).await;
                orbit.held(CONFLICT).await;
                assert_eq!(orbit.count(), 1);
            })
            .await;
        }
    }
}

/// The delivery of the new head's eviction is ahead of GitHub's events, which still end with the earlier head's removal.
#[tokio::test]
async fn orbit_counts_a_delivery_that_is_ahead_of_the_events() {
    for entry in [Entry::Sweep, Entry::Trusted] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, entry).await;
            orbit.admit().await;
            orbit.evict(Some("QUEUE_CLEARED"), Some(HEAD));
            orbit.push(MOVED).await;
            orbit.dequeued(MOVED, "MERGE_CONFLICT").await;
            assert_eq!(orbit.count(), 2, "{entry:?}");
            assert_eq!(spent().await, [pair(MOVED, BASE)]);
            orbit.conflict_evicts(MOVED, None).await;
            orbit.held(CONFLICT).await;
            assert_eq!(orbit.count(), 2, "{entry:?}");
        })
        .await;
    }
}

/// Orbit last knew an earlier head queued when a person queued the new one and GitHub evicted it. That conflict is the new
/// head's: Orbit's first entry is its one recovery, whether a sweep or the delivery comes first.
#[tokio::test]
async fn orbit_places_a_removal_after_an_earlier_heads_entry() {
    for entry in [Entry::Sweep, Entry::Trusted] {
        for delivered in [true, false] {
            let github = MockGitHub::default();
            let app = merge_app(Arc::clone(&github));
            app.scope(async || {
                let orbit = Orbit::new(&app, &github, entry).await;
                orbit.admit().await;
                orbit.evict(Some("QUEUE_CLEARED"), Some(HEAD));
                orbit.push(MOVED).await;
                orbit.queued_unseen();
                orbit.evict(Some("MERGE_CONFLICT"), None);
                if delivered {
                    orbit.dequeued(MOVED, "MERGE_CONFLICT").await;
                } else {
                    orbit.admit().await;
                    orbit.dequeued(MOVED, "MERGE_CONFLICT").await;
                }
                assert_eq!(orbit.count(), 2, "{entry:?}: {delivered}");
                assert_eq!(spent().await, [pair(MOVED, BASE)]);

                orbit.conflict_evicts(MOVED, None).await;
                orbit.held(CONFLICT).await;
                orbit.dequeued(MOVED, "MERGE_CONFLICT").await;
                assert_eq!(orbit.count(), 2, "{entry:?}: {delivered}");
                orbit.main_moves(TIP).await;
                assert_eq!(orbit.count(), 3, "{entry:?}: {delivered}");
                assert_eq!(spent().await, [pair(MOVED, BASE), pair(MOVED, TIP)]);
            })
            .await;
        }
    }
}

/// Concurrent passes make one request, and one whose answer never told what happened spends the pair all the same, also
/// after every record of the dequeue is gone.
#[tokio::test]
async fn orbit_spends_a_reentry_once_across_passes_and_an_unclear_answer() {
    for entry in [Entry::Sweep, Entry::Trusted] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, entry).await;
            orbit.admit().await;
            orbit.evict(Some("MERGE_CONFLICT"), None);
            github.lock().unwrap().enqueue_unclear = true;

            let project: i64 = db::sql("SELECT id FROM projects WHERE slug = 'probe-project'")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
            let queue = app.resolve::<dyn TaskMergeQueue>().await;
            let event = |reason: &str| MergeEvent::Dequeued {
                number: orbit.number,
                head: Commit::parse(HEAD).unwrap(),
                reason: Some(reason.to_owned()),
            };
            // A failed answer fails its pass; GitHub or the tick comes again.
            let published = async {
                if let Some(task) = orbit.task {
                    let _ = queue.task_published(task).await;
                }
            };
            let (_, _, (), ()) = tokio::join!(
                queue.github_event(project, event("MERGE_CONFLICT")),
                queue.github_event(project, event("MERGE_CONFLICT")),
                tick(),
                published,
            );
            orbit.settle().await;
            assert_eq!(orbit.count(), 2, "{entry:?}");
            assert_eq!(spent().await, [pair(HEAD, BASE)]);

            // It did enter, and was evicted again before Orbit saw it.
            orbit.evict(Some("MERGE_CONFLICT"), None);
            github.lock().unwrap().enqueue_unclear = false;
            orbit.held(CONFLICT).await;
            {
                let mut github = github.lock().unwrap();
                github.queue_event(orbit.number, json!({"__typename": "ReopenedEvent"}));
            }
            let pull = json!({"number": orbit.number, "head": {"sha": HEAD}});
            orbit
                .deliver(
                    "pull_request",
                    json!({"action": "reopened", "pull_request": pull}),
                )
                .await;
            orbit.held(CONFLICT).await;
            assert_eq!(orbit.count(), 2, "{entry:?}");
        })
        .await;
    }
}

/// The last read before the request decides which pair is spent. A head that moved by then spends nothing.
#[tokio::test]
async fn orbit_spends_the_pair_of_the_last_read() {
    for entry in [Entry::Sweep, Entry::Trusted] {
        let github = MockGitHub::default();
        let app = merge_app(Arc::clone(&github));
        app.scope(async || {
            let orbit = Orbit::new(&app, &github, entry).await;
            orbit.admit().await;
            orbit.evict(Some("MERGE_CONFLICT"), Some(HEAD));
            orbit
                .interrupted(2, Moment::AnsweredAfter, Change::GitHub(push))
                .await;
            assert_eq!(orbit.count(), 1);
            assert!(spent().await.is_empty());

            orbit.restore();
            orbit
                .interrupted(
                    2,
                    Moment::AnsweredAfter,
                    Change::GitHub(|gh| gh.tip = Some(TIP)),
                )
                .await;
            assert_eq!(orbit.count(), 2, "{entry:?}");
            assert_eq!(spent().await, [pair(HEAD, TIP)]);
        })
        .await;
    }
}

/// A conflict GitHub reports is never queued: the task's own round repairs it. The eviction alone starts none.
#[tokio::test]
async fn orbit_leaves_a_reported_conflict_to_its_round() {
    let github = MockGitHub::default();
    let app = merge_app_with(Arc::clone(&github), conflict_node_order, None);
    app.scope(async || {
        let s = state(&app).await;
        let (task, _) = conflict_task(&s, &github, Some(SECRET)).await;
        orbit_repository(&github).await;
        {
            let mut github = github.lock().unwrap();
            github.actions = vec![PASS];
            github.pulls.get_mut(&61).unwrap()["mergeable"] = json!(true);
        }
        let orbit = Orbit {
            app: &app,
            github: &github,
            s,
            entry: Entry::Sweep,
            task: Some(task),
            number: 61,
            pulls: HashMap::new(),
        };
        orbit.admit().await;
        orbit.conflict_evicts(HEAD, None).await;
        orbit.conflict_evicts(HEAD, None).await;
        orbit.held(CONFLICT).await;
        assert_eq!(orbit.count(), 2);
        assert!(operations("tasks.resolve_conflicts").await.is_empty());
        assert_eq!(github.lock().unwrap().pulls[&61]["draft"], json!(false));

        github.lock().unwrap().pulls.get_mut(&61).unwrap()["mergeable"] = json!(false);
        orbit.main_moves(TIP).await;
        assert_eq!(operations("tasks.resolve_conflicts").await.len(), 1);
        assert_eq!(admission_refusal(&orbit.s, task).await, CONFLICT);
        assert_eq!(orbit.count(), 2);
        assert_eq!(spent().await, [pair(HEAD, BASE)]);
    })
    .await;
}

/// Another repository keeps its behavior: a conflict eviction holds nothing there and no queue event is read.
#[tokio::test]
async fn other_repositories_keep_their_answer_to_a_conflict_eviction() {
    let github = MockGitHub::default();
    let app = merge_app(Arc::clone(&github));
    app.scope(async || {
        let s = state(&app).await;
        published(&s, &github).await;
        github.lock().unwrap().no_merge_queue = false;
        github
            .lock()
            .unwrap()
            .pulls
            .insert(70, standalone(70, owner()));
        tick().await;
        crate::extensions::settle_background().await;
        for number in [61, 70] {
            for _ in 0..2 {
                github
                    .lock()
                    .unwrap()
                    .evict(number, Some("MERGE_CONFLICT"), Some(HEAD));
                let payload = json!({"action": "dequeued", "reason": "MERGE_CONFLICT",
                    "pull_request": {"number": number, "head": {"sha": HEAD}}});
                accepted(&s, "pull_request", &payload, "scheduled").await;
                for op in operations("tasks.pr_merge").await {
                    let host = app.resolve::<dyn Host>().await;
                    host.wait_operation(op.id, Duration::from_secs(5))
                        .await
                        .unwrap();
                }
            }
            let queued = enqueues(&github);
            assert_eq!(queued.iter().filter(|&&pr| pr == number).count(), 3);
        }
        assert_eq!(github.lock().unwrap().target_reads, 0);
        let recorded: Option<i64> = db::sql(
            "SELECT (SELECT COUNT(*) FROM task_conflict_evictions) + (SELECT COUNT(*) FROM task_queue_memberships)",
        )
        .unwrap()
        .scalar()
        .await
        .unwrap();
        assert_eq!(recorded, Some(0));
    })
    .await;
}
