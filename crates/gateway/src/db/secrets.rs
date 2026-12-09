//! Every column that holds a secret, encrypted with `APP_KEY` (laravel-rust's `Encrypted<T>`), and
//! the re-encryption a key rotation needs.
//!
//! A rotation sets a new `APP_KEY` and moves the old one to `APP_PREVIOUS_KEYS`. Values encrypted
//! with the old key still read. When the Gateway starts, [`reencrypt`] writes each of them again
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
    EncryptedTable::new("database_connections", &[Text("password")]),
    EncryptedTable::new("database_users", &[Text("password")]),
    EncryptedTable::new("websocket_apps", &[Text("secret")]),
    EncryptedTable::new("instance_environment", &[Text("value")]),
    EncryptedTable::new("project_setup_steps", &[Text("command")]),
    EncryptedTable::new("instance_deploy_steps", &[Text("command")]),
    EncryptedTable::new("schedules", &[Text("command")]),
    EncryptedTable::new("project_dev_deploy_steps", &[Text("command")]),
    EncryptedTable::new("project_teardown_steps", &[Text("command")]),
    EncryptedTable::new("github_app", &[Text("private_key"), Text("webhook_secret")]),
    EncryptedTable::new("fleet_ca", &[Text("private_key")]),
    EncryptedTable::new("node_pki", &[Text("private_key")]),
    EncryptedTable::new("project_schedules", &[Json("spec")]),
    EncryptedTable::new("apt_repositories", &[Json("auth")]),
    EncryptedTable::new("processes", &[Json("spec")]),
    EncryptedTable::new("project_processes", &[Json("spec")]),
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use chrono::Utc;
    use laravel::Application;
    use laravel::config::Env;
    use laravel::crypt::{Cipher, Encrypter};
    use serde_json::{Map, Value, json};

    use super::*;
    use crate::db::{
        self, Encrypted, databases as ddb, encrypt, instances as idb, processes as pdb, projects,
        sql,
    };

    #[laravel::test(app = crate::app::testing)]
    async fn rotation_covers_every_encrypted_column_in_the_schema() {
        let tables =
            sql("SELECT name, sql FROM sqlite_schema WHERE type = 'table' AND sql IS NOT NULL")
                .unwrap()
                .select()
                .await
                .unwrap();
        let mut expected = BTreeMap::new();
        for table in tables {
            let name: String = table.try_get(0).unwrap();
            let ddl: String = table.try_get(1).unwrap();
            for line in ddl.lines() {
                if let Some((definition, annotation)) = line.split_once("/* Encrypted<") {
                    let column = definition.split_whitespace().next().unwrap();
                    let (kind, _) = annotation.split_once("> */").unwrap();
                    expected.insert(format!("{name}.{column}"), kind.to_owned());
                }
            }
        }
        let tables = CORE_TABLES.iter().chain(
            crate::extensions::registry()
                .iter()
                .flat_map(|extension| extension.encrypted_tables()),
        );
        let mut registered = BTreeMap::new();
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

    /// Each secret column with a distinct plain value, written through the Gateway's own code.
    const PLAIN: [&str; 6] = [
        "db-password-plain",
        "user-password-plain",
        "ws-secret-plain",
        "env-app-key-plain",
        "process-env-plain",
        "project-env-plain",
    ];

    /// Writes one row per secret column through the Gateway's code. Answers the database slug.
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
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let instance = idb::insert(
            &idb::NewInstance {
                project_id: project.id,
                node: "n1".into(),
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
        ] {
            for row in sql(select).unwrap().select().await.unwrap() {
                out.push(row.try_get::<String>(0).unwrap());
            }
        }
        out
    }

    /// The plain values, read back through the Gateway's code.
    async fn read_back() -> Vec<String> {
        let d = ddb::get_database("shop").await.unwrap().unwrap();
        let user = ddb::list_users(d.id).await.unwrap().remove(0);
        let app = db::websockets::get("chat").await.unwrap().unwrap();
        let instance = idb::by_name(1, idb::DEFAULT).await.unwrap().unwrap();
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

    #[laravel::test(app = crate::app::testing)]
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

    /// A Gateway on a database file with these keys.
    fn gateway(path: &std::path::Path, key: &str, previous: Option<&str>) -> Application {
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
    fn analytics_credentials_and_runtime_secrets_rotate_while_the_extension_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let values = [
            "fixture-api-key",
            "fixture-app-secret",
            "fixture-postgres",
            "fixture-clickhouse",
        ];
        let first = gateway(&path, &old, None);
        laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            sql("INSERT INTO analytics_credentials (id, api_key) VALUES (1, ?1)")
                .unwrap()
                .bind(encrypt(values[0].to_owned()).await.unwrap())
                .statement()
                .await
                .unwrap();
            sql("INSERT INTO analytics_runtime
                 (node, version, image, secret_key_base, postgres_password, clickhouse_password)
                 VALUES ('services', '3.2.1', 'fixture-image', ?1, ?2, ?3)")
            .unwrap()
            .bind(encrypt(values[1].to_owned()).await.unwrap())
            .bind(encrypt(values[2].to_owned()).await.unwrap())
            .bind(encrypt(values[3].to_owned()).await.unwrap())
            .statement()
            .await
            .unwrap();
        }));

        let rotated = gateway(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert!(!db::extensions::is_enabled("analytics").await.unwrap());
            assert_eq!(reencrypt().await.unwrap(), values.len());
        }));

        let after = gateway(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            let row = sql(
                "SELECT api_key, secret_key_base, postgres_password, clickhouse_password
                           FROM analytics_credentials CROSS JOIN analytics_runtime",
            )
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .unwrap();
            for (index, plaintext) in values.into_iter().enumerate() {
                assert_ne!(row.try_get::<String>(index).unwrap(), plaintext);
                assert_eq!(
                    row.try_get::<Encrypted<String>>(index)
                        .unwrap()
                        .into_inner(),
                    plaintext
                );
            }
        }));
    }

    #[test]
    fn metrics_credentials_rotate_while_the_extension_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let values = ["fixture-admin", "fixture-password", "fixture-pending"];
        let first = gateway(&path, &old, None);
        laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            sql("INSERT INTO metrics_credentials (id, username, password) VALUES (1, ?1, ?2)")
                .unwrap()
                .bind(encrypt(values[0].to_owned()).await.unwrap())
                .bind(encrypt(values[1].to_owned()).await.unwrap())
                .statement()
                .await
                .unwrap();
            sql("INSERT INTO metrics_pending_password (id, password) VALUES (1, ?1)")
                .unwrap()
                .bind(encrypt(values[2].to_owned()).await.unwrap())
                .statement()
                .await
                .unwrap();
        }));

        let rotated = gateway(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert!(!db::extensions::is_enabled("metrics").await.unwrap());
            assert_eq!(reencrypt().await.unwrap(), values.len());
        }));

        let after = gateway(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            let row = sql("SELECT c.username, c.password, p.password
                 FROM metrics_credentials c JOIN metrics_pending_password p USING (id)")
            .unwrap()
            .select_one()
            .await
            .unwrap()
            .unwrap();
            for (index, plaintext) in values.into_iter().enumerate() {
                assert_ne!(row.try_get::<String>(index).unwrap(), plaintext);
                assert_eq!(
                    row.try_get::<Encrypted<String>>(index)
                        .unwrap()
                        .into_inner(),
                    plaintext
                );
            }
        }));
    }

    #[test]
    fn vault_credentials_rotate_while_the_extension_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let values = [
            "https://vault.fixture.test",
            "fixture@vault.fixture.test",
            "fixture-id",
            "fixture-client-secret",
            "fixture-master-password",
            "00000000-0000-0000-0000-000000000001",
        ];
        let first = gateway(&path, &old, None);
        laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            let mut query = sql(
                "INSERT INTO vault_setups (id, url, account, client_id, client_secret, master_password, collection_id)
                 VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6)",
            ).unwrap();
            for value in values {
                query = query.bind(encrypt(value.to_owned()).await.unwrap());
            }
            query.statement().await.unwrap();
        }));

        let rotated = gateway(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert!(!db::extensions::is_enabled("vault").await.unwrap());
            assert_eq!(reencrypt().await.unwrap(), values.len());
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        let after = gateway(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            let row = sql("SELECT url, account, client_id, client_secret, master_password, collection_id FROM vault_setups")
                .unwrap().select_one().await.unwrap().unwrap();
            for (index, plaintext) in values.into_iter().enumerate() {
                let ciphertext: String = row.try_get(index).unwrap();
                assert_ne!(ciphertext, plaintext);
                assert_eq!(row.try_get::<Encrypted<String>>(index).unwrap().into_inner(), plaintext);
            }
        }));
    }

    #[test]
    fn ai_router_credentials_rotate_while_the_extension_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let first = gateway(&path, &old, None);
        laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            sql("INSERT INTO ai_router_setups (id, router_url, management_key, client_key, created_at, updated_at)
                 VALUES (1, 'https://router.example.test', ?1, ?2, 't', 't')")
                .unwrap()
                .bind(encrypt("fixture-management".to_owned()).await.unwrap())
                .bind(encrypt("fixture-client".to_owned()).await.unwrap())
                .statement()
                .await
                .unwrap();
        }));

        let rotated = gateway(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert!(!db::extensions::is_enabled("ai-router").await.unwrap());
            assert_eq!(reencrypt().await.unwrap(), 2);
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        let after = gateway(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            let row = sql("SELECT management_key, client_key FROM ai_router_setups")
                .unwrap()
                .select_one()
                .await
                .unwrap()
                .unwrap();
            for (index, secret) in [(0, "fixture-management"), (1, "fixture-client")] {
                assert_eq!(
                    row.try_get::<Encrypted<String>>(index)
                        .unwrap()
                        .into_inner(),
                    secret
                );
            }
        }));
    }

    #[test]
    fn documents_credentials_rotate_while_the_extension_is_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let first = gateway(&path, &old, None);
        laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            sql("INSERT INTO project_document_storages
                 (id, endpoint, region, bucket, access_key_id, secret_access_key, updated_at)
                 VALUES (1, 'https://s3.example.test', 'us-east-1', 'documents', ?1, ?2, 't')")
            .unwrap()
            .bind(encrypt("fixture-access-key".to_owned()).await.unwrap())
            .bind(encrypt("fixture-secret-key".to_owned()).await.unwrap())
            .statement()
            .await
            .unwrap();
        }));

        let rotated = gateway(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert!(!db::extensions::is_enabled("documents").await.unwrap());
            assert_eq!(reencrypt().await.unwrap(), 2);
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        let after = gateway(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            let row = sql("SELECT access_key_id, secret_access_key FROM project_document_storages")
                .unwrap()
                .select_one()
                .await
                .unwrap()
                .unwrap();
            for (index, secret) in [(0, "fixture-access-key"), (1, "fixture-secret-key")] {
                assert_ne!(row.try_get::<String>(index).unwrap(), secret);
                assert_eq!(
                    row.try_get::<Encrypted<String>>(index).unwrap().as_ref(),
                    secret
                );
            }
        }));
    }

    const PROBE_SECRETS: [&str; 2] = [
        "SELECT secret, settings FROM probe_secrets",
        "SELECT secret, settings FROM probe_dependent_secrets",
    ];

    async fn rotation_ciphertexts() -> Vec<String> {
        let mut values = vec![
            sql("SELECT private_key FROM github_app")
                .unwrap()
                .scalar::<String>()
                .await
                .unwrap()
                .unwrap(),
        ];
        for select in PROBE_SECRETS {
            let rows = sql(select).unwrap().select().await.unwrap();
            values.push(rows[0].try_get::<String>(0).unwrap());
            values.push(rows[0].try_get::<String>(1).unwrap());
        }
        values
    }

    #[test]
    fn extension_key_rotation_covers_both_switch_states_and_rolls_back_on_bad_ciphertext() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let unknown = Encrypter::generate_key(Cipher::Aes256Cbc);
        let unreadable = Encrypter::new(unknown, Cipher::Aes256Cbc)
            .unwrap()
            .encrypt_string(r#"{"token":"unreadable-fixture-token"}"#)
            .unwrap();
        let settings = json!({"token": "probe-fixture-token"});

        let first = gateway(&path, &old, None);
        laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            let registry = crate::extensions::registry();
            let switches = db::extensions::Store;
            registry.enable("probe", &switches).await.unwrap();
            registry.enable("probe-dependent", &switches).await.unwrap();
            for insert in [
                "INSERT INTO probe_secrets (secret, settings) VALUES (?1, ?2)",
                "INSERT INTO probe_dependent_secrets (secret, settings) VALUES (?1, ?2)",
            ] {
                sql(insert)
                    .unwrap()
                    .bind(encrypt("probe-fixture-secret".to_owned()).await.unwrap())
                    .bind(encrypt(settings.clone()).await.unwrap())
                    .statement()
                    .await
                    .unwrap();
            }
            registry
                .disable("probe-dependent", &switches)
                .await
                .unwrap();
            assert!(
                db::github::insert_app(&github_identity(), "app-key-plain", None, Utc::now())
                    .await
                    .unwrap()
            );
        }));

        let rotated = gateway(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert_eq!(db::extensions::enabled().await.unwrap(), ["probe"]);
            let good: String = sql(PROBE_SECRETS[1])
                .unwrap()
                .select()
                .await
                .unwrap()[0]
                .try_get(1)
                .unwrap();
            let update = "UPDATE probe_dependent_secrets SET settings = ?1";
            sql(update)
                .unwrap()
                .bind(&unreadable)
                .statement()
                .await
                .unwrap();

            let before = rotation_ciphertexts().await;
            let error = reencrypt().await.unwrap_err();
            assert_eq!(
                error.to_string(),
                "rotate keys for probe-dependent: could not decrypt probe_dependent_secrets.settings"
            );
            assert_eq!(rotation_ciphertexts().await, before);

            sql(update).unwrap().bind(good).statement().await.unwrap();
            assert_eq!(reencrypt().await.unwrap(), 5);
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        let after = gateway(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            assert_eq!(db::extensions::enabled().await.unwrap(), ["probe"]);
            for select in PROBE_SECRETS {
                let rows = sql(select).unwrap().select().await.unwrap();
                let secret: Encrypted<String> = rows[0].try_get(0).unwrap();
                let stored_settings: Encrypted<Value> = rows[0].try_get(1).unwrap();
                assert_eq!(secret.as_str(), "probe-fixture-secret");
                assert_eq!(stored_settings.into_inner(), settings);
            }
            let app = db::github::app().await.unwrap().unwrap();
            assert_eq!(app.private_key.as_str(), "app-key-plain");
        }));
    }

    #[test]
    fn held_conn_tokens_move_to_the_new_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gateway.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let first = gateway(&path, &old, None);
        let instance = laravel::testing::__run(first.scope(async || {
            crate::app::migrate().await.unwrap();
            let now = Utc::now();
            for node in ["host", "phone", "desktop"] {
                db::insert_node(node, node, &[], now).await.unwrap();
            }
            let id =
                crate::api::instances::tests::instance_on("host", "shop", "laravel-app", "active")
                    .await;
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

        let rotated = gateway(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert_eq!(reencrypt().await.unwrap(), 2);
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        let after = gateway(&path, &new, None);
        laravel::testing::__run(after.scope(async || {
            let held = db::conn::open(instance, "phone").await.unwrap().unwrap();
            assert_eq!(held.token.as_deref(), Some("conn-fixture-token"));
            let issuing = db::conn::open(instance, "desktop").await.unwrap().unwrap();
            assert!(issuing.token.is_none());
        }));
    }

    #[test]
    fn a_rotated_key_still_reads_and_the_values_move_to_the_new_key() {
        let dir = std::env::temp_dir().join(format!("orbit-gateway-rotate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);

        let first = gateway(&path, &old, None);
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
                    Some("hook-plain"),
                    chrono::Utc::now()
                )
                .await
                .unwrap()
            );
            let raw: String = sql("SELECT private_key FROM github_app")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
            assert!(!raw.contains("app-key-plain"));
        }));

        // The new key alone cannot read what the old key wrote.
        let without_old = gateway(&path, &new, None);
        laravel::testing::__run(without_old.scope(async || {
            assert!(ddb::get_database("shop").await.is_err());
        }));

        // With the old key in APP_PREVIOUS_KEYS every value reads, and start-up moves each one.
        let rotated = gateway(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert_eq!(read_back().await, PLAIN);
            // Every column, the server's admin password and the GitHub App's key and webhook secret.
            assert_eq!(reencrypt().await.unwrap(), PLAIN.len() + 3);
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        // Now the new key alone reads everything.
        let after = gateway(&path, &new, None);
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
            std::env::temp_dir().join(format!("orbit-gateway-rotate-apt-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);

        let first = gateway(&path, &old, None);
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

        let rotated = gateway(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert_eq!(reencrypt().await.unwrap(), 1);
            assert_eq!(reencrypt().await.unwrap(), 0);
        }));

        let after = gateway(&path, &new, None);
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
            std::env::temp_dir().join(format!("orbit-gateway-rotate-steps-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("gateway.db");
        let old = Encrypter::generate_key(Cipher::Aes256Cbc);
        let new = Encrypter::generate_key(Cipher::Aes256Cbc);
        let first = gateway(&path, &old, None);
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
            let spec = sdb::ProjectScheduleSpec {
                command: "z".into(),
                calendar: "daily".into(),
                timeout_seconds: 1,
            };
            let d = sdb::ProjectSchedule {
                id: "d".into(),
                project_id: p,
                name: "a".into(),
                environments: vec!["development".into()],
                spec,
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
        let rotated = gateway(&path, &new, Some(&old));
        laravel::testing::__run(rotated.scope(async || {
            assert_eq!(reencrypt().await.unwrap(), 5);
        }));
        let after = gateway(&path, &new, None);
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
}
