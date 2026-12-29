use std::path::Path;

use axum::body::Bytes;
use laravel::{
    Application,
    config::{
        Env,
        database::{ConnectionConfig, SqliteOptions},
    },
    crypt::{Cipher, Encrypter},
};
use laravel_database::db::migrations::Migrator;
use orbit_extension::Extension as _;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::*;
use crate::{
    Documents, entries,
    s3::tests::{ACCESS_KEY, MockS3, REGION, SECRET_KEY},
    storage,
};

const OBJECTS: [(i64, i64, i64, &str, &[u8]); 4] = [
    (41, 12, 1, "old/original", b"obsoleteword"),
    (42, 12, 2, "old/revised", b"searchableword"),
    (43, 13, 1, "old/archived", b"archivedword"),
    (44, 34, 1, "old/instructions", b"instructionword"),
];

struct Fixture {
    dir: tempfile::TempDir,
    mock: MockS3,
}

impl Fixture {
    async fn run(&self, db: &Connection, mode: Mode) -> Result<Value> {
        let mut args = vec![
            "--source-db".into(),
            self.dir.path().join("orbit.sqlite").into_os_string(),
            "--manifest".into(),
            self.dir.path().join("manifest.json").into_os_string(),
        ];
        if mode == Mode::DryRun {
            args.push("--dry-run".into());
        }
        let command = Documents.offline_command().unwrap();
        let output = (command.run)(db.clone(), args)
            .await
            .map_err(database_error)?;
        Ok(serde_json::from_str(&output)?)
    }
}

fn legacy_snapshot(path: &Path, mock: &MockS3) -> Value {
    let source = rusqlite::Connection::open(path).unwrap();
    source.execute_batch(
        "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT);
         CREATE TABLE nodes (id INTEGER PRIMARY KEY, name TEXT);
         CREATE TABLE project_document_storages (id INTEGER PRIMARY KEY, endpoint TEXT, region TEXT, bucket TEXT);
         CREATE TABLE project_document_entries (
            id INTEGER PRIMARY KEY, project_id INTEGER, parent_id INTEGER, kind TEXT, name TEXT,
            revision INTEGER, current_version_id INTEGER, archived_at TEXT, created_at TEXT, updated_at TEXT
         );
         CREATE TABLE project_document_versions (
            id INTEGER PRIMARY KEY, entry_id INTEGER, number INTEGER, media_type TEXT,
            size_bytes INTEGER, sha256 TEXT, storage_key TEXT, created_by_node_id INTEGER, created_at TEXT
         );
         INSERT INTO projects VALUES (77, 'orbit');
         INSERT INTO nodes VALUES (6, 'operator');
         INSERT INTO project_document_entries VALUES
            (11,77,20,'folder','agent',1,NULL,NULL,'2026-12-01 01:02:03','2026-12-01 01:02:03'),
            (12,77,11,'file','Notes.md',3,42,NULL,'2026-12-01 01:02:03','2026-12-02 01:02:03'),
            (13,77,20,'file','Archive.md',2,43,'2026-12-03 01:02:03','2026-12-01 01:02:03','2026-12-03 01:02:03'),
            (20,77,NULL,'folder','Reports',1,NULL,NULL,'2026-12-01 01:02:03','2026-12-01 01:02:03'),
            (22,77,NULL,'folder','agent',1,NULL,NULL,'2026-12-01 01:02:03','2026-12-01 01:02:03'),
            (33,77,22,'folder','Skills',1,NULL,NULL,'2026-12-01 01:02:03','2026-12-01 01:02:03'),
            (34,77,33,'file','AGENTS.md',1,44,NULL,'2026-12-01 01:02:03','2026-12-01 01:02:03');",
    ).unwrap();
    source
        .execute(
            "INSERT INTO project_document_storages VALUES (1, ?1, ?2, 'documents')",
            [mock.endpoint.as_str(), REGION],
        )
        .unwrap();
    let mut verification = Vec::new();
    for (id, entry, number, key, content) in OBJECTS {
        let digest = hex::encode(Sha256::digest(content));
        source.execute(
            "INSERT INTO project_document_versions VALUES (?1, ?2, ?3, 'text/markdown', ?4, ?5, ?6, 6, '2026-12-01 01:02:03')",
            rusqlite::params![id, entry, number, i64::try_from(content.len()).unwrap(), digest, key],
        ).unwrap();
        verification.push(json!({
            "version_id": id, "key": key, "expected_size": content.len(), "expected_sha256": digest,
            "size_bytes": content.len(), "sha256": digest, "result": "verified",
        }));
        if id != 44 {
            mock.state
                .lock()
                .unwrap()
                .objects
                .insert(format!("/documents/{key}"), Bytes::from_static(content));
        }
    }
    json!({
        "serialization_schema": "orbit-document-inventory-v1", "report_state": "complete",
        "fingerprint_algorithm": "sha256", "destination": [mock.endpoint.as_str(), REGION, "documents"],
        "inventory_counts": {"project_document_entries": 7, "project_document_versions": 4},
        "verification": verification,
    })
}

async fn fixture(test: impl AsyncFnOnce(Connection, Fixture)) {
    let mock = MockS3::start().await;
    let dir = tempfile::tempdir().unwrap();
    let manifest = legacy_snapshot(&dir.path().join("orbit.sqlite"), &mock);
    std::fs::write(dir.path().join("manifest.json"), manifest.to_string()).unwrap();
    let options = SqliteOptions::new().filename(dir.path().join("alt.sqlite"));
    let database =
        ConnectionConfig::sqlite(options.clone().create_if_missing(true)).max_connections(1);
    let read_only = ConnectionConfig::sqlite(options.read_only(true)).max_connections(1);
    let client = mock.client.clone();
    let app = Application::configure()
        .replace_env(Env::from_iter([(
            "APP_KEY",
            Encrypter::generate_key(Cipher::Aes256Cbc),
        )]))
        .with_config(move |config, _| {
            config.database.add_connection("primary", database);
            config.database.add_connection("verify", read_only);
            config.database.default = "primary".into();
        })
        .with_services(move |services| {
            orbit_extension::testing::register(services);
            services.singleton(move |_| {
                let client = client.clone();
                async move { Ok(ClientService(client)) }
            });
        })
        .create();
    app.scope(async || {
        let db = laravel::db::default_connection().unwrap();
        for statement in [
            "CREATE TABLE projects (id INTEGER PRIMARY KEY, slug TEXT UNIQUE, instructions TEXT)",
            "INSERT INTO projects VALUES (77, 'different', NULL), (9, 'orbit', 'Core instructions')",
        ]
        .into_iter()
        .chain(orbit_extension::testing::NODES)
        .chain(["INSERT INTO nodes VALUES ('00000000-0000-4000-8000-000000000001', 'operator')"])
        {
            db.query(statement).statement().await.unwrap();
        }
        Migrator { connection: db.clone(), migrations: &Documents.migrations() }.migrate(|_| ()).await.unwrap();
        db.schema()
            .without_foreign_key_constraints(orbit_extension::testing::reference_node_ids)
            .await
            .unwrap();
        let update = storage::Update::parse(json!({
            "endpoint": mock.endpoint.as_str(), "region": REGION, "bucket": "documents",
            "access_key_id": ACCESS_KEY, "secret_access_key": SECRET_KEY,
        }).to_string().as_bytes()).unwrap();
        storage::configure(&db, update, &mock.client).await.unwrap();
        mock.state.lock().unwrap().requests.clear();
        test(db, Fixture { dir, mock }).await;
    }).await;
}

async fn destination_counts(db: &Connection) -> (i64, i64, i64) {
    let row = db
        .query(
            "SELECT (SELECT count(*) FROM project_document_entries),
                              (SELECT count(*) FROM project_document_versions),
                              (SELECT count(*) FROM project_document_search)",
        )
        .select_one()
        .await
        .unwrap()
        .unwrap();
    (
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        row.try_get(2).unwrap(),
    )
}

async fn search(db: &Connection, project: i64, term: &str, state: &str) -> Vec<i64> {
    let filters = serde_json::from_value(json!({"q": term, "state": state})).unwrap();
    let (entries, _) = entries::search(db, project, filters).await.unwrap();
    entries.into_iter().map(|entry| entry.id).collect()
}

#[tokio::test]
async fn dry_run_verifies_every_retained_version_without_writing() {
    fixture(async |db, fixture| {
        let verify = laravel::db::connection("verify").unwrap();
        let report = fixture.run(&verify, Mode::DryRun).await.unwrap();
        assert_eq!(report, json!({
            "dry_run": true, "entries": {"source": 7, "skipped": 3, "existing": 0, "new": 4},
            "versions": {"source": 4, "skipped": 1, "existing": 0, "new": 3}, "verified_objects": 3,
        }));
        assert_eq!(destination_counts(&db).await, (0, 0, 0));
        assert_eq!(fixture.mock.state.lock().unwrap().requests, ["old/original", "old/revised", "old/archived"]
            .map(|key| ("GET".into(), format!("/documents/{key}"))));
    }).await;
}

#[tokio::test]
async fn applies_metadata_once_and_rebuilds_search_from_verified_current_text() {
    fixture(async |db, fixture| {
        let report = fixture.run(&db, Mode::Apply).await.unwrap();
        assert_eq!(report["dry_run"], false);
        assert_eq!(report["entries"]["new"], 4);
        assert_eq!(report["versions"]["new"], 3);
        assert_eq!(destination_counts(&db).await, (4, 3, 4));
        let row = db.query("SELECT e.project_id, e.revision, e.current_version_id, (SELECT name FROM nodes WHERE id = v.created_by_node),
                                  v.storage_key, p.instructions
                           FROM project_document_entries e JOIN project_document_versions v ON v.id = e.current_version_id
                           JOIN projects p ON p.id = e.project_id WHERE e.id = 12")
            .select_one().await.unwrap().unwrap();
        assert_eq!(row.try_get::<i64>(0).unwrap(), 9);
        assert_eq!(row.try_get::<i64>(1).unwrap(), 3);
        assert_eq!(row.try_get::<i64>(2).unwrap(), 42);
        assert_eq!(row.try_get::<String>(3).unwrap(), "operator");
        assert_eq!(row.try_get::<String>(4).unwrap(), "old/revised");
        assert_eq!(row.try_get::<String>(5).unwrap(), "Core instructions");
        assert_eq!(search(&db, 9, "searchableword", "active").await, [12]);
        assert_eq!(search(&db, 9, "agent", "active").await, [11, 12]);
        let no_hits = Vec::<i64>::new();
        assert_eq!(search(&db, 9, "obsoleteword", "all").await, no_hits);
        assert_eq!(search(&db, 9, "instructionword", "all").await, no_hits);
        assert_eq!(search(&db, 9, "archivedword", "active").await, no_hits);
        assert_eq!(search(&db, 9, "archivedword", "archived").await, [13]);
        assert_eq!(search(&db, 77, "searchableword", "all").await, no_hits);

        db.query("DELETE FROM project_document_search WHERE rowid = 12").delete().await.unwrap();
        let again = fixture.run(&db, Mode::Apply).await.unwrap();
        assert_eq!(again["entries"], json!({"source": 7, "skipped": 3, "existing": 4, "new": 0}));
        assert_eq!(again["versions"], json!({"source": 4, "skipped": 1, "existing": 3, "new": 0}));
        assert_eq!(destination_counts(&db).await, (4, 3, 4));
        assert_eq!(search(&db, 9, "searchableword", "active").await, [12]);
        let state = fixture.mock.state.lock().unwrap();
        assert_eq!(state.requests.len(), 6);
        assert!(state.requests.iter().all(|(method, key)| method == "GET" && !key.ends_with("instructions")));
        assert_eq!(state.objects.len(), 3);
    }).await;
}

#[tokio::test]
async fn rejects_late_conflicts_and_bad_hashes_without_partial_import() {
    fixture(async |db, fixture| {
        let state = &fixture.mock.state;
        state.lock().unwrap().objects.insert(
            "/documents/old/archived".into(),
            Bytes::from_static(b"wrongcontent"),
        );
        for mode in [Mode::DryRun, Mode::Apply] {
            let error = fixture.run(&db, mode).await.unwrap_err();
            assert!(format!("{error:#}").contains("SHA-256 for Orbit document version 43"));
            assert_eq!(destination_counts(&db).await, (0, 0, 0));
        }
        state.lock().unwrap().objects.insert(
            "/documents/old/archived".into(),
            Bytes::from_static(b"archivedword"),
        );
        db.query("INSERT INTO project_document_cleanup VALUES ('old/archived', 'now')")
            .insert()
            .await
            .unwrap();
        for mode in [Mode::DryRun, Mode::Apply] {
            let error = fixture.run(&db, mode).await.unwrap_err();
            assert!(format!("{error:#}").contains("queued for deletion"));
            assert_eq!(destination_counts(&db).await, (0, 0, 0));
        }
    })
    .await;
}

#[tokio::test]
async fn rejects_counts_and_manifest_hashes_before_reading_s3() {
    fixture(async |db, fixture| {
        let path = fixture.dir.path().join("manifest.json");
        let mut manifest: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        manifest["inventory_counts"]["project_document_versions"] = json!(5);
        std::fs::write(&path, manifest.to_string()).unwrap();
        let error = fixture.run(&db, Mode::DryRun).await.unwrap_err();
        assert!(error.to_string().contains("row counts"));
        manifest["inventory_counts"]["project_document_versions"] = json!(4);
        manifest["verification"][1]["sha256"] = json!("0".repeat(64));
        std::fs::write(path, manifest.to_string()).unwrap();
        let error = fixture.run(&db, Mode::Apply).await.unwrap_err();
        assert!(error.to_string().contains(
            "inventory size or SHA-256 verification differs for Orbit document version 42"
        ));
        assert_eq!(destination_counts(&db).await, (0, 0, 0));
        assert_eq!(
            fixture.mock.state.lock().unwrap().requests,
            Vec::<(String, String)>::new()
        );
    })
    .await;
}
