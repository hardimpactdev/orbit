//! The bulk relay: joins the two connections of one signed ticket and copies bytes between them, for nodes that cannot
//! reach each other directly.
//!
//! It holds no payload beyond two fixed buffers per transfer and writes nothing to disk. It reads from one end only as
//! fast as the other takes the bytes. What it copies is the ends' own mutual TLS, so it sees ciphertext only. It checks
//! each ticket with the Hub's pinned public key and never talks to the Hub: a Hub that restarts disturbs no transfer.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orbit_bulk::identity::{Certificate, Identity, Principal};
use orbit_bulk::net::{self, BoxIo, HANDSHAKE, Io};
use orbit_bulk::rendezvous::{Join, MEET, Reply, Side};
use orbit_bulk::ticket::{Mode, Verified};
use orbit_bulk::{Error, code};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

/// The connections it holds, sources that wait for a destination included.
const CONNECTIONS: usize = 512;
/// The transfers it copies at once.
const TRANSFERS: usize = 32;
/// The bytes in memory per direction of one transfer.
const BUFFER: usize = 256 * 1024;
/// How long a transfer may go without a byte in either direction. A long download is silent in the other one.
const IDLE: Duration = Duration::from_secs(120);

/// What the relay needs to run, as `orbit-hub bulk-relay-config` prints it.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Config {
    /// The relay's certificate and PKCS #8 key, and the Fleet Root CA certificate, all PEM.
    pub certificate: String,
    pub key: String,
    pub root: String,
    /// The Hub's ed25519 public key, unpadded base64url.
    pub hub_public_key: String,
}

/// Whom the relay serves. A server that runs one keeps it in step with its own directory ([`Relay::enforce`]).
#[derive(Debug, Clone, Default)]
pub struct Rules {
    /// The Hub's ed25519 public keys that sign tickets.
    pub hub_keys: BTreeSet<[u8; 32]>,
    /// The nodes that transfer; none lets the tickets alone decide.
    pub nodes: Option<BTreeSet<String>>,
    /// SHA-256 of the DER of certificates that prove nothing any more.
    pub revoked_certificates: BTreeSet<[u8; 32]>,
}

/// One connection that presented a good ticket.
#[derive(Clone)]
struct Member {
    source: Principal,
    dest: Principal,
    certificate: [u8; 32],
    signer: [u8; 32],
    /// Tells the connection to end, because the rules do not admit it any more.
    end: CancellationToken,
    /// The connection is gone.
    ended: CancellationToken,
}

impl Rules {
    fn check(&self, member: &Member) -> Result<(), Error> {
        let known = |end: &Principal| match (&self.nodes, end) {
            (Some(nodes), Principal::Node(name)) => nodes.contains(name),
            _ => true,
        };
        if !self.hub_keys.contains(&member.signer) {
            return Err(Error::refused(
                code::TICKET_INVALID,
                "the Hub's key is gone",
            ));
        }
        if self.revoked_certificates.contains(&member.certificate)
            || !known(&member.source)
            || !known(&member.dest)
        {
            return Err(Error::refused(code::WRONG_PEER, "the node was revoked"));
        }
        Ok(())
    }
}

/// Held as long as a connection is.
struct Pass {
    relay: Arc<Relay>,
    id: u64,
    end: CancellationToken,
    _ended: DropGuard,
}

impl Drop for Pass {
    fn drop(&mut self) {
        self.relay.room().members.remove(&self.id);
    }
}

/// A connection that was let in. Its bytes go before its pass does.
struct Guest {
    io: BoxIo,
    pass: Pass,
}

/// A source that waits. `id` tells its own entry from a newer one of the same ticket.
struct Waiting {
    id: u64,
    hand_over: oneshot::Sender<Guest>,
}

#[derive(Default)]
struct Room {
    rules: Rules,
    next: u64,
    members: HashMap<u64, Member>,
    sources: HashMap<String, Waiting>,
}

/// The relay's state: who waits, and how much runs.
pub struct Relay {
    room: Mutex<Room>,
    closed: CancellationToken,
    /// Every connection, from its handshake on.
    tasks: TaskTracker,
    /// Changes whenever a source arrives.
    arrivals: watch::Sender<u64>,
    transfers: Semaphore,
    /// The transfers that began, and the bytes copied from their sources.
    begun: AtomicU64,
    copied: AtomicU64,
}

/// What a relay does now, and did since its start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Sources that wait for their destination.
    pub waiting: usize,
    /// Transfers it copies.
    pub active: usize,
    pub transfers: u64,
    /// The bytes it copied from sources, their TLS included.
    pub bytes: u64,
}

impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Relay").finish_non_exhaustive()
    }
}

impl Relay {
    #[must_use]
    pub fn new(rules: Rules) -> Arc<Self> {
        let room = Room {
            rules,
            ..Room::default()
        };
        Arc::new(Self {
            room: Mutex::new(room),
            closed: CancellationToken::new(),
            tasks: TaskTracker::new(),
            arrivals: watch::Sender::new(0),
            transfers: Semaphore::new(TRANSFERS),
            begun: AtomicU64::new(0),
            copied: AtomicU64::new(0),
        })
    }

    pub fn stats(&self) -> Stats {
        Stats {
            waiting: self.room().sources.len(),
            active: TRANSFERS - self.transfers.available_permits(),
            transfers: self.begun.load(Ordering::Relaxed),
            bytes: self.copied.load(Ordering::Relaxed),
        }
    }

    /// Serves by `rules` from now on. Every connection they do not admit is told to end; each answered token is cancelled
    /// once its connection is gone.
    pub fn enforce(&self, rules: Rules) -> Vec<CancellationToken> {
        let mut room = self.room();
        room.rules = rules;
        room.members
            .values()
            .filter(|member| room.rules.check(member).is_err())
            .map(|member| {
                member.end.cancel();
                member.ended.clone()
            })
            .collect()
    }

    /// Ends every connection, and takes no new one.
    pub fn close(&self) {
        self.closed.cancel();
        self.tasks.close();
    }

    /// Waits until every connection of a closed relay is gone.
    pub async fn ended(&self) {
        self.tasks.wait().await;
    }

    /// Serves `listener` until it fails.
    pub async fn listen(self: Arc<Self>, listener: TcpListener, identity: Identity) {
        net::serve(listener, CONNECTIONS, move |stream| {
            let (relay, identity) = (Arc::clone(&self), identity.clone());
            let running = self.tasks.token();
            async move {
                let joined = async {
                    let (io, peer) = net::accept_secure(stream, &identity).await?;
                    relay.admit(Box::new(io), &peer).await
                };
                if let Some(Err(error)) = relay.closed.run_until_cancelled(joined).await {
                    tracing::info!(%error, "relay connection ended");
                }
                drop(running);
            }
        })
        .await;
    }

    fn room(&self) -> std::sync::MutexGuard<'_, Room> {
        self.room
            .lock()
            .expect("the relay's room lock is not poisoned")
    }

    /// Checks `text` with each of the Hub's keys and answers the one that signed it.
    fn check(&self, text: &str) -> Result<(Verified, [u8; 32]), Error> {
        let keys = self.room().rules.hub_keys.clone();
        let mut refused = Error::refused(code::TICKET_INVALID, "no key of the Hub is known");
        for key in keys {
            match Verified::check(text, &key, orbit_bulk::now()) {
                Ok(ticket) => return Ok((ticket, key)),
                Err(error) if error.code() == Some(code::TICKET_INVALID) => refused = error,
                Err(error) => return Err(error),
            }
        }
        Err(refused)
    }

    /// Lets a connection in when the rules admit it, under the lock that changes them.
    fn enter(
        self: &Arc<Self>,
        ticket: &Verified,
        signer: [u8; 32],
        certificate: &Certificate,
    ) -> Result<Pass, Error> {
        let member = Member {
            source: ticket.source.clone(),
            dest: ticket.dest.clone(),
            certificate: Sha256::digest(certificate).into(),
            signer,
            end: CancellationToken::new(),
            ended: CancellationToken::new(),
        };
        let mut room = self.room();
        room.rules.check(&member)?;
        room.next += 1;
        let id = room.next;
        room.members.insert(id, member.clone());
        Ok(Pass {
            relay: Arc::clone(self),
            id,
            end: member.end,
            _ended: member.ended.drop_guard(),
        })
    }

    /// Checks who joins which transfer before anything is copied.
    async fn admit(self: &Arc<Self>, mut io: BoxIo, peer: &[Certificate]) -> Result<(), Error> {
        let join: Join = net::receive(&mut *io, HANDSHAKE).await?;
        let checked = self.check(&join.ticket).and_then(|(ticket, signer)| {
            let end = match join.side {
                Side::Source => &ticket.source,
                Side::Dest => &ticket.dest,
            };
            if ticket.mode != Mode::PeerPull {
                return Err(Error::refused(
                    code::WRONG_DIRECTION,
                    "a relay joins only two nodes",
                ));
            }
            let [certificate] = peer else {
                return Err(Error::refused(code::WRONG_PEER, "no single certificate"));
            };
            if !end.presented(Some(peer)) {
                return Err(Error::refused(
                    code::WRONG_PEER,
                    "the ticket names another node",
                ));
            }
            let pass = self.enter(&ticket, signer, certificate)?;
            Ok((ticket, pass))
        });
        let joined = match (checked, join.side) {
            (Err(error), _) => Err((io, error)),
            (Ok((ticket, pass)), side) => {
                let guest = Guest { io, pass };
                let joined = match side {
                    Side::Source => self.park(guest, &ticket).await,
                    Side::Dest => self.meet(guest, &ticket).await,
                };
                // Telling a slow end why holds up no change of the rules.
                joined.map_err(|(guest, error)| (guest.io, error))
            }
        };
        let Err((mut io, error)) = joined else {
            return Ok(());
        };
        if let Error::Refused { code, message } = &error {
            let refusal = Reply::Refused {
                code: code.clone(),
                message: message.clone(),
            };
            let _ = net::send(&mut *io, &refusal).await;
            let _ = io.shutdown().await;
        }
        Err(error)
    }

    /// Holds a source until its destination arrives, then copies. A newer source of the same ticket takes its place.
    async fn park(&self, mut source: Guest, ticket: &Verified) -> Result<(), (Guest, Error)> {
        let (hand_over, arrives) = oneshot::channel();
        let id = {
            let mut room = self.room();
            room.next += 1;
            let id = room.next;
            room.sources
                .insert(ticket.ticket_id.clone(), Waiting { id, hand_over });
            id
        };
        self.arrivals.send_modify(|n| *n = n.wrapping_add(1));
        let left = u64::try_from(ticket.expires_at - orbit_bulk::now()).unwrap_or(0);
        let mut early = [0; 1];
        let arrived = tokio::select! {
            biased;
            () = source.pass.end.cancelled() => Err("the connection was revoked"),
            arrived = arrives => arrived.map_err(|_| "a newer connection took its place"),
            // A waiting source sends nothing, so any answer here is its end.
            _ = source.io.read(&mut early) => Err("the source left"),
            () = tokio::time::sleep(Duration::from_secs(left)) => Err("the ticket expired"),
        };
        {
            let mut room = self.room();
            if room
                .sources
                .get(&ticket.ticket_id)
                .is_some_and(|w| w.id == id)
            {
                room.sources.remove(&ticket.ticket_id);
            }
        }
        match arrived {
            Ok(dest) => {
                let ends = [source.pass.end.clone(), dest.pass.end.clone()];
                tokio::select! {
                    biased;
                    () = ends[0].cancelled() => Ok(()),
                    () = ends[1].cancelled() => Ok(()),
                    copied = self.copy(source, dest, ticket) => copied,
                }
            }
            Err(why) => Err((source, Error::Transport(why.into()))),
        }
    }

    /// Hands a destination to its waiting source, which may still be on its way back after a lost connection.
    async fn meet(&self, dest: Guest, ticket: &Verified) -> Result<(), (Guest, Error)> {
        let mut arrivals = self.arrivals.subscribe();
        let deadline = Instant::now() + MEET;
        let mut dest = dest;
        loop {
            arrivals.mark_unchanged();
            let source = self.room().sources.remove(&ticket.ticket_id);
            if let Some(source) = source {
                match source.hand_over.send(dest) {
                    Ok(()) => return Ok(()),
                    // It left in this very moment.
                    Err(back) => dest = back,
                }
                continue;
            }
            let arrived = tokio::time::timeout_at(deadline, arrivals.changed());
            let Some(arrived) = dest.pass.end.run_until_cancelled(arrived).await else {
                let gone = Error::Transport("the connection was revoked".into());
                return Err((dest, gone));
            };
            if arrived.is_err() {
                let absent = Error::refused(code::BUSY, "the source is not at the relay");
                return Err((dest, absent));
            }
        }
    }

    /// Tells both ends they met, then copies until one closes.
    async fn copy(
        &self,
        mut source: Guest,
        mut dest: Guest,
        ticket: &Verified,
    ) -> Result<(), (Guest, Error)> {
        let Ok(_slot) = self.transfers.try_acquire() else {
            let busy = || Error::refused(code::BUSY, "every relay slot is in use");
            let refusal = Reply::Refused {
                code: code::BUSY.into(),
                message: "every relay slot is in use".into(),
            };
            let _ = net::send(&mut *dest.io, &refusal).await;
            return Err((source, busy()));
        };
        let mut told = net::send(&mut *source.io, &Reply::Joined).await;
        if told.is_ok() {
            told = net::send(&mut *dest.io, &Reply::Joined).await;
        }
        if let Err(error) = told {
            return Err((source, error));
        }
        // The payload, the ends' block headers and their TLS records: under 1 % and a handshake more than the cap.
        let cap = ticket
            .max_bytes
            .saturating_add(ticket.max_bytes / 64)
            .saturating_add(1 << 20);
        self.begun.fetch_add(1, Ordering::Relaxed);
        match splice(source.io, dest.io, cap, &self.copied).await {
            Ok(bytes) => {
                tracing::info!(ticket = %ticket.ticket_id, artifact = %ticket.artifact_id, bytes, "relayed a transfer");
            }
            Err(error) => {
                tracing::info!(ticket = %ticket.ticket_id, %error, "a relayed transfer ended early");
            }
        }
        Ok(())
    }
}

/// Copies between both ends, up to `cap` bytes from the source, until one closes or nothing moves for [`IDLE`].
/// Adds what the source sent to `copied`.
async fn splice(
    source: impl Io,
    dest: impl Io,
    cap: u64,
    copied: &AtomicU64,
) -> std::io::Result<u64> {
    let (from_source, to_source) = tokio::io::split(source);
    let (from_dest, to_dest) = tokio::io::split(dest);
    let moved = Mutex::new(Instant::now());
    let answered = AtomicU64::new(0);
    let stalled = async {
        loop {
            let last = *moved.lock().expect("the activity lock is not poisoned");
            if last.elapsed() >= IDLE {
                return;
            }
            tokio::time::sleep_until(last + IDLE).await;
        }
    };
    tokio::select! {
        sent = pipe(from_source, to_dest, cap, &moved, copied) => sent,
        // The destination sends its handshake and one offset.
        sent = pipe(from_dest, to_source, 1 << 20, &moved, &answered) => sent,
        () = stalled => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "both ends stalled")),
    }
}

/// Copies up to `cap` bytes with one fixed buffer and notes in `moved` when bytes did. The next read waits until the last
/// bytes were taken: that is the backpressure.
async fn pipe(
    mut from: impl tokio::io::AsyncRead + Unpin,
    mut to: impl tokio::io::AsyncWrite + Unpin,
    cap: u64,
    moved: &Mutex<Instant>,
    total: &AtomicU64,
) -> std::io::Result<u64> {
    let mut buffer = vec![0; BUFFER];
    let mut copied = 0;
    loop {
        let n = from.read(&mut buffer).await?;
        if n == 0 {
            let _ = to.shutdown().await;
            return Ok(copied);
        }
        copied += n as u64;
        if copied > cap {
            return Err(std::io::Error::other(
                "the transfer passed its ticket's size",
            ));
        }
        to.write_all(&buffer[..n]).await?;
        to.flush().await?;
        total.fetch_add(n as u64, Ordering::Relaxed);
        *moved.lock().expect("the activity lock is not poisoned") = Instant::now();
    }
}

/// The relay's identity and the Hub key of `config`.
///
/// # Errors
/// A part is malformed.
pub fn load(config: &Config) -> anyhow::Result<(Identity, [u8; 32])> {
    use anyhow::Context as _;
    use base64::Engine as _;
    let identity = Identity::from_pem(&config.certificate, &config.key, &config.root)
        .map_err(anyhow::Error::msg)?;
    let hub_key = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&config.hub_public_key)
        .ok()
        .and_then(|key| key.try_into().ok())
        .context("hub_public_key is not a 32-byte base64url key")?;
    Ok((identity, hub_key))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The destination of a long download sends nothing after its offset. Only silence in both directions ends it.
    #[tokio::test(start_paused = true)]
    async fn a_download_outlives_the_silence_of_its_other_direction() {
        let ((mut source, near), (far, mut dest)) = (tokio::io::duplex(64), tokio::io::duplex(64));
        let relayed =
            tokio::spawn(async move { splice(near, far, 1000, &AtomicU64::new(0)).await });
        let mut byte = [0; 1];
        for sent in 0..5 {
            tokio::time::sleep(IDLE * 2 / 3).await;
            source.write_all(&[sent]).await.unwrap();
            dest.read_exact(&mut byte).await.unwrap();
            assert_eq!(byte, [sent]);
        }
        let idle = Instant::now();
        let error = relayed.await.unwrap().unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert_eq!(idle.elapsed().as_secs(), IDLE.as_secs());
    }
}
