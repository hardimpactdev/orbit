//! Opt-in local JetStream integration regression for [`orbit_proto::object::write_once`].
//!
//! Run with:
//! `ORBIT_TEST_NATS_SERVER=/srv/orbit-runtime/current/bin/nats-server dev/cargo.sh test -p orbit-proto --test object_write_once -- --ignored --nocapture`

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Child, Command, Stdio};
use std::task::{Context, Poll};
use std::time::Duration;

use async_nats::jetstream::object_store::{Config, ObjectStore};
use orbit_proto::object;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, ReadBuf};
use uuid::Uuid;

struct DisposableNats {
    child: Child,
    url: String,
    dir: PathBuf,
}

impl DisposableNats {
    async fn start() -> Self {
        let bin = std::env::var("ORBIT_TEST_NATS_SERVER")
            .expect("set ORBIT_TEST_NATS_SERVER to the test nats-server binary");
        let dir = std::env::temp_dir().join(format!("orbit-proto-write-once-{}", Uuid::new_v4()));
        let ports = dir.join("ports");
        let store = dir.join("store");
        fs::create_dir_all(&ports).expect("create disposable NATS ports directory");

        let child = Command::new(bin)
            .args(["-js", "-a", "127.0.0.1", "-p", "-1", "-sd"])
            .arg(&store)
            .arg("--ports_file_dir")
            .arg(&ports)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn disposable local nats-server");

        let mut nats = Self {
            child,
            url: String::new(),
            dir,
        };
        nats.url = wait_for_nats_url(&ports).await;
        nats
    }
}

impl Drop for DisposableNats {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

async fn wait_for_nats_url(ports_dir: &Path) -> String {
    for _ in 0..100 {
        let ports_file = fs::read_dir(ports_dir)
            .into_iter()
            .flatten()
            .flatten()
            .find(|entry| entry.path().extension().is_some_and(|ext| ext == "ports"));
        if let Some(entry) = ports_file
            && let Ok(bytes) = fs::read(entry.path())
            && let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(url) = parsed["nats"][0].as_str()
        {
            return url.to_owned();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("nats-server wrote no ports file in {}", ports_dir.display());
}

/// Yields `bytes` and then fails with an I/O error to simulate an interrupted partial upload
/// after at least one chunk has been published to JetStream.
struct FailingReader {
    bytes: Vec<u8>,
    offset: usize,
}

impl AsyncRead for FailingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.offset < self.bytes.len() {
            let remaining = &self.bytes[self.offset..];
            let to_copy = remaining.len().min(buf.remaining());
            buf.put_slice(&remaining[..to_copy]);
            self.offset += to_copy;
            Poll::Ready(Ok(()))
        } else {
            Poll::Ready(Err(io::Error::other("simulated mid-upload read failure")))
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

async fn read_object(store: &ObjectStore, name: &str) -> Vec<u8> {
    let mut reader = store
        .get(name)
        .await
        .unwrap_or_else(|e| panic!("get object {name}: {e}"));
    let mut bytes = Vec::new();
    reader
        .read_to_end(&mut bytes)
        .await
        .unwrap_or_else(|e| panic!("read object {name}: {e}"));
    bytes
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_write_once_multichunk_duplicate_partial_and_fresh_key_retry() {
    let nats = DisposableNats::start().await;
    let client = async_nats::connect(&nats.url)
        .await
        .expect("connect to disposable local nats-server");
    let js = async_nats::jetstream::new(client);

    let bucket = object::out_bucket("orbit", "mac-signer");
    let store = js
        .create_object_store(Config {
            bucket: bucket.clone(),
            ..Default::default()
        })
        .await
        .expect("create disposable JetStream object store bucket");

    // 1. Multichunk write_once succeeds and reads back byte-for-byte via JetStream Object Store.
    let payload: Vec<u8> = (0..(object::CHUNK * 2 + 17_321))
        .map(|i| (i % 251) as u8)
        .collect();
    let expected_sha256 = sha256_hex(&payload);
    let limit = (payload.len() as u64) + 1024;

    let key = "sign-artifact-0001";
    let written = object::write_once(&js, &bucket, key, &mut &payload[..], limit)
        .await
        .expect("multichunk write_once succeeds on fresh key");
    assert_eq!(written.bytes, payload.len() as u64);
    assert_eq!(written.sha256, expected_sha256);

    let info = store
        .info(key)
        .await
        .expect("object metadata stored for multichunk write_once");
    assert_eq!(info.name, key);
    assert_eq!(info.bucket, bucket);
    assert_eq!(info.nuid, key);
    assert_eq!(info.chunks, 3);
    assert_eq!(info.size, payload.len());
    assert!(!info.deleted);
    assert_eq!(read_object(&store, key).await, payload);

    // 2. Duplicate-key retry is rejected (both non-empty chunk collision and empty metadata collision),
    //    leaving the original stored object intact.
    let competing: Vec<u8> = vec![0xA5; object::CHUNK + 512];
    let dup_err = object::write_once(&js, &bucket, key, &mut &competing[..], limit)
        .await
        .expect_err("duplicate key write_once must be rejected");
    assert!(
        dup_err.contains("send object") && dup_err.contains("wrong last sequence"),
        "expected JetStream sequence mismatch on duplicate key, got: {dup_err}"
    );

    let empty_dup_err = object::write_once(&js, &bucket, key, &mut &[][..], limit)
        .await
        .expect_err("empty duplicate key write_once must reject metadata overwrite");
    assert!(
        empty_dup_err.contains("metadata") && empty_dup_err.contains("wrong last sequence"),
        "expected JetStream sequence mismatch on duplicate metadata, got: {empty_dup_err}"
    );

    let info_after = store
        .info(key)
        .await
        .expect("original object metadata remains readable");
    assert_eq!(info_after.chunks, 3);
    assert_eq!(info_after.size, payload.len());
    assert_eq!(read_object(&store, key).await, payload);

    // 3. Partial-upload interruption publishes chunk 1 without metadata; retrying the same key is rejected.
    let partial_key = "sign-partial-0001";
    let mut failing = FailingReader {
        bytes: payload[..(object::CHUNK + 4096)].to_vec(),
        offset: 0,
    };
    let partial_err = object::write_once(&js, &bucket, partial_key, &mut failing, limit)
        .await
        .expect_err("interrupted upload must fail");
    assert!(
        partial_err.contains("simulated mid-upload read failure"),
        "unexpected partial upload error: {partial_err}"
    );
    assert!(
        store.info(partial_key).await.is_err(),
        "interrupted partial upload must not publish object metadata"
    );

    let retry_same_err = object::write_once(&js, &bucket, partial_key, &mut &payload[..], limit)
        .await
        .expect_err("retry on partial-upload key must be rejected");
    assert!(
        retry_same_err.contains("send object") && retry_same_err.contains("wrong last sequence"),
        "expected JetStream sequence mismatch on partial-upload retry, got: {retry_same_err}"
    );
    assert!(
        store.info(partial_key).await.is_err(),
        "rejected retry on partial-upload key must not publish object metadata"
    );

    // 4. Retrying the same payload under a fresh key succeeds and reads back cleanly.
    let fresh_key = "sign-partial-0002";
    let fresh_written = object::write_once(&js, &bucket, fresh_key, &mut &payload[..], limit)
        .await
        .expect("fresh-key retry after partial upload succeeds");
    assert_eq!(fresh_written.bytes, payload.len() as u64);
    assert_eq!(fresh_written.sha256, expected_sha256);

    let fresh_info = store
        .info(fresh_key)
        .await
        .expect("fresh-key retry metadata stored");
    assert_eq!(fresh_info.chunks, 3);
    assert_eq!(fresh_info.size, payload.len());
    assert!(!fresh_info.deleted);
    assert_eq!(read_object(&store, fresh_key).await, payload);
}
