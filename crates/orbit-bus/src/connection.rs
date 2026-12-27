//! One client's connection, from its hello to its end.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use orbit_bus_client::link::{Left, Link, Receiver, Sender};
use orbit_bus_client::{Error, new_id, tls};
use orbit_bus_proto::control::{Auth, FromBus, FromClient, Hello, HubPresence, Welcome};
use orbit_bus_proto::directory::{Generation, PRESENCE, from_bytes, to_bytes};
use orbit_bus_proto::stream::{Answer, Incoming, Open, ServiceKind};
use orbit_bus_proto::ticket::Claims;
use orbit_bus_proto::{Frame, FrameError, Principal, Refusal, VERSION, code};
use rustls_pki_types::CertificateDer;
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};

use crate::broker::{Broker, Right, Session, TicketTerm, no_directory};
use crate::quota::{Held, Kind};

/// How long a client may take to say hello, and to open a stream it announced.
const HELLO: Duration = Duration::from_secs(10);
/// The longest hello, a ticket included. The bus reads no more from a client it does not know.
const HELLO_BYTES: usize = 4096;
/// Refused publications a client is told about before the next ones go unsaid.
const NOTICES: usize = 16;

/// The Unix time in seconds.
fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |since| {
        i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
    })
}

fn protocol(error: impl std::fmt::Display) -> Refusal {
    Refusal::new(code::PROTOCOL, error)
}

/// Checks a ticket with the Hub's keys in the directory.
fn check_ticket(broker: &Broker, ticket: &[u8]) -> Result<(Principal, TicketTerm), Refusal> {
    let invalid = |why: &str| Refusal::new(code::TICKET_INVALID, why);
    let held = broker.directory();
    let directory = &held.ok_or_else(no_directory)?.content;
    let (claims, signer) = Claims::verify(ticket, &directory.hub_keys, now())?;
    let user = Principal::ConnUser(claims.user);
    if !user.is_valid() {
        return Err(invalid("the user has no id"));
    }
    let term = TicketTerm {
        expires_at: claims.expires_at,
        signer,
        generation: claims.generation,
    };
    Ok((user, term))
}

/// Whom a certificate names, and which of its credentials it is.
type Proof = (Principal, Generation);

/// Serves `link`, whose client presented `certificate`, until it ends.
pub(crate) async fn serve(
    broker: Arc<Broker>,
    link: Link,
    certificate: Option<CertificateDer<'static>>,
    remote: SocketAddr,
) {
    let full = |_| Refusal::new(code::QUOTA, "the bus has no room for another connection");
    let enter = async {
        let slot = broker.connections.try_acquire().map_err(full)?;
        let proof: Option<Proof> = certificate.and_then(|own| {
            tls::principal_of(&own).map(|principal| (principal, tls::generation_of(&own)))
        });
        // Until its hello a known client counts against its own limit, and everybody else against one they share. So
        // clients that connect and say nothing never keep a known one out.
        let known = proof
            .as_ref()
            .filter(|(name, own)| broker.admits(name, own));
        let (counted, _unproven) = match known {
            Some((name, _)) => {
                let counted = broker.usage(name).take(Kind::Connections, 1)?;
                (Some(counted), None)
            }
            None => (None, Some(broker.unproven.try_acquire().map_err(full)?)),
        };
        let hello = async {
            let (sender, mut receiver) = link.accept().await?;
            if receiver.next_length().await? > Some(HELLO_BYTES) {
                return Err(FrameError::TooLarge.into());
            }
            let hello = receiver.recv::<Hello>().await?;
            Ok::<_, Error>((sender, receiver, hello))
        };
        let hello = timeout(HELLO, hello).await;
        let hello = hello.map_err(|_| protocol("no hello in time"))?;
        let (sender, receiver, hello) = hello.map_err(protocol)?;
        let hello = hello.ok_or_else(|| protocol("no hello"))?.head;
        let admitted = admit(&broker, &link, hello, proof, counted, remote)?;
        Ok((slot, sender, receiver, admitted))
    };
    let (_slot, mut control, publications, admitted) = match enter.await {
        Ok(entered) => entered,
        Err(refusal) => {
            tracing::info!(%remote, %refusal, "a connection was not let in");
            broker.count_refusal(&refusal);
            broker.count_refused_connection();
            link.close(&refusal);
            return;
        }
    };
    let (session, hub, notices, running) = admitted;
    tracing::info!(principal = %session.principal, connection = %session.id, %remote, "a client connected");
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
            accept(&broker, &session),
        )
        .map(|_| ())
    };
    let reason = tokio::select! {
        biased;
        ended = link.closed() => match ended {
            // What the client says about it is the client's, and nothing the bus repeats.
            Error::Refused(_) => protocol("the client closed the connection"),
            other => protocol(other),
        },
        reason = ticket_end(&session) => reason,
        worked = work => protocol(worked.err().unwrap_or_else(|| Error::Lost("it is over".into()))),
    };
    broker.leave(&session, &reason);
    // Whoever waits for the connection's end finds nothing left that it held.
    drop(session);
    drop(running);
}

/// A connection that was let in, whether the Hub is there, what the client is told, and what keeps a revocation waiting
/// until the connection is served no more.
type Admitted = (
    Arc<Session>,
    HubPresence,
    mpsc::Receiver<FromBus>,
    TaskTrackerToken,
);

fn admit(
    broker: &Broker,
    link: &Link,
    hello: Hello,
    proof: Option<Proof>,
    counted: Option<Held>,
    remote: SocketAddr,
) -> Result<Admitted, Refusal> {
    if hello.version != VERSION {
        return Err(protocol(format_args!(
            "the bus speaks version {VERSION}, not {}",
            hello.version
        )));
    }
    let (principal, generation, ticket, counted) = match hello.auth {
        Auth::Certificate => {
            let (principal, own) = proof.ok_or_else(|| {
                let none = "no certificate names a principal of the bus";
                Refusal::new(code::UNAUTHENTICATED, none)
            })?;
            (principal, own, None, counted)
        }
        Auth::Ticket(ticket) => {
            let (user, term) = check_ticket(broker, &ticket)?;
            (user, term.generation, Some(term), None)
        }
    };
    let usage = broker.usage(&principal);
    let connection = counted.map_or_else(|| usage.take(Kind::Connections, 1), Ok)?;
    let (notices, told) = mpsc::channel(NOTICES);
    let session = Arc::new(Session {
        id: new_id().map_err(|error| Refusal::new(code::INTERNAL, error))?,
        client: hello.session_id,
        principal,
        generation,
        ticket: watch::Sender::new(ticket),
        link: link.clone(),
        remote,
        connected_at: now(),
        usage,
        notices,
        closed: CancellationToken::new(),
        revoked: AtomicBool::new(false),
        tasks: TaskTracker::new(),
        _connection: connection,
    });
    // From before it is let in, so that no revocation finds it without.
    let running = session.tasks.token();
    let hub = broker.join(&session)?;
    Ok((session, hub, told, running))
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
        if let Err(refusal) = broker.publish(session, &subject, frame.payload) {
            broker.count_refusal(&refusal);
            let notice = FromBus::PublishRefused { subject, refusal };
            let _ = session.notices.try_send(notice);
        }
    }
    Err(Error::Lost("the client ended its control stream".into()))
}

/// Answers every stream the client opens, each on its own.
async fn accept(broker: &Arc<Broker>, session: &Arc<Session>) -> Result<(), Error> {
    loop {
        let (sender, receiver) = session.link.accept().await?;
        let request = Request {
            broker: Arc::clone(broker),
            session: Arc::clone(session),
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
            let length = timeout(HELLO, receiver.next_length()).await;
            let length = length.map_err(|_| Ended::Lost)??.ok_or(Ended::Lost)?;
            // Before the bus reads the request, and until it was handed on.
            let room = self.session.usage.take(Kind::RequestBytes, length)?;
            let first = receiver.recv::<Open>().await?.ok_or(Ended::Lost)?;
            self.open(first, room, &mut sender, &mut receiver).await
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
        room: Held,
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
            Open::WatchPresence => {
                return self
                    .lasting(Right::Subscribe, PRESENCE, receiver, async {
                        self.watch(sender).await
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
                    .forward(subject, payload, room, Some(limit), sender, receiver)
                    .await;
            }
            Open::Log { subject } => {
                return self
                    .forward(subject, payload, room, None, sender, receiver)
                    .await;
            }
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
                let (broker, hub) = (Arc::clone(broker), Arc::clone(session));
                // What it revokes ends, also when the Hub's connection does halfway.
                let synced = tokio::spawn(async move { broker.sync(&hub, stamp, update).await });
                let internal = |error| Refusal::new(code::INTERNAL, error);
                synced.await.map_err(internal)??.into()
            }
            Open::Inspect => {
                if !matches!(self.session.principal, Principal::Hub | Principal::Bus(_)) {
                    return Err(only_the_hub().into());
                }
                let report = broker.report();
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
            _ = receiver.left() => Err(Ended::Lost),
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

    async fn watch(&self, sender: &mut Sender) -> Result<(), Error> {
        let (id, watch) = self.broker.watch();
        let _registered = OnDrop(|| self.broker.unwatch(id));
        sender.send(Frame::from(Answer::Opened)).await?;
        let mut existing = true;
        loop {
            for name in watch.take() {
                sender.send(self.broker.node(&name)).await?;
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
        room: Held,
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
        // It outlives everything below, so a change of whoever serves waits until nothing of it goes on here.
        let serving = self.broker.service(&subject, kind)?;
        let (theirs, gone) = (&serving.service.session, &serving.grant.end);
        let deadline = async {
            match limit {
                Some(limit) => sleep(limit).await,
                None => std::future::pending().await,
            }
        };
        let mut deadline = std::pin::pin!(deadline);

        let waiting = theirs.usage.wait(from, payload.len())?;
        let mut toward = Toward {
            sender: None,
            caller: &self.session,
            right: &grant.end,
        };
        let mut back = unless(&grant.end, receiver, async {
            let opened = async {
                let (to, back) = theirs.link.open().await?;
                let incoming = Incoming {
                    service: serving.service.number,
                    subject,
                    from: from.clone(),
                    generation: self.session.generation,
                    kind,
                };
                let to = toward.sender.insert(to);
                to.send(Frame::new(incoming, payload)).await?;
                Ok::<_, Error>(back)
            };
            tokio::select! {
                () = gone.cancelled() => Err(lost()),
                () = &mut deadline => Err(late()),
                opened = opened => opened.map_err(|_| lost()),
            }
        })
        .await
        .and_then(|opened| Ok(opened?))
        .inspect_err(|ended| toward.ended(ended))?;
        drop((waiting, room));
        let relayed = async {
            loop {
                // The caller's room is taken before the answer is read, so nobody makes the bus hold more than that.
                let next = async {
                    let length = back.next_length().await.ok().flatten().ok_or_else(lost)?;
                    let waiting = self.session.usage.wait(&theirs.principal, length)?;
                    let frame = back.recv_encoded().await.ok().flatten();
                    Ok::<_, Refusal>((frame.ok_or_else(lost)?, waiting))
                };
                let (frame, _waiting) = unless(&grant.end, receiver, async {
                    tokio::select! {
                        () = gone.cancelled() => Err(lost()),
                        () = &mut deadline => Err(late()),
                        next = next => next,
                    }
                })
                .await??;
                let head = Frame::<Answer>::decode(&frame).map_err(protocol)?.head;
                let more = match (&head, kind) {
                    (Answer::Chunk, ServiceKind::Log) => true,
                    (Answer::Done, ServiceKind::Log)
                    | (Answer::Reply, ServiceKind::Call)
                    | (Answer::Refused(_), _) => false,
                    _ => {
                        let broken = "whoever serves the subject broke the protocol";
                        return Err(Ended::from(protocol(broken)));
                    }
                };
                // The frame may be half sent when its time is over, so nothing can follow it: the stream is reset.
                let stalled = async {
                    match kind {
                        ServiceKind::Call => (&mut deadline).await,
                        ServiceKind::Log => sleep(self.broker.limits.log_stall).await,
                    }
                };
                unless(&grant.end, receiver, async {
                    tokio::select! {
                        // What a revoked client said does not go on.
                        () = gone.cancelled() => Err(Ended::Lost),
                        () = stalled => Err(Ended::Lost),
                        sent = sender.send_encoded(&frame) => Ok(sent?),
                    }
                })
                .await??;
                if !more {
                    return Ok(());
                }
            }
        };
        relayed.await.inspect_err(|ended| toward.ended(ended))
    }
}

/// The caller's half of a call or a log, toward whoever serves it. Dropped, it tells them that the caller left, or that
/// the call is cancelled when the caller may not ask any more.
struct Toward<'a> {
    sender: Option<Sender>,
    caller: &'a Session,
    right: &'a CancellationToken,
}

impl Toward<'_> {
    /// A refusal ends the work: its time is over, or the caller cancelled it. A caller that only left does not.
    fn ended(&mut self, ended: &Ended) {
        if matches!(ended, Ended::Refused(_)) {
            self.cancel();
        }
    }

    fn cancel(&mut self) {
        if let Some(mut sender) = self.sender.take() {
            sender.cancel();
        }
    }
}

impl Drop for Toward<'_> {
    fn drop(&mut self) {
        let left = self.caller.closed.is_cancelled();
        if self.caller.revoked.load(Ordering::Acquire) || (self.right.is_cancelled() && !left) {
            self.cancel();
        }
    }
}

/// Runs `work` unless the caller leaves, cancels or loses its right.
async fn unless<T>(
    end: &CancellationToken,
    caller: &mut Receiver,
    work: impl Future<Output = T>,
) -> Result<T, Ended> {
    tokio::select! {
        biased;
        () = end.cancelled() => Err(Ended::Lost),
        left = caller.left() => Err(match left {
            Left::Cancelled => Refusal::new(code::CANCELLED, "the caller cancelled it").into(),
            Left::Gone => Ended::Lost,
        }),
        done = work => Ok(done),
    }
}

fn only_the_hub() -> Refusal {
    Refusal::new(code::FORBIDDEN, "only the Hub may do this")
}

fn lost() -> Refusal {
    Refusal::new(code::SERVICE_LOST, "whoever served the subject went away")
}

fn late() -> Refusal {
    Refusal::new(code::TIMEOUT, "the call took too long")
}

/// Undoes a registration, also when the stream's work is dropped halfway.
struct OnDrop<F: Fn()>(F);

impl<F: Fn()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

#[cfg(test)]
mod tests {
    use orbit_bus_proto::directory::{Acl, Directory, Update};

    use super::*;
    use crate::broker::tests::{broker, link};

    /// A revocation that comes right after a client was let in waits for the connection, which nothing serves yet.
    #[tokio::test]
    async fn a_revocation_never_overlooks_a_connection_that_just_came_in() {
        let (broker, hub) = broker().await;
        let node = Principal::Node("a".into());
        let mut directory = Directory {
            version: 1,
            principals: [(node.clone(), Acl::default())].into(),
            ..Directory::default()
        };
        let update = Update::Snapshot(directory.clone());
        broker.sync(&hub, directory.stamp(), update).await.unwrap();
        let hello = Hello {
            version: VERSION,
            session_id: new_id().unwrap(),
            auth: Auth::Certificate,
        };
        let (proof, remote) = ((node, [0; 16]), ([127, 0, 0, 1], 1).into());
        let counted = broker.usage(&proof.0).take(Kind::Connections, 1).unwrap();
        let admitted = admit(
            &broker,
            &link().await,
            hello,
            Some(proof),
            Some(counted),
            remote,
        );
        let admitted = admitted.unwrap();

        directory.version = 2;
        directory.principals.clear();
        let stamp = directory.stamp();
        let syncing = Arc::clone(&broker);
        let mut synced = tokio::spawn(async move {
            let update = Update::Snapshot(directory);
            syncing.sync(&hub, stamp, update).await
        });
        let early = timeout(Duration::from_millis(100), &mut synced).await;
        assert!(early.is_err(), "it did not wait for the connection");
        assert!(admitted.0.closed.is_cancelled());
        drop(admitted);
        assert_eq!(synced.await.unwrap(), Ok(Answer::Directory(stamp)));
    }
}
