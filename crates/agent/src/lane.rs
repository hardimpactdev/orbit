//! This node's end of the bulk lane (`crates/bulk`): its identity, its staged and received artifacts, and the transfers
//! an order runs. Orders run on blocking threads, so the transfers here block; their network and files work on the
//! lane's own runtime.
//!
//! `<state>/transfers/out/<artifact>` holds what this node staged for another, immutable until the Hub releases it.
//! `<state>/transfers/in/<artifact>` holds what this node receives, with its checkpoints: an order that comes back after
//! the agent restarted resumes there.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use orbit_bulk::identity::{Identity, NodeKey, Principal};
use orbit_bulk::lane::{self, Server};
use orbit_bulk::session::{Depot, Sink};
use orbit_bulk::staging::{Capped, Shelf, Stored};
use orbit_bulk::ticket::{Mode, Verified};
use orbit_bulk::{Error, code};
use orbit_proto::bulk::{Direction, Reply, Request};
use tokio::task::AbortHandle;

/// A certificate is used this long, well within the day the Hub gives it.
const IDENTITY_AGE: Duration = Duration::from_secs(12 * 60 * 60);
/// How long the Hub may take to answer one request, and how long this node keeps asking while it restarts.
const ANSWER: Duration = Duration::from_secs(10);
const HUB_PATIENCE: Duration = Duration::from_secs(120);

/// The Hub's ed25519 public key this node pinned at its enrollment, or at the first converge after.
#[derive(Debug, Clone, Default)]
pub struct HubKey(Arc<RwLock<Option<[u8; 32]>>>);

impl HubKey {
    #[must_use]
    pub fn new(key: Option<[u8; 32]>) -> Self {
        Self(Arc::new(RwLock::new(key)))
    }

    #[must_use]
    pub fn get(&self) -> Option<[u8; 32]> {
        *self.0.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Pins `text`, an unpadded base64url key, through `save` when this node has none yet. The pinned key stays; `false`
    /// says it was there already.
    ///
    /// # Errors
    /// `hub_key.mismatch` for another key than the pinned one: only a new enrollment replaces it.
    pub fn pin(
        &self,
        text: &str,
        save: impl FnOnce() -> Result<(), String>,
    ) -> Result<bool, String> {
        let key = orbit_proto::bulk::parse_hub_key(text)
            .ok_or("hub_key.invalid: the Hub's public key is malformed")?;
        let mut pinned = self.0.write().unwrap_or_else(|e| e.into_inner());
        match *pinned {
            Some(held) if held == key => Ok(false),
            Some(_) => Err(
                "hub_key.mismatch: the order names another Hub key than the one this node pinned"
                    .into(),
            ),
            None => {
                save()?;
                *pinned = Some(key);
                Ok(true)
            }
        }
    }
}

/// How this node talks to the Hub's bulk service.
#[derive(Clone)]
struct HubLink {
    client: async_nats::Client,
    subject: String,
}

impl HubLink {
    /// Asks once.
    async fn ask(&self, request: &Request) -> Result<Reply, Error> {
        let failed = |e: String| Error::Transport(format!("the Hub did not answer: {e}"));
        let body = serde_json::to_vec(request).map_err(|e| failed(e.to_string()))?;
        let answer = tokio::time::timeout(
            ANSWER,
            self.client.request(self.subject.clone(), body.into()),
        )
        .await
        .map_err(|_| failed("timed out".into()))?
        .map_err(|e| failed(e.to_string()))?;
        match serde_json::from_slice(&answer.payload).map_err(|e| failed(e.to_string()))? {
            Reply::Refused { code, message } => Err(Error::Refused { code, message }),
            reply => Ok(reply),
        }
    }

    /// Asks again while the Hub restarts.
    async fn ask_patiently(&self, request: &Request) -> Result<Reply, Error> {
        let (started, mut delay) = (Instant::now(), Duration::from_millis(250));
        loop {
            match self.ask(request).await {
                Err(Error::Transport(_)) if started.elapsed() + delay < HUB_PATIENCE => {
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(5));
                }
                answer => return answer,
            }
        }
    }
}

/// This node's staged artifacts, for the peers that hold a ticket.
struct Staged(Shelf);

impl Depot for Staged {
    fn source(&self, ticket: &Verified) -> Result<(File, Stored), Error> {
        self.0.open(&ticket.artifact_id)
    }

    fn sink(&self, _: &Verified, _: &Stored) -> Result<Box<dyn Sink>, Error> {
        Err(Error::refused(
            code::WRONG_DIRECTION,
            "a node takes no uploads",
        ))
    }
}

/// This node's end of the lane.
pub struct Lane {
    me: Principal,
    hub: HubLink,
    hub_key: HubKey,
    identity: tokio::sync::Mutex<Option<(Identity, Instant)>>,
    out: Shelf,
    incoming: Shelf,
    /// Answers the peers that dial in and the ones met at a relay, so one limit holds for both.
    server: Arc<Server>,
    /// The tasks of each offered artifact: its waits at relays and its end.
    offers: Mutex<HashMap<String, Vec<AbortHandle>>>,
}

impl Lane {
    #[must_use]
    pub fn new(
        node: &str,
        client: async_nats::Client,
        prefix: &str,
        hub_key: HubKey,
        state: &Path,
    ) -> Arc<Self> {
        let transfers = state.join("transfers");
        let me = Principal::Node(node.to_owned());
        let out = Shelf::new(transfers.join("out"));
        let pinned = hub_key.clone();
        Arc::new(Self {
            server: Server::with_key(
                me.clone(),
                move || pinned.get(),
                Arc::new(Staged(out.clone())),
            ),
            me,
            hub: HubLink {
                client,
                subject: orbit_proto::subject::object_read(prefix, node),
            },
            hub_key,
            identity: tokio::sync::Mutex::default(),
            out,
            incoming: Shelf::new(transfers.join("in")),
            offers: Mutex::default(),
        })
    }

    #[must_use]
    pub const fn hub_key(&self) -> &HubKey {
        &self.hub_key
    }

    /// What this node stages for others.
    #[must_use]
    pub const fn staged(&self) -> &Shelf {
        &self.out
    }

    /// Stages artifact `name`: `write` fills the file it gets with at most `most` bytes. An order that comes back after the
    /// artifact was whole answers the same artifact again.
    ///
    /// # Errors
    /// `write`'s error, or the artifact could not be stored. Nothing stays then.
    pub fn stage(
        &self,
        name: &str,
        most: u64,
        write: impl FnOnce(&mut Capped) -> Result<(), Error>,
    ) -> Result<Stored, Error> {
        self.sweep();
        if let Some(stored) = self.out.get(name)? {
            return Ok(stored);
        }
        let draft = self.out.draft(name)?;
        draft.fill(most, write)?;
        draft.commit(most)
    }

    /// Removes what an ended transfer left a day ago, now and every hour.
    pub fn keep_swept(self: &Arc<Self>) {
        let this = Arc::clone(self);
        orbit_bulk::runtime().spawn(lane::keep_swept(move || this.sweep()));
    }

    fn sweep(&self) {
        for shelf in [&self.out, &self.incoming] {
            if let Err(error) = shelf.sweep() {
                tracing::warn!(%error, "sweep the bulk artifacts");
            }
        }
    }

    /// This node's certificate, over a key that never leaves this process. The Hub knows who asks by the NATS subject.
    ///
    /// # Errors
    /// The Hub did not answer or refused.
    pub async fn identity(&self) -> Result<Identity, String> {
        let mut held = self.identity.lock().await;
        if let Some((identity, since)) = &*held
            && since.elapsed() < IDENTITY_AGE
        {
            return Ok(identity.clone());
        }
        let key = NodeKey::generate()?;
        let request = Request::Certify {
            public_key: key.public_pem(),
        };
        let identity = match self.hub.ask_patiently(&request).await {
            Ok(Reply::Certificate { certificate, root }) => key.certified(&certificate, &root)?,
            Ok(_) => return Err("the Hub answered no certificate".into()),
            Err(error) => return Err(error.to_string()),
        };
        *held = Some((identity.clone(), Instant::now()));
        Ok(identity)
    }

    /// Checks a ticket with the pinned key.
    ///
    /// # Errors
    /// This node pinned no key, or the ticket is not valid.
    pub fn verify(&self, ticket: &str) -> Result<Verified, Error> {
        let key = self.hub_key.get().ok_or_else(|| {
            Error::refused(
                "bulk.hub_key_missing",
                "this node has not pinned the Hub's public key yet; converge it",
            )
        })?;
        Verified::check(ticket, &key, orbit_bulk::now())
    }

    async fn hub_ticket(&self, artifact: &str, direction: Direction) -> Result<Verified, Error> {
        let request = Request::Ticket {
            artifact: artifact.to_owned(),
            direction,
        };
        let ticket = match self.hub.ask_patiently(&request).await? {
            Reply::Ticket { ticket } => self.verify(&ticket)?,
            _ => return Err(Error::Transport("the Hub answered no ticket".into())),
        };
        if ticket.artifact_id == artifact {
            Ok(ticket)
        } else {
            Err(Error::refused(
                code::WRONG_ARTIFACT,
                "the ticket is for another artifact",
            ))
        }
    }

    async fn pull<S: Sink>(
        &self,
        ticket: &Verified,
        expected: &Stored,
        sink: S,
    ) -> Result<S, Error> {
        let identity = self.identity().await.map_err(Error::Transport)?;
        lane::pull(ticket, &self.me, expected, &identity, sink)
            .await
            .map(|(sink, _)| sink)
    }

    /// Runs `work` on the lane's runtime for at most `limit`, from an order's blocking thread.
    fn run<T>(limit: Duration, work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        orbit_bulk::runtime().block_on(async {
            tokio::time::timeout(limit, work)
                .await
                .map_err(|_| Error::Transport("the transfer exceeded its deadline".into()))?
        })
    }

    /// Receives what another node staged into a file of this node, resuming where an earlier run of the order stopped.
    /// The file stays until [`Self::discard`].
    ///
    /// # Errors
    /// The ticket is not for this transfer, or the transfer failed.
    pub fn receive(
        &self,
        ticket: &str,
        expected: &Stored,
        limit: Duration,
    ) -> Result<PathBuf, Error> {
        let ticket = self.verify(ticket)?;
        // Before the first byte is written, and before a file is made for it.
        if ticket.mode != Mode::PeerPull || ticket.dest != self.me {
            return Err(Error::refused(
                code::WRONG_PEER,
                "the ticket is for another destination",
            ));
        }
        ticket.admits(&expected.sha256, expected.bytes)?;
        self.receive_file(&ticket, expected, limit)
    }

    fn receive_file(
        &self,
        ticket: &Verified,
        expected: &Stored,
        limit: Duration,
    ) -> Result<PathBuf, Error> {
        self.sweep();
        let mut sink = self
            .incoming
            .incoming(&ticket.artifact_id, expected.clone())?;
        // `bulk.fetch` brought all of it: opening it checked every byte, and the source may have dropped its copy.
        if sink.offset() == expected.bytes {
            sink.finish()?;
            return Ok(sink.path());
        }
        Self::run(limit, self.pull(ticket, expected, sink)).map(|sink| sink.path())
    }

    /// Downloads artifact `name` that the Hub keeps for this node, 1 to `most` bytes, into a file of this node. The file
    /// stays until [`Self::discard`].
    ///
    /// # Errors
    /// The Hub keeps no such artifact, it is larger, or the transfer failed.
    pub fn download(
        &self,
        name: &str,
        most: u64,
        limit: Duration,
    ) -> Result<(PathBuf, Stored), Error> {
        let started = Instant::now();
        let ticket = Self::run(limit, self.hub_ticket(name, Direction::Download))?;
        let expected = hub_artifact(&ticket, most)?;
        let left = limit.saturating_sub(started.elapsed());
        self.receive_file(&ticket, &expected, left)
            .map(|path| (path, expected))
    }

    /// Downloads artifact `name` that the Hub keeps for this node into `sink`, without a file.
    ///
    /// # Errors
    /// As [`Self::download`].
    pub fn stream(
        &self,
        name: &str,
        expected: &Stored,
        limit: Duration,
        sink: impl Sink,
    ) -> Result<(), Error> {
        Self::run(limit, async {
            let ticket = self.hub_ticket(name, Direction::Download).await?;
            self.pull(&ticket, expected, sink).await.map(drop)
        })
    }

    /// Uploads the file at `path`, 1 to `most` bytes, to the Hub under the name it expects.
    ///
    /// # Errors
    /// The Hub expects no such upload or took another one, or the transfer failed.
    pub fn upload(
        &self,
        name: &str,
        path: &Path,
        most: u64,
        limit: Duration,
    ) -> Result<Stored, Error> {
        let open = || File::open(path);
        let mut file = open().map_err(|e| Error::Local(format!("open the artifact: {e}")))?;
        let stored = Stored::of(&mut file, most)?;
        Self::run(limit, async {
            let ticket = self.hub_ticket(name, Direction::Upload).await?;
            let identity = self.identity().await.map_err(Error::Transport)?;
            lane::push(&ticket, &self.me, &stored, &identity, open).await
        })?;
        Ok(stored)
    }

    /// Removes a received artifact once its order used it or gave it up.
    pub fn discard(&self, name: &str) {
        if let Err(error) = self.incoming.remove(name) {
            tracing::warn!(%error, artifact = name, "remove a received artifact");
        }
    }

    /// Checks that `ticket` offers an artifact this node staged.
    ///
    /// # Errors
    /// The ticket is not this node's to serve, or the artifact is not staged.
    pub fn check_offer(&self, ticket: &str) -> Result<Verified, Error> {
        let ticket = self.verify(ticket)?;
        if ticket.mode != Mode::PeerPull || ticket.source != self.me {
            return Err(Error::refused(
                code::WRONG_PEER,
                "the ticket names another source",
            ));
        }
        let (_, stored) = self.out.open(&ticket.artifact_id)?;
        ticket.admits(&stored.sha256, stored.bytes)?;
        Ok(ticket)
    }

    /// Waits at the ticket's relays for its destination, and runs `ended` once the ticket expires.
    pub fn offer(self: &Arc<Self>, ticket: &Verified, ended: impl FnOnce() + Send + 'static) {
        let left = u64::try_from(ticket.expires_at - orbit_bulk::now()).unwrap_or(0);
        let mut tasks: Vec<AbortHandle> = ticket
            .relay_endpoints
            .iter()
            .map(|&relay| {
                let (server, ticket, lane) =
                    (Arc::clone(&self.server), ticket.clone(), Arc::clone(self));
                let wait = server.wait_at_relay(relay, ticket, move || {
                    let lane = Arc::clone(&lane);
                    async move { lane.identity().await }
                });
                orbit_bulk::runtime().spawn(wait).abort_handle()
            })
            .collect();
        let end = orbit_bulk::runtime().spawn(async move {
            tokio::time::sleep(Duration::from_secs(left)).await;
            let _ = tokio::task::spawn_blocking(ended).await;
        });
        tasks.push(end.abort_handle());
        self.stop_offer(&ticket.artifact_id);
        self.offers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ticket.artifact_id.clone(), tasks);
    }

    /// Ends the waits of an offered artifact. A transfer that runs goes on.
    pub fn stop_offer(&self, artifact: &str) {
        let tasks = self
            .offers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(artifact);
        for task in tasks.into_iter().flatten() {
            task.abort();
        }
    }

    /// Serves this node's staged artifacts on `listener`. A node without a pinned key answers no one until it has one.
    pub async fn listen(self: Arc<Self>, listener: std::net::TcpListener) -> Result<(), String> {
        let listener = tokio::net::TcpListener::from_std(listener).map_err(|e| e.to_string())?;
        let lane = Arc::clone(&self);
        Arc::clone(&self.server)
            .listen(listener, move || {
                let lane = Arc::clone(&lane);
                async move { lane.identity().await }
            })
            .await;
        Err("the bulk listener ended".into())
    }
}

/// What a ticket for a Hub download says the artifact is.
fn hub_artifact(ticket: &Verified, most: u64) -> Result<Stored, Error> {
    let sha256 = ticket
        .sha256
        .clone()
        .ok_or_else(|| Error::refused(code::TICKET_INVALID, "the Hub's ticket names no digest"))?;
    if ticket.max_bytes > most {
        return Err(Error::refused(
            code::TOO_LARGE,
            format_args!("the artifact holds more than {most} bytes"),
        ));
    }
    Ok(Stored {
        sha256,
        bytes: ticket.max_bytes,
    })
}

#[cfg(test)]
mod tests {
    use orbit_bulk::session::Block;
    use orbit_bulk::ticket::{Kind, Ticket};

    use super::*;

    /// Node `b`'s lane, whose Hub never answers, and the Hub's signing key.
    fn lane(
        dir: &Path,
    ) -> (
        tokio::runtime::Runtime,
        Arc<Lane>,
        ed25519_dalek::SigningKey,
    ) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let client = runtime
            .block_on(
                async_nats::ConnectOptions::new()
                    .retry_on_initial_connect()
                    .connect("nats://127.0.0.1:1"),
            )
            .unwrap();
        let hub = ed25519_dalek::SigningKey::from_bytes(&[4; 32]);
        let key = HubKey::new(Some(hub.verifying_key().to_bytes()));
        let lane = Lane::new("b", client, "orbit", key, dir);
        (runtime, lane, hub)
    }

    /// The ticket that moves `stored` from node `a` to node `b`.
    fn ticket(stored: &Stored) -> Ticket {
        let now = orbit_bulk::now();
        Ticket {
            v: Ticket::version(),
            ticket_id: "t".into(),
            artifact_id: "transfer-1".into(),
            kind: Kind::InstanceExport,
            mode: Mode::PeerPull,
            write_once: false,
            source: Principal::Node("a".into()),
            dest: Principal::Node("b".into()),
            sha256: Some(stored.sha256.clone()),
            max_bytes: stored.bytes,
            issued_at: now,
            expires_at: now + 60,
            peer_endpoints: Vec::new(),
            relay_endpoints: Vec::new(),
        }
    }

    /// The import that follows a `bulk.fetch` uses the artifact this node holds: the source released its copy, and no
    /// Hub, relay or source answers here. A power cut may have torn the checkpoints.
    #[test]
    fn a_fetched_artifact_is_received_again_without_any_connection() {
        let dir = tempfile::tempdir().unwrap();
        let (_runtime, lane, hub) = lane(dir.path());
        let bytes = vec![7; 3000];
        let file = dir.path().join("content");
        std::fs::write(&file, &bytes).unwrap();
        let stored = Stored::of(&mut File::open(&file).unwrap(), 3000).unwrap();
        let ticket = ticket(&stored).sign(&hub);
        let mut held = lane
            .incoming
            .incoming("transfer-1", stored.clone())
            .unwrap();
        held.accept(Block::new(bytes.clone())).unwrap();
        held.finish().unwrap();

        let checkpoints = held.path().with_file_name("checkpoints");
        for torn in [None, Some("{\"sha")] {
            if let Some(torn) = torn {
                std::fs::write(&checkpoints, torn).unwrap();
            }
            let path = lane
                .receive(&ticket, &stored, Duration::from_secs(5))
                .unwrap();
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
        lane.discard("transfer-1");
        assert!(lane.incoming.names().unwrap().is_empty());
    }

    /// A source that lies about its size reaches no disk, even with a ticket the Hub should not have signed.
    #[test]
    fn an_oversized_artifact_makes_no_file_on_either_end() {
        let dir = tempfile::tempdir().unwrap();
        let (_runtime, lane, hub) = lane(dir.path());
        let stored = Stored {
            sha256: "a".repeat(64),
            bytes: Kind::InstanceExport.max_bytes() + 1,
        };
        let error = lane
            .receive(&ticket(&stored).sign(&hub), &stored, Duration::from_secs(5))
            .unwrap_err();
        assert_eq!(error.code(), Some(code::TICKET_INVALID));
        assert!(lane.incoming.names().unwrap().is_empty());

        let error = lane
            .stage("transfer-1", 4, |out| {
                use std::io::Write as _;
                out.write_all(b"12345")
                    .map_err(|e| Error::Local(e.to_string()))
            })
            .unwrap_err();
        assert_eq!(error.code(), Some(code::TOO_LARGE));
        assert!(lane.out.names().unwrap().is_empty());
    }

    /// Every offer waits at its relays with the server that also answers the bulk port: they share its transfer slots.
    #[test]
    fn relayed_offers_use_the_listener_s_server() {
        let dir = tempfile::tempdir().unwrap();
        let (_runtime, lane, hub) = lane(dir.path());
        let stored = Stored {
            sha256: "a".repeat(64),
            bytes: 9,
        };
        let mut ticket = ticket(&stored);
        ticket.relay_endpoints = vec!["127.0.0.1:1".parse().unwrap(); 2];
        let key = hub.verifying_key().to_bytes();
        let ticket = Verified::check(&ticket.sign(&hub), &key, orbit_bulk::now()).unwrap();
        lane.offer(&ticket, || {});
        assert_eq!(Arc::strong_count(&lane.server), 3);
        lane.stop_offer("transfer-1");
    }

    #[test]
    fn a_node_pins_the_first_hub_key_and_refuses_another() {
        let key = HubKey::default();
        let (one, two) = ("A".repeat(43), format!("B{}", "A".repeat(42)));
        assert!(
            key.pin("short", || panic!("a malformed key is not saved"))
                .is_err()
        );
        // A key that was not saved is not pinned either.
        assert!(key.pin(&one, || Err("disk full".into())).is_err());
        assert_eq!(key.get(), None);
        assert_eq!(key.pin(&one, || Ok(())), Ok(true));
        assert_eq!(key.pin(&one, || panic!("it is saved")), Ok(false));
        let error = key
            .pin(&two, || panic!("another key is not saved"))
            .unwrap_err();
        assert!(error.starts_with("hub_key.mismatch: "), "{error}");
        assert_eq!(key.get(), Some([0; 32]));
    }
}
