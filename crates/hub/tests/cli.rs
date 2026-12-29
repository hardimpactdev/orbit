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

/// Runs `orbit-hub` in `dir` with a configuration that boots as far as the migrations, on a database that does not
/// exist yet. Nothing listens at its NATS URL.
fn orbit_hub(dir: &Path, args: &[OsString]) -> Output {
    orbit_hub_with::<&str>(dir, args, &[])
}

/// [`orbit_hub`] with more settings. A value may be any bytes, as an environment holds them.
fn orbit_hub_with<V: AsRef<std::ffi::OsStr>>(
    dir: &Path,
    args: &[OsString],
    settings: &[(&str, V)],
) -> Output {
    Command::new(env!("CARGO_BIN_EXE_orbit-hub"))
        .args(args)
        .current_dir(dir)
        .env_clear()
        .env("APP_KEY", key(7))
        .env("ORBIT_DB", dir.join("orbit.db"))
        .env("ORBIT_LISTEN", "127.0.0.1:0")
        .env("ORBIT_NATS_SEED", key(7))
        .env("ORBIT_NATS_URL", "nats://127.0.0.1:1")
        .env("ORBIT_WIREGUARD_CIDR", "10.44.0.0/24")
        .envs(settings.iter().map(|(name, value)| (name, value.as_ref())))
        .output()
        .unwrap()
}

/// The release origin's setting as a Hub installed before the rename still has it: its host moves to the current
/// name with its other settings, after the Hub that reads both is running.
const FORMER_RELEASE_URL: &str = "ORBIT_GATEWAY_RELEASE_URL";

/// `serve` reads the release origin under its former name when the current one is unset. A Hub that does not has no
/// origin on such a host: it refuses every Agent rollout (`hub.agent_assets_disabled`) and its release automation
/// pauses. A process test sees that the value is read by what `serve` says of one that is no HTTPS origin.
#[test]
fn serve_reads_the_release_origin_under_its_former_name() {
    const REFUSED: &str = "ORBIT_HUB_RELEASE_URL must be an HTTPS origin";
    let serve = |settings: &[(&str, &str)]| {
        let dir = tempfile::tempdir().unwrap();
        let output = orbit_hub_with(dir.path(), &["serve".into()], settings);
        assert!(!output.status.success(), "{output:?}");
        let refused = String::from_utf8_lossy(&output.stderr).contains(REFUSED);
        // A setting `serve` refuses ends it before the database exists.
        assert_eq!(dir.path().join("orbit.db").exists(), !refused, "{output:?}");
        refused
    };
    let (origin, plain) = (
        "https://releases.example.com",
        "http://releases.example.com",
    );
    assert!(
        serve(&[(FORMER_RELEASE_URL, plain)]),
        "the former name is read"
    );
    assert!(!serve(&[(FORMER_RELEASE_URL, origin)]));
    // The current name wins, whatever the former one holds.
    assert!(!serve(&[
        ("ORBIT_HUB_RELEASE_URL", origin),
        (FORMER_RELEASE_URL, plain)
    ]));
    assert!(serve(&[
        ("ORBIT_HUB_RELEASE_URL", plain),
        (FORMER_RELEASE_URL, origin)
    ]));
    // Neither: a Hub without an origin still boots.
    assert!(!serve(&[]));
}

/// A release origin that is not UTF-8 is a setting `serve` cannot read, not one that is absent: taken for absent, the
/// Hub would boot without an origin and refuse every Agent rollout. `serve` refuses it under either name, and never
/// shows the value. The current name still wins: set and readable, it is used whatever the former one holds.
#[test]
fn serve_refuses_a_release_origin_that_is_not_utf8() {
    const REFUSED: &str =
        "orbit-hub: the release origin (ORBIT_HUB_RELEASE_URL, or its former name) must be UTF-8\n";
    let serve = |settings: &[(&str, OsString)]| {
        let dir = tempfile::tempdir().unwrap();
        let output = orbit_hub_with(dir.path(), &["serve".into()], settings);
        assert!(!output.status.success(), "{output:?}");
        let refused = output.stderr == REFUSED.as_bytes();
        assert_eq!(dir.path().join("orbit.db").exists(), !refused, "{output:?}");
        refused
    };
    let origin = || OsString::from("https://releases.example.com");
    let bytes = || OsString::from_vec(b"https://releases.example.com/\xff".to_vec());
    assert!(serve(&[("ORBIT_HUB_RELEASE_URL", bytes())]));
    assert!(serve(&[(FORMER_RELEASE_URL, bytes())]));
    assert!(serve(&[
        ("ORBIT_HUB_RELEASE_URL", bytes()),
        (FORMER_RELEASE_URL, origin()),
    ]));
    assert!(!serve(&[
        ("ORBIT_HUB_RELEASE_URL", origin()),
        (FORMER_RELEASE_URL, bytes()),
    ]));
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
        let output = orbit_hub(dir.path(), &args);
        // Without a broker the boot ends once the Hub has migrated.
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert!(dir.path().join("orbit.db").exists(), "{args:?}: {output:?}");
    }
}

/// `fleet-ca` on the stopped database of an earlier Hub, with only the settings it needs, leaves the upgrade to the Hub.
/// So the Hub's own Agent pins, desired and confirmed, still move when it starts with its release origin.
#[test]
fn fleet_ca_leaves_the_upgrade_of_an_existing_database_to_the_hub() {
    use orbit_hub_core::{app::agent_slot_migration::RENAMES, db::hub_names};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("orbit.db");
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
    let log = dir.path().join("hub.log");
    let mut hub = Command::new(env!("CARGO_BIN_EXE_orbit-hub"));
    hub.arg("serve")
        .current_dir(dir.path())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("ORBIT_SSH_KEY_DIR", &ssh)
        .env("APP_KEY", key(7))
        .env("ORBIT_DB", dir.path().join("orbit.db"))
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
