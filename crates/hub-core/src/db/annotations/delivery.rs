//! One current delivery per annotation. Reassignment replaces it and deletion cascades.
use chrono::{DateTime, Utc};
use orbit_proto::rpc::{AnnotationDeliver, AnnotationDeliverReply};

use super::{Annotation, Result, sql, ts};

pub(super) async fn replace(a: &Annotation, now: DateTime<Utc>) -> Result<()> {
    let waiting = a.screenshot_state == "expected";
    sql("INSERT OR REPLACE INTO annotation_deliveries
         (annotation_id, revision, environment_id, thread_id, state, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)")?
    .bind(a.id)
    .bind(a.revision)
    .bind(&a.owner.environment_id)
    .bind(&a.owner.thread_id)
    .bind(if waiting {
        "waiting_screenshot"
    } else {
        "ready"
    })
    .bind(ts(now))
    .statement()
    .await?;
    if !waiting {
        queue(a.id, a.revision).await?;
    }
    Ok(())
}

pub(super) async fn release(id: i64, now: DateTime<Utc>) -> Result<()> {
    if let Some(revision) = sql(
        "UPDATE annotation_deliveries SET state = 'ready', updated_at = ?2
        WHERE annotation_id = ?1 AND state = 'waiting_screenshot' RETURNING revision",
    )?
    .bind(id)
    .bind(ts(now))
    .scalar()
    .await?
    {
        queue(id, revision).await?;
    }
    Ok(())
}

/// A single pass over deliveries owned by the newly reachable environments, those of enabled extensions included.
pub(crate) enum Resend {
    Node(String),
    Instance(i64),
}

impl Resend {
    pub(crate) async fn after_commit(self) {
        if let Err(error) = laravel::db::after_commit(move || async move {
            laravel::task::spawn(async move {
                if let Err(error) = self.run().await {
                    tracing::warn!(%error, "could not resend pending deliveries");
                }
            });
            Ok(())
        })
        .await
        {
            tracing::warn!(%error, "could not schedule a resend");
        }
    }

    async fn run(self) -> Result<()> {
        let environments = self.environments().await?;
        if environments.is_empty() {
            return Ok(());
        }
        // Side by side: an annotation that waits for its answer holds up no other delivery.
        let (annotations, ()) = tokio::join!(
            resend(&environments),
            crate::extensions::tell_conn_servers_returned(&environments)
        );
        annotations
    }

    /// The Conn environments that may answer again.
    async fn environments(self) -> Result<Vec<String>> {
        let query = match self {
            Self::Node(node) => sql(
                "SELECT environment_id FROM conn_environments
                 WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND environment_id IS NOT NULL
                 UNION
                 SELECT environment_id FROM conn_node_environments
                 WHERE node = (SELECT id FROM nodes WHERE name = ?1) AND environment_id IS NOT NULL",
            )?
            .bind(node),
            Self::Instance(id) => sql("SELECT environment_id FROM conn_environments
                 WHERE instance_id = ?1 AND environment_id IS NOT NULL")?
            .bind(id),
        };
        query
            .select()
            .await?
            .iter()
            .map(|row| row.try_get(0))
            .collect()
    }
}

async fn resend(environments: &[String]) -> Result<()> {
    // Snapshot once so transient failures stay ready for the next trigger. The send
    // rechecks each revision in case an earlier call took time or the owner changed.
    let rows = sql("SELECT annotation_id, revision FROM annotation_deliveries
         WHERE state = 'ready' AND environment_id IN (SELECT value FROM json_each(?1))
         ORDER BY created_at, annotation_id")?
    .bind(crate::db::json_list(environments)?)
    .select()
    .await?;
    for row in rows {
        let id = row.try_get(0)?;
        let revision = row.try_get(1)?;
        if let Err(error) = send(id, revision).await {
            tracing::warn!(id, revision, %error, "annotation delivery remains pending");
        }
    }
    Ok(())
}

async fn queue(id: i64, revision: i64) -> Result<()> {
    laravel::db::after_commit(move || async move {
        laravel::task::spawn(async move {
            if let Err(error) = send(id, revision).await {
                tracing::warn!(id, revision, %error, "annotation delivery remains pending");
            }
        });
        Ok(())
    })
    .await
}

async fn send(id: i64, revision: i64) -> Result<()> {
    let state = laravel::container::resolve::<crate::AppState>().await?;
    let Some(row) = sql("SELECT environment_id, thread_id FROM annotation_deliveries
        WHERE annotation_id = ?1 AND revision = ?2 AND state = 'ready'")?
    .bind(id)
    .bind(revision)
    .select_one()
    .await?
    else {
        return Ok(());
    };
    let mut call = AnnotationDeliver {
        instance_id: None,
        annotation_id: id,
        revision,
        environment_id: row.try_get(0)?,
        thread_id: row.try_get(1)?,
    };
    let answer = crate::conn_relay::annotation_deliver(&state, &mut call).await?;
    acknowledge(&call, answer).await
}

pub(super) async fn acknowledge(
    call: &AnnotationDeliver,
    answer: std::result::Result<AnnotationDeliverReply, String>,
) -> Result<()> {
    // Store refusal codes only. An agent's free-form error can contain private information.
    let (state, error) = match &answer {
        Ok(_) => ("delivered", None),
        Err(message) => {
            let code = message.split(':').next().unwrap_or_default();
            match code {
                "conn.thread_missing" | "conn.annotation_missing" => ("failed", Some(code)),
                "rpc.unsupported" | "rpc.unknown" | "conn.node_unavailable" => {
                    ("ready", Some(code))
                }
                _ => ("ready", Some("delivery_error")),
            }
        }
    };
    sql("UPDATE annotation_deliveries SET state = ?5, last_error = ?6, updated_at = ?7
         WHERE annotation_id = ?1 AND revision = ?2 AND environment_id = ?3 AND thread_id = ?4 AND state = 'ready'")?
        .bind(call.annotation_id).bind(call.revision).bind(&call.environment_id).bind(&call.thread_id)
        .bind(state).bind(error).bind(ts(Utc::now())).update().await?;
    Ok(())
}
