//! Committed snapshots for the ordinary PHP Gateway's private dashboard channels.
//! The stand-alone fixture runs its own engine. Only the shared PHP-consumer topology has a relay.
use laravel::db::{
    AnyTransaction,
    sqlx::{self, SqliteConnection},
};

const OPERATION: &str = "insert into rust_firewall_notices (type, fleet, notice)
    select ?, ?, json_object('id',id,'kind',kind,'target_type',target_type,'target_id',target_id,
        'status',status,'sequence',sequence,'current_step',current_step) from operations where id = ?
    returning id";

fn shared_worker() -> bool {
    std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").is_some_and(|path| !path.is_empty())
}

pub async fn operation(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    created: bool,
    fleet: bool,
) -> laravel::Result<()> {
    if shared_worker() {
        tx.query(OPERATION)
            .bind(operation_type(created))
            .bind(fleet)
            .bind(id)
            .insert_returning_id()
            .await?;
    }
    Ok(())
}

pub async fn operation_snapshot(
    tx: &mut SqliteConnection,
    id: i64,
    created: bool,
) -> sqlx::Result<i64> {
    sqlx::query_scalar(OPERATION)
        .bind(operation_type(created))
        .bind(true)
        .bind(id)
        .fetch_one(tx)
        .await
}

fn operation_type(created: bool) -> &'static str {
    if created {
        "operation.created"
    } else {
        "operation.updated"
    }
}

pub async fn deleted(tx: &mut AnyTransaction<'_>, rule: i64) -> laravel::Result<()> {
    if shared_worker() {
        tx.query("insert into rust_firewall_notices (type, fleet, notice)
            select 'firewall.deleted', 1, json_object('id',id,'port',port,'protocol',protocol,'source',source)
            from firewall_rules where id = ?").bind(rule).statement().await?;
    }
    Ok(())
}

pub async fn created(tx: &mut AnyTransaction<'_>, rule: i64) -> laravel::Result<()> {
    if shared_worker() {
        tx.query("insert into rust_firewall_notices (type, fleet, notice)
            select 'firewall.created', 1, json_object('id',r.id,'node_id',r.node_id,'node',n.name,'label',r.label,
            'action',r.action,'source',r.source,'protocol',r.protocol,'port',r.port,'status',r.status,
            'backend_status','active','failed_step',r.failed_step,'error_code',r.error_code)
            from firewall_rules r join nodes n on n.id=r.node_id where r.id=?").bind(rule).statement().await?;
    }
    Ok(())
}
