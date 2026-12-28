use crate::db::{self, Encrypted, encrypt, secrets::reencrypt, sql};
use chrono::Utc;
use laravel::{
    Application,
    config::Env,
    crypt::{Cipher, Encrypter},
};
use serde_json::{Value, json};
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
fn analytics_credentials_and_runtime_secrets_rotate_while_the_extension_is_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let old = Encrypter::generate_key(Cipher::Aes256Cbc);
    let new = Encrypter::generate_key(Cipher::Aes256Cbc);
    let values = [
        "fixture-api-key",
        "fixture-app-secret",
        "fixture-postgres",
        "fixture-clickhouse",
    ];
    let first = hub(&path, &old, None);
    laravel::testing::__run(first.scope(async || {
        crate::app::migrate().await.unwrap();
        sql("INSERT INTO analytics_credentials (id, api_key) VALUES (1, ?1)")
            .unwrap()
            .bind(encrypt(values[0].to_owned()).await.unwrap())
            .statement()
            .await
            .unwrap();
        orbit_hub_core::testing::ensure_node("services").await;
        sql("INSERT INTO analytics_runtime
             (node, version, image, secret_key_base, postgres_password, clickhouse_password)
             VALUES ((SELECT id FROM nodes WHERE name = 'services'), '3.2.1', 'fixture-image', ?1, ?2, ?3)")
        .unwrap()
        .bind(encrypt(values[1].to_owned()).await.unwrap())
        .bind(encrypt(values[2].to_owned()).await.unwrap())
        .bind(encrypt(values[3].to_owned()).await.unwrap())
        .statement()
        .await
        .unwrap();
    }));

    let rotated = hub(&path, &new, Some(&old));
    laravel::testing::__run(rotated.scope(async || {
        assert!(!db::extensions::is_enabled("analytics").await.unwrap());
        assert_eq!(reencrypt().await.unwrap(), values.len());
    }));

    let after = hub(&path, &new, None);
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
    let path = dir.path().join("hub.db");
    let old = Encrypter::generate_key(Cipher::Aes256Cbc);
    let new = Encrypter::generate_key(Cipher::Aes256Cbc);
    let values = ["fixture-admin", "fixture-password", "fixture-pending"];
    let first = hub(&path, &old, None);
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

    let rotated = hub(&path, &new, Some(&old));
    laravel::testing::__run(rotated.scope(async || {
        assert!(!db::extensions::is_enabled("metrics").await.unwrap());
        assert_eq!(reencrypt().await.unwrap(), values.len());
    }));

    let after = hub(&path, &new, None);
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
    let path = dir.path().join("hub.db");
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
    let first = hub(&path, &old, None);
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

    let rotated = hub(&path, &new, Some(&old));
    laravel::testing::__run(rotated.scope(async || {
        assert!(!db::extensions::is_enabled("vault").await.unwrap());
        assert_eq!(reencrypt().await.unwrap(), values.len());
        assert_eq!(reencrypt().await.unwrap(), 0);
    }));

    let after = hub(&path, &new, None);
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
    let path = dir.path().join("hub.db");
    let old = Encrypter::generate_key(Cipher::Aes256Cbc);
    let new = Encrypter::generate_key(Cipher::Aes256Cbc);
    let first = hub(&path, &old, None);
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
        sql("INSERT INTO ai_router_node_keys (nats_key, router_key, router_url, management_key, created_at)
             VALUES ('n', ?1, 'https://left.example.test', ?2, 't')")
            .unwrap()
            .bind(encrypt("fixture-node".to_owned()).await.unwrap())
            .bind(encrypt("fixture-left".to_owned()).await.unwrap())
            .statement()
            .await
            .unwrap();
    }));

    let rotated = hub(&path, &new, Some(&old));
    laravel::testing::__run(rotated.scope(async || {
        assert!(!db::extensions::is_enabled("ai-router").await.unwrap());
        assert_eq!(reencrypt().await.unwrap(), 4);
        assert_eq!(reencrypt().await.unwrap(), 0);
    }));

    let after = hub(&path, &new, None);
    laravel::testing::__run(after.scope(async || {
        let row = sql(
            "SELECT s.management_key, client_key, router_key, k.management_key
                       FROM ai_router_setups s, ai_router_node_keys k",
        )
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .unwrap();
        for (index, secret) in [
            (0, "fixture-management"),
            (1, "fixture-client"),
            (2, "fixture-node"),
            (3, "fixture-left"),
        ] {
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
    let path = dir.path().join("hub.db");
    let old = Encrypter::generate_key(Cipher::Aes256Cbc);
    let new = Encrypter::generate_key(Cipher::Aes256Cbc);
    let first = hub(&path, &old, None);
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

    let rotated = hub(&path, &new, Some(&old));
    laravel::testing::__run(rotated.scope(async || {
        assert!(!db::extensions::is_enabled("documents").await.unwrap());
        assert_eq!(reencrypt().await.unwrap(), 2);
        assert_eq!(reencrypt().await.unwrap(), 0);
    }));

    let after = hub(&path, &new, None);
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
    let path = dir.path().join("hub.db");
    let old = Encrypter::generate_key(Cipher::Aes256Cbc);
    let new = Encrypter::generate_key(Cipher::Aes256Cbc);
    let unknown = Encrypter::generate_key(Cipher::Aes256Cbc);
    let unreadable = Encrypter::new(unknown, Cipher::Aes256Cbc)
        .unwrap()
        .encrypt_string(r#"{"token":"unreadable-fixture-token"}"#)
        .unwrap();
    let settings = json!({"token": "probe-fixture-token"});

    let first = hub(&path, &old, None);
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
            db::github::insert_app(&github_identity(), "app-key-plain", None, None, Utc::now())
                .await
                .unwrap()
        );
    }));

    let rotated = hub(&path, &new, Some(&old));
    laravel::testing::__run(rotated.scope(async || {
        assert_eq!(db::extensions::enabled().await.unwrap(), ["probe"]);
        let good: String = sql(PROBE_SECRETS[1]).unwrap().select().await.unwrap()[0]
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

    let after = hub(&path, &new, None);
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
