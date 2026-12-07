//! Activity (one row per API call, as Orbit's `activity_log` records commands) and the record event outbox: triggers
//! write one row per change to a node, Instance, Route, Process, Operation or Activity in the same transaction as the
//! change, so a rolled-back change sends nothing and committed changes go out in commit order. Only additions.

use laravel::db::AnyTransaction;

/// `<table>` changes write `<kind>.created`, `<kind>.updated` and `<kind>.deleted`; a deleted row keeps a short
/// identifying snapshot, since the record is gone when the event is sent.
const RECORDS: [(&str, &str, &str, &str); 3] = [
    (
        "instances",
        "instance",
        "CAST(NEW.id AS TEXT)",
        "json_object('id', OLD.id, 'name', OLD.name, 'project_id', OLD.project_id, 'node', OLD.node)",
    ),
    (
        "routes",
        "route",
        "CAST(NEW.id AS TEXT)",
        "json_object('id', OLD.id, 'domain', OLD.domain, 'node', OLD.node)",
    ),
    (
        "processes",
        "process",
        "CAST(NEW.id AS TEXT)",
        "json_object('id', OLD.id, 'name', OLD.name, 'node', OLD.node, 'instance_id', OLD.instance_id)",
    ),
];

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let mut statements = vec![
        "CREATE TABLE activities (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            request_id   TEXT NOT NULL,
            command      TEXT NOT NULL,
            method       TEXT NOT NULL,
            path         TEXT NOT NULL,
            status       TEXT NOT NULL,
            http_status  INTEGER,
            error_code   TEXT,
            message      TEXT,
            caller_node  TEXT,
            caller_ip    TEXT,
            target_node  TEXT,
            target_type  TEXT,
            target_id    TEXT,
            operation_id TEXT,
            duration_ms  INTEGER,
            exit_code    INTEGER,
            properties   TEXT NOT NULL DEFAULT '{}',
            created_at   TEXT NOT NULL
        )"
        .to_owned(),
        "CREATE INDEX activities_created_at ON activities (created_at)".to_owned(),
        "CREATE INDEX activities_request ON activities (request_id)".to_owned(),
        "CREATE INDEX activities_target ON activities (target_type, target_id)".to_owned(),
        "CREATE INDEX activities_target_node ON activities (target_node)".to_owned(),
        "CREATE INDEX activities_sample ON activities (command, caller_ip, path, created_at)".to_owned(),
        "CREATE TABLE record_events (
            id         INTEGER PRIMARY KEY AUTOINCREMENT,
            type       TEXT NOT NULL,
            record_id  TEXT NOT NULL,
            snapshot   TEXT,
            created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
        )"
        .to_owned(),
        // A node changes on every heartbeat (last_seen); those writes send nothing. The publisher sends
        // node.updated when a node goes online or offline instead.
        "CREATE TRIGGER record_node_created AFTER INSERT ON nodes BEGIN
            INSERT INTO record_events (type, record_id) VALUES ('node.created', NEW.name);
        END"
        .to_owned(),
        "CREATE TRIGGER record_node_updated AFTER UPDATE ON nodes
        WHEN NEW.name IS NOT OLD.name OR NEW.host IS NOT OLD.host OR NEW.version IS NOT OLD.version
            OR NEW.nats_key IS NOT OLD.nats_key OR NEW.seal_key IS NOT OLD.seal_key
            OR NEW.platform IS NOT OLD.platform OR NEW.wireguard_public_key IS NOT OLD.wireguard_public_key
        BEGIN
            INSERT INTO record_events (type, record_id) VALUES ('node.updated', NEW.name);
        END"
        .to_owned(),
        "CREATE TRIGGER record_node_deleted AFTER DELETE ON nodes BEGIN
            INSERT INTO record_events (type, record_id, snapshot)
            VALUES ('node.deleted', OLD.name, json_object('name', OLD.name));
        END"
        .to_owned(),
        // A role change is a change to its node.
        "CREATE TRIGGER record_node_role_added AFTER INSERT ON node_roles BEGIN
            INSERT INTO record_events (type, record_id) VALUES ('node.updated', NEW.node);
        END"
        .to_owned(),
        "CREATE TRIGGER record_node_role_changed AFTER UPDATE ON node_roles BEGIN
            INSERT INTO record_events (type, record_id) VALUES ('node.updated', NEW.node);
        END"
        .to_owned(),
        "CREATE TRIGGER record_node_role_removed AFTER DELETE ON node_roles BEGIN
            INSERT INTO record_events (type, record_id) VALUES ('node.updated', OLD.node);
        END"
        .to_owned(),
        "CREATE TRIGGER record_operation_created AFTER INSERT ON operations BEGIN
            INSERT INTO record_events (type, record_id) VALUES ('operation.created', NEW.id);
        END"
        .to_owned(),
        "CREATE TRIGGER record_operation_updated AFTER UPDATE ON operations BEGIN
            INSERT INTO record_events (type, record_id) VALUES ('operation.updated', NEW.id);
        END"
        .to_owned(),
        // A phase report is Operation progress.
        "CREATE TRIGGER record_operation_progress_added AFTER INSERT ON operation_progress BEGIN
            INSERT INTO record_events (type, record_id) VALUES ('operation.updated', NEW.operation_id);
        END"
        .to_owned(),
        "CREATE TRIGGER record_operation_progress_changed AFTER UPDATE ON operation_progress BEGIN
            INSERT INTO record_events (type, record_id) VALUES ('operation.updated', NEW.operation_id);
        END"
        .to_owned(),
        // Successful reads are left out of activity:list by default, and of the stream.
        "CREATE TRIGGER record_activity_created AFTER INSERT ON activities
        WHEN NEW.status <> 'succeeded' OR NEW.method NOT IN ('GET', 'HEAD') BEGIN
            INSERT INTO record_events (type, record_id) VALUES ('activity.created', CAST(NEW.id AS TEXT));
        END"
        .to_owned(),
    ];
    for (table, kind, id, snapshot) in RECORDS {
        let old_id = id.replace("NEW.", "OLD.");
        statements.push(format!(
            "CREATE TRIGGER record_{kind}_created AFTER INSERT ON {table} BEGIN
                INSERT INTO record_events (type, record_id) VALUES ('{kind}.created', {id});
            END"
        ));
        statements.push(format!(
            "CREATE TRIGGER record_{kind}_updated AFTER UPDATE ON {table} BEGIN
                INSERT INTO record_events (type, record_id) VALUES ('{kind}.updated', {id});
            END"
        ));
        statements.push(format!(
            "CREATE TRIGGER record_{kind}_deleted AFTER DELETE ON {table} BEGIN
                INSERT INTO record_events (type, record_id, snapshot) VALUES ('{kind}.deleted', {old_id}, {snapshot});
            END"
        ));
    }
    for statement in statements {
        tx.query(laravel::db::sqlx::AssertSqlSafe(statement))
            .statement()
            .await?;
    }
    Ok(())
}
