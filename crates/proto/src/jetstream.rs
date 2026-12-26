//! The lifecycle of one JetStream pull delivery, shared by the Gateway and the agents.
//!
//! A consumer redelivers a message whose acknowledgement wait passes without an answer. Work that can outlast the wait
//! runs inside [`with_progress_ack`], which tells JetStream the work goes on. When the work ends, [`settle`] answers
//! the delivery with one [`Verdict`].

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_nats::StatusCode;
use async_nats::jetstream::consumer::{self, PullConsumer, pull};
use async_nats::jetstream::{AckKind, Context as JetStream, Message};
use bytes::Bytes;
use futures::StreamExt as _;

/// How long a pulled order may go without an acknowledgement or a progress acknowledgement before JetStream sends it
/// again. The Gateway makes each node's consumer with it, and the agent paces its progress acknowledgements by it.
pub const ACK_WAIT: Duration = Duration::from_secs(30);
/// The longest gap between two progress acknowledgements.
pub const PROGRESS_MAX: Duration = Duration::from_secs(10);
/// The shortest gap between two progress acknowledgements.
const PROGRESS_MIN: Duration = Duration::from_millis(100);
/// How long one on-demand pull request waits on JetStream before returning empty so the caller can
/// re-check its concurrency slots and open gate.
pub const PULL_EXPIRES: Duration = Duration::from_secs(5);
/// How long after a pull request expired its answer may still arrive. Past it the request counts as lost, as when the
/// connection dropped, and the caller pulls again.
const PULL_GRACE: Duration = Duration::from_secs(5);
/// Initial retry delay after a transient JetStream pull or stream error.
pub const PULL_RETRY_INITIAL: Duration = Duration::from_millis(200);
/// Upper bound on retry delay after repeated transient JetStream pull or stream errors.
pub const PULL_RETRY_MAX: Duration = Duration::from_secs(5);

/// How often work on a delivery tells JetStream it still runs: a third of the consumer's acknowledgement wait, so two
/// progress acknowledgements may be lost before JetStream sends the message again. At most [`PROGRESS_MAX`].
pub fn progress_every(ack_wait: Duration) -> Duration {
    (ack_wait / 3).clamp(PROGRESS_MIN, PROGRESS_MAX)
}

/// How a delivery is answered once its work ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The work is done.
    Ack,
    /// The work is done, and the caller waits until JetStream confirms the acknowledgement.
    DoubleAck,
    /// The work did not finish. JetStream sends the message again after the delay.
    Nak(Duration),
    /// The message can never be handled. JetStream does not send it again.
    Term,
}

/// The acknowledgements a JetStream delivery takes. [`Message`] implements it; tests use a recording stand-in.
pub trait Acknowledge: Sync {
    /// Sends one acknowledgement of `kind`.
    fn acknowledge(
        &self,
        kind: AckKind,
    ) -> impl Future<Output = Result<(), async_nats::Error>> + Send;

    /// Acknowledges the message and waits until JetStream confirms it.
    fn acknowledge_confirmed(&self) -> impl Future<Output = Result<(), async_nats::Error>> + Send;
}

impl Acknowledge for Message {
    fn acknowledge(
        &self,
        kind: AckKind,
    ) -> impl Future<Output = Result<(), async_nats::Error>> + Send {
        self.ack_with(kind)
    }

    fn acknowledge_confirmed(&self) -> impl Future<Output = Result<(), async_nats::Error>> + Send {
        self.double_ack()
    }
}

/// Answers `message` with `verdict`.
///
/// # Errors
///
/// Returns the NATS error when the acknowledgement could not be sent or, for [`Verdict::DoubleAck`], confirmed.
pub async fn settle(message: &impl Acknowledge, verdict: Verdict) -> Result<(), async_nats::Error> {
    match verdict {
        Verdict::Ack => message.acknowledge(AckKind::Ack).await,
        Verdict::DoubleAck => message.acknowledge_confirmed().await,
        Verdict::Nak(delay) => message.acknowledge(AckKind::Nak(Some(delay))).await,
        Verdict::Term => message.acknowledge(AckKind::Term).await,
    }
}

/// Runs `work` and sends [`AckKind::Progress`] for `message` every [`progress_every`] of `ack_wait` while it runs, so
/// JetStream does not send the message again while it is still being handled. A lost progress acknowledgement is
/// logged; the next one still extends the wait.
pub async fn with_progress_ack<F: Future>(
    message: &impl Acknowledge,
    ack_wait: Duration,
    work: F,
) -> F::Output {
    let every = progress_every(ack_wait);
    let mut alive = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut work = std::pin::pin!(work);
    loop {
        tokio::select! {
            biased;
            output = &mut work => return output,
            _ = alive.tick() => {
                if let Err(error) = message.acknowledge(AckKind::Progress).await {
                    tracing::warn!(%error, "progress acknowledgement failed");
                }
            }
        }
    }
}

/// Publishes `body` on `subject`, and answers whether JetStream stored it.
///
/// The message carries no `Nats-Msg-Id`. JetStream drops a repeated id across the whole stream, whichever node sent the
/// first one, so another node could suppress this message by using its id first. A retry may store the message twice;
/// its reader handles the second one as a repeat.
pub async fn publish_stored(
    js: &async_nats::jetstream::Context,
    subject: String,
    body: Vec<u8>,
) -> bool {
    match js.publish(subject, body.into()).await {
        Ok(ack) => ack.await.is_ok(),
        Err(_) => false,
    }
}

/// Whether a JetStream pull or stream error is expected to clear on retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullFailure {
    /// A temporary transport, timeout, heartbeat, leader-election, or server-restart error: back
    /// off and retry.
    Transient,
    /// A permanent consumer, request-limit, or closed-client error: stop and report it.
    Fatal,
}

/// Bounded exponential backoff for JetStream pull and stream retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PullBackoff {
    initial: Duration,
    max: Duration,
    next: Duration,
}

impl PullBackoff {
    /// Creates a backoff starting at `initial` and doubling up to `max`.
    pub const fn new(initial: Duration, max: Duration) -> Self {
        Self {
            initial,
            max,
            next: initial,
        }
    }

    /// Default retry backoff for JetStream pull loops ([`PULL_RETRY_INITIAL`] to [`PULL_RETRY_MAX`]).
    pub const fn default_pull() -> Self {
        Self::new(PULL_RETRY_INITIAL, PULL_RETRY_MAX)
    }

    /// Returns the next retry delay and doubles it for the following failure, capped at `max`.
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.next;
        self.next = self.next.saturating_mul(2).min(self.max);
        delay
    }

    /// Resets the retry delay back to `initial` after a pull succeeds.
    pub fn reset(&mut self) {
        self.next = self.initial;
    }
}

/// Classifies a NATS / JetStream error string from a pull delivery or stream.
pub fn classify_status_text(text: &str) -> PullFailure {
    let lower = text.to_ascii_lowercase();
    for fatal in [
        "consumer deleted",
        "push based",
        "push consumer",
        "exceeded maxrequest",
        "message size exceeds maxbytes",
        "bad request",
        " 400,",
        "invalid subject",
        "invalid queue",
        "max payload",
        "client closed",
        "connection closed",
        "channel closed",
        "failed to send",
        "serialize failed",
    ] {
        if lower.contains(fatal) {
            return PullFailure::Fatal;
        }
    }
    for transient in [
        "503",
        "408",
        "404",
        "no responders",
        "no messages",
        "timed out",
        "timeout",
        "heartbeat",
        "leadership change",
        "server shutdown",
        "consumer is paused",
        "exceeded maxwaiting",
        "batch completed",
        "pin id mismatch",
        "reconnect",
        "disconnected",
        "broken pipe",
        "connection reset",
        "flush failed",
    ] {
        if lower.contains(transient) {
            return PullFailure::Transient;
        }
    }
    PullFailure::Fatal
}

/// Classifies an error yielded by [`pull::Stream`].
pub fn classify_messages_error(error: &pull::MessagesError) -> PullFailure {
    use pull::MessagesErrorKind;

    match error.kind() {
        MessagesErrorKind::MissingHeartbeat
        | MessagesErrorKind::NoResponders
        | MessagesErrorKind::Pull => PullFailure::Transient,
        MessagesErrorKind::ConsumerDeleted
        | MessagesErrorKind::PushBasedConsumer
        | MessagesErrorKind::RequestLimitExceeded => PullFailure::Fatal,
        MessagesErrorKind::Other => classify_status_text(&error.to_string()),
    }
}

/// Classifies an error returned when opening a [`pull::Stream`].
pub fn classify_stream_error(error: &consumer::StreamError) -> PullFailure {
    use consumer::StreamErrorKind;

    match error.kind() {
        StreamErrorKind::TimedOut => PullFailure::Transient,
        StreamErrorKind::Other => classify_status_text(&error.to_string()),
    }
}

/// Outcome of one on-demand pull attempt.
#[derive(Debug, PartialEq, Eq)]
pub enum PullStep<M, E> {
    /// One message was delivered.
    Message(M),
    /// The pull request expired with no waiting message; re-check slots and gate before pulling again.
    Empty,
    /// A transient pull error: back off and try again.
    Transient(E),
    /// A fatal error or closed connection: end the pull loop with this error.
    Fatal(E),
}

/// Fetches at most one message on demand, with no background prefetching.
pub trait PullSource {
    type Message: Send + 'static;
    type Error: fmt::Display + Send + 'static;

    /// Fetches one message (or returns [`PullStep::Empty`] when the pull wait expires).
    fn pull_one(&mut self) -> impl Future<Output = PullStep<Self::Message, Self::Error>> + Send;
}

/// On-demand single-message puller that binds to a durable consumer by its name alone.
///
/// Each pull subscribes to a fresh inbox and publishes one request on
/// `$JS.API.CONSUMER.MSG.NEXT.<stream>.<consumer>`. It never asks for `CONSUMER.INFO` or `STREAM.INFO`, which a
/// `nats-server` answers itself in an account without JetStream. A consumer that does not exist yet answers no
/// responders (`503`), a transient failure the pull loop retries.
///
/// The request waits on the server (no `no_wait`), and nothing is prefetched while all slots are busy or the consumer
/// gate is closed.
pub struct DirectPull {
    js: JetStream,
    subject: String,
    request: Bytes,
    expires: Duration,
}

impl DirectPull {
    /// Creates a puller of `consumer` on `stream` that waits at most [`PULL_EXPIRES`] per request.
    pub fn new(js: JetStream, stream: &str, consumer: &str) -> Self {
        Self::with_expires(js, stream, consumer, PULL_EXPIRES)
    }

    /// Creates a puller of `consumer` on `stream` that waits at most `expires` per request.
    pub fn with_expires(js: JetStream, stream: &str, consumer: &str, expires: Duration) -> Self {
        let request = serde_json::json!({
            "batch": 1,
            "expires": u64::try_from(expires.as_nanos()).unwrap_or(u64::MAX),
        });
        Self {
            js,
            subject: format!("$JS.API.CONSUMER.MSG.NEXT.{stream}.{consumer}"),
            request: request.to_string().into(),
            expires,
        }
    }
}

impl PullSource for DirectPull {
    type Message = Message;
    type Error = String;

    async fn pull_one(&mut self) -> PullStep<Self::Message, Self::Error> {
        let client = self.js.client();
        let inbox = client.new_inbox();
        // Both fail only for a closed client or a subject that can never work.
        let mut frames = match client.subscribe(inbox.clone()).await {
            Ok(frames) => frames,
            Err(error) => return PullStep::Fatal(format!("subscribe to the pull inbox: {error}")),
        };
        if let Err(error) = client
            .publish_with_reply(self.subject.clone(), inbox, self.request.clone())
            .await
        {
            return PullStep::Fatal(format!("send the pull request: {error}"));
        }
        match tokio::time::timeout(
            self.expires.saturating_add(PULL_GRACE),
            pull_answer(&mut frames),
        )
        .await
        {
            Ok(PullStep::Message(message)) => PullStep::Message(Message {
                context: self.js.clone(),
                message,
            }),
            Ok(PullStep::Empty) | Err(_) => PullStep::Empty,
            Ok(PullStep::Transient(error)) => PullStep::Transient(error),
            Ok(PullStep::Fatal(error)) => PullStep::Fatal(error),
        }
    }
}

/// Reads the answer to one pull request from its inbox: the message, or the status that ended the request. Idle
/// heartbeats (`100`) are skipped, and `404` and `408` say that no message was waiting.
async fn pull_answer(
    frames: &mut (impl futures::Stream<Item = async_nats::Message> + Unpin),
) -> PullStep<async_nats::Message, String> {
    while let Some(frame) = frames.next().await {
        match frame.status.unwrap_or(StatusCode::OK) {
            StatusCode::OK => return PullStep::Message(frame),
            StatusCode::IDLE_HEARTBEAT => {}
            StatusCode::NOT_FOUND | StatusCode::TIMEOUT => return PullStep::Empty,
            status => {
                let error = format!("pull request answered {status}, {:?}", frame.description);
                return match classify_status_text(&error) {
                    PullFailure::Transient => PullStep::Transient(error),
                    PullFailure::Fatal => PullStep::Fatal(error),
                };
            }
        }
    }
    PullStep::Transient("pull inbox closed before an answer".into())
}

/// Pulls messages one at a time on demand and runs each `handle` on its own task, keeping at most
/// `slots` tasks in flight. Acquires a slot permit and waits for `wait_open` before every fetch so
/// nothing is prefetched while busy or draining. Transient pull errors back off with
/// [`PullBackoff::default_pull`] and retry instead of ending the loop.
///
/// # Errors
///
/// Returns the fatal error reported by `source`.
pub async fn pull_on_demand<S, W, WFut, H, HFut>(
    slots: usize,
    wait_open: W,
    source: &mut S,
    handle: H,
) -> Result<(), S::Error>
where
    S: PullSource,
    W: Fn() -> WFut,
    WFut: Future<Output = ()>,
    H: Fn(S::Message) -> HFut,
    HFut: Future<Output = ()> + Send + 'static,
{
    pull_on_demand_with_backoff(
        slots,
        PullBackoff::default_pull(),
        wait_open,
        source,
        handle,
    )
    .await
}

/// [`pull_on_demand`] with a caller-supplied [`PullBackoff`].
///
/// # Errors
///
/// Returns the fatal error reported by `source`.
pub async fn pull_on_demand_with_backoff<S, W, WFut, H, HFut>(
    slots: usize,
    mut backoff: PullBackoff,
    wait_open: W,
    source: &mut S,
    handle: H,
) -> Result<(), S::Error>
where
    S: PullSource,
    W: Fn() -> WFut,
    WFut: Future<Output = ()>,
    H: Fn(S::Message) -> HFut,
    HFut: Future<Output = ()> + Send + 'static,
{
    let slots = Arc::new(tokio::sync::Semaphore::new(slots.max(1)));
    let mut failing = None;
    while let Ok(permit) = Arc::clone(&slots).acquire_owned().await {
        wait_open().await;
        match source.pull_one().await {
            PullStep::Message(message) => {
                backoff.reset();
                failing = None;
                let work = handle(message);
                tokio::spawn(async move {
                    work.await;
                    drop(permit);
                });
            }
            PullStep::Empty => {
                backoff.reset();
                failing = None;
                drop(permit);
            }
            PullStep::Transient(error) => {
                drop(permit);
                let delay = backoff.next_delay();
                // A consumer the Gateway has not made yet fails every pull alike: warn once.
                let error = error.to_string();
                if failing.as_ref() == Some(&error) {
                    tracing::debug!(%error, ?delay, "JetStream pull still fails; retrying");
                } else {
                    tracing::warn!(%error, ?delay, "JetStream pull failed transiently; retrying");
                    failing = Some(error);
                }
                tokio::time::sleep(delay).await;
            }
            PullStep::Fatal(error) => return Err(error),
        }
    }
    Ok(())
}

/// Future returned by [`StreamOpener::open`].
pub type OpenFuture<S, E> = Pin<Box<dyn Future<Output = Result<S, E>> + Send + 'static>>;

/// Opens a JetStream pull stream and classifies its errors for [`ResilientPullStream`].
pub trait StreamOpener: Send + Unpin {
    type Message: Send;
    type Error: fmt::Display + Send;
    type Stream: futures::Stream<Item = Result<Self::Message, Self::Error>> + Send + Unpin;

    /// Opens a fresh underlying pull stream.
    fn open(&mut self) -> OpenFuture<Self::Stream, Self::Error>;

    /// Classifies an error from opening or reading the stream.
    fn classify(&self, error: &Self::Error) -> PullFailure;

    /// Whether an unexpected stream end (`None`) should trigger backoff and stream recreation.
    fn should_reopen(&self) -> bool {
        true
    }
}

/// An error opening or reading a JetStream [`PullConsumer`] stream.
#[derive(Debug)]
pub enum ConsumerStreamError {
    Open(consumer::StreamError),
    Messages(pull::MessagesError),
}

impl fmt::Display for ConsumerStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open(error) => fmt::Display::fmt(error, f),
            Self::Messages(error) => fmt::Display::fmt(error, f),
        }
    }
}

impl std::error::Error for ConsumerStreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Open(error) => Some(error),
            Self::Messages(error) => Some(error),
        }
    }
}

/// Adapts [`pull::Stream`] errors into [`ConsumerStreamError`].
pub struct ConsumerMessages(pull::Stream);

impl futures::Stream for ConsumerMessages {
    type Item = Result<Message, ConsumerStreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.0)
            .poll_next(cx)
            .map(|item| item.map(|res| res.map_err(ConsumerStreamError::Messages)))
    }
}

/// [`StreamOpener`] backed by a real JetStream [`PullConsumer`].
pub struct ConsumerStreamOpener {
    consumer: PullConsumer,
}

impl ConsumerStreamOpener {
    pub fn new(consumer: PullConsumer) -> Self {
        Self { consumer }
    }
}

impl StreamOpener for ConsumerStreamOpener {
    type Message = Message;
    type Error = ConsumerStreamError;
    type Stream = ConsumerMessages;

    fn open(&mut self) -> OpenFuture<Self::Stream, Self::Error> {
        let consumer = self.consumer.clone();
        Box::pin(async move {
            consumer
                .messages()
                .await
                .map(ConsumerMessages)
                .map_err(ConsumerStreamError::Open)
        })
    }

    fn classify(&self, error: &Self::Error) -> PullFailure {
        match error {
            ConsumerStreamError::Open(err) => classify_stream_error(err),
            ConsumerStreamError::Messages(err) => classify_messages_error(err),
        }
    }
}

enum ResilientState<S, E> {
    Idle,
    Backoff(Pin<Box<tokio::time::Sleep>>),
    Opening(OpenFuture<S, E>),
    Streaming(S),
    Done,
}

/// A JetStream pull stream that recovers from transient stream and open errors by logging,
/// backing off, and recreating the underlying stream. Fatal errors (such as a deleted consumer or
/// closed NATS client) are yielded as `Err` and end the stream.
pub struct ResilientPullStream<O: StreamOpener> {
    opener: O,
    backoff: PullBackoff,
    state: ResilientState<O::Stream, O::Error>,
}

/// A [`ResilientPullStream`] backed by a JetStream [`PullConsumer`].
pub type ConsumerPullStream = ResilientPullStream<ConsumerStreamOpener>;

impl<O: StreamOpener> ResilientPullStream<O> {
    /// Creates a resilient stream that opens its first underlying stream lazily on first poll.
    pub fn new(opener: O, backoff: PullBackoff) -> Self {
        Self {
            opener,
            backoff,
            state: ResilientState::Idle,
        }
    }

    /// Creates a resilient stream from an already-opened initial underlying stream.
    pub fn from_stream(opener: O, stream: O::Stream, backoff: PullBackoff) -> Self {
        Self {
            opener,
            backoff,
            state: ResilientState::Streaming(stream),
        }
    }
}

impl ConsumerPullStream {
    /// Opens the initial pull stream eagerly so startup fails fast if the consumer cannot be read,
    /// then recreates the stream with bounded backoff on later transient errors.
    ///
    /// # Errors
    ///
    /// Returns the initial stream open error.
    pub async fn open_consumer(consumer: PullConsumer) -> Result<Self, ConsumerStreamError> {
        let mut opener = ConsumerStreamOpener::new(consumer);
        let stream = opener.open().await?;
        Ok(Self::from_stream(
            opener,
            stream,
            PullBackoff::default_pull(),
        ))
    }

    /// Creates a resilient pull stream that opens on first poll, retrying transient open errors
    /// with bounded backoff.
    pub fn from_consumer(consumer: PullConsumer) -> Self {
        Self::new(
            ConsumerStreamOpener::new(consumer),
            PullBackoff::default_pull(),
        )
    }
}

impl<O: StreamOpener> futures::Stream for ResilientPullStream<O> {
    type Item = Result<O::Message, O::Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            match &mut this.state {
                ResilientState::Done => return Poll::Ready(None),
                ResilientState::Idle => {
                    this.state = ResilientState::Opening(this.opener.open());
                }
                ResilientState::Backoff(sleep) => {
                    if sleep.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                    this.state = ResilientState::Opening(this.opener.open());
                }
                ResilientState::Opening(opening) => match opening.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(stream)) => {
                        this.state = ResilientState::Streaming(stream);
                    }
                    Poll::Ready(Err(error)) => {
                        if this.opener.classify(&error) == PullFailure::Transient {
                            let delay = this.backoff.next_delay();
                            tracing::warn!(
                                %error,
                                ?delay,
                                "JetStream pull stream open failed transiently; retrying"
                            );
                            this.state =
                                ResilientState::Backoff(Box::pin(tokio::time::sleep(delay)));
                        } else {
                            this.state = ResilientState::Done;
                            return Poll::Ready(Some(Err(error)));
                        }
                    }
                },
                ResilientState::Streaming(stream) => match Pin::new(stream).poll_next(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(Ok(message))) => {
                        this.backoff.reset();
                        return Poll::Ready(Some(Ok(message)));
                    }
                    Poll::Ready(Some(Err(error))) => {
                        if this.opener.classify(&error) == PullFailure::Transient {
                            let delay = this.backoff.next_delay();
                            tracing::warn!(
                                %error,
                                ?delay,
                                "JetStream pull stream failed transiently; recreating"
                            );
                            this.state =
                                ResilientState::Backoff(Box::pin(tokio::time::sleep(delay)));
                        } else {
                            this.state = ResilientState::Done;
                            return Poll::Ready(Some(Err(error)));
                        }
                    }
                    Poll::Ready(None) => {
                        if this.opener.should_reopen() {
                            let delay = this.backoff.next_delay();
                            tracing::warn!(
                                ?delay,
                                "JetStream pull stream ended unexpectedly; recreating"
                            );
                            this.state =
                                ResilientState::Backoff(Box::pin(tokio::time::sleep(delay)));
                        } else {
                            this.state = ResilientState::Done;
                            return Poll::Ready(None);
                        }
                    }
                },
            }
        }
    }
}

/// A recording stand-in for a delivery, for tests of code that acknowledges messages.
#[doc(hidden)]
pub mod testing {
    use std::sync::{Arc, Mutex};

    use async_nats::jetstream::AckKind;

    use super::Acknowledge;

    /// One acknowledgement a [`Recorder`] saw.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Sent {
        Ack,
        DoubleAck,
        Nak(Option<std::time::Duration>),
        Progress,
        Next,
        Term,
    }

    /// Records every acknowledgement sent for it.
    #[derive(Debug, Clone, Default)]
    pub struct Recorder(pub Arc<Mutex<Vec<Sent>>>);

    impl Recorder {
        /// The acknowledgements so far, in order.
        pub fn sent(&self) -> Vec<Sent> {
            self.0.lock().expect("recorded acknowledgements").clone()
        }

        fn push(&self, sent: Sent) {
            self.0.lock().expect("recorded acknowledgements").push(sent);
        }
    }

    impl Acknowledge for Recorder {
        async fn acknowledge(&self, kind: AckKind) -> Result<(), async_nats::Error> {
            self.push(match kind {
                AckKind::Ack => Sent::Ack,
                AckKind::Nak(delay) => Sent::Nak(delay),
                AckKind::Progress => Sent::Progress,
                AckKind::Next => Sent::Next,
                AckKind::Term => Sent::Term,
            });
            Ok(())
        }

        async fn acknowledge_confirmed(&self) -> Result<(), async_nats::Error> {
            self.push(Sent::DoubleAck);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{Recorder, Sent};
    use super::*;

    #[test]
    fn progress_beats_three_times_per_acknowledgement_wait_within_bounds() {
        assert_eq!(
            progress_every(Duration::from_secs(3)),
            Duration::from_secs(1)
        );
        assert_eq!(progress_every(Duration::from_secs(120)), PROGRESS_MAX);
        assert_eq!(progress_every(Duration::from_millis(30)), PROGRESS_MIN);
    }

    /// Work that takes ten acknowledgement waits keeps its delivery alive with progress acknowledgements, and none is
    /// sent once it ended.
    #[tokio::test(start_paused = true)]
    async fn slow_work_sends_progress_acknowledgements_until_it_ends() {
        let message = Recorder::default();
        let ack_wait = Duration::from_secs(3);
        let output = with_progress_ack(&message, ack_wait, async {
            tokio::time::sleep(ack_wait * 10).await;
            "done"
        })
        .await;
        assert_eq!(output, "done");
        let sent = message.sent();
        // One beat per second for thirty seconds; the beat due as the work ends may lose the race.
        assert!((29..=30).contains(&sent.len()), "{sent:?}");
        assert!(sent.iter().all(|sent| *sent == Sent::Progress));

        tokio::time::sleep(ack_wait * 3).await;
        assert_eq!(message.sent().len(), sent.len());
    }

    #[tokio::test(start_paused = true)]
    async fn quick_work_sends_no_progress_acknowledgement() {
        let message = Recorder::default();
        with_progress_ack(&message, Duration::from_secs(30), async {}).await;
        assert!(message.sent().is_empty());
    }

    #[tokio::test]
    async fn each_verdict_sends_its_acknowledgement() {
        let message = Recorder::default();
        for verdict in [
            Verdict::Ack,
            Verdict::DoubleAck,
            Verdict::Nak(Duration::from_secs(5)),
            Verdict::Term,
        ] {
            settle(&message, verdict).await.unwrap();
        }
        assert_eq!(
            message.sent(),
            [
                Sent::Ack,
                Sent::DoubleAck,
                Sent::Nak(Some(Duration::from_secs(5))),
                Sent::Term
            ]
        );
    }

    #[test]
    fn pull_backoff_doubles_caps_and_resets() {
        let mut backoff = PullBackoff::new(Duration::from_millis(100), Duration::from_millis(350));
        assert_eq!(backoff.next_delay(), Duration::from_millis(100));
        assert_eq!(backoff.next_delay(), Duration::from_millis(200));
        assert_eq!(backoff.next_delay(), Duration::from_millis(350));
        assert_eq!(backoff.next_delay(), Duration::from_millis(350));
        backoff.reset();
        assert_eq!(backoff.next_delay(), Duration::from_millis(100));
    }

    #[test]
    fn classifies_transient_and_fatal_pull_errors() {
        for kind in [
            pull::MessagesErrorKind::MissingHeartbeat,
            pull::MessagesErrorKind::NoResponders,
            pull::MessagesErrorKind::Pull,
        ] {
            assert_eq!(
                classify_messages_error(&pull::MessagesError::new(kind)),
                PullFailure::Transient,
                "{kind:?}"
            );
        }
        for kind in [
            pull::MessagesErrorKind::ConsumerDeleted,
            pull::MessagesErrorKind::PushBasedConsumer,
            pull::MessagesErrorKind::RequestLimitExceeded,
        ] {
            assert_eq!(
                classify_messages_error(&pull::MessagesError::new(kind)),
                PullFailure::Fatal,
                "{kind:?}"
            );
        }
        assert_eq!(
            classify_stream_error(&consumer::StreamError::new(
                consumer::StreamErrorKind::TimedOut
            )),
            PullFailure::Transient
        );
        for transient in [
            "error while processing messages from the stream: 503, None",
            "error while processing messages from the stream: 409, Some(\"Leadership Change\")",
            "error while processing messages from the stream: 409, Some(\"Server Shutdown\")",
            "error while processing messages from the stream: 409, Some(\"Consumer is paused\")",
            "missed idle heartbeat",
            "request timed out",
        ] {
            assert_eq!(
                classify_status_text(transient),
                PullFailure::Transient,
                "{transient}"
            );
        }
        for fatal in [
            "error while processing messages from the stream: 409, Some(\"Consumer Deleted\")",
            "error while processing messages from the stream: 409, Some(\"Consumer is push based\")",
            "error while processing messages from the stream: 409, Some(\"Exceeded MaxRequestBatch of 10\")",
            "NATS connection closed",
            "invalid subject",
        ] {
            assert_eq!(classify_status_text(fatal), PullFailure::Fatal, "{fatal}");
        }
    }

    fn frame(status: Option<StatusCode>, description: Option<&str>) -> async_nats::Message {
        async_nats::Message {
            subject: "_INBOX.test".into(),
            reply: None,
            payload: Bytes::from_static(b"order"),
            headers: None,
            status,
            description: description.map(str::to_owned),
            length: 0,
        }
    }

    /// A pull's heartbeats are skipped, `404` and `408` say nothing waits, and another status ends the pull as
    /// [`classify_status_text`] says: a missing consumer's `503` is tried again, a deleted one's `409` is not.
    #[tokio::test]
    async fn a_pull_reads_each_status_frame() {
        let answer = async |status, description| {
            let heartbeat = frame(Some(StatusCode::IDLE_HEARTBEAT), Some("Idle Heartbeat"));
            let mut frames = futures::stream::iter([heartbeat, frame(status, description)]);
            pull_answer(&mut frames).await
        };
        assert!(matches!(
            answer(None, None).await,
            PullStep::Message(message) if message.payload.as_ref() == b"order"
        ));
        for empty in [StatusCode::NOT_FOUND, StatusCode::TIMEOUT] {
            assert!(matches!(answer(Some(empty), None).await, PullStep::Empty));
        }
        let ended = StatusCode::REQUEST_TERMINATED;
        for (status, description) in [
            (StatusCode::NO_RESPONDERS, None),
            (ended, Some("Leadership Change")),
            (ended, Some("Server Shutdown")),
        ] {
            assert!(matches!(
                answer(Some(status), description).await,
                PullStep::Transient(_)
            ));
        }
        for description in ["Consumer Deleted", "Consumer is push based"] {
            assert!(matches!(
                answer(Some(ended), Some(description)).await,
                PullStep::Fatal(_)
            ));
        }
        assert!(matches!(
            pull_answer(&mut futures::stream::empty()).await,
            PullStep::Transient(_)
        ));
    }

    /// A `nats-server -js` for one test, stopped when dropped.
    struct Nats {
        server: std::process::Child,
        dir: std::path::PathBuf,
        url: String,
    }

    impl Nats {
        async fn start(config: &str) -> Self {
            let binary = std::env::var("ORBIT_TEST_NATS_SERVER")
                .expect("set ORBIT_TEST_NATS_SERVER to the test binary");
            let dir = std::env::temp_dir().join(format!("orbit-pull-{}", uuid::Uuid::new_v4()));
            let ports = dir.join("ports");
            std::fs::create_dir_all(&ports).unwrap();
            std::fs::write(dir.join("nats.conf"), config).unwrap();
            let server = std::process::Command::new(binary)
                .arg("-c")
                .arg(dir.join("nats.conf"))
                .args(["-js", "-a", "127.0.0.1", "-p", "-1", "-sd"])
                .arg(dir.join("js"))
                .arg("--ports_file_dir")
                .arg(&ports)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let mut nats = Self {
                server,
                dir,
                url: String::new(),
            };
            for _ in 0..100 {
                let found = std::fs::read_dir(&ports)
                    .unwrap()
                    .flatten()
                    .find_map(|entry| {
                        let ports: serde_json::Value =
                            serde_json::from_slice(&std::fs::read(entry.path()).ok()?).ok()?;
                        ports["nats"][0].as_str().map(str::to_owned)
                    });
                if let Some(url) = found {
                    nats.url = url;
                    return nats;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("nats-server wrote no ports file");
        }
    }

    impl Drop for Nats {
        fn drop(&mut self) {
            let _ = self.server.kill();
            let _ = self.server.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A user that may not ask for consumer or stream information pulls, acknowledges and pulls again after a
    /// reconnect, without one refused request. Before its consumer exists, a pull fails as one to try again.
    #[tokio::test]
    #[ignore = "requires ORBIT_TEST_NATS_SERVER"]
    async fn live_nats_a_direct_pull_needs_no_consumer_or_stream_info() {
        let nats = Nats::start(
            r#"authorization { users: [
                { user: hub, password: hub }
                { user: agent, password: agent, permissions: { publish: {
                    allow: ">", deny: ["$JS.API.CONSUMER.INFO.>", "$JS.API.STREAM.INFO.>"] } } }
            ] }"#,
        )
        .await;
        let hub = async_nats::ConnectOptions::with_user_and_password("hub".into(), "hub".into())
            .connect(&nats.url)
            .await
            .unwrap();
        let hub = async_nats::jetstream::new(hub);
        let (events, mut seen) = tokio::sync::mpsc::unbounded_channel();
        let agent =
            async_nats::ConnectOptions::with_user_and_password("agent".into(), "agent".into())
                .event_callback(move |event| {
                    let _ = events.send(event);
                    async {}
                })
                .connect(&nats.url)
                .await
                .unwrap();
        let js = async_nats::jetstream::new(agent.clone());
        let mut source =
            DirectPull::with_expires(js.clone(), "ORDERS", "node-a", Duration::from_millis(300));

        assert!(
            matches!(source.pull_one().await, PullStep::Transient(error) if error.contains("503"))
        );

        let mut consumer = hub
            .create_stream(async_nats::jetstream::stream::Config {
                name: "ORDERS".into(),
                subjects: vec!["orders.a".into()],
                ..Default::default()
            })
            .await
            .unwrap()
            .create_consumer(pull::Config {
                durable_name: Some("node-a".into()),
                ack_policy: consumer::AckPolicy::Explicit,
                ack_wait: ACK_WAIT,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(matches!(source.pull_one().await, PullStep::Empty));

        for (body, verdict) in [("first", Verdict::DoubleAck), ("second", Verdict::Ack)] {
            let stored = hub.publish("orders.a", body.into()).await.unwrap();
            stored.await.unwrap();
            let PullStep::Message(message) = source.pull_one().await else {
                panic!("{body} is not delivered");
            };
            assert_eq!(message.payload.as_ref(), body.as_bytes());
            assert_eq!(message.info().unwrap().delivered, 1);
            settle(&message, verdict).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while consumer.info().await.unwrap().num_ack_pending != 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the acknowledgement arrives");
            if body == "first" {
                while seen.try_recv().is_ok() {}
                agent.force_reconnect().await.unwrap();
                let connected = async {
                    while !matches!(seen.recv().await, Some(async_nats::Event::Connected)) {}
                };
                tokio::time::timeout(Duration::from_secs(5), connected)
                    .await
                    .expect("the agent reconnects");
            }
        }
        agent.flush().await.unwrap();
        while let Ok(event) = seen.try_recv() {
            assert!(
                !matches!(event, async_nats::Event::ServerError(_)),
                "{event}"
            );
        }

        // The same user is refused the request the pull does without.
        agent
            .publish("$JS.API.CONSUMER.INFO.ORDERS.node-a", Bytes::new())
            .await
            .unwrap();
        let refused = tokio::time::timeout(Duration::from_secs(5), seen.recv()).await;
        assert!(matches!(
            refused,
            Ok(Some(async_nats::Event::ServerError(_)))
        ));
    }

    struct ScriptedPull {
        steps: std::collections::VecDeque<PullStep<&'static str, &'static str>>,
        polls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl PullSource for ScriptedPull {
        type Message = &'static str;
        type Error = &'static str;

        async fn pull_one(&mut self) -> PullStep<Self::Message, Self::Error> {
            self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.steps.pop_front().unwrap_or(PullStep::Fatal("done"))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn on_demand_pull_recovers_from_transient_errors_with_bounded_backoff() {
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut source = ScriptedPull {
            steps: std::collections::VecDeque::from([
                PullStep::Transient("no responders"),
                PullStep::Transient("missed idle heartbeat"),
                PullStep::Transient("server shutdown"),
                PullStep::Message("order-1"),
                PullStep::Empty,
                PullStep::Transient("reconnect timeout"),
                PullStep::Message("order-2"),
                PullStep::Fatal("consumer deleted"),
            ]),
            polls: Arc::clone(&polls),
        };
        let seen = Arc::new(std::sync::Mutex::new(Vec::<&'static str>::new()));
        let handled = Arc::clone(&seen);
        let started = tokio::time::Instant::now();
        let err = pull_on_demand_with_backoff(
            2,
            PullBackoff::new(Duration::from_millis(100), Duration::from_millis(250)),
            || async {},
            &mut source,
            move |msg| {
                let handled = Arc::clone(&handled);
                async move {
                    handled.lock().unwrap().push(msg);
                }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err, "consumer deleted");
        // Backoffs: 100ms + 200ms + 250ms (capped), reset after order-1/empty, then 100ms = 650ms.
        assert_eq!(started.elapsed(), Duration::from_millis(650));
        tokio::task::yield_now().await;
        let mut got = seen.lock().unwrap().clone();
        got.sort_unstable();
        assert_eq!(got, ["order-1", "order-2"]);
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 8);
    }

    #[tokio::test]
    async fn on_demand_pull_does_not_fetch_while_gate_is_closed_or_slots_are_full() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let open = Arc::new(AtomicBool::new(false));
        let opened = Arc::new(tokio::sync::Notify::new());
        let polls = Arc::new(AtomicUsize::new(0));
        let release_first = Arc::new(tokio::sync::Notify::new());
        let first_started = Arc::new(tokio::sync::Notify::new());
        let second_started = Arc::new(tokio::sync::Notify::new());

        let mut source = ScriptedPull {
            steps: std::collections::VecDeque::from([
                PullStep::Message("first"),
                PullStep::Message("second"),
                PullStep::Fatal("done"),
            ]),
            polls: Arc::clone(&polls),
        };

        let gate_open = Arc::clone(&open);
        let gate_notify = Arc::clone(&opened);
        let release = Arc::clone(&release_first);
        let first_notify = Arc::clone(&first_started);
        let second_notify = Arc::clone(&second_started);
        let pulling = tokio::spawn(async move {
            pull_on_demand_with_backoff(
                1,
                PullBackoff::new(Duration::from_millis(10), Duration::from_millis(20)),
                || {
                    let gate_open = Arc::clone(&gate_open);
                    let gate_notify = Arc::clone(&gate_notify);
                    async move {
                        loop {
                            let notified = gate_notify.notified();
                            tokio::pin!(notified);
                            notified.as_mut().enable();
                            if gate_open.load(Ordering::SeqCst) {
                                return;
                            }
                            notified.await;
                        }
                    }
                },
                &mut source,
                move |msg| {
                    let release = Arc::clone(&release);
                    let first_notify = Arc::clone(&first_notify);
                    let second_notify = Arc::clone(&second_notify);
                    async move {
                        if msg == "first" {
                            first_notify.notify_one();
                            release.notified().await;
                        } else {
                            second_notify.notify_one();
                        }
                    }
                },
            )
            .await
        });

        // Closed gate: zero pulls are issued.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(polls.load(Ordering::SeqCst), 0);

        // Open gate: exactly one pull runs because slots == 1.
        open.store(true, Ordering::SeqCst);
        opened.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), first_started.notified())
            .await
            .expect("first message starts once gate opens");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            polls.load(Ordering::SeqCst),
            1,
            "must not prefetch while the only slot is occupied"
        );

        // Close the gate before releasing the slot: releasing the slot must still not pull.
        open.store(false, Ordering::SeqCst);
        release_first.notify_one();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            polls.load(Ordering::SeqCst),
            1,
            "must not pull after slot frees while draining"
        );

        // Re-open the gate: second message is fetched and loop finishes on fatal sentinel.
        open.store(true, Ordering::SeqCst);
        opened.notify_waiters();
        tokio::time::timeout(Duration::from_secs(2), second_started.notified())
            .await
            .expect("second message runs once gate reopens");
        assert_eq!(pulling.await.unwrap(), Err("done"));
        assert_eq!(polls.load(Ordering::SeqCst), 3);
    }

    type FakeStream = futures::stream::Iter<std::vec::IntoIter<Result<&'static str, &'static str>>>;

    struct FakeStreamOpener {
        opens: std::collections::VecDeque<Result<FakeStream, &'static str>>,
        reopen_on_eof: bool,
        open_count: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl StreamOpener for FakeStreamOpener {
        type Message = &'static str;
        type Error = &'static str;
        type Stream = FakeStream;

        fn open(&mut self) -> OpenFuture<Self::Stream, Self::Error> {
            self.open_count
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let next = self.opens.pop_front().unwrap_or(Err("consumer deleted"));
            Box::pin(async move { next })
        }

        fn classify(&self, error: &Self::Error) -> PullFailure {
            classify_status_text(error)
        }

        fn should_reopen(&self) -> bool {
            self.reopen_on_eof
        }
    }

    #[tokio::test(start_paused = true)]
    async fn resilient_pull_stream_recreates_after_transient_errors_and_stops_on_fatal() {
        let open_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opener = FakeStreamOpener {
            opens: std::collections::VecDeque::from([
                Err("request timed out"),
                Ok(futures::stream::iter(vec![
                    Ok("m1"),
                    Err("missed idle heartbeat"),
                ])),
                Ok(futures::stream::iter(vec![Ok("m2")])),
                Ok(futures::stream::iter(vec![
                    Ok("m3"),
                    Err("consumer deleted"),
                ])),
            ]),
            reopen_on_eof: true,
            open_count: Arc::clone(&open_count),
        };
        let mut stream = ResilientPullStream::new(
            opener,
            PullBackoff::new(Duration::from_millis(100), Duration::from_millis(500)),
        );
        let started = tokio::time::Instant::now();
        assert_eq!(stream.next().await, Some(Ok("m1")));
        // First open failed once transiently -> 100ms backoff before second open succeeded.
        assert_eq!(started.elapsed(), Duration::from_millis(100));

        assert_eq!(stream.next().await, Some(Ok("m2")));
        // Backoff reset on m1, then transient heartbeat error -> 100ms backoff -> third open.
        assert_eq!(started.elapsed(), Duration::from_millis(200));

        assert_eq!(stream.next().await, Some(Ok("m3")));
        // Backoff reset on m2, then unexpected EOF with reopen_on_eof=true -> 100ms -> fourth open.
        assert_eq!(started.elapsed(), Duration::from_millis(300));

        assert_eq!(stream.next().await, Some(Err("consumer deleted")));
        assert_eq!(stream.next().await, None);
        assert_eq!(open_count.load(std::sync::atomic::Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn resilient_pull_stream_ends_cleanly_when_reopen_is_disabled() {
        let open_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opener = FakeStreamOpener {
            opens: std::collections::VecDeque::from([Ok(futures::stream::iter(vec![Ok("only")]))]),
            reopen_on_eof: false,
            open_count: Arc::clone(&open_count),
        };
        let mut stream = ResilientPullStream::new(opener, PullBackoff::default_pull());
        assert_eq!(stream.next().await, Some(Ok("only")));
        assert_eq!(stream.next().await, None);
        assert_eq!(open_count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
