use laravel::{Application, container::Inject};
use orbit_proto::{dependencies::Head, instance_check::Commit};

use super::*;
use crate::workflow::wake_tests::{Fake, app};

const PATIENCE: Duration = Duration::from_millis(200);

fn sha(digit: char) -> String {
    String::from(digit).repeat(40)
}

/// Lockfiles without a package at the commit `digit` of `main`. No feed is needed to know that nothing is pending.
fn commit(fake: &Fake, project: i64, digit: Option<char>) {
    let inventory = digit.map(|digit| Inventory {
        head: Some(Head {
            commit: sha(digit),
            branch: Some("main".into()),
        }),
        ..Inventory::from_lockfiles([])
    });
    fake.sources.lock().unwrap().insert(project, inventory);
}

/// The Projects 1 to `count`, whose default Instances are at the commit `a`.
async fn projects(app: &Application, count: i64) -> Inject<Fake> {
    let fake = app.resolve::<Fake>().await;
    for id in 1..=count {
        sql(
            "INSERT INTO projects (id, name, slug, code, source_access, repository_identity)
             VALUES (?1, ?1, ?1, ?1, 'none', 'git.example.com/acme/' || ?1)",
        )
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
        commit(&fake, id, Some('a'));
    }
    fake
}

async fn observe_all(fake: &Fake) {
    sql("UPDATE task_project_sources SET attempted_at = '2026-01-01T00:00:00Z'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    reconcile(fake, &refreshes().await.unwrap(), PATIENCE)
        .await
        .unwrap();
}

/// The commit of each observation, and whether that is confirmed.
async fn recorded() -> Vec<(String, bool)> {
    sql("SELECT commit_sha, evidence IS NOT NULL FROM task_project_observations ORDER BY project_id")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
        .collect()
}

async fn push(before: Option<char>, head: char, pushed_at: i64) {
    let parse = |digit| Commit::parse(&sha(digit)).unwrap();
    let (before, head) = (before.map(parse), parse(head));
    let push = Push {
        branch: "main",
        before: before.as_ref(),
        head: &head,
        pushed_at: Some(pushed_at),
    };
    pushed(1, &push).await.unwrap();
}

#[laravel::test(app = app)]
async fn projects_whose_nodes_never_answer_hold_up_no_other(app: Application) {
    let count = i64::try_from(CONCURRENCY).unwrap() + 2;
    let fake = projects(&app, count).await;
    observe_all(&fake).await;
    assert!(recorded().await.iter().all(|row| row.1), "all are good");

    // As many as are read at once, and they come first.
    let away = count - 2;
    for id in 1..=count {
        commit(&fake, id, (id > away).then_some('b'));
    }
    observe_all(&fake).await;
    for (id, row) in (1..).zip(recorded().await) {
        let answered = id > away;
        let commit = if answered { 'b' } else { 'a' };
        assert_eq!(row, (sha(commit), answered), "Project {id}");
    }
}

#[laravel::test(app = app)]
async fn changes_share_a_read_that_has_not_begun_and_no_other(app: Application) {
    let fake = projects(&app, 1).await;
    let hold = refreshes().await.unwrap();
    let slots = hold.slots.acquire_many(4).await.unwrap();
    for _ in 0..3 {
        source_changed(1).await.unwrap();
    }
    assert!(fake.scans.lock().unwrap().is_empty());
    commit(&fake, 1, Some('b'));
    drop(slots);
    settled().await;
    assert_eq!(*fake.scans.lock().unwrap(), [1]);
    assert_eq!(recorded().await, [(sha('b'), true)]);
    // One that comes later reads what it changed.
    source_changed(1).await.unwrap();
    settled().await;
    assert_eq!(*fake.scans.lock().unwrap(), [1, 1]);
}

#[laravel::test(app = app)]
async fn a_commit_that_a_push_left_behind_is_not_confirmed(app: Application) {
    let fake = projects(&app, 1).await;
    observe_all(&fake).await;
    assert_eq!(recorded().await, [(sha('a'), true)]);

    // The checkout stays where it is, also through the next reads.
    push(Some('a'), 'b', 2).await;
    settled().await;
    observe_all(&fake).await;
    assert_eq!(recorded().await, [(sha('a'), false)]);
    // Neither twice nor late does a delivery change that, or have anything read.
    let scans = fake.scans.lock().unwrap().len();
    push(Some('a'), 'b', 2).await;
    push(Some('9'), 'a', 1).await;
    settled().await;
    assert_eq!(fake.scans.lock().unwrap().len(), scans);
    assert_eq!(recorded().await, [(sha('a'), false)]);

    // A commit of which no push told can be a later one.
    commit(&fake, 1, Some('c'));
    observe_all(&fake).await;
    assert_eq!(recorded().await, [(sha('c'), true)]);
    // One that is known to be older does not take its place.
    commit(&fake, 1, Some('a'));
    observe_all(&fake).await;
    assert_eq!(recorded().await, [(sha('c'), false)]);
    // The branch goes back, and the checkout is there.
    push(Some('c'), 'a', 3).await;
    settled().await;
    assert_eq!(recorded().await, [(sha('a'), true)]);
}

/// A push can come in while the source is read, and before anything is recorded of the Project.
#[laravel::test(app = app)]
async fn a_push_counts_for_a_read_that_began_before_it(app: Application) {
    let fake = projects(&app, 1).await;
    let project = fake.project_by_id(1).await.unwrap().unwrap();
    let read = async || {
        source::attempt(1, "acme/shop main").await.unwrap();
        let (source, inventory) = dependencies::default_branch(&*fake, &project, None)
            .await
            .unwrap();
        let read = Some(Snapshot { source, inventory });
        let saved = Saved::of(1).await.unwrap();
        let of = Observation::of(&*fake, "acme/shop", read, saved, &Revisions::new()).await;
        of.unwrap().0.unwrap()
    };
    let first = read().await;
    commit(&fake, 1, None);
    push(Some('a'), 'b', 1).await;
    first.save(&*fake, &project).await.unwrap();
    assert_eq!(recorded().await, [(sha('a'), false)]);
    commit(&fake, 1, Some('b'));
    read().await.save(&*fake, &project).await.unwrap();
    assert_eq!(recorded().await, [(sha('b'), true)]);
}
