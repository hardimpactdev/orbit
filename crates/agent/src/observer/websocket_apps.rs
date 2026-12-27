//! Materializes the Hub's live websocket registry for the Reverb container.

use std::{collections::BTreeMap, path::Path};

use anyhow::Context as _;
use orbit_agent::bus::Bus;
use orbit_bus_proto::fleet::Notice;
use orbit_proto::{ask, websocket_apps as wire};
use serde::Serialize;
use tokio::sync::watch;
use zeroize::Zeroizing;

use crate::executor::roles::{Settings, websocket};

/// Reverb takes any registry of another epoch, and a higher revision of the same one.
const HUB: &str = "hub";
const WITHDRAWN: &str = "disconnected";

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

fn write(dir: &Path, epoch: &str, registry: &wire::Registry) -> anyhow::Result<()> {
    #[derive(Serialize)]
    struct Snapshot<'a> {
        schema_version: u8,
        epoch: &'a str,
        revision: i64,
        apps: Vec<ReverbApp<'a>>,
    }

    let snapshot = Snapshot {
        schema_version: 1,
        epoch,
        revision: registry.revision,
        apps: registry
            .apps
            .iter()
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

fn write_if_enabled(
    dir: &Path,
    registry: &wire::Registry,
    enabled: &watch::Receiver<bool>,
) -> anyhow::Result<()> {
    // Keep the read guard until the rename. Disabling the watch then waits for any write
    // in progress, and no new write can start while the executor removes the directory.
    let enabled = enabled.borrow();
    if *enabled {
        write(dir, HUB, registry).context("write apps.json")?;
    }
    Ok(())
}

/// Revokes every app credential Reverb holds. For an agent that starts or stops, never for a lost
/// connection.
pub(crate) fn withdraw(settings: &Settings) -> anyhow::Result<()> {
    let dir = websocket::apps_dir(settings);
    let dir = Path::new(&dir);
    if dir.is_dir() {
        // Reverb retains its provider when the file is absent or invalid. Publish a valid
        // empty registry to revoke all app credentials.
        let none = wire::Registry {
            revision: 1,
            apps: Vec::new(),
        };
        write(dir, WITHDRAWN, &none)?;
    }
    Ok(())
}

/// Keeps the Reverb registry current whenever this node serves the websocket role.
pub(crate) async fn run(
    bus: Bus,
    settings: Settings,
    enabled: watch::Receiver<bool>,
    ready: watch::Sender<bool>,
) {
    let dir = websocket::apps_dir(&settings);
    follow(&bus, Path::new(&dir), enabled, &ready).await;
}

/// Asks for the whole registry whenever it may have changed. A lost connection and a failed answer leave `apps.json` as it
/// is: Reverb keeps serving the apps it knows, so a blip disconnects no app. `ready` is true from the first registry that was
/// written until the role goes.
async fn follow(
    bus: &Bus,
    dir: &Path,
    mut enabled: watch::Receiver<bool>,
    ready: &watch::Sender<bool>,
) {
    while enabled.wait_for(|enabled| *enabled).await.is_ok() {
        let _reset = ResetReady(ready);
        let role = enabled.clone();
        let registry = bus.follow(Notice::WebsocketApps, ask::WEBSOCKET_APPS, |registry| {
            let written = write_if_enabled(dir, &registry, &role);
            if written.is_ok() {
                ready.send_replace(true);
            }
            std::future::ready(written.map(|()| None))
        });
        tokio::select! {
            biased;
            changed = enabled.changed() => {
                if changed.is_err() {
                    return;
                }
            }
            () = registry => {}
        }
    }
}

struct ResetReady<'a>(&'a watch::Sender<bool>);

impl Drop for ResetReady<'_> {
    fn drop(&mut self) {
        self.0.send_replace(false);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read as _;
    use std::sync::{Arc, Mutex};

    use orbit_bus_proto::Refusal;
    use serde_json::{Value, json};

    use super::*;
    use crate::test_bus::{Fleet, SOON, within};

    fn registry(revision: i64, key: &str) -> wire::Registry {
        wire::Registry {
            revision,
            apps: vec![wire::App {
                app_id: "chat".into(),
                key: key.into(),
                secret: "example".into(),
                credential_generation: 1,
            }],
        }
    }

    fn read(dir: &Path) -> Value {
        serde_json::from_slice(&fs::read(dir.join("apps.json")).unwrap()).unwrap()
    }

    #[test]
    fn a_registry_replaces_the_apps_file_without_mutating_the_open_inode() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), HUB, &registry(1, "old")).unwrap();
        let mut old = fs::File::open(dir.path().join("apps.json")).unwrap();
        write(dir.path(), HUB, &registry(2, "new")).unwrap();
        let mut bytes = Vec::new();
        old.read_to_end(&mut bytes).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["revision"],
            1
        );
        let fresh = read(dir.path());
        assert_eq!(fresh["revision"], 2);
        assert_eq!(fresh["apps"][0]["key"], "new");
        assert!(!dir.path().join("apps.json.tmp").exists());
        let (_role, disabled) = watch::channel(false);
        write_if_enabled(dir.path(), &registry(3, "late"), &disabled).unwrap();
        assert_eq!(read(dir.path())["revision"], 2);
    }

    /// A failed answer and a Hub that is away never empty `apps.json`. The removed role ends the watch.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_blip_keeps_the_last_registry_until_the_next_answer() {
        let fleet = Fleet::new("ws").await;
        let current = Arc::new(Mutex::new(None));
        fleet.on(ask::WEBSOCKET_APPS, {
            let current = Arc::clone(&current);
            move |_| match &*current.lock().unwrap() {
                Some(registry) => Ok(json!(registry)),
                None => Err(Refusal::new("hub.failed", "not now")),
            }
        });
        let set = |registry| *current.lock().unwrap() = registry;
        let dir = tempfile::tempdir().unwrap();
        let (role, enabled) = watch::channel(true);
        let (ready, mut readiness) = watch::channel(false);
        let following = {
            let (bus, dir) = (fleet.agent(), dir.path().to_owned());
            tokio::spawn(async move { follow(&bus, &dir, enabled, &ready).await })
        };
        within(|| !fleet.asked(ask::WEBSOCKET_APPS).is_empty()).await;
        assert!(!*readiness.borrow());
        set(Some(registry(1, "first")));
        let first = readiness.wait_for(|ready| *ready);
        tokio::time::timeout(SOON, first).await.unwrap().unwrap();
        assert_eq!(read(dir.path())["apps"][0]["key"], "first");

        set(None);
        let asked = fleet.asked(ask::WEBSOCKET_APPS).len();
        fleet.restart_hub().await;
        within(|| fleet.asked(ask::WEBSOCKET_APPS).len() > asked).await;
        assert_eq!(read(dir.path())["apps"][0]["key"], "first");
        set(Some(registry(2, "second")));
        within(|| read(dir.path())["apps"][0]["key"] == "second").await;

        role.send_replace(false);
        let gone = readiness.wait_for(|ready| !*ready);
        tokio::time::timeout(SOON, gone).await.unwrap().unwrap();
        following.abort();
    }
}
