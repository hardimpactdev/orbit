//! `annotation:screenshot:upload` and `annotation:screenshot:download` through the real router, on the fleet of
//! [`super::annotations_tests`]: `mac` reaches the Instance environment `env-inst` and Project `shop`; `polar` reaches
//! nothing. Each test Hub keeps its screenshots in its own directory.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use axum::http::{Method, StatusCode};
use data_encoding::HEXLOWER;
use laravel::Application;
use orbit_hub_core::objects::screenshots::{MAX_BYTES, header::fixtures};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::annotations_tests::{MAC, POLAR, capture, create, fleet, project_id, remove};
use crate::AppState;
use crate::api::tests::HubRequests as _;
use crate::db;

/// The screenshot route of annotation `id` for `thread` of `env-inst`.
fn uri(id: &Value, thread: &str) -> String {
    format!("/api/v1/annotations/{id}/screenshot?environment_id=env-inst&thread_id={thread}")
}

struct Answer {
    status: StatusCode,
    json: Value,
    bytes: Vec<u8>,
    content_type: Option<String>,
    etag: Option<String>,
}

async fn send(
    app: &Application,
    ip: IpAddr,
    method: Method,
    uri: &str,
    upload: Option<(&str, Vec<u8>)>,
) -> Answer {
    let mut req = app.request(method, uri).with_ip(ip);
    if let Some((content_type, bytes)) = upload {
        if !content_type.is_empty() {
            req = req.header("content-type", content_type);
        }
        req = req.body(bytes);
    }
    let res = req.await;
    let header = |name: &str| {
        res.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    Answer {
        status: res.status(),
        json: serde_json::from_slice(res.bytes()).unwrap_or(Value::Null),
        bytes: res.bytes().to_vec(),
        content_type: header("content-type"),
        etag: header("etag"),
    }
}

async fn upload(app: &Application, id: &Value, thread: &str, mime: &str, bytes: Vec<u8>) -> Answer {
    send(app, MAC, Method::PUT, &uri(id, thread), Some((mime, bytes))).await
}

async fn download(app: &Application, ip: IpAddr, id: &Value, thread: &str) -> Answer {
    send(app, ip, Method::GET, &uri(id, thread), None).await
}

/// A new annotation of `thread`, by ID.
async fn annotation(app: &Application, thread: &str, capture_id: &str) -> Value {
    let (status, created) = create(
        app,
        None,
        capture(thread, capture_id, "Look", "shop.example.com"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    created["data"]["id"].clone()
}

async fn store_root(app: &Application) -> PathBuf {
    app.resolve::<AppState>()
        .await
        .screenshots
        .root()
        .to_path_buf()
}

/// Every file under `dir`, temp files included.
fn files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files(&path));
        } else {
            out.push(path);
        }
    }
    out
}

async fn assets() -> i64 {
    db::sql("SELECT count(*) FROM annotation_assets")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

/// A PNG of exactly `len` bytes: a valid header, one large `IDAT` and `IEND`.
fn png_of(len: usize) -> Vec<u8> {
    let small = fixtures::png(10, 10);
    let mut out = small[..33].to_vec();
    let data = len - out.len() - 12 - 12;
    out.extend_from_slice(&u32::try_from(data).unwrap().to_be_bytes());
    out.extend_from_slice(b"IDAT");
    out.resize(out.len() + data, 0x55);
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&small[small.len() - 12..]);
    assert_eq!(out.len(), len);
    out
}

#[laravel::test(app = crate::app::testing)]
async fn an_owner_uploads_downloads_and_replays_one_screenshot(app: Application) {
    fleet().await;
    let root = store_root(&app).await;
    let id = annotation(&app, "t1", "cap-1").await;
    let png = fixtures::png(1280, 800);
    let sha256 = HEXLOWER.encode(&Sha256::digest(&png));

    // A content type's parameters and case do not matter; the measured facts answer, never a byte or a path.
    let created = upload(&app, &id, "t1", "Image/PNG; charset=binary", png.clone()).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json);
    let summary = json!({
        "annotation_id": id, "sha256": sha256, "bytes": png.len(), "mime": "image/png",
        "width": 1280, "height": 800, "created_at": created.json["data"]["created_at"],
    });
    assert_eq!(created.json["data"], summary);
    let stored = files(&root);
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert!(
        stored[0].starts_with(root.join(id.to_string())),
        "{stored:?}"
    );

    let fetched = download(&app, MAC, &id, "t1").await;
    assert_eq!(fetched.status, StatusCode::OK);
    assert_eq!(fetched.bytes, png);
    assert_eq!(fetched.content_type.as_deref(), Some("image/png"));
    assert_eq!(fetched.etag, Some(format!("\"{sha256}\"")));

    // A retry of the same bytes, with or without a key, replays the stored screenshot and stores nothing again.
    for key in [None, Some("shot-1")] {
        let mut req = app
            .request(Method::PUT, uri(&id, "t1"))
            .with_ip(MAC)
            .header("content-type", "image/png")
            .body(png.clone());
        if let Some(key) = key {
            req = req.header("idempotency-key", key);
        }
        let res = req.await;
        let again: Value = serde_json::from_slice(res.bytes()).unwrap();
        assert_eq!(res.status(), StatusCode::OK, "{again}");
        assert_eq!(again["data"], summary);
        assert_eq!(again["meta"]["replayed"], true);
    }
    assert_eq!(files(&root), stored);
    // Other bytes never replace it, and leave no file behind.
    let other = upload(&app, &id, "t1", "image/jpeg", fixtures::jpeg(640, 480)).await;
    assert_eq!(
        (other.status, &other.json["error"]["code"]),
        (StatusCode::CONFLICT, &json!("annotation_asset.conflict"))
    );
    assert_eq!(files(&root), stored);
    assert_eq!(download(&app, MAC, &id, "t1").await.bytes, png);

    // Summaries carry the metadata alone: no bytes, no storage key.
    let (status, listed) =
        super::annotations_tests::list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["data"][0]["screenshot"], summary);
    let text = listed.to_string();
    assert!(
        !text.contains("storage_key") && !text.contains(".png"),
        "{text}"
    );
    assert!(text.len() < 4096, "a list never carries image bytes");
    // An annotation without a screenshot says so, and has nothing to download.
    let bare = annotation(&app, "t1", "cap-2").await;
    let (_, listed) =
        super::annotations_tests::list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(listed["data"][1]["screenshot"], Value::Null);
    let none = download(&app, MAC, &bare, "t1").await;
    assert_eq!(
        (none.status, &none.json["error"]["code"]),
        (StatusCode::NOT_FOUND, &json!("not_found"))
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// The Hub took the capture and restarted before its upload: Conn Server's retry gets the same annotation and stores one
/// screenshot. Once removed, no retry brings either back.
#[test]
fn a_browser_capture_interrupted_by_a_restart_finishes_once_and_stays_removed() {
    use laravel::crypt::{Cipher, Encrypter};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let app_key = Encrypter::generate_key(Cipher::Aes256Cbc);
    // Each call is the Hub after another restart.
    let hub = || {
        let agent = crate::bus::fake::Agent::new(|_, _| Ok(json!({})));
        crate::app::testing_on(&path, &app_key, agent)
    };
    let mut body = capture("t1", "cap-1", "Look", "shop.example.com");
    body["target"]["surface"] = json!("conn_browser");
    body["screenshot"] = json!("expected");

    let app = hub();
    let first = laravel::testing::__run(app.scope(async || {
        crate::app::migrate().await.unwrap();
        fleet().await;
        let (status, first) = create(&app, Some("cap-1"), body.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        first["data"]["id"].clone()
    }));
    drop(app);

    let app = hub();
    laravel::testing::__run(app.scope(async || {
        let root = store_root(&app).await;
        for key in ["cap-1", "another"] {
            let (status, again) = create(&app, Some(key), body.clone()).await;
            assert_eq!(status, StatusCode::OK, "{again}");
            assert_eq!(again["meta"]["replayed"], true);
            assert_eq!(again["data"]["id"], first);
            assert_eq!(again["data"]["capture"]["surface"], "conn_browser");
        }
        let png = fixtures::png(4, 3);
        for status in [StatusCode::CREATED, StatusCode::OK] {
            let stored = upload(&app, &first, "t1", "image/png", png.clone()).await;
            assert_eq!(stored.status, status, "{}", stored.json);
        }
        assert_eq!((files(&root).len(), assets().await), (1, 1));

        let mut changed = body.clone();
        changed["capture"]["details"]["selector"] = json!("#other");
        for (key, code) in [
            (Some("cap-1"), "annotation.idempotency_conflict"),
            (None, "annotation.capture_conflict"),
        ] {
            let (status, refused) = create(&app, key, changed.clone()).await;
            assert_eq!(status, StatusCode::CONFLICT, "{refused}");
            assert_eq!(refused["error"]["code"], code);
        }
        let mut unknown = body.clone();
        unknown["target"]["surface"] = json!("unknown_browser");
        let (status, refused) = create(&app, None, unknown).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");

        let (status, removed) = remove(&app, &first, "t1").await;
        assert_eq!(status, StatusCode::OK, "{removed}");
        assert_eq!((files(&root).len(), assets().await), (0, 0));
        std::fs::remove_dir_all(&root).unwrap();
    }));
    drop(app);

    let app = hub();
    laravel::testing::__run(app.scope(async || {
        for key in [Some("cap-1"), Some("another"), None] {
            let (status, refused) = create(&app, key, body.clone()).await;
            assert_eq!(status, StatusCode::CONFLICT, "{refused}");
            assert_eq!(refused["error"]["code"], "annotation.capture_removed");
        }
        let (status, listed) =
            super::annotations_tests::list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
        assert_eq!((status, &listed["data"]), (StatusCode::OK, &json!([])));
        assert_eq!(assets().await, 0);
    }));
}

#[laravel::test(app = crate::app::testing)]
async fn broken_oversized_and_mistyped_uploads_are_refused_and_leave_nothing(app: Application) {
    fleet().await;
    let root = store_root(&app).await;
    let id = annotation(&app, "t1", "cap-1").await;
    let png = fixtures::png(4, 3);
    let mut truncated = png.clone();
    truncated.truncate(png.len() - 1);
    let mut bad_crc = png.clone();
    bad_crc[20] ^= 1;
    let max = usize::try_from(MAX_BYTES).unwrap();
    for (mime, bytes, status, code) in [
        ("", png.clone(), 415, "annotation_asset.unsupported_type"),
        (
            "image/gif",
            png.clone(),
            415,
            "annotation_asset.unsupported_type",
        ),
        (
            "image/jpg",
            png.clone(),
            415,
            "annotation_asset.unsupported_type",
        ),
        ("image/png", Vec::new(), 422, "annotation_asset.empty"),
        ("image/png", truncated, 422, "annotation_asset.truncated"),
        (
            "image/png",
            png[..20].to_vec(),
            422,
            "annotation_asset.truncated",
        ),
        ("image/png", bad_crc, 422, "annotation_asset.malformed"),
        (
            "image/jpeg",
            png.clone(),
            422,
            "annotation_asset.type_mismatch",
        ),
        (
            "image/webp",
            fixtures::jpeg(8, 8),
            422,
            "annotation_asset.type_mismatch",
        ),
        (
            "image/png",
            b"GIF89a....".to_vec(),
            415,
            "annotation_asset.unsupported_type",
        ),
        (
            "image/png",
            png_of(max + 1),
            413,
            "annotation_asset.too_large",
        ),
    ] {
        let refused = upload(&app, &id, "t1", mime, bytes).await;
        assert_eq!(
            (
                refused.status.as_u16(),
                refused.json["error"]["code"].as_str()
            ),
            (status, Some(code)),
            "{mime}: {}",
            refused.json
        );
        assert!(files(&root).is_empty(), "{code} left a file");
    }
    assert_eq!(assets().await, 0);

    // Exactly 8 MiB passes the ceiling, past the framework's 2 MiB body limit.
    let largest = png_of(max);
    let created = upload(&app, &id, "t1", "image/png", largest.clone()).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json);
    assert_eq!(created.json["data"]["bytes"], json!(MAX_BYTES));
    assert_eq!(download(&app, MAC, &id, "t1").await.bytes, largest);
    std::fs::remove_dir_all(&root).unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn only_the_owner_with_access_reaches_a_live_annotations_screenshot(app: Application) {
    fleet().await;
    let root = store_root(&app).await;
    let id = annotation(&app, "t1", "cap-1").await;
    let png = fixtures::png(2, 2);

    // A sibling thread and a missing annotation answer alike; no access is refused; none stores a byte.
    let sibling = upload(&app, &id, "t2", "image/png", png.clone()).await;
    let missing = upload(&app, &json!(9999), "t1", "image/png", png.clone()).await;
    assert_eq!(
        (sibling.status, missing.status),
        (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)
    );
    assert_eq!(sibling.json["error"]["code"], missing.json["error"]["code"]);
    assert!(
        sibling.json["error"].get("details").is_none(),
        "{}",
        sibling.json
    );
    let foreign = send(
        &app,
        POLAR,
        Method::PUT,
        &uri(&id, "t1"),
        Some(("image/png", png.clone())),
    )
    .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN, "{}", foreign.json);
    assert!(files(&root).is_empty());

    assert_eq!(
        upload(&app, &id, "t1", "image/png", png.clone())
            .await
            .status,
        StatusCode::CREATED
    );
    assert_eq!(
        download(&app, MAC, &id, "t2").await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        download(&app, POLAR, &id, "t1").await.status,
        StatusCode::FORBIDDEN
    );
    let unknown = send(
        &app,
        MAC,
        Method::GET,
        &format!("/api/v1/annotations/{id}/screenshot?thread_id=t1"),
        None,
    )
    .await;
    assert_eq!(unknown.status, StatusCode::UNPROCESSABLE_ENTITY);

    // A Project the caller no longer reaches serves nothing.
    let shop = project_id("shop").await;
    let secret = project_id("secret").await;
    let move_to = async |project: i64| {
        db::sql("UPDATE annotations SET project_id = ?1 WHERE id = ?2")
            .unwrap()
            .bind(project)
            .bind(id.as_i64().unwrap())
            .statement()
            .await
            .unwrap();
    };
    move_to(secret).await;
    let refused = download(&app, MAC, &id, "t1").await;
    assert_eq!(
        (refused.status, &refused.json["error"]["code"]),
        (StatusCode::FORBIDDEN, &json!("node_access.required"))
    );
    move_to(shop).await;

    // A removed annotation neither takes nor serves a screenshot.
    let (status, _) = remove(&app, &id, "t1").await;
    assert_eq!(status, StatusCode::OK);
    for answer in [
        upload(&app, &id, "t1", "image/png", fixtures::png(3, 3)).await,
        download(&app, MAC, &id, "t1").await,
    ] {
        assert_eq!(
            (answer.status, &answer.json["error"]["code"]),
            (StatusCode::CONFLICT, &json!("annotation.removed"))
        );
    }
    assert_eq!(assets().await, 0);
    std::fs::remove_dir_all(&root).unwrap();
}

/// A JSON request from `mac`, as its status and body.
async fn post(app: &Application, uri: &str, body: Value) -> (StatusCode, Value) {
    let res = app
        .request(Method::POST, uri)
        .with_ip(MAC)
        .json(&body)
        .await;
    (
        res.status(),
        serde_json::from_str(&res.text()).unwrap_or(Value::Null),
    )
}

/// The annotation `id` as `thread` of `env-inst` lists it.
async fn listed(app: &Application, thread: &str, id: &Value) -> Value {
    let (status, page) = super::annotations_tests::list(
        app,
        MAC,
        &format!("environment_id=env-inst&thread_id={thread}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    page["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == *id)
        .cloned()
        .unwrap_or_else(|| panic!("annotation {id} is not listed: {page}"))
}

async fn count(statement: &'static str) -> i64 {
    db::sql(statement).unwrap().scalar().await.unwrap().unwrap()
}

/// `task:archive` of task 70 purges the screenshots and raw capture context of the pins bound to it and to its
/// subtask 71, after the commit, and keeps each pin's identity, comment, status and binding; another task's pin and an
/// unbound pin keep theirs. From then on a late upload (even of the same bytes), a download, an intake, a claim and a
/// reassignment into or out of the archived task or subtask answer `409 annotations.task_archived`. A repeat archive
/// changes nothing, and a removed pin takes its screenshot file with it.
#[laravel::test(app = crate::app::testing)]
async fn a_task_archive_purges_its_and_its_subtasks_annotation_screenshots_and_refuses_late_writes(
    app: Application,
) {
    fleet().await;
    let s = crate::api::tests::state(&app).await;
    for slug in ["ai-router", "tasks"] {
        let (status, body) = crate::api::tests::call(
            &s,
            Method::POST,
            &format!("/api/v1/extensions/{slug}/enable"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let shop = project_id("shop").await;
    let now = db::ts(chrono::Utc::now());
    db::sql(
        "INSERT INTO tasks (id, project_id, number, parent_id, position, title, brief, status, created_at, updated_at, ended_at)
         VALUES (70, ?1, 70, NULL, NULL, 't', 'b', 'cancelled', ?2, ?2, ?2),
                (71, ?1, NULL, 70, 1, 's', 'b', 'done', ?2, ?2, NULL),
                (80, ?1, 80, NULL, NULL, 'o', 'b', 'running', ?2, ?2, NULL)",
    )
    .unwrap()
    .bind(shop)
    .bind(&now)
    .statement()
    .await
    .unwrap();
    let root = store_root(&app).await;
    let bound = |capture_id: &str, task: Option<i64>| {
        let mut body = capture("t1", capture_id, "Look", "shop.example.com");
        if let Some(task) = task {
            body["task_id"] = json!(task);
        }
        body
    };
    let mut pins = Vec::new();
    for (capture_id, task) in [
        ("cap-parent", Some(70)),
        ("cap-subtask", Some(71)),
        ("cap-other", Some(80)),
        ("cap-free", None),
    ] {
        let (status, created) = create(&app, None, bound(capture_id, task)).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["data"]["id"].clone();
        let answer = upload(&app, &id, "t1", "image/png", fixtures::png(4, 4)).await;
        assert_eq!(answer.status, StatusCode::CREATED, "{}", answer.json);
        pins.push((id, created["data"].clone()));
    }
    let [
        (parent, parent_before),
        (subtask, subtask_before),
        (other, _),
        (free, _),
    ] = <[_; 4]>::try_from(pins).unwrap();
    assert_eq!(
        subtask_before["capture"]["origin"],
        "https://shop.example.com"
    );
    assert_eq!(files(&root).len(), 4);

    let archive = "/api/v1/tasks/70/archive";
    let (status, body) = crate::api::tests::call(&s, Method::POST, archive, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let archived_at = body["data"]["archived_at"].clone();
    assert!(archived_at.is_string(), "{body}");
    // The files went right after the commit: nothing is left queued.
    assert_eq!(files(&root).len(), 2);
    assert_eq!(assets().await, 2);
    assert_eq!(
        count("SELECT count(*) FROM annotation_purge_files").await,
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM archived_annotation_tasks WHERE task_id IN (70, 71)").await,
        2
    );

    for (id, before) in [(&parent, &parent_before), (&subtask, &subtask_before)] {
        let after = listed(&app, "t1", id).await;
        // The scrubbed `{}` payload renders cleanly: empty details and no context field.
        assert_eq!(
            after["capture"],
            json!({
                "environment_id": "env-inst",
                "capture_id": before["capture"]["capture_id"],
                "surface": before["capture"]["surface"],
                "details": {},
            })
        );
        assert_eq!(after["screenshot"], Value::Null);
        for kept in [
            "id",
            "number",
            "status",
            "comment",
            "summary",
            "binding",
            "owner",
            "created_by",
        ] {
            assert_eq!(after[kept], before[kept], "{kept}");
        }
    }
    for id in [&other, &free] {
        let after = listed(&app, "t1", id).await;
        assert_eq!(after["capture"]["origin"], "https://shop.example.com");
        assert!(after["screenshot"].is_object(), "{after}");
    }

    let archived = |status: StatusCode, body: &Value| {
        assert_eq!(
            (status, body["error"]["code"].as_str()),
            (StatusCode::CONFLICT, Some("annotations.task_archived")),
            "{body}"
        );
    };
    // A late upload, even of the bytes it had, is refused before the replay, and stores nothing.
    for id in [&parent, &subtask] {
        let late = upload(&app, id, "t1", "image/png", fixtures::png(4, 4)).await;
        archived(late.status, &late.json);
        let read = download(&app, MAC, id, "t1").await;
        archived(read.status, &read.json);
    }
    assert_eq!((files(&root).len(), assets().await), (2, 2));
    // A late intake that names the archived task or subtask.
    for task in [70, 71] {
        let (status, body) =
            create(&app, None, bound(&format!("cap-late-{task}"), Some(task))).await;
        archived(status, &body);
    }
    let owner = json!({"environment_id": "env-inst", "thread_id": "t1"});
    let (status, body) = post(
        &app,
        &format!("/api/v1/annotations/{subtask}/claim"),
        owner.clone(),
    )
    .await;
    archived(status, &body);
    let reassign = async |id: &Value, task: i64| {
        let revision = listed(&app, "t1", id).await["revision"].clone();
        let mut body = owner.clone();
        body["expected_revision"] = revision;
        body["to"] = json!({"environment_id": "env-inst", "thread_id": "t2"});
        body["task_id"] = json!(task);
        post(&app, &format!("/api/v1/annotations/{id}/reassign"), body).await
    };
    // Into the archived subtask, and out of it.
    let (status, body) = reassign(&other, 71).await;
    archived(status, &body);
    let (status, body) = reassign(&subtask, 80).await;
    archived(status, &body);
    assert_eq!(listed(&app, "t1", &other).await["binding"]["task_id"], 80);

    // A repeat archive changes nothing.
    let (status, again) = crate::api::tests::call(&s, Method::POST, archive, None).await;
    assert_eq!(status, StatusCode::OK, "{again}");
    assert_eq!(again["data"]["archived_at"], archived_at);
    assert_eq!((files(&root).len(), assets().await), (2, 2));

    // A removed pin takes its screenshot file with it.
    let (status, _) = remove(&app, &free, "t1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!((files(&root).len(), assets().await), (1, 1));
    assert_eq!(
        count("SELECT count(*) FROM annotation_purge_files").await,
        0
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[laravel::test(app = crate::app::testing)]
async fn a_screenshot_whose_file_is_gone_is_unavailable_and_keeps_its_metadata(app: Application) {
    fleet().await;
    let root = store_root(&app).await;
    let id = annotation(&app, "t1", "cap-1").await;
    let webp = fixtures::webp_lossless(300, 200);
    let created = upload(&app, &id, "t1", "image/webp", webp.clone()).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.json);
    // A database-only restore: the row is back, the file is not.
    for file in files(&root) {
        std::fs::remove_file(file).unwrap();
    }
    let gone = download(&app, MAC, &id, "t1").await;
    assert_eq!(
        (gone.status, &gone.json["error"]["code"]),
        (
            StatusCode::NOT_FOUND,
            &json!("annotation_asset.unavailable")
        )
    );
    assert_eq!(assets().await, 1);
    // The metadata still answers, and the same bytes still replay rather than store a second row.
    let (_, listed) =
        super::annotations_tests::list(&app, MAC, "environment_id=env-inst&thread_id=t1").await;
    assert_eq!(listed["data"][0]["screenshot"], created.json["data"]);
    let again = upload(&app, &id, "t1", "image/webp", webp).await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.json);
    assert_eq!(assets().await, 1);
    let _ = std::fs::remove_dir_all(&root);
}

/// The upload streams outside the buffered idempotency path; its replay is the stored SHA-256.
#[test]
fn the_upload_is_a_streaming_idempotency_row() {
    let endpoint = crate::api::idempotency::ENDPOINTS
        .iter()
        .find(|e| e.path == "/api/v1/annotations/{}/screenshot")
        .unwrap();
    assert!(endpoint.streaming);
    assert_eq!(endpoint.method, "PUT");
    assert_eq!(endpoint.scope, crate::api::idempotency::Scope::StoredDigest);
}
