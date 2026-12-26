//! Many two-way streams over one WebSocket. Each binary message is a stream's id (four bytes, big endian), a [`Kind`]
//! and a body. A [`Kind::Data`] body is one whole frame.
//!
//! A sender may send while it has credit, for the stream and for the connection, and may exceed it by one frame. The
//! receiver gives credit back as its reader takes frames, so what waits in memory is bounded, and a stream nobody reads
//! holds up its own sender alone.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::{BufMut as _, Bytes, BytesMut};
use futures_util::{Sink, SinkExt as _, Stream, StreamExt as _};
use orbit_bus_proto::{MAX_FRAME, Refusal, code};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Notify;
use tokio::time::{MissedTickBehavior, timeout};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message, Utf8Bytes};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::Error;
use crate::link::Tuning;

const HEADER: usize = 5;
/// The id that credit for the whole connection carries.
const CONNECTION: u32 = 0;
/// What a frame costs besides its bytes, so that many tiny frames cannot fill the memory either.
const OVERHEAD: usize = 64;
/// The messages without a frame that may wait to be sent. A peer that causes more than this breaks the protocol.
const MAX_NOTICES: usize = 16 * 1024;
/// How long a closed connection still tries to tell the other end why.
const LINGER: Duration = Duration::from_secs(1);
/// The longest reason a WebSocket close frame carries.
const MAX_REASON: usize = 123;

/// What a message does to its stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Data = 0,
    /// The sender is done; everything it sent counts.
    Finish = 1,
    /// The sender gave up; what waits is void.
    Reset = 2,
    /// The receiver left.
    Stop = 3,
    /// The body is a number of bytes the sender may send on top.
    Credit = 4,
}

impl Kind {
    const fn from_byte(byte: u8) -> Option<Self> {
        Some(match byte {
            0 => Self::Data,
            1 => Self::Finish,
            2 => Self::Reset,
            3 => Self::Stop,
            4 => Self::Credit,
            _ => return None,
        })
    }
}

/// The settings of the WebSocket itself.
pub(crate) fn config() -> WebSocketConfig {
    let largest = HEADER + MAX_FRAME;
    WebSocketConfig::default()
        .max_message_size(Some(largest))
        .max_frame_size(Some(largest))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Finished,
    Reset,
}

#[derive(Debug)]
struct Entry {
    inbox: VecDeque<Bytes>,
    inbox_bytes: usize,
    /// Read bytes that were not given back as credit yet.
    owed: usize,
    ended: Option<End>,
    /// This end's receiver exists.
    receiving: bool,
    arrived: Arc<Notify>,
    credit: i64,
    /// This end's sender neither finished nor gave up.
    sending: bool,
    /// The other end's receiver left.
    stopped: bool,
}

#[derive(Debug, Default)]
struct State {
    streams: HashMap<u32, Entry>,
    next_id: u32,
    /// The highest id the other end used.
    seen: u32,
    accepted: VecDeque<u32>,
    outbox: VecDeque<Message>,
    /// What the outbox holds. The other end's credit alone does not bound it: that end may give credit and not read.
    outbox_bytes: usize,
    credit: i64,
    waiting_bytes: usize,
    owed: usize,
    /// Why the connection is over: a refusal of either end, or a lost network.
    closed: Option<Error>,
}

/// One end of the connection.
#[derive(Debug)]
pub(crate) struct Mux {
    state: Mutex<State>,
    tuning: Tuning,
    /// Something waits in the outbox.
    outgoing: Notify,
    /// The other end opened a stream.
    opened: Notify,
    /// A sender may have credit now.
    credited: Notify,
    closed: CancellationToken,
    /// The two tasks that run the socket.
    tasks: TaskTracker,
}

fn message(id: u32, kind: Kind, body: &[u8]) -> Message {
    let mut message = BytesMut::with_capacity(HEADER + body.len());
    message.put_u32(id);
    message.put_u8(kind as u8);
    message.put_slice(body);
    Message::Binary(message.freeze())
}

const fn cost(frame: &Bytes) -> usize {
    OVERHEAD + frame.len()
}

fn signed(bytes: usize) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

impl Mux {
    /// Runs `socket`. The end that dialed has the odd ids.
    pub(crate) fn start<S>(socket: WebSocketStream<S>, dialed: bool, tuning: Tuning) -> Arc<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let mux = Arc::new(Self {
            state: Mutex::new(State {
                next_id: if dialed { 1 } else { 2 },
                credit: signed(tuning.connection_window),
                ..State::default()
            }),
            tuning,
            outgoing: Notify::new(),
            opened: Notify::new(),
            credited: Notify::new(),
            closed: CancellationToken::new(),
            tasks: TaskTracker::new(),
        });
        let (sink, stream) = socket.split();
        mux.tasks.spawn(Arc::clone(&mux).write(sink));
        mux.tasks.spawn(Arc::clone(&mux).read(stream));
        mux.tasks.close();
        mux
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn write(self: Arc<Self>, mut sink: impl Sink<Message, Error = WsError> + Unpin) {
        let mut beat = tokio::time::interval(self.tuning.keep_alive);
        beat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let failed = loop {
            let next = {
                let mut state = self.state();
                if state.closed.is_some() {
                    break None;
                }
                let next = state.outbox.pop_front();
                state.outbox_bytes -= next.as_ref().map_or(0, Message::len);
                if next.is_some() {
                    self.credited.notify_waiters();
                }
                next
            };
            let step = async {
                if let Some(next) = next {
                    return sink.feed(next).await;
                }
                sink.flush().await?;
                tokio::select! {
                    () = self.outgoing.notified() => Ok(()),
                    _ = beat.tick() => sink.send(Message::Ping(Bytes::new())).await,
                }
            };
            tokio::select! {
                () = self.closed.cancelled() => break None,
                done = step => if let Err(error) = done { break Some(error) },
            }
        };
        if let Some(error) = failed {
            self.end(Error::lost(error));
        }
        let mut reason = self.reason().to_string();
        reason.truncate(reason.floor_char_boundary(MAX_REASON));
        let close = Message::Close(Some(CloseFrame {
            code: CloseCode::Normal,
            reason: Utf8Bytes::from(reason),
        }));
        let _ = timeout(LINGER, sink.send(close)).await;
    }

    async fn read(
        self: Arc<Self>,
        mut socket: impl Stream<Item = Result<Message, WsError>> + Unpin,
    ) {
        let reason = loop {
            let next = tokio::select! {
                () = self.closed.cancelled() => {
                    // Closing a socket with unread bytes would take the close frame back before the other end reads it.
                    let rest = async { while let Some(Ok(_)) = socket.next().await {} };
                    let _ = timeout(LINGER, rest).await;
                    return;
                }
                next = timeout(self.tuning.idle, socket.next()) => next,
            };
            break match next {
                Err(_) => Error::lost("the other end is silent"),
                Ok(None) => Error::lost("the connection ended"),
                Ok(Some(Err(error))) => Error::lost(error),
                Ok(Some(Ok(Message::Close(Some(frame))))) if !frame.reason.is_empty() => {
                    let Ok(refusal) = frame.reason.parse();
                    Error::Refused(refusal)
                }
                Ok(Some(Ok(Message::Close(_)))) => Error::lost("the other end closed"),
                Ok(Some(Ok(Message::Binary(message)))) => match self.take(&message) {
                    Ok(()) => continue,
                    Err(refusal) => refusal.into(),
                },
                Ok(Some(Ok(Message::Text(_)))) => {
                    Refusal::new(code::PROTOCOL, "a text message").into()
                }
                Ok(Some(Ok(_))) => continue,
            };
        };
        self.end(reason);
    }

    /// Queues a message that carries no frame.
    fn notify(&self, state: &mut State, id: u32, kind: Kind, body: &[u8]) {
        self.push(state, message(id, kind, body));
    }

    fn push(&self, state: &mut State, message: Message) {
        state.outbox_bytes += message.len();
        state.outbox.push_back(message);
        self.outgoing.notify_one();
    }

    /// Takes one message of the other end.
    fn take(&self, message: &Bytes) -> Result<(), Refusal> {
        let broken = |why: &str| Refusal::new(code::PROTOCOL, why);
        let (id, rest) = message
            .split_first_chunk::<4>()
            .ok_or_else(|| broken("a short message"))?;
        let id = u32::from_be_bytes(*id);
        let kind = rest
            .first()
            .and_then(|byte| Kind::from_byte(*byte))
            .ok_or_else(|| broken("an unknown message"))?;
        let body = message.slice(HEADER..);
        let mut state = self.state();
        if state.outbox.len() > MAX_NOTICES + self.tuning.connection_window / OVERHEAD {
            return Err(broken("too many small messages"));
        }
        if kind == Kind::Credit {
            let bytes = <[u8; 4]>::try_from(&body[..]).map_err(|_| broken("malformed credit"))?;
            let bytes = i64::from(u32::from_be_bytes(bytes));
            let credit = if id == CONNECTION {
                Some(&mut state.credit)
            } else {
                state.streams.get_mut(&id).map(|entry| &mut entry.credit)
            };
            if let Some(credit) = credit {
                *credit = credit.saturating_add(bytes);
                self.credited.notify_waiters();
            }
            return Ok(());
        }
        if kind == Kind::Data {
            state.waiting_bytes += cost(&body);
            if state.waiting_bytes > self.tuning.connection_window + MAX_FRAME + OVERHEAD {
                return Err(broken("more bytes than the connection's credit"));
            }
            self.admit(&mut state, id);
        }
        let Some(entry) = state.streams.get_mut(&id) else {
            // The stream is over on this end.
            if kind == Kind::Data {
                self.give_back(&mut state, None, cost(&body));
            }
            return Ok(());
        };
        match kind {
            Kind::Data if entry.ended.is_some() => return Err(broken("data after a stream's end")),
            Kind::Data if entry.receiving => {
                entry.inbox_bytes += cost(&body);
                if entry.inbox_bytes > self.tuning.stream_window + MAX_FRAME + OVERHEAD {
                    return Err(broken("more bytes than the stream's credit"));
                }
                entry.inbox.push_back(body);
                entry.arrived.notify_one();
            }
            Kind::Data => self.give_back(&mut state, None, cost(&body)),
            Kind::Finish | Kind::Reset => {
                let mut void = 0;
                if kind == Kind::Reset {
                    entry.inbox.clear();
                    void = std::mem::take(&mut entry.inbox_bytes);
                }
                entry.ended = Some(if kind == Kind::Reset {
                    End::Reset
                } else {
                    End::Finished
                });
                entry.arrived.notify_one();
                self.give_back(&mut state, None, void);
            }
            Kind::Stop => {
                entry.stopped = true;
                self.credited.notify_waiters();
            }
            Kind::Credit => {}
        }
        Ok(())
    }

    /// Accepts the stream `id` when the other end just opened it.
    fn admit(&self, state: &mut State, id: u32) {
        let theirs = id != CONNECTION && id % 2 != state.next_id % 2;
        if !theirs || id <= state.seen {
            return;
        }
        state.seen = id;
        if state.streams.len() >= self.tuning.max_streams {
            self.notify(state, id, Kind::Reset, &[]);
            self.notify(state, id, Kind::Stop, &[]);
            return;
        }
        state.streams.insert(id, self.entry());
        state.accepted.push_back(id);
        self.opened.notify_one();
    }

    fn entry(&self) -> Entry {
        Entry {
            inbox: VecDeque::new(),
            inbox_bytes: 0,
            owed: 0,
            ended: None,
            receiving: true,
            arrived: Arc::default(),
            credit: signed(self.tuning.stream_window),
            sending: true,
            stopped: false,
        }
    }

    /// Gives the other end credit for `bytes` that no longer wait, of stream `id` when it goes on.
    fn give_back(&self, state: &mut State, id: Option<u32>, bytes: usize) {
        let credit = |bytes: usize| u32::try_from(bytes).unwrap_or(u32::MAX).to_be_bytes();
        state.waiting_bytes = state.waiting_bytes.saturating_sub(bytes);
        state.owed += bytes;
        if state.owed >= self.tuning.connection_window / 4 {
            let owed = std::mem::take(&mut state.owed);
            self.notify(state, CONNECTION, Kind::Credit, &credit(owed));
        }
        if let Some(id) = id
            && let Some(entry) = state.streams.get_mut(&id)
        {
            entry.owed += bytes;
            if entry.owed >= self.tuning.stream_window / 4 {
                let owed = std::mem::take(&mut entry.owed);
                self.notify(state, id, Kind::Credit, &credit(owed));
            }
        }
    }

    /// Forgets stream `id` once neither half of this end uses it.
    fn forget(state: &mut State, id: u32) {
        if state
            .streams
            .get(&id)
            .is_some_and(|entry| !entry.sending && !entry.receiving)
        {
            state.streams.remove(&id);
        }
    }

    pub(crate) fn open(self: &Arc<Self>) -> Result<(Sender, Receiver), Error> {
        let mut state = self.state();
        if let Some(reason) = &state.closed {
            return Err(Error::lost(reason));
        }
        if state.streams.len() >= self.tuning.max_streams {
            return Err(Refusal::new(code::QUOTA, "too many open streams").into());
        }
        let id = state.next_id;
        state.next_id = id
            .checked_add(2)
            .ok_or_else(|| Error::lost("the connection used up its streams"))?;
        state.streams.insert(id, self.entry());
        Ok(self.halves(id))
    }

    pub(crate) async fn accept(self: &Arc<Self>) -> Result<(Sender, Receiver), Error> {
        loop {
            {
                let mut state = self.state();
                if let Some(reason) = &state.closed {
                    return Err(Error::lost(reason));
                }
                if let Some(id) = state.accepted.pop_front() {
                    return Ok(self.halves(id));
                }
            }
            tokio::select! {
                () = self.opened.notified() => {}
                () = self.closed.cancelled() => {}
            }
        }
    }

    fn halves(self: &Arc<Self>, id: u32) -> (Sender, Receiver) {
        let mux = Arc::clone(self);
        (
            Sender {
                mux: Arc::clone(&mux),
                id,
            },
            Receiver { mux, id },
        )
    }

    /// Ends the connection now. Nothing that waits is sent or read any more; the other end only learns `reason`.
    pub(crate) fn close(&self, reason: &Refusal) {
        self.end(reason.clone().into());
    }

    fn end(&self, reason: Error) {
        {
            let mut state = self.state();
            if state.closed.is_some() {
                return;
            }
            state.closed = Some(reason);
            state.outbox.clear();
            state.outbox_bytes = 0;
            state.streams.clear();
            state.accepted.clear();
        }
        self.closed.cancel();
    }

    /// Waits until the socket of a closed connection is gone.
    pub(crate) async fn gone(&self) {
        self.tasks.wait().await;
    }

    pub(crate) async fn closed(&self) {
        self.closed.cancelled().await;
    }

    pub(crate) fn reason(&self) -> Error {
        let open = || Error::lost("the connection is open");
        self.state().closed.clone().unwrap_or_else(open)
    }
}

#[derive(Debug)]
pub(crate) struct Sender {
    mux: Arc<Mux>,
    id: u32,
}

impl Sender {
    pub(crate) async fn send(&mut self, frame: &Bytes) -> Result<(), Error> {
        loop {
            let mut credited = std::pin::pin!(self.mux.credited.notified());
            credited.as_mut().enable();
            {
                let mut state = self.mux.state();
                if let Some(reason) = &state.closed {
                    return Err(Error::lost(reason));
                }
                let room =
                    state.credit > 0 && state.outbox_bytes < self.mux.tuning.connection_window;
                let entry = state.streams.get_mut(&self.id).filter(|e| !e.stopped);
                let Some(entry) = entry else {
                    return Err(Error::lost("the other end left the stream"));
                };
                if room && entry.credit > 0 {
                    entry.credit -= signed(cost(frame));
                    state.credit -= signed(cost(frame));
                    self.mux
                        .push(&mut state, message(self.id, Kind::Data, frame));
                    return Ok(());
                }
            }
            tokio::select! {
                () = credited => {}
                () = self.mux.closed.cancelled() => {}
            }
        }
    }

    /// Ends the sending half.
    pub(crate) fn end(&mut self, clean: bool) {
        let mut state = self.mux.state();
        let Some(entry) = state.streams.get_mut(&self.id) else {
            return;
        };
        if std::mem::replace(&mut entry.sending, false) {
            let kind = if clean { Kind::Finish } else { Kind::Reset };
            self.mux.notify(&mut state, self.id, kind, &[]);
        }
        Mux::forget(&mut state, self.id);
    }
}

#[derive(Debug)]
pub(crate) struct Receiver {
    mux: Arc<Mux>,
    id: u32,
}

impl Receiver {
    /// The next frame; none at the stream's clean end.
    pub(crate) async fn recv(&mut self) -> Result<Option<Bytes>, Error> {
        loop {
            let arrived = {
                let mut state = self.mux.state();
                if let Some(reason) = &state.closed {
                    return Err(Error::lost(reason));
                }
                let Some(entry) = state.streams.get_mut(&self.id) else {
                    return Err(Error::lost("the stream is over"));
                };
                if let Some(frame) = entry.inbox.pop_front() {
                    entry.inbox_bytes -= cost(&frame);
                    let goes_on = entry.ended.is_none().then_some(self.id);
                    self.mux.give_back(&mut state, goes_on, cost(&frame));
                    return Ok(Some(frame));
                }
                match entry.ended {
                    Some(End::Finished) => return Ok(None),
                    Some(End::Reset) => {
                        return Err(Error::lost("the other end gave the stream up"));
                    }
                    None => Arc::clone(&entry.arrived),
                }
            };
            tokio::select! {
                () = arrived.notified() => {}
                () = self.mux.closed.cancelled() => {}
            }
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let mut state = self.mux.state();
        let Some(entry) = state.streams.get_mut(&self.id) else {
            return;
        };
        entry.receiving = false;
        entry.inbox.clear();
        let void = std::mem::take(&mut entry.inbox_bytes);
        let ended = entry.ended.is_some();
        self.mux.give_back(&mut state, None, void);
        if !ended {
            self.mux.notify(&mut state, self.id, Kind::Stop, &[]);
        }
        Mux::forget(&mut state, self.id);
    }
}

/// Closes the connection when nobody uses it any more: its two tasks hold it too.
#[derive(Debug)]
pub(crate) struct Owned(pub(crate) Arc<Mux>);

impl Drop for Owned {
    fn drop(&mut self) {
        self.0.close(&Refusal::new(code::SHUTDOWN, "closed"));
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::DuplexStream;
    use tokio::time::Instant;
    use tokio_tungstenite::tungstenite::protocol::Role;

    use super::*;

    const TUNING: Tuning = Tuning {
        keep_alive: Duration::from_secs(1),
        idle: Duration::from_secs(4),
        stream_window: 1 << 20,
        connection_window: 4 << 20,
        max_streams: 2,
    };

    /// A server's end, and the bare socket of a client that follows no rule.
    async fn ends() -> (Arc<Mux>, WebSocketStream<DuplexStream>) {
        let (near, far) = tokio::io::duplex(64 * 1024);
        let near = WebSocketStream::from_raw_socket(near, Role::Server, Some(config())).await;
        let far = WebSocketStream::from_raw_socket(far, Role::Client, Some(config())).await;
        (Mux::start(near, false, TUNING), far)
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_end_is_lost_and_a_quiet_one_is_not() {
        let (mux, _far) = ends().await;
        let began = Instant::now();
        mux.closed().await;
        assert_eq!(began.elapsed().as_secs(), TUNING.idle.as_secs());
        assert!(matches!(mux.reason(), Error::Lost(_)));

        let (near, far) = tokio::io::duplex(64 * 1024);
        let near = WebSocketStream::from_raw_socket(near, Role::Server, Some(config())).await;
        let far = WebSocketStream::from_raw_socket(far, Role::Client, Some(config())).await;
        let (near, far) = (
            Mux::start(near, false, TUNING),
            Mux::start(far, true, TUNING),
        );
        assert!(timeout(TUNING.idle * 10, near.closed()).await.is_err());
        far.close(&Refusal::new(code::REVOKED, "gone"));
        near.closed().await;
        assert_eq!(near.reason(), Refusal::new(code::REVOKED, "gone").into());
    }

    /// Credit without end does not make this end queue without end.
    #[tokio::test(start_paused = true)]
    async fn an_end_that_gives_credit_and_does_not_read_gets_a_full_window_at_most() {
        let (mux, mut far) = ends().await;
        far.send(message(1, Kind::Data, b"open")).await.unwrap();
        for id in [CONNECTION, 1].repeat(100) {
            let credit = message(id, Kind::Credit, &u32::MAX.to_be_bytes());
            far.send(credit).await.unwrap();
        }
        let (mut sender, _receiver) = mux.accept().await.unwrap();
        let frame = Bytes::from(vec![0; 512 * 1024]);
        let endless = async { while sender.send(&frame).await.is_ok() {} };
        let _ = timeout(Duration::from_secs(2), endless).await;
        let queued = mux.state().outbox_bytes;
        assert!(queued >= TUNING.connection_window, "{queued}");
        assert!(queued < TUNING.connection_window + MAX_FRAME, "{queued}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_that_breaks_a_limit_is_closed() {
        let large = vec![0; MAX_FRAME];
        let floods: [Vec<Message>; 5] = [
            // More than the stream's credit, more than the connection's, over streams that count and over ones that
            // are past the limit, and what is no message at all.
            (0..3).map(|_| message(1, Kind::Data, &large)).collect(),
            vec![
                message(1, Kind::Data, b"x"),
                message(1, Kind::Finish, &[]),
                message(1, Kind::Data, b"x"),
            ],
            vec![Message::Binary(Bytes::from_static(b"\0\0"))],
            vec![Message::Binary(Bytes::from_static(b"\0\0\0\x01\x09"))],
            vec![message(1, Kind::Credit, b"no")],
        ];
        for flood in floods {
            let (mux, mut far) = ends().await;
            for message in flood {
                if far.send(message).await.is_err() {
                    break;
                }
            }
            let began = Instant::now();
            mux.closed().await;
            assert!(began.elapsed() < TUNING.idle);
            assert!(matches!(mux.reason(), Error::Refused(r) if r.code == code::PROTOCOL));
        }

        // A stream past the limit is given up; the others go on.
        let (mux, mut far) = ends().await;
        for id in [1, 3, 5] {
            far.send(message(id, Kind::Data, b"hi")).await.unwrap();
        }
        for _ in 0..2 {
            let (_, mut receiver) = mux.accept().await.unwrap();
            assert_eq!(receiver.recv().await.unwrap().unwrap(), "hi");
        }
        let accepted = timeout(Duration::from_secs(1), mux.accept()).await;
        assert!(accepted.is_err());
    }
}
