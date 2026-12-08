//! The Gateway's whole schema before v1: every table, index and trigger, and the one `websocket_registry` row.
//!
//! A database the earlier migration chain built already holds this schema. When every one of those migrations ran,
//! this migration takes the database as it is: it drops what the schema no longer has and forgets the earlier
//! migrations' records. A database that ran only some of them is refused, since its schema is incomplete.

use laravel::db::AnyTransaction;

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

/// What the schema left out after the earlier chain: a column only a one-time backfill read.
const LEFT_OUT: &[&str] = &[
    "ALTER TABLE nodes DROP COLUMN settings_backfilled",
];

/// Every table, index and trigger, in creation order.
const SCHEMA: &[&str] = &[
    r#"CREATE TABLE nodes (
        name TEXT PRIMARY KEY,
        host TEXT NOT NULL,
        version TEXT,
        last_seen TEXT,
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
        spec TEXT NOT NULL,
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
        value TEXT NOT NULL,
        PRIMARY KEY (instance_id, key)
    )"#,
    r#"CREATE INDEX instances_node ON instances (node)"#,
    r#"CREATE TABLE project_setup_steps (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        command TEXT NOT NULL,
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
        updated_at TEXT NOT NULL,
        published_vite TEXT,
        published_vite_known INTEGER NOT NULL DEFAULT 0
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
        secret TEXT NOT NULL,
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
        spec TEXT NOT NULL,
        desired_state TEXT NOT NULL,
        status TEXT NOT NULL,
        runtime_status TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        tool_id INTEGER REFERENCES tools (id) ON DELETE SET NULL,
        project_copy INTEGER NOT NULL DEFAULT 0,
        rendered_projection TEXT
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
        certificate TEXT NOT NULL,
        applied_at TEXT NOT NULL
    )"#,
    r#"CREATE TABLE apt_repositories (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        name TEXT NOT NULL,
        definition TEXT NOT NULL,
        auth TEXT,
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
        spec TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (project_id, name)
    )"#,
    r#"CREATE TABLE schedules (
        id TEXT PRIMARY KEY,
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        project_schedule_id TEXT REFERENCES project_schedules (id) ON DELETE SET NULL,
        name TEXT NOT NULL,
        calendar TEXT NOT NULL,
        command TEXT NOT NULL,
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
        UNIQUE (instance_id, name)
    )"#,
    r#"CREATE TABLE project_dev_deploy_steps (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        command TEXT NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        required INTEGER NOT NULL,
        inputs TEXT NOT NULL,
        PRIMARY KEY (project_id, name)
    )"#,
    r#"CREATE TABLE project_teardown_steps (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        command TEXT NOT NULL,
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
    r#"CREATE TABLE operation_secrets (
        operation TEXT PRIMARY KEY REFERENCES operations (id) ON DELETE CASCADE,
        payload TEXT NOT NULL
    )"#,
    r#"CREATE TABLE operation_plans (
        operation TEXT PRIMARY KEY REFERENCES operations (id) ON DELETE CASCADE,
        plan TEXT NOT NULL
    )"#,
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
    r#"CREATE TABLE record_events (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        type TEXT NOT NULL,
        record_id TEXT NOT NULL,
        snapshot TEXT,
        created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
    )"#,
    r#"CREATE TRIGGER record_node_deleted AFTER DELETE ON nodes BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('node.deleted', OLD.name, json_object('name', OLD.name));
    END"#,
    r#"CREATE TRIGGER record_instance_deleted AFTER DELETE ON instances BEGIN
        INSERT INTO record_events (type, record_id, snapshot) VALUES ('instance.deleted', CAST(OLD.id AS TEXT), json_object('id', OLD.id, 'name', OLD.name, 'project_id', OLD.project_id, 'node', OLD.node));
    END"#,
    r#"CREATE TRIGGER record_route_deleted AFTER DELETE ON routes BEGIN
        INSERT INTO record_events (type, record_id, snapshot) VALUES ('route.deleted', CAST(OLD.id AS TEXT), json_object('id', OLD.id, 'domain', OLD.domain, 'node', OLD.node));
    END"#,
    r#"CREATE TRIGGER record_process_deleted AFTER DELETE ON processes BEGIN
        INSERT INTO record_events (type, record_id, snapshot) VALUES ('process.deleted', CAST(OLD.id AS TEXT), json_object('id', OLD.id, 'name', OLD.name, 'node', OLD.node, 'instance_id', OLD.instance_id));
    END"#,
    r#"CREATE TABLE caddy_adoptions (
        node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
        status TEXT NOT NULL,
        unit TEXT NOT NULL,
        caddyfile TEXT NOT NULL,
        sha256 TEXT NOT NULL,
        backup TEXT,
        storage TEXT NOT NULL,
        https_port INTEGER NOT NULL,
        preamble TEXT NOT NULL,
        sites TEXT NOT NULL,
        certificates TEXT NOT NULL,
        error_code TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )"#,
    r#"CREATE TABLE caddy_backups (
        id INTEGER PRIMARY KEY,
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        backup TEXT NOT NULL,
        path TEXT NOT NULL,
        caddyfile TEXT NOT NULL,
        sha256 TEXT NOT NULL,
        created_at TEXT NOT NULL,
        restored_at TEXT,
        UNIQUE (node, backup)
    )"#,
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
    r#"CREATE TABLE conn_held_sessions (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        consumer TEXT NOT NULL,
        subject TEXT NOT NULL UNIQUE,
        status TEXT NOT NULL,
        session_id TEXT,
        token TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    )"#,
    r#"CREATE UNIQUE INDEX conn_held_sessions_open ON conn_held_sessions (instance_id, consumer) WHERE status IN ('issuing', 'held')"#,
    r#"CREATE INDEX conn_held_sessions_consumer ON conn_held_sessions (consumer)"#,
    r#"CREATE TABLE github_app (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        app_id INTEGER NOT NULL CHECK (app_id > 0),
        slug TEXT NOT NULL,
        name TEXT NOT NULL,
        owner TEXT NOT NULL,
        owner_type TEXT NOT NULL CHECK (owner_type IN ('user', 'organization')),
        url TEXT NOT NULL,
        private_key TEXT NOT NULL,
        webhook_secret TEXT,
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
        command TEXT NOT NULL,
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
    r#"CREATE TRIGGER record_node_created AFTER INSERT ON nodes BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('node.created', NEW.name, json_object(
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
        ));
    END"#,
    r#"CREATE TRIGGER record_node_updated AFTER UPDATE ON nodes
        WHEN NEW.name IS NOT OLD.name OR NEW.host IS NOT OLD.host OR NEW.version IS NOT OLD.version
        OR NEW.nats_key IS NOT OLD.nats_key OR NEW.seal_key IS NOT OLD.seal_key
        OR NEW.platform IS NOT OLD.platform OR NEW.wireguard_public_key IS NOT OLD.wireguard_public_key
        BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('node.updated', NEW.name, json_object(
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
        ));
    END"#,
    r#"CREATE TRIGGER record_node_role_added AFTER INSERT ON node_roles BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        SELECT 'node.updated', n.name, json_object(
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
        )
        FROM nodes n WHERE n.name = NEW.node;
    END"#,
    r#"CREATE TRIGGER record_node_role_changed AFTER UPDATE ON node_roles
        WHEN NEW.status IS NOT OLD.status OR NEW.role IS NOT OLD.role
        BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        SELECT 'node.updated', n.name, json_object(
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
        )
        FROM nodes n WHERE n.name = NEW.node;
    END"#,
    r#"CREATE TRIGGER record_node_role_removed AFTER DELETE ON node_roles BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        SELECT 'node.updated', n.name, json_object(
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
        )
        FROM nodes n WHERE n.name = OLD.node;
    END"#,
    r#"CREATE TRIGGER record_instance_created AFTER INSERT ON instances BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('instance.created', CAST(NEW.id AS TEXT), json_object(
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
        ));
    END"#,
    r#"CREATE TRIGGER record_instance_updated AFTER UPDATE ON instances
        WHEN NEW.project_id IS NOT OLD.project_id OR NEW.node IS NOT OLD.node OR NEW.name IS NOT OLD.name
        OR NEW.status IS NOT OLD.status OR NEW.branch IS NOT OLD.branch OR NEW.domain IS NOT OLD.domain
        OR NEW.container IS NOT OLD.container OR NEW.kind IS NOT OLD.kind OR NEW.power IS NOT OLD.power
        OR NEW.starting_commit IS NOT OLD.starting_commit OR NEW.updated_at IS NOT OLD.updated_at
        BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('instance.updated', CAST(NEW.id AS TEXT), json_object(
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
        ));
    END"#,
    r#"CREATE TRIGGER record_route_created AFTER INSERT ON routes BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('route.created', CAST(NEW.id AS TEXT), json_object(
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
        ));
    END"#,
    r#"CREATE TRIGGER record_route_updated AFTER UPDATE ON routes
        WHEN NEW.domain IS NOT OLD.domain OR NEW.publication IS NOT OLD.publication OR NEW.node IS NOT OLD.node
        OR NEW.instance_id IS NOT OLD.instance_id OR NEW.upstream IS NOT OLD.upstream
        OR NEW.web_root IS NOT OLD.web_root OR NEW.status IS NOT OLD.status
        OR NEW.updated_at IS NOT OLD.updated_at
        BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('route.updated', CAST(NEW.id AS TEXT), json_object(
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
        ));
    END"#,
    r#"CREATE TRIGGER record_process_created AFTER INSERT ON processes BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('process.created', CAST(NEW.id AS TEXT), json_object(
        'id', NEW.id,
        'node', NEW.node,
        'instance_id', NEW.instance_id,
        'name', NEW.name,
        'runtime', NEW.runtime,
        'desired_state', NEW.desired_state,
        'status', NEW.status,
        'runtime_status', NEW.runtime_status,
        'updated_at', NEW.updated_at
        ));
    END"#,
    r#"CREATE TRIGGER record_process_updated AFTER UPDATE ON processes
        WHEN NEW.node IS NOT OLD.node OR NEW.instance_id IS NOT OLD.instance_id OR NEW.name IS NOT OLD.name
        OR NEW.runtime IS NOT OLD.runtime OR NEW.desired_state IS NOT OLD.desired_state
        OR NEW.status IS NOT OLD.status OR NEW.runtime_status IS NOT OLD.runtime_status
        OR NEW.updated_at IS NOT OLD.updated_at
        BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('process.updated', CAST(NEW.id AS TEXT), json_object(
        'id', NEW.id,
        'node', NEW.node,
        'instance_id', NEW.instance_id,
        'name', NEW.name,
        'runtime', NEW.runtime,
        'desired_state', NEW.desired_state,
        'status', NEW.status,
        'runtime_status', NEW.runtime_status,
        'updated_at', NEW.updated_at
        ));
    END"#,
    r#"CREATE TRIGGER record_operation_created AFTER INSERT ON operations BEGIN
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
    END"#,
    r#"CREATE TRIGGER record_operation_updated AFTER UPDATE ON operations
        WHEN NEW.status IS NOT OLD.status OR NEW.error IS NOT OLD.error OR NEW.finished_at IS NOT OLD.finished_at
        BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('operation.updated', NEW.id, json_object(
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
        ));
    END"#,
    r#"CREATE TRIGGER record_operation_progress_added AFTER INSERT ON operation_progress BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        SELECT 'operation.updated', o.id, json_object(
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
        )
        FROM operations o WHERE o.id = NEW.operation_id;
    END"#,
    r#"CREATE TRIGGER record_operation_progress_changed AFTER UPDATE ON operation_progress
        WHEN NEW.state IS NOT OLD.state OR NEW.seconds IS NOT OLD.seconds
        BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        SELECT 'operation.updated', o.id, json_object(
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
        )
        FROM operations o WHERE o.id = NEW.operation_id;
    END"#,
    r#"CREATE TRIGGER record_activity_created AFTER INSERT ON activities
        WHEN (NEW.status <> 'succeeded' OR NEW.method NOT IN ('GET', 'HEAD'))
        AND NEW.command NOT GLOB 'activity:*'
        BEGIN
        INSERT INTO record_events (type, record_id, snapshot)
        VALUES ('activity.created', CAST(NEW.id AS TEXT), json_object(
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
        ));
    END"#,
    r#"CREATE TABLE operation_idempotency_keys (
        caller TEXT NOT NULL,
        scope TEXT NOT NULL,
        key TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        secret_verifier TEXT,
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
        root_password TEXT,
        address TEXT,
        bridge_address TEXT,
        default_open INTEGER NOT NULL DEFAULT 0,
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
        password TEXT NOT NULL,
        status TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        create_attempt TEXT,
        acl_rules TEXT,
        test_database TEXT,
        test_processes INTEGER,
        owner_adopted INTEGER NOT NULL DEFAULT 0
    )"#,
    r#"CREATE UNIQUE INDEX database_connections_sql_database ON database_connections (server_id, database) WHERE driver <> 'redis'"#,
    r#"CREATE UNIQUE INDEX database_connections_redis_username ON database_connections (server_id, username) WHERE driver = 'redis'"#,
    r#"CREATE TABLE database_users (
        connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
        username TEXT NOT NULL,
        password TEXT NOT NULL,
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

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    if adopt(tx).await? {
        return Ok(());
    }
    for statement in SCHEMA {
        tx.query(*statement).statement().await?;
    }
    tx.query("INSERT INTO websocket_registry VALUES (1, lower(hex(randomblob(16))), 1)")
        .statement()
        .await?;
    Ok(())
}

/// Takes a database the earlier chain built as this schema: answers whether it did. A fresh database has no `nodes`
/// table and is not adopted.
async fn adopt(tx: &mut AnyTransaction<'_>) -> laravel::Result<bool> {
    let built: Option<i64> = tx
        .query("SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'nodes'")
        .scalar()
        .await?;
    if built.unwrap_or(0) == 0 {
        return Ok(false);
    }
    let earlier = serde_json::to_string(EARLIER).map_err(|e| laravel::Error::msg(e.to_string()))?;
    let ran: Option<i64> = tx
        .query("SELECT COUNT(*) FROM migrations WHERE migration IN (SELECT value FROM json_each(?1))")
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
    for statement in LEFT_OUT {
        tx.query(*statement).statement().await?;
    }
    tx.query("DELETE FROM migrations WHERE migration IN (SELECT value FROM json_each(?1))")
        .bind(&earlier)
        .statement()
        .await?;
    Ok(true)
}
