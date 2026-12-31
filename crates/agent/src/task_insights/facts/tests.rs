use std::io::Read as _;

use orbit_proto::task_insights::{Flag, Period};
use uuid::Uuid;

use super::*;

const EPOCH: Uuid = Uuid::from_u128(1);
const LATER: Uuid = Uuid::from_u128(2);
const COPY: Uuid = Uuid::from_u128(3);
const NEXT: Uuid = Uuid::from_u128(4);
const SEED: u64 = 100;
const DAY: i64 = 86_400_000;

fn now() -> DateTime<Utc> {
    "2026-12-12T10:42:05Z".parse().unwrap()
}

/// A completed task that ended `ago` milliseconds before [`now`].
fn ended(id: i64, ago: i64) -> Facts {
    let at = now().timestamp_millis() - ago;
    Facts {
        id,
        project_id: 7,
        status: "completed".into(),
        ended: Some(at),
        merged: Some(at),
        ..Facts::default()
    }
}

/// The page of `changes` (revision, task, facts) between two revisions.
fn page(after: u64, upto: u64, changes: Vec<(u64, i64, Option<Facts>)>) -> Changes {
    let change = |(revision, task, facts)| Change {
        task,
        revision,
        facts,
    };
    Changes {
        format: FORMAT,
        epoch: EPOCH,
        copy: COPY,
        start: (after == 0).then_some(Start {
            replaces: None,
            seed: SEED,
        }),
        after,
        upto,
        at: now(),
        tasks: changes.into_iter().map(change).collect(),
    }
}

fn query(epoch: Uuid, revision: u64) -> Query {
    Query {
        project_id: None,
        period: Period::Week,
        now: now(),
        epoch,
        revision,
        deploying: std::collections::BTreeSet::new(),
    }
}

/// How many tasks the report over everything up to `revision` counts and how many merged of them, or how far the copy is. The
/// rolling summary has an answer exactly when the report has one.
fn counted(store: &Store, revision: u64) -> Result<(u64, u64), Cursor> {
    let report = store.answer(&query(EPOCH, revision)).unwrap();
    let rolling = RollingQuery {
        until: now(),
        epoch: EPOCH,
        revision,
    };
    match (&report, store.rolling(&rolling).unwrap()) {
        (Reply::Report(_), RollingReply::Summary(summary)) => assert_eq!(summary.until, now()),
        (Reply::Behind(report), RollingReply::Behind(rolling)) => assert_eq!(*report, rolling),
        (report, rolling) => panic!("{report:?}\n{rolling:?}"),
    }
    match report {
        Reply::Report(report) => Ok((report.current.tasks, report.current.merged)),
        Reply::Behind(cursor) => Err(cursor),
    }
}

fn apply(store: &Store, page: Changes) -> Cursor {
    store.sync(FactsCall::Apply(page)).unwrap()
}

const fn at(revision: u64, gap: bool) -> Cursor {
    Cursor {
        epoch: Some(EPOCH),
        copy: Some(COPY),
        seed: SEED,
        revision,
        gap,
    }
}

struct Folder(tempfile::TempDir);

impl Folder {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self) -> PathBuf {
        self.0.path().join("state/task-insights.jsonl")
    }

    /// The store as an agent that just started has it.
    fn store(&self) -> Store {
        Store::at(self.path())
    }

    fn text(&self) -> String {
        std::fs::read_to_string(self.path()).unwrap()
    }
}

#[test]
fn a_copy_takes_each_change_once_and_goes_on_after_a_restart() {
    let folder = Folder::new();
    let store = folder.store();
    assert_eq!(store.sync(FactsCall::Ask), Ok(Cursor::default()));
    assert_eq!(counted(&store, 0), Err(Cursor::default()));

    let first = page(
        0,
        2,
        vec![(1, 1, Some(ended(1, 0))), (2, 2, Some(ended(2, 0)))],
    );
    assert_eq!(apply(&store, first), at(2, false));
    // The Hub has more, so the first page alone is no answer.
    assert_eq!(counted(&store, 3), Err(at(2, false)));
    let open = Facts {
        merged: None,
        ..ended(2, 0)
    };
    let second = page(2, 4, vec![(3, 3, Some(ended(3, 0))), (4, 2, Some(open))]);
    assert_eq!(apply(&store, second.clone()), at(4, false));
    assert_eq!(counted(&store, 4), Ok((3, 2)));

    // The same page again, an older one, and one that overlaps change nothing that is newer.
    let stale = page(1, 3, vec![(2, 2, Some(ended(2, 0))), (3, 3, None)]);
    let overlap = page(2, 5, vec![(3, 3, None), (5, 5, Some(ended(5, 0)))]);
    for (again, revision, expected) in [
        (second, 4, (3, 2)),
        (stale, 4, (3, 2)),
        (overlap, 5, (4, 3)),
    ] {
        assert_eq!(apply(&store, again), at(revision, false));
        assert_eq!(counted(&store, revision), Ok(expected));
        assert_eq!(
            counted(&folder.store(), revision),
            Ok(expected),
            "after a restart"
        );
    }

    // A delete goes, and a restart does not bring it back.
    assert_eq!(
        apply(&folder.store(), page(5, 6, vec![(6, 1, None)])),
        at(6, false)
    );
    assert_eq!(counted(&folder.store(), 6), Ok((3, 2)));
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(folder.path()).unwrap().permissions(),
    );
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_missing_revision_leaves_no_answer_until_it_came() {
    let folder = Folder::new();
    let store = folder.store();
    apply(&store, page(0, 1, vec![(1, 1, Some(ended(1, 0)))]));
    // Revisions 2 and 3 never came. What the copy has is no answer any more, not even to an older question.
    let ahead = page(
        3,
        5,
        vec![(4, 4, Some(ended(4, 0))), (5, 5, Some(ended(5, 0)))],
    );
    assert_eq!(apply(&store, ahead.clone()), at(1, true));
    assert_eq!(apply(&store, ahead.clone()), at(1, true));
    for store in [&store, &folder.store()] {
        assert_eq!(counted(store, 1), Err(at(1, true)));
    }
    // A part of the repair is still a gap.
    assert_eq!(
        apply(&store, page(1, 3, vec![(2, 2, Some(ended(2, 0)))])),
        at(3, true)
    );
    assert_eq!(counted(&folder.store(), 3), Err(at(3, true)));
    assert_eq!(apply(&store, ahead), at(5, false));
    for store in [&store, &folder.store()] {
        assert_eq!(counted(store, 5), Ok((4, 4)));
    }
}

#[test]
fn another_epoch_answers_nothing_until_its_own_copy_is_made() {
    let folder = Folder::new();
    let store = folder.store();
    apply(&store, page(0, 9, vec![(9, 1, Some(ended(1, 0)))]));
    let behind = store.answer(&query(LATER, 0)).unwrap();
    assert_eq!(behind, Reply::Behind(at(9, false)));
    // A page that goes on in the other epoch does not mix with this one, and a first page has to name this copy.
    let other = |page: Changes, replaces| Changes {
        epoch: LATER,
        copy: NEXT,
        start: page.start.map(|start| Start { replaces, ..start }),
        ..page
    };
    let next = other(page(9, 10, vec![(10, 2, Some(ended(2, 0)))]), None);
    assert_eq!(apply(&store, next), at(9, false));
    let first = page(0, 1, vec![(1, 3, Some(ended(3, 0)))]);
    for replaces in [None, Some(NEXT)] {
        assert_eq!(apply(&store, other(first.clone(), replaces)), at(9, false));
    }
    let cursor = apply(&store, other(first, Some(COPY)));
    assert_eq!(
        (cursor.epoch, cursor.copy, cursor.revision),
        (Some(LATER), Some(NEXT), 1)
    );
    // The first page of the copy that went is no way back.
    let former = page(0, 9, vec![(9, 1, Some(ended(1, 0)))]);
    assert_eq!(apply(&store, former), cursor);
    for store in [&store, &folder.store()] {
        let Reply::Report(report) = store.answer(&query(LATER, 1)).unwrap() else {
            panic!("the copy is complete");
        };
        assert_eq!(report.current.tasks, 1);
        assert!(matches!(
            store.answer(&query(EPOCH, 0)),
            Ok(Reply::Behind(_))
        ));
    }
}

#[test]
fn a_torn_end_is_cut_off_and_sent_again() {
    let folder = Folder::new();
    let store = folder.store();
    apply(&store, page(0, 1, vec![(1, 1, Some(ended(1, 0)))]));
    let whole = folder.text();
    let second = page(1, 2, vec![(2, 2, Some(ended(2, 0)))]);
    apply(&store, second.clone());
    // The power went while the last line was written: it is not whole, or its place is empty.
    let line = folder.text()[whole.len()..].to_owned();
    for torn in [
        &line[..line.len() / 2],
        &line[..line.len() - 1],
        "\0\0\0\n\0",
    ] {
        std::fs::write(folder.path(), format!("{whole}{torn}")).unwrap();
        let store = folder.store();
        assert_eq!(counted(&store, 2), Err(at(1, false)));
        assert_eq!(folder.text(), whole);
        assert_eq!(apply(&store, second.clone()), at(2, false));
        assert_eq!(counted(&folder.store(), 2), Ok((2, 2)));
    }
    // A copy that another version made in another form is none.
    let other = whole.replace(&format!("\"format\":{FORMAT}"), "\"format\":0");
    std::fs::write(folder.path(), other).unwrap();
    assert_eq!(folder.store().sync(FactsCall::Ask), Ok(Cursor::default()));
}

#[test]
fn a_copy_keeps_what_a_window_can_reach_and_stays_small() {
    let folder = Folder::new();
    let store = folder.store();
    // Older than every window, but its merge, a flag or its open state is not.
    let old = 100 * DAY;
    let merged = Facts {
        merged: Some(now().timestamp_millis()),
        ..ended(2, old)
    };
    let flagged = Facts {
        flags: vec![Flag {
            reason: "turn_failed".into(),
            at: now().timestamp_millis() - DAY,
            cleared: true,
            cause: None,
        }],
        ..ended(3, old)
    };
    let open = Facts {
        status: "running".into(),
        ended: None,
        merged: None,
        started: Some(now().timestamp_millis() - old),
        ..ended(4, old)
    };
    let tasks = [ended(1, old), merged, flagged, open, ended(5, 80 * DAY)];
    let changes = |tasks: &[Facts]| {
        let tasks = tasks.iter().zip(1..);
        tasks
            .map(|(facts, revision)| (revision, facts.id, Some(facts.clone())))
            .collect()
    };
    apply(&store, page(0, 5, changes(&tasks)));
    let held = |store: &Store| -> Vec<i64> {
        store.sync(FactsCall::Ask).unwrap();
        store
            .copy
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .tasks
            .keys()
            .copied()
            .collect()
    };
    assert_eq!(held(&store), [2, 3, 4, 5]);
    // As time passes, what no window reaches any more goes.
    let later = Changes {
        at: now() + chrono::TimeDelta::days(10),
        ..page(5, 6, vec![])
    };
    apply(&store, later);
    assert_eq!(held(&store), [2, 3, 4]);
    assert_eq!(held(&folder.store()), [2, 3, 4]);

    // A task that changes all the time takes the place of one.
    let big = |revision: u64| Facts {
        attention: Some("x".repeat(1024 * 1024)),
        updated: i64::try_from(revision).ok(),
        ..tasks[3].clone()
    };
    for revision in 7..=20 {
        apply(
            &store,
            page(
                revision - 1,
                revision,
                vec![(revision, 4, Some(big(revision)))],
            ),
        );
    }
    let mut length = Vec::new();
    File::open(folder.path())
        .unwrap()
        .read_to_end(&mut length)
        .unwrap();
    assert!(size(&length) <= SMALL + 2 * 1024 * 1024, "{}", length.len());
    for store in [&store, &folder.store()] {
        assert_eq!(store.sync(FactsCall::Ask), Ok(at(20, false)));
        assert_eq!(held(store), [2, 3, 4]);
        let copy = store.copy.lock().unwrap();
        assert_eq!(copy.as_ref().unwrap().tasks[&4].updated, Some(20));
    }

    // Metrics left the node.
    assert_eq!(store.sync(FactsCall::Forget), Ok(Cursor::default()));
    assert!(!folder.path().exists());
    assert_eq!(
        folder.store().sync(FactsCall::Forget),
        Ok(Cursor::default())
    );
}

#[test]
fn a_page_that_contradicts_itself_or_cannot_be_written_changes_nothing() {
    let folder = Folder::new();
    let store = folder.store();
    apply(&store, page(0, 1, vec![(1, 1, Some(ended(1, 0)))]));
    let whole = folder.text();
    let good = page(1, 2, vec![(2, 2, Some(ended(2, 0)))]);
    for bad in [
        Changes {
            format: FORMAT + 1,
            ..good.clone()
        },
        Changes {
            upto: 0,
            ..good.clone()
        },
        Changes {
            start: Some(Start {
                replaces: Some(COPY),
                seed: SEED,
            }),
            ..good.clone()
        },
        page(1, 2, vec![(3, 2, None)]),
        page(1, 2, vec![(1, 2, None)]),
        page(1, 2, vec![(2, 3, Some(ended(2, 0)))]),
    ] {
        let refused = store.sync(FactsCall::Apply(bad)).unwrap_err();
        assert!(refused.starts_with("validation.failed: "), "{refused}");
        assert_eq!(
            (counted(&store, 1), folder.text()),
            (Ok((1, 1)), whole.clone())
        );
    }
    // The file is gone, and a folder is in its place.
    std::fs::remove_file(folder.path()).unwrap();
    std::fs::create_dir(folder.path()).unwrap();
    let failed = store.sync(FactsCall::Apply(good.clone())).unwrap_err();
    assert!(
        failed.starts_with("metrics.task_facts_failed: "),
        "{failed}"
    );
    assert!(store.answer(&query(EPOCH, 1)).is_err());
    std::fs::remove_dir(folder.path()).unwrap();
    assert_eq!(counted(&store, 1), Err(Cursor::default()));
}

/// The first page of a copy that has gone on is as stale as any other page.
#[test]
fn a_superseded_first_page_changes_nothing() {
    let folder = Folder::new();
    let store = folder.store();
    let first = page(
        0,
        2,
        vec![(1, 1, Some(ended(1, 0))), (2, 2, Some(ended(2, 0)))],
    );
    apply(&store, first.clone());
    // A late correction and a delete.
    let open = Facts {
        merged: None,
        ..ended(2, 0)
    };
    apply(&store, page(2, 4, vec![(3, 2, Some(open)), (4, 1, None)]));
    let whole = store.sync(FactsCall::Ask).unwrap();
    let text = folder.text();
    for store in [&store, &folder.store()] {
        assert_eq!(apply(store, first.clone()), whole);
        assert_eq!(counted(store, 4), Ok((1, 0)));
    }
    assert_eq!(folder.text(), text);
    // Nor does it hide a gap, which a copy that was made anew does not have.
    let gap = apply(&store, page(5, 6, vec![(6, 3, Some(ended(3, 0)))]));
    assert!(gap.gap);
    for store in [&store, &folder.store()] {
        assert_eq!(apply(store, first.clone()), gap);
    }
    let anew = Changes {
        copy: NEXT,
        start: Some(Start {
            replaces: Some(COPY),
            seed: SEED,
        }),
        ..first.clone()
    };
    let cursor = apply(&store, anew);
    assert_eq!(
        (cursor.copy, cursor.revision, cursor.gap),
        (Some(NEXT), 2, false)
    );
    for store in [&store, &folder.store()] {
        assert_eq!(apply(store, first.clone()), cursor);
        assert_eq!(counted(store, 2), Ok((2, 2)));
    }
}
