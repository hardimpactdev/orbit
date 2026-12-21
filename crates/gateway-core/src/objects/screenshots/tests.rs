use std::convert::Infallible;

use chrono::Utc;
use futures::stream;
use sha2::Sha256;

use super::header::fixtures;
use super::*;
use crate::db::annotations::{self, Binding, Capture, Intake, NewAnnotation, NoTasks};

fn chunks(bytes: &[u8], size: usize) -> impl Stream<Item = Result<Vec<u8>, Infallible>> {
    let parts: Vec<_> = bytes.chunks(size).map(|c| Ok(c.to_vec())).collect();
    stream::iter(parts)
}

fn digest(bytes: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(bytes))
}

/// The files under `dir`, recursively.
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

fn store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path().join(DIR));
    (dir, store)
}

async fn refused(store: &Store, declared: Mime, bytes: &[u8]) -> IngestError {
    let error = store
        .ingest(declared, chunks(bytes, 4096))
        .await
        .expect_err("the upload is refused");
    assert!(files(store.root()).is_empty(), "{error}: a file was left");
    error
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
    out.extend_from_slice(&header::IEND);
    assert_eq!(out.len(), len);
    out
}

#[tokio::test]
async fn valid_screenshots_stage_with_their_type_dimensions_and_digest() {
    let (_dir, store) = store();
    for (bytes, mime, width, height) in [
        (fixtures::png(1440, 900), Mime::Png, 1440, 900),
        (fixtures::jpeg(1920, 1080), Mime::Jpeg, 1920, 1080),
        (fixtures::webp_lossy(800, 600), Mime::Webp, 800, 600),
        (fixtures::webp_lossless(64, 32), Mime::Webp, 64, 32),
        (fixtures::webp_extended(5000, 4000), Mime::Webp, 5000, 4000),
    ] {
        // One byte at a time: the header and the trailer straddle every chunk boundary.
        let staged = store.ingest(mime, chunks(&bytes, 1)).await.unwrap();
        assert_eq!(
            (staged.mime, staged.width, staged.height),
            (mime, width, height)
        );
        assert_eq!(staged.bytes, bytes.len() as u64);
        assert_eq!(staged.sha256, digest(&bytes));
        assert_eq!(std::fs::read(&staged.temp).unwrap(), bytes);
        let temp = staged.temp.to_path_buf();
        drop(staged);
        assert!(!temp.exists(), "a dropped upload keeps no file");
    }
}

#[tokio::test]
async fn the_ceiling_is_exactly_eight_mebibytes() {
    let (_dir, store) = store();
    let limit = usize::try_from(MAX_BYTES).unwrap();
    assert_eq!(limit, 8_388_608);
    let at_limit = png_of(limit);
    let staged = store
        .ingest(Mime::Png, chunks(&at_limit, 64 * 1024))
        .await
        .unwrap();
    assert_eq!(staged.bytes, MAX_BYTES);
    drop(staged);

    let over = png_of(limit + 1);
    assert!(matches!(
        refused(&store, Mime::Png, &over).await,
        IngestError::TooLarge
    ));
}

#[tokio::test]
async fn an_endless_upload_stops_at_the_ceiling() {
    let (_dir, store) = store();
    let head = fixtures::png(10, 10)[..33].to_vec();
    // The stream never ends: only the ceiling can stop the upload.
    let endless = stream::iter(std::iter::once(head).chain(std::iter::repeat(vec![0; 1 << 20])))
        .map(Ok::<_, Infallible>);
    let error = store.ingest(Mime::Png, endless).await.unwrap_err();
    assert!(matches!(error, IngestError::TooLarge));
    assert_eq!(error.code(), "annotation_asset.too_large");
    assert!(files(store.root()).is_empty());
}

#[tokio::test]
async fn empty_truncated_and_malformed_uploads_are_refused_without_a_file() {
    let (_dir, store) = store();
    assert!(matches!(
        refused(&store, Mime::Png, b"").await,
        IngestError::Empty
    ));
    let png = fixtures::png(3, 4);
    assert!(matches!(
        refused(&store, Mime::Png, &png[..20]).await,
        IngestError::Truncated
    ));
    assert!(matches!(
        refused(&store, Mime::Png, &png[..png.len() - 1]).await,
        IngestError::Truncated
    ));
    let webp = fixtures::webp_lossy(3, 4);
    assert!(matches!(
        refused(&store, Mime::Webp, &webp[..webp.len() - 2]).await,
        IngestError::Truncated
    ));
    let mut padded = fixtures::jpeg(3, 4);
    padded.push(0);
    assert!(matches!(
        refused(&store, Mime::Jpeg, &padded).await,
        IngestError::Truncated
    ));
    let mut bad_crc = png.clone();
    bad_crc[17] ^= 0xFF;
    assert!(matches!(
        refused(&store, Mime::Png, &bad_crc).await,
        IngestError::Malformed(Mime::Png, _)
    ));
    assert!(matches!(
        refused(&store, Mime::Png, b"GIF89a\x01\x00\x01\x00\x00\x00\x00").await,
        IngestError::Unrecognized
    ));
}

#[tokio::test]
async fn a_jpeg_without_a_frame_header_in_the_first_mebibyte_is_malformed() {
    let (_dir, store) = store();
    let mut bytes = vec![0xFF, 0xD8];
    // Seventeen 64 KiB application segments before any frame header.
    for _ in 0..17 {
        bytes.extend_from_slice(&[0xFF, 0xE1, 0xFF, 0xFF]);
        bytes.resize(bytes.len() + 0xFFFD, 0);
    }
    bytes.extend_from_slice(&fixtures::jpeg(3, 4)[20..]);
    assert!(matches!(
        refused(&store, Mime::Jpeg, &bytes).await,
        IngestError::Malformed(Mime::Jpeg, _)
    ));
}

#[tokio::test]
async fn a_mebibyte_of_jpeg_markers_in_tiny_chunks_is_refused_after_linear_work() {
    let (_dir, store) = store();
    let mut fill = vec![0xFF, 0xD8];
    fill.resize(HEADER_WINDOW + 64, 0xFF);
    let mut segments = vec![0xFF, 0xD8];
    while segments.len() < HEADER_WINDOW + 64 {
        segments.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x02]);
    }
    // At 16 bytes a chunk, re-reading the whole head for each chunk took seconds; the bound in
    // `header::tests::a_reader_scans_a_growing_jpeg_prefix_in_linear_work` keeps it linear.
    for bytes in [fill, segments] {
        let error = store
            .ingest(Mime::Jpeg, chunks(&bytes, 16))
            .await
            .unwrap_err();
        assert!(
            matches!(error, IngestError::Malformed(Mime::Jpeg, _)),
            "{error}"
        );
        assert!(files(store.root()).is_empty());
    }
}

#[tokio::test]
async fn a_declared_type_that_is_not_the_bytes_is_refused_from_the_signature() {
    let (_dir, store) = store();
    for (bytes, declared, actual) in [
        (fixtures::png(3, 4), Mime::Jpeg, Mime::Png),
        (fixtures::jpeg(3, 4), Mime::Webp, Mime::Jpeg),
        (fixtures::webp_lossy(3, 4), Mime::Png, Mime::Webp),
    ] {
        // The signature alone decides it: the rest of the header never arrives.
        let signature = &bytes[..12];
        let error = refused(&store, declared, signature).await;
        assert!(
            matches!(error, IngestError::Mismatch { declared: d, actual: a } if d == declared && a == actual),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_failing_client_stream_leaves_no_file() {
    let (_dir, store) = store();
    let png = fixtures::png(3, 4);
    let parts = vec![Ok(png[..40].to_vec()), Err("connection reset")];
    let error = store
        .ingest(Mime::Png, stream::iter(parts))
        .await
        .unwrap_err();
    assert!(matches!(error, IngestError::Read(ref e) if e == "connection reset"));
    assert!(files(store.root()).is_empty());
}

#[tokio::test]
async fn an_upload_dropped_half_way_leaves_no_file() {
    let (_dir, store) = store();
    let (tx, rx) = futures::channel::mpsc::unbounded::<Result<Vec<u8>, Infallible>>();
    tx.unbounded_send(Ok(fixtures::png(3, 4)[..40].to_vec()))
        .unwrap();
    let mut upload = Box::pin(store.ingest(Mime::Png, rx));
    // Drive the upload until it has its temp file and waits for more of the body.
    while files(&store.temp_dir()).is_empty() {
        assert!(futures::poll!(upload.as_mut()).is_pending());
        tokio::task::yield_now().await;
    }
    for _ in 0..16 {
        assert!(futures::poll!(upload.as_mut()).is_pending());
        tokio::task::yield_now().await;
    }
    drop(upload);
    assert!(files(store.root()).is_empty());
    drop(tx);
}

#[laravel::test(app = crate::testing::testing)]
async fn sweep_removes_temp_files_a_stopped_gateway_left() {
    let (_dir, store) = store();
    assert_eq!(store.sweep().await.unwrap(), Swept::default());
    std::fs::create_dir_all(store.temp_dir()).unwrap();
    std::fs::write(store.temp_dir().join("upload-left"), b"x").unwrap();
    assert_eq!(
        store.sweep().await.unwrap(),
        Swept {
            uploads: 1,
            purged: 0
        }
    );
    assert!(files(store.root()).is_empty());
}

#[test]
fn the_store_sits_beside_the_database() {
    assert_eq!(
        Store::beside(Path::new("/var/lib/orbit/orbit.db")).root(),
        Path::new("/var/lib/orbit/annotation-assets")
    );
}

fn owner(thread: &str) -> Owner {
    Owner {
        environment_id: "env-1".into(),
        thread_id: thread.into(),
    }
}

async fn annotation(capture_id: &str, thread: &str) -> i64 {
    annotation_on(capture_id, thread, None).await
}

/// An annotation bound to `task_id`, with raw capture context in its payload.
async fn annotation_on(capture_id: &str, thread: &str, task_id: Option<i64>) -> i64 {
    let project = match crate::db::projects::get_project("shop").await.unwrap() {
        Some(p) => p.id,
        None => crate::testing::project("shop").await,
    };
    let new = NewAnnotation {
        notification: annotations::OwnerNotification::None,
        screenshot_expected: false,
        capture: Capture {
            environment_id: "env-1".into(),
            capture_id: capture_id.into(),
            surface: "chrome".into(),
            comment: "Fix the button".into(),
            payload: serde_json::from_str(
                r#"{"origin":"https://shop.example.com","panel_id":"p1","details":{"x":1}}"#,
            )
            .unwrap(),
        },
        created_by: "node:station".into(),
        owner: owner(thread),
        project_id: project,
        instance_id: None,
        binding: Binding {
            task_id,
            attempt_id: None,
        },
    };
    match annotations::intake(&new, None, &NoTasks, Utc::now())
        .await
        .unwrap()
    {
        Intake::Created(a) => a.id,
        other => panic!("{other:?}"),
    }
}

async fn staged(store: &Store, bytes: &[u8]) -> Staged {
    store.ingest(Mime::Png, chunks(bytes, 1024)).await.unwrap()
}

#[laravel::test(app = crate::testing::testing)]
async fn the_same_bytes_replay_and_other_bytes_conflict() {
    let (_dir, store) = store();
    let id = annotation("cap-1", "t1").await;
    let first = fixtures::png(1440, 900);

    let created = match store
        .attach(id, &owner("t1"), staged(&store, &first).await, Utc::now())
        .await
        .unwrap()
    {
        Attach::Created(asset) => asset,
        other => panic!("{other:?}"),
    };
    assert_eq!(created.sha256, digest(&first));
    assert_eq!(
        (created.bytes, created.mime, created.width, created.height),
        (first.len() as u64, Mime::Png, 1440, 900)
    );
    let published = files(store.root());
    assert_eq!(published, vec![store.root().join(&created.storage_key)]);
    assert_eq!(std::fs::read(&published[0]).unwrap(), first);

    let retry = store
        .attach(id, &owner("t1"), staged(&store, &first).await, Utc::now())
        .await
        .unwrap();
    assert_eq!(retry, Attach::Replayed(created.clone()));

    let other = fixtures::png(1440, 901);
    let conflict = store
        .attach(id, &owner("t1"), staged(&store, &other).await, Utc::now())
        .await
        .unwrap();
    assert_eq!(conflict, Attach::Conflict);
    assert_eq!(files(store.root()), published, "nothing else was stored");
    assert_eq!(
        annotation_assets::get(id, &owner("t1")).await.unwrap(),
        Some(created)
    );
}

#[laravel::test(app = crate::testing::testing)]
async fn other_owners_and_removed_annotations_are_refused() {
    let (_dir, store) = store();
    let png = fixtures::png(3, 4);
    let id = annotation("cap-1", "t1").await;

    let foreign = store
        .attach(id, &owner("t2"), staged(&store, &png).await, Utc::now())
        .await
        .unwrap();
    assert_eq!(foreign, Attach::NotFound);
    let missing = store
        .attach(
            id + 100,
            &owner("t1"),
            staged(&store, &png).await,
            Utc::now(),
        )
        .await
        .unwrap();
    assert_eq!(missing, Attach::NotFound);

    annotations::remove(id, &owner("t1"), Utc::now())
        .await
        .unwrap();
    let removed = store
        .attach(id, &owner("t1"), staged(&store, &png).await, Utc::now())
        .await
        .unwrap();
    assert_eq!(removed, Attach::Removed);
    let foreign_removed = store
        .attach(id, &owner("t2"), staged(&store, &png).await, Utc::now())
        .await
        .unwrap();
    assert_eq!(foreign_removed, Attach::NotFound);
    assert!(files(store.root()).is_empty());
}

#[laravel::test(app = crate::testing::testing)]
async fn a_missing_file_after_a_database_only_restore_is_unavailable() {
    let (_dir, store) = store();
    let png = fixtures::png(3, 4);
    let id = annotation("cap-1", "t1").await;
    let Attach::Created(asset) = store
        .attach(id, &owner("t1"), staged(&store, &png).await, Utc::now())
        .await
        .unwrap()
    else {
        panic!("created");
    };

    match store.open(id, &owner("t1")).await.unwrap() {
        Fetch::Found {
            asset: found,
            mut file,
        } => {
            assert_eq!(found, asset);
            let mut read = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut file, &mut read)
                .await
                .unwrap();
            assert_eq!(read, png);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        store.open(id, &owner("t2")).await.unwrap(),
        Fetch::NotFound
    ));

    std::fs::remove_dir_all(store.root()).unwrap();
    match store.open(id, &owner("t1")).await.unwrap() {
        Fetch::Unavailable(found) => assert_eq!(found, asset),
        other => panic!("{other:?}"),
    }
    // The metadata and the annotation stay as they were.
    assert_eq!(
        annotation_assets::get(id, &owner("t1")).await.unwrap(),
        Some(asset)
    );
    assert!(
        annotations::get(id, &owner("t1"), &NoTasks)
            .await
            .unwrap()
            .is_some()
    );
}

#[laravel::test(app = crate::testing::testing)]
async fn summaries_carry_no_bytes_or_storage_key() {
    let (_dir, store) = store();
    let id = annotation("cap-1", "t1").await;
    let Attach::Created(asset) = store
        .attach(
            id,
            &owner("t1"),
            staged(&store, &fixtures::png(3, 4)).await,
            Utc::now(),
        )
        .await
        .unwrap()
    else {
        panic!("created");
    };
    let summary = serde_json::to_value(&asset).unwrap();
    let mut keys: Vec<_> = summary.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "annotation_id",
            "bytes",
            "created_at",
            "height",
            "mime",
            "sha256",
            "width"
        ]
    );
    assert_eq!(summary["mime"], "image/png");
}

async fn attached(store: &Store, id: i64, bytes: &[u8]) -> Asset {
    match store
        .attach(id, &owner("t1"), staged(store, bytes).await, Utc::now())
        .await
        .unwrap()
    {
        Attach::Created(asset) => asset,
        other => panic!("{other:?}"),
    }
}

async fn queued() -> Vec<String> {
    crate::db::sql("SELECT storage_key FROM annotation_purge_files ORDER BY storage_key")
        .unwrap()
        .select()
        .await
        .unwrap()
        .iter()
        .map(|r| r.try_get(0).unwrap())
        .collect()
}

fn sorted(mut keys: Vec<String>) -> Vec<String> {
    keys.sort();
    keys
}

#[laravel::test(app = crate::testing::testing)]
async fn a_task_archive_purges_parent_and_subtask_screenshots_after_the_commit() {
    let (_dir, store) = store();
    let png = fixtures::png(3, 4);
    // Task 10 is the parent, 11 its subtask; 12 is another Task and the last pin has none.
    let parent = annotation_on("cap-1", "t1", Some(10)).await;
    let subtask = annotation_on("cap-2", "t1", Some(11)).await;
    let other = annotation_on("cap-3", "t1", Some(12)).await;
    let unbound = annotation_on("cap-4", "t1", None).await;
    let parent_asset = attached(&store, parent, &png).await;
    let subtask_asset = attached(&store, subtask, &png).await;
    let other_asset = attached(&store, other, &png).await;

    // In the archive's transaction: the rows go and the keys queue, but every file stays until the commit.
    crate::db::transaction(async |_| {
        annotations::purge_archived(&[10, 11], Utc::now()).await?;
        assert!(
            store.drain_purged().await.is_err(),
            "no unlink inside a transaction"
        );
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(files(store.root()).len(), 3);
    assert_eq!(
        queued().await,
        sorted(vec![
            parent_asset.storage_key.clone(),
            subtask_asset.storage_key.clone()
        ])
    );
    for id in [parent, subtask] {
        assert_eq!(
            annotation_assets::get(id, &owner("t1")).await.unwrap(),
            None
        );
        let scrubbed = annotations::get(id, &owner("t1"), &NoTasks)
            .await
            .unwrap()
            .unwrap();
        assert!(scrubbed.payload.is_empty());
        assert_eq!(scrubbed.comment, "Fix the button");
    }
    for id in [other, unbound] {
        let kept = annotations::get(id, &owner("t1"), &NoTasks)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.payload["origin"], "https://shop.example.com");
    }

    assert_eq!(store.drain_purged().await.unwrap(), 2);
    assert_eq!(
        files(store.root()),
        vec![store.root().join(&other_asset.storage_key)]
    );
    assert!(queued().await.is_empty());

    // A late upload is refused before the replay of the same bytes; another Task's pin still replays.
    for id in [parent, subtask] {
        let late = store
            .attach(id, &owner("t1"), staged(&store, &png).await, Utc::now())
            .await
            .unwrap();
        assert_eq!(late, Attach::Archived);
        assert_eq!(
            annotation_assets::standing(id, &owner("t1")).await.unwrap(),
            Standing::Archived
        );
    }
    // Another thread still learns nothing about an archived pin.
    assert_eq!(
        annotation_assets::standing(parent, &owner("t2"))
            .await
            .unwrap(),
        Standing::NotFound
    );
    let replay = store
        .attach(other, &owner("t1"), staged(&store, &png).await, Utc::now())
        .await
        .unwrap();
    assert_eq!(replay, Attach::Replayed(other_asset));

    // A repeated archive changes nothing more.
    assert_eq!(
        annotations::purge_archived(&[10, 11], Utc::now())
            .await
            .unwrap(),
        annotations::Purge::default()
    );
    assert_eq!(store.drain_purged().await.unwrap(), 0);
    assert_eq!(files(store.root()).len(), 1);
}

#[laravel::test(app = crate::testing::testing)]
async fn a_rolled_back_archive_purges_nothing() {
    let (_dir, store) = store();
    let id = annotation_on("cap-1", "t1", Some(10)).await;
    let asset = attached(&store, id, &fixtures::png(3, 4)).await;
    let failed = crate::db::transaction(async |_| {
        annotations::purge_archived(&[10], Utc::now()).await?;
        Err::<(), _>(laravel::Error::msg("the archive failed later"))
    })
    .await;
    assert!(failed.is_err());
    assert!(queued().await.is_empty());
    assert_eq!(store.drain_purged().await.unwrap(), 0);
    assert_eq!(
        annotation_assets::get(id, &owner("t1")).await.unwrap(),
        Some(asset.clone())
    );
    assert_eq!(
        files(store.root()),
        vec![store.root().join(&asset.storage_key)]
    );
    assert!(!annotations::task_archived(Some(10)).await.unwrap());
}

#[laravel::test(app = crate::testing::testing)]
async fn a_removed_pin_leaves_no_screenshot_file() {
    let (_dir, store) = store();
    let id = annotation("cap-1", "t1").await;
    let asset = attached(&store, id, &fixtures::png(3, 4)).await;
    annotations::remove(id, &owner("t1"), Utc::now())
        .await
        .unwrap();
    assert_eq!(queued().await, vec![asset.storage_key]);
    assert_eq!(store.drain_purged().await.unwrap(), 1);
    assert!(files(store.root()).is_empty());
    assert!(queued().await.is_empty());
}

#[laravel::test(app = crate::testing::testing)]
async fn a_failed_unlink_stays_queued_and_sweep_retries_it_at_startup() {
    let (_dir, store) = store();
    let enqueue = async |key: &str| {
        crate::db::sql(
            "INSERT INTO annotation_purge_files (storage_key, created_at) VALUES (?1, ?2)",
        )
        .unwrap()
        .bind(key)
        .bind(crate::db::ts(Utc::now()))
        .statement()
        .await
        .unwrap();
    };
    // A file already gone counts as unlinked.
    enqueue("7/gone.png").await;
    // A non-empty directory where the file should be cannot be unlinked; nor can a key that leaves the store.
    let blocked = store.root().join("8/blocked.png");
    std::fs::create_dir_all(blocked.join("inside")).unwrap();
    enqueue("8/blocked.png").await;
    enqueue("../outside.png").await;

    assert_eq!(store.drain_purged().await.unwrap(), 1);
    assert_eq!(queued().await, ["../outside.png", "8/blocked.png"]);

    // The next startup retries what is still queued.
    std::fs::remove_dir_all(&blocked).unwrap();
    std::fs::write(&blocked, b"x").unwrap();
    assert_eq!(
        store.sweep().await.unwrap(),
        Swept {
            uploads: 0,
            purged: 1
        }
    );
    assert!(files(store.root()).is_empty());
    assert_eq!(queued().await, ["../outside.png"]);
}
