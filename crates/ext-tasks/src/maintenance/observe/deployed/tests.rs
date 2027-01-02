use laravel::{Application, container::Inject};
use orbit_proto::dependencies::{Ecosystem, Observed, Package};
use tokio::sync::watch;

use super::{
    super::settled,
    Standing::{Confirmed, Unproven},
    *,
};
use crate::workflow::wake_tests::{Fake, app};

const AWAY: &str = "dependencies.agent_unavailable";

fn sha(digit: char) -> String {
    String::from(digit).repeat(40)
}

/// One locked package whose version is `digit`, in a workspace at that commit.
fn workspace(digit: char) -> Inventory {
    Inventory {
        lockfiles: vec!["Cargo.lock".into()],
        packages: vec![Package {
            ecosystem: Ecosystem::Cargo,
            name: "fixture".into(),
            version: digit.into(),
            unverified: false,
        }],
        registries: true,
        head: None,
        observed: Some(Observed {
            commit: Some(sha(digit)),
            ..Default::default()
        }),
    }
}

/// The Instances 1 to `count` of one Project.
async fn instances(app: &Application, count: i64) -> Inject<Fake> {
    sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'none')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    for id in 1..=count {
        sql("INSERT INTO instances (id, project_id, node, name)
             VALUES (?1, 1, (SELECT id FROM nodes WHERE name = 'dev'), 'instance-' || ?1)")
        .unwrap()
        .bind(id)
        .statement()
        .await
        .unwrap();
    }
    app.resolve::<Fake>().await
}

fn has(fake: &Fake, instance: i64, answer: HostResult<Inventory>) {
    let mut workspaces = fake.workspaces.lock().unwrap();
    workspaces.insert(instance, (answer, None));
}

/// What `has` says, once the sender is gone.
fn has_later(fake: &Fake, instance: i64, answer: Inventory) -> watch::Sender<()> {
    let (held, until) = watch::channel(());
    let mut workspaces = fake.workspaces.lock().unwrap();
    workspaces.insert(instance, (Ok(answer), Some(until)));
    held
}

fn away() -> HostResult<Inventory> {
    Err(Refusal::new(502, AWAY, "The node is away."))
}

fn event(instance: i64, deployment: i64, digit: char) -> InstanceDeployed {
    InstanceDeployed {
        instance_id: instance,
        deployment_id: deployment,
        commit: Some(sha(digit)),
    }
}

fn scans(fake: &Fake) -> Vec<i64> {
    std::mem::take(&mut *fake.workspace_scans.lock().unwrap())
}

/// The version that is recorded of the package of `instance`, and whether that is confirmed.
async fn version(instance: i64) -> Option<(String, Standing)> {
    let (inventory, standing) = recorded(&*laravel::resolve::<Fake>().await.unwrap(), instance)
        .await
        .unwrap()?;
    Some((inventory.packages[0].version.clone(), standing))
}

/// The attempts of `instance`, the minutes until the next one and the last error.
async fn owed(instance: i64) -> (i64, Option<i64>, Option<String>) {
    let row = sql(
        "SELECT attempts, CAST(round((julianday(next_at) - julianday('now')) * 1440) AS INTEGER), last_error
         FROM task_instance_observations WHERE instance_id = ?1",
    )
    .unwrap()
    .bind(instance)
    .select_one()
    .await
    .unwrap()
    .unwrap();
    (
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        row.try_get(2).unwrap(),
    )
}

/// The minute tick once every retry that waits is due.
async fn retry_now() {
    sql("UPDATE task_instance_observations SET next_at = '2026-01-01T00:00:00Z' WHERE next_at IS NOT NULL")
        .unwrap()
        .statement()
        .await
        .unwrap();
    tick().await.unwrap();
    settled().await;
}

#[laravel::test(app = app)]
async fn a_deployment_has_its_own_instance_read_once(app: Application) {
    let fake = instances(&app, 2).await;
    for id in [1, 2] {
        has(&fake, id, Ok(workspace('a')));
    }
    deployed(&event(1, 5, 'a')).await.unwrap();
    settled().await;
    assert_eq!(scans(&fake), [1]);
    assert_eq!(version(1).await, Some(('a'.into(), Confirmed)));
    assert_eq!(version(2).await, None);

    // Neither the same one again, an earlier one that comes late, a Hub start nor any later tick reads it again.
    has(&fake, 1, Ok(workspace('b')));
    deployed(&event(1, 5, 'a')).await.unwrap();
    deployed(&event(1, 4, 'b')).await.unwrap();
    *fake.deployed_instances.lock().unwrap() = vec![event(1, 5, 'a')];
    reconcile().await.unwrap();
    retry_now().await;
    assert_eq!(scans(&fake), Vec::<i64>::new());
    assert_eq!(version(1).await, Some(('a'.into(), Confirmed)));

    // A Hub start makes up for a signal that got lost.
    *fake.deployed_instances.lock().unwrap() = vec![event(1, 5, 'a'), event(2, 6, 'a')];
    reconcile().await.unwrap();
    settled().await;
    assert_eq!(scans(&fake), [2]);
}

#[laravel::test(app = app)]
async fn a_late_answer_does_not_replace_a_rollback_to_an_older_release(app: Application) {
    let fake = instances(&app, 1).await;
    has(&fake, 1, Ok(workspace('a')));
    deployed(&event(1, 1, 'a')).await.unwrap();
    settled().await;

    // The retry for `b` is under way while the Instance goes back to `a`.
    has(&fake, 1, away());
    deployed(&event(1, 2, 'b')).await.unwrap();
    settled().await;
    scans(&fake);
    let held = has_later(&fake, 1, workspace('b'));
    sql("UPDATE task_instance_observations SET next_at = '2026-01-01T00:00:00Z'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    retry().await.unwrap();
    while fake.workspace_scans.lock().unwrap().is_empty() {
        tokio::task::yield_now().await;
    }
    has(&fake, 1, Ok(workspace('a')));
    deployed(&event(1, 3, 'a')).await.unwrap();
    // It does not wait for the earlier one.
    while version(1).await != Some(('a'.into(), Confirmed)) {
        tokio::task::yield_now().await;
    }
    drop(held);
    settled().await;
    assert_eq!(scans(&fake), [1, 1]);
    assert_eq!(version(1).await, Some(('a'.into(), Confirmed)));
    assert_eq!(owed(1).await, (1, None, None));
}

#[laravel::test(app = app)]
async fn a_failed_read_keeps_the_last_evidence_as_stale_and_is_retried_a_few_times(
    app: Application,
) {
    let fake = instances(&app, 1).await;
    has(&fake, 1, Ok(workspace('a')));
    deployed(&event(1, 1, 'a')).await.unwrap();
    settled().await;

    has(&fake, 1, away());
    deployed(&event(1, 2, 'b')).await.unwrap();
    settled().await;
    scans(&fake);
    for (begun, wait) in (1..).zip(RETRIES) {
        assert_eq!(owed(1).await, (begun, Some(wait), Some(AWAY.into())));
        assert_eq!(version(1).await, Some(('a'.into(), Unproven)));
        // It waits for its time.
        retry().await.unwrap();
        settled().await;
        assert_eq!(scans(&fake), Vec::<i64>::new());
        retry_now().await;
        assert_eq!(scans(&fake), [1]);
    }
    assert_eq!(owed(1).await, (6, None, Some(AWAY.into())));
    retry_now().await;
    assert_eq!(scans(&fake), Vec::<i64>::new());

    // A Hub that starts cannot tell whether the agent returned meanwhile.
    reconcile().await.unwrap();
    settled().await;
    assert_eq!(scans(&fake), [1]);
    retry_now().await;
    assert_eq!(scans(&fake), Vec::<i64>::new());

    // Another node's agent changes nothing. Its own gives it one more attempt, and only while something is owed.
    has(&fake, 1, Ok(workspace('b')));
    returned("other").await.unwrap();
    settled().await;
    assert_eq!(scans(&fake), Vec::<i64>::new());
    for asked in [vec![1], vec![]] {
        returned("dev").await.unwrap();
        settled().await;
        assert_eq!(scans(&fake), asked);
    }
    assert_eq!(version(1).await, Some(('b'.into(), Confirmed)));
}

#[laravel::test(app = app)]
async fn an_instance_that_does_not_answer_holds_up_no_other(app: Application) {
    let fake = instances(&app, 2).await;
    let _held = has_later(&fake, 1, workspace('a'));
    has(&fake, 2, Ok(workspace('a')));
    deployed(&event(1, 1, 'a')).await.unwrap();
    deployed(&event(2, 2, 'a')).await.unwrap();
    while version(2).await.is_none() {
        tokio::task::yield_now().await;
    }
    assert_eq!(version(1).await, None);
}

#[laravel::test(app = app)]
async fn a_read_that_takes_too_long_is_cut_off_and_retried(app: Application) {
    let fake = instances(&app, 1).await;
    has(&fake, 1, away());
    deployed(&event(1, 1, 'a')).await.unwrap();
    settled().await;
    let _held = has_later(&fake, 1, workspace('a'));
    sql("UPDATE task_instance_observations SET next_at = '2026-01-01T00:00:00Z'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let error = update(&*fake, 1, 1, Duration::from_millis(50)).await;
    assert_eq!(error.unwrap_err().code, "dependencies.timed_out");
    assert_eq!(
        owed(1).await,
        (2, Some(3), Some("dependencies.timed_out".into()))
    );
}

#[laravel::test(app = app)]
async fn only_evidence_of_the_deployed_commit_is_confirmed(app: Application) {
    let fake = instances(&app, 1).await;
    // A newer deployment that is under way, or one that failed, can have moved it.
    has(&fake, 1, Ok(workspace('b')));
    deployed(&event(1, 1, 'a')).await.unwrap();
    settled().await;
    assert_eq!(version(1).await, None);
    let changed = Some("dependencies.revision_changed".to_owned());
    assert_eq!(owed(1).await, (1, Some(1), changed));

    // An older agent does not tell what it read, and it is not asked again.
    let older = Inventory {
        observed: None,
        ..workspace('a')
    };
    has(&fake, 1, Ok(older));
    retry_now().await;
    assert_eq!(version(1).await, Some(('a'.into(), Unproven)));
    assert_eq!(owed(1).await, (2, None, None));

    // A lockfile that is refused is the same the next time.
    let code = "dependencies.lockfile_invalid";
    has(&fake, 1, Err(Refusal::new(422, code, "It is invalid.")));
    deployed(&event(1, 2, 'b')).await.unwrap();
    settled().await;
    assert_eq!(owed(1).await, (1, None, Some(code.into())));
    assert_eq!(version(1).await, Some(('a'.into(), Unproven)));
}

#[laravel::test(app = app)]
async fn a_refused_lockfile_is_not_read_again_when_the_agent_is_back(app: Application) {
    let fake = instances(&app, 2).await;
    for (code, deployment) in [
        ("dependencies.lockfile_invalid", 1),
        ("dependencies.inventory_too_large", 11),
    ] {
        has(&fake, 1, Err(Refusal::new(422, code, "It is refused.")));
        has(&fake, 2, away());
        deployed(&event(1, deployment, 'a')).await.unwrap();
        deployed(&event(2, deployment + 1, 'a')).await.unwrap();
        settled().await;
        scans(&fake);

        // Another Instance of that node is still owed, and only that one is read.
        for digit in ['a', 'a'] {
            returned("dev").await.unwrap();
            settled().await;
            assert_eq!(scans(&fake), [2], "{code}");
            has(&fake, 2, Ok(workspace(digit)));
        }
        returned("dev").await.unwrap();
        reconcile().await.unwrap();
        retry_now().await;
        assert_eq!(scans(&fake), Vec::<i64>::new(), "{code}");
        assert_eq!(owed(1).await, (1, None, Some(code.into())));

        // The next deployment can have another lockfile.
        has(&fake, 1, Ok(workspace('b')));
        deployed(&event(1, deployment + 2, 'b')).await.unwrap();
        settled().await;
        assert_eq!(scans(&fake), [1]);
        assert_eq!(version(1).await, Some(('b'.into(), Confirmed)));
    }
}
