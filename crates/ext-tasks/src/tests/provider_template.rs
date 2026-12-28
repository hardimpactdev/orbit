use super::*;
use chrono::DateTime;
use orbit_extension::NodeFacts;
use orbit_proto::instance::INSTANCE_VM_LIMIT_REACHED;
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
    runner::Runner::from_columns(None, None, Some("base".into())).unwrap()
}

fn at(seconds: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
}

/// The Hub records a refresh request as this queued Operation: its place in the Mac FIFO.
async fn request(node: &str, id: &str, seconds: i64) {
    request_template(node, "base", id, seconds).await;
}

async fn request_template(node: &str, template: &str, id: &str, seconds: i64) {
    store::sql("INSERT INTO operations (id, node, kind, status, params, created_at)
        VALUES (?1, (SELECT id FROM nodes WHERE name = ?2), 'node.converge', 'queued', json_object('provider_template', json_object('name', ?4)), ?3)")
        .unwrap().bind(id).bind(node).bind(store::ts(at(seconds))).bind(template).statement().await.unwrap();
}

async fn turn(node: &NodeFacts, id: &str) -> bool {
    turn_among(std::slice::from_ref(node), id).await
}

/// The Hub claims the turn in this same check-and-claim transaction.
async fn turn_among(nodes: &[NodeFacts], id: &str) -> bool {
    tasks::transaction(async {
        if !provider_template_turn(nodes, id).await? {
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

/// A requested task whose own runner names `template`, and `node` as its hint.
async fn requested_on(node: Option<&str>, template: &str) -> (i64, runner::Runner) {
    let task = requested(1).await;
    store::sql("UPDATE tasks SET runner_node = (SELECT id FROM nodes WHERE name = ?2), runner_template = ?3 WHERE id = ?1")
        .unwrap()
        .bind(task)
        .bind(node)
        .bind(template)
        .statement()
        .await
        .unwrap();
    let runner = runner::Runner::from_columns(
        node.map(orbit_extension::testing::node_id),
        node.map(str::to_owned),
        Some(template.to_owned()),
    )
    .unwrap();
    (task, runner)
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
    admit_on(task, &runner(), nodes, seconds).await
}

async fn admit_on(
    task: i64,
    runner: &runner::Runner,
    nodes: &[NodeFacts],
    seconds: i64,
) -> Admission {
    tasks::transaction(async { Ok(store::admit(task, runner, nodes, at(seconds)).await?) })
        .await
        .unwrap()
}

async fn next(nodes: &[NodeFacts]) -> Option<i64> {
    tasks::transaction(async { queue::take_next(nodes, &[], Utc::now()).await })
        .await
        .unwrap()
}

async fn reword(nodes: &[NodeFacts]) -> Vec<i64> {
    tasks::transaction(async { queue::reword_waits(nodes).await })
        .await
        .unwrap()
}

async fn waiting(task: i64) -> (String, DateTime<Utc>) {
    let record = store::start_record(task).await.unwrap().unwrap();
    let wait = record.waiting.unwrap();
    (wait.message, wait.since)
}

async fn finish(task: i64) {
    store::end(task, model::TaskStatus::Completed, Utc::now())
        .await
        .unwrap();
}

async fn idle(node: &NodeFacts) -> bool {
    provider_template_idle(node).await.unwrap()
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
    store::sql("UPDATE task_instances SET host = (SELECT id FROM nodes WHERE name = 'nick') WHERE task_id = ?1")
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
        id: orbit_extension::testing::node_id("studio"),
        name: "studio".into(),
        ..node.clone()
    };
    let nodes = [node.clone(), other.clone()];
    request("nick", "first", 0).await;
    request("studio", "second", 1).await;
    assert!(turn_among(&nodes, "first").await);
    // Only one Mac is held at a time, and the waiting one keeps nothing from later starts.
    assert!(!turn_among(&nodes, "second").await);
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
    assert!(turn_among(&nodes, "second").await);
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
async fn provider_template_passes_an_older_start_its_mac_cannot_run(_app: Application) {
    let node = fixture().await;
    let nodes = std::slice::from_ref(&node);
    // The hint names this Mac, but its report lacks the template: the start waits for that report.
    let (missing, hint) = requested_on(Some("nick"), "missing").await;
    assert_eq!(
        admit_on(missing, &hint, nodes, 1).await,
        Admission::Queued { position: 1 }
    );
    request("nick", "refresh", 2).await;
    let later = requested(1).await;
    assert_eq!(
        admit(later, nodes, 3).await,
        Admission::Queued { position: 2 }
    );
    assert_eq!(next(nodes).await, None);
    assert!(turn(&node, "refresh").await);
    assert!(idle(&node).await);
    settle("refresh", "succeeded").await;
    assert_eq!(next(nodes).await, Some(later));
    // It kept its place, and starts once the Mac reports the template.
    finish(later).await;
    assert_eq!(next(nodes).await, None);
    let reported = NodeFacts {
        vm_templates: vec!["base".into(), "missing".into()],
        ..node
    };
    assert_eq!(next(&[reported]).await, Some(missing));
}

#[laravel::test(app = app)]
async fn provider_template_not_verified_for_the_approved_set_only_waits_for_its_refresh(
    _app: Application,
) {
    let node = NodeFacts {
        ready_templates: Some(Vec::new()),
        ..fixture().await
    };
    let nodes = std::slice::from_ref(&node);
    let earlier = requested(1).await;
    assert_eq!(
        admit(earlier, nodes, 1).await,
        Admission::Queued { position: 1 }
    );
    assert_eq!(next(nodes).await, None);
    // The start cannot use this disk, so it does not hold back the refresh that replaces it.
    request("nick", "refresh", 2).await;
    assert!(turn(&node, "refresh").await);
    settle("refresh", "failed").await;
    assert_eq!(next(nodes).await, None);

    let runner = runner::Runner::from_columns(None, None, Some("base".into())).unwrap();
    assert!(
        runner
            .waits_for(nodes)
            .ends_with("the approved provider CLIs")
    );

    let refreshed = NodeFacts {
        ready_templates: Some(vec!["base".into()]),
        ..node
    };
    assert_eq!(next(&[refreshed]).await, Some(earlier));
}

/// Stopping a running template that still needs verification changes what queued starts wait for, but not their place
/// or how long they have waited, wherever their requests are kept.
#[laravel::test(app = app)]
async fn queued_starts_record_what_they_wait_for_after_their_template_stops(_app: Application) {
    let stopped = NodeFacts {
        ready_templates: Some(Vec::new()),
        ..fixture().await
    };
    let running = NodeFacts {
        vm_templates: Vec::new(),
        running_vm_templates: vec!["base".into()],
        ..stopped.clone()
    };
    let (kept, returned) = (requested(1).await, requested(1).await);
    for (task, seconds) in [(kept, 1), (returned, 2)] {
        admit(task, std::slice::from_ref(&running), seconds).await;
        store::wait(task, INSTANCE_VM_LIMIT_REACHED, "before", at(seconds))
            .await
            .unwrap();
    }
    store::return_to_queue(returned).await.unwrap();

    assert_eq!(next(std::slice::from_ref(&running)).await, None);
    assert_eq!(
        reword(std::slice::from_ref(&running)).await,
        [kept, returned]
    );
    for (task, place) in [(kept, 1), (returned, 2)] {
        let message = format!(
            "Template base is currently running and must be stopped before tasks can clone from it or refresh it (place {place})."
        );
        assert_eq!(waiting(task).await, (message, at(place)));
    }

    assert_eq!(next(std::slice::from_ref(&stopped)).await, None);
    assert_eq!(
        reword(std::slice::from_ref(&stopped)).await,
        [kept, returned]
    );
    for (task, place) in [(kept, 1), (returned, 2)] {
        let message = format!(
            "Waiting for a refresh to give template base the approved provider CLIs (place {place})."
        );
        assert_eq!(waiting(task).await, (message, at(place)));
    }

    // An unchanged reason is no change to publish.
    assert_eq!(
        reword(std::slice::from_ref(&stopped)).await,
        Vec::<i64>::new()
    );

    let verified = NodeFacts {
        ready_templates: Some(vec!["base".into()]),
        ..stopped
    };
    assert_eq!(next(&[verified]).await, Some(kept));
}

/// The workflow tests' app with the queue workers a wake needs.
fn mac_queue_app() -> Application {
    app_with(|services| {
        crate::workflow::wake_tests::register(services);
        services.instance(queue::Queues::default());
    })
}

/// The drain behind a Mac wake rewords the starts it cannot place, here for a pool that no longer runs the template.
#[laravel::test(app = mac_queue_app)]
async fn a_mac_wake_rewords_the_starts_it_cannot_place(_app: Application) {
    fixture().await;
    let task = requested(1).await;
    admit(task, &[], 1).await;
    store::wait(task, INSTANCE_VM_LIMIT_REACHED, "before", at(1))
        .await
        .unwrap();
    let host: std::sync::Arc<dyn Host> = crate::workflow::wake_tests::fake("awake").await;

    queue::wake(&host).await;
    queue::settled().await;

    let message = "Waiting for a free Mac slot with template base (place 1).".to_owned();
    assert_eq!(waiting(task).await, (message, at(1)));
}

/// A Mac whose template a rollout withdrew takes no new task, so refreshing it costs none. It never waits for the task
/// that still runs or is parked on another Mac with that template.
#[laravel::test(app = app)]
async fn provider_template_withdrawn_on_two_macs_refreshes_the_free_one_beside_a_busy_one(
    _app: Application,
) {
    let withdrawn = NodeFacts {
        ready_templates: Some(Vec::new()),
        ..fixture().await
    };
    let other = NodeFacts {
        id: orbit_extension::testing::node_id("mini"),
        name: "mini".into(),
        ..withdrawn.clone()
    };
    request("nick", "busy", 1).await;
    request("mini", "free", 2).await;
    let nodes = [withdrawn.clone(), other.clone()];
    assert!(turn_among(&nodes, "busy").await);
    assert!(store::provider_template_turn(&nodes, "free").await.unwrap());

    // While both still take tasks, one of them stays available as before.
    let usable = nodes.map(|node| NodeFacts {
        ready_templates: Some(vec!["base".into()]),
        ..node
    });
    assert!(
        !store::provider_template_turn(&usable, "free")
            .await
            .unwrap()
    );
}

#[laravel::test(app = app)]
async fn provider_template_refreshes_of_one_mac_keep_their_order(_app: Application) {
    let node = NodeFacts {
        vm_templates: vec!["base".into(), "other".into()],
        ..fixture().await
    };
    let nodes = std::slice::from_ref(&node);
    let busy = requested(1).await;
    assert_eq!(admit(busy, nodes, 0).await, Admission::Slot("nick".into()));
    let start = requested(1).await;
    assert_eq!(
        admit(start, nodes, 1).await,
        Admission::Queued { position: 1 }
    );
    request("nick", "older", 2).await;
    request_template("nick", "other", "newer", 3).await;
    finish(busy).await;
    // Both wait only for this start. Once it has its slot, checking first wins the newer nothing.
    assert_eq!(next(nodes).await, Some(start));
    assert!(!turn(&node, "newer").await);
    assert!(turn(&node, "older").await);
    assert!(!turn(&node, "newer").await);
    settle("older", "failed").await;
    assert!(turn(&node, "newer").await);
}

#[laravel::test(app = app)]
async fn provider_template_oldest_refresh_takes_a_shared_turn_whoever_checks_first(
    _app: Application,
) {
    let node = fixture().await;
    let mac = |name: &str| NodeFacts {
        id: orbit_extension::testing::node_id(name),
        name: name.into(),
        ..node.clone()
    };
    let mut nodes = [mac("nick"), mac("studio"), mac("loft")];
    request("nick", "first", 0).await;
    assert!(turn_among(&nodes, "first").await);
    request("studio", "second", 1).await;
    request("loft", "third", 2).await;
    assert!(!turn_among(&nodes, "third").await);
    // nick frees the turn both wait for, and the newer one checks first.
    settle("first", "succeeded").await;
    assert!(!turn_among(&nodes, "third").await);
    // An older one that cannot go now, such as on an offline Mac, does not keep it.
    nodes[1].online = false;
    assert!(provider_template_turn(&nodes, "third").await.unwrap());
    nodes[1].online = true;
    assert!(turn_among(&nodes, "second").await);
    assert!(!turn_among(&nodes, "third").await);
    settle("second", "failed").await;
    assert!(turn_among(&nodes, "third").await);
}

#[laravel::test(app = app)]
async fn provider_template_keeps_its_place_on_a_mac_that_shares_no_held_work(_app: Application) {
    let node = fixture().await;
    let studio = NodeFacts {
        id: orbit_extension::testing::node_id("studio"),
        name: "studio".into(),
        vm_templates: vec!["other".into()],
        ..node.clone()
    };
    let nodes = [node, studio];
    let long = requested(1).await;
    assert_eq!(admit(long, &nodes, 0).await, Admission::Slot("nick".into()));
    request("nick", "first", 1).await;
    assert!(turn_among(&nodes, "first").await);
    // nick drains a long task and cannot run `other`: studio's refresh still goes before this start.
    request_template("studio", "other", "second", 2).await;
    let (later, other) = requested_on(None, "other").await;
    assert_eq!(
        admit_on(later, &other, &nodes, 3).await,
        Admission::Queued { position: 1 }
    );
    assert_eq!(next(&nodes).await, None);
    // No task can use both Macs, so studio need not wait for nick either.
    assert!(turn_among(&nodes, "second").await);
    settle("second", "succeeded").await;
    assert_eq!(next(&nodes).await, Some(later));
}

#[laravel::test(app = app)]
async fn provider_template_yields_only_shared_work_while_another_mac_is_held(_app: Application) {
    let node = fixture().await;
    let studio = NodeFacts {
        id: orbit_extension::testing::node_id("studio"),
        name: "studio".into(),
        vm_templates: vec!["base".into(), "other".into()],
        max_concurrent_vms: 2,
        ..node.clone()
    };
    let nodes = [node, studio];
    request("nick", "first", 0).await;
    assert!(turn_among(&nodes, "first").await);
    request("studio", "second", 1).await;
    // Both Macs run `base`, so studio stays available for it and its refresh waits.
    assert!(!turn_among(&nodes, "second").await);
    let shared = requested(1).await;
    assert_eq!(
        admit(shared, &nodes, 2).await,
        Admission::Slot("studio".into())
    );
    // Only studio runs `other`: that start keeps its place behind the refresh despite the free slot.
    let (only, other) = requested_on(None, "other").await;
    assert_eq!(
        admit_on(only, &other, &nodes, 3).await,
        Admission::Queued { position: 1 }
    );
    assert_eq!(next(&nodes).await, None);
    settle("first", "succeeded").await;
    assert!(turn_among(&nodes, "second").await);
    settle("second", "succeeded").await;
    assert_eq!(next(&nodes).await, Some(only));
}

#[laravel::test(app = app)]
async fn provider_template_ignores_stale_records_and_waits_for_open_mac_work(_app: Application) {
    let node = fixture().await;
    request("nick", "refresh", 2).await;
    for ineligible in [
        NodeFacts {
            vm_templates: vec!["missing".into()],
            ..node.clone()
        },
        NodeFacts {
            task_instances: None,
            ..node.clone()
        },
        NodeFacts {
            online: false,
            ..node.clone()
        },
    ] {
        assert!(!turn(&ineligible, "refresh").await);
    }
    // A list without the template keeps the refresh waiting, but not this Mac's other work.
    let (other, runner) = requested_on(None, "missing").await;
    let lost = NodeFacts {
        vm_templates: vec!["missing".into()],
        ..node.clone()
    };
    assert_eq!(
        admit_on(other, &runner, std::slice::from_ref(&lost), 3).await,
        Admission::Slot("nick".into())
    );
    finish(other).await;
    // Stale refreshes and CLI installs claim nothing.
    store::sql(
        "INSERT INTO operations (id, node, kind, status, params, created_at) VALUES
        ('old',(SELECT id FROM nodes WHERE name = 'nick'),'node.converge','cancelled','{\"provider_template\":{}}','2020-01-01'),
        ('cli',(SELECT id FROM nodes WHERE name = 'nick'),'node.converge','running','{\"provider_cli\":true}','2020-01-01')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    assert!(turn(&node, "refresh").await);
    assert!(!turn(&node, "refresh").await);
    // Open Mac work keeps a held refresh from being sent.
    store::sql("INSERT INTO operations (id, node, kind, status, params) VALUES ('live',(SELECT id FROM nodes WHERE name = 'nick'),'instance.wake','running','{}')")
        .unwrap().statement().await.unwrap();
    assert!(!idle(&node).await);
    settle("live", "failed").await;
    store::sql("INSERT INTO capacity_reservations VALUES ('cli',(SELECT id FROM nodes WHERE name = 'nick'))")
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
    // An agent restart during the hold lists no template: the Mac's inspection decides.
    let restarted = NodeFacts {
        vm_templates: vec![],
        ..node
    };
    assert!(idle(&restarted).await);
}

#[laravel::test(app = app)]
async fn provider_template_tells_a_removed_failed_vm_from_one_that_may_remain(_app: Application) {
    let node = fixture().await;
    store::sql(
        "INSERT INTO instances (id, project_id, node, status) VALUES (7, 1, (SELECT id FROM nodes WHERE name = 'nick'), 'failed')",
    )
    .unwrap()
    .statement()
    .await
    .unwrap();
    store::sql("INSERT INTO instance_vm_templates (instance_id, template) VALUES (7, 'base')")
        .unwrap()
        .statement()
        .await
        .unwrap();
    // Each later create decides for the same record.
    for (id, status, code, removed) in [
        ("clone", "failed", Some("instance.clone_failed"), true),
        (
            "stuck",
            "failed",
            Some(orbit_proto::instance::INSTANCE_ROLLBACK_DESTROY_FAILED),
            false,
        ),
        ("cut", "failed", Some("operation.interrupted"), false),
        ("unknown", "failed", None, false),
        ("destroyed-later", "succeeded", None, false),
        ("cancelled", "cancelled", Some("operation.cancelled"), true),
        ("again", "failed", Some("operation.failed"), true),
    ] {
        store::sql(
            "INSERT INTO operations (id, node, kind, status, params, error_code)
            VALUES (?1, (SELECT id FROM nodes WHERE name = 'nick'), 'instance.create', 'running', '{\"instance_id\":7}', ?2)",
        )
        .unwrap()
        .bind(id)
        .bind(code)
        .statement()
        .await
        .unwrap();
        // Its rollback still runs: the refresh waits instead of judging the record.
        assert!(!idle(&node).await, "{id}");
        settle(id, status).await;
        let checked = provider_template_idle(&node).await;
        if removed {
            assert!(checked.unwrap(), "{id}");
        } else {
            assert_eq!(
                checked.unwrap_err().code,
                "provider_template.unavailable",
                "{id}"
            );
        }
    }
}
