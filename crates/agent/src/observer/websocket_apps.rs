//! Materializes the Gateway's live websocket registry for the Reverb container.

use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::Path,
    sync::Arc,
};

use anyhow::{Context as _, ensure};
use async_nats::{Client, Event, Message};
use futures::StreamExt as _;
use orbit_proto::{seal::SealKey, subject, websocket_apps as wire};
use serde::Serialize;
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::{Config, credentials, executor::roles::websocket};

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
        let next = dir.join("apps.json.tmp");
        let body = Zeroizing::new(serde_json::to_vec(&snapshot)?);
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&next)
            .or_else(|err| {
                if err.kind() != std::io::ErrorKind::AlreadyExists {
                    return Err(err);
                }
                // A restart may leave the temporary file from an interrupted write.
                fs::remove_file(&next)?;
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&next)
            })?;
        file.write_all(&body)?;
        fs::rename(next, dir.join("apps.json"))?;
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
            let app: wire::App = serde_json::from_slice(&plaintext)?;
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

async fn snapshot(client: &Client, topic: &str, seal: &SealKey) -> anyhow::Result<Registry> {
    let mut registry = Registry::default();
    let mut request = wire::PageRequest::default();
    loop {
        let reply = client
            .request(topic.to_owned(), serde_json::to_vec(&request)?.into())
            .await?;
        let plaintext = Zeroizing::new(seal.open_sealed(std::str::from_utf8(&reply.payload)?)?);
        let page: wire::Page = serde_json::from_slice(&plaintext)?;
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

async fn watch_registry(config: &Config, seal: &SealKey) -> anyhow::Result<()> {
    let (connected, reconnect) = watch::channel(0_u64);
    // This connection is opened at role activation, so its auth callout sees the new role.
    let client =
        async_nats::ConnectOptions::with_nkey(credentials::nats_seed(&config.nats_credentials)?)
            .custom_inbox_prefix(subject::inbox(&config.node))
            .name(format!("orbit-agent {} websocket apps", config.node))
            .retry_on_initial_connect()
            .event_callback(move |event| {
                let connected = connected.clone();
                async move {
                    if matches!(event, Event::Connected) {
                        connected.send_modify(|generation| *generation += 1);
                    }
                }
            })
            .connect(&config.nats_url)
            .await?;
    let dir = websocket::apps_dir(&config.roles);
    watch_connection(
        &client,
        &config.subject_prefix,
        &config.node,
        seal,
        Path::new(&dir),
        reconnect,
    )
    .await
}

async fn watch_connection(
    client: &Client,
    subject_prefix: &str,
    node: &str,
    seal: &SealKey,
    dir: &Path,
    mut reconnect: watch::Receiver<u64>,
) -> anyhow::Result<()> {
    reconnect.wait_for(|generation| *generation > 0).await?;
    let topic = wire::snapshot_subject(subject_prefix, node);
    let prefix = wire::subject(subject_prefix, "");
    let mut changes = client.subscribe(format!("{prefix}>")).await?;
    // Subscribe before requesting the snapshot, then discard revisions already included in it.
    client.flush().await?;
    reconnect.borrow_and_update();
    let mut registry = snapshot(client, &topic, seal).await?;
    registry.write(dir)?;
    loop {
        tokio::select! {
            biased;
            res = reconnect.changed() => {
                res?;
                registry = snapshot(client, &topic, seal).await?;
                registry.write(dir)?;
            }
            msg = changes.next() => {
                let Some(msg) = msg else { anyhow::bail!("websocket KV subscription ended") };
                let Some(key) = msg.subject.strip_prefix(&prefix) else { continue };
                match registry.update(node, seal, key, &msg)? {
                    Update::Ignore => {}
                    Update::Write => registry.write(dir)?,
                    Update::Snapshot => {
                        registry = snapshot(client, &topic, seal).await?;
                        registry.write(dir)?;
                    }
                }
            }
        }
    }
}

pub(crate) async fn run(
    config: Config,
    seal: Arc<SealKey>,
    mut enabled: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    loop {
        enabled.wait_for(|enabled| *enabled).await?;
        // Cancel pending connection and snapshot requests as soon as the role goes away.
        tokio::select! {
            _ = enabled.wait_for(|enabled| !*enabled) => {}
            res = watch_registry(&config, &seal) => {
                if let Err(err) = res {
                    tracing::warn!(%err, "write Reverb registry");
                    // On an I/O failure, let systemd restart the watcher with a fresh snapshot.
                    return Err(err);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read as _, time::Duration};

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

    #[tokio::test]
    async fn nats_reconnect_fetches_a_new_snapshot_without_a_live_update() {
        let Ok(binary) = std::env::var("ORBIT_TEST_NATS_SERVER") else {
            return;
        };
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
        let gateway = async_nats::connect(&url).await.unwrap();
        let mut requests = gateway
            .subscribe(wire::snapshot_subject("orbit", "ws"))
            .await
            .unwrap();
        gateway.flush().await.unwrap();
        let seal = SealKey::generate();
        let public = seal.public();
        let revision = Arc::new(std::sync::atomic::AtomicI64::new(1));
        let current = Arc::clone(&revision);
        let answers = tokio::spawn(async move {
            while let Some(request) = requests.next().await {
                let revision = current.load(std::sync::atomic::Ordering::SeqCst);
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
                gateway
                    .publish(request.reply.unwrap(), sealed.into())
                    .await
                    .unwrap();
                gateway.flush().await.unwrap();
            }
        });
        let (connected, reconnect) = watch::channel(0_u64);
        let client = async_nats::ConnectOptions::new()
            .retry_on_initial_connect()
            .event_callback(move |event| {
                let connected = connected.clone();
                async move {
                    if matches!(event, Event::Connected) {
                        connected.send_modify(|g| *g += 1);
                    }
                }
            })
            .connect(&url)
            .await
            .unwrap();
        let wait_write = |revision| {
            let file = path.path().join("apps.json");
            async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let Ok(bytes) = fs::read(&file)
                            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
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
        let dir = path.path().to_owned();
        let watcher = tokio::spawn(async move {
            watch_connection(&test_client, "orbit", "ws", &seal, &dir, reconnect).await
        });
        assert_eq!(wait_write(1).await["apps"][0]["key"], "first");
        revision.store(2, std::sync::atomic::Ordering::SeqCst);
        client.force_reconnect().await.unwrap();
        assert_eq!(wait_write(2).await["apps"][0]["key"], "reconnected");
        watcher.abort();
        answers.abort();
        server.kill().await.unwrap();
    }
}
