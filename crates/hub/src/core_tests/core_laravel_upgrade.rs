//! A Hub database written on an earlier `laravel-rust` stays complete and readable.

use std::path::Path;

use crate::db::{self, Encrypted, encrypt, secrets::reencrypt, sql};
use laravel::{Application, config::Env, db::AssertSqlSafe};
use laravel_database::db::migrations::MigrationsInternals as _;
use serde_json::{Value, json};

/// The synthetic key the fixture's rows are encrypted under.
const KEY: &str = "base64:AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const OTHER_KEY: &str = "base64:Hx4dHBsaGRgXFhUUExIREA8ODQwLCgkIBwYFBAMCAQA=";

/// One row of an extension's table with encrypted columns.
struct Row {
    table: &'static str,
    plain: &'static str,
    values: &'static str,
    text: &'static [&'static str],
    json: &'static [&'static str],
}

const ROWS: &[Row] = &[
    Row {
        table: "ai_router_setups",
        plain: "id, router_url, created_at, updated_at",
        values: "1, 'https://router.example.test', 't', 't'",
        text: &["management_key", "client_key"],
        json: &[],
    },
    Row {
        table: "ai_router_instance_credentials",
        plain: "instance_id, credential_sha256, guarded, updated_at",
        values: "1, 'synthetic-digest', 1, 't'",
        text: &["credential"],
        json: &[],
    },
    Row {
        table: "analytics_credentials",
        plain: "id",
        values: "1",
        text: &["api_key"],
        json: &[],
    },
    Row {
        table: "analytics_runtime",
        plain: "node, version, image",
        values: "'services', '3.2.1', 'fixture-image'",
        text: &[
            "secret_key_base",
            "postgres_password",
            "clickhouse_password",
        ],
        json: &[],
    },
    Row {
        table: "metrics_credentials",
        plain: "id",
        values: "1",
        text: &["username", "password"],
        json: &[],
    },
    Row {
        table: "metrics_pending_password",
        plain: "id",
        values: "1",
        text: &["password"],
        json: &[],
    },
    Row {
        table: "project_document_storages",
        plain: "id, endpoint, region, bucket, updated_at",
        values: "1, 'https://s3.example.test', 'us-east-1', 'documents', 't'",
        text: &["access_key_id", "secret_access_key"],
        json: &[],
    },
    Row {
        table: "upcloud_settings",
        plain: "id, generation",
        values: "1, 'g1'",
        text: &["token"],
        json: &[],
    },
    Row {
        table: "upcloud_changes",
        plain: "id, node, uuid, recorded_at, outcome",
        values: "1, 'services', 'u1', 1, 'applied'",
        text: &[],
        json: &["snapshot"],
    },
    Row {
        table: "vault_setups",
        plain: "id",
        values: "1",
        text: &[
            "url",
            "account",
            "client_id",
            "client_secret",
            "master_password",
            "collection_id",
        ],
        json: &[],
    },
    Row {
        table: "probe_secrets",
        plain: "id",
        values: "1",
        text: &["secret"],
        json: &["settings"],
    },
    Row {
        table: "probe_dependent_secrets",
        plain: "id",
        values: "1",
        text: &["secret"],
        json: &["settings"],
    },
];

/// The plain value [`write_rows`] encrypts into `table.column`.
fn plain(table: &str, column: &str) -> String {
    format!("synthetic:{table}.{column}")
}

/// A Hub on the database file `path` with this key.
fn hub(path: &Path, key: &str) -> Application {
    crate::app::configure(
        "127.0.0.1:8080",
        Env::from_iter([("APP_KEY", key)]),
        crate::app::sqlite(path.to_str().unwrap()),
    )
    .create()
}

/// Writes one row to every extension table with encrypted columns, and two extension switches.
async fn write_rows() {
    let connection = laravel::db::default_connection().unwrap();
    for row in ROWS {
        let columns = [row.text, row.json].concat();
        let places: Vec<String> = (1..=columns.len()).map(|n| format!("?{n}")).collect();
        let mut insert = connection.query(AssertSqlSafe(format!(
            "INSERT INTO {} ({}, {}) VALUES ({}, {})",
            row.table,
            row.plain,
            columns.join(", "),
            row.values,
            places.join(", "),
        )));
        for column in row.text {
            insert = insert.bind(encrypt(plain(row.table, column)).await.unwrap());
        }
        for column in row.json {
            let value = json!({"token": plain(row.table, column)});
            insert = insert.bind(encrypt(value).await.unwrap());
        }
        insert.statement().await.unwrap();
    }
    for slug in ["conn", "probe"] {
        crate::extensions::registry()
            .enable(slug, &db::extensions::Store)
            .await
            .unwrap();
    }
}

/// Every encrypted value [`write_rows`] wrote, read back through `Encrypted`, or the first error.
async fn read_rows() -> laravel::Result<()> {
    let connection = laravel::db::default_connection()?;
    for row in ROWS {
        let columns = [row.text, row.json].concat().join(", ");
        let select = format!("SELECT {columns} FROM {}", row.table);
        let stored = connection.query(AssertSqlSafe(select)).select().await?;
        assert_eq!(stored.len(), 1, "{}", row.table);
        for (index, column) in row.text.iter().enumerate() {
            let value = stored[0].try_get::<Encrypted<String>>(index)?.into_inner();
            assert_eq!(value, plain(row.table, column));
        }
        for (index, column) in row.json.iter().enumerate() {
            let value = stored[0]
                .try_get::<Encrypted<Value>>(row.text.len() + index)?
                .into_inner();
            assert_eq!(value, json!({"token": plain(row.table, column)}));
        }
    }
    Ok(())
}

/// What the file itself holds: each applied migration with its id and batch, and each raw encrypted value.
fn stored(path: &Path) -> (Vec<String>, Vec<String>) {
    let file = rusqlite::Connection::open(path).unwrap();
    let read = |select: &str| -> Vec<String> {
        file.prepare(select)
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let migrations =
        read("SELECT id || ' ' || migration || ' ' || batch FROM migrations ORDER BY id");
    let mut secrets = Vec::new();
    for row in ROWS {
        for column in [row.text, row.json].concat() {
            secrets.extend(read(&format!("SELECT {column} FROM {}", row.table)));
        }
    }
    (migrations, secrets)
}

/// Starts the Hub on `path` twice, as a deploy and a restart do. Answers what the file holds after the first start,
/// which the second one must not change.
fn start_twice(path: &Path) -> (Vec<String>, Vec<String>) {
    let mut after = Vec::new();
    for _ in 0..2 {
        let app = hub(path, KEY);
        laravel::testing::__run(app.scope(async || {
            crate::app::migrate().await.unwrap();
            assert_eq!(reencrypt().await.unwrap(), 0, "every value is on this key");
            read_rows().await.unwrap();
            assert_eq!(db::extensions::enabled().await.unwrap(), ["conn", "probe"]);
        }));
        after.push(stored(path));
    }
    let restarted = after.pop().unwrap();
    let started = after.pop().unwrap();
    assert_eq!(restarted, started, "a restart runs no migration again");
    started
}

/// A database that a Hub on `laravel-rust` 0.4.0 wrote, with a row in every extension table that holds secrets.
fn written_by_0_4_0(path: &Path) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(include_str!("fixtures/hub-sqlite-0.4.0.sql"))
        .unwrap();
}

#[test]
fn extensions_reopen_existing_sqlite() {
    let dir = tempfile::tempdir().unwrap();

    let populated = dir.path().join("populated.db");
    written_by_0_4_0(&populated);
    let guests = [
        ("task-7-0123456789abcdef0123456789abcdef", "task"),
        (
            "sched-00000000-0000-4000-8000-000000000001-0123abcd",
            "schedule_run",
        ),
        ("task-demo", "caller"),
        ("run-demo", "caller"),
        ("probe", "caller"),
    ];
    let file = rusqlite::Connection::open(&populated).unwrap();
    file.execute(
        "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
         VALUES (900, 'Upgrade', 'upgrade', 'UPG', 'laravel-app', 'github_app', 't', 't')",
        [],
    )
    .unwrap();
    for (name, _) in guests {
        file.execute(
            "INSERT INTO instances (project_id, node, name, status, created_at, updated_at)
             VALUES (900, 'services', ?1, 'active', 't', 't')",
            [name],
        )
        .unwrap();
        file.execute(
            "INSERT INTO instance_restricted_guests (instance_id) VALUES (last_insert_rowid())",
            [],
        )
        .unwrap();
    }
    drop(file);
    let (migrations, secrets) = stored(&populated);
    let started = start_twice(&populated);
    assert!(
        started.0.starts_with(&migrations),
        "the migrations 0.4.0 recorded did not run again"
    );
    assert_eq!(started.1, secrets, "the stored ciphertext is unchanged");
    let app = hub(&populated, KEY);
    laravel::testing::__run(app.scope(async || {
        let nodes: Vec<String> = db::list_nodes(None, 10)
            .await
            .unwrap()
            .into_iter()
            .map(|node| node.name)
            .collect();
        assert_eq!(nodes, ["phone", "services"]);
        let bound: Option<i64> = sql("SELECT p.settings_version FROM conn_profile_bindings b
             JOIN conn_profiles p ON p.id = b.profile_id WHERE b.node = (SELECT id FROM nodes WHERE name = 'phone')")
        .unwrap()
        .scalar()
        .await
        .unwrap();
        assert_eq!(bound, Some(3));
    }));

    // Each node got an identity of its own, which every record of today holds and none before could.
    let file = rusqlite::Connection::open(&populated).unwrap();
    let read = |query: &str| -> Vec<String> {
        file.prepare(query)
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let ids = read("SELECT id FROM nodes ORDER BY name");
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    for id in &ids {
        id.parse::<orbit_hub_core::node_id::NodeId>().unwrap();
    }
    assert_eq!(read("SELECT node FROM conn_profile_bindings"), ids[..1]);
    assert_eq!(read("SELECT node FROM analytics_runtime"), ids[1..]);
    assert!(read("SELECT \"table\" FROM pragma_foreign_key_check").is_empty());
    let named = read(
        "SELECT m.name FROM sqlite_schema m JOIN pragma_foreign_key_list(m.name) p
         WHERE m.type = 'table' AND p.\"table\" = 'nodes' AND p.\"to\" <> 'id'",
    );
    assert!(named.is_empty(), "{named:?}");
    // Each restricted Instance from before names who it is for.
    assert_eq!(
        read(
            "SELECT i.name || ' ' || g.owner FROM instance_restricted_guests g
             JOIN instances i ON i.id = g.instance_id ORDER BY i.id"
        ),
        guests.map(|(name, owner)| format!("{name} {owner}"))
    );
    drop(file);

    let fresh = dir.path().join("fresh.db");
    let app = hub(&fresh, KEY);
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        write_rows().await;
    }));
    let started = start_twice(&fresh);
    assert_eq!(
        started.0.len(),
        orbit_hub_core::app::migrations().by_name().len(),
        "each migration ran once"
    );
}

#[test]
fn encrypted_columns_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let populated = dir.path().join("populated.db");
    written_by_0_4_0(&populated);
    let fresh = dir.path().join("fresh.db");
    let app = hub(&fresh, KEY);
    laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        write_rows().await;
    }));

    for path in [&populated, &fresh] {
        // A Hub migrates before it rotates: the rotation also covers tables that 0.4.0 did not have.
        let app = hub(path, KEY);
        laravel::testing::__run(app.scope(async || crate::app::migrate().await.unwrap()));
        let before = stored(path);
        assert!(before.1.iter().all(|value| !value.contains("synthetic")));

        // Without the key, a read and a key rotation fail, name no plain value and leave every row as it was.
        let app = hub(path, OTHER_KEY);
        laravel::testing::__run(app.scope(async || {
            let read = format!("{:#}", read_rows().await.unwrap_err());
            assert!(read.contains("The MAC is invalid"), "{read}");
            let rotated = format!("{:#}", reencrypt().await.unwrap_err());
            assert!(rotated.contains("could not decrypt"), "{rotated}");
            for error in [read, rotated] {
                assert!(!error.contains("synthetic"), "{error}");
            }
        }));
        assert_eq!(stored(path), before, "a failed read loses nothing");

        // An encrypted column that holds plain text is an error, not its text.
        let app = hub(path, KEY);
        laravel::testing::__run(app.scope(async || {
            read_rows().await.unwrap();
            sql("UPDATE vault_setups SET account = 'synthetic-plain-text'")
                .unwrap()
                .statement()
                .await
                .unwrap();
            let row = sql("SELECT account FROM vault_setups")
                .unwrap()
                .select_one()
                .await
                .unwrap()
                .unwrap();
            let error = row.try_get::<Encrypted<String>>(0).unwrap_err();
            assert!(!format!("{error:#}").contains("synthetic"), "{error:#}");
        }));
    }
}
