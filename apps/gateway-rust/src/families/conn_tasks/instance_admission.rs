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
    let (status, claim) = match reservation {
        Reservation::Todo => ("todo", None),
        Reservation::Claimed { key } => ("running", Some(key)),
    };
    let child = admission.create(tx, owner, prepared).await?;
    let result = tx
        .query(
            r"update tasks set taskable_type = 'App\Models\Instance', taskable_id = ?,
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
    if crate::broadcast_stage::enabled() {
        tx.query(
            "insert into rust_broadcast_outbox (event, channel, snapshot)
             select 'task_group.updated', 'orbit',
                json_array(id, status, lines_added, lines_deleted, line_diff)
             from tasks where id = ?",
        )
        .bind(owner.task)
        .statement()
        .await?;
    }
    Ok(child)
}

/// Admit removal only for the copy that still belongs to the qualified group.
pub async fn destroy_copy(
    tx: &mut AnyTransaction<'_>,
    admission: &impl InstanceAdmission,
    owner: CopyOwner,
    instance: i64,
    parent: Option<i64>,
) -> laravel::Result<i64> {
    let owned = tx
        .query(
            r"select i.id from instances i join tasks t on t.id = i.task_workspace_owner_id
              join instance_runtimes r on r.instance_id = i.id and r.node_id = i.node_id
              where t.id = ? and t.parent_id is null and t.project_id = ?
                and i.id = ? and i.project_id = t.project_id
                and t.taskable_type = 'App\Models\Instance' and t.taskable_id = i.id",
        )
        .bind(owner.task)
        .bind(owner.project)
        .bind(instance)
        .scalar::<i64>()
        .await?;
    if owned.is_none() {
        return Err(crate::engine::fail("tasks.workspace_ownership_refused"));
    }
    admission.destroy(tx, owner, instance, parent).await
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
            tx.query("insert into child_removals values (43, ?, ?)")
                .bind(instance)
                .bind(parent)
                .statement()
                .await?;
            Ok(43)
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
             create table instances (id integer primary key, project_id integer,
                task_workspace_owner_id integer, node_id integer);
             create table task_drive_claims (id integer primary key, task_id integer, idempotency_key text, status text);
             create table instance_runtimes (instance_id integer, node_id integer);
             create table child_starts (id integer primary key, instance_id integer);
             create table child_removals (id integer primary key, instance_id integer, parent integer);
             create table rust_broadcast_outbox (event text, channel text, snapshot text);",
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
        assert_eq!(
            group,
            ("reserved".into(), 41, r"App\Models\Instance".into(), 42)
        );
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
        tx.query("insert into instance_runtimes values (41, 3)")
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
}
