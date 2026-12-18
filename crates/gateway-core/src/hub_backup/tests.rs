use std::collections::BTreeMap;
use std::sync::Mutex;

use chrono::TimeZone as _;
use serde_json::Value;

use super::*;
use crate::release_storage::tests::{MockS3, assert_release_pruner_ignores_hub_backups};

const MARKER: &[u8] = b"APP_KEY=base64:plaintext-secret-marker ORBIT_NATS_SEED=SUAPLAINSEED";

fn key(n: u8) -> BackupKey {
    BackupKey::from_bytes([n; 32])
}

fn at(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 18, hour, 0, 0)
        .single()
        .expect("valid time")
}

fn snapshot_bytes(label: &str) -> Vec<u8> {
    let mut bytes = b"SQLite format 3\0".to_vec();
    bytes.extend_from_slice(MARKER);
    bytes.extend_from_slice(label.as_bytes());
    bytes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Put,
    Get,
    List,
    Delete,
}

/// An in-memory bucket that records every call and fails or corrupts chosen keys.
#[derive(Default)]
struct FakeStore {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    log: Mutex<Vec<(Op, String)>>,
    fail: Mutex<Vec<(Op, String)>>,
    corrupt_put: Mutex<Option<String>>,
}

impl FakeStore {
    fn fail(&self, op: Op, key_part: &str) {
        self.fail
            .lock()
            .expect("lock")
            .push((op, key_part.to_owned()));
    }

    fn clear_failures(&self) {
        self.fail.lock().expect("lock").clear();
        *self.corrupt_put.lock().expect("lock") = None;
    }

    fn check(&self, op: Op, key: &str) -> Result<(), S3Error> {
        self.log.lock().expect("lock").push((op, key.to_owned()));
        let fails = self
            .fail
            .lock()
            .expect("lock")
            .iter()
            .any(|(o, part)| *o == op && key.contains(part.as_str()));
        if fails {
            Err(S3Error::Response {
                status: Some(500),
                reason: "injected failure".into(),
            })
        } else {
            Ok(())
        }
    }

    fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.objects.lock().expect("lock").get(key).cloned()
    }

    fn pointer(&self, key: &str) -> Option<Pointer> {
        self.object(key)
            .map(|bytes| Pointer::parse(&bytes).expect("valid pointer"))
    }

    fn generation_keys(&self) -> Vec<String> {
        self.objects
            .lock()
            .expect("lock")
            .keys()
            .filter(|k| k.starts_with(GENERATION_PREFIX))
            .cloned()
            .collect()
    }
}

impl ObjectStore for FakeStore {
    async fn put(&self, key: &str, mut bytes: Vec<u8>, _: &str) -> Result<(), S3Error> {
        self.check(Op::Put, key)?;
        if let Some(part) = self.corrupt_put.lock().expect("lock").as_deref()
            && key.contains(part)
        {
            bytes[MAGIC.len() + 1] ^= 0xff;
        }
        self.objects
            .lock()
            .expect("lock")
            .insert(key.to_owned(), bytes);
        Ok(())
    }

    async fn get(&self, key: &str, max_bytes: usize) -> Result<Option<Vec<u8>>, S3Error> {
        self.check(Op::Get, key)?;
        let found = self.object(key);
        assert!(
            found.as_ref().is_none_or(|b| b.len() <= max_bytes),
            "bounded read"
        );
        Ok(found)
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, S3Error> {
        self.check(Op::List, prefix)?;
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
        self.check(Op::Delete, key)?;
        self.objects.lock().expect("lock").remove(key);
        Ok(())
    }
}

async fn publish_at(store: &FakeStore, hour: u32) -> Result<Published, BackupError> {
    let bytes = snapshot_bytes(&format!("hour-{hour}"));
    publish(
        store,
        &key(7),
        Snapshot {
            bytes: &bytes,
            created_at: at(hour),
            serving: None,
        },
    )
    .await
}

#[test]
fn aes_256_gcm_round_trips_refuses_wrong_keys_and_never_leaks_plaintext() {
    let plaintext = snapshot_bytes("round-trip");
    let first = encrypt(&key(1), &plaintext).expect("encrypt");
    let second = encrypt(&key(1), &plaintext).expect("encrypt");

    assert!(first.starts_with(MAGIC));
    assert_eq!(
        first.len(),
        MAGIC.len() + NONCE_BYTES + plaintext.len() + TAG_BYTES
    );
    assert_ne!(
        first[MAGIC.len()..MAGIC.len() + NONCE_BYTES],
        second[MAGIC.len()..MAGIC.len() + NONCE_BYTES],
        "fresh nonce per object"
    );
    assert_ne!(first, second);
    for object in [&first, &second] {
        assert!(
            !object.windows(MARKER.len()).any(|w| w == MARKER),
            "ciphertext must not contain plaintext"
        );
        assert!(!object.windows(16).any(|w| w == b"SQLite format 3\0"));
    }

    assert_eq!(
        decrypt(&key(1), &first).expect("decrypt").as_slice(),
        plaintext
    );
    assert_eq!(decrypt(&key(2), &first), Err(CryptoError::Authentication));
    let mut tampered = first.clone();
    *tampered.last_mut().expect("non-empty") ^= 1;
    assert_eq!(
        decrypt(&key(1), &tampered),
        Err(CryptoError::Authentication)
    );
    assert_eq!(decrypt(&key(1), &plaintext), Err(CryptoError::Format));
    assert_eq!(decrypt(&key(1), MAGIC), Err(CryptoError::Format));
}

#[test]
fn backup_key_parses_hex_and_base64_and_never_prints_itself() {
    let hex = "ab".repeat(32);
    let b64 = base64::engine::general_purpose::STANDARD.encode([0xab_u8; 32]);
    for raw in [
        hex.clone(),
        hex.to_uppercase(),
        b64.clone(),
        format!("base64:{b64}"),
        format!(" {hex}\n"),
    ] {
        let parsed = BackupKey::parse(&raw).expect("valid key");
        assert_eq!(*parsed.0, [0xab; 32]);
        assert_eq!(format!("{parsed:?}"), "BackupKey(<redacted>)");
    }
    assert_eq!(BackupKey::parse("").err(), Some(KeyError::Missing));
    assert_eq!(BackupKey::parse("  ").err(), Some(KeyError::Missing));
    assert_eq!(BackupKey::parse("abcd").err(), Some(KeyError::Invalid));
    let short = base64::engine::general_purpose::STANDARD.encode([1_u8; 16]);
    assert_eq!(BackupKey::parse(&short).err(), Some(KeyError::Invalid));
    assert!(!KeyError::Invalid.to_string().contains(&hex));
}

#[tokio::test]
async fn pointers_follow_the_layout_and_rotate_latest_into_previous() {
    let store = FakeStore::default();
    let first = publish_at(&store, 1).await.expect("first backup");
    assert!(!first.rotated_previous);
    assert!(first.prune_error.is_none());
    assert!(store.object(PREVIOUS_KEY).is_none());

    let latest = store.pointer(LATEST_KEY).expect("latest");
    assert_eq!(latest, first.latest);
    let (ts, digest) = latest.generation.split_once('-').expect("ts-sha");
    assert_eq!(ts, "20261218T010000Z");
    assert_eq!(digest, latest.db_sha256);
    assert_eq!(
        latest.db_key,
        format!("hub-backups/gen/{}.db.enc", latest.generation)
    );
    assert_eq!(
        latest.manifest_key,
        format!("hub-backups/gen/{}.manifest.enc", latest.generation)
    );
    let db = store.object(&latest.db_key).expect("db object");
    assert_eq!(sha256_hex(&db), latest.db_sha256);
    assert_eq!(db.len() as u64, latest.db_bytes);

    // The pointer is exactly the documented, secret-free shape.
    let json: Value =
        serde_json::from_slice(&store.object(LATEST_KEY).expect("latest")).expect("json");
    let mut fields: Vec<&str> = json
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        [
            "cipher",
            "created_at",
            "db_bytes",
            "db_key",
            "db_sha256",
            "generation",
            "manifest_key",
            "manifest_sha256",
            "version"
        ]
    );
    assert_eq!(json["cipher"], "aes-256-gcm");
    assert_eq!(json["version"], 1);

    // Restore needs only the objects and the key.
    let snapshot = decrypt(&key(7), &db).expect("decrypt snapshot");
    assert_eq!(snapshot.as_slice(), snapshot_bytes("hour-1"));
    let manifest: Manifest = serde_json::from_slice(
        &decrypt(
            &key(7),
            &store.object(&latest.manifest_key).expect("manifest"),
        )
        .expect("decrypt manifest"),
    )
    .expect("manifest json");
    assert_eq!(manifest.generation, latest.generation);
    assert_eq!(manifest.snapshot_sha256, sha256_hex(&snapshot));
    assert_eq!(manifest.integrity_check, "ok");

    // No uploaded object carries plaintext.
    for (name, bytes) in store.objects.lock().expect("lock").iter() {
        assert!(
            !bytes.windows(MARKER.len()).any(|w| w == MARKER),
            "{name} leaks plaintext"
        );
        assert!(
            !bytes.windows(16).any(|w| w == b"SQLite format 3\0"),
            "{name} is a plaintext SQLite file"
        );
    }

    let second = publish_at(&store, 2).await.expect("second backup");
    assert!(second.rotated_previous);
    assert_eq!(store.pointer(PREVIOUS_KEY), Some(first.latest.clone()));
    assert_eq!(store.pointer(LATEST_KEY), Some(second.latest.clone()));
    assert_eq!(store.generation_keys().len(), 4);

    let third = publish_at(&store, 3).await.expect("third backup");
    assert_eq!(store.pointer(PREVIOUS_KEY), Some(second.latest.clone()));
    assert_eq!(store.pointer(LATEST_KEY), Some(third.latest.clone()));
    let mut pruned = third.pruned.clone();
    pruned.sort();
    let mut expected = vec![
        first.latest.db_key.clone(),
        first.latest.manifest_key.clone(),
    ];
    expected.sort();
    assert_eq!(pruned, expected);
    let mut kept = store.generation_keys();
    kept.sort();
    let mut want = vec![
        second.latest.db_key,
        second.latest.manifest_key,
        third.latest.db_key,
        third.latest.manifest_key,
    ];
    want.sort();
    assert_eq!(kept, want);
}

#[tokio::test]
async fn read_back_sha256_verification_runs_before_latest_is_promoted() {
    let store = FakeStore::default();
    let good = publish_at(&store, 1).await.expect("first backup");
    publish_at(&store, 2).await.expect("second backup");
    store.log.lock().expect("lock").clear();
    publish_at(&store, 3).await.expect("third backup");

    let log = store.log.lock().expect("lock").clone();
    let position = |op: Op, pred: &dyn Fn(&str) -> bool| {
        log.iter()
            .position(|(o, k)| *o == op && pred(k))
            .expect("operation happened")
    };
    let verified_db = position(Op::Get, &|k| k.ends_with(".db.enc"));
    let verified_manifest = position(Op::Get, &|k| k.ends_with(".manifest.enc"));
    let previous_written = position(Op::Put, &|k| k == PREVIOUS_KEY);
    let latest_written = position(Op::Put, &|k| k == LATEST_KEY);
    let first_delete = position(Op::Delete, &|_| true);
    assert!(verified_db < previous_written && verified_manifest < previous_written);
    assert!(previous_written < latest_written);
    assert!(latest_written < first_delete);

    // S3 stores different bytes than were sent (no ETag trust): promotion never happens.
    let before_latest = store.pointer(LATEST_KEY);
    let before_previous = store.pointer(PREVIOUS_KEY);
    *store.corrupt_put.lock().expect("lock") = Some(".db.enc".into());
    let err = publish_at(&store, 4).await.expect_err("digest mismatch");
    assert_eq!(err.stage, Stage::Verify);
    assert!(err.message.contains("SHA-256"), "{err}");
    assert_eq!(store.pointer(LATEST_KEY), before_latest);
    assert_eq!(store.pointer(PREVIOUS_KEY), before_previous);
    assert!(
        store
            .generation_keys()
            .iter()
            .all(|k| !k.contains("20261218T040000Z")),
        "abandoned generation removed"
    );
    assert_ne!(
        store.pointer(LATEST_KEY).expect("latest").generation,
        good.latest.generation
    );
}

#[tokio::test]
async fn latest_and_previous_survive_upload_verify_promote_and_prune_errors() {
    let store = FakeStore::default();
    publish_at(&store, 1).await.expect("first");
    publish_at(&store, 2).await.expect("second");
    let latest = store.pointer(LATEST_KEY).expect("latest");
    let previous = store.pointer(PREVIOUS_KEY).expect("previous");
    let objects_of = |p: &Pointer| [p.db_key.clone(), p.manifest_key.clone()];
    let assert_intact = |store: &FakeStore| {
        assert_eq!(store.pointer(LATEST_KEY).as_ref(), Some(&latest));
        assert_eq!(store.pointer(PREVIOUS_KEY).as_ref(), Some(&previous));
        for object in objects_of(&latest)
            .iter()
            .chain(objects_of(&previous).iter())
        {
            assert!(store.object(object).is_some(), "{object} must survive");
        }
    };

    for (hour, op, part, stage) in [
        (3, Op::Put, ".db.enc", Stage::Upload),
        (4, Op::Put, ".manifest.enc", Stage::Upload),
        (5, Op::Get, ".manifest.enc", Stage::Verify),
        (6, Op::Get, LATEST_KEY, Stage::Promote),
        (7, Op::Put, PREVIOUS_KEY, Stage::Promote),
    ] {
        store.fail(op, part);
        let err = publish_at(&store, hour)
            .await
            .expect_err("injected failure");
        assert_eq!(err.stage, stage, "{op:?} {part}");
        assert!(!err.message.contains("http"), "no URL in {err}");
        assert_intact(&store);
        store.clear_failures();
    }

    // Writing latest fails after previous was rotated: both still name verified generations.
    store.fail(Op::Put, LATEST_KEY);
    let err = publish_at(&store, 8).await.expect_err("latest write fails");
    assert_eq!(err.stage, Stage::Promote);
    assert_eq!(store.pointer(LATEST_KEY).as_ref(), Some(&latest));
    assert_eq!(store.pointer(PREVIOUS_KEY).as_ref(), Some(&latest));
    for object in objects_of(&latest) {
        assert!(store.object(&object).is_some());
    }
    store.clear_failures();

    // A prune failure keeps the new pair written and every generation it names.
    store.fail(Op::Delete, GENERATION_PREFIX);
    let published = publish_at(&store, 9).await.expect("promotion succeeds");
    let prune_error = published.prune_error.expect("prune failed");
    assert_eq!(prune_error.stage, Stage::Prune);
    assert_eq!(store.pointer(LATEST_KEY), Some(published.latest.clone()));
    assert_eq!(store.pointer(PREVIOUS_KEY).as_ref(), Some(&latest));
    store.clear_failures();

    // An unreadable previous pointer stops pruning instead of deleting what it might name.
    store
        .objects
        .lock()
        .expect("lock")
        .insert(PREVIOUS_KEY.into(), b"not json".to_vec());
    let before = store.generation_keys().len();
    let err = prune(&store).await.expect_err("fails closed");
    assert_eq!(err.1.stage, Stage::Prune);
    assert_eq!(store.generation_keys().len(), before);
}

#[tokio::test]
async fn an_invalid_latest_is_never_copied_over_a_good_previous() {
    let store = FakeStore::default();
    publish_at(&store, 1).await.expect("first");
    publish_at(&store, 2).await.expect("second");
    let previous = store.pointer(PREVIOUS_KEY).expect("previous");
    store
        .objects
        .lock()
        .expect("lock")
        .insert(LATEST_KEY.into(), b"{\"garbage\":true}".to_vec());
    let published = publish_at(&store, 3).await.expect("third");
    assert!(!published.rotated_previous);
    assert_eq!(store.pointer(PREVIOUS_KEY), Some(previous));
    assert_eq!(store.pointer(LATEST_KEY), Some(published.latest));
}

#[tokio::test]
async fn hub_backups_round_trip_through_the_private_s3_client() {
    let mock = MockS3::start().await;
    let destination = mock.destination();
    let s3 = S3Client::new(&mock.client, &destination, mock.credentials());
    let bytes = snapshot_bytes("s3");
    for hour in [1, 2, 3] {
        publish(
            &s3,
            &key(9),
            Snapshot {
                bytes: &bytes,
                created_at: at(hour),
                serving: None,
            },
        )
        .await
        .expect("publish through S3");
    }
    let latest: Pointer = serde_json::from_slice(
        &s3.get_object_bytes(LATEST_KEY, MAX_POINTER_BYTES)
            .await
            .expect("get")
            .expect("latest"),
    )
    .expect("pointer");
    let db = s3
        .get_object_bytes(
            &latest.db_key,
            usize::try_from(latest.db_bytes).expect("size"),
        )
        .await
        .expect("get")
        .expect("db");
    assert_eq!(decrypt(&key(9), &db).expect("decrypt").as_slice(), bytes);
    let keys: Vec<String> = mock
        .state
        .lock()
        .expect("state")
        .objects
        .keys()
        .cloned()
        .collect();
    assert!(keys.iter().all(|k| k.starts_with(PREFIX)));
    assert_eq!(
        keys.iter()
            .filter(|k| k.starts_with(GENERATION_PREFIX))
            .count(),
        4
    );
}

#[tokio::test]
async fn release_pruner_ignores_hub_backups() {
    assert!(is_hub_backup_key("hub-backups/latest.json"));
    assert!(!is_hub_backup_key("macos/commander/hub-backups/x"));
    assert!(!is_hub_backup_key("static/hub-backups/1/x"));
    assert_release_pruner_ignores_hub_backups().await;
}

#[tokio::test]
async fn restore_fetches_the_selected_generation_through_the_private_s3_client() {
    use super::restore::{RestoreError, Selection, fetch};

    let mock = MockS3::start().await;
    let destination = mock.destination();
    let s3 = S3Client::new(&mock.client, &destination, mock.credentials());
    let serving = ServingIdentity {
        node: "hub-1".into(),
        address: "10.44.0.1".into(),
    };
    let mut generations = Vec::new();
    for hour in [1, 2] {
        let bytes = snapshot_bytes(&format!("restore-{hour}"));
        let published = publish(
            &s3,
            &key(9),
            Snapshot {
                bytes: &bytes,
                created_at: at(hour),
                serving: Some(serving.clone()),
            },
        )
        .await
        .expect("publish through S3");
        generations.push((published.latest.generation, bytes));
    }

    let latest = fetch(&s3, &key(9), &Selection::Latest)
        .await
        .expect("latest");
    assert_eq!(latest.manifest.generation, generations[1].0);
    assert_eq!(latest.database.as_slice(), generations[1].1);
    assert_eq!(latest.manifest.serving.as_ref(), Some(&serving));
    let previous = fetch(&s3, &key(9), &Selection::Previous)
        .await
        .expect("previous");
    assert_eq!(previous.database.as_slice(), generations[0].1);
    let by_id = fetch(
        &s3,
        &key(9),
        &Selection::Generation(generations[0].0.clone()),
    )
    .await
    .expect("by id");
    assert!(by_id.pointer.is_none());
    assert_eq!(by_id.database.as_slice(), generations[0].1);

    let err = fetch(&s3, &key(8), &Selection::Latest)
        .await
        .expect_err("wrong key");
    assert!(matches!(err, RestoreError::Decrypt { .. }), "{err}");
    let missing = Selection::Generation(format!("20261218T230000Z-{}", "0".repeat(64)));
    assert!(matches!(
        fetch(&s3, &key(9), &missing).await,
        Err(RestoreError::ObjectMissing(_))
    ));
}

#[test]
fn manifests_without_a_serving_host_still_parse() {
    let manifest = Manifest {
        version: POINTER_VERSION,
        generation: "g".into(),
        created_at: at(1),
        db_key: "k".into(),
        db_sha256: "d".into(),
        snapshot_sha256: "s".into(),
        snapshot_bytes: 1,
        integrity_check: "ok".into(),
        cipher: CIPHER.into(),
        gateway_version: "1".into(),
        serving: None,
    };
    let json = serde_json::to_value(&manifest).expect("json");
    assert!(
        json.get("serving").is_none(),
        "older readers see the same fields"
    );
    assert_eq!(
        serde_json::from_value::<Manifest>(json).expect("parse"),
        manifest
    );
}

#[test]
fn restore_selection_accepts_only_latest_previous_or_a_generation_id() {
    use super::restore::{Selection, is_generation_id, parse_pointer};

    let id = format!("20261218T140000Z-{}", "a".repeat(64));
    assert!(is_generation_id(&id));
    assert_eq!(Selection::parse(&id), Ok(Selection::Generation(id.clone())));
    for bad in [
        "",
        "Latest",
        "20261218T140000Z",
        "20261218T140000Z-ABC",
        "../20261218T140000Z-aaaa",
        &format!("20261218T140000Z-{}/x", "a".repeat(64)),
        &format!("2026121XT140000Z-{}", "a".repeat(64)),
    ] {
        assert!(Selection::parse(bad).is_err(), "{bad}");
    }
    assert!(matches!(
        parse_pointer(LATEST_KEY, br#"{"version":7}"#),
        Err(super::restore::RestoreError::PointerVersion { version: 7, .. })
    ));
    assert!(parse_pointer(LATEST_KEY, b"not json").is_err());
}
