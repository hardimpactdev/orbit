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
        default_branch: None,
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

/// A push can come in while the source is read, and before anything is recorded of the Project. Then only its commit counts, also if
/// the public repository was asked before it.
#[laravel::test(app = app)]
async fn a_push_counts_for_a_read_that_began_before_it(app: Application) {
    for public in [false, true] {
        let fake = app.resolve::<Fake>().await;
        if !public {
            projects(&app, 1).await;
        }
        for table in [
            "DELETE FROM task_project_sources",
            "DELETE FROM task_project_observations",
        ] {
            sql(table).unwrap().statement().await.unwrap();
        }
        let project = fake.project_by_id(1).await.unwrap().unwrap();
        let begin = async || source::Read::begin(1, "acme/shop main").await.unwrap();
        let save = async |begun: source::Read, digit: char| {
            let snapshot = Snapshot {
                source: ProjectSource {
                    branch: "main".into(),
                    commit: sha(digit),
                    public,
                },
                inventory: Inventory::from_lockfiles([]),
            };
            let saved = Saved::of(1).await.unwrap();
            let read = Some((begun, snapshot));
            let of = Observation::of(&*fake, "acme/shop", read, saved, &Revisions::new()).await;
            let (observation, _) = of.unwrap();
            observation.unwrap().save(&*fake, &project).await.unwrap();
        };
        commit(&fake, 1, None);
        let early = begin().await;
        push(Some('a'), 'b', 1).await;
        save(early, 'a').await;
        assert_eq!(recorded().await, [(sha('a'), false)], "public: {public}");
        save(begin().await, 'b').await;
        assert_eq!(recorded().await, [(sha('b'), true)], "public: {public}");
        // Not even a commit that no push told of is later than one that came in meanwhile.
        let early = begin().await;
        push(Some('b'), 'd', 2).await;
        save(early, 'c').await;
        assert_eq!(recorded().await, [(sha('b'), false)], "public: {public}");
        save(begin().await, 'd').await;
        assert_eq!(recorded().await, [(sha('d'), true)], "public: {public}");
        // A delivery that comes late meanwhile moved nothing.
        let early = begin().await;
        push(Some('8'), '9', 1).await;
        save(early, 'e').await;
        assert_eq!(recorded().await, [(sha('e'), true)], "public: {public}");
        sql("DELETE FROM task_project_sources")
            .unwrap()
            .statement()
            .await
            .unwrap();
    }
}

/// An agent that does not say which packages are public tells nothing that could end a finding, or take the place of an inventory
/// that can be matched.
#[laravel::test(app = app)]
async fn an_inventory_that_cannot_be_verified_ends_nothing(app: Application) {
    let fake = projects(&app, 1).await;
    let scanned = |digit, registries| {
        let package = |version: &str| Package {
            ecosystem: orbit_proto::dependencies::Ecosystem::Cargo,
            name: "itoa".into(),
            version: version.into(),
            unverified: registries,
        };
        let inventory = Inventory {
            registries,
            packages: vec![package(if registries { "1.0.0" } else { "2.0.0" })],
            head: Some(Head {
                commit: sha(digit),
                branch: Some("main".into()),
            }),
            ..Inventory::from_lockfiles([])
        };
        fake.sources.lock().unwrap().insert(1, Some(inventory));
    };
    // Without another one it is recorded, and nothing says that it is clean.
    scanned('a', false);
    observe_all(&fake).await;
    assert_eq!(recorded().await, [(sha('a'), false)]);
    scanned('b', true);
    observe_all(&fake).await;
    assert_eq!(recorded().await, [(sha('b'), true)]);
    scanned('c', false);
    observe_all(&fake).await;
    assert_eq!(recorded().await, [(sha('b'), false)]);
}

#[test]
fn findings_wait_while_their_package_is_not_known() {
    let package = |name: &str| Package {
        ecosystem: orbit_proto::dependencies::Ecosystem::Cargo,
        name: name.into(),
        version: "1.0.0".into(),
        unverified: false,
    };
    let update = |name, latest: &str| Update {
        package: package(name),
        latest: latest.into(),
    };
    let advisory = |name| Advisory {
        package: package(name),
        id: "GHSA-1".into(),
    };
    let mut matched = Matched {
        updates: BTreeSet::from([update("fixed", "3.0.0")]),
        advisories: BTreeSet::new(),
        evidence: Revisions::new(),
        unknown: vec![package("fixed"), package("unknown")],
    };
    let names = ["fixed", "unknown", "known"];
    matched.keep(
        names.map(|name| update(name, "2.0.0")).into(),
        names.map(advisory).into(),
    );
    let updates = matched.updates.iter();
    let updates: Vec<_> = updates
        .map(|update| {
            (
                &*update.package.name,
                &*update.latest,
                update.package.unverified,
            )
        })
        .collect();
    assert_eq!(
        updates,
        [("fixed", "3.0.0", false), ("unknown", "2.0.0", true)]
    );
    let advisories = matched.advisories.iter();
    let advisories: Vec<_> = advisories
        .map(|advisory| (&*advisory.package.name, advisory.package.unverified))
        .collect();
    assert_eq!(advisories, [("fixed", true), ("unknown", true)]);
}
