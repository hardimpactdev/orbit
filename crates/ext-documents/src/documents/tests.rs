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
        .with_services(orbit_extension::testing::register)
        .create();
    app.scope(async || {
        let db = db::default_connection().unwrap();
        for statement in [
            "CREATE TABLE projects (id INTEGER PRIMARY KEY)",
            "INSERT INTO projects VALUES (1), (2)",
        ]
        .into_iter()
        .chain(orbit_extension::testing::NODES)
        .chain(["INSERT INTO nodes VALUES ('00000000-0000-4000-8000-000000000001', 'operator')"])
        {
            db.query(statement).statement().await.unwrap();
        }
        Migrator {
            connection: db.clone(),
            migrations: &Documents.migrations(),
        }
        .migrate(|_| ())
        .await
        .unwrap();
        db.schema()
            .without_foreign_key_constraints(orbit_extension::testing::reference_node_ids)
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
    transaction(async {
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
async fn concurrent_writes_keep_one_version_and_delete_the_losing_upload() {
    fixture(async |db, mock| {
        let original = create_test_file(&db, &mock).await;
        let first = entries::show(&db, 1, original.id).await.unwrap();
        let second = entries::show(&db, 1, original.id).await.unwrap();
        let expected = original.version().unwrap().id;
        let guard = Precondition::Version(expected);
        first.check_content_change(guard).unwrap();
        second.check_content_change(guard).unwrap();
        let request_count = mock.state.lock().unwrap().requests.len();

        // Both callers observed the same version before either upload was published.
        let (first, second) = tokio::join!(
            write_file(&db, &mock.client, &first, guard, text("first"), None),
            write_file(&db, &mock.client, &second, guard, text("second"), None),
        );
        let (winner, loser, data) = match (first, second) {
            (Ok(winner), Err(loser)) => (winner, loser, "first"),
            (Err(loser), Ok(winner)) => (winner, loser, "second"),
            _ => panic!("exactly one write must publish"),
        };
        let version = winner.version().unwrap();
        assert_eq!(version.number, 2);
        assert_eq!(winner.revision, 2);
        assert_eq!(loser.status, 409);
        assert_eq!(loser.code, "project_documents.version_conflict");
        assert_eq!(loser.details.unwrap()["current_version"], version.id);
        assert_eq!(
            db.query("SELECT count(*) FROM project_document_cleanup")
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(0)
        );

        let state = mock.state.lock().unwrap();
        let requests = &state.requests[request_count..];
        let winner_path = format!("/documents/{}", version.storage_key);
        let original_path = format!("/documents/{}", original.version().unwrap().storage_key);
        assert_eq!(requests.len(), 3);
        assert_eq!(
            requests
                .iter()
                .filter(|(method, _)| method == "PUT")
                .count(),
            2
        );
        let (_, orphan) = requests
            .iter()
            .find(|(method, _)| method == "DELETE")
            .unwrap();
        assert!(
            requests
                .iter()
                .any(|(method, key)| method == "PUT" && key == orphan)
        );
        assert!(!state.objects.contains_key(orphan));
        assert_eq!(state.objects.len(), 2);
        assert_eq!(state.objects[&original_path], "original");
        assert_eq!(state.objects[&winner_path], data);
    })
    .await;
}

#[tokio::test]
async fn writes_and_restores_preserve_verified_version_history() {
    fixture(async |db, mock| {
        let original = create_test_file(&db, &mock).await;
        let id = original.id;
        let initial = original.version().unwrap().id;
        let second = write_file(
            &db,
            &mock.client,
            &original,
            Precondition::Version(initial),
            text("new body"),
            Some("operator"),
        )
        .await
        .unwrap();
        let new_id = second.version().unwrap().id;
        let same = write_file(
            &db,
            &mock.client,
            &second,
            Precondition::Version(new_id),
            text("new body"),
            None,
        )
        .await
        .unwrap();
        assert_eq!(same.version().unwrap().id, new_id);
        assert_eq!(same.revision, 2);

        let source = entries::version(
            &db,
            &mut entries::show(&db, 1, id).await.unwrap(),
            Some(initial),
        )
        .await
        .unwrap();
        let restored = restore_file(
            &db,
            &mock.client,
            &second,
            Precondition::Revision(second.revision),
            source,
            None,
        )
        .await
        .unwrap();
        assert_eq!(restored.revision, 3);
        let latest = restored.version().unwrap().id;
        let page = |value| serde_json::from_value(value).unwrap();
        let (versions, cursor) = entries::versions(&db, &restored, page(json!({"limit":2})))
            .await
            .unwrap();
        assert_eq!(
            versions.iter().map(|v| v.id).collect::<Vec<_>>(),
            [latest, new_id]
        );
        let (older, end) = entries::versions(&db, &restored, page(json!({"cursor":cursor})))
            .await
            .unwrap();
        assert_eq!(older[0].id, initial);
        assert!(end.is_none());
        assert_eq!(mock.state.lock().unwrap().objects.len(), 3);

        let config = Config::load(&db).await.unwrap();
        let s3 = config.s3(&mock.client);
        for (version, number, expected) in [
            (latest, 3, "original"),
            (new_id, 2, "new body"),
            (initial, 1, "original"),
        ] {
            let mut entry = entries::show(&db, 1, id).await.unwrap();
            let saved = entries::version(&db, &mut entry, Some(version))
                .await
                .unwrap();
            assert_eq!(saved.number, number);
            assert_eq!(saved.sha256, hex::encode(Sha256::digest(expected)));
            let response = read_file(&s3, "orbit", entry, saved).await.unwrap();
            let mut headers = HeaderMap::new();
            headers.insert(header::IF_MATCH, response.headers()[header::ETAG].clone());
            assert_eq!(expected_version(None, &headers).unwrap(), version);
            let body = response_json(response).await;
            assert_eq!(body["data"]["content_text"], expected);
            assert_eq!(
                body["data"]["link"],
                format!("[notes.txt](orbit://document/orbit/{id})")
            );
            assert_eq!(
                body["data"]["version"]["sha256"],
                hex::encode(Sha256::digest(expected))
            );

            let mut entry = entries::show(&db, 1, id).await.unwrap();
            let saved = entries::version(&db, &mut entry, Some(version))
                .await
                .unwrap();
            let download = download_file(&s3, "orbit", entry, saved, &HeaderMap::new())
                .await
                .unwrap();
            assert_eq!(download.headers()[header::ETAG], headers[header::IF_MATCH]);
            assert_eq!(
                to_bytes(download.into_body(), MAX_BYTES).await.unwrap(),
                expected
            );
        }
    })
    .await;
}

async fn create_test_file(db: &Connection, mock: &MockS3) -> Entry {
    create_file(
        db,
        &mock.client,
        1,
        NewEntry {
            kind: Kind::File,
            name: "notes.txt".into(),
            parent_id: None,
        },
        text("original"),
        None,
        || async { Ok(()) },
    )
    .await
    .unwrap()
}

fn text(value: &str) -> Content {
    Content::new(value.as_bytes().to_vec(), None, "text/plain").unwrap()
}

/// A request's `media_type` is stored with its version. Without one, a new file gets the default of its content field
/// and a write keeps the current type.
#[tokio::test]
async fn a_requests_media_type_is_stored_with_each_version() {
    fixture(async |db, mock| {
        let create = async |name: &str, content: Value| {
            let mut body = json!({"kind": "file", "name": name});
            body.as_object_mut()
                .unwrap()
                .extend(content.as_object().unwrap().clone());
            let input: Create = serde_json::from_value(body).unwrap();
            let (entry, content) = input.into_entry().unwrap();
            create_file(
                &db,
                &mock.client,
                1,
                entry,
                content.unwrap(),
                None,
                || async { Ok(()) },
            )
            .await
            .unwrap()
        };
        for (name, content, media_type) in [
            ("default.txt", json!({"content_text": "a"}), "text/plain"),
            (
                "default.bin",
                json!({"content_base64": "AAE="}),
                "application/octet-stream",
            ),
            (
                "image.png",
                json!({"content_base64": "AAE=", "media_type": "image/png"}),
                "image/png",
            ),
        ] {
            let entry = create(name, content).await;
            let stored = entries::show(&db, 1, entry.id).await.unwrap();
            assert_eq!(stored.version().unwrap().media_type, media_type, "{name}");
        }

        let markdown = json!({"content_text": "# Notes", "media_type": "text/markdown"});
        let id = create("notes.md", markdown).await.id;
        for (body, number, media_type) in [
            (json!({"content_text": "# Changed"}), 2, "text/markdown"),
            // The same bytes under another type are a new version, and under the same type are none.
            (
                json!({"content_text": "# Changed", "media_type": "text/plain"}),
                3,
                "text/plain",
            ),
            (
                json!({"content_text": "# Changed", "media_type": "text/plain"}),
                3,
                "text/plain",
            ),
        ] {
            let current = entries::show(&db, 1, id).await.unwrap();
            let version = current.version().unwrap();
            let input: Write = serde_json::from_value(body).unwrap();
            let content = input.content.parse(Some(&version.media_type)).unwrap();
            let precondition = Precondition::Version(version.id);
            write_file(&db, &mock.client, &current, precondition, content, None)
                .await
                .unwrap();
            let stored = entries::show(&db, 1, id).await.unwrap();
            let version = stored.version().unwrap();
            assert_eq!(
                (version.number, version.media_type.as_str()),
                (number, media_type)
            );
        }
    })
    .await;
}

async fn search_entries(
    db: &Connection,
    project: i64,
    input: Value,
) -> (Vec<Entry>, Option<String>) {
    entries::search(db, project, serde_json::from_value(input).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn fts_ranks_names_and_scopes_paths_and_current_text_to_one_project() {
    fixture(async |db, mock| {
        let parent = folder(&db, 1, "handbook", None).await;
        let named = folder(&db, 1, "comet", None).await;
        let file = create_file(
            &db,
            &mock.client,
            1,
            NewEntry {
                kind: Kind::File,
                name: "log.txt".into(),
                parent_id: Some(parent.id),
            },
            text("comet"),
            None,
            || async { Ok(()) },
        )
        .await
        .unwrap();
        let other = folder(&db, 2, "comet", None).await;
        let (first, cursor) = search_entries(&db, 1, json!({"q":"COMET", "limit":1})).await;
        assert_eq!(first[0].id, named.id);
        let cursor = cursor.unwrap();
        let (next, end) = search_entries(&db, 1, json!({"q":"COMET", "cursor":cursor})).await;
        assert_eq!(
            next.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            [file.id]
        );
        assert!(end.is_none());
        assert_eq!(
            search_entries(&db, 2, json!({"q":"comet"})).await.0[0].id,
            other.id
        );
        let foreign = serde_json::from_value(json!({"q":"COMET", "cursor":cursor})).unwrap();
        assert_eq!(
            entries::search(&db, 2, foreign).await.err().unwrap().status,
            422
        );

        let changes =
            serde_json::from_value(json!({"expected_revision":1,"name":"almanac"})).unwrap();
        transaction(async { entries::update(&db, 1, parent.id, changes).await })
            .await
            .unwrap();
        let by_path = search_entries(&db, 1, json!({"q":"almanac/log", "kind":"file"}))
            .await
            .0;
        assert_eq!(by_path[0].id, file.id);
        assert_eq!(
            serde_json::to_value(&by_path[0]).unwrap()["path"],
            "almanac/log.txt"
        );
        assert!(
            search_entries(&db, 1, json!({"q":"handbook"}))
                .await
                .0
                .is_empty()
        );

        let original = file.version().unwrap().id;
        let next = write_file(
            &db,
            &mock.client,
            &file,
            Precondition::Version(original),
            text("meteor"),
            None,
        )
        .await
        .unwrap();
        assert!(
            search_entries(&db, 1, json!({"q":"comet", "kind":"file"}))
                .await
                .0
                .is_empty()
        );
        assert_eq!(
            search_entries(&db, 1, json!({"q":"meteor"})).await.0[0].id,
            file.id
        );
        let source = entries::version(
            &db,
            &mut entries::show(&db, 1, file.id).await.unwrap(),
            Some(original),
        )
        .await
        .unwrap();
        restore_file(
            &db,
            &mock.client,
            &next,
            Precondition::Revision(next.revision),
            source,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            search_entries(&db, 1, json!({"q":"comet", "kind":"file"}))
                .await
                .0[0]
                .id,
            file.id
        );
        assert!(
            search_entries(&db, 1, json!({"q":"meteor"}))
                .await
                .0
                .is_empty()
        );
    })
    .await;
}

#[tokio::test]
async fn reindex_verifies_and_indexes_text_from_before_the_search_migration() {
    fixture(async |db, mock| {
        let parent = folder(&db, 1, "handbook", None).await;
        let body = text("previously stored content");
        let key = "previous-text-version";
        let config = Config::load(&db).await.unwrap();
        config
            .s3(&mock.client)
            .put(key, body.bytes.clone())
            .await
            .unwrap();
        let entry = transaction(async {
            entries::insert(
                &db,
                1,
                NewEntry {
                    kind: Kind::File,
                    name: "old.txt".into(),
                    parent_id: Some(parent.id),
                },
                Some(NewVersion {
                    media_type: body.media_type.clone(),
                    size_bytes: body.bytes.len(),
                    sha256: body.sha256.clone(),
                    storage_key: key.to_owned(),
                    author: None,
                }),
            )
            .await
        })
        .await
        .unwrap();
        assert_eq!(
            search_entries(&db, 1, json!({"q":"handbook/old.txt"}))
                .await
                .0[0]
                .id,
            entry.id
        );
        assert!(
            search_entries(&db, 1, json!({"q":"previously"}))
                .await
                .0
                .is_empty()
        );
        let path = format!("/documents/{key}");
        let original = mock
            .state
            .lock()
            .unwrap()
            .objects
            .insert(path.clone(), Bytes::from_static(b"wrong contents"))
            .unwrap();
        assert_eq!(
            reindex(&db, &mock.client).await.unwrap_err().code,
            "project_documents.body_unavailable"
        );
        mock.state.lock().unwrap().objects.insert(path, original);
        reindex(&db, &mock.client).await.unwrap();
        assert_eq!(
            search_entries(&db, 1, json!({"q":"previously"})).await.0[0].id,
            entry.id
        );
        assert!(entries::unindexed_versions(&db).await.unwrap().is_empty());
    })
    .await;
}

#[tokio::test]
async fn destroy_queues_each_version_of_an_archived_descendant_and_retries_s3() {
    fixture(async |db, mock| {
        let root = folder(&db, 1, "plans", None).await;
        let file = create_file(
            &db,
            &mock.client,
            1,
            NewEntry {
                kind: Kind::File,
                name: "notes.txt".into(),
                parent_id: Some(root.id),
            },
            text("first"),
            None,
            || async { Ok(()) },
        )
        .await
        .unwrap();
        let second = write_file(
            &db,
            &mock.client,
            &file,
            Precondition::Version(file.version().unwrap().id),
            text("second"),
            None,
        )
        .await
        .unwrap();
        transaction(async {
            entries::set_archive(
                &db,
                1,
                file.id,
                second.revision,
                entries::ArchiveChange::Archive,
            )
            .await
        })
        .await
        .unwrap();
        let retained = folder(&db, 2, "plans", None).await;
        let keys = transaction(async {
            let input =
                serde_json::from_value(json!({"expected_revision":1,"recursive":true})).unwrap();
            entries::destroy(&db, 1, root.id, input).await
        })
        .await
        .unwrap();
        assert_eq!(keys.len(), 2);
        assert!(entries::show(&db, 1, root.id).await.is_err());
        assert!(entries::show(&db, 1, file.id).await.is_err());
        assert!(entries::show(&db, 2, retained.id).await.is_ok());
        assert!(
            search_entries(&db, 1, json!({"q":"plans", "state":"all"}))
                .await
                .0
                .is_empty()
        );
        for (sql, count) in [
            ("SELECT count(*) FROM project_document_versions", 0),
            ("SELECT count(*) FROM project_document_cleanup", 2),
            ("SELECT count(*) FROM project_document_search", 1),
        ] {
            assert_eq!(db.query(sql).scalar::<i64>().await.unwrap(), Some(count));
        }
        assert_eq!(mock.state.lock().unwrap().objects.len(), 2);
        mock.state.lock().unwrap().refuse_delete = true;
        assert!(cleanup::drain_keys(&db, &mock.client, keys).await.is_err());
        mock.state.lock().unwrap().refuse_delete = false;
        cleanup::drain(&db, &mock.client).await.unwrap();
        assert!(mock.state.lock().unwrap().objects.is_empty());
        assert_eq!(
            db.query("SELECT count(*) FROM project_document_cleanup")
                .scalar::<i64>()
                .await
                .unwrap(),
            Some(0)
        );
    })
    .await;
}

#[tokio::test]
async fn content_over_ten_mib_is_refused_as_content_too_large() {
    fixture(async |db, mock| {
        let requests = mock.state.lock().unwrap().requests.len();
        let encoded = STANDARD.encode(vec![0; MAX_BYTES + 1]);
        // The extra byte fits in the same base64 quartet as the last allowed byte.
        assert_eq!(encoded.len(), MAX_BASE64);
        let body = serde_json::to_vec(&json!({
            "kind": "file", "name": "large.bin", "content_base64": encoded,
        }))
        .unwrap();
        assert!(body.len() <= MAX_REQUEST);
        let result = async {
            let input: Create = serde_json::from_slice(&body).unwrap();
            let (entry, content) = input.into_entry()?;
            create_file(
                &db,
                &mock.client,
                1,
                entry,
                content.unwrap(),
                None,
                || async { Ok(()) },
            )
            .await
        }
        .await;
        let error = result.err().expect("oversized document was accepted");
        assert_eq!(error.status, 413);
        assert_eq!(error.code, "project_documents.content_too_large");
        let state = mock.state.lock().unwrap();
        assert_eq!(state.requests.len(), requests);
        assert!(state.objects.is_empty());
    })
    .await;
}

#[tokio::test]
async fn nested_file_round_trip_and_project_cleanup() {
    fixture(async |db, mock| {
        let root = folder(&db, 1, "plans", None).await;
        let nested = folder(&db, 1, "winter", Some(root.id)).await;
        let other = folder(&db, 2, "private", None).await;
        let (entry, content) = serde_json::from_value::<Create>(json!({"kind":"file", "name":"café.txt", "parent_id":nested.id, "content_text":"winter plan"}))
            .unwrap().into_entry().unwrap();
        let saved = create_file(&db, &mock.client, 1, entry, content.unwrap(), Some("operator"), || async { Ok(()) }).await.unwrap();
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
        let response = response_json(read_file(&s3, "orbit", entry, version).await.unwrap()).await;
        assert_eq!(response["data"]["content_text"], "winter plan");
        assert_eq!(
            response["data"]["link"],
            format!("[café.txt](orbit://document/orbit/{})", saved.id)
        );
        let mut entry = entries::show(&db, 1, saved.id).await.unwrap();
        let version = entries::version(&db, &mut entry, None).await.unwrap();
        let bytes = download_file(&s3, "orbit", entry, version, &HeaderMap::new()).await.unwrap();
        assert_eq!(bytes.headers()[header::CONTENT_TYPE], "application/octet-stream");
        assert_eq!(bytes.headers()[header::CONTENT_DISPOSITION], "attachment; filename*=UTF-8''caf%C3%A9%2Etxt");
        assert_eq!(to_bytes(bytes.into_body(), 1024).await.unwrap(), "winter plan");
        let mut entry = entries::show(&db, 1, saved.id).await.unwrap();
        let version = entries::version(&db, &mut entry, None).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::ACCEPT, header::HeaderValue::from_static("application/json"));
        let json = response_json(download_file(&s3, "orbit", entry, version, &headers).await.unwrap()).await;
        assert_eq!(json["data"]["content_base64"], "d2ludGVyIHBsYW4=");
        assert_eq!(
            json["data"]["link"],
            format!("[café.txt](orbit://document/orbit/{})", saved.id)
        );

        let object_path = format!("/documents/{storage_key}");
        let original = {
            let mut state = mock.state.lock().unwrap();
            let object = state.objects.get_mut(&object_path).unwrap();
            std::mem::replace(object, Bytes::from_static(b"winter spam"))
        };
        let mut entry = entries::show(&db, 1, saved.id).await.unwrap();
        let version = entries::version(&db, &mut entry, None).await.unwrap();
        assert_eq!(read_file(&s3, "orbit", entry, version).await.err().unwrap().code, "project_documents.body_unavailable");
        let mut entry = entries::show(&db, 1, saved.id).await.unwrap();
        let version = entries::version(&db, &mut entry, None).await.unwrap();
        let response = download_file(&s3, "orbit", entry, version, &HeaderMap::new()).await.unwrap();
        assert!(to_bytes(response.into_body(), 1024).await.is_err());
        *mock.state.lock().unwrap().objects.get_mut(&object_path).unwrap() = original;

        let changes = serde_json::from_value(json!({"expected_revision":1,"name":"plan.txt","parent_id":null})).unwrap();
        let moved = transaction(async { entries::update(&db, 1, saved.id, changes).await }).await.unwrap();
        let moved = serde_json::to_value(moved).unwrap();
        assert_eq!(moved["path"], "plan.txt");
        assert_eq!(moved["revision"], 2);
        assert_eq!(moved["current_version"]["id"], version_id);

        // The hook can run while disabled and rolls back together with the Project.
        let rolled_back: HostResult<()> = transaction(async {
            Documents.destroying_project(1).await?;
            Err(invalid("fixture", "Roll back"))
        }).await;
        assert!(rolled_back.is_err());
        assert!(entries::show(&db, 1, saved.id).await.is_ok());
        assert_eq!(db.query("SELECT count(*) FROM project_document_cleanup").scalar::<i64>().await.unwrap(), Some(0));

        transaction(async {
            Documents.destroying_project(1).await.unwrap();
            db.query("DELETE FROM projects WHERE id = 1").delete().await.map_err(entries::database_error)?;
            assert_eq!(mock.state.lock().unwrap().objects.len(), 1);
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
        assert!(mock.state.lock().unwrap().objects.is_empty());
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
            let refusal = transaction(async { entries::update(&db, 1, a.id, changes).await })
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
            || async { Ok(()) },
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
            || async { Err(project_not_found()) },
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
        assert!(state.objects.is_empty());
    })
    .await;
}

#[test]
fn document_link_formats_canonical_uri_and_escapes_brackets() {
    assert_eq!(
        document_link("orbit", 341, "Migration orchestrator guide.md"),
        "[Migration orchestrator guide.md](orbit://document/orbit/341)"
    );
    assert_eq!(
        document_link("orbit", 42, "Report [2026] \\ final.md"),
        "[Report \\[2026\\] \\\\ final.md](orbit://document/orbit/42)"
    );
    assert_eq!(
        document_link("orbit", 7, "   "),
        "<orbit://document/orbit/7>"
    );
}

#[tokio::test]
async fn entry_response_emits_link_for_files_and_omits_it_for_folders() {
    fixture(async |db, mock| {
        let dir = folder(&db, 1, "Architecture", None).await;
        let dir_json = serde_json::to_value(EntryResponse::new(dir, "orbit")).unwrap();
        assert!(dir_json.get("link").is_none());

        let file = create_test_file(&db, &mock).await;
        let expected_link = format!("[notes.txt](orbit://document/orbit/{})", file.id);
        let file_json = serde_json::to_value(EntryResponse::new(file, "orbit")).unwrap();
        assert_eq!(file_json["link"], expected_link);
    })
    .await;
}
