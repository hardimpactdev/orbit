//! Persist the worker-only handoff before starting a native workflow with execution copies.
use laravel::db::AnyTransaction;
use orbit_gateway::swamp_vault::VaultTransport;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{activity_http::gateway_db, engine, firewall_swamp};

const MAX_COPY_FAILURES: i64 = 3;
const COPY_ERROR_CODE: &str = "swamp.vault_sync_unavailable";
const COPY_ERROR_MESSAGE: &str = "The Swamp execution copy could not be stored.";

#[derive(Serialize, Deserialize)]
pub(crate) struct Copy {
    key: String,
    sealed: String,
}

impl Copy {
    pub(crate) fn new(key: String, value: &str) -> laravel::Result<Self> {
        Ok(Self {
            key,
            sealed: laravel::crypt::encrypt_string(value)?,
        })
    }
}

/// The encrypted copies and their workflow are committed with admission. No native start is
/// visible until every copy has been acknowledged by Swamp.
pub(crate) async fn stage(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    workflow: &str,
    copies: &[Copy],
) -> laravel::Result<()> {
    tx.query("update operations set state = ? where id = ?")
        .bind(
            json!({"swamp_execution_copies":{"workflow": workflow, "copies": copies}}).to_string(),
        )
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

#[derive(laravel::db::FromRow)]
struct Pending {
    id: i64,
    kind: String,
    node_id: i64,
    state: String,
    failures: i64,
}

#[derive(Deserialize)]
struct Handoff {
    swamp_execution_copies: ExecutionCopies,
}

#[derive(Deserialize)]
struct ExecutionCopies {
    workflow: String,
    copies: Vec<Copy>,
}

pub(crate) async fn drain(transport: &VaultTransport) -> laravel::Result<()> {
    drain_with(|key, value| async move {
        transport
            .put("orbit-control-inputs", &key, &value)
            .await
            .is_ok()
    })
    .await
}

async fn drain_with<F>(put: impl Fn(String, String) -> F + Sync) -> laravel::Result<()>
where
    F: Future<Output = bool> + Send,
{
    let db = gateway_db()?;
    let pending = db
        .query(
            "select id,kind,node_id,state,
            coalesce(json_extract(state,'$.swamp_execution_copies.failures'),0) as failures
         from operations where status = 'queued'
         and cancel_requested_at is null
         and json_type(state,'$.swamp_execution_copies') = 'object'
         order by id limit 16",
        )
        .select_as::<Pending>()
        .await?;
    for row in pending {
        let workflow = synchronize(&row.state, &put).await;
        let _writer = engine::WRITER.lock().await;
        let mut tx = db.begin().await?;
        engine::claim(&mut tx, row.id).await?;
        let matches = tx
            .query(
                "select id from operations where id = ? and state = ?
            and status = 'queued' and cancel_requested_at is null",
            )
            .bind(row.id)
            .bind(&row.state)
            .scalar::<i64>()
            .await?;
        if matches.is_none() {
            continue;
        }
        if let Some(workflow) = workflow {
            firewall_swamp::start(&mut tx, row.id, row.node_id, Some(&workflow)).await?;
            tx.query("update operations set state=json_set(state,'$.swamp_start.broadcast','rust') where id=?")
                .bind(row.id)
                .statement()
                .await?;
        } else {
            record_failure(&mut tx, &row).await?;
        }
        tx.commit().await?;
    }
    Ok(())
}

async fn synchronize<F>(state: &str, put: &(impl Fn(String, String) -> F + Sync)) -> Option<String>
where
    F: Future<Output = bool> + Send,
{
    let handoff = serde_json::from_str::<Handoff>(state)
        .ok()?
        .swamp_execution_copies;
    for copy in handoff.copies {
        let value = laravel::crypt::decrypt_string(&copy.sealed).ok()?;
        if !put(copy.key, value).await {
            return None;
        }
    }
    Some(handoff.workflow)
}

async fn record_failure(tx: &mut AnyTransaction<'_>, row: &Pending) -> laravel::Result<()> {
    let failures = row.failures.saturating_add(1);
    if failures < MAX_COPY_FAILURES {
        tx.query("update operations set state=json_set(state,'$.swamp_execution_copies.failures',?) where id=?")
            .bind(failures)
            .bind(row.id)
            .statement()
            .await?;
        tracing::warn!(
            operation = row.id,
            failures,
            "The Swamp execution copy is pending"
        );
        return Ok(());
    }

    if row.kind == "metrics.enable" {
        tx.query("update node_roles set status='failed', failed_step='converge:operation', error_code=?, updated_at=?
                  where id=(select json_extract(input,'$.assignment_id') from operations where id=?)
                  and node_id=? and role='metrics' and status='provisioning'")
            .bind(COPY_ERROR_CODE).bind(engine::now()).bind(row.id).bind(row.node_id).statement().await?;
    }
    if matches!(row.kind.as_str(), "analytics.enable" | "metrics.enable") {
        // The workflow never started, so no remote publisher still owns its holds.
        tx.query("delete from route_publication_holds where operation_id=?")
            .bind(row.id)
            .statement()
            .await?;
    }
    engine::change(
        tx,
        row.id,
        true,
        "status = 'failed', finished_at = ?, error_code = ?, current_step = null, failed_step = null,
         lock_key = null, result = ?, state = json_set(json_remove(state,'$.swamp_execution_copies'),'$.native_failure',json(?))",
        vec![
            json!(engine::now()),
            json!(COPY_ERROR_CODE),
            json!({"error":{"code":COPY_ERROR_CODE,"message":COPY_ERROR_MESSAGE,"details":[]}}),
            json!({"failed_step":null,"detail":COPY_ERROR_MESSAGE,"stderr_recorded":false}),
        ],
    ).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use laravel::crypt::{Cipher, Encrypter};

    #[tokio::test]
    async fn staged_copies_are_private_and_follow_admission_commit() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let database = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(database),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db().unwrap();
            db.query("create table operations (id integer primary key,state text not null)")
                .statement()
                .await
                .unwrap();
            db.query("insert into operations values (1,'[]')")
                .statement()
                .await
                .unwrap();
            let copies =
                [Copy::new("process-create-operation-1".into(), "fixture-secret").unwrap()];
            let mut tx = db.begin().await.unwrap();
            stage(&mut tx, 1, "operation-analytics-update-direct", &copies)
                .await
                .unwrap();
            let uncommitted = db
                .query("select state from operations where id=1")
                .scalar::<String>()
                .await
                .unwrap();
            assert_eq!(uncommitted.as_deref(), Some("[]"));
            tx.commit().await.unwrap();

            let persisted = db
                .query("select state from operations where id=1")
                .scalar::<String>()
                .await
                .unwrap()
                .unwrap();
            assert!(!persisted.contains("fixture-secret"));
            let handoff: Handoff = serde_json::from_str(&persisted).unwrap();
            assert_eq!(
                handoff.swamp_execution_copies.workflow,
                "operation-analytics-update-direct"
            );
            let copy = &handoff.swamp_execution_copies.copies[0];
            assert_eq!(
                laravel::crypt::decrypt_string(&copy.sealed).unwrap(),
                "fixture-secret"
            );
        })
        .await;
    }
    #[tokio::test]
    async fn repeated_metrics_vault_refusals_settle_assignment_and_release_only_owned_holds()
    -> laravel::Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let database = format!("sqlite://{}", file.path().display());
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .with_config(move |config, _| {
                config.app.key = Some(Encrypter::generate_key(Cipher::Aes256Cbc));
                config.database.add_connection(
                    "gateway",
                    laravel::config::database::ConnectionConfig::new(database),
                );
            })
            .create();
        app.scope(async || {
            let db = gateway_db()?;
            for sql in [
                "create table operations (id integer primary key, kind text, target_type text, target_id integer,
                    node_id integer, state text, status text, cancel_requested_at text, sequence integer,
                    input text, lock_key text, finished_at text, error_code text, current_step text, failed_step text,
                    result text, updated_at text)",
                "create table rust_firewall_starts (operation_id integer)",
                "create table rust_firewall_notices (type text, fleet integer, notice text)",
                "insert into operations (id,kind,target_type,target_id,node_id,state,status,sequence,lock_key)
                    values (1,'metrics.enable','metrics',7,7,'[]','queued',1,'metrics:role')",
                "update operations set input=json_object('assignment_id',23) where id=1",
                "create table node_roles (id integer primary key,node_id integer,role text,status text,failed_step text,error_code text,updated_at text)",
                "insert into node_roles values (23,7,'metrics','provisioning',null,null,null),(24,7,'vpn','active',null,null,null)",
                "create table route_publication_holds (operation_id integer,node_id integer)",
                "insert into route_publication_holds values (1,7),(99,9)",
            ] {
                db.query(sql).statement().await?;
            }
            let mut probe = db.begin().await?;
            crate::public_http::stage_ordered_native_start(&mut probe,1,"native").await?;
            assert_eq!(probe.query("select json_extract(state,'$.swamp_start.broadcast') from operations where id=1").scalar::<Option<String>>().await?.flatten().as_deref(), Some("rust"));
            probe.rollback().await?;
            let mut tx = db.begin().await?;
            stage(
                &mut tx,
                1,
                "operation-analytics-update-direct",
                &[Copy::new("process-create-operation-1".into(), "fixture-secret")?],
            )
            .await?;
            tx.commit().await?;

            for expected in 1..MAX_COPY_FAILURES {
                drain_with(|key, value| async move {
                    assert_eq!(key, "process-create-operation-1");
                    assert_eq!(value, "fixture-secret");
                    false
                })
                .await?;
                let attempts = db.query(
                    "select json_extract(state,'$.swamp_execution_copies.failures') from operations
                     where status='queued' and lock_key='metrics:role' and sequence=1",
                ).scalar::<i64>().await?;
                assert_eq!(attempts, Some(expected));
            }
            drain_with(|_, _| async { false }).await?;
            drain_with(|_, _| async { panic!("terminal operations do not retry vault copies") }).await?;
            let result = db.query(
                "select result from operations where status='failed' and lock_key is null
                 and finished_at is not null and error_code='swamp.vault_sync_unavailable'
                 and json_type(state,'$.swamp_execution_copies') is null and sequence=2",
            ).scalar::<String>().await?.expect("terminal operation");
            assert_eq!(serde_json::from_str::<serde_json::Value>(&result)?, json!({
                "error":{"code":"swamp.vault_sync_unavailable","message":"The Swamp execution copy could not be stored.","details":[]}
            }));
            assert_eq!(db.query("select group_concat(operation_id) from route_publication_holds").scalar::<String>().await?.as_deref(), Some("99"));
            assert_eq!(db.query("select status || '/' || failed_step || '/' || error_code from node_roles where id=23").scalar::<String>().await?.as_deref(), Some("failed/converge:operation/swamp.vault_sync_unavailable"));
            assert_eq!(db.query("select status from node_roles where id=24").scalar::<String>().await?.as_deref(),Some("active"));
            assert_eq!(db.query("select count(*) from rust_firewall_starts").scalar::<i64>().await?, Some(0));
            Ok(())
        })
        .await
    }
}
