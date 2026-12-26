//! The Gateway's whole schema before v1: every table, index and trigger, and the one `websocket_registry` row.
//!
//! A database the earlier migration chain built already holds this schema. When every one of those migrations ran,
//! this migration takes the database as it is: it drops what the schema no longer has and forgets the earlier
//! migrations' records. A database that ran only some of them is refused, since its schema is incomplete.
//!
//! Mark columns stored as `Encrypted<T>` with an inline SQL comment so the key rotation coverage test can discover
//! them from SQLite without changing their declared types.

use std::collections::BTreeMap;

use laravel::db::Transaction;

const NAME: &str = "2026_12_07_000000_schema";

/// The earlier migration chain, which built this same schema step by step.
const EARLIER: &[&str] = &[
    "2026_12_07_000000_baseline",
    "2026_12_07_000001_encrypt_secrets",
    "2026_12_07_000002_node_keys",
    "2026_12_07_000002_whole_instance_actions",
    "2026_12_07_000003_production_instances",
    "2026_12_07_000003_server_endpoints",
    "2026_12_07_000020_tools",
    "2026_12_07_050000_schedules_and_project_steps",
    "2026_12_07_060000_firewall_rules_and_node_settings",
    "2026_12_07_061500_encrypt_setup_step_commands",
    "2026_12_07_061600_schedule_run_records",
    "2026_12_07_070000_operation_secrets",
    "2026_12_07_510000_instance_power",
    "2026_12_07_700000_tool_version_constraint",
    "2026_12_07_710000_operation_plans",
    "2026_12_07_710000_operation_steps",
    "2026_12_07_800000_activities_and_record_events",
    "2026_12_07_800000_caddy_adoptions",
    "2026_12_07_800000_extension_switches",
    "2026_12_07_800000_project_instructions",
    "2026_12_07_810000_conn_environments",
    "2026_12_07_900000_database_create_attempts",
    "2026_12_07_900000_github_app",
    "2026_12_07_900000_production_pipeline",
    "2026_12_07_900000_websocket_app_revision",
    "2026_12_07_910000_capacity_reservations",
    "2026_12_07_910000_record_event_snapshots",
    "2026_12_07_950000_operation_idempotency",
    "2026_12_07_960000_node_removal_guards",
    "2026_12_07_970000_process_project_copies",
    "2026_12_07_980000_database_engines",
    "2026_12_07_980000_node_role_settings",
    "2026_12_07_990000_database_test_pool",
    "2026_12_07_990000_process_planned_copy_names",
    "2026_12_08_000000_backfill_node_role_settings",
    "2026_12_08_100000_database_owner_adopted",
    "2026_12_08_210000_route_published_vite",
    "2026_12_08_220000_process_rendered_projection",
    "2026_12_09_000000_process_stored_projection",
    "2026_12_09_010000_route_published_vite_known",
];

/// What the schema left out after the earlier chain: a column only a one-time backfill read, the record event outbox
/// with its triggers (the Gateway publishes record events itself after each commit), the secrets and plans of running
/// Operations (a restart resumes only the long jobs, from their records and steps), the Caddy adoption records and
/// backups, the heartbeat column `last_seen` (node presence lives in a JetStream KV bucket), the websocket
/// listener's `certificate` (Instances trust the Fleet Root CA their image carries), and the dev-server bookkeeping of
/// Routes and Process units (a container's FrankenPHP serves `/__orbit/vite` and its `instance.env` names the domain, so
/// neither Caddy nor a unit follows a dev server or a domain).
const LEFT_OUT: &[&str] = &[
    "ALTER TABLE nodes DROP COLUMN settings_backfilled",
    "DROP TRIGGER record_activity_created",
    "DROP TRIGGER record_instance_created",
    "DROP TRIGGER record_instance_deleted",
    "DROP TRIGGER record_instance_updated",
    "DROP TRIGGER record_node_created",
    "DROP TRIGGER record_node_deleted",
    "DROP TRIGGER record_node_role_added",
    "DROP TRIGGER record_node_role_changed",
    "DROP TRIGGER record_node_role_removed",
    "DROP TRIGGER record_node_updated",
    "DROP TRIGGER record_operation_created",
    "DROP TRIGGER record_operation_progress_added",
    "DROP TRIGGER record_operation_progress_changed",
    "DROP TRIGGER record_operation_updated",
    "DROP TRIGGER record_process_created",
    "DROP TRIGGER record_process_deleted",
    "DROP TRIGGER record_process_updated",
    "DROP TRIGGER record_route_created",
    "DROP TRIGGER record_route_deleted",
    "DROP TRIGGER record_route_updated",
    "DROP TABLE record_events",
    "DROP TABLE operation_secrets",
    "DROP TABLE operation_plans",
    "DROP TABLE caddy_adoptions",
    "DROP TABLE caddy_backups",
    "ALTER TABLE nodes DROP COLUMN last_seen",
    "ALTER TABLE websocket_nodes DROP COLUMN certificate",
    "ALTER TABLE routes DROP COLUMN published_vite",
    "ALTER TABLE routes DROP COLUMN published_vite_known",
    "ALTER TABLE processes DROP COLUMN rendered_projection",
    "ALTER TABLE database_connections DROP COLUMN create_attempt",
    "ALTER TABLE database_connections DROP COLUMN owner_adopted",
    "ALTER TABLE database_servers DROP COLUMN default_open",
];

/// What the schema has that the earlier chain did not make: the Fleet Root CA and the node intermediates. It runs after
/// [`SCHEMA`] on a fresh database and after [`LEFT_OUT`] on an adopted one.
const ADDED: &[&str] = &[
    r#"CREATE TABLE fleet_ca (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        certificate TEXT NOT NULL,
        private_key TEXT /* Encrypted<String> */ NOT NULL,
        source TEXT NOT NULL,
        created_at TEXT NOT NULL
    )"#,
    r#"CREATE TABLE node_pki (
        node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
        certificate TEXT NOT NULL,
        private_key TEXT /* Encrypted<String> */ NOT NULL,
        root_sha256 TEXT NOT NULL,
        domain TEXT NOT NULL,
        not_after TEXT NOT NULL,
        issued_at TEXT NOT NULL
    )"#,
];

/// Every table, index and trigger, in creation order.
const SCHEMA: &[&str] = &[
    r#"CREATE TABLE nodes (
        name TEXT PRIMARY KEY,
        host TEXT NOT NULL,
        version TEXT,
        created_at TEXT NOT NULL,
        nats_key TEXT,
        seal_key TEXT,
        platform TEXT NOT NULL DEFAULT 'linux',
        wireguard_public_key TEXT,
        settings TEXT NOT NULL DEFAULT '{}'
    )"#,
    r#"CREATE TABLE operations (
        id TEXT PRIMARY KEY,
        node TEXT NOT NULL,
        kind TEXT NOT NULL,
        params TEXT NOT NULL,
        status TEXT NOT NULL,
        result TEXT,
        error TEXT,
        created_at TEXT NOT NULL,
        finished_at TEXT
    )"#,
    r#"CREATE INDEX operations_node ON operations (node, created_at)"#,
    r#"CREATE TABLE node_roles (
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        role TEXT NOT NULL,
        status TEXT NOT NULL,
        created_at TEXT NOT NULL,
        PRIMARY KEY (node, role)
    )"#,
    r#"CREATE INDEX operations_status ON operations (status)"#,
    r#"CREATE TABLE projects (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL,
        slug TEXT NOT NULL UNIQUE,
        code TEXT NOT NULL UNIQUE,
        type TEXT NOT NULL,
        repository_url TEXT,
        repository_identity TEXT UNIQUE,
        source_access TEXT NOT NULL,
        default_branch TEXT,
        root TEXT,
        node TEXT UNIQUE REFERENCES nodes (name) ON DELETE SET NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        instructions TEXT
    )"#,
    r#"CREATE TABLE project_processes (
        id TEXT PRIMARY KEY,
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        environments TEXT NOT NULL,
        spec TEXT /* Encrypted<Value> */ NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (project_id, name)
    )"#,
    r#"CREATE TABLE instances (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        project_id INTEGER NOT NULL REFERENCES projects (id),
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        name TEXT NOT NULL,
        branch TEXT,
        root TEXT,
        domain TEXT,
        status TEXT NOT NULL,
        container TEXT,
        address TEXT,
        starting_commit TEXT,
        source_instance_id INTEGER REFERENCES instances (id),
        seed_snapshot TEXT,
        seed_commit TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        kind TEXT NOT NULL DEFAULT 'development',
        candidate_instance_id INTEGER,
        release_live TEXT,
        release_old TEXT,
        release_artifact TEXT,
        power TEXT NOT NULL DEFAULT 'awake',
        deployment_branch TEXT,
        shared_paths TEXT,
        auto_deploy INTEGER NOT NULL DEFAULT 0,
        auto_deploy_merge_check TEXT,
        auto_deploy_resumed_after INTEGER NOT NULL DEFAULT 0,
        auto_deploy_state TEXT,
        UNIQUE (project_id, name)
    )"#,
    r#"CREATE TABLE instance_environment (
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        key TEXT NOT NULL,
        value TEXT /* Encrypted<String> */ NOT NULL,
        PRIMARY KEY (instance_id, key)
    )"#,
    r#"CREATE INDEX instances_node ON instances (node)"#,
    r#"CREATE TABLE project_setup_steps (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        command TEXT /* Encrypted<String> */ NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        inputs TEXT NOT NULL DEFAULT '[]',
        PRIMARY KEY (project_id, name)
    )"#,
    r#"CREATE TABLE routes (
        id INTEGER PRIMARY KEY,
        domain TEXT NOT NULL UNIQUE,
        publication TEXT NOT NULL,
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        instance_id INTEGER,
        web_root TEXT,
        upstream TEXT,
        status TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )"#,
    r#"CREATE INDEX routes_node ON routes (node, domain)"#,
    r#"CREATE TABLE websocket_registry (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        epoch TEXT NOT NULL,
        revision INTEGER NOT NULL
    )"#,
    r#"CREATE TABLE websocket_apps (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        app_id TEXT NOT NULL UNIQUE,
        key TEXT NOT NULL UNIQUE,
        secret TEXT /* Encrypted<String> */ NOT NULL,
        credential_generation INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        revision INTEGER NOT NULL DEFAULT 0
    )"#,
    r#"CREATE TABLE processes (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        instance_id INTEGER REFERENCES instances (id) ON DELETE CASCADE,
        project_process_id TEXT REFERENCES project_processes (id) ON DELETE SET NULL,
        name TEXT NOT NULL,
        runtime TEXT NOT NULL,
        spec TEXT /* Encrypted<Value> */ NOT NULL,
        desired_state TEXT NOT NULL,
        status TEXT NOT NULL,
        runtime_status TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        tool_id INTEGER REFERENCES tools (id) ON DELETE SET NULL,
        project_copy INTEGER NOT NULL DEFAULT 0
    )"#,
    r#"CREATE UNIQUE INDEX processes_node_name ON processes (node, name) WHERE instance_id IS NULL"#,
    r#"CREATE TABLE websocket_app_targets (
        instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
        websocket_app_id INTEGER NOT NULL REFERENCES websocket_apps (id),
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )"#,
    r#"CREATE INDEX websocket_app_targets_app ON websocket_app_targets (websocket_app_id)"#,
    r#"CREATE UNIQUE INDEX nodes_nats_key ON nodes (nats_key)"#,
    r#"CREATE TABLE operation_progress (
        operation_id TEXT NOT NULL,
        position INTEGER NOT NULL,
        phase TEXT NOT NULL,
        state TEXT NOT NULL,
        seconds REAL,
        updated_at TEXT NOT NULL,
        PRIMARY KEY (operation_id, phase)
    )"#,
    r#"CREATE TABLE websocket_nodes (
        node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
        epoch TEXT NOT NULL,
        revision INTEGER NOT NULL,
        address TEXT NOT NULL,
        bridge_address TEXT,
        applied_at TEXT NOT NULL
    )"#,
    r#"CREATE TABLE apt_repositories (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        name TEXT NOT NULL,
        definition TEXT NOT NULL,
        auth TEXT /* Encrypted<Value> */,
        status TEXT NOT NULL,
        error_code TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (node, name)
    )"#,
    r#"CREATE TABLE tools (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        manager TEXT NOT NULL,
        package TEXT NOT NULL,
        desired_version TEXT,
        apt_repository_id INTEGER REFERENCES apt_repositories (id),
        release TEXT,
        status TEXT NOT NULL,
        installed_version TEXT,
        failed_operation TEXT,
        error_code TEXT,
        owned INTEGER NOT NULL DEFAULT 0,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        version_constraint TEXT,
        UNIQUE (node, manager, package)
    )"#,
    r#"CREATE TABLE project_schedules (
        id TEXT PRIMARY KEY,
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        environments TEXT NOT NULL,
        spec TEXT /* Encrypted<Value> */ NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (project_id, name)
    )"#,
    SCHEDULES,
    r#"CREATE TABLE project_dev_deploy_steps (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        command TEXT /* Encrypted<String> */ NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        required INTEGER NOT NULL,
        inputs TEXT NOT NULL,
        PRIMARY KEY (project_id, name)
    )"#,
    r#"CREATE TABLE project_teardown_steps (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        command TEXT /* Encrypted<String> */ NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        PRIMARY KEY (project_id, name)
    )"#,
    r#"CREATE UNIQUE INDEX nodes_wireguard_public_key ON nodes (wireguard_public_key)"#,
    r#"CREATE TABLE firewall_rules (
        id INTEGER PRIMARY KEY,
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        action TEXT NOT NULL,
        port TEXT NOT NULL,
        protocol TEXT NOT NULL,
        source TEXT NOT NULL,
        label TEXT,
        status TEXT NOT NULL,
        error_code TEXT,
        drift TEXT NOT NULL,
        drift_at TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (node, port, protocol, source)
    )"#,
    r#"CREATE INDEX firewall_rules_node ON firewall_rules (node, id)"#,
    r#"CREATE TABLE operation_steps (
        operation TEXT NOT NULL REFERENCES operations (id) ON DELETE CASCADE,
        step TEXT NOT NULL,
        result TEXT NOT NULL,
        done_at TEXT NOT NULL,
        PRIMARY KEY (operation, step)
    )"#,
    r#"CREATE TABLE activities (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        request_id TEXT NOT NULL,
        command TEXT NOT NULL,
        method TEXT NOT NULL,
        path TEXT NOT NULL,
        status TEXT NOT NULL,
        http_status INTEGER,
        error_code TEXT,
        message TEXT,
        caller_node TEXT,
        caller_ip TEXT,
        target_node TEXT,
        target_type TEXT,
        target_id TEXT,
        operation_id TEXT,
        duration_ms INTEGER,
        exit_code INTEGER,
        properties TEXT NOT NULL DEFAULT '{}',
        created_at TEXT NOT NULL
    )"#,
    r#"CREATE INDEX activities_created_at ON activities (created_at)"#,
    r#"CREATE INDEX activities_request ON activities (request_id)"#,
    r#"CREATE INDEX activities_target ON activities (target_type, target_id)"#,
    r#"CREATE INDEX activities_target_node ON activities (target_node)"#,
    r#"CREATE INDEX activities_sample ON activities (command, caller_ip, path, created_at)"#,
    r#"CREATE TABLE extension_switches (
        slug TEXT PRIMARY KEY,
        enabled_at TEXT NOT NULL
    )"#,
    r#"CREATE TABLE conn_environments (
        instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
        node TEXT NOT NULL,
        port INTEGER NOT NULL,
        url TEXT NOT NULL,
        environment_id TEXT UNIQUE,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (node, port)
    )"#,
    r#"CREATE TABLE github_app (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        app_id INTEGER NOT NULL CHECK (app_id > 0),
        slug TEXT NOT NULL,
        name TEXT NOT NULL,
        owner TEXT NOT NULL,
        owner_type TEXT NOT NULL CHECK (owner_type IN ('user', 'organization')),
        url TEXT NOT NULL,
        private_key TEXT /* Encrypted<String> */ NOT NULL,
        webhook_secret TEXT /* Encrypted<String> */,
        installations TEXT,
        observed_at TEXT,
        created_at TEXT NOT NULL
    )"#,
    r#"CREATE TABLE github_app_registration (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        state_hash TEXT NOT NULL,
        name TEXT NOT NULL,
        owner TEXT,
        gateway_url TEXT NOT NULL,
        webhook_url TEXT,
        expires_at TEXT NOT NULL
    )"#,
    r#"CREATE TABLE instance_deploy_steps (
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        phase TEXT NOT NULL,
        command TEXT /* Encrypted<String> */ NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        required INTEGER NOT NULL,
        PRIMARY KEY (instance_id, name)
    )"#,
    r#"CREATE TABLE deployments (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        operation TEXT NOT NULL UNIQUE,
        kind TEXT NOT NULL,
        origin TEXT NOT NULL,
        branch TEXT,
        target_commit TEXT,
        from_commit TEXT,
        status TEXT NOT NULL,
        failed_step TEXT,
        error_code TEXT,
        selected_release TEXT,
        events TEXT NOT NULL DEFAULT '[]',
        best_effort_steps TEXT,
        started_at TEXT NOT NULL,
        finished_at TEXT
    )"#,
    r#"CREATE INDEX deployments_instance ON deployments (instance_id, id)"#,
    r#"CREATE TABLE capacity_reservations (
        operation_id TEXT PRIMARY KEY,
        node TEXT NOT NULL,
        instance_id INTEGER NOT NULL,
        ram INTEGER NOT NULL,
        pool INTEGER NOT NULL,
        created_at TEXT NOT NULL
    )"#,
    r#"CREATE INDEX capacity_reservations_node ON capacity_reservations (node)"#,
    r#"CREATE TABLE operation_idempotency_keys (
        caller TEXT NOT NULL,
        scope TEXT NOT NULL,
        key TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        secret_verifier TEXT /* Encrypted<String> */,
        operation_id TEXT NOT NULL REFERENCES operations (id) ON DELETE CASCADE,
        created_at TEXT NOT NULL,
        PRIMARY KEY (caller, scope, key)
    )"#,
    r#"CREATE INDEX operation_idempotency_keys_caller_key ON operation_idempotency_keys (caller, key)"#,
    r#"CREATE TABLE node_removals (
        node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
        created_at TEXT NOT NULL
    )"#,
    r#"CREATE TRIGGER nodes_delete_instances BEFORE DELETE ON nodes
        WHEN EXISTS (SELECT 1 FROM instances WHERE node = OLD.name)
        BEGIN SELECT RAISE(ABORT, 'node.has_instances'); END"#,
    r#"CREATE TRIGGER instances_insert_removing_node BEFORE INSERT ON instances
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END"#,
    r#"CREATE TRIGGER instances_update_removing_node BEFORE UPDATE OF node ON instances
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END"#,
    r#"CREATE TRIGGER nodes_delete_database_servers BEFORE DELETE ON nodes
        WHEN EXISTS (SELECT 1 FROM database_servers WHERE node = OLD.name)
        BEGIN SELECT RAISE(ABORT, 'node.has_database_servers'); END"#,
    r#"CREATE TRIGGER nodes_delete_routes BEFORE DELETE ON nodes
        WHEN EXISTS (SELECT 1 FROM routes WHERE node = OLD.name)
        BEGIN SELECT RAISE(ABORT, 'node.has_routes'); END"#,
    r#"CREATE TRIGGER routes_insert_removing_node BEFORE INSERT ON routes
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END"#,
    r#"CREATE TRIGGER routes_update_removing_node BEFORE UPDATE OF node ON routes
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END"#,
    r#"CREATE TRIGGER nodes_delete_firewall_rules BEFORE DELETE ON nodes
        WHEN EXISTS (SELECT 1 FROM firewall_rules WHERE node = OLD.name)
        BEGIN SELECT RAISE(ABORT, 'node.has_firewall_rules'); END"#,
    r#"CREATE TRIGGER firewall_rules_insert_removing_node BEFORE INSERT ON firewall_rules
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END"#,
    r#"CREATE TRIGGER firewall_rules_update_removing_node BEFORE UPDATE OF node ON firewall_rules
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END"#,
    r#"CREATE TRIGGER nodes_delete_processes BEFORE DELETE ON nodes
        WHEN EXISTS (SELECT 1 FROM processes WHERE node = OLD.name)
        BEGIN SELECT RAISE(ABORT, 'node.has_processes'); END"#,
    r#"CREATE TRIGGER processes_insert_removing_node BEFORE INSERT ON processes
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END"#,
    r#"CREATE TRIGGER processes_update_removing_node BEFORE UPDATE OF node ON processes
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END"#,
    r#"CREATE TABLE database_servers (
        id INTEGER PRIMARY KEY,
        slug TEXT NOT NULL UNIQUE,
        driver TEXT NOT NULL,
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        tag TEXT NOT NULL,
        port INTEGER NOT NULL,
        status TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        root_password TEXT /* Encrypted<String> */,
        address TEXT,
        bridge_address TEXT,
        UNIQUE (node, port)
    )"#,
    r#"CREATE TABLE database_connections (
        id INTEGER PRIMARY KEY,
        slug TEXT NOT NULL UNIQUE,
        driver TEXT NOT NULL,
        server_id INTEGER NOT NULL REFERENCES database_servers (id) ON DELETE CASCADE,
        owner_instance_id INTEGER,
        database TEXT NOT NULL,
        locale TEXT,
        username TEXT NOT NULL,
        password TEXT /* Encrypted<String> */ NOT NULL,
        status TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        acl_rules TEXT,
        test_database TEXT,
        test_processes INTEGER
    )"#,
    r#"CREATE UNIQUE INDEX database_connections_sql_database ON database_connections (server_id, database) WHERE driver <> 'redis'"#,
    r#"CREATE UNIQUE INDEX database_connections_redis_username ON database_connections (server_id, username) WHERE driver = 'redis'"#,
    r#"CREATE TABLE database_users (
        connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
        username TEXT NOT NULL,
        password TEXT /* Encrypted<String> */ NOT NULL,
        read_only INTEGER NOT NULL,
        replication INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        PRIMARY KEY (connection_id, username)
    )"#,
    r#"CREATE TABLE database_connection_targets (
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        prefix TEXT NOT NULL,
        database_connection_id INTEGER NOT NULL REFERENCES database_connections (id),
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        PRIMARY KEY (instance_id, prefix)
    )"#,
    r#"CREATE INDEX database_connection_targets_connection ON database_connection_targets (database_connection_id)"#,
    r#"CREATE TRIGGER database_servers_insert_removing_node BEFORE INSERT ON database_servers
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END"#,
    r#"CREATE TRIGGER database_servers_update_removing_node BEFORE UPDATE OF node ON database_servers
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END"#,
    r#"CREATE TABLE database_test_leases (
        id INTEGER PRIMARY KEY,
        connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
        slot INTEGER NOT NULL,
        database_name TEXT NOT NULL,
        instance_id INTEGER REFERENCES instances (id) ON DELETE SET NULL,
        holder TEXT NOT NULL,
        leased_at TEXT NOT NULL,
        expires_at TEXT NOT NULL,
        UNIQUE (connection_id, slot)
    )"#,
    r#"CREATE INDEX database_test_leases_instance ON database_test_leases (instance_id)"#,
    r#"CREATE INDEX database_test_leases_expires ON database_test_leases (expires_at)"#,
    r#"CREATE UNIQUE INDEX processes_instance_name ON processes (instance_id, name) WHERE instance_id IS NOT NULL AND NOT (status = 'creating' AND project_copy = 1)"#,
];

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let recorded = tx
        .query("SELECT 1 FROM migrations WHERE migration = ?1")
        .bind(NAME)
        .scalar::<i64>()
        .await?
        .is_some();
    if !recorded && !adopt(tx).await? {
        for statement in SCHEMA.iter().chain(ADDED) {
            tx.query(*statement).statement().await?;
        }
        tx.query("INSERT INTO websocket_registry VALUES (1, lower(hex(randomblob(16))), 1)")
            .statement()
            .await?;
    }
    ensure_node_access(tx).await?;
    ensure_conn_held_sessions(tx).await?;
    ensure_operation_error_code(tx).await?;
    ensure_tool_confirmed_intent(tx).await?;
    ensure_development_mail(tx).await?;
    ensure_release_records(tx).await?;
    tx.query(
        "CREATE TABLE IF NOT EXISTS deployment_rollback_blocks (
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            sha TEXT NOT NULL,
            PRIMARY KEY (instance_id, sha)
        )",
    )
    .statement()
    .await?;
    tx.query(
        "INSERT OR IGNORE INTO deployment_rollback_blocks (instance_id, sha)
         SELECT instance_id, from_commit FROM deployments
         WHERE kind = 'rollback' AND from_commit IS NOT NULL AND from_commit IS NOT target_commit",
    )
    .statement()
    .await?;
    ensure_clusters(tx).await?;
    ensure_service_schema(tx).await?;
    ensure_vpn(tx).await?;
    if tx
        .query("SELECT 1 FROM pragma_table_info('instances') WHERE name = 'never_sleep'")
        .scalar::<i64>()
        .await?
        .is_none()
    {
        tx.query(
            "ALTER TABLE instances ADD COLUMN never_sleep INTEGER CHECK (never_sleep IN (0, 1))",
        )
        .statement()
        .await?;
    }
    ensure_audit_scrub(tx).await
}

/// Adds the Project policy and the managed Mailpit Routes to the recorded schema.
async fn ensure_development_mail(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let columns = [
        (
            "SELECT 1 FROM pragma_table_info('projects') WHERE name = 'mail'",
            "ALTER TABLE projects ADD COLUMN mail TEXT NOT NULL DEFAULT 'mailpit' CHECK (mail IN ('mailpit', 'project'))",
        ),
        (
            "SELECT 1 FROM pragma_table_info('routes') WHERE name = 'mailpit'",
            "ALTER TABLE routes ADD COLUMN mailpit INTEGER NOT NULL DEFAULT 0 CHECK (mailpit IN (0, 1))",
        ),
        // Of the managed Mailpit Routes, the one `mail-dev` owns. The others are nodes' own from before it.
        (
            "SELECT 1 FROM pragma_table_info('routes') WHERE name = 'fleet_mailpit'",
            "ALTER TABLE routes ADD COLUMN fleet_mailpit INTEGER NOT NULL DEFAULT 0 CHECK (fleet_mailpit IN (0, 1))",
        ),
    ];
    for (check, add) in columns {
        if tx.query(check).scalar::<i64>().await?.is_none() {
            tx.query(add).statement().await?;
        }
    }
    // A `mail-dev` holder that is `app-dev` too serves its own Mailpit's Route beside the fleet's until it switched.
    tx.query("DROP INDEX IF EXISTS routes_mailpit_node")
        .statement()
        .await?;
    Ok(())
}

const SCHEDULES: &str = r#"CREATE TABLE schedules (
        id TEXT PRIMARY KEY,
        instance_id INTEGER REFERENCES instances (id) ON DELETE CASCADE,
        node TEXT REFERENCES nodes (name),
        working_directory TEXT,
        user TEXT,
        project_schedule_id TEXT REFERENCES project_schedules (id) ON DELETE SET NULL,
        name TEXT NOT NULL,
        calendar TEXT NOT NULL,
        command TEXT /* Encrypted<String> */ NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        desired_timer_state TEXT NOT NULL,
        status TEXT NOT NULL,
        failed_step TEXT,
        error_code TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        last_run_at TEXT,
        last_run_status TEXT,
        last_run_exit_code INTEGER,
        timer_state TEXT,
        CHECK ((instance_id IS NOT NULL AND node IS NULL AND working_directory IS NULL AND user IS NULL)
            OR (instance_id IS NULL AND node IS NOT NULL AND project_schedule_id IS NULL
                AND working_directory IS NOT NULL AND user IS NOT NULL)),
        UNIQUE (instance_id, name),
        UNIQUE (node, name)
    )"#;

async fn ensure_service_schema(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for (table, column, alter) in [
        (
            "database_servers",
            "lan_address",
            "ALTER TABLE database_servers ADD COLUMN lan_address TEXT",
        ),
        (
            "database_connection_targets",
            "network",
            "ALTER TABLE database_connection_targets ADD COLUMN network TEXT NOT NULL DEFAULT 'wireguard' CHECK (network IN ('wireguard', 'lan'))",
        ),
    ] {
        if tx
            .query("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")
            .bind(table)
            .bind(column)
            .scalar::<i64>()
            .await?
            .is_none()
        {
            tx.query(alter).statement().await?;
        }
    }
    if tx
        .query("SELECT 1 FROM pragma_table_info('schedules') WHERE name = 'node'")
        .scalar::<i64>()
        .await?
        .is_none()
    {
        tx.query("ALTER TABLE schedules RENAME TO schedules_before_node_scope")
            .statement()
            .await?;
        tx.query(SCHEDULES).statement().await?;
        tx.query("INSERT INTO schedules (id, instance_id, project_schedule_id, name, calendar, command,
                timeout_seconds, desired_timer_state, status, failed_step, error_code, created_at, updated_at,
                last_run_at, last_run_status, last_run_exit_code, timer_state)
            SELECT id, instance_id, project_schedule_id, name, calendar, command,
                timeout_seconds, desired_timer_state, status, failed_step, error_code, created_at, updated_at,
                last_run_at, last_run_status, last_run_exit_code, timer_state FROM schedules_before_node_scope")
            .statement().await?;
        tx.query("DROP TABLE schedules_before_node_scope")
            .statement()
            .await?;
    }
    tx.query(
        "CREATE TRIGGER IF NOT EXISTS schedules_insert_removing_node BEFORE INSERT ON schedules
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE TABLE IF NOT EXISTS instance_node_service_targets (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        process_id INTEGER NOT NULL REFERENCES processes (id),
        node TEXT NOT NULL REFERENCES nodes (name),
        address TEXT NOT NULL,
        port INTEGER NOT NULL CHECK (port BETWEEN 1 AND 65535),
        host_env_key TEXT NOT NULL,
        port_env_key TEXT NOT NULL,
        CHECK (host_env_key <> port_env_key),
        UNIQUE (instance_id, host_env_key, port_env_key)
    )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE INDEX IF NOT EXISTS instance_node_service_targets_process
        ON instance_node_service_targets (process_id)",
    )
    .statement()
    .await?;
    Ok(())
}

/// As a database from before `2026_12_26_120000_hub_release_names` holds it.
pub const GATEWAY_RELEASE_AUTOMATION: &str =
    "CREATE TABLE IF NOT EXISTS gateway_release_automation (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
        revision INTEGER NOT NULL DEFAULT 0,
        pause TEXT,
        last_tick TEXT,
        branch_head TEXT
    )";

/// Adds Cluster records to both new Gateways and databases with the schema already recorded.
async fn ensure_clusters(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let has_lan_ip = tx
        .query("SELECT 1 FROM pragma_table_info('nodes') WHERE name = 'lan_ip'")
        .scalar::<i64>()
        .await?
        .is_some();
    if !has_lan_ip {
        tx.query("ALTER TABLE nodes ADD COLUMN lan_ip TEXT")
            .statement()
            .await?;
    }
    for statement in [
        "CREATE TABLE IF NOT EXISTS clusters (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            name TEXT NOT NULL UNIQUE,
            tld TEXT UNIQUE,
            state TEXT NOT NULL DEFAULT 'inactive' CHECK (state IN ('inactive', 'active')),
            router TEXT REFERENCES nodes (name),
            router_status TEXT,
            retiring_router TEXT REFERENCES nodes (name),
            old_orbit_upstream TEXT CHECK (old_orbit_upstream IS NULL OR tld IS NOT NULL),
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
        "CREATE TABLE IF NOT EXISTS cluster_nodes (
            node TEXT NOT NULL PRIMARY KEY REFERENCES nodes (name),
            cluster_id INTEGER NOT NULL REFERENCES clusters (id),
            created_at TEXT NOT NULL
        )",
        "CREATE INDEX IF NOT EXISTS cluster_nodes_cluster ON cluster_nodes (cluster_id, node)",
        "CREATE TABLE IF NOT EXISTS cluster_idempotency_keys (
            caller TEXT NOT NULL,
            scope TEXT NOT NULL,
            key TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            response TEXT NOT NULL,
            PRIMARY KEY (caller, scope, key)
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    ensure_cluster_routing_mode(tx).await
}

/// The explicit Cluster routing mode (`2026_12_18_120000_cluster_routing_mode`), also for a database whose Cluster
/// records this schema just created. Existing Clusters read as `router`.
pub(crate) async fn ensure_cluster_routing_mode(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let has_clusters = tx
        .query("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'clusters'")
        .scalar::<i64>()
        .await?
        .is_some();
    if !has_clusters {
        return Ok(());
    }
    let has_mode = tx
        .query("SELECT 1 FROM pragma_table_info('clusters') WHERE name = 'routing_mode'")
        .scalar::<i64>()
        .await?
        .is_some();
    if !has_mode {
        tx.query(
            "ALTER TABLE clusters ADD COLUMN routing_mode TEXT NOT NULL DEFAULT 'router'
                CHECK (routing_mode IN ('router', 'direct'))",
        )
        .statement()
        .await?;
    }
    tx.query(
        "CREATE TABLE IF NOT EXISTS vpn_cluster_direct_answers (
            cluster_id  INTEGER PRIMARY KEY REFERENCES clusters (id) ON DELETE CASCADE,
            names       TEXT NOT NULL,
            lan_members TEXT NOT NULL,
            updated_at  TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    Ok(())
}

/// Adds VPN records to new and already-migrated databases.
async fn ensure_vpn(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    for statement in [
        // The hub: its address with the VPN prefix (`10.44.0.1/24`), port, public endpoint (null: the hub node's host
        // with the port), the VPN domain, and the vpn node. The hub's public key is that node's `wireguard_public_key`.
        "CREATE TABLE IF NOT EXISTS vpn (
            id               INTEGER PRIMARY KEY CHECK (id = 1),
            address          TEXT NOT NULL,
            listen_port      INTEGER NOT NULL CHECK (listen_port BETWEEN 1 AND 65535),
            endpoint         TEXT,
            domain           TEXT NOT NULL,
            hub_node         TEXT,
            imported_domains TEXT NOT NULL DEFAULT '[]',
            zone_digest      TEXT,
            applied_input    TEXT,
            peer_policy      TEXT,
            converged_at     TEXT,
            updated_at       TEXT NOT NULL
        )",
        // A peer whose node has yet to register with this Gateway.
        "CREATE TABLE IF NOT EXISTS vpn_peers (
            name       TEXT PRIMARY KEY,
            address    TEXT NOT NULL UNIQUE,
            public_key TEXT NOT NULL UNIQUE,
            created_at TEXT NOT NULL
        )",
        // Imported private DNS answers: `record` (exact name) or `suffix` (a TLD and everything below it). `requester`
        // is empty for every requester, or the node or peer name an override answers.
        "CREATE TABLE IF NOT EXISTS private_dns_records (
            id        INTEGER PRIMARY KEY,
            kind      TEXT NOT NULL CHECK (kind IN ('record', 'suffix')),
            name      TEXT NOT NULL,
            address   TEXT NOT NULL,
            requester TEXT NOT NULL DEFAULT '',
            UNIQUE (kind, name, requester)
        )",
        // A Cluster's names answered by its Router: the TLD (a suffix), Route domains outside it, the Router's
        // WireGuard address for everyone, and its LAN address for the listed members.
        "CREATE TABLE IF NOT EXISTS vpn_cluster_answers (
            cluster_id     INTEGER PRIMARY KEY REFERENCES clusters (id) ON DELETE CASCADE,
            tld            TEXT,
            names          TEXT NOT NULL,
            router_address TEXT NOT NULL,
            router_lan     TEXT,
            lan_members    TEXT NOT NULL,
            updated_at     TEXT NOT NULL
        )",
    ] {
        tx.query(statement).statement().await?;
    }
    ensure_dns_applied(tx).await
}

/// What the `dns` holder last applied through `dns.converge` (`vpn.dns_applied`), kept apart from the hub's
/// `applied_input`. Idempotent, so a `vpn` table this schema creates later gets it too.
pub(crate) async fn ensure_dns_applied(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let has_vpn = tx
        .query("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'vpn'")
        .scalar::<i64>()
        .await?
        .is_some();
    let has_column = tx
        .query("SELECT 1 FROM pragma_table_info('vpn') WHERE name = 'dns_applied'")
        .scalar::<i64>()
        .await?
        .is_some();
    if has_vpn && !has_column {
        tx.query("ALTER TABLE vpn ADD COLUMN dns_applied TEXT")
            .statement()
            .await?;
    }
    Ok(())
}

/// Keeps the last confirmed Tool intent on new and already-migrated databases.
async fn ensure_tool_confirmed_intent(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let present = tx
        .query("SELECT 1 FROM pragma_table_info('tools') WHERE name = 'confirmed_intent'")
        .scalar::<i64>()
        .await?
        .is_some();
    if !present {
        tx.query("ALTER TABLE tools ADD COLUMN confirmed_intent TEXT")
            .statement()
            .await?;
    }
    Ok(())
}

/// Adds the failure code to an existing Operation record without interpreting its diagnostic text.
async fn ensure_operation_error_code(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let installed = tx
        .query("SELECT 1 FROM pragma_table_info('operations') WHERE name = 'error_code'")
        .scalar::<i64>()
        .await?
        .is_some();
    if installed {
        return Ok(());
    }
    tx.query("ALTER TABLE operations ADD COLUMN error_code TEXT")
        .statement()
        .await?;
    tx.query("UPDATE operations SET error_code = ?1 WHERE status = 'failed'")
        .bind(orbit_proto::ACTION_FAILED)
        .statement()
        .await?;
    Ok(())
}

/// The release records of a database at its start. `2026_12_26_120000_hub_release_names` names them after the Hub; from
/// then on nothing makes them under their former names again.
async fn ensure_release_records(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    if crate::db::hub_names::has_table(tx, "hub_releases").await? {
        crate::db::hub_names::take_back(tx).await
    } else {
        ensure_gateway_release_records(tx).await
    }
}

/// Adds the release journal and automation, under their former names, to databases that do not have them yet.
pub(crate) async fn ensure_gateway_release_records(
    tx: &mut Transaction<'_>,
) -> laravel::Result<()> {
    tx.query(
        "CREATE TABLE IF NOT EXISTS gateway_releases (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            operation_id TEXT NOT NULL UNIQUE REFERENCES operations (id),
            sha TEXT NOT NULL CHECK (length(sha) = 40 AND sha NOT GLOB '*[^0-9a-f]*'),
            trigger TEXT NOT NULL CHECK (trigger IN ('deploy', 'rollback')),
            previous TEXT NOT NULL CHECK (length(previous) = 40 AND previous NOT GLOB '*[^0-9a-f]*'),
            restore_from TEXT,
            outcome TEXT NOT NULL DEFAULT 'queued'
                CHECK (outcome IN ('queued', 'running', 'verified', 'switched_back', 'failed')),
            snapshot TEXT,
            error_code TEXT,
            message TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    tx.query(
        "CREATE UNIQUE INDEX IF NOT EXISTS gateway_release_active ON gateway_releases (1)
         WHERE outcome IN ('queued', 'running')",
    )
    .statement()
    .await?;
    tx.query(GATEWAY_RELEASE_AUTOMATION).statement().await?;
    tx.query("INSERT OR IGNORE INTO gateway_release_automation (id) VALUES (1)")
        .statement()
        .await?;
    Ok(())
}

/// Installs the consumer foreign key in the collapsed schema, including databases that already recorded it.
async fn ensure_conn_held_sessions(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let installed = tx
        .query("SELECT 1 FROM pragma_foreign_key_list('conn_held_sessions') WHERE \"from\" = 'consumer'")
        .scalar::<i64>()
        .await?
        .is_some();
    if installed {
        return Ok(());
    }

    let previous = tx
        .query("SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'conn_held_sessions'")
        .scalar::<i64>()
        .await?
        .is_some();
    tx.query(
        "CREATE TABLE conn_held_sessions_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            consumer TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            subject TEXT NOT NULL UNIQUE,
            status TEXT NOT NULL,
            session_id TEXT,
            token TEXT /* Encrypted<String> */,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        )",
    )
    .statement()
    .await?;
    if previous {
        for statement in [
            "INSERT INTO conn_held_sessions_new
             SELECT s.* FROM conn_held_sessions s JOIN nodes n ON n.name = s.consumer
             WHERE n.created_at <= s.created_at",
            "DROP TABLE conn_held_sessions",
        ] {
            tx.query(statement).statement().await?;
        }
    }
    for statement in [
        "ALTER TABLE conn_held_sessions_new RENAME TO conn_held_sessions",
        "CREATE UNIQUE INDEX conn_held_sessions_open ON conn_held_sessions (instance_id, consumer)
         WHERE status IN ('issuing', 'held')",
        "CREATE INDEX conn_held_sessions_consumer ON conn_held_sessions (consumer)",
    ] {
        tx.query(statement).statement().await?;
    }
    Ok(())
}

/// Already-adopted databases also contain rows written before input rules were enforced.
async fn ensure_audit_scrub(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    use crate::api::audit;
    use serde_json::Value;

    if tx
        .query("PRAGMA user_version")
        .scalar::<i64>()
        .await?
        .unwrap_or_default()
        >= 1
    {
        return Ok(());
    }

    // Work in bounded pages. The scrub and its version marker commit together before serving.
    let mut after = i64::MIN;
    loop {
        let rows = tx
            .query(
                "SELECT id, command, method, path, properties, message
             FROM activities WHERE id > ?1 ORDER BY id LIMIT 256",
            )
            .bind(after)
            .select()
            .await?;
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let id: i64 = row.try_get(0)?;
            let command: String = row.try_get(1)?;
            let method: String = row.try_get(2)?;
            let path: String = row.try_get(3)?;
            let raw: String = row.try_get(4)?;
            let message: Option<String> = row.try_get(5)?;
            let old = serde_json::from_str::<Value>(&raw).unwrap_or_default();
            // The old MCP recorder put read filters under input and omitted query.
            let (query, input) = if old["transport"] == "mcp" && method == "GET" {
                (&old["input"], &Value::Null)
            } else {
                (&old["query"], &old["input"])
            };
            let properties = audit::properties(&command, &method, &path, query, input);
            let safe_message = audit::error_message(&command, &method, message.as_deref());
            tx.query("UPDATE activities SET properties = ?2, message = ?3 WHERE id = ?1")
                .bind(id)
                .bind(properties.to_string())
                .bind(safe_message)
                .statement()
                .await?;
            after = id;
        }
    }
    tx.query("PRAGMA user_version = 1").statement().await?;
    Ok(())
}

async fn ensure_node_access(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    // All access schema changes and the backfill commit together. This column marks completion.
    let installed = tx
        .query("SELECT 1 FROM pragma_table_info('nodes') WHERE name = 'wireguard_ip'")
        .scalar::<i64>()
        .await?
        .is_some();
    let network = crate::access::WireGuardNetwork::configured();
    if installed {
        let rows = tx
            .query("SELECT name, wireguard_ip FROM nodes WHERE wireguard_ip IS NOT NULL")
            .select()
            .await?;
        for row in rows {
            let name: String = row.try_get(0)?;
            let address: String = row.try_get(1)?;
            if network.address(&address).is_none() {
                tx.query("UPDATE nodes SET wireguard_ip = NULL WHERE name = ?1")
                    .bind(&name)
                    .statement()
                    .await?;
            }
        }
        return Ok(());
    }
    for statement in [
        "ALTER TABLE nodes ADD COLUMN wireguard_ip TEXT",
        "ALTER TABLE nodes ADD COLUMN agent INTEGER NOT NULL DEFAULT 1",
        "CREATE UNIQUE INDEX nodes_wireguard_ip ON nodes (wireguard_ip)",
        "CREATE TABLE node_access (
            consumer TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            serving TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (consumer, serving)
        )",
        "CREATE INDEX node_access_serving ON node_access (serving)",
    ] {
        tx.query(statement).statement().await?;
    }
    // Existing nodes enrolled over WireGuard used the address as their SSH host.
    // A shared host or one outside the fleet's subnet cannot establish an identity.
    let rows = tx.query("SELECT host FROM nodes").select().await?;
    let mut hosts = BTreeMap::new();
    for row in rows {
        let host: String = row.try_get(0)?;
        if let Some(ip) = network.address(&host) {
            hosts
                .entry(ip)
                .and_modify(|host| *host = None)
                .or_insert(Some(host));
        }
    }
    for (ip, host) in hosts {
        if let Some(host) = host {
            tx.query("UPDATE nodes SET wireguard_ip = ?1 WHERE host = ?2")
                .bind(ip.to_string())
                .bind(&host)
                .statement()
                .await?;
        }
    }
    Ok(())
}

/// Takes a database the earlier chain built as this schema: answers whether it did. A fresh database has no `nodes`
/// table and is not adopted.
async fn adopt(tx: &mut Transaction<'_>) -> laravel::Result<bool> {
    let built: Option<i64> = tx
        .query("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'nodes'")
        .scalar()
        .await?;
    if built.unwrap_or(0) == 0 {
        return Ok(false);
    }
    let earlier = serde_json::to_string(EARLIER).map_err(|e| laravel::Error::msg(e.to_string()))?;
    let ran: Option<i64> = tx
        .query(
            "SELECT COUNT(*) FROM migrations WHERE migration IN (SELECT value FROM json_each(?1))",
        )
        .bind(&earlier)
        .scalar()
        .await?;
    let ran = usize::try_from(ran.unwrap_or(0)).unwrap_or(0);
    if ran != EARLIER.len() {
        return Err(laravel::Error::msg(format!(
            "the database ran {ran} of the {} earlier migrations; start the Gateway at 52fe21a once to finish them, \
             or start with a fresh database",
            EARLIER.len()
        )));
    }
    for statement in LEFT_OUT.iter().chain(ADDED) {
        tx.query(*statement).statement().await?;
    }
    tx.query("DELETE FROM migrations WHERE migration IN (SELECT value FROM json_each(?1))")
        .bind(&earlier)
        .statement()
        .await?;
    Ok(true)
}
