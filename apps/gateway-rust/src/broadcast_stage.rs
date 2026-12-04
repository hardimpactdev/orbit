//! Connection-local hooks. SQLite rolls their inserts back with the outer transaction or savepoint.
pub(crate) const HOOKS: &[&str] = &[
    "CREATE TEMP TRIGGER orbit_operation_created AFTER INSERT ON main.operations
    WHEN NEW.kind NOT IN ('conn.launch','conn.launch_inspect','conn.launch_dispatch') BEGIN
        INSERT INTO rust_broadcast_outbox(event,channel,snapshot)
        VALUES ('operation.created','orbit',json_array(NEW.id,NEW.kind,NEW.target_type,NEW.target_id,NEW.status,NEW.sequence,NEW.current_step));
    END",
    "CREATE TEMP TRIGGER orbit_operation_updated AFTER UPDATE ON main.operations
    WHEN NEW.kind NOT IN ('conn.launch','conn.launch_inspect','conn.launch_dispatch')
       AND (NEW.sequence IS NOT OLD.sequence OR NEW.status IS NOT OLD.status OR NEW.current_step IS NOT OLD.current_step
            OR (OLD.cancel_requested_at IS NULL AND NEW.cancel_requested_at IS NOT NULL)) BEGIN
        INSERT INTO rust_broadcast_outbox(event,channel,snapshot)
        VALUES ('operation.updated','operation.' || NEW.id,json_array(NEW.id,NEW.kind,NEW.target_type,NEW.target_id,NEW.status,NEW.sequence,NEW.current_step));
        INSERT INTO rust_broadcast_outbox(event,channel,snapshot)
        SELECT 'operation.updated','orbit',json_array(NEW.id,NEW.kind,NEW.target_type,NEW.target_id,NEW.status,NEW.sequence,NEW.current_step)
        WHERE NEW.status IS NOT OLD.status OR (OLD.cancel_requested_at IS NULL AND NEW.cancel_requested_at IS NOT NULL);
    END",
    "CREATE TEMP TRIGGER orbit_activity_created AFTER INSERT ON main.activity_log
    WHEN NEW.command IS NOT NULL AND NEW.command NOT GLOB 'activity:*' BEGIN
        INSERT INTO rust_broadcast_outbox(event,channel,snapshot)
        VALUES ('activity.created','orbit',json_array(NEW.id,NEW.request_id,NEW.command,NEW.status,NEW.caller_node_id,
            NEW.target_node_id,NEW.error_code,NEW.duration_ms,coalesce(strftime('%Y-%m-%dT%H:%M:%S',NEW.created_at)||'+00:00','')));
    END",
    "CREATE TEMP TRIGGER orbit_activity_updated AFTER UPDATE ON main.activity_log
    WHEN NEW.command IS NOT NULL AND NEW.command NOT GLOB 'activity:*' AND (
        NEW.request_id IS NOT OLD.request_id OR NEW.command IS NOT OLD.command OR NEW.status IS NOT OLD.status OR
        NEW.caller_node_id IS NOT OLD.caller_node_id OR NEW.target_node_id IS NOT OLD.target_node_id OR
        NEW.error_code IS NOT OLD.error_code OR NEW.duration_ms IS NOT OLD.duration_ms) BEGIN
        INSERT INTO rust_broadcast_outbox(event,channel,snapshot)
        VALUES ('activity.updated','orbit',json_array(NEW.id,NEW.request_id,NEW.command,NEW.status,NEW.caller_node_id,
            NEW.target_node_id,NEW.error_code,NEW.duration_ms,coalesce(strftime('%Y-%m-%dT%H:%M:%S',NEW.created_at)||'+00:00','')));
    END",
];

pub(crate) fn enabled() -> bool {
    std::env::var_os("ORBIT_RUST_BROADCAST_PROJECTOR").is_some()
        || std::env::var("ORBIT_RUST_DIRECT_BROADCAST").as_deref() == Ok("1")
}

#[cfg(test)]
mod tests {
    use laravel::db::sqlx::{self, Connection as _, Executor as _};

    #[tokio::test]
    async fn snapshots_follow_commit_order_and_database_savepoints() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("gateway.sqlite");
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(db)
            .create_if_missing(true);
        let mut writer = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        writer.execute("CREATE TABLE operations (id INTEGER PRIMARY KEY, kind TEXT, target_type TEXT, target_id INT, status TEXT, sequence INT, current_step TEXT, cancel_requested_at TEXT)").await.unwrap();
        writer.execute("CREATE TABLE activity_log (id INTEGER PRIMARY KEY, log_name TEXT, request_id TEXT, command TEXT, status TEXT, caller_node_id INTEGER, target_node_id INTEGER, error_code TEXT, duration_ms INTEGER, created_at TEXT)").await.unwrap();
        writer.execute("CREATE TABLE rust_broadcast_outbox (id INTEGER PRIMARY KEY, event TEXT, channel TEXT, snapshot TEXT)").await.unwrap();
        for hook in super::HOOKS {
            writer.execute(*hook).await.unwrap();
        }
        let mut reader = sqlx::SqliteConnection::connect_with(&options)
            .await
            .unwrap();
        let insert = "INSERT INTO operations VALUES (1,'firewall.allow','node_firewall',2,'queued',1,NULL,NULL)";
        writer.execute("BEGIN").await.unwrap();
        writer.execute(insert).await.unwrap();
        writer.execute("SAVEPOINT step").await.unwrap();
        writer
            .execute("UPDATE operations SET status = 'running', sequence = 2")
            .await
            .unwrap();
        writer.execute("ROLLBACK TO step").await.unwrap();
        writer.execute("RELEASE step").await.unwrap();
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM rust_broadcast_outbox")
            .fetch_one(&mut reader)
            .await
            .unwrap();
        assert_eq!(count, 0);
        writer.execute("COMMIT").await.unwrap();
        writer.execute("BEGIN").await.unwrap();
        writer
            .execute("UPDATE operations SET status = 'failed', sequence = 2")
            .await
            .unwrap();
        writer.execute("ROLLBACK").await.unwrap();
        writer
            .execute("UPDATE operations SET status = 'succeeded', sequence = 2")
            .await
            .unwrap();
        // This connection has no hook, just like PHP's own writer.
        reader.execute("INSERT INTO operations VALUES (2,'firewall.allow','node_firewall',2,'queued',1,NULL,NULL)").await.unwrap();
        writer
            .execute(
                "INSERT INTO operations VALUES (3,'conn.launch','instance',2,'queued',1,NULL,NULL)",
            )
            .await
            .unwrap();
        writer.execute("INSERT INTO activity_log VALUES (1,'commands','r','activity:list','succeeded',NULL,NULL,NULL,0,'2026-01-01')").await.unwrap();
        writer.execute("INSERT INTO activity_log VALUES (2,'tasks','r','task:assistance','completed',NULL,NULL,NULL,NULL,'2026-01-01')").await.unwrap();

        let rows: Vec<(String, String, String)> =
            sqlx::query_as("SELECT event,channel,snapshot FROM rust_broadcast_outbox ORDER BY id")
                .fetch_all(&mut reader)
                .await
                .unwrap();
        assert_eq!(
            rows.iter()
                .map(|(event, channel, _)| (event.as_str(), channel.as_str()))
                .collect::<Vec<_>>(),
            [
                ("operation.created", "orbit"),
                ("operation.updated", "operation.1"),
                ("operation.updated", "orbit"),
                ("activity.created", "orbit"),
            ]
        );
        assert!(rows[0].2.contains("\"queued\""));
        assert!(rows[1].2.contains("\"succeeded\""));
        assert!(rows[3].2.contains("\"task:assistance\""));
    }
}
