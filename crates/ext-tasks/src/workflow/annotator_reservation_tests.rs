//! A task's Project reservation ([`crate::reservation`]) goes at its durable terminal transition, against the wake
//! tests' fake Host: `task:cancel` gives it back before the task Instance is removed, and a recorded merge gives it back
//! in the merge's own transaction, while the removal of the Instance still fails.

use orbit_extension::task_pull_requests::TaskPullRequests as _;

use super::*;
use crate::reservation;

/// `task` owns the Project's annotator reservation.
async fn reserve(task: &Row) {
    tasks_store::sql(
        "INSERT INTO task_project_reservations (project_id, kind, task_id, batch_id, acquired_at)
         VALUES (?1, 'annotator', ?2, 'batch-a', ?3)",
    )
    .unwrap()
    .bind(task.project_id)
    .bind(task.id)
    .bind(tasks_store::ts(Utc::now()))
    .statement()
    .await
    .unwrap();
}

async fn owner(project: i64) -> Option<i64> {
    reservation::owner(project, reservation::Kind::Annotator)
        .await
        .unwrap()
        .map(|owner| owner.task)
}

fn destroys(fake: &Fake) -> usize {
    fake.calls()
        .iter()
        .filter(|call| **call == "instance_destroy")
        .count()
}

fn refuse_destroy(fake: &Fake) {
    *fake.destroy_refusal.lock().unwrap() = Some(Refusal::new(
        503,
        "node.unavailable",
        "Node dev is offline.",
    ));
}

#[laravel::test(app = app)]
async fn annotator_reservation_cancel_releases_before_the_instance_is_removed(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    reserve(&group).await;
    refuse_destroy(&fake);
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        crate::teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, "node.unavailable");
    assert_eq!(destroys(&fake), 1);
    // The removal failed and the task is still open with its Instance, yet the Project is free for a fresh batch.
    let task = tasks::find(group.id).await.unwrap();
    assert!(task.ended_at.is_none());
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(owner(group.project_id).await, None);
}

#[laravel::test(app = app)]
async fn annotator_reservation_a_merge_releases_before_teardown(_app: Application) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    reserve(&group).await;
    refuse_destroy(&fake);
    crate::merged::PullRequests
        .merged(
            group.project_id,
            7,
            Some("main".into()),
            Some(commit(HEAD)),
            None,
            Some(Utc::now()),
        )
        .await
        .unwrap();
    // The merge is recorded and the reservation went with it, before the background end ran at all.
    let task = tasks::find(group.id).await.unwrap();
    assert!(task.merged_at.is_some());
    assert!(task.ended_at.is_none());
    assert_eq!(owner(group.project_id).await, None);

    // The end commits completion immediately, keeps the Instance for cleanup retry, and the Project stays free.
    for _ in 0..600 {
        if destroys(&fake) > 0
            && crate::retries::get(group.id, crate::retries::RetryKind::Cleanup)
                .await
                .unwrap()
                .is_some()
        {
            break;
        }
        let running: Vec<Uuid> = fake
            .operations
            .lock()
            .unwrap()
            .iter()
            .filter(|run| run.job.is_some())
            .map(|run| run.facts.id)
            .collect();
        for id in running {
            fake.settle(id).await;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(destroys(&fake), 1);
    let ended = tasks::find(group.id).await.unwrap();
    assert_eq!(tasks::status_of(&ended).unwrap(), TaskStatus::Completed);
    assert!(ended.ended_at.is_some());
    assert!(
        tasks_store::task_instance(group.id)
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(owner(group.project_id).await, None);
}

#[laravel::test(app = app)]
async fn annotator_reservation_a_late_merge_of_an_earlier_task_keeps_its_successor(
    _app: Application,
) {
    let group = task_with_instance().await;
    published(&group).await;
    let _fake = fake("awake").await;
    // The successor took the Project after the earlier task gave it back.
    let successor = tasks_store::insert(
        &tasks_store::New {
            parent: None,
            objectives: None,
            project_id: group.project_id,
            title: "Annotations",
            brief: "Work the annotations.",
            status: "backlog",
            issue: None,
            runner: None,
            mode: None,
            owner: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await
    .unwrap();
    reserve(&tasks::find(successor).await.unwrap()).await;
    crate::merged::PullRequests
        .merged(
            group.project_id,
            7,
            Some("main".into()),
            Some(commit(HEAD)),
            None,
            Some(Utc::now()),
        )
        .await
        .unwrap();
    assert!(tasks::find(group.id).await.unwrap().merged_at.is_some());
    assert_eq!(owner(group.project_id).await, Some(successor));
}

#[laravel::test(app = app)]
async fn annotator_reservation_an_end_held_for_unsaved_work_keeps_the_reservation(
    _app: Application,
) {
    let group = task_with_instance().await;
    published(&group).await;
    let fake = fake("awake").await;
    reserve(&group).await;
    *fake.work_reply.lock().unwrap() = Some(Ok(conn_server_work(
        "dirty",
        &[checkout_row(
            orbit_proto::INSTANCE_WORKSPACE,
            &["src/lib.rs"],
            0,
            0,
        )],
    )));
    let refused = lifecycle::close(
        &fake.host(),
        group.id,
        lifecycle::End::Cancel,
        crate::teardown::Check::Work,
    )
    .await
    .unwrap_err();
    assert_eq!(refused.code, crate::teardown::HELD);
    // The end never happened: the task is still open, so it still owns the Project.
    assert!(tasks::find(group.id).await.unwrap().ended_at.is_none());
    assert_eq!(destroys(&fake), 0);
    assert_eq!(owner(group.project_id).await, Some(group.id));
}
