use laravel::Application;
use orbit_proto::dependencies::{Head, Inventory};

use super::*;
use crate::workflow::wake_tests::{Fake, app};

/// Lockfiles without a package, at `commit` of the default branch. No feed is needed to know that nothing is pending.
fn committed(commit: &str) -> Inventory {
    Inventory {
        head: Some(Head {
            commit: commit.into(),
            branch: Some("main".into()),
        }),
        ..Inventory::from_lockfiles([])
    }
}

/// A Hub with the Projects 1 to `count`, whose default Instances are at the commit `old`.
async fn projects(app: &Application, count: i64) -> laravel::container::Inject<Fake> {
    let fake = app.resolve::<Fake>().await;
    for id in 1..=count {
        sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (?1, ?1, ?1, ?1, 'none')")
            .unwrap()
            .bind(id)
            .statement()
            .await
            .unwrap();
        commit(&fake, id, Some("old"));
    }
    fake
}

fn commit(fake: &Fake, project: i64, commit: Option<&str>) {
    fake.sources
        .lock()
        .unwrap()
        .insert(project, commit.map(committed));
}

/// Each observation: its Project, its commit, whether it is confirmed, and its scan.
async fn recorded() -> Vec<(i64, Option<String>, bool, i64)> {
    sql("SELECT project_id, commit_sha, evidence IS NOT NULL, scan_seq FROM task_project_observations ORDER BY project_id")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| {
            (
                row.try_get(0).unwrap(),
                row.try_get(1).unwrap(),
                row.try_get(2).unwrap(),
                row.try_get(3).unwrap(),
            )
        })
        .collect()
}

#[laravel::test(app = app)]
async fn projects_whose_nodes_never_answer_hold_up_no_other(app: Application) {
    let count = i64::try_from(CONCURRENCY).unwrap() + 2;
    let fake = projects(&app, count).await;
    let patience = Duration::from_millis(200);
    observe_all(&*fake, patience).await.unwrap();
    assert!(recorded().await.iter().all(|row| row.2), "all are good");

    // As many as are read at once, and they come first.
    for id in 1..count - 1 {
        commit(&fake, id, None);
    }
    for id in count - 1..=count {
        commit(&fake, id, Some("new"));
    }
    observe_all(&*fake, patience).await.unwrap();
    for (id, commit, confirmed, scan) in recorded().await {
        let answered = id >= count - 1;
        let expected = if answered { "new" } else { "old" };
        assert_eq!(commit.as_deref(), Some(expected), "Project {id}");
        assert_eq!(confirmed, answered, "Project {id}");
        assert!(scan > count, "Project {id} has the scan that failed too");
    }
}

#[laravel::test(app = app)]
async fn a_scan_that_started_earlier_replaces_nothing_of_a_later_one(app: Application) {
    let fake = projects(&app, 1).await;
    let project = fake.project_by_id(1).await.unwrap().unwrap();
    let save = async |commit_sha: &str, scan_seq: i64| {
        commit(&fake, 1, Some(commit_sha));
        let scanned = scan(&*fake, &project).await.unwrap();
        scanned.save(&*fake, &project, scan_seq).await.unwrap()
    };
    let row = |commit: &str, confirmed, scan| vec![(1, Some(commit.to_owned()), confirmed, scan)];
    let (first, second, third) = (
        next_scan().await.unwrap(),
        next_scan().await.unwrap(),
        next_scan().await.unwrap(),
    );
    assert!(first < second && second < third);

    assert!(save("b", second).await, "the first observation is new");
    // The slower one ends now, well or not.
    assert!(!save("a", first).await);
    assert_eq!(recorded().await, row("b", true, second));
    record_failure(1, first).await.unwrap();
    assert_eq!(recorded().await, row("b", true, second));

    // What counts is the scan, not the commit: someone went back to an earlier one.
    assert!(!save("a", third).await, "only the commit differs");
    assert_eq!(recorded().await, row("a", true, third));
    let failed = next_scan().await.unwrap();
    record_failure(1, failed).await.unwrap();
    assert_eq!(recorded().await, row("a", false, failed));
    assert!(!save("b", third).await);
    assert_eq!(recorded().await, row("a", false, failed));
}

#[laravel::test(app = app)]
async fn a_project_that_was_never_read_is_recorded_as_unknown(app: Application) {
    projects(&app, 1).await;
    record_failure(1, next_scan().await.unwrap()).await.unwrap();
    assert_eq!(recorded().await, [(1, None, false, 1)]);
    let unknown = sql(
        "SELECT count(*) FROM task_project_observations
         WHERE coalesce(inventory, pending_updates, pending_advisories, repository, branch, observed_at) IS NULL
           AND refreshed_at IS NOT NULL",
    );
    assert_eq!(
        unknown.unwrap().scalar::<i64>().await.unwrap(),
        Some(1),
        "nothing says that it is clean"
    );
    // One that was removed meanwhile is not recorded.
    record_failure(2, next_scan().await.unwrap()).await.unwrap();
    assert_eq!(recorded().await.len(), 1);
}
