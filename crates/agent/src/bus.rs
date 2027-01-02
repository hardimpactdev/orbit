//! The agent's connection to the message bus (`orbit-bus`), the same on Linux and macOS.
//!
//! The node proves itself there with a certificate that the Hub gives it for one day (`node:bus-certificate`). It asks over
//! plain HTTP and signs the question with its own key, the one of its NATS seed. Nothing in the answer counts unless the Hub
//! key that the node pinned signed it for this very question: neither the certificate, nor the root to trust, nor where the
//! bus is. A node that pinned no key asks nobody and connects to nothing.
//!
//! [`Bus`] asks again halfway through the certificate's time, and when the node or the Hub has been off the bus for a while,
//! as after the bus moved to another node. The connection takes the new answer over without the agent's restart
//! ([`Client::renew`]).
//!
//! `<state>/bus/certificate.json` keeps the last answer with its question and key, privately and as one whole, so that an agent
//! that restarts is back on the bus also while the Hub's HTTP is away. It is checked like an answer that just came, and
//! what fails that is as good as none.
//!
//! The agent starts this and moves to it ([`crate::transport`]). A Mac's keeps its WireGuard tunnel up in the same process
//! meanwhile.

use std::io;
use std::net::IpAddr;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, ensure};
use orbit_ai_forwarder::{Dial, Uplink};
use orbit_bus_client::proto::control::HubPresence;
use orbit_bus_client::proto::{Endpoint, Principal};
use orbit_bus_client::{Client, Config, Credentials, link::Tuning, tls};
use orbit_proto::identity::is_node_id;
use orbit_proto::node_key::{CERTIFY_PATH, Certified, Certify, NodeKey};
use orbit_proto::{ActionError, hub_url};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::time::{sleep, timeout};
use tokio_util::task::AbortOnDropHandle;
use zeroize::Zeroizing;

use crate::credentials::read_private;
use crate::lane::HubKey;

/// The folder in the agent's state that holds [`KEPT`], and nothing else.
const FOLDER: &str = "bus";
const KEPT: &str = "certificate.json";
/// How long the Hub may take to answer.
const ANSWER: Duration = Duration::from_secs(10);
/// The most bytes of an answer, and of what is kept of one.
const ANSWER_LIMIT: usize = 64 * 1024;

/// How the agent paces its questions.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// How long the node or the Hub may be off the bus before the node asks where the bus is. A restart takes less.
    pub patience: Duration,
    /// The pause after a question. It doubles while the reason to ask lasts, up to the longest.
    pub first_pause: Duration,
    pub longest_pause: Duration,
    /// How often the agent looks at the clock. It cannot sleep until a time: the clock may be set, and a Mac may sleep.
    pub tick: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            patience: Duration::from_secs(15),
            first_pause: Duration::from_secs(5),
            longest_pause: Duration::from_mins(5),
            tick: Duration::from_mins(1),
        }
    }
}

/// The Hub's HTTP origin that this node keeps, in the one way that [`hub_url::parse`] writes it; none until the node was told one.
/// Nobody ever guesses it. Clones share it.
#[derive(Debug, Clone, Default)]
pub struct HubOrigin(Arc<watch::Sender<Option<String>>>);

impl HubOrigin {
    /// What the node's settings hold. A text that is no origin counts as none, so that the agent starts all the same and the next
    /// order can bring a good one.
    #[must_use]
    pub fn read(text: Option<&str>) -> Self {
        let text = text.filter(|text| !text.is_empty());
        let origin = text.and_then(|text| {
            hub_url::parse(text)
                .inspect_err(|why| tracing::error!("{} {why}; it is ignored", hub_url::VAR))
                .ok()
        });
        Self(Arc::new(watch::Sender::new(origin)))
    }

    #[must_use]
    pub fn get(&self) -> Option<String> {
        self.0.borrow().clone()
    }

    /// Keeps the origin that an order which configures the node carries in `params`, once `save` stored it. Another origin than the
    /// one before takes its place, and whoever asks the Hub goes there from then on. An order without one changes nothing.
    ///
    /// # Errors
    /// `hub_url.invalid` for what is no origin. An error from `save` changes nothing either.
    pub fn keep_ordered(
        &self,
        params: &serde_json::Value,
        save: impl FnOnce(&str) -> Result<(), ActionError>,
    ) -> Result<(), ActionError> {
        let text = match params.get(hub_url::PARAM) {
            None | Some(serde_json::Value::Null) => return Ok(()),
            // Another type is as malformed as another text.
            Some(text) => text.as_str().unwrap_or_default(),
        };
        let origin = hub_url::parse(text).map_err(|why| {
            ActionError::coded("hub_url.invalid", format_args!("the Hub's origin {why}"))
        })?;
        // Two orders never save at once: what the node keeps and what it says it keeps are the same.
        static SAVING: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _saving = SAVING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.get().as_ref() == Some(&origin) {
            return Ok(());
        }
        save(&origin)?;
        self.0.send_replace(Some(origin));
        tracing::info!("keeping the Hub's HTTP origin");
        Ok(())
    }
}

/// Who the agent is and whom it asks.
pub struct Settings {
    /// Where the Hub's HTTP is. While the node keeps none, it asks nobody and connects to nothing.
    pub hub: HubOrigin,
    /// The node's own address in the WireGuard network, by which the Hub knows who asks. None leaves it to the system.
    pub address: Option<IpAddr>,
    /// The node's identity (`nodes.id`), never its name.
    pub node: String,
    /// The node's own key, from its NATS seed.
    pub key: NodeKey,
    /// The Hub key that the node pinned.
    pub hub_key: HubKey,
    /// The agent's state folder.
    pub state: PathBuf,
    pub pace: Pace,
}

/// The client, and what its next connection begins with.
#[derive(Debug, Clone)]
struct Shown {
    client: Client,
    config: Config,
}

/// The agent's one connection to the bus. Dropped, it asks for no more certificates, and the connection ends with the last
/// copy of its [`Client`].
#[derive(Debug)]
pub struct Bus {
    /// The node's identity.
    node: String,
    hub: HubOrigin,
    hub_key: HubKey,
    client: watch::Receiver<Option<Shown>>,
    _keeper: AbortOnDropHandle<()>,
}

impl Bus {
    /// Starts to connect and returns at once. Call it within a Tokio runtime.
    ///
    /// # Errors
    /// `settings` name no node by its identity.
    pub fn start(settings: Settings) -> anyhow::Result<Self> {
        ensure!(
            is_node_id(&settings.node),
            "a node is on the message bus by its identity, a UUID"
        );
        let http = orbit_http::HardenedClient::new(ANSWER, ANSWER)
            .builder()
            .local_address(settings.address)
            .timeout(ANSWER)
            .build()
            .context("make the HTTP client that asks for the bus certificate")?;
        let node = settings.node.clone();
        let (hub, hub_key) = (settings.hub.clone(), settings.hub_key.clone());
        let keeper = Keeper { http, settings };
        let (shown, client) = watch::channel(None);
        Ok(Self {
            node,
            hub,
            hub_key,
            client,
            _keeper: AbortOnDropHandle::new(tokio::spawn(keeper.keep(shown))),
        })
    }

    /// Whether the node knows where to ask for a certificate and whose answer counts. Without that it cannot get on the bus.
    #[must_use]
    pub fn can_ask(&self) -> bool {
        self.hub.get().is_some() && self.hub_key.get().is_some()
    }

    /// Every address of the bus that the Hub certified last, each as `quic://<host>:<port>`. None before the first certificate.
    #[must_use]
    pub fn endpoints(&self) -> Vec<String> {
        let shown = self.client.borrow();
        let endpoints = shown.iter().flat_map(|shown| &shown.config.endpoints);
        endpoints.map(Endpoint::to_string).collect()
    }

    /// The client while it is connected.
    #[must_use]
    pub fn here(&self) -> Option<Client> {
        let client = self.client.borrow().as_ref()?.client.clone();
        let connected = client.status().borrow().connected.is_some();
        connected.then_some(client)
    }

    /// The client, once the node has a certificate. It stays the same one for as long as this lives, through every renewal and
    /// move, with everything that is subscribed and served on it. It may be connecting.
    pub async fn client(&self) -> Client {
        let mut client = self.client.clone();
        if let Ok(client) = client.wait_for(Option::is_some).await
            && let Some(shown) = &*client
        {
            return shown.client.clone();
        }
        // The keeper never ends before this does.
        std::future::pending().await
    }

    /// The node's way to the Hub over this connection, once the node has a certificate.
    pub async fn uplink(&self) -> Uplink {
        Uplink::over_bus(self.client().await, &self.node)
    }

    /// Opens a connection beside this one, with what this one would begin with now. It is another client to the bus, so this
    /// one stays, and it ends with the last copy of its [`Uplink`].
    #[must_use]
    pub fn dial(&self) -> Dial {
        let (shown, node) = (self.client.clone(), self.node.clone());
        Arc::new(move || {
            let config = shown.borrow().as_ref().map(|shown| shown.config.clone());
            let node = node.clone();
            Box::pin(async move {
                let config = config.ok_or("the node has no certificate for the message bus")?;
                let client = Client::start(config)?;
                client.connected().await;
                Ok(Uplink::over_bus(client, &node))
            })
        })
    }
}

/// Opens a connection with the answer that an earlier run kept in the agent's folder `state`, for a question that comes before the
/// agent has its own connection ([`Bus`]). It asks the Hub for no certificate, and does nothing until someone dials.
#[must_use]
pub fn dial_kept(state: &Path, node: &str, key: NodeKey, hub_key: HubKey) -> Dial {
    let (folder, node, key) = (state.join(FOLDER), node.to_owned(), Arc::new(key));
    Arc::new(move || {
        let config = (|| {
            let hub = hub_key.get().ok_or(UNPINNED)?;
            let held = load(&folder).map_err(|error| format!("{error:#}"))?;
            let held = held.ok_or("the node kept no certificate for the message bus")?;
            held.check(&hub, &node, &key, now())
        })();
        let node = node.clone();
        Box::pin(async move {
            let client = Client::start(config?)?;
            client.connected().await;
            Ok(Uplink::over_bus(client, &node))
        })
    })
}

/// An answer of the Hub with the question it answers and the key it certifies.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Held {
    request: Certify,
    answer: Certified,
    /// PEM. It never leaves the node.
    key: String,
}

impl Held {
    /// What to connect with, when the Hub key `hub` signed all of it for the node `node` with `key`, and it counts at Unix time
    /// `now`.
    fn check(&self, hub: &[u8; 32], node: &str, key: &NodeKey, now: i64) -> Result<Config, String> {
        let Self {
            request, answer, ..
        } = self;
        // The bus lets in no certificate of a key that the node had before.
        if request.node != node || !request.verify(&key.public(), request.issued_at) {
            return Err("it is for another node, or another key of this one".into());
        }
        if !answer.verify(hub, request, now) {
            return Err(
                "the Hub key that this node pinned did not sign it, or its time is over".into(),
            );
        }
        let identity = tls::Identity::from_pem(&answer.certificate, &self.key)?;
        if identity.principal() != Some(Principal::Node(node.to_owned())) {
            return Err("its certificate names somebody else".into());
        }
        // It also proves that the key is the certificate's.
        tls::client(&answer.root, Some(&identity))?;
        let endpoints = answer.endpoints.iter().map(|text| text.parse::<Endpoint>());
        let endpoints = endpoints.collect::<Result<Vec<_>, _>>()?;
        if endpoints.is_empty() {
            return Err("it names no address of the bus".into());
        }
        Ok(Config {
            endpoints,
            root: answer.root.clone(),
            credentials: Credentials::Certificate {
                certificate: answer.certificate.clone(),
                key: self.key.clone(),
            },
            tuning: Tuning::default(),
        })
    }

    /// When to ask for the next one: halfway, so that the Hub may be away for as long as this one still lasts.
    const fn renew_at(&self) -> i64 {
        i64::midpoint(self.request.issued_at, self.answer.expires_at)
    }
}

/// The answer in `folder`; none when nothing is there.
fn load(folder: &Path) -> anyhow::Result<Option<Held>> {
    let path = folder.join(KEPT);
    if matches!(path.symlink_metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound) {
        return Ok(None);
    }
    let text = Zeroizing::new(read_private(&path, ANSWER_LIMIT as u64)?);
    // The parser's own words may quote the key.
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|_| anyhow::anyhow!("{} holds no whole answer", path.display()))
}

/// Keeps `held` in `folder`, which only the agent's user may enter. A write that is cut off leaves what was there.
fn store(folder: &Path, held: &Held) -> anyhow::Result<()> {
    let made = std::fs::DirBuilder::new().mode(0o700).create(folder);
    match made {
        Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
            return Err(error).with_context(|| format!("make {}", folder.display()));
        }
        _ => {}
    }
    ensure!(
        folder.symlink_metadata()?.is_dir(),
        "{} is no folder",
        folder.display()
    );
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("close {} to others", folder.display()))?;
    let body = Zeroizing::new(serde_json::to_vec(held)?);
    let path = folder.join(KEPT);
    orbit_atomic_file::Publish::new(0o600)
        .write(&path, &body)
        .with_context(|| format!("write {}", path.display()))
}

/// The Hub's answer to a [`Certify`].
#[derive(Deserialize)]
struct Envelope {
    data: Certified,
}

/// Gets the certificates, and keeps the client on the newest.
struct Keeper {
    settings: Settings,
    http: reqwest::Client,
}

impl Keeper {
    /// Never ends.
    async fn keep(self, shown: watch::Sender<Option<Shown>>) {
        let pace = self.settings.pace;
        let mut origin = self.settings.hub.0.subscribe();
        // This holds the sender.
        let _ = origin.wait_for(Option::is_some).await;
        let mut renew_at = self.restore(&shown);
        let mut pause = pace.first_pause;
        loop {
            let client = client_of(&shown);
            if let Some(client) = &client {
                tokio::select! {
                    () = until_needed(client, renew_at, pace) => {}
                    // The next certificate comes from there, and may name another bus.
                    _ = origin.changed() => {}
                }
            }
            origin.mark_unchanged();
            match self.renew(&shown).await {
                Ok(next) => renew_at = next,
                Err(error) => {
                    tracing::warn!(%error, "the node got no certificate for the message bus");
                }
            }
            tokio::select! {
                () = sleep(pause) => {}
                _ = origin.changed() => {
                    origin.mark_changed();
                    pause = pace.first_pause;
                    continue;
                }
            }
            let over = client_of(&shown).is_some_and(|client| there(&client)) && now() < renew_at;
            pause = if over {
                pace.first_pause
            } else {
                (pause * 2).min(pace.longest_pause)
            };
        }
    }

    fn folder(&self) -> PathBuf {
        self.settings.state.join(FOLDER)
    }

    /// What to connect with after `held`.
    fn check(&self, held: &Held) -> Result<Config, String> {
        let Settings {
            node, key, hub_key, ..
        } = &self.settings;
        let hub = hub_key.get().ok_or(UNPINNED)?;
        held.check(&hub, node, key, now())
    }

    /// Connects with the answer that an earlier run kept. Answers when to ask for another one: now, without one that counts.
    fn restore(&self, shown: &watch::Sender<Option<Shown>>) -> i64 {
        let restored = load(&self.folder())
            .map_err(|error| format!("{error:#}"))
            .and_then(|held| {
                let Some(held) = held else { return Ok(None) };
                go_on(shown, self.check(&held)?)?;
                Ok(Some(held.renew_at()))
            });
        match restored {
            Ok(renew_at) => renew_at.unwrap_or_default(),
            Err(error) => {
                tracing::warn!(%error, "the kept certificate for the message bus does not count");
                0
            }
        }
    }

    /// Asks the Hub, and goes on with its answer. Answers when to ask again.
    async fn renew(&self, shown: &watch::Sender<Option<Shown>>) -> Result<i64, String> {
        let held = self.ask().await?;
        let ignored = |why: String| format!("the Hub's answer is ignored: {why}");
        go_on(shown, self.check(&held).map_err(ignored)?)?;
        if let Err(error) = store(&self.folder(), &held) {
            // The connection does not need it. The next start does while the Hub is away.
            let error = format!("{error:#}");
            tracing::warn!(%error, "the certificate for the message bus is not kept");
        }
        tracing::info!(
            endpoints = ?held.answer.endpoints,
            expires_at = held.answer.expires_at,
            "the node has a certificate for the message bus"
        );
        Ok(held.renew_at())
    }

    /// The Hub's answer for a new key. The caller checks it.
    async fn ask(&self) -> Result<Held, String> {
        let Settings {
            node, key, hub_key, ..
        } = &self.settings;
        // Nobody could tell the Hub's answer from another one.
        hub_key.get().ok_or(UNPINNED)?;
        let hub = self
            .settings
            .hub
            .get()
            .ok_or("the node keeps no origin of the Hub")?;
        let url = format!("{hub}{CERTIFY_PATH}");
        let own = rcgen::KeyPair::generate().map_err(|error| format!("make a key: {error}"))?;
        let request = Certify::sign(key, node, &own.public_key_pem(), now());
        let unanswered = |error: reqwest::Error| {
            let error = anyhow::Error::from(error.without_url());
            format!("the Hub did not answer: {error:#}")
        };
        let answer = self.http.post(&url).json(&request).send().await;
        let answer = answer.map_err(unanswered)?;
        let status = answer.status();
        if !status.is_success() {
            return Err(format!("the Hub gave none: {status}"));
        }
        // The parser's own words may quote what anybody on the way wrote.
        let answer: Envelope = orbit_http::read_bounded_json(answer, ANSWER_LIMIT)
            .await
            .map_err(|_| "the Hub's answer cannot be read")?;
        Ok(Held {
            request,
            answer: answer.data,
            key: own.serialize_pem(),
        })
    }
}

/// Why a node without a pinned key gets nowhere.
const UNPINNED: &str = "this node pinned no Hub key";

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn client_of(shown: &watch::Sender<Option<Shown>>) -> Option<Client> {
    shown.borrow().as_ref().map(|shown| shown.client.clone())
}

/// The client goes on with `config`, or starts with it.
fn go_on(shown: &watch::Sender<Option<Shown>>, config: Config) -> Result<(), String> {
    let client = match client_of(shown) {
        Some(client) => {
            client.renew(config.clone())?;
            client
        }
        None => Client::start(config.clone())?,
    };
    shown.send_replace(Some(Shown { client, config }));
    Ok(())
}

/// Whether the node and the Hub are both on the bus. A bus that the Hub left may be the one from before a move.
fn there(client: &Client) -> bool {
    client.status().borrow().connected.is_some()
        && matches!(*client.hub().borrow(), HubPresence::Online { .. })
}

/// Waits until there is a reason to ask the Hub: it is `renew_at`, or the node or the Hub is off the bus for too long.
async fn until_needed(client: &Client, renew_at: i64, pace: Pace) {
    let (mut status, mut hub) = (client.status(), client.hub());
    while now() < renew_at {
        let was = there(client);
        let changed = async {
            while there(client) == was {
                // The client holds both senders.
                tokio::select! {
                    _ = status.changed() => {}
                    _ = hub.changed() => {}
                }
            }
        };
        let limit = if was { pace.tick } else { pace.patience };
        if timeout(limit, changed).await.is_err() && !was {
            return;
        }
    }
}

#[cfg(test)]
#[path = "bus_tests.rs"]
mod tests;
