use laravel::db::Transaction;

/// What `operation:list` shows, narrows and sorts by, derived from what each Operation holds:
///
/// - `target_type` and `target_id`: the record that the Operation is about. Its input names it, and one that names none is about
///   its node. A kind that changes one record of several it names is told by its family.
/// - `duration_ms`: from its creation to its end.
///
/// `operations_duration` holds all that the list narrows by, so a count or a search reads no Operation.
///
/// Additive only: a Hub rolled back to the previous release keeps them up to date and does not need them.
pub(crate) async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        "ALTER TABLE operations ADD COLUMN target_type TEXT GENERATED ALWAYS AS (
            CASE
                WHEN NOT json_valid(params) THEN 'node'
                WHEN kind GLOB 'database_server.*' AND json_type(params, '$.slug') = 'text' THEN 'database_server'
                WHEN (kind GLOB 'database.*' OR kind GLOB 'database_user.*')
                    AND 'text' IN (json_type(params, '$.slug'), json_type(params, '$.database')) THEN 'database_connection'
                WHEN kind GLOB 'websocket.app_*' AND json_type(params, '$.name') = 'text' THEN 'websocket_app'
                WHEN kind GLOB 'process.*' AND json_type(params, '$.process') = 'integer' THEN 'process'
                WHEN json_type(params, '$.route_id') = 'integer' THEN 'route'
                WHEN json_type(params, '$.schedule_id') = 'text' THEN 'schedule'
                WHEN json_type(params, '$.rule_id') = 'integer' THEN 'firewall_rule'
                WHEN json_type(params, '$.tool_id') = 'integer' THEN 'tool'
                WHEN json_type(params, '$.cluster_id') = 'integer' THEN 'cluster'
                WHEN json_type(params, '$.task_id') = 'integer' THEN 'task'
                WHEN 'integer' IN (json_type(params, '$.instance_id'), json_type(params, '$.source_instance_id'))
                    THEN 'instance'
                WHEN json_type(params, '$.project_id') = 'integer' THEN 'project'
                ELSE 'node'
            END
        ) VIRTUAL",
        "ALTER TABLE operations ADD COLUMN target_id TEXT GENERATED ALWAYS AS (
            CASE target_type
                WHEN 'node' THEN node
                WHEN 'database_server' THEN json_extract(params, '$.slug')
                WHEN 'database_connection'
                    THEN COALESCE(json_extract(params, '$.slug'), json_extract(params, '$.database'))
                WHEN 'websocket_app' THEN json_extract(params, '$.name')
                WHEN 'process' THEN json_extract(params, '$.process')
                WHEN 'firewall_rule' THEN json_extract(params, '$.rule_id')
                WHEN 'instance'
                    THEN COALESCE(json_extract(params, '$.instance_id'), json_extract(params, '$.source_instance_id'))
                ELSE json_extract(params, '$.' || target_type || '_id')
            END
        ) VIRTUAL",
        "ALTER TABLE operations ADD COLUMN duration_ms INTEGER GENERATED ALWAYS AS (
            MAX(0, CAST(round((julianday(finished_at) - julianday(created_at)) * 86400000) AS INTEGER))
        ) VIRTUAL",
        "CREATE INDEX operations_duration ON operations
            (duration_ms, id, node, kind, status, finished_at, error_code, target_type, target_id)",
        "CREATE INDEX operations_target ON operations (target_type, target_id)",
        "CREATE INDEX operations_error ON operations (error_code) WHERE error_code IS NOT NULL",
        // In the order they were accepted, which `operations_node` is not.
        "CREATE INDEX operations_node_accepted ON operations (node)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}
