//! Process tests for the `orbit-hub` command line: what it refuses, it refuses before it boots.

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;
use std::process::{Command, Output};

use base64::Engine as _;

const UNKNOWN_COMMAND: &str = "orbit-hub: unknown command: the first argument is not an orbit-hub command \
     (not shown, it may hold a secret)\n";

/// A synthetic key: the Hub takes both `APP_KEY` and `ORBIT_NATS_SEED` as `base64:` and 32 bytes.
fn key(byte: u8) -> String {
    let bytes = base64::engine::general_purpose::STANDARD.encode([byte; 32]);
    format!("base64:{bytes}")
}

/// The database of a Hub that has not migrated it yet, for `ORBIT_DB` in `dir`.
fn database(dir: &Path) {
    rusqlite::Connection::open(dir.join("hub.db"))
        .unwrap()
        .execute_batch("CREATE TABLE sample (n INTEGER)")
        .unwrap();
}

/// Whether a Hub booted on [`database`] as far as its migrations.
fn migrated(dir: &Path) -> bool {
    rusqlite::Connection::open(dir.join("hub.db"))
        .unwrap()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'nodes')",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

/// Runs `orbit-hub` in `dir` with a configuration that boots as far as the migrations. Nothing listens at its NATS URL.
fn orbit_hub(dir: &Path, args: &[OsString]) -> Output {
    orbit_hub_with::<&str>(dir, args, &[])
}

/// [`orbit_hub`] with more settings. A value may be any bytes, as an environment holds them.
fn orbit_hub_with<V: AsRef<std::ffi::OsStr>>(
    dir: &Path,
    args: &[OsString],
    settings: &[(&str, V)],
) -> Output {
    command(dir, args)
        .envs(settings.iter().map(|(name, value)| (name, value.as_ref())))
        .output()
        .unwrap()
}

fn command(dir: &Path, args: &[OsString]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_orbit-hub"));
    command
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("APP_KEY", key(7))
        .env("ORBIT_DB", dir.join("hub.db"))
        .env("ORBIT_LISTEN", "127.0.0.1:0")
        .env("ORBIT_NATS_SEED", key(7))
        .env("ORBIT_NATS_URL", "nats://127.0.0.1:1")
        .env("ORBIT_WIREGUARD_CIDR", "10.44.0.0/24");
    command
}

/// What `serve` says when it refuses `settings`, or nothing when it takes them and boots.
fn refused<V: AsRef<std::ffi::OsStr>>(settings: &[(&str, V)]) -> Option<String> {
    let dir = tempfile::tempdir().unwrap();
    database(dir.path());
    let output = orbit_hub_with(dir.path(), &["serve".into()], settings);
    // Without a broker the boot ends once the Hub has migrated.
    assert!(!output.status.success(), "{output:?}");
    // A setting `serve` refuses ends it before it touches the database.
    (!migrated(dir.path())).then(|| String::from_utf8(output.stderr).unwrap())
}

/// Each `ORBIT_HUB_*` setting that `serve` checks is read under that name. A process test sees that by what `serve` says
/// of a value it cannot use. A setting it does not know is not read, whatever it holds.
#[test]
fn serve_reads_each_hub_setting_under_its_one_name() {
    for (name, valid, invalid) in [
        (
            "RELEASE_URL",
            "https://releases.example.com",
            "http://releases.example.com",
        ),
        ("RELEASE_KEEP", "4", "1"),
        ("RELEASE_REPOSITORY", "acme/hub", "acme"),
        ("RELEASE_CHECK", "required", ""),
        ("HOSTS", "fleet.example.com", "https://fleet.example.com"),
    ] {
        let current = format!("ORBIT_HUB_{name}");
        let unknown = format!("ORBIT_UNKNOWN_{name}");
        let error = refused(&[(&current, invalid)]).expect(&current);
        assert!(error.contains(&current), "{error}");
        assert_eq!(refused(&[(&current, valid)]), None, "{current}");
        assert_eq!(refused(&[(&unknown, invalid)]), None, "{unknown}");
        // Beside each other, only the current one counts.
        assert_eq!(refused(&[(&current, valid), (&unknown, invalid)]), None);
        assert!(refused(&[(&current, invalid), (&unknown, valid)]).is_some());
    }
    // None of them: a Hub without an origin still boots.
    assert_eq!(refused::<&str>(&[]), None);
}

/// A release origin that is not UTF-8 is a setting `serve` cannot read, not one that is absent: taken for absent, the
/// Hub would boot without an origin and refuse every Agent rollout. `serve` never shows the value.
#[test]
fn serve_refuses_a_release_origin_that_is_not_utf8() {
    let bytes = OsString::from_vec(b"https://releases.example.com/\xff".to_vec());
    assert_eq!(
        refused(&[("ORBIT_HUB_RELEASE_URL", bytes)]).as_deref(),
        Some("orbit-hub: the release origin (ORBIT_HUB_RELEASE_URL) must be UTF-8\n")
    );
}

/// A Hub whose database is gone, or was never where `ORBIT_DB` says, would otherwise serve a blank one. Neither `serve`
/// nor a command that only reads the root makes it; `fleet-ca generate` makes that of a new Hub, and not through a link.
#[test]
fn only_fleet_ca_makes_the_database_of_a_new_hub() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("hub.db");
    let run = |args: &[&str]| {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        orbit_hub(dir.path(), &args)
    };
    let refused = |args: &[&str], reason: &str| {
        let output = run(args);
        let error = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(error.contains(reason), "{args:?}: {error}");
    };
    // A database under another name in the same folder is not the one it asks for.
    std::fs::write(dir.path().join("other.db"), "live").unwrap();
    for args in [&[][..], &["serve"], &["fleet-ca", "show"]] {
        refused(args, "no Hub database at");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
    let gone = dir.path().join("gone.db");
    std::os::unix::fs::symlink(&gone, &db).unwrap();
    for args in [&["serve"][..], &["fleet-ca", "generate"], &["nats-config"]] {
        refused(args, "is a link");
        assert!(!gone.exists(), "{args:?}");
    }
    std::fs::remove_file(&db).unwrap();

    let made = run(&["fleet-ca", "generate"]);
    assert!(made.status.success(), "{made:?}");
    assert!(migrated(dir.path()));
    let served = run(&["serve"]);
    let error = String::from_utf8_lossy(&served.stderr);
    assert!(!error.contains("no Hub database at"), "{error}");
}

/// The Hub's database is `hub.db` in the folder `ORBIT_DB` names. A database under another name there is not served, read
/// or changed by any command, even when `ORBIT_DB` names it, and the missing `hub.db` stays missing.
#[test]
fn every_command_refuses_a_database_under_another_name() {
    let dir = tempfile::tempdir().unwrap();
    let made = orbit_hub(dir.path(), &["fleet-ca".into(), "generate".into()]);
    assert!(made.status.success(), "{made:?}");
    let other = dir.path().join("other.db");
    // One file without a `-wal` beside it, so the renamed database is a whole one.
    let db = rusqlite::Connection::open(dir.path().join("hub.db")).unwrap();
    db.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))
        .unwrap();
    db.close().unwrap();
    std::fs::rename(dir.path().join("hub.db"), &other).unwrap();
    let before = std::fs::read(&other).unwrap();
    let preflight = "actions-preflight --installation 1 --repository 2 --name acme/hub";
    for line in [
        "",
        "serve",
        "fleet-ca show",
        "fleet-ca generate",
        "fleet-ca generate --replace",
        "nats-config",
        "bus-config",
        preflight,
        "broker-probe --legacy-colocated",
        "broker-adopt --node hub --owner hub",
        "broker-unadopt --node hub",
        "hub-rename check",
        "ai-router-models",
        "hub-restore --generation latest --database other.db",
        "hub-restore --generation latest --database new.db",
    ] {
        let args: Vec<OsString> = line.split_whitespace().map(OsString::from).collect();
        let settings = [
            ("ORBIT_DB", other.to_str().unwrap()),
            ("ORBIT_SERVING_NODE", "hub"),
            ("ORBIT_SERVING_ADDRESS", "10.44.0.1"),
        ];
        let output = orbit_hub_with(dir.path(), &args, &settings);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{line:?}: {output:?}");
        assert!(error.contains("must be named hub.db"), "{line:?}: {error}");
        assert_eq!(std::fs::read(&other).unwrap(), before, "{line:?}");
        let left = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(left, 1, "{line:?} makes no database");
    }
}

/// Without `ORBIT_DB` the database is `hub.db` in the working folder, for the command that makes it and for the Hub.
#[test]
fn the_default_database_is_hub_db() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        command(dir.path(), &args)
            .env_remove("ORBIT_DB")
            .output()
            .unwrap()
    };
    let names = || -> Vec<_> {
        std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| !name.to_str().unwrap().contains(".db-"))
            .collect()
    };
    let refused = run(&["serve"]);
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("no Hub database at hub.db"), "{error}");
    assert!(names().is_empty());
    let made = run(&["fleet-ca", "generate"]);
    assert!(made.status.success(), "{made:?}");
    assert_eq!(names(), ["hub.db"]);
    std::fs::remove_file(dir.path().join("hub.db")).unwrap();
    database(dir.path());
    let served = run(&["serve"]);
    assert!(migrated(dir.path()), "{served:?}");
    assert_eq!(names(), ["hub.db"]);
}

/// Two Hubs on one host, each with its prefix and its own `hub.db`: one without a database does not take the other's.
#[test]
fn hubs_with_their_own_prefix_keep_their_own_hub_db() {
    let dir = tempfile::tempdir().unwrap();
    let folders = ["orbit", "orbit-alt"].map(|prefix| {
        let folder = dir.path().join(prefix);
        std::fs::create_dir(&folder).unwrap();
        (prefix, folder)
    });
    let run = |(prefix, folder): &(&str, std::path::PathBuf), args: &[&str]| {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        orbit_hub_with(folder, &args, &[("ORBIT_NAME_PREFIX", prefix)])
    };
    let [first, second] = &folders;
    database(&first.1);
    let refused = run(second, &["serve"]);
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(error.contains("no Hub database at"), "{error}");
    assert_eq!(std::fs::read_dir(&second.1).unwrap().count(), 0);
    assert!(!migrated(&first.1));

    let made = run(second, &["fleet-ca", "generate"]);
    assert!(made.status.success(), "{made:?}");
    assert!(migrated(&second.1) && !migrated(&first.1));
    run(first, &["serve"]);
    assert!(migrated(&first.1));
    let root = run(second, &["fleet-ca", "show"]);
    assert_eq!(root.stdout, made.stdout);
}

#[test]
fn a_refused_command_line_never_touches_the_database() {
    for (args, message) in [
        (vec!["removed-helper".into()], UNKNOWN_COMMAND),
        (
            vec![OsString::from_vec(b"nats-config\xff".to_vec())],
            UNKNOWN_COMMAND,
        ),
        // A setting meant for the environment. The exact message below proves the value stays out of it.
        (
            vec![format!("ORBIT_NATS_SEED={}", key(9)).into()],
            UNKNOWN_COMMAND,
        ),
        (
            vec!["serve".into(), "--bogus".into()],
            "orbit-hub: serve takes no arguments\n",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let output = orbit_hub(dir.path(), &args);
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stderr), message);
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
        let left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert!(left.is_empty(), "{args:?} left {left:?}");
    }
}

/// The control for the test above: the same configuration does migrate when the command line asks to serve.
#[test]
fn bare_and_serve_boot_and_migrate() {
    for args in [vec![], vec!["serve".into()]] {
        let dir = tempfile::tempdir().unwrap();
        database(dir.path());
        let output = orbit_hub(dir.path(), &args);
        // Without a broker the boot ends once the Hub has migrated.
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(migrated(dir.path()), "{args:?}: {output:?}");
    }
}

/// `fleet-ca` on the stopped database of an earlier Hub, with only the settings it needs, leaves the upgrade to the Hub.
/// So the Hub's own Agent pins, desired and confirmed, still move when it starts with its release origin.
#[test]
fn fleet_ca_leaves_the_upgrade_of_an_existing_database_to_the_hub() {
    use orbit_hub_core::{app::agent_slot_migration::RENAMES, db::hub_names};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hub.db");
    let show = || {
        let output = orbit_hub(dir.path(), &["fleet-ca".into(), "show".into()]);
        assert!(output.status.success(), "{output:?}");
        output.stdout
    };
    let made = orbit_hub(dir.path(), &["fleet-ca".into(), "generate".into()]);
    assert!(made.status.success(), "a new database: {made:?}");

    let own = |api: &str| {
        let commit = "a".repeat(40);
        format!("https://releases.example.com/api/v1/{api}/agent-assets/{commit}/download")
    };
    let mirror = own("gateway").replace("releases.example.com", "mirror.example");
    let former = orbit_hub_core::app::configure(
        "127.0.0.1:0",
        laravel::config::Env::from_iter([("APP_KEY", key(7))]),
        orbit_hub_core::app::sqlite(path.to_str().unwrap()),
    )
    .create();
    laravel::testing::__run(former.scope(async || {
        orbit_hub_core::testing::before_node_ids().await;
        laravel::db::default_connection().unwrap().close().await;
    }));
    let db = rusqlite::Connection::open(&path).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    for (_, undo) in RENAMES {
        db.execute_batch(undo).unwrap();
    }
    let forgotten = db
        .execute(
            "DELETE FROM migrations WHERE migration = ?1",
            [hub_names::AGENT_SLOT],
        )
        .unwrap();
    assert_eq!(forgotten, 1);
    for (node, url) in [("own", own("gateway")), ("mirror", mirror.clone())] {
        db.execute(
            "INSERT INTO nodes (name, host, created_at) VALUES (?1, '10.0.0.1', 't')",
            [node],
        )
        .unwrap();
        db.execute(
            "INSERT INTO tools (node, manager, package, status, release, confirmed_intent, created_at, updated_at)
             VALUES (?1, 'agent', 'orbit-agent', 'installed', json_object('url', ?2, 'source', ?2),
                json_object('release', json_object('url', ?2)), 't', 't')",
            [node, &url],
        )
        .unwrap();
    }
    let pins = || -> Vec<[String; 3]> {
        db.prepare(
            "SELECT release ->> '$.url', release ->> '$.source', confirmed_intent ->> '$.release.url'
             FROM tools ORDER BY id",
        )
        .unwrap()
        .query_map([], |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?]))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let upgraded = || -> bool {
        db.query_row(
            "SELECT EXISTS (SELECT 1 FROM migrations WHERE migration = ?1)",
            [hub_names::MIGRATION],
            |row| row.get(0),
        )
        .unwrap()
    };
    let before = pins();

    assert_eq!(show(), made.stdout);
    assert!(!upgraded(), "the command leaves the database as it was");
    assert_eq!(pins(), before);

    // Without a broker the boot ends once the Hub has migrated.
    let origin = ("ORBIT_HUB_RELEASE_URL", "https://releases.example.com");
    let output = orbit_hub_with(dir.path(), &["serve".into()], &[origin]);
    assert!(!output.status.success(), "{output:?}");
    assert!(upgraded(), "{output:?}");
    assert_eq!(
        pins(),
        [
            [own("hub"), own("gateway"), own("hub")],
            [mirror.clone(), mirror.clone(), mirror],
        ]
    );
    assert_eq!(show(), made.stdout);
}

/// A process that is stopped when its test ends.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A manual deploy from an earlier release: its Hub moves the receipts to its own consumer and stops, and `serve` finds
/// them there. The started Hub serves `/health`, settles the pending receipt and leaves its own consumer alone.
#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_serve_starts_on_the_receipts_consumer_its_launcher_leaves() {
    use async_nats::jetstream::{self, consumer, stream as js_stream};
    use futures::StreamExt as _;
    use orbit_proto::{ActionResult, Receipt, stream, subject};
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    async fn until<T>(what: &str, step: impl AsyncFn() -> Option<T>) -> T {
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                if let Some(done) = step().await {
                    return done;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what} in time"))
    }

    let dir = tempfile::tempdir().unwrap();
    // The broker admits this Hub's own user, as on a host.
    let config = orbit_hub(dir.path(), &["nats-config".into()]);
    assert!(config.status.success(), "{config:?}");
    let ports = dir.path().join("ports");
    std::fs::create_dir(&ports).unwrap();
    std::fs::write(dir.path().join("nats.conf"), config.stdout).unwrap();
    let _broker = Running(
        Command::new(std::env::var("ORBIT_TEST_NATS_SERVER").unwrap())
            .arg("-c")
            .arg(dir.path().join("nats.conf"))
            .args(["-js", "-a", "127.0.0.1", "-p", "-1", "-sd"])
            .arg(dir.path().join("store"))
            .arg("--ports_file_dir")
            .arg(&ports)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let url = until("the broker listens", async || {
        let file = std::fs::read_dir(&ports).ok()?.next()?.ok()?.path();
        let ports: serde_json::Value = serde_json::from_slice(&std::fs::read(file).ok()?).ok()?;
        Some(ports["nats"][0].as_str()?.to_owned())
    })
    .await;
    let seed = orbit_hub_core::nats_auth::Keys::from_seed(&key(7))
        .unwrap()
        .connect_seed();
    let client = until("the broker answers", async || {
        async_nats::ConnectOptions::with_nkey(seed.clone())
            .connect(&url)
            .await
            .ok()
    })
    .await;

    let js = jetstream::new(client);
    let receipts = js
        .create_stream(js_stream::Config {
            name: stream::receipts("orbit"),
            subjects: vec![subject::receipts_all("orbit")],
            retention: js_stream::RetentionPolicy::WorkQueue,
            ..Default::default()
        })
        .await
        .unwrap();
    receipts
        .create_consumer(consumer::pull::Config {
            durable_name: Some("gateway-receipts".into()),
            ack_policy: consumer::AckPolicy::Explicit,
            ..Default::default()
        })
        .await
        .unwrap();
    let id = uuid::Uuid::new_v4();
    let receipt = Receipt {
        order: format!("{id}.node.converge.0"),
        result: ActionResult::success(id, serde_json::json!({})),
    };
    js.publish(
        subject::receipts("orbit", "beast"),
        serde_json::to_vec(&receipt).unwrap().into(),
    )
    .await
    .unwrap()
    .await
    .unwrap();

    let listen = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    // The key the Hub reaches new nodes with: it does not start without one.
    let ssh = dir.path().join("ssh");
    std::fs::create_dir(&ssh).unwrap();
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(ssh.join("hub"))
        .status()
        .unwrap();
    assert!(made.success());
    let made = orbit_hub(dir.path(), &["fleet-ca".into(), "generate".into()]);
    assert!(made.status.success(), "{made:?}");
    let log = dir.path().join("hub.log");
    let mut hub = Command::new(env!("CARGO_BIN_EXE_orbit-hub"));
    hub.arg("serve")
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("ORBIT_SSH_KEY_DIR", &ssh)
        .env("APP_KEY", key(7))
        .env("ORBIT_DB", dir.path().join("hub.db"))
        .env("ORBIT_LISTEN", listen.to_string())
        .env("ORBIT_NATS_SEED", key(7))
        .env("ORBIT_NATS_URL", &url)
        .env("ORBIT_WIREGUARD_CIDR", "10.44.0.0/24")
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap());
    let hub = std::sync::Mutex::new(Running(hub.spawn().unwrap()));
    until("the Hub is healthy", async || {
        let ended = hub.lock().unwrap().0.try_wait().unwrap();
        assert!(
            ended.is_none(),
            "{}",
            std::fs::read_to_string(&log).unwrap()
        );
        let mut stream = tokio::net::TcpStream::connect(listen).await.ok()?;
        let request =
            format!("GET /health HTTP/1.1\r\nhost: {listen}\r\nconnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.ok()?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.ok()?;
        answer.starts_with("HTTP/1.1 200 ").then_some(())
    })
    .await;
    until("the pending receipt is settled", async || {
        (receipts.get_info().await.ok()?.state.messages == 0).then_some(())
    })
    .await;
    let names = receipts.consumer_names().map(Result::unwrap);
    assert_eq!(names.collect::<Vec<_>>().await, [stream::HUB_RECEIPTS]);
}
