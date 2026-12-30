use std::collections::BTreeMap;
use std::sync::Mutex;

use chrono::{TimeZone as _, Utc};
use orbit_hub_core::hub_backup::{self, LATEST_KEY, PREVIOUS_KEY, Snapshot};
use orbit_hub_core::release_storage::S3Error;

use super::*;

/// A mock S3 bucket in memory that records every read.
#[derive(Default)]
struct MockBucket {
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    reads: Mutex<Vec<String>>,
}

impl MockBucket {
    fn reads(&self) -> Vec<String> {
        self.reads.lock().unwrap().clone()
    }

    fn set(&self, key: &str, bytes: Vec<u8>) {
        self.objects.lock().unwrap().insert(key.into(), bytes);
    }

    fn get_raw(&self, key: &str) -> Vec<u8> {
        self.objects.lock().unwrap()[key].clone()
    }

    fn remove(&self, key: &str) {
        self.objects.lock().unwrap().remove(key);
    }
}

impl ObjectStore for MockBucket {
    async fn put(&self, key: &str, bytes: Vec<u8>, _: &str) -> Result<(), S3Error> {
        self.set(key, bytes);
        Ok(())
    }

    async fn get(&self, key: &str, max_bytes: usize) -> Result<Option<Vec<u8>>, S3Error> {
        self.reads.lock().unwrap().push(key.into());
        let object = self.objects.lock().unwrap().get(key).cloned();
        match object {
            Some(bytes) if bytes.len() > max_bytes => Err(S3Error::Response {
                status: Some(200),
                reason: "GET object exceeded maximum byte limit".into(),
            }),
            other => Ok(other),
        }
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>, S3Error> {
        Ok(self
            .objects
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }

    async fn delete(&self, key: &str) -> Result<(), S3Error> {
        self.remove(key);
        Ok(())
    }
}

const OLD_NODE: &str = "hub-1";
const OLD_ADDRESS: &str = "10.44.0.1";
const NEW_NODE: &str = "hub-2";
const NEW_ADDRESS: &str = "10.44.0.20";
const MARKER: &str = "restored-hub-row-marker";

fn key() -> BackupKey {
    BackupKey::from_bytes([11; 32])
}

fn identity(node: &str, address: &str) -> ServingIdentity {
    ServingIdentity {
        node: node.into(),
        address: address.into(),
    }
}

/// A migrated Hub database with the serving node, a consumer granted access to it and a marker
/// row, as the single-file bytes a backup holds.
async fn hub_database(former: bool) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live.db");
    let app = app::tool(
        live.to_str().unwrap(),
        orbit_hub_core::access::WireGuardNetwork::testing(),
    );
    app.scope(async || {
        app::migrate().await?;
        let now = Utc::now();
        db::access::insert_operator_node(OLD_NODE, OLD_ADDRESS, "linux", now).await?;
        db::access::insert_operator_node("nick", "10.44.0.5", "macos", now).await?;
        db::sql("INSERT INTO node_access (consumer, serving, created_at) VALUES ((SELECT id FROM nodes WHERE name = 'nick'), (SELECT id FROM nodes WHERE name = ?1), ?2)")?
            .bind(OLD_NODE)
            .bind(db::ts(now))
            .statement()
            .await?;
        db::sql("CREATE TABLE restore_marker (v TEXT)")?
            .statement()
            .await?;
        db::sql("INSERT INTO restore_marker VALUES (?1)")?
            .bind(MARKER)
            .statement()
            .await?;
        if former {
            orbit_hub_core::testing::before_node_ids().await;
        }
        laravel::db::default_connection()?.close().await;
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
    let copy = dir.path().join("copy.db");
    Connection::open(&live)
        .unwrap()
        .execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
        .unwrap();
    fs::read(&copy).unwrap()
}

/// Publishes `hours` generations through the real backup writer; returns their IDs, oldest first.
async fn bucket_with(hours: u32, serving: Option<ServingIdentity>) -> (MockBucket, Vec<String>) {
    bucket_of(&hub_database(false).await, hours, serving).await
}

async fn bucket_of(
    bytes: &[u8],
    hours: u32,
    serving: Option<ServingIdentity>,
) -> (MockBucket, Vec<String>) {
    let bucket = MockBucket::default();
    let mut generations = Vec::new();
    for hour in 0..hours {
        let published = hub_backup::publish(
            &bucket,
            &key(),
            Snapshot {
                bytes,
                created_at: Utc.with_ymd_and_hms(2026, 12, 18, 10 + hour, 0, 0).unwrap(),
                serving: serving.clone(),
            },
        )
        .await
        .unwrap();
        generations.push(published.latest.generation);
    }
    bucket.reads.lock().unwrap().clear();
    (bucket, generations)
}

fn args(generation: &str, database: &Path, serving: Option<(&str, &str)>) -> Args {
    let mut raw: Vec<OsString> = vec![
        "--generation".into(),
        generation.into(),
        "--database".into(),
        database.into(),
    ];
    if let Some((node, address)) = serving {
        raw.extend([
            "--serving-node".into(),
            node.into(),
            format!("--serving-address={address}").into(),
        ]);
    }
    Args {
        network: Some(WireGuardNetwork::testing()),
        ..Args::parse(raw).unwrap()
    }
}

async fn restore(bucket: &MockBucket, args: &Args, host: &HostIdentity) -> anyhow::Result<String> {
    let target = Target::new(&args.database)?;
    restore_with(bucket, &key(), args, &target, host).await
}

/// Everything in `dir`, so a test can prove nothing partial was left.
fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn query(path: &Path, sql: &str) -> Vec<String> {
    let conn =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut statement = conn.prepare(sql).unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[tokio::test]
async fn restores_latest_into_an_empty_directory_through_a_mock_bucket() {
    let (bucket, generations) = bucket_with(2, Some(identity(OLD_NODE, OLD_ADDRESS))).await;
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.db");
    let report = restore(
        &bucket,
        &args("latest", &database, None),
        &HostIdentity::default(),
    )
    .await
    .unwrap();

    assert!(report.contains(&generations[1]), "{report}");
    assert!(
        report.contains("serving host unchanged: node hub-1 at 10.44.0.1"),
        "{report}"
    );
    assert_eq!(entries(dir.path()), ["hub.db"], "only the database is left");
    assert_eq!(
        fs::metadata(&database).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(query(&database, "SELECT v FROM restore_marker"), [MARKER]);
    assert_eq!(query(&database, "PRAGMA integrity_check"), ["ok"]);
    let epoch = |path: &Path| query(path, "SELECT epoch FROM counter_epoch");
    let first = epoch(&database);
    // Only the selected pointer and the generation's own objects were read.
    let reads = bucket.reads();
    assert_eq!(reads[0], LATEST_KEY);
    assert!(
        reads[1..]
            .iter()
            .all(|key| key.starts_with(hub_backup::GENERATION_PREFIX)),
        "{reads:?}"
    );
    assert!(!reads.iter().any(|key| key == PREVIOUS_KEY));

    // `previous` and a backup ID name the older generation.
    for selection in ["previous", generations[0].as_str()] {
        let other = tempfile::tempdir().unwrap();
        let database = other.path().join("hub.db");
        let report = restore(
            &bucket,
            &args(selection, &database, None),
            &HostIdentity::default(),
        )
        .await
        .unwrap();
        assert!(report.contains(&generations[0]), "{report}");
        assert_eq!(query(&database, "SELECT v FROM restore_marker"), [MARKER]);
        // Both generations hold the same database. Each restore starts an epoch of its own for the event counters.
        assert_ne!(epoch(&database), first);
    }
}

#[tokio::test]
async fn never_overwrites_a_database_or_its_wal_or_shm() {
    let (bucket, _) = bucket_with(1, None).await;
    for existing in ["hub.db", "hub.db-wal", "hub.db-shm"] {
        let dir = tempfile::tempdir().unwrap();
        let database = dir.path().join("hub.db");
        fs::write(dir.path().join(existing), b"keep me").unwrap();
        let err = restore(
            &bucket,
            &args("latest", &database, None),
            &HostIdentity::default(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("already exists"), "{err}");
        assert_eq!(fs::read(dir.path().join(existing)).unwrap(), b"keep me");
        assert_eq!(entries(dir.path()), [existing]);
    }
    assert!(bucket.reads().is_empty(), "refused before reading anything");

    // A dangling link counts as existing too.
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.db");
    std::os::unix::fs::symlink(dir.path().join("nowhere"), &database).unwrap();
    assert!(Target::new(&database).is_err());
}

/// The Hub serves only `hub.db`, so that is what a restore makes, and the start then takes it.
#[tokio::test]
async fn restores_only_the_database_the_hub_starts_on() {
    use orbit_hub_core::state::require_database;

    let (bucket, _) = bucket_with(1, None).await;
    let dir = tempfile::tempdir().unwrap();
    let hub = dir.path().join("hub.db");
    let other = dir.path().join("other.db");
    let refused = restore(
        &bucket,
        &args("latest", &other, None),
        &HostIdentity::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(refused.contains("must be named hub.db"), "{refused}");
    assert!(bucket.reads().is_empty(), "refused before reading anything");
    assert!(entries(dir.path()).is_empty());

    require_database(&hub).unwrap_err();
    restore(
        &bucket,
        &args("latest", &hub, None),
        &HostIdentity::default(),
    )
    .await
    .unwrap();
    assert_eq!(entries(dir.path()), ["hub.db"]);
    require_database(&hub).unwrap();
}

#[tokio::test]
async fn never_falls_back_from_latest_to_previous() {
    let (bucket, _) = bucket_with(2, None).await;
    bucket.remove(LATEST_KEY);
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.db");
    let err = restore(
        &bucket,
        &args("latest", &database, None),
        &HostIdentity::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("hub-backups/latest.json does not exist"),
        "{err}"
    );
    assert_eq!(bucket.reads(), [LATEST_KEY]);
    assert!(entries(dir.path()).is_empty());

    // A damaged latest also stops the restore instead of reaching for previous.
    let (bucket, generations) = bucket_with(2, None).await;
    let db_key = format!("{}{}.db.enc", hub_backup::GENERATION_PREFIX, generations[1]);
    let mut tampered = bucket.get_raw(&db_key);
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    bucket.set(&db_key, tampered);
    let err = restore(
        &bucket,
        &args("latest", &database, None),
        &HostIdentity::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("does not match"), "{err}");
    assert!(!bucket.reads().iter().any(|key| key == PREVIOUS_KEY));
    assert!(entries(dir.path()).is_empty(), "no partial file");
}

#[tokio::test]
async fn refuses_unknown_pointer_versions_and_objects_outside_the_generation_prefix() {
    let (bucket, _) = bucket_with(1, None).await;
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.db");
    let mut pointer: serde_json::Value =
        serde_json::from_slice(&bucket.get_raw(LATEST_KEY)).unwrap();

    let mut future = pointer.clone();
    future["version"] = 2.into();
    bucket.set(LATEST_KEY, serde_json::to_vec(&future).unwrap());
    let err = restore(
        &bucket,
        &args("latest", &database, None),
        &HostIdentity::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("pointer version 2"), "{err}");
    assert_eq!(
        bucket.reads(),
        [LATEST_KEY],
        "nothing past the pointer is read"
    );

    let generation = pointer["generation"].as_str().unwrap().to_owned();
    pointer["generation"] = format!("../../{generation}").into();
    pointer["db_key"] = format!("hub-backups/gen/../../{generation}.db.enc").into();
    pointer["manifest_key"] = format!("hub-backups/gen/../../{generation}.manifest.enc").into();
    bucket.set(LATEST_KEY, serde_json::to_vec(&pointer).unwrap());
    let err = restore(
        &bucket,
        &args("latest", &database, None),
        &HostIdentity::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("not a valid Hub backup pointer"), "{err}");
    assert!(entries(dir.path()).is_empty());

    for bad in [
        "../latest",
        "hub-backups/gen/x",
        "20261218T100000Z-abc",
        "LATEST",
    ] {
        assert!(
            Args::parse(vec![
                "--generation".into(),
                bad.into(),
                "--database".into(),
                "x.db".into()
            ])
            .is_err(),
            "{bad}"
        );
    }
}

#[tokio::test]
async fn a_wrong_key_restores_nothing() {
    let (bucket, _) = bucket_with(1, None).await;
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.db");
    let target = Target::new(&database).unwrap();
    let err = restore_with(
        &bucket,
        &BackupKey::from_bytes([12; 32]),
        &args("latest", &database, None),
        &target,
        &HostIdentity::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("wrong key or tampered object"), "{err}");
    assert!(entries(dir.path()).is_empty());
}

#[tokio::test]
async fn rewrites_the_serving_identity_only_when_named() {
    let (bucket, _) = bucket_with(1, Some(identity(OLD_NODE, OLD_ADDRESS))).await;
    let new_host = HostIdentity(Some(identity(NEW_NODE, NEW_ADDRESS)));

    // The host's Hub is set up as hub-2, the backup's serving host is hub-1: refuse.
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.db");
    let err = restore(&bucket, &args("latest", &database, None), &new_host)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("pass --serving-node and --serving-address"),
        "{err}"
    );
    assert!(entries(dir.path()).is_empty());

    // Flags that disagree with the host's own environment are refused as well.
    let err = restore(
        &bucket,
        &args("latest", &database, Some(("hub-3", "10.44.0.30"))),
        &new_host,
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("name node hub-2"), "{err}");

    // Named explicitly: the staged copy is rewritten and the change is printed.
    let report = restore(
        &bucket,
        &args("latest", &database, Some((NEW_NODE, NEW_ADDRESS))),
        &new_host,
    )
    .await
    .unwrap();
    assert!(
        report.contains("serving host old: node hub-1 at 10.44.0.1"),
        "{report}"
    );
    assert!(
        report.contains("serving host new: node hub-2 at 10.44.0.20"),
        "{report}"
    );
    assert_eq!(entries(dir.path()), ["hub.db"]);
    assert_eq!(query(&database, "PRAGMA integrity_check"), ["ok"]);
    assert_eq!(
        query(
            &database,
            "SELECT wireguard_ip FROM nodes WHERE name = 'hub-2'"
        ),
        [NEW_ADDRESS]
    );
    assert!(query(&database, "SELECT name FROM nodes WHERE name = 'hub-1'").is_empty());
    assert_eq!(
        query(
            &database,
            "SELECT (SELECT name FROM nodes WHERE id = serving) FROM node_access WHERE consumer = (SELECT id FROM nodes WHERE name = 'nick')"
        ),
        [NEW_NODE],
        "grants follow the serving node"
    );
    assert_eq!(query(&database, "SELECT v FROM restore_marker"), [MARKER]);

    // The Hub's startup check accepts the new host and still refuses any other identity.
    let app = app::tool(database.to_str().unwrap(), WireGuardNetwork::testing());
    app.scope(async || {
        let serving = |node: &str, address: &str| orbit_hub_core::Serving {
            node: node.into(),
            address: address.parse().unwrap(),
        };
        access_ok(&serving(NEW_NODE, NEW_ADDRESS)).await;
        assert!(
            orbit_hub_core::access::record_serving(&serving(OLD_NODE, NEW_ADDRESS))
                .await
                .is_err()
        );
        assert!(
            orbit_hub_core::access::record_serving(&serving(NEW_NODE, OLD_ADDRESS))
                .await
                .is_err()
        );
        laravel::db::default_connection()?.close().await;
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
}

/// A backup from before nodes had identities names its serving node in every record. The restore upgrades it before it
/// gives that node another name, so the grant follows.
#[tokio::test]
async fn rewrites_the_serving_identity_of_a_backup_that_holds_node_names() {
    let serving = Some(identity(OLD_NODE, OLD_ADDRESS));
    let (bucket, _) = bucket_of(&hub_database(true).await, 1, serving).await;
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.db");
    let named = args("latest", &database, Some((NEW_NODE, NEW_ADDRESS)));
    let host = HostIdentity(Some(identity(NEW_NODE, NEW_ADDRESS)));

    let unknown = Args {
        network: None,
        ..named.clone()
    };
    let err = restore(&bucket, &unknown, &host).await.unwrap_err();
    assert!(err.to_string().contains("ORBIT_WIREGUARD_CIDR"), "{err}");
    assert!(entries(dir.path()).is_empty());

    restore(&bucket, &named, &host).await.unwrap();
    assert_eq!(
        query(
            &database,
            "SELECT s.name || ' ' || s.wireguard_ip FROM node_access a JOIN nodes s ON s.id = a.serving"
        ),
        [format!("{NEW_NODE} {NEW_ADDRESS}")]
    );
}

/// A backup whose nodes have identities, from this release or the one before, which kept no waits. The command may know no
/// network, and has none here unless it was given one. A strict node may admit the address of a node that is gone, so the new
/// serving host gets another one.
#[tokio::test]
async fn rewrites_a_backup_with_identities_without_a_network_and_refuses_a_held_address() {
    const HELD: &str = "10.44.0.21";
    let current = format!(
        "UPDATE nodes SET firewall_access = 'strict' WHERE name = 'nick';
         INSERT INTO nodes (id, name, host, wireguard_ip, created_at)
             VALUES ('00000000-0000-4000-8000-000000000001', 'elsewhere', '10.60.0.5', '10.60.0.5', '2026-12-18 00:00:00+00:00');
         INSERT INTO wireguard_address_waits (address, node) SELECT '{HELD}', id FROM nodes WHERE name = 'nick';"
    );
    let before =
        "DROP TABLE wireguard_address_waits; ALTER TABLE nodes DROP COLUMN firewall_sources;
         DELETE FROM migrations WHERE migration = '2026_12_29_110000_wireguard_address_waits';";
    let serving = Some(identity(OLD_NODE, OLD_ADDRESS));
    let source = tempfile::tempdir().unwrap();
    let path = source.path().join("hub.db");
    fs::write(&path, hub_database(false).await).unwrap();
    let known = app::offline_tool(&path, true)
        .scope(async || laravel::config().get::<WireGuardNetwork>().copied())
        .await;
    assert_eq!(known, None, "a test default would hide what needs one");
    for (release, change) in [("current", current.as_str()), ("previous", before)] {
        // The second one is the first without what this release added.
        let db = Connection::open(&path).unwrap();
        db.execute_batch(change).unwrap();
        drop(db);
        let (bucket, _) = bucket_of(&fs::read(&path).unwrap(), 1, serving.clone()).await;
        for network in [None, Some(WireGuardNetwork::testing())] {
            let dir = tempfile::tempdir().unwrap();
            let database = dir.path().join("hub.db");
            let to = async |address: &str| {
                let args = Args {
                    network,
                    ..args("latest", &database, Some((NEW_NODE, address)))
                };
                let host = HostIdentity(Some(identity(NEW_NODE, address)));
                restore(&bucket, &args, &host).await
            };
            if release == "current" {
                let refused = to(HELD).await.unwrap_err().to_string();
                assert!(refused.contains("the firewall of nick"), "{refused}");
                assert!(entries(dir.path()).is_empty());
            }
            to(NEW_ADDRESS)
                .await
                .unwrap_or_else(|error| panic!("{release}, {network:?}: {error:#}"));
            let nodes = "SELECT name || ' ' || wireguard_ip FROM nodes ORDER BY name";
            let kept = ["elsewhere 10.60.0.5", "hub-2 10.44.0.20", "nick 10.44.0.5"];
            assert_eq!(query(&database, nodes), kept, "{release}, {network:?}");
            let grants = "SELECT c.name || ' ' || s.name FROM node_access a
                          JOIN nodes c ON c.id = a.consumer JOIN nodes s ON s.id = a.serving";
            assert_eq!(query(&database, grants), ["nick hub-2"]);
        }
    }
}

async fn access_ok(serving: &orbit_hub_core::Serving) {
    orbit_hub_core::access::record_serving(serving)
        .await
        .unwrap();
}

#[tokio::test]
async fn refuses_a_serving_identity_another_node_holds() {
    let (bucket, _) = bucket_with(1, Some(identity(OLD_NODE, OLD_ADDRESS))).await;
    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.db");
    for (node, address, expected) in [
        ("nick", NEW_ADDRESS, "node nick already exists"),
        (NEW_NODE, "10.44.0.5", "belongs to node nick"),
    ] {
        let err = restore(
            &bucket,
            &args("latest", &database, Some((node, address))),
            &HostIdentity::default(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains(expected), "{err}");
        assert!(entries(dir.path()).is_empty(), "no partial file");
    }

    // A backup without a serving host has no record to rewrite: never guess one.
    let (bucket, _) = bucket_with(1, None).await;
    let err = restore(
        &bucket,
        &args("latest", &database, Some((NEW_NODE, NEW_ADDRESS))),
        &HostIdentity::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(err.contains("records no serving host"), "{err}");
    assert!(entries(dir.path()).is_empty());
}

#[test]
fn arguments_hold_no_secrets_and_serving_flags_come_in_pairs() {
    let parse = |raw: &[&str]| Args::parse(raw.iter().map(OsString::from).collect());
    assert!(
        parse(&["--database", "x.db"]).is_err(),
        "generation is required"
    );
    assert!(
        parse(&["--generation", "latest"]).is_err(),
        "database is required"
    );
    for secret_flag in [
        "--key",
        "--access-key-id",
        "--secret-access-key",
        "--endpoint",
    ] {
        assert!(
            parse(&[
                "--generation",
                "latest",
                "--database",
                "x.db",
                secret_flag,
                "v"
            ])
            .is_err(),
            "{secret_flag}"
        );
    }
    assert!(
        parse(&[
            "--generation",
            "latest",
            "--database",
            "x.db",
            "--serving-node",
            "hub-2"
        ])
        .is_err()
    );
    assert!(
        parse(&[
            "--generation",
            "latest",
            "--database",
            "x.db",
            "--serving-address",
            "10.44.0.2"
        ])
        .is_err()
    );
    for address in [
        "127.0.0.1",
        "0.0.0.0",
        "224.0.0.1",
        "169.254.0.1",
        "not-an-ip",
    ] {
        assert!(
            parse(&[
                "--generation",
                "latest",
                "--database",
                "x.db",
                "--serving-node",
                "hub-2",
                "--serving-address",
                address
            ])
            .is_err(),
            "{address}"
        );
    }
    assert!(
        parse(&[
            "--generation",
            "latest",
            "--database",
            "x.db",
            "--serving-node",
            "bad name",
            "--serving-address",
            "10.44.0.2"
        ])
        .is_err()
    );
    let parsed = parse(&[
        "--generation=previous",
        "--database",
        "x.db",
        "--serving-node",
        "hub-2",
        "--serving-address",
        "::ffff:10.44.0.2",
    ])
    .unwrap();
    assert_eq!(parsed.generation, Selection::Previous);
    assert_eq!(parsed.serving, Some(identity("hub-2", "10.44.0.2")));
}

#[test]
fn recovery_storage_validates_like_release_storage_and_hides_credentials() {
    let access = "AKIARECOVERYREADONLY";
    let secret = "recovery/secret/value/never/printed";
    let vars = |overrides: &[(&str, &str)]| {
        let mut map: BTreeMap<String, String> = [
            (ENDPOINT_ENV, "https://s3.example.com"),
            (BUCKET_ENV, "orbit-releases"),
            (REGION_ENV, "europe-1"),
            (ACCESS_KEY_ID_ENV, access),
            (SECRET_ACCESS_KEY_ENV, secret),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
        for (k, v) in overrides {
            map.insert((*k).to_owned(), (*v).to_owned());
        }
        move |name: &str| map.get(name).cloned()
    };
    let storage = RecoveryStorage::from_vars(vars(&[])).unwrap();
    assert_eq!(storage.destination.bucket, "orbit-releases");
    let debug = format!("{storage:?}");
    assert!(
        !debug.contains(access) && !debug.contains(secret),
        "{debug}"
    );

    for (name, value) in [
        (ENDPOINT_ENV, "http://s3.example.com"),
        (ENDPOINT_ENV, "https://127.0.0.1"),
        (ENDPOINT_ENV, "https://s3.internal"),
        (ENDPOINT_ENV, "https://s3.example.com/bucket"),
        (BUCKET_ENV, "Bad_Bucket"),
        (REGION_ENV, "has space"),
        (ACCESS_KEY_ID_ENV, ""),
        (SECRET_ACCESS_KEY_ENV, &"x".repeat(1025)),
    ] {
        let err = RecoveryStorage::from_vars(vars(&[(name, value)]))
            .unwrap_err()
            .to_string();
        assert!(err.contains(name), "{name}: {err}");
        assert!(!err.contains(access) && !err.contains(secret), "{err}");
    }
    let missing = RecoveryStorage::from_vars(|name: &str| {
        (name != SECRET_ACCESS_KEY_ENV).then(|| "x".to_owned())
    });
    assert!(missing.is_err());
}

#[test]
fn the_backup_key_comes_from_the_shared_constant() {
    assert_eq!(hub_backup::KEY_ENV, "ORBIT_HUB_BACKUP_KEY");
    assert!(!include_str!("../hub_restore.rs").contains("\"ORBIT_HUB_BACKUP_KEY\""));
}

/// A manifest from before the Hub's records took its name has no `hub_version`. Its backup is refused, and nothing is
/// written.
#[tokio::test]
async fn an_earlier_manifest_is_refused() {
    use sha2::{Digest as _, Sha256};

    let (bucket, _) = bucket_with(1, None).await;
    let mut pointer: serde_json::Value =
        serde_json::from_slice(&bucket.get_raw(LATEST_KEY)).unwrap();
    let manifest_key = pointer["manifest_key"].as_str().unwrap().to_owned();
    let manifest = hub_backup::decrypt(&key(), &bucket.get_raw(&manifest_key)).unwrap();
    let mut manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
    let members = manifest.as_object_mut().unwrap();
    let version = members.remove("hub_version").unwrap();
    members.insert("gateway_version".into(), version);
    let manifest = hub_backup::encrypt(&key(), manifest.to_string().as_bytes()).unwrap();
    pointer["manifest_sha256"] = data_encoding::HEXLOWER
        .encode(&Sha256::digest(&manifest))
        .into();
    bucket.set(&manifest_key, manifest);
    bucket.set(LATEST_KEY, serde_json::to_vec(&pointer).unwrap());

    let dir = tempfile::tempdir().unwrap();
    let database = dir.path().join("hub.db");
    let err = restore(
        &bucket,
        &args("latest", &database, None),
        &HostIdentity::default(),
    )
    .await
    .unwrap_err();
    assert!(format!("{err:#}").contains("manifest"), "{err:#}");
    assert!(entries(dir.path()).is_empty());
}

/// Nothing is left of the Hub but the backup, and the node put a switch back since. It says so, and that number is never given
/// out again.
#[tokio::test]
async fn a_restored_backup_reuses_no_number_that_a_node_put_back() {
    use orbit_hub_core::firewall::{fake, snapshot};
    use orbit_proto::firewall::exposure::Access;

    let dir = tempfile::tempdir().unwrap();
    let live = dir.path().join("live.db");
    let copy = dir.path().join("copy.db");
    let sealed = laravel::crypt::Encrypter::generate_key(laravel::crypt::Cipher::Aes256Cbc);
    let agent = crate::bus::fake::Agent::new(|_, _| Ok(serde_json::json!({})));
    let comes = async |state: &crate::AppState| {
        fake::announce_access(state, "data");
        let online = crate::presence::test_come_online(state, "data", Utc::now()).await;
        online.unwrap();
    };
    let ends = async |state: &crate::AppState| {
        let report = fake::report(state, "data");
        let reported = crate::presence::test_report(state, report, Utc::now()).await;
        reported.unwrap();
        let begun = snapshot::switch::request(state, "data", Access::Strict).await;
        let begun = begun.unwrap().unwrap();
        let limit = std::time::Duration::from_secs(10);
        let ended = crate::operations::wait_settled(state, begun.id, limit).await;
        let Ok(ended) = ended else {
            panic!("the switch is still open");
        };
        ended.status
    };
    let app = app::testing_on(&live, &sealed, std::sync::Arc::clone(&agent));
    app.scope(async || {
        let state = app.resolve::<crate::AppState>().await;
        let settings = orbit_proto::RoleSettings::default();
        let at = Some("10.44.0.10");
        db::insert_node_with_settings("data", "10.44.0.10", &[], &settings, at, Utc::now()).await?;
        db::set_nats_key("data", "synthetic-data").await?;
        db::record_seal_key("data", &agent.seal_key("data")).await?;
        let node = fake::Node {
            tells_access: true,
            reverts: Some(("firewall.unconfirmed", "no answer")),
            ..fake::Node::default()
        };
        agent.keep_firewall("data", node);
        comes(&state).await;
        snapshot::deliver(&state, "data").await.unwrap();
        let backup = Connection::open(&live).unwrap();
        backup
            .execute("VACUUM INTO ?1", [copy.to_str().unwrap()])
            .unwrap();
        assert_eq!(ends(&state).await, db::Status::Failed);
        laravel::db::default_connection()?.close().await;
        Ok::<_, laravel::Error>(())
    })
    .await
    .unwrap();
    drop(app);
    let retired = agent.firewall("data", |f| {
        f.reverts = None;
        f.switch.clone().unwrap().candidate
    });
    assert_eq!(retired.revision, 2);

    let serving = Some(identity(OLD_NODE, OLD_ADDRESS));
    let (bucket, _) = bucket_of(&fs::read(&copy).unwrap(), 1, serving.clone()).await;
    let recovered = tempfile::tempdir().unwrap();
    let database = recovered.path().join("hub.db");
    let host = HostIdentity(serving);
    restore(&bucket, &args("latest", &database, None), &host)
        .await
        .unwrap();
    for start in 1..=2 {
        let app = app::testing_on(&database, &sealed, std::sync::Arc::clone(&agent));
        app.scope(async || {
            let state = app.resolve::<crate::AppState>().await;
            comes(&state).await;
            if start == 1 {
                snapshot::deliver(&state, "data").await.unwrap();
            } else {
                assert_eq!(ends(&state).await, db::Status::Succeeded);
                let held = agent.firewall("data", |f| f.applied()).unwrap();
                assert_eq!(held.digest, retired.digest, "the same switch");
                assert_eq!(held.revision, retired.revision + 1);
            }
            let highest = db::get_node("data").await?.unwrap().firewall.highest;
            assert!(highest >= retired.revision, "{start}");
            assert!(!db::firewall::issued("data", retired).await?, "{start}");
            laravel::db::default_connection()?.close().await;
            Ok::<_, laravel::Error>(())
        })
        .await
        .unwrap();
        // The next start has only the records to tell.
        agent.firewall("data", |f| f.switch = None);
    }
}
