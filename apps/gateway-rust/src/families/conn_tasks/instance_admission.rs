//! Transaction boundary between task copy lifecycle and shared Instance admission.
//! Callers perform host reads before opening the transaction. Instance admission
//! records the child and its durable start in the caller's transaction.

use laravel::db::AnyTransaction;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CopyOwner {
    pub task: i64,
    pub project: i64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CreatedCopy {
    pub instance: i64,
    pub operation: i64,
}

pub trait InstanceAdmission {
    type PreparedCreate: Send;

    fn prepare_create(
        &self,
        owner: CopyOwner,
        node: Option<i64>,
    ) -> impl Future<Output = laravel::Result<Self::PreparedCreate>> + Send;

    fn create(
        &self,
        tx: &mut AnyTransaction<'_>,
        owner: CopyOwner,
        prepared: Self::PreparedCreate,
    ) -> impl Future<Output = laravel::Result<CreatedCopy>> + Send;

    fn destroy(
        &self,
        tx: &mut AnyTransaction<'_>,
        owner: CopyOwner,
        instance: i64,
        parent: Option<i64>,
    ) -> impl Future<Output = laravel::Result<i64>> + Send;
}

pub enum Reservation<'a> {
    Todo,
    Claimed { key: &'a str },
}

/// Bind the child from a qualified start or a warm-pool refill. The Instance
/// admission and binding share the outer transaction, including its rollback.
pub async fn reserve_copy<A: InstanceAdmission>(
    tx: &mut AnyTransaction<'_>,
    admission: &A,
    owner: CopyOwner,
    reservation: Reservation<'_>,
    prepared: A::PreparedCreate,
) -> laravel::Result<CreatedCopy> {
    let child = bind_copy(tx, admission, owner, reservation, prepared).await?;
    stage_group(tx, owner.task, false).await?;
    Ok(child)
}

pub(super) async fn bind_copy<A: InstanceAdmission>(
    tx: &mut AnyTransaction<'_>,
    admission: &A,
    owner: CopyOwner,
    reservation: Reservation<'_>,
    prepared: A::PreparedCreate,
) -> laravel::Result<CreatedCopy> {
    let (status, claim) = match reservation {
        Reservation::Todo => ("todo", None),
        Reservation::Claimed { key } => ("running", Some(key)),
    };
    let child = admission.create(tx, owner, prepared).await?;
    let result = tx
        .query(
            r"update tasks set taskable_type = 'instance', taskable_id = ?,
                status = 'reserved', reserved_at = datetime('now'), capacity_wait_reason = null,
                updated_at = datetime('now')
             where id = ? and project_id = ? and parent_id is null and taskable_id is null
                and status = ?
                and (? is null or exists (
                    select 1 from task_drive_claims c
                    where c.id = (select max(id) from task_drive_claims where idempotency_key = ?)
                      and c.task_id = tasks.id and c.status = 'claimed'
                ))
                and exists (select 1 from instances where id = ?
                    and project_id = tasks.project_id and task_workspace_owner_id = tasks.id)",
        )
        .bind(child.instance)
        .bind(owner.task)
        .bind(owner.project)
        .bind(status)
        .bind(claim)
        .bind(claim)
        .bind(child.instance)
        .statement()
        .await?;
    if result.rows_affected() != 1 {
        return Err(crate::engine::fail("tasks.copy_binding_changed"));
    }
    Ok(child)
}

pub(super) async fn stage_group(
    tx: &mut AnyTransaction<'_>,
    task: i64,
    created: bool,
) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        tx.query(if created {
            "insert into rust_broadcast_outbox (event, channel, snapshot)
             select 'task_group.created', 'orbit', json_array(id, status) from tasks where id = ?"
        } else {
            "insert into rust_broadcast_outbox (event, channel, snapshot)
             select 'task_group.updated', 'orbit',
                json_array(id, status, lines_added, lines_deleted, line_diff)
             from tasks where id = ?"
        })
        .bind(task)
        .statement()
        .await?;
    }
    Ok(())
}

/// Admit removal only for the copy that still belongs to the qualified group.
pub async fn destroy_copy(
    tx: &mut AnyTransaction<'_>,
    admission: &impl InstanceAdmission,
    owner: CopyOwner,
    instance: i64,
    parent: Option<i64>,
) -> laravel::Result<i64> {
    ensure_owned_copy(tx, owner, instance).await?;
    admission.destroy(tx, owner, instance, parent).await
}

pub(super) async fn ensure_owned_copy(
    tx: &mut AnyTransaction<'_>,
    owner: CopyOwner,
    instance: i64,
) -> laravel::Result<()> {
    let owned = tx
        .query(
            r"select i.id from instances i join tasks t on t.id = i.task_workspace_owner_id
              join instance_runtimes r on r.instance_id = i.id and r.node_id = i.node_id
              where t.id = ? and t.parent_id is null and t.project_id = ?
                and i.id = ? and i.project_id = t.project_id
                and t.taskable_type in ('instance','App\Models\Instance') and t.taskable_id = i.id",
        )
        .bind(owner.task)
        .bind(owner.project)
        .bind(instance)
        .scalar::<i64>()
        .await?;
    if owned.is_none() {
        return Err(crate::engine::fail("tasks.workspace_ownership_refused"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use laravel::config::database::{ConnectionConfig, Database};
    use laravel::db::{
        AnyConnection, DatabaseManager,
        sqlx::{self, Connection as _, SqliteConnection, sqlite::SqliteConnectOptions},
    };

    use super::*;

    struct Fake;

    impl InstanceAdmission for Fake {
        type PreparedCreate = i64;

        async fn prepare_create(
            &self,
            _owner: CopyOwner,
            node: Option<i64>,
        ) -> laravel::Result<i64> {
            Ok(node.expect("the test supplies the prepared node"))
        }

        async fn create(
            &self,
            tx: &mut AnyTransaction<'_>,
            owner: CopyOwner,
            node: i64,
        ) -> laravel::Result<CreatedCopy> {
            tx.query(
                "insert into instances (id, project_id, task_workspace_owner_id, node_id)
                    values (41, ?, ?, ?)",
            )
            .bind(owner.project)
            .bind(owner.task)
            .bind(node)
            .statement()
            .await?;
            tx.query("insert into child_starts values (42, 41)")
                .statement()
                .await?;
            Ok(CreatedCopy {
                instance: 41,
                operation: 42,
            })
        }

        async fn destroy(
            &self,
            tx: &mut AnyTransaction<'_>,
            _owner: CopyOwner,
            instance: i64,
            parent: Option<i64>,
        ) -> laravel::Result<i64> {
            let id = tx
                .query("insert into child_removals values ((select 43+1000*count(*) from child_removals), ?, ?) returning id")
                .bind(instance)
                .bind(parent)
                .insert_returning_id()
                .await?
                .unwrap();
            Ok(id)
        }
    }

    async fn store(status: &str) -> (tempfile::TempDir, AnyConnection, SqliteConnection) {
        let directory = tempfile::tempdir().unwrap();
        let options = SqliteConnectOptions::new()
            .filename(directory.path().join("gateway.sqlite"))
            .create_if_missing(true);
        let mut connection = SqliteConnection::connect_with(&options).await.unwrap();
        let writer = DatabaseManager::new(&Database::default(), directory.path())
            .connect(ConnectionConfig::sqlite(options))
            .unwrap();
        sqlx::raw_sql(
            "create table tasks (id integer primary key, project_id integer, parent_id integer,
                taskable_type text, taskable_id integer, status text, reserved_at text,
                capacity_wait_reason text, updated_at text, lines_added integer,
                lines_deleted integer, line_diff integer);
             create table projects (id integer primary key, nested_fleet integer not null, slug text default 'project');
             create table nodes (id integer primary key, name text, tasks_max integer);
             create table instances (id integer primary key, project_id integer,
                task_workspace_owner_id integer, node_id integer, name text default 'task-1', status text default 'active');
             create table task_drive_claims (id integer primary key, task_id integer, idempotency_key text, status text);
             create table instance_runtimes (instance_id integer, node_id integer, incus_project text default 'orbit-instances-nested',
                container_name text, power_state text, seed_commit text, seed_taken_at text, inner_volume text, idmap_size integer, clone_source_instance_id integer);
             create table proof_seeds (node_id integer, holder text, [commit] text, taken_at text);
             create table settings (scope_type text, scope_id integer, key text, value text, is_secret integer,
                created_at text, updated_at text, unique(scope_type,scope_id,key));
             create table proof_warm_copies (id integer primary key, task_id integer unique, node_id integer,
                seed_commit text, seed_taken_at text, dropped_at text, created_at text, updated_at text);
             create table child_starts (id integer primary key, instance_id integer);
             create table child_removals (id integer primary key, instance_id integer, parent integer);
             create table rust_broadcast_outbox (event text, channel text, snapshot text);
             create table operations (id integer primary key, operation_version integer, child_versions text,
                kind text, target_type text, target_id integer, node_id integer, lock_key text unique,
                input text, state text, status text, sequence integer, attempts integer, triggered_by text,
                request_id text, idempotency_key text, idempotency_fingerprint text, created_at text,
                updated_at text, result text, started_at text, current_step text);
             create table operation_idempotency_aliases (kind text, key text, operation_id integer, fingerprint text);
             create table rust_firewall_notices (type text, fleet integer, notice text);",
        )
        .execute(&mut connection)
        .await
        .unwrap();
        sqlx::query("insert into tasks (id, project_id, status) values (1, 2, ?)")
            .bind(status)
            .execute(&mut connection)
            .await
            .unwrap();
        (directory, writer, connection)
    }

    const OWNER: CopyOwner = CopyOwner {
        task: 1,
        project: 2,
    };

    #[tokio::test]
    async fn copy_and_its_start_commit_with_the_group_binding() {
        let (_directory, writer, mut db) = store("todo").await;
        let prepared = Fake.prepare_create(OWNER, Some(3)).await.unwrap();
        let mut tx = writer.begin().await.unwrap();
        let child = reserve_copy(&mut tx, &Fake, OWNER, Reservation::Todo, prepared)
            .await
            .unwrap();
        assert_eq!(
            child,
            CreatedCopy {
                instance: 41,
                operation: 42
            }
        );
        tx.commit().await.unwrap();
        let group: (String, i64, String, i64) = sqlx::query_as(
            "select tasks.status, tasks.taskable_id, tasks.taskable_type, child_starts.id
             from tasks join child_starts on child_starts.instance_id = tasks.taskable_id",
        )
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!(group, ("reserved".into(), 41, "instance".into(), 42));
    }

    #[tokio::test]
    async fn rollback_removes_the_child_when_the_group_cannot_be_bound() {
        let (_directory, writer, mut db) = store("cancelled").await;
        let prepared = Fake.prepare_create(OWNER, Some(3)).await.unwrap();
        let mut tx = writer.begin().await.unwrap();
        assert!(
            reserve_copy(&mut tx, &Fake, OWNER, Reservation::Todo, prepared)
                .await
                .is_err()
        );
        tx.rollback().await.unwrap();
        let counts: (i64, i64) = sqlx::query_as(
            "select (select count(*) from instances), (select count(*) from child_starts)",
        )
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!(counts, (0, 0));
    }
    #[tokio::test]
    async fn destroy_requires_copy_ownership_and_binds_the_parent() {
        let (_directory, writer, mut db) = store("todo").await;
        let prepared = Fake.prepare_create(OWNER, Some(3)).await.unwrap();
        let mut tx = writer.begin().await.unwrap();
        reserve_copy(&mut tx, &Fake, OWNER, Reservation::Todo, prepared)
            .await
            .unwrap();
        tx.query("insert into instance_runtimes(instance_id, node_id) values (41, 3)")
            .statement()
            .await
            .unwrap();
        assert!(
            destroy_copy(&mut tx, &Fake, OWNER, 99, Some(50))
                .await
                .is_err()
        );
        assert_eq!(
            destroy_copy(&mut tx, &Fake, OWNER, 41, Some(50))
                .await
                .unwrap(),
            43
        );
        tx.commit().await.unwrap();
        let children: Vec<(i64, i64, i64)> = sqlx::query_as("select * from child_removals")
            .fetch_all(&mut db)
            .await
            .unwrap();
        assert_eq!(children, vec![(43, 41, 50)]);
    }
    #[tokio::test]
    async fn cancellation_replays_its_destroy_and_a_failed_destroy_allows_a_new_key() {
        use super::super::task_copy_cancel::{Cancellation, CopyCancellation};

        let (_directory, writer, mut db) = store("todo").await;
        let prepared = Fake.prepare_create(OWNER, Some(3)).await.unwrap();
        let mut tx = writer.begin().await.unwrap();
        reserve_copy(&mut tx, &Fake, OWNER, Reservation::Todo, prepared)
            .await
            .unwrap();
        tx.query("insert into instance_runtimes(instance_id, node_id) values (41, 3)")
            .statement()
            .await
            .unwrap();

        let workspace = serde_json::json!({"state":"clean","commits":0});
        let mut cancel = CopyCancellation {
            owner: OWNER,
            instance: 41,
            node: 3,
            caller: "proof-run",
            request_id: None,
            key: "first",
            fingerprint: "request-1",
            workspace: &workspace,
        };
        assert!(
            cancel
                .record_native(&mut tx, &serde_json::json!({"instance_id":41,"node_id":99}))
                .await
                .is_err()
        );
        assert_eq!(
            tx.query("select count(*) from operations")
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(0)
        );
        assert_eq!(
            cancel.record(&mut tx, &Fake).await.unwrap(),
            Cancellation::Admitted {
                operation: 1,
                destroy: 43
            }
        );
        assert_eq!(
            cancel.record(&mut tx, &Fake).await.unwrap(),
            Cancellation::Replay { operation: 1 }
        );
        cancel.key = "second";
        cancel.fingerprint = "request-2";
        assert_eq!(
            cancel.record(&mut tx, &Fake).await.unwrap(),
            Cancellation::Busy {
                operation: Some(43)
            }
        );
        tx.query("update operations set status='failed' where id=1")
            .statement()
            .await
            .unwrap();
        assert_eq!(
            cancel.record(&mut tx, &Fake).await.unwrap(),
            Cancellation::Admitted {
                operation: 2,
                destroy: 1043
            }
        );
        tx.commit().await.unwrap();

        let linked: Vec<(i64, i64, String)> = sqlx::query_as(
            "select id, json_extract(result,'$.destroy_operation_id'), status from operations order by id",
        ).fetch_all(&mut db).await.unwrap();
        assert_eq!(
            linked,
            vec![(1, 43, "failed".into()), (2, 1043, "running".into())]
        );
    }

    #[tokio::test]
    async fn cancellation_reuses_the_saved_removal_and_skips_withdrawal_after_release() {
        use super::super::task_copy_removal::retained_intent;

        let (_directory, writer, _db) = store("todo").await;
        let mut tx = writer.begin().await.unwrap();
        reserve_copy(&mut tx, &Fake, OWNER, Reservation::Todo, 3)
            .await
            .unwrap();
        assert!(retained_intent(&mut tx, 41, 3, 2).await.unwrap().is_none());
        for sql in [
            "create table instance_removals (id text, requested_instance_id integer, native_intent text,
                route_withdrawn_at text, kind text, force integer, total integer, status text, created_at text)",
            "create table instance_removal_members (instance_removal_id text, instance_id integer, project_id integer,
                node_id integer, row_deleted_at text)",
            "update instances set status='removing' where id=41",
            r#"insert into instance_removals values ('retained',41,
                '{"after_operation_id":19,"members":[{"route_id":7}],"additional_route_ids":[],"direct_destroy":{"database":{"intent_id":15,"connection_ids":[100]}}}',
                '2026-01-01 10:00:00','destroy',1,1,'failed','2026-01-01 09:00:00')"#,
            "insert into instance_removal_members values ('retained',41,2,3,null)",
        ] {
            tx.query(sql).statement().await.unwrap();
        }
        let saved = retained_intent(&mut tx, 41, 3, 2).await.unwrap().unwrap();
        assert_eq!(saved["route_withdrawn"], true);
        assert_eq!(saved["direct_destroy"]["database"]["intent_id"], 15);
        assert_eq!(saved["run_budget_seconds"], 1110);
        assert!(saved.get("after_operation_id").is_none());
        tx.query("update instance_removals set kind='unregister' where id='retained'")
            .statement()
            .await
            .unwrap();
        assert!(retained_intent(&mut tx, 41, 3, 2).await.is_err());
    }

    #[tokio::test]
    async fn refusal_does_not_leave_a_waiting_cancel_without_a_destroy() {
        use super::super::task_copy_cancel::CopyCancellation;

        let (_directory, writer, mut db) = store("todo").await;
        let mut tx = writer.begin().await.unwrap();
        let workspace = serde_json::json!({"state":"unknown"});
        let cancel = CopyCancellation {
            owner: OWNER,
            instance: 41,
            node: 3,
            caller: "proof-pool",
            request_id: None,
            key: "declined",
            fingerprint: "request",
            workspace: &workspace,
        };
        assert!(cancel.record(&mut tx, &Fake).await.is_err());
        tx.commit().await.unwrap();
        let counts: (i64, i64) = sqlx::query_as(
            "select (select count(*) from operations), (select count(*) from child_removals)",
        )
        .fetch_one(&mut db)
        .await
        .unwrap();
        assert_eq!(counts, (0, 0));
    }
    #[tokio::test]
    async fn warm_pool_refill_obeys_the_drain_and_does_not_drop_a_taken_copy() {
        use super::super::proof_warm_pool::{
            QualifiedRefill, begin_drain, begin_resume, claim_drop, refill, state,
        };

        let (_directory, writer, _db) = store("todo").await;
        let slot = || QualifiedRefill {
            owner: OWNER,
            node: 3,
            seed_commit: "seed",
            seed_taken_at: "2026-01-01 10:00:00",
        };
        let mut tx = writer.begin().await.unwrap();
        assert!(
            begin_drain(&mut tx, "2026-01-01T10:00:01+00:00")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(refill(&mut tx, &Fake, slot(), 3).await.unwrap().is_none());
        assert!(state(&mut tx).await.unwrap().drained);
        begin_resume(&mut tx).await.unwrap();
        assert_eq!(
            refill(&mut tx, &Fake, slot(), 3)
                .await
                .unwrap()
                .unwrap()
                .operation,
            42
        );
        tx.query("insert into instance_runtimes(instance_id, node_id) values (41, 3)")
            .statement()
            .await
            .unwrap();
        assert_eq!(state(&mut tx).await.unwrap().warm_copies, vec![41]);
        assert_eq!(
            begin_drain(&mut tx, "2026-01-01T10:00:02+00:00")
                .await
                .unwrap(),
            vec![1]
        );
        tx.query("delete from proof_warm_copies where id=1")
            .statement()
            .await
            .unwrap();
        tx.query("insert into operations (kind,target_type,target_id) values ('proof.command','task_group',1)")
            .statement().await.unwrap();
        assert_eq!(claim_drop(&mut tx, 1).await.unwrap(), None);
        let pool = state(&mut tx).await.unwrap();
        assert!(pool.drained);
        assert!(pool.warm_copies.is_empty());
        assert_eq!(pool.proof_copies, vec![41]);
        tx.commit().await.unwrap();
    }
    #[tokio::test]
    async fn warm_pool_reuses_a_drop_key_until_the_destroy_fails() {
        use super::super::proof_warm_pool::{
            QualifiedRefill, begin_drain, cancel_dropped_copy, claim_drop, refill,
        };
        use super::super::task_copy_cancel::Cancellation;

        let (_directory, writer, mut db) = store("todo").await;
        let mut tx = writer.begin().await.unwrap();
        refill(
            &mut tx,
            &Fake,
            QualifiedRefill {
                owner: OWNER,
                node: 3,
                seed_commit: "seed",
                seed_taken_at: "2026-01-01 10:00:00",
            },
            3,
        )
        .await
        .unwrap();
        tx.query("insert into instance_runtimes(instance_id, node_id) values (41, 3)")
            .statement()
            .await
            .unwrap();
        let workspace = serde_json::json!({"state":"unknown","reason":"stopped"});
        assert_eq!(
            cancel_dropped_copy(&mut tx, &Fake, 1, &workspace)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            begin_drain(&mut tx, "2026-01-01T10:00:02+00:00")
                .await
                .unwrap(),
            vec![1]
        );
        assert_eq!(claim_drop(&mut tx, 1).await.unwrap(), Some(1));
        assert_eq!(
            cancel_dropped_copy(&mut tx, &Fake, 1, &workspace)
                .await
                .unwrap(),
            Some(Cancellation::Admitted {
                operation: 1,
                destroy: 43
            })
        );
        assert_eq!(
            cancel_dropped_copy(&mut tx, &Fake, 1, &workspace)
                .await
                .unwrap(),
            Some(Cancellation::Replay { operation: 1 })
        );
        tx.query("update operations set status='failed' where id=1")
            .statement()
            .await
            .unwrap();
        tx.query("insert into operations (id,kind,target_type,target_id,status) values (43,'instance.destroy','instance',41,'failed')")
            .statement().await.unwrap();
        assert_eq!(
            cancel_dropped_copy(&mut tx, &Fake, 1, &workspace)
                .await
                .unwrap(),
            Some(Cancellation::Admitted {
                operation: 44,
                destroy: 1043
            })
        );
        tx.commit().await.unwrap();
        let keys: Vec<String> = sqlx::query_scalar(
            "select idempotency_key from operations where kind='tasks.cancel' order by id",
        )
        .fetch_all(&mut db)
        .await
        .unwrap();
        assert_eq!(keys, vec!["proof:1:tasks.cancel", "proof:1:tasks.cancel:1"]);
    }
    #[tokio::test]
    async fn completion_waits_for_an_open_destroy_or_admits_one() {
        use super::super::task_copy_complete::{WorkspaceRemoval, remove_workspace};

        let (_directory, writer, _db) = store("todo").await;
        let mut tx = writer.begin().await.unwrap();
        assert_eq!(
            remove_workspace(&mut tx, &Fake, OWNER).await.unwrap(),
            WorkspaceRemoval::Gone
        );
        reserve_copy(&mut tx, &Fake, OWNER, Reservation::Todo, 3)
            .await
            .unwrap();
        assert_eq!(
            remove_workspace(&mut tx, &Fake, OWNER).await.unwrap(),
            WorkspaceRemoval::Unsupported
        );
        tx.query("insert into instance_runtimes(instance_id, node_id) values (41, 3)")
            .statement()
            .await
            .unwrap();
        tx.query("insert into operations (id,kind,target_type,target_id,status) values (19,'instance.destroy','instance',41,'running')")
            .statement().await.unwrap();
        assert_eq!(
            remove_workspace(&mut tx, &Fake, OWNER).await.unwrap(),
            WorkspaceRemoval::Waiting {
                operation: 19,
                copy: "task-1".into()
            }
        );
        tx.query("update operations set status='failed' where id=19")
            .statement()
            .await
            .unwrap();
        assert_eq!(
            remove_workspace(&mut tx, &Fake, OWNER).await.unwrap(),
            WorkspaceRemoval::Waiting {
                operation: 43,
                copy: "task-1".into()
            }
        );
        tx.commit().await.unwrap();
    }
    #[tokio::test]
    async fn copy_placement_checks_legacy_runtime_and_claim_before_capacity() {
        use super::super::task_copy_placement::{check_room, qualify};

        let (_directory, writer, _db) = store("backlog").await;
        let mut tx = writer.begin().await.unwrap();
        for sql in [
            "insert into projects(id,nested_fleet) values (2,0)",
            "insert into nodes values (3,'node',0)",
            "insert into instances (id,project_id,node_id,name) values (9,2,3,'default')",
        ] {
            tx.query(sql).statement().await.unwrap();
        }
        let refused = qualify(&mut tx, 1, None).await.unwrap().err().unwrap();
        assert_eq!(refused.1["error"]["code"], "tasks.vm_runtime_removed");
        tx.query("insert into instance_runtimes(instance_id,node_id) values (9,3)")
            .statement()
            .await
            .unwrap();
        let refused = qualify(&mut tx, 1, None).await.unwrap().err().unwrap();
        assert_eq!(refused.1["error"]["code"], "tasks.not_todo");
        tx.query("update tasks set status='todo' where id=1")
            .statement()
            .await
            .unwrap();
        let place = qualify(&mut tx, 1, None).await.unwrap().ok().unwrap();
        assert_eq!(place.default_node, Some(3));
        assert!(matches!(place.reservation, Reservation::Todo));
        let full = check_room(&mut tx, 3, 5).await.unwrap().unwrap();
        assert_eq!(full.1["error"]["details"]["limit"], 0);

        tx.query("update tasks set status='running' where id=1")
            .statement()
            .await
            .unwrap();
        tx.query("insert into task_drive_claims values (5,1,'claim','claimed')")
            .statement()
            .await
            .unwrap();
        let place = qualify(&mut tx, 1, Some("claim"))
            .await
            .unwrap()
            .ok()
            .unwrap();
        assert!(matches!(
            place.reservation,
            Reservation::Claimed { key: "claim" }
        ));
        let refused = qualify(&mut tx, 1, Some("other"))
            .await
            .unwrap()
            .err()
            .unwrap();
        assert_eq!(refused.1["error"]["code"], "tasks.already_claimed");
    }

    #[tokio::test]
    async fn capacity_counts_a_bound_unsettled_turn_until_a_receipt_releases_it() {
        use super::super::task_copy_placement::{in_motion, live_nested_copies};

        let (_directory, writer, _db) = store("todo").await;
        let mut tx = writer.begin().await.unwrap();
        reserve_copy(&mut tx, &Fake, OWNER, Reservation::Todo, 3)
            .await
            .unwrap();
        tx.query("insert into instance_runtimes(instance_id,node_id) values (41,3)")
            .statement()
            .await
            .unwrap();
        assert_eq!(live_nested_copies(&mut tx, 3).await.unwrap(), 1);
        assert_eq!(in_motion(&mut tx, 3, Some(1)).await.unwrap(), 0);
        tx.query("update tasks set status='settling' where id=1")
            .statement()
            .await
            .unwrap();
        tx.query(
            r#"insert into operations (id,kind,target_type,target_id,status,state)
            values (9,'tasks.copy_turn','task_group',1,'cancelled','{"swamp_run_id":"retained"}')"#,
        )
        .statement()
        .await
        .unwrap();
        assert_eq!(in_motion(&mut tx, 3, None).await.unwrap(), 1);
        tx.query(
            r#"insert into operations (id,kind,target_type,target_id,status,result)
            values (10,'tasks.copy_turn','task_group',1,'succeeded','{"settled":[9]}')"#,
        )
        .statement()
        .await
        .unwrap();
        assert_eq!(in_motion(&mut tx, 3, None).await.unwrap(), 0);
    }
    #[tokio::test]
    async fn proof_seed_must_match_the_current_default_and_the_sleep_must_be_recorded() {
        use super::super::task_copy_seed::select;

        let (_directory, writer, _db) = store("todo").await;
        let mut tx = writer.begin().await.unwrap();
        for sql in [
            "insert into projects(id,nested_fleet) values (2,1)",
            "insert into nodes values (3,'default-node',4),(4,'ci-node',4)",
            "insert into instances(id,project_id,node_id,name) values (9,2,3,'default')",
            "insert into instance_runtimes(instance_id,node_id,container_name,power_state,seed_commit,seed_taken_at,inner_volume,idmap_size)
                values (9,3,'instance-9','running','seed-a','2026-01-01 10:00:00','instance-9-inner',101000000)",
            "insert into proof_seeds values (4,'seed-holder','seed-a','2026-01-01 09:00:00')",
        ] {
            tx.query(sql).statement().await.unwrap();
        }
        let local = select(&mut tx, 2, 2, 3, false).await.unwrap().unwrap();
        assert_eq!(local.source, "instance-9");
        assert_eq!(local.snapshot, "seed-seed-a");
        assert!(select(&mut tx, 2, 2, 4, false).await.unwrap().is_err());
        tx.query("update proof_seeds set taken_at='2026-01-01 10:00:00'")
            .statement()
            .await
            .unwrap();
        let remote = select(&mut tx, 2, 2, 4, false).await.unwrap().unwrap();
        assert_eq!(remote.inner_volume.as_deref(), Some("seed-holder-inner"));
        assert!(select(&mut tx, 2, 12, 4, false).await.unwrap().is_err());
        tx.query("update instance_runtimes set power_state='stopped'")
            .statement()
            .await
            .unwrap();
        assert!(select(&mut tx, 2, 2, 3, true).await.unwrap().is_err());
        tx.query("insert into operations (id,kind,target_type,target_id,status) values (11,'instance.sleep','instance',9,'succeeded')")
            .statement().await.unwrap();
        assert!(select(&mut tx, 2, 2, 3, true).await.unwrap().is_ok());
        assert!(select(&mut tx, 2, 2, 3, false).await.unwrap().is_err());
    }
    #[tokio::test]
    async fn nested_removal_keeps_its_volume_and_ci_hold_in_the_intent() {
        use super::super::task_copy_removal::{
            RouteWithdrawal, capture, capture_databases, capture_runtime, record_intent,
        };
        use serde_json::json;

        let (_directory, writer, _db) = store("todo").await;
        let mut tx = writer.begin().await.unwrap();
        reserve_copy(&mut tx, &Fake, OWNER, Reservation::Todo, 3)
            .await
            .unwrap();
        tx.query("insert into instance_runtimes(instance_id,node_id,container_name,inner_volume,clone_source_instance_id)
            values (41,3,'instance-41','inner-41',9)").statement().await.unwrap();
        tx.query("insert into proof_warm_copies(id,task_id,node_id) values (1,1,3)")
            .statement()
            .await
            .unwrap();
        let intent = capture(&mut tx, OWNER, 41).await.unwrap().unwrap();
        let payload = serde_json::to_value(&intent).unwrap();
        assert_eq!(payload["inner_volume"], "inner-41");
        assert_eq!(payload["ci_hold"], true);
        let prepared = serde_json::json!({
            "instance_id": 41, "node_id": 3, "environment": "development", "force": true,
            "name": "task-1", "container_destroy": payload,
        });
        assert!(
            !crate::families::instance_fleet::instance_destroy::validates_inner_steps(
                &prepared,
                &[],
            )
        );
        assert_eq!(
            payload["asleep_marker"],
            "/data/caddy/orbit/hibernation/app-instance-41.asleep"
        );
        assert!(capture(&mut tx, OWNER, 42).await.unwrap().is_none());
        for sql in [
            "alter table nodes add column user text",
            "alter table nodes add column platform text",
            "alter table nodes add column wireguard_ip text",
            "alter table nodes add column status text",
            "alter table instances add column checkout_path text",
            "insert into nodes values (3,'node',4,'agent','linux','10.44.0.3','active')",
            "update instances set checkout_path='/copy' where id=41",
            "create table processes (id integer primary key, name text, owner_type text, owner_id integer)",
            "create table schedules (id text primary key, host_node_id integer, trigger text, target_type text, target_id integer)",
            r"insert into processes values (2,'worker','App\Models\Instance',41),(3,'other','instance',42)",
            "insert into schedules values ('node-timer',3,'node','instance',41),('in-copy',3,'container','instance',41)",
        ] {
            tx.query(sql).statement().await.unwrap();
        }
        let runtime = capture_runtime(&mut tx, &intent).await.unwrap();
        assert_eq!(
            runtime.native_processes,
            vec![serde_json::json!({"process_id":2,"name":"worker","runtime":"container"})]
        );
        assert_eq!(
            runtime.runtime,
            serde_json::json!({
                "processes":[{"process_id":2,"name":"worker","runtime":"container"}],
                "schedules":[
                    {"id":"in-copy","group":"www-data","cascade":true},
                    {"id":"node-timer","group":"agent","cascade":true},
                ],
            })
        );
        assert_eq!(
            runtime.teardown,
            serde_json::json!([{"instance_id":41,"checkout":"/copy","user":"agent","steps":[]}])
        );
        tx.query("update schedules set host_node_id=4 where id='node-timer'")
            .statement()
            .await
            .unwrap();
        assert!(capture_runtime(&mut tx, &intent).await.is_err());
        tx.query("update schedules set host_node_id=3 where id='node-timer'")
            .statement()
            .await
            .unwrap();
        for sql in [
            "create table database_connections (id integer primary key, owner_instance_id integer, node_id integer,
                database_server_id integer, driver text, path text, database text, username text,
                test_database text, test_processes integer)",
            "create table database_connection_targets (database_connection_id integer, instance_id integer)",
            "create table database_servers (id integer primary key, node_id integer, driver text, port integer,
                default_open integer, process_id integer)",
            "create table database_users (id integer primary key, database_connection_id integer, username text)",
            "insert into database_servers values (8,3,'pgsql',5432,0,2)",
            "alter table operations add column error_code text",
            "insert into database_connections values (1,41,3,null,'sqlite','/copy/db.sqlite',null,null,null,null),
                (2,41,4,8,'pgsql',null,'copy_db','owner','copy_test',2),
                (3,42,3,8,'pgsql',null,'other_db','shared',null,null)",
            "insert into database_users values (1,2,'shared'),(2,2,'postgres'),(3,2,'local')",
        ] {
            tx.query(sql).statement().await.unwrap();
        }
        let databases = capture_databases(&mut tx, &intent).await.unwrap();
        assert_eq!(databases.connection_ids, vec![1, 2]);
        assert_eq!(
            databases.servers,
            vec![serde_json::json!({
                "server_id":8,"node_id":3,"intent":{"driver":"pgsql","container":"orbit-process-2-worker",
                    "host":"10.44.0.3","port":5432,"default_open":false,
                    "databases":["copy_db","copy_test","copy_test_test_1","copy_test_test_2"],
                    "owners":{"copy_db":"owner","copy_test":"owner","copy_test_test_1":"owner","copy_test_test_2":"owner"},
                    "users":["owner","local"]},
            })]
        );
        assert_eq!(
            databases.sqlite,
            vec![serde_json::json!({
                "connection_id":1,"node_id":3,"checkout":"/copy","path":"/copy/db.sqlite",
            })]
        );
        tx.query(
            "create table database_execution_intents (id integer primary key,target_type text,
                  target_id integer,node_id integer,payload text,created_at text,updated_at text)",
        )
        .statement()
        .await
        .unwrap();
        for sql in [
            "alter table instances add column updated_at text",
            "update instances set name='task-1',status='active' where id=41",
            "alter table operations add column finished_at text",
            "alter table operations add column parent_operation_id integer",
            "alter table operations add column cancel_requested_at text",
            "create table routes(id integer primary key, status text, sites_published integer, updated_at text)",
            "create table route_targets(route_id integer, instance_id integer)",
            "insert into routes values (7,'active',1,null)",
            "insert into route_targets values (7,41)",
            "create table route_publication_holds(node_id integer primary key, operation_id integer, created_at text, lease_until text)",
            "create table route_withdrawal_holds(node_id integer, operation_id integer, created_at text)",
            "create table operation_engine_steps(operation_id integer)",
            "create table rust_firewall_starts(operation_id integer primary key)",
            "create table instance_removals(id text primary key, requested_instance_id integer, requested_name text,
                kind text, force integer, inventory_digest text, total integer, status text, current_step text,
                native_intent text, created_at text, updated_at text, failed_step text, error_code text, route_withdrawn_at text)",
            "create table instance_removal_members(instance_removal_id text, position integer, instance_id integer,
                project_id integer, node_id integer, route_id integer, name text, environment text,
                source_layout text, repository_identity text, checkout_path text, root text, branch text,
                starting_commit text, source_commit text, common_repository_path text, source_identity text,
                linked_worktree_paths text, source_digest text, runtime_published integer, origin text,
                worktree_inventory text, route_ids text, created_at text, updated_at text)",
        ] {
            tx.query(sql).statement().await.unwrap();
        }
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::from_iter([(
                "APP_KEY",
                "base64:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            )]))
            .try_create()
            .unwrap();
        app.scope(async || {
            let removal = record_intent(
                &mut tx,
                &intent,
                json!({
                    "instance_id":41,"node_id":3,"project_id":2,"force":true,"name":"task-1",
                    "removal_id":"admitted","inventory_digest":"saved","additional_route_ids":[],
                    "members":[{"position":0,"instance_id":41,"project_id":2,"node_id":3,"name":"task-1",
                        "environment":"development","stored_status":"active","route_id":7,"checkout_path":"/copy"}],
                }),
                json!({"target":{"node_id":3,"user":"agent"}}),
                RouteWithdrawal {
                    capture: crate::families::instance::alias_intents::withdrawal::Capture {
                        publications: vec![],
                        forward: serde_json::Map::new(),
                        restore: serde_json::Map::from_iter([("routes".into(), json!([{"route_id":7,"node_ids":[3]}]))]),
                    },
                    execution_secrets: json!({}),
                    publication_nodes: vec![],
                },
                &databases,
            ).await.unwrap();
            assert_eq!(removal["container_destroy"]["ci_hold"], true);
            assert_eq!(removal["native_destroy"]["native_runtime"], runtime.runtime);
            assert_eq!(removal["run_budget_seconds"], 1110);
            let saved = &removal["direct_destroy"]["database"];
            assert_eq!(saved["owner_instance_id"], 41);
            assert_eq!(saved["intent_id"], 1);
            assert_eq!(saved["servers"], serde_json::json!(databases.servers));
            let sealed = tx
                .query(
                    "select payload from database_execution_intents where id=1 and
                        target_type='instance' and target_id=41 and node_id=3",
                )
                .scalar::<String>()
                .await
                .unwrap()
                .unwrap();
            let plaintext = laravel::crypt::decrypt_string(&sealed).unwrap();
            let payload: serde_json::Value = serde_json::from_str(&plaintext).unwrap();
            assert_eq!(payload["admission"]["kind"], "instance.destroy");
            assert_eq!(payload["admission"]["input"], serde_json::json!(databases));
            assert_eq!(payload["commands"], serde_json::json!([]));
            let mut pair = tx.begin().await.unwrap();
            let workspace = json!({"state":"clean"});
            let cancellation = super::super::task_copy_cancel::CopyCancellation {
                owner: OWNER, instance:41, node:3, caller:"proof", request_id:Some("request"),
                key:"live-copy-cancel", fingerprint:"request-body", workspace:&workspace,
            };
            let super::super::task_copy_cancel::Cancellation::Admitted { operation, destroy } =
                cancellation.record_native(&mut pair, &removal).await.unwrap()
            else {
                panic!("Task cancel and destroy were not admitted together");
            };
            assert_eq!(pair.query("select json_extract(result,'$.destroy_operation_id') from operations where id=?")
                .bind(operation).scalar::<i64>().await.unwrap(), Some(destroy));
            assert_eq!(pair.query("select json_extract(input,'$.direct_destroy.database.intent_id') from operations where id=?")
                .bind(destroy).scalar::<i64>().await.unwrap(),Some(1));
            assert_eq!(pair.query("select json_extract(state,'$.swamp_start.workflow') from operations where id=?")
                .bind(destroy).scalar::<String>().await.unwrap().as_deref(),Some("operation-instance-destroy"));
            assert_eq!(pair.query("select route_ids from instance_removal_members")
                .scalar::<String>().await.unwrap().as_deref(),Some("[7]"));
            pair.rollback().await.unwrap();

        })
        .await;
        tx.query("update database_connections set path='/copy/../outside.sqlite' where id=1")
            .statement()
            .await
            .unwrap();
        assert!(capture_databases(&mut tx, &intent).await.is_err());
        tx.query("update database_connections set path='/copy/db.sqlite' where id=1")
            .statement()
            .await
            .unwrap();
        tx.query("update database_connections set test_database='template_custom' where id=2")
            .statement()
            .await
            .unwrap();
        assert!(capture_databases(&mut tx, &intent).await.is_err());
        tx.query("update database_connections set test_database='copy_test' where id=2")
            .statement()
            .await
            .unwrap();
        tx.query(
            "insert into operations (kind,target_type,target_id,status,lock_key,state)
                  values ('database.import','database_server',8,'waiting','database_server:8',
                    '{\"engine\":{\"owner\":\"rust\"}}')",
        )
        .statement()
        .await
        .unwrap();
        assert!(capture_databases(&mut tx, &intent).await.is_err());
        tx.query("delete from operations where kind='database.import'")
            .statement()
            .await
            .unwrap();
        tx.query("insert into database_connection_targets values (2,42)")
            .statement()
            .await
            .unwrap();
        assert!(capture_databases(&mut tx, &intent).await.is_err());
    }
}
