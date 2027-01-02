//! [`Client`]: one lasting session with the bus.

use std::collections::HashMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use orbit_bus_proto::control::{Auth, FromBus, FromClient, Hello, HubPresence, Welcome};
use orbit_bus_proto::directory::{Generation, Update, from_bytes, to_bytes};
use orbit_bus_proto::inspect::Report;
use orbit_bus_proto::stream::{Answer, Incoming, Open, ServiceKind};
use orbit_bus_proto::{Endpoint, Frame, FrameError, Id, Principal, Refusal, Stamp, VERSION, code};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::AbortOnDropHandle;

use crate::link::{Left, Link, Receiver, Sender, Tuning, dial, first};
use crate::{Error, new_id, tls};

/// How long one attempt to connect may take.
const CONNECT: Duration = Duration::from_secs(10);
/// The first pause between two attempts to connect. It doubles up to the longest.
const FIRST_PAUSE: Duration = Duration::from_millis(100);
const LONGEST_PAUSE: Duration = Duration::from_secs(5);
/// How many messages wait to be published.
const PUBLISHING: usize = 64;

/// How the client proves who it is.
#[derive(Clone)]
pub enum Credentials {
    /// A certificate the Fleet Root CA signed and its PKCS #8 key, both PEM.
    Certificate {
        /// The certificate.
        certificate: String,
        /// The key.
        key: String,
    },
    /// A ticket the Hub signed. [`Client::refresh_ticket`] replaces it.
    Ticket(Vec<u8>),
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Certificate { .. } => "Certificate",
            Self::Ticket(_) => "Ticket",
        })
    }
}

/// Where and how to connect.
#[derive(Debug, Clone)]
pub struct Config {
    /// Every address of the bus. The first that answers is used.
    pub endpoints: Vec<Endpoint>,
    /// The Fleet Root CA certificate, PEM.
    pub root: String,
    /// Who the client is.
    pub credentials: Credentials,
    /// The connection's limits.
    pub tuning: Tuning,
}

/// The connection right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connected {
    /// The connection's id. It changes only with a new connection.
    pub connection_id: Id,
    /// The bus server's id.
    pub bus_id: String,
    /// Who the bus takes the client for.
    pub principal: Principal,
    /// The certificate the bus server proved itself with, DER. It counted when this connection began. The connection goes on
    /// after the certificate's end, and nobody new gets in then.
    pub server_certificate: Vec<u8>,
}

/// The client's state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// None while the client connects.
    pub connected: Option<Connected>,
    /// How often it connected again after the first time.
    pub reconnect_count: u64,
    /// Why the last connection or attempt ended.
    pub last_error: Option<Error>,
}

/// Where and with what the next connection begins.
#[derive(Clone)]
struct Target {
    endpoints: Vec<Endpoint>,
    tls: Arc<rustls::ClientConfig>,
    tuning: Tuning,
}

impl Target {
    /// The target in `config`, and the ticket when that is what proves the client.
    fn of(config: Config) -> Result<(Self, Option<Vec<u8>>), String> {
        if config.endpoints.is_empty() {
            return Err("the bus client has no endpoint".into());
        }
        let (identity, ticket) = match config.credentials {
            Credentials::Certificate { certificate, key } => {
                (Some(tls::Identity::from_pem(&certificate, &key)?), None)
            }
            Credentials::Ticket(ticket) => (None, Some(ticket)),
        };
        let target = Self {
            endpoints: config.endpoints,
            tls: tls::client(&config.root, identity.as_ref())?,
            tuning: config.tuning,
        };
        Ok((target, ticket))
    }
}

/// One connection that was let in.
#[derive(Debug, Clone)]
struct Session {
    link: Link,
    publish: mpsc::Sender<Bytes>,
}

type Answering<T> = Pin<Box<dyn Future<Output = Result<T, Refusal>> + Send>>;
type CallHandler = dyn Fn(Request) -> Answering<Bytes> + Send + Sync;
type LogHandler = dyn Fn(Request, LogWriter) -> Answering<()> + Send + Sync;

/// Who answers a subject.
#[derive(Clone)]
enum Handler {
    Call(Arc<CallHandler>),
    Log(Arc<LogHandler>),
}

struct Shared {
    session_id: Id,
    target: watch::Sender<Target>,
    ticket: Mutex<Option<Vec<u8>>>,
    session: watch::Sender<Option<Session>>,
    status: watch::Sender<Status>,
    hub: watch::Sender<HubPresence>,
    services: Mutex<(u32, HashMap<u32, Handler>)>,
    stop: CancellationToken,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One lasting session with the bus. Its last copy ends it.
///
/// It connects again on its own, unless it is a Hub that another one replaced. Subscriptions, watches and services are opened again on the new connection, and a
/// [`Feed`] says that it was interrupted. A call, a log and a publication belong to the connection they began on.
#[derive(Clone)]
pub struct Client {
    shared: Arc<Shared>,
    _stop: Arc<DropGuard>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("status", &*self.shared.status.borrow())
            .finish_non_exhaustive()
    }
}

/// A call or a log that this client serves.
#[derive(Clone)]
pub struct Request {
    /// The subject.
    pub subject: String,
    /// Who asks. The bus checked it.
    pub from: Principal,
    /// Which of its credentials it asked with.
    pub generation: Generation,
    /// What it sent.
    pub payload: Bytes,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("subject", &self.subject)
            .field("from", &self.from)
            .field("payload_bytes", &self.payload.len())
            .finish()
    }
}

/// Where a served log goes.
#[derive(Debug)]
pub struct LogWriter(mpsc::Sender<Bytes>);

impl LogWriter {
    /// Sends the next part, as soon as the reader has room for it.
    ///
    /// # Errors
    /// [`Error::Lost`] once the reader left.
    pub async fn send(&self, chunk: Bytes) -> Result<(), Error> {
        let left = |_| Error::lost("the log's reader left");
        self.0.send(chunk).await.map_err(left)
    }
}

/// A log another client serves. Dropped, it ends at its source.
#[derive(Debug)]
pub struct LogReader {
    receiver: Receiver,
    _sender: Sender,
}

impl LogReader {
    /// The next part; none at the log's end.
    ///
    /// # Errors
    /// [`Error::Refused`] by the log's source, or [`Error::Lost`].
    pub async fn next(&mut self) -> Result<Option<Bytes>, Error> {
        let frame = answer(&mut self.receiver).await?;
        match frame.head {
            Answer::Chunk => Ok(Some(frame.payload)),
            Answer::Done => Ok(None),
            _ => Err(FrameError::Malformed.into()),
        }
    }
}

/// A subject this client serves. Dropped, it is served no more.
#[derive(Debug)]
pub struct Serving(#[expect(dead_code, reason = "dropping it is its use")] DropGuard);

/// What a [`Feed`] brings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event<T> {
    /// Something happened.
    Item(T),
    /// Everything that existed when the feed was opened, or opened again, was brought.
    Current,
    /// The connection was replaced. Things that happened in between were not brought. What still exists comes again.
    Interrupted,
}

/// What a subscription brings.
#[derive(Clone, PartialEq, Eq)]
pub enum Delivery {
    /// A message.
    Message {
        /// Its subject.
        subject: String,
        /// Who published it. The bus checked it.
        from: Principal,
        /// The publisher's bytes.
        payload: Bytes,
    },
    /// This client was too slow for as many messages.
    Missed(u64),
}

impl std::fmt::Debug for Delivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message {
                subject,
                from,
                payload,
            } => f
                .debug_struct("Message")
                .field("subject", subject)
                .field("from", from)
                .field("payload_bytes", &payload.len())
                .finish(),
            Self::Missed(messages) => f.debug_tuple("Missed").field(messages).finish(),
        }
    }
}

/// Whether a node is there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presence {
    /// The node's id.
    pub node: String,
    /// Its newest connection that is still there; none once the last one ended.
    pub connection_id: Option<Id>,
}

/// Reads a feed's item from an answer.
pub trait Item: Sized {
    /// None when the answer is no such item.
    fn read(frame: Frame<Answer>) -> Option<Self>;
}

impl Item for Delivery {
    fn read(frame: Frame<Answer>) -> Option<Self> {
        match frame.head {
            Answer::Message { subject, from } => Some(Self::Message {
                subject,
                from,
                payload: frame.payload,
            }),
            Answer::Missed { messages } => Some(Self::Missed(messages)),
            _ => None,
        }
    }
}

impl Item for Presence {
    fn read(frame: Frame<Answer>) -> Option<Self> {
        match frame.head {
            Answer::Presence {
                node,
                connection_id,
            } => Some(Self {
                node,
                connection_id,
            }),
            _ => None,
        }
    }
}

/// A subscription or a watch that outlives connections. Dropped, it ends.
#[derive(Debug)]
pub struct Feed<T> {
    events: mpsc::Receiver<Result<Event<Frame<Answer>>, Error>>,
    _task: AbortOnDropHandle<()>,
    item: PhantomData<fn() -> T>,
}

impl<T: Item> Feed<T> {
    /// The next event.
    ///
    /// # Errors
    /// The bus refused to continue the feed, or the client ended. Nothing comes after it.
    pub async fn next(&mut self) -> Result<Event<T>, Error> {
        match self.events.recv().await {
            Some(Ok(Event::Item(frame))) => T::read(frame)
                .map(Event::Item)
                .ok_or(Error::Frame(FrameError::Malformed)),
            Some(Ok(Event::Current)) => Ok(Event::Current),
            Some(Ok(Event::Interrupted)) => Ok(Event::Interrupted),
            Some(Err(error)) => Err(error),
            None => Err(Error::lost("the feed is over")),
        }
    }
}

/// What the bus did with a new version of its directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Synced {
    /// It counts, and everybody it revokes is cut off.
    Holds(Stamp),
    /// The changes do not follow the version the bus holds: send the whole directory.
    Resync(Option<Stamp>),
}

/// Reads one answer. A refusal and the stream's end are errors.
async fn answer(receiver: &mut Receiver) -> Result<Frame<Answer>, Error> {
    let frame = receiver
        .recv::<Answer>()
        .await?
        .ok_or_else(|| Error::lost("the stream ended without an answer"))?;
    match frame.head {
        Answer::Refused(refusal) => Err(refusal.into()),
        _ => Ok(frame),
    }
}

/// Sends a request's first frame. The bus may refuse one before it read all of it: the refusal is the reason then, not
/// that the bus took no more.
async fn request(
    sender: &mut Sender,
    receiver: &mut Receiver,
    frame: Frame<Open>,
) -> Result<(), Error> {
    match sender.send(frame).await {
        Err(lost @ Error::Lost(_)) => match answer(receiver).await {
            Err(refused @ Error::Refused(_)) => Err(refused),
            _ => Err(lost),
        },
        sent => sent,
    }
}

fn unexpected<T>(_: Frame<Answer>) -> Result<T, Error> {
    Err(FrameError::Malformed.into())
}

impl Client {
    /// Starts to connect and returns at once.
    ///
    /// # Errors
    /// The certificate, the key or the root is malformed, or no endpoint is given.
    pub fn start(config: Config) -> Result<Self, String> {
        let (target, ticket) = Target::of(config)?;
        let stop = CancellationToken::new();
        let shared = Arc::new(Shared {
            session_id: new_id().map_err(|e| e.to_string())?,
            target: watch::Sender::new(target),
            ticket: Mutex::new(ticket),
            session: watch::Sender::default(),
            status: watch::Sender::default(),
            hub: watch::Sender::new(HubPresence::Offline),
            services: Mutex::default(),
            stop: stop.clone(),
        });
        let driven = Arc::clone(&shared);
        tokio::spawn(async move {
            let driver = Arc::clone(&driven).drive();
            driven.stop.run_until_cancelled(driver).await;
            driven.end();
        });
        Ok(Self {
            shared,
            _stop: Arc::new(stop.drop_guard()),
        })
    }

    /// Goes on with `config`: a certificate that lasts longer, another root, or another place of the bus. The next connection
    /// begins with it, at once while there is none. The one there is stays, with all that is open on it, unless `config` no
    /// longer names the endpoint it goes to: then the client moves, as after a lost connection.
    ///
    /// # Errors
    /// As [`Self::start`]. The client goes on as before then.
    pub fn renew(&self, config: Config) -> Result<(), String> {
        let (target, ticket) = Target::of(config)?;
        *lock(&self.shared.ticket) = ticket;
        self.shared.target.send_replace(target);
        Ok(())
    }

    /// Leaves the bus, which learns of it now and not only when it misses the client.
    pub async fn close(self) {
        let session = self.shared.session.borrow().clone();
        self.shared.stop.cancel();
        if let Some(session) = session {
            session.link.close(&stopped());
            session.link.flush().await;
        }
    }

    /// The client's state, and every change of it.
    #[must_use]
    pub fn status(&self) -> watch::Receiver<Status> {
        self.shared.status.subscribe()
    }

    /// Whether the Hub is connected to the bus, and every change of it. It is offline while this client is not
    /// connected itself.
    #[must_use]
    pub fn hub(&self) -> watch::Receiver<HubPresence> {
        self.shared.hub.subscribe()
    }

    /// Waits until the client is connected.
    pub async fn connected(&self) -> Connected {
        let mut status = self.status();
        loop {
            if let Some(connected) = status.borrow_and_update().connected.clone() {
                return connected;
            }
            // The sender lives as long as `self`.
            let _ = status.changed().await;
        }
    }

    /// Publishes `payload` to everybody who is subscribed to `subject` now. Nothing tells whether it arrived.
    ///
    /// # Errors
    /// [`Error::Lost`] while the client is not connected, or [`Error::Frame`].
    pub async fn publish(&self, subject: &str, payload: Bytes) -> Result<(), Error> {
        let head = FromClient::Publish {
            subject: subject.to_owned(),
        };
        let frame = Frame::new(head, payload).encode()?;
        let session = self.shared.session.borrow().clone();
        let offline = || Error::lost("the bus is not connected");
        session
            .ok_or_else(offline)?
            .publish
            .send(frame)
            .await
            .map_err(|_| offline())
    }

    /// Subscribes to the subjects `pattern` matches.
    ///
    /// # Errors
    /// The bus refused it, or the client ended.
    pub async fn subscribe(&self, pattern: &str) -> Result<Feed<Delivery>, Error> {
        let pattern = pattern.to_owned();
        self.feed(Open::Subscribe { pattern }).await
    }

    /// Brings every node that is online, and each change.
    ///
    /// # Errors
    /// As [`Self::subscribe`].
    pub async fn watch_presence(&self) -> Result<Feed<Presence>, Error> {
        self.feed(Open::WatchPresence).await
    }

    async fn feed<T>(&self, open: Open) -> Result<Feed<T>, Error> {
        let (events, feed) = mpsc::channel(1);
        let (opened, first) = oneshot::channel();
        let task = Arc::clone(&self.shared).keep_open(open, events, opened);
        let task = AbortOnDropHandle::new(tokio::spawn(task));
        let ended = |_| Error::lost("the client ended");
        first.await.map_err(ended)??;
        Ok(Feed {
            events: feed,
            _task: task,
            item: PhantomData,
        })
    }

    /// Calls whoever serves `subject` and waits for the answer, also for a connection when there is none yet. When the
    /// future is dropped, or the connection is lost, the work goes on where it is served and only its answer is lost.
    /// When `limit` is over the call is cancelled there. A `limit` past [`LONGEST_CALL`] counts as that.
    ///
    /// [`LONGEST_CALL`]: orbit_bus_proto::stream::LONGEST_CALL
    ///
    /// # Errors
    /// [`Error::Refused`] by the bus or by who serves it, [`code::TIMEOUT`] among them, or [`Error::Lost`].
    pub async fn call(
        &self,
        subject: &str,
        payload: Bytes,
        limit: Duration,
    ) -> Result<Bytes, Error> {
        let never = CancellationToken::new();
        self.call_until(subject, payload, limit, &never).await
    }

    /// [`Self::call`], and cancels the call where it is served once `cancel` is cancelled.
    ///
    /// # Errors
    /// As [`Self::call`], and [`code::CANCELLED`]. An answer that was on its way already is still answered.
    pub async fn call_until(
        &self,
        subject: &str,
        payload: Bytes,
        limit: Duration,
        cancel: &CancellationToken,
    ) -> Result<Bytes, Error> {
        let open = Open::Call {
            subject: subject.to_owned(),
            timeout_ms: u32::try_from(limit.as_millis()).unwrap_or(u32::MAX),
        };
        let late = || Refusal::new(code::TIMEOUT, "the call took too long");
        let deadline = Instant::now() + limit;
        let begin = async {
            let session = self.shared.connection().await?;
            let (mut sender, mut receiver) = session.link.open().await?;
            request(&mut sender, &mut receiver, Frame::new(open, payload)).await?;
            Ok::<_, Error>((sender, receiver))
        };
        let begun = tokio::select! {
            biased;
            // Whoever serves it did not get the whole call, so there is nothing to cancel.
            () = cancel.cancelled() => {
                return Err(Refusal::new(code::CANCELLED, "the call was cancelled").into());
            }
            begun = timeout_at(deadline, begin) => begun,
        };
        let (mut sender, mut receiver) = begun.map_err(|_| late())??;
        let mut told = false;
        let frame = loop {
            tokio::select! {
                biased;
                frame = answer(&mut receiver) => break frame?,
                () = cancel.cancelled(), if !told => {
                    told = true;
                    sender.cancel();
                }
                () = sleep_until(deadline) => {
                    sender.cancel();
                    return Err(late().into());
                }
            }
        };
        sender.finish();
        match frame.head {
            Answer::Reply => Ok(frame.payload),
            _ => unexpected(frame),
        }
    }

    /// Opens the live log `subject` at whoever serves it.
    ///
    /// # Errors
    /// As [`Self::call`]. A refusal comes with the first [`LogReader::next`].
    pub async fn open_log(&self, subject: &str, payload: Bytes) -> Result<LogReader, Error> {
        let subject = subject.to_owned();
        let session = self.shared.connection().await?;
        let (mut sender, mut receiver) = session.link.open().await?;
        let open = Frame::new(Open::Log { subject }, payload);
        request(&mut sender, &mut receiver, open).await?;
        Ok(LogReader {
            receiver,
            _sender: sender,
        })
    }

    /// Answers the calls to the subjects `pattern` matches with `handler`. Its future is dropped when the call is
    /// cancelled, or this client ends. A caller that only went away does not stop it.
    ///
    /// # Errors
    /// As [`Self::subscribe`].
    pub async fn serve_calls<F>(
        &self,
        pattern: &str,
        handler: impl Fn(Request) -> F + Send + Sync + 'static,
    ) -> Result<Serving, Error>
    where
        F: Future<Output = Result<Bytes, Refusal>> + Send + 'static,
    {
        let handler = Handler::Call(Arc::new(move |request| Box::pin(handler(request))));
        self.serve(pattern, handler).await
    }

    /// Answers the logs on the subjects `pattern` matches with `handler`. Its future is dropped when the reader leaves.
    ///
    /// # Errors
    /// As [`Self::subscribe`].
    pub async fn serve_logs<F>(
        &self,
        pattern: &str,
        handler: impl Fn(Request, LogWriter) -> F + Send + Sync + 'static,
    ) -> Result<Serving, Error>
    where
        F: Future<Output = Result<(), Refusal>> + Send + 'static,
    {
        let handler = Handler::Log(Arc::new(move |request, log| {
            Box::pin(handler(request, log))
        }));
        self.serve(pattern, handler).await
    }

    async fn serve(&self, pattern: &str, handler: Handler) -> Result<Serving, Error> {
        let kind = match handler {
            Handler::Call(_) => ServiceKind::Call,
            Handler::Log(_) => ServiceKind::Log,
        };
        let service = {
            let mut services = lock(&self.shared.services);
            services.0 = services.0.wrapping_add(1);
            let service = services.0;
            services.1.insert(service, handler);
            service
        };
        let stop = self.shared.stop.child_token();
        let guard = stop.clone().drop_guard();
        let shared = Arc::clone(&self.shared);
        let feed = self.feed::<Delivery>(Open::Serve {
            service,
            pattern: pattern.to_owned(),
            kind,
        });
        let mut feed = match feed.await {
            Ok(feed) => feed,
            Err(error) => {
                lock(&shared.services).1.remove(&service);
                return Err(error);
            }
        };
        tokio::spawn(async move {
            let ended = async { while feed.next().await.is_ok() {} };
            stop.run_until_cancelled(ended).await;
            lock(&shared.services).1.remove(&service);
        });
        Ok(Serving(guard))
    }

    /// Opens a stream, sends its first frame and reads one answer.
    async fn ask(&self, open: Open, payload: Bytes) -> Result<Frame<Answer>, Error> {
        let session = self.shared.connection().await?;
        let (mut sender, mut receiver) = session.link.open().await?;
        request(&mut sender, &mut receiver, Frame::new(open, payload)).await?;
        let answered = answer(&mut receiver).await?;
        sender.finish();
        Ok(answered)
    }

    async fn ask_done(&self, open: Open, payload: Bytes) -> Result<(), Error> {
        let frame = self.ask(open, payload).await?;
        match frame.head {
            Answer::Done => Ok(()),
            _ => unexpected(frame),
        }
    }

    /// Continues the session with a newer ticket, on this connection and on every later one.
    ///
    /// # Errors
    /// The bus refused the ticket, or [`Error::Lost`]. The next connection uses it either way.
    pub async fn refresh_ticket(&self, ticket: Vec<u8>) -> Result<(), Error> {
        *lock(&self.shared.ticket) = Some(ticket.clone());
        self.ask_done(Open::RefreshTicket, ticket.into()).await
    }

    /// Gives the bus the directory's next version, which `stamp` names. The Hub only.
    ///
    /// # Errors
    /// A refusal, such as for a version older than the one the bus holds, or [`Error::Lost`].
    pub async fn sync_directory(&self, stamp: Stamp, update: &Update) -> Result<Synced, Error> {
        let payload = Bytes::from(to_bytes(update)?);
        let frame = self.ask(Open::SyncDirectory { stamp }, payload).await?;
        match frame.head {
            Answer::Directory(stamp) => Ok(Synced::Holds(stamp)),
            Answer::Resync { have } => Ok(Synced::Resync(have)),
            _ => unexpected(frame),
        }
    }

    /// The bus server's state. The Hub and the server itself only.
    ///
    /// # Errors
    /// A refusal, or [`Error::Lost`].
    pub async fn inspect(&self) -> Result<Report, Error> {
        let frame = self.ask(Open::Inspect, Bytes::new()).await?;
        match frame.head {
            Answer::Reply => Ok(from_bytes(&frame.payload)?),
            _ => unexpected(frame),
        }
    }
}

impl Shared {
    /// The connection, once there is one.
    async fn connection(&self) -> Result<Session, Error> {
        let mut session = self.session.subscribe();
        let found = self
            .stop
            .run_until_cancelled(session.wait_for(Option::is_some))
            .await;
        match found {
            Some(Ok(session)) => session.clone(),
            _ => None,
        }
        .ok_or_else(|| Error::lost("the client ended"))
    }

    /// Connects, stays connected, and connects again. It ends only when another Hub took this one's place.
    async fn drive(self: Arc<Self>) {
        let mut targets = self.target.subscribe();
        let mut before = false;
        let mut pause = FIRST_PAUSE;
        loop {
            let target = targets.borrow_and_update().clone();
            let attempt = async {
                let dialed = target.endpoints.iter().map(async |endpoint| {
                    let link = dial(endpoint, &target.tls, target.tuning).await?;
                    Ok((link, endpoint))
                });
                let (link, endpoint) = first(dialed).await?;
                Ok::<_, Error>((self.join(link).await?, endpoint))
            };
            let attempt = tokio::select! {
                attempt = timeout(CONNECT, attempt) => attempt,
                // `self` holds the sender. What this attempt began with counts no more.
                _ = targets.changed() => {
                    pause = FIRST_PAUSE;
                    continue;
                }
            };
            let ended = match attempt {
                Ok(Ok(((session, welcome, control), endpoint))) => {
                    pause = FIRST_PAUSE;
                    let server_certificate = session.link.peer_certificate().unwrap_or_default();
                    self.hub.send_replace(welcome.hub);
                    self.session.send_replace(Some(session.clone()));
                    self.status.send_modify(|status| {
                        status.reconnect_count += u64::from(before);
                        status.connected = Some(Connected {
                            connection_id: welcome.connection_id,
                            bus_id: welcome.bus_id,
                            principal: welcome.principal,
                            server_certificate,
                        });
                    });
                    before = true;
                    let ended = tokio::select! {
                        ended = self.stay(&session, control) => ended,
                        () = moved(&mut targets, endpoint) => {
                            let elsewhere = "the client goes to another address of the bus";
                            let reason = Refusal::new(code::SHUTDOWN, elsewhere);
                            session.link.close(&reason);
                            reason.into()
                        }
                    };
                    self.session.send_replace(None);
                    self.hub.send_replace(HubPresence::Offline);
                    ended
                }
                Ok(Err(error)) => error,
                Err(_) => Error::lost("the bus did not answer in time"),
            };
            tracing::info!(error = %ended, "the bus connection ended");
            let superseded = ended.code() == Some(code::HUB_SUPERSEDED);
            self.status.send_modify(|status| {
                status.connected = None;
                status.last_error = Some(ended);
            });
            if superseded {
                self.stop.cancel();
                return;
            }
            pause = tokio::select! {
                () = sleep(jittered(pause)) => (pause * 2).min(LONGEST_PAUSE),
                _ = targets.changed() => FIRST_PAUSE,
            };
        }
    }

    /// Ends the session of a client that stopped. Feeds and logs may still hold its connection, so it is closed here and
    /// not only with its last copy.
    fn end(&self) {
        let Some(session) = self.session.send_replace(None) else {
            return;
        };
        self.hub.send_replace(HubPresence::Offline);
        self.status.send_modify(|status| {
            status.connected = None;
            status.last_error = Some(stopped().into());
        });
        session.link.close(&stopped());
    }

    /// Says hello on `link`. Answers the session, the bus's welcome and the control stream.
    async fn join(&self, link: Link) -> Result<(Session, Welcome, Receiver), Error> {
        let (mut sender, mut receiver) = link.open().await?;
        let auth = lock(&self.ticket)
            .clone()
            .map_or(Auth::Certificate, Auth::Ticket);
        let hello = Hello {
            version: VERSION,
            session_id: self.session_id,
            auth,
        };
        let welcome = async {
            sender.send(Frame::from(hello)).await?;
            receiver.recv::<FromBus>().await
        };
        let welcome = match welcome.await {
            Ok(Some(Frame {
                head: FromBus::Welcome(welcome),
                ..
            })) => welcome,
            Ok(Some(_)) => return Err(FrameError::Malformed.into()),
            // The bus says why in the connection's close reason.
            Ok(None) | Err(_) => return Err(link.closed().await),
        };
        let (publish, mut messages) = mpsc::channel::<Bytes>(PUBLISHING);
        tokio::spawn(async move {
            while let Some(message) = messages.recv().await {
                if sender.send_encoded(&message).await.is_err() {
                    return;
                }
            }
        });
        Ok((Session { link, publish }, welcome, receiver))
    }

    /// Runs a connection until it ends, and answers why it did.
    async fn stay(self: &Arc<Self>, session: &Session, mut control: Receiver) -> Error {
        let events = async {
            while let Ok(Some(frame)) = control.recv::<FromBus>().await {
                match frame.head {
                    FromBus::Hub(hub) => {
                        self.hub.send_replace(hub);
                    }
                    FromBus::PublishRefused { subject, refusal } => {
                        tracing::warn!(%subject, %refusal, "the bus did not publish a message");
                    }
                    FromBus::Welcome(_) => return,
                }
            }
        };
        let requests = async {
            while let Ok((sender, receiver)) = session.link.accept().await {
                let served = Arc::clone(self).answer_request(sender, receiver);
                tokio::spawn(self.stop.clone().run_until_cancelled_owned(served));
            }
        };
        tokio::select! {
            // Everything below ends with the connection, and only this knows why.
            biased;
            reason = session.link.closed() => reason,
            () = events => {
                // The control stream ends only together with the connection.
                session.link.close(&Refusal::new(code::PROTOCOL, "the control stream ended"));
                session.link.closed().await
            }
            () = requests => session.link.closed().await,
        }
    }

    /// Answers one call or log. A log ends when its reader leaves in any way, and a call only when it is cancelled.
    async fn answer_request(self: Arc<Self>, mut sender: Sender, mut receiver: Receiver) {
        let Ok(Some(frame)) = receiver.recv::<Incoming>().await else {
            return;
        };
        let detached = frame.head.kind == ServiceKind::Call;
        let handler = lock(&self.services).1.get(&frame.head.service).cloned();
        let request = Request {
            subject: frame.head.subject,
            from: frame.head.from,
            generation: frame.head.generation,
            payload: frame.payload,
        };
        let work = async {
            match handler {
                Some(Handler::Call(handler)) => {
                    let answer = match handler(request).await {
                        Ok(payload) => Frame::new(Answer::Reply, payload),
                        Err(refusal) => Answer::Refused(refusal).into(),
                    };
                    sender.send(answer).await
                }
                Some(Handler::Log(handler)) => {
                    let (chunks, mut log) = mpsc::channel(1);
                    let mut source = pin!(handler(request, LogWriter(chunks)));
                    let mut ended = None;
                    loop {
                        tokio::select! {
                            biased;
                            Some(chunk) = log.recv() => {
                                sender.send(Frame::new(Answer::Chunk, chunk)).await?;
                            }
                            result = &mut source, if ended.is_none() => ended = Some(result),
                            else => break,
                        }
                    }
                    let last = match ended {
                        Some(Err(refusal)) => Answer::Refused(refusal),
                        _ => Answer::Done,
                    };
                    sender.send(Frame::from(last)).await
                }
                None => {
                    let gone = Refusal::new(code::NO_SERVICE, "the subject is served no more");
                    sender.send(Frame::from(Answer::Refused(gone))).await
                }
            }
        };
        let ended = async {
            if receiver.left().await == Left::Gone && detached {
                std::future::pending::<()>().await;
            }
        };
        let answered = tokio::select! {
            answered = work => answered,
            () = ended => return,
        };
        if answered.is_ok() {
            sender.finish();
        }
    }

    /// Keeps the stream `open` open on every connection and hands its answers on.
    async fn keep_open(
        self: Arc<Self>,
        open: Open,
        events: mpsc::Sender<Result<Event<Frame<Answer>>, Error>>,
        opened: oneshot::Sender<Result<(), Error>>,
    ) {
        let mut opened = Some(opened);
        loop {
            let session = match self.connection().await {
                Ok(session) => session,
                Err(error) => {
                    let _ = events.send(Err(error)).await;
                    return;
                }
            };
            let refused = async {
                let (mut sender, mut receiver) = session.link.open().await?;
                sender.send(Frame::from(open.clone())).await?;
                loop {
                    let frame = answer(&mut receiver).await?;
                    let event = match frame.head {
                        Answer::Opened => match opened.take() {
                            Some(opened) => {
                                let _ = opened.send(Ok(()));
                                continue;
                            }
                            None => Event::Interrupted,
                        },
                        Answer::Done => Event::Current,
                        _ => Event::Item(frame),
                    };
                    if events.send(Ok(event)).await.is_err() {
                        return Ok::<(), Error>(());
                    }
                }
            };
            match refused.await {
                Ok(()) => return,
                // The bus may not have counted out the connection before this one yet.
                Err(error) if opened.is_none() && error.code() == Some(code::QUOTA) => {
                    sleep(jittered(LONGEST_PAUSE)).await;
                }
                Err(error @ Error::Lost(_)) => {
                    // The stream may end a moment before its connection does.
                    tracing::debug!(%error, "a bus feed was interrupted");
                    let ended = timeout(FIRST_PAUSE, session.link.closed());
                    let _ = ended.await;
                }
                Err(error) => {
                    match opened.take() {
                        Some(opened) => drop(opened.send(Err(error))),
                        None => drop(events.send(Err(error)).await),
                    }
                    return;
                }
            }
        }
    }
}

/// Waits until the client is to go on without `endpoint`.
async fn moved(targets: &mut watch::Receiver<Target>, endpoint: &Endpoint) {
    let elsewhere = |target: &Target| !target.endpoints.contains(endpoint);
    if targets.wait_for(elsewhere).await.is_err() {
        // The client that holds the sender ended, and with it all that waits here.
        std::future::pending::<()>().await;
    }
}

/// Why a client that stops leaves the bus.
fn stopped() -> Refusal {
    Refusal::new(code::SHUTDOWN, "the client stops")
}

/// Half of `pause` to all of it, so that clients a restarted bus lost do not come back at one moment.
fn jittered(pause: Duration) -> Duration {
    let mut byte = [0; 1];
    // Without randomness the whole pause is as good.
    let part = getrandom::fill(&mut byte).map_or(1.0, |()| f64::from(byte[0]) / 255.0);
    pause.mul_f64(0.5 + part / 2.0)
}
