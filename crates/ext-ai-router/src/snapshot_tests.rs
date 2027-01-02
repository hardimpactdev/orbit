//! The stored snapshot, its takeover from NATS and its end, on a Hub's own database and Host.
//!
//! The `live_nats_` tests need a `nats-server`: run them with `ORBIT_TEST_NATS_SERVER` set and `--ignored`.

use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_nats::{Client, jetstream};
use axum::{Json, body::Bytes, extract::Path as UrlPath};
use chrono::Utc;
use futures::future::BoxFuture;
use laravel::{
    Application,
    config::Env,
    container::Inject,
    crypt::{Cipher, Encrypter},
};
use orbit_extension::{
    ApprovedModel, ApprovedModels, Extension as _, Host, HostResult, Registry, Transactions,
    insights::AiLimitsSource as _,
};
use orbit_hub_core::{
    AppState, db,
    extension_host::{HubHost, HubTransactions},
    nats_auth::tests::Live,
};
use orbit_proto::rpc::ModelCatalog;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    time::{Instant, timeout},
};

use crate::{
    AiRouter, SLUG, api,
    catalog::{Pin, Release},
    compatibility, lifecycle,
    runtime::Collector,
    snapshot::{Snapshot, decode, encode},
    store, takeover,
};

mod resources;

const LIMIT: Duration = Duration::from_secs(10);
const BUCKET: &str = "orbit_ai_router_snapshot";
const OLD: &str = "gpt-5.5-astra";
const NEW: &str = "gpt-5.6-astra";
/// Of the one account in every snapshot here. No refusal or public catalog may name it.
const PRIVATE: &str = "synthetic-private";

/// A Hub with this extension on the database at `path`. Two of them in turn are a Hub and the same Hub after a restart.
fn hub(path: &Path, key: &str, nats: Option<Client>) -> Application {
    orbit_hub_core::extensions::register(|| {
        let mut registry = Registry::new();
        crate::register(&mut registry);
        registry
    });
    let env = Env::from_iter([("APP_ENV", "testing"), ("APP_KEY", key)]);
    let database = orbit_hub_core::app::sqlite(path.to_str().unwrap());
    orbit_hub_core::app::configure("127.0.0.1:8080", env, database)
        .with_services(move |services| {
            services.singleton(move |_| {
                let nats = nats.clone();
                async move {
                    let mut state = AppState::offline().await;
                    if let Some(nats) = nats {
                        state.nats = nats;
                    }
                    Ok(state)
                }
            });
            AiRouter.services(services);
            services.singleton_as(|app| async move {
                let state = app.resolve::<AppState>().await?;
                let host: Arc<dyn Host> = Arc::new(HubHost::new(state, resources::None));
                Ok(host)
            });
            services.singleton_as(|_| async {
                let transactions: Arc<dyn Transactions> = Arc::new(HubTransactions);
                Ok(transactions)
            });
        })
        .create()
}

/// The database of one test, and what reads the secrets in it.
struct Disk {
    dir: tempfile::TempDir,
    key: String,
}

impl Disk {
    async fn new() -> Self {
        let disk = Self {
            dir: tempfile::tempdir().unwrap(),
            key: Encrypter::generate_key(Cipher::Aes256Cbc),
        };
        disk.hub(None)
            .scope(async || {
                laravel::db::migrate().await.unwrap();
                orbit_hub_core::testing::seed_serving().await.unwrap();
            })
            .await;
        disk
    }

    fn hub(&self, nats: Option<Client>) -> Application {
        hub(&self.dir.path().join("hub.db"), &self.key, nats)
    }
}

async fn host() -> Inject<dyn Host> {
    crate::host().await.unwrap()
}

async fn collector() -> Inject<Collector> {
    laravel::resolve::<Collector>().await.unwrap()
}

async fn taken_over() -> bool {
    store::taken_over(&*host().await).await.unwrap()
}

/// Ends the takeover with what the broker would have answered.
async fn take(found: Option<&Value>) -> bool {
    let found = found.map(Value::to_string);
    takeover::settle(&*host().await, found.as_deref().map(str::as_bytes))
        .await
        .unwrap()
}

async fn enabled() {
    db::extensions::set(SLUG, true).await.unwrap();
}

/// The setup of a router that does not answer, so nothing is collected beside a test.
async fn configured() {
    enabled().await;
    let key = lifecycle::encrypt("synthetic-management".into())
        .await
        .unwrap();
    db::sql(
        "INSERT INTO ai_router_setups (id, router_url, management_key, created_at, updated_at)
         VALUES (1, 'http://127.0.0.1:9', ?1, '', '')",
    )
    .unwrap()
    .bind(key)
    .statement()
    .await
    .unwrap();
}

async fn setups() -> i64 {
    db::sql("SELECT count(*) FROM ai_router_setups")
        .unwrap()
        .scalar()
        .await
        .unwrap()
        .unwrap()
}

/// The marker's time, the storage version, the revision floor and whether a snapshot is there.
async fn row() -> (String, i64, i64, bool) {
    let row = db::sql(
        "SELECT taken_over_at, version, last_catalog_revision, payload IS NOT NULL FROM ai_router_snapshots",
    )
    .unwrap()
    .select_one()
    .await
    .unwrap()
    .expect("the takeover ended");
    (
        row.try_get(0).unwrap(),
        row.try_get(1).unwrap(),
        row.try_get(2).unwrap(),
        row.try_get(3).unwrap(),
    )
}

/// A collection of Codex models, as the collector makes it or as a Hub before the catalog stored it.
fn collected(ids: &[&str]) -> Value {
    json!({
        "collected_at": Utc::now(),
        "accounts": [{"id": PRIVATE, "auth_file": format!("{PRIVATE}.json"), "provider": "codex", "label": PRIVATE,
            "disabled": false, "status": "enabled", "windows": [], "success": 0, "failed": 0}],
        "providers": [],
        "models": ids.iter().map(|id| json!({"provider": "codex", "id": id})).collect::<Vec<_>>(),
        "offered": {"codex": ids},
    })
}

fn fetched(ids: &[&str]) -> Snapshot {
    serde_json::from_value(collected(ids)).unwrap()
}

/// What a Hub with a catalog stored in NATS: revision 9, `OLD` pinned and `NEW` released under the pin.
fn pinned() -> Value {
    let mut snapshot = decode(collected(&[OLD, NEW]).to_string().as_bytes()).unwrap();
    snapshot.catalog.number(None, 7).unwrap();
    snapshot.change_pin(&pin(Some(OLD))).unwrap();
    snapshot.change_release(&release(NEW)).unwrap();
    assert_eq!(snapshot.catalog.revision(), 9);
    serde_json::from_slice(&encode(&snapshot).unwrap()).unwrap()
}

fn pin(model: Option<&str>) -> Pin {
    Pin {
        provider: "codex".into(),
        family: "astra".into(),
        model: model.map(str::to_owned),
    }
}

fn release(model: &str) -> Release {
    Release {
        provider: "codex".into(),
        family: "astra".into(),
        model: model.into(),
    }
}

/// Revision, pin, effective version and released version of the family, as the API tells them.
async fn astra() -> Value {
    let Json(models) = api::models(host().await).await.unwrap();
    let models = serde_json::to_value(models).unwrap();
    assert!(!models.to_string().contains(PRIVATE));
    let family = &models["catalog"]["families"][0];
    json!([
        models["catalog"]["revision"],
        family["pin"],
        family["effective"],
        models["released"]["codex"]["astra"]
    ])
}

/// The revision of the catalog Conn gets.
async fn delivered() -> Option<u64> {
    let catalogs = collector().await.publisher().catalogs();
    let catalog: Option<ModelCatalog> = catalogs.borrow().clone();
    catalog.map(|catalog| catalog.revision)
}

async fn setup() -> HostResult<()> {
    let body = json!({"cliproxy_url": "http://127.0.0.1:9", "cliproxy_management_key": "synthetic-management"});
    lifecycle::setup(
        host().await,
        collector().await,
        laravel::resolve().await.unwrap(),
        crate::node_access().await.unwrap(),
        Bytes::from(body.to_string()),
    )
    .await
    .map(drop)
}

async fn destroy() -> HostResult<()> {
    lifecycle::destroy(
        host().await,
        collector().await,
        laravel::resolve().await.unwrap(),
        crate::node_access().await.unwrap(),
    )
    .await
    .map(drop)
}

async fn until_taken_over() {
    timeout(LIMIT, async {
        while !taken_over().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the takeover ends");
}

/// Every read and change of the snapshot, and the destroy, is refused fast and changes nothing.
async fn everything_waits_for_the_takeover() {
    let host = host().await;
    let collector = collector().await;
    let publisher = collector.publisher();
    let id = || UrlPath("codex-1".to_owned());
    let approved = ApprovedModel {
        provider: "codex".into(),
        family: "astra".into(),
        model: NEW.into(),
        offered: true,
    };
    let pin_body = Bytes::from(serde_json::to_vec(&pin(None)).unwrap());
    let calls: Vec<(&str, BoxFuture<'_, HostResult<()>>)> = vec![
        (
            "status",
            Box::pin(async { api::status(host.clone()).await.map(drop) }),
        ),
        (
            "providers",
            Box::pin(async { api::providers(host.clone()).await.map(drop) }),
        ),
        (
            "provider",
            Box::pin(async {
                api::provider(host.clone(), UrlPath("codex".into()))
                    .await
                    .map(drop)
            }),
        ),
        (
            "models",
            Box::pin(async { api::models(host.clone()).await.map(drop) }),
        ),
        (
            "usage",
            Box::pin(async { compatibility::usage(host.clone()).await.map(drop) }),
        ),
        (
            "unreleased",
            Box::pin(async { api::unreleased(&ApprovedModels::new()).await.map(drop) }),
        ),
        (
            "new models",
            Box::pin(async { AiRouter.new_models().await.map(drop) }),
        ),
        (
            "enable",
            Box::pin(async {
                api::enable(host.clone(), collector.clone(), id())
                    .await
                    .map(drop)
            }),
        ),
        (
            "disable",
            Box::pin(async {
                api::disable(host.clone(), collector.clone(), id())
                    .await
                    .map(drop)
            }),
        ),
        (
            "pin",
            Box::pin(async {
                api::pin(host.clone(), collector.clone(), pin_body)
                    .await
                    .map(drop)
            }),
        ),
        (
            "release",
            Box::pin(async { publisher.release(&*host, &release(NEW)).await.map(drop) }),
        ),
        (
            "approved release",
            Box::pin(async { api::release_approved(&approved).await.map(drop) }),
        ),
        (
            "refresh",
            Box::pin(async { publisher.refresh(&*host, fetched(&[OLD])).await }),
        ),
        ("destroy", Box::pin(destroy())),
    ];
    for (name, call) in calls {
        let began = Instant::now();
        let refusal = call.await.expect_err(name);
        assert_eq!(
            (refusal.status, refusal.code),
            (503, "ai_router.snapshot_unavailable"),
            "{name}"
        );
        assert!(!refusal.body().to_string().contains(PRIVATE), "{name}");
        assert!(began.elapsed() < Duration::from_secs(3), "{name}");
        assert!(!taken_over().await, "{name}");
    }
    let limits = compatibility::Limits.limits(&*host, Utc::now()).await;
    assert!(limits.is_err());
    assert!(!taken_over().await);
    assert_eq!(setups().await, 1, "the destroy changed nothing");
}

/// What a [`mute_broker`] does and has seen.
#[derive(Default)]
struct Mute {
    answers: AtomicBool,
    /// Every request to `JetStream`, such as one for the old bucket.
    requests: AtomicUsize,
}

/// A broker that greets and accepts everything. It leaves requests unanswered until `answers`, and then has no stream.
async fn mute_broker() -> (String, Arc<Mute>) {
    let answers = Arc::new(Mute::default());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = listener.local_addr().unwrap().to_string();
    let answering = Arc::clone(&answers);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(broker_connection(stream, Arc::clone(&answering)));
        }
    });
    (url, answers)
}

async fn broker_connection(stream: tokio::net::TcpStream, broker: Arc<Mute>) {
    const MISSING: &str = r#"{"type":"io.nats.jetstream.api.v1.stream_info_response","error":{"code":404,"err_code":10059,"description":"stream not found"}}"#;
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let info = r#"{"server_id":"S","server_name":"s","version":"2.10.0","go":"","host":"127.0.0.1","port":1,"headers":true,"max_payload":1048576,"proto":1}"#;
    write
        .write_all(format!("INFO {info}\r\n").as_bytes())
        .await
        .unwrap();
    let mut inbox = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        if read.read_line(&mut line).await.unwrap_or(0) == 0 {
            return;
        }
        let words: Vec<&str> = line.split_whitespace().collect();
        let reply = match words.as_slice() {
            ["PING"] => "PONG\r\n".to_owned(),
            ["SUB", subject, .., sid] if subject.starts_with("_INBOX") => {
                inbox = (*sid).to_owned();
                continue;
            }
            [verb @ ("PUB" | "HPUB"), subject, rest @ ..] => {
                let size: usize = rest.last().unwrap().parse().unwrap();
                let mut payload = vec![0; size + 2];
                read.read_exact(&mut payload).await.unwrap();
                let replies = rest.len() == if *verb == "PUB" { 2 } else { 3 };
                if subject.starts_with("$JS.API") {
                    broker.requests.fetch_add(1, Ordering::SeqCst);
                }
                if !replies
                    || !subject.starts_with("$JS.API.STREAM.INFO")
                    || !broker.answers.load(Ordering::SeqCst)
                {
                    continue;
                }
                format!("MSG {} {inbox} {}\r\n{MISSING}\r\n", rest[0], MISSING.len())
            }
            _ => continue,
        };
        write.write_all(reply.as_bytes()).await.unwrap();
    }
}

#[tokio::test]
async fn takeover_keeps_what_nats_held_once() {
    let disk = Disk::new().await;
    disk.hub(None)
        .scope(async || {
            configured().await;
            let private = format!(r#"{{"accounts":"{PRIVATE}"}}"#);
            for corrupt in ["", "null", &private] {
                let refusal = takeover::settle(&*host().await, Some(corrupt.as_bytes()))
                    .await
                    .unwrap_err();
                assert_eq!(refusal.code, "ai_router.snapshot_unavailable");
                assert!(!refusal.body().to_string().contains(PRIVATE));
                assert!(!taken_over().await, "an unreadable snapshot ends nothing");
            }

            assert!(take(Some(&pinned())).await);
            assert_eq!(astra().await, json!([9, OLD, OLD, NEW]));
            let (_, version, floor, stored) = row().await;
            assert_eq!((version, floor, stored), (1, 9, true));
            let before = row().await;
            assert!(!take(Some(&collected(&[NEW]))).await);
            assert!(!take(None).await);
            assert_eq!(row().await, before);
            assert_eq!(astra().await, json!([9, OLD, OLD, NEW]));
        })
        .await;

    // The same Hub after a restart, still without a broker.
    disk.hub(None)
        .scope(async || {
            AiRouter.reconcile_runtime().await.unwrap();
            assert_eq!(astra().await, json!([9, OLD, OLD, NEW]));
            assert_eq!(delivered().await, Some(9), "a start seeds from SQLite");
            let snapshot = collector()
                .await
                .publisher()
                .pin(&*host().await, &pin(None))
                .await
                .unwrap();
            assert_eq!(snapshot.unwrap().effective("codex", "astra").unwrap(), NEW);
            assert_eq!(astra().await, json!([10, null, NEW, NEW]));
            assert_eq!(delivered().await, Some(10));
        })
        .await;
}

#[tokio::test]
async fn takeover_gives_a_snapshot_from_before_the_catalog_a_revision() {
    let disk = Disk::new().await;
    disk.hub(None)
        .scope(async || {
            configured().await;
            let old = collected(&[OLD, NEW]);
            assert_eq!(
                decode(old.to_string().as_bytes())
                    .unwrap()
                    .catalog
                    .revision(),
                0
            );
            assert!(take(Some(&old)).await);
            assert_eq!(astra().await, json!([1, null, NEW, NEW]));
            assert_eq!(row().await.2, 1);
            collector().await.taken_over(&*host().await).await;
            assert_eq!(delivered().await, Some(1));
        })
        .await;
}

#[tokio::test]
async fn takeover_refuses_everything_fast_while_the_broker_is_away() {
    let disk = Disk::new().await;
    disk.hub(None)
        .scope(async || {
            configured().await;
            AiRouter.reconcile_runtime().await.unwrap();
            everything_waits_for_the_takeover().await;
        })
        .await;
}

/// The broker can be away for long. The Hub has one database connection, which others need meanwhile.
#[tokio::test]
async fn takeover_leaves_the_database_alone_while_the_broker_is_away() {
    let disk = Disk::new().await;
    disk.hub(None)
        .scope(async || {
            let statements = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&statements);
            laravel::db::listen(move |query| sink.lock().unwrap().push(query.sql.clone()));
            AiRouter.reconcile_runtime().await.unwrap();
            // The start itself looks once whether the takeover has ended.
            let marker = |sql: &String| sql.contains("ai_router_snapshots");
            let looked = || {
                statements
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|sql| marker(sql))
                    .count()
            };
            assert_eq!(looked(), 1);
            tokio::time::pause();
            for _ in 0..20 {
                tokio::time::advance(Duration::from_secs(1)).await;
                tokio::task::yield_now().await;
            }
            tokio::time::resume();
            // It waits for the same connection, so a statement of the takeover would have run by now.
            assert_eq!(setups().await, 0);
            assert_eq!(looked(), 1);
        })
        .await;
}

/// A busy database can fail the one look a start takes. That says nothing about the takeover.
#[tokio::test]
async fn takeover_asks_no_broker_until_the_database_has_told_whether_it_ended() {
    for ended in [true, false] {
        let disk = Disk::new().await;
        let (url, broker) = mute_broker().await;
        let nats = async_nats::ConnectOptions::new()
            .request_timeout(Some(Duration::from_millis(50)))
            .connect(url)
            .await
            .unwrap();
        disk.hub(Some(nats))
            .scope(async || {
                if ended {
                    take(Some(&pinned())).await;
                }
                let looks = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&looks);
                laravel::db::listen(move |query| {
                    if query.sql.contains("FROM ai_router_snapshots") {
                        seen.fetch_add(1, Ordering::SeqCst);
                    }
                });
                let rename = async |sql: &'static str| {
                    db::sql(sql).unwrap().statement().await.unwrap();
                };
                rename("ALTER TABLE ai_router_snapshots RENAME TO unreadable").await;
                AiRouter.reconcile_runtime().await.unwrap();
                rename("ALTER TABLE unreadable RENAME TO ai_router_snapshots").await;
                looks.store(0, Ordering::SeqCst);

                let collector = collector().await;
                if ended {
                    // The background is over once it has let go of this.
                    let over = timeout(LIMIT, collector.takeover.running.lock()).await;
                    assert_eq!(broker.requests.load(Ordering::SeqCst), 0);
                    assert!(over.is_ok(), "the background saw that it has ended");
                    assert_eq!(row().await.2, 9);
                    assert_eq!(delivered().await, Some(9));
                } else {
                    timeout(LIMIT, async {
                        while broker.requests.load(Ordering::SeqCst) < 3 {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    })
                    .await
                    .expect("the absence is known, so the broker is asked again and again");
                    assert_eq!(looks.load(Ordering::SeqCst), 1, "and the database is not");
                    broker.answers.store(true, Ordering::SeqCst);
                    until_taken_over().await;
                }
            })
            .await;
    }
}

#[tokio::test]
async fn takeover_waits_for_a_mute_broker_and_ends_once_it_answers() {
    let disk = Disk::new().await;
    let (url, broker) = mute_broker().await;
    let nats = async_nats::ConnectOptions::new()
        .request_timeout(Some(Duration::from_millis(100)))
        .connect(url)
        .await
        .unwrap();
    disk.hub(Some(nats))
        .scope(async || {
            configured().await;
            AiRouter.reconcile_runtime().await.unwrap();
            everything_waits_for_the_takeover().await;
            // Nobody asks. The background ends it by itself.
            broker.answers.store(true, Ordering::SeqCst);
            until_taken_over().await;
            let (_, version, floor, stored) = row().await;
            assert_eq!((version, floor, stored), (1, 0, false));
            assert_eq!(astra().await, json!([0, null, null, null]));
            destroy().await.unwrap();
            assert_eq!(setups().await, 0);
        })
        .await;
}

#[tokio::test]
async fn takeover_ends_on_a_hub_without_a_setup_or_with_the_switch_off() {
    for on in [false, true] {
        let disk = Disk::new().await;
        let (url, broker) = mute_broker().await;
        broker.answers.store(true, Ordering::SeqCst);
        let nats = async_nats::connect(url).await.unwrap();
        disk.hub(Some(nats))
            .scope(async || {
                if on {
                    enabled().await;
                }
                AiRouter.reconcile_runtime().await.unwrap();
                until_taken_over().await;
                assert_eq!(setups().await, 0);
            })
            .await;
    }
}

#[tokio::test]
async fn a_racing_refresh_keeps_a_pin_and_a_release_under_it() {
    let disk = Disk::new().await;
    disk.hub(None)
        .scope(async || {
            configured().await;
            take(None).await;
            let host = host().await;
            let collector = collector().await;
            let publisher = collector.publisher();
            publisher
                .refresh(&*host, fetched(&[OLD, NEW]))
                .await
                .unwrap();
            publisher.release(&*host, &release(OLD)).await.unwrap();
            let revision = delivered().await.unwrap();

            // Collected before the operator's choices and published after them.
            let slow = fetched(&[OLD, NEW]);
            let stale = store::load(&*host).await.unwrap().unwrap();
            publisher.pin(&*host, &pin(Some(OLD))).await.unwrap();
            let pinned = store::load(&*host).await.unwrap().unwrap();
            publisher.release(&*host, &release(NEW)).await.unwrap();
            assert_eq!(
                delivered().await,
                Some(revision + 1),
                "a release under a pin is no new catalog"
            );
            publisher.refresh(&*host, slow).await.unwrap();
            assert_eq!(astra().await, json!([revision + 1, OLD, OLD, NEW]));

            // Another process that read before either choice cannot store over it, not even where the catalog is the same.
            let before = row().await;
            for held in [stale, pinned] {
                assert!(
                    !store::save(&*host, &held.base, &held.snapshot.unwrap())
                        .await
                        .unwrap()
                );
            }
            assert_eq!(row().await, before);

            // All at once, in any order.
            let new = release(NEW);
            for _ in 0..10 {
                let (refreshed, released, again) = tokio::join!(
                    publisher.refresh(&*host, fetched(&[OLD, NEW])),
                    publisher.release(&*host, &new),
                    publisher.refresh(&*host, fetched(&[OLD, NEW])),
                );
                refreshed.unwrap();
                released.unwrap();
                again.unwrap();
            }
            assert_eq!(astra().await, json!([revision + 1, OLD, OLD, NEW]));
            assert!(
                row().await.1 > before.1,
                "the version grows while the revision stays"
            );

            publisher.pin(&*host, &pin(None)).await.unwrap();
            assert_eq!(astra().await, json!([revision + 2, null, NEW, NEW]));
            assert_eq!(delivered().await, Some(revision + 2));
        })
        .await;
}

#[tokio::test]
async fn a_failed_destroy_keeps_the_pins_and_what_conn_has() {
    let disk = Disk::new().await;
    disk.hub(None)
        .scope(async || {
            configured().await;
            take(Some(&pinned())).await;
            AiRouter.reconcile_runtime().await.unwrap();
            let mut catalogs = collector().await.publisher().catalogs();
            assert_eq!(delivered().await, Some(9));
            catalogs.mark_unchanged();
            let before = row().await;
            db::sql(
                "CREATE TRIGGER stopped BEFORE DELETE ON ai_router_setups
                 BEGIN SELECT RAISE(ABORT, 'stopped'); END",
            )
            .unwrap()
            .statement()
            .await
            .unwrap();
            assert_eq!(destroy().await.unwrap_err().status, 500);
            assert_eq!(setups().await, 1);
            assert_eq!(row().await, before);

            // The other way round: the setup's deletion is undone when the snapshot cannot be cleared.
            for statement in [
                "DROP TRIGGER stopped",
                "CREATE TRIGGER stopped BEFORE UPDATE ON ai_router_snapshots
                 BEGIN SELECT RAISE(ABORT, 'stopped'); END",
            ] {
                db::sql(statement).unwrap().statement().await.unwrap();
            }
            assert_eq!(destroy().await.unwrap_err().status, 503);
            assert_eq!(setups().await, 1);
            assert_eq!(row().await, before);
            assert_eq!(astra().await, json!([9, OLD, OLD, NEW]));
            assert!(!catalogs.has_changed().unwrap(), "Conn never heard of it");
            assert_eq!(delivered().await, Some(9));
        })
        .await;
}

#[tokio::test]
async fn a_destroy_forgets_the_pins_and_the_next_setup_has_a_newer_catalog() {
    let disk = Disk::new().await;
    disk.hub(None)
        .scope(async || {
            configured().await;
            take(Some(&pinned())).await;
            AiRouter.reconcile_runtime().await.unwrap();
            let (marker, version, ..) = row().await;
            destroy().await.unwrap();
            assert_eq!(delivered().await, None);
            assert_eq!(setups().await, 0);
            let (kept, after, floor, stored) = row().await;
            assert_eq!((kept, floor, stored), (marker, 9, false));
            assert!(after > version);

            // What NATS still holds does not come back.
            assert!(!take(Some(&pinned())).await);
            AiRouter.reconcile_runtime().await.unwrap();
            // This Hub reaches no broker, so a setup needs none.
            setup().await.unwrap();
            assert_eq!(astra().await, json!([0, null, null, null]));
            assert_eq!(delivered().await, None);
            let host = host().await;
            let collector = collector().await;
            // Even a router that offers nothing is another catalog than the one Conn kept.
            collector
                .publisher()
                .refresh(&*host, fetched(&[]))
                .await
                .unwrap();
            assert_eq!(delivered().await, Some(10));
            collector
                .publisher()
                .refresh(&*host, fetched(&[OLD, NEW]))
                .await
                .unwrap();
            assert_eq!(astra().await, json!([11, null, null, null]));
            assert_eq!(delivered().await, Some(11));
        })
        .await;
}

async fn bucket(live: &Live) -> jetstream::kv::Store {
    jetstream::new(live.hub.clone())
        .create_key_value(jetstream::kv::Config {
            bucket: BUCKET.into(),
            ..Default::default()
        })
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_takeover_imports_the_snapshot_once_and_never_brings_it_back() {
    let live = Live::boot().await;
    let bucket = bucket(&live).await;
    let held = pinned().to_string();
    bucket.put("snapshot", held.clone().into()).await.unwrap();
    let disk = Disk::new().await;

    // The switch is off and no router is set up.
    disk.hub(Some(live.hub.clone()))
        .scope(async || {
            AiRouter.reconcile_runtime().await.unwrap();
            until_taken_over().await;
            configured().await;
            assert_eq!(astra().await, json!([9, OLD, OLD, NEW]));
            bucket
                .put("snapshot", collected(&[NEW]).to_string().into())
                .await
                .unwrap();
            assert_eq!(
                astra().await,
                json!([9, OLD, OLD, NEW]),
                "NATS is not read again"
            );
            bucket.put("snapshot", held.clone().into()).await.unwrap();
        })
        .await;

    disk.hub(None)
        .scope(async || {
            AiRouter.reconcile_runtime().await.unwrap();
            assert_eq!(
                astra().await,
                json!([9, OLD, OLD, NEW]),
                "a restart needs no NATS"
            );
            assert_eq!(delivered().await, Some(9));
        })
        .await;

    disk.hub(Some(live.hub.clone()))
        .scope(async || {
            AiRouter.reconcile_runtime().await.unwrap();
            destroy().await.unwrap();
            setup().await.unwrap();
            AiRouter.reconcile_runtime().await.unwrap();
            assert_eq!(astra().await, json!([0, null, null, null]));
            assert_eq!(row().await.2, 9);
            let left = bucket.get("snapshot").await.unwrap().unwrap();
            assert_eq!(
                left,
                held.as_bytes(),
                "the bucket stays for an earlier release"
            );
        })
        .await;
}

#[tokio::test]
#[ignore = "requires ORBIT_TEST_NATS_SERVER"]
async fn live_nats_takeover_ends_empty_only_when_the_broker_has_no_snapshot() {
    let live = Live::boot().await;
    for with_bucket in [false, true] {
        let disk = Disk::new().await;
        if with_bucket {
            // A bucket without the key, and then one whose key was deleted.
            let bucket = bucket(&live).await;
            bucket.put("snapshot", "{}".into()).await.unwrap();
            bucket.delete("snapshot").await.unwrap();
        }
        disk.hub(Some(live.hub.clone()))
            .scope(async || {
                configured().await;
                // On demand, without the background.
                assert_eq!(astra().await, json!([0, null, null, null]));
                let (_, version, floor, stored) = row().await;
                assert_eq!((version, floor, stored), (1, 0, false));
            })
            .await;
    }

    // One that is there and unreadable ends nothing.
    let bucket = bucket(&live).await;
    bucket.put("snapshot", PRIVATE.into()).await.unwrap();
    let disk = Disk::new().await;
    disk.hub(Some(live.hub.clone()))
        .scope(async || {
            configured().await;
            everything_waits_for_the_takeover().await;
            // Once it is readable again, the next request takes it over.
            bucket
                .put("snapshot", pinned().to_string().into())
                .await
                .unwrap();
            assert_eq!(astra().await, json!([9, OLD, OLD, NEW]));
        })
        .await;
}
