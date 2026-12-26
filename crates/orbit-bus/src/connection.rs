//! One client's connection, from its hello to its end.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use orbit_bus_client::link::{Link, Receiver, Sender};
use orbit_bus_client::{Error, new_id, tls};
use orbit_bus_proto::control::{Auth, FromBus, FromClient, Hello, HubPresence, Welcome};
use orbit_bus_proto::directory::{PRESENCE, from_bytes, to_bytes};
use orbit_bus_proto::stream::{Answer, Incoming, Open, ServiceKind};
use orbit_bus_proto::ticket::Claims;
use orbit_bus_proto::{Frame, Principal, Refusal, VERSION, code, inspect};
use rustls_pki_types::CertificateDer;
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::broker::{Broker, Right, Session, TicketTerm};
use crate::quota::Kind;

/// How long a client may take to say hello, and to open a stream it announced.
const HELLO: Duration = Duration::from_secs(10);
/// Refused publications a client is told about before the next ones go unsaid.
const NOTICES: usize = 16;

/// Reads the relay's state, when the server runs one.
pub(crate) type RelayReport = Arc<dyn Fn() -> Option<inspect::Relay> + Send + Sync>;

fn now() -> i64 {
    orbit_bulk::now()
}

fn protocol(error: impl std::fmt::Display) -> Refusal {
    Refusal::new(code::PROTOCOL, error)
}

/// Checks a ticket with the Hub's keys in the directory.
fn check_ticket(broker: &Broker, ticket: &[u8]) -> Result<(Principal, TicketTerm), Refusal> {
    let (claims, signer) = Claims::verify(ticket, &broker.hub_keys(), now())?;
    let user = Principal::ConnUser(claims.user);
    if !user.is_valid() {
        return Err(Refusal::new(code::TICKET_INVALID, "the user has no id"));
    }
    let expires_at = claims.expires_at;
    Ok((user, TicketTerm { expires_at, signer }))
}

/// Serves `link`, whose client presented `certificate`, until it ends.
pub(crate) async fn serve(
    broker: Arc<Broker>,
    link: Link,
    certificate: Option<CertificateDer<'static>>,
    remote: SocketAddr,
    relay: RelayReport,
) {
    let hello = async {
        let (sender, mut receiver) = link.accept().await?;
        let hello = receiver.recv::<Hello>().await?;
        Ok::<_, Error>((sender, receiver, hello))
    };
    let joined = match timeout(HELLO, hello).await {
        Ok(Ok((sender, receiver, Some(hello)))) => {
            admit(&broker, &link, hello.head, certificate, remote)
                .map(|admitted| (sender, receiver, admitted))
        }
        Ok(Ok(_)) => Err(protocol("no hello")),
        Ok(Err(error)) => Err(protocol(error)),
        Err(_) => Err(protocol("no hello in time")),
    };
    let (mut control, publications, (session, hub, notices)) = match joined {
        Ok(joined) => joined,
        Err(refusal) => {
            tracing::info!(%remote, %refusal, "a connection was not let in");
            broker.count_refused_connection();
            link.close(&refusal);
            return;
        }
    };
    tracing::info!(principal = %session.principal, connection = %session.id, transport = ?link.transport(), %remote, "a client connected");
    let running = session.tasks.token();
    let hub_changes = broker.hub.subscribe();
    let welcome = FromBus::Welcome(Welcome {
        bus_id: broker.bus_id.clone(),
        connection_id: session.id,
        session_id: session.client,
        principal: session.principal.clone(),
        hub,
    });
    let work = async {
        control.send(Frame::from(welcome)).await?;
        tokio::try_join!(
            tell(&mut control, hub, hub_changes, notices),
            publish(&broker, &session, publications),
            accept(&broker, &session, &relay),
        )
        .map(|_| ())
    };
    let reason = tokio::select! {
        biased;
        ended = link.closed() => match ended {
            Error::Refused(refusal) => refusal,
            other => protocol(other),
        },
        reason = ticket_end(&session) => reason,
        worked = work => protocol(worked.err().unwrap_or_else(|| Error::Lost("it is over".into()))),
    };
    broker.leave(&session, &reason);
    drop(running);
}

type Admitted = (Arc<Session>, HubPresence, mpsc::Receiver<FromBus>);

fn admit(
    broker: &Broker,
    link: &Link,
    hello: Hello,
    certificate: Option<CertificateDer<'static>>,
    remote: SocketAddr,
) -> Result<Admitted, Refusal> {
    if hello.version != VERSION {
        return Err(protocol(format_args!(
            "the bus speaks version {VERSION}, not {}",
            hello.version
        )));
    }
    let (principal, certificate, ticket) = match hello.auth {
        Auth::Certificate => {
            let own = certificate
                .and_then(|own| tls::principal_of(&own).map(|principal| (principal, own)));
            let (principal, own) = own.ok_or_else(|| {
                let none = "no certificate names a principal of the bus";
                Refusal::new(code::UNAUTHENTICATED, none)
            })?;
            (principal, Some(Sha256::digest(&own).into()), None)
        }
        Auth::Ticket(ticket) => {
            let (user, term) = check_ticket(broker, &ticket)?;
            (user, None, Some(term))
        }
    };
    let usage = broker.usage(&principal);
    let connection = usage
        .take(Kind::Connections, 1)
        .inspect_err(|refusal| broker.count_refusal(refusal))?;
    let (notices, told) = mpsc::channel(NOTICES);
    let session = Arc::new(Session {
        id: new_id().map_err(|error| Refusal::new(code::INTERNAL, error))?,
        client: hello.session_id,
        principal,
        certificate,
        ticket: watch::Sender::new(ticket),
        link: link.clone(),
        remote,
        connected_at: now(),
        usage,
        notices,
        closed: CancellationToken::new(),
        tasks: TaskTracker::new(),
        _connection: connection,
    });
    let hub = broker.join(&session)?;
    Ok((session, hub, told))
}

/// Waits until the client's ticket ends, or for ever without one.
async fn ticket_end(session: &Session) -> Refusal {
    let mut ticket = session.ticket.subscribe();
    loop {
        let Some(term) = *ticket.borrow_and_update() else {
            return std::future::pending().await;
        };
        let left = u64::try_from(term.expires_at - now()).unwrap_or(0);
        if left == 0 {
            return Refusal::new(code::TICKET_EXPIRED, "the ticket's time is over");
        }
        tokio::select! {
            () = sleep(Duration::from_secs(left)) => {}
            // The session holds the sender.
            _ = ticket.changed() => {}
        }
    }
}

/// Tells the client whether the Hub is connected, and which publications were refused.
async fn tell(
    control: &mut Sender,
    mut told: HubPresence,
    mut hub: watch::Receiver<HubPresence>,
    mut notices: mpsc::Receiver<FromBus>,
) -> Result<(), Error> {
    loop {
        let now = *hub.borrow_and_update();
        if now != told {
            control.send(Frame::from(FromBus::Hub(now))).await?;
            told = now;
        }
        tokio::select! {
            // The broker and the session hold the senders.
            _ = hub.changed() => {}
            Some(notice) = notices.recv() => control.send(Frame::from(notice)).await?,
        }
    }
}

async fn publish(broker: &Broker, session: &Session, mut from: Receiver) -> Result<(), Error> {
    while let Some(frame) = from.recv::<FromClient>().await? {
        let FromClient::Publish { subject } = frame.head;
        if let Err(refusal) = broker.publish(&session.principal, &subject, frame.payload) {
            broker.count_refusal(&refusal);
            let notice = FromBus::PublishRefused { subject, refusal };
            let _ = session.notices.try_send(notice);
        }
    }
    Err(Error::Lost("the client ended its control stream".into()))
}

/// Answers every stream the client opens, each on its own.
async fn accept(
    broker: &Arc<Broker>,
    session: &Arc<Session>,
    relay: &RelayReport,
) -> Result<(), Error> {
    loop {
        let (sender, receiver) = session.link.accept().await?;
        let request = Request {
            broker: Arc::clone(broker),
            session: Arc::clone(session),
            relay: Arc::clone(relay),
        };
        let answered = request.answer(sender, receiver);
        let closed = session.closed.clone();
        session
            .tasks
            .spawn(async move { closed.run_until_cancelled(answered).await });
    }
}

/// One stream a client opened.
struct Request {
    broker: Arc<Broker>,
    session: Arc<Session>,
    relay: RelayReport,
}

/// How a stream ended: with a refusal to tell, or because an end left.
enum Ended {
    Refused(Refusal),
    Lost,
}

impl From<Refusal> for Ended {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<Error> for Ended {
    fn from(_: Error) -> Self {
        Self::Lost
    }
}

impl Request {
    async fn answer(self, mut sender: Sender, mut receiver: Receiver) {
        let work = async {
            let _stream = self.session.usage.take(Kind::Streams, 1)?;
            let first = timeout(HELLO, receiver.recv::<Open>())
                .await
                .map_err(|_| Ended::Lost)??
                .ok_or(Ended::Lost)?;
            self.open(first, &mut sender, &mut receiver).await
        };
        match work.await {
            Ok(()) => sender.finish(),
            Err(Ended::Refused(refusal)) => {
                self.broker.count_refusal(&refusal);
                if sender
                    .send(Frame::from(Answer::Refused(refusal)))
                    .await
                    .is_ok()
                {
                    sender.finish();
                }
            }
            Err(Ended::Lost) => {}
        }
    }

    async fn open(
        &self,
        frame: Frame<Open>,
        sender: &mut Sender,
        receiver: &mut Receiver,
    ) -> Result<(), Ended> {
        let (broker, session, payload) = (&self.broker, &self.session, frame.payload);
        let answer = match frame.head {
            Open::Subscribe { pattern } => {
                return self
                    .lasting(Right::Subscribe, &pattern, receiver, async {
                        let subscription = broker.subscribe(session, &pattern);
                        let _registered = OnDrop(|| broker.unsubscribe(&subscription));
                        self.deliver(&subscription, sender).await
                    })
                    .await;
            }
            Open::WatchRetained { pattern } => {
                return self
                    .lasting(Right::Subscribe, &pattern, receiver, async {
                        self.watch(Some(pattern.clone()), sender).await
                    })
                    .await;
            }
            Open::WatchPresence => {
                return self
                    .lasting(Right::Subscribe, PRESENCE, receiver, async {
                        self.watch(None, sender).await
                    })
                    .await;
            }
            Open::Serve {
                service,
                pattern,
                kind,
            } => {
                return self
                    .lasting(Right::Subscribe, &pattern, receiver, async {
                        let id = broker.serve(session, service, &pattern, kind);
                        let _registered = OnDrop(|| broker.stop_serving(id));
                        sender.send(Frame::from(Answer::Opened)).await?;
                        std::future::pending().await
                    })
                    .await;
            }
            Open::Call {
                subject,
                timeout_ms,
            } => {
                let limit =
                    Duration::from_millis(timeout_ms.into()).min(broker.limits.longest_call);
                return self
                    .forward(subject, payload, Some(limit), sender, receiver)
                    .await;
            }
            Open::Log { subject } => {
                return self.forward(subject, payload, None, sender, receiver).await;
            }
            Open::PutRetained { key, generation } => {
                fenced(broker.write_document(session, &key, generation, Some(payload))?)
            }
            Open::DeleteRetained { key, generation } => {
                fenced(broker.write_document(session, &key, generation, None)?)
            }
            Open::GetRetained { key } => broker.read_document(&session.principal, &key)?,
            Open::RefreshTicket => {
                let (user, term) = check_ticket(broker, &payload)?;
                if user != session.principal {
                    let other = "the ticket is not for the connection's user";
                    return Err(Refusal::new(code::TICKET_INVALID, other).into());
                }
                broker.renew(session, term)?;
                Answer::Done.into()
            }
            Open::SyncDirectory { stamp } => {
                if self.session.principal != Principal::Hub {
                    return Err(only_the_hub().into());
                }
                let update = from_bytes(&payload).map_err(protocol)?;
                let broker = Arc::clone(broker);
                // It goes on when the Hub's connection ends halfway: memory and disk stay the same.
                let synced = tokio::spawn(async move { broker.sync(stamp, update).await });
                let internal = |error| Refusal::new(code::INTERNAL, error);
                synced.await.map_err(internal)??.into()
            }
            Open::Inspect => {
                if !matches!(self.session.principal, Principal::Hub | Principal::Bus(_)) {
                    return Err(only_the_hub().into());
                }
                let report = broker.report((self.relay)());
                Frame::new(Answer::Reply, to_bytes(&report).map_err(protocol)?.into())
            }
        };
        Ok(sender.send(answer).await?)
    }

    /// Runs a stream that lasts, until the client leaves it or loses its right.
    async fn lasting(
        &self,
        right: Right,
        subject: &str,
        receiver: &mut Receiver,
        work: impl Future<Output = Result<(), Error>>,
    ) -> Result<(), Ended> {
        let _counted = self.session.usage.take(Kind::Subscriptions, 1)?;
        let grant = self.broker.grant(&self.session, right, subject)?;
        tokio::select! {
            biased;
            () = grant.end.cancelled() => Err(Ended::Lost),
            () = receiver.left() => Err(Ended::Lost),
            worked = work => Ok(worked?),
        }
    }

    async fn deliver(
        &self,
        subscription: &crate::broker::Subscription,
        sender: &mut Sender,
    ) -> Result<(), Error> {
        sender.send(Frame::from(Answer::Opened)).await?;
        loop {
            let (messages, next) = subscription.next();
            if messages > 0 {
                sender
                    .send(Frame::from(Answer::Missed { messages }))
                    .await?;
            }
            match next {
                Some((frame, _waiting)) => sender.send_encoded(&frame).await?,
                None => subscription.arrived.notified().await,
            }
        }
    }

    async fn watch(&self, pattern: Option<String>, sender: &mut Sender) -> Result<(), Error> {
        let documents = pattern.is_some();
        let (id, watch) = self.broker.watch(pattern);
        let _registered = OnDrop(|| self.broker.unwatch(id));
        sender.send(Frame::from(Answer::Opened)).await?;
        let mut existing = true;
        loop {
            for name in watch.take() {
                let value = if documents {
                    self.broker.document(&name)
                } else {
                    self.broker.node(&name)
                };
                sender.send(value).await?;
            }
            if std::mem::take(&mut existing) {
                sender.send(Frame::from(Answer::Done)).await?;
            }
            watch.arrived.notified().await;
        }
    }

    /// Hands a call or a log to whoever serves it, and the answer back. One frame at a time is on its way, so a slow
    /// reader holds up the source.
    async fn forward(
        &self,
        subject: String,
        payload: Bytes,
        limit: Option<Duration>,
        sender: &mut Sender,
        receiver: &mut Receiver,
    ) -> Result<(), Ended> {
        let kind = match limit {
            Some(_) => ServiceKind::Call,
            None => ServiceKind::Log,
        };
        let from = &self.session.principal;
        let grant = self.broker.grant(&self.session, Right::Publish, &subject)?;
        let service = self.broker.service(&subject, kind)?;
        let theirs = &service.session;
        // A revocation of the client that serves waits for this stream too.
        let _running = theirs.tasks.token();
        let deadline = async {
            match limit {
                Some(limit) => sleep(limit).await,
                None => std::future::pending().await,
            }
        };
        let mut deadline = std::pin::pin!(deadline);
        let lost = || Refusal::new(code::SERVICE_LOST, "whoever served the subject went away");

        let waiting = theirs.usage.wait(from, payload.len())?;
        let opened = async {
            let (mut to, back) = theirs.link.open().await?;
            let incoming = Incoming {
                service: service.number,
                subject,
                from: from.clone(),
                kind,
            };
            to.send(Frame::new(incoming, payload)).await?;
            Ok::<_, Error>((to, back))
        };
        // `_to` stays: dropped, it tells the client that serves that the caller left.
        let (_to, mut back) = unless(&grant.end, receiver, async {
            tokio::select! {
                () = theirs.closed.cancelled() => Err(lost()),
                () = &mut deadline => Err(late()),
                opened = opened => opened.map_err(|_| lost()),
            }
        })
        .await??;
        drop(waiting);
        loop {
            let frame = unless(&grant.end, receiver, async {
                tokio::select! {
                    () = theirs.closed.cancelled() => Err(lost()),
                    () = &mut deadline => Err(late()),
                    frame = back.recv_encoded() => frame.ok().flatten().ok_or_else(lost),
                }
            })
            .await??;
            let head = Frame::<Answer>::decode(&frame).map_err(protocol)?.head;
            let more = match (&head, kind) {
                (Answer::Chunk, ServiceKind::Log) => true,
                (Answer::Done, ServiceKind::Log)
                | (Answer::Reply, ServiceKind::Call)
                | (Answer::Refused(_), _) => false,
                _ => return Err(protocol("whoever serves the subject broke the protocol").into()),
            };
            let _waiting = self.session.usage.wait(&theirs.principal, frame.len())?;
            unless(&grant.end, receiver, async {
                tokio::select! {
                    // What a revoked client said does not go on.
                    () = theirs.closed.cancelled() => Err(Ended::Lost),
                    sent = sender.send_encoded(&frame) => Ok(sent?),
                }
            })
            .await??;
            if !more {
                return Ok(());
            }
        }
    }
}

/// Runs `work` unless the caller leaves or loses its right.
async fn unless<T>(
    end: &CancellationToken,
    caller: &mut Receiver,
    work: impl Future<Output = T>,
) -> Result<T, Ended> {
    tokio::select! {
        biased;
        () = end.cancelled() => Err(Ended::Lost),
        () = caller.left() => Err(Ended::Lost),
        done = work => Ok(done),
    }
}

fn only_the_hub() -> Refusal {
    Refusal::new(code::FORBIDDEN, "only the Hub may do this")
}

fn late() -> Refusal {
    Refusal::new(code::TIMEOUT, "the call took too long")
}

fn fenced(written: Result<(), orbit_bus_proto::stream::Generation>) -> Frame<Answer> {
    written
        .map_or_else(|current| Answer::Fenced { current }, |()| Answer::Done)
        .into()
}

/// Undoes a registration, also when the stream's work is dropped halfway.
struct OnDrop<F: Fn()>(F);

impl<F: Fn()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}
