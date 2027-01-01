//! What a Hub restart does to an Operation it does not resume.
//!
//! Only durable jobs resume ([`super::DURABLE`]). Every other Operation is short: it runs in its task, holds any
//! secret only there, and a restart ends it `failed` with [`ERROR`], so its caller runs it again. Its records then take
//! the state its own failure path writes, so nothing stays `pending` or `removing` and a retry is admitted: a role
//! turns `failed`, a removal gives back the status the record had, a Tool or Schedule records the failed step.

use chrono::Utc;

use super::kinds::{databases as database, routes as route};
use super::{
    conn, instances, kind,
    kinds::{self, firewall, schedules, tools},
};
use crate::AppState;
use crate::db::{
    self, Operation, conn as cdb, databases as ddb, firewall as fdb, routes as rdb,
    schedules as sdb, tools as tdb,
};

/// The error code of an Operation a Hub restart ended.
pub const CODE: &str = "operation.interrupted";

/// The error of an Operation a Hub restart ended.
pub const ERROR: &str =
    "operation.interrupted: the Hub restarted while this Operation ran; run it again";

/// The error of an Operation a Hub restart ended. A task's Operation (`tasks.*`, its input naming `task_id`) is
/// not run again blindly: the tasks extension reconciles the task itself at the restart (it resends a saved turn,
/// resumes a requested start or flags the task), so the error names the task and points at its state.
pub fn error(op: &Operation) -> String {
    match op.input["task_id"].as_i64() {
        Some(task) if op.kind.starts_with("tasks.") => format!(
            "{CODE}: the Hub restarted while this Operation ran for task {task}; Orbit reconciles the task on its own, so check it with task:show before you run this again"
        ),
        _ if op.kind == kinds::INSTANCE_EXEC => format!(
            "{CODE}: the Hub restarted while this Operation ran; the command may still run or have finished, so check its effect before you start another"
        ),
        _ => ERROR.to_owned(),
    }
}

/// The error code of an Operation a Hub database restore ended: the snapshot held it running, and no restored
/// Hub replays it.
pub const RESTORE_CODE: &str = "operation.interrupted_by_database_restore";

/// After a Hub database restore: the records each Operation the restore ended had captured (a Route `removing`, a
/// role `pending`) take the state its failure path leaves, as after a restart, so none stays busy. Runs once per
/// Operation: the restore leaves its `finished_at` empty, and this records it. The nodes' firewalls come first: whether one is
/// ahead of the backup depends on the records as that has them.
pub async fn release_restored(state: &AppState) -> db::Result<()> {
    crate::firewall::snapshot::take_up_restored(state).await?;
    for op in db::unreleased_restored_operations(RESTORE_CODE).await? {
        tracing::info!(id = %op.id, kind = %op.kind, node = %op.node, "releasing an Operation the database restore ended");
        release(&op).await?;
        db::mark_restored_operation_released(op.id, Utc::now()).await?;
    }
    Ok(())
}

/// Puts the records `op` changed into the state its failure path leaves.
pub async fn release(op: &Operation) -> db::Result<()> {
    let now = Utc::now();
    let text = |key: &str| op.input[key].as_str();
    let int = |key: &str| op.input[key].as_i64();
    match op.kind.as_str() {
        kind::NODE_ADD => {
            let roles: Vec<String> =
                serde_json::from_value(op.input["roles"].clone()).unwrap_or_default();
            db::fail_pending_roles(&op.node, &roles).await?;
        }
        kind::ROLE_ADD => {
            if let Some(role) = text("role")
                && db::get_role(&op.node, role)
                    .await?
                    .is_some_and(|r| r.status == "pending")
            {
                db::fail_role_add(&op.node, role, now).await?;
            }
        }
        kind::ROLE_REMOVE => {
            if let Some(role) = text("role") {
                fail_removal_if_removing(&op.node, role).await?;
            }
        }
        kinds::ROLE_RELOCATE => {
            if let (Some(role), Some(from)) = (text("role"), text("from")) {
                fail_role_if(&op.node, role, "pending").await?;
                fail_removal_if_removing(from, role).await?;
            }
        }
        kind::NODE_REMOVE => {
            let removing: Vec<String> = db::get_node(&op.node)
                .await?
                .map(|n| n.roles)
                .unwrap_or_default()
                .into_iter()
                .filter(|r| r.status == "removing")
                .map(|r| r.role)
                .collect();
            db::fail_removing_roles(&op.node, &removing).await?;
            db::node_removal::release(&op.node).await?;
        }
        kind::NODE_CONVERGE => {
            let nodes: Vec<String> = if op.node == kinds::CONVERGE_MANY {
                serde_json::from_value(op.input["nodes"].clone()).unwrap_or_default()
            } else {
                vec![op.node.clone()]
            };
            for node in nodes {
                for tool in tdb::list(&node).await? {
                    if matches!(tool.status.as_str(), "installing" | "updating") {
                        let verb = if tool.status == "installing" {
                            "install"
                        } else {
                            "update"
                        };
                        tdb::set_failed(tool.id, verb, CODE, now).await?;
                    }
                }
            }
        }
        instances::CREATE | kinds::INSTANCE_CLONE => {
            if let Some(id) = int("instance_id") {
                db::instances::set_status(id, db::instances::status::FAILED, now).await?;
            }
        }
        instances::DESTROY => {
            if let Some(id) = int("instance_id") {
                for r in rdb::for_instance(id).await? {
                    if r.status == "removing" {
                        rdb::set_status(r.id, "active", now).await?;
                    }
                }
                db::instances::set_status(id, db::instances::status::FAILED, now).await?;
                crate::extensions::instance_removal_changed(id).await;
            }
        }
        kinds::INSTANCE_TRANSFER => {
            if let Some(id) = int("instance_id") {
                let cut_over = db::operation_step(op.id, "forward.cutover")
                    .await?
                    .is_some()
                    || db::operation_step(op.id, "forward.move_instance")
                        .await?
                        .is_some();
                if !cut_over {
                    if let (Some(dest), Some(port)) = (
                        text("destination"),
                        op.input["conn_to"]
                            .as_u64()
                            .and_then(|p| u16::try_from(p).ok()),
                    ) {
                        cdb::release_port(id, dest, port).await?;
                    } else {
                        cdb::release_ports(id).await?;
                    }
                }
            }
        }
        kinds::INSTANCE_ROLLBACK => {
            db::deployments::finish(
                &op.id.to_string(),
                &db::deployments::Finish {
                    error_code: Some(CODE.into()),
                    ..Default::default()
                },
                now,
            )
            .await?;
        }
        conn::HOLD => {
            if let Some(held) = int("held_id")
                && cdb::get_held(held)
                    .await?
                    .is_some_and(|h| h.status == cdb::status::ISSUING)
            {
                cdb::mark_held_revoking(held, now).await?;
            }
        }
        database::SERVER_CREATE => {
            if let Some(slug) = text("slug")
                && let Some(server) = ddb::get_server(slug).await?
                && server.status == "pending"
            {
                ddb::set_server_status(server.id, "failed", None, now).await?;
            }
        }
        database::SERVER_DESTROY => {
            if let (Some(slug), Some(previous)) = (text("slug"), text("previous"))
                && let Some(server) = ddb::get_server(slug).await?
                && server.status == "removing"
            {
                ddb::set_server_status(server.id, previous, None, now).await?;
            }
        }
        // A transfer resumes; one whose input no longer reads leaves its server `failed`, as a failed rollback does, so
        // `database:server:create` with the same identity can start it again on its kept volume.
        database::SERVER_TRANSFER => {
            if let Some(id) = int("server_id")
                && ddb::get_server_by_id(id)
                    .await?
                    .is_some_and(|s| s.status == "transferring")
            {
                ddb::set_server_status(id, "failed", None, now).await?;
            }
        }
        database::CREATE | database::DESTROY => {
            let in_progress = if op.kind == database::CREATE {
                "pending"
            } else {
                "removing"
            };
            if let Some(slug) = text("slug")
                && let Some(d) = ddb::get_database(slug).await?
                && d.status == in_progress
            {
                ddb::set_database_status(d.id, "failed", now).await?;
            }
        }
        route::CREATE => {
            if let Some(id) = int("route_id")
                && rdb::get(id).await?.is_some_and(|r| r.status == "pending")
            {
                rdb::set_status(id, "failed", now).await?;
            }
        }
        route::DESTROY => {
            if let (Some(id), Some(previous)) = (int("route_id"), text("previous"))
                && rdb::get(id).await?.is_some_and(|r| r.status == "removing")
            {
                rdb::set_status(id, previous, now).await?;
            }
        }
        tools::INSTALL | tools::UPDATE | tools::REMOVE => {
            let verb = match op.kind.as_str() {
                tools::INSTALL => "install",
                tools::UPDATE => "update",
                _ => "remove",
            };
            if let Some(id) = int("tool_id")
                && tdb::get(id).await?.is_some_and(|tool| {
                    matches!(tool.status.as_str(), "installing" | "updating" | "removing")
                })
            {
                tdb::set_failed(id, verb, CODE, now).await?;
            }
        }
        tools::CONVERGE => {
            let ids: Vec<i64> =
                serde_json::from_value(op.input["tool_ids"].clone()).unwrap_or_default();
            for id in ids {
                if let Some(tool) = tdb::get(id).await?
                    && matches!(tool.status.as_str(), "installing" | "updating")
                {
                    let verb = if tool.status == "installing" {
                        "install"
                    } else {
                        "update"
                    };
                    tdb::set_failed(id, verb, CODE, now).await?;
                }
            }
        }
        tools::APT_REPOSITORY_ADD | tools::APT_REPOSITORY_REMOVE => {
            if let Some(id) = int("repository_id")
                && tdb::get_repository(id)
                    .await?
                    .is_some_and(|r| matches!(r.status.as_str(), "adding" | "removing"))
            {
                tdb::set_repository_status(id, "failed", Some(CODE), now).await?;
            }
        }
        schedules::CREATE | schedules::DESTROY => {
            if let Some(id) = text("schedule_id")
                && sdb::get(id).await?.is_some_and(|s| {
                    matches!(
                        s.status.as_str(),
                        sdb::status::PROVISIONING | sdb::status::REMOVING
                    )
                })
            {
                sdb::set_state(id, sdb::status::FAILED, Some((CODE, "interrupted")), now).await?;
            }
        }
        // A database restore ends the Operation without `finish_operation`.
        schedules::RUN | kinds::PROVIDER_CHECK => sdb::finish_operation_run(op).await?,
        firewall::ALLOW | firewall::DENY | firewall::REMOVE => {
            if let Some(id) = int("rule_id") {
                fdb::set_status(id, fdb::status::FAILED, Some(CODE), now).await?;
            }
        }
        // Only a restore ends one: a restart resumes it. The node says itself what it confirmed: one that holds something newer than
        // the backup waits for an operator.
        firewall::ACCESS | firewall::UFW_RETIRE => fdb::forget_switch(&op.node, op.id).await?,
        kinds::MACOS_APP_INSTALL => {
            if let Some(app_id) = text("app") {
                let package = text("package").unwrap_or(app_id);
                db::tools::release_interrupted_orbit_app(&op.node, package, now).await?;
            }
        }
        kinds::MACOS_IOS_DELIVERY => {
            if let (Some(device_node), Some(package)) = (text("device_node"), text("package")) {
                db::tools::release_interrupted_orbit_app(device_node, package, now).await?;
            }
        }
        kinds::CI_SCALESET_PROOF => {
            if let Some(record) = db::scaleset::get(op.id).await?
                && record.phase != db::scaleset::Phase::Cleaned
            {
                db::scaleset::mark_quarantined(
                    op.id,
                    record.hub_cleanup_verified,
                    record.agent_cleanup_verified,
                    "Scale Set proof interrupted without verified cleanup (database restore or unresumable restart)",
                    now,
                )
                .await?;
            }
        }
        kinds::CI_SCALESET_MACOS_NATIVE => {
            if let Some(record) = db::scaleset_macos::get_assignment(op.id).await?
                && record.phase != db::scaleset_macos::AssignmentPhase::Cleaned
            {
                let reason = "native macOS Scale Set assignment interrupted without verified cleanup (database restore or unresumable restart)";
                db::scaleset_macos::mark_assignment_quarantined(
                    op.id,
                    record.hub_cleanup_verified,
                    record.agent_cleanup_verified,
                    reason,
                    now,
                )
                .await?;
                if let Some(set_id) = record.set_record_id
                    && let Some(set_rec) = db::scaleset_macos::get_set(set_id).await?
                    && set_rec.phase != db::scaleset_macos::SetPhase::Cleaned
                {
                    db::scaleset_macos::mark_set_quarantined(set_id, reason, now).await?;
                }
            }
        }
        // A task's Operation (`tasks.*`) holds only its extension's in-memory lock, which the restart dropped; the tasks
        // extension reconciles the task's own records (`reconcile_runtime`).
        _ => {}
    }
    Ok(())
}

/// Marks `role` on `node` `failed` when it still has status `from`.
async fn fail_role_if(node: &str, role: &str, from: &str) -> db::Result<()> {
    if db::get_role(node, role)
        .await?
        .is_some_and(|r| r.status == from)
    {
        db::set_role(node, role, "failed", Utc::now()).await?;
    }
    Ok(())
}

/// A removal the restart cut off may have changed the host: the role turns `failed`, as a failed removal leaves it.
async fn fail_removal_if_removing(node: &str, role: &str) -> db::Result<()> {
    if db::get_role(node, role)
        .await?
        .is_some_and(|r| r.status == "removing")
    {
        db::fail_role_removal(node, role, Utc::now()).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn interrupted(kind: &str, input: serde_json::Value) -> Operation {
        Operation {
            id: uuid::Uuid::new_v4(),
            node: "gw".into(),
            kind: kind.into(),
            input,
            status: db::Status::Running,
            result: None,
            error: None,
            error_code: None,
            created_at: Utc::now(),
            finished_at: None,
        }
    }

    #[test]
    fn a_task_operation_names_its_task_instead_of_asking_for_a_rerun() {
        let error = error(&interrupted("tasks.provision", json!({"task_id": 42})));
        assert!(error.starts_with("operation.interrupted: "), "{error}");
        assert!(error.contains("task 42"), "{error}");
        assert!(error.contains("task:show"), "{error}");
        assert_ne!(error, ERROR);
        // Any other Operation, or a task Operation that names no task, keeps the generic error.
        for op in [
            interrupted("tasks.provision", json!({})),
            interrupted("node.role_add", json!({"task_id": 42})),
        ] {
            assert_eq!(super::error(&op), ERROR);
        }
    }

    /// A restart ends a running `tasks.provision` with the task-aware error and keeps its `task_id` input.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_restart_ends_a_task_operation_with_the_task_aware_error(app: laravel::Application) {
        let state = crate::testing::state(&app).await;
        db::insert_node("gw", "10.0.0.7", &[], Utc::now())
            .await
            .unwrap();
        let op = interrupted("tasks.provision", json!({"task_id": 7}));
        db::insert_operation(&op).await.unwrap();
        super::super::resume(&state, |_, _| None).await.unwrap();
        let ended = db::get_operation(op.id).await.unwrap().unwrap();
        assert_eq!(ended.status, db::Status::Failed);
        assert_eq!(ended.error_code.as_deref(), Some(CODE));
        assert_eq!(ended.error, Some(error(&op)));
        assert_eq!(ended.input, json!({"task_id": 7}));

        // It counted once, whatever ends it again: a repeated finish with another outcome, or the next restart.
        let node = db::node_ids::require("gw").await.unwrap().to_string();
        let counted = async || crate::testing::counted_operations("tasks.provision", &node).await;
        assert_eq!(counted().await, ([0, 1, 0], 1));
        let again = db::Operation {
            status: db::Status::Succeeded,
            finished_at: Some(Utc::now()),
            ..op.clone()
        };
        db::finish_operation(&again).await.unwrap();
        super::super::resume(&state, |_, _| None).await.unwrap();
        assert_eq!(counted().await, ([0, 1, 0], 1));

        // A cancel is a status of its own. The transaction that ends the Operation takes the count with it.
        let mut cancelled = interrupted("tasks.provision", json!({"task_id": 8}));
        cancelled.created_at = Utc::now() - chrono::TimeDelta::seconds(90);
        db::insert_operation(&cancelled).await.unwrap();
        cancelled.status = db::Status::Cancelled;
        cancelled.finished_at = Some(cancelled.created_at + chrono::TimeDelta::seconds(90));
        let rolled_back = db::transaction(async |_| {
            db::finish_operation_in_tx(&cancelled).await?;
            assert_eq!(counted().await, ([0, 1, 1], 2));
            Err::<(), _>(laravel::Error::msg("roll back"))
        })
        .await;
        assert!(rolled_back.is_err());
        assert_eq!(counted().await, ([0, 1, 0], 1));
        let open = db::get_operation(cancelled.id).await.unwrap().unwrap();
        assert_eq!(open.status, db::Status::Running);
        db::finish_operation(&cancelled).await.unwrap();
        assert_eq!(counted().await, ([0, 1, 1], 2));
        let all = db::counters::read().await.unwrap();
        let durations = &all.durations[0];
        // 90 seconds: above the bounds up to 60, within 120.
        assert_eq!(durations.cumulative[4..6], [1, 2]);
        assert!(
            (90_000..91_000).contains(&durations.sum_ms),
            "{durations:?}"
        );
        assert!(durations.baseline.zero, "it stood at zero while it ran");
    }

    /// A route:destroy the snapshot held running ends with its Route `removing`. The first startup after the restore
    /// gives the Route back its previous status, so a retry is admitted, and records the release so no later
    /// startup touches the Route again.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_startup_releases_the_routes_a_database_restore_left_removing(
        app: laravel::Application,
    ) {
        let state = crate::testing::state(&app).await;
        let now = Utc::now();
        db::insert_node("prod", "10.0.0.7", &[], now).await.unwrap();
        let id = rdb::insert(
            &rdb::NewRoute {
                domain: "shop.orbit".into(),
                publication: "private".into(),
                node: "prod".into(),
                instance_id: None,
                web_root: None,
                upstream: Some("http://10.0.0.9:8080".into()),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        rdb::set_status(id, "removing", now).await.unwrap();
        let op = crate::operations::record(
            "prod",
            route::DESTROY,
            json!({"route_id": id, "previous": "active"}),
        )
        .await
        .unwrap();
        // What the restore writes for an Operation the snapshot held running.
        db::sql(
            "UPDATE operations SET status = 'failed', error = ?2, error_code = ?2, finished_at = NULL WHERE id = ?1",
        )
        .unwrap()
        .bind(op.id.to_string())
        .bind(RESTORE_CODE)
        .update()
        .await
        .unwrap();

        release_restored(&state).await.unwrap();

        assert_eq!(rdb::get(id).await.unwrap().unwrap().status, "active");
        assert!(
            db::unreleased_restored_operations(RESTORE_CODE)
                .await
                .unwrap()
                .is_empty()
        );
        let finished = db::get_operation(op.id).await.unwrap().unwrap();
        assert_eq!(finished.status, db::Status::Failed);
        assert_eq!(finished.error_code.as_deref(), Some(RESTORE_CODE));
        assert!(finished.finished_at.is_some());

        // A later removal is not the restored Operation's: another startup leaves it alone.
        rdb::set_status(id, "removing", now).await.unwrap();
        release_restored(&state).await.unwrap();
        assert_eq!(rdb::get(id).await.unwrap().unwrap().status, "removing");
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn release_cleans_pre_cutover_transfer_port_reservations_only() {
        let now = Utc::now();
        for name in ["src", "dst"] {
            db::insert_node(name, "10.0.0.1", &[], now).await.unwrap();
        }
        let proj = db::projects::insert_project(
            &db::projects::ProjectFields {
                name: "App".into(),
                slug: "app".into(),
                code: "APP".into(),
                kind: "laravel-app".into(),
                repository_url: Some("https://github.com/a/app".into()),
                repository_identity: None,
                source_access: "public".into(),
                default_branch: Some("main".into()),
                root: None,
                node: None,
                instructions: None,
                mail: orbit_proto::DevelopmentMail::default(),
                php_version: None,
                bun_version: None,
            },
            now,
        )
        .await
        .unwrap();
        let inst = db::instances::insert(
            &db::instances::NewInstance {
                project_id: proj.id,
                node: "src".into(),
                worker_node: None,
                name: "default".into(),
                branch: Some("main".into()),
                root: None,
                domain: None,
                source_instance_id: None,
                environment: serde_json::Map::new(),
            },
            now,
        )
        .await
        .unwrap();

        // Pre-cutover interrupted transfer releases destination reservation.
        assert!(cdb::hold_port(inst.id, "dst", 3802, now).await.unwrap());
        let pre_op = crate::operations::record(
            "src",
            kinds::INSTANCE_TRANSFER,
            json!({
                "instance_id": inst.id,
                "source": "src",
                "destination": "dst",
                "transfer": "t1",
                "container": "instance-1",
                "address": "10.253.0.10",
                "conn_from": 3800,
                "conn_to": 3802,
            }),
        )
        .await
        .unwrap();
        release(&pre_op).await.unwrap();
        assert!(cdb::held_ports(inst.id).await.unwrap().is_empty());

        // Post-cutover interrupted transfer preserves source reservation while old container exists.
        assert!(cdb::hold_port(inst.id, "src", 3800, now).await.unwrap());
        let post_op = crate::operations::record(
            "src",
            kinds::INSTANCE_TRANSFER,
            json!({
                "instance_id": inst.id,
                "source": "src",
                "destination": "dst",
                "transfer": "t2",
                "container": "instance-1",
                "address": "10.253.0.10",
                "conn_from": 3800,
                "conn_to": 3802,
            }),
        )
        .await
        .unwrap();
        db::put_operation_step(post_op.id, "forward.cutover", &json!({}), now)
            .await
            .unwrap();
        release(&post_op).await.unwrap();
        assert_eq!(
            cdb::held_ports(inst.id).await.unwrap(),
            vec![("src".to_owned(), 3800)]
        );
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn release_clears_interrupted_macos_ios_delivery_orbit_tool() {
        let now = Utc::now();
        let c1 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let c2 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        db::access::insert_operator_node("phone-1", "10.44.0.31", "ios", now)
            .await
            .unwrap();
        db::access::insert_operator_node("tablet-1", "10.44.0.32", "ipados", now)
            .await
            .unwrap();

        let phone_tool =
            tdb::ensure_orbit_app_enrolled("phone-1", "acme-ios", Some("Acme iOS"), now)
                .await
                .unwrap();
        assert!(
            tdb::claim_orbit_app_delivery(phone_tool.id, c1, false, now)
                .await
                .unwrap()
        );
        assert_eq!(
            tdb::get(phone_tool.id).await.unwrap().unwrap().status,
            "installing"
        );

        let tablet_tool =
            tdb::ensure_orbit_app_enrolled("tablet-1", "acme-ios", Some("Acme iOS"), now)
                .await
                .unwrap();
        tdb::mark_orbit_app_installed(tablet_tool.id, c1, None, false, now)
            .await
            .unwrap();
        assert!(
            tdb::claim_orbit_app_delivery(tablet_tool.id, c2, false, now)
                .await
                .unwrap()
        );
        assert_eq!(
            tdb::get(tablet_tool.id).await.unwrap().unwrap().status,
            "updating"
        );

        let phone_op = interrupted(
            kinds::MACOS_IOS_DELIVERY,
            json!({
                "pipeline_id": "acme-ios",
                "device_alias": "phone-1",
                "device_node": "phone-1",
                "package": "acme-ios",
                "tool_id": phone_tool.id,
            }),
        );
        release(&phone_op).await.unwrap();
        assert_eq!(
            tdb::get(phone_tool.id).await.unwrap().unwrap().status,
            "pending"
        );

        let tablet_op = interrupted(
            kinds::MACOS_IOS_DELIVERY,
            json!({
                "pipeline_id": "acme-ios",
                "device_alias": "tablet-1",
                "device_node": "tablet-1",
                "package": "acme-ios",
                "tool_id": tablet_tool.id,
            }),
        );
        release(&tablet_op).await.unwrap();
        assert_eq!(
            tdb::get(tablet_tool.id).await.unwrap().unwrap().status,
            "installed"
        );
    }
}
