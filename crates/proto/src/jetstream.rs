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

use async_nats::HeaderMap;
use async_nats::jetstream::consumer::{self, PullConsumer, pull};
use async_nats::jetstream::{AckKind, Message};
use futures::StreamExt as _;

/// The longest gap between two progress acknowledgements.
pub const PROGRESS_MAX: Duration = Duration::from_secs(10);
/// The shortest gap between two progress acknowledgements.
const PROGRESS_MIN: Duration = Duration::from_millis(100);
/// How long one on-demand pull request waits on JetStream before returning empty so the caller can
/// re-check its concurrency slots and open gate.
pub const PULL_EXPIRES: Duration = Duration::from_secs(5);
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

/// The headers of a receipt for `order`. Only the first answer to an order (`fresh`) carries the order id as its
/// `Nats-Msg-Id`. A later answer, from a journal or to a resent order, has none: JetStream would otherwise drop it as a
/// duplicate inside the stream's duplicate window, and the Gateway would wait for a receipt it never gets.
pub fn receipt_headers(order: &str, fresh: bool) -> Option<HeaderMap> {
    fresh.then(|| {
        let mut headers = HeaderMap::new();
        headers.insert("Nats-Msg-Id", order);
        headers
    })
}

/// Publishes `body` on `subject` with `headers`, and answers whether JetStream stored it.
pub async fn publish_stored(
    js: &async_nats::jetstream::Context,
    subject: String,
    headers: Option<HeaderMap>,
    body: Vec<u8>,
) -> bool {
    let published = match headers {
        Some(headers) => js.publish_with_headers(subject, headers, body.into()).await,
        None => js.publish(subject, body.into()).await,
    };
    match published {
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

/// Classifies an error returned when starting an on-demand pull batch.
pub fn classify_batch_error(error: &pull::BatchError) -> PullFailure {
    use pull::BatchErrorKind;

    match error.kind() {
        BatchErrorKind::Flush => PullFailure::Transient,
        BatchErrorKind::Pull => classify_status_text(&error.to_string()),
        BatchErrorKind::Subscribe | BatchErrorKind::Serialize | BatchErrorKind::PinnedClient => {
            PullFailure::Fatal
        }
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

/// On-demand single-message puller over a JetStream [`PullConsumer`].
///
/// Uses `consumer.batch().max_messages(1).expires(...)` (`no_wait: false`) rather than
/// `consumer.stream()` so `async-nats` never spawns a background task that prefetches messages
/// while all slots are busy or the consumer gate is closed (e.g. during agent self-update drain),
/// and rather than `consumer.fetch()` (which sets `no_wait: true` and immediately returns 404 on an
/// empty stream).
pub struct ConsumerPull {
    consumer: PullConsumer,
    expires: Duration,
}

impl ConsumerPull {
    /// Creates an on-demand puller using [`PULL_EXPIRES`] (clamped to the consumer's `max_expires`
    /// when configured).
    pub fn new(consumer: PullConsumer) -> Self {
        Self::with_expires(consumer, PULL_EXPIRES)
    }

    /// Creates an on-demand puller waiting at most `expires` per request.
    pub fn with_expires(consumer: PullConsumer, expires: Duration) -> Self {
        let max_expires = consumer.cached_info().config.max_expires;
        let expires = if !max_expires.is_zero() && max_expires < expires {
            max_expires
        } else {
            expires
        };
        Self { consumer, expires }
    }
}

impl PullSource for ConsumerPull {
    type Message = Message;
    type Error = String;

    async fn pull_one(&mut self) -> PullStep<Self::Message, Self::Error> {
        let mut batch = match self
            .consumer
            .batch()
            .max_messages(1)
            .expires(self.expires)
            .messages()
            .await
        {
            Ok(batch) => batch,
            Err(error) => {
                let message = error.to_string();
                return match classify_batch_error(&error) {
                    PullFailure::Transient => PullStep::Transient(message),
                    PullFailure::Fatal => PullStep::Fatal(message),
                };
            }
        };
        match batch.next().await {
            Some(Ok(message)) => PullStep::Message(message),
            Some(Err(error)) => {
                let message = error.to_string();
                match classify_status_text(&message) {
                    PullFailure::Transient => PullStep::Transient(message),
                    PullFailure::Fatal => PullStep::Fatal(message),
                }
            }
            None => PullStep::Empty,
        }
    }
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
    while let Ok(permit) = Arc::clone(&slots).acquire_owned().await {
        wait_open().await;
        match source.pull_one().await {
            PullStep::Message(message) => {
                backoff.reset();
                let work = handle(message);
                tokio::spawn(async move {
                    work.await;
                    drop(permit);
                });
            }
            PullStep::Empty => {
                backoff.reset();
                drop(permit);
            }
            PullStep::Transient(error) => {
                drop(permit);
                let delay = backoff.next_delay();
                tracing::warn!(%error, ?delay, "JetStream pull failed transiently; retrying");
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
    fn only_a_fresh_receipt_carries_the_order_id_as_its_message_id() {
        let fresh = receipt_headers("op-1.ping.0", true).unwrap();
        assert_eq!(
            fresh.get("Nats-Msg-Id").map(|value| value.as_str()),
            Some("op-1.ping.0")
        );
        assert!(receipt_headers("op-1.ping.0", false).is_none());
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
        assert_eq!(
            classify_batch_error(&pull::BatchError::new(pull::BatchErrorKind::Flush)),
            PullFailure::Transient
        );
        assert_eq!(
            classify_batch_error(&pull::BatchError::new(pull::BatchErrorKind::Subscribe)),
            PullFailure::Fatal
        );
        assert_eq!(
            classify_batch_error(&pull::BatchError::new(pull::BatchErrorKind::Serialize)),
            PullFailure::Fatal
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
