use laravel::{
    Application,
    config::{
        Env,
        database::{ConnectionConfig, SqliteOptions},
    },
    crypt::{Cipher, Encrypter},
    db,
};
use laravel_database::db::migrations::Migrator;
use serde_json::{Value, json};

use super::*;
use crate::{
    Documents,
    s3::tests::{ACCESS_KEY, MockS3, REGION, SECRET_KEY},
    storage,
};
use orbit_extension::Extension as _;

async fn fixture(test: impl AsyncFnOnce(Connection, MockS3)) {
    let mock = MockS3::start().await;
    let app = Application::configure()
        .replace_env(Env::from_iter([(
            "APP_KEY",
            Encrypter::generate_key(Cipher::Aes256Cbc),
        )]))
        .with_config(|config, _| {
            let database =
                ConnectionConfig::sqlite(SqliteOptions::new().in_memory(true)).max_connections(1);
            config.database.add_connection("primary", database);
            config.database.default = "primary".into();
        })
        .create();
    app.scope(async || {
        let db = db::default_connection().unwrap();
        for statement in [
            "CREATE TABLE projects (id INTEGER PRIMARY KEY)",
            "CREATE TABLE nodes (name TEXT PRIMARY KEY)",
            "INSERT INTO projects VALUES (1), (2)",
            "INSERT INTO nodes VALUES ('operator')",
        ] {
            db.query(statement).statement().await.unwrap();
        }
        Migrator {
            connection: db.clone(),
            migrations: &Documents.migrations(),
        }
        .migrate(|_| ())
        .await
        .unwrap();
        let config = storage::Update::parse(
            json!({
                "endpoint": mock.endpoint.as_str(), "region": REGION, "bucket": "documents",
                "access_key_id": ACCESS_KEY, "secret_access_key": SECRET_KEY,
            })
            .to_string()
            .as_bytes(),
        )
        .unwrap();
        storage::configure(&db, config, &mock.client).await.unwrap();
        test(db, mock).await;
    })
    .await;
}

async fn folder(db: &Connection, project: i64, name: &str, parent_id: Option<i64>) -> Entry {
    transaction(db, async || {
        entries::insert(
            db,
            project,
            NewEntry {
                kind: Kind::Folder,
                name: name.into(),
                parent_id,
            },
            None,
        )
        .await
    })
    .await
    .unwrap()
}

async fn response_json(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), MAX_REQUEST).await.unwrap()).unwrap()
}

#[tokio::test]
async fn nested_file_round_trip_and_project_cleanup() {
    fixture(async |db, mock| {
        let root = folder(&db, 1, "plans", None).await;
        let nested = folder(&db, 1, "winter", Some(root.id)).await;
        let other = folder(&db, 2, "private", None).await;
        let (entry, content) = serde_json::from_value::<Create>(json!({"kind":"file", "name":"café.txt", "parent_id":nested.id, "content_text":"winter plan"}))
            .unwrap().into_entry().unwrap();
        let saved = create_file(&db, &mock.client, 1, entry, content.unwrap(), Some("operator"), async || Ok(())).await.unwrap();
        let version = saved.current_version.as_ref().unwrap();
        let storage_key = version.storage_key.clone();
        let version_id = version.id;
        assert_eq!(version.sha256, hex::encode(Sha256::digest(b"winter plan")));
        assert_eq!(serde_json::to_value(&saved).unwrap()["current_version"]["created_by_node"], "operator");
        assert!(!serde_json::to_string(&saved).unwrap().contains(&storage_key));
        assert_eq!(entries::show(&db, 2, saved.id).await.err().unwrap().code, "project_documents.not_found");

        let (rows, next) = entries::list(&db, 1, serde_json::from_value(json!({"parent_id":nested.id})).unwrap()).await.unwrap();
        assert_eq!(rows[0].id, saved.id);
        assert_eq!(serde_json::to_value(&rows[0]).unwrap()["path"], "plans/winter/café.txt");
        assert!(next.is_none());

        let config = Config::load(&db).await.unwrap();
        let s3 = config.s3(&mock.client);
        let mut entry = entries::show(&db, 1, saved.id).await.unwrap();
        let version = entries::version(&db, &mut entry, Some(version_id)).await.unwrap();
        let response = response_json(read_file(&s3, entry, version).await.unwrap()).await;
        assert_eq!(response["data"]["content_text"], "winter plan");
        let mut entry = entries::show(&db, 1, saved.id).await.unwrap();
        let version = entries::version(&db, &mut entry, None).await.unwrap();
        let bytes = download_file(&s3, entry, version, &HeaderMap::new()).await.unwrap();
        assert_eq!(bytes.headers()[header::CONTENT_TYPE], "application/octet-stream");
        assert_eq!(bytes.headers()[header::CONTENT_DISPOSITION], "attachment; filename*=UTF-8''caf%C3%A9%2Etxt");
        assert_eq!(to_bytes(bytes.into_body(), 1024).await.unwrap(), "winter plan");
        let mut entry = entries::show(&db, 1, saved.id).await.unwrap();
        let version = entries::version(&db, &mut entry, None).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, header::HeaderValue::from_static("application/json"));
        let json = response_json(download_file(&s3, entry, version, &headers).await.unwrap()).await;
        assert_eq!(json["data"]["content_base64"], "d2ludGVyIHBsYW4=");

        let original = {
            let mut state = mock.state.lock().unwrap();
            let (_, object) = state.object.as_mut().unwrap();
            std::mem::replace(object, Bytes::from_static(b"winter spam"))
        };
        let mut entry = entries::show(&db, 1, saved.id).await.unwrap();
        let version = entries::version(&db, &mut entry, None).await.unwrap();
        assert_eq!(read_file(&s3, entry, version).await.err().unwrap().code, "project_documents.body_unavailable");
        let mut entry = entries::show(&db, 1, saved.id).await.unwrap();
        let version = entries::version(&db, &mut entry, None).await.unwrap();
        let response = download_file(&s3, entry, version, &HeaderMap::new()).await.unwrap();
        assert!(to_bytes(response.into_body(), 1024).await.is_err());
        mock.state.lock().unwrap().object.as_mut().unwrap().1 = original;

        let changes = serde_json::from_value(json!({"expected_revision":1,"name":"plan.txt","parent_id":null})).unwrap();
        let moved = transaction(&db, async || entries::update(&db, 1, saved.id, changes).await).await.unwrap();
        let moved = serde_json::to_value(moved).unwrap();
        assert_eq!(moved["path"], "plan.txt");
        assert_eq!(moved["revision"], 2);
        assert_eq!(moved["current_version"]["id"], version_id);

        // The hook can run while disabled and rolls back together with the Project.
        let rolled_back: HostResult<()> = transaction(&db, async || {
            Documents.destroying_project(1).await?;
            Err(invalid("fixture", "Roll back"))
        }).await;
        assert!(rolled_back.is_err());
        assert!(entries::show(&db, 1, saved.id).await.is_ok());
        assert_eq!(db.query("SELECT count(*) FROM project_document_cleanup").scalar::<i64>().await.unwrap(), Some(0));

        db.transaction(async |tx| {
            Documents.destroying_project(1).await.unwrap();
            tx.query("DELETE FROM projects WHERE id = 1").delete().await?;
            assert!(mock.state.lock().unwrap().object.is_some());
            Ok(())
        }).await.unwrap();
        assert_eq!(db.query("SELECT count(*) FROM project_document_versions").scalar::<i64>().await.unwrap(), Some(0));
        assert_eq!(db.query("SELECT count(*) FROM project_document_cleanup").scalar::<i64>().await.unwrap(), Some(1));
        assert!(entries::show(&db, 2, other.id).await.is_ok());
        mock.state.lock().unwrap().refuse_delete = true;
        assert!(cleanup::drain(&db, &mock.client).await.is_err());
        assert_eq!(db.query("SELECT count(*) FROM project_document_cleanup").scalar::<i64>().await.unwrap(), Some(1));
        mock.state.lock().unwrap().refuse_delete = false;
        cleanup::drain(&db, &mock.client).await.unwrap();
        assert_eq!(db.query("SELECT count(*) FROM project_document_cleanup").scalar::<i64>().await.unwrap(), Some(0));
        assert!(mock.state.lock().unwrap().object.is_none());
    }).await;
}

#[tokio::test]
async fn refuses_collisions_cycles_stale_updates_and_aborts_unpublished_upload() {
    fixture(async |db, mock| {
        let a = folder(&db, 1, "a", None).await;
        let b = folder(&db, 1, "b", Some(a.id)).await;
        let foreign = folder(&db, 2, "elsewhere", None).await;
        for (changes, code) in [
            (
                json!({"expected_revision":1,"parent_id":b.id}),
                "validation.failed",
            ),
            (
                json!({"expected_revision":1,"parent_id":foreign.id}),
                "project_documents.not_found",
            ),
            (
                json!({"expected_revision":2,"name":"renamed"}),
                "project_documents.revision_conflict",
            ),
        ] {
            let changes = serde_json::from_value(changes).unwrap();
            let refusal = transaction(&db, async || entries::update(&db, 1, a.id, changes).await)
                .await
                .err()
                .unwrap();
            assert_eq!(refusal.code, code);
        }
        for name in [
            "../escape",
            "a/b",
            "a\\b",
            "..",
            " hello",
            "a\0b",
            "a\u{202e}b",
        ] {
            assert!(entries::normalized_name(name).is_err(), "name {name:?}");
        }
        assert_eq!(entries::normalized_name("cafe\u{301}").unwrap(), "café");
        let through = mock.state.lock().unwrap().requests.len();
        let new_file = |name: &str| NewEntry {
            kind: Kind::File,
            name: name.into(),
            parent_id: Some(a.id),
        };
        let content = || Content::new(b"data".to_vec(), None, "text/plain").unwrap();
        let refuse = create_file(
            &db,
            &mock.client,
            1,
            new_file("b"),
            content(),
            None,
            async || Ok(()),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(refuse.code, "project_documents.name_conflict");
        assert_eq!(mock.state.lock().unwrap().requests.len(), through);

        let refuse = create_file(
            &db,
            &mock.client,
            1,
            new_file("new"),
            content(),
            None,
            async || Err(project_not_found()),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(refuse.code, "http.404");
        let state = mock.state.lock().unwrap();
        assert_eq!(state.requests[through].0, "PUT");
        assert_eq!(
            state.requests[through + 1],
            ("DELETE".to_owned(), state.requests[through].1.clone())
        );
        assert!(state.object.is_none());
    })
    .await;
}
