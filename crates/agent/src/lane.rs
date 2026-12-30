//! This node's end of the bulk lane (`crates/bulk`): the Hub's public key it pinned, its certificate, its staged and
//! received artifacts, and the transfers an order runs. Orders run on blocking threads, so the transfers here block;
//! their network and files work on the lane's own runtime. The bytes cross neither NATS nor the message bus: the node only asks
//! the Hub for its certificate and tickets there ([`over`]).
//!
//! `<state>/transfers/out/<artifact>` holds what this node staged for another, immutable until the Hub releases it.
//! `<state>/transfers/in/<artifact>` holds what this node receives, with its checkpoints: an order that comes back after
//! the agent restarted resumes there. A transfer that failed for good leaves nothing there.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use orbit_ai_forwarder::{ANSWER, Uplink};
use orbit_bulk::identity::{Identity, NodeKey, Principal};
use orbit_bulk::lane::{self, Server};
use orbit_bulk::session::{Depot, Sink};
use orbit_bulk::staging::{Shelf, Stored};
use orbit_bulk::ticket::{Mode, Verified};
use orbit_bulk::{Error, code};
use orbit_proto::ActionError;
use orbit_proto::ask::BULK;
use orbit_proto::bulk::{
    Direction, HUB_KEY_PARAM, Reply, Request, SignedTicket, UNAVAILABLE, encode_hub_key,
    parse_hub_key,
};
use serde_json::Value;
use tokio::task::AbortHandle;

/// How long a certificate is used before the node asks for another one, well within the day the Hub gives it: a replaced
/// Fleet Root CA counts on this node after that time.
const IDENTITY_AGE: Duration = Duration::from_secs(10 * 60);
/// How long this node keeps asking while the Hub restarts, and the wait between two questions.
const HUB_PATIENCE: Duration = Duration::from_secs(120);
const ASK_AGAIN: Duration = Duration::from_secs(2);

/// The Hub's ed25519 public key this node pinned at its enrollment, or at the first converge after. Clones share it.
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

    /// The pinned key as the agent reports it, unpadded base64url.
    #[must_use]
    pub fn text(&self) -> Option<String> {
        self.get().as_ref().map(encode_hub_key)
    }

    /// Pins `text`, an unpadded base64url key, through `save` when this node has none yet. The pinned key stays; `false`
    /// says it was there already.
    ///
    /// # Errors
    /// `hub_key.invalid` for a malformed key, `hub_key.mismatch` for another key than the pinned one: only a new
    /// enrollment replaces it. An error from `save` pins nothing.
    pub fn pin(
        &self,
        text: &str,
        save: impl FnOnce(&str) -> Result<(), ActionError>,
    ) -> Result<bool, ActionError> {
        let key = parse_hub_key(text).ok_or_else(|| {
            ActionError::coded("hub_key.invalid", "the Hub's public key is malformed")
        })?;
        let mut pinned = self.0.write().unwrap_or_else(|e| e.into_inner());
        match *pinned {
            Some(held) if held == key => Ok(false),
            Some(_) => Err(mismatch()),
            None => {
                save(&encode_hub_key(&key))?;
                *pinned = Some(key);
                Ok(true)
            }
        }
    }

    /// Pins the key that an order which configures the node carries in `params`, as [`Self::pin`] does. An order without
    /// one, from a Hub that has none yet, changes nothing.
    ///
    /// # Errors
    /// As [`Self::pin`].
    pub fn pin_ordered(
        &self,
        params: &Value,
        save: impl FnOnce(&str) -> Result<(), ActionError>,
    ) -> Result<(), ActionError> {
        let key = match params.get(HUB_KEY_PARAM) {
            None | Some(Value::Null) => return Ok(()),
            // Another type is as malformed as another text.
            Some(key) => key.as_str().unwrap_or_default(),
        };
        if self.pin(key, save)? {
            tracing::info!("pinned the Hub's public key");
        }
        Ok(())
    }
}

/// The refusal of a Hub key other than the pinned one.
#[must_use]
pub fn mismatch() -> ActionError {
    ActionError::coded(
        "hub_key.mismatch",
        "the order names another Hub key than the one this node pinned",
    )
}

/// Asks the Hub something about the bulk lane, as this node.
pub type Ask = Box<dyn Fn(Request) -> BoxFuture<'static, Result<Reply, Error>> + Send + Sync>;

/// Asks the Hub as the node that `uplink` is there, and again while the Hub restarts.
pub fn over(uplink: Uplink) -> Ask {
    Box::new(move |request| {
        let uplink = uplink.clone();
        Box::pin(async move {
            let payload = serde_json::to_vec(&request)
                .map_err(|e| Error::Local(format!("write a bulk request: {e}")))?;
            let since = Instant::now();
            loop {
                let failed = match uplink.ask(BULK, payload.clone(), ANSWER).await {
                    Ok(answer) => match serde_json::from_slice(&answer) {
                        Ok(Reply::Refused { code, .. }) if code == UNAVAILABLE => {
                            "the Hub could not answer".to_owned()
                        }
                        Ok(reply) => return Ok(reply),
                        // The answer may hold a ticket, and the parser's message may quote it.
                        Err(_) => {
                            return Err(Error::Transport(
                                "the Hub's answer is none to a bulk request".into(),
                            ));
                        }
                    },
                    Err(error) => format!("the Hub did not answer: {error}"),
                };
                if since.elapsed() + ASK_AGAIN > HUB_PATIENCE {
                    return Err(Error::Transport(failed));
                }
                tokio::time::sleep(ASK_AGAIN).await;
            }
        })
    })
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
    ask: Ask,
    hub_key: HubKey,
    identity: tokio::sync::Mutex<Option<(Identity, Instant)>>,
    out: Shelf,
    incoming: Shelf,
    /// Answers the peers that dial in.
    server: Arc<Server>,
    /// The end of each offered artifact.
    offers: Mutex<HashMap<String, AbortHandle>>,
}

impl Lane {
    /// The lane of node `node`, with its files under the agent's state folder `state`.
    #[must_use]
    pub fn new(node: &str, ask: Ask, hub_key: HubKey, state: &Path) -> Arc<Self> {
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
            ask,
            hub_key,
            identity: tokio::sync::Mutex::default(),
            out,
            incoming: Shelf::new(transfers.join("in")),
            offers: Mutex::default(),
        })
    }

    /// What this node stages for others.
    #[must_use]
    pub const fn staged(&self) -> &Shelf {
        &self.out
    }

    /// What this node receives.
    #[must_use]
    pub const fn received(&self) -> &Shelf {
        &self.incoming
    }

    /// Stages the file at `path`, which `stored` describes, as artifact `name`. The file moves into the lane's folder,
    /// on the same disk, and is immutable from then on. It takes the place of what an earlier run of the order staged.
    ///
    /// # Errors
    /// [`Error::Local`]. Nothing stays staged then.
    pub fn stage(&self, name: &str, path: &Path, stored: &Stored) -> Result<(), Error> {
        self.sweep();
        let draft = self.out.draft(name)?;
        std::fs::rename(path, draft.path())
            .map_err(|e| Error::Local(format!("stage {}: {e}", path.display())))?;
        draft.seal(stored)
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

    /// This node's certificate, over a key that never leaves this process.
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
        let identity = match self.ask(request).await.map_err(|e| e.to_string())? {
            Reply::Certificate { certificate, root } => key.certified(&certificate, &root)?,
            _ => return Err("the Hub answered no certificate".into()),
        };
        *held = Some((identity.clone(), Instant::now()));
        Ok(identity)
    }

    /// Checks a ticket with the pinned key.
    ///
    /// # Errors
    /// [`code::HUB_KEY_MISSING`] when this node pinned no key, or the ticket is not valid.
    pub fn verify(&self, SignedTicket(ticket): &SignedTicket) -> Result<Verified, Error> {
        Verified::check(ticket, self.hub_key.get().as_ref(), orbit_bulk::now())
    }

    async fn ask(&self, request: Request) -> Result<Reply, Error> {
        match (self.ask)(request).await? {
            Reply::Refused { code, message } => Err(Error::Refused { code, message }),
            reply => Ok(reply),
        }
    }

    async fn hub_ticket(&self, artifact: &str, direction: Direction) -> Result<Verified, Error> {
        let request = Request::Ticket {
            artifact: artifact.to_owned(),
            direction,
        };
        let ticket = match self.ask(request).await? {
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

    /// Receives what another node staged into a file of this node, resuming where a run the agent's restart cut off
    /// stopped. The file stays until [`Self::discard`].
    ///
    /// # Errors
    /// The ticket is not for this transfer, or the transfer failed, which leaves nothing here.
    pub fn receive(
        &self,
        ticket: &SignedTicket,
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
        self.receive_file(&ticket, expected, limit)
    }

    fn receive_file(
        &self,
        ticket: &Verified,
        expected: &Stored,
        limit: Duration,
    ) -> Result<PathBuf, Error> {
        ticket.admits(&expected.sha256, expected.bytes)?;
        self.sweep();
        let received = (|| {
            let mut sink = self
                .incoming
                .incoming(&ticket.artifact_id, expected.clone())?;
            // `bulk.fetch` brought all of it: opening it checked every byte, and the source may have dropped its copy.
            if sink.offset() == expected.bytes {
                sink.finish()?;
                return Ok(sink.path());
            }
            Self::run(limit, self.pull(ticket, expected, sink)).map(|sink| sink.path())
        })();
        // The order answers this failure for good: no later run comes back for the blocks that did arrive.
        if received.is_err() {
            self.discard(&ticket.artifact_id);
        }
        received
    }

    /// Downloads artifact `name` that the Hub keeps for this node into a file of this node. The file stays until
    /// [`Self::discard`].
    ///
    /// # Errors
    /// The Hub keeps no such artifact or another one, or the transfer failed, which leaves nothing here.
    pub fn download(
        &self,
        name: &str,
        expected: &Stored,
        limit: Duration,
    ) -> Result<PathBuf, Error> {
        let started = Instant::now();
        let ticket = Self::run(limit, self.hub_ticket(name, Direction::Download))?;
        self.receive_file(&ticket, expected, limit.saturating_sub(started.elapsed()))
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

    /// Removes a received artifact, whole or not, once its order used it or gave it up.
    pub fn discard(&self, name: &str) {
        if let Err(error) = self.incoming.remove(name) {
            tracing::warn!(%error, "remove a received artifact");
        }
    }

    /// Checks that `ticket` offers an artifact this node staged.
    ///
    /// # Errors
    /// The ticket is not this node's to serve, or the artifact is not staged.
    pub fn check_offer(&self, ticket: &SignedTicket) -> Result<Verified, Error> {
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

    /// Runs `ended` once the ticket expires. Until then its destination may dial in.
    pub fn offer(&self, ticket: &Verified, ended: impl FnOnce() + Send + 'static) {
        let left = u64::try_from(ticket.expires_at - orbit_bulk::now()).unwrap_or(0);
        let end = orbit_bulk::runtime().spawn(async move {
            tokio::time::sleep(Duration::from_secs(left)).await;
            let _ = tokio::task::spawn_blocking(ended).await;
        });
        let earlier = self
            .offers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(ticket.artifact_id.clone(), end.abort_handle());
        if let Some(earlier) = earlier {
            earlier.abort();
        }
    }

    /// Forgets the end of an offered artifact. A transfer that runs goes on.
    pub fn stop_offer(&self, artifact: &str) {
        let end = self
            .offers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(artifact);
        if let Some(end) = end {
            end.abort();
        }
    }

    /// Serves this node's staged artifacts on `listener` until it ends, and says why it did. Runs on the lane's runtime.
    /// A node without a pinned key takes no ticket.
    pub async fn listen(self: Arc<Self>, listener: std::net::TcpListener) -> String {
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(listener) => listener,
            Err(error) => return format!("open the bulk listener: {error}"),
        };
        let lane = Arc::clone(&self);
        Arc::clone(&self.server)
            .listen(listener, move || {
                let lane = Arc::clone(&lane);
                async move { lane.identity().await }
            })
            .await;
        "the bulk listener ended".into()
    }
}

/// A small fleet for tests: a root CA and the Hub's signing key, and a lane for each node whose Hub they stand in for.
#[cfg(test)]
pub(crate) mod fixtures {
    use std::net::SocketAddr;

    use ed25519_dalek::SigningKey;
    use orbit_bulk::ticket::{Kind, Ticket};
    use rcgen::{
        BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
        SubjectPublicKeyInfo,
    };

    use super::*;

    pub(crate) struct Fleet {
        root: String,
        issuer: Arc<Issuer<'static, KeyPair>>,
        pub(crate) hub: SigningKey,
    }

    impl Fleet {
        pub(crate) fn new() -> Self {
            let key = KeyPair::generate().unwrap();
            let mut params = CertificateParams::default();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let root = params.self_signed(&key).unwrap().pem();
            Self {
                root,
                issuer: Arc::new(Issuer::new(params, key)),
                hub: SigningKey::from_bytes(&[4; 32]),
            }
        }

        pub(crate) fn hub_key(&self) -> [u8; 32] {
            self.hub.verifying_key().to_bytes()
        }

        /// Node `node`'s lane under `state`, which pinned `pinned`. The Hub certifies it and answers `ticket` for every
        /// artifact of its store.
        pub(crate) fn lane(
            &self,
            node: &str,
            state: &Path,
            pinned: Option<[u8; 32]>,
            ticket: Option<SignedTicket>,
        ) -> Arc<Lane> {
            let (root, issuer) = (self.root.clone(), Arc::clone(&self.issuer));
            let name = Principal::Node(node.to_owned()).dns_name();
            let ask: Ask = Box::new(move |request| {
                let reply = match request {
                    Request::Certify { public_key } => {
                        let mut leaf = CertificateParams::new(vec![name.clone()]).unwrap();
                        leaf.extended_key_usages = vec![
                            ExtendedKeyUsagePurpose::ServerAuth,
                            ExtendedKeyUsagePurpose::ClientAuth,
                        ];
                        let public = SubjectPublicKeyInfo::from_pem(&public_key).unwrap();
                        Reply::Certificate {
                            certificate: leaf.signed_by(&public, &*issuer).unwrap().pem(),
                            root: root.clone(),
                        }
                    }
                    Request::Ticket { .. } => match &ticket {
                        Some(ticket) => Reply::Ticket {
                            ticket: ticket.clone(),
                        },
                        None => Reply::Refused {
                            code: code::MISSING.into(),
                            message: "the Hub keeps no such artifact".into(),
                        },
                    },
                };
                Box::pin(std::future::ready(Ok(reply)))
            });
            Lane::new(node, ask, HubKey::new(pinned), state)
        }

        /// The ticket that moves `stored` from node `a` at `at` to node `b`.
        pub(crate) fn ticket(&self, name: &str, stored: &Stored, at: &[SocketAddr]) -> Ticket {
            let now = orbit_bulk::now();
            Ticket {
                v: Ticket::version(),
                ticket_id: format!("ticket-{name}"),
                artifact_id: name.into(),
                kind: Kind::InstanceExport,
                mode: Mode::PeerPull,
                write_once: false,
                source: Principal::Node("a".into()),
                dest: Principal::Node("b".into()),
                sha256: Some(stored.sha256.clone()),
                max_bytes: stored.bytes,
                issued_at: now,
                expires_at: now + 600,
                peer_endpoints: at.to_vec(),
            }
        }

        pub(crate) fn signed(&self, ticket: &Ticket) -> SignedTicket {
            SignedTicket(ticket.sign(&self.hub))
        }
    }

    /// Stages `bytes` as artifact `name` of `lane`, from a file the way an export leaves it.
    pub(crate) fn stage(lane: &Lane, dir: &Path, name: &str, bytes: &[u8]) -> Stored {
        let file = dir.join("export");
        std::fs::write(&file, bytes).unwrap();
        let stored = Stored::of(&mut File::open(&file).unwrap(), bytes.len() as u64).unwrap();
        lane.stage(name, &file, &stored).unwrap();
        assert!(!file.exists(), "the export moved");
        stored
    }

    /// Serves `lane`'s staged artifacts on a free loopback port.
    pub(crate) fn serve(lane: &Arc<Lane>) -> SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        orbit_bulk::runtime().spawn(Arc::clone(lane).listen(listener));
        address
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::fixtures::{Fleet, serve, stage};

    const LIMIT: Duration = Duration::from_secs(20);

    fn content(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 31 / 7 % 251) as u8).collect()
    }

    /// Two nodes that pinned the Hub's key move an export from one to the other, and the order that uses it finds it there
    /// after the source dropped its copy.
    #[test]
    fn a_staged_export_reaches_the_ticket_s_destination() {
        let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
        let key = Some(fleet.hub_key());
        let a = fleet.lane("a", &dir.path().join("a"), key, None);
        let b = fleet.lane("b", &dir.path().join("b"), key, None);
        let bytes = content(9_000_000);
        let stored = stage(&a, dir.path(), "transfer-1", &bytes);
        let ticket = fleet.signed(&fleet.ticket("transfer-1", &stored, &[serve(&a)]));
        a.check_offer(&ticket).unwrap();

        let (log, logging) = crate::test_bus::logs();
        let path = b.receive(&ticket, &stored, LIMIT).unwrap();
        drop(logging);
        // Whoever looks into a transfer finds it by its name, which the live proof of a transfer reads too.
        let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
        let done = logged
            .lines()
            .find(|line| line.contains("bulk download done"));
        assert!(done.unwrap().contains("transfer-1"), "{logged}");
        assert!(std::fs::read(path).unwrap() == bytes);
        a.staged().remove("transfer-1").unwrap();
        let path = b.receive(&ticket, &stored, LIMIT).unwrap();
        assert!(std::fs::read(path).unwrap() == bytes);
        b.discard("transfer-1");
        assert!(b.received().names().unwrap().is_empty());
    }

    /// Neither end moves a byte for a ticket it cannot check: without a pin, or with another Hub's. The refusal never
    /// holds the ticket.
    #[test]
    fn a_missing_or_conflicting_pin_and_a_forged_ticket_move_nothing() {
        let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
        let key = Some(fleet.hub_key());
        let a = fleet.lane("a", &dir.path().join("a"), key, None);
        let stored = stage(&a, dir.path(), "transfer-1", b"export");
        let plain = fleet.ticket("transfer-1", &stored, &[serve(&a)]);
        let signed = fleet.signed(&plain);
        let forged = SignedTicket(plain.sign(&ed25519_dalek::SigningKey::from_bytes(&[5; 32])));
        for (pinned, ticket, code) in [
            (None, &signed, code::HUB_KEY_MISSING),
            (Some([9; 32]), &signed, code::TICKET_INVALID),
            (key, &forged, code::TICKET_INVALID),
        ] {
            let b = fleet.lane("b", &dir.path().join("b"), pinned, None);
            let error = b.receive(ticket, &stored, LIMIT).unwrap_err();
            assert_eq!(error.code(), Some(code));
            assert!(!format!("{error} {error:?}").contains(&ticket.0));
            assert!(b.received().names().unwrap().is_empty());
        }
        assert_eq!(
            a.check_offer(&forged).unwrap_err().code(),
            Some(code::TICKET_INVALID)
        );
    }

    /// A source that goes away for good leaves no half of an export on the destination, though blocks arrived before.
    #[test]
    fn an_interrupted_transfer_leaves_no_partial_file() {
        use orbit_bulk::session::Block;

        let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
        let key = Some(fleet.hub_key());
        let b = fleet.lane("b", &dir.path().join("b"), key, None);
        let bytes = content(9_000_000);
        let file = dir.path().join("export");
        std::fs::write(&file, &bytes).unwrap();
        let stored = Stored::of(&mut File::open(&file).unwrap(), bytes.len() as u64).unwrap();
        // What a run of the order received before the agent restarted.
        let first = bytes[..orbit_bulk::session::BLOCK].to_vec();
        let mut partial = b.received().incoming("transfer-1", stored.clone()).unwrap();
        partial.accept(Block::new(first)).unwrap();
        drop(partial);
        assert_eq!(b.received().names().unwrap(), ["transfer-1"]);

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let gone = closed.local_addr().unwrap();
        drop(closed);
        let ticket = fleet.signed(&fleet.ticket("transfer-1", &stored, &[gone]));
        let error = b
            .receive(&ticket, &stored, Duration::from_secs(1))
            .unwrap_err();
        assert!(matches!(error, Error::Transport(_)), "{error}");
        assert!(b.received().names().unwrap().is_empty());
    }

    /// A ticket another key signed is refused as such on every way to and from the Hub, and no block reaches the sink.
    #[test]
    fn a_forged_hub_ticket_is_refused_by_name() {
        use orbit_bulk::session::Block;

        struct Untouched;
        impl Sink for Untouched {
            fn offset(&self) -> u64 {
                0
            }
            fn accept(&mut self, _: Block) -> Result<(), Error> {
                panic!("no block is taken")
            }
            fn finish(&mut self) -> Result<(), Error> {
                panic!("nothing is finished")
            }
        }

        let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
        let file = dir.path().join("bundle");
        std::fs::write(&file, b"bundle").unwrap();
        let stored = Stored::of(&mut File::open(&file).unwrap(), 6).unwrap();
        let plain = fleet.ticket("dump-1", &stored, &[]);
        let forged = SignedTicket(plain.sign(&ed25519_dalek::SigningKey::from_bytes(&[5; 32])));
        let b = fleet.lane("b", dir.path(), Some(fleet.hub_key()), Some(forged.clone()));
        for error in [
            b.stream("dump-1", &stored, LIMIT, Untouched).unwrap_err(),
            b.download("dump-1", &stored, LIMIT).unwrap_err(),
            b.upload("dump-1", &file, 9, LIMIT).unwrap_err(),
        ] {
            assert_eq!(error.code(), Some(code::TICKET_INVALID));
            assert!(error.refuses_ticket() && !error.to_string().contains(&forged.0));
        }
        assert!(b.received().names().unwrap().is_empty());
    }

    /// What the Hub keeps for the node is read only with a ticket for that very artifact.
    #[test]
    fn a_hub_download_needs_a_ticket_for_its_artifact() {
        let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
        let stored = Stored {
            sha256: "a".repeat(64),
            bytes: 9,
        };
        let other = fleet.signed(&fleet.ticket("another", &stored, &[]));
        for (ticket, code) in [(None, code::MISSING), (Some(other), code::WRONG_ARTIFACT)] {
            let b = fleet.lane("b", dir.path(), Some(fleet.hub_key()), ticket);
            let error = b.download("seed-1", &stored, LIMIT).unwrap_err();
            assert_eq!(error.code(), Some(code));
            assert!(b.received().names().unwrap().is_empty());
        }
    }

    /// Over the message bus the node asks for its certificate and tickets as over NATS: again while the Hub cannot answer, and a
    /// refusal is the answer. The ticket is in no log.
    #[tokio::test]
    async fn bulk_requests_go_over_the_bus_and_wait_for_the_hub() {
        use crate::test_bus::{Line, logs};
        use orbit_bus_proto::Refusal;

        let (log, _logging) = logs();
        let mut line = Line::start().await;
        let (fleet, dir) = (Fleet::new(), tempfile::tempdir().unwrap());
        let stored = Stored {
            sha256: "a".repeat(64),
            bytes: 9,
        };
        let ticket = fleet.signed(&fleet.ticket("seed-1", &stored, &[]));
        let (asked, signed) = (Arc::new(Mutex::new(Vec::new())), ticket.clone());
        let asks = Arc::clone(&asked);
        let answer = move |request: &[u8]| {
            let mut asked = asks.lock().unwrap();
            asked.push(request.to_vec());
            let refused = |code: &str| Reply::Refused {
                code: code.into(),
                message: "synthetic".into(),
            };
            let reply = match (asked.len(), serde_json::from_slice(request).unwrap()) {
                (1, _) => return Err(Refusal::new("hub.not_ready", "synthetic")),
                (2, _) => refused(UNAVAILABLE),
                (_, Request::Ticket { artifact, .. }) if artifact == "seed-1" => Reply::Ticket {
                    ticket: signed.clone(),
                },
                _ => refused(code::MISSING),
            };
            Ok(serde_json::to_vec(&reply).unwrap())
        };
        line.answer(BULK, answer).await;
        let lane = Lane::new(
            "b",
            over(line.uplink()),
            HubKey::new(Some(fleet.hub_key())),
            dir.path(),
        );
        let got = lane.hub_ticket("seed-1", Direction::Download).await;
        assert_eq!(got.unwrap().artifact_id, "seed-1");
        {
            let asked = asked.lock().unwrap();
            assert_eq!(asked.len(), 3);
            assert!(asked.iter().all(|request| *request == asked[0]));
        }
        let missing = lane.hub_ticket("seed-2", Direction::Download).await;
        assert_eq!(missing.unwrap_err().code(), Some(code::MISSING));
        let logged = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
        assert!(!logged.is_empty() && !logged.contains(&ticket.0));
    }

    #[test]
    fn a_node_pins_the_first_hub_key_and_refuses_another() {
        let key = HubKey::default();
        let (one, two) = ("A".repeat(43), format!("B{}", "A".repeat(42)));
        let error = key
            .pin("short", |_| panic!("a malformed key is not saved"))
            .unwrap_err();
        assert_eq!(error.code(), "hub_key.invalid");
        // A key that was not saved is not pinned either.
        assert!(key.pin(&one, |_| Err("disk full".into())).is_err());
        assert_eq!((key.get(), key.text()), (None, None));

        // What reports the key shares the pin.
        let reporter = key.clone();
        let saved = |text: &str| {
            assert_eq!(text, one);
            Ok(())
        };
        assert_eq!(key.pin(&format!("{one}\n"), saved), Ok(true));
        assert_eq!(key.pin(&one, |_| panic!("it is saved")), Ok(false));
        let error = key
            .pin(&two, |_| panic!("another key is not saved"))
            .unwrap_err();
        assert_eq!(error.code(), "hub_key.mismatch");
        assert_eq!(key.get(), Some([0; 32]));
        assert_eq!(reporter.text(), Some(one));
    }
}
