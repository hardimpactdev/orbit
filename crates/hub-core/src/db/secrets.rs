//! Every column that holds a secret, encrypted with `APP_KEY` (laravel-rust's `Encrypted<T>`), and
//! the re-encryption a key rotation needs.
//!
//! A rotation sets a new `APP_KEY` and moves the old one to `APP_PREVIOUS_KEYS`. Values encrypted
//! with the old key still read. When the Hub starts, [`reencrypt`] writes each of them again
//! under the current key; after that start the old key can leave `APP_PREVIOUS_KEYS`.

use orbit_extension::{
    EncryptedColumn::{Json, Text},
    EncryptedTable,
};

use super::Result;

const CORE_TABLES: &[EncryptedTable] = &[
    EncryptedTable::new("database_servers", &[Text("root_password")]),
    EncryptedTable::new("operation_idempotency_keys", &[Text("secret_verifier")]),
    EncryptedTable::new("conn_held_sessions", &[Text("token")]),
    EncryptedTable::new("conn_node_environments", &[Text("admin_session")]),
    EncryptedTable::new("conn_node_held_sessions", &[Text("token")]),
    EncryptedTable::new("database_connections", &[Text("password")]),
    EncryptedTable::new("database_users", &[Text("password")]),
    EncryptedTable::new("websocket_apps", &[Text("secret")]),
    EncryptedTable::new("instance_environment", &[Text("value")]),
    EncryptedTable::new("instance_unfinished_environments", &[Json("written")]),
    EncryptedTable::new("project_setup_steps", &[Text("command")]),
    EncryptedTable::new("instance_deploy_steps", &[Text("command")]),
    EncryptedTable::new("schedules", &[Text("command")]),
    EncryptedTable::new("project_dev_deploy_steps", &[Text("command")]),
    EncryptedTable::new("project_teardown_steps", &[Text("command")]),
    EncryptedTable::new("github_app", &[Text("private_key"), Text("webhook_secret")]),
    EncryptedTable::new("github_app_oauth", &[Text("client_secret")]),
    EncryptedTable::new(
        "github_user_tokens",
        &[Text("access_token"), Text("refresh_token")],
    ),
    EncryptedTable::new("github_personal_tokens", &[Text("token")]),
    EncryptedTable::new("github_oauth_states", &[Text("pkce_verifier")]),
    EncryptedTable::new("fleet_ca", &[Text("private_key")]),
    EncryptedTable::new("node_pki", &[Text("private_key")]),
    EncryptedTable::new("hub_signing_key", &[Text("private_key")]),
    EncryptedTable::new("project_schedules", &[Json("spec")]),
    EncryptedTable::new("apt_repositories", &[Json("auth")]),
    EncryptedTable::new("processes", &[Json("spec")]),
    EncryptedTable::new("project_processes", &[Json("spec")]),
    EncryptedTable::new("route_edge_caches", &[Text("purge_token")]),
    EncryptedTable::new("acme_zones", &[Text("token")]),
    EncryptedTable::new("acme_accounts", &[Text("credentials")]),
    EncryptedTable::new("issued_certificates", &[Text("private_key")]),
    EncryptedTable::new(
        "release_artifact_storage",
        &[Text("access_key_id"), Text("secret_access_key_ciphertext")],
    ),
];

/// Rewrites values encrypted with previous keys, including data owned by disabled extensions.
/// Returns the number of values rewritten. An unreadable value fails the whole run.
pub async fn reencrypt() -> Result<usize> {
    crate::db::transaction(async |tx| {
        let mut written = 0;
        for table in CORE_TABLES {
            written += table
                .rotate_keys(tx)
                .await
                .map_err(|error| laravel::Error::msg(error.to_string()))?;
        }
        for extension in crate::extensions::registry().iter() {
            written += extension.rotate_keys(tx).await.map_err(|error| {
                laravel::Error::msg(format!("rotate keys for {}: {error}", extension.slug()))
            })?;
        }
        Ok(written)
    })
    .await
}

/// Checks the active schema and every registered extension for untracked encrypted columns.
#[cfg(any(test, feature = "test-fixtures"))]
pub async fn assert_encrypted_columns_registered() {
    let tables = crate::db::sql(
        "SELECT name, sql FROM sqlite_schema WHERE type = 'table' AND sql IS NOT NULL",
    )
    .expect("prepare the schema query")
    .select()
    .await
    .expect("read the schema tables");
    let mut expected = std::collections::BTreeMap::new();
    for table in tables {
        let name: String = table.try_get(0).expect("read the table name");
        let ddl: String = table.try_get(1).expect("read the table definition");
        for line in ddl.lines() {
            if let Some((definition, annotation)) = line.split_once("/* Encrypted<") {
                let column = definition
                    .split_whitespace()
                    .next()
                    .expect("the encrypted column has a name");
                let (kind, _) = annotation
                    .split_once("> */")
                    .expect("the encrypted column annotation is complete");
                expected.insert(format!("{name}.{column}"), kind.to_owned());
            }
        }
    }
    let tables = CORE_TABLES.iter().chain(
        crate::extensions::registry()
            .iter()
            .flat_map(|extension| extension.encrypted_tables()),
    );
    let mut registered = std::collections::BTreeMap::new();
    for table in tables {
        for column in table.columns {
            let (name, kind) = match column {
                Text(name) => (name, "String"),
                Json(name) => (name, "Value"),
                _ => panic!("unknown encrypted column type"),
            };
            assert!(
                registered
                    .insert(format!("{}.{name}", table.name), kind.to_owned())
                    .is_none(),
                "duplicate encrypted column {}.{name}",
                table.name
            );
        }
    }
    assert_eq!(registered, expected);
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use laravel::Application;
    use laravel::config::Env;
    use laravel::crypt::{Cipher, Encrypter};
    use serde_json::{Map, json};

    use super::*;
    use crate::db::{self, databases as ddb, instances as idb, processes as pdb, projects, sql};

    /// Each secret column with a distinct plain value, written through the Hub's own code.
    const PLAIN: [&str; 7] = [
        "db-password-plain",
        "user-password-plain",
        "ws-secret-plain",
        "env-app-key-plain",
        "process-env-plain",
        "project-env-plain",
        "unfinished-env-plain",
    ];

    /// Writes one row per secret column through the Hub's code. Answers the database slug.
    async fn write_secrets() {
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        let server = ddb::upsert_server("pg", "pgsql", "n1", "17", 5433, Utc::now())
            .await
            .unwrap()
            .unwrap();
        let connection = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "shop",
                driver: "pgsql",
                server_id: server,
                database: "shop",
                locale: None,
                username: "shop",
                password: PLAIN[0],
                acl_rules: None,
            },
            Utc::now(),
        )
        .await
        .unwrap()
        .unwrap();
        let user = ddb::User {
            username: "reader".into(),
            password: db::encrypt(PLAIN[1].to_owned()).await.unwrap(),
            read_only: true,
            replication: false,
            created_at: Utc::now(),
        };
        ddb::upsert_user(connection, &user).await.unwrap();
        db::websockets::create("chat", "app-id", "app-key", PLAIN[2], Utc::now())
            .await
            .unwrap()
            .unwrap();
        let project = projects::insert_project(
            &projects::ProjectFields {
                name: "Shop".into(),
                slug: "shop".into(),
                code: "SHP".into(),
                kind: "laravel-app".into(),
                repository_url: Some("https://github.com/a/shop".into()),
                repository_identity: Some("github.com/a/shop".into()),
                source_access: "github_app".into(),
                default_branch: Some("main".into()),
                root: Some("public".into()),
                node: None,
                instructions: None,
                mail: orbit_proto::DevelopmentMail::default(),
                php_version: Some("8.5".into()),
                bun_version: None,
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let instance = idb::insert(
            &idb::NewInstance {
                project_id: project.id,
                node: "n1".into(),
                worker_node: None,
                name: idb::DEFAULT.into(),
                branch: None,
                root: None,
                domain: None,
                source_instance_id: None,
                environment: Map::from_iter([("APP_KEY".into(), json!(PLAIN[3]))]),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let written = db::held_paths::Written {
            side: db::websockets::Side::Web,
            values: Map::from_iter([("DB_PASSWORD".into(), json!(PLAIN[6]))]),
            listener: None,
        };
        db::held_paths::begin(uuid::Uuid::nil(), instance.id, None, &[written], &[])
            .await
            .unwrap();
        let spec = |value: &str| {
            json!({"command": ["x"], "environment": {"API_KEY": value}})
                .as_object()
                .unwrap()
                .clone()
        };
        pdb::insert_process(
            &pdb::NewProcess {
                node: "n1".into(),
                instance_id: Some(instance.id),
                project_process_id: None,
                name: "web".into(),
                runtime: "systemd".into(),
                spec: spec(PLAIN[4]),
                desired_state: "running".into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        projects::save_project_process(
            &projects::ProjectProcess {
                id: "pp1".into(),
                project_id: project.id,
                name: "worker".into(),
                environments: vec!["development".into()],
                spec: spec(PLAIN[5]),
            },
            Utc::now(),
        )
        .await
        .unwrap();
    }

    /// Every stored secret value, as the raw text the database file holds.
    async fn stored() -> Vec<String> {
        let mut out = Vec::new();
        for select in [
            "SELECT password FROM database_connections",
            "SELECT password FROM database_users",
            "SELECT secret FROM websocket_apps",
            "SELECT value FROM instance_environment",
            "SELECT spec FROM processes",
            "SELECT spec FROM project_processes",
            "SELECT written FROM instance_unfinished_environments",
        ] {
            for row in sql(select).unwrap().select().await.unwrap() {
                out.push(row.try_get::<String>(0).unwrap());
            }
        }
        out
    }

    /// The plain values, read back through the Hub's code.
    async fn read_back() -> Vec<String> {
        let d = ddb::get_database("shop").await.unwrap().unwrap();
        let user = ddb::list_users(d.id).await.unwrap().remove(0);
        let app = db::websockets::get("chat").await.unwrap().unwrap();
        let instance = idb::by_name(1, idb::DEFAULT).await.unwrap().unwrap();
        let unfinished = db::held_paths::unfinished(instance.id).await.unwrap();
        let process = pdb::get_process(1).await.unwrap().unwrap();
        let project_process = projects::get_project_process(1, "worker")
            .await
            .unwrap()
            .unwrap();
        vec![
            d.password.as_str().to_owned(),
            user.password.as_str().to_owned(),
            app.secret.as_str().to_owned(),
            instance.environment["APP_KEY"].as_str().unwrap().to_owned(),
            process.spec["environment"]["API_KEY"]
                .as_str()
                .unwrap()
                .to_owned(),
            project_process.spec["environment"]["API_KEY"]
                .as_str()
                .unwrap()
                .to_owned(),
            unfinished[0].written[0].values["DB_PASSWORD"]
                .as_str()
                .unwrap()
                .to_owned(),
        ]
    }

    fn assert_no_plaintext(stored: &[String]) {
        assert_eq!(stored.len(), PLAIN.len());
        for value in stored {
            for plain in PLAIN {
                assert!(!value.contains(plain), "{plain} is stored as plain text");
            }
        }
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn stored_rows_hold_no_plaintext_secret() {
        write_secrets().await;
        assert_no_plaintext(&stored().await);
        assert_eq!(read_back().await, PLAIN);
    }

    fn github_identity() -> db::github::Identity {
        db::github::Identity {
            app_id: 7,
            slug: "orbit".into(),
            name: "Orbit".into(),
            owner: "acme".into(),
            owner_type: db::github::OwnerType::Organization,
            url: "https://github.com/apps/orbit".into(),
        }
    }

    /// A Hub on a database file with these keys.
    fn hub(path: &std::path::Path, key: &str, previous: Option<&str>) -> Application {
        let mut env = vec![("APP_KEY", key.to_owned())];
        if let Some(previous) = previous {
            env.push(("APP_PREVIOUS_KEYS", previous.to_owned()));
        }
        crate::app::configure(
            "127.0.0.1:8080",
            Env::from_iter(env),
            crate::app::sqlite(path.to_str().unwrap()),
        )
        .create()
    }

    #[test]
    fn held_conn_tokens_move_to_the_new_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let first = hub(&path, &old, None);
        let instance = laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            let now = Utc::now();
            for node in ["host", "phone", "desktop"] {
                db::insert_node(node, node, &[], now).await.unwrap();
            }
            let id = crate::testing::instance_on("host", "shop", "laravel-app", "active").await;
            let held = db::conn::insert_issuing(id, "phone", "orbit-held-phone", now)
                .await
                .unwrap();
            db::conn::set_held(held, "session", "conn-fixture-token", now)
                .await
                .unwrap();
            db::conn::insert_issuing(id, "desktop", "orbit-held-desktop", now)
                .await
                .unwrap();
            id
        }));

        let rotated = hub(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert_eq!(reencrypt().await.unwrap(), 2);
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        let after = hub(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            let held = db::conn::open(instance, "phone").await.unwrap().unwrap();
            assert_eq!(held.token.as_deref(), Some("conn-fixture-token"));
            let issuing = db::conn::open(instance, "desktop").await.unwrap().unwrap();
            assert!(issuing.token.is_none());
        }));
    }

    /// The nodes pinned the Hub's public key: a rotation keeps the signing key behind it.
    #[test]
    fn the_hub_signing_key_moves_to_the_new_key_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let first = hub(&path, &old, None);
        let pinned = laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            db::hub_key::public_key().await.unwrap()
        }));

        // The new key alone neither reads the signing key nor makes another.
        let without_old = hub(&path, &new, None);
        laravel::testing::__run(without_old.scope(async || {
            assert!(db::hub_key::public_key().await.is_err());
        }));

        let rotated = hub(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert_eq!(reencrypt().await.unwrap(), 1);
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        let after = hub(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            assert_eq!(db::hub_key::public_key().await.unwrap(), pinned);
            let key = db::hub_key::signing_key().await.unwrap();
            assert_eq!(
                orbit_proto::bulk::parse_hub_key(&pinned),
                Some(key.verifying_key().to_bytes())
            );
        }));
    }

    #[test]
    fn a_rotated_key_still_reads_and_the_values_move_to_the_new_key() {
        let dir = std::env::temp_dir().join(format!("orbit-hub-rotate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);

        let first = hub(&path, &old, None);
        laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            write_secrets().await;
            assert_no_plaintext(&stored().await);
            let admin = ddb::root_password(1, "admin-plain").await.unwrap();
            assert_eq!(admin.as_str(), "admin-plain");
            let raw: String = sql("SELECT root_password FROM database_servers")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
            assert!(!raw.contains("admin-plain"));
            assert!(
                db::github::insert_app(
                    &github_identity(),
                    "app-key-plain",
                    None,
                    None,
                    chrono::Utc::now()
                )
                .await
                .unwrap()
            );
            db::github::set_webhook(
                github_identity().app_id,
                "hook-plain",
                "hooks.example.com",
                1,
                chrono::Utc::now(),
            )
            .await
            .unwrap();
            let raw: String = sql("SELECT private_key FROM github_app")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
            assert!(!raw.contains("app-key-plain"));
        }));

        // The new key alone cannot read what the old key wrote.
        let without_old = hub(&path, &new, None);
        laravel::testing::__run(without_old.scope(async || {
            assert!(ddb::get_database("shop").await.is_err());
        }));

        // With the old key in APP_PREVIOUS_KEYS every value reads, and start-up moves each one.
        let rotated = hub(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert_eq!(read_back().await, PLAIN);
            // Every column, the server's admin password and the GitHub App's key and webhook secret.
            assert_eq!(reencrypt().await.unwrap(), PLAIN.len() + 3);
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        // Now the new key alone reads everything.
        let after = hub(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            assert_eq!(read_back().await, PLAIN);
            // A retry keeps the stored password.
            assert_eq!(
                ddb::root_password(1, "other").await.unwrap().as_str(),
                "admin-plain"
            );
            assert_no_plaintext(&stored().await);
            let app = db::github::app().await.unwrap().unwrap();
            assert_eq!(app.private_key.as_str(), "app-key-plain");
            assert_eq!(app.webhook_secret.unwrap().as_str(), "hook-plain");
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn apt_repository_auth_moves_to_the_new_key() {
        let dir =
            std::env::temp_dir().join(format!("orbit-hub-rotate-apt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);

        let first = hub(&path, &old, None);
        laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
            db::tools::upsert_repository(
                "n1",
                "private-apt",
                &json!({"uris": ["https://apt.example/deb"], "suites": ["stable"], "components": ["main"]}),
                Some(json!({"login": "robot", "password": "apt-secret-plain"})),
                Utc::now(),
            )
            .await
            .unwrap();
            let raw: String = sql("SELECT auth FROM apt_repositories")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
            assert!(!raw.contains("apt-secret-plain"));
        }));

        let rotated = hub(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert_eq!(reencrypt().await.unwrap(), 1);
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        let after = hub(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            let repo = db::tools::find_repository("n1", "private-apt")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                repo.agent_input()["auth"],
                json!({"login": "robot", "password": "apt-secret-plain"})
            );
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The Schedule and step tables' secrets move to a new key too.
    #[test]
    fn schedule_and_step_commands_move_to_the_new_key() {
        use crate::db::{schedules as sdb, steps};
        let dir =
            std::env::temp_dir().join(format!("orbit-hub-rotate-steps-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hub.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let first = hub(&path, &old, None);
        laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            let p = crate::db::instances::tests::project("shop").await;
            let dev = steps::DevDeployStep {
                name: "a".into(),
                command: "x".into(),
                timeout_seconds: 1,
                required: true,
                inputs: Vec::new(),
            };
            steps::save_dev_deploy_steps(p, &[dev]).await.unwrap();
            let down = steps::TeardownStep {
                name: "a".into(),
                command: "y".into(),
                timeout_seconds: 1,
            };
            steps::save_teardown_steps(p, &[down]).await.unwrap();
            let setup = crate::db::instances::SetupStep {
                name: "a".into(),
                command: "v".into(),
                timeout_seconds: 1,
                inputs: Vec::new(),
            };
            crate::db::instances::save_setup_steps(p, &[setup])
                .await
                .unwrap();
            let spec = sdb::ProjectScheduleSpec::Command {
                command: "z".into(),
                calendar: "daily".into(),
                timeout_seconds: 1,
            };
            let d = sdb::ProjectSchedule {
                id: "d".into(),
                project_id: p,
                name: "a".into(),
                environments: vec!["development".into()],
                target_kind: Default::default(),
                enabled: true,
                concurrency: Default::default(),
                spec,
                runs: Default::default(),
            };
            sdb::save_project_schedule(&d, Utc::now()).await.unwrap();
            let i = sdb::tests::instance(p).await;
            let now = Utc::now();
            let s = sdb::Schedule {
                id: "s".into(),
                instance_id: Some(i),
                node: None,
                working_directory: None,
                user: None,
                project_schedule_id: None,
                name: "a".into(),
                calendar: "daily".into(),
                command: "w".into(),
                timeout_seconds: 1,
                desired_timer_state: "disabled".into(),
                status: "active".into(),
                failed_step: None,
                error_code: None,
                created_at: now,
                updated_at: now,
                last_run: sdb::LastRun::default(),
            };
            sdb::save(&s).await.unwrap();
        }));
        let rotated = hub(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert_eq!(reencrypt().await.unwrap(), 5);
        }));
        let after = hub(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            assert_eq!(sdb::get("s").await.unwrap().unwrap().command, "w");
            assert_eq!(steps::teardown_steps(1).await.unwrap()[0].command, "y");
            assert_eq!(
                crate::db::instances::setup_steps(1).await.unwrap()[0].command,
                "v"
            );
        }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A secret that `laravel-rust` 0.3.0 encrypted under this `APP_KEY` still reads after the upgrade, and stays
    /// on the current key so start-up has nothing to move.
    #[test]
    fn a_secret_encrypted_before_the_upgrade_still_reads() {
        const KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
        // `Encrypter::new(KEY, Cipher::Aes256Cbc).encrypt_string("stored-before-0.4.0")` in laravel-rust 0.3.0.
        const STORED: &str = "eyJpdiI6Ikx0eFhla3FmenlZeFplS0ZkT1dkUWc9PSIsInZhbHVlIjoiV2ttZXB4Y21tNlF1cWtmbmJVcVA0MzZEaFRyVThLaUQzOTg3N3R6YU1qWT0iLCJtYWMiOiI0MmRiMjQ5Y2IyYWViY2Y4ZDI3ZjAzZDA3ZWJhODE3MTgyNTU4YTJjOWVlZjJhZTM3MzAzMWYwYWMwZjNkMDEwIiwidGFnIjoiIn0=";
        let dir = tempfile::tempdir().unwrap();
        let app = hub(&dir.path().join("hub.db"), KEY, None);
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            assert!(
                db::github::insert_app(&github_identity(), "placeholder", None, None, Utc::now())
                    .await
                    .unwrap()
            );
            sql("UPDATE github_app SET private_key = ?1")
                .unwrap()
                .bind(STORED)
                .statement()
                .await
                .unwrap();
            let app = db::github::app().await.unwrap().unwrap();
            assert_eq!(app.private_key.as_str(), "stored-before-0.4.0");
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));
    }
}
