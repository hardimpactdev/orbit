use orbit_proto::dashboard;
use orbit_proto::task_insights::Publication;

use super::*;

fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text).unwrap().to_utc()
}

/// What an operator did to a task once it was ready.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Operator {
    /// Nobody recorded it.
    #[default]
    Untracked,
    Untouched,
    Touched,
}

/// One task by what the report judges of it.
#[derive(Debug, Default)]
struct Case {
    at: i64,
    end: Option<End>,
    ready: Option<i64>,
    started: Option<i64>,
    ended: Option<i64>,
    merged: Option<i64>,
    deployed: Option<i64>,
    deploy: Option<Deploy>,
    maintenance: bool,
    /// How many revisions its complete history has; `None` when that is incomplete.
    published_revisions: Option<u64>,
    changes_requested: bool,
    check_runs: u64,
    agents: Vec<Agent>,
    operator: Operator,
    external_commit: bool,
    external_touch: bool,
}

impl Case {
    fn row(self) -> Row {
        // A task that neither merged nor ended has no row, so one without a merge failed unless it says how it ended.
        let end = self.end.or(self.merged.is_none().then_some(End::Abandoned));
        let status = match end {
            Some(End::Completed) => "completed",
            Some(End::Abandoned) => "failed",
            Some(End::Open) | None => "waiting_for_review",
        };
        let deploying = (self.deploy == Some(Deploy::Pending)).then_some(7);
        let facts = Facts {
            project_id: 7,
            status: status.into(),
            ready: self.ready,
            started: self.started,
            ended: self.ended.or(end.map(|_| self.at)),
            merged: self.merged,
            deployed: self
                .deployed
                .or(self.merged)
                .filter(|_| self.deploy == Some(Deploy::Verified)),
            deploy_outcome: (self.deploy == Some(Deploy::Failed)).then(|| "failed".into()),
            maintenance: self.maintenance,
            publication: self.published_revisions.map(|revisions| Publication {
                published: Some(REVISION_HISTORY_SINCE),
                revisions,
                ..Publication::default()
            }),
            changes_requested: self.changes_requested,
            check_runs: self.check_runs,
            agents: self.agents,
            tracked: self.operator != Operator::Untracked,
            operated: self.ready.filter(|_| self.operator == Operator::Touched),
            external_commit: self.external_commit,
            external_touch: self.external_touch,
            ..Facts::default()
        };
        Row::of(&facts, &deploying.into_iter().collect()).expect("it merged or ended")
    }
}

/// Complete usage of `tokens`.
const fn usage(tokens: u64) -> Usage {
    Usage {
        tokens,
        turns: 1,
        missing: 0,
    }
}

/// An implementer agent with `tokens` known tokens on the task's own work.
fn agent(tokens: u64) -> Agent {
    Agent {
        role: "implementer".into(),
        model: "m".into(),
        fixup: false,
        usage: vec![usage(tokens)],
    }
}

/// An implementer agent with `tokens` known tokens on a feedback fix-up subtask.
fn fixup_agent(tokens: u64) -> Agent {
    Agent {
        fixup: true,
        ..agent(tokens)
    }
}

/// A tracked task, ready at 1000 and merged at 5000 with no deploy to verify.
fn merged() -> Case {
    Case {
        ready: Some(1000),
        merged: Some(5000),
        deploy: Some(Deploy::Untracked),
        operator: Operator::Untouched,
        agents: vec![agent(100)],
        ..Case::default()
    }
}

#[test]
fn cycle_time_uses_nearest_rank_and_has_no_percentiles_without_samples() {
    assert_eq!(
        TaskCycleTime::of(vec![
            10.0, 60.0, 80.0, 30.0, 70.0, 50.0, 100.0, 40.0, 90.0, 20.0
        ]),
        TaskCycleTime {
            samples: 10,
            p50: Some(50.0),
            p90: Some(90.0),
            p95: Some(100.0)
        },
    );
    assert_eq!(
        TaskCycleTime::of(vec![]),
        TaskCycleTime {
            samples: 0,
            p50: None,
            p90: None,
            p95: None
        },
    );

    // The same over the rolling window of a fixed clock, which ends in the middle of an hour and holds its first millisecond
    // but not its last.
    let query = RollingQuery {
        until: at("2026-12-12T10:42:05.5Z"),
        epoch: uuid::Uuid::nil(),
        revision: 0,
    };
    let (from, until) = (at("2026-11-12T10:42:05.5Z"), query.until);
    assert_eq!(query.window(), from..until);
    let (from, until) = (from.timestamp_millis(), until.timestamp_millis());
    let mut tasks = BTreeMap::new();
    let mut add = |project_id, status: &str, minutes: i64, merged: Option<i64>, ended| {
        let id = i64::try_from(tasks.len()).unwrap() + 1;
        let done: i64 = merged.or(ended).unwrap();
        let facts = Facts {
            id,
            project_id,
            status: status.into(),
            started: Some(done - minutes * 60_000),
            merged,
            ended,
            reviews: vec![done],
            ..Facts::default()
        };
        tasks.insert(id, facts);
    };
    // Ten samples of 1 to 10 minutes, from the first moment of the window to its last. Each merged a day before it ended, so
    // the time goes up to the merge. The last one has not ended in the window.
    for minutes in 1..=10 {
        let merged = from + (until - 1 - from) * (minutes - 1) / 9;
        let status = ["completed", "waiting_for_review"][usize::from(minutes == 10)];
        let ended = (minutes < 10).then_some(merged + DAY);
        add(1, status, minutes, Some(merged), ended);
    }
    // A moment too early and a moment too late.
    add(1, "completed", 500, None, Some(from - 1));
    add(1, "completed", 500, None, Some(until));
    // Merged before the window and ended in it: a completion, and no merge.
    add(2, "completed", 20, Some(from - 1), Some(from + DAY - 1));
    // Nothing to take a percentile of, which is not a zero.
    add(3, "failed", 5, None, Some(from));
    let summary = |project_id, completed, failed, merged, cycle_time_seconds, review_rounds| {
        ProjectTaskInsights {
            project_id,
            throughput: TaskThroughput {
                completed,
                failed,
                merged,
            },
            cycle_time_seconds,
            unblocked_queue_wait_seconds: TaskCycleTime::of(vec![]),
            blocked_by_wait_seconds: TaskCycleTime::of(vec![]),
            review_rounds,
            failure_causes: BTreeMap::new(),
        }
    };
    let ten = TaskCycleTime {
        samples: 10,
        p50: Some(300.0),
        p90: Some(540.0),
        p95: Some(600.0),
    };
    let day = 86_400.0;
    assert_eq!(
        rolling(&tasks, &query),
        [
            summary(1, 9, 0, 10, ten, 10),
            summary(2, 1, 0, 0, TaskCycleTime::of(vec![day + 1200.0]), 1),
            summary(3, 0, 1, 0, TaskCycleTime::of(vec![]), 1),
        ]
    );
}

/// A day in milliseconds.
const DAY: i64 = 86_400_000;

#[test]
fn windows_end_at_the_next_utc_boundary_and_follow_an_equal_previous_one() {
    for (period, now, before, from, to) in [
        // A nonzero minute: the step's bucket in progress is included.
        (
            Period::OneHour,
            "2026-12-12T10:42:05.5Z",
            "2026-12-12T08:45:00Z",
            "2026-12-12T09:45:00Z",
            "2026-12-12T10:45:00Z",
        ),
        (
            Period::ThreeHours,
            "2026-12-12T10:42:05.5Z",
            "2026-12-12T04:45:00Z",
            "2026-12-12T07:45:00Z",
            "2026-12-12T10:45:00Z",
        ),
        (
            Period::SixHours,
            "2026-12-12T10:42:05.5Z",
            "2026-12-11T22:45:00Z",
            "2026-12-12T04:45:00Z",
            "2026-12-12T10:45:00Z",
        ),
        (
            Period::TwelveHours,
            "2026-12-12T10:42:05.5Z",
            "2026-12-11T11:00:00Z",
            "2026-12-11T23:00:00Z",
            "2026-12-12T11:00:00Z",
        ),
        (
            Period::Day,
            "2026-12-12T10:42:05.5Z",
            "2026-12-10T11:00:00Z",
            "2026-12-11T11:00:00Z",
            "2026-12-12T11:00:00Z",
        ),
        (
            Period::Week,
            "2026-12-12T10:42:05.5Z",
            "2026-11-29T00:00:00Z",
            "2026-12-06T00:00:00Z",
            "2026-12-13T00:00:00Z",
        ),
        (
            Period::Month,
            "2026-12-12T10:42:05.5Z",
            "2026-10-14T00:00:00Z",
            "2026-11-13T00:00:00Z",
            "2026-12-13T00:00:00Z",
        ),
        // The last bucket of a UTC day and year ends at midnight.
        (
            Period::OneHour,
            "2026-12-31T23:58:59Z",
            "2026-12-31T22:00:00Z",
            "2026-12-31T23:00:00Z",
            "2027-01-01T00:00:00Z",
        ),
        // On a boundary, the bucket that starts there is the one in progress.
        (
            Period::OneHour,
            "2027-01-01T00:00:00Z",
            "2026-12-31T22:05:00Z",
            "2026-12-31T23:05:00Z",
            "2027-01-01T00:05:00Z",
        ),
    ] {
        assert_eq!(
            period.windows(at(now)),
            (at(before)..at(from), at(from)..at(to)),
            "{period:?} at {now}"
        );
    }

    // The Dashboard's question to the Metrics node has the same boundaries. Its windows end where the bucket in progress has
    // come to, so that both hold as much time, and a boundary ends the bucket before it.
    for (period, buckets, now, before, from, whole) in [
        (
            dashboard::Period::Day,
            24,
            "2026-12-12T10:42:05.5Z",
            "2026-12-10T11:00:00Z",
            "2026-12-11T11:00:00Z",
            "2026-12-12T11:00:00Z",
        ),
        (
            dashboard::Period::Week,
            56,
            "2026-12-12T10:42:05.5Z",
            "2026-11-28T12:00:00Z",
            "2026-12-05T12:00:00Z",
            "2026-12-12T12:00:00Z",
        ),
        (
            dashboard::Period::Month,
            30,
            "2026-12-12T10:42:05.5Z",
            "2026-10-14T00:00:00Z",
            "2026-11-13T00:00:00Z",
            "2026-12-13T00:00:00Z",
        ),
        (
            dashboard::Period::Day,
            24,
            "2027-01-01T00:00:00Z",
            "2026-12-30T00:00:00Z",
            "2026-12-31T00:00:00Z",
            "2027-01-01T00:00:00Z",
        ),
        // Time that has passed since the boundary is in the next bucket.
        (
            dashboard::Period::Month,
            30,
            "2026-12-30T00:00:59Z",
            "2026-11-01T00:00:00Z",
            "2026-12-01T00:00:00Z",
            "2026-12-31T00:00:00Z",
        ),
    ] {
        let query = dashboard::Query {
            scope: dashboard::Scope::Project { id: 1 },
            epoch: uuid::Uuid::from_u128(1),
            reach: dashboard::Reach::default(),
            end: at(now),
            period,
        };
        let (previous, current) = (query.previous(), query.current());
        assert_eq!((previous.start, current.start), (at(before), at(from)));
        assert_eq!(current.end, at(now));
        assert_eq!(
            current.end - current.start,
            previous.end - previous.start,
            "{period:?} at {now}"
        );
        let parts = current.split(period.bucket());
        assert_eq!(parts.len(), buckets, "{period:?} at {now}");
        assert_eq!(parts[buckets - 1].start + period.bucket(), at(whole));
    }
}

#[test]
fn trends_cover_the_window_with_every_bucket_and_add_up_to_its_summary() {
    let now = at("2026-12-12T00:07:30Z");
    for (period, count, second, last) in [
        (
            Period::OneHour,
            12,
            "2026-12-11T23:15:00Z",
            "2026-12-12T00:05:00Z",
        ),
        (
            Period::ThreeHours,
            12,
            "2026-12-11T21:30:00Z",
            "2026-12-12T00:00:00Z",
        ),
        (
            Period::SixHours,
            24,
            "2026-12-11T18:30:00Z",
            "2026-12-12T00:00:00Z",
        ),
        (
            Period::TwelveHours,
            24,
            "2026-12-11T13:00:00Z",
            "2026-12-12T00:00:00Z",
        ),
        (
            Period::Day,
            24,
            "2026-12-11T02:00:00Z",
            "2026-12-12T00:00:00Z",
        ),
        (Period::Week, 7, "2026-12-07", "2026-12-12"),
        (Period::Month, 30, "2026-11-14", "2026-12-12"),
    ] {
        let (previous, current) = period.windows(now);
        let row = |time: DateTime<Utc>, millis: i64| {
            let time = time.timestamp_millis() + millis;
            Case {
                at: time,
                ready: Some(time - 1000),
                merged: Some(time),
                ..merged()
            }
            .row()
        };
        // A window holds its start and its last millisecond, and its end belongs to the next one.
        let rows = [
            row(previous.start, -1),
            row(previous.start, 0),
            row(current.start, -1),
            row(current.start, 0),
            row(current.end, -1),
            row(current.end, 0),
        ];
        let total = summary(&within(&rows, &current));
        assert_eq!((total.tasks, total.tokens), (2, Some(200)), "{period:?}");
        assert_eq!(summary(&within(&rows, &previous)).tasks, 2, "{period:?}");

        let (daily, hourly) = series(period, &rows, &[], current.start);
        let intraday = !matches!(period, Period::Week | Period::Month);
        assert_eq!(
            (daily.is_empty(), hourly.is_empty()),
            (intraday, !intraday),
            "{period:?}"
        );
        let buckets: Vec<(String, Summary)> = daily
            .into_iter()
            .map(|day| (day.date, day.summary))
            .chain(hourly.into_iter().map(|hour| (hour.hour, hour.summary)))
            .collect();
        assert_eq!(buckets.len(), count, "{period:?}");
        assert!(buckets.is_sorted_by(|a, b| a.0 < b.0), "{period:?}");
        assert_eq!(buckets[1].0, second, "{period:?}");
        assert_eq!(buckets[count - 1].0, last, "{period:?}");
        // One row in the first bucket and one in the last; the others are empty, with null where nothing counts.
        assert_eq!(buckets[0].1.tasks, 1, "{period:?}");
        assert_eq!(buckets[count - 1].1.tasks, 1, "{period:?}");
        assert!(
            buckets[1..count - 1]
                .iter()
                .all(|(_, bucket)| *bucket == Summary::default()),
            "{period:?}"
        );
        let sum = |read: fn(&Summary) -> u64| -> u64 {
            buckets.iter().map(|(_, bucket)| read(bucket)).sum()
        };
        assert_eq!(sum(|bucket| bucket.tasks), total.tasks, "{period:?}");
        assert_eq!(sum(|bucket| bucket.merged), total.merged, "{period:?}");
        assert_eq!(
            sum(|bucket| bucket.tokens.unwrap_or(0)),
            total.tokens.unwrap_or(0),
            "{period:?}"
        );
    }
}

#[test]
fn weeks_start_on_monday_at_midnight_utc() {
    // 2026-12-12 is a Saturday, 2026-12-07 its Monday.
    assert_eq!(
        week_start(at("2026-12-12T10:42:05Z")),
        at("2026-12-07T00:00:00Z")
    );
    assert_eq!(
        week_start(at("2026-12-07T00:00:00Z")),
        at("2026-12-07T00:00:00Z")
    );
    assert_eq!(
        week_start(at("2026-12-13T23:59:59Z")),
        at("2026-12-07T00:00:00Z")
    );
    assert_eq!(
        week_start(at("2026-12-14T00:00:00Z")),
        at("2026-12-14T00:00:00Z")
    );
}

#[test]
fn wait_and_delivery_split_todo_time_from_execution_time() {
    // Ready at 1000, started at 4000 (3s wait in Todo), merged at 9000 (5s delivery).
    // Todo time lands only in wait_time_ms; delivery_time_ms starts at started and does not depend on deploy.
    let task = Case {
        ready: Some(1000),
        started: Some(4000),
        merged: Some(9000),
        deployed: Some(15_000),
        deploy: Some(Deploy::Verified),
        agents: vec![agent(100)],
        ..merged()
    }
    .row();
    assert_eq!(
        (task.wait, task.delivery, task.lead, task.deploy_wait),
        (Some(3000), Some(5000), Some(8000), Some(6000))
    );

    // Completed without a PR or deploy still contributes started -> ended to delivery_time_ms.
    let completed_no_pr = Case {
        end: Some(End::Completed),
        ready: Some(1000),
        started: Some(2000),
        ended: Some(5000),
        merged: None,
        ..Case::default()
    }
    .row();
    assert_eq!(completed_no_pr.delivery, Some(3000));

    // Never started or reversed spans are excluded without crashing.
    let never_started = Case {
        ready: Some(1000),
        started: None,
        merged: Some(9000),
        ..merged()
    }
    .row();
    let reversed = Case {
        ready: Some(5000),
        started: Some(4000),
        merged: Some(3000),
        ..merged()
    }
    .row();
    assert_eq!((never_started.wait, never_started.delivery), (None, None));
    assert_eq!((reversed.wait, reversed.delivery), (None, None));

    let rows = [&task, &completed_no_pr, &never_started, &reversed];
    let s = summary(&rows);
    assert_eq!(s.wait_time_ms, Some(1000)); // nearest-rank median of [1000, 3000] (includes completed_no_pr)
    assert_eq!(s.delivery_time_ms, Some(3000)); // nearest-rank median of [3000, 5000]
    assert_eq!(s.lead_time_ms, Some(8000));
    assert_eq!(s.deploy_wait_ms, Some(6000));

    let models = by_model(&[&task]);
    assert_eq!(models.len(), 1);
    assert_eq!(
        (
            models[0].wait_time_ms,
            models[0].delivery_time_ms,
            models[0].lead_time_ms
        ),
        (Some(3000), Some(5000), Some(8000))
    );
}

#[test]
fn wait_time_includes_unmerged_tasks_in_window() {
    // Sat 10 minutes in Todo, started, and completed without a PR: contributes 600_000 ms to wait_time_ms.
    let completed_no_pr = Case {
        end: Some(End::Completed),
        ready: Some(0),
        started: Some(600_000),
        ended: Some(900_000),
        merged: None,
        agents: vec![agent(100)],
        ..Case::default()
    }
    .row();
    assert_eq!(completed_no_pr.wait, Some(600_000));
    assert_eq!(summary(&[&completed_no_pr]).wait_time_ms, Some(600_000));
    let models = by_model(&[&completed_no_pr]);
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].wait_time_ms, Some(600_000));
}

#[test]
fn deploys_require_settled_merges_but_maintenance_counts_all_rows() {
    let merge = |deploy| {
        Case {
            merged: Some(5000),
            deploy: Some(deploy),
            ..Case::default()
        }
        .row()
    };
    let verified = merge(Deploy::Verified);
    let failed = merge(Deploy::Failed);
    let abandoned = Case {
        end: Some(End::Abandoned),
        deploy: Some(Deploy::Failed),
        maintenance: true,
        ..Case::default()
    }
    .row();
    let mixed = summary(&[
        &verified,
        &failed,
        &merge(Deploy::Failed),
        &merge(Deploy::Pending),
        &merge(Deploy::Untracked),
        &abandoned,
    ]);
    assert_eq!((mixed.failed_deploys, mixed.settled_deploys), (2, 3));
    assert_eq!(mixed.failed_deploy_share, Some(2.0 / 3.0));
    assert_eq!((mixed.maintenance_tasks, mixed.tasks), (1, 6));
    assert_eq!(mixed.maintenance_share, Some(1.0 / 6.0));
    let zero = summary(&[&verified]);
    assert_eq!(zero.failed_deploy_share, Some(0.0));
    assert_eq!(zero.maintenance_share, Some(0.0));
    assert_eq!(summary(&[&abandoned]).failed_deploy_share, None);
    assert_eq!(summary(&[]), Summary::default());
}

#[test]
fn first_pass_requires_one_revision_and_no_changes_requested_with_complete_history() {
    let first = |case: Case| case.row().first_pass;
    let one_rev = || Case {
        published_revisions: Some(1),
        ..merged()
    };
    assert_eq!(first(one_rev()), Some(true));
    // Two published revisions: not a first pass.
    assert_eq!(
        first(Case {
            published_revisions: Some(2),
            ..merged()
        }),
        Some(false)
    );
    // One published revision with a changes-requested review round: not a first pass.
    assert_eq!(
        first(Case {
            changes_requested: true,
            ..one_rev()
        }),
        Some(false)
    );
    // Incomplete revision history (None or 0 rows) or unmerged: excluded rather than counted as pass or fail.
    assert_eq!(first(merged()), None);
    assert_eq!(
        first(Case {
            published_revisions: Some(0),
            ..merged()
        }),
        None
    );
    assert_eq!(
        first(Case {
            changes_requested: true,
            ..merged()
        }),
        None
    );
    assert_eq!(
        first(Case {
            merged: None,
            ..one_rev()
        }),
        None
    );
    // Of the judged merges (one pass, one two-revision, one changes-requested), 1/3 passed; incomplete excluded.
    let rows = [
        one_rev().row(),
        Case {
            published_revisions: Some(2),
            ..merged()
        }
        .row(),
        Case {
            changes_requested: true,
            ..one_rev()
        }
        .row(),
        merged().row(),
    ];
    assert_eq!(
        summary(&rows.iter().collect::<Vec<_>>()).pr_first_pass,
        Some(1.0 / 3.0)
    );
    assert_eq!(summary(&[&merged().row()]).pr_first_pass, None);
}

#[test]
fn checks_reruns_counts_extra_runs_after_the_first() {
    let one_run = Case {
        check_runs: 1,
        ..merged()
    }
    .row();
    let three_runs = Case {
        check_runs: 3,
        ..merged()
    }
    .row();
    let zero_runs = merged().row();
    let unmerged = Case {
        merged: None,
        check_runs: 4,
        ..merged()
    }
    .row();
    assert_eq!(one_run.check_reruns, Some(0));
    assert_eq!(three_runs.check_reruns, Some(2));
    assert_eq!(zero_runs.check_reruns, Some(0));
    assert_eq!(unmerged.check_reruns, None);

    assert_eq!(summary(&[&one_run]).checks_reruns, Some(0.0));
    assert_eq!(summary(&[&three_runs]).checks_reruns, Some(2.0));
    // Two merged tasks with 3 runs (2 reruns) and 0 runs (0 reruns) give mean (2 + 0) / 2 = 1.0.
    assert_eq!(
        summary(&[&three_runs, &zero_runs, &unmerged]).checks_reruns,
        Some(1.0)
    );
    // Null only when there are no merged tasks.
    assert_eq!(summary(&[&unmerged]).checks_reruns, None);
    assert_eq!(summary(&[]).checks_reruns, None);

    let models = by_model(&[&three_runs, &zero_runs]);
    assert_eq!(models[0].checks_reruns, Some(1.0));
}

#[test]
fn an_agent_counts_each_of_its_conversations_with_complete_usage() {
    let tokens = |usages: Vec<Usage>| {
        Case {
            agents: vec![Agent {
                role: "reviewer".into(),
                usage: usages,
                ..agent(0)
            }],
            ..merged()
        }
        .row()
        .tokens
    };
    assert_eq!(tokens(vec![usage(500), usage(300)]), Some(800));
    // A conversation with a turn whose usage is missing, or without a turn, adds nothing and hides none of the others.
    let partial = Usage {
        missing: 1,
        ..usage(900)
    };
    let idle = Usage {
        turns: 0,
        ..usage(0)
    };
    assert_eq!(tokens(vec![usage(500), partial, idle]), Some(500));
    assert_eq!(tokens(vec![partial]), None);
    assert_eq!(tokens(vec![idle]), None);
    assert_eq!(tokens(vec![]), None);
}

#[test]
fn only_abandoned_work_and_fixup_agents_are_waste() {
    let wasted = |case: Case| case.row().wasted;
    let unmerged = || Case {
        merged: None,
        agents: vec![agent(100), agent(50)],
        ..merged()
    };
    // Completed without a pull request: nothing went to waste.
    assert_eq!(
        wasted(Case {
            end: Some(End::Completed),
            ..unmerged()
        }),
        Some(0)
    );
    assert_eq!(
        wasted(Case {
            end: Some(End::Abandoned),
            ..unmerged()
        }),
        Some(150)
    );
    // Merged: only the agents of its feedback fix-up subtasks.
    assert_eq!(
        wasted(Case {
            agents: vec![agent(100), fixup_agent(40)],
            ..merged()
        }),
        Some(40)
    );
    assert_eq!(wasted(merged()), Some(0));
    assert_eq!(
        wasted(Case {
            agents: vec![],
            ..merged()
        }),
        None
    );
    let rows = [
        Case {
            agents: vec![agent(100), fixup_agent(40)],
            ..merged()
        }
        .row(),
        Case {
            end: Some(End::Abandoned),
            ..unmerged()
        }
        .row(),
        Case {
            end: Some(End::Completed),
            ..unmerged()
        }
        .row(),
    ];
    assert_eq!(
        summary(&rows.iter().collect::<Vec<_>>()).wasted_share,
        Some(190.0 / 440.0)
    );
}

#[test]
fn touchless_counts_tracked_untouched_merges_whose_deploy_settled() {
    let touchless = |case: Case| case.row().touchless;
    assert_eq!(touchless(merged()), Some(true));
    assert_eq!(
        touchless(Case {
            deploy: Some(Deploy::Verified),
            ..merged()
        }),
        Some(true)
    );
    // Waiting for its deploy: not judged yet. A failed or rolled back deploy is not touchless.
    assert_eq!(
        touchless(Case {
            deploy: Some(Deploy::Pending),
            ..merged()
        }),
        None
    );
    assert_eq!(
        touchless(Case {
            deploy: Some(Deploy::Failed),
            ..merged()
        }),
        Some(false)
    );
    assert_eq!(
        touchless(Case {
            operator: Operator::Touched,
            ..merged()
        }),
        Some(false)
    );
    assert_eq!(
        touchless(Case {
            external_commit: true,
            ..merged()
        }),
        Some(false)
    );
    assert_eq!(
        touchless(Case {
            external_touch: true,
            ..merged()
        }),
        Some(false)
    );
    assert_eq!(
        touchless(Case {
            merged: None,
            end: Some(End::Abandoned),
            ..merged()
        }),
        Some(false)
    );
    // A legacy task, or one never ready, is not judged.
    assert_eq!(
        touchless(Case {
            operator: Operator::Untracked,
            ..merged()
        }),
        None
    );
    assert_eq!(
        touchless(Case {
            ready: None,
            ..merged()
        }),
        None
    );
    let legacy = Case {
        operator: Operator::Untracked,
        ..merged()
    }
    .row();
    assert_eq!(summary(&[&legacy]).touchless_share, None);
    let rows = [
        merged().row(),
        Case {
            operator: Operator::Touched,
            ..merged()
        }
        .row(),
        legacy,
    ];
    assert_eq!(
        summary(&rows.iter().collect::<Vec<_>>()).touchless_share,
        Some(0.5)
    );
}

#[test]
fn a_touch_on_github_is_not_touchless_but_still_a_first_pass() {
    let touched = Case {
        external_touch: true,
        published_revisions: Some(1),
        ..merged()
    }
    .row();
    assert_eq!(
        (touched.touchless, touched.first_pass),
        (Some(false), Some(true))
    );
    let untouched = Case {
        published_revisions: Some(1),
        ..merged()
    }
    .row();
    let rows = [&touched, &untouched];
    let numbers = summary(&rows);
    assert_eq!(
        (numbers.touchless_share, numbers.pr_first_pass),
        (Some(0.5), Some(1.0))
    );
}

#[test]
fn an_open_task_is_stuck_on_attention_a_draft_or_a_refusal_that_stood_an_hour() {
    let now = 10 * 3_600_000;
    let hour = 3_600_000;
    let stuck = |status: &str, attention: Option<&str>, refusal: Option<&str>, age: i64| {
        let facts = Facts {
            status: status.into(),
            attention: attention.map(Into::into),
            refusal: refusal.map(Into::into),
            updated: Some(now - age),
            ..Facts::default()
        };
        super::stuck(&facts, now).map(str::to_owned)
    };
    // Attention comes first, whatever the refusal.
    assert_eq!(
        stuck(
            "waiting_for_review",
            Some("check_failed"),
            Some(NOT_READY),
            0
        )
        .as_deref(),
        Some("check_failed")
    );
    // Waiting for review on a draft: stuck at once.
    assert_eq!(
        stuck("waiting_for_review", None, Some(NOT_READY), 0).as_deref(),
        Some("pr_not_ready")
    );
    // A refusal still fresh is the queue at work; one that stood an hour is stuck under its code.
    let waiting = "tasks.pr_merge.ci_not_green";
    assert_eq!(
        stuck("waiting_for_review", None, Some(waiting), hour - 1),
        None
    );
    assert_eq!(
        stuck("waiting_for_review", None, Some(waiting), hour).as_deref(),
        Some(waiting)
    );
    assert_eq!(stuck("running", None, Some(NOT_READY), 0), None);
    assert_eq!(
        stuck("running", None, Some(NOT_READY), 2 * hour).as_deref(),
        Some(NOT_READY)
    );
    // No refusal, however old.
    assert_eq!(stuck("waiting_for_review", None, None, 5 * hour), None);
    let unknown = Facts {
        status: "waiting_for_review".into(),
        refusal: Some(waiting.into()),
        ..Facts::default()
    };
    assert_eq!(super::stuck(&unknown, now), None);
}

#[test]
fn median_takes_the_lower_middle_and_is_null_without_samples() {
    assert_eq!(median([30, 10, 20, 40].into_iter()), Some(20));
    assert_eq!(median([5].into_iter()), Some(5));
    assert_eq!(median(std::iter::empty()), None);
}

#[test]
fn revision_history_counts_from_the_moment_it_was_recorded() {
    let first_pass = |published: i64| {
        let facts = Facts {
            merged: Some(published + 1),
            publication: Some(Publication {
                published: Some(published),
                revisions: 1,
                ..Publication::default()
            }),
            ..Facts::default()
        };
        Row::of(&facts, &BTreeSet::new()).unwrap().first_pass
    };
    let since = at("2026-12-23T00:00:00Z").timestamp_millis();
    assert_eq!(since, REVISION_HISTORY_SINCE);
    // Before, an earlier revision can be missing, so the task is in no denominator.
    assert_eq!(first_pass(since - 1), None);
    assert_eq!(first_pass(since), Some(true));
}
