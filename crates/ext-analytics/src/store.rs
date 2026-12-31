use laravel::{
    crypt::Encrypted,
    db::{Connection, Row},
    model::FillValue,
};
use orbit_extension::{HostResult, Refusal, Secret, dashboard::Reach};
use uuid::Uuid;

use crate::image::{INITIAL_IMAGE, INITIAL_VERSION, Version};

pub(super) struct Stack {
    pub node: String,
    pub domain: String,
    pub deployment: String,
    pub route_id: Option<i64>,
}

pub(super) struct Runtime {
    pub version: Version,
    pub image: String,
    pub secret_key_base: Secret,
    pub postgres_password: Secret,
    pub clickhouse_password: Secret,
}

/// A placement whose node is gone shows its identity, which is no node's name, so no node that takes the name later is
/// taken for it.
pub(super) async fn stack(db: &Connection) -> HostResult<Option<Stack>> {
    db.query("SELECT COALESCE((SELECT name FROM nodes WHERE id = node), node), domain, deployment, route_id FROM analytics_stack WHERE id = 1")
        .select_one()
        .await
        .map_err(|_| storage_error())?
        .map(|row| {
            Ok(Stack {
                node: row.try_get(0).map_err(|_| storage_error())?,
                domain: row.try_get(1).map_err(|_| storage_error())?,
                deployment: row.try_get(2).map_err(|_| storage_error())?,
                route_id: row.try_get(3).map_err(|_| storage_error())?,
            })
        })
        .transpose()
}

pub(super) async fn place(db: &Connection, stack: &Stack) -> HostResult<()> {
    db.query("INSERT INTO analytics_stack (id, node, domain, deployment) VALUES (1, (SELECT id FROM nodes WHERE name = ?1), ?2, ?3)")
        .bind(&stack.node)
        .bind(&stack.domain)
        .bind(&stack.deployment)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn record_route(db: &Connection, id: i64) -> HostResult<()> {
    db.query("UPDATE analytics_stack SET route_id = ?1 WHERE id = 1")
        .bind(id)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn remove_stack(db: &Connection) -> HostResult<()> {
    db.query("DELETE FROM analytics_stack WHERE id = 1")
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn credentials_configured(db: &Connection) -> HostResult<bool> {
    Ok(db
        .query("SELECT 1 FROM analytics_credentials WHERE id = 1")
        .select_one()
        .await
        .map_err(|_| storage_error())?
        .is_some())
}

pub(super) async fn api_key(db: &Connection) -> HostResult<Option<Secret>> {
    db.query("SELECT api_key FROM analytics_credentials WHERE id = 1")
        .select_one()
        .await
        .map_err(|_| storage_error())?
        .map(|row| secret(&row, 0))
        .transpose()
}

pub(super) async fn set_credentials(db: &Connection, api_key: String) -> HostResult<()> {
    db.query(
        "INSERT INTO analytics_credentials (id, api_key) VALUES (1, ?1)
         ON CONFLICT (id) DO UPDATE SET api_key = excluded.api_key",
    )
    .bind(
        FillValue::<Encrypted<String>>::fill(api_key)
            .await
            .map_err(|_| storage_error())?,
    )
    .statement()
    .await
    .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn unset_credentials(db: &Connection) -> HostResult<()> {
    db.query("DELETE FROM analytics_credentials WHERE id = 1")
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn runtime(db: &Connection, node: &str) -> HostResult<Option<Runtime>> {
    db.query(
        "SELECT version, image, secret_key_base, postgres_password, clickhouse_password
         FROM analytics_runtime WHERE node = (SELECT id FROM nodes WHERE name = ?1)",
    )
    .bind(node)
    .select_one()
    .await
    .map_err(|_| storage_error())?
    .map(|row| {
        Ok(Runtime {
            version: row
                .try_get::<String>(0)
                .map_err(|_| storage_error())?
                .parse()
                .map_err(|()| storage_error())?,
            image: row.try_get(1).map_err(|_| storage_error())?,
            secret_key_base: secret(&row, 2)?,
            postgres_password: secret(&row, 3)?,
            clickhouse_password: secret(&row, 4)?,
        })
    })
    .transpose()
}

pub(super) async fn prepare_runtime(db: &Connection, node: &str) -> HostResult<Runtime> {
    if let Some(runtime) = runtime(db, node).await? {
        return Ok(runtime);
    }
    let secret_key_base = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let postgres_password = Uuid::new_v4().simple().to_string();
    let clickhouse_password = Uuid::new_v4().simple().to_string();
    db.query(
        "INSERT INTO analytics_runtime
         (node, version, image, secret_key_base, postgres_password, clickhouse_password)
         VALUES ((SELECT id FROM nodes WHERE name = ?1), ?2, ?3, ?4, ?5, ?6)",
    )
    .bind(node)
    .bind(INITIAL_VERSION.to_string())
    .bind(INITIAL_IMAGE)
    .bind(
        FillValue::<Encrypted<String>>::fill(secret_key_base.clone())
            .await
            .map_err(|_| storage_error())?,
    )
    .bind(
        FillValue::<Encrypted<String>>::fill(postgres_password.clone())
            .await
            .map_err(|_| storage_error())?,
    )
    .bind(
        FillValue::<Encrypted<String>>::fill(clickhouse_password.clone())
            .await
            .map_err(|_| storage_error())?,
    )
    .statement()
    .await
    .map_err(|_| storage_error())?;
    Ok(Runtime {
        version: INITIAL_VERSION,
        image: INITIAL_IMAGE.into(),
        secret_key_base: Secret::new(secret_key_base),
        postgres_password: Secret::new(postgres_password),
        clickhouse_password: Secret::new(clickhouse_password),
    })
}

pub(super) async fn pin_image(
    db: &Connection,
    node: &str,
    version: Version,
    image: &str,
) -> HostResult<()> {
    db.query("UPDATE analytics_runtime SET version = ?2, image = ?3 WHERE node = (SELECT id FROM nodes WHERE name = ?1)")
        .bind(node)
        .bind(version.to_string())
        .bind(image)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) struct Tracking {
    pub domain: String,
    pub host: String,
}

pub(super) async fn tracking(db: &Connection, instance: i64) -> HostResult<Option<Tracking>> {
    db.query("SELECT domain, host FROM analytics_tracking WHERE instance_id = ?1")
        .bind(instance)
        .select_one()
        .await
        .map_err(|_| storage_error())?
        .map(|row| {
            Ok(Tracking {
                domain: row.try_get(0).map_err(|_| storage_error())?,
                host: row.try_get(1).map_err(|_| storage_error())?,
            })
        })
        .transpose()
}

/// The tracked sites whose Instance `reach` holds, by domain: all of them for the whole fleet, and otherwise those with every
/// machine that the Instance is on. That is the access its own analytics read needs.
pub(super) async fn sites(
    db: &Connection,
    reach: &Reach,
    limit: usize,
) -> HostResult<Vec<(i64, Tracking)>> {
    let machines: Vec<_> = reach.machines.iter().map(|one| one.id).collect();
    let machines = serde_json::to_string(&machines).map_err(|_| storage_error())?;
    let rows = db
        .query(
            "SELECT t.instance_id, t.domain, t.host FROM analytics_tracking t JOIN instances i ON i.id = t.instance_id
             WHERE ?1 OR (i.node IN (SELECT value FROM json_each(?2))
                 AND (i.worker_node IS NULL OR i.worker_node IN (SELECT value FROM json_each(?2))))
             ORDER BY t.domain LIMIT ?3",
        )
        .bind(reach.fleet)
        .bind(machines)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .select()
        .await
        .map_err(|_| storage_error())?;
    let site = |row: &Row| {
        let tracking = Tracking {
            domain: row.try_get(1)?,
            host: row.try_get(2)?,
        };
        Ok((row.try_get(0)?, tracking))
    };
    rows.iter()
        .map(site)
        .collect::<laravel::Result<_>>()
        .map_err(|_| storage_error())
}

pub(super) async fn record_tracking(
    db: &Connection,
    instance: i64,
    tracking: &Tracking,
) -> HostResult<()> {
    let rows = db
        .query(
            "INSERT INTO analytics_tracking (instance_id, domain, host) VALUES (?1, ?2, ?3)
         ON CONFLICT DO NOTHING",
        )
        .bind(instance)
        .bind(&tracking.domain)
        .bind(&tracking.host)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    if rows.rows_affected() == 0 {
        return Err(Refusal::conflict(
            "analytics.host_taken",
            "Another Instance already uses this tracking domain.",
        ));
    }
    Ok(())
}

pub(super) async fn remove_tracking(db: &Connection, instance: i64) -> HostResult<()> {
    db.query("DELETE FROM analytics_tracking WHERE instance_id = ?1")
        .bind(instance)
        .statement()
        .await
        .map_err(|_| storage_error())?;
    Ok(())
}

pub(super) async fn has_tracking(db: &Connection) -> HostResult<bool> {
    Ok(db
        .query("SELECT 1 FROM analytics_tracking LIMIT 1")
        .select_one()
        .await
        .map_err(|_| storage_error())?
        .is_some())
}

fn secret(row: &Row, index: usize) -> HostResult<Secret> {
    row.try_get::<Encrypted<String>>(index)
        .map(|value| Secret::new(value.into_inner()))
        .map_err(|_| storage_error())
}

pub(super) fn storage_error() -> Refusal {
    Refusal::new(
        500,
        "analytics.storage_failed",
        "The Hub could not read or write Analytics state.",
    )
}
