//! The bulk relay: joins the two connections of one signed ticket and copies bytes between them, for nodes that cannot
//! reach each other directly.
//!
//! It holds no payload beyond two fixed buffers per transfer and writes nothing to disk. It reads from one end only as
//! fast as the other takes the bytes. What it copies is the ends' own mutual TLS, so it sees ciphertext only. It checks
//! each ticket with the Hub's pinned public key and never talks to the Hub: a Hub that restarts disturbs no transfer.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use orbit_bulk::identity::Identity;
use orbit_bulk::net::{self, BoxIo, HANDSHAKE, Io};
use orbit_bulk::rendezvous::{Join, MEET, Reply, Side};
use orbit_bulk::ticket::{Mode, Verified};
use orbit_bulk::{Error, code};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, oneshot, watch};
use tokio::time::Instant;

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

/// A source that waits. `id` tells its own entry from a newer one of the same ticket.
struct Waiting {
    id: u64,
    hand_over: oneshot::Sender<BoxIo>,
}

#[derive(Default)]
struct Room {
    next: u64,
    sources: HashMap<String, Waiting>,
}

/// The relay's state: who waits, and how much runs.
pub struct Relay {
    hub_key: [u8; 32],
    room: Mutex<Room>,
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

impl Relay {
    #[must_use]
    pub fn new(hub_key: [u8; 32]) -> Arc<Self> {
        Arc::new(Self {
            hub_key,
            room: Mutex::default(),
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

    /// Serves `listener` until it fails.
    pub async fn listen(self: Arc<Self>, listener: TcpListener, identity: Identity) {
        net::serve(listener, CONNECTIONS, move |stream| {
            let (relay, identity) = (Arc::clone(&self), identity.clone());
            async move {
                let joined = async {
                    let (io, peer) = net::accept_secure(stream, &identity).await?;
                    relay.admit(Box::new(io), &peer).await
                };
                if let Err(error) = joined.await {
                    tracing::info!(%error, "relay connection ended");
                }
            }
        })
        .await;
    }

    fn room(&self) -> std::sync::MutexGuard<'_, Room> {
        self.room
            .lock()
            .expect("the relay's room lock is not poisoned")
    }

    /// Checks who joins which transfer before anything is copied.
    async fn admit(
        &self,
        mut io: BoxIo,
        peer: &[orbit_bulk::identity::Certificate],
    ) -> Result<(), Error> {
        let join: Join = net::receive(&mut *io, HANDSHAKE).await?;
        let checked =
            Verified::check(&join.ticket, &self.hub_key, orbit_bulk::now()).and_then(|ticket| {
                let end = match join.side {
                    Side::Source => &ticket.source,
                    Side::Dest => &ticket.dest,
                };
                if ticket.mode != Mode::PeerPull {
                    Err(Error::refused(
                        code::WRONG_DIRECTION,
                        "a relay joins only two nodes",
                    ))
                } else if !end.presented(Some(peer)) {
                    Err(Error::refused(
                        code::WRONG_PEER,
                        "the ticket names another node",
                    ))
                } else {
                    Ok(ticket)
                }
            });
        let joined = match (checked, join.side) {
            (Err(error), _) => Err((io, error)),
            (Ok(ticket), Side::Source) => self.park(io, &ticket).await,
            (Ok(ticket), Side::Dest) => self.meet(io, &ticket).await,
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
    async fn park(&self, mut source: BoxIo, ticket: &Verified) -> Result<(), (BoxIo, Error)> {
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
            arrived = arrives => arrived.map_err(|_| "a newer connection took its place"),
            // A waiting source sends nothing, so any answer here is its end.
            _ = source.read(&mut early) => Err("the source left"),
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
            Ok(dest) => self.copy(source, dest, ticket).await,
            Err(why) => Err((source, Error::Transport(why.into()))),
        }
    }

    /// Hands a destination to its waiting source, which may still be on its way back after a lost connection.
    async fn meet(&self, dest: BoxIo, ticket: &Verified) -> Result<(), (BoxIo, Error)> {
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
            if tokio::time::timeout_at(deadline, arrivals.changed())
                .await
                .is_err()
            {
                let absent = Error::refused(code::BUSY, "the source is not at the relay");
                return Err((dest, absent));
            }
        }
    }

    /// Tells both ends they met, then copies until one closes.
    async fn copy(
        &self,
        mut source: BoxIo,
        mut dest: BoxIo,
        ticket: &Verified,
    ) -> Result<(), (BoxIo, Error)> {
        let Ok(_slot) = self.transfers.try_acquire() else {
            let busy = || Error::refused(code::BUSY, "every relay slot is in use");
            let refusal = Reply::Refused {
                code: code::BUSY.into(),
                message: "every relay slot is in use".into(),
            };
            let _ = net::send(&mut *dest, &refusal).await;
            return Err((source, busy()));
        };
        let mut told = net::send(&mut *source, &Reply::Joined).await;
        if told.is_ok() {
            told = net::send(&mut *dest, &Reply::Joined).await;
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
        match splice(source, dest, cap, &self.copied).await {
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
