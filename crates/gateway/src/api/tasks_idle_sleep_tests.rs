//! Hub HTTP-idle sleep eligibility for task Instances (`power_notices::idle_eligibility` and
//! `default_idle_eligibility`), derived directly from live task state in `tasks` / `task_instances`.

use chrono::Utc;
use laravel::Application;
use orbit_gateway_core::{
    db::{self, instances as idb},
    power_notices,
};
use orbit_proto::{DefaultIdleSleepRequest, DefaultSleepPolicy, IdleSleepRequest};

use super::tests::state;

async fn insert_task(project_id: i64, status: &str) -> i64 {
    let now = db::ts(Utc::now());
    db::sql(
        "INSERT INTO tasks (project_id, title, brief, status, created_at, updated_at)
         VALUES (?1, 'Task', '', ?2, ?3, ?3)
         RETURNING id",
    )
    .unwrap()
    .bind(project_id)
    .bind(status)
    .bind(&now)
    .scalar::<i64>()
    .await
    .unwrap()
    .unwrap()
}

async fn set_task_status(task_id: i64, status: &str) {
    db::sql("UPDATE tasks SET status = ?2 WHERE id = ?1")
        .unwrap()
        .bind(task_id)
        .bind(status)
        .statement()
        .await
        .unwrap();
}

async fn idle_eligible(node: &str, instance_id: i64) -> bool {
    power_notices::idle_eligibility(
        node,
        IdleSleepRequest {
            idle_instance_id: instance_id.unsigned_abs(),
        },
    )
    .await
    .eligible
}

#[laravel::test(app = crate::app::testing)]
async fn hub_exempts_task_instance_in_every_active_task_state_and_allows_after_terminal(
    app: Application,
) {
    let _state = state(&app).await;
    let now = Utc::now();
    db::insert_node("beast", "10.44.0.20", &[], now)
        .await
        .unwrap();
    let project_id = idb::tests::project("orbit").await;
    let default_inst = idb::insert(
        &idb::NewInstance {
            project_id,
            node: "beast".into(),
            worker_node: None,
            name: idb::DEFAULT.into(),
            branch: Some("main".into()),
            root: None,
            domain: None,
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    idb::set_status(default_inst.id, idb::status::ACTIVE, now)
        .await
        .unwrap();

    let task_id = insert_task(project_id, "todo").await;
    let name = format!("task-{task_id}-work");
    let task_inst = idb::insert(
        &idb::NewInstance {
            project_id,
            node: "beast".into(),
            worker_node: None,
            name: name.clone(),
            branch: Some(name.clone()),
            root: None,
            domain: Some("task.orbit".into()),
            source_instance_id: Some(default_inst.id),
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    idb::restrict_guest(task_inst.id).await.unwrap();
    idb::set_status(task_inst.id, idb::status::ACTIVE, now)
        .await
        .unwrap();

    // 1. Provisioning: reserved in `task_instances` with `instance_id IS NULL` -> exempt.
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, ?2, NULL)")
        .unwrap()
        .bind(task_id)
        .bind(&name)
        .statement()
        .await
        .unwrap();
    assert!(
        !idle_eligible("beast", task_inst.id).await,
        "provisioning task instance must be exempt from idle sleep"
    );

    // 2. Bind `instance_id` and test every non-terminal task state.
    db::sql("UPDATE task_instances SET instance_id = ?2 WHERE task_id = ?1")
        .unwrap()
        .bind(task_id)
        .bind(task_inst.id)
        .statement()
        .await
        .unwrap();

    for active_status in [
        "backlog",
        "todo",
        "running",
        "reviewing",
        "waiting_for_review",
    ] {
        set_task_status(task_id, active_status).await;
        assert!(
            !idle_eligible("beast", task_inst.id).await,
            "task instance must be exempt from idle sleep while task is {active_status}"
        );
        let default_reply = power_notices::default_idle_eligibility(
            "beast",
            DefaultIdleSleepRequest {
                idle_default_instance_id: task_inst.id.unsigned_abs(),
            },
        )
        .await;
        assert!(!default_reply.eligible);
        assert_eq!(
            default_reply.default_policy,
            Some(DefaultSleepPolicy::Ineligible)
        );
    }

    // Even an explicit `never_sleep = false` override must not allow idle sleep while active.
    set_task_status(task_id, "running").await;
    idb::set_never_sleep(task_inst.id, Some(false), now)
        .await
        .unwrap();
    assert!(
        !idle_eligible("beast", task_inst.id).await,
        "never_sleep=false override must not override active task exemption"
    );
    idb::set_never_sleep(task_inst.id, None, now).await.unwrap();

    // 3. Terminal states (`completed`, `cancelled`, `failed`) end the task exemption.
    for terminal_status in ["completed", "cancelled", "failed"] {
        set_task_status(task_id, terminal_status).await;
        assert!(
            idle_eligible("beast", task_inst.id).await,
            "task instance should no longer be task-exempt after task is {terminal_status}"
        );
    }

    // 4. After `task_instances` is deleted (as `store::end` does on completion/cancellation),
    // the instance is likewise no longer task-exempt, while explicit `never_sleep = true` still holds.
    db::sql("DELETE FROM task_instances WHERE task_id = ?1")
        .unwrap()
        .bind(task_id)
        .statement()
        .await
        .unwrap();
    assert!(
        idle_eligible("beast", task_inst.id).await,
        "unbound instance after task end should be eligible for idle sleep"
    );
    idb::set_never_sleep(task_inst.id, Some(true), now)
        .await
        .unwrap();
    assert!(
        !idle_eligible("beast", task_inst.id).await,
        "explicit never_sleep=true must still prevent idle sleep"
    );
}

#[laravel::test(app = crate::app::testing)]
async fn hub_exempts_non_restricted_instance_bound_to_active_task_until_terminal(app: Application) {
    let _state = state(&app).await;
    let now = Utc::now();
    db::insert_node("beast", "10.44.0.20", &[], now)
        .await
        .unwrap();
    let project_id = idb::tests::project("shop").await;
    let inst = idb::insert(
        &idb::NewInstance {
            project_id,
            node: "beast".into(),
            worker_node: None,
            name: "task-copy".into(),
            branch: Some("task-copy".into()),
            root: None,
            domain: Some("copy.orbit".into()),
            source_instance_id: None,
            environment: Default::default(),
        },
        now,
    )
    .await
    .unwrap();
    idb::set_status(inst.id, idb::status::ACTIVE, now)
        .await
        .unwrap();

    // Unbound non-restricted instance is eligible.
    assert!(idle_eligible("beast", inst.id).await);

    // Binding an active task exempts it without any `instance_restricted_guests` row or stored flag.
    let task_id = insert_task(project_id, "running").await;
    db::sql("INSERT INTO task_instances (task_id, name, instance_id) VALUES (?1, ?2, ?3)")
        .unwrap()
        .bind(task_id)
        .bind("task-copy")
        .bind(inst.id)
        .statement()
        .await
        .unwrap();
    assert!(!idle_eligible("beast", inst.id).await);

    set_task_status(task_id, "cancelled").await;
    assert!(idle_eligible("beast", inst.id).await);
}
