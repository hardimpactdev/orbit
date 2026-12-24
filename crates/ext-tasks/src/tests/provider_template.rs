use super::*;
use chrono::DateTime;
use orbit_extension::NodeFacts;
use store::{Admission, provider_template_idle, provider_template_turn};

async fn fixture() -> NodeFacts {
    store::sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
        .unwrap().statement().await.unwrap();
    store::sql("INSERT INTO task_project_runners VALUES (1, NULL, 'base')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    NodeFacts {
        task_instances: Some(true),
        max_concurrent_vms: 1,
        vm_templates: vec!["base".into()],
        ..mac("nick")
    }
}

fn runner() -> runner::Runner {
    runner::Runner::from_columns(None, Some("base".into())).unwrap()
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
}

/// The Gateway records a refresh request as this queued Operation: its place in the Mac FIFO.
async fn request(node: &str, id: &str, seconds: i64) {
    store::sql("INSERT INTO operations (id, node, kind, status, params, created_at)
        VALUES (?1, ?2, 'node.converge', 'queued', '{\"provider_template\":{\"name\":\"base\"}}', ?3)")
        .unwrap().bind(id).bind(node).bind(store::ts(at(seconds))).statement().await.unwrap();
}

/// The Gateway claims the turn in this same check-and-claim transaction.
async fn turn(node: &NodeFacts, id: &str) -> bool {
    tasks::transaction(async {
        if !provider_template_turn(node, "base", id).await? {
            return Ok(false);
        }
        store::sql("UPDATE operations SET status = 'running' WHERE id = ?1")?
            .bind(id)
            .statement()
            .await
            .map_err(database_error)?;
        Ok(true)
    })
    .await
    .unwrap()
}

async fn settle(id: &str, status: &str) {
    store::sql("UPDATE operations SET status = ?2 WHERE id = ?1")
        .unwrap()
        .bind(id)
        .bind(status)
        .statement()
        .await
        .unwrap();
}

async fn admit(task: i64, nodes: &[NodeFacts], seconds: i64) -> Admission {
    tasks::transaction(async { Ok(store::admit(task, &runner(), nodes, at(seconds)).await?) })
        .await
        .unwrap()
}

async fn next(nodes: &[NodeFacts]) -> Option<i64> {
    tasks::transaction(async { queue::take_next(nodes, &[], Utc::now()).await })
        .await
        .unwrap()
}

async fn finish(task: i64) {
    store::end(task, model::TaskStatus::Completed, Utc::now())
        .await
        .unwrap();
}

async fn idle(node: &NodeFacts) -> bool {
    provider_template_idle(node, "base").await.unwrap()
}

#[laravel::test(app = app)]
async fn provider_template_takes_its_fifo_turn_between_earlier_and_later_tasks(_app: Application) {
    let node = fixture().await;
    let nodes = std::slice::from_ref(&node);
    let running = requested(1).await;
    assert_eq!(
        admit(running, nodes, 0).await,
        Admission::Slot("nick".into())
    );
    let earlier = requested(1).await;
    assert_eq!(
        admit(earlier, nodes, 1).await,
        Admission::Queued { position: 1 }
    );
    request("nick", "refresh", 2).await;
    let later = requested(1).await;
    assert_eq!(
        admit(later, nodes, 3).await,
        Admission::Queued { position: 2 }
    );
    // The earlier task still goes first, and the waiting refresh holds nothing yet.
    assert!(!turn(&node, "refresh").await);
    finish(running).await;
    assert_eq!(next(nodes).await, Some(earlier));
    assert!(turn(&node, "refresh").await);
    // From its turn the Mac takes no new task and the refresh waits for the running one.
    assert!(!idle(&node).await);
    finish(earlier).await;
    assert_eq!(next(nodes).await, None);
    assert!(idle(&node).await);
    settle("refresh", "succeeded").await;
    assert_eq!(next(nodes).await, Some(later));
}

#[laravel::test(app = app)]
async fn provider_template_waiting_holds_nothing_and_reserves_only_against_later_starts(
    _app: Application,
) {
    let node = fixture().await;
    let nodes = std::slice::from_ref(&node);
    let busy = requested(1).await;
    assert_eq!(admit(busy, nodes, 0).await, Admission::Slot("nick".into()));
    let earlier = requested(1).await;
    assert_eq!(
        admit(earlier, nodes, 1).await,
        Admission::Queued { position: 1 }
    );
    request("nick", "refresh", 2).await;
    // A parked task on that Mac still wakes while the refresh waits.
    let parked = requested(1).await;
    park(parked).await;
    finish(busy).await;
    assert!(
        tasks::transaction(async { Ok(store::claim_vm_slot(parked, 7, &node).await?) })
            .await
            .unwrap()
    );
    store::release_refused_slot(parked, 7).await.unwrap();
    // A later start may not overtake the refresh on its Mac, even racing its turn.
    let later = requested(1).await;
    let (claimed, admission) = tokio::join!(turn(&node, "refresh"), admit(later, nodes, 3));
    assert!(!claimed);
    assert!(
        matches!(admission, Admission::Queued { .. }),
        "{admission:?}"
    );
    assert_eq!(next(nodes).await, Some(earlier));
    assert_eq!(next(nodes).await, None);
    assert!(turn(&node, "refresh").await);
    // The parked task is not lost, moved or blocked: it wakes on the held Mac.
    finish(earlier).await;
    assert!(
        tasks::transaction(async { Ok(store::claim_vm_slot(parked, 7, &node).await?) })
            .await
            .unwrap()
    );
    let binding = store::task_instance(parked).await.unwrap().unwrap();
    assert_eq!(binding.host.as_deref(), Some("nick"));
    assert!(binding.slot_held);
    assert!(!idle(&node).await);
    finish(parked).await;
    assert!(idle(&node).await);
    // Cancelled or failed, the refresh frees the Mac and the queue moves on.
    settle("refresh", "cancelled").await;
    assert_eq!(next(nodes).await, Some(later));
}

async fn park(task: i64) {
    store::sql("UPDATE task_instances SET host = 'nick' WHERE task_id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    store::provisioned(task, 7, Utc::now()).await.unwrap();
}

#[laravel::test(app = app)]
async fn provider_template_holds_one_mac_while_another_keeps_taking_tasks(_app: Application) {
    let node = fixture().await;
    let other = NodeFacts {
        name: "studio".into(),
        ..node.clone()
    };
    let nodes = [node.clone(), other.clone()];
    request("nick", "first", 0).await;
    request("studio", "second", 1).await;
    assert!(turn(&node, "first").await);
    // Only one Mac is held at a time, and the waiting one keeps nothing from later starts.
    assert!(!turn(&other, "second").await);
    let task = requested(1).await;
    assert_eq!(
        admit(task, &nodes, 2).await,
        Admission::Slot("studio".into())
    );
    assert_eq!(
        store::select_mac_task_placement(&runner(), &nodes, &[])
            .await
            .unwrap(),
        None
    );
    // A failed refresh frees its Mac at once; the next one takes its turn.
    settle("first", "failed").await;
    assert!(turn(&other, "second").await);
    let next_task = requested(1).await;
    assert_eq!(
        admit(next_task, &nodes, 3).await,
        Admission::Slot("nick".into())
    );
    assert!(!idle(&other).await);
    finish(task).await;
    assert!(idle(&other).await);
}

#[laravel::test(app = app)]
async fn provider_template_turn_waits_for_hinted_and_older_requests_only(_app: Application) {
    let node = fixture().await;
    let nodes = std::slice::from_ref(&node);
    let busy = requested(1).await;
    assert_eq!(admit(busy, nodes, 0).await, Admission::Slot("nick".into()));
    // A legacy hint for another template is an earlier request for this Mac.
    store::sql("UPDATE task_project_runners SET node = 'nick', vm_template = 'other'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let hinted = requested(1).await;
    let hint = runner::Runner::from_columns(Some("nick".into()), Some("other".into())).unwrap();
    assert!(matches!(
        tasks::transaction(async { Ok(store::admit(hinted, &hint, nodes, at(1)).await?) })
            .await
            .unwrap(),
        Admission::Queued { .. }
    ));
    request("nick", "refresh", 2).await;
    assert!(!turn(&node, "refresh").await);
    store::sql("UPDATE task_project_runners SET node = 'studio'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert!(
        !provider_template_turn(&node, "missing", "refresh")
            .await
            .unwrap()
    );
    // Stale refreshes and CLI installs claim nothing.
    store::sql(
        "INSERT INTO operations (id, node, kind, status, params, created_at) VALUES
        ('old','nick','node.converge','cancelled','{\"provider_template\":{}}','2020-01-01'),
        ('cli','nick','node.converge','running','{\"provider_cli\":true}','2020-01-01')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    assert!(turn(&node, "refresh").await);
    assert!(!turn(&node, "refresh").await);
    // Open Mac work keeps a held refresh from being sent.
    finish(busy).await;
    store::sql("INSERT INTO operations (id, node, kind, status, params) VALUES ('live','nick','instance.wake','running','{}')")
        .unwrap().statement().await.unwrap();
    assert!(!idle(&node).await);
    settle("live", "failed").await;
    store::sql("INSERT INTO capacity_reservations VALUES ('cli','nick')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert!(!idle(&node).await);
    store::sql("DELETE FROM capacity_reservations")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert!(idle(&node).await);
}
