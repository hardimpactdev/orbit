//! Record event triggers that capture fixed snapshots in the same transaction as each write,
//! ported from Orbit's `broadcast_stage.rs`. A committed row carries its exact commit-time
//! snapshot (no `input`/`result` on Operations, no `spec`/`runtime_config` on Processes, no
//! `environment` on Instances, no `properties` on Activity), so rolled-back writes and
//! savepoints emit nothing and committed transitions stay in commit order even if a later write
//! updates or deletes the row before the publisher drains.

use laravel::db::AnyTransaction;

const NODE_SNAPSHOT: &str = "json_object(
    'name', NEW.name,
    'host', NEW.host,
    'version', NEW.version,
    'last_seen', NEW.last_seen,
    'created_at', NEW.created_at,
    'platform', NEW.platform,
    'roles', json(COALESCE(
        (SELECT json_group_array(json_object('role', role, 'status', status, 'created_at', created_at))
         FROM (SELECT role, status, created_at FROM node_roles WHERE node = NEW.name ORDER BY role)),
        '[]'
    ))
)";

const NODE_SELECT_SNAPSHOT: &str = "json_object(
    'name', n.name,
    'host', n.host,
    'version', n.version,
    'last_seen', n.last_seen,
    'created_at', n.created_at,
    'platform', n.platform,
    'roles', json(COALESCE(
        (SELECT json_group_array(json_object('role', role, 'status', status, 'created_at', created_at))
         FROM (SELECT role, status, created_at FROM node_roles WHERE node = n.name ORDER BY role)),
        '[]'
    ))
)";

const INSTANCE_SNAPSHOT: &str = "json_object(
    'id', NEW.id,
    'project_id', NEW.project_id,
    'project', COALESCE((SELECT slug FROM projects WHERE id = NEW.project_id), ''),
    'node', NEW.node,
    'name', NEW.name,
    'status', NEW.status,
    'branch', NEW.branch,
    'domain', NEW.domain,
    'url', CASE WHEN NEW.domain IS NOT NULL THEN 'https://' || NEW.domain ELSE NULL END,
    'container', NEW.container,
    'kind', NEW.kind,
    'power', NEW.power,
    'starting_commit', NEW.starting_commit,
    'created_at', NEW.created_at,
    'updated_at', NEW.updated_at
)";

const ROUTE_SNAPSHOT: &str = "json_object(
    'id', NEW.id,
    'domain', NEW.domain,
    'publication', NEW.publication,
    'node', NEW.node,
    'instance_id', NEW.instance_id,
    'upstream', NEW.upstream,
    'web_root', NEW.web_root,
    'status', NEW.status,
    'targets', json(CASE WHEN NEW.instance_id IS NOT NULL THEN json_array(NEW.instance_id) ELSE '[]' END),
    'updated_at', NEW.updated_at
)";

const PROCESS_SNAPSHOT: &str = "json_object(
    'id', NEW.id,
    'node', NEW.node,
    'instance_id', NEW.instance_id,
    'name', NEW.name,
    'runtime', NEW.runtime,
    'desired_state', NEW.desired_state,
    'status', NEW.status,
    'runtime_status', NEW.runtime_status,
    'updated_at', NEW.updated_at
)";

const OPERATION_UPDATED_SNAPSHOT: &str = "json_object(
    'id', NEW.id,
    'node', NEW.node,
    'kind', NEW.kind,
    'status', NEW.status,
    'error', NEW.error,
    'created_at', NEW.created_at,
    'finished_at', NEW.finished_at,
    'progress', json(COALESCE(
        (SELECT json_group_array(json_object('phase', phase, 'state', state, 'seconds', seconds))
         FROM (SELECT phase, state, seconds FROM operation_progress WHERE operation_id = NEW.id ORDER BY position)),
        '[]'
    ))
)";

const OPERATION_PROGRESS_SNAPSHOT: &str = "json_object(
    'id', o.id,
    'node', o.node,
    'kind', o.kind,
    'status', o.status,
    'error', o.error,
    'created_at', o.created_at,
    'finished_at', o.finished_at,
    'progress', json(COALESCE(
        (SELECT json_group_array(json_object('phase', phase, 'state', state, 'seconds', seconds))
         FROM (SELECT phase, state, seconds FROM operation_progress WHERE operation_id = o.id ORDER BY position)),
        '[]'
    ))
)";

const ACTIVITY_SNAPSHOT: &str = "json_object(
    'id', NEW.id,
    'request_id', NEW.request_id,
    'command', NEW.command,
    'status', NEW.status,
    'error_code', NEW.error_code,
    'message', NEW.message,
    'caller_node', NEW.caller_node,
    'target_node', NEW.target_node,
    'target_type', NEW.target_type,
    'target_id', NEW.target_id,
    'operation_id', NEW.operation_id,
    'duration_ms', NEW.duration_ms,
    'created_at', NEW.created_at
)";

const TRIGGERS: &[&str] = &[
    "record_node_created",
    "record_node_updated",
    "record_node_role_added",
    "record_node_role_changed",
    "record_node_role_removed",
    "record_instance_created",
    "record_instance_updated",
    "record_route_created",
    "record_route_updated",
    "record_process_created",
    "record_process_updated",
    "record_operation_created",
    "record_operation_updated",
    "record_operation_progress_added",
    "record_operation_progress_changed",
    "record_activity_created",
];

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    let mut statements = Vec::with_capacity(TRIGGERS.len() * 2);
    for trigger in TRIGGERS {
        statements.push(format!("DROP TRIGGER IF EXISTS {trigger}"));
    }
    statements.extend([
        format!(
            "CREATE TRIGGER record_node_created AFTER INSERT ON nodes BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                VALUES ('node.created', NEW.name, {NODE_SNAPSHOT});
            END"
        ),
        format!(
            "CREATE TRIGGER record_node_updated AFTER UPDATE ON nodes
            WHEN NEW.name IS NOT OLD.name OR NEW.host IS NOT OLD.host OR NEW.version IS NOT OLD.version
                OR NEW.nats_key IS NOT OLD.nats_key OR NEW.seal_key IS NOT OLD.seal_key
                OR NEW.platform IS NOT OLD.platform OR NEW.wireguard_public_key IS NOT OLD.wireguard_public_key
            BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                VALUES ('node.updated', NEW.name, {NODE_SNAPSHOT});
            END"
        ),
        format!(
            "CREATE TRIGGER record_node_role_added AFTER INSERT ON node_roles BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                SELECT 'node.updated', n.name, {NODE_SELECT_SNAPSHOT}
                FROM nodes n WHERE n.name = NEW.node;
            END"
        ),
        format!(
            "CREATE TRIGGER record_node_role_changed AFTER UPDATE ON node_roles
            WHEN NEW.status IS NOT OLD.status OR NEW.role IS NOT OLD.role
            BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                SELECT 'node.updated', n.name, {NODE_SELECT_SNAPSHOT}
                FROM nodes n WHERE n.name = NEW.node;
            END"
        ),
        format!(
            "CREATE TRIGGER record_node_role_removed AFTER DELETE ON node_roles BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                SELECT 'node.updated', n.name, {NODE_SELECT_SNAPSHOT}
                FROM nodes n WHERE n.name = OLD.node;
            END"
        ),
        format!(
            "CREATE TRIGGER record_instance_created AFTER INSERT ON instances BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                VALUES ('instance.created', CAST(NEW.id AS TEXT), {INSTANCE_SNAPSHOT});
            END"
        ),
        format!(
            "CREATE TRIGGER record_instance_updated AFTER UPDATE ON instances
            WHEN NEW.project_id IS NOT OLD.project_id OR NEW.node IS NOT OLD.node OR NEW.name IS NOT OLD.name
                OR NEW.status IS NOT OLD.status OR NEW.branch IS NOT OLD.branch OR NEW.domain IS NOT OLD.domain
                OR NEW.container IS NOT OLD.container OR NEW.kind IS NOT OLD.kind OR NEW.power IS NOT OLD.power
                OR NEW.starting_commit IS NOT OLD.starting_commit OR NEW.updated_at IS NOT OLD.updated_at
            BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                VALUES ('instance.updated', CAST(NEW.id AS TEXT), {INSTANCE_SNAPSHOT});
            END"
        ),
        format!(
            "CREATE TRIGGER record_route_created AFTER INSERT ON routes BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                VALUES ('route.created', CAST(NEW.id AS TEXT), {ROUTE_SNAPSHOT});
            END"
        ),
        format!(
            "CREATE TRIGGER record_route_updated AFTER UPDATE ON routes
            WHEN NEW.domain IS NOT OLD.domain OR NEW.publication IS NOT OLD.publication OR NEW.node IS NOT OLD.node
                OR NEW.instance_id IS NOT OLD.instance_id OR NEW.upstream IS NOT OLD.upstream
                OR NEW.web_root IS NOT OLD.web_root OR NEW.status IS NOT OLD.status
                OR NEW.updated_at IS NOT OLD.updated_at
            BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                VALUES ('route.updated', CAST(NEW.id AS TEXT), {ROUTE_SNAPSHOT});
            END"
        ),
        format!(
            "CREATE TRIGGER record_process_created AFTER INSERT ON processes BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                VALUES ('process.created', CAST(NEW.id AS TEXT), {PROCESS_SNAPSHOT});
            END"
        ),
        format!(
            "CREATE TRIGGER record_process_updated AFTER UPDATE ON processes
            WHEN NEW.node IS NOT OLD.node OR NEW.instance_id IS NOT OLD.instance_id OR NEW.name IS NOT OLD.name
                OR NEW.runtime IS NOT OLD.runtime OR NEW.desired_state IS NOT OLD.desired_state
                OR NEW.status IS NOT OLD.status OR NEW.runtime_status IS NOT OLD.runtime_status
                OR NEW.updated_at IS NOT OLD.updated_at
            BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                VALUES ('process.updated', CAST(NEW.id AS TEXT), {PROCESS_SNAPSHOT});
            END"
        ),
        "CREATE TRIGGER record_operation_created AFTER INSERT ON operations BEGIN
            INSERT INTO record_events (type, record_id, snapshot)
            VALUES ('operation.created', NEW.id, json_object(
                'id', NEW.id,
                'node', NEW.node,
                'kind', NEW.kind,
                'status', NEW.status,
                'error', NEW.error,
                'created_at', NEW.created_at,
                'finished_at', NEW.finished_at,
                'progress', json('[]')
            ));
        END"
        .to_owned(),
        format!(
            "CREATE TRIGGER record_operation_updated AFTER UPDATE ON operations
            WHEN NEW.status IS NOT OLD.status OR NEW.error IS NOT OLD.error OR NEW.finished_at IS NOT OLD.finished_at
            BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                VALUES ('operation.updated', NEW.id, {OPERATION_UPDATED_SNAPSHOT});
            END"
        ),
        format!(
            "CREATE TRIGGER record_operation_progress_added AFTER INSERT ON operation_progress BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                SELECT 'operation.updated', o.id, {OPERATION_PROGRESS_SNAPSHOT}
                FROM operations o WHERE o.id = NEW.operation_id;
            END"
        ),
        format!(
            "CREATE TRIGGER record_operation_progress_changed AFTER UPDATE ON operation_progress
            WHEN NEW.state IS NOT OLD.state OR NEW.seconds IS NOT OLD.seconds
            BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                SELECT 'operation.updated', o.id, {OPERATION_PROGRESS_SNAPSHOT}
                FROM operations o WHERE o.id = NEW.operation_id;
            END"
        ),
        format!(
            "CREATE TRIGGER record_activity_created AFTER INSERT ON activities
            WHEN (NEW.status <> 'succeeded' OR NEW.method NOT IN ('GET', 'HEAD'))
                AND NEW.command NOT GLOB 'activity:*'
            BEGIN
                INSERT INTO record_events (type, record_id, snapshot)
                VALUES ('activity.created', CAST(NEW.id AS TEXT), {ACTIVITY_SNAPSHOT});
            END"
        ),
    ]);
    for statement in statements {
        tx.query(laravel::db::sqlx::AssertSqlSafe(statement))
            .statement()
            .await?;
    }
    Ok(())
}
