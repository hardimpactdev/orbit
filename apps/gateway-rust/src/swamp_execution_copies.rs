//! Persist the worker-only handoff before starting a native workflow with execution copies.
use laravel::db::AnyTransaction;
use orbit_gateway::swamp_vault::VaultTransport;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{activity_http::gateway_db, engine, firewall_swamp};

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
    node_id: i64,
    state: String,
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
    let db = gateway_db()?;
    let pending = db
        .query(
            "select id,node_id,state from operations where status = 'queued'
         and cancel_requested_at is null
         and json_type(state,'$.swamp_execution_copies') = 'object'
         order by id limit 16",
        )
        .select_as::<Pending>()
        .await?;
    for row in pending {
        let Ok(handoff) = serde_json::from_str::<Handoff>(&row.state) else {
            tracing::error!(
                operation = row.id,
                "The Swamp execution copy handoff is unreadable"
            );
            continue;
        };
        let handoff = handoff.swamp_execution_copies;
        let mut ready = true;
        for copy in &handoff.copies {
            let Ok(value) = laravel::crypt::decrypt_string(&copy.sealed) else {
                ready = false;
                break;
            };
            if transport
                .put("orbit-control-inputs", &copy.key, &value)
                .await
                .is_err()
            {
                ready = false;
                break;
            }
        }
        if !ready {
            tracing::warn!(operation = row.id, "The Swamp execution copy is pending");
            continue;
        }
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
        if matches.is_some() {
            firewall_swamp::start(&mut tx, row.id, row.node_id, Some(&handoff.workflow)).await?;
            tx.query("update operations set state=json_set(state,'$.swamp_start.broadcast','rust') where id=?")
                .bind(row.id)
                .statement()
                .await?;
            tx.commit().await?;
        }
    }
    Ok(())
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
}
