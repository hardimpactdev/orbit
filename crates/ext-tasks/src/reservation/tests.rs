use laravel::Application;

use super::*;
use crate::store::{New, insert};

const BATCH: &str = "batch-0193f6d2";

fn app() -> Application {
    crate::tests::app()
}

async fn project(id: i64) {
    sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (?1, 'p', ?2, ?2, 'github_app')")
        .unwrap()
        .bind(id)
        .bind(format!("P{id}"))
        .statement()
        .await
        .unwrap();
}

async fn new_task(project: i64) -> Result<i64, Refusal> {
    Ok(insert(
        &New {
            objectives: None,
            project_id: project,
            parent: None,
            title: "Annotations",
            brief: "Work the annotations.",
            status: "backlog",
            deliverables: None,
            issue: None,
            runner: None,
            mode: None,
            ready_at: None,
        },
        Utc::now(),
    )
    .await?)
}

async fn tasks() -> i64 {
    sql("SELECT COUNT(*) FROM tasks")
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap()
        .try_get(0)
        .unwrap()
}

async fn owned_by(project: i64) -> Option<i64> {
    owner(project, Kind::Annotator)
        .await
        .unwrap()
        .map(|owner| owner.task)
}

#[laravel::test(app = app)]
async fn annotator_reservation_concurrent_acceptances_create_one_task(_app: Application) {
    project(1).await;
    let (a, b) = tokio::join!(
        accept(1, Kind::Annotator, "batch-a", || new_task(1)),
        accept(1, Kind::Annotator, "batch-b", || new_task(1)),
    );
    let placed = [a.unwrap(), b.unwrap()];
    let created: Vec<i64> = placed
        .iter()
        .filter_map(|placed| match placed {
            Acceptance::Created { task } => Some(*task),
            _ => None,
        })
        .collect();
    assert_eq!(created.len(), 1, "{placed:?}");
    assert!(
        placed.contains(&Acceptance::Owned { task: created[0] }),
        "{placed:?}"
    );
    assert_eq!(tasks().await, 1);
    assert_eq!(owned_by(1).await, Some(created[0]));
}

#[laravel::test(app = app)]
async fn annotator_reservation_is_per_project(_app: Application) {
    project(1).await;
    project(2).await;
    let first = accept(1, Kind::Annotator, BATCH, || new_task(1))
        .await
        .unwrap();
    let other = accept(2, Kind::Annotator, BATCH, || new_task(2))
        .await
        .unwrap();
    assert!(matches!(first, Acceptance::Created { .. }));
    assert!(matches!(other, Acceptance::Created { .. }));
    assert_eq!(tasks().await, 2);
}

#[laravel::test(app = app)]
async fn annotator_reservation_the_database_refuses_a_second_owner(_app: Application) {
    project(1).await;
    let Acceptance::Created { task } = accept(1, Kind::Annotator, BATCH, || new_task(1))
        .await
        .unwrap()
    else {
        panic!("the free Project creates the task");
    };
    let second = new_task(1).await.unwrap();
    let refused = sql(
        "INSERT INTO task_project_reservations (project_id, kind, task_id, batch_id, acquired_at)
         VALUES (1, 'annotator', ?1, 'other', ?2)",
    )
    .unwrap()
    .bind(second)
    .bind(ts(Utc::now()))
    .statement()
    .await;
    assert!(refused.is_err());
    assert_eq!(owned_by(1).await, Some(task));
}

#[laravel::test(app = app)]
async fn annotator_reservation_a_refused_create_rolls_back_task_and_reservation(_app: Application) {
    project(1).await;
    let refused = accept(1, Kind::Annotator, BATCH, || async {
        new_task(1).await?;
        Err::<i64, _>(Refusal::new(
            422,
            "validation.failed",
            "The batch is empty.",
        ))
    })
    .await
    .unwrap_err();
    assert_eq!(refused.code, "validation.failed");
    assert_eq!(tasks().await, 0);
    assert_eq!(owned_by(1).await, None);
    // The Project is free for the next batch.
    assert!(matches!(
        accept(1, Kind::Annotator, BATCH, || new_task(1))
            .await
            .unwrap(),
        Acceptance::Created { .. }
    ));
}

#[laravel::test(app = app)]
async fn annotator_reservation_a_lost_race_rolls_back_its_task(_app: Application) {
    project(1).await;
    // A reservation committed by another acceptance after this one read the Project as free.
    let refused = accept(1, Kind::Annotator, BATCH, || async {
        let task = new_task(1).await?;
        let winner = new_task(1).await?;
        sql(
            "INSERT INTO task_project_reservations (project_id, kind, task_id, batch_id, acquired_at)
             VALUES (1, 'annotator', ?1, 'winner', ?2)",
        )?
        .bind(winner)
        .bind(ts(Utc::now()))
        .statement()
        .await
        .map_err(crate::database_error)?;
        Ok(task)
    })
    .await
    .unwrap_err();
    assert_eq!(refused.code, "tasks.reservation_taken");
    assert_eq!(tasks().await, 0);
    assert_eq!(owned_by(1).await, None);
}

#[laravel::test(app = app)]
async fn annotator_reservation_replays_the_same_batch(_app: Application) {
    project(1).await;
    let Acceptance::Created { task } = accept(1, Kind::Annotator, BATCH, || new_task(1))
        .await
        .unwrap()
    else {
        panic!("the free Project creates the task");
    };
    for _ in 0..2 {
        assert_eq!(
            accept(1, Kind::Annotator, BATCH, || new_task(1))
                .await
                .unwrap(),
            Acceptance::Replayed { task }
        );
    }
    assert_eq!(
        accept(1, Kind::Annotator, "batch-later", || new_task(1))
            .await
            .unwrap(),
        Acceptance::Owned { task }
    );
    assert_eq!(tasks().await, 1);
    assert!(
        accept(1, Kind::Annotator, "  ", || new_task(1))
            .await
            .is_err()
    );
}

#[laravel::test(app = app)]
async fn annotator_reservation_a_stale_owner_never_releases_its_successor(_app: Application) {
    project(1).await;
    let Acceptance::Created { task: first } = accept(1, Kind::Annotator, "batch-a", || new_task(1))
        .await
        .unwrap()
    else {
        panic!("the free Project creates the task");
    };
    assert_eq!(release(first).await.unwrap(), 1);
    let Acceptance::Created { task: second } =
        accept(1, Kind::Annotator, "batch-b", || new_task(1))
            .await
            .unwrap()
    else {
        panic!("a released Project takes a fresh batch");
    };
    assert_ne!(first, second);
    // The first task's delayed cleanup, its stored end included, runs after the successor took the Project.
    assert_eq!(release(first).await.unwrap(), 0);
    store::end(first, crate::model::TaskStatus::Cancelled, Utc::now())
        .await
        .unwrap();
    assert_eq!(owned_by(1).await, Some(second));
    // The successor's own end gives it back.
    store::end(second, crate::model::TaskStatus::Completed, Utc::now())
        .await
        .unwrap();
    assert_eq!(owned_by(1).await, None);
}
