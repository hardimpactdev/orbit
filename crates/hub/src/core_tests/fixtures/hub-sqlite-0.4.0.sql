-- The Hub's database as a test build on laravel-rust 0.4.0 wrote it, dumped as SQL. The rows are synthetic, encrypted
-- under the test key in core_laravel_upgrade.rs. Do not regenerate it with a later version: the tests prove that data
-- from 0.4.0 stays readable.
PRAGMA foreign_keys=OFF;
BEGIN TRANSACTION;
CREATE TABLE activities (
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
    );
CREATE TABLE ai_router_guarded_instances (instance_id INTEGER PRIMARY KEY);
CREATE TABLE ai_router_instance_credentials (
            instance_id       INTEGER PRIMARY KEY,
            credential        TEXT /* Encrypted<String> */,
            credential_sha256 TEXT UNIQUE,
            guarded           INTEGER NOT NULL DEFAULT 0 CHECK (guarded IN (0, 1)),
            issued_at         TEXT,
            revoked_at        TEXT,
            updated_at        TEXT NOT NULL,
            CHECK ((credential IS NULL) = (credential_sha256 IS NULL)),
            CHECK (revoked_at IS NULL OR credential IS NULL)
        );
INSERT INTO "ai_router_instance_credentials" VALUES(1,'eyJpdiI6IkYyTnlha2RucnJhRVVRK3BVUVRMeUE9PSIsInZhbHVlIjoiL0FteXAyVDJhbjNudmtEZjdYbE9XYlBzcFVzeU9FVlprbWFDT2NBWkxhME1YanVpSmN5clZsdlp5ODFCbFdTNjZMVTVyUEJjT2FmOURTYUFFR2xxaFE9PSIsIm1hYyI6ImQ0Y2UxZWZmOGZhNWI2MGY1MjEwMTE1NmFjZDM5NDk3ZDVlYTFkYTQ5ZGZmNTY2YTU4MThhZDljZTM5MDJjY2YiLCJ0YWciOiIifQ==','synthetic-digest',1,NULL,NULL,'t');
CREATE TABLE ai_router_setups (
            id             INTEGER PRIMARY KEY CHECK (id = 1),
            router_url     TEXT NOT NULL,
            management_key TEXT NOT NULL /* Encrypted<String> */,
            client_key     TEXT /* Encrypted<String> */,
            created_at     TEXT NOT NULL,
            updated_at     TEXT NOT NULL
        );
INSERT INTO "ai_router_setups" VALUES(1,'https://router.example.test','eyJpdiI6IkQyWVNDVnJuNFNlelRkY1ZGbmgrMXc9PSIsInZhbHVlIjoiL0hMWHRQTjJsNTUvNVZYdGNRZ1puKzFTdWwwUWpobm5kbjZzeFdvaGdTQzZ6RXRqL2thTmxqcmR6OUFuY0FJNSIsIm1hYyI6IjBiMmNiMzgzZTQyOTUyNGQ3MWRkNDc3ZTQzMzVkMWVhYjJhZjhjMzJmZGZjMWM4N2I3NWY5ZGFkYmRkYzM1OWYiLCJ0YWciOiIifQ==','eyJpdiI6IkJtZTd2aXREWDd1czRQcGRMaU9jSHc9PSIsInZhbHVlIjoibUJjM0FEQlA2T2lackF1MTU0Mzg2WlF5Z3RGaU5RUkw0RTFDQ3JRQjIxckJ0SnVCSkI4ZitLeFovMlZsRFUybiIsIm1hYyI6IjUzMzBhZTQ1MGRiY2I5NTIzY2FhYjYxMzE5ZDdiYjI3NDRjZjE0YWUxOTAyZmViYmMzNjhiYTU2Nzg2OGM1ZWUiLCJ0YWciOiIifQ==','t','t');
CREATE TABLE analytics_credentials (
            id       INTEGER PRIMARY KEY CHECK (id = 1),
            api_key  TEXT NOT NULL /* Encrypted<String> */
        );
INSERT INTO "analytics_credentials" VALUES(1,'eyJpdiI6IkFzVERrRC9acG9ZQTRXMGxHNlJkNXc9PSIsInZhbHVlIjoieXErbUlJNkxjOFFSeDUzL0d5eGhrS1hzeVA1U1lNUmZYOVBRcUM1RitnTTJ2b2Z6aEZRbWdNSnZoenZkbWJ2UyIsIm1hYyI6IjA5YTdhNWE1OWE5ODdkYmIzYzBiMDAzMzkyN2JhODc3YjZjMTI3ZDAxODZmNGI3ODJhMWJlODI2MmVkOTllNzgiLCJ0YWciOiIifQ==');
CREATE TABLE analytics_runtime (
            node                 TEXT PRIMARY KEY NOT NULL,
            version              TEXT NOT NULL,
            image                TEXT NOT NULL,
            secret_key_base      TEXT NOT NULL /* Encrypted<String> */,
            postgres_password    TEXT NOT NULL /* Encrypted<String> */,
            clickhouse_password  TEXT NOT NULL /* Encrypted<String> */
        );
INSERT INTO "analytics_runtime" VALUES('services','3.2.1','fixture-image','eyJpdiI6IktXUlMzYVd0UldaQWNUZ3RIaVEwcFE9PSIsInZhbHVlIjoieUVLYnVWczBRbERRTmVPaTdkS1VqSW11SHo5dFBMUndhcHNqQmdZczd1aGNwSFljNVlIeFVsc1dSWTlTZ3AxaCIsIm1hYyI6IjM4MWY1ZTZiM2UzODQ2NDkxYzc2Mjk4ODNmM2Y2MTA1ZmY3YzIwMzkzZjRhMTYwMWY2NTUzYWJhNDlkNTU5ZWYiLCJ0YWciOiIifQ==','eyJpdiI6Ikl0Z2VobEM1SWZNRTJUWE5NaVlLR3c9PSIsInZhbHVlIjoiUmh3UGo2ckx2aGVvK25UckdCNmZCLzNSNVdYNjJSb0FsMzNTVk5JbHBCRE1ZQnB2V09IMmU4WHk3Mk5aME5aOCIsIm1hYyI6ImY0MTM0MTdjNTNlYjlkNWIyYjc1ZTc5ZjZjYmU2MGM1MmM1MTZjMWU4ZTJkMDM1OTY5YzExODdmYWZhYmM1NGIiLCJ0YWciOiIifQ==','eyJpdiI6IlRjZklPYmpub3Bxand4RGhDRTQxOFE9PSIsInZhbHVlIjoicjU0WlBjVUNyZEh0ZU9hQ1pYSVJ1TkdicGh4VlJkZXJhZllYeU9GN1IyTHdIZEpWQXNnb1A5ZTNHZWgxNlQvKyIsIm1hYyI6IjVkNDMwMTlkZDMwNTA0YTAyMGFhMmMzOGNiYzE5OThiYzNiYjE0ODY2ZjNkM2I0MTNiNDdhNTBkNWVmY2Q4ZjUiLCJ0YWciOiIifQ==');
CREATE TABLE analytics_stack (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            node        TEXT NOT NULL,
            domain      TEXT NOT NULL,
            deployment  TEXT NOT NULL,
            route_id    INTEGER
        );
CREATE TABLE analytics_tracking (
            instance_id INTEGER PRIMARY KEY,
            domain      TEXT NOT NULL UNIQUE,
            host        TEXT NOT NULL UNIQUE);
CREATE TABLE annotation_assets (
            annotation_id INTEGER PRIMARY KEY REFERENCES annotations (id) ON DELETE CASCADE,
            storage_key TEXT NOT NULL UNIQUE,
            sha256 TEXT NOT NULL CHECK (length(sha256) = 64),
            bytes INTEGER NOT NULL CHECK (bytes BETWEEN 1 AND 8388608),
            mime TEXT NOT NULL CHECK (mime IN ('image/png', 'image/jpeg', 'image/webp')),
            width INTEGER NOT NULL CHECK (width > 0),
            height INTEGER NOT NULL CHECK (height > 0),
            created_at TEXT NOT NULL
        );
CREATE TABLE annotation_change_cursor (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            head INTEGER NOT NULL CHECK (head >= 0),
            floor INTEGER NOT NULL CHECK (floor >= 0 AND floor <= head),
            key TEXT NOT NULL
        );
INSERT INTO "annotation_change_cursor" VALUES(1,0,0,'b09fd7a4851ffd07223ac82ccaa15ac5');
CREATE TABLE annotation_changes (
            seq INTEGER PRIMARY KEY,
            annotation_id INTEGER NOT NULL,
            project_id INTEGER NOT NULL,
            owner_environment_id TEXT NOT NULL,
            owner_thread_id TEXT NOT NULL,
            changed_at TEXT NOT NULL
        );
CREATE TABLE annotation_deliveries (
        annotation_id INTEGER PRIMARY KEY REFERENCES annotations (id) ON DELETE CASCADE,
        revision INTEGER NOT NULL,
        environment_id TEXT NOT NULL,
        thread_id TEXT NOT NULL,
        state TEXT NOT NULL CHECK (state IN ('waiting_screenshot','ready','delivered','failed')),
        last_error TEXT,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );
CREATE TABLE annotation_project_sequences (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            last_number INTEGER NOT NULL
        );
CREATE TABLE annotation_purge_files (
            storage_key TEXT PRIMARY KEY,
            created_at TEXT NOT NULL
        );
CREATE TABLE annotation_requests (
            caller TEXT NOT NULL,
            key TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            capture_environment_id TEXT NOT NULL,
            capture_id TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (caller, key)
        );
CREATE TABLE annotation_tombstones (
            annotation_id INTEGER PRIMARY KEY,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            number INTEGER NOT NULL,
            capture_environment_id TEXT NOT NULL,
            capture_id TEXT NOT NULL,
            capture_fingerprint TEXT NOT NULL,
            owner_environment_id TEXT NOT NULL,
            owner_thread_id TEXT NOT NULL,
            removed_at TEXT NOT NULL, instance_id INTEGER,
            UNIQUE (project_id, number),
            UNIQUE (capture_environment_id, capture_id)
        );
CREATE TABLE annotations (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            instance_id INTEGER REFERENCES instances (id) ON DELETE SET NULL,
            number INTEGER NOT NULL,
            revision INTEGER NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('todo', 'in_progress', 'done')),
            comment TEXT NOT NULL,
            payload TEXT NOT NULL,
            summary TEXT,
            question INTEGER NOT NULL DEFAULT 0,
            surface TEXT NOT NULL,
            capture_environment_id TEXT NOT NULL,
            capture_id TEXT NOT NULL,
            capture_fingerprint TEXT NOT NULL,
            created_by TEXT NOT NULL,
            owner_environment_id TEXT NOT NULL,
            owner_thread_id TEXT NOT NULL,
            task_id INTEGER,
            attempt_id INTEGER,
            claimant_thread_id TEXT,
            claimed_at TEXT,
            completed_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL, screenshot_state TEXT NOT NULL DEFAULT 'none'
              CHECK (screenshot_state IN ('none','expected','stored','missing')),
            UNIQUE (project_id, number),
            UNIQUE (capture_environment_id, capture_id),
            CHECK ((status = 'in_progress') = (claimant_thread_id IS NOT NULL))
        );
CREATE TABLE apt_repositories (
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
    );
CREATE TABLE archived_annotation_tasks (
            task_id INTEGER PRIMARY KEY,
            archived_at TEXT NOT NULL
        );
CREATE TABLE "capacity_reservations" (
            operation_id TEXT NOT NULL,
            node TEXT NOT NULL,
            instance_id INTEGER NOT NULL,
            ram INTEGER NOT NULL,
            pool INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (operation_id, node)
        );
CREATE TABLE ci_actions_attempts (
            repository_id INTEGER NOT NULL
                REFERENCES ci_actions_sources (repository_id) ON DELETE CASCADE,
            run_id INTEGER NOT NULL,
            run_attempt INTEGER NOT NULL CHECK (run_attempt >= 1),
            workflow TEXT NOT NULL,
            head_sha TEXT NOT NULL,
            event TEXT NOT NULL,
            pull_request INTEGER,
            status TEXT NOT NULL CHECK (status IN ('queued', 'in_progress', 'completed')),
            completed_at TEXT,
            read_at TEXT NOT NULL,
            PRIMARY KEY (repository_id, run_id, run_attempt),
            CHECK ((status = 'completed') = (completed_at IS NOT NULL))
        );
CREATE TABLE ci_actions_jobs (
            repository_id INTEGER NOT NULL,
            run_id INTEGER NOT NULL,
            run_attempt INTEGER NOT NULL,
            job_id INTEGER NOT NULL CHECK (job_id >= 1),
            labels TEXT NOT NULL,
            status TEXT NOT NULL CHECK (status IN ('queued', 'in_progress', 'completed')),
            created_at TEXT NOT NULL,
            started_at TEXT,
            completed_at TEXT,
            runner_id INTEGER,
            runner_name TEXT,
            conclusion TEXT,
            read_at TEXT NOT NULL,
            PRIMARY KEY (repository_id, run_id, run_attempt, job_id),
            FOREIGN KEY (repository_id, run_id, run_attempt)
                REFERENCES ci_actions_attempts (repository_id, run_id, run_attempt) ON DELETE CASCADE
        );
CREATE TABLE ci_actions_sources (
            repository_id INTEGER PRIMARY KEY,
            installation_id INTEGER NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('current', 'unknown', 'rate_limited')),
            retry_after TEXT,
            last_reconciled_at TEXT,
            discovery_since TEXT,
            discovery_page INTEGER CHECK (discovery_page IS NULL OR discovery_page >= 1),
            updated_at TEXT NOT NULL
        , last_refusal_code TEXT, discovery_total INTEGER
            CHECK (discovery_total IS NULL OR discovery_total >= 0), discovery_newest INTEGER);
CREATE TABLE ci_runner_leases (
            repository_id INTEGER NOT NULL,
            pool TEXT NOT NULL,
            run_id INTEGER NOT NULL,
            run_attempt INTEGER NOT NULL CHECK (run_attempt >= 1),
            job_key TEXT NOT NULL,
            runner TEXT NOT NULL,
            leased_at TEXT NOT NULL,
            expires_at TEXT NOT NULL,
            released_at TEXT,
            PRIMARY KEY (repository_id, pool, run_id, run_attempt, job_key)
        );
CREATE TABLE ci_scaleset_macos_assignments (
            operation_id TEXT PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
            run_id TEXT NOT NULL UNIQUE,
            node TEXT NOT NULL,
            host_slot INTEGER CHECK (host_slot IS NULL OR host_slot IN (0, 1)),
            set_record_id TEXT REFERENCES ci_scaleset_macos_sets(id),
            organization TEXT NOT NULL,
            organization_id INTEGER NOT NULL,
            installation_id INTEGER NOT NULL,
            repository TEXT NOT NULL,
            repository_id INTEGER NOT NULL,
            scale_set_name TEXT NOT NULL,
            runner_group_id INTEGER NOT NULL,
            workflow_path TEXT NOT NULL,
            git_ref TEXT NOT NULL,
            head_sha TEXT NOT NULL,
            workflow_run_id INTEGER NOT NULL,
            run_attempt INTEGER NOT NULL,
            job_name TEXT NOT NULL,
            job_id INTEGER NOT NULL,
            scale_set_id INTEGER,
            runner_request_id INTEGER,
            queue_job_id TEXT,
            runner_name TEXT,
            runner_id INTEGER,
            order_id TEXT,
            technician_slot TEXT,
            phase TEXT NOT NULL,
            hub_cleanup_verified INTEGER NOT NULL DEFAULT 0 CHECK (hub_cleanup_verified IN (0, 1)),
            agent_cleanup_verified INTEGER NOT NULL DEFAULT 0 CHECK (agent_cleanup_verified IN (0, 1)),
            quarantine_reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
CREATE TABLE ci_scaleset_macos_sets (
            id TEXT PRIMARY KEY,
            node TEXT NOT NULL,
            organization TEXT NOT NULL,
            organization_id INTEGER NOT NULL,
            installation_id INTEGER NOT NULL,
            repository TEXT NOT NULL,
            repository_id INTEGER NOT NULL,
            scale_set_name TEXT NOT NULL,
            runner_group_id INTEGER NOT NULL,
            owner_name TEXT NOT NULL,
            scale_set_id INTEGER,
            session_id TEXT,
            phase TEXT NOT NULL,
            quarantine_reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
CREATE TABLE ci_scaleset_proofs (
            operation_id TEXT PRIMARY KEY REFERENCES operations(id) ON DELETE CASCADE,
            run_id TEXT NOT NULL UNIQUE,
            slot INTEGER NOT NULL DEFAULT 1 CHECK (slot = 1),
            node TEXT NOT NULL,
            organization TEXT NOT NULL,
            installation_id INTEGER NOT NULL,
            repository TEXT NOT NULL,
            repository_id INTEGER NOT NULL,
            scale_set_name TEXT NOT NULL,
            runner_group_id INTEGER NOT NULL,
            owner_name TEXT NOT NULL,
            scale_set_id INTEGER,
            session_id TEXT,
            runner_request_id INTEGER,
            runner_name TEXT,
            container_name TEXT,
            image_alias TEXT NOT NULL,
            image_fingerprint TEXT NOT NULL,
            runner_id INTEGER,
            order_id TEXT,
            phase TEXT NOT NULL,
            hub_cleanup_verified INTEGER NOT NULL DEFAULT 0 CHECK (hub_cleanup_verified IN (0, 1)),
            agent_cleanup_verified INTEGER NOT NULL DEFAULT 0 CHECK (agent_cleanup_verified IN (0, 1)),
            quarantine_reason TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
CREATE TABLE cluster_idempotency_keys (
            caller TEXT NOT NULL,
            scope TEXT NOT NULL,
            key TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            response TEXT NOT NULL,
            PRIMARY KEY (caller, scope, key)
        );
CREATE TABLE cluster_lan_refreshes (
            node TEXT NOT NULL PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            cluster_id INTEGER NOT NULL REFERENCES clusters (id) ON DELETE CASCADE,
            obsolete TEXT NOT NULL,
            dns_pending INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL
        , applied_upstream TEXT);
CREATE TABLE cluster_nodes (
            node TEXT NOT NULL PRIMARY KEY REFERENCES nodes (name),
            cluster_id INTEGER NOT NULL REFERENCES clusters (id),
            created_at TEXT NOT NULL
        );
CREATE TABLE cluster_router_lan_changes (
            cluster_id INTEGER NOT NULL PRIMARY KEY REFERENCES clusters (id) ON DELETE CASCADE,
            node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            obsolete TEXT NOT NULL,
            published_lan TEXT,
            dns_published INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL
        );
CREATE TABLE clusters (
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
        , routing_mode TEXT NOT NULL DEFAULT 'router'
                CHECK (routing_mode IN ('router', 'direct')));
CREATE TABLE conn_environments (
        instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
        node TEXT NOT NULL,
        port INTEGER NOT NULL,
        url TEXT NOT NULL,
        environment_id TEXT UNIQUE,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL, remote_control_port INTEGER,
        UNIQUE (node, port)
    );
CREATE TABLE "conn_held_sessions" (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            consumer TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            subject TEXT NOT NULL UNIQUE,
            status TEXT NOT NULL,
            session_id TEXT,
            token TEXT /* Encrypted<String> */,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
CREATE TABLE conn_node_environments (
            node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
            environment_id TEXT NOT NULL UNIQUE,
            label TEXT NOT NULL,
            url TEXT NOT NULL,
            admin_session TEXT /* Encrypted<String> */ NOT NULL,
            admin_session_expires_at TEXT,
            is_primary_agent INTEGER NOT NULL DEFAULT 0 CHECK (is_primary_agent IN (0, 1)),
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
CREATE TABLE conn_node_held_sessions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            node TEXT NOT NULL REFERENCES conn_node_environments (node) ON DELETE CASCADE,
            consumer TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            label TEXT NOT NULL UNIQUE,
            status TEXT NOT NULL CHECK (status IN ('issuing', 'held', 'revoking')),
            session_id TEXT,
            token TEXT /* Encrypted<String> */,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        , subject TEXT);
CREATE TABLE conn_port_reservations (
            node TEXT NOT NULL,
            port INTEGER NOT NULL,
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (node, port)
        );
CREATE TABLE conn_profile_bindings (
            node       TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
            profile_id INTEGER NOT NULL REFERENCES conn_profiles (id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
INSERT INTO "conn_profile_bindings" VALUES('phone',1,'t','t');
CREATE TABLE conn_profiles (
            id               INTEGER PRIMARY KEY,
            name             TEXT NOT NULL UNIQUE,
            settings         TEXT NOT NULL,
            settings_version INTEGER NOT NULL,
            section_meta     TEXT NOT NULL,
            created_at       TEXT NOT NULL,
            updated_at       TEXT NOT NULL
        );
INSERT INTO "conn_profiles" VALUES(1,'home','{"workspaces":[]}',3,'{}','t','t');
CREATE TABLE database_connection_targets (
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        prefix TEXT NOT NULL,
        database_connection_id INTEGER NOT NULL REFERENCES database_connections (id),
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL, network TEXT NOT NULL DEFAULT 'wireguard' CHECK (network IN ('wireguard', 'lan')),
        PRIMARY KEY (instance_id, prefix)
    );
CREATE TABLE database_connections (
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
    );
CREATE TABLE database_servers (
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
        bridge_address TEXT, lan_address TEXT,
        UNIQUE (node, port)
    );
CREATE TABLE database_test_leases (
        id INTEGER PRIMARY KEY,
        connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
        slot INTEGER NOT NULL,
        database_name TEXT NOT NULL,
        instance_id INTEGER REFERENCES instances (id) ON DELETE SET NULL,
        holder TEXT NOT NULL,
        leased_at TEXT NOT NULL,
        expires_at TEXT NOT NULL,
        UNIQUE (connection_id, slot)
    );
CREATE TABLE database_user_reservations (
            server_id INTEGER NOT NULL REFERENCES database_servers (id) ON DELETE CASCADE,
            username TEXT NOT NULL,
            connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (server_id, username)
        );
CREATE TABLE database_users (
        connection_id INTEGER NOT NULL REFERENCES database_connections (id) ON DELETE CASCADE,
        username TEXT NOT NULL,
        password TEXT /* Encrypted<String> */ NOT NULL,
        read_only INTEGER NOT NULL,
        replication INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        PRIMARY KEY (connection_id, username)
    );
CREATE TABLE deployment_rollback_blocks (
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
            sha TEXT NOT NULL,
            PRIMARY KEY (instance_id, sha)
        );
CREATE TABLE deployments (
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
    );
CREATE TABLE extension_switches (
        slug TEXT PRIMARY KEY,
        enabled_at TEXT NOT NULL
    );
INSERT INTO "extension_switches" VALUES('conn','2026-12-27 16:43:17.275756933+00:00');
INSERT INTO "extension_switches" VALUES('probe','2026-12-27 16:43:17.275829617+00:00');
CREATE TABLE firewall_rules (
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
    );
CREATE TABLE fleet_ca (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        certificate TEXT NOT NULL,
        private_key TEXT /* Encrypted<String> */ NOT NULL,
        source TEXT NOT NULL,
        created_at TEXT NOT NULL
    );
CREATE TABLE github_app (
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
    , webhook_domain TEXT, webhook_route_id INTEGER, webhook_configured_at TEXT, webhook_events TEXT);
CREATE TABLE github_app_oauth (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            client_id TEXT NOT NULL,
            client_secret TEXT /* Encrypted<String> */ NOT NULL,
            updated_at TEXT NOT NULL
        );
CREATE TABLE github_app_registration (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        state_hash TEXT NOT NULL,
        name TEXT NOT NULL,
        owner TEXT,
        hub_url TEXT NOT NULL,
        webhook_url TEXT,
        expires_at TEXT NOT NULL
    );
CREATE TABLE github_node_grants (
            node TEXT PRIMARY KEY
                REFERENCES nodes (name) ON DELETE CASCADE,
            can_write_github INTEGER NOT NULL DEFAULT 0 CHECK (can_write_github IN (0, 1)),
            updated_at TEXT NOT NULL
        );
CREATE TABLE github_oauth_states (
            state_hash TEXT PRIMARY KEY,
            profile_id INTEGER NOT NULL,
            caller_node TEXT NOT NULL,
            pkce_verifier TEXT /* Encrypted<String> */ NOT NULL,
            expires_at TEXT NOT NULL
        , redirect_uri TEXT);
CREATE TABLE github_personal_tokens (
            profile_id INTEGER PRIMARY KEY,
            github_login TEXT NOT NULL,
            github_user_id INTEGER NOT NULL,
            avatar_url TEXT,
            token TEXT /* Encrypted<String> */ NOT NULL,
            updated_at TEXT NOT NULL
        );
CREATE TABLE github_user_tokens (
            profile_id INTEGER PRIMARY KEY,
            github_login TEXT NOT NULL,
            github_user_id INTEGER NOT NULL,
            avatar_url TEXT,
            access_token TEXT /* Encrypted<String> */ NOT NULL,
            access_token_expires_at TEXT,
            refresh_token TEXT /* Encrypted<String> */,
            refresh_token_expires_at TEXT,
            generation INTEGER NOT NULL DEFAULT 1,
            updated_at TEXT NOT NULL
        );
CREATE TABLE github_webhook_deliveries (
            guid TEXT PRIMARY KEY NOT NULL,
            delivery_id INTEGER,
            event TEXT NOT NULL,
            received_at TEXT NOT NULL
        );
CREATE TABLE hub_backup_status (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            last_attempt_at TEXT,
            last_success_at TEXT,
            last_generation TEXT,
            last_failure_stage TEXT,
            last_error_sanitized TEXT
        );
CREATE TABLE hub_broker_handoff (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    operation_id TEXT NOT NULL,
    hub_url TEXT NOT NULL,
    agent_url TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE hub_broker_settings (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    owner TEXT NOT NULL,
    hub_url TEXT NOT NULL,
    agent_url TEXT NOT NULL,
    updated_at TEXT NOT NULL
, adopted_at TEXT, adopted_placement INTEGER, prior_settings TEXT);
CREATE TABLE hub_egress (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            egress_allow_domains TEXT NOT NULL DEFAULT '[]'
        );
INSERT INTO "hub_egress" VALUES(1,'[]');
CREATE TABLE "hub_fleet_rollout" (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    last_rolled_out_hub_sha TEXT,
    last_rolled_out_agent_sha TEXT,
    latest TEXT
);
INSERT INTO "hub_fleet_rollout" VALUES(1,NULL,NULL,NULL);
CREATE TABLE hub_nats_user (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    phase TEXT NOT NULL CHECK (phase IN ('legacy', 'admitted', 'active', 'retired')),
    updated_at TEXT NOT NULL
);
CREATE TABLE "hub_release_automation" (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
        revision INTEGER NOT NULL DEFAULT 0,
        pause TEXT,
        last_tick TEXT,
        branch_head TEXT
    );
INSERT INTO "hub_release_automation" VALUES(1,0,0,NULL,NULL,NULL);
CREATE TABLE "hub_releases" (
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
        );
CREATE TABLE hub_rename (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        current_name TEXT NOT NULL,
        reserved_name TEXT NOT NULL,
        paused INTEGER NOT NULL CHECK (paused IN (0, 1))
    );
CREATE TABLE hub_rename_history (
        source TEXT NOT NULL,
        record TEXT NOT NULL,
        PRIMARY KEY (source, record)
    );
CREATE TABLE instance_create_failures (
            instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
            operation_id TEXT NOT NULL,
            cause TEXT NOT NULL
        );
CREATE TABLE instance_deploy_steps (
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        phase TEXT NOT NULL,
        command TEXT /* Encrypted<String> */ NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        required INTEGER NOT NULL, inputs TEXT NOT NULL DEFAULT '[]',
        PRIMARY KEY (instance_id, name)
    );
CREATE TABLE instance_environment (
        instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE,
        key TEXT NOT NULL,
        value TEXT /* Encrypted<String> */ NOT NULL,
        PRIMARY KEY (instance_id, key)
    );
CREATE TABLE instance_nested (
            instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
            candidate INTEGER NOT NULL DEFAULT 0 CHECK (candidate IN (0, 1))
        );
CREATE TABLE instance_node_service_targets (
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
    );
CREATE TABLE instance_replica_resources (
            generation TEXT NOT NULL,
            staging INTEGER NOT NULL CHECK (staging IN (0,1)),
            plan TEXT NOT NULL,
            identity TEXT,
            PRIMARY KEY (generation, staging)
        );
CREATE TABLE instance_replicas (
            project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            destination TEXT NOT NULL REFERENCES nodes(name) ON DELETE CASCADE ON UPDATE CASCADE,
            source_id INTEGER NOT NULL REFERENCES instances(id) ON DELETE CASCADE,
            source TEXT NOT NULL,
            cluster_id INTEGER NOT NULL REFERENCES clusters(id) ON DELETE CASCADE,
            enabled INTEGER NOT NULL CHECK (enabled IN (0,1)),
            intended_version TEXT NOT NULL,
            revision INTEGER NOT NULL,
            operation_id TEXT NOT NULL REFERENCES operations(id),
            verified_version TEXT,
            verified TEXT,
            invalid INTEGER NOT NULL DEFAULT 0,
            previous TEXT,
            PRIMARY KEY (project_id, destination)
        );
CREATE TABLE instance_restricted_guests (
            instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE
        );
CREATE TABLE instance_vm_templates (
            instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
            template    TEXT NOT NULL
        );
CREATE TABLE instances (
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
        auto_deploy_state TEXT, never_sleep INTEGER CHECK (never_sleep IN (0, 1)), php_version TEXT, bun_version TEXT, worker_node TEXT REFERENCES nodes (name), metrics INTEGER, seed_revision INTEGER NOT NULL DEFAULT 0, ip TEXT, remote_control TEXT,
        UNIQUE (project_id, name)
    );
CREATE TABLE metrics_credentials (
            id        INTEGER PRIMARY KEY CHECK (id = 1),
            username  TEXT NOT NULL /* Encrypted<String> */,
            password  TEXT NOT NULL /* Encrypted<String> */
        );
INSERT INTO "metrics_credentials" VALUES(1,'eyJpdiI6ImtZMERHQ1pleVNlZVdES2NHL2dwMkE9PSIsInZhbHVlIjoiS1dUdkpQRmZiQlIvakUwc1hFVm5FdElpT0c5Y1BnVGxDTFF0Ykg1V0FCaGVKQ1BKZW1hejY5UUxqeWtRNEpLTCIsIm1hYyI6IjliMjdjODVkOTRlOGMyYzlkNzA4M2E0MWEwN2YwNmQ4MTlhN2M4YWEzMWIxOTliZThiYWQyZGZmYTgzMTY3Y2UiLCJ0YWciOiIifQ==','eyJpdiI6IitFQU9RT1VXMzhzc3Q3dUFMbllLbXc9PSIsInZhbHVlIjoibEhpR0F5bTlUdHFMZS9mc0J2c0YwR3ZxWlNPWWF5dDZoUW9LZGxBcVQ0UUI4LzZBWk9GZ0xWSnZSWS80em1XcCIsIm1hYyI6IjRhMGZjZGUyMjA0ZGM5NmZmYTk1NjliYTU0NTZkOTdjNDk3ODZlZjE5NTFmOWU0NDA3OTQ0YWY0YjZlNDEzZjYiLCJ0YWciOiIifQ==');
CREATE TABLE "metrics_exporters" (
            node TEXT NOT NULL PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
            deployment TEXT NOT NULL,
            address TEXT NOT NULL,
            enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
            mode TEXT NOT NULL DEFAULT 'docker' CHECK (mode IN ('host', 'docker', 'external')),
            port INTEGER NOT NULL DEFAULT 19100 CHECK (port BETWEEN 1 AND 65535),
            docker_available INTEGER NOT NULL DEFAULT 0 CHECK (docker_available IN (0, 1)),
            caddy_metrics_port INTEGER CHECK (caddy_metrics_port BETWEEN 1 AND 65535)
        );
CREATE TABLE metrics_pending_password (
            id       INTEGER PRIMARY KEY CHECK (id = 1),
            password TEXT NOT NULL /* Encrypted<String> */
        );
INSERT INTO "metrics_pending_password" VALUES(1,'eyJpdiI6IlJQUU1BM2hONlBtTjZrVW0vWXJVY2c9PSIsInZhbHVlIjoiUUNVRHFnNDhPUFArc21lWW1uN2tCRkZNVXZDbXh5RU11VVMvUXhKZXp5azJEblBMazR0UTY4a0Q3ZGJvSDZjNiIsIm1hYyI6IjhlZTE3ZTRkZjMxZGYyN2U5ZTFjYTI2MzY1ZTEzZTJlMTdlMjQ1NDA5ZmIyYWEyYzhmNzIxZjU4M2ZlMWFjMWUiLCJ0YWciOiIifQ==');
CREATE TABLE metrics_stack (
            id          INTEGER PRIMARY KEY CHECK (id = 1),
            node        TEXT NOT NULL,
            domain      TEXT NOT NULL,
            deployment  TEXT NOT NULL,
            route_id    INTEGER
        , readiness TEXT NOT NULL DEFAULT 'replace_grafana'
         CHECK (readiness IN ('replace_grafana', 'initializing', 'ready')));
CREATE TABLE `migrations` (`id` integer primary key autoincrement not null, `migration` varchar not null, `batch` integer not null);
INSERT INTO "migrations" VALUES(1,'2026_12_07_000000_schema',1);
INSERT INTO "migrations" VALUES(2,'2026_12_07_900000_ai_router_setups',1);
INSERT INTO "migrations" VALUES(3,'2026_12_07_900001_ai_router_guarded_instances',1);
INSERT INTO "migrations" VALUES(4,'2026_12_07_900001_vault',1);
INSERT INTO "migrations" VALUES(5,'2026_12_07_950000_conn_profiles',1);
INSERT INTO "migrations" VALUES(6,'2026_12_07_950000_create_tasks_tables',1);
INSERT INTO "migrations" VALUES(7,'2026_12_08_990000_probe_project_settings',1);
INSERT INTO "migrations" VALUES(8,'2026_12_08_990001_probe_secrets',1);
INSERT INTO "migrations" VALUES(9,'2026_12_08_990002_probe_dependent_secrets',1);
INSERT INTO "migrations" VALUES(10,'2026_12_09_000000_restrict_instance_guests',1);
INSERT INTO "migrations" VALUES(11,'2026_12_09_000001_restrict_proxy_routes',1);
INSERT INTO "migrations" VALUES(12,'2026_12_09_020000_node_maintenance',1);
INSERT INTO "migrations" VALUES(13,'2026_12_09_030000_conn_node_environments',1);
INSERT INTO "migrations" VALUES(14,'2026_12_09_030000_github_webhook_state',1);
INSERT INTO "migrations" VALUES(15,'2026_12_09_040000_deploy_step_inputs',1);
INSERT INTO "migrations" VALUES(16,'2026_12_09_900000_project_documents',1);
INSERT INTO "migrations" VALUES(17,'2026_12_09_900001_project_document_cleanup',1);
INSERT INTO "migrations" VALUES(18,'2026_12_09_900002_project_document_search',1);
INSERT INTO "migrations" VALUES(19,'2026_12_09_950000_create_task_instances',1);
INSERT INTO "migrations" VALUES(20,'2026_12_09_950001_create_task_workflows',1);
INSERT INTO "migrations" VALUES(21,'2026_12_09_950002_create_task_project_checks',1);
INSERT INTO "migrations" VALUES(22,'2026_12_09_950003_add_task_metrics',1);
INSERT INTO "migrations" VALUES(23,'2026_12_09_950010_create_task_publications',1);
INSERT INTO "migrations" VALUES(24,'2026_12_09_950011_create_task_feedback_fixups',1);
INSERT INTO "migrations" VALUES(25,'2026_12_09_950012_add_task_merged_at',1);
INSERT INTO "migrations" VALUES(26,'2026_12_09_960000_create_metrics_stack',1);
INSERT INTO "migrations" VALUES(27,'2026_12_09_960000_factory_project_settings',1);
INSERT INTO "migrations" VALUES(28,'2026_12_09_960001_create_metrics_pending_password',1);
INSERT INTO "migrations" VALUES(29,'2026_12_09_960001_factory_dependency_merges',1);
INSERT INTO "migrations" VALUES(30,'2026_12_09_960002_create_metrics_exporters',1);
INSERT INTO "migrations" VALUES(31,'2026_12_09_960002_factory_project_observations',1);
INSERT INTO "migrations" VALUES(32,'2026_12_09_960003_factory_maintenance_rounds',1);
INSERT INTO "migrations" VALUES(33,'2026_12_09_960004_factory_ci_places',1);
INSERT INTO "migrations" VALUES(34,'2026_12_09_970000_create_analytics',1);
INSERT INTO "migrations" VALUES(35,'2026_12_09_970001_create_analytics_tracking',1);
INSERT INTO "migrations" VALUES(36,'2026_12_09_970002_drop_analytics_site_provisioned',1);
INSERT INTO "migrations" VALUES(37,'2026_12_10_000000_runtime_versions',1);
INSERT INTO "migrations" VALUES(38,'2026_12_10_000000_tool_display_name',1);
INSERT INTO "migrations" VALUES(39,'2026_12_10_040000_github_webhook_events',1);
INSERT INTO "migrations" VALUES(40,'2026_12_10_040001_fleet_rollout',1);
INSERT INTO "migrations" VALUES(41,'2026_12_10_050000_capacity_reservations_per_node',1);
INSERT INTO "migrations" VALUES(42,'2026_12_10_060000_instance_worker_node',1);
INSERT INTO "migrations" VALUES(43,'2026_12_10_960003_add_exporter_mode_and_port',1);
INSERT INTO "migrations" VALUES(44,'2026_12_10_960004_add_native_exporters',1);
INSERT INTO "migrations" VALUES(45,'2026_12_11_000000_tool_update_availability',1);
INSERT INTO "migrations" VALUES(46,'2026_12_11_090000_database_user_reservations',1);
INSERT INTO "migrations" VALUES(47,'2026_12_11_100000_conn_port_reservations',1);
INSERT INTO "migrations" VALUES(48,'2026_12_11_120000_route_edge_cache',1);
INSERT INTO "migrations" VALUES(49,'2026_12_12_090000_project_nested_fleets',1);
INSERT INTO "migrations" VALUES(50,'2026_12_12_100000_instance_vm_templates',1);
INSERT INTO "migrations" VALUES(51,'2026_12_12_110000_instance_metrics',1);
INSERT INTO "migrations" VALUES(52,'2026_12_12_950000_add_task_start_waits',1);
INSERT INTO "migrations" VALUES(53,'2026_12_12_950001_add_task_publication_time',1);
INSERT INTO "migrations" VALUES(54,'2026_12_12_950001_add_task_runners',1);
INSERT INTO "migrations" VALUES(55,'2026_12_13_000000_agent_tools_for_enrolled_nodes',1);
INSERT INTO "migrations" VALUES(56,'2026_12_13_950000_add_task_vm_slots',1);
INSERT INTO "migrations" VALUES(57,'2026_12_14_900001_upcloud',1);
INSERT INTO "migrations" VALUES(58,'2026_12_15_000000_instance_replicas',1);
INSERT INTO "migrations" VALUES(59,'2026_12_15_120000_ci_scaleset_proofs',1);
INSERT INTO "migrations" VALUES(60,'2026_12_15_180000_ci_scaleset_macos',1);
INSERT INTO "migrations" VALUES(61,'2026_12_15_900001_upcloud_web_exposure',1);
INSERT INTO "migrations" VALUES(62,'2026_12_15_950000_add_task_mode',1);
INSERT INTO "migrations" VALUES(63,'2026_12_15_950001_create_task_corrections',1);
INSERT INTO "migrations" VALUES(64,'2026_12_16_090000_ci_actions_observations',1);
INSERT INTO "migrations" VALUES(65,'2026_12_16_230000_ci_actions_observer',1);
INSERT INTO "migrations" VALUES(66,'2026_12_16_950000_add_task_wake_requests',1);
INSERT INTO "migrations" VALUES(67,'2026_12_17_120000_ci_runner_leases',1);
INSERT INTO "migrations" VALUES(68,'2026_12_17_140000_release_artifact_storage',1);
INSERT INTO "migrations" VALUES(69,'2026_12_17_160000_macos_app_deliveries',1);
INSERT INTO "migrations" VALUES(70,'2026_12_17_210000_pull_requests',1);
INSERT INTO "migrations" VALUES(71,'2026_12_17_220000_github_user_auth_and_pr_writes',1);
INSERT INTO "migrations" VALUES(72,'2026_12_17_950000_create_task_conflict_rounds',1);
INSERT INTO "migrations" VALUES(73,'2026_12_17_950100_add_task_merge_holds',1);
INSERT INTO "migrations" VALUES(74,'2026_12_17_950200_create_task_wake_requests',1);
INSERT INTO "migrations" VALUES(75,'2026_12_17_950300_create_task_role_models',1);
INSERT INTO "migrations" VALUES(76,'2026_12_18_000000_ai_router_instance_credentials',1);
INSERT INTO "migrations" VALUES(77,'2026_12_18_090000_hub_backup_status',1);
INSERT INTO "migrations" VALUES(78,'2026_12_18_090000_project_icons',1);
INSERT INTO "migrations" VALUES(79,'2026_12_18_090000_project_thread_filings',1);
INSERT INTO "migrations" VALUES(80,'2026_12_18_120000_cluster_routing_mode',1);
INSERT INTO "migrations" VALUES(81,'2026_12_18_120000_dns_role_on_vpn_owner',1);
INSERT INTO "migrations" VALUES(82,'2026_12_18_120000_hub_broker_settings',1);
INSERT INTO "migrations" VALUES(83,'2026_12_18_150000_node_dns_server_override',1);
INSERT INTO "migrations" VALUES(84,'2026_12_18_180000_broker_adoption',1);
INSERT INTO "migrations" VALUES(85,'2026_12_18_200000_dns_publication',1);
INSERT INTO "migrations" VALUES(86,'2026_12_18_200000_hub_broker_handoff',1);
INSERT INTO "migrations" VALUES(87,'2026_12_18_950000_add_task_agent_configure_unsettled',1);
INSERT INTO "migrations" VALUES(88,'2026_12_18_950100_add_task_admission_refusal',1);
INSERT INTO "migrations" VALUES(89,'2026_12_18_950200_create_task_checks_and_conversations',1);
INSERT INTO "migrations" VALUES(90,'2026_12_18_950300_create_task_retries',1);
INSERT INTO "migrations" VALUES(91,'2026_12_18_950400_add_task_teardown_safety',1);
INSERT INTO "migrations" VALUES(92,'2026_12_18_950400_create_task_conversation_history',1);
INSERT INTO "migrations" VALUES(93,'2026_12_18_950500_add_task_deploy_verification',1);
INSERT INTO "migrations" VALUES(94,'2026_12_18_950600_add_task_conversation_export_status',1);
INSERT INTO "migrations" VALUES(95,'2026_12_18_950700_create_task_attention_events_and_touchless',1);
INSERT INTO "migrations" VALUES(96,'2026_12_18_960000_factory_pull_state',1);
INSERT INTO "migrations" VALUES(97,'2026_12_18_960100_factory_main_repairs',1);
INSERT INTO "migrations" VALUES(98,'2026_12_18_960200_factory_main_repairs_resolved',1);
INSERT INTO "migrations" VALUES(99,'2026_12_18_960300_create_factory_first_ci',1);
INSERT INTO "migrations" VALUES(100,'2026_12_18_970000_create_task_merge_state',1);
INSERT INTO "migrations" VALUES(101,'2026_12_18_970100_add_task_agent_attention',1);
INSERT INTO "migrations" VALUES(102,'2026_12_19_000000_add_task_external_touch',1);
INSERT INTO "migrations" VALUES(103,'2026_12_19_000000_project_target_metadata',1);
INSERT INTO "migrations" VALUES(104,'2026_12_19_000000_release_promotions',1);
INSERT INTO "migrations" VALUES(105,'2026_12_19_090000_conn_node_held_subject',1);
INSERT INTO "migrations" VALUES(106,'2026_12_19_120000_hub_annotations',1);
INSERT INTO "migrations" VALUES(107,'2026_12_19_130000_annotation_assets',1);
INSERT INTO "migrations" VALUES(108,'2026_12_19_140000_annotation_changes',1);
INSERT INTO "migrations" VALUES(109,'2026_12_19_950000_add_task_check_observations',1);
INSERT INTO "migrations" VALUES(110,'2026_12_19_950000_conn_drop_builtin_panels',1);
INSERT INTO "migrations" VALUES(111,'2026_12_19_960000_create_task_brief_reviews',1);
INSERT INTO "migrations" VALUES(112,'2026_12_19_970000_create_task_drafts',1);
INSERT INTO "migrations" VALUES(113,'2026_12_19_980000_create_task_brief_review_runs',1);
INSERT INTO "migrations" VALUES(114,'2026_12_19_990000_drop_task_publish_modes',1);
INSERT INTO "migrations" VALUES(115,'2026_12_20_120000_annotation_archive_purge',1);
INSERT INTO "migrations" VALUES(116,'2026_12_20_130000_cluster_lan_refreshes',1);
INSERT INTO "migrations" VALUES(117,'2026_12_20_190000_node_offline_since',1);
INSERT INTO "migrations" VALUES(118,'2026_12_20_950000_create_task_project_reservations',1);
INSERT INTO "migrations" VALUES(119,'2026_12_20_960000_create_task_annotation_batches',1);
INSERT INTO "migrations" VALUES(120,'2026_12_20_970000_add_task_start_attempt_fencing',1);
INSERT INTO "migrations" VALUES(121,'2026_12_20_980000_add_task_instance_actual_base',1);
INSERT INTO "migrations" VALUES(122,'2026_12_20_990000_nullable_task_correction_approval',1);
INSERT INTO "migrations" VALUES(123,'2026_12_20_995000_nullable_task_feedback_fixup_subtask',1);
INSERT INTO "migrations" VALUES(124,'2026_12_20_996000_create_task_published_revisions',1);
INSERT INTO "migrations" VALUES(125,'2026_12_21_090000_cluster_router_lan_changes',1);
INSERT INTO "migrations" VALUES(126,'2026_12_21_120000_conn_remote_control_port',1);
INSERT INTO "migrations" VALUES(127,'2026_12_21_140000_instance_vm_observations',1);
INSERT INTO "migrations" VALUES(128,'2026_12_21_150000_cluster_lan_refresh_upstream',1);
INSERT INTO "migrations" VALUES(129,'2026_12_21_160000_annotation_tombstone_instances',1);
INSERT INTO "migrations" VALUES(130,'2026_12_21_170000_annotation_deliveries',1);
INSERT INTO "migrations" VALUES(131,'2026_12_21_180000_egress_allow_domains',1);
INSERT INTO "migrations" VALUES(132,'2026_12_21_950000_create_task_dependencies',1);
INSERT INTO "migrations" VALUES(133,'2026_12_21_960000_add_task_execution',1);
INSERT INTO "migrations" VALUES(134,'2026_12_22_950000_create_task_default_role_models',1);
INSERT INTO "migrations" VALUES(135,'2026_12_22_960000_pool_mac_runners',1);
INSERT INTO "migrations" VALUES(136,'2026_12_22_970000_create_task_start_queue',1);
INSERT INTO "migrations" VALUES(137,'2026_12_23_000000_release_pipelines_and_node_tags',1);
INSERT INTO "migrations" VALUES(138,'2026_12_23_120000_migrate_agent_tool_manager_to_orbit',1);
INSERT INTO "migrations" VALUES(139,'2026_12_23_130000_orbit_app_delivery_tools',1);
INSERT INTO "migrations" VALUES(140,'2026_12_23_150000_drop_macos_app_deliveries',1);
INSERT INTO "migrations" VALUES(141,'2026_12_23_950000_add_task_check_deliverables',1);
INSERT INTO "migrations" VALUES(142,'2026_12_23_950000_add_task_objectives',1);
INSERT INTO "migrations" VALUES(143,'2026_12_23_960000_add_task_check_objective_results',1);
INSERT INTO "migrations" VALUES(144,'2026_12_23_970000_parent_objectives',1);
INSERT INTO "migrations" VALUES(145,'2026_12_24_120000_tool_preferences',1);
INSERT INTO "migrations" VALUES(146,'2026_12_24_180000_provider_approval',1);
INSERT INTO "migrations" VALUES(147,'2026_12_24_180000_tools_for_devices',1);
INSERT INTO "migrations" VALUES(148,'2026_12_24_950000_add_task_publication_queue_times',1);
INSERT INTO "migrations" VALUES(149,'2026_12_24_950000_number_tasks',1);
INSERT INTO "migrations" VALUES(150,'2026_12_24_960000_fold_factory_switch',1);
INSERT INTO "migrations" VALUES(151,'2026_12_24_970000_add_task_merge_holds',1);
INSERT INTO "migrations" VALUES(152,'2026_12_25_120000_pull_request_check_counts',1);
INSERT INTO "migrations" VALUES(153,'2026_12_25_180000_hub_private_name',1);
INSERT INTO "migrations" VALUES(154,'2026_12_25_190000_hub_nats_user',1);
INSERT INTO "migrations" VALUES(155,'2026_12_25_190100_hub_rename',1);
INSERT INTO "migrations" VALUES(156,'2026_12_26_120000_hub_release_names',1);
INSERT INTO "migrations" VALUES(157,'2026_12_26_130000_provider_updates',1);
INSERT INTO "migrations" VALUES(158,'2026_12_26_950000_conn_rename_stock_theme',1);
INSERT INTO "migrations" VALUES(159,'2026_12_26_950000_fold_factory_tables',1);
INSERT INTO "migrations" VALUES(160,'2026_12_27_100000_instance_create_failures',1);
INSERT INTO "migrations" VALUES(161,'2026_12_27_950000_create_task_approval_carries',1);
INSERT INTO "migrations" VALUES(162,'2026_12_27_950000_create_task_start_failovers',1);
INSERT INTO "migrations" VALUES(163,'2026_12_27_950000_create_task_turn_failures',1);
CREATE TABLE model_prices (
            id INTEGER PRIMARY KEY,
            model TEXT NOT NULL,
            effective_from TEXT NOT NULL,
            input REAL NOT NULL,
            cached_input REAL NOT NULL,
            cache_creation REAL NOT NULL,
            output REAL NOT NULL,
            source_url TEXT,
            created_at TEXT NOT NULL,
            UNIQUE (model, effective_from)
        );
INSERT INTO "model_prices" VALUES(1,'gpt-6.2-sol','2025-01-01T00:00:00.000000000Z',2.0,0.1,2.5,10.0,'https://developers.openai.com/api/docs/pricing','2026-12-09T00:00:00Z');
INSERT INTO "model_prices" VALUES(2,'claude-opus-5-5','2025-01-01T00:00:00.000000000Z',4.0,0.2,5.0,20.0,'https://platform.claude.com/docs/en/about-claude/pricing','2026-12-09T00:00:00Z');
CREATE TABLE node_access (
            consumer TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            serving TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE ON UPDATE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (consumer, serving)
        );
CREATE TABLE node_maintenance_receipts (
            id TEXT PRIMARY KEY NOT NULL,
            node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            completed_at TEXT,
            receipt TEXT NOT NULL
        );
CREATE TABLE node_pki (
        node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
        certificate TEXT NOT NULL,
        private_key TEXT /* Encrypted<String> */ NOT NULL,
        root_sha256 TEXT NOT NULL,
        domain TEXT NOT NULL,
        not_after TEXT NOT NULL,
        issued_at TEXT NOT NULL
    );
CREATE TABLE node_removals (
        node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
        created_at TEXT NOT NULL
    );
CREATE TABLE node_roles (
        node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
        role TEXT NOT NULL,
        status TEXT NOT NULL,
        created_at TEXT NOT NULL,
        PRIMARY KEY (node, role)
    );
INSERT INTO "node_roles" VALUES('services','database','pending','2026-12-27 16:43:17.273702785+00:00');
CREATE TABLE nodes (
        name TEXT PRIMARY KEY,
        host TEXT NOT NULL,
        version TEXT,
        created_at TEXT NOT NULL,
        nats_key TEXT,
        seal_key TEXT,
        platform TEXT NOT NULL DEFAULT 'linux',
        wireguard_public_key TEXT,
        settings TEXT NOT NULL DEFAULT '{}'
    , wireguard_ip TEXT, agent INTEGER NOT NULL DEFAULT 1, lan_ip TEXT, dns_server_override TEXT, offline_since TEXT, tags TEXT NOT NULL DEFAULT '[]');
INSERT INTO "nodes" VALUES('services','10.0.0.5',NULL,'2026-12-27 16:43:17.273702785+00:00',NULL,NULL,'linux',NULL,'{}',NULL,1,NULL,NULL,NULL,'[]');
INSERT INTO "nodes" VALUES('phone','10.0.0.6',NULL,'2026-12-27 16:43:17.274365144+00:00',NULL,NULL,'linux',NULL,'{}',NULL,1,NULL,NULL,NULL,'[]');
CREATE TABLE operation_idempotency_keys (
        caller TEXT NOT NULL,
        scope TEXT NOT NULL,
        key TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        secret_verifier TEXT /* Encrypted<String> */,
        operation_id TEXT NOT NULL REFERENCES operations (id) ON DELETE CASCADE,
        created_at TEXT NOT NULL,
        PRIMARY KEY (caller, scope, key)
    );
CREATE TABLE operation_progress (
        operation_id TEXT NOT NULL,
        position INTEGER NOT NULL,
        phase TEXT NOT NULL,
        state TEXT NOT NULL,
        seconds REAL,
        updated_at TEXT NOT NULL,
        PRIMARY KEY (operation_id, phase)
    );
CREATE TABLE operation_steps (
        operation TEXT NOT NULL REFERENCES operations (id) ON DELETE CASCADE,
        step TEXT NOT NULL,
        result TEXT NOT NULL,
        done_at TEXT NOT NULL,
        PRIMARY KEY (operation, step)
    );
CREATE TABLE operations (
        id TEXT PRIMARY KEY,
        node TEXT NOT NULL,
        kind TEXT NOT NULL,
        params TEXT NOT NULL,
        status TEXT NOT NULL,
        result TEXT,
        error TEXT,
        created_at TEXT NOT NULL,
        finished_at TEXT
    , error_code TEXT);
CREATE TABLE pr_sources (
            project_id INTEGER PRIMARY KEY
                REFERENCES projects (id) ON DELETE CASCADE,
            installation_id INTEGER NOT NULL,
            repository_id INTEGER NOT NULL,
            repository TEXT NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('current', 'unknown', 'rate_limited')),
            retry_after TEXT,
            last_reconciled_at TEXT,
            degraded_reason TEXT,
            updated_at TEXT NOT NULL
        );
CREATE TABLE private_dns_records (
            id        INTEGER PRIMARY KEY,
            kind      TEXT NOT NULL CHECK (kind IN ('record', 'suffix')),
            name      TEXT NOT NULL,
            address   TEXT NOT NULL,
            requester TEXT NOT NULL DEFAULT '',
            UNIQUE (kind, name, requester)
        );
CREATE TABLE probe_dependent_secrets (
            id INTEGER PRIMARY KEY,
            secret TEXT /* Encrypted<String> */ NOT NULL,
            settings TEXT /* Encrypted<Value> */
        );
INSERT INTO "probe_dependent_secrets" VALUES(1,'eyJpdiI6IksweUMrWFhvL2JLUGpPdkdhdFdIZ0E9PSIsInZhbHVlIjoiNnJnSnpTY1ZRUk1oKzhjWWsxeWw5Ym9ITnUwSUs2d3ZDYUdrVDZoNDZhUUp0Yzg2d0ordXBQM1RvM2J3Q240NiIsIm1hYyI6ImViYjU0ZGQzY2ZmMmM0OWM2NWM4YjU0YWZlMzFiZGI0ZTdlNDJiNzkxOGQ3ZDJiZWIzZjdmN2U2ZTRmZDZmZWQiLCJ0YWciOiIifQ==','eyJpdiI6IjFHZ2FzYjNXcGs4Y2pGZVR1ZXhVamc9PSIsInZhbHVlIjoiakxUVkxPZ3lLVlpTcW04QURmMkd6UkVQcUZkNkpReU42QXhzdmt4VUJYeFk3K3BlYjF3Umg0MzlVVWZWN0l2K1E4QUxWNDNQMEVDeVhJNm1BLzA0akE9PSIsIm1hYyI6IjFjM2I0NDhiOWNhY2U5ZmM5MDA1NWQxODA2Mjg3MGMyODdhNDY2MjRjZWUxYjhkNzU2MDA0NDVlM2ExYTIyYWQiLCJ0YWciOiIifQ==');
CREATE TABLE probe_project_settings (
            project_id INTEGER PRIMARY KEY REFERENCES projects(id) ON DELETE RESTRICT,
            value TEXT NOT NULL
        );
CREATE TABLE probe_secrets (
            id INTEGER PRIMARY KEY,
            secret TEXT /* Encrypted<String> */ NOT NULL,
            settings TEXT /* Encrypted<Value> */
        );
INSERT INTO "probe_secrets" VALUES(1,'eyJpdiI6ImwyQkROOXJlTzRYTUU4VjgraSs1dlE9PSIsInZhbHVlIjoiMW03cDB5bW5nSzcvTFBmdUNaOXVIY1NQWlhibG5qbGhRK1FqVUtIZ0Nocz0iLCJtYWMiOiJjZjg1OTgwMmEzMDJmNTRlOGM1MDY2ZGI2M2MzODI2ZWViMjM3ZjhjY2MwNmM4NzA3YmY3YTlkYTlkZTY1YmNkIiwidGFnIjoiIn0=','eyJpdiI6InI0RzdZaHNKcXZKVWh1Um1zZC9nZUE9PSIsInZhbHVlIjoidEUySTJVd3dhWTNNZnA1R1ByejZuRmd2aUxzaE9QcnZuYkNaRnQ0ZHhYeUd3akI3Vy93NE5KaFlqa2J0MSs1aCIsIm1hYyI6IjFhMTM4ZWZiNDdlNGM4ZTNjMmZkZDIxZDkyOWI5NWJiNTcyMmQxMjQzNDFiMTY3NWY0ZDdiZDJmMTRiNDA3YjAiLCJ0YWciOiIifQ==');
CREATE TABLE processes (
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
    );
CREATE TABLE project_app_bundle_ids (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            bundle_id TEXT NOT NULL CHECK (bundle_id <> '' AND bundle_id = lower(bundle_id)),
            PRIMARY KEY (project_id, bundle_id)
        );
CREATE TABLE project_dev_deploy_steps (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        command TEXT /* Encrypted<String> */ NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        required INTEGER NOT NULL,
        inputs TEXT NOT NULL,
        PRIMARY KEY (project_id, name)
    );
CREATE TABLE project_document_cleanup (storage_key TEXT PRIMARY KEY NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE project_document_entries (
            id                 INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
            project_id         INTEGER NOT NULL REFERENCES projects (id) ON DELETE RESTRICT,
            parent_id          INTEGER CHECK (parent_id != id),
            kind               TEXT NOT NULL CHECK (kind IN ('folder', 'file')),
            name               TEXT NOT NULL,
            revision           INTEGER NOT NULL DEFAULT 1 CHECK (revision > 0),
            current_version_id INTEGER CHECK (kind = 'file' OR current_version_id IS NULL),
            archived_at        TEXT,
            created_at         TEXT NOT NULL,
            updated_at         TEXT NOT NULL,
            UNIQUE (project_id, id),
            FOREIGN KEY (project_id, parent_id) REFERENCES project_document_entries (project_id, id)
                DEFERRABLE INITIALLY DEFERRED,
            FOREIGN KEY (id, current_version_id) REFERENCES project_document_versions (entry_id, id)
                DEFERRABLE INITIALLY DEFERRED
        );
CREATE VIRTUAL TABLE project_document_search USING fts5(
            project, name, path, body, body_version UNINDEXED,
            tokenize = 'unicode61 remove_diacritics 2'
        );
CREATE TABLE project_document_storages (
            id                INTEGER PRIMARY KEY CHECK (id = 1),
            endpoint          TEXT NOT NULL,
            region            TEXT NOT NULL,
            bucket            TEXT NOT NULL,
            access_key_id     TEXT NOT NULL /* Encrypted<String> */,
            secret_access_key TEXT NOT NULL /* Encrypted<String> */,
            updated_at        TEXT NOT NULL
        );
INSERT INTO "project_document_storages" VALUES(1,'https://s3.example.test','us-east-1','documents','eyJpdiI6ImIrMUo3cEVYOUhWWCtaWUZrRDhjMWc9PSIsInZhbHVlIjoiaFZjdFVOeFN5WkVJN1hjOVZDVHFIeW9XVkNjakZHL3lseE4zMXpSUDJZV1B6dUEyWUNEbzVyMEMzZ1VvdW5TRCtLT3ZGdmgyaVhpN2RwU2dURk5tT0E9PSIsIm1hYyI6ImFlMGQzMzg2ZGM4YTNmYzA1ZjYyODFiMTlkM2YxNWE5ZGE3MmNiNmMyODdhYTUwMWM1N2VhOWYyYWE3ODU2OGQiLCJ0YWciOiIifQ==','eyJpdiI6Ikc2MFllZVdYdGJhRURVQUd4aWVjVHc9PSIsInZhbHVlIjoiL2NGTzhNczdZK2FWbVJjb3hwcFBHZ3RzcTFLaEhKQTk1cTk3dDVQN0lCN1BSbkM5SkFwQ05WYTUrQ2RHWncwVW1tdVZtSlBNRUJMNUlGZjBRS016Z3c9PSIsIm1hYyI6IjVhZjZhMWQ3ZmEyNWNlNjNjYjdjYjBiODRhNGVlMzE1YTQyZTEwMjM0OGFhZTNlYzQ2YjliMmJlMGNmOTkyOWEiLCJ0YWciOiIifQ==','t');
CREATE TABLE project_document_versions (
            id              INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
            entry_id        INTEGER NOT NULL REFERENCES project_document_entries (id) ON DELETE CASCADE,
            number          INTEGER NOT NULL CHECK (number > 0),
            media_type      TEXT NOT NULL,
            size_bytes      INTEGER NOT NULL CHECK (size_bytes >= 0),
            sha256          TEXT NOT NULL,
            storage_key     TEXT NOT NULL UNIQUE,
            created_by_node TEXT REFERENCES nodes (name) ON DELETE SET NULL,
            created_at      TEXT NOT NULL,
            UNIQUE (entry_id, number),
            UNIQUE (entry_id, id)
        );
CREATE TABLE project_external_domains (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            domain TEXT NOT NULL CHECK (domain <> '' AND domain = lower(domain)),
            PRIMARY KEY (project_id, domain)
        );
CREATE TABLE project_nested_fleets (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            fleet TEXT NOT NULL
        );
CREATE TABLE project_previous_defaults (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            instance_id INTEGER NOT NULL REFERENCES instances (id) ON DELETE CASCADE
        );
CREATE TABLE project_processes (
        id TEXT PRIMARY KEY,
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        environments TEXT NOT NULL,
        spec TEXT /* Encrypted<Value> */ NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (project_id, name)
    );
CREATE TABLE project_schedules (
        id TEXT PRIMARY KEY,
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        name TEXT NOT NULL,
        environments TEXT NOT NULL,
        spec TEXT /* Encrypted<Value> */ NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        UNIQUE (project_id, name)
    );
CREATE TABLE project_setup_steps (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        command TEXT /* Encrypted<String> */ NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        inputs TEXT NOT NULL DEFAULT '[]',
        PRIMARY KEY (project_id, name)
    );
CREATE TABLE project_teardown_steps (
        project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        position INTEGER NOT NULL,
        name TEXT NOT NULL,
        command TEXT /* Encrypted<String> */ NOT NULL,
        timeout_seconds INTEGER NOT NULL,
        PRIMARY KEY (project_id, name)
    );
CREATE TABLE project_thread_filings (
            environment_id TEXT NOT NULL,
            thread_id TEXT NOT NULL,
            project_id INTEGER NOT NULL
                REFERENCES projects (id) ON DELETE CASCADE,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (environment_id, thread_id)
        );
CREATE TABLE projects (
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
    , mail TEXT NOT NULL DEFAULT 'mailpit' CHECK (mail IN ('mailpit', 'project')), php_version TEXT DEFAULT '8.5', bun_version TEXT, pr_actor TEXT NOT NULL DEFAULT 'github_app'
         CHECK (pr_actor IN ('github_app', 'personal')), icon TEXT
         CHECK (icon IS NULL OR (json_valid(icon)
             AND json_extract(icon, '$.kind') IN ('lucide', 'emoji', 'monogram'))), icon_revision INTEGER NOT NULL DEFAULT 0 CHECK (icon_revision >= 0), egress_allow_domains TEXT NOT NULL DEFAULT '[]');
CREATE TABLE provider_approval (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            record TEXT NOT NULL
        );
INSERT INTO "provider_approval" VALUES(1,'{"clis":{"claude":{"version":"2.1.358","linux_x64":{"url":"https://registry.npmjs.org/@anthropic-ai/claude-code-linux-x64/-/claude-code-linux-x64-2.1.358.tgz","sha256":"2da49c7c61ec87f27789f9f2e0cbd40b39a1dffa156f10df74c3e674cd83368a"},"darwin_arm64":{"url":"https://registry.npmjs.org/@anthropic-ai/claude-code-darwin-arm64/-/claude-code-darwin-arm64-2.1.358.tgz","sha256":"bb345530426aaeb2bf1b40647c33735f4f14af0ba16f0ff03e4e618aa07310ee"}},"codex":{"version":"0.180.0","linux_x64":{"url":"https://github.com/openai/codex/releases/download/rust-v0.180.0/codex-package-x86_64-unknown-linux-musl.tar.gz","sha256":"2cb8bcc392ab7d5a18e767bbd7350fbd88d499ada25d6ba7baaf33dc10b70cb2"},"darwin_arm64":{"url":"https://github.com/openai/codex/releases/download/rust-v0.180.0/codex-package-aarch64-apple-darwin.tar.gz","sha256":"5f97f7d00c22de7823bfd2da5561a0f76c444749b7b0917fd6ffaa33831934b1"}},"agy":{"version":"1.6.4","linux_x64":{"url":"https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.4-4620199824064512/linux-x64/cli_linux_x64.tar.gz","sha256":"67034c90fbd89a50bf474a1031c2aef8a4af9233ee9bab085a103636cd417ff0"},"darwin_arm64":{"url":"https://storage.googleapis.com/antigravity-public/antigravity-cli/1.6.4-4620199824064512/darwin-arm/cli_mac_arm64.tar.gz","sha256":"3efb2d78bd8f0d22fa8114b04c915b242511fe7c857ebba16ab70a7126fa5ad8"}},"grok":{"version":"2.0.25","linux_x64":{"url":"https://x.ai/cli/unified/agent-host-2.0.25-linux-x86_64","sha256":"beab55874d800d0c12946f349f2508e83c64cf4773c03f377611dafcf30e6f6f"},"darwin_arm64":{"url":"https://x.ai/cli/unified/agent-host-2.0.25-macos-aarch64","sha256":"56a61d1d2a0636ef581fa187f9e1eaf13d707576035c8bfb06453c6737428ad6"}}},"rolled_out":false}');
CREATE TABLE provider_updates (
            item TEXT PRIMARY KEY NOT NULL,
            details TEXT NOT NULL,
            task_id INTEGER NOT NULL,
            found_at TEXT NOT NULL
        );
CREATE TABLE pull_requests (
            project_id INTEGER NOT NULL
                REFERENCES pr_sources (project_id) ON DELETE CASCADE,
            repository_id INTEGER NOT NULL,
            number INTEGER NOT NULL CHECK (number >= 1),
            node_id TEXT,
            repository TEXT NOT NULL,
            title TEXT NOT NULL,
            url TEXT NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('open', 'closed', 'merged')),
            is_draft INTEGER NOT NULL DEFAULT 0,
            head_branch TEXT NOT NULL,
            head_sha TEXT NOT NULL,
            base_branch TEXT NOT NULL,
            author_json TEXT,
            labels_json TEXT NOT NULL DEFAULT '[]',
            requested_reviewers_json TEXT NOT NULL DEFAULT '[]',
            requested_teams_json TEXT NOT NULL DEFAULT '[]',
            review_decision TEXT,
            checks_state TEXT,
            mergeability TEXT,
            additions INTEGER NOT NULL DEFAULT 0,
            deletions INTEGER NOT NULL DEFAULT 0,
            changed_files INTEGER NOT NULL DEFAULT 0,
            comment_count INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            merged_at TEXT,
            closed_at TEXT,
            synced_at TEXT NOT NULL,
            row_hash TEXT NOT NULL, checks_passed INTEGER, checks_total INTEGER,
            PRIMARY KEY (project_id, repository_id, number)
        );
CREATE TABLE release_artifact_storage (
            id                           INTEGER PRIMARY KEY CHECK (id = 1),
            endpoint                     TEXT NOT NULL,
            region                       TEXT NOT NULL,
            bucket                       TEXT NOT NULL,
            access_key_id                TEXT NOT NULL /* Encrypted<String> */,
            secret_access_key_ciphertext TEXT NOT NULL /* Encrypted<String> */,
            max_releases_per_artifact    INTEGER NOT NULL DEFAULT 5 CHECK (max_releases_per_artifact >= 1),
            updated_at                   TEXT NOT NULL,
            updated_by_node              TEXT REFERENCES nodes (name) ON DELETE SET NULL
        );
CREATE TABLE release_manifests (
            sha256          TEXT PRIMARY KEY CHECK (length(sha256) = 64),
            manifest        TEXT NOT NULL,
            evidence_sha256 TEXT NOT NULL CHECK (length(evidence_sha256) = 64),
            evidence        TEXT NOT NULL,
            version         TEXT NOT NULL,
            source_commit   TEXT NOT NULL CHECK (length(source_commit) = 40),
            previous_sha256 TEXT REFERENCES release_manifests (sha256),
            verified_at     TEXT NOT NULL
        );
CREATE TABLE release_pipelines (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL CHECK(kind IN ('macos_app', 'macos_binary', 'macos_chromium', 'ios_device')),
            enabled INTEGER NOT NULL DEFAULT 1,
            repository TEXT NOT NULL,
            config_json TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
CREATE TABLE release_promotion (
            id              INTEGER PRIMARY KEY CHECK (id = 1),
            active_sha256   TEXT NOT NULL REFERENCES release_manifests (sha256),
            rollback_sha256 TEXT REFERENCES release_manifests (sha256),
            generation      INTEGER NOT NULL CHECK (generation >= 1),
            promoted_at     TEXT NOT NULL,
            CHECK (rollback_sha256 IS NULL OR rollback_sha256 <> active_sha256)
        );
CREATE TABLE release_promotion_publications (
            sha256                TEXT PRIMARY KEY REFERENCES release_manifests (sha256),
            asset_published_at    TEXT,
            variable_published_at TEXT,
            attention_code        TEXT,
            attention_message     TEXT,
            superseded_at         TEXT,
            updated_at            TEXT NOT NULL,
            CHECK (variable_published_at IS NULL OR asset_published_at IS NOT NULL)
        );
CREATE TABLE release_publications (
            id                   INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
            artifact_key         TEXT NOT NULL,
            revision             TEXT NOT NULL,
            s3_prefix            TEXT NOT NULL,
            archive_filename     TEXT NOT NULL,
            archive_sha256       TEXT NOT NULL,
            archive_bytes        INTEGER NOT NULL CHECK (archive_bytes >= 0),
            signing_operation_id TEXT,
            published_at         TEXT NOT NULL,
            pruned_at            TEXT
        );
CREATE TABLE route_edge_caches (
            route_id INTEGER PRIMARY KEY REFERENCES routes (id) ON DELETE CASCADE,
            purge_on_deploy INTEGER NOT NULL DEFAULT 1 CHECK (purge_on_deploy IN (0, 1)),
            purge_token TEXT /* Encrypted<String> */ NOT NULL
        );
CREATE TABLE routes (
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
    , mailpit INTEGER NOT NULL DEFAULT 0 CHECK (mailpit IN (0, 1)), fleet_mailpit INTEGER NOT NULL DEFAULT 0 CHECK (fleet_mailpit IN (0, 1)), restricted_proxy TEXT, github_webhook INTEGER NOT NULL DEFAULT 0 CHECK (github_webhook IN (0, 1)));
CREATE TABLE schedules (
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
    );
CREATE TABLE task_agent_conversations (
            id INTEGER PRIMARY KEY,
            agent_id INTEGER NOT NULL REFERENCES task_agents (id) ON DELETE CASCADE,
            environment_id TEXT NOT NULL,
            conversation_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            effort TEXT,
            accepted_at TEXT,
            usage TEXT,
            line_diff TEXT,
            metrics_updated_at TEXT,
            UNIQUE (agent_id, environment_id, conversation_id)
        );
CREATE TABLE task_agent_turns (
            id         INTEGER PRIMARY KEY,
            agent_id   INTEGER NOT NULL REFERENCES task_agents (id) ON DELETE CASCADE,
            request_id TEXT NOT NULL,
            provider   TEXT NOT NULL,
            model      TEXT NOT NULL,
            effort     TEXT,
            state      TEXT NOT NULL DEFAULT 'pending',
            created_at TEXT NOT NULL,
            UNIQUE (agent_id, request_id)
        );
CREATE TABLE task_agents (
            id INTEGER PRIMARY KEY,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            scope_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            role TEXT NOT NULL,
            scope TEXT NOT NULL,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            effort TEXT NOT NULL,
            state TEXT NOT NULL,
            environment_id TEXT,
            conversation_id TEXT,
            created_at TEXT NOT NULL, usage TEXT, line_diff TEXT, configure_unsettled INTEGER NOT NULL DEFAULT 0, attention_reason TEXT, attention_message TEXT,
            UNIQUE (task_id, scope_id, role)
        );
CREATE TABLE task_annotation_batches (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('annotator')),
            batch_id TEXT NOT NULL,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            annotations TEXT,
            annotations_sha256 TEXT NOT NULL,
            route TEXT NOT NULL CHECK (route IN ('created', 'held', 'turn', 'correction')),
            delivery_id TEXT,
            received_at TEXT NOT NULL,
            delivered_at TEXT,
            PRIMARY KEY (project_id, kind, batch_id)
        );
CREATE TABLE task_approval_carries (
            id                INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id           INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            pull_request      INTEGER NOT NULL,
            review_handoff_id INTEGER NOT NULL REFERENCES task_handoffs (id) ON DELETE CASCADE,
            objectives_sha256 TEXT NOT NULL,
            source            TEXT NOT NULL CHECK (source IN ('delivery', 'push')),
            approved_head     TEXT NOT NULL,
            previous_head     TEXT NOT NULL,
            published_base    TEXT NOT NULL,
            candidate_head    TEXT NOT NULL,
            target_branch     TEXT NOT NULL,
            kind              TEXT CHECK (kind IN ('merge', 'rebase')),
            approved_base     TEXT,
            candidate_base    TEXT,
            target_head       TEXT,
            refusal           TEXT,
            hosted_ci         TEXT CHECK (hosted_ci IN ('pending', 'red', 'verified')),
            created_at        TEXT NOT NULL,
            CHECK ((kind IS NULL) = (refusal IS NOT NULL)),
            CHECK (kind IS NULL OR (approved_base IS NOT NULL AND candidate_base IS NOT NULL AND target_head IS NOT NULL)),
            UNIQUE (task_id, candidate_head, review_handoff_id)
        );
CREATE TABLE task_attention_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            reason TEXT NOT NULL,
            message TEXT,
            flagged_at TEXT NOT NULL,
            cleared_at TEXT
        );
CREATE TABLE task_brief_review_runs (
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            version INTEGER NOT NULL,
            state TEXT NOT NULL CHECK (state IN ('running', 'reviewed', 'failed', 'unsupported', 'stale')),
            owner TEXT NOT NULL,
            provider TEXT,
            model TEXT,
            code TEXT,
            message TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (task_id, version),
            FOREIGN KEY (task_id, version) REFERENCES task_brief_versions (task_id, version) ON DELETE CASCADE
        );
CREATE TABLE task_brief_reviews (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            version INTEGER NOT NULL,
            verdict TEXT NOT NULL CHECK (verdict IN ('approved', 'changes_requested')),
            reviewer TEXT NOT NULL,
            findings TEXT,
            created_at TEXT NOT NULL,
            FOREIGN KEY (task_id, version) REFERENCES task_brief_versions (task_id, version) ON DELETE CASCADE
        );
CREATE TABLE task_brief_versions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            version INTEGER NOT NULL CHECK (version >= 1),
            snapshot TEXT NOT NULL,
            created_at TEXT NOT NULL,
            UNIQUE (task_id, version)
        );
CREATE TABLE task_checks (
            id INTEGER PRIMARY KEY,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            work_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            handoff_id INTEGER NOT NULL,
            operation_id TEXT,
            kind TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            status TEXT NOT NULL,
            exit_code INTEGER,
            safe_summary TEXT NOT NULL,
            created_at TEXT NOT NULL
        , failure TEXT, report TEXT, deliverables TEXT NOT NULL DEFAULT '[]', objective_results TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(objective_results)));
CREATE TABLE "task_ci_places" (
            node TEXT NOT NULL REFERENCES nodes (name) ON DELETE CASCADE,
            place INTEGER NOT NULL,
            project_id INTEGER REFERENCES projects (id),
            repository TEXT,
            runner TEXT UNIQUE,
            proof_copy TEXT UNIQUE,
            retiring INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (node, place),
            CHECK ((project_id IS NULL AND repository IS NULL AND runner IS NULL)
                OR (project_id IS NOT NULL AND repository IS NOT NULL AND runner IS NOT NULL))
        );
CREATE TABLE task_conflict_rounds (
            id             INTEGER PRIMARY KEY,
            task_id        INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            pull_request   INTEGER NOT NULL,
            head           TEXT NOT NULL,
            base           TEXT NOT NULL,
            base_branch    TEXT NOT NULL,
            operation_id   TEXT NOT NULL,
            source         TEXT NOT NULL,
            request_id     TEXT NOT NULL,
            prepared       INTEGER NOT NULL DEFAULT 0,
            prior_reviewer TEXT,
            published      TEXT,
            created_at     TEXT NOT NULL,
            completed_at   TEXT,
            UNIQUE (task_id, pull_request, head, base)
        );
CREATE TABLE task_conversation_child_exports (
            conversation_id INTEGER NOT NULL REFERENCES task_agent_conversations (id) ON DELETE CASCADE,
            environment_id TEXT NOT NULL,
            child_thread_id TEXT NOT NULL,
            messages TEXT NOT NULL,
            tool_activity TEXT NOT NULL,
            exported_at TEXT NOT NULL, envelope_version INTEGER NOT NULL DEFAULT 1, status TEXT NOT NULL DEFAULT 'complete' CHECK (status IN ('complete', 'incomplete')), reason TEXT, omitted TEXT CHECK (omitted IS NULL OR json_valid(omitted)),
            PRIMARY KEY (conversation_id, environment_id, child_thread_id)
        );
CREATE TABLE task_conversation_exports (
            conversation_id INTEGER PRIMARY KEY REFERENCES task_agent_conversations (id) ON DELETE CASCADE,
            messages TEXT NOT NULL,
            tool_activity TEXT NOT NULL,
            exported_at TEXT NOT NULL
        , envelope_version INTEGER NOT NULL DEFAULT 1, status TEXT NOT NULL DEFAULT 'complete' CHECK (status IN ('complete', 'incomplete')), reason TEXT, omitted TEXT CHECK (omitted IS NULL OR json_valid(omitted)));
CREATE TABLE "task_corrections" (
        id                     INTEGER PRIMARY KEY,
        task_id                INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
        round                  INTEGER NOT NULL,
        request_id             TEXT NOT NULL,
        review_approval_id     TEXT,
        feedback               TEXT NOT NULL,
        feedback_sha256        TEXT NOT NULL,
        prior_candidate_commit TEXT NOT NULL,
        operation_id           TEXT NOT NULL,
        prior_reviewer         TEXT,
        candidate_commit       TEXT,
        approval_id            TEXT,
        approved_at            TEXT,
        created_at             TEXT NOT NULL,
        UNIQUE (task_id, request_id),
        UNIQUE (task_id, round)
    );
CREATE TABLE task_default_role_models (
            role TEXT PRIMARY KEY,
            provider TEXT NOT NULL,
            model TEXT NOT NULL,
            effort TEXT,
            updated_at TEXT NOT NULL
        );
CREATE TABLE task_dependencies (
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            blocker_id INTEGER NOT NULL,
            position INTEGER NOT NULL,
            blocker_deleted_at TEXT,
            PRIMARY KEY (task_id, blocker_id)
        );
CREATE TABLE "task_dependency_merges" (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            task_id INTEGER NOT NULL,
            group_id INTEGER NOT NULL,
            position INTEGER NOT NULL,
            PRIMARY KEY (project_id, task_id),
            UNIQUE (project_id, group_id, position)
        );
CREATE TABLE "task_feedback_fixups" (
        task_id      INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
        source       TEXT NOT NULL,
        subtask_id   INTEGER UNIQUE REFERENCES tasks (id) ON DELETE CASCADE,
        brief        TEXT,
        completed_at TEXT,
        PRIMARY KEY (task_id, source)
    );
CREATE TABLE task_first_ci (
            task_id INTEGER PRIMARY KEY,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            head_sha TEXT NOT NULL,
            outcome TEXT NOT NULL CHECK (outcome IN ('passed', 'failed')),
            first_check TEXT,
            recorded_at TEXT NOT NULL
        );
CREATE TABLE task_handoffs (
            id INTEGER PRIMARY KEY,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            work_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            agent_id INTEGER NOT NULL REFERENCES task_agents (id) ON DELETE CASCADE,
            run_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            receipt TEXT NOT NULL,
            created_at TEXT NOT NULL, objectives_sha256 TEXT, assessed_base TEXT,
            UNIQUE (agent_id, run_id)
        );
CREATE TABLE task_instances (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            name TEXT NOT NULL UNIQUE,
            instance_id INTEGER UNIQUE
        , start_requested_at TEXT, waiting_code TEXT, waiting_message TEXT, waiting_since TEXT, start_policy TEXT, host TEXT, queued_at TEXT, slot_taken_at TEXT, wake_requested_at TEXT, wake_operation_id TEXT, applied_policy TEXT, teardown_end TEXT, safety_wake_cancel_at TEXT, safety_wake_complete_at TEXT, active_owner TEXT, attempt_generation INTEGER NOT NULL DEFAULT 0, actual_base_commit TEXT, actual_vm_template TEXT);
CREATE TABLE task_main_repairs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            base_branch TEXT NOT NULL,
            base_sha TEXT NOT NULL,
            check_name TEXT NOT NULL,
            task_id INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            finished_at TEXT,
            resolved_base_sha TEXT
        );
CREATE TABLE "task_maintenance_rounds" (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            week TEXT NOT NULL,
            task_ids TEXT NOT NULL,
            finished_at TEXT,
            PRIMARY KEY (project_id, week)
        );
CREATE TABLE task_number_counters (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            last_number INTEGER NOT NULL
        );
CREATE TABLE task_project_checks (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            command TEXT NOT NULL
        );
CREATE TABLE task_project_execution (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            execution TEXT NOT NULL CHECK (execution IN ('web_lab', 'mac_runner'))
        );
CREATE TABLE "task_project_observations" (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            repository TEXT NOT NULL,
            branch TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            inventory TEXT NOT NULL,
            pending_updates TEXT NOT NULL,
            pending_advisories TEXT NOT NULL
        );
CREATE TABLE task_project_reservations (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            kind TEXT NOT NULL CHECK (kind IN ('annotator')),
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            batch_id TEXT NOT NULL,
            acquired_at TEXT NOT NULL,
            PRIMARY KEY (project_id, kind)
        );
CREATE TABLE task_project_role_models (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            role       TEXT NOT NULL,
            provider   TEXT NOT NULL,
            model      TEXT NOT NULL,
            effort     TEXT,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (project_id, role)
        );
CREATE TABLE "task_project_runners" (
            project_id INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            node TEXT,
            vm_template TEXT NOT NULL
        );
CREATE TABLE task_project_settings (
            project_id        INTEGER PRIMARY KEY REFERENCES projects (id) ON DELETE CASCADE,
            implementer_agent TEXT,
            reviewer_agent    TEXT,
            auto_merge        TEXT NOT NULL DEFAULT 'off' CHECK (auto_merge IN ('on', 'off')),
            maintenance       TEXT NOT NULL DEFAULT 'off' CHECK (maintenance IN ('on', 'off')),
            updated_at        TEXT NOT NULL
        );
CREATE TABLE task_provenance (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            repo TEXT,
            base_ref TEXT,
            base_commit TEXT CHECK (base_commit IS NULL OR length(base_commit) = 40),
            excluded_changes TEXT NOT NULL DEFAULT '[]',
            source_link TEXT,
            created_at TEXT NOT NULL
        );
CREATE TABLE task_publications (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            pull_request TEXT NOT NULL
        , published_at TEXT, pr_ready_at TEXT, pr_enqueued_at TEXT);
CREATE TABLE task_published_revisions (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        task_id      INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
        commit_sha   TEXT NOT NULL,
        pr_number    INTEGER NOT NULL,
        pr_url       TEXT NOT NULL,
        published_at TEXT NOT NULL
    );
CREATE TABLE task_pull_state (
            project_id INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
            pull_request INTEGER NOT NULL,
            failed_sha TEXT,
            failed_check TEXT,
            failed_check_id INTEGER,
            failed_run_id INTEGER,
            failed_at TEXT,
            dequeued_sha TEXT,
            dequeued_reason TEXT,
            dequeued_group_sha TEXT,
            dequeued_at TEXT,
            open INTEGER NOT NULL DEFAULT 1,
            PRIMARY KEY (project_id, pull_request)
        );
CREATE TABLE task_retries (
            task_id    INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            kind       TEXT NOT NULL,
            attempts   INTEGER NOT NULL,
            next_at    TEXT NOT NULL,
            last_error TEXT,
            node       TEXT,
            start_policy TEXT, scheduled_run TEXT,
            PRIMARY KEY (task_id, kind)
        );
CREATE TABLE task_role_models (
            task_id    INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            role       TEXT NOT NULL,
            provider   TEXT NOT NULL,
            model      TEXT NOT NULL,
            effort     TEXT,
            revision   INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (task_id, role)
        );
CREATE TABLE task_start_failovers (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            node TEXT NOT NULL,
            operation_id TEXT NOT NULL,
            cause TEXT NOT NULL,
            failed_at TEXT NOT NULL,
            rolled_back_at TEXT,
            claimed_at TEXT CHECK (claimed_at IS NULL OR rolled_back_at IS NOT NULL)
        );
CREATE TABLE task_start_queue (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            name TEXT NOT NULL UNIQUE,
            start_requested_at TEXT NOT NULL,
            start_policy TEXT,
            waiting_code TEXT,
            waiting_message TEXT,
            waiting_since TEXT,
            queued_at TEXT
        );
CREATE TABLE task_submissions (
            caller TEXT NOT NULL,
            submission_id TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (caller, submission_id)
        );
CREATE TABLE task_turn_failures (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            agent_id INTEGER NOT NULL,
            run_id TEXT NOT NULL,
            reason TEXT NOT NULL,
            error_class TEXT,
            error_code TEXT,
            retries INTEGER NOT NULL DEFAULT 0,
            outcome TEXT NOT NULL CHECK (outcome IN ('observed', 'waiting', 'retried', 'stopped', 'settled')),
            failed_at TEXT NOT NULL,
            recovered_at TEXT,
            attention_event_id INTEGER REFERENCES task_attention_events (id) ON DELETE SET NULL,
            UNIQUE (task_id, run_id)
        );
CREATE TABLE task_wake_requests (
            request_id   TEXT PRIMARY KEY,
            task_id      INTEGER NOT NULL REFERENCES tasks (id) ON DELETE CASCADE,
            instance_id  INTEGER NOT NULL,
            operation_id TEXT NOT NULL,
            created_at   TEXT NOT NULL
        );
CREATE TABLE task_workflows (
            task_id INTEGER PRIMARY KEY REFERENCES tasks (id) ON DELETE CASCADE,
            state TEXT NOT NULL
        );
CREATE TABLE tasks (
        id                INTEGER PRIMARY KEY,
        project_id        INTEGER NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
        parent_id         INTEGER REFERENCES tasks (id) ON DELETE CASCADE,
        position          INTEGER,
        title             TEXT NOT NULL,
        brief             TEXT NOT NULL,
        status            TEXT NOT NULL,
        deliverables      TEXT,
        issue             INTEGER,
        attention_reason  TEXT,
        attention_message TEXT,
        attention_since   TEXT,
        ready_at          TEXT,
        started_at        TEXT,
        ended_at          TEXT,
        created_at        TEXT NOT NULL,
        updated_at        TEXT NOT NULL, merged_at TEXT, runner_node TEXT, runner_template TEXT, mode TEXT, release_started_at TEXT, merge_held_at TEXT, admission_refusal TEXT, archived_at TEXT, merge_commit_sha TEXT, deployed_at TEXT, deploy_commit TEXT, deploy_release_id TEXT, deploy_outcome TEXT, track_touchless INTEGER NOT NULL DEFAULT 1, external_commit INTEGER NOT NULL DEFAULT 0, external_touch INTEGER NOT NULL DEFAULT 0, objectives TEXT CHECK (objectives IS NULL OR json_valid(objectives)), number INTEGER, todo_since TEXT, admission_refused_at TEXT, admission_refused_head TEXT, merge_hold TEXT, merge_hold_at TEXT, merge_hold_head TEXT, pull_head TEXT, base_checks TEXT,
        CHECK ((parent_id IS NULL) = (position IS NULL))
    );
CREATE TABLE tool_preferences (
            platform TEXT NOT NULL CHECK (platform IN ('macos', 'linux')),
            node TEXT REFERENCES nodes(name) ON DELETE CASCADE ON UPDATE CASCADE,
            preferences TEXT NOT NULL
        );
CREATE TABLE tools (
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
        version_constraint TEXT, confirmed_intent TEXT, pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)), display_name TEXT, available_version TEXT, needs_quit INTEGER NOT NULL DEFAULT 0, updates_checked_at TEXT, previous_version TEXT, installed_at TEXT, delivery_attempts INTEGER NOT NULL DEFAULT 0, for_devices INTEGER NOT NULL DEFAULT 0,
        UNIQUE (node, manager, package)
    );
INSERT INTO "tools" VALUES(1,'services','orbit','orbit-agent',NULL,NULL,NULL,'installed',NULL,NULL,NULL,1,'2026-12-27 16:43:17.273702785+00:00','2026-12-27 16:43:17.273702785+00:00',NULL,NULL,0,NULL,NULL,0,NULL,NULL,NULL,0,0);
INSERT INTO "tools" VALUES(2,'phone','orbit','orbit-agent',NULL,NULL,NULL,'installed',NULL,NULL,NULL,1,'2026-12-27 16:43:17.274365144+00:00','2026-12-27 16:43:17.274365144+00:00',NULL,NULL,0,NULL,NULL,0,NULL,NULL,NULL,0,0);
CREATE TABLE upcloud_changes (
            id INTEGER PRIMARY KEY, node TEXT NOT NULL, uuid TEXT NOT NULL,
            recorded_at INTEGER NOT NULL,
            snapshot TEXT NOT NULL /* Encrypted<Value> */,
            attempts INTEGER NOT NULL DEFAULT 1, outcome TEXT NOT NULL
        );
INSERT INTO "upcloud_changes" VALUES(1,'services','u1',1,'eyJpdiI6Im9zMXpNdURVc2tzazBBcHphdmh6YUE9PSIsInZhbHVlIjoiN1R3cm9nYmNTaXlLSjdRcEgrMkNDd1Rwd1I1NU1sMXpxQk1zcGhpUURJaEFQN2g2Qm54aXhpZmJIMmJWOUp6eSIsIm1hYyI6ImFjN2I0YTQ1MzgzZjhmNDgzNmNlY2Q4N2Q5MzA5YjljYmI2OTYzZTcyODE3ZjZiMTEyMzM1NTk3NDBiZTQ4NzkiLCJ0YWciOiIifQ==',1,'applied');
CREATE TABLE upcloud_firewalls (
            node TEXT PRIMARY KEY REFERENCES nodes(name) ON DELETE CASCADE,
            uuid TEXT NOT NULL UNIQUE,
            selection TEXT NOT NULL, profile TEXT NOT NULL,
            approvals TEXT NOT NULL, pending TEXT NOT NULL DEFAULT '[]',
            status TEXT NOT NULL, last_error TEXT, checked_at INTEGER,
            staged_hub TEXT, staged_at INTEGER, submitted_at INTEGER
        , public_web INTEGER);
CREATE TABLE upcloud_previews (
            node TEXT PRIMARY KEY REFERENCES nodes(name) ON DELETE CASCADE,
            nonce TEXT NOT NULL, expires INTEGER NOT NULL,
            profile TEXT NOT NULL, fingerprint TEXT NOT NULL
        );
CREATE TABLE upcloud_settings (
            id INTEGER PRIMARY KEY CHECK(id = 1),
            token TEXT NOT NULL /* Encrypted<String> */,
            manage INTEGER NOT NULL DEFAULT 0,
            generation TEXT NOT NULL,
            connection TEXT NOT NULL DEFAULT 'unverified'
        );
INSERT INTO "upcloud_settings" VALUES(1,'eyJpdiI6IjRkemxEVU9CYWM4YmI4eEJZNzJSbWc9PSIsInZhbHVlIjoiSUZJMnhCRDFPZFlPVitoTVY3U3p0bkhvbDJ4NjY0NEVWamNnWng3WUZ4ZkV4UlVXWlBRRnJxU1dQbWkzS3dLTyIsIm1hYyI6IjhkN2NiNGMxMzYzMDNmY2RmMzhmMjcxMGQ1ZDNhNTEzNzcwNzBhYWE1ZTY5MDczY2VmNWE0ODkwM2Q5ODI4NGEiLCJ0YWciOiIifQ==',0,'g1','unverified');
CREATE TABLE vault_items (
            source   TEXT PRIMARY KEY NOT NULL,
            item_id  TEXT NOT NULL UNIQUE,
            setup_id INTEGER NOT NULL DEFAULT 1 REFERENCES vault_setups (id) ON DELETE CASCADE
        );
CREATE TABLE vault_setups (
            id              INTEGER PRIMARY KEY CHECK (id = 1),
            url             TEXT NOT NULL /* Encrypted<String> */,
            account         TEXT NOT NULL /* Encrypted<String> */,
            client_id       TEXT NOT NULL /* Encrypted<String> */,
            client_secret   TEXT NOT NULL /* Encrypted<String> */,
            master_password TEXT NOT NULL /* Encrypted<String> */,
            collection_id   TEXT NOT NULL /* Encrypted<String> */,
            last_synced_at  TEXT,
            last_error      TEXT
        );
INSERT INTO "vault_setups" VALUES(1,'eyJpdiI6IlFNUUNsWGRJaTdGVVhWTnZWWTJ0YlE9PSIsInZhbHVlIjoiSGQ3ME9xcUlSRFJ5L3diRHlkYytCeDZYczlpM2lSSENUQ1ZFZUJWNU9DWT0iLCJtYWMiOiIzOWIwZWM3NjYzYjcwZDY1NzQwMTQ3ZmViOThjMjI1YTFiOTY5YzQxNjVjM2UzN2U5MDNiZjQyN2M3MzU1ODgxIiwidGFnIjoiIn0=','eyJpdiI6InhkV0drTk9Cb0RJYnhTYWF5bWd5UHc9PSIsInZhbHVlIjoic2w4RFhNZVl4QlI3aWQ1T0Jyb2FoRUQxRE0zbjM2NUJ1ejdYTEZqeVpiMD0iLCJtYWMiOiJiOGU1NGMzNDczNTY1MDJlMGY1NGFlOGU3ZTlmNGI5M2Y4Y2RiMTBiOTcyNmMyZjAyNWVkMmU0MTFiZjUxMjM1IiwidGFnIjoiIn0=','eyJpdiI6IkowVzJWL3M2TCtwQjYzT1FOTmo0R2c9PSIsInZhbHVlIjoib21GWXczSUVmQ2FQeWJuaXNGS211WjZkcGkxSGxvOCtFZHB5eU4xTHBqWHp0ZTNidy8rcGc3OHVFQnZUb00yNiIsIm1hYyI6ImU4ZmI0MTM0ZDIxYmNhY2I1MzI2NzI2NGY4YmI1NzYyNGFhZmE4ZjQ2ZGVkZGIzZGQ4ZDczMjBjMzM4Yzk1NTMiLCJ0YWciOiIifQ==','eyJpdiI6InFXZXl2OTlKYkx3bExpMUozNFUxamc9PSIsInZhbHVlIjoiN2dYbUNOZ0lYYlkyWnY4TDVjYlIxRXlheVBWdlJxdHlESkF0YlBQR0RSMmJGaDkwOHNzYVNNT2tpa25LbExNdyIsIm1hYyI6IjFjNzVjOThjZWUxMzNiZjRlZDJhODI1YTQzNThlM2M5MDQzOWUwODQ3NDVkYTY0ZDYyOWYxNTEwMDcyZjU1M2EiLCJ0YWciOiIifQ==','eyJpdiI6Ii9lMnN6bUNqeHlvcVZpdFY2OFJENWc9PSIsInZhbHVlIjoiR1RzQ25reUFlR2tCQytBdzlqajg2RG84Zld5em9YZ1lpd3lxMzlYSS9qVnFzYW9vdFE4bW9pTzlWUU4wS0hqSSIsIm1hYyI6ImRiNDYwMTNlNGY1MzJjNjA5ZDg3ZmYxOWI3MDNlYzM5MmMyNDJhZTAyNDg4YWU1YzE1NzQ5YjhjNDAwNGExMzAiLCJ0YWciOiIifQ==','eyJpdiI6ImlMb2lhRGRGayt5MVh3ek93VlJsYWc9PSIsInZhbHVlIjoiMnNIbm90N3g3WDZCdHorYTlleHZmOGhVK2k2QVhySDNva1lya2hxYzUxb05QTjhSYVZRT0hteW80NmZ5Q0psbiIsIm1hYyI6ImIwM2FhYTI3OGE2MGRkODg2Y2Q3ZWEzZmY3NGVhMzY3ZDg2NDkyYTI3ZjQwZmU5ZWMzZTJkMWJkMTQ1NjFhMDAiLCJ0YWciOiIifQ==',NULL,NULL);
CREATE TABLE vpn (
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
        , dns_applied TEXT);
CREATE TABLE vpn_cluster_answers (
            cluster_id     INTEGER PRIMARY KEY REFERENCES clusters (id) ON DELETE CASCADE,
            tld            TEXT,
            names          TEXT NOT NULL,
            router_address TEXT NOT NULL,
            router_lan     TEXT,
            lan_members    TEXT NOT NULL,
            updated_at     TEXT NOT NULL
        );
CREATE TABLE vpn_cluster_direct_answers (
            cluster_id  INTEGER PRIMARY KEY REFERENCES clusters (id) ON DELETE CASCADE,
            names       TEXT NOT NULL,
            lan_members TEXT NOT NULL,
            updated_at  TEXT NOT NULL
        );
CREATE TABLE vpn_peers (
            name       TEXT PRIMARY KEY,
            address    TEXT NOT NULL UNIQUE,
            public_key TEXT NOT NULL UNIQUE,
            created_at TEXT NOT NULL
        );
CREATE TABLE websocket_app_targets (
        instance_id INTEGER PRIMARY KEY REFERENCES instances (id) ON DELETE CASCADE,
        websocket_app_id INTEGER NOT NULL REFERENCES websocket_apps (id),
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL
    );
CREATE TABLE websocket_apps (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        app_id TEXT NOT NULL UNIQUE,
        key TEXT NOT NULL UNIQUE,
        secret TEXT /* Encrypted<String> */ NOT NULL,
        credential_generation INTEGER NOT NULL,
        created_at TEXT NOT NULL,
        revision INTEGER NOT NULL DEFAULT 0
    );
CREATE TABLE websocket_nodes (
        node TEXT PRIMARY KEY REFERENCES nodes (name) ON DELETE CASCADE,
        epoch TEXT NOT NULL,
        revision INTEGER NOT NULL,
        address TEXT NOT NULL,
        bridge_address TEXT,
        applied_at TEXT NOT NULL
    );
CREATE TABLE websocket_registry (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        epoch TEXT NOT NULL,
        revision INTEGER NOT NULL
    );
INSERT INTO "websocket_registry" VALUES(1,'b2366c61133fe1f9c6fc6cb008659935',1);
CREATE INDEX operations_node ON operations (node, created_at);
CREATE INDEX operations_status ON operations (status);
CREATE INDEX instances_node ON instances (node);
CREATE INDEX routes_node ON routes (node, domain);
CREATE UNIQUE INDEX processes_node_name ON processes (node, name) WHERE instance_id IS NULL;
CREATE INDEX websocket_app_targets_app ON websocket_app_targets (websocket_app_id);
CREATE UNIQUE INDEX nodes_nats_key ON nodes (nats_key);
CREATE UNIQUE INDEX nodes_wireguard_public_key ON nodes (wireguard_public_key);
CREATE INDEX firewall_rules_node ON firewall_rules (node, id);
CREATE INDEX activities_created_at ON activities (created_at);
CREATE INDEX activities_request ON activities (request_id);
CREATE INDEX activities_target ON activities (target_type, target_id);
CREATE INDEX activities_target_node ON activities (target_node);
CREATE INDEX activities_sample ON activities (command, caller_ip, path, created_at);
CREATE INDEX deployments_instance ON deployments (instance_id, id);
CREATE INDEX operation_idempotency_keys_caller_key ON operation_idempotency_keys (caller, key);
CREATE TRIGGER nodes_delete_database_servers BEFORE DELETE ON nodes
        WHEN EXISTS (SELECT 1 FROM database_servers WHERE node = OLD.name)
        BEGIN SELECT RAISE(ABORT, 'node.has_database_servers'); END;
CREATE TRIGGER nodes_delete_routes BEFORE DELETE ON nodes
        WHEN EXISTS (SELECT 1 FROM routes WHERE node = OLD.name)
        BEGIN SELECT RAISE(ABORT, 'node.has_routes'); END;
CREATE TRIGGER routes_insert_removing_node BEFORE INSERT ON routes
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE TRIGGER routes_update_removing_node BEFORE UPDATE OF node ON routes
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE TRIGGER nodes_delete_firewall_rules BEFORE DELETE ON nodes
        WHEN EXISTS (SELECT 1 FROM firewall_rules WHERE node = OLD.name)
        BEGIN SELECT RAISE(ABORT, 'node.has_firewall_rules'); END;
CREATE TRIGGER firewall_rules_insert_removing_node BEFORE INSERT ON firewall_rules
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE TRIGGER firewall_rules_update_removing_node BEFORE UPDATE OF node ON firewall_rules
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE TRIGGER nodes_delete_processes BEFORE DELETE ON nodes
        WHEN EXISTS (SELECT 1 FROM processes WHERE node = OLD.name)
        BEGIN SELECT RAISE(ABORT, 'node.has_processes'); END;
CREATE TRIGGER processes_insert_removing_node BEFORE INSERT ON processes
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE TRIGGER processes_update_removing_node BEFORE UPDATE OF node ON processes
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE UNIQUE INDEX database_connections_sql_database ON database_connections (server_id, database) WHERE driver <> 'redis';
CREATE UNIQUE INDEX database_connections_redis_username ON database_connections (server_id, username) WHERE driver = 'redis';
CREATE INDEX database_connection_targets_connection ON database_connection_targets (database_connection_id);
CREATE TRIGGER database_servers_insert_removing_node BEFORE INSERT ON database_servers
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE TRIGGER database_servers_update_removing_node BEFORE UPDATE OF node ON database_servers
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE INDEX database_test_leases_instance ON database_test_leases (instance_id);
CREATE INDEX database_test_leases_expires ON database_test_leases (expires_at);
CREATE UNIQUE INDEX processes_instance_name ON processes (instance_id, name) WHERE instance_id IS NOT NULL AND NOT (status = 'creating' AND project_copy = 1);
CREATE UNIQUE INDEX nodes_wireguard_ip ON nodes (wireguard_ip);
CREATE INDEX node_access_serving ON node_access (serving);
CREATE UNIQUE INDEX conn_held_sessions_open ON conn_held_sessions (instance_id, consumer)
         WHERE status IN ('issuing', 'held');
CREATE INDEX conn_held_sessions_consumer ON conn_held_sessions (consumer);
CREATE INDEX cluster_nodes_cluster ON cluster_nodes (cluster_id, node);
CREATE TRIGGER schedules_insert_removing_node BEFORE INSERT ON schedules
        WHEN EXISTS (SELECT 1 FROM node_removals WHERE node = NEW.node)
        BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE INDEX instance_node_service_targets_process
        ON instance_node_service_targets (process_id);
CREATE INDEX conn_profile_bindings_profile ON conn_profile_bindings (profile_id);
CREATE INDEX tasks_project ON tasks (project_id, id);
CREATE INDEX tasks_parent ON tasks (parent_id, position);
CREATE INDEX node_maintenance_by_node ON node_maintenance_receipts (node, completed_at DESC, id DESC);
CREATE UNIQUE INDEX conn_node_held_sessions_open
         ON conn_node_held_sessions (node, consumer)
         WHERE status IN ('issuing', 'held');
CREATE INDEX conn_node_held_sessions_revoking
         ON conn_node_held_sessions (consumer, node)
         WHERE status = 'revoking';
CREATE INDEX github_webhook_deliveries_recent ON github_webhook_deliveries (received_at DESC, guid DESC);
CREATE UNIQUE INDEX project_document_sibling_names
            ON project_document_entries (project_id, coalesce(parent_id, 0), name);
CREATE TRIGGER project_document_search_insert AFTER INSERT ON project_document_entries BEGIN
            INSERT INTO project_document_search (rowid, project, name, path)
            VALUES (new.id, new.project_id, new.name,
                    coalesce((SELECT path || '/' FROM project_document_search WHERE rowid = new.parent_id), '') || new.name);
        END;
CREATE TRIGGER project_document_search_move AFTER UPDATE OF name, parent_id ON project_document_entries
        WHEN new.name != old.name OR new.parent_id IS NOT old.parent_id BEGIN
            UPDATE project_document_search SET name = tree.name, path = tree.path
            FROM (
                WITH RECURSIVE subtree(id, name, path) AS MATERIALIZED (
                    SELECT new.id, new.name,
                           coalesce((SELECT path || '/' FROM project_document_search WHERE rowid = new.parent_id), '') || new.name
                    UNION ALL
                    SELECT e.id, e.name, s.path || '/' || e.name
                    FROM subtree s JOIN project_document_entries e
                      ON e.project_id = new.project_id AND coalesce(e.parent_id, 0) = s.id
                ) SELECT * FROM subtree
            ) tree WHERE project_document_search.rowid = tree.id;
        END;
CREATE TRIGGER project_document_search_delete AFTER DELETE ON project_document_entries BEGIN
            DELETE FROM project_document_search WHERE rowid = old.id;
        END;
CREATE INDEX task_handoffs_work ON task_handoffs (task_id, work_id, kind, id);
CREATE INDEX capacity_reservations_node ON capacity_reservations (node);
CREATE TRIGGER nodes_delete_instances BEFORE DELETE ON nodes
            WHEN EXISTS (SELECT 1 FROM instances WHERE node = OLD.name OR worker_node = OLD.name)
            BEGIN SELECT RAISE(ABORT, 'node.has_instances'); END;
CREATE TRIGGER instances_insert_removing_node BEFORE INSERT ON instances
            WHEN EXISTS (
                SELECT 1 FROM node_removals
                WHERE node = NEW.node OR (NEW.worker_node IS NOT NULL AND node = NEW.worker_node)
            )
            BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE TRIGGER instances_update_removing_node BEFORE UPDATE OF node, worker_node ON instances
            WHEN EXISTS (
                SELECT 1 FROM node_removals
                WHERE node = NEW.node OR (NEW.worker_node IS NOT NULL AND node = NEW.worker_node)
            )
            BEGIN SELECT RAISE(ABORT, 'node.removing'); END;
CREATE INDEX database_user_reservations_connection ON database_user_reservations (connection_id);
CREATE INDEX conn_port_reservations_instance ON conn_port_reservations (instance_id);
CREATE INDEX task_instances_host ON task_instances (host) WHERE host IS NOT NULL;
CREATE INDEX upcloud_changes_node ON upcloud_changes(node, id);
CREATE UNIQUE INDEX idx_ci_scaleset_proofs_single_active
         ON ci_scaleset_proofs (slot)
         WHERE phase != 'cleaned';
CREATE UNIQUE INDEX idx_ci_scaleset_macos_sets_active
         ON ci_scaleset_macos_sets (scale_set_name)
         WHERE phase != 'cleaned';
CREATE UNIQUE INDEX idx_ci_scaleset_macos_active_slot
         ON ci_scaleset_macos_assignments (node, host_slot)
         WHERE host_slot IS NOT NULL AND phase != 'cleaned';
CREATE UNIQUE INDEX idx_ci_scaleset_macos_active_label
         ON ci_scaleset_macos_assignments (scale_set_name)
         WHERE phase != 'cleaned';
CREATE UNIQUE INDEX idx_ci_scaleset_macos_active_job
         ON ci_scaleset_macos_assignments (repository_id, workflow_run_id, run_attempt, job_id)
         WHERE phase != 'cleaned';
CREATE UNIQUE INDEX idx_ci_scaleset_macos_active_job_name
         ON ci_scaleset_macos_assignments (repository_id, workflow_run_id, run_attempt, job_name)
         WHERE phase != 'cleaned';
CREATE INDEX ci_actions_attempts_head
         ON ci_actions_attempts (repository_id, head_sha);
CREATE INDEX ci_actions_attempts_pull_request
         ON ci_actions_attempts (repository_id, pull_request)
         WHERE pull_request IS NOT NULL;
CREATE INDEX ci_actions_attempts_active
         ON ci_actions_attempts (repository_id, status)
         WHERE status != 'completed';
CREATE INDEX ci_actions_attempts_finished
         ON ci_actions_attempts (completed_at)
         WHERE status = 'completed';
CREATE INDEX ci_actions_jobs_active
         ON ci_actions_jobs (repository_id, status)
         WHERE status != 'completed';
CREATE INDEX ci_runner_leases_active
         ON ci_runner_leases (repository_id, pool, expires_at)
         WHERE released_at IS NULL;
CREATE INDEX ci_runner_leases_released
         ON ci_runner_leases (released_at)
         WHERE released_at IS NOT NULL;
CREATE UNIQUE INDEX release_publications_artifact_revision
            ON release_publications (artifact_key, revision);
CREATE INDEX release_publications_active_order
            ON release_publications (artifact_key, published_at DESC, id DESC)
            WHERE pruned_at IS NULL;
CREATE INDEX pr_sources_repository_id ON pr_sources (repository_id);
CREATE INDEX pr_sources_installation_id ON pr_sources (installation_id);
CREATE INDEX pull_requests_state_order
         ON pull_requests (state, updated_at DESC, repository_id ASC, number DESC);
CREATE INDEX pull_requests_all_order
         ON pull_requests (updated_at DESC, repository_id ASC, number DESC);
CREATE INDEX pull_requests_head_sha
         ON pull_requests (repository_id, head_sha);
CREATE INDEX pull_requests_repo_number
         ON pull_requests (repository COLLATE NOCASE, number);
CREATE INDEX github_user_tokens_github_user_id ON github_user_tokens (github_user_id);
CREATE INDEX github_oauth_states_expires_at ON github_oauth_states (expires_at);
CREATE INDEX project_thread_filings_project_id ON project_thread_filings (project_id);
CREATE TRIGGER conn_environments_delete_thread_filings AFTER DELETE ON conn_environments
         WHEN OLD.environment_id IS NOT NULL BEGIN
            DELETE FROM project_thread_filings WHERE environment_id = OLD.environment_id;
         END;
CREATE TRIGGER conn_environments_reid_thread_filings AFTER UPDATE OF environment_id ON conn_environments
         WHEN OLD.environment_id IS NOT NULL AND OLD.environment_id IS NOT NEW.environment_id BEGIN
            DELETE FROM project_thread_filings WHERE environment_id = OLD.environment_id;
         END;
CREATE TRIGGER conn_node_environments_delete_thread_filings AFTER DELETE ON conn_node_environments
         BEGIN
            DELETE FROM project_thread_filings WHERE environment_id = OLD.environment_id;
         END;
CREATE TRIGGER conn_node_environments_reid_thread_filings AFTER UPDATE OF environment_id
         ON conn_node_environments WHEN OLD.environment_id IS NOT NEW.environment_id BEGIN
            DELETE FROM project_thread_filings WHERE environment_id = OLD.environment_id;
         END;
CREATE UNIQUE INDEX node_roles_single_nats ON node_roles (role) WHERE role = 'nats';
CREATE UNIQUE INDEX task_checks_operation ON task_checks (operation_id)
            WHERE operation_id IS NOT NULL;
CREATE UNIQUE INDEX task_checks_unkeyed ON task_checks (task_id, handoff_id, kind, commit_sha)
            WHERE operation_id IS NULL;
CREATE INDEX task_checks_work ON task_checks (task_id, work_id, id);
CREATE INDEX task_retries_next_at ON task_retries (next_at);
CREATE INDEX task_retries_node ON task_retries (node) WHERE node IS NOT NULL;
CREATE TRIGGER task_conversation_exports_archived_insert BEFORE INSERT ON task_conversation_exports WHEN EXISTS (SELECT 1 FROM task_agent_conversations c
                JOIN task_agents a ON a.id = c.agent_id
                JOIN tasks t ON t.id = a.task_id
                WHERE c.id = NEW.conversation_id AND t.archived_at IS NOT NULL)
             BEGIN SELECT RAISE(ABORT, 'tasks.archived'); END;
CREATE TRIGGER task_conversation_exports_archived_update BEFORE UPDATE ON task_conversation_exports WHEN EXISTS (SELECT 1 FROM task_agent_conversations c
                JOIN task_agents a ON a.id = c.agent_id
                JOIN tasks t ON t.id = a.task_id
                WHERE c.id = NEW.conversation_id AND t.archived_at IS NOT NULL)
             BEGIN SELECT RAISE(ABORT, 'tasks.archived'); END;
CREATE TRIGGER task_conversation_child_exports_archived_insert BEFORE INSERT ON task_conversation_child_exports WHEN EXISTS (SELECT 1 FROM task_agent_conversations c
                JOIN task_agents a ON a.id = c.agent_id
                JOIN tasks t ON t.id = a.task_id
                WHERE c.id = NEW.conversation_id AND t.archived_at IS NOT NULL)
             BEGIN SELECT RAISE(ABORT, 'tasks.archived'); END;
CREATE TRIGGER task_conversation_child_exports_archived_update BEFORE UPDATE ON task_conversation_child_exports WHEN EXISTS (SELECT 1 FROM task_agent_conversations c
                JOIN task_agents a ON a.id = c.agent_id
                JOIN tasks t ON t.id = a.task_id
                WHERE c.id = NEW.conversation_id AND t.archived_at IS NOT NULL)
             BEGIN SELECT RAISE(ABORT, 'tasks.archived'); END;
CREATE INDEX tasks_pending_deploy ON tasks (project_id, merged_at)
         WHERE merged_at IS NOT NULL AND merge_commit_sha IS NOT NULL;
CREATE TRIGGER task_conversation_exports_metadata_insert BEFORE INSERT ON task_conversation_exports WHEN NEW.envelope_version < 1 OR (NEW.status = 'incomplete' AND NEW.reason IS NULL)
             BEGIN SELECT RAISE(ABORT, 'tasks.export_metadata'); END;
CREATE TRIGGER task_conversation_exports_metadata_update BEFORE UPDATE ON task_conversation_exports WHEN NEW.envelope_version < 1 OR (NEW.status = 'incomplete' AND NEW.reason IS NULL)
             BEGIN SELECT RAISE(ABORT, 'tasks.export_metadata'); END;
CREATE TRIGGER task_conversation_child_exports_metadata_insert BEFORE INSERT ON task_conversation_child_exports WHEN NEW.envelope_version < 1 OR (NEW.status = 'incomplete' AND NEW.reason IS NULL)
             BEGIN SELECT RAISE(ABORT, 'tasks.export_metadata'); END;
CREATE TRIGGER task_conversation_child_exports_metadata_update BEFORE UPDATE ON task_conversation_child_exports WHEN NEW.envelope_version < 1 OR (NEW.status = 'incomplete' AND NEW.reason IS NULL)
             BEGIN SELECT RAISE(ABORT, 'tasks.export_metadata'); END;
CREATE INDEX task_attention_events_task ON task_attention_events (task_id, id);
CREATE INDEX task_attention_events_flagged ON task_attention_events (flagged_at);
CREATE INDEX task_attention_events_open ON task_attention_events (task_id) WHERE cleared_at IS NULL;
CREATE TRIGGER tasks_attention_inserted AFTER INSERT ON tasks
         WHEN NEW.parent_id IS NULL AND NEW.attention_reason IS NOT NULL
         BEGIN
             INSERT INTO task_attention_events (task_id, reason, message, flagged_at, cleared_at)
             VALUES (NEW.id, NEW.attention_reason, NEW.attention_message,
                     coalesce(NEW.attention_since, NEW.updated_at), NEW.ended_at);
         END;
CREATE TRIGGER tasks_attention_changed AFTER UPDATE OF attention_reason, ended_at ON tasks
         WHEN NEW.parent_id IS NULL
             AND (OLD.attention_reason IS NOT NEW.attention_reason
                  OR (OLD.ended_at IS NULL AND NEW.ended_at IS NOT NULL))
         BEGIN
             UPDATE task_attention_events SET cleared_at = coalesce(NEW.ended_at, NEW.updated_at)
             WHERE task_id = NEW.id AND cleared_at IS NULL;
             INSERT INTO task_attention_events (task_id, reason, message, flagged_at, cleared_at)
             SELECT NEW.id, NEW.attention_reason, NEW.attention_message, NEW.updated_at, NEW.ended_at
             WHERE NEW.attention_reason IS NOT NULL AND OLD.attention_reason IS NOT NEW.attention_reason;
         END;
CREATE TRIGGER tasks_attention_message AFTER UPDATE OF attention_message ON tasks
         WHEN NEW.parent_id IS NULL AND NEW.attention_reason IS NOT NULL
             AND OLD.attention_reason IS NEW.attention_reason AND OLD.attention_message IS NOT NEW.attention_message
         BEGIN
             UPDATE task_attention_events SET message = NEW.attention_message
             WHERE task_id = NEW.id AND cleared_at IS NULL;
         END;
CREATE UNIQUE INDEX task_main_repairs_active
         ON task_main_repairs (project_id, base_branch, check_name) WHERE finished_at IS NULL;
CREATE INDEX task_first_ci_project ON task_first_ci (project_id, recorded_at);
CREATE INDEX project_external_domains_domain ON project_external_domains (domain);
CREATE INDEX project_app_bundle_ids_bundle_id ON project_app_bundle_ids (bundle_id);
CREATE TRIGGER release_manifests_immutable BEFORE UPDATE ON release_manifests
            BEGIN SELECT RAISE(ABORT, 'release_manifest.immutable'); END;
CREATE UNIQUE INDEX conn_node_held_sessions_subject
         ON conn_node_held_sessions (subject) WHERE subject IS NOT NULL;
CREATE INDEX annotations_owner ON annotations (owner_environment_id, owner_thread_id, project_id, number);
CREATE INDEX annotations_claimant ON annotations (claimant_thread_id) WHERE claimant_thread_id IS NOT NULL;
CREATE INDEX annotations_task ON annotations (task_id, attempt_id) WHERE task_id IS NOT NULL;
CREATE INDEX annotations_attempt ON annotations (attempt_id) WHERE attempt_id IS NOT NULL;
CREATE INDEX annotations_instance ON annotations (instance_id) WHERE instance_id IS NOT NULL;
CREATE INDEX annotation_requests_capture ON annotation_requests (capture_environment_id, capture_id);
CREATE INDEX annotation_changes_owner ON annotation_changes (owner_environment_id, owner_thread_id, seq);
CREATE INDEX annotation_changes_time ON annotation_changes (changed_at);
CREATE INDEX task_brief_reviews_version ON task_brief_reviews (task_id, version, id);
CREATE INDEX task_submissions_task ON task_submissions (task_id);
CREATE INDEX task_project_reservations_task ON task_project_reservations (task_id);
CREATE INDEX task_annotation_batches_held ON task_annotation_batches (task_id, route);
CREATE INDEX task_published_revisions_task ON task_published_revisions (task_id, id);
CREATE UNIQUE INDEX conn_environments_node_remote_control_port
         ON conn_environments (node, remote_control_port) WHERE remote_control_port IS NOT NULL;
CREATE INDEX task_dependencies_blocker ON task_dependencies (blocker_id);
CREATE VIEW task_starts AS
         SELECT task_id, name, start_requested_at, start_policy, waiting_code, waiting_message, waiting_since,
                queued_at, instance_id, host, slot_taken_at, 1 AS reserved FROM task_instances
         UNION ALL
         SELECT task_id, name, start_requested_at, start_policy, waiting_code, waiting_message, waiting_since,
                queued_at, NULL, NULL, NULL, 0 FROM task_start_queue;
CREATE INDEX idx_release_pipelines_repo_enabled
            ON release_pipelines (repository, enabled);
CREATE UNIQUE INDEX tool_preferences_scope ON tool_preferences(platform, ifnull(node, ''));
CREATE UNIQUE INDEX tasks_number ON tasks (project_id, number);
CREATE TRIGGER nodes_insert_reserved_name BEFORE INSERT ON nodes
     WHEN EXISTS (SELECT 1 FROM hub_rename WHERE lower(reserved_name) = lower(NEW.name))
     BEGIN SELECT RAISE(ABORT, 'node.name_reserved'); END;
CREATE TRIGGER nodes_update_reserved_name BEFORE UPDATE OF name ON nodes
     WHEN EXISTS (SELECT 1 FROM hub_rename WHERE lower(reserved_name) = lower(NEW.name))
     BEGIN SELECT RAISE(ABORT, 'node.name_reserved'); END;
CREATE UNIQUE INDEX hub_release_active ON hub_releases (1) WHERE outcome IN ('queued', 'running');
CREATE TRIGGER operations_insert_hub_rename BEFORE INSERT ON operations
     WHEN NEW.status IN ('queued', 'running') AND EXISTS (
         SELECT 1 FROM hub_rename WHERE paused = 1 AND (
             NEW.node = current_name OR NEW.kind IN ('node.role_relocate', 'hub.release')
             OR EXISTS (SELECT 1 FROM json_tree(CASE WHEN json_valid(NEW.params) THEN NEW.params ELSE '{}' END)
                        WHERE atom = current_name)))
     BEGIN SELECT RAISE(ABORT, 'hub_rename.in_progress'); END;
CREATE UNIQUE INDEX task_maintenance_rounds_active
         ON task_maintenance_rounds (project_id) WHERE finished_at IS NULL;
CREATE INDEX task_turn_failures_failed ON task_turn_failures (failed_at);
CREATE INDEX task_turn_failures_event ON task_turn_failures (attention_event_id)
         WHERE attention_event_id IS NOT NULL;
DELETE FROM "sqlite_sequence";
INSERT INTO "sqlite_sequence" VALUES('migrations',163);
INSERT INTO "sqlite_sequence" VALUES('tools',2);
INSERT INTO "sqlite_sequence" VALUES('task_attention_events',0);
INSERT INTO "sqlite_sequence" VALUES('task_main_repairs',0);
INSERT INTO "sqlite_sequence" VALUES('task_brief_versions',0);
INSERT INTO "sqlite_sequence" VALUES('task_brief_reviews',0);
INSERT INTO "sqlite_sequence" VALUES('task_published_revisions',0);
COMMIT;
