//! Materializes the Hub's live websocket registry for the Reverb container.

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use anyhow::{Context as _, ensure};
use async_nats::{Client, Event, Message};
use futures::StreamExt as _;
use orbit_agent::{Notice, Uplink};
use orbit_ai_forwarder::ANSWER;
use orbit_proto::{ask, seal::SealKey, subject, websocket_apps as wire};
use serde::Serialize;
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::executor::{hub_switch::Broker, roles::websocket};
use crate::{Config, credentials};

#[derive(Default)]
struct Registry {
    epoch: String,
    revision: i64,
    apps: BTreeMap<String, wire::App>,
}

#[derive(Serialize)]
struct ReverbApp<'a> {
    #[serde(flatten)]
    app: &'a wire::App,
    allowed_origins: [&'static str; 1],
    ping_interval: u16,
    activity_timeout: u16,
    max_message_size: u16,
    max_connections: Option<u16>,
    accept_client_events_from: &'static str,
    rate_limiting: Option<()>,
    options: BTreeMap<(), ()>,
}

impl Registry {
    fn withdraw(dir: &Path) -> anyhow::Result<()> {
        // Reverb retains its provider when the file is absent or invalid. Publish a valid
        // empty registry to revoke all app credentials. Only a stopping or starting agent and
        // the websocket role's removal do this: a lost connection keeps the last registry.
        Self {
            epoch: "disconnected".into(),
            revision: 1,
            apps: BTreeMap::new(),
        }
        .write(dir)
    }

    fn write_if_enabled(&self, dir: &Path, enabled: &watch::Receiver<bool>) -> anyhow::Result<()> {
        // Keep the read guard until the rename. Disabling the watch then waits for any write
        // in progress, and no new write can start while the executor removes the directory.
        let enabled = enabled.borrow();
        if *enabled {
            self.write(dir).context("write apps.json")?;
        }
        Ok(())
    }

    fn write(&self, dir: &Path) -> anyhow::Result<()> {
        #[derive(Serialize)]
        struct Snapshot<'a> {
            schema_version: u8,
            epoch: &'a str,
            revision: i64,
            apps: Vec<ReverbApp<'a>>,
        }

        let snapshot = Snapshot {
            schema_version: 1,
            epoch: &self.epoch,
            revision: self.revision,
            apps: self
                .apps
                .values()
                .map(|app| ReverbApp {
                    app,
                    allowed_origins: ["*"],
                    ping_interval: 60,
                    activity_timeout: 30,
                    max_message_size: 10_000,
                    max_connections: None,
                    accept_client_events_from: "members",
                    rate_limiting: None,
                    options: BTreeMap::new(),
                })
                .collect(),
        };
        let body = Zeroizing::new(serde_json::to_vec(&snapshot)?);
        orbit_atomic_file::Publish::new(0o600).write(&dir.join("apps.json"), &body)?;
        Ok(())
    }

    fn update(
        &mut self,
        node: &str,
        seal: &SealKey,
        key: &str,
        msg: &Message,
    ) -> anyhow::Result<Update> {
        if key == wire::REFRESH {
            return Ok(Update::Snapshot);
        }
        let Some(headers) = &msg.headers else {
            // A reconcile may purge stale keys before publishing its refresh marker.
            return Ok(Update::Ignore);
        };
        let Some(epoch) = headers.get(wire::EPOCH).map(|value| value.as_str()) else {
            return Ok(Update::Ignore);
        };
        let revision: i64 = headers
            .get(wire::REVISION)
            .context("registry update has no revision")?
            .as_str()
            .parse()?;
        if self.epoch == epoch && revision <= self.revision {
            return Ok(Update::Ignore);
        }
        if self.epoch != epoch || revision != self.revision + 1 {
            return Ok(Update::Snapshot);
        }
        if headers
            .get("KV-Operation")
            .is_some_and(|op| matches!(op.as_str(), "DEL" | "PURGE"))
        {
            self.apps.remove(key);
        } else {
            let entries: wire::SealedApps = serde_json::from_slice(&msg.payload)?;
            let Some(sealed) = entries.get(node) else {
                return Ok(Update::Snapshot);
            };
            let plaintext = Zeroizing::new(seal.open_sealed(sealed)?);
            let app: wire::App = serde_json::from_slice(&plaintext)
                .map_err(|_| anyhow::anyhow!("invalid sealed registry app"))?;
            ensure!(app.app_id == key, "registry entry names another app");
            self.apps.insert(app.app_id.clone(), app);
        }
        self.revision = revision;
        Ok(Update::Write)
    }
}

enum Update {
    Ignore,
    Write,
    Snapshot,
}

async fn snapshot(uplink: &Uplink, seal: &SealKey) -> anyhow::Result<Registry> {
    let mut registry = Registry::default();
    let mut request = wire::PageRequest::default();
    loop {
        let page = serde_json::to_vec(&request)?;
        let reply = uplink.ask(ask::WEBSOCKET_APPS, page, ANSWER).await?;
        let plaintext = Zeroizing::new(seal.open_sealed(std::str::from_utf8(&reply)?)?);
        let page: wire::Page = serde_json::from_slice(&plaintext)
            .map_err(|_| anyhow::anyhow!("invalid sealed registry snapshot"))?;
        if request.after.is_some()
            && (registry.epoch != page.epoch || registry.revision != page.revision)
        {
            // Start over if a mutation interleaved two pages.
            registry = Registry::default();
            request.after = None;
            continue;
        }
        registry.epoch = page.epoch;
        registry.revision = page.revision;
        registry
            .apps
            .extend(page.apps.into_iter().map(|app| (app.app_id.clone(), app)));
        let Some(next) = page.next else {
            return Ok(registry);
        };
        request.after = Some(next);
    }
}

fn track_connection(connection: &watch::Sender<(u64, bool)>, event: Event) {
    connection.send_if_modified(|(generation, connected)| {
        match event {
            Event::Connected => *connected = true,
            Event::Disconnected | Event::Closed => *connected = false,
            // A dropped update can be the last one in a burst, so no later revision
            // gap would trigger a resnapshot.
            Event::SlowConsumer(_) if *connected => {}
            _ => return false,
        }
        *generation += 1;
        true
    });
}

async fn watch_registry(
    (config, broker): (&Config, &Broker),
    (uplink, connected): (&Uplink, &watch::Receiver<(u64, bool)>),
    seal: &SealKey,
    dir: &Path,
    enabled: watch::Receiver<bool>,
    ready: &watch::Sender<bool>,
) -> anyhow::Result<()> {
    if uplink.is_bus() {
        // The Hub looks up the node's roles at each question, so the agent's one connection does for this too.
        let connected = connected.clone();
        return watch_notices(uplink, seal, dir, connected, (&enabled, ready)).await;
    }
    let (connection, reconnect) = watch::channel((0_u64, false));
    // This connection is opened at role activation, so its auth callout sees the new role.
    let client =
        async_nats::ConnectOptions::with_nkey(credentials::nats_seed(&config.nats_credentials)?)
            .custom_inbox_prefix(subject::inbox(&config.node))
            .name(orbit_proto::identity::side_client(
                &config.node,
                orbit_proto::identity::WEBSOCKET_APPS,
            ))
            .ping_interval(Duration::from_secs(5))
            .retry_on_initial_connect()
            .event_callback(move |event| {
                let connection = connection.clone();
                async move {
                    track_connection(&connection, event);
                }
            })
            .connect(broker.url())
            .await?;
    let watched = watch_connection(
        &client,
        &config.subject_prefix,
        &config.node,
        seal,
        dir,
        reconnect,
        (&enabled, ready),
    );
    tokio::select! {
        watched = watched => watched,
        // The next watch goes over the bus, and this connection ends with this one.
        () = uplink.left_nats() => Ok(()),
    }
}

async fn watch_connection(
    client: &Client,
    subject_prefix: &str,
    node: &str,
    seal: &SealKey,
    dir: &Path,
    reconnect: watch::Receiver<(u64, bool)>,
    (enabled, ready): (&watch::Receiver<bool>, &watch::Sender<bool>),
) -> anyhow::Result<()> {
    let uplink = &Uplink::over_nats(client.clone(), subject_prefix, node);
    let prefix = &wire::subject(subject_prefix, "");
    each_connection(reconnect, ready, |connection| async move {
        // Subscribe first so changes after the snapshot remain queued.
        let mut changes = client.subscribe(format!("{prefix}>")).await?;
        client.flush().await?;
        let mut registry = snapshot(uplink, seal).await?;
        if !connection.has_changed()? {
            registry.write_if_enabled(dir, enabled)?;
            ready.send_replace(true);
        }
        loop {
            let Some(msg) = changes.next().await else {
                anyhow::bail!("websocket KV subscription ended")
            };
            let Some(key) = msg.subject.strip_prefix(prefix.as_str()) else {
                continue;
            };
            match registry.update(node, seal, key, &msg)? {
                Update::Ignore => {}
                Update::Write => registry.write_if_enabled(dir, enabled)?,
                Update::Snapshot => {
                    registry = snapshot(uplink, seal).await?;
                    registry.write_if_enabled(dir, enabled)?;
                }
            }
        }
    })
    .await
}

/// Follows the registry where the Hub says only that it changed: each time all of it is read again.
async fn watch_notices(
    uplink: &Uplink,
    seal: &SealKey,
    dir: &Path,
    connected: watch::Receiver<(u64, bool)>,
    (enabled, ready): (&watch::Receiver<bool>, &watch::Sender<bool>),
) -> anyhow::Result<()> {
    each_connection(connected, ready, |connection| async move {
        // First, so that a change after the snapshot is told.
        let mut changes = uplink
            .changes(Notice::WebsocketApps, |prefix, _| {
                wire::subject(prefix, wire::REFRESH)
            })
            .await?;
        loop {
            let registry = snapshot(uplink, seal).await?;
            if !connection.has_changed()? {
                registry.write_if_enabled(dir, enabled)?;
                ready.send_replace(true);
            }
            changes.next().await?;
        }
    })
    .await
}

/// Runs `session` once per connection, and again after every connection change. A session
/// gets the connection state it started under, so it can tell a snapshot taken across a change.
///
/// A lost connection, a dropped update and a failed session leave `apps.json` as the last session
/// wrote it. Reverb then keeps serving the apps it knows until the next snapshot replaces them, so
/// a blip disconnects no app. `ready` is false until that snapshot is written.
async fn each_connection<F>(
    mut reconnect: watch::Receiver<(u64, bool)>,
    ready: &watch::Sender<bool>,
    mut session: impl FnMut(watch::Receiver<(u64, bool)>) -> F,
) -> anyhow::Result<()>
where
    F: Future<Output = anyhow::Result<()>>,
{
    loop {
        let _ = reconnect.wait_for(|(_, connected)| *connected).await?;
        // Reconnecting starts a fresh snapshot even when both transitions were coalesced.
        let mut changed = reconnect.clone();
        tokio::select! {
            biased;
            res = changed.changed() => { res?; }
            res = session(reconnect.clone()) => { return res; }
        }
        ready.send_replace(false);
    }
}

/// Revokes every app credential Reverb holds. For an agent that starts or stops, never for a lost
/// connection.
pub(crate) fn withdraw(settings: &crate::executor::roles::Settings) -> anyhow::Result<()> {
    let dir = websocket::apps_dir(settings);
    let dir = Path::new(&dir);
    if dir.is_dir() {
        Registry::withdraw(dir)?;
    }
    Ok(())
}

/// Keeps the Reverb registry current whenever this node serves the websocket role. `connected` is the connection of `uplink`.
/// Over NATS it opens one of its own, to what `broker` has in effect then.
pub(crate) async fn run(
    config: Config,
    broker: Broker,
    uplink: Uplink,
    connected: watch::Receiver<(u64, bool)>,
    seal: Arc<SealKey>,
    enabled: watch::Receiver<bool>,
    ready: watch::Sender<bool>,
) {
    let dir = websocket::apps_dir(&config.roles);
    run_enabled(enabled, |enabled| {
        let (config, dir) = ((&config, &broker), Path::new(&dir));
        let link = (&uplink, &connected);
        let seal = &seal;
        let ready = &ready;
        async move {
            // Canceling the observer (role removal) also clears readiness. A failed watch keeps
            // the registry it wrote: the retry's snapshot replaces it.
            let _reset = ResetReady(ready);
            watch_registry(config, link, seal, dir, enabled, ready).await
        }
    })
    .await;
}

struct ResetReady<'a>(&'a watch::Sender<bool>);

impl Drop for ResetReady<'_> {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

async fn run_enabled<F>(
    mut enabled: watch::Receiver<bool>,
    mut observe: impl FnMut(watch::Receiver<bool>) -> F,
) where
    F: Future<Output = anyhow::Result<()>>,
{
    const RETRY_DELAY: Duration = Duration::from_secs(1);

    while enabled.wait_for(|enabled| *enabled).await.is_ok() {
        let observing = enabled.clone();
        let role_changed = enabled.changed();
        tokio::select! {
            biased;
            result = role_changed => {
                if result.is_err() {
                    break;
                }
            }
            () = async {
                loop {
                    if let Err(err) = observe(observing.clone()).await {
                        tracing::warn!(%err, "refresh Reverb registry");
                    }
                    // A fresh subscription and snapshot repair a failed apply or request.
                    tokio::time::sleep(RETRY_DELAY).await;
                }
            } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Read as _, time::Duration};

    fn app(key: &str) -> wire::App {
        wire::App {
            app_id: "chat".into(),
            key: key.into(),
            secret: "example".into(),
            credential_generation: 1,
        }
    }

    fn header(revision: i64) -> async_nats::HeaderMap {
        let mut headers = async_nats::HeaderMap::new();
        headers.insert(wire::EPOCH, "test-epoch");
        headers.insert(wire::REVISION, revision.to_string().as_str());
        headers
    }

    #[test]
    fn kv_updates_replace_the_apps_file_without_mutating_the_open_inode() {
        let path = tempfile::tempdir().unwrap();
        let mut registry = Registry {
            epoch: "test-epoch".into(),
            revision: 1,
            apps: BTreeMap::new(),
        };
        registry.write(path.path()).unwrap();
        let apps = path.path().join("apps.json");
        let mut old = fs::File::open(&apps).unwrap();
        let seal = SealKey::generate();
        let value =
            orbit_proto::seal::seal(&seal.public(), &serde_json::to_vec(&app("new")).unwrap())
                .unwrap();
        let mut msg = Message {
            subject: wire::subject("orbit", "chat").into(),
            reply: None,
            payload: serde_json::to_vec(&BTreeMap::from([("ws", value)]))
                .unwrap()
                .into(),
            headers: Some(header(2)),
            status: None,
            description: None,
            length: 0,
        };
        assert!(matches!(
            registry.update("ws", &seal, "chat", &msg).unwrap(),
            Update::Write
        ));
        registry.write(path.path()).unwrap();
        let mut old_bytes = Vec::new();
        old.read_to_end(&mut old_bytes).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&old_bytes).unwrap()["revision"],
            1
        );
        let fresh: serde_json::Value = serde_json::from_slice(&fs::read(&apps).unwrap()).unwrap();
        assert_eq!(fresh["revision"], 2);
        assert_eq!(fresh["apps"][0]["key"], "new");
        let mut deleted = header(3);
        deleted.insert("KV-Operation", "PURGE");
        msg.headers = Some(deleted);
        assert!(matches!(
            registry.update("ws", &seal, "chat", &msg).unwrap(),
            Update::Write
        ));
        registry.write(path.path()).unwrap();
        let fresh: serde_json::Value = serde_json::from_slice(&fs::read(&apps).unwrap()).unwrap();
        assert_eq!(fresh["apps"], serde_json::json!([]));
        assert!(!path.path().join("apps.json.tmp").exists());
    }

    /// A disconnect, a dropped update and a failed watch each end the session. None of them
    /// empties `apps.json`: the registry of the last session stays until the next one replaces it.
    #[tokio::test]
    async fn a_connection_blip_keeps_the_last_registry_until_the_next_snapshot() {
        let path = tempfile::tempdir().unwrap();
        let apps = path.path().join("apps.json");
        let served = || {
            let file: serde_json::Value =
                serde_json::from_slice(&fs::read(&apps).unwrap()).unwrap();
            let text = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
            (text(&file["epoch"]), text(&file["apps"][0]["key"]))
        };
        let of_session = |session: i64| ("test-epoch".to_owned(), format!("session-{session}"));
        let (connection, reconnect) = watch::channel((0_u64, false));
        let (ready, mut readiness) = watch::channel(false);
        let (written, mut sessions) = tokio::sync::mpsc::unbounded_channel();
        let dir = path.path();
        let mut session = 0;
        let watcher = each_connection(reconnect, &ready, |_| {
            session += 1;
            let (session, written, ready) = (session, written.clone(), &ready);
            async move {
                // The fourth session stands for a watch that fails before its snapshot.
                anyhow::ensure!(session < 4, "snapshot failed");
                Registry {
                    epoch: "test-epoch".into(),
                    revision: session,
                    apps: BTreeMap::from([("chat".into(), app(&format!("session-{session}")))]),
                }
                .write(dir)?;
                ready.send_replace(true);
                written.send(session)?;
                std::future::pending().await
            }
        });
        let events = async {
            track_connection(&connection, Event::Connected);
            assert_eq!(sessions.recv().await, Some(1));
            assert_eq!(served(), of_session(1));

            // The blip ends the session. No session runs while the node is disconnected.
            track_connection(&connection, Event::Disconnected);
            readiness.wait_for(|ready| !*ready).await.unwrap();
            assert_eq!(served(), of_session(1));
            track_connection(&connection, Event::Connected);
            assert_eq!(sessions.recv().await, Some(2));
            assert_eq!(served(), of_session(2));

            // A dropped update starts a new session too, and keeps the registry meanwhile.
            track_connection(&connection, Event::SlowConsumer(0));
            assert_eq!(sessions.recv().await, Some(3));
            assert_eq!(served(), of_session(3));

            track_connection(&connection, Event::Disconnected);
            track_connection(&connection, Event::Connected);
            std::future::pending::<()>().await;
        };
        let failed = tokio::select! {
            biased;
            res = watcher => res.unwrap_err(),
            () = events => unreachable!(),
        };
        assert_eq!(failed.to_string(), "snapshot failed");
        assert_eq!(served(), of_session(3));
    }

    /// On the message bus the agent's one connection does for the registry too: nothing dials the broker. The apps are read
    /// again after a notice, after a refusal, and after a connection whose notices were missed. Until then Reverb keeps the
    /// ones it has. Neither an app's secret nor the sealed page gets into the log.
    #[tokio::test]
    async fn websocket_apps_over_the_bus_follow_notices_and_reconnects_without_a_nats_dial() {
        use crate::test_bus::{Line, eventually, logs};
        use orbit_bus_proto::Refusal;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (log, _logging) = logs();
        let broker = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        broker.set_nonblocking(true).unwrap();
        let url = format!("nats://{}", broker.local_addr().unwrap());
        let config = Config::from_env_with(move |name| match name {
            "ORBIT_NODE" => Some("ws".into()),
            "ORBIT_NATS_URL" => Some(url.clone()),
            "ORBIT_NATS_CREDENTIALS" => Some("/nowhere/nats.nkey".into()),
            _ => None,
        })
        .unwrap();
        let mut line = Line::start().await;
        let seal = SealKey::generate();
        let public = seal.public();
        // The registry's revision and the keys of its apps; none while the Hub refuses.
        let registry = Arc::new(Mutex::new(Some((1, vec!["one", "two", "three"]))));
        let (held, asks) = (Arc::clone(&registry), Arc::new(AtomicUsize::new(0)));
        let asked = Arc::clone(&asks);
        let page = move |request: &[u8]| {
            asked.fetch_add(1, Ordering::SeqCst);
            let held = held.lock().unwrap();
            let (revision, keys) = held
                .as_ref()
                .ok_or_else(|| Refusal::new("hub.not_ready", "synthetic"))?;
            // Two apps on a page.
            let request: wire::PageRequest = serde_json::from_slice(request).unwrap();
            let from = request.after.map_or(0, |after| after.parse().unwrap());
            let apps = keys.iter().enumerate().skip(from).take(2);
            let page = wire::Page {
                epoch: "test-epoch".into(),
                revision: *revision,
                apps: apps
                    .map(|(at, key)| wire::App {
                        app_id: format!("app-{at}"),
                        secret: "synthetic-hunter2".into(),
                        ..app(key)
                    })
                    .collect(),
                next: (from + 2 < keys.len()).then(|| (from + 2).to_string()),
            };
            let page = serde_json::to_vec(&page).unwrap();
            Ok(orbit_proto::seal::seal(&public, &page).unwrap().into())
        };
        line.answer(ask::WEBSOCKET_APPS, page).await;

        let dir = tempfile::tempdir().unwrap();
        let apps = dir.path().join("apps.json");
        let served = || -> Option<(i64, Vec<String>)> {
            let file: serde_json::Value = serde_json::from_slice(&fs::read(&apps).ok()?).ok()?;
            let keys = file["apps"].as_array()?.iter();
            let keys = keys.map(|app| app["key"].as_str().unwrap().to_owned());
            Some((file["revision"].as_i64()?, keys.collect()))
        };
        let serves = |revision: i64, keys: &[&str]| {
            served() == Some((revision, keys.iter().map(|key| (*key).to_owned()).collect()))
        };
        let (_enabled, enable) = watch::channel(true);
        let (ready, readiness) = watch::channel(false);
        let (uplink, connected) = (line.uplink(), line.connection());
        let folder = dir.path().to_owned();
        let active = Broker::new(&config.nats_url);
        let watcher = tokio::spawn(async move {
            run_enabled(enable, |enabled| {
                let (config, folder, seal, ready) = ((&config, &active), &folder, &seal, &ready);
                let link = (&uplink, &connected);
                async move {
                    let _reset = ResetReady(ready);
                    watch_registry(config, link, seal, folder, enabled, ready).await
                }
            })
            .await;
        });
        eventually("the first snapshot", || serves(1, &["one", "two", "three"])).await;
        eventually("it is ready", || *readiness.borrow()).await;

        *registry.lock().unwrap() = Some((2, vec!["four"]));
        line.notify(Notice::WebsocketApps).await;
        eventually("the notice's snapshot", || serves(2, &["four"])).await;

        // The Hub does not answer for a while, and says nothing when it does again.
        *registry.lock().unwrap() = None;
        let before = asks.load(Ordering::SeqCst);
        line.notify(Notice::WebsocketApps).await;
        eventually("it asks again", || asks.load(Ordering::SeqCst) > before + 1).await;
        assert!(serves(2, &["four"]) && !*readiness.borrow());
        *registry.lock().unwrap() = Some((3, vec!["five"]));
        eventually("the snapshot after a refusal", || serves(3, &["five"])).await;

        line.cut().await;
        *registry.lock().unwrap() = Some((4, vec![]));
        eventually("it is not ready", || !*readiness.borrow()).await;
        assert!(serves(3, &["five"]), "a blip disconnects no app");
        line.mend().await;
        eventually("the missed snapshot", || serves(4, &[])).await;
        eventually("it is ready again", || *readiness.borrow()).await;

        watcher.abort();
        assert!(
            broker.accept().is_err(),
            "something dialed the broker for the registry"
        );
        let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
        assert!(logged.contains("refresh Reverb registry"), "{logged}");
        assert!(!logged.contains("hunter2") && !logged.contains("four"));
    }

    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_failed_snapshot_recovers_and_reconnect_fetches_a_fresh_snapshot() {
        let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
            .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
        let path = tempfile::tempdir().unwrap();
        let ports = path.path().join("ports");
        fs::create_dir(&ports).unwrap();
        let mut server = tokio::process::Command::new(binary)
            .args(["-a", "127.0.0.1", "-p", "-1", "--ports_file_dir"])
            .arg(&ports)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let url = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                for file in fs::read_dir(&ports).unwrap().flatten() {
                    if let Ok(bytes) = fs::read(file.path())
                        && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
                        && let Some(url) = value["nats"][0].as_str()
                    {
                        return url.to_owned();
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let hub = async_nats::connect(&url).await.unwrap();
        let mut requests = hub
            .subscribe(wire::snapshot_subject("orbit", "ws"))
            .await
            .unwrap();
        hub.flush().await.unwrap();
        let seal = SealKey::generate();
        let public = seal.public();
        let dir = path.path().join("registry");
        let setup_dir = dir.clone();
        let revision = Arc::new(std::sync::atomic::AtomicI64::new(1));
        let current = Arc::clone(&revision);
        let release_replay = Arc::new(tokio::sync::Notify::new());
        let release = Arc::clone(&release_replay);
        let answers = tokio::spawn(async move {
            // The first request receives an unreadable reply. The observer must stay alive
            // and take another snapshot even when no KV update or reconnect follows.
            let failed = requests.next().await.unwrap();
            hub.publish(failed.reply.unwrap(), Default::default())
                .await
                .unwrap();
            hub.flush().await.unwrap();
            let mut first_valid_reply = true;
            while let Some(request) = requests.next().await {
                // Leave the directory absent for the first valid reply to exercise the I/O retry.
                if first_valid_reply {
                    first_valid_reply = false;
                } else {
                    fs::create_dir_all(&setup_dir).unwrap();
                }
                let revision = current.load(std::sync::atomic::Ordering::SeqCst);
                if revision == 2 {
                    release.notified().await;
                }
                let page = wire::Page {
                    epoch: "test-epoch".into(),
                    revision,
                    next: None,
                    apps: vec![app(if revision == 1 {
                        "first"
                    } else {
                        "reconnected"
                    })],
                };
                let sealed =
                    orbit_proto::seal::seal(&public, &serde_json::to_vec(&page).unwrap()).unwrap();
                hub.publish(request.reply.unwrap(), sealed.into())
                    .await
                    .unwrap();
                hub.flush().await.unwrap();
            }
        });
        let (connection, reconnect) = watch::channel((0_u64, false));
        let client = async_nats::ConnectOptions::new()
            .retry_on_initial_connect()
            .event_callback(move |event| {
                let connection = connection.clone();
                async move {
                    track_connection(&connection, event);
                }
            })
            .connect(&url)
            .await
            .unwrap();
        let apps = dir.join("apps.json");
        let wait_write = |epoch: &'static str, revision| {
            let file = apps.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let Ok(bytes) = fs::read(&file)
                            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
                            && value["epoch"] == epoch
                            && value["revision"].as_i64() == Some(revision)
                        {
                            return value;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap()
            }
        };
        let test_client = client.clone();
        let (_enabled, enable) = watch::channel(true);
        let (ready, mut readiness) = watch::channel(false);
        let watcher = tokio::spawn(async move {
            run_enabled(enable, |enabled| {
                let (client, seal, dir) = (&test_client, &seal, &dir);
                let reconnect = reconnect.clone();
                let ready = &ready;
                async move {
                    watch_connection(
                        client,
                        "orbit",
                        "ws",
                        seal,
                        dir,
                        reconnect,
                        (&enabled, ready),
                    )
                    .await
                }
            })
            .await;
        });
        tokio::time::timeout(Duration::from_secs(5), readiness.wait_for(|ready| *ready))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(wait_write("test-epoch", 1).await["apps"][0]["key"], "first");
        revision.store(2, std::sync::atomic::Ordering::SeqCst);
        client.force_reconnect().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), readiness.wait_for(|ready| !*ready))
            .await
            .unwrap()
            .unwrap();
        // The reconnect's snapshot is held back: Reverb still has the apps from before the blip.
        assert_eq!(wait_write("test-epoch", 1).await["apps"][0]["key"], "first");
        release_replay.notify_one();
        tokio::time::timeout(Duration::from_secs(5), readiness.wait_for(|ready| *ready))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            wait_write("test-epoch", 2).await["apps"][0]["key"],
            "reconnected"
        );
        assert!(!watcher.is_finished());
        watcher.abort();
        answers.abort();
        server.kill().await.unwrap();
    }
}
