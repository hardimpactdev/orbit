//! Committed snapshots for the ordinary PHP Gateway's private dashboard channels.
//! The stand-alone fixture runs its own engine. Only the shared PHP-consumer topology has a relay.
use laravel::db::{
    AnyTransaction,
    sqlx::{AssertSqlSafe, SqlSafeStr, SqlStr},
};

pub(crate) const OPERATION_SNAPSHOT: &str = "insert into rust_firewall_notices (type, fleet, notice)
        select ?, ?, json_object('id',id,'kind',kind,'target_type',target_type,'target_id',target_id,
            'status',status,'sequence',sequence,'current_step',current_step) from operations where id = ?";

pub(crate) fn shared_worker() -> bool {
    std::env::var_os("ORBIT_RUST_ENGINE_SOCKET").is_some_and(|path| !path.is_empty())
}

/// Only the Rust ingress connection stages Activity here. PHP ingress
/// publishes its own Activity through its observers.
pub(crate) fn activity_hooks() -> [SqlStr; 2] {
    [
        ("created", "INSERT", ""),
        ("updated", "UPDATE", "AND OLD.status = 'running' AND NEW.status != 'running'"),
    ]
    .map(|(event, operation, changed)| {
        AssertSqlSafe(format!(
            "CREATE TEMP TRIGGER orbit_firewall_activity_{event} AFTER {operation} ON main.activity_log
             WHEN NEW.log_name = 'commands' AND NEW.command IN ('firewall:allow','firewall:deny','firewall:remove','database:create','database:destroy','database:import','database:query','database:tables','database:schema','database:describe','websocket:app:create','websocket:app:destroy','vault:setup','websocket:app:rotate','websocket:sync','analytics:update','metrics:credentials:reset','conn:environment:renew') {changed}
             BEGIN
                 INSERT INTO rust_firewall_notices(type, fleet, notice)
                 VALUES ('activity.{event}', 1, json_object(
                     'id', NEW.id, 'request_id', NEW.request_id, 'command', NEW.command, 'status', NEW.status,
                     'caller_node_id', NEW.caller_node_id, 'target_node_id', NEW.target_node_id, 'error_code', NEW.error_code,
                     'duration_ms', NEW.duration_ms,
                     'occurred_at', coalesce(strftime('%Y-%m-%dT%H:%M:%S', NEW.created_at)||'+00:00', '')));
             END"
        )).into_sql_str()
    })
}

pub async fn operation(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    created: bool,
    fleet: bool,
) -> laravel::Result<()> {
    if shared_worker() {
        committed_operation(tx, id, created, fleet).await?;
    }
    Ok(())
}

pub(crate) async fn committed_operation(
    tx: &mut AnyTransaction<'_>,
    id: i64,
    created: bool,
    fleet: bool,
) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        return Ok(());
    }
    tx.query(OPERATION_SNAPSHOT)
        .bind(if created {
            "operation.created"
        } else {
            "operation.updated"
        })
        .bind(fleet)
        .bind(id)
        .statement()
        .await?;
    Ok(())
}

pub async fn deleted(tx: &mut AnyTransaction<'_>, rule: i64) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        tx.query("INSERT INTO rust_broadcast_outbox(event, channel, snapshot) SELECT 'firewall.deleted', 'orbit', json_array(id,port,protocol,source) FROM firewall_rules WHERE id = ?")
            .bind(rule).statement().await?;
        return Ok(());
    }

    if shared_worker() {
        tx.query("insert into rust_firewall_notices (type, fleet, notice)
            select 'firewall.deleted', 1, json_object('id',id,'port',port,'protocol',protocol,'source',source)
            from firewall_rules where id = ?").bind(rule).statement().await?;
    }
    Ok(())
}

pub async fn created(tx: &mut AnyTransaction<'_>, rule: i64) -> laravel::Result<()> {
    if crate::broadcast_stage::enabled() {
        tx.query("INSERT INTO rust_broadcast_outbox(event, channel, snapshot) SELECT 'firewall.created', 'orbit', json_array(r.id,r.node_id,n.name,r.label,r.action,r.source,r.protocol,r.port,
                r.status,'active',r.failed_step,r.error_code) FROM firewall_rules r JOIN nodes n ON n.id=r.node_id WHERE r.id = ?")
            .bind(rule).statement().await?;
        return Ok(());
    }

    if shared_worker() {
        tx.query("insert into rust_firewall_notices (type, fleet, notice)
            select 'firewall.created', 1, json_object('id',r.id,'node_id',r.node_id,'node',n.name,'label',r.label,
            'action',r.action,'source',r.source,'protocol',r.protocol,'port',r.port,'status',r.status,
            'backend_status','active','failed_step',r.failed_step,'error_code',r.error_code)
            from firewall_rules r join nodes n on n.id=r.node_id where r.id=?").bind(rule).statement().await?;
    }
    Ok(())
}
