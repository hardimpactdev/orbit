//! The orders the Hub gives a node on the message bus, signed ([`orbit_bus_proto::order`]), beside the sealed ones on NATS
//! ([`crate::bus`]) while the fleet moves. Which of the two an order takes is saved before it is sent
//! ([`crate::db::order_transports`]), and nothing here ever turns to NATS.
//!
//! An order ([`send`]) is one call that stays open until its action ended. The Hub calls again with the same order until it has
//! the answer or the order's time is over: after a lost connection, a restart of the node's agent or its own. The node's
//! journal answers what ran already, and an order that still runs is joined, so nothing runs twice.
//!
//! Orders can hold passwords. Nothing here logs one, or puts one into an error. An error does not repeat what a node said
//! either, only its code.

use std::time::Duration;

use axum::body::Bytes;
use chrono::{DateTime, Utc};
use orbit_bus_client::Error;
use orbit_bus_proto::stream::LONGEST_CALL;
use orbit_bus_proto::{code, fleet, order};
use orbit_proto::{ActionError, ActionResult, rpc};
use serde_json::Value;
use tokio::sync::Mutex;
use tokio::time::Instant;
use zeroize::{Zeroize as _, Zeroizing};

use crate::bus::jittered_backoff;
use crate::bus_link::Link;
use crate::db;
use crate::operations::{JobError, db_err};

/// The first and the longest pause before the bus is asked again.
const RETRY: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(5);
/// How long the Hub asks once what became of an order.
const OUTCOME_WAIT: Duration = Duration::from_secs(30);
/// The Hub is not connected to the bus.
const AWAY: &str = "bus.unavailable";

/// An order for one node, signed. Its parameters are in it in the clear, so it goes nowhere but into a call on the bus.
pub struct Signed {
    pub id: String,
    pub kind: String,
    /// Wiped when they are dropped.
    bytes: Bytes,
}

impl std::fmt::Debug for Signed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signed")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("bytes", &self.bytes.len())
            .finish()
    }
}

/// Signs the order `id` for `node`.
///
/// # Errors
/// `order.invalid` for an id no node takes, `order.too_large`, or the signing key cannot be read.
pub async fn sign(
    node: &str,
    id: String,
    kind: &str,
    params: &Value,
    expires_at: DateTime<Utc>,
) -> Result<Signed, JobError> {
    if !orbit_proto::is_order_id(&id) {
        return Err(JobError::coded(
            "order.invalid",
            "the order's id is malformed",
        ));
    }
    let key = db::hub_key::signing_key().await.map_err(db_err)?;
    let params = serde_json::to_vec(params)
        .map_err(|_| JobError::coded("order.invalid", "the parameters are no JSON"))?;
    let mut order = order::Order {
        order_id: id,
        kind: kind.to_owned(),
        node: node.to_owned(),
        expires_at: expires_at.timestamp(),
        params,
    };
    let signed = order.sign(&key).map(Zeroizing::new);
    order.params.zeroize();
    let signed = signed.map_err(|_| {
        JobError::coded(
            "order.too_large",
            format_args!("the {kind} order does not fit one message of the bus"),
        )
    })?;
    Ok(Signed {
        id: order.order_id,
        kind: order.kind,
        bytes: Bytes::from_owner(signed),
    })
}

/// Refuses an order that may take longer than a call can stay open: the bus would cancel its work.
///
/// # Errors
/// `operation.too_long`.
pub fn fits_a_call(timeout: Duration) -> Result<(), JobError> {
    if timeout < LONGEST_CALL {
        return Ok(());
    }
    Err(JobError::coded(
        "operation.too_long",
        format_args!(
            "the order may take {}s, longer than a call on the message bus",
            timeout.as_secs()
        ),
    ))
}

/// What went wrong, without anything the other end said.
fn reason(error: &Error) -> &str {
    match error {
        Error::Refused(refusal) => &refusal.code,
        Error::Lost(_) => AWAY,
        Error::Frame(_) => "bus.protocol",
    }
}

/// Whether the answer may still come: the node, the bus or the connection is away, or the node could not write its journal.
/// Everything else is an answer.
fn comes_back(error: &Error) -> bool {
    match error {
        Error::Lost(_) => true,
        Error::Frame(_) => false,
        Error::Refused(refusal) => matches!(
            refusal.code.as_str(),
            code::NO_SERVICE
                | code::SERVICE_LOST
                | code::SHUTDOWN
                | code::REPLACED
                | code::HUB_SUPERSEDED
                | code::QUOTA
                | orbit_proto::ORDER_UNAVAILABLE
        ),
    }
}

fn unanswered(node: &str, wait: Duration, why: &str) -> ActionError {
    ActionError::coded(
        "operation.timed_out",
        format_args!(
            "node {node} did not answer on the message bus within {}s ({why})",
            wait.as_secs()
        ),
    )
}

/// A pause that doubles each time.
struct Pause(Duration);

impl Pause {
    const fn new() -> Self {
        Self(RETRY)
    }

    async fn wait(&mut self, left: Duration) {
        tokio::time::sleep(jittered_backoff(self.0).min(left)).await;
        self.0 = (self.0 * 2).min(RETRY_MAX);
    }
}

/// Sends `order` to `node` and waits up to `wait` for its result. While somebody else holds `resend`, the order is not sent
/// again: a cancellation that has no answer yet must not start what it is to stop.
///
/// # Errors
/// `operation.timed_out` when no answer came, also because the bus or the node was away the whole time, or the code with which
/// the node refused the order.
pub async fn send(
    link: &Link,
    node: &str,
    order: &Signed,
    wait: Duration,
    resend: &Mutex<()>,
) -> Result<ActionResult, ActionError> {
    let subject = fleet::to_node(node, fleet::ORDER);
    let deadline = Instant::now() + wait;
    let mut pause = Pause::new();
    let mut why = AWAY.to_owned();
    loop {
        drop(tokio::time::timeout_at(deadline, resend.lock()).await);
        let started = Instant::now();
        let left = deadline.saturating_duration_since(started);
        if left.is_zero() {
            return Err(unanswered(node, wait, &why));
        }
        match link.call(&subject, order.bytes.clone(), left).await {
            Ok(answer) => {
                return serde_json::from_slice(&answer).map_err(|_| {
                    ActionError::coded(
                        "order.answer_invalid",
                        format_args!("node {node} answered order {} with no result", order.id),
                    )
                });
            }
            Err(error) if comes_back(&error) => {
                reason(&error).clone_into(&mut why);
                tracing::debug!(%why, %node, order = %order.id, "the order has no answer yet; calling again");
                // A call that was open for a while was no failure to reach the node.
                if started.elapsed() > RETRY_MAX {
                    pause = Pause::new();
                }
                pause.wait(left).await;
            }
            Err(error) if error.code() == Some(code::TIMEOUT) => {
                return Err(unanswered(node, wait, code::TIMEOUT));
            }
            Err(error) => {
                let why = reason(&error);
                return Err(ActionError::coded(
                    why,
                    format_args!("node {node} did not take order {} ({why})", order.id),
                ));
            }
        }
    }
}

/// Asks `node` one call about its orders, each time for up to `wait`, and again for `retry` while nobody answers. So only for
/// a call that may arrive twice.
///
/// # Errors
/// The node's own error, or why nobody answered.
pub async fn call<C: rpc::Call>(
    link: &Link,
    node: &str,
    call: &C,
    wait: Duration,
    retry: Duration,
) -> Result<C::Reply, String> {
    let malformed = |what: &str| format!("the {what} {} is malformed", C::KIND);
    let payload = rpc::Request::new(call).and_then(|request| request.encode());
    let payload = Bytes::from_owner(payload.map_err(|_| malformed("call"))?);
    let subject = fleet::to_node(node, fleet::RPC);
    let give_up = Instant::now() + retry;
    let mut pause = Pause::new();
    loop {
        let error = match link.call(&subject, payload.clone(), wait).await {
            Ok(answer) => {
                return serde_json::from_slice::<rpc::Answer<C::Reply>>(&answer)
                    .map_err(|_| malformed("answer to"))?
                    .into_result();
            }
            Err(error) => error,
        };
        let left = give_up.saturating_duration_since(Instant::now());
        let again = comes_back(&error) || error.code() == Some(code::TIMEOUT);
        if !again || left.is_zero() {
            return Err(format!(
                "node {node} did not answer {} on the message bus ({})",
                C::KIND,
                reason(&error)
            ));
        }
        pause.wait(left).await;
    }
}

/// Waits up to `wait` for the result of the order `id`, which `node` got earlier. Sends no order, so nothing starts.
///
/// # Errors
/// `operation.timed_out`.
pub async fn wait_receipt(
    link: &Link,
    node: &str,
    id: &str,
    wait: Duration,
) -> Result<ActionResult, ActionError> {
    let deadline = Instant::now() + wait;
    let mut pause = Pause::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(unanswered(node, wait, "no result"));
        }
        let limit = left.min(OUTCOME_WAIT);
        let outcome = rpc::OrderOutcome {
            id: id.to_owned(),
            // The answer needs a moment to arrive.
            wait_seconds: limit.as_secs().saturating_sub(5),
        };
        let outcome = call(link, node, &outcome, limit, Duration::ZERO).await;
        if let Ok(rpc::OrderOutcomeReply::Ended(result)) = outcome {
            return Ok(result);
        }
        pause.wait(left).await;
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use ed25519_dalek::SigningKey;
    use orbit_bus_proto::MAX_PAYLOAD;
    use orbit_bus_proto::directory::PublicKey;
    use serde_json::json;

    use super::*;

    const SECRET: &str = "synthetic-hunter2";

    async fn pinned() -> PublicKey {
        let key = db::hub_key::public_key().await.unwrap();
        orbit_proto::bulk::parse_hub_key(&key).unwrap()
    }

    /// A node checks an order with the very key it pins at its enrollment, for as long as the longest orders take.
    #[laravel::test(app = crate::testing::testing)]
    async fn a_node_takes_only_what_the_hub_signed_for_it_and_only_in_time(
        _app: laravel::Application,
    ) {
        let (now, params) = (Utc::now(), json!({"password": SECRET}));
        let expires_at = now + TimeDelta::hours(2);
        let signed = sign(
            "studio",
            "op.database-write.0".into(),
            "database.write",
            &params,
            expires_at,
        );
        let signed = signed.await.unwrap();
        let key = pinned().await;
        let read = order::Order::verify(&signed.bytes, &key, "studio", now.timestamp()).unwrap();
        assert_eq!(
            (&*read.order_id, &*read.kind, &*read.node),
            ("op.database-write.0", "database.write", "studio")
        );
        assert_eq!(read.expires_at, expires_at.timestamp());
        assert_eq!(
            serde_json::from_slice::<Value>(&read.params).unwrap(),
            params
        );

        let refused = |bytes: &[u8], key: &PublicKey, node: &str, at: DateTime<Utc>| {
            let refusal = order::Order::verify(bytes, key, node, at.timestamp()).unwrap_err();
            assert!(!format!("{refusal} {refusal:?}").contains(SECRET));
            refusal.code
        };
        let just_before = expires_at - TimeDelta::seconds(1);
        assert!(
            order::Order::verify(&signed.bytes, &key, "studio", just_before.timestamp()).is_ok()
        );
        assert_eq!(
            refused(&signed.bytes, &key, "studio", expires_at),
            code::ORDER_EXPIRED
        );
        assert_eq!(
            refused(&signed.bytes, &key, "beast", now),
            code::ORDER_WRONG_NODE
        );
        let stranger = SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes();
        assert_eq!(
            refused(&signed.bytes, &stranger, "studio", now),
            code::ORDER_INVALID
        );
        let mut altered = signed.bytes.to_vec();
        let at = altered
            .windows(SECRET.len())
            .position(|part| part == SECRET.as_bytes())
            .unwrap();
        altered[at] ^= 1;
        assert_eq!(refused(&altered, &key, "studio", now), code::ORDER_INVALID);
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn an_order_that_cannot_be_signed_does_not_show_its_parameters(
        _app: laravel::Application,
    ) {
        let expires_at = Utc::now() + TimeDelta::minutes(5);
        let params = json!({"password": SECRET});
        let shown = sign("studio", "op.ping.0".into(), "ping", &params, expires_at).await;
        assert!(!format!("{:?}", shown.unwrap()).contains(SECRET));
        let bad = sign("studio", "../x".into(), "ping", &params, expires_at).await;
        assert_eq!(bad.unwrap_err().code(), "order.invalid");
        let large = json!({"password": SECRET.repeat(MAX_PAYLOAD / SECRET.len())});
        let error = sign("studio", "op.ping.1".into(), "ping", &large, expires_at).await;
        let error = error.unwrap_err();
        assert_eq!(error.code(), "order.too_large");
        assert!(!error.message().contains(SECRET));
    }

    /// A node's refusal may say anything. Only its code goes on.
    #[test]
    fn a_refusal_is_known_by_its_code_alone() {
        let refusal = orbit_bus_proto::Refusal::new(code::ORDER_INVALID, SECRET);
        assert_eq!(reason(&refusal.into()), code::ORDER_INVALID);
        assert_eq!(reason(&Error::Lost(SECRET.into())), AWAY);
    }
}
