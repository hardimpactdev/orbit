//! The lifecycle of one JetStream pull delivery, shared by the Gateway and the agents.
//!
//! A consumer redelivers a message whose acknowledgement wait passes without an answer. Work that can outlast the wait
//! runs inside [`with_progress_ack`], which tells JetStream the work goes on. When the work ends, [`settle`] answers
//! the delivery with one [`Verdict`].

use std::future::Future;
use std::time::Duration;

use async_nats::HeaderMap;
use async_nats::jetstream::{AckKind, Message};

/// The longest gap between two progress acknowledgements.
pub const PROGRESS_MAX: Duration = Duration::from_secs(10);
/// The shortest gap between two progress acknowledgements.
const PROGRESS_MIN: Duration = Duration::from_millis(100);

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
}
