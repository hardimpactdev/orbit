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
            tx.commit().await?;
        }
    }
    Ok(())
}
