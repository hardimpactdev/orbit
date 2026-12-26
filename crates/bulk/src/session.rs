//! One transfer over one connection. The end that dialed says what it wants, the other checks the ticket, both agree on
//! the artifact's size and digest, and the source sends blocks from the offset the destination asks for.
//!
//! ```text
//! dialer                                  listener
//! Open::Pull{ticket}                  ->
//!                                     <-  Reply::Artifact{sha256, bytes}     (or Refused)
//! Start{offset}                       ->
//!                                     <-  block, block, ...
//!
//! Open::Push{ticket, sha256, bytes}   ->
//!                                     <-  Reply::Start{offset}               (or Refused)
//! block, block, ...                   ->
//!                                     <-  Reply::Stored                      (or Refused)
//! ```
//!
//! A block is its length (4 bytes), its BLAKE3 digest (32 bytes) and [`BLOCK`] bytes, fewer only for the last one. It
//! is the checkpoint: the destination accepts it whole or not at all.

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::time::Duration;

use rustls::pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::mpsc;

use crate::identity::Principal;
use crate::net::{HANDSHAKE, Io, receive, send, within};
use crate::staging::Stored;
use crate::ticket::{Mode, Verified};
use crate::{Error, code};

/// The bytes of one block, and so the distance between two checkpoints.
pub const BLOCK: usize = 4 << 20;
/// How long one block may take to cross, or the other end to take it off the wire.
const STALL: Duration = Duration::from_secs(60);
/// How long the end that stores an upload may take to answer after the last block: it syncs the file.
const STORE: Duration = Duration::from_secs(120);

/// One checkpointed piece of an artifact.
#[derive(Debug)]
pub struct Block {
    pub bytes: Vec<u8>,
    pub hash: blake3::Hash,
}

impl Block {
    #[must_use]
    pub fn new(bytes: Vec<u8>) -> Self {
        let hash = blake3::hash(&bytes);
        Self { bytes, hash }
    }

    /// The length of the block at `offset` of an artifact of `total` bytes; 0 at its end.
    #[must_use]
    pub fn length(offset: u64, total: u64) -> usize {
        usize::try_from(total.saturating_sub(offset)).map_or(BLOCK, |left| left.min(BLOCK))
    }
}

/// Where an artifact's blocks go. The calls block, so they run on a blocking thread.
pub trait Sink: Send + 'static {
    /// How many bytes it holds for good. A new connection continues there.
    fn offset(&self) -> u64;
    /// Takes the next block. Once this returns, [`Self::offset`] counts it.
    ///
    /// # Errors
    /// The block could not be kept.
    fn accept(&mut self, block: Block) -> Result<(), Error>;
    /// Every block arrived: checks and completes the artifact.
    ///
    /// # Errors
    /// The whole is not what was announced, or it could not be completed.
    fn finish(&mut self) -> Result<(), Error>;
}

impl Sink for Box<dyn Sink> {
    fn offset(&self) -> u64 {
        (**self).offset()
    }
    fn accept(&mut self, block: Block) -> Result<(), Error> {
        (**self).accept(block)
    }
    fn finish(&mut self) -> Result<(), Error> {
        (**self).finish()
    }
}

/// What the listening end holds and takes. Its calls touch files, so they run on a blocking thread.
pub trait Depot: Send + Sync + 'static {
    /// Opens the artifact a checked ticket may read.
    ///
    /// # Errors
    /// It is not here.
    fn source(&self, ticket: &Verified) -> Result<(File, Stored), Error>;
    /// Opens the destination of an upload of `stored` a checked ticket may write.
    ///
    /// # Errors
    /// It takes no such upload.
    fn sink(&self, ticket: &Verified, stored: &Stored) -> Result<Box<dyn Sink>, Error>;
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Open {
    Pull { ticket: String },
    Push { ticket: String, artifact: Stored },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Reply {
    Artifact(Stored),
    Start { offset: u64 },
    Stored,
    Refused { code: String, message: String },
}

#[derive(Debug, Serialize, Deserialize)]
struct Start {
    offset: u64,
}

fn unexpected() -> Error {
    Error::Transport("the other end broke the protocol".into())
}

fn refusal(reply: Reply) -> Error {
    match reply {
        Reply::Refused { code, message } => Error::Refused { code, message },
        _ => unexpected(),
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or_else(|e| Err(Error::Local(format!("a bulk file task ended: {e}"))))
}

/// Sends the blocks of `file` from `offset` to `total`. One block is read ahead while another is on the wire.
async fn send_blocks(
    io: &mut (impl Io + ?Sized),
    mut file: File,
    offset: u64,
    total: u64,
) -> Result<(), Error> {
    let (blocks, mut ready) = mpsc::channel::<Block>(1);
    let reader = blocking(move || {
        let io = |e: std::io::Error| Error::Local(format!("read the artifact: {e}"));
        file.seek(SeekFrom::Start(offset)).map_err(io)?;
        let mut at = offset;
        while at < total {
            let mut bytes = vec![0; Block::length(at, total)];
            file.read_exact(&mut bytes).map_err(io)?;
            at += bytes.len() as u64;
            if blocks.blocking_send(Block::new(bytes)).is_err() {
                break;
            }
        }
        Ok(())
    });
    let writer = async {
        while let Some(block) = ready.recv().await {
            let length = u32::try_from(block.bytes.len()).map_err(|_| unexpected())?;
            within(STALL, "send a block", async {
                io.write_all(&length.to_be_bytes()).await?;
                io.write_all(block.hash.as_bytes()).await?;
                io.write_all(&block.bytes).await?;
                io.flush().await
            })
            .await?;
        }
        drop(ready);
        Ok(())
    };
    let (read, written) = tokio::join!(reader, writer);
    written.and(read)
}

/// Receives blocks into `sink` until it holds `total` bytes, then completes it. The sink comes back either way, with
/// every block it accepted. One block is written while the next is on the wire.
async fn receive_blocks<S: Sink>(
    io: &mut (impl Io + ?Sized),
    sink: S,
    total: u64,
) -> (Option<S>, Result<(), Error>) {
    let mut at = sink.offset();
    let (blocks, mut arrived) = mpsc::channel::<Block>(1);
    let writer = tokio::task::spawn_blocking(move || {
        let mut sink = sink;
        while let Some(block) = arrived.blocking_recv() {
            if let Err(error) = sink.accept(block) {
                return (sink, Err(error));
            }
        }
        (sink, Ok(()))
    });
    let network = async {
        while at < total {
            let length = Block::length(at, total);
            let block = within(STALL, "receive a block", async {
                if io.read_u32().await? as usize != length {
                    return Err(std::io::Error::other("a block has the wrong length"));
                }
                let mut hash = [0; 32];
                io.read_exact(&mut hash).await?;
                let mut bytes = vec![0; length];
                io.read_exact(&mut bytes).await?;
                let block = Block::new(bytes);
                if block.hash != blake3::Hash::from_bytes(hash) {
                    return Err(std::io::Error::other("a block does not match its digest"));
                }
                Ok(block)
            })
            .await?;
            at += length as u64;
            // The writer only stops taking blocks when it failed; its error is the one that counts.
            if blocks.send(block).await.is_err() {
                break;
            }
        }
        Ok(())
    }
    .await;
    drop(blocks);
    let (mut sink, written) = match writer.await {
        Ok(done) => done,
        Err(e) => {
            let ended = Error::Local(format!("a bulk file task ended: {e}"));
            return (None, Err(ended));
        }
    };
    if let Err(error) = written.and(network) {
        return (Some(sink), Err(error));
    }
    match tokio::task::spawn_blocking(move || {
        let finished = sink.finish();
        (sink, finished)
    })
    .await
    {
        Ok((sink, finished)) => (Some(sink), finished),
        Err(e) => (
            None,
            Err(Error::Local(format!("a bulk file task ended: {e}"))),
        ),
    }
}

/// Reads the artifact of `ticket` from the other end into `sink`. The caller proved the other end to be the ticket's
/// source and checked that the ticket admits `expected`.
pub(crate) async fn pull<S: Sink>(
    io: &mut (impl Io + ?Sized),
    ticket: &Verified,
    expected: &Stored,
    sink: S,
) -> (Option<S>, Result<(), Error>) {
    let opened = async {
        let ticket = ticket.text().to_owned();
        send(io, &Open::Pull { ticket }).await?;
        match receive(io, HANDSHAKE).await? {
            Reply::Artifact(offered) if offered == *expected => {}
            Reply::Artifact(_) => {
                return Err(Error::refused(
                    code::WRONG_ARTIFACT,
                    "the source holds other content",
                ));
            }
            reply => return Err(refusal(reply)),
        }
        let offset = sink.offset();
        send(io, &Start { offset }).await
    }
    .await;
    match opened {
        Ok(()) => receive_blocks(io, sink, expected.bytes).await,
        Err(error) => (Some(sink), Err(error)),
    }
}

/// Writes `file`, whose content is `artifact`, to the other end. Answers the offset it continued from.
pub(crate) async fn push(
    io: &mut (impl Io + ?Sized),
    ticket: &Verified,
    artifact: &Stored,
    file: File,
) -> Result<u64, Error> {
    let open = Open::Push {
        ticket: ticket.text().to_owned(),
        artifact: artifact.clone(),
    };
    send(io, &open).await?;
    let offset = match receive(io, STALL).await? {
        Reply::Start { offset } if offset <= artifact.bytes => offset,
        reply => return Err(refusal(reply)),
    };
    let sent = send_blocks(io, file, offset, artifact.bytes).await;
    // An end that refuses mid-upload says why before it closes.
    match receive(io, if sent.is_ok() { STORE } else { HANDSHAKE }).await {
        Ok(Reply::Stored) => Ok(offset),
        Ok(reply) => Err(refusal(reply)),
        Err(lost) => Err(sent.err().unwrap_or(lost)),
    }
}

/// Answers one connection as the listening end `me`: checks the ticket and the certificates the other end proved, then
/// sends or takes the artifact.
pub(crate) async fn answer(
    io: &mut (impl Io + ?Sized),
    me: &Principal,
    peer: &[CertificateDer<'_>],
    hub_key: &[u8; 32],
    depot: &std::sync::Arc<dyn Depot>,
) -> Result<(), Error> {
    let open: Open = receive(io, HANDSHAKE).await?;
    match admit(io, open, me, peer, hub_key, depot).await {
        Ok(()) => Ok(()),
        Err(error) => {
            // A failed file here is this end's business: the other learns only that it cannot go on.
            let (code, message) = match &error {
                Error::Refused { code, message } => (code.clone(), message.clone()),
                Error::Transport(_) => return Err(error),
                Error::Local(_) => return Err(error),
            };
            let _ = send(io, &Reply::Refused { code, message }).await;
            let _ = io.shutdown().await;
            Err(error)
        }
    }
}

async fn admit(
    io: &mut (impl Io + ?Sized),
    open: Open,
    me: &Principal,
    peer: &[CertificateDer<'_>],
    hub_key: &[u8; 32],
    depot: &std::sync::Arc<dyn Depot>,
) -> Result<(), Error> {
    let text = match &open {
        Open::Pull { ticket } | Open::Push { ticket, .. } => ticket,
    };
    let ticket = Verified::check(text, hub_key, crate::now())?;
    let (mine, theirs, directed) = match &open {
        Open::Pull { .. } => (
            &ticket.source,
            &ticket.dest,
            matches!(ticket.mode, Mode::PeerPull | Mode::HubDownload),
        ),
        Open::Push { .. } => (&ticket.dest, &ticket.source, ticket.mode == Mode::HubUpload),
    };
    if !directed {
        return Err(Error::refused(
            code::WRONG_DIRECTION,
            "the ticket allows the other direction",
        ));
    }
    if mine != me || !theirs.presented(Some(peer)) {
        return Err(Error::refused(
            code::WRONG_PEER,
            "the ticket names another source or destination",
        ));
    }
    let depot = std::sync::Arc::clone(depot);
    match open {
        Open::Pull { .. } => {
            let (file, stored) = blocking(move || {
                let (file, stored) = depot.source(&ticket)?;
                ticket.admits(&stored.sha256, stored.bytes)?;
                Ok((file, stored))
            })
            .await?;
            let total = stored.bytes;
            send(io, &Reply::Artifact(stored)).await?;
            // The destination reads its partial file again before it names an offset.
            let Start { offset } = receive(io, STALL).await?;
            if offset > total || (offset < total && offset % BLOCK as u64 != 0) {
                return Err(unexpected());
            }
            send_blocks(io, file, offset, total).await?;
            within(HANDSHAKE, "close", io.shutdown()).await
        }
        Open::Push { artifact, .. } => {
            ticket.admits(&artifact.sha256, artifact.bytes)?;
            let total = artifact.bytes;
            let sink = blocking(move || depot.sink(&ticket, &artifact)).await?;
            let offset = sink.offset();
            send(io, &Reply::Start { offset }).await?;
            receive_blocks(io, sink, total).await.1?;
            send(io, &Reply::Stored).await?;
            within(HANDSHAKE, "close", io.shutdown()).await
        }
    }
}
