//! Every column that holds a secret, encrypted with `APP_KEY` (laravel-rust's `Encrypted<T>`), and
//! the re-encryption a key rotation needs.
//!
//! A rotation sets a new `APP_KEY` and moves the old one to `APP_PREVIOUS_KEYS`. Values encrypted
//! with the old key still read. When the Gateway starts, [`reencrypt`] writes each of them again
//! under the current key; after that start the old key can leave `APP_PREVIOUS_KEYS`.

use laravel::crypt::Encryptable;
use serde_json::Value;

use super::{Encrypted, Result, encrypt, sql};

/// One encrypted column: the query that reads `(rowid, value)` and the one that writes a value
/// back by rowid.
struct Column {
    name: &'static str,
    select: &'static str,
    update: &'static str,
}

/// Database server admin passwords, added after the baseline, so the encrypt-secrets migration never saw them.
const ADMIN: Column = Column {
    name: "database_servers.root_password",
    select: "SELECT rowid, root_password FROM database_servers WHERE root_password IS NOT NULL",
    update: "UPDATE database_servers SET root_password = ?2 WHERE rowid = ?1",
};

/// Schedule commands and the commands of setup, dev deploy, teardown and production deploy steps, encrypted after the
/// baseline.
const LATER_TEXT: [Column; 5] = [
    Column {
        name: "project_setup_steps.command",
        select: "SELECT rowid, command FROM project_setup_steps",
        update: "UPDATE project_setup_steps SET command = ?2 WHERE rowid = ?1",
    },
    Column {
        name: "instance_deploy_steps.command",
        select: "SELECT rowid, command FROM instance_deploy_steps",
        update: "UPDATE instance_deploy_steps SET command = ?2 WHERE rowid = ?1",
    },
    Column {
        name: "schedules.command",
        select: "SELECT rowid, command FROM schedules",
        update: "UPDATE schedules SET command = ?2 WHERE rowid = ?1",
    },
    Column {
        name: "project_dev_deploy_steps.command",
        select: "SELECT rowid, command FROM project_dev_deploy_steps",
        update: "UPDATE project_dev_deploy_steps SET command = ?2 WHERE rowid = ?1",
    },
    Column {
        name: "project_teardown_steps.command",
        select: "SELECT rowid, command FROM project_teardown_steps",
        update: "UPDATE project_teardown_steps SET command = ?2 WHERE rowid = ?1",
    },
];

/// Project schedule specs, which hold commands, added after the baseline.
const LATER_JSON: Column = Column {
    name: "project_schedules.spec",
    select: "SELECT rowid, spec FROM project_schedules",
    update: "UPDATE project_schedules SET spec = ?2 WHERE rowid = ?1",
};

/// The text columns: database passwords, WebSocket app secrets and Instance `.env` values.
const TEXT: [Column; 4] = [
    Column {
        name: "database_connections.password",
        select: "SELECT rowid, password FROM database_connections",
        update: "UPDATE database_connections SET password = ?2 WHERE rowid = ?1",
    },
    Column {
        name: "database_users.password",
        select: "SELECT rowid, password FROM database_users",
        update: "UPDATE database_users SET password = ?2 WHERE rowid = ?1",
    },
    Column {
        name: "websocket_apps.secret",
        select: "SELECT rowid, secret FROM websocket_apps",
        update: "UPDATE websocket_apps SET secret = ?2 WHERE rowid = ?1",
    },
    Column {
        name: "instance_environment.value",
        select: "SELECT rowid, value FROM instance_environment",
        update: "UPDATE instance_environment SET value = ?2 WHERE rowid = ?1",
    },
];

/// The GitHub App's private key and webhook secret, added after the baseline.
const GITHUB_APP: [Column; 2] = [
    Column {
        name: "github_app.private_key",
        select: "SELECT rowid, private_key FROM github_app",
        update: "UPDATE github_app SET private_key = ?2 WHERE rowid = ?1",
    },
    Column {
        name: "github_app.webhook_secret",
        select: "SELECT rowid, webhook_secret FROM github_app WHERE webhook_secret IS NOT NULL",
        update: "UPDATE github_app SET webhook_secret = ?2 WHERE rowid = ?1",
    },
];

/// The secrets of running Operations, added after the baseline too.
const OPERATION: Column = Column {
    name: "operation_secrets.payload",
    select: "SELECT rowid, payload FROM operation_secrets",
    update: "UPDATE operation_secrets SET payload = ?2 WHERE rowid = ?1",
};

/// Encrypted idempotency verifiers for endpoints that accept secret fields.
const IDEMPOTENCY_VERIFIER: Column = Column {
    name: "operation_idempotency_keys.secret_verifier",
    select: "SELECT rowid, secret_verifier FROM operation_idempotency_keys WHERE secret_verifier IS NOT NULL",
    update: "UPDATE operation_idempotency_keys SET secret_verifier = ?2 WHERE rowid = ?1",
};

/// Signed apt repository logins, added after the baseline.
const APT_AUTH: Column = Column {
    name: "apt_repositories.auth",
    select: "SELECT rowid, auth FROM apt_repositories WHERE auth IS NOT NULL",
    update: "UPDATE apt_repositories SET auth = ?2 WHERE rowid = ?1",
};

/// The JSON columns: Process and Project process specs, which hold environment values.
const JSON: [Column; 2] = [
    Column {
        name: "processes.spec",
        select: "SELECT rowid, spec FROM processes",
        update: "UPDATE processes SET spec = ?2 WHERE rowid = ?1",
    },
    Column {
        name: "project_processes.spec",
        select: "SELECT rowid, spec FROM project_processes",
        update: "UPDATE project_processes SET spec = ?2 WHERE rowid = ?1",
    },
];

/// Encrypts again, with the current key, every value a key in `APP_PREVIOUS_KEYS` encrypted.
/// Answers how many values it wrote. A value no key decrypts fails the whole run.
pub async fn reencrypt() -> Result<usize> {
    laravel::db::transaction(async |_| {
        let mut written = ADMIN.reencrypt::<String>().await?;
        written += IDEMPOTENCY_VERIFIER.reencrypt::<String>().await?;
        written += LATER_JSON.reencrypt::<Value>().await?;
        written += OPERATION.reencrypt::<Value>().await?;
        written += APT_AUTH.reencrypt::<Value>().await?;
        for column in TEXT.iter().chain(&LATER_TEXT).chain(&GITHUB_APP) {
            written += column.reencrypt::<String>().await?;
        }
        for column in &JSON {
            written += column.reencrypt::<Value>().await?;
        }
        Ok(written)
    })
    .await
}

impl Column {
    async fn reencrypt<T: Encryptable>(&self) -> Result<usize> {
        let mut written = 0;
        for row in sql(self.select)?.select().await? {
            let rowid: i64 = row.try_get(0)?;
            let value: Encrypted<T> = row
                .try_get(1)
                .map_err(|err| err.context(format!("decrypt {}", self.name)))?;
            if value.uses_previous_key() {
                sql(self.update)?
                    .bind(rowid)
                    .bind(&encrypt(value.into_inner()).await?)
                    .update()
                    .await?;
                written += 1;
            }
        }
        Ok(written)
    }
}

/// The encrypt-secrets migration, which a test runs by hand on plain rows.
#[cfg(test)]
#[expect(
    clippy::duplicate_mod,
    reason = "migrations! embeds the file too; the test runs it by hand on plain rows"
)]
#[path = "../../database/migrations/2026_12_07_000001_encrypt_secrets.rs"]
mod encrypt_migration;

/// The migration that encrypts setup step commands, which a test runs by hand on plain rows.
#[cfg(test)]
#[expect(
    clippy::duplicate_mod,
    reason = "migrations! embeds the file too; the test runs it by hand on plain rows"
)]
#[path = "../../database/migrations/2026_12_07_061500_encrypt_setup_step_commands.rs"]
mod setup_step_migration;

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use laravel::Application;
    use laravel::config::Env;
    use laravel::crypt::{Cipher, Encrypter};
    use serde_json::{Map, json};

    use super::*;
    use crate::db::{self, databases as ddb, instances as idb, processes as pdb, projects};

    use super::{encrypt_migration, setup_step_migration};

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
        for column in TEXT.iter().chain(&JSON) {
            for row in sql(column.select).unwrap().select().await.unwrap() {
                out.push(row.try_get::<String>(1).unwrap());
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

    #[laravel::test(app = crate::app::testing)]
    async fn the_migration_encrypts_plain_rows() {
        write_secrets().await;
        // Put the rows back to plain text, as the baseline stored them.
        let plain = read_back().await;
        for (i, column) in TEXT.iter().chain(&JSON).enumerate() {
            let text = if i < TEXT.len() {
                plain[i].clone()
            } else {
                json!({"command": ["x"], "environment": {"API_KEY": plain[i]}}).to_string()
            };
            sql(column.update)
                .unwrap()
                .bind(1_i64)
                .bind(text)
                .update()
                .await
                .unwrap();
        }
        assert!(stored().await.iter().any(|v| v.contains(PLAIN[0])));
        laravel::db::transaction(async |tx| encrypt_migration::migrate(tx).await)
            .await
            .unwrap();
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
            let raw: String = sql(ADMIN.select).unwrap().select().await.unwrap()[0]
                .try_get(1)
                .unwrap();
            assert!(!raw.contains("admin-plain"));
            let op = crate::operations::record("n1", "database_user.create", json!({}))
                .await
                .unwrap();
            db::put_operation_secret(op.id, &json!({"password": "intent-plain"}))
                .await
                .unwrap();
            let raw: String = sql(OPERATION.select).unwrap().select().await.unwrap()[0]
                .try_get(1)
                .unwrap();
            assert!(!raw.contains("intent-plain"));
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
            let raw: String = sql(GITHUB_APP[0].select).unwrap().select().await.unwrap()[0]
                .try_get(1)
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
            // Every column, the server's admin password, the running Operation's secret and the GitHub App's key and
            // webhook secret.
            assert_eq!(reencrypt().await.unwrap(), PLAIN.len() + 4);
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
            let op = db::running_operations().await.unwrap().remove(0);
            assert_eq!(
                db::operation_secret(op.id).await.unwrap(),
                Some(json!({"password": "intent-plain"}))
            );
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
            let raw: String = sql(APT_AUTH.select).unwrap().select().await.unwrap()[0]
                .try_get(1)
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

    /// The setup steps' plain commands, as earlier Gateways stored them, are encrypted by their migration.
    #[laravel::test(app = crate::app::testing)]
    async fn the_migration_encrypts_plain_setup_step_commands() {
        let p = crate::db::instances::tests::project("shop").await;
        let steps = vec![crate::db::instances::SetupStep {
            name: "seed".into(),
            command: "php artisan db:seed --token=plain-step-secret".into(),
            timeout_seconds: 10,
            inputs: Vec::new(),
        }];
        crate::db::instances::save_setup_steps(p, &steps)
            .await
            .unwrap();
        sql("UPDATE project_setup_steps SET command = ?1")
            .unwrap()
            .bind(steps[0].command.clone())
            .update()
            .await
            .unwrap();
        let raw = || async {
            sql("SELECT command FROM project_setup_steps")
                .unwrap()
                .select()
                .await
                .unwrap()[0]
                .try_get::<String>(0)
                .unwrap()
        };
        assert!(raw().await.contains("plain-step-secret"));
        laravel::db::transaction(async |tx| setup_step_migration::migrate(tx).await)
            .await
            .unwrap();
        assert!(!raw().await.contains("plain-step-secret"));
        assert_eq!(crate::db::instances::setup_steps(p).await.unwrap(), steps);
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
                instance_id: i,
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
