use super::*;
use orbit_extension::NodeFacts;
use store::{Admission, provider_template_idle};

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
        max_concurrent_vms: 2,
        vm_templates: vec!["base".into()],
        ..mac("nick")
    }
}

// The Gateway writes this same operation in the idle-check transaction.
async fn reserve(node: &NodeFacts, id: &str) -> bool {
    tasks::transaction(async {
        if !provider_template_idle(node, "base").await? { return Ok(false); }
        store::sql("INSERT INTO operations (id, node, kind, status, params)
            VALUES (?1, ?2, 'node.converge', 'running', '{\"provider_template\":{\"name\":\"base\"}}')")?
            .bind(id).bind(&node.name).statement().await.map_err(database_error)?;
        Ok(true)
    }).await.unwrap()
}

#[laravel::test(app = app)]
async fn provider_template_start_races_admission_and_release_drains_fifo(_app: Application) {
    let node = fixture().await;
    let nodes = std::slice::from_ref(&node);
    let runner = runner::Runner::from_columns(None, Some("base".into())).unwrap();
    let start = tasks::transaction(async {
        let task = requested(1).await;
        Ok((task, store::admit(task, &runner, nodes, Utc::now()).await?))
    });
    let (held, start) = tokio::join!(reserve(&node, "refresh"), start);
    let (task, admission) = start.unwrap();
    assert_eq!(held, matches!(admission, Admission::Queued { .. }));
    assert!(!reserve(&node, "duplicate").await);
    if !held {
        assert_eq!(admission, Admission::Slot("nick".into()));
        return;
    }
    assert_eq!(
        tasks::transaction(async { queue::take_next(nodes, &[], Utc::now()).await })
            .await
            .unwrap(),
        None
    );
    store::sql("UPDATE operations SET status = 'failed' WHERE id = 'refresh'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert_eq!(
        tasks::transaction(async { queue::take_next(nodes, &[], Utc::now()).await })
            .await
            .unwrap(),
        Some(task)
    );
    assert!(!reserve(&node, "active").await);
}

#[laravel::test(app = app)]
async fn provider_template_excludes_both_slots_but_not_other_hosts(_app: Application) {
    let node = fixture().await;
    let other = NodeFacts {
        name: "studio".into(),
        ..node.clone()
    };
    assert!(reserve(&node, "first").await);
    assert!(!reserve(&node, "duplicate").await);
    let runner =
        runner::Runner::from_columns(Some(node.name.clone()), Some("base".into())).unwrap();
    let task = requested(1).await;
    let nodes = [node.clone(), other];
    let admission =
        tasks::transaction(async { Ok(store::admit(task, &runner, &nodes, Utc::now()).await?) })
            .await
            .unwrap();
    assert_eq!(admission, Admission::Slot("studio".into()));
    assert_eq!(
        store::select_mac_task_placement(&runner, &nodes, &["studio".into()])
            .await
            .unwrap(),
        None
    );
    // A late wake may not borrow a second slot, or move its existing binding.
    let wake = requested(1).await;
    park(wake).await;
    assert!(
        !tasks::transaction(async { Ok(store::claim_vm_slot(wake, 7, &node).await?) })
            .await
            .unwrap()
    );
    let binding = store::task_instance(wake).await.unwrap().unwrap();
    assert_eq!(binding.host.as_deref(), Some("nick"));
    assert_eq!(binding.instance_id, Some(7));
    assert!(!binding.slot_held);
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
async fn provider_template_parked_binding_and_pinned_wake_win_even_without_a_slot(
    _app: Application,
) {
    let node = fixture().await;
    let task = requested(1).await;
    park(task).await;
    assert!(!reserve(&node, "parked").await);
    store::request_wake(task, Utc::now()).await.unwrap();
    let (held, wake) = tokio::join!(
        reserve(&node, "refresh"),
        tasks::transaction(async { Ok(store::claim_vm_slot(task, 7, &node).await?) })
    );
    assert!(!held);
    assert!(wake.unwrap());
}

#[laravel::test(app = app)]
async fn provider_template_pending_hinted_and_queued_work_precedes_refresh(_app: Application) {
    let node = fixture().await;
    let task = requested(1).await;
    assert!(!reserve(&node, "pending").await);
    let runner = runner::Runner::from_columns(None, Some("base".into())).unwrap();
    tasks::transaction(async { Ok(store::admit(task, &runner, &[], Utc::now()).await?) })
        .await
        .unwrap();
    // A capacity wait returns to the editable queue. It still prevents maintenance.
    store::return_to_queue(task).await.unwrap();
    assert!(store::task_instance(task).await.unwrap().is_none());
    let (held, start) = tokio::join!(
        reserve(&node, "refresh"),
        tasks::transaction(async {
            queue::take_next(std::slice::from_ref(&node), &[], Utc::now()).await
        })
    );
    assert!(!held);
    assert_eq!(start.unwrap(), Some(task));
    store::give_back_slot(task).await.unwrap();
    store::sql("UPDATE task_project_runners SET node = 'nick', vm_template = 'other'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert!(!reserve(&node, "hint").await);
    store::sql("UPDATE task_project_runners SET node = 'studio'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert!(!provider_template_idle(&node, "missing").await.unwrap());
    assert!(reserve(&node, "unrelated").await);
}

#[laravel::test(app = app)]
async fn provider_template_stale_operations_and_cli_installs_do_not_hold_slots(_app: Application) {
    let node = fixture().await;
    store::sql(
        "INSERT INTO operations (id, node, kind, status, params) VALUES
        ('old','nick','node.converge','cancelled','{\"provider_template\":{}}'),
        ('cli','nick','node.converge','running','{\"provider_cli\":true}'),
        ('other','studio','node.converge','running','{\"provider_template\":{}}'),
        ('live','nick','instance.wake','running','{}')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    assert!(!reserve(&node, "wake").await);
    store::sql("UPDATE operations SET status = 'failed' WHERE id = 'live'")
        .unwrap()
        .statement()
        .await
        .unwrap();
    store::sql("INSERT INTO capacity_reservations VALUES ('cli','nick')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    assert!(!reserve(&node, "busy").await);
    store::sql("DELETE FROM capacity_reservations")
        .unwrap()
        .statement()
        .await
        .unwrap();
    let runner = runner::Runner::from_columns(None, Some("base".into())).unwrap();
    assert_eq!(
        store::select_mac_task_placement(&runner, std::slice::from_ref(&node), &[])
            .await
            .unwrap(),
        Some("nick")
    );
    assert!(reserve(&node, "new").await);
}
