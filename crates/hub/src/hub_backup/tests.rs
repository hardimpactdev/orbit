use std::collections::BTreeMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

use orbit_hub_core::release_storage::S3Error;

use super::*;
use crate::app;

/// A bucket in memory, enough to publish through.
#[derive(Default)]
struct MemoryStore {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    fail_puts: AtomicBool,
}

impl ObjectStore for MemoryStore {
    async fn put(&self, key: &str, bytes: Vec<u8>, _: &str) -> Result<(), S3Error> {
        if self.fail_puts.load(Ordering::Relaxed) {
            return Err(S3Error::Response {
                status: Some(403),
                reason: format!(
                    "https://s3.example/orbit-releases/{key}?X-Amz-Signature=abc denied"
                ),
            });
        }
        self.objects.lock().expect("lock").insert(key.into(), bytes);
        Ok(())
    }

    async fn get(&self, key: &str, _: usize) -> Result<Option<Vec<u8>>, S3Error> {
        Ok(self.objects.lock().expect("lock").get(key).cloned())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, S3Error> {
        Ok(self
            .objects
            .lock()
            .expect("lock")
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }

    async fn delete(&self, key: &str) -> Result<(), S3Error> {
        self.objects.lock().expect("lock").remove(key);
        Ok(())
    }
}

fn key() -> BackupKey {
    BackupKey::from_bytes([5; 32])
}

#[tokio::test(start_paused = true)]
async fn hourly_schedule_never_overlaps_and_retries_after_failures() {
    let started = Arc::new(AtomicUsize::new(0));
    let active = Arc::new(AtomicUsize::new(0));
    let max_active = Arc::new(AtomicUsize::new(0));
    let job = {
        let (started, active, max_active) = (
            Arc::clone(&started),
            Arc::clone(&active),
            Arc::clone(&max_active),
        );
        move || {
            let (started, active, max_active) = (
                Arc::clone(&started),
                Arc::clone(&active),
                Arc::clone(&max_active),
            );
            async move {
                let run = started.fetch_add(1, Ordering::SeqCst);
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(now, Ordering::SeqCst);
                // The second run outlasts a whole period; the first fails.
                let work = if run == 1 {
                    PERIOD + PERIOD / 2
                } else {
                    Duration::from_mins(5)
                };
                tokio::time::sleep(work).await;
                active.fetch_sub(1, Ordering::SeqCst);
                if run == 0 {
                    Err(BackupError::new(Stage::Upload, "injected failure"))
                } else {
                    Ok(Outcome::Published {
                        generation: format!("g{run}"),
                    })
                }
            }
        }
    };
    let worker = tokio::spawn(run_every(FIRST_DELAY, PERIOD, job));

    tokio::time::sleep(FIRST_DELAY - Duration::from_secs(1)).await;
    assert_eq!(
        started.load(Ordering::SeqCst),
        0,
        "waits for the first delay"
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(started.load(Ordering::SeqCst), 1);
    // After the failed first run, the worker is still alive and runs the next hour.
    tokio::time::sleep(PERIOD).await;
    assert_eq!(
        started.load(Ordering::SeqCst),
        2,
        "a failure is retried next hour"
    );
    assert!(!worker.is_finished(), "a failure never ends the worker");
    // The second run takes 1.5 periods: the tick in between is skipped, not run concurrently.
    tokio::time::sleep(PERIOD * 4).await;
    assert!(started.load(Ordering::SeqCst) >= 4);
    assert_eq!(max_active.load(Ordering::SeqCst), 1, "runs never overlap");
    worker.abort();
}

#[tokio::test]
async fn a_second_run_is_skipped_while_one_is_in_progress() {
    let (release, wait) = tokio::sync::oneshot::channel::<()>();
    let first = tokio::spawn(guarded(async move {
        wait.await.expect("released");
        Ok(Outcome::Published {
            generation: "first".into(),
        })
    }));
    while !RUNNING.load(Ordering::Acquire) {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        guarded(async { panic!("must not run while another run holds the guard") }).await,
        Ok(Outcome::Skipped)
    );
    release.send(()).expect("first run waiting");
    assert!(matches!(
        first.await.expect("joined"),
        Ok(Outcome::Published { .. })
    ));
    assert_eq!(
        guarded(async { Err(BackupError::new(Stage::Snapshot, "x")) })
            .await
            .map_err(|err| err.stage),
        Err(Stage::Snapshot),
        "the guard is released after a run"
    );
}

#[tokio::test]
async fn snapshots_committed_wal_data_and_publishes_only_encrypted_objects() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("live.db");
    let app = app::tool(
        path.to_str().unwrap(),
        orbit_hub_core::access::WireGuardNetwork::testing(),
    );
    let store = MemoryStore::default();
    app.scope(async || {
        app::migrate().await?;
        db::sql("CREATE TABLE sample (secret TEXT)")?
            .statement()
            .await?;
        db::sql("INSERT INTO sample VALUES ('plaintext-hub-row-marker')")?
            .statement()
            .await?;
        assert!(
            path.with_extension("db-wal").is_file(),
            "live database is in WAL mode"
        );

        let outcome = run_with(&store, &key(), dir.path(), &[]).await.unwrap();
        let Outcome::Published { generation } = outcome else {
            panic!("expected a published generation, got {outcome:?}");
        };
        let status = read_status().await?.expect("status row");
        assert_eq!(status.last_generation.as_deref(), Some(generation.as_str()));
        assert!(status.last_success_at.is_some());
        assert_eq!(status.last_failure_stage, None);
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();

    // No plaintext copy is left behind next to the database.
    let leftovers: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".orbit-hub-backup-")
        })
        .collect();
    assert!(leftovers.is_empty(), "plaintext stage removed");

    let objects = store.objects.lock().unwrap();
    for (name, bytes) in objects.iter() {
        assert!(
            !bytes
                .windows(b"plaintext-hub-row-marker".len())
                .any(|w| w == b"plaintext-hub-row-marker"),
            "{name} leaks plaintext"
        );
    }
    let latest: hub_backup::Pointer =
        serde_json::from_slice(&objects[hub_backup::LATEST_KEY]).unwrap();
    let restored = hub_backup::decrypt(&key(), &objects[&latest.db_key]).unwrap();
    let copy = dir.path().join("restored.db");
    fs::write(&copy, restored.as_slice()).unwrap();
    let conn = Connection::open(&copy).unwrap();
    let secret: String = conn
        .query_row("SELECT secret FROM sample", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        secret, "plaintext-hub-row-marker",
        "committed WAL data is in the backup"
    );
}

#[tokio::test]
async fn integrity_check_refuses_a_corrupt_copy_before_upload() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("corrupt.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA page_size = 1024;
             CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT);
             CREATE INDEX t_v ON t (v);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2000)
             INSERT INTO t (v) SELECT printf('row-%08d', i) FROM n;",
        )
        .unwrap();
    }
    check_integrity(&path).await.expect("healthy copy passes");
    let mut bytes = fs::read(&path).unwrap();
    // Scramble pages after the schema page, as a torn or bit-rotted copy would.
    for byte in &mut bytes[4 * 1024..12 * 1024] {
        *byte ^= 0x5a;
    }
    fs::write(&path, &bytes).unwrap();
    let err = check_integrity(&path)
        .await
        .expect_err("corrupt copy refused");
    assert_eq!(err.stage, Stage::Integrity);

    // Not a database at all.
    let garbage = dir.path().join("garbage.db");
    fs::write(&garbage, vec![0x42; 8192]).unwrap();
    assert_eq!(
        check_integrity(&garbage).await.unwrap_err().stage,
        Stage::Integrity
    );
}

#[test]
fn hub_backup_status_persists_across_restarts() {
    for name in orbit_hub_core::state::DATABASE_NAMES {
        backup_status_persists(name);
    }
}

fn backup_status_persists(name: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(name);
    let first = app::tool(
        path.to_str().unwrap(),
        orbit_hub_core::access::WireGuardNetwork::testing(),
    );
    let store = MemoryStore::default();
    store.fail_puts.store(true, Ordering::Relaxed);
    laravel::testing::__run(first.scope(async || {
        app::migrate().await.unwrap();
        assert_eq!(read_status().await.unwrap(), None);
        let err = run_with(&store, &key(), dir.path(), &[]).await.unwrap_err();
        assert_eq!(err.stage, Stage::Upload);
        laravel::db::default_connection().unwrap().close().await;
    }));
    drop(first);

    let second = app::tool(
        path.to_str().unwrap(),
        orbit_hub_core::access::WireGuardNetwork::testing(),
    );
    laravel::testing::__run(second.scope(async || {
        let status = read_status()
            .await
            .unwrap()
            .expect("row survives a restart");
        assert!(status.last_attempt_at.is_some());
        assert_eq!(status.last_success_at, None);
        assert_eq!(status.last_failure_stage.as_deref(), Some("upload"));
        let error = status.last_error_sanitized.expect("error kept");
        assert!(!error.contains("https://"), "{error}");
        assert!(!error.contains("X-Amz-Signature"), "{error}");

        // A later success clears the failure and keeps the generation.
        store.fail_puts.store(false, Ordering::Relaxed);
        run_with(&store, &key(), dir.path(), &[]).await.unwrap();
        laravel::db::default_connection().unwrap().close().await;
    }));
    drop(second);

    let third = app::tool(
        path.to_str().unwrap(),
        orbit_hub_core::access::WireGuardNetwork::testing(),
    );
    laravel::testing::__run(third.scope(async || {
        let status = read_status().await.unwrap().expect("row");
        assert!(status.last_success_at.is_some());
        assert!(status.last_generation.is_some());
        assert_eq!(status.last_failure_stage, None);
        assert_eq!(status.last_error_sanitized, None);
    }));
}

#[test]
fn sanitized_errors_redact_secrets_urls_and_presigned_queries() {
    let access = "AKIAEXAMPLEACCESSKEY";
    let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    let raw = format!(
        "S3 returned HTTP 403: denied for {access} with {secret} at \
         https://s3.example.com/orbit-releases/hub-backups/latest.json?X-Amz-Credential=x&X-Amz-Signature=deadbeef \
         and X-Amz-Signature=cafe Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123456789"
    );
    let clean = sanitize(&raw, &[access, secret]);
    for leaked in [
        access,
        secret,
        "https://",
        "X-Amz-Signature",
        "deadbeef",
        "cafe",
    ] {
        assert!(!clean.contains(leaked), "{leaked} leaked into {clean}");
    }
    assert!(clean.starts_with("S3 returned HTTP 403: denied"), "{clean}");
    assert!(sanitize(&"x".repeat(5000), &[]).chars().count() <= MAX_ERROR_CHARS);
}
